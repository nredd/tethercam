//! Multi-vendor USB PTP [`CameraSource`] and [`CameraSession`] over [`usb::Bus`](crate::transport::usb::Bus).
//!
//! Bridges all four USB PTP vendors (`Sony`, `Canon`, `Nikon`, `Fujifilm`) behind a single scoped
//! [`UsbPtpSession`] handle so Sony preserves [`SonySession`] SDIO imaging controls and shutter
//! capture while Canon EOS, Nikon, and Fujifilm always execute within [`CanonCamera::run`],
//! [`NikonCamera::run`], and [`FujifilmCamera::run`] so vendor teardown and `CloseSession` run
//! on every return path.
//!
//! References:
//! - `docs/architecture.md`, CLI and supervisor contract
//! - `docs/camera-support.md`, per-vendor PTP support matrix
//! - `docs/usb.md`, USB setup and classification

use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot};

use super::actor::{OpenError, jpeg_payload_from_bytes};
use super::sony_source::SonySession;
use super::source::{
    CameraError, CameraSession, CameraSource, ControlCapabilities, ProbeSummary, SessionBody,
    SourceCapabilities, StillObject,
};
use crate::canon::{self, CanonCamera, CanonConfig, CanonError};
use crate::fujifilm::{self, FujifilmCamera, FujifilmConfig, FujifilmError};
use crate::media::FramePayload;
use crate::nikon::{self, NikonCamera, NikonConfig, NikonError};
use crate::onvif::imaging::{ImagingError, ImagingOptions, ImagingSettings, ImagingStatus};
use crate::ptp::session::{PtpSession, Session, SessionConfig, SessionError};
use crate::sony::{Battery, Capabilities, PowerSource, SonyConfig, SonyDriver, SonyError};
use crate::transport::TransportError;
use crate::transport::usb::{
    self, Bus, RawDevice, UsbError, UsbFilter, UsbTransport, UsbVendor, list_cameras, open,
};

/// Map a [`UsbError`] to a sanitized [`OpenError`] without retaining OS strings or serials.
#[must_use]
pub(crate) const fn sanitize_usb_error(error: &UsbError) -> OpenError {
    match error {
        UsbError::PermissionDenied => OpenError::Permission,
        UsbError::WrongMode(_) => OpenError::Mode,
        UsbError::Busy => OpenError::Busy,
        UsbError::NoCamera | UsbError::Disconnected => OpenError::Disconnected,
        UsbError::Ambiguous => OpenError::Ambiguous,
        UsbError::Descriptor(_) | UsbError::Other(_) => OpenError::Discovery,
    }
}

/// Multi-vendor USB PTP factory supplying an unopened handle, its [`UsbVendor`], and a
/// [`PtpSession`] wrapper.
pub trait VendorFactory: Send {
    /// Acquired device or transport handle before a session is opened.
    type Camera: Send;
    /// Unopened PTP session constructed over [`Self::Camera`].
    type Session: PtpSession;

    /// Find, select, and open the USB camera interface, or return `Ok(None)` when absent.
    fn connect(
        &mut self,
    ) -> impl Future<Output = Result<Option<(UsbVendor, Self::Camera)>, OpenError>> + Send;

    /// Wrap `camera` in an unopened [`PtpSession`] with `cfg` and `clock`.
    fn session(
        &self, camera: Self::Camera, cfg: SessionConfig, clock: fn() -> Instant,
    ) -> Self::Session;

    /// Recover the acquired camera handle after the PTP session finishes closing.
    fn recover(&self, session: Self::Session) -> Self::Camera;

    /// Dispose of a closed or disconnected camera handle.
    fn release(&mut self, camera: Self::Camera);

    /// Wait before the next connection attempt.
    fn pause(&self, delay: Duration) -> impl Future<Output = ()> + Send;

    /// Optional backoff override after a handshake refusal.
    fn refusal_delay(&self) -> Option<Duration> {
        None
    }
}

/// Native multi-vendor USB factory over any [`usb::Bus`](crate::transport::usb::Bus).
pub struct UsbBusFactory<B> {
    bus: B,
    filter: UsbFilter,
}

impl<B> UsbBusFactory<B> {
    /// Retain `bus` and selection `filter` without enumerating or opening a device.
    #[must_use]
    pub const fn new(bus: B, filter: UsbFilter) -> Self {
        Self { bus, filter }
    }
}

impl<B: Bus + Send> VendorFactory for UsbBusFactory<B> {
    type Camera = UsbTransport<<B::Device as RawDevice>::Port>;
    type Session = Session<Self::Camera>;

    async fn connect(&mut self) -> Result<Option<(UsbVendor, Self::Camera)>, OpenError> {
        let cameras = list_cameras(&self.bus).map_err(|error| sanitize_usb_error(&error))?;
        let camera = match usb::camera::select(&cameras, &self.filter) {
            Ok(camera) => camera,
            Err(UsbError::NoCamera) => return Ok(None),
            Err(UsbError::Ambiguous) => {
                tracing::warn!(
                    event = "usb_ambiguous_cameras",
                    candidates = usb::camera::distinct_matching(&cameras, &self.filter).len()
                );
                return Err(OpenError::Ambiguous);
            }
            Err(error) => return Err(sanitize_usb_error(&error)),
        };
        // `list_cameras` classifies only recognized USB PTP vendors.
        let vendor = camera.vendor().unwrap_or(UsbVendor::Sony);
        let transport = open(&self.bus, camera)
            .await
            .map_err(|error| sanitize_usb_error(&error))?;
        Ok(Some((vendor, transport)))
    }

    fn session(
        &self, camera: Self::Camera, mut cfg: SessionConfig, clock: fn() -> Instant,
    ) -> Self::Session {
        cfg.max_packet_size = camera.bulk_max_packet_size();
        Session::new(camera, cfg).with_clock(clock)
    }

    fn recover(&self, session: Self::Session) -> Self::Camera {
        session.into_transport()
    }

    fn release(&mut self, camera: Self::Camera) {
        drop(camera);
    }

    fn pause(&self, delay: Duration) -> impl Future<Output = ()> + Send {
        tokio::time::sleep(delay)
    }
}

/// Acquired multi-vendor USB camera handle paired with its classified [`UsbVendor`].
pub struct UsbPtpCamera<C> {
    vendor: UsbVendor,
    camera: C,
}

impl<C> UsbPtpCamera<C> {
    /// Classified USB vendor of this camera handle.
    #[must_use]
    pub const fn vendor(&self) -> UsbVendor {
        self.vendor
    }

    /// Consume the wrapper and return the underlying camera handle.
    #[must_use]
    pub fn into_inner(self) -> C {
        self.camera
    }
}

/// Multi-vendor USB PTP [`CameraSource`] supporting Sony, Canon EOS, Nikon, and Fujifilm.
pub struct UsbPtpSource<F: VendorFactory> {
    factory: F,
    sony: SonyConfig,
    canon: CanonConfig,
    nikon: NikonConfig,
    fujifilm: FujifilmConfig,
    session: SessionConfig,
}

impl<B: Bus + Send> UsbPtpSource<UsbBusFactory<B>> {
    /// Construct a multi-vendor USB [`CameraSource`] over `bus` and `filter`.
    #[must_use]
    pub fn new(bus: B, filter: UsbFilter) -> Self {
        Self::with_factory(UsbBusFactory::new(bus, filter))
    }
}

impl<F: VendorFactory> UsbPtpSource<F> {
    /// Wrap `factory` with default per-vendor and PTP session configurations.
    #[must_use]
    pub fn with_factory(factory: F) -> Self {
        Self::with_configs(
            factory,
            SonyConfig::default(),
            CanonConfig::default(),
            NikonConfig::default(),
            FujifilmConfig::default(),
            SessionConfig::default(),
        )
    }

    /// Wrap `factory` with explicit per-vendor and PTP session configurations.
    #[must_use]
    pub const fn with_configs(
        factory: F, sony: SonyConfig, canon: CanonConfig, nikon: NikonConfig,
        fujifilm: FujifilmConfig, session: SessionConfig,
    ) -> Self {
        Self {
            factory,
            sony,
            canon,
            nikon,
            fujifilm,
            session,
        }
    }

    /// Consume the source and return the underlying [`VendorFactory`].
    #[must_use]
    pub fn into_factory(self) -> F {
        self.factory
    }
}

/// Active multi-vendor USB PTP [`CameraSession`] executing inside [`UsbPtpSource::run_session`].
pub struct UsbPtpSession<S: PtpSession> {
    bridge: BridgeSession,
    _session: PhantomData<fn() -> S>,
}

#[derive(Default)]
struct DynamicState {
    battery: Option<Battery>,
    control_capabilities: ControlCapabilities,
}

struct InitialState {
    protocol_label: &'static str,
    capabilities: SourceCapabilities,
    dynamic: DynamicState,
    sony_capabilities: Option<Capabilities>,
}

type Reply<T> = oneshot::Sender<Result<T, CameraError>>;

enum ImagingCmd {
    Options(Reply<Result<ImagingOptions, ImagingError>>),
    Settings(Reply<Result<ImagingSettings, ImagingError>>),
    Set {
        settings: ImagingSettings,
        force_persistence: bool,
        reply: Reply<(Result<(), ImagingError>, DynamicState)>,
    },
    Status(Reply<Result<ImagingStatus, ImagingError>>),
}

enum VendorCmd {
    WaitReady(Reply<DynamicState>),
    NextFrame(Reply<FramePayload>),
    CaptureStill(Reply<StillObject>),
    PollEvents(Reply<(bool, DynamicState)>),
    Imaging(ImagingCmd),
}

struct BridgeSession {
    protocol_label: &'static str,
    capabilities: SourceCapabilities,
    dynamic: DynamicState,
    sony_capabilities: Option<Capabilities>,
    cmd_tx: mpsc::Sender<VendorCmd>,
}

