//! The transport-independent ONVIF request router.
//!
//! [`OnvifService::handle`] takes a parsed HTTP request and returns a response. It owns
//! routing, the pre-auth policy and authentication; [`http`](super::http) owns sockets.
//!
//! Pre-auth calls (no credentials needed): `GetSystemDateAndTime`, `GetCapabilities` and
//! `GetServices` on the Device service. Everything else needs WS-Security or HTTP Digest.
//! A request with no credentials at all gets `401` with a Digest challenge; a request whose
//! credentials are present but wrong gets the ONVIF `ter:NotAuthorized` fault.
//!
//! Failure shape depends on the mechanism, because Digest clients only retry on 401:
//! - A failed or stale HTTP Digest `Authorization` gets `401` plus a fresh challenge, with
//!   `stale=true` when the credentials were right for an expired or unknown nonce (RFC 7616)
//! - A failed WS-Security `UsernameToken` gets the `ter:NotAuthorized` fault with status 400
//! - Pre-auth calls are answered even when credentials are supplied but wrong or stale: a
//!   client with a skewed clock needs `GetSystemDateAndTime` to correct itself, and the reply
//!   holds nothing but time and URLs
//! - A request carrying both is judged by WS-Security alone; the `Authorization` header is
//!   ignored, so a good token succeeds and a bad token fails with the SOAP fault
//!
//! The three pre-auth calls are the ones the ONVIF Core Specification (access control, pre-auth
//! access class) requires a device to answer without credentials: clients need the time to
//! build a valid `Created`, and the service URLs to find the other endpoints. They expose
//! nothing but the time and URLs; `GetServices` ignores `IncludeCapability` without credentials.
//!
//! References:
//! - [ONVIF Core Specification](https://www.onvif.org/specs/core/ONVIF-Core-Specification.pdf)
//! - [WS-Security UsernameToken Profile 1.1](https://docs.oasis-open.org/wss/v1.1/wss-v1.1-spec-os-UsernameTokenProfile.pdf)

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, PoisonError, RwLock};

use thiserror::Error;

use super::auth::digest::DigestAuth;
use super::auth::wsse::{NS_WSSE, UsernameToken, WsseConfig, WsseVerifier};
use super::auth::{AuthError, Credentials};
use super::device::{self, DEVICE_PATH};
use super::events::{self, EVENTS_PATH, EventBroker, SUBSCRIPTION_PREFIX};
pub use super::host::HostNetworkInterfaces;
use super::imaging::{self, IMAGING_PATH, ImagingController};
use super::media::{self, EVENT_SNAPSHOT_PATH, MEDIA_PATH, SNAPSHOT_PREFIX, STATUS_PATH};
use super::model::{DeviceModel, NetworkInterface, StreamProfile};
use super::ptz::{self, PTZ_PATH, PtzController};
use super::soap::{Element, Envelope, Fault, NS_DEVICE, SoapError, SoapLimits, envelope};
use super::time::Clock;

/// Digest realm.
pub const REALM: &str = "tethercam";
/// SOAP 1.2 content type.
const SOAP_CONTENT_TYPE: &str = "application/soap+xml; charset=utf-8";

/// A snapshot provider, implemented by the supervisor. A still briefly pauses live view.
pub trait SnapshotSource: Send + Sync + std::fmt::Debug {
    /// A JPEG for the profile with this token.
    ///
    /// # Errors
    ///
    /// Returns [`SnapshotError`] when no frame is available.
    fn snapshot(&self, profile_token: &str) -> Result<Vec<u8>, SnapshotError>;
}

/// Camera state for the status endpoint, implemented by the supervisor. It must carry no device
/// identity (no serial, no address, no name): only whether a camera is serving and its power.
pub trait StatusSource: Send + Sync + std::fmt::Debug {
    /// A JSON document describing the camera state.
    fn status_json(&self) -> String;
}

/// Outcome of reading the latest event-triggered full-resolution still without blocking on I/O.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum EventSnapshot {
    /// A validated full-resolution JPEG is ready in memory.
    Ready(Vec<u8>),
    /// A full-resolution still capture is currently in flight; clients should retry shortly.
    InFlight,
    /// No event-triggered still has been captured yet in this run.
    Empty,
}

impl std::fmt::Debug for EventSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ready(bytes) => f
                .debug_struct("Ready")
                .field("bytes", &bytes.len())
                .finish(),
            Self::InFlight => f.write_str("InFlight"),
            Self::Empty => f.write_str("Empty"),
        }
    }
}

/// Event-triggered full-resolution still provider, implemented by the supervisor.
pub trait EventSnapshotSource: Send + Sync + std::fmt::Debug {
    /// Read the latest captured event still without blocking on camera I/O.
    fn event_snapshot(&self) -> EventSnapshot;
}

/// Local network-interface lookup for `GetNetworkInterfaces`.
///
/// Implementations map the local IP address an ONVIF HTTP connection arrived on to the host
/// [`NetworkInterface`] serving that connection. Returning `None` falls back to the interface
/// description stored in the [`DeviceModel`].
pub trait NetworkInterfaceSource: Send + Sync + std::fmt::Debug {
    /// Resolve the interface serving `local_ip`, or `None` to use the fallback.
    fn network_interface(&self, local_ip: IpAddr) -> Option<NetworkInterface>;
}

/// No snapshot could be produced right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[error("snapshot unavailable")]
pub struct SnapshotError;

/// Why the service could not be constructed.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum SetupError {
    /// The random source for Digest nonces failed.
    #[error("authentication setup failed: {0}")]
    Auth(#[from] AuthError),
}

/// A request as the router sees it.
#[derive(Clone, Copy)]
pub struct ServiceRequest<'a> {
    /// HTTP method.
    pub method: &'a str,
    /// Request-target as sent, including any query.
    pub target: &'a str,
    /// `Authorization` header value.
    pub authorization: Option<&'a str>,
    /// Request body.
    pub body: &'a [u8],
    /// Local address the connection arrived on; used to build advertised URLs.
    pub local: SocketAddr,
}

impl std::fmt::Debug for ServiceRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceRequest")
            .field("contents", &"<redacted>")
            .finish()
    }
}

