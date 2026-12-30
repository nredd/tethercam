//! The connected Sony camera: handshake, property table, events, live view.
//!
//! References:
//! - libgphoto2 `camlibs/ptp2/library.c`, `ptp.c` (Sony sections)
//! - `watsonmw/alphawire` `src/aw/aw-control.c`
//! - `docs/architecture.md`

use std::time::{Duration, Instant};

use tokio::time::sleep;

use super::battery::{Battery, UsbPowerStatus};
use super::capability::{Capabilities, Capability};
use super::error::SonyError;
use super::live_view::{MAX_RESPONSE_BYTES, extract_jpeg};
use super::property::{PropertyTable, decode_properties};
use super::protocol::{ExtDeviceInfo, Protocol};
use super::quirks::Quirks;
use super::shutter::{SilentShooting, SilentWritePlan, plan_silent_write};
use super::{event, handle, op, prop};
use crate::ptp::session::{Event, PtpSession, SessionError, code};
use crate::ptp::{DeviceInfo, DevicePropCode, OperationCode, ResponseCode, Value};
use crate::transport::TransportError;

/// Events read per [`SonyCamera::pump_events`] call, so a camera that never stops sending
/// events cannot hold the caller forever.
const MAX_EVENTS_PER_PUMP: usize = 64;

/// Tunables for [`SonyCamera`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SonyConfig {
    /// The protocol generation to request first, unless the model's [`Quirks`] name another.
    /// The camera may answer with an older one. A refused 3.00 request falls back to 2.00 once.
    pub protocol: Protocol,
    /// Attempts at `SDIOGetExtDeviceInfo`, which can answer empty right after phase 2.
    pub ext_info_attempts: u32,
    /// Time allowed to start attempts on the session's clock. An in-flight transaction may
    /// finish after this budget, bounded by the session's normal transaction timeout.
    pub ext_info_timeout: Duration,
    /// Pause between polls and retries.
    pub poll_interval: Duration,
    /// Longest wait for an event on the interrupt pipe. An idle pipe holds the poll for all of
    /// it on real hardware, so this is what every event pump costs when nothing happened.
    pub event_poll_timeout: Duration,
    /// Time allowed to start readiness polls; one normal transaction may finish afterward.
    pub live_view_ready_timeout: Duration,
    /// Time allowed to start frame attempts, before quirks; one transaction may finish afterward.
    pub live_view_timeout: Duration,
    /// Time allowed to start capture-completion checks; one transaction may finish afterward.
    pub capture_timeout: Duration,
    /// Whole-transaction deadline for a captured-image download, independent of the capture wait.
    /// Defaults to five minutes for full-resolution images on slow links.
    pub download_timeout: Duration,
}

impl Default for SonyConfig {
    /// Newest protocol first, 50 ms polls and event waits: live view gets 10 s to become ready,
    /// a frame 2.5 s to arrive, and a capture 35 s (30 s maximum exposure plus 5 s to save).
    /// Every deadline includes the time spent in transactions and event reads.
    fn default() -> Self {
        Self {
            protocol: Protocol::V300,
            ext_info_attempts: 10,
            ext_info_timeout: Duration::from_secs(5),
            poll_interval: Duration::from_millis(50),
            event_poll_timeout: Duration::from_millis(50),
            live_view_ready_timeout: Duration::from_secs(10),
            live_view_timeout: Duration::from_millis(2500),
            capture_timeout: Duration::from_secs(35),
            download_timeout: Duration::from_secs(300),
        }
    }
}

/// An event from the camera, classified.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SonyEvent {
    /// A property changed; the table was refreshed.
    PropertyChanged(DevicePropCode),
    /// An object appeared in camera memory.
    ObjectAdded {
        /// Handle to download it from.
        handle: u32,
    },
    /// Any other event, unmodified.
    Other(Event),
}

/// Owned Sony SDIO driver parameterized by any [`PtpSession`] (`&mut T` for [`SonyCamera`] or
/// owned `T` for `supervisor::SonySession`).
#[derive(Debug)]
pub(crate) struct SonyDriver<S> {
    pub(super) session: S,
    pub(super) config: SonyConfig,
    device: DeviceInfo,
    ext: ExtDeviceInfo,
    protocol: Protocol,
    pub(super) properties: PropertyTable,
    quirks: Quirks,
    silent_state_valid: bool,
}

/// A connected Sony camera. Only [`SonyCamera::run`] creates one, and it closes the session
/// when the closure returns.
#[derive(Debug)]
pub struct SonyCamera<'s, T> {
    pub(super) driver: SonyDriver<&'s mut T>,
}