impl BridgeSession {
    fn new(init: InitialState, cmd_tx: mpsc::Sender<VendorCmd>) -> Self {
        Self {
            protocol_label: init.protocol_label,
            capabilities: init.capabilities,
            dynamic: init.dynamic,
            sony_capabilities: init.sony_capabilities,
            cmd_tx,
        }
    }

    fn apply_state(&mut self, state: DynamicState) {
        self.dynamic = state;
    }

    async fn call<T>(
        &self, make: impl FnOnce(oneshot::Sender<Result<T, CameraError>>) -> VendorCmd,
    ) -> Result<T, CameraError> {
        let (tx, rx) = oneshot::channel();
        if self.cmd_tx.send(make(tx)).await.is_err() {
            return Err(CameraError::Disconnected);
        }
        match rx.await {
            Ok(res) => res,
            Err(_) => Err(CameraError::Disconnected),
        }
    }
}

impl<S: PtpSession> CameraSession for UsbPtpSession<S> {
    fn capabilities(&self) -> SourceCapabilities {
        self.bridge.capabilities
    }

    fn telemetry(&self) -> Option<Battery> {
        self.bridge.dynamic.battery
    }

    async fn wait_ready(&mut self) -> Result<(), CameraError> {
        let state = self.bridge.call(VendorCmd::WaitReady).await?;
        self.bridge.apply_state(state);
        Ok(())
    }

    async fn next_frame(&mut self) -> Result<FramePayload, CameraError> {
        self.bridge.call(VendorCmd::NextFrame).await
    }

    async fn capture_still(&mut self) -> Result<StillObject, CameraError> {
        self.bridge.call(VendorCmd::CaptureStill).await
    }

    async fn poll_events(&mut self) -> Result<bool, CameraError> {
        let (reprobe, state) = self.bridge.call(VendorCmd::PollEvents).await?;
        self.bridge.apply_state(state);
        Ok(reprobe)
    }

    fn probe_summary(&self) -> ProbeSummary {
        ProbeSummary {
            protocol_label: self.bridge.protocol_label,
            capabilities: self.bridge.capabilities,
            battery: self.bridge.dynamic.battery,
            negotiated_format: None,
        }
    }

    fn sony_capabilities(&self) -> Option<Capabilities> {
        self.bridge.sony_capabilities.clone()
    }

    fn control_capabilities(&self) -> ControlCapabilities {
        self.bridge.dynamic.control_capabilities.clone()
    }

    async fn imaging_options(
        &mut self,
    ) -> Result<Result<ImagingOptions, ImagingError>, CameraError> {
        self.bridge
            .call(|reply| VendorCmd::Imaging(ImagingCmd::Options(reply)))
            .await
    }

    async fn imaging_settings(
        &mut self,
    ) -> Result<Result<ImagingSettings, ImagingError>, CameraError> {
        self.bridge
            .call(|reply| VendorCmd::Imaging(ImagingCmd::Settings(reply)))
            .await
    }

    async fn set_imaging_settings(
        &mut self, settings: &ImagingSettings, force_persistence: bool,
    ) -> Result<Result<(), ImagingError>, CameraError> {
        let (res, state) = self
            .bridge
            .call(|reply| {
                VendorCmd::Imaging(ImagingCmd::Set {
                    settings: *settings,
                    force_persistence,
                    reply,
                })
            })
            .await?;
        self.bridge.apply_state(state);
        Ok(res)
    }

    async fn imaging_status(&mut self) -> Result<Result<ImagingStatus, ImagingError>, CameraError> {
        self.bridge
            .call(|reply| VendorCmd::Imaging(ImagingCmd::Status(reply)))
            .await
    }
}

impl<F: VendorFactory> CameraSource for UsbPtpSource<F> {
    type Camera = UsbPtpCamera<F::Camera>;
    type Session = UsbPtpSession<F::Session>;

    async fn connect(&mut self) -> Result<Option<Self::Camera>, OpenError> {
        self.factory
            .connect()
            .await
            .map(|found| found.map(|(vendor, camera)| UsbPtpCamera { vendor, camera }))
    }

    async fn run_session<R: Send, B: SessionBody<Self::Session, R>>(
        &mut self, camera: Self::Camera, clock: fn() -> Instant, body: B,
    ) -> (Self::Camera, Result<R, CameraError>) {
        let vendor = camera.vendor;
        let ptp = self
            .factory
            .session(camera.camera, self.session.clone(), clock);
        let (ready_tx, ready_rx) = oneshot::channel();
        let (cmd_tx, cmd_rx) = mpsc::channel(1);
        let (ptp, outcome) = match vendor {
            UsbVendor::Sony => {
                run_bridged_body(
                    Box::pin(run_sony(ptp, self.sony.clone(), ready_tx, cmd_rx)),
                    ready_rx,
                    cmd_tx,
                    body,
                )
                .await
            }
            UsbVendor::Canon => {
                run_bridged_body(
                    Box::pin(run_canon(ptp, self.canon.clone(), ready_tx, cmd_rx)),
                    ready_rx,
                    cmd_tx,
                    body,
                )
                .await
            }
            UsbVendor::Nikon => {
                run_bridged_body(
                    Box::pin(run_nikon(ptp, self.nikon.clone(), ready_tx, cmd_rx)),
                    ready_rx,
                    cmd_tx,
                    body,
                )
                .await
            }
            UsbVendor::Fujifilm => {
                run_bridged_body(
                    Box::pin(run_fujifilm(ptp, self.fujifilm.clone(), ready_tx, cmd_rx)),
                    ready_rx,
                    cmd_tx,
                    body,
                )
                .await
            }
        };
        (
            UsbPtpCamera {
                vendor,
                camera: self.factory.recover(ptp),
            },
            outcome,
        )
    }

    fn release(&mut self, camera: Self::Camera) {
        self.factory.release(camera.camera);
    }

    fn pause(&self, delay: Duration) -> impl Future<Output = ()> + Send {
        self.factory.pause(delay)
    }

    fn refusal_delay(&self) -> Option<Duration> {
        self.factory.refusal_delay()
    }
}

type ActorFuture<'a, S> = Pin<Box<dyn Future<Output = (S, Result<(), CameraError>)> + Send + 'a>>;

async fn run_bridged_body<S, R, B>(
    actor_fut: ActorFuture<'_, S>, ready_rx: oneshot::Receiver<InitialState>,
    cmd_tx: mpsc::Sender<VendorCmd>, body: B,
) -> (S, Result<R, CameraError>)
where
    S: PtpSession,
    R: Send,
    B: SessionBody<UsbPtpSession<S>, R>,
{
    let mut ready_rx = Some(ready_rx);
    let mut camera_fut = actor_fut;
    let init = std::future::poll_fn(|cx| {
        if let Poll::Ready((ptp, res)) = camera_fut.as_mut().poll(cx) {
            return Poll::Ready(Err((ptp, res)));
        }
        if let Some(rx) = ready_rx.as_mut()
            && let Poll::Ready(outcome) = Pin::new(rx).poll(cx)
        {
            ready_rx = None;
            if let Ok(init) = outcome {
                return Poll::Ready(Ok(init));
            }
        }
        Poll::Pending
    })
    .await;
    let init = match init {
        Ok(init) => init,
        Err((ptp, Ok(()))) => return (ptp, Err(CameraError::Disconnected)),
        Err((ptp, Err(err))) => return (ptp, Err(err)),
    };
    let mut session = UsbPtpSession {
        bridge: BridgeSession::new(init, cmd_tx),
        _session: PhantomData,
    };
    let ((ptp, actor_res), body_res) = tokio::join!(camera_fut, async {
        let outcome = body.run(&mut session).await;
        drop(session);
        outcome
    });
    let outcome = match body_res {
        Ok(value) => actor_res.map(|()| value),
        Err(err) => Err(err),
    };
    (ptp, outcome)
}

fn sony_dynamic<S: PtpSession>(sony: &SonySession<S>) -> DynamicState {
    DynamicState {
        battery: sony.telemetry(),
        control_capabilities: sony.control_capabilities(),
    }
}

async fn run_sony<S: PtpSession>(
    mut ptp: S, config: SonyConfig, ready_tx: oneshot::Sender<InitialState>,
    mut cmd_rx: mpsc::Receiver<VendorCmd>,
) -> (S, Result<(), CameraError>) {
    if let Err(err) = ptp.open().await {
        return (ptp, Err(CameraError::from(SonyError::from(err))));
    }
    let mut sony = match SonyDriver::connect(ptp, config).await {
        Ok(driver) => SonySession::new(driver),
        Err((mut ptp, err)) => {
            let _ = ptp.close().await;
            return (ptp, Err(CameraError::from(err)));
        }
    };
    let summary = sony.probe_summary();
    let _ = ready_tx.send(InitialState {
        protocol_label: summary.protocol_label,
        capabilities: summary.capabilities,
        dynamic: sony_dynamic(&sony),
        sony_capabilities: sony.sony_capabilities(),
    });
    while let Some(cmd) = cmd_rx.recv().await {
        dispatch_sony_cmd(&mut sony, cmd).await;
    }
    let mut ptp = sony.into_ptp_session();
    let closed = ptp
        .close()
        .await
        .map_err(|err| CameraError::from(SonyError::from(err)));
    (ptp, closed)
}

