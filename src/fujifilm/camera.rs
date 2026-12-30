//! Connected Fujifilm X-series PTP camera driver: PC Tether handshake, live view, event
//! pumping, and SDRAM still capture.
//!
//! The handshake, live-view retry, still-capture flow, teardown, and simulator contract are
//! specified in `docs/architecture.md`, "Fujifilm PTP driver contract".
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/ptp.h` (`PTP_VENDOR_FUJI`, `0xD215` / `0xD21C` / `0xD212`)
//! - `libgphoto2` `camlibs/ptp2/library.c` & `config.c` (Fujifilm USB tether mode, live-view
//!   handle `0x80000001`, `InitiateCapture` + SDRAM object transfer)
//! - `docs/architecture.md`

use std::fmt;
use std::time::{Duration, Instant};

use tokio::time::sleep;

use super::codes::{capture_state, handle, op, prop, response};
use super::error::FujifilmError;
use super::events::{
    FujifilmEvent, classify_event, parse_device_info, parse_device_prop_desc, parse_object_info,
    parse_prop_scalar, prop_desc_scalars,
};
use super::live_view::{MAX_RESPONSE_BYTES, validate_live_view_jpeg};
use crate::ptp::session::{Outcome, PtpSession, SessionError};
use crate::ptp::{DeviceInfo, DevicePropCode, ObjectInfo, OperationCode, ResponseCode};

/// Upper bound on `GetObjectInfo` (`0x1008`) response size (64 KiB).
const MAX_OBJECT_INFO_BYTES: usize = 64 * 1024;

/// Maximum interrupt events drained in a single `pump_events`, handshake, or pre-capture pass.
const MAX_EVENT_DRAIN: usize = 32;

/// Default maximum SDRAM still download size (64 MiB).
const DEFAULT_MAX_STILL_BYTES: usize = 64 * 1024 * 1024;

/// Core PTP operations required by the Fujifilm X-series tethered driver.
const REQUIRED_OPERATIONS: [u16; 5] = [
    op::GET_DEVICE_PROP_DESC,
    op::GET_DEVICE_PROP_VALUE,
    op::SET_DEVICE_PROP_VALUE,
    op::GET_OBJECT_INFO,
    op::GET_OBJECT,
];

/// Which PTP operation [`FujifilmCamera`] uses to read live-view frames on handle `0x80000001`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LiveViewMethod {
    /// Prefer `GetThumb` (`0x100A`) when advertised in `DeviceInfo`, falling back once to
    /// `GetObject` (`0x1009`) if the body returns `OperationNotSupported` (`0x2005`).
    #[default]
    Auto,
    /// Always request live-view frames via `GetThumb` (`0x100A`).
    GetThumb,
    /// Always request live-view frames via `GetObject` (`0x1009`).
    GetObject,
}

/// Tunables for [`FujifilmCamera`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FujifilmConfig {
    /// Pause between `DeviceBusy` / warm-up retries.
    pub poll_interval: Duration,
    /// Time budget for live-view warm-up and handshake property retries.
    pub live_view_timeout: Duration,
    /// Time budget for waiting on `InitiateCapture` and the resulting SDRAM `ObjectAdded` event.
    pub capture_timeout: Duration,
    /// Per-poll timeout passed to [`PtpSession::poll_event_within`] during handshake/pre-capture
    /// event draining and while awaiting capture events.
    pub event_poll_timeout: Duration,
    /// Maximum accepted SDRAM still size in bytes passed to [`PtpSession::receive_bounded`].
    pub max_still_bytes: usize,
    /// Live-view fetch strategy on handle `0x80000001`.
    pub live_view_method: LiveViewMethod,
}

impl FujifilmConfig {
    /// Creates a configuration with the supplied retry pause, live-view budget, and capture budget.
    #[must_use]
    pub const fn new(
        poll_interval: Duration, live_view_timeout: Duration, capture_timeout: Duration,
    ) -> Self {
        Self {
            poll_interval,
            live_view_timeout,
            capture_timeout,
            event_poll_timeout: Duration::from_millis(50),
            max_still_bytes: DEFAULT_MAX_STILL_BYTES,
            live_view_method: LiveViewMethod::Auto,
        }
    }
}

impl Default for FujifilmConfig {
    /// 50 ms retry pauses, 5 s live-view budget, 15 s capture budget, 64 MiB still cap, `Auto`
    /// live-view fetch.
    fn default() -> Self {
        Self::new(
            Duration::from_millis(50),
            Duration::from_secs(5),
            Duration::from_secs(15),
        )
    }
}

/// A captured still downloaded from camera SDRAM.
///
/// `Debug` omits the raw payload bytes and redacts the filename.
#[derive(Clone, PartialEq, Eq)]
pub struct CapturedStill {
    /// Object handle reported by the camera.
    pub handle: u32,
    /// Decoded PTP `ObjectInfo` dataset for this still.
    pub info: ObjectInfo,
    /// Downloaded object bytes.
    pub data: Vec<u8>,
}

impl fmt::Debug for CapturedStill {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CapturedStill")
            .field("handle", &self.handle)
            .field("object_format", &self.info.object_format)
            .field("object_compressed_size", &self.info.object_compressed_size)
            .field("filename", &"[REDACTED]")
            .field("data_bytes", &self.data.len())
            .finish()
    }
}

/// Tracked camera property state learned during handshake and event pumping.
#[derive(Debug, Clone, Copy, Default)]
struct FujiState {
    usb_mode: Option<u32>,
    tether_mode: Option<u32>,
    capture_state: Option<u32>,
    battery_level: Option<u32>,
}

/// Prior property values recorded as wire bytes so teardown restores camera state cleanly.
#[derive(Debug, Clone, Default)]
struct TeardownPlan {
    restore_usb_mode: Option<Vec<u8>>,
    restore_tether_mode: Option<Vec<u8>>,
}

/// A connected Fujifilm X-series camera over any [`PtpSession`].
///
/// [`FujifilmCamera::run`] is the only public way to construct one (alongside crate-internal
/// `connect_owned` / `close_owned`), so tether-mode teardown and `CloseSession` run on every
/// awaited return path.
///
/// `Debug` omits the session and its raw payloads.
pub struct FujifilmCamera<S> {
    session: S,
    config: FujifilmConfig,
    device: DeviceInfo,
    state: FujiState,
    active_lv_op: u16,
    plan: TeardownPlan,
}

impl<S> fmt::Debug for FujifilmCamera<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FujifilmCamera")
            .field("state", &self.state)
            .field("active_lv_op", &self.active_lv_op)
            .finish_non_exhaustive()
    }
}

impl<S: PtpSession> FujifilmCamera<S> {
    /// Opens `session` and runs the Fujifilm PC Tether handshake, returning an owned
    /// [`FujifilmCamera`] or tearing down and closing `session` best-effort before returning
    /// `(session, error)`.
    pub(crate) async fn connect_owned(
        mut session: S, config: FujifilmConfig,
    ) -> Result<Self, (S, FujifilmError)> {
        if let Err(err) = session.open().await {
            return Err((session, FujifilmError::from(err)));
        }
        let mut plan = TeardownPlan::default();
        let mut state = FujiState::default();
        match connect_fujifilm(&mut session, &config, &mut state, &mut plan).await {
            Ok((device, active_lv_op)) => Ok(Self {
                session,
                config,
                device,
                state,
                active_lv_op,
                plan,
            }),
            Err(err) => {
                let _ = teardown(&mut session, &config, &plan).await;
                let _ = session.close().await;
                Err((session, err))
            }
        }
    }

    /// Runs best-effort Fujifilm teardown and `CloseSession`, returning the recovered `session`.
    pub(crate) async fn close_owned(mut self) -> (S, Result<(), FujifilmError>) {
        let torn_down = teardown(&mut self.session, &self.config, &self.plan).await;
        let closed = self.session.close().await;
        let outcome = torn_down.and_then(|()| closed.map_err(FujifilmError::from));
        (self.session, outcome)
    }

    /// Opens a PTP session, runs the Fujifilm PC Tether handshake, invokes `body`, then restores
    /// modified camera tether properties best effort and closes the session before returning.
    ///
    /// On error, `body`'s error wins over teardown and close errors. After a successful `body`,
    /// the first teardown failure is returned, then a close failure. Every teardown step is
    /// attempted while the session is still open, and `close` always runs.
    ///
    /// If the returned future is dropped before completion, teardown does not run.
    ///
    /// # Errors
    ///
    /// Any [`FujifilmError`] from opening, handshaking, `body`, teardown, or closing.
    pub async fn run<R>(
        session: &mut S, config: FujifilmConfig,
        body: impl AsyncFnOnce(&mut FujifilmCamera<&mut S>) -> Result<R, FujifilmError>,
    ) -> Result<R, FujifilmError> {
        let mut camera = match FujifilmCamera::connect_owned(&mut *session, config).await {
            Ok(camera) => camera,
            Err((_session, err)) => return Err(err),
        };
        let result = body(&mut camera).await;
        let (_session, cleanup) = camera.close_owned().await;
        match result {
            Ok(value) => cleanup.map(|()| value),
            Err(err) => Err(err),
        }
    }

    /// The standard `DeviceInfo` dataset reported by the camera.
    #[must_use]
    pub const fn device_info(&self) -> &DeviceInfo {
        &self.device
    }

    #[cfg(test)]
    pub(crate) fn session_mut(&mut self) -> &mut S {
        &mut self.session
    }

    /// Latest known value of `USB_MODE` (`0xD215`), or `None` if not advertised.
    #[must_use]
    pub const fn usb_mode(&self) -> Option<u32> {
        self.state.usb_mode
    }

    /// Latest known value of `TETHER_MODE` (`0xD21C`), or `None` if not advertised.
    #[must_use]
    pub const fn tether_mode(&self) -> Option<u32> {
        self.state.tether_mode
    }

    /// Latest known value of `CAPTURE_STATE` (`0xD212`), or `None` if not advertised.
    #[must_use]
    pub const fn capture_state(&self) -> Option<u32> {
        self.state.capture_state
    }

    /// Latest known value of standard `BatteryLevel` (`0x5001`), or `None` if not advertised.
    #[must_use]
    pub const fn battery_level(&self) -> Option<u32> {
        self.state.battery_level
    }

    /// Currently active PTP operation code used for live-view fetches (`0x100A` or `0x1009`).
    #[must_use]
    pub const fn live_view_op(&self) -> u16 {
        self.active_lv_op
    }

    /// Whether the camera advertises `InitiateCapture` (`0x100E`).
    #[must_use]
    pub fn supports_capture(&self) -> bool {
        self.device
            .operations_supported
            .contains(&OperationCode(op::INITIATE_CAPTURE))
    }

    /// Fetches one live-view JPEG frame from handle `0x80000001` via [`PtpSession::receive_bounded`],
    /// without retrying transient busy responses.
    ///
    /// In [`LiveViewMethod::Auto`], if `GetThumb` (`0x100A`) answers `OperationNotSupported`
    /// (`0x2005`), the driver switches permanently for this session to `GetObject` (`0x1009`) and
    /// immediately retries with `GetObject`.
    ///
    /// # Errors
    ///
    /// [`FujifilmError::LiveViewNotReady`] on `DeviceBusy` (`0x2019`), `NoThumbnailPresent`
    /// (`0x2010`), or `InvalidObjectHandle` (`0x2009`); [`FujifilmError::InvalidFrame`] for
    /// malformed or oversized JPEGs; or [`FujifilmError::Session`].
    pub async fn fetch_live_view_frame(&mut self) -> Result<Vec<u8>, FujifilmError> {
        let mut outcome = self
            .session
            .receive_bounded(self.active_lv_op, &[handle::LIVE_VIEW], MAX_RESPONSE_BYTES)
            .await;
        if let Err(SessionError::Response {
            code: response::OPERATION_NOT_SUPPORTED,
            ..
        }) = outcome
            && self.config.live_view_method == LiveViewMethod::Auto
            && self.active_lv_op == op::GET_THUMB
        {
            self.active_lv_op = op::GET_OBJECT;
            outcome = self
                .session
                .receive_bounded(op::GET_OBJECT, &[handle::LIVE_VIEW], MAX_RESPONSE_BYTES)
                .await;
        }
        match outcome {
            Ok(ok) => Ok(validate_live_view_jpeg(ok.data)?),
            Err(SessionError::Response {
                code:
                    response::DEVICE_BUSY
                    | response::NO_THUMBNAIL_PRESENT
                    | response::INVALID_OBJECT_HANDLE,
                ..
            }) => Err(FujifilmError::LiveViewNotReady),
            Err(err) => Err(err.into()),
        }
    }

    /// Fetches the next live-view JPEG frame, retrying boundedly on `DeviceBusy` (`0x2019`),
    /// `NoThumbnailPresent` (`0x2010`), and `InvalidObjectHandle` (`0x2009`) while
    /// [`FujifilmConfig::live_view_timeout`] remains on the session clock.
    ///
    /// # Errors
    ///
    /// [`FujifilmError::LiveViewNotReady`] if the budget expires, or any other error from
    /// [`FujifilmCamera::fetch_live_view_frame`].
    pub async fn next_live_view_frame(&mut self) -> Result<Vec<u8>, FujifilmError> {
        let started = self.session.now();
        let limit = self.config.live_view_timeout;
        while !remaining(&self.session, started, limit).is_zero() {
            match self.fetch_live_view_frame().await {
                Err(FujifilmError::LiveViewNotReady) => {
                    pause_within(&self.session, &self.config, started, limit).await;
                }
                other => return other,
            }
        }
        Err(FujifilmError::LiveViewNotReady)
    }

    /// Polls pending PTP interrupt events (up to 32) and refreshes any changed tracked properties.
    ///
    /// # Errors
    ///
    /// [`FujifilmError::Session`] or [`FujifilmError::PropParse`] if polling or refreshing a
    /// changed property fails.
    pub async fn pump_events(&mut self) -> Result<Vec<FujifilmEvent>, FujifilmError> {
        let mut events = Vec::new();
        for _ in 0..MAX_EVENT_DRAIN {
            let Some(raw) = self.session.poll_event_within(Duration::ZERO).await? else {
                break;
            };
            let classified = classify_event(&raw);
            if let FujifilmEvent::DevicePropChanged { code } = classified {
                self.refresh_tracked_prop(code, self.session.now(), self.config.live_view_timeout)
                    .await?;
            }
            events.push(classified);
        }
        Ok(events)
    }

    async fn refresh_tracked_prop(
        &mut self, code: DevicePropCode, started: Instant, limit: Duration,
    ) -> Result<(), FujifilmError> {
        let slot = if code == prop::USB_MODE {
            Some(&mut self.state.usb_mode)
        } else if code == prop::TETHER_MODE {
            Some(&mut self.state.tether_mode)
        } else if code == prop::CAPTURE_STATE {
            Some(&mut self.state.capture_state)
        } else if code == prop::BATTERY_LEVEL {
            Some(&mut self.state.battery_level)
        } else {
            None
        };
        if let Some(slot) = slot {
            *slot =
                Some(read_prop_u32(&mut self.session, &self.config, code, started, limit).await?);
        }
        Ok(())
    }

    /// Drains stale queued interrupt events, triggers a still capture via `InitiateCapture`
    /// (`0x100E`), waits for an SDRAM object handle (`ObjectAdded` / `RequestObjectTransfer`), and
    /// downloads its `ObjectInfo` (`0x1008`) and object payload (`0x1009`) using bounded receives.
    ///
    /// # Errors
    ///
    /// [`FujifilmError::CaptureUnsupported`] when `InitiateCapture` is not advertised,
    /// [`FujifilmError::CaptureRefused`] when the camera refuses capture with an allowlisted
    /// non-fatal PTP refusal (`GeneralError` `0x2002`, `AccessDenied` `0x200F`, `StoreFull`
    /// `0x200C`, `StoreReadOnly` `0x200E`, `StoreNotAvailable` `0x2013`, or
    /// `CaptureAlreadyTerminated` `0x2018`),
    /// [`FujifilmError::CaptureTimeout`] when the capture budget expires, or [`FujifilmError::Session`]
    /// (including fatal `0x2003`/`0x2004` and unrecognized PTP response codes) / [`FujifilmError::Codec`].
    pub async fn capture_still(&mut self) -> Result<CapturedStill, FujifilmError> {
        if !self.supports_capture() {
            return Err(FujifilmError::CaptureUnsupported);
        }
        let started = self.session.now();
        let limit = self.config.capture_timeout;
        self.wait_capture_idle(started, limit).await?;
        let drained = drain_queued_events(
            &mut self.session,
            self.config.event_poll_timeout,
            started,
            limit,
        )
        .await?;
        if !drained {
            return Err(FujifilmError::CaptureTimeout { timeout: limit });
        }
        self.send_initiate_capture(started, limit).await?;
        let object_handle = self.wait_for_captured_handle(started, limit).await?;
        let info_outcome = self
            .session
            .receive_bounded(op::GET_OBJECT_INFO, &[object_handle], MAX_OBJECT_INFO_BYTES)
            .await?;
        let info = parse_object_info(&info_outcome.data)?;
        let data_outcome = self
            .session
            .receive_bounded(
                op::GET_OBJECT,
                &[object_handle],
                self.config.max_still_bytes,
            )
            .await?;
        Ok(CapturedStill {
            handle: object_handle,
            info,
            data: data_outcome.data,
        })
    }

    async fn wait_capture_idle(
        &mut self, started: Instant, limit: Duration,
    ) -> Result<(), FujifilmError> {
        if !self
            .device
            .device_properties_supported
            .contains(&prop::CAPTURE_STATE)
        {
            return Ok(());
        }
        while !remaining(&self.session, started, limit).is_zero() {
            let state = match read_prop_u32(
                &mut self.session,
                &self.config,
                prop::CAPTURE_STATE,
                started,
                limit,
            )
            .await
            {
                Ok(state) => state,
                Err(FujifilmError::Session(SessionError::Response {
                    code: response::DEVICE_BUSY,
                    ..
                })) => return Err(FujifilmError::CaptureTimeout { timeout: limit }),
                Err(err) => return Err(err),
            };
            self.state.capture_state = Some(state);
            if !(1..capture_state::IMAGE_READY).contains(&state) {
                return Ok(());
            }
            pause_within(&self.session, &self.config, started, limit).await;
        }
        Err(FujifilmError::CaptureTimeout { timeout: limit })
    }

    async fn send_initiate_capture(
        &mut self, started: Instant, limit: Duration,
    ) -> Result<(), FujifilmError> {
        while !remaining(&self.session, started, limit).is_zero() {
            match self
                .session
                .transaction(op::INITIATE_CAPTURE, &[0, 0], None)
                .await
            {
                Ok(_) => return Ok(()),
                Err(SessionError::Response {
                    code: response::DEVICE_BUSY,
                    ..
                }) => {
                    pause_within(&self.session, &self.config, started, limit).await;
                }
                Err(SessionError::Response { code, .. }) if is_capture_refusal(code) => {
                    return Err(FujifilmError::CaptureRefused {
                        operation: "initiate_capture",
                        code,
                    });
                }
                Err(err) => return Err(err.into()),
            }
        }
        Err(FujifilmError::CaptureTimeout { timeout: limit })
    }

    async fn wait_for_captured_handle(
        &mut self, started: Instant, limit: Duration,
    ) -> Result<u32, FujifilmError> {
        loop {
            let poll_started = self.session.now();
            let rem = remaining_at(poll_started, started, limit);
            if rem.is_zero() {
                return Err(FujifilmError::CaptureTimeout { timeout: limit });
            }
            let poll_limit = self.config.event_poll_timeout.min(rem);
            if let Some(raw) = self.session.poll_event_within(poll_limit).await? {
                match classify_event(&raw) {
                    FujifilmEvent::ObjectAdded { handle }
                    | FujifilmEvent::RequestObjectTransfer { handle } => return Ok(handle),
                    FujifilmEvent::DevicePropChanged { code } => {
                        match self.refresh_tracked_prop(code, started, limit).await {
                            Ok(()) => {}
                            Err(FujifilmError::Session(SessionError::Response {
                                code: response::DEVICE_BUSY,
                                ..
                            })) => return Err(FujifilmError::CaptureTimeout { timeout: limit }),
                            Err(err) => return Err(err),
                        }
                    }
                    FujifilmEvent::CaptureComplete { .. } | FujifilmEvent::Other { .. } => {}
                }
            } else {
                let now = self.session.now();
                let poll_elapsed = now.saturating_duration_since(poll_started);
                let retry_delay = self
                    .config
                    .poll_interval
                    .saturating_sub(poll_elapsed)
                    .min(remaining_at(now, started, limit));
                if !retry_delay.is_zero() {
                    sleep(retry_delay).await;
                }
            }
        }
    }
}

async fn connect_fujifilm<S: PtpSession>(
    session: &mut S, config: &FujifilmConfig, state: &mut FujiState, plan: &mut TeardownPlan,
) -> Result<(DeviceInfo, u16), FujifilmError> {
    let device = parse_device_info(&session.get_device_info().await?)?;
    let core_supported = REQUIRED_OPERATIONS
        .iter()
        .all(|&code| device.operations_supported.contains(&OperationCode(code)));
    let has_thumb = device
        .operations_supported
        .contains(&OperationCode(op::GET_THUMB));
    let lv_supported = match config.live_view_method {
        LiveViewMethod::GetThumb => has_thumb,
        LiveViewMethod::Auto | LiveViewMethod::GetObject => true,
    };
    match device.vendor_extension_id {
        0x0000_0006 | 0xFFFF_FFFF => return Err(FujifilmError::IdentityUnverified),
        super::codes::PTP_VENDOR_FUJI if core_supported && lv_supported => {}
        _ => return Err(FujifilmError::Unsupported),
    }
    let active_lv_op = match config.live_view_method {
        LiveViewMethod::GetThumb => op::GET_THUMB,
        LiveViewMethod::Auto if has_thumb => op::GET_THUMB,
        LiveViewMethod::GetObject | LiveViewMethod::Auto => op::GET_OBJECT,
    };

    if supports_prop(&device, prop::USB_MODE) {
        let (value, restore) = ensure_prop_mode(session, config, prop::USB_MODE, 1).await?;
        state.usb_mode = Some(value);
        plan.restore_usb_mode = restore;
    }
    if supports_prop(&device, prop::TETHER_MODE) {
        let (value, restore) = ensure_prop_mode(session, config, prop::TETHER_MODE, 1).await?;
        state.tether_mode = Some(value);
        plan.restore_tether_mode = restore;
    }
    if supports_prop(&device, prop::CAPTURE_STATE) {
        state.capture_state = Some(
            read_prop_u32(
                session,
                config,
                prop::CAPTURE_STATE,
                session.now(),
                config.live_view_timeout,
            )
            .await?,
        );
    }
    if supports_prop(&device, prop::BATTERY_LEVEL) {
        state.battery_level = Some(
            read_prop_u32(
                session,
                config,
                prop::BATTERY_LEVEL,
                session.now(),
                config.live_view_timeout,
            )
            .await?,
        );
    }
    let _ = drain_queued_events(
        session,
        config.event_poll_timeout,
        session.now(),
        config.live_view_timeout,
    )
    .await?;
    Ok((device, active_lv_op))
}

async fn drain_queued_events<S: PtpSession>(
    session: &mut S, poll_timeout: Duration, started: Instant, limit: Duration,
) -> Result<bool, FujifilmError> {
    for _ in 0..MAX_EVENT_DRAIN {
        let rem = remaining_at(session.now(), started, limit);
        if rem.is_zero() {
            return Ok(false);
        }
        let poll = poll_timeout.min(rem);
        if session.poll_event_within(poll).await?.is_none() {
            break;
        }
    }
    Ok(true)
}

fn supports_prop(device: &DeviceInfo, code: DevicePropCode) -> bool {
    device.device_properties_supported.contains(&code)
}

const fn is_capture_refusal(code: u16) -> bool {
    const GENERAL_ERROR: u16 = ResponseCode::GENERAL_ERROR.code();
    const ACCESS_DENIED: u16 = ResponseCode::ACCESS_DENIED.code();
    const STORE_FULL: u16 = ResponseCode::STORE_FULL.code();
    const STORE_READ_ONLY: u16 = ResponseCode::STORE_READ_ONLY.code();
    const STORE_NOT_AVAILABLE: u16 = ResponseCode::STORE_NOT_AVAILABLE.code();
    const CAPTURE_ALREADY_TERMINATED: u16 = ResponseCode::CAPTURE_ALREADY_TERMINATED.code();
    matches!(
        code,
        GENERAL_ERROR
            | ACCESS_DENIED
            | STORE_FULL
            | STORE_READ_ONLY
            | STORE_NOT_AVAILABLE
            | CAPTURE_ALREADY_TERMINATED
    )
}

/// Reads `code` via `GetDevicePropDesc` (`0x1014`), sets it to `target` if different, and returns
/// `(new_value, Option<prior_bytes>)` for teardown restoration.
async fn ensure_prop_mode<S: PtpSession>(
    session: &mut S, config: &FujifilmConfig, code: DevicePropCode, target: u8,
) -> Result<(u32, Option<Vec<u8>>), FujifilmError> {
    let outcome = retry_busy(
        session,
        config,
        session.now(),
        config.live_view_timeout,
        RetryOp::GetPropDesc(u32::from(code.0)),
    )
    .await?;
    let desc = parse_device_prop_desc(&outcome.data)?;
    let (current, target_bytes, prior_bytes) = prop_desc_scalars(&desc, target)?;
    if current == u32::from(target) {
        return Ok((current, None));
    }
    set_prop_retry(session, config, code, &target_bytes).await?;
    Ok((u32::from(target), Some(prior_bytes)))
}

async fn read_prop_u32<S: PtpSession>(
    session: &mut S, config: &FujifilmConfig, code: DevicePropCode, started: Instant,
    limit: Duration,
) -> Result<u32, FujifilmError> {
    let outcome = retry_busy(
        session,
        config,
        started,
        limit,
        RetryOp::GetPropValue(u32::from(code.0)),
    )
    .await?;
    Ok(parse_prop_scalar(&outcome.data)?)
}

async fn set_prop_retry<S: PtpSession>(
    session: &mut S, config: &FujifilmConfig, code: DevicePropCode, payload: &[u8],
) -> Result<(), FujifilmError> {
    retry_busy(
        session,
        config,
        session.now(),
        config.live_view_timeout,
        RetryOp::SetPropValue(u32::from(code.0), payload),
    )
    .await?;
    Ok(())
}

#[derive(Clone, Copy)]
enum RetryOp<'a> {
    GetPropDesc(u32),
    GetPropValue(u32),
    SetPropValue(u32, &'a [u8]),
}

/// Retries a `DeviceBusy` (`0x2019`) transaction within `(started, limit)`.
async fn retry_busy<S: PtpSession>(
    session: &mut S, config: &FujifilmConfig, started: Instant, limit: Duration, op: RetryOp<'_>,
) -> Result<Outcome, FujifilmError> {
    let mut last_busy = None;
    while !remaining(session, started, limit).is_zero() {
        let outcome = match op {
            RetryOp::GetPropDesc(code) => {
                session
                    .transaction(op::GET_DEVICE_PROP_DESC, &[code], None)
                    .await
            }
            RetryOp::GetPropValue(code) => {
                session
                    .transaction(op::GET_DEVICE_PROP_VALUE, &[code], None)
                    .await
            }
            RetryOp::SetPropValue(code, payload) => {
                session
                    .transaction(op::SET_DEVICE_PROP_VALUE, &[code], Some(payload))
                    .await
            }
        };
        match outcome {
            Ok(val) => return Ok(val),
            Err(
                err @ SessionError::Response {
                    code: response::DEVICE_BUSY,
                    ..
                },
            ) => {
                last_busy = Some(err);
                pause_within(session, config, started, limit).await;
            }
            Err(err) => return Err(err.into()),
        }
    }
    Err(last_busy
        .unwrap_or(SessionError::Response {
            code: response::DEVICE_BUSY,
            params: Vec::new(),
        })
        .into())
}

async fn teardown<S: PtpSession>(
    session: &mut S, config: &FujifilmConfig, plan: &TeardownPlan,
) -> Result<(), FujifilmError> {
    let mut first = Ok(());
    if let Some(prior) = &plan.restore_tether_mode
        && session.is_open()
    {
        keep_first(
            &mut first,
            set_prop_retry(session, config, prop::TETHER_MODE, prior).await,
        );
    }
    if let Some(prior) = &plan.restore_usb_mode
        && session.is_open()
    {
        keep_first(
            &mut first,
            set_prop_retry(session, config, prop::USB_MODE, prior).await,
        );
    }
    if !session.is_open() {
        keep_first(&mut first, Err(SessionError::NotOpen.into()));
    }
    first
}

fn keep_first(first: &mut Result<(), FujifilmError>, next: Result<(), FujifilmError>) {
    if first.is_ok() {
        *first = next;
    }
}

fn pause_within<S: PtpSession>(
    session: &S, config: &FujifilmConfig, started: Instant, limit: Duration,
) -> tokio::time::Sleep {
    sleep(config.poll_interval.min(remaining(session, started, limit)))
}

fn remaining_at(now: Instant, started: Instant, limit: Duration) -> Duration {
    limit.saturating_sub(now.saturating_duration_since(started))
}

fn remaining<S: PtpSession>(session: &S, started: Instant, limit: Duration) -> Duration {
    remaining_at(session.now(), started, limit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fujifilm::codes::event;
    use crate::fujifilm::sim::{SimFujifilmConfig, SimFujifilmSession};
    use crate::ptp::session::Event;
    use crate::transport::TransportError;

    struct ProbeSession {
        inner: SimFujifilmSession,
        now: Instant,
        poll_cost: Duration,
        fail_after_initiate: Option<SessionError>,
        initiated: bool,
        drain_poll_timeouts: Vec<Duration>,
    }

    impl ProbeSession {
        fn new(config: SimFujifilmConfig, poll_cost: Duration) -> Self {
            Self {
                inner: SimFujifilmSession::new(config),
                now: Instant::now(),
                poll_cost,
                fail_after_initiate: None,
                initiated: false,
                drain_poll_timeouts: Vec::new(),
            }
        }
    }

    impl PtpSession for ProbeSession {
        fn now(&self) -> Instant {
            self.now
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
        ) -> Result<Outcome, SessionError> {
            if operation == op::INITIATE_CAPTURE {
                self.initiated = true;
            }
            self.inner.transaction(operation, params, data_out).await
        }

        async fn receive_bounded(
            &mut self, operation: u16, params: &[u32], max_bytes: usize,
        ) -> Result<Outcome, SessionError> {
            self.inner
                .receive_bounded(operation, params, max_bytes)
                .await
        }

        async fn transaction_within(
            &mut self, limit: Duration, operation: u16, params: &[u32], data_out: Option<&[u8]>,
        ) -> Result<Outcome, SessionError> {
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
            if self.initiated {
                if let Some(err) = self.fail_after_initiate.take() {
                    return Err(err);
                }
                self.now += self.poll_cost;
            } else {
                self.drain_poll_timeouts.push(timeout);
            }
            self.inner.poll_event_within(timeout).await
        }
    }

    fn probe_config(poll_interval: Duration) -> FujifilmConfig {
        FujifilmConfig {
            poll_interval,
            live_view_timeout: Duration::from_secs(1),
            capture_timeout: Duration::from_secs(1),
            event_poll_timeout: Duration::from_millis(50),
            max_still_bytes: 1024 * 1024,
            live_view_method: LiveViewMethod::Auto,
        }
    }

    #[tokio::test]
    async fn capture_still_drains_stale_events_before_initiate_capture() {
        for stale_count in [1, MAX_EVENT_DRAIN] {
            let mut session = ProbeSession::new(SimFujifilmConfig::default(), Duration::ZERO);
            let cfg = probe_config(Duration::ZERO);
            let max_poll = cfg.event_poll_timeout;
            let still = FujifilmCamera::run(&mut session, cfg, async |cam| {
                for i in 0..stale_count {
                    cam.session_mut().inner.push_event(Event {
                        code: event::OBJECT_ADDED,
                        transaction_id: u32::try_from(i + 1).unwrap(),
                        params: vec![0xDEAD_0001],
                    });
                }
                cam.capture_still().await
            })
            .await
            .unwrap();
            assert_eq!(still.handle, 0x0001_0001);
            let timeouts = &session.drain_poll_timeouts;
            assert!(timeouts.len() > stale_count);
            let bounded = timeouts
                .iter()
                .all(|&t| t > Duration::ZERO && t <= max_poll);
            assert!(bounded);
        }

        // Pre-capture drain failure aborts before `InitiateCapture` is issued.
        let mut drain_err = ProbeSession::new(SimFujifilmConfig::default(), Duration::ZERO);
        let cfg = probe_config(Duration::ZERO);
        let err = FujifilmCamera::run(&mut drain_err, cfg, async |cam| {
            cam.session_mut()
                .inner
                .set_fail_poll_event(Some(SessionError::Transport(TransportError::Timeout)));
            cam.capture_still().await
        })
        .await
        .unwrap_err();
        assert_eq!(
            err,
            FujifilmError::Session(SessionError::Transport(TransportError::Timeout))
        );
        let commands = drain_err.inner.commands();
        assert!(
            !commands
                .iter()
                .any(|cmd| cmd.operation == op::INITIATE_CAPTURE)
        );

        // Zero capture budget stops pre-capture drain on `ProbeSession` with `CaptureTimeout`.
        let mut no_state = SimFujifilmConfig::default();
        no_state
            .device_info
            .device_properties_supported
            .retain(|p| *p != prop::CAPTURE_STATE);
        let mut expired = ProbeSession::new(no_state, Duration::ZERO);
        let expired_cfg = FujifilmConfig {
            capture_timeout: Duration::ZERO,
            ..probe_config(Duration::ZERO)
        };
        let err = FujifilmCamera::run(&mut expired, expired_cfg, async |cam| {
            cam.capture_still().await
        })
        .await
        .unwrap_err();
        assert_eq!(
            err,
            FujifilmError::CaptureTimeout {
                timeout: Duration::ZERO,
            }
        );
        assert_eq!(expired.drain_poll_timeouts, [Duration::from_millis(50)]);
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_captured_handle_subtracts_poll_elapsed_and_reports_poll_error() {
        let sim_cfg = SimFujifilmConfig {
            capture_event_delay: 1,
            ..SimFujifilmConfig::default()
        };
        let cfg = probe_config(Duration::from_millis(50));

        // Poll shorter than `poll_interval` sleeps only the remaining delta (50 - 15 = 35 ms).
        let mut partial = ProbeSession::new(sim_cfg.clone(), Duration::from_millis(15));
        let start = tokio::time::Instant::now();
        let still = FujifilmCamera::run(&mut partial, cfg.clone(), async |cam| {
            cam.capture_still().await
        })
        .await
        .unwrap();
        assert_eq!(still.handle, 0x0001_0001);
        let slept = start.elapsed();
        assert!(
            (Duration::from_millis(35)..=Duration::from_millis(36)).contains(&slept),
            "{slept:?}"
        );

        // Poll at least as slow as `poll_interval` skips the retry sleep completely.
        let mut full = ProbeSession::new(sim_cfg, Duration::from_millis(60));
        let start = tokio::time::Instant::now();
        let still = FujifilmCamera::run(&mut full, cfg, async |cam| cam.capture_still().await)
            .await
            .unwrap();
        assert_eq!(still.handle, 0x0001_0001);
        assert_eq!(start.elapsed(), Duration::ZERO);

        // Post-`InitiateCapture` poll failure surfaces from `wait_for_captured_handle` and
        // exercises the remaining `PtpSession` forwarding methods on `ProbeSession`.
        let mut post_err = ProbeSession::new(SimFujifilmConfig::default(), Duration::ZERO);
        post_err.fail_after_initiate = Some(SessionError::Transport(TransportError::Timeout));
        let err = FujifilmCamera::run(&mut post_err, probe_config(Duration::ZERO), async |cam| {
            assert_eq!(cam.session_mut().poll_event().await.unwrap(), None);
            cam.session_mut()
                .transaction_within(
                    Duration::from_secs(1),
                    op::GET_DEVICE_PROP_VALUE,
                    &[u32::from(prop::USB_MODE.0)],
                    None,
                )
                .await
                .unwrap();
            cam.capture_still().await
        })
        .await
        .unwrap_err();
        assert_eq!(
            err,
            FujifilmError::Session(SessionError::Transport(TransportError::Timeout))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn sim_session_wait_for_captured_handle_sleeps_and_propagates_poll_error() {
        let mut session = SimFujifilmSession::new(SimFujifilmConfig {
            capture_event_delay: 1,
            ..SimFujifilmConfig::default()
        });
        let cfg = probe_config(Duration::from_millis(10));
        let err = FujifilmCamera::run(&mut session, cfg, async |cam| {
            let still = cam.capture_still().await.unwrap();
            assert_eq!(still.handle, 0x0001_0001);
            cam.session_mut()
                .set_fail_poll_event(Some(SessionError::Transport(TransportError::Timeout)));
            let started = cam.session_mut().now();
            cam.wait_for_captured_handle(started, Duration::from_secs(1))
                .await
        })
        .await
        .unwrap_err();
        assert_eq!(
            err,
            FujifilmError::Session(SessionError::Transport(TransportError::Timeout))
        );
    }

    #[tokio::test]
    async fn connect_fujifilm_bounds_handshake_event_drain_by_live_view_timeout() {
        let mut bounded_probe = ProbeSession::new(SimFujifilmConfig::default(), Duration::ZERO);
        let bounded_cfg = FujifilmConfig {
            live_view_timeout: Duration::from_millis(10),
            event_poll_timeout: Duration::from_millis(50),
            ..probe_config(Duration::ZERO)
        };
        FujifilmCamera::run(&mut bounded_probe, bounded_cfg, async |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(bounded_probe.drain_poll_timeouts.len(), 1);
        let poll = bounded_probe.drain_poll_timeouts[0];
        assert!(poll > Duration::ZERO && poll <= Duration::from_millis(10));

        // Exhausted `live_view_timeout` stops handshake draining without emitting `CaptureTimeout`.
        let mut no_props = SimFujifilmConfig::default();
        no_props.device_info.device_properties_supported.clear();
        let zero_cfg = FujifilmConfig {
            live_view_timeout: Duration::ZERO,
            event_poll_timeout: Duration::from_millis(50),
            ..probe_config(Duration::ZERO)
        };

        let mut zero_probe = ProbeSession::new(no_props.clone(), Duration::ZERO);
        zero_probe.inner.push_event(Event {
            code: event::CAPTURE_COMPLETE,
            transaction_id: 1,
            params: Vec::new(),
        });
        FujifilmCamera::run(&mut zero_probe, zero_cfg.clone(), async |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(zero_probe.drain_poll_timeouts, Vec::<Duration>::new());

        let mut zero_sim = SimFujifilmSession::new(no_props);
        zero_sim.push_event(Event {
            code: event::CAPTURE_COMPLETE,
            transaction_id: 1,
            params: Vec::new(),
        });
        FujifilmCamera::run(&mut zero_sim, zero_cfg, async |_| Ok(()))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn sim_session_drain_queued_events_respects_capture_budget() {
        let mut sim_cfg = SimFujifilmConfig::default();
        sim_cfg
            .device_info
            .device_properties_supported
            .retain(|p| *p != prop::CAPTURE_STATE);
        let mut session = SimFujifilmSession::new(sim_cfg.clone());
        let cfg = FujifilmConfig {
            capture_timeout: Duration::ZERO,
            ..probe_config(Duration::ZERO)
        };
        let err = FujifilmCamera::run(&mut session, cfg, async |cam| cam.capture_still().await)
            .await
            .unwrap_err();
        assert_eq!(
            err,
            FujifilmError::CaptureTimeout {
                timeout: Duration::ZERO,
            }
        );
        let commands = session.commands();
        assert!(
            !commands
                .iter()
                .any(|cmd| cmd.operation == op::INITIATE_CAPTURE)
        );

        let mut err_session = SimFujifilmSession::new(sim_cfg);
        let err = FujifilmCamera::run(
            &mut err_session,
            probe_config(Duration::ZERO),
            async |cam| {
                cam.session_mut()
                    .set_fail_poll_event(Some(SessionError::Transport(TransportError::Timeout)));
                cam.capture_still().await
            },
        )
        .await
        .unwrap_err();
        assert_eq!(
            err,
            FujifilmError::Session(SessionError::Transport(TransportError::Timeout))
        );
    }
}
