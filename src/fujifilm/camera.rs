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
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::time::sleep;

use super::codes::{PTP_VENDOR_FUJI, capture_state, handle, op, prop, response};
use super::error::FujifilmError;
use super::events::{
    FujifilmEvent, classify_event, parse_device_info, parse_device_prop_desc, parse_object_info,
    parse_prop_scalar, prop_desc_scalars,
};
use super::live_view::{MAX_RESPONSE_BYTES, decode_live_view_slice, validate_live_view_jpeg};
use crate::ptp::codes::{PTP_VENDOR_MICROSOFT, PTP_VENDOR_MTP};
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
#[non_exhaustive]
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
    /// event draining, [`FujifilmCamera::pump_events`] (clamped to the remaining
    /// `live_view_timeout` budget via `event_poll_timeout.min(rem)`), and while awaiting capture
    /// events.
    pub event_poll_timeout: Duration,
    /// Maximum accepted SDRAM still size in bytes passed to [`PtpSession::receive_bounded`].
    pub max_still_bytes: usize,
    /// Live-view fetch strategy on handle `0x80000001`.
    pub live_view_method: LiveViewMethod,
    /// Whether to accept Microsoft/MTP PTP vendor extension aliases (`0x0000_0006` and
    /// `0xFFFF_FFFF`) when required PTP operations and Fujifilm tether properties are advertised.
    ///
    /// Defaults to `false` so generic callers without independent USB VID verification fail
    /// closed with [`FujifilmError::IdentityUnverified`].
    pub allow_mtp_alias: bool,
}

impl FujifilmConfig {
    /// Creates a configuration with the supplied retry pause, live-view budget, and capture
    /// budget, defaulting `allow_mtp_alias` to `false`.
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
            allow_mtp_alias: false,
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