/// A response to write back.
#[derive(Clone, PartialEq, Eq)]
pub struct ServiceResponse {
    /// HTTP status.
    pub status: u16,
    /// `Content-Type`.
    pub content_type: &'static str,
    /// Body.
    pub body: Vec<u8>,
    /// `WWW-Authenticate` value, for 401.
    pub www_authenticate: Option<String>,
    /// `Retry-After` delay in seconds, for 503 responses advising a retry window.
    pub retry_after: Option<u32>,
}

impl std::fmt::Debug for ServiceResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ServiceResponse")
            .field("status", &self.status)
            .field("content_type", &self.content_type)
            .field("body_len", &self.body.len())
            .field("www_authenticate", &"[REDACTED]")
            .field("retry_after", &self.retry_after)
            .finish()
    }
}

impl ServiceResponse {
    fn soap(status: u16, xml: String) -> Self {
        Self {
            status,
            content_type: SOAP_CONTENT_TYPE,
            body: xml.into_bytes(),
            www_authenticate: None,
            retry_after: None,
        }
    }

    fn fault(fault: &Fault) -> Self {
        Self::soap(fault.http_status(), fault.to_envelope())
    }

    fn plain(status: u16) -> Self {
        Self {
            status,
            content_type: "text/plain; charset=utf-8",
            body: Vec::new(),
            www_authenticate: None,
            retry_after: None,
        }
    }

    /// `503` for a service that is up but has no camera yet; clients retry. Answered before
    /// authentication on the SOAP services: a `401` would read as a credential failure to
    /// WS-Security clients, which retry transport errors but stop and ask the user on auth ones.
    fn not_ready() -> Self {
        Self {
            body: b"camera not ready".to_vec(),
            ..Self::plain(503)
        }
    }
}

/// Per-request view handed to the handlers.
pub(crate) struct Context<'a> {
    pub(crate) model: &'a DeviceModel,
    pub(crate) local: SocketAddr,
    pub(crate) now: i64,
    pub(crate) snapshot: bool,
    pub(crate) events: bool,
    pub(crate) ptz: Option<&'a dyn PtzController>,
    pub(crate) imaging: Option<&'a dyn ImagingController>,
    /// Whether the request carried valid credentials. Pre-auth calls reveal less without.
    pub(crate) authenticated: bool,
    pub(crate) network_interface: Option<&'a dyn NetworkInterfaceSource>,
}

impl Context<'_> {
    fn base(&self, port: u16) -> SocketAddr {
        SocketAddr::new(self.local.ip(), port)
    }

    pub(crate) fn resolved_network_interface(&self) -> Option<NetworkInterface> {
        self.network_interface
            .and_then(|source| source.network_interface(self.local.ip()))
            .and_then(super::host::validated_network_interface)
    }

    pub(crate) fn device_url(&self) -> String {
        format!("http://{}{DEVICE_PATH}", self.local)
    }

    pub(crate) fn media_url(&self) -> String {
        format!("http://{}{MEDIA_PATH}", self.local)
    }

    pub(crate) fn events_url(&self) -> String {
        format!("http://{}{EVENTS_PATH}", self.local)
    }

    pub(crate) fn ptz_url(&self) -> String {
        format!("http://{}{PTZ_PATH}", self.local)
    }

    pub(crate) fn imaging_url(&self) -> String {
        format!("http://{}{IMAGING_PATH}", self.local)
    }

    pub(crate) fn rtsp_url(&self, p: &StreamProfile) -> String {
        format!(
            "rtsp://{}{}",
            self.base(self.model.rtsp_port()),
            p.rtsp_path
        )
    }

    pub(crate) fn snapshot_url(&self, p: &StreamProfile) -> String {
        format!("http://{}{SNAPSHOT_PREFIX}{}", self.local, p.token)
    }

    pub(crate) fn media_capabilities_xml(&self) -> String {
        format!(
            "<trt:Capabilities SnapshotUri=\"{}\" Rotation=\"false\" VideoSourceMode=\"false\" OSD=\"false\">\
             <trt:ProfileCapabilities MaximumNumberOfProfiles=\"{}\"/>\
             <trt:StreamingCapabilities RTPMulticast=\"false\" RTP_TCP=\"true\" \
             RTP_RTSP_TCP=\"true\" NonAggregateControl=\"false\"/></trt:Capabilities>",
            self.snapshot,
            self.model.profiles().len()
        )
    }
}

#[derive(Clone, Copy)]
enum Endpoint<'a> {
    Device,
    Media,
    Events(&'a EventBroker),
    Subscription(&'a EventBroker, &'a str),
    Ptz(&'a dyn PtzController),
    Imaging(&'a dyn ImagingController),
}

/// The ONVIF Device, Media, and optional Events, PTZ, and Imaging services behind one request
/// router.
pub struct OnvifService {
    model: Arc<RwLock<Option<Arc<DeviceModel>>>>,
    clock: Arc<dyn Clock>,
    wsse: WsseVerifier,
    digest: DigestAuth,
    snapshot: Option<Arc<dyn SnapshotSource>>,
    event_snapshot: Option<Arc<dyn EventSnapshotSource>>,
    status: Option<Arc<dyn StatusSource>>,
    network_interface: Option<Arc<dyn NetworkInterfaceSource>>,
    events: Option<EventBroker>,
    ptz: Option<Arc<dyn PtzController>>,
    imaging: Option<Arc<dyn ImagingController>>,
    limits: SoapLimits,
}

impl std::fmt::Debug for OnvifService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OnvifService")
            .field("model", &self.model)
            .field("clock", &self.clock)
            .field("wsse", &self.wsse)
            .field("digest", &self.digest)
            .field("snapshot", &self.snapshot)
            .field("event_snapshot", &self.event_snapshot)
            .field("status", &self.status)
            .field("network_interface", &self.network_interface)
            .field("events", &self.events)
            .field("ptz", &self.ptz.is_some())
            .field("imaging", &self.imaging.is_some())
            .field("limits", &self.limits)
            .finish()
    }
}

/// The right to publish and update a pending service's [`DeviceModel`]; see
/// [`OnvifService::pending`].
pub struct ModelPublisher(Arc<RwLock<Option<Arc<DeviceModel>>>>);