async fn dispatch_sony_cmd<S: PtpSession>(sony: &mut SonySession<S>, cmd: VendorCmd) {
    match cmd {
        VendorCmd::WaitReady(reply) => {
            let res = sony.wait_ready().await.map(|()| sony_dynamic(sony));
            let _ = reply.send(res);
        }
        VendorCmd::NextFrame(reply) => {
            let _ = reply.send(sony.next_frame().await);
        }
        VendorCmd::CaptureStill(reply) => {
            let _ = reply.send(sony.capture_still().await);
        }
        VendorCmd::PollEvents(reply) => {
            let res = sony
                .poll_events()
                .await
                .map(|reprobe| (reprobe, sony_dynamic(sony)));
            let _ = reply.send(res);
        }
        VendorCmd::Imaging(img) => match img {
            ImagingCmd::Options(reply) => {
                let _ = reply.send(sony.imaging_options().await);
            }
            ImagingCmd::Settings(reply) => {
                let _ = reply.send(sony.imaging_settings().await);
            }
            ImagingCmd::Set {
                settings,
                force_persistence,
                reply,
            } => {
                let res = sony
                    .set_imaging_settings(&settings, force_persistence)
                    .await
                    .map(|outcome| (outcome, sony_dynamic(sony)));
                let _ = reply.send(res);
            }
            ImagingCmd::Status(reply) => {
                let _ = reply.send(sony.imaging_status().await);
            }
        },
    }
}

fn reject_imaging(cmd: ImagingCmd) {
    match cmd {
        ImagingCmd::Options(reply) => {
            let _ = reply.send(Ok(Err(ImagingError::UnsupportedSetting {
                field: "ImagingOptions",
            })));
        }
        ImagingCmd::Settings(reply) => {
            let _ = reply.send(Ok(Err(ImagingError::UnsupportedSetting {
                field: "ImagingSettings",
            })));
        }
        ImagingCmd::Set { reply, .. } => {
            let _ = reply.send(Ok((
                Err(ImagingError::UnsupportedSetting {
                    field: "ImagingSettings",
                }),
                DynamicState::default(),
            )));
        }
        ImagingCmd::Status(reply) => {
            let _ = reply.send(Ok(Err(ImagingError::UnsupportedSetting {
                field: "Status",
            })));
        }
    }
}

trait SimpleVendor: Send {
    fn initial_state(&self) -> InitialState;
    fn battery(&self) -> Option<Battery>;
    fn next_frame(&mut self) -> impl Future<Output = Result<FramePayload, CameraError>> + Send;
    fn capture_still(&mut self) -> impl Future<Output = Result<StillObject, CameraError>> + Send;
    fn poll_events(&mut self) -> impl Future<Output = Result<bool, CameraError>> + Send;
}

async fn serve_simple_vendor<V: SimpleVendor>(
    mut vendor: V, ready_tx: oneshot::Sender<InitialState>, mut cmd_rx: mpsc::Receiver<VendorCmd>,
) {
    let _ = ready_tx.send(vendor.initial_state());
    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            VendorCmd::WaitReady(reply) => {
                let _ = reply.send(Ok(DynamicState {
                    battery: vendor.battery(),
                    control_capabilities: ControlCapabilities::default(),
                }));
            }
            VendorCmd::NextFrame(reply) => {
                let _ = reply.send(vendor.next_frame().await);
            }
            VendorCmd::CaptureStill(reply) => {
                let _ = reply.send(vendor.capture_still().await);
            }
            VendorCmd::PollEvents(reply) => {
                let res = vendor.poll_events().await.map(|reprobe| {
                    (
                        reprobe,
                        DynamicState {
                            battery: vendor.battery(),
                            control_capabilities: ControlCapabilities::default(),
                        },
                    )
                });
                let _ = reply.send(res);
            }
            VendorCmd::Imaging(img) => reject_imaging(img),
        }
    }
}

struct CanonAdapter<'a, 'b, S>(&'a mut CanonCamera<&'b mut S>);

impl<S: PtpSession> SimpleVendor for CanonAdapter<'_, '_, S> {
    fn initial_state(&self) -> InitialState {
        let battery = canon_battery(self.0.battery_level());
        InitialState {
            protocol_label: "Canon EOS",
            capabilities: SourceCapabilities {
                live_view: true,
                still_capture: self.0.supports_capture(),
                telemetry: self
                    .0
                    .device_info()
                    .device_properties_supported
                    .contains(&canon::prop::BATTERY_LEVEL)
                    || battery.is_some(),
            },
            dynamic: DynamicState {
                battery,
                control_capabilities: ControlCapabilities::default(),
            },
            sony_capabilities: None,
        }
    }

    fn battery(&self) -> Option<Battery> {
        canon_battery(self.0.battery_level())
    }

    async fn next_frame(&mut self) -> Result<FramePayload, CameraError> {
        self.0
            .next_live_view_frame()
            .await
            .map(|bytes| jpeg_payload_from_bytes(Arc::from(bytes)))
            .map_err(|err| map_canon_error(&err, false))
    }

    async fn capture_still(&mut self) -> Result<StillObject, CameraError> {
        self.0
            .capture_still()
            .await
            .map(|still| StillObject {
                object_format: 0x3801,
                data: still.data,
            })
            .map_err(|err| map_canon_error(&err, true))
    }

    async fn poll_events(&mut self) -> Result<bool, CameraError> {
        self.0
            .pump_events()
            .await
            .map(|_| false)
            .map_err(|err| map_canon_error(&err, false))
    }
}

async fn serve_canon<S: PtpSession>(
    cam: &mut CanonCamera<&mut S>, ready_tx: oneshot::Sender<InitialState>,
    cmd_rx: mpsc::Receiver<VendorCmd>,
) -> Result<(), CanonError> {
    serve_simple_vendor(CanonAdapter(cam), ready_tx, cmd_rx).await;
    Ok(())
}

fn canon_body<S: PtpSession, F>(f: F) -> F
where
    F: for<'a, 'b> FnOnce(
        &'a mut CanonCamera<&'b mut S>,
    ) -> Pin<Box<dyn Future<Output = Result<(), CanonError>> + Send + 'a>>,
{
    f
}

async fn run_canon<S: PtpSession>(
    mut ptp: S, config: CanonConfig, ready_tx: oneshot::Sender<InitialState>,
    cmd_rx: mpsc::Receiver<VendorCmd>,
) -> (S, Result<(), CameraError>) {
    let res = CanonCamera::run(
        &mut ptp,
        config,
        canon_body(move |cam| Box::pin(serve_canon(cam, ready_tx, cmd_rx))),
    )
    .await
    .map_err(|err| map_canon_error(&err, false));
    (ptp, res)
}

struct NikonAdapter<'a, 'b, S> {
    cam: &'a mut NikonCamera<&'b mut S>,
    capture_timeout: Duration,
}

impl<S: PtpSession> SimpleVendor for NikonAdapter<'_, '_, S> {
    fn initial_state(&self) -> InitialState {
        let battery = nikon_battery(self.cam.battery_level());
        InitialState {
            protocol_label: "Nikon PTP",
            capabilities: SourceCapabilities {
                live_view: true,
                still_capture: self.cam.supports_capture(),
                telemetry: self
                    .cam
                    .device_info()
                    .device_properties_supported
                    .contains(&nikon::prop::BATTERY_LEVEL)
                    || battery.is_some(),
            },
            dynamic: DynamicState {
                battery,
                control_capabilities: ControlCapabilities::default(),
            },
            sony_capabilities: None,
        }
    }

    fn battery(&self) -> Option<Battery> {
        nikon_battery(self.cam.battery_level())
    }

    async fn next_frame(&mut self) -> Result<FramePayload, CameraError> {
        self.cam
            .next_live_view_frame()
            .await
            .map(|bytes| jpeg_payload_from_bytes(Arc::from(bytes)))
            .map_err(|err| map_nikon_error(&err, self.capture_timeout))
    }

    async fn capture_still(&mut self) -> Result<StillObject, CameraError> {
        self.cam
            .capture_still()
            .await
            .map(|still| StillObject {
                object_format: 0x3801,
                data: still.data,
            })
            .map_err(|err| map_nikon_error(&err, self.capture_timeout))
    }

    async fn poll_events(&mut self) -> Result<bool, CameraError> {
        self.cam
            .refresh_battery_level()
            .await
            .map_err(|err| map_nikon_error(&err, self.capture_timeout))?;
        self.cam
            .pump_events()
            .await
            .map(|_| false)
            .map_err(|err| map_nikon_error(&err, self.capture_timeout))
    }
}

async fn serve_nikon<S: PtpSession>(
    cam: &mut NikonCamera<&mut S>, capture_timeout: Duration,
    ready_tx: oneshot::Sender<InitialState>, cmd_rx: mpsc::Receiver<VendorCmd>,
) -> Result<(), NikonError> {
    serve_simple_vendor(
        NikonAdapter {
            cam,
            capture_timeout,
        },
        ready_tx,
        cmd_rx,
    )
    .await;
    Ok(())
}

fn nikon_body<S: PtpSession, F>(f: F) -> F
where
    F: for<'a, 'b> FnOnce(
        &'a mut NikonCamera<&'b mut S>,
    ) -> Pin<Box<dyn Future<Output = Result<(), NikonError>> + Send + 'a>>,
{
    f
}

async fn run_nikon<S: PtpSession>(
    mut ptp: S, config: NikonConfig, ready_tx: oneshot::Sender<InitialState>,
    cmd_rx: mpsc::Receiver<VendorCmd>,
) -> (S, Result<(), CameraError>) {
    let capture_timeout = config.capture_timeout;
    let res = NikonCamera::run(
        &mut ptp,
        config,
        nikon_body(move |cam| Box::pin(serve_nikon(cam, capture_timeout, ready_tx, cmd_rx))),
    )
    .await
    .map_err(|err| map_nikon_error(&err, capture_timeout));
    (ptp, res)
}

struct FujifilmAdapter<'a, 'b, S>(&'a mut FujifilmCamera<&'b mut S>);