    async fn fetch_live_view_raw(&mut self) -> Result<Vec<u8>, FujifilmError> {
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
            Ok(ok) => Ok(ok.data),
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

    async fn next_live_view_raw(&mut self) -> Result<Vec<u8>, FujifilmError> {
        let started = self.session.now();
        let limit = self.config.live_view_timeout;
        while !remaining(&self.session, started, limit).is_zero() {
            match self.fetch_live_view_raw().await {
                Err(FujifilmError::LiveViewNotReady) => {
                    pause_within(&self.session, &self.config, started, limit).await;
                }
                other => return other,
            }
        }
        Err(FujifilmError::LiveViewNotReady)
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
        let raw = self.fetch_live_view_raw().await?;
        Ok(validate_live_view_jpeg(raw)?)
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
        let raw = self.next_live_view_raw().await?;
        Ok(validate_live_view_jpeg(raw)?)
    }

    /// Fetches the next live-view JPEG frame directly into a single `Arc<[u8]>` allocation.
    pub(crate) async fn next_live_view_arc(&mut self) -> Result<Arc<[u8]>, FujifilmError> {
        let raw = self.next_live_view_raw().await?;
        Ok(Arc::from(decode_live_view_slice(&raw)?))
    }

    /// Polls pending PTP interrupt events (up to 32) within [`FujifilmConfig::live_view_timeout`]
    /// using [`FujifilmConfig::event_poll_timeout`] clamped to the remaining budget, and refreshes
    /// any changed tracked properties under the same budget.
    ///
    /// # Errors
    ///
    /// [`FujifilmError::Session`] or [`FujifilmError::PropParse`] if polling or refreshing a
    /// changed property fails.
    pub async fn pump_events(&mut self) -> Result<Vec<FujifilmEvent>, FujifilmError> {
        let started = self.session.now();
        let limit = self.config.live_view_timeout;
        let mut events = Vec::new();
        for _ in 0..MAX_EVENT_DRAIN {
            let rem = remaining_at(self.session.now(), started, limit);
            if rem.is_zero() {
                break;
            }
            let poll_timeout = self.config.event_poll_timeout.min(rem);
            let Some(raw) = self.session.poll_event_within(poll_timeout).await? else {
                break;
            };
            let classified = classify_event(&raw);
            let changed_prop = match classified {
                FujifilmEvent::DevicePropChanged { code } => Some(code),
                _ => None,
            };
            events.push(classified);
            if let Some(code) = changed_prop {
                match self
                    .refresh_tracked_prop(code, started, limit, BusyTimeout::LiveViewNotReady)
                    .await
                {
                    Ok(()) => {}
                    Err(FujifilmError::Session(SessionError::Response {
                        code: response::DEVICE_BUSY,
                        ..
                    })) => break,
                    Err(err) => return Err(err),
                }
            }
        }
        Ok(events)
    }

    async fn refresh_tracked_prop(
        &mut self, code: DevicePropCode, started: Instant, limit: Duration, on_timeout: BusyTimeout,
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
            *slot = Some(
                read_prop_u32(
                    &mut self.session,
                    &self.config,
                    code,
                    started,
                    limit,
                    on_timeout,
                )
                .await?,
            );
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
                BusyTimeout::CaptureTimeout(limit),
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
                        match self
                            .refresh_tracked_prop(
                                code,
                                started,
                                limit,
                                BusyTimeout::CaptureTimeout(limit),
                            )
                            .await
                        {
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
    let has_fuji_tether_prop = supports_prop(&device, prop::USB_MODE)
        || supports_prop(&device, prop::TETHER_MODE)
        || supports_prop(&device, prop::CAPTURE_STATE);
    match device.vendor_extension_id {
        PTP_VENDOR_MICROSOFT | PTP_VENDOR_MTP if !config.allow_mtp_alias => {
            return Err(FujifilmError::IdentityUnverified);
        }
        PTP_VENDOR_MICROSOFT | PTP_VENDOR_MTP
            if core_supported && lv_supported && has_fuji_tether_prop => {}
        PTP_VENDOR_FUJI if core_supported && lv_supported => {}
        _ => return Err(FujifilmError::Unsupported),
    }
    let active_lv_op = match config.live_view_method {
        LiveViewMethod::GetThumb => op::GET_THUMB,
        LiveViewMethod::Auto if has_thumb => op::GET_THUMB,
        LiveViewMethod::GetObject | LiveViewMethod::Auto => op::GET_OBJECT,
    };

    let started = session.now();
    if supports_prop(&device, prop::USB_MODE) {
        let (value, restore) =
            ensure_prop_mode(session, config, started, prop::USB_MODE, 1).await?;
        state.usb_mode = Some(value);
        plan.restore_usb_mode = restore;
    }
    if supports_prop(&device, prop::TETHER_MODE) {
        let (value, restore) =
            ensure_prop_mode(session, config, started, prop::TETHER_MODE, 1).await?;
        state.tether_mode = Some(value);
        plan.restore_tether_mode = restore;
    }
    if supports_prop(&device, prop::CAPTURE_STATE) {
        state.capture_state = Some(
            read_prop_u32(
                session,
                config,
                prop::CAPTURE_STATE,
                started,
                config.live_view_timeout,
                BusyTimeout::LiveViewNotReady,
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
                started,
                config.live_view_timeout,
                BusyTimeout::LiveViewNotReady,
            )
            .await?,
        );
    }
    let _ = drain_queued_events(
        session,
        config.event_poll_timeout,
        started,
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
    session: &mut S, config: &FujifilmConfig, started: Instant, code: DevicePropCode, target: u8,
) -> Result<(u32, Option<Vec<u8>>), FujifilmError> {
    let outcome = retry_busy(
        session,
        config,
        started,
        config.live_view_timeout,
        RetryOp::GetPropDesc(u32::from(code.0)),
        BusyTimeout::LiveViewNotReady,
    )
    .await?;
    let desc = parse_device_prop_desc(&outcome.data)?;
    let (current, target_bytes, prior_bytes) = prop_desc_scalars(&desc, target)?;
    if current == u32::from(target) {
        return Ok((current, None));
    }
    set_prop_retry(session, config, started, code, &target_bytes).await?;
    Ok((u32::from(target), Some(prior_bytes)))
}

async fn read_prop_u32<S: PtpSession>(
    session: &mut S, config: &FujifilmConfig, code: DevicePropCode, started: Instant,
    limit: Duration, on_timeout: BusyTimeout,
) -> Result<u32, FujifilmError> {
    let outcome = retry_busy(
        session,
        config,
        started,
        limit,
        RetryOp::GetPropValue(u32::from(code.0)),
        on_timeout,
    )
    .await?;
    Ok(parse_prop_scalar(&outcome.data)?)
}

async fn set_prop_retry<S: PtpSession>(
    session: &mut S, config: &FujifilmConfig, started: Instant, code: DevicePropCode,
    payload: &[u8],
) -> Result<(), FujifilmError> {
    retry_busy(
        session,
        config,
        started,
        config.live_view_timeout,
        RetryOp::SetPropValue(u32::from(code.0), payload),
        BusyTimeout::LiveViewNotReady,
    )
    .await?;
    Ok(())
}

/// Writes `code` at least once even if `live_view_timeout` is zero or expired, retrying
/// `DeviceBusy` (`0x2019`) only while time remains in `(started, live_view_timeout)`.
async fn set_prop_at_least_once<S: PtpSession>(
    session: &mut S, config: &FujifilmConfig, started: Instant, code: DevicePropCode,
    payload: &[u8],
) -> Result<(), FujifilmError> {
    let limit = config.live_view_timeout;
    loop {
        match session
            .transaction(
                op::SET_DEVICE_PROP_VALUE,
                &[u32::from(code.0)],
                Some(payload),
            )
            .await
        {
            Ok(_) => return Ok(()),
            Err(
                err @ SessionError::Response {
                    code: response::DEVICE_BUSY,
                    ..
                },
            ) => {
                if remaining(session, started, limit).is_zero() {
                    return Err(err.into());
                }
                pause_within(session, config, started, limit).await;
            }
            Err(err) => return Err(err.into()),
        }
    }
}

#[derive(Clone, Copy)]
enum RetryOp<'a> {
    GetPropDesc(u32),
    GetPropValue(u32),
    SetPropValue(u32, &'a [u8]),
}

#[derive(Clone, Copy)]
enum BusyTimeout {
    LiveViewNotReady,
    CaptureTimeout(Duration),
}

/// Retries a `DeviceBusy` (`0x2019`) transaction within `(started, limit)`.
///
/// On a positive `limit`, attempts at least once even if `started` already reached `limit`.
/// On a zero `limit`, returns `on_timeout` without fabricating a `DEVICE_BUSY` response.
/// When the camera actually answered `DEVICE_BUSY`, preserves its response parameters.
async fn retry_busy<S: PtpSession>(
    session: &mut S, config: &FujifilmConfig, started: Instant, limit: Duration, op: RetryOp<'_>,
    on_timeout: BusyTimeout,
) -> Result<Outcome, FujifilmError> {
    let mut last_busy_params = Vec::new();
    let mut attempted = false;
    while !limit.is_zero() && (!attempted || !remaining(session, started, limit).is_zero()) {
        attempted = true;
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
            Err(SessionError::Response {
                code: response::DEVICE_BUSY,
                params,
            }) => {
                last_busy_params = params;
                pause_within(session, config, started, limit).await;
            }
            Err(err) => return Err(err.into()),
        }
    }
    if attempted {
        return Err(SessionError::Response {
            code: response::DEVICE_BUSY,
            params: last_busy_params,
        }
        .into());
    }
    Err(match on_timeout {
        BusyTimeout::LiveViewNotReady => FujifilmError::LiveViewNotReady,
        BusyTimeout::CaptureTimeout(timeout) => FujifilmError::CaptureTimeout { timeout },
    })
}

async fn teardown<S: PtpSession>(
    session: &mut S, config: &FujifilmConfig, plan: &TeardownPlan,
) -> Result<(), FujifilmError> {
    let started = session.now();
    let mut first = Ok(());
    if let Some(prior) = &plan.restore_tether_mode
        && session.is_open()
    {
        keep_first(
            &mut first,
            set_prop_at_least_once(session, config, started, prop::TETHER_MODE, prior).await,
        );
    }
    if let Some(prior) = &plan.restore_usb_mode
        && session.is_open()
    {
        keep_first(
            &mut first,
            set_prop_at_least_once(session, config, started, prop::USB_MODE, prior).await,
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
    use crate::fujifilm::codes::{event, tether_mode, usb_mode};
    use crate::fujifilm::sim::{SimFujifilmConfig, SimFujifilmSession};
    use crate::ptp::session::Event;
    use crate::transport::TransportError;

    struct ProbeSession {
        inner: SimFujifilmSession,
        now: Instant,
        poll_cost: Duration,
        advance_before_initiate: bool,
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
                advance_before_initiate: false,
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
                if self.advance_before_initiate {
                    self.now += self.poll_cost;
                }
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
            allow_mtp_alias: false,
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

    #[tokio::test]
    async fn pump_events_uses_bounded_non_zero_poll_timeout_and_stops_when_exhausted() {
        // `ProbeSession` verifies exact non-zero clamped timeouts passed to `poll_event_within`.
        let mut probe = ProbeSession::new(SimFujifilmConfig::default(), Duration::from_millis(40));
        probe.advance_before_initiate = true;
        let cfg = FujifilmConfig {
            live_view_timeout: Duration::from_millis(100),
            event_poll_timeout: Duration::from_millis(50),
            ..probe_config(Duration::ZERO)
        };
        FujifilmCamera::run(&mut probe, cfg, async |cam| {
            cam.session_mut().drain_poll_timeouts.clear();
            cam.session_mut().inner.set_battery_level(42);
            cam.session_mut().inner.push_event(Event {
                code: event::CAPTURE_COMPLETE,
                transaction_id: 1,
                params: Vec::new(),
            });
            cam.session_mut().inner.push_event(Event {
                code: event::DEVICE_PROP_CHANGED,
                transaction_id: 2,
                params: vec![u32::from(prop::BATTERY_LEVEL.0)],
            });
            cam.session_mut().inner.push_event(Event {
                code: event::CAPTURE_COMPLETE,
                transaction_id: 3,
                params: Vec::new(),
            });
            cam.session_mut().inner.push_event(Event {
                code: event::CAPTURE_COMPLETE,
                transaction_id: 4,
                params: Vec::new(),
            });
            let drained = cam.pump_events().await.unwrap();
            assert_eq!(drained.len(), 3);
            assert_eq!(cam.battery_level(), Some(42));
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            probe.drain_poll_timeouts,
            [
                Duration::from_millis(50),
                Duration::from_millis(50),
                Duration::from_millis(20),
            ]
        );

        // When `poll_event_within` exhausts the budget on a `DevicePropChanged` event,
        // `pump_events` still attempts one property refresh on a positive budget before breaking.
        let mut exact = ProbeSession::new(SimFujifilmConfig::default(), Duration::from_millis(40));
        exact.advance_before_initiate = true;
        let exact_cfg = FujifilmConfig {
            live_view_timeout: Duration::from_millis(40),
            event_poll_timeout: Duration::from_millis(50),
            ..probe_config(Duration::ZERO)
        };
        FujifilmCamera::run(&mut exact, exact_cfg, async |cam| {
            cam.session_mut().drain_poll_timeouts.clear();
            cam.session_mut().inner.set_battery_level(12);
            cam.session_mut().inner.push_event(Event {
                code: event::DEVICE_PROP_CHANGED,
                transaction_id: 5,
                params: vec![u32::from(prop::BATTERY_LEVEL.0)],
            });
            let drained = cam.pump_events().await.unwrap();
            assert_eq!(
                drained,
                [FujifilmEvent::DevicePropChanged {
                    code: prop::BATTERY_LEVEL,
                }]
            );
            assert_eq!(cam.battery_level(), Some(12));
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(exact.drain_poll_timeouts, [Duration::from_millis(40)]);
    }

    #[tokio::test]
    async fn zero_timeout_retry_busy_follows_busy_contract() {
        let mut session = SimFujifilmSession::new(SimFujifilmConfig::default());
        session.open().await.unwrap();
        let started = session.now();
        let cfg = probe_config(Duration::ZERO);
        assert_eq!(
            retry_busy(
                &mut session,
                &cfg,
                started,
                Duration::ZERO,
                RetryOp::GetPropValue(u32::from(prop::BATTERY_LEVEL.0)),
                BusyTimeout::LiveViewNotReady,
            )
            .await,
            Err(FujifilmError::LiveViewNotReady)
        );
        assert_eq!(
            retry_busy(
                &mut session,
                &cfg,
                started,
                Duration::ZERO,
                RetryOp::GetPropValue(u32::from(prop::BATTERY_LEVEL.0)),
                BusyTimeout::CaptureTimeout(Duration::ZERO),
            )
            .await,
            Err(FujifilmError::CaptureTimeout {
                timeout: Duration::ZERO,
            })
        );
        assert_eq!(session.commands(), []);
        session.close().await.unwrap();

        // Also cover `BusyTimeout::CaptureTimeout` on the `&mut SimFujifilmSession` instantiation
        // used by `FujifilmCamera::run`.
        FujifilmCamera::run(&mut session, cfg.clone(), async |cam| {
            let started = cam.session_mut().now();
            assert_eq!(
                retry_busy(
                    cam.session_mut(),
                    &cfg,
                    started,
                    Duration::ZERO,
                    RetryOp::GetPropValue(u32::from(prop::BATTERY_LEVEL.0)),
                    BusyTimeout::CaptureTimeout(Duration::ZERO),
                )
                .await,
                Err(FujifilmError::CaptureTimeout {
                    timeout: Duration::ZERO,
                })
            );
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn teardown_attempts_restore_writes_even_with_zero_timeout() {
        let cfg = probe_config(Duration::ZERO);
        let mut teardown_sim = SimFujifilmSession::new(SimFujifilmConfig::default());
        FujifilmCamera::run(&mut teardown_sim, cfg.clone(), async |cam| {
            cam.config.live_view_timeout = Duration::ZERO;
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(teardown_sim.tether_mode(), Some(tether_mode::OFF));
        assert_eq!(teardown_sim.usb_mode(), Some(usb_mode::CAMERA));

        // `DEVICE_BUSY` during zero-timeout `teardown` stops after one attempt per property,
        // preserving the real `DEVICE_BUSY` response parameters.
        let busy_param = SessionError::Response {
            code: response::DEVICE_BUSY,
            params: vec![4],
        };
        let mut busy_teardown = SimFujifilmSession::new(SimFujifilmConfig {
            fail_prop: Some((prop::TETHER_MODE, tether_mode::OFF, busy_param.clone())),
            ..SimFujifilmConfig::default()
        });
        assert_eq!(
            FujifilmCamera::run(&mut busy_teardown, cfg.clone(), async |cam| {
                cam.config.live_view_timeout = Duration::ZERO;
                Ok(())
            })
            .await,
            Err(FujifilmError::Session(busy_param))
        );
        assert_eq!(busy_teardown.usb_mode(), Some(usb_mode::CAMERA));
        assert_eq!(
            busy_teardown
                .commands()
                .iter()
                .filter(|cmd| cmd.operation == op::SET_DEVICE_PROP_VALUE)
                .count(),
            4
        );

        // Positive `live_view_timeout` retries `DEVICE_BUSY` during `teardown` and succeeds.
        let mut retry_teardown = SimFujifilmSession::new(SimFujifilmConfig {
            fail_nth: Some((
                op::SET_DEVICE_PROP_VALUE,
                3,
                SessionError::Response {
                    code: response::DEVICE_BUSY,
                    params: Vec::new(),
                },
            )),
            ..SimFujifilmConfig::default()
        });
        FujifilmCamera::run(&mut retry_teardown, cfg, noop_body)
            .await
            .unwrap();
        assert_eq!(retry_teardown.tether_mode(), Some(tether_mode::OFF));
        assert_eq!(retry_teardown.usb_mode(), Some(usb_mode::CAMERA));
        assert_eq!(
            retry_teardown
                .commands()
                .iter()
                .filter(|cmd| cmd.operation == op::SET_DEVICE_PROP_VALUE)
                .count(),
            5
        );
    }

    #[tokio::test]
    async fn pump_events_breaks_on_device_busy_property_refresh() {
        crate::fujifilm::tests::reset_clock();
        let mut cfg = SimFujifilmConfig {
            fail_get_prop: Some((
                prop::BATTERY_LEVEL,
                SessionError::Response {
                    code: response::DEVICE_BUSY,
                    params: vec![3],
                },
            )),
            ..SimFujifilmConfig::default()
        };
        cfg.device_info
            .device_properties_supported
            .retain(|p| *p != prop::BATTERY_LEVEL);
        let mut session =
            SimFujifilmSession::new(cfg).with_clock(crate::fujifilm::tests::stepping_clock);
        let short_cfg = FujifilmConfig {
            live_view_timeout: Duration::from_millis(25),
            ..probe_config(Duration::ZERO)
        };
        FujifilmCamera::run(&mut session, short_cfg, async |cam| {
            cam.session_mut().push_event(Event {
                code: event::DEVICE_PROP_CHANGED,
                transaction_id: 7,
                params: vec![u32::from(prop::BATTERY_LEVEL.0)],
            });
            cam.session_mut().push_event(Event {
                code: event::CAPTURE_COMPLETE,
                transaction_id: 8,
                params: Vec::new(),
            });
            let drained = cam.pump_events().await.unwrap();
            assert_eq!(
                drained,
                [FujifilmEvent::DevicePropChanged {
                    code: prop::BATTERY_LEVEL,
                }]
            );
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn pump_events_probe_covers_empty_cap_and_error_paths() {
        // Empty queue hits `None => break`, and `MAX_EVENT_DRAIN` events hits normal loop exit.
        let mut probe = ProbeSession::new(SimFujifilmConfig::default(), Duration::ZERO);
        FujifilmCamera::run(&mut probe, probe_config(Duration::ZERO), async |cam| {
            assert_eq!(cam.pump_events().await.unwrap(), Vec::new());
            for i in 0..MAX_EVENT_DRAIN {
                cam.session_mut().inner.push_event(Event {
                    code: event::CAPTURE_COMPLETE,
                    transaction_id: u32::try_from(i + 1).unwrap(),
                    params: Vec::new(),
                });
            }
            assert_eq!(cam.pump_events().await.unwrap().len(), MAX_EVENT_DRAIN);
            Ok(())
        })
        .await
        .unwrap();

        // Poll transport failure propagates from `poll_event_within(...)?`.
        let mut poll_err = ProbeSession::new(SimFujifilmConfig::default(), Duration::ZERO);
        let err = FujifilmCamera::run(&mut poll_err, probe_config(Duration::ZERO), async |cam| {
            cam.session_mut()
                .inner
                .set_fail_poll_event(Some(SessionError::Transport(TransportError::Disconnected)));
            cam.pump_events().await
        })
        .await
        .unwrap_err();
        assert_eq!(
            err,
            FujifilmError::Session(SessionError::Transport(TransportError::Disconnected))
        );

        // Property refresh failures (both non-busy PTP response and transport error) propagate.
        for refresh_err in [
            SessionError::Response {
                code: ResponseCode::ACCESS_DENIED.code(),
                params: Vec::new(),
            },
            SessionError::Transport(TransportError::Timeout),
        ] {
            let mut prop_cfg = SimFujifilmConfig {
                fail_get_prop: Some((prop::BATTERY_LEVEL, refresh_err.clone())),
                ..SimFujifilmConfig::default()
            };
            prop_cfg
                .device_info
                .device_properties_supported
                .retain(|p| *p != prop::BATTERY_LEVEL);
            let mut prop_err = ProbeSession::new(prop_cfg, Duration::ZERO);
            let err =
                FujifilmCamera::run(&mut prop_err, probe_config(Duration::ZERO), async |cam| {
                    cam.session_mut().inner.push_event(Event {
                        code: event::DEVICE_PROP_CHANGED,
                        transaction_id: 9,
                        params: vec![u32::from(prop::BATTERY_LEVEL.0)],
                    });
                    cam.pump_events().await
                })
                .await
                .unwrap_err();
            assert_eq!(err, FujifilmError::Session(refresh_err));
        }
    }

    #[tokio::test]
    async fn pump_events_on_sim_session_refreshes_and_respects_budget() {
        // Canonical `SimFujifilmSession`: normal poll + `DevicePropChanged` refresh.
        let mut sim = SimFujifilmSession::new(SimFujifilmConfig::default());
        FujifilmCamera::run(&mut sim, probe_config(Duration::ZERO), async |cam| {
            cam.session_mut().set_battery_level(71);
            cam.session_mut().push_event(Event {
                code: event::CAPTURE_COMPLETE,
                transaction_id: 3,
                params: Vec::new(),
            });
            cam.session_mut().push_event(Event {
                code: event::DEVICE_PROP_CHANGED,
                transaction_id: 4,
                params: vec![u32::from(prop::BATTERY_LEVEL.0)],
            });
            let drained = cam.pump_events().await.unwrap();
            assert_eq!(drained.len(), 2);
            assert_eq!(cam.battery_level(), Some(71));
            Ok(())
        })
        .await
        .unwrap();

        // Canonical `SimFujifilmSession`: exhausted `live_view_timeout` breaks immediately.
        let mut no_props = SimFujifilmConfig::default();
        no_props.device_info.device_properties_supported.clear();
        let mut zero_sim = SimFujifilmSession::new(no_props);
        let zero_cfg = FujifilmConfig {
            live_view_timeout: Duration::ZERO,
            ..probe_config(Duration::ZERO)
        };
        FujifilmCamera::run(&mut zero_sim, zero_cfg, async |cam| {
            cam.session_mut().push_event(Event {
                code: event::CAPTURE_COMPLETE,
                transaction_id: 5,
                params: Vec::new(),
            });
            assert_eq!(cam.pump_events().await.unwrap(), Vec::new());
            Ok(())
        })
        .await
        .unwrap();
    }

    async fn noop_body<S: PtpSession>(
        _cam: &mut FujifilmCamera<&mut S>,
    ) -> Result<(), FujifilmError> {
        Ok(())
    }

    #[tokio::test]
    async fn mtp_alias_opt_in_requires_ops_and_fujifilm_tether_property() {
        assert!(!FujifilmConfig::default().allow_mtp_alias);
        let allowed_cfg = FujifilmConfig {
            allow_mtp_alias: true,
            ..probe_config(Duration::ZERO)
        };

        // Opt-in accepts both aliases when any Fujifilm tether property is present.
        for (alias, tether_prop) in [
            (0x0000_0006, prop::USB_MODE),
            (u32::MAX, prop::TETHER_MODE),
            (0x0000_0006, prop::CAPTURE_STATE),
        ] {
            let mut sim_cfg = SimFujifilmConfig::default();
            sim_cfg.device_info.vendor_extension_id = alias;
            sim_cfg.device_info.device_properties_supported = vec![tether_prop];
            let mut session = SimFujifilmSession::new(sim_cfg);
            FujifilmCamera::run(&mut session, allowed_cfg.clone(), noop_body)
                .await
                .unwrap();
        }

        // MTP playback-only device lacking Fujifilm tether properties fails with `Unsupported`.
        for alias in [0x0000_0006, u32::MAX] {
            let mut playback = SimFujifilmConfig::default();
            playback.device_info.vendor_extension_id = alias;
            playback.device_info.device_properties_supported = vec![prop::BATTERY_LEVEL];
            let mut session = SimFujifilmSession::new(playback);
            assert_eq!(
                FujifilmCamera::run(&mut session, allowed_cfg.clone(), noop_body).await,
                Err(FujifilmError::Unsupported)
            );
        }

        // Missing required core op or required `GetThumb` fails with `Unsupported` even opted in.
        let mut missing_core = SimFujifilmConfig::default();
        missing_core.device_info.vendor_extension_id = 0x0000_0006;
        missing_core
            .device_info
            .operations_supported
            .retain(|c| c.0 != op::GET_OBJECT);
        let mut core_session = SimFujifilmSession::new(missing_core);
        assert_eq!(
            FujifilmCamera::run(&mut core_session, allowed_cfg.clone(), noop_body).await,
            Err(FujifilmError::Unsupported)
        );

        let mut missing_thumb = SimFujifilmConfig::default();
        missing_thumb.device_info.vendor_extension_id = u32::MAX;
        missing_thumb
            .device_info
            .operations_supported
            .retain(|c| c.0 != op::GET_THUMB);
        let mut thumb_session = SimFujifilmSession::new(missing_thumb);
        let thumb_cfg = FujifilmConfig {
            live_view_method: LiveViewMethod::GetThumb,
            ..allowed_cfg
        };
        assert_eq!(
            FujifilmCamera::run(&mut thumb_session, thumb_cfg, noop_body).await,
            Err(FujifilmError::Unsupported)
        );
    }
}