impl ModelPublisher {
    /// Publish or replace the [`DeviceModel`] served by the Device and Media services and the
    /// snapshot endpoint.
    pub fn publish(&self, model: DeviceModel) {
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(model));
    }
}

enum Verdict {
    Granted,
    Unauthenticated,
    Stale,
    /// A failed WS-Security token: answered with the SOAP fault.
    Denied,
    /// A failed HTTP Digest attempt: answered with 401 and a fresh challenge.
    DigestFailed,
}

impl OnvifService {
    /// Build the service.
    ///
    /// # Errors
    ///
    /// Returns [`SetupError`] when the system random source is unavailable.
    pub fn new(
        model: DeviceModel, credentials: Credentials, clock: Arc<dyn Clock>,
    ) -> Result<Self, SetupError> {
        let digest = DigestAuth::new(credentials.clone(), REALM, clock.clone());
        Self::from_digest(model, credentials, clock, digest)
    }

    /// A service with no model yet, e.g. while the camera that defines the profiles is absent.
    /// Until the returned publisher supplies one, the Device and Media services answer `503`
    /// and the snapshot endpoint answers `503` after authentication; only the status endpoint
    /// (see [`OnvifService::with_status_source`]) reports anything.
    ///
    /// # Errors
    ///
    /// Returns [`SetupError`] when the system random source is unavailable.
    pub fn pending(
        credentials: Credentials, clock: Arc<dyn Clock>,
    ) -> Result<(Self, ModelPublisher), SetupError> {
        let digest = DigestAuth::new(credentials.clone(), REALM, clock.clone());
        Self::pending_from_digest(credentials, clock, digest)
    }

    fn pending_from_digest(
        credentials: Credentials, clock: Arc<dyn Clock>, digest: Result<DigestAuth, AuthError>,
    ) -> Result<(Self, ModelPublisher), SetupError> {
        let model = Arc::new(RwLock::new(None));
        let publisher = ModelPublisher(Arc::clone(&model));
        Ok((
            Self::assemble_with(model, credentials, clock, digest?),
            publisher,
        ))
    }

    /// Like [`OnvifService::new`] with a fixed Digest secret, for deterministic tests.
    #[must_use]
    pub fn with_digest_secret(
        model: DeviceModel, credentials: Credentials, clock: Arc<dyn Clock>, secret: [u8; 32],
    ) -> Self {
        let digest = DigestAuth::with_secret(credentials.clone(), REALM, clock.clone(), secret);
        Self::assemble(model, credentials, clock, digest)
    }

    fn from_digest(
        model: DeviceModel, credentials: Credentials, clock: Arc<dyn Clock>,
        digest: Result<DigestAuth, AuthError>,
    ) -> Result<Self, SetupError> {
        Ok(Self::assemble(model, credentials, clock, digest?))
    }

    fn assemble(
        model: DeviceModel, credentials: Credentials, clock: Arc<dyn Clock>, digest: DigestAuth,
    ) -> Self {
        Self::assemble_with(
            Arc::new(RwLock::new(Some(Arc::new(model)))),
            credentials,
            clock,
            digest,
        )
    }

    fn assemble_with(
        model: Arc<RwLock<Option<Arc<DeviceModel>>>>, credentials: Credentials,
        clock: Arc<dyn Clock>, digest: DigestAuth,
    ) -> Self {
        Self {
            model,
            wsse: WsseVerifier::new(credentials, clock.clone(), WsseConfig::default()),
            clock,
            digest,
            snapshot: None,
            event_snapshot: None,
            status: None,
            network_interface: None,
            events: None,
            ptz: None,
            imaging: None,
            limits: SoapLimits::default(),
        }
    }

    /// Enable `GetSnapshotUri` and the snapshot endpoint.
    #[must_use]
    pub fn with_snapshot_source(mut self, source: Arc<dyn SnapshotSource>) -> Self {
        self.snapshot = Some(source);
        self
    }

    /// Enable the authenticated status endpoint, `GET /tethercam/status`.
    #[must_use]
    pub fn with_status_source(mut self, source: Arc<dyn StatusSource>) -> Self {
        self.status = Some(source);
        self
    }

    /// Enable the authenticated event-triggered still endpoint, `GET /tethercam/event-snapshot`.
    #[must_use]
    pub fn with_event_snapshot_source(mut self, source: Arc<dyn EventSnapshotSource>) -> Self {
        self.event_snapshot = Some(source);
        self
    }

    /// Resolve `GetNetworkInterfaces` from the request's local IP address before falling back
    /// to the model's persisted interface description.
    #[must_use]
    pub fn with_network_interface_source(
        mut self, source: Arc<dyn NetworkInterfaceSource>,
    ) -> Self {
        self.network_interface = Some(source);
        self
    }

    /// Enable the authenticated ONVIF Events / `PullPoint` service backed by `broker`.
    ///
    /// Disabled by default: when unset, Events is omitted from `GetCapabilities` and
    /// `GetServices` and requests to `/onvif/events_service` and `/onvif/events_subscription/*`
    /// return `404`.
    #[must_use]
    pub fn with_events(mut self, broker: EventBroker) -> Self {
        self.events = Some(broker);
        self
    }

    /// Enable the authenticated ONVIF PTZ service (`/onvif/ptz_service`) backed by `controller`.
    ///
    /// Disabled by default: when unset (or when `controller.is_supported()` is `false`), PTZ is
    /// omitted from `GetCapabilities` and `GetServices` and requests to `/onvif/ptz_service`
    /// return `404`.
    #[must_use]
    pub fn with_ptz(mut self, controller: Arc<dyn PtzController>) -> Self {
        self.ptz = Some(controller);
        self
    }

    /// Enable the authenticated ONVIF Imaging service (`/onvif/imaging_service`) backed by
    /// `controller`.
    ///
    /// Disabled by default: when unset (or when `controller.is_supported()` is `false`), Imaging
    /// is omitted from `GetCapabilities` and `GetServices` and requests to
    /// `/onvif/imaging_service` return `404`.
    #[must_use]
    pub fn with_imaging(mut self, controller: Arc<dyn ImagingController>) -> Self {
        self.imaging = Some(controller);
        self
    }