impl<T: PtpSession> SonyCamera<'_, T> {
    /// Opens a session, connects, runs `body` and closes the session on every exit path.
    ///
    /// The body's error wins over a close error; a close error after a successful body is
    /// returned. Run the future to completion: cancelling it skips `CloseSession`.
    ///
    /// # Errors
    ///
    /// Any [`SonyError`] from opening, connecting, `body` or closing.
    pub async fn run<R>(
        session: &mut T, config: SonyConfig,
        body: impl AsyncFnOnce(&mut SonyCamera<'_, T>) -> Result<R, SonyError>,
    ) -> Result<R, SonyError> {
        session.open().await?;
        let result = match SonyDriver::connect(&mut *session, config).await {
            Ok(driver) => {
                let mut camera = SonyCamera { driver };
                body(&mut camera).await
            }
            Err((_, err)) => Err(err),
        };
        let closed = session.close().await;
        match result {
            Ok(value) => closed.map(|()| value).map_err(SonyError::from),
            Err(err) => Err(err),
        }
    }
}

impl<T: PtpSession> SonyCamera<'_, T> {
    /// The negotiated protocol generation.
    #[must_use]
    pub const fn protocol(&self) -> Protocol {
        self.driver.protocol()
    }

    /// The standard `DeviceInfo` the camera reported.
    #[must_use]
    pub const fn device_info(&self) -> &DeviceInfo {
        self.driver.device_info()
    }

    /// The extended device info the camera reported.
    #[must_use]
    pub const fn ext_info(&self) -> &ExtDeviceInfo {
        self.driver.ext_info()
    }

    /// The property table as of the last refresh.
    #[must_use]
    pub const fn properties(&self) -> &PropertyTable {
        self.driver.properties()
    }

    /// The model exceptions in force.
    #[must_use]
    pub const fn quirks(&self) -> Quirks {
        self.driver.quirks()
    }

    /// What the camera can do, as of the last refresh.
    #[must_use]
    pub fn capabilities(&self) -> Capabilities {
        self.driver.capabilities()
    }

    /// The battery as of the last refresh. See [`Battery`] for the warm-up caveat.
    #[must_use]
    pub fn battery(&self) -> Option<Battery> {
        self.driver.battery()
    }

    /// USB power delivery and external power state as of the last refresh.
    #[must_use]
    pub fn usb_power_status(&self) -> UsbPowerStatus {
        self.driver.usb_power_status()
    }

    /// Silent shooting / electronic shutter state as of the last refresh, or `None` when the
    /// camera exposes neither `0xD0DB` (`SILENT_MODE`) nor `0xD0DF` (`SHUTTER_TYPE`), or when
    /// cached silent-shooting state was invalidated after a failed
    /// [`SonyCamera::set_silent_shooting`] until a subsequent refresh succeeds.
    #[must_use]
    pub fn silent_shooting(&self) -> Option<SilentShooting> {
        self.driver.silent_shooting()
    }

    /// Enables or disables silent shooting using exposed `SILENT_MODE` and `SHUTTER_TYPE`.
    ///
    /// Refreshes the table before planning and after each write. Writes are not atomic: an error
    /// may leave an earlier write applied. On a write or refresh failure the cached silent-shooting
    /// state is invalidated (leaving [`SonyCamera::silent_shooting`] returning `None` while the
    /// property table stays intact) until a subsequent refresh succeeds; a later call refreshes
    /// before planning again.
    ///
    /// # Errors
    ///
    /// [`SonyError::UnknownProperty`] when neither property is exposed, [`SonyError::NotWritable`]
    /// when the property is disabled or display-only, [`SonyError::ValueNotAllowed`] when the
    /// camera's settable list forbids the value in the current mode,
    /// [`SonyError::SilentStateUnconfirmed`] when the refreshed state does not confirm the request,
    /// or a session/encoding error.
    pub async fn set_silent_shooting(&mut self, enable: bool) -> Result<(), SonyError> {
        self.driver.set_silent_shooting(enable).await
    }

    /// Re-reads every property and returns the codes that are new or changed.
    ///
    /// Every refresh is a full read: incremental reads exist only on 3.00 bodies and save
    /// little, so one code path serves both generations.
    ///
    /// # Errors
    ///
    /// [`SonyError::Session`] or [`SonyError::Codec`].
    pub async fn refresh_properties(&mut self) -> Result<Vec<DevicePropCode>, SonyError> {
        self.driver.refresh_properties().await
    }

    /// Writes a property with `SDIOSetExtDevicePropValue`.
    ///
    /// Checks against the cached table that the property is known, currently writable
    /// ([`PropertyAccess::ReadWrite`](super::PropertyAccess::ReadWrite)), and matches the
    /// property's datatype. Form-level [`SonyForm::allows_set`](super::SonyForm::allows_set)
    /// validation is performed by higher-level controls such as
    /// [`SonyCamera::set_silent_shooting`] and [`PropertyTable::host_priority_value`].
    ///
    /// The local table is not updated: the camera confirms with a property-changed event, which
    /// [`SonyCamera::pump_events`] turns into a refresh.
    ///
    /// # Errors
    ///
    /// [`SonyError::UnknownProperty`], [`SonyError::NotWritable`], [`SonyError::TypeMismatch`],
    /// or a session or encoding error.
    pub async fn set_property(
        &mut self, code: DevicePropCode, value: &Value,
    ) -> Result<(), SonyError> {
        self.driver.set_property(code, value).await
    }

    /// Sends a control value with `SDIOControlDevice`, e.g. a shutter press.
    ///
    /// # Errors
    ///
    /// [`SonyError::UnsupportedControl`] when the camera does not list `code`, or a session or
    /// encoding error.
    pub async fn control(&mut self, code: DevicePropCode, value: &Value) -> Result<(), SonyError> {
        self.driver.control(code, value).await
    }

    /// Drains pending events, classifying each. A property-changed event triggers one
    /// refresh of the property table after the drain.
    ///
    /// # Errors
    ///
    /// [`SonyError::Session`] from polling or refreshing.
    pub async fn pump_events(&mut self) -> Result<Vec<SonyEvent>, SonyError> {
        self.driver.pump_events().await
    }

    /// Polls the property table until the camera reports live view ready.
    ///
    /// # Errors
    ///
    /// [`SonyError::LiveViewUnsupported`] when the camera cannot provide live view,
    /// [`SonyError::LiveViewNotReady`] when it does not become ready in time, or a session
    /// error.
    pub async fn wait_live_view_ready(&mut self) -> Result<(), SonyError> {
        self.driver.wait_live_view_ready().await
    }

    /// Fetches one live-view frame, once, enforcing an 8 MiB response cap via
    /// [`PtpSession::receive_bounded`] when supported and falling back to an unbounded
    /// transaction validated by [`extract_jpeg`](super::extract_jpeg) otherwise.
    ///
    /// # Errors
    ///
    /// [`SonyError::LiveViewNotReady`] when the camera refuses the object, which it does until
    /// live view has started; [`SonyError::LiveView`] for a malformed or oversized object; or a
    /// session error (including [`SessionError::DataTooLarge`] when the bounded receive limit is
    /// exceeded).
    pub async fn fetch_live_view_frame(&mut self) -> Result<Vec<u8>, SonyError> {
        self.driver.fetch_live_view_frame().await
    }

    /// Fetches the next live-view JPEG, retrying while the camera is not ready.
    ///
    /// The deadline is [`SonyConfig::live_view_timeout`] plus the model's
    /// [`Quirks::extra_live_view_wait`].
    ///
    /// # Errors
    ///
    /// [`SonyError::LiveViewNotReady`] when the budget runs out, or any other error from
    /// [`SonyCamera::fetch_live_view_frame`].
    pub async fn next_live_view_frame(&mut self) -> Result<Vec<u8>, SonyError> {
        self.driver.next_live_view_frame().await
    }
}