impl<S: PtpSession> SimpleVendor for FujifilmAdapter<'_, '_, S> {
    fn initial_state(&self) -> InitialState {
        let battery = fujifilm_battery(self.0.battery_level());
        InitialState {
            protocol_label: "Fujifilm PTP",
            capabilities: SourceCapabilities {
                live_view: true,
                still_capture: self.0.supports_capture(),
                telemetry: self
                    .0
                    .device_info()
                    .device_properties_supported
                    .contains(&fujifilm::prop::BATTERY_LEVEL)
                    || battery.is_some(),
            },
            dynamic: DynamicState {
                battery,
                control_capabilities: ControlCapabilities::default(),
            },
            sony_capabilities: None,
        }
    }

    fn battery(&self) -> Option<Battery> {
        fujifilm_battery(self.0.battery_level())
    }

    async fn next_frame(&mut self) -> Result<FramePayload, CameraError> {
        self.0
            .next_live_view_frame()
            .await
            .map(|bytes| jpeg_payload_from_bytes(Arc::from(bytes)))
            .map_err(|err| map_fujifilm_error(&err))
    }

    async fn capture_still(&mut self) -> Result<StillObject, CameraError> {
        self.0
            .capture_still()
            .await
            .map(|still| StillObject {
                object_format: still.info.object_format,
                data: still.data,
            })
            .map_err(|err| map_fujifilm_error(&err))
    }

    async fn poll_events(&mut self) -> Result<bool, CameraError> {
        self.0
            .pump_events()
            .await
            .map(|_| false)
            .map_err(|err| map_fujifilm_error(&err))
    }
}

async fn serve_fujifilm<S: PtpSession>(
    cam: &mut FujifilmCamera<&mut S>, ready_tx: oneshot::Sender<InitialState>,
    cmd_rx: mpsc::Receiver<VendorCmd>,
) -> Result<(), FujifilmError> {
    serve_simple_vendor(FujifilmAdapter(cam), ready_tx, cmd_rx).await;
    Ok(())
}

fn fujifilm_body<S: PtpSession, F>(f: F) -> F
where
    F: for<'a, 'b> FnOnce(
        &'a mut FujifilmCamera<&'b mut S>,
    )
        -> Pin<Box<dyn Future<Output = Result<(), FujifilmError>> + Send + 'a>>,
{
    f
}

async fn run_fujifilm<S: PtpSession>(
    mut ptp: S, config: FujifilmConfig, ready_tx: oneshot::Sender<InitialState>,
    cmd_rx: mpsc::Receiver<VendorCmd>,
) -> (S, Result<(), CameraError>) {
    let res = FujifilmCamera::run(
        &mut ptp,
        config,
        fujifilm_body(move |cam| Box::pin(serve_fujifilm(cam, ready_tx, cmd_rx))),
    )
    .await
    .map_err(|err| map_fujifilm_error(&err));
    (ptp, res)
}

fn canon_battery(raw: Option<u16>) -> Option<Battery> {
    let percent = match raw? {
        canon::battery::LOW => 10,
        canon::battery::QUARTER => 25,
        canon::battery::HALF => 50,
        canon::battery::THREE_QUARTERS => 75,
        canon::battery::FULL => 100,
        _ => return None,
    };
    Some(Battery {
        percent: Some(percent),
        indicator: None,
        source: PowerSource::Battery,
    })
}

fn nikon_battery(raw: Option<u8>) -> Option<Battery> {
    raw.map(|pct| Battery {
        percent: Some(pct.min(100)),
        indicator: None,
        source: PowerSource::Battery,
    })
}

fn fujifilm_battery(raw: Option<u32>) -> Option<Battery> {
    raw.and_then(|value| u8::try_from(value).ok())
        .map(|pct| Battery {
            percent: Some(pct.min(100)),
            indicator: None,
            source: PowerSource::Battery,
        })
}

fn map_session_error(err: &SessionError) -> CameraError {
    match err {
        SessionError::Transport(TransportError::Disconnected) => CameraError::Disconnected,
        SessionError::Transport(TransportError::Timeout)
        | SessionError::DeadlineExceeded(_)
        | SessionError::TooManyEmptyReads => CameraError::Timeout,
        SessionError::Response { code, .. } if *code == crate::ptp::session::code::DEVICE_BUSY => {
            CameraError::Busy
        }
        SessionError::Transport(TransportError::Stall | TransportError::Other(_))
        | SessionError::Unrecoverable(_) => CameraError::Transport("PTP transport error"),
        #[cfg(feature = "macos-icc")]
        SessionError::Icc(_) => CameraError::Transport("ICC session error"),
        SessionError::Response { .. }
        | SessionError::Container(_)
        | SessionError::UnexpectedContainer { .. }
        | SessionError::TransactionMismatch { .. }
        | SessionError::BoundedReceiveUnsupported
        | SessionError::UnsupportedLength
        | SessionError::DataTooLarge { .. }
        | SessionError::NotOpen
        | SessionError::AlreadyOpen => CameraError::Protocol("PTP protocol or session error"),
    }
}

fn map_canon_error(err: &CanonError, for_still: bool) -> CameraError {
    match err {
        CanonError::Session(session) => map_session_error(session),
        CanonError::Unsupported if for_still => CameraError::StillUnsupported,
        CanonError::CaptureRefused { operation, code } => CameraError::StillRefused {
            operation,
            code: *code,
        },
        CanonError::CaptureTimeout { timeout } => CameraError::StillTimeout { waited: *timeout },
        CanonError::LiveViewNotReady => CameraError::Timeout,
        CanonError::Codec(_)
        | CanonError::Unsupported
        | CanonError::IdentityUnverified
        | CanonError::EventDrainMalformed(_)
        | CanonError::EventDrainExhausted { .. }
        | CanonError::InvalidFrame(_)
        | CanonError::InvalidStill { .. } => CameraError::Protocol("Canon EOS protocol error"),
    }
}

fn map_nikon_error(err: &NikonError, capture_timeout: Duration) -> CameraError {
    match err {
        NikonError::Session(session) => map_session_error(session),
        NikonError::CaptureUnsupported => CameraError::StillUnsupported,
        NikonError::CaptureRefused { operation, code } => CameraError::StillRefused {
            operation,
            code: *code,
        },
        NikonError::CaptureTimeout => CameraError::StillTimeout {
            waited: capture_timeout,
        },
        NikonError::LiveViewNotReady => CameraError::Timeout,
        NikonError::Codec(_)
        | NikonError::Unsupported
        | NikonError::IdentityUnverified
        | NikonError::LiveViewProhibited { .. }
        | NikonError::InvalidFrame(_)
        | NikonError::EventStreamMalformed(_)
        | NikonError::InvalidStill { .. } => CameraError::Protocol("Nikon PTP protocol error"),
    }
}