    /// Override the envelope bounds.
    #[must_use]
    pub fn with_limits(mut self, limits: SoapLimits) -> Self {
        self.limits = limits;
        self
    }

    /// The envelope bounds in force.
    #[must_use]
    pub fn limits(&self) -> SoapLimits {
        self.limits
    }

    /// Route and answer one request. Never panics.
    #[must_use]
    pub fn handle(&self, req: &ServiceRequest<'_>) -> ServiceResponse {
        let path = req.target.split_once('?').map_or(req.target, |(p, _)| p);
        match path {
            DEVICE_PATH => self.soap_when_ready(Endpoint::Device, req),
            MEDIA_PATH => self.soap_when_ready(Endpoint::Media, req),
            EVENTS_PATH => match &self.events {
                Some(broker) => self.soap_when_ready(Endpoint::Events(broker), req),
                None => ServiceResponse::plain(404),
            },
            PTZ_PATH => self.optional_control_soap(
                self.ptz.as_deref().is_some_and(PtzController::is_supported),
                self.ptz.as_deref().map(Endpoint::Ptz),
                req,
            ),
            IMAGING_PATH => self.optional_control_soap(
                self.imaging
                    .as_deref()
                    .is_some_and(ImagingController::is_supported),
                self.imaging.as_deref().map(Endpoint::Imaging),
                req,
            ),
            STATUS_PATH => self.status_request(req),
            EVENT_SNAPSHOT_PATH => self.event_snapshot_request(req),
            _ => {
                if let Some(token) = path.strip_prefix(SNAPSHOT_PREFIX) {
                    self.snapshot_request(token, req)
                } else if let Some(token) = path.strip_prefix(SUBSCRIPTION_PREFIX) {
                    match &self.events {
                        Some(broker) => {
                            self.soap_when_ready(Endpoint::Subscription(broker, token), req)
                        }
                        None => ServiceResponse::plain(404),
                    }
                } else {
                    ServiceResponse::plain(404)
                }
            }
        }
    }

    fn challenge(&self, stale: bool) -> ServiceResponse {
        let mut resp = ServiceResponse::fault(&Fault::not_authorized());
        resp.status = 401;
        resp.www_authenticate = Some(self.digest.challenge(stale));
        resp
    }

    fn digest_verdict(&self, req: &ServiceRequest<'_>) -> Result<(), ServiceResponse> {
        let Some(header) = req.authorization else {
            return Err(self.challenge(false));
        };
        match self.digest.verify(req.method, req.target, header) {
            Ok(()) => Ok(()),
            Err(AuthError::Stale) => Err(self.challenge(true)),
            Err(_) => Err(self.challenge(false)),
        }
    }