async fn handshake<S: PtpSession>(
    session: &mut S, config: &SonyConfig,
) -> Result<(DeviceInfo, ExtDeviceInfo, Protocol, Quirks), SonyError> {
    let device = DeviceInfo::decode(&session.get_device_info().await?)?;
    if !device
        .operations_supported
        .contains(&OperationCode(op::SDIO_GET_EXT_DEVICE_INFO))
    {
        return Err(SonyError::SdioUnsupported);
    }
    let quirks = Quirks::for_model(&device.model);
    connect_phase(session, 1).await?;
    connect_phase(session, 2).await?;
    let start = quirks.start_protocol.unwrap_or(config.protocol);
    let ext = negotiate_ext_info(session, config, start).await?;
    connect_phase(session, 3).await?;
    let protocol =
        Protocol::from_version(ext.version).ok_or(SonyError::UnsupportedProtocol(ext.version))?;
    Ok((device, ext, protocol, quirks))
}

impl<S: PtpSession> SonyDriver<S> {
    /// The Sony handshake on an already-open session, returning the session on failure so the
    /// caller can close and recover it.
    pub(crate) async fn connect(
        mut session: S, config: SonyConfig,
    ) -> Result<Self, (S, SonyError)> {
        let mut driver = match handshake(&mut session, &config).await {
            Ok((device, ext, protocol, quirks)) => Self {
                session,
                config,
                device,
                ext,
                protocol,
                properties: PropertyTable::new(),
                quirks,
                silent_state_valid: false,
            },
            Err(err) => return Err((session, err)),
        };
        if let Err(err) = driver.refresh_properties().await {
            return Err((driver.session, err));
        }
        if let Some(value) = driver.properties.host_priority_value()
            && let Err(err) = driver.set_property(prop::PRIORITY_MODE, &value).await
        {
            return Err((driver.session, err));
        }
        Ok(driver)
    }