fn map_fujifilm_error(err: &FujifilmError) -> CameraError {
    match err {
        FujifilmError::Session(session) => map_session_error(session),
        FujifilmError::CaptureUnsupported => CameraError::StillUnsupported,
        FujifilmError::CaptureRefused { operation, code } => CameraError::StillRefused {
            operation,
            code: *code,
        },
        FujifilmError::CaptureTimeout { timeout } => CameraError::StillTimeout { waited: *timeout },
        FujifilmError::LiveViewNotReady => CameraError::Timeout,
        FujifilmError::Codec(_)
        | FujifilmError::PropParse(_)
        | FujifilmError::Unsupported
        | FujifilmError::IdentityUnverified
        | FujifilmError::InvalidFrame(_) => CameraError::Protocol("Fujifilm PTP protocol error"),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::canon::sim::{SimCanonConfig, SimCanonSession};
    use crate::fujifilm::sim::{SimFujifilmConfig, SimFujifilmSession};
    use crate::nikon::sim::{SimNikonConfig, SimNikonSession};
    use crate::ptp::CodecError;
    use crate::ptp::session::{Event, Outcome};
    use crate::supervisor::actor::Supervisor;
    use crate::supervisor::testing::jpeg;
    use crate::transport::sim::sony::{SonySimConfig, sony_camera};
    use crate::transport::sim::{Fault, SimCamera};
    use crate::transport::usb::bus::fakes::FakeBus;

    trait SimControl: PtpSession {
        fn attach_clock(self, cfg: SessionConfig, clock: fn() -> Instant) -> Self;
    }

    impl SimControl for Session<SimCamera> {
        fn attach_clock(self, cfg: SessionConfig, clock: fn() -> Instant) -> Self {
            Self::new(self.into_transport(), cfg).with_clock(clock)
        }
    }

    impl SimControl for SimCanonSession {
        fn attach_clock(self, _cfg: SessionConfig, clock: fn() -> Instant) -> Self {
            self.with_clock(clock)
        }
    }

    impl SimControl for SimNikonSession {
        fn attach_clock(self, _cfg: SessionConfig, clock: fn() -> Instant) -> Self {
            self.with_clock(clock)
        }
    }

    impl SimControl for SimFujifilmSession {
        fn attach_clock(self, _cfg: SessionConfig, clock: fn() -> Instant) -> Self {
            self.with_clock(clock)
        }
    }

    enum AnySimSession {
        Sony(Session<SimCamera>),
        Canon(SimCanonSession),
        Nikon(SimNikonSession),
        Fujifilm(SimFujifilmSession),
    }

    impl PtpSession for AnySimSession {
        fn now(&self) -> Instant {
            match self {
                Self::Sony(s) => s.now(),
                Self::Canon(s) => s.now(),
                Self::Nikon(s) => s.now(),
                Self::Fujifilm(s) => s.now(),
            }
        }

        fn is_open(&self) -> bool {
            match self {
                Self::Sony(s) => s.is_open(),
                Self::Canon(s) => s.is_open(),
                Self::Nikon(s) => s.is_open(),
                Self::Fujifilm(s) => s.is_open(),
            }
        }

        async fn open(&mut self) -> Result<(), SessionError> {
            match self {
                Self::Sony(s) => s.open().await,
                Self::Canon(s) => s.open().await,
                Self::Nikon(s) => s.open().await,
                Self::Fujifilm(s) => s.open().await,
            }
        }

        async fn close(&mut self) -> Result<(), SessionError> {
            match self {
                Self::Sony(s) => s.close().await,
                Self::Canon(s) => s.close().await,
                Self::Nikon(s) => s.close().await,
                Self::Fujifilm(s) => s.close().await,
            }
        }

        async fn transaction(
            &mut self, operation: u16, params: &[u32], data_out: Option<&[u8]>,
        ) -> Result<Outcome, SessionError> {
            match self {
                Self::Sony(s) => s.transaction(operation, params, data_out).await,
                Self::Canon(s) => s.transaction(operation, params, data_out).await,
                Self::Nikon(s) => s.transaction(operation, params, data_out).await,
                Self::Fujifilm(s) => s.transaction(operation, params, data_out).await,
            }
        }

        async fn receive_bounded(
            &mut self, operation: u16, params: &[u32], max_bytes: usize,
        ) -> Result<Outcome, SessionError> {
            match self {
                Self::Sony(s) => s.receive_bounded(operation, params, max_bytes).await,
                Self::Canon(s) => s.receive_bounded(operation, params, max_bytes).await,
                Self::Nikon(s) => s.receive_bounded(operation, params, max_bytes).await,
                Self::Fujifilm(s) => s.receive_bounded(operation, params, max_bytes).await,
            }
        }

        async fn transaction_within(
            &mut self, limit: Duration, operation: u16, params: &[u32], data_out: Option<&[u8]>,
        ) -> Result<Outcome, SessionError> {
            match self {
                Self::Sony(s) => {
                    s.transaction_within(limit, operation, params, data_out)
                        .await
                }
                Self::Canon(s) => {
                    s.transaction_within(limit, operation, params, data_out)
                        .await
                }
                Self::Nikon(s) => {
                    s.transaction_within(limit, operation, params, data_out)
                        .await
                }
                Self::Fujifilm(s) => {
                    s.transaction_within(limit, operation, params, data_out)
                        .await
                }
            }
        }

        async fn get_device_info(&mut self) -> Result<Vec<u8>, SessionError> {
            match self {
                Self::Sony(s) => s.get_device_info().await,
                Self::Canon(s) => s.get_device_info().await,
                Self::Nikon(s) => s.get_device_info().await,
                Self::Fujifilm(s) => s.get_device_info().await,
            }
        }

        async fn poll_event(&mut self) -> Result<Option<Event>, SessionError> {
            match self {
                Self::Sony(s) => s.poll_event().await,
                Self::Canon(s) => s.poll_event().await,
                Self::Nikon(s) => s.poll_event().await,
                Self::Fujifilm(s) => s.poll_event().await,
            }
        }

        async fn poll_event_within(
            &mut self, timeout: Duration,
        ) -> Result<Option<Event>, SessionError> {
            match self {
                Self::Sony(s) => s.poll_event_within(timeout).await,
                Self::Canon(s) => s.poll_event_within(timeout).await,
                Self::Nikon(s) => s.poll_event_within(timeout).await,
                Self::Fujifilm(s) => s.poll_event_within(timeout).await,
            }
        }
    }

    impl SimControl for AnySimSession {
        fn attach_clock(self, cfg: SessionConfig, clock: fn() -> Instant) -> Self {
            match self {
                Self::Sony(s) => Self::Sony(s.attach_clock(cfg, clock)),
                Self::Canon(s) => Self::Canon(s.attach_clock(cfg, clock)),
                Self::Nikon(s) => Self::Nikon(s.attach_clock(cfg, clock)),
                Self::Fujifilm(s) => Self::Fujifilm(s.attach_clock(cfg, clock)),
            }
        }
    }

    struct TestHandle<S>(Option<S>);

    type TestStep<S> = Result<Option<(UsbVendor, TestHandle<S>)>, OpenError>;

    struct TestVendorFactory<S> {
        steps: VecDeque<TestStep<S>>,
        released: Arc<Mutex<Vec<S>>>,
    }

    impl<S> TestVendorFactory<S> {
        fn new(items: Vec<(UsbVendor, S)>) -> Self {
            Self {
                steps: items
                    .into_iter()
                    .map(|(vendor, s)| Ok(Some((vendor, TestHandle(Some(s))))))
                    .collect(),
                released: Arc::default(),
            }
        }
    }

    impl<S: SimControl> VendorFactory for TestVendorFactory<S> {
        type Camera = TestHandle<S>;
        type Session = S;

        fn connect(
            &mut self,
        ) -> impl Future<Output = Result<Option<(UsbVendor, Self::Camera)>, OpenError>> + Send
        {
            std::future::ready(self.steps.pop_front().unwrap_or(Ok(None)))
        }

        fn session(
            &self, mut camera: Self::Camera, cfg: SessionConfig, clock: fn() -> Instant,
        ) -> Self::Session {
            camera.0.take().unwrap().attach_clock(cfg, clock)
        }

        fn recover(&self, session: Self::Session) -> Self::Camera {
            TestHandle(Some(session))
        }

        fn release(&mut self, mut camera: Self::Camera) {
            self.released.lock().unwrap().extend(camera.0.take());
        }

        fn pause(&self, delay: Duration) -> impl Future<Output = ()> + Send {
            tokio::time::sleep(delay)
        }

        fn refusal_delay(&self) -> Option<Duration> {
            Some(Duration::from_millis(25))
        }
    }

    fn fast_source<S: SimControl>(
        items: Vec<(UsbVendor, S)>,
    ) -> UsbPtpSource<TestVendorFactory<S>> {
        UsbPtpSource::with_configs(
            TestVendorFactory::new(items),
            SonyConfig {
                poll_interval: Duration::ZERO,
                live_view_ready_timeout: Duration::from_millis(50),
                live_view_timeout: Duration::from_millis(50),
                ..SonyConfig::default()
            },
            CanonConfig::new(Duration::ZERO, Duration::from_millis(50))
                .with_capture_timeout(Duration::from_millis(50)),
            NikonConfig::new(
                Duration::ZERO,
                Duration::from_millis(50),
                Duration::from_millis(50),
            ),
            FujifilmConfig::new(
                Duration::ZERO,
                Duration::from_millis(50),
                Duration::from_millis(50),
            ),
            SessionConfig::default(),
        )
    }

    struct ExerciseBody;

    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, (ProbeSummary, FramePayload, StillObject)>
        for ExerciseBody
    {
        async fn run(
            self, session: &mut UsbPtpSession<S>,
        ) -> Result<(ProbeSummary, FramePayload, StillObject), CameraError> {
            let _ = session.control_capabilities();
            let _ = session.sony_capabilities();
            let _ = session.telemetry();
            let _ = session.imaging_options().await.unwrap();
            let _ = session.imaging_settings().await.unwrap();
            let _ = session
                .set_imaging_settings(&ImagingSettings::default(), false)
                .await
                .unwrap();
            let _ = session.imaging_status().await.unwrap();
            session.wait_ready().await.unwrap();
            let _ = session.telemetry();
            let frame = session.next_frame().await.unwrap();
            let still = session.capture_still().await.unwrap();
            assert!(!session.poll_events().await.unwrap());
            Ok((session.probe_summary(), frame, still))
        }
    }

    fn verify_all_vendor_teardown(released: &[AnySimSession]) {
        assert_eq!(released.len(), 4);
        for session in released {
            match session {
                AnySimSession::Sony(s) => assert!(!s.is_open()),
                AnySimSession::Canon(s) => {
                    assert!(!s.is_open());
                    assert_eq!(s.close_count(), 1);
                    assert_eq!(s.evf_output(), canon::evf_output::OFF);
                    assert_eq!(s.event_mode(), 0);
                }
                AnySimSession::Nikon(s) => {
                    assert!(!s.is_open());
                    assert_eq!(s.close_count(), 1);
                    assert!(!s.live_view_active());
                    assert_eq!(s.camera_mode(), 0);
                }
                AnySimSession::Fujifilm(s) => {
                    assert!(!s.is_open());
                    assert_eq!(s.close_count(), 1);
                    assert_eq!(s.usb_mode(), Some(fujifilm::usb_mode::CAMERA));
                    assert_eq!(s.tether_mode(), Some(fujifilm::tether_mode::OFF));
                }
            }
        }
    }

    #[tokio::test]
    async fn usb_ptp_source_runs_all_four_vendors_with_live_view_telemetry_still_and_teardown() {
        let lv = jpeg(32, 32);
        let still = jpeg(64, 48);
        let mut source = fast_source(vec![
            (
                UsbVendor::Sony,
                AnySimSession::Sony(Session::new(
                    sony_camera(SonySimConfig {
                        max_version: 300,
                        warmup_reads: 0,
                        live_view_jpeg: lv.clone(),
                        still: still.clone(),
                        ..SonySimConfig::default()
                    }),
                    SessionConfig::default(),
                )),
            ),
            (
                UsbVendor::Canon,
                AnySimSession::Canon(SimCanonSession::new(SimCanonConfig {
                    live_view_jpeg: lv.clone(),
                    still_bytes: still.clone(),
                    battery_level: Some(canon::battery::THREE_QUARTERS),
                    ..SimCanonConfig::default()
                })),
            ),
            (
                UsbVendor::Nikon,
                AnySimSession::Nikon(SimNikonSession::new(SimNikonConfig {
                    live_view_jpeg: lv.clone(),
                    still_bytes: still.clone(),
                    battery_level: Some(88),
                    ..SimNikonConfig::default()
                })),
            ),
            (
                UsbVendor::Fujifilm,
                AnySimSession::Fujifilm(SimFujifilmSession::new(SimFujifilmConfig {
                    live_view_jpeg: lv,
                    still_image: still.clone(),
                    battery_level: Some((crate::ptp::DataType::UInt8, 65)),
                    ..SimFujifilmConfig::default()
                })),
            ),
        ]);
        assert_eq!(source.refusal_delay(), Some(Duration::from_millis(25)));
        let released = Arc::clone(&source.factory.released);

        for (expected_label, expected_battery) in [
            ("V300", Some(80)),
            ("Canon EOS", Some(75)),
            ("Nikon PTP", Some(88)),
            ("Fujifilm PTP", Some(65)),
        ] {
            let cam = source.connect().await.unwrap().unwrap();
            let (cam, res) = source.run_session(cam, Instant::now, ExerciseBody).await;
            let (summary, frame, captured) = res.unwrap();
            assert_eq!(summary.protocol_label, expected_label);
            assert!(summary.capabilities.live_view);
            assert!(summary.capabilities.still_capture);
            assert_eq!(summary.battery.and_then(|b| b.percent), expected_battery);
            assert!(matches!(frame, FramePayload::Jpeg { .. }));
            assert_eq!(captured.data, still);
            source.release(cam);
        }
        verify_all_vendor_teardown(&released.lock().unwrap());
    }

    #[tokio::test]
    async fn any_sim_session_delegates_every_ptp_method() {
        let mut sessions = [
            AnySimSession::Sony(Session::new(
                sony_camera(SonySimConfig::default()),
                SessionConfig::default(),
            )),
            AnySimSession::Canon(SimCanonSession::new(SimCanonConfig::default())),
            AnySimSession::Nikon(SimNikonSession::new(SimNikonConfig::default())),
            AnySimSession::Fujifilm(SimFujifilmSession::new(SimFujifilmConfig::default())),
        ];
        for session in &mut sessions {
            let _ = session.now();
            assert!(!session.is_open());
            session.open().await.unwrap();
            assert!(session.is_open());
            assert_ne!(session.get_device_info().await.unwrap(), [] as [u8; 0]);
            let _ = session.transaction(0x1001, &[], None).await;
            let _ = session.receive_bounded(0x1001, &[], 1024).await;
            let _ = session
                .transaction_within(Duration::from_millis(10), 0x1001, &[], None)
                .await;
            assert!(session.poll_event().await.unwrap().is_none());
            assert!(
                session
                    .poll_event_within(Duration::ZERO)
                    .await
                    .unwrap()
                    .is_none()
            );
            session.close().await.unwrap();
        }
    }

    async fn check_supervisor_snapshot<S: SimControl + 'static>(
        vendor: UsbVendor, sim: S, expected_lv: &[u8],
    ) {
        let source = fast_source(vec![(vendor, sim)]);
        let (supervisor, control) =
            Supervisor::from_source(source, Duration::from_millis(20)).unwrap();
        let task = tokio::spawn(supervisor.run());

        while !matches!(
            control.status(),
            crate::supervisor::CameraStatus::Ready { .. }
        ) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        let snap = {
            let ctrl = control.clone();
            tokio::task::spawn_blocking(move || {
                use crate::onvif::service::SnapshotSource;
                ctrl.snapshot("main")
            })
            .await
            .unwrap()
            .unwrap()
        };
        assert_eq!(snap, expected_lv);

        control.shutdown();
        let source = task.await.unwrap();
        source.pause(Duration::ZERO).await;
    }

    #[tokio::test]
    async fn supervisor_serves_snapshots_and_telemetry_for_canon_nikon_and_fujifilm() {
        let lv = jpeg(16, 16);
        let still = jpeg(32, 24);
        check_supervisor_snapshot(
            UsbVendor::Canon,
            SimCanonSession::new(SimCanonConfig {
                live_view_jpeg: lv.clone(),
                still_bytes: still.clone(),
                ..SimCanonConfig::default()
            }),
            &lv,
        )
        .await;
        check_supervisor_snapshot(
            UsbVendor::Nikon,
            SimNikonSession::new(SimNikonConfig {
                live_view_jpeg: lv.clone(),
                still_bytes: still.clone(),
                battery_level: Some(90),
                ..SimNikonConfig::default()
            }),
            &lv,
        )
        .await;
        check_supervisor_snapshot(
            UsbVendor::Fujifilm,
            SimFujifilmSession::new(SimFujifilmConfig {
                live_view_jpeg: lv.clone(),
                still_image: still,
                battery_level: Some((crate::ptp::DataType::UInt8, 77)),
                ..SimFujifilmConfig::default()
            }),
            &lv,
        )
        .await;
    }

    struct ErrBody;
    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, ()> for ErrBody {
        async fn run(self, session: &mut UsbPtpSession<S>) -> Result<(), CameraError> {
            let _ = session.next_frame().await.unwrap();
            Err(CameraError::StillUnsupported)
        }
    }

    struct CloseErrorBody;
    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, ()> for CloseErrorBody {
        async fn run(self, session: &mut UsbPtpSession<S>) -> Result<(), CameraError> {
            let _ = session.next_frame().await.unwrap();
            Ok(())
        }
    }

    struct WaitReadyOnly;
    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, ()> for WaitReadyOnly {
        async fn run(self, session: &mut UsbPtpSession<S>) -> Result<(), CameraError> {
            session.wait_ready().await
        }
    }

    struct CaptureUnsupportedBody;
    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, ()> for CaptureUnsupportedBody {
        async fn run(self, session: &mut UsbPtpSession<S>) -> Result<(), CameraError> {
            assert!(!session.capabilities().still_capture);
            assert!(!session.capabilities().telemetry);
            assert_eq!(
                session.capture_still().await.unwrap_err().to_string(),
                CameraError::StillUnsupported.to_string()
            );
            Ok(())
        }
    }

    struct NextFrameErrBody;
    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, ()> for NextFrameErrBody {
        async fn run(self, session: &mut UsbPtpSession<S>) -> Result<(), CameraError> {
            session.next_frame().await.map(|_| ())
        }
    }

    struct CaptureStillErrBody;
    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, ()> for CaptureStillErrBody {
        async fn run(self, session: &mut UsbPtpSession<S>) -> Result<(), CameraError> {
            session.capture_still().await.map(|_| ())
        }
    }

    struct PollEventsErrBody;
    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, ()> for PollEventsErrBody {
        async fn run(self, session: &mut UsbPtpSession<S>) -> Result<(), CameraError> {
            session.poll_events().await.map(|_| ())
        }
    }

    struct NextFrameThenPollErrBody;
    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, ()> for NextFrameThenPollErrBody {
        async fn run(self, session: &mut UsbPtpSession<S>) -> Result<(), CameraError> {
            let _ = session.next_frame().await.unwrap();
            session.poll_events().await.map(|_| ())
        }
    }

    struct CapabilitiesFalseBody;
    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, ()> for CapabilitiesFalseBody {
        fn run(
            self, session: &mut UsbPtpSession<S>,
        ) -> impl Future<Output = Result<(), CameraError>> + Send {
            assert!(!session.capabilities().telemetry);
            std::future::ready(Ok(()))
        }
    }

    async fn check_handshake_failure<S: SimControl>(vendor: UsbVendor, sim: S) {
        let mut source = fast_source(vec![(vendor, sim)]);
        let cam = source.connect().await.unwrap().unwrap();
        let (cam, res) = source.run_session(cam, Instant::now, ErrBody).await;
        assert!(matches!(res, Err(CameraError::Protocol(_))));
        source.release(cam);
    }

    #[tokio::test]
    async fn vendor_source_propagates_handshake_and_body_close_precedence() {
        // 1. Handshake failure (wrong namespace) aborts before body and closes cleanly.
        let mut bad_canon = SimCanonConfig::default();
        bad_canon.device_info.vendor_extension_id = 1;
        check_handshake_failure(UsbVendor::Canon, SimCanonSession::new(bad_canon)).await;

        let mut bad_nikon = SimNikonConfig::default();
        bad_nikon.device_info.vendor_extension_id = 1;
        check_handshake_failure(UsbVendor::Nikon, SimNikonSession::new(bad_nikon)).await;

        let mut bad_fuji = SimFujifilmConfig::default();
        bad_fuji.device_info.vendor_extension_id = 1;
        check_handshake_failure(UsbVendor::Fujifilm, SimFujifilmSession::new(bad_fuji)).await;

        // 2. Body error wins over close error; Ok body surfaces close error.
        let canon_close_fail = SimCanonConfig {
            close_failure: Some(SessionError::Transport(TransportError::Timeout)),
            ..SimCanonConfig::default()
        };
        let mut source = fast_source(vec![
            (
                UsbVendor::Canon,
                SimCanonSession::new(canon_close_fail.clone()),
            ),
            (UsbVendor::Canon, SimCanonSession::new(canon_close_fail)),
        ]);
        let cam1 = source.connect().await.unwrap().unwrap();
        let (cam1, res1) = source.run_session(cam1, Instant::now, ErrBody).await;
        assert!(matches!(res1, Err(CameraError::StillUnsupported)));
        source.release(cam1);
        let cam2 = source.connect().await.unwrap().unwrap();
        let (cam2, res2) = source.run_session(cam2, Instant::now, CloseErrorBody).await;
        assert!(matches!(res2, Err(CameraError::Timeout)));
        source.release(cam2);

        // 3. Sony open failure, handshake failure, wait_ready failure, and close failure.
        let mut open_fail = sony_camera(SonySimConfig::default());
        open_fail.inject(crate::transport::Endpoint::BulkOut, 0, Fault::Disconnect);
        let bad_sony = sony_camera(SonySimConfig {
            advertise_sdio: false,
            ..SonySimConfig::default()
        });
        let baseline = sony_camera(SonySimConfig {
            warmup_reads: 0,
            ..SonySimConfig::default()
        });
        let mut baseline_src = fast_source(vec![(
            UsbVendor::Sony,
            Session::new(baseline, SessionConfig::default()),
        )]);
        let bcam = baseline_src.connect().await.unwrap().unwrap();
        let (bcam, bres) = baseline_src
            .run_session(bcam, Instant::now, WaitReadyOnly)
            .await;
        bres.unwrap();
        let close_out_idx = bcam
            .into_inner()
            .0
            .unwrap()
            .into_transport()
            .bulk_out_transfers()
            .len()
            .saturating_sub(1);

        let mut close_fail_sony = sony_camera(SonySimConfig {
            warmup_reads: 0,
            ..SonySimConfig::default()
        });
        close_fail_sony.inject(
            crate::transport::Endpoint::BulkOut,
            close_out_idx,
            Fault::Disconnect,
        );
        let wait_fail_sony = sony_camera(SonySimConfig {
            warmup_reads: 100,
            ..SonySimConfig::default()
        });

        let mut source = fast_source(vec![
            (
                UsbVendor::Sony,
                Session::new(open_fail, SessionConfig::default()),
            ),
            (
                UsbVendor::Sony,
                Session::new(bad_sony, SessionConfig::default()),
            ),
            (
                UsbVendor::Sony,
                Session::new(wait_fail_sony, SessionConfig::default()),
            ),
            (
                UsbVendor::Sony,
                Session::new(close_fail_sony, SessionConfig::default()),
            ),
        ]);
        for _ in 0..4 {
            let cam = source.connect().await.unwrap().unwrap();
            let (cam, res) = source.run_session(cam, Instant::now, WaitReadyOnly).await;
            assert!(res.is_err());
            source.release(cam);
        }
    }

    async fn run_expect_err<S: SimControl, B: SessionBody<UsbPtpSession<S>, ()>>(
        vendor: UsbVendor, sim: S, body: B,
    ) -> CameraError {
        let mut source = fast_source(vec![(vendor, sim)]);
        let cam = source.connect().await.unwrap().unwrap();
        let (cam, res) = source.run_session(cam, Instant::now, body).await;
        source.release(cam);
        res.unwrap_err()
    }

    #[tokio::test]
    async fn vendor_source_handles_missing_capture_and_battery_capabilities() {
        // 1. Canon without capture ops or battery property reports still_capture=false, telemetry=false.
        let mut no_cap_canon = SimCanonConfig {
            battery_level: None,
            ..SimCanonConfig::default()
        };
        no_cap_canon
            .device_info
            .operations_supported
            .retain(|c| c.0 != canon::op::GET_OBJECT);
        no_cap_canon
            .device_info
            .device_properties_supported
            .retain(|p| *p != canon::prop::BATTERY_LEVEL);
        let mut source = fast_source(vec![(UsbVendor::Canon, SimCanonSession::new(no_cap_canon))]);
        let cam = source.connect().await.unwrap().unwrap();
        let (cam, res) = source
            .run_session(cam, Instant::now, CaptureUnsupportedBody)
            .await;
        res.unwrap();
        source.release(cam);

        // 2. Nikon and Fujifilm without BATTERY_LEVEL exercise the `|| battery.is_some()` false arm.
        let mut no_batt_nikon = SimNikonConfig {
            battery_level: None,
            ..SimNikonConfig::default()
        };
        no_batt_nikon
            .device_info
            .device_properties_supported
            .retain(|p| *p != nikon::prop::BATTERY_LEVEL);
        let mut src_n = fast_source(vec![(
            UsbVendor::Nikon,
            SimNikonSession::new(no_batt_nikon),
        )]);
        let cam = src_n.connect().await.unwrap().unwrap();
        let (cam, res) = src_n
            .run_session(cam, Instant::now, CapabilitiesFalseBody)
            .await;
        res.unwrap();
        src_n.release(cam);

        let mut no_batt_fuji = SimFujifilmConfig {
            battery_level: None,
            ..SimFujifilmConfig::default()
        };
        no_batt_fuji
            .device_info
            .device_properties_supported
            .retain(|p| *p != fujifilm::prop::BATTERY_LEVEL);
        let mut src_f = fast_source(vec![(
            UsbVendor::Fujifilm,
            SimFujifilmSession::new(no_batt_fuji),
        )]);
        let cam = src_f.connect().await.unwrap().unwrap();
        let (cam, res) = src_f
            .run_session(cam, Instant::now, CapabilitiesFalseBody)
            .await;
        res.unwrap();
        src_f.release(cam);
    }

    #[tokio::test]
    async fn vendor_source_propagates_canon_command_errors() {
        assert!(matches!(
            run_expect_err(
                UsbVendor::Canon,
                SimCanonSession::new(SimCanonConfig {
                    live_view_raw: Some(vec![1, 2, 3]),
                    ..SimCanonConfig::default()
                }),
                NextFrameErrBody,
            )
            .await,
            CameraError::Protocol(_)
        ));
        assert!(matches!(
            run_expect_err(
                UsbVendor::Canon,
                SimCanonSession::new(SimCanonConfig {
                    fail_operation: Some((
                        canon::op::GET_OBJECT,
                        SessionError::Transport(TransportError::Timeout),
                    )),
                    ..SimCanonConfig::default()
                }),
                CaptureStillErrBody,
            )
            .await,
            CameraError::Timeout
        ));
        assert!(matches!(
            run_expect_err(
                UsbVendor::Canon,
                SimCanonSession::new(SimCanonConfig {
                    fail_nth: Some((
                        canon::op::GET_EVENT_DATA,
                        3,
                        SessionError::Transport(TransportError::Timeout),
                    )),
                    ..SimCanonConfig::default()
                }),
                PollEventsErrBody,
            )
            .await,
            CameraError::Timeout
        ));
    }

    #[tokio::test]
    async fn vendor_source_propagates_nikon_command_errors() {
        assert!(matches!(
            run_expect_err(
                UsbVendor::Nikon,
                SimNikonSession::new(SimNikonConfig {
                    fail_operation: Some((
                        nikon::op::GET_LIVE_VIEW_IMG,
                        SessionError::Transport(TransportError::Timeout),
                    )),
                    ..SimNikonConfig::default()
                }),
                NextFrameErrBody,
            )
            .await,
            CameraError::Timeout
        ));
        assert!(matches!(
            run_expect_err(
                UsbVendor::Nikon,
                SimNikonSession::new(SimNikonConfig {
                    fail_operation: Some((
                        nikon::op::INITIATE_CAPTURE_REC_IN_SDRAM,
                        SessionError::Transport(TransportError::Timeout),
                    )),
                    ..SimNikonConfig::default()
                }),
                CaptureStillErrBody,
            )
            .await,
            CameraError::Timeout
        ));
        assert!(matches!(
            run_expect_err(
                UsbVendor::Nikon,
                SimNikonSession::new(SimNikonConfig {
                    fail_nth: Some((nikon::op::GET_DEVICE_PROP_VALUE, 3, SessionError::NotOpen)),
                    ..SimNikonConfig::default()
                }),
                PollEventsErrBody,
            )
            .await,
            CameraError::Protocol(_)
        ));
        assert!(matches!(
            run_expect_err(
                UsbVendor::Nikon,
                SimNikonSession::new(SimNikonConfig {
                    fail_operation: Some((
                        nikon::op::GET_EVENT,
                        SessionError::Transport(TransportError::Disconnected),
                    )),
                    ..SimNikonConfig::default()
                }),
                PollEventsErrBody,
            )
            .await,
            CameraError::Disconnected
        ));
    }

    #[tokio::test]
    async fn vendor_source_propagates_fujifilm_command_errors() {
        assert!(matches!(
            run_expect_err(
                UsbVendor::Fujifilm,
                SimFujifilmSession::new(SimFujifilmConfig {
                    fail_operation: Some((
                        fujifilm::op::GET_THUMB,
                        SessionError::Transport(TransportError::Timeout),
                    )),
                    ..SimFujifilmConfig::default()
                }),
                NextFrameErrBody,
            )
            .await,
            CameraError::Timeout
        ));
        assert!(matches!(
            run_expect_err(
                UsbVendor::Fujifilm,
                SimFujifilmSession::new(SimFujifilmConfig {
                    fail_operation: Some((
                        fujifilm::op::INITIATE_CAPTURE,
                        SessionError::Transport(TransportError::Timeout),
                    )),
                    ..SimFujifilmConfig::default()
                }),
                CaptureStillErrBody,
            )
            .await,
            CameraError::Timeout
        ));
        let mut fuji_poll_fail = SimFujifilmSession::new(SimFujifilmConfig {
            fail_nth: Some((
                fujifilm::op::GET_DEVICE_PROP_VALUE,
                3,
                SessionError::NotOpen,
            )),
            ..SimFujifilmConfig::default()
        });
        fuji_poll_fail.push_event(crate::ptp::session::Event {
            code: crate::ptp::EventCode::DEVICE_PROP_CHANGED.code(),
            transaction_id: 1,
            params: vec![u32::from(fujifilm::prop::BATTERY_LEVEL.0)],
        });
        fuji_poll_fail.hold_events_until_live_view();
        assert!(matches!(
            run_expect_err(
                UsbVendor::Fujifilm,
                fuji_poll_fail,
                NextFrameThenPollErrBody
            )
            .await,
            CameraError::Protocol(_)
        ));
    }

    struct BridgedBody {
        fail: bool,
    }

    impl SessionBody<UsbPtpSession<SimCanonSession>, ()> for BridgedBody {
        fn run(
            self, _session: &mut UsbPtpSession<SimCanonSession>,
        ) -> impl Future<Output = Result<(), CameraError>> + Send {
            std::future::ready(if self.fail {
                Err(CameraError::Timeout)
            } else {
                Ok(())
            })
        }
    }

    fn bridged_init() -> InitialState {
        InitialState {
            protocol_label: "Canon EOS",
            capabilities: SourceCapabilities::default(),
            dynamic: DynamicState::default(),
            sony_capabilities: None,
        }
    }

    #[tokio::test]
    async fn run_bridged_body_covers_all_four_completion_paths() {
        // 1. Actor returns Ok(()) without sending InitialState -> Disconnected.
        let (ready_tx, ready_rx) = oneshot::channel();
        let (cmd_tx, _cmd_rx) = mpsc::channel(1);
        let (_sim, res) = run_bridged_body::<SimCanonSession, (), BridgedBody>(
            Box::pin(async move {
                drop(ready_tx);
                (SimCanonSession::new(SimCanonConfig::default()), Ok(()))
            }),
            ready_rx,
            cmd_tx,
            BridgedBody { fail: false },
        )
        .await;
        assert!(matches!(res, Err(CameraError::Disconnected)));

        // 2. Actor drops ready_tx and yields twice (ready_rx=None polled) before returning Err.
        let (ready_tx, ready_rx) = oneshot::channel();
        let (cmd_tx, _cmd_rx) = mpsc::channel(1);
        let (_sim, res) = run_bridged_body::<SimCanonSession, (), BridgedBody>(
            Box::pin(async move {
                drop(ready_tx);
                tokio::task::yield_now().await;
                tokio::task::yield_now().await;
                (
                    SimCanonSession::new(SimCanonConfig::default()),
                    Err(CameraError::Timeout),
                )
            }),
            ready_rx,
            cmd_tx,
            BridgedBody { fail: false },
        )
        .await;
        assert!(matches!(res, Err(CameraError::Timeout)));

        // 3 & 4. Actor sends InitialState and finishes Ok(()) with Ok and Err body outcomes.
        for fail in [false, true] {
            let (ready_tx, ready_rx) = oneshot::channel();
            let (cmd_tx, mut cmd_rx) = mpsc::channel(1);
            let (_sim, res) = run_bridged_body::<SimCanonSession, (), BridgedBody>(
                Box::pin(async move {
                    let _ = ready_tx.send(bridged_init());
                    let _ = cmd_rx.recv().await;
                    (SimCanonSession::new(SimCanonConfig::default()), Ok(()))
                }),
                ready_rx,
                cmd_tx,
                BridgedBody { fail },
            )
            .await;
            assert_eq!(res.is_err(), fail);
        }
    }

    #[tokio::test]
    async fn bridge_and_bus_factory_edge_cases_are_covered() {
        // 1. Disconnected BridgeSession / UsbPtpSession returns Disconnected for every async call,
        //    including NextFrame send Err + recv Err alongside happy-path Ok.
        let (cmd_tx, cmd_rx) = mpsc::channel(1);
        drop(cmd_rx);
        let mut disconnected = UsbPtpSession::<AnySimSession> {
            bridge: BridgeSession::new(bridged_init(), cmd_tx),
            _session: PhantomData,
        };
        assert!(matches!(
            disconnected.next_frame().await,
            Err(CameraError::Disconnected)
        ));
        assert!(matches!(
            disconnected.wait_ready().await,
            Err(CameraError::Disconnected)
        ));
        assert!(matches!(
            disconnected.poll_events().await,
            Err(CameraError::Disconnected)
        ));
        assert!(matches!(
            disconnected
                .set_imaging_settings(&ImagingSettings::default(), false)
                .await,
            Err(CameraError::Disconnected)
        ));

        let (cmd_tx, mut cmd_rx) = mpsc::channel(1);
        let bridge = BridgeSession::new(bridged_init(), cmd_tx);
        let dropper = tokio::spawn(async move {
            let _ = cmd_rx.recv().await;
        });
        assert!(matches!(
            bridge.call(VendorCmd::NextFrame).await,
            Err(CameraError::Disconnected)
        ));
        dropper.await.unwrap();

        // 2. UsbPtpSource::new(FakeBus, filter) exercises UsbBusFactory::connect/session/recover/refusal_delay.
        let bus = FakeBus::with_camera(0x0c34);
        let mut usb_src = UsbPtpSource::new(bus, UsbFilter::default());
        assert_eq!(usb_src.refusal_delay(), None);
        let cam = usb_src.connect().await.unwrap().unwrap();
        assert_eq!(cam.vendor(), UsbVendor::Sony);
        let inner = cam.into_inner();
        let ptp = usb_src
            .factory
            .session(inner, SessionConfig::default(), Instant::now);
        assert_eq!(usb_src.factory.recover(ptp).bulk_max_packet_size(), 512);
        let mut empty_bus = FakeBus::with_camera(0x0c34);
        empty_bus.devices = Ok(Vec::new());
        let mut empty_src = UsbPtpSource::new(empty_bus, UsbFilter::default());
        assert!(empty_src.connect().await.unwrap().is_none());
        let _ = empty_src.into_factory();
        let mut err_bus = FakeBus::with_camera(0x0c34);
        err_bus.open_error = Some(UsbError::Busy);
        let mut err_src = UsbPtpSource::new(err_bus, UsbFilter::default());
        assert_eq!(err_src.connect().await.err(), Some(OpenError::Busy));
    }

    #[test]
    fn battery_mappers_cover_every_vendor_value() {
        assert_eq!(canon_battery(None), None);
        assert_eq!(
            canon_battery(Some(canon::battery::LOW)).unwrap().percent,
            Some(10)
        );
        assert_eq!(
            canon_battery(Some(canon::battery::QUARTER))
                .unwrap()
                .percent,
            Some(25)
        );
        assert_eq!(
            canon_battery(Some(canon::battery::HALF)).unwrap().percent,
            Some(50)
        );
        assert_eq!(
            canon_battery(Some(canon::battery::THREE_QUARTERS))
                .unwrap()
                .percent,
            Some(75)
        );
        assert_eq!(
            canon_battery(Some(canon::battery::FULL)).unwrap().percent,
            Some(100)
        );
        assert_eq!(canon_battery(Some(99)), None);

        assert_eq!(nikon_battery(None), None);
        assert_eq!(nikon_battery(Some(120)).unwrap().percent, Some(100));

        assert_eq!(fujifilm_battery(None), None);
        assert_eq!(fujifilm_battery(Some(300)), None);
        assert_eq!(fujifilm_battery(Some(42)).unwrap().percent, Some(42));
    }

    #[test]
    fn session_error_mapper_covers_every_variant() {
        assert!(matches!(
            map_session_error(&SessionError::Transport(TransportError::Disconnected)),
            CameraError::Disconnected
        ));
        assert!(matches!(
            map_session_error(&SessionError::DeadlineExceeded(Duration::ZERO)),
            CameraError::Timeout
        ));
        assert!(matches!(
            map_session_error(&SessionError::Response {
                code: crate::ptp::session::code::DEVICE_BUSY,
                params: Vec::new(),
            }),
            CameraError::Busy
        ));
        assert!(matches!(
            map_session_error(&SessionError::Transport(TransportError::Stall)),
            CameraError::Transport(_)
        ));
        assert!(matches!(
            map_session_error(&SessionError::NotOpen),
            CameraError::Protocol(_)
        ));
        #[cfg(feature = "macos-icc")]
        assert!(matches!(
            map_session_error(&SessionError::Icc(
                crate::transport::icc::IccError::Permission
            )),
            CameraError::Transport(_)
        ));
    }

    #[test]
    fn vendor_error_mappers_cover_every_variant() {
        assert!(matches!(
            map_canon_error(&CanonError::Unsupported, true),
            CameraError::StillUnsupported
        ));
        assert!(matches!(
            map_canon_error(
                &CanonError::CaptureRefused {
                    operation: "release",
                    code: 0x2019,
                },
                true,
            ),
            CameraError::StillRefused { .. }
        ));
        assert!(matches!(
            map_canon_error(
                &CanonError::CaptureTimeout {
                    timeout: Duration::from_secs(1),
                },
                true,
            ),
            CameraError::StillTimeout { .. }
        ));
        assert!(matches!(
            map_canon_error(&CanonError::LiveViewNotReady, false),
            CameraError::Timeout
        ));
        assert!(matches!(
            map_canon_error(
                &CanonError::Codec(CodecError::Truncated {
                    needed: 2,
                    available: 1,
                }),
                false,
            ),
            CameraError::Protocol(_)
        ));

        assert!(matches!(
            map_nikon_error(&NikonError::CaptureUnsupported, Duration::from_secs(1)),
            CameraError::StillUnsupported
        ));
        assert!(matches!(
            map_nikon_error(
                &NikonError::CaptureRefused {
                    operation: "capture",
                    code: 0xA002,
                },
                Duration::from_secs(1),
            ),
            CameraError::StillRefused { .. }
        ));
        assert!(matches!(
            map_nikon_error(&NikonError::CaptureTimeout, Duration::from_secs(3)),
            CameraError::StillTimeout { waited } if waited == Duration::from_secs(3)
        ));
        assert!(matches!(
            map_nikon_error(&NikonError::LiveViewNotReady, Duration::from_secs(1)),
            CameraError::Timeout
        ));
        assert!(matches!(
            map_nikon_error(&NikonError::Unsupported, Duration::from_secs(1)),
            CameraError::Protocol(_)
        ));

        assert!(matches!(
            map_fujifilm_error(&FujifilmError::CaptureUnsupported),
            CameraError::StillUnsupported
        ));
        assert!(matches!(
            map_fujifilm_error(&FujifilmError::CaptureRefused {
                operation: "capture",
                code: 0x200C,
            }),
            CameraError::StillRefused { .. }
        ));
        assert!(matches!(
            map_fujifilm_error(&FujifilmError::CaptureTimeout {
                timeout: Duration::from_secs(2),
            }),
            CameraError::StillTimeout { waited } if waited == Duration::from_secs(2)
        ));
        assert!(matches!(
            map_fujifilm_error(&FujifilmError::LiveViewNotReady),
            CameraError::Timeout
        ));
        assert!(matches!(
            map_fujifilm_error(&FujifilmError::Unsupported),
            CameraError::Protocol(_)
        ));
    }
}