    fn current_model(&self) -> Option<Arc<DeviceModel>> {
        self.model
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn soap_when_ready(&self, endpoint: Endpoint<'_>, req: &ServiceRequest<'_>) -> ServiceResponse {
        match self.current_model() {
            Some(model) => self.soap(endpoint, &model, req),
            None => ServiceResponse::not_ready(),
        }
    }

    fn optional_control_soap(
        &self, supported: bool, endpoint: Option<Endpoint<'_>>, req: &ServiceRequest<'_>,
    ) -> ServiceResponse {
        let Some(endpoint) = endpoint else {
            return ServiceResponse::plain(404);
        };
        match self.current_model() {
            Some(model) if supported => self.soap(endpoint, &model, req),
            Some(_) => ServiceResponse::plain(404),
            None => ServiceResponse::not_ready(),
        }
    }

    fn authorize_get(&self, req: &ServiceRequest<'_>) -> Option<ServiceResponse> {
        if req.method != "GET" {
            return Some(ServiceResponse::plain(405));
        }
        if let Err(resp) = self.digest_verdict(req) {
            return Some(resp);
        }
        None
    }

    fn status_request(&self, req: &ServiceRequest<'_>) -> ServiceResponse {
        let Some(source) = &self.status else {
            return ServiceResponse::plain(404);
        };
        if let Some(resp) = self.authorize_get(req) {
            return resp;
        }
        ServiceResponse {
            status: 200,
            content_type: "application/json",
            body: source.status_json().into_bytes(),
            www_authenticate: None,
            retry_after: None,
        }
    }

    fn event_snapshot_request(&self, req: &ServiceRequest<'_>) -> ServiceResponse {
        let Some(source) = &self.event_snapshot else {
            return ServiceResponse::plain(404);
        };
        if let Some(resp) = self.authorize_get(req) {
            return resp;
        }
        match source.event_snapshot() {
            EventSnapshot::Ready(jpeg) => ServiceResponse {
                status: 200,
                content_type: "image/jpeg",
                body: jpeg,
                www_authenticate: None,
                retry_after: None,
            },
            EventSnapshot::InFlight => ServiceResponse {
                retry_after: Some(3),
                ..ServiceResponse::plain(503)
            },
            EventSnapshot::Empty => ServiceResponse::plain(404),
        }
    }

    fn snapshot_request(&self, token: &str, req: &ServiceRequest<'_>) -> ServiceResponse {
        let Some(source) = &self.snapshot else {
            return ServiceResponse::plain(404);
        };
        if let Some(resp) = self.authorize_get(req) {
            return resp;
        }
        let Some(model) = self.current_model() else {
            return ServiceResponse::not_ready();
        };
        let Some(profile) = model.profile(token) else {
            return ServiceResponse::plain(404);
        };
        match source.snapshot(&profile.token) {
            Ok(jpeg) => ServiceResponse {
                status: 200,
                content_type: "image/jpeg",
                body: jpeg,
                www_authenticate: None,
                retry_after: None,
            },
            Err(SnapshotError) => ServiceResponse::plain(503),
        }
    }

    fn soap(
        &self, endpoint: Endpoint<'_>, model: &DeviceModel, req: &ServiceRequest<'_>,
    ) -> ServiceResponse {
        if req.method != "POST" {
            return ServiceResponse::plain(405);
        }
        let env = match Envelope::parse(req.body, &self.limits) {
            Ok(env) => env,
            Err(SoapError::VersionMismatch) => {
                return ServiceResponse::fault(&Fault::version_mismatch());
            }
            Err(SoapError::TooLarge(_)) => return ServiceResponse::plain(413),
            Err(_) => return ServiceResponse::fault(&Fault::malformed()),
        };

        let verdict = self.authenticate(&env, req);
        let authenticated = matches!(verdict, Verdict::Granted);
        if !is_pre_auth(endpoint, &env.operation) {
            match verdict {
                Verdict::Granted => {}
                Verdict::Unauthenticated | Verdict::DigestFailed => return self.challenge(false),
                Verdict::Stale => return self.challenge(true),
                Verdict::Denied => return ServiceResponse::fault(&Fault::not_authorized()),
            }
        }

        let ctx = Context {
            model,
            local: SocketAddr::new(req.local.ip().to_canonical(), req.local.port()),
            now: self.clock.now_unix(),
            snapshot: self.snapshot.is_some(),
            events: self.events.is_some(),
            ptz: self.ptz.as_deref().filter(|c| c.is_supported()),
            imaging: self.imaging.as_deref().filter(|c| c.is_supported()),
            authenticated,
            network_interface: self.network_interface.as_deref(),
        };
        let result = match endpoint {
            Endpoint::Device => device::handle(&env.operation, &ctx),
            Endpoint::Media => media::handle(&env.operation, &ctx),
            Endpoint::Events(broker) => events::handle_service(&env.operation, &ctx, broker),
            Endpoint::Subscription(broker, token) => {
                events::handle_subscription(token, &env.operation, &ctx, broker)
            }
            Endpoint::Ptz(controller) => ptz::parse_ptz_element(&env.operation)
                .and_then(|parsed| ptz::dispatch_ptz_request(parsed, controller)),
            Endpoint::Imaging(controller) => imaging::parse_imaging_element(&env.operation)
                .and_then(|parsed| imaging::dispatch_imaging_request(parsed, controller)),
        };
        match result {
            Ok(body) => ServiceResponse::soap(200, envelope(&body)),
            Err(fault) => ServiceResponse::fault(&fault),
        }
    }

    fn authenticate(&self, env: &Envelope, req: &ServiceRequest<'_>) -> Verdict {
        if let Some(security) = env.header_block(NS_WSSE, "Security") {
            return match UsernameToken::from_security(security)
                .and_then(|token| self.wsse.verify(&token))
            {
                Ok(()) => Verdict::Granted,
                Err(_) => Verdict::Denied,
            };
        }
        if let Some(header) = req.authorization {
            return match self.digest.verify(req.method, req.target, header) {
                Ok(()) => Verdict::Granted,
                Err(AuthError::Stale) => Verdict::Stale,
                Err(_) => Verdict::DigestFailed,
            };
        }
        Verdict::Unauthenticated
    }
}

fn is_pre_auth(endpoint: Endpoint<'_>, op: &Element) -> bool {
    matches!(endpoint, Endpoint::Device)
        && op.namespace.as_deref() == Some(NS_DEVICE)
        && matches!(
            op.name.as_str(),
            "GetSystemDateAndTime" | "GetCapabilities" | "GetServices"
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onvif::{model::example_model, time::ManualClock};

    #[test]
    fn constructor_propagates_entropy_failure() {
        let credentials = Credentials::new("synthetic-user", "synthetic-password").unwrap();
        let result = OnvifService::from_digest(
            example_model(),
            credentials,
            Arc::new(ManualClock::new(0)),
            Err(AuthError::Entropy),
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "authentication setup failed: random source unavailable"
        );
        let credentials = Credentials::new("synthetic-user", "synthetic-password").unwrap();
        let clock = Arc::new(ManualClock::new(0));
        let digest = DigestAuth::with_secret(credentials.clone(), REALM, clock.clone(), [9; 32]);
        assert!(OnvifService::from_digest(example_model(), credentials, clock, Ok(digest)).is_ok());
    }

    #[test]
    fn pending_constructor_propagates_entropy_failure() {
        let credentials = Credentials::new("synthetic-user", "synthetic-password").unwrap();
        let clock = Arc::new(ManualClock::new(0));
        let error = OnvifService::pending_from_digest(
            credentials.clone(),
            clock.clone(),
            Err(AuthError::Entropy),
        )
        .err()
        .unwrap();
        assert_eq!(
            error.to_string(),
            "authentication setup failed: random source unavailable"
        );
        assert!(OnvifService::pending(credentials, clock).is_ok());
    }

    #[test]
    fn response_debug_redacts_issued_challenge() {
        let service = OnvifService::with_digest_secret(
            example_model(),
            Credentials::new("synthetic-user", "synthetic-password").unwrap(),
            Arc::new(ManualClock::new(1_750_000_000)),
            [9; 32],
        );
        let response = service.challenge(false);
        let challenge = response.www_authenticate.as_ref().unwrap();
        let nonce = challenge
            .split("nonce=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        let debug = format!("{response:?}");
        assert!(!debug.contains(nonce));
        assert!(debug.contains("[REDACTED]"));
    }

    #[test]
    fn event_snapshot_endpoint_enforces_disabled_method_auth_in_flight_empty_and_ready() {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Debug)]
        struct MockEventSnapshots {
            state: Mutex<EventSnapshot>,
            calls: AtomicUsize,
        }

        impl EventSnapshotSource for MockEventSnapshots {
            fn event_snapshot(&self) -> EventSnapshot {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.state.lock().unwrap().clone()
            }
        }

        let creds = Credentials::new("synthetic-user", "synthetic-password").unwrap();
        let clock = Arc::new(ManualClock::new(1_750_000_000));
        let req = |method, authorization| ServiceRequest {
            method,
            target: EVENT_SNAPSHOT_PATH,
            authorization,
            body: &[],
            local: "192.0.2.10:8080".parse().unwrap(),
        };

        // 1. Disabled (`with_event_snapshot_source` not attached) -> 404.
        let disabled = OnvifService::with_digest_secret(
            example_model(),
            creds.clone(),
            clock.clone(),
            [9; 32],
        );
        assert_eq!(disabled.handle(&req("GET", None)).status, 404);

        // 2. Enabled -> check 405, 401 before source inspection, 503 + Retry-After: 3, 404, 200.
        let source = Arc::new(MockEventSnapshots {
            state: Mutex::new(EventSnapshot::InFlight),
            calls: AtomicUsize::new(0),
        });
        let service =
            OnvifService::with_digest_secret(example_model(), creds.clone(), clock, [9; 32])
                .with_event_snapshot_source(source.clone());

        assert_eq!(service.handle(&req("POST", None)).status, 405);
        let challenge = service.handle(&req("GET", None));
        assert_eq!(challenge.status, 401);
        // Digest auth must run before inspecting capture state.
        assert_eq!(source.calls.load(Ordering::SeqCst), 0);

        let www = challenge.www_authenticate.as_deref().unwrap();
        let auth = |nc: u32| {
            DigestAuth::client_response(
                "synthetic-user",
                "synthetic-password",
                "GET",
                EVENT_SNAPSHOT_PATH,
                www,
                nc,
                "0123456789abcdef",
            )
            .unwrap()
        };

        // InFlight -> 503 with Retry-After: 3.
        let a1 = auth(1);
        let busy = service.handle(&req("GET", Some(&a1)));
        assert_eq!(busy.status, 503);
        assert_eq!(busy.retry_after, Some(3));

        // Empty -> 404.
        *source.state.lock().unwrap() = EventSnapshot::Empty;
        let a2 = auth(2);
        let empty = service.handle(&req("GET", Some(&a2)));
        assert_eq!(empty.status, 404);
        assert_eq!(empty.retry_after, None);

        // Ready -> 200 OK image/jpeg.
        let jpeg = vec![0xFF, 0xD8, 0x11, 0x22, 0xFF, 0xD9];
        *source.state.lock().unwrap() = EventSnapshot::Ready(jpeg.clone());
        let a3 = auth(3);
        let ok = service.handle(&req("GET", Some(&a3)));
        assert_eq!(ok.status, 200);
        assert_eq!(ok.content_type, "image/jpeg");
        assert_eq!(ok.body, jpeg);
        assert_eq!(ok.retry_after, None);

        // EventSnapshot Debug prints length, never JPEG bytes; verify PartialEq arms too.
        assert!(format!("{source:?}").contains("MockEventSnapshots"));
        assert_eq!(EventSnapshot::Ready(vec![1]), EventSnapshot::Ready(vec![1]));
        assert_ne!(EventSnapshot::Ready(vec![1]), EventSnapshot::Ready(vec![2]));
        assert_ne!(EventSnapshot::InFlight, EventSnapshot::Empty);
        assert_ne!(EventSnapshot::Ready(vec![1]), EventSnapshot::Empty);
        assert_eq!(format!("{:?}", EventSnapshot::InFlight), "InFlight");
        assert_eq!(format!("{:?}", EventSnapshot::Empty), "Empty");
        let ready_debug = format!("{:?}", EventSnapshot::Ready(vec![0xFF, 0xD8, 0xAA, 0xBB]));
        assert!(ready_debug.contains("bytes: 4"));
        assert!(!ready_debug.contains("255"));
    }

    struct UnsupportedPtz;
    impl PtzController for UnsupportedPtz {
        fn is_supported(&self) -> bool {
            false
        }
        fn capabilities(&self) -> crate::onvif::ptz::PtzCapabilities {
            crate::onvif::ptz::PtzCapabilities::default()
        }
        fn status(
            &self, _: &str,
        ) -> Result<crate::onvif::ptz::PtzStatus, crate::onvif::ptz::PtzError> {
            Err(crate::onvif::ptz::PtzError::Unsupported)
        }
        fn absolute_move(
            &self, _: &str, _: crate::onvif::ptz::PtzPosition,
            _: Option<crate::onvif::ptz::PtzSpeed>,
        ) -> Result<(), crate::onvif::ptz::PtzError> {
            Err(crate::onvif::ptz::PtzError::Unsupported)
        }
        fn relative_move(
            &self, _: &str, _: crate::onvif::ptz::PtzTranslation,
            _: Option<crate::onvif::ptz::PtzSpeed>,
        ) -> Result<(), crate::onvif::ptz::PtzError> {
            Err(crate::onvif::ptz::PtzError::Unsupported)
        }
        fn continuous_move(
            &self, _: &str, _: crate::onvif::ptz::PtzVelocity, _: Option<std::time::Duration>,
        ) -> Result<(), crate::onvif::ptz::PtzError> {
            Err(crate::onvif::ptz::PtzError::Unsupported)
        }
        fn stop(&self, _: &str, _: bool, _: bool) -> Result<(), crate::onvif::ptz::PtzError> {
            Err(crate::onvif::ptz::PtzError::Unsupported)
        }
        fn presets(
            &self, _: &str,
        ) -> Result<Vec<crate::onvif::ptz::PtzPreset>, crate::onvif::ptz::PtzError> {
            Err(crate::onvif::ptz::PtzError::Unsupported)
        }
        fn set_preset(
            &self, _: &str, _: Option<&str>, _: Option<&str>,
        ) -> Result<String, crate::onvif::ptz::PtzError> {
            Err(crate::onvif::ptz::PtzError::Unsupported)
        }
        fn goto_preset(
            &self, _: &str, _: &str, _: Option<crate::onvif::ptz::PtzSpeed>,
        ) -> Result<(), crate::onvif::ptz::PtzError> {
            Err(crate::onvif::ptz::PtzError::Unsupported)
        }
        fn remove_preset(&self, _: &str, _: &str) -> Result<(), crate::onvif::ptz::PtzError> {
            Err(crate::onvif::ptz::PtzError::Unsupported)
        }
    }

    struct UnsupportedImaging;
    impl ImagingController for UnsupportedImaging {
        fn is_supported(&self) -> bool {
            false
        }
        fn settings(
            &self, _: &str,
        ) -> Result<crate::onvif::imaging::ImagingSettings, crate::onvif::imaging::ImagingError>
        {
            Err(crate::onvif::imaging::ImagingError::NoSource)
        }
        fn set_settings(
            &self, _: &str, _: &crate::onvif::imaging::ImagingSettings, _: bool,
        ) -> Result<(), crate::onvif::imaging::ImagingError> {
            Err(crate::onvif::imaging::ImagingError::NoSource)
        }
        fn options(
            &self, _: &str,
        ) -> Result<crate::onvif::imaging::ImagingOptions, crate::onvif::imaging::ImagingError>
        {
            Err(crate::onvif::imaging::ImagingError::NoSource)
        }
        fn status(
            &self, _: &str,
        ) -> Result<crate::onvif::imaging::ImagingStatus, crate::onvif::imaging::ImagingError>
        {
            Err(crate::onvif::imaging::ImagingError::NoSource)
        }
    }

    #[test]
    fn unsupported_test_stubs_exercise_all_trait_methods() {
        use crate::onvif::imaging::{ImagingError, ImagingSettings};
        use crate::onvif::ptz::{PtzError, PtzPosition, PtzTranslation, PtzVelocity};

        let ptz = UnsupportedPtz;
        assert!(!ptz.is_supported());
        assert!(ptz.capabilities().axes.pan_tilt);
        assert_eq!(ptz.status("m"), Err(PtzError::Unsupported));
        assert_eq!(
            ptz.absolute_move("m", PtzPosition::default(), None),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            ptz.relative_move("m", PtzTranslation::default(), None),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            ptz.continuous_move("m", PtzVelocity::default(), None),
            Err(PtzError::Unsupported)
        );
        assert_eq!(ptz.stop("m", true, true), Err(PtzError::Unsupported));
        assert_eq!(ptz.presets("m"), Err(PtzError::Unsupported));
        assert_eq!(ptz.set_preset("m", None, None), Err(PtzError::Unsupported));
        assert_eq!(ptz.goto_preset("m", "p", None), Err(PtzError::Unsupported));
        assert_eq!(ptz.remove_preset("m", "p"), Err(PtzError::Unsupported));

        let img = UnsupportedImaging;
        assert!(!img.is_supported());
        assert_eq!(img.settings("v"), Err(ImagingError::NoSource));
        assert_eq!(
            img.set_settings("v", &ImagingSettings::default(), false),
            Err(ImagingError::NoSource)
        );
        assert_eq!(img.options("v"), Err(ImagingError::NoSource));
        assert_eq!(img.status("v"), Err(ImagingError::NoSource));
    }

    fn wsse_test_envelope(body_xml: &str, now: i64, nonce: &[u8]) -> String {
        use crate::onvif::auth::wsse::UsernameToken;
        use crate::onvif::soap::NS_SOAP12;
        use crate::onvif::time::format_datetime;

        let wsse =
            UsernameToken::digest_for("operator", "synthetic-pass", nonce, &format_datetime(now))
                .to_header_xml();
        format!(
            r#"<s:Envelope xmlns:s="{NS_SOAP12}"><s:Header>{wsse}</s:Header><s:Body>{body_xml}</s:Body></s:Envelope>"#
        )
    }

    #[test]
    fn ptz_and_imaging_routing_enforces_opt_in_and_pending() {
        let creds = Credentials::new("operator", "synthetic-pass").unwrap();
        let now = 1_750_000_000;
        let clock = Arc::new(ManualClock::new(now));
        let post = |svc: &OnvifService, target: &str, body: &[u8]| {
            svc.handle(&ServiceRequest {
                method: "POST",
                target,
                authorization: None,
                body,
                local: "192.0.2.10:8080".parse().unwrap(),
            })
        };

        let ptz_req = wsse_test_envelope(
            r#"<tptz:GetStatus xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl"><tptz:ProfileToken>main</tptz:ProfileToken></tptz:GetStatus>"#,
            now,
            b"nonce-ptz-pend-01",
        );
        let img_req = wsse_test_envelope(
            r#"<timg:GetImagingSettings xmlns:timg="http://www.onvif.org/ver20/imaging/wsdl"><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken></timg:GetImagingSettings>"#,
            now,
            b"nonce-img-pend-01",
        );

        let bare = OnvifService::with_digest_secret(
            example_model(),
            creds.clone(),
            clock.clone(),
            [9; 32],
        );
        assert!(format!("{bare:?}").contains("ptz: false"));
        assert_eq!(post(&bare, PTZ_PATH, ptz_req.as_bytes()).status, 404);
        assert_eq!(post(&bare, IMAGING_PATH, img_req.as_bytes()).status, 404);

        let (pending, publisher) = OnvifService::pending(creds, clock).unwrap();
        let pending = pending
            .with_ptz(Arc::new(UnsupportedPtz))
            .with_imaging(Arc::new(UnsupportedImaging));
        assert_eq!(post(&pending, PTZ_PATH, ptz_req.as_bytes()).status, 503);
        assert_eq!(post(&pending, IMAGING_PATH, img_req.as_bytes()).status, 503);
        publisher.publish(example_model());
        assert_eq!(post(&pending, PTZ_PATH, ptz_req.as_bytes()).status, 404);
        assert_eq!(post(&pending, IMAGING_PATH, img_req.as_bytes()).status, 404);
    }

    #[test]
    fn ptz_and_imaging_routing_requires_auth_and_dispatches_soap() {
        use crate::onvif::imaging::FakeImagingController;
        use crate::onvif::ptz::FakePtzController;
        use crate::onvif::soap::NS_SOAP12;

        let creds = Credentials::new("operator", "synthetic-pass").unwrap();
        let now = 1_750_000_000;
        let clock = Arc::new(ManualClock::new(now));
        let post = |svc: &OnvifService, target: &str, body: &[u8]| {
            svc.handle(&ServiceRequest {
                method: "POST",
                target,
                authorization: None,
                body,
                local: "192.0.2.10:8080".parse().unwrap(),
            })
        };

        let enabled = OnvifService::with_digest_secret(example_model(), creds, clock, [9; 32])
            .with_ptz(Arc::new(FakePtzController::default()))
            .with_imaging(Arc::new(FakeImagingController::default()));
        assert!(format!("{enabled:?}").contains("ptz: true"));
        assert!(format!("{enabled:?}").contains("imaging: true"));

        let unauth_ptz = format!(
            r#"<s:Envelope xmlns:s="{NS_SOAP12}" xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl"><s:Body><tptz:GetNodes/></s:Body></s:Envelope>"#
        );
        assert_eq!(post(&enabled, PTZ_PATH, unauth_ptz.as_bytes()).status, 401);
        assert_eq!(
            post(&enabled, IMAGING_PATH, unauth_ptz.as_bytes()).status,
            401
        );

        let ptz_req = wsse_test_envelope(
            r#"<tptz:GetStatus xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl"><tptz:ProfileToken>main</tptz:ProfileToken></tptz:GetStatus>"#,
            now,
            b"nonce-ptz-ok-0001",
        );
        let img_req = wsse_test_envelope(
            r#"<timg:GetImagingSettings xmlns:timg="http://www.onvif.org/ver20/imaging/wsdl"><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken></timg:GetImagingSettings>"#,
            now,
            b"nonce-img-ok-0001",
        );

        let ptz_ok = post(&enabled, PTZ_PATH, ptz_req.as_bytes());
        assert_eq!(ptz_ok.status, 200);
        assert!(
            String::from_utf8(ptz_ok.body)
                .unwrap()
                .contains("GetStatusResponse")
        );

        let img_ok = post(&enabled, IMAGING_PATH, img_req.as_bytes());
        assert_eq!(img_ok.status, 200);
        assert!(
            String::from_utf8(img_ok.body)
                .unwrap()
                .contains("GetImagingSettingsResponse")
        );
    }

    #[test]
    fn soap_canonicalizes_ipv4_mapped_ipv6_local_addresses() {
        use crate::onvif::imaging::FakeImagingController;
        use crate::onvif::ptz::FakePtzController;
        use crate::onvif::soap::NS_SOAP12;

        #[derive(Debug)]
        struct TestSnapshot;
        impl SnapshotSource for TestSnapshot {
            fn snapshot(&self, _: &str) -> Result<Vec<u8>, SnapshotError> {
                Ok(vec![0xFF, 0xD8, 0xFF, 0xD9])
            }
        }

        let snapshot = Arc::new(TestSnapshot);
        assert_eq!(format!("{snapshot:?}"), "TestSnapshot");
        assert!(snapshot.snapshot("main").is_ok());

        let creds = Credentials::new("operator", "synthetic-pass").unwrap();
        let now = 1_750_000_000;
        let clock = Arc::new(ManualClock::new(now));
        let service =
            OnvifService::with_digest_secret(example_model(), creds, clock.clone(), [9; 32])
                .with_snapshot_source(snapshot)
                .with_events(EventBroker::new(clock))
                .with_ptz(Arc::new(FakePtzController::default()))
                .with_imaging(Arc::new(FakeImagingController::default()));
        let local: SocketAddr = "[::ffff:192.0.2.10]:8080".parse().unwrap();
        let post = |target: &str, body: &str| {
            let resp = service.handle(&ServiceRequest {
                method: "POST",
                target,
                authorization: None,
                body: body.as_bytes(),
                local,
            });
            assert_eq!(resp.status, 200);
            let xml = String::from_utf8(resp.body).unwrap();
            assert!(!xml.contains("::ffff:"), "{xml}");
            xml
        };
        let has = |xml: &str, path: &str| {
            let url = format!("http://192.0.2.10:8080{path}");
            assert!(xml.contains(&url), "{xml}");
        };

        let caps_req = format!(
            r#"<s:Envelope xmlns:s="{NS_SOAP12}"><s:Body><tds:GetCapabilities xmlns:tds="{NS_DEVICE}"/></s:Body></s:Envelope>"#
        );
        let caps = post(DEVICE_PATH, &caps_req);
        has(&caps, DEVICE_PATH);
        has(&caps, MEDIA_PATH);
        has(&caps, EVENTS_PATH);
        has(&caps, PTZ_PATH);
        has(&caps, IMAGING_PATH);

        let stream_req = wsse_test_envelope(
            r#"<trt:GetStreamUri xmlns:trt="http://www.onvif.org/ver10/media/wsdl"><trt:ProfileToken>main</trt:ProfileToken></trt:GetStreamUri>"#,
            now,
            b"nonce-v4map-str-1",
        );
        let stream_uri = post(MEDIA_PATH, &stream_req);
        assert!(
            stream_uri.contains("rtsp://192.0.2.10:8554/live/main"),
            "{stream_uri}"
        );

        let snapshot_req = wsse_test_envelope(
            r#"<trt:GetSnapshotUri xmlns:trt="http://www.onvif.org/ver10/media/wsdl"><trt:ProfileToken>main</trt:ProfileToken></trt:GetSnapshotUri>"#,
            now,
            b"nonce-v4map-snp-2",
        );
        let snapshot_uri = post(MEDIA_PATH, &snapshot_req);
        has(&snapshot_uri, "/onvif/snapshot/main");

        let sub_req = wsse_test_envelope(
            r#"<tev:CreatePullPointSubscription xmlns:tev="http://www.onvif.org/ver10/events/wsdl"/>"#,
            now,
            b"nonce-v4map-evt-3",
        );
        let subscription = post(EVENTS_PATH, &sub_req);
        has(&subscription, SUBSCRIPTION_PREFIX);
    }

    proptest::proptest! {
        #[test]
        fn ptz_and_imaging_service_handle_never_panics(
            bytes in proptest::collection::vec(proptest::arbitrary::any::<u8>(), 0..512),
        ) {
            let service = OnvifService::with_digest_secret(
                example_model(),
                Credentials::new("operator", "synthetic-pass").unwrap(),
                Arc::new(ManualClock::new(1_750_000_000)),
                [9; 32],
            )
            .with_ptz(Arc::new(crate::onvif::ptz::FakePtzController::default()))
            .with_imaging(Arc::new(crate::onvif::imaging::FakeImagingController::default()));
            for target in [PTZ_PATH, IMAGING_PATH] {
                let _ = service.handle(&ServiceRequest {
                    method: "POST",
                    target,
                    authorization: None,
                    body: &bytes,
                    local: "192.0.2.10:8080".parse().unwrap(),
                });
            }
        }
    }
}