    /// Consume the driver and return the underlying [`PtpSession`] so the caller can close it.
    pub(crate) fn into_session(self) -> S {
        self.session
    }

    pub(crate) const fn protocol(&self) -> Protocol {
        self.protocol
    }

    pub(super) const fn device_info(&self) -> &DeviceInfo {
        &self.device
    }

    pub(super) const fn ext_info(&self) -> &ExtDeviceInfo {
        &self.ext
    }

    pub(crate) const fn properties(&self) -> &PropertyTable {
        &self.properties
    }

    pub(super) const fn quirks(&self) -> Quirks {
        self.quirks
    }

    pub(crate) fn capabilities(&self) -> Capabilities {
        Capabilities::detect(self.protocol, &self.device, &self.ext, &self.properties)
    }

    pub(crate) fn battery(&self) -> Option<Battery> {
        Battery::read(&self.properties)
    }

    pub(crate) fn usb_power_status(&self) -> UsbPowerStatus {
        UsbPowerStatus::read(&self.properties, self.quirks)
    }

    pub(crate) fn silent_shooting(&self) -> Option<SilentShooting> {
        if self.silent_state_valid {
            SilentShooting::read(&self.properties)
        } else {
            None
        }
    }

    async fn refresh_silent_properties(&mut self) -> Result<(), SonyError> {
        self.silent_state_valid = false;
        self.refresh_properties().await?;
        Ok(())
    }

    pub(crate) async fn set_silent_shooting(&mut self, enable: bool) -> Result<(), SonyError> {
        self.refresh_silent_properties().await?;
        for _ in 0..2 {
            match plan_silent_write(&self.properties, enable) {
                SilentWritePlan::AlreadySet => return Ok(()),
                SilentWritePlan::Write { code, value } => {
                    self.silent_state_valid = false;
                    self.set_property(code, &value).await?;
                    self.refresh_silent_properties().await?;
                    if !self
                        .properties
                        .get(code)
                        .is_some_and(|prop| prop.is_enabled() && prop.current == value)
                    {
                        return Err(SonyError::SilentStateUnconfirmed);
                    }
                }
                SilentWritePlan::NotWritable(code) => return Err(SonyError::NotWritable(code)),
                SilentWritePlan::ValueNotAllowed(code) => {
                    return Err(SonyError::ValueNotAllowed { code });
                }
                SilentWritePlan::NotExposed => {
                    return Err(SonyError::UnknownProperty(prop::SILENT_MODE));
                }
            }
        }
        if self.silent_shooting().and_then(|state| state.is_silent()) != Some(enable) {
            return Err(SonyError::SilentStateUnconfirmed);
        }
        Ok(())
    }

    pub(super) fn pause_within(&self, started: Instant, limit: Duration) -> tokio::time::Sleep {
        sleep(
            self.config
                .poll_interval
                .min(self.remaining(started, limit)),
        )
    }

    pub(super) fn remaining(&self, started: Instant, limit: Duration) -> Duration {
        limit.saturating_sub(self.waited(started))
    }

    /// Time since `started`, on the session's (injectable) clock.
    pub(super) fn waited(&self, started: Instant) -> Duration {
        self.session.now().saturating_duration_since(started)
    }

    pub(crate) async fn refresh_properties(&mut self) -> Result<Vec<DevicePropCode>, SonyError> {
        // 3.00 takes (incremental, extended); 2.00 takes no parameters.
        let params: &[u32] = match self.protocol {
            Protocol::V200 => &[],
            Protocol::V300 => &[0, 1],
        };
        let outcome = self
            .session
            .transaction(op::SDIO_GET_ALL_EXT_DEVICE_PROP_INFO, params, None)
            .await?;
        let updates = decode_properties(self.protocol, &outcome.data)?;
        let changed = self.properties.merge(updates);
        self.silent_state_valid = true;
        Ok(changed)
    }

    pub(crate) async fn set_property(
        &mut self, code: DevicePropCode, value: &Value,
    ) -> Result<(), SonyError> {
        let property = self
            .properties
            .get(code)
            .ok_or(SonyError::UnknownProperty(code))?;
        if !property.is_currently_writable() {
            return Err(SonyError::NotWritable(code));
        }
        let expected = property.data_type().code();
        let actual = value.data_type().code();
        if expected != actual {
            return Err(SonyError::TypeMismatch {
                code,
                expected,
                actual,
            });
        }
        let data = value.to_bytes()?;
        self.session
            .transaction(
                op::SDIO_SET_EXT_DEVICE_PROP_VALUE,
                &[u32::from(code.0)],
                Some(&data),
            )
            .await?;
        Ok(())
    }

    pub(super) async fn control(
        &mut self, code: DevicePropCode, value: &Value,
    ) -> Result<(), SonyError> {
        if !self.ext.has_control(code.0) {
            return Err(SonyError::UnsupportedControl(code));
        }
        let data = value.to_bytes()?;
        self.session
            .transaction(op::SDIO_CONTROL_DEVICE, &[u32::from(code.0)], Some(&data))
            .await?;
        Ok(())
    }

    pub(crate) async fn pump_events(&mut self) -> Result<Vec<SonyEvent>, SonyError> {
        Ok(self.pump_events_inner(None).await?.0)
    }

    pub(super) async fn pump_events_inner(
        &mut self, budget: Option<(Instant, Duration)>,
    ) -> Result<(Vec<SonyEvent>, bool), SonyError> {
        let mut events = Vec::new();
        for _ in 0..MAX_EVENTS_PER_PUMP {
            let remaining = budget.map_or(self.config.event_poll_timeout, |(started, limit)| {
                self.remaining(started, limit)
                    .min(self.config.event_poll_timeout)
            });
            if remaining.is_zero() && budget.is_some() {
                return Ok((events, false));
            }
            let Some(raw) = self.session.poll_event_within(remaining).await? else {
                break;
            };
            events.push(classify(raw));
        }
        if events
            .iter()
            .any(|event| matches!(event, SonyEvent::PropertyChanged(_)))
        {
            if budget.is_some_and(|(started, limit)| self.remaining(started, limit).is_zero()) {
                return Ok((events, false));
            }
            self.refresh_properties().await?;
            return Ok((events, true));
        }
        Ok((events, false))
    }

    pub(crate) async fn wait_live_view_ready(&mut self) -> Result<(), SonyError> {
        let started = self.session.now();
        let limit = self.config.live_view_ready_timeout;
        while !self.remaining(started, limit).is_zero() {
            self.refresh_properties().await?;
            if !self.capabilities().supports(Capability::LiveView) {
                return Err(SonyError::LiveViewUnsupported);
            }
            match self.properties.integer(prop::LIVE_VIEW_STATUS) {
                Some(1) => return Ok(()),
                Some(2) => return Err(SonyError::LiveViewUnsupported),
                _ => self.pause_within(started, limit).await,
            }
        }
        Err(SonyError::LiveViewNotReady)
    }

    pub(super) async fn fetch_live_view_frame(&mut self) -> Result<Vec<u8>, SonyError> {
        let not_ready = [
            ResponseCode::INVALID_OBJECT_HANDLE.code(),
            ResponseCode::ACCESS_DENIED.code(),
        ];
        let result = match self
            .session
            .receive_bounded(op::GET_OBJECT, &[handle::LIVE_VIEW], MAX_RESPONSE_BYTES)
            .await
        {
            Err(SessionError::BoundedReceiveUnsupported) => {
                self.session
                    .transaction(op::GET_OBJECT, &[handle::LIVE_VIEW], None)
                    .await
            }
            other => other,
        };
        match result {
            Ok(outcome) => Ok(extract_jpeg(outcome.data)?),
            Err(SessionError::Response { code, .. }) if not_ready.contains(&code) => {
                Err(SonyError::LiveViewNotReady)
            }
            Err(err) => Err(err.into()),
        }
    }

    pub(crate) async fn next_live_view_frame(&mut self) -> Result<Vec<u8>, SonyError> {
        let limit = self
            .config
            .live_view_timeout
            .saturating_add(self.quirks.extra_live_view_wait);
        let started = self.session.now();
        while !self.remaining(started, limit).is_zero() {
            match self.fetch_live_view_frame().await {
                Err(SonyError::LiveViewNotReady) => self.pause_within(started, limit).await,
                other => return other,
            }
        }
        Err(SonyError::LiveViewNotReady)
    }
}

async fn connect_phase<T: PtpSession>(session: &mut T, phase: u32) -> Result<(), SonyError> {
    session
        .transaction(op::SDIO_CONNECT, &[phase, 0, 0], None)
        .await?;
    Ok(())
}

/// Whether a failed `SDIOGetExtDeviceInfo` means "this generation is not accepted": a non-OK
/// response, a stall or timeout, or a camera that kept answering busy or empty. Anything else (a disconnect, a malformed container) is
/// fatal.
///
/// Over `ImageCaptureCore` a stall is not observable as such. A native failure of the request
/// faults the session but leaves it closable, so it counts: the fallback closes with
/// confirmation, reopens and replays the handshake. A caller deadline does *not* count: native
/// work is still outstanding and the retired session may not be reused, so the connect fails
/// and the supervisor's reconnect waits for native cleanup to settle. A model that stalls the
/// newer request this way belongs in [`Quirks`], like the a7 III.
fn is_refusal(err: &SonyError) -> bool {
    #[cfg(feature = "macos-icc")]
    if matches!(
        err,
        SonyError::Session(SessionError::Icc(
            crate::transport::icc::IccError::NativeFailure
        ))
    ) {
        return true;
    }
    matches!(
        err,
        SonyError::ExtInfoUnavailable { .. }
            | SonyError::Session(
                SessionError::Response { .. }
                    | SessionError::DeadlineExceeded(_)
                    | SessionError::Transport(TransportError::Stall | TransportError::Timeout)
            )
    )
}

/// Requests `start`, then the next older generation once if `start` is refused.
///
/// A non-OK response leaves the pipe and session intact, so the older request follows on the
/// same session. A stall or timeout makes the session layer clear the halts and reset the
/// device, which ends the session: it is reopened and the handshake replayed to phase 2 first,
/// so the camera is never left wedged.
async fn negotiate_ext_info<T: PtpSession>(
    session: &mut T, config: &SonyConfig, start: Protocol,
) -> Result<ExtDeviceInfo, SonyError> {
    let first = match ext_device_info(session, config, start).await {
        Err(err) if is_refusal(&err) => err,
        other => return other,
    };
    let Some(fallback) = start.older() else {
        return Err(first);
    };
    if !session.is_open() {
        // A no-op once the session is closed (a USB reset ended it); a session that faulted but
        // still holds a lease (`ImageCaptureCore`) is closed with confirmation before the reopen.
        // A failed close is not reported here: it leaves the session retired or quarantined, and
        // the reopen then fails with that state's own category.
        let _ = session.close().await;
        session.open().await?;
        connect_phase(session, 1).await?;
        connect_phase(session, 2).await?;
    }
    match ext_device_info(session, config, fallback).await {
        Err(second) if is_refusal(&second) => Err(SonyError::ProtocolRefused {
            requested: start,
            requested_error: Box::new(first),
            fallback,
            fallback_error: Box::new(second),
        }),
        other => other,
    }
}

/// `SDIOGetExtDeviceInfo` for `protocol`, retried while the camera answers empty or busy.
async fn ext_device_info<T: PtpSession>(
    session: &mut T, config: &SonyConfig, protocol: Protocol,
) -> Result<ExtDeviceInfo, SonyError> {
    let params = [u32::from(protocol.version()), 1];
    let started = session.now();
    let mut made = 0;
    while made < config.ext_info_attempts
        && !config
            .ext_info_timeout
            .saturating_sub(session.now().saturating_duration_since(started))
            .is_zero()
    {
        made += 1;
        match session
            .transaction(op::SDIO_GET_EXT_DEVICE_INFO, &params, None)
            .await
        {
            Ok(outcome) if !outcome.data.is_empty() => {
                return ExtDeviceInfo::decode(&outcome.data).map_err(SonyError::from);
            }
            Ok(_)
            | Err(SessionError::Response {
                code: code::DEVICE_BUSY,
                ..
            }) => {
                sleep(
                    config.poll_interval.min(
                        config
                            .ext_info_timeout
                            .saturating_sub(session.now().saturating_duration_since(started)),
                    ),
                )
                .await;
            }
            Err(err) => return Err(err.into()),
        }
    }
    Err(SonyError::ExtInfoUnavailable { attempts: made })
}

fn classify(raw: Event) -> SonyEvent {
    match (raw.code, raw.params.first().copied()) {
        (event::PROPERTY_CHANGED, Some(code)) => {
            SonyEvent::PropertyChanged(DevicePropCode(u16::try_from(code).unwrap_or(u16::MAX)))
        }
        (event::OBJECT_ADDED, first) => SonyEvent::ObjectAdded {
            handle: first.unwrap_or(handle::CAPTURED_IMAGE),
        },
        _ => SonyEvent::Other(raw),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ptp::session::Session;

    fn event(code: u16, params: &[u32]) -> Event {
        Event {
            code,
            transaction_id: 0xFFFF_FFFF,
            params: params.to_vec(),
        }
    }

    #[test]
    fn classifies_sony_events() {
        assert_eq!(
            classify(event(event::PROPERTY_CHANGED, &[0xD221])),
            SonyEvent::PropertyChanged(prop::LIVE_VIEW_STATUS)
        );
        assert_eq!(
            classify(event(event::PROPERTY_CHANGED, &[0x1_0000])),
            SonyEvent::PropertyChanged(DevicePropCode(u16::MAX))
        );
        assert_eq!(
            classify(event(event::OBJECT_ADDED, &[7, 8])),
            SonyEvent::ObjectAdded { handle: 7 }
        );
        assert_eq!(
            classify(event(event::OBJECT_ADDED, &[])),
            SonyEvent::ObjectAdded {
                handle: handle::CAPTURED_IMAGE
            }
        );
    }

    #[test]
    fn everything_else_passes_through() {
        let property_changed_without_a_code = event(event::PROPERTY_CHANGED, &[]);
        assert_eq!(
            classify(property_changed_without_a_code.clone()),
            SonyEvent::Other(property_changed_without_a_code)
        );
        let other = event(0xC206, &[1]);
        assert_eq!(classify(other.clone()), SonyEvent::Other(other));
    }

    #[tokio::test]
    async fn extended_info_budget_expires_without_reset() {
        use crate::ptp::session::SessionConfig;
        use crate::transport::sim::sony::{SonySimConfig, sony_camera};
        use std::cell::Cell;
        thread_local! { static TICKS: Cell<u64> = const { Cell::new(0) }; }
        fn now() -> Instant {
            static BASE: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
            TICKS.with(|ticks| {
                let value = ticks.get();
                ticks.set(value + 1);
                *BASE.get_or_init(Instant::now) + Duration::from_millis(value)
            })
        }
        TICKS.with(|ticks| ticks.set(0));
        let sim = SonySimConfig {
            ext_info_busy: u32::MAX,
            ..SonySimConfig::default()
        };
        let mut session = Session::new(sony_camera(sim), SessionConfig::default()).with_clock(now);
        session.open().await.unwrap();
        connect_phase(&mut session, 1).await.unwrap();
        connect_phase(&mut session, 2).await.unwrap();
        let config = SonyConfig {
            ext_info_timeout: Duration::from_millis(20),
            poll_interval: Duration::ZERO,
            ..SonyConfig::default()
        };
        assert!(matches!(
            ext_device_info(&mut session, &config, Protocol::V200).await,
            Err(SonyError::ExtInfoUnavailable { attempts: 1.. })
        ));
        assert!(session.is_open());
        assert_eq!(session.transport().reset_count(), 0);
        session.get_device_info().await.unwrap();
        session.close().await.unwrap();
        assert_eq!(
            session.transport().commands().last().unwrap().code,
            code::CLOSE_SESSION
        );
        assert_eq!(session.transport().reset_count(), 0);
    }

    #[test]
    fn defaults_give_live_view_ten_seconds() {
        let config = SonyConfig::default();
        assert_eq!(config.protocol, Protocol::V300);
        assert_eq!(config.live_view_ready_timeout, Duration::from_secs(10));
        assert!(config.event_poll_timeout < Duration::from_secs(1));
    }

    struct BoundedProbeSession {
        inner: Session<crate::transport::sim::SimCamera>,
        bounded_supported: bool,
        bounded_calls: usize,
        last_max_bytes: Option<usize>,
        transaction_get_object_calls: usize,
    }

    impl PtpSession for BoundedProbeSession {
        fn now(&self) -> Instant {
            self.inner.now()
        }
        fn is_open(&self) -> bool {
            self.inner.is_open()
        }
        async fn open(&mut self) -> Result<(), SessionError> {
            self.inner.open().await
        }
        async fn close(&mut self) -> Result<(), SessionError> {
            self.inner.close().await
        }
        async fn transaction(
            &mut self, operation: u16, params: &[u32], data_out: Option<&[u8]>,
        ) -> Result<crate::ptp::session::Outcome, SessionError> {
            if operation == op::GET_OBJECT {
                self.transaction_get_object_calls += 1;
            }
            self.inner.transaction(operation, params, data_out).await
        }
        async fn receive_bounded(
            &mut self, operation: u16, params: &[u32], max_bytes: usize,
        ) -> Result<crate::ptp::session::Outcome, SessionError> {
            self.bounded_calls += 1;
            self.last_max_bytes = Some(max_bytes);
            if !self.bounded_supported {
                return Err(SessionError::BoundedReceiveUnsupported);
            }
            self.inner
                .receive_bounded(operation, params, max_bytes)
                .await
        }
        async fn transaction_within(
            &mut self, limit: Duration, operation: u16, params: &[u32], data_out: Option<&[u8]>,
        ) -> Result<crate::ptp::session::Outcome, SessionError> {
            self.inner
                .transaction_within(limit, operation, params, data_out)
                .await
        }
        async fn get_device_info(&mut self) -> Result<Vec<u8>, SessionError> {
            self.inner.get_device_info().await
        }
        async fn poll_event(&mut self) -> Result<Option<Event>, SessionError> {
            self.inner.poll_event().await
        }
        async fn poll_event_within(
            &mut self, timeout: Duration,
        ) -> Result<Option<Event>, SessionError> {
            self.inner.poll_event_within(timeout).await
        }
    }

    fn probe_session(
        jpeg: Vec<u8>, bounded_supported: bool, live_view_denied: u32,
    ) -> BoundedProbeSession {
        use crate::ptp::session::SessionConfig;
        use crate::transport::sim::sony::{SonySimConfig, sony_camera};

        BoundedProbeSession {
            inner: Session::new(
                sony_camera(SonySimConfig {
                    max_version: 200,
                    warmup_reads: 0,
                    live_view_denied,
                    live_view_jpeg: jpeg,
                    ..SonySimConfig::default()
                }),
                SessionConfig::default(),
            ),
            bounded_supported,
            bounded_calls: 0,
            last_max_bytes: None,
            transaction_get_object_calls: 0,
        }
    }

    fn probe_config() -> SonyConfig {
        SonyConfig {
            protocol: Protocol::V200,
            poll_interval: Duration::ZERO,
            ..SonyConfig::default()
        }
    }

    #[tokio::test]
    async fn fetch_live_view_uses_receive_bounded_and_propagates_data_too_large() {
        use crate::ptp::HEADER_LEN;

        let jpeg = vec![0xFF, 0xD8, 1, 2, 0xFF, 0xD9];
        let mut bounded = probe_session(jpeg.clone(), true, 1);
        SonyCamera::run(&mut bounded, probe_config(), async |camera| {
            assert!(camera.driver.session.is_open());
            let _ = camera.driver.session.poll_event().await.unwrap();
            let _ = camera
                .driver
                .session
                .poll_event_within(Duration::ZERO)
                .await
                .unwrap();
            let _ = camera
                .driver
                .session
                .transaction_within(
                    Duration::from_secs(1),
                    op::SDIO_GET_ALL_EXT_DEVICE_PROP_INFO,
                    &[],
                    None,
                )
                .await
                .unwrap();
            assert_eq!(
                camera.fetch_live_view_frame().await,
                Err(SonyError::LiveViewNotReady)
            );
            assert_eq!(camera.fetch_live_view_frame().await.unwrap(), jpeg);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(bounded.bounded_calls, 2);
        assert_eq!(bounded.last_max_bytes, Some(MAX_RESPONSE_BYTES));
        assert_eq!(bounded.transaction_get_object_calls, 0);

        let mut oversized = probe_session(vec![0xFF; MAX_RESPONSE_BYTES], true, 0);
        SonyCamera::run(&mut oversized, probe_config(), async |camera| {
            assert_eq!(
                camera.fetch_live_view_frame().await,
                Err(SonyError::Session(SessionError::DataTooLarge {
                    announced: HEADER_LEN + 8 + MAX_RESPONSE_BYTES,
                    limit: MAX_RESPONSE_BYTES,
                }))
            );
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(oversized.bounded_calls, 1);
        assert_eq!(oversized.transaction_get_object_calls, 0);
    }

    #[tokio::test]
    async fn fetch_live_view_falls_back_on_bounded_unsupported_and_caps_response() {
        use crate::sony::LiveViewError;

        let jpeg = vec![0xFF, 0xD8, 3, 4, 0xFF, 0xD9];
        let mut fallback = probe_session(jpeg.clone(), false, 0);
        SonyCamera::run(&mut fallback, probe_config(), async |camera| {
            assert_eq!(camera.fetch_live_view_frame().await.unwrap(), jpeg);
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(fallback.bounded_calls, 1);
        assert_eq!(fallback.transaction_get_object_calls, 1);

        let mut oversized = probe_session(vec![0xFF; MAX_RESPONSE_BYTES], false, 0);
        SonyCamera::run(&mut oversized, probe_config(), async |camera| {
            assert_eq!(
                camera.fetch_live_view_frame().await,
                Err(SonyError::LiveView(LiveViewError::TooLarge {
                    len: 8 + MAX_RESPONSE_BYTES,
                    limit: MAX_RESPONSE_BYTES,
                }))
            );
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(oversized.bounded_calls, 1);
        assert_eq!(oversized.transaction_get_object_calls, 1);
    }
}
