//! Connected Nikon camera driver: handshake, live view, events, and SDRAM still capture.
//!
//! The handshake, `LiveViewProhibit` (`0xD1A4`) check, `EndLiveView` (`0x9202`) teardown,
//! SDRAM still capture (`0x90C0` / `0x1009` / `0x90C3`), and cancellation caveat are specified
//! in `docs/architecture.md`, "Nikon PTP driver contract".
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/library.c`, `ptp.c` (Nikon live view, `GetEvent`, SDRAM capture)
//! - `docs/architecture.md`

use std::fmt;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::time::sleep;

use super::codes::{PTP_VENDOR_NIKON, SDRAM_OBJECT_HANDLE, op, prop, response};
use super::error::NikonError;
use super::events::{EventBatch, NikonEvent, parse_events};
use super::live_view::{MAX_RESPONSE_BYTES, decode_live_view_frame, decode_live_view_slice};
use crate::ptp::codes::{PTP_VENDOR_MICROSOFT, PTP_VENDOR_MTP};
use crate::ptp::session::{Outcome, PtpSession, SessionError};
use crate::ptp::{DeviceInfo, DevicePropCode, ObjectInfo, OperationCode, Reader, ResponseCode};

/// Upper bound on a single downloaded still image from Nikon SDRAM (32 MiB).
pub const MAX_STILL_BYTES: usize = 32 * 1024 * 1024;

/// Upper bound on a single `GetObjectInfo` (`0x1008`) response payload (64 KiB).
const MAX_OBJECT_INFO_BYTES: usize = 64 * 1024;

/// Parameter passed to `InitiateCaptureRecInSdram` (`0x90C0`), matching `libgphoto2`'s
/// `ptp_nikon_capture` SDRAM target sentinel.
const SDRAM_CAPTURE_PARAM: u32 = 0xFFFF_FFFF;

/// Upper bound on pre-capture `GetEvent` (`0x90C7`) drain passes so a continuous event stream
/// cannot wedge [`NikonCamera::capture_still`].
const MAX_EVENT_DRAIN: usize = 32;

/// Nikon vendor operations required to open a live-view and event session.
const REQUIRED_OPERATIONS: [u16; 4] = [
    op::GET_EVENT,
    op::START_LIVE_VIEW,
    op::END_LIVE_VIEW,
    op::GET_LIVE_VIEW_IMG,
];

/// Tunables for [`NikonCamera`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct NikonConfig {
    /// Pause between retry polls for live view, `DeviceReady`, and still capture.
    pub poll_interval: Duration,
    /// Time allowed for `ChangeCameraMode`, `StartLiveView`, `DeviceReady`, and
    /// `GetLiveViewImg` retries on `DeviceBusy` (`0x2019`) or `NotLiveView` (`0xA00B`).
    pub live_view_timeout: Duration,
    /// Time allowed for `InitiateCaptureRecInSdram` and SDRAM object readiness polling.
    pub capture_timeout: Duration,
    /// Whether to accept Microsoft/MTP PTP vendor extension aliases (`0x0000_0006` and
    /// `0xFFFF_FFFF`) when all required Nikon operations are advertised.
    ///
    /// Defaults to `false` so generic callers without independent USB VID verification fail
    /// closed with [`NikonError::IdentityUnverified`].
    pub allow_mtp_alias: bool,
}

impl NikonConfig {
    /// Creates a configuration with explicit retry pause, live-view budget, and still-capture
    /// budget, defaulting `allow_mtp_alias` to `false`.
    #[must_use]
    pub const fn new(
        poll_interval: Duration, live_view_timeout: Duration, capture_timeout: Duration,
    ) -> Self {
        Self {
            poll_interval,
            live_view_timeout,
            capture_timeout,
            allow_mtp_alias: false,
        }
    }
}

impl Default for NikonConfig {
    /// 50 ms retry pauses, 5 s live-view warm-up budget, and 15 s still-capture budget.
    fn default() -> Self {
        Self::new(
            Duration::from_millis(50),
            Duration::from_secs(5),
            Duration::from_secs(15),
        )
    }
}

/// A bounded still image downloaded from Nikon SDRAM or object storage.
///
/// `Debug` omits the raw image bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct CapturedStill {
    /// PTP object handle that held the still image.
    pub handle: u32,
    /// Downloaded image bytes, bounded by [`MAX_STILL_BYTES`].
    pub data: Vec<u8>,
}

impl fmt::Debug for CapturedStill {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CapturedStill")
            .field("handle", &self.handle)
            .field("bytes", &self.data.len())
            .finish()
    }
}

/// Which setup steps ran, so teardown undoes exactly what was enabled.
#[derive(Debug, Clone, Copy, Default)]
struct TeardownState {
    camera_mode: bool,
    live_view: bool,
}

/// Cached camera state learned during handshake or explicit property reads.
#[derive(Debug, Clone, Copy, Default)]
struct NikonState {
    battery: Option<u8>,
    live_view_prohibit: Option<u32>,
}

/// A connected Nikon camera over any [`PtpSession`].
///
/// [`NikonCamera::run`] is the only public way to construct one (alongside crate-internal
/// `connect_owned` / `close_owned`), so `EndLiveView` (`0x9202`),
/// `ChangeCameraMode(0)` (`0x90C2`), and `CloseSession` run on every awaited return path.
///
/// `Debug` omits the session and its raw payloads.
pub struct NikonCamera<S> {
    session: S,
    config: NikonConfig,
    device: DeviceInfo,
    state: NikonState,
    reached: TeardownState,
}

impl<S> fmt::Debug for NikonCamera<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NikonCamera")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl<S: PtpSession> NikonCamera<S> {
    /// Opens `session` and runs the Nikon handshake, returning an owned [`NikonCamera`] or
    /// tearing down and closing `session` best-effort before returning `(session, error)`.
    pub(crate) async fn connect_owned(
        mut session: S, config: NikonConfig,
    ) -> Result<Self, (S, NikonError)> {
        if let Err(err) = session.open().await {
            return Err((session, NikonError::from(err)));
        }
        let mut reached = TeardownState::default();
        let mut state = NikonState::default();
        match connect_nikon(&mut session, &config, &mut reached, &mut state).await {
            Ok(device) => Ok(Self {
                session,
                config,
                device,
                state,
                reached,
            }),
            Err(err) => {
                let _ = teardown(&mut session, reached).await;
                let _ = session.close().await;
                Err((session, err))
            }
        }
    }

    /// Runs best-effort Nikon teardown and `CloseSession`, returning the recovered `session`.
    pub(crate) async fn close_owned(mut self) -> (S, Result<(), NikonError>) {
        let torn_down = teardown(&mut self.session, self.reached).await;
        let closed = self.session.close().await;
        let outcome = torn_down.and_then(|()| closed.map_err(NikonError::from));
        (self.session, outcome)
    }

    /// Opens a PTP session, verifies Nikon identity and operations, configures host mode and
    /// live view, invokes `body`, then runs best-effort `EndLiveView` / `ChangeCameraMode(0)`
    /// teardown and closes the session before returning.
    ///
    /// On error, `body`'s error wins over teardown and close errors. After a successful `body`,
    /// the first teardown failure is returned, then a close failure. Every teardown step is
    /// attempted while the session is still open, and `close` always runs.
    ///
    /// If the returned future is dropped before it completes, async teardown cannot run.
    ///
    /// # Errors
    ///
    /// Any [`NikonError`] from opening, handshaking, `body`, teardown, or closing.
    pub async fn run<R>(
        session: &mut S, config: NikonConfig,
        body: impl AsyncFnOnce(&mut NikonCamera<&mut S>) -> Result<R, NikonError>,
    ) -> Result<R, NikonError> {
        let mut camera = match NikonCamera::connect_owned(&mut *session, config).await {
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

    /// Cached battery percentage (`0x5001`), `None` if the camera does not advertise it.
    #[must_use]
    pub const fn battery_level(&self) -> Option<u8> {
        self.state.battery
    }

    /// Cached `LiveViewProhibitCondition` (`0xD1A4`) bitmask read during connect, `None` if the
    /// camera does not advertise it.
    #[must_use]
    pub const fn live_view_prohibit(&self) -> Option<u32> {
        self.state.live_view_prohibit
    }

    async fn fetch_live_view_raw(&mut self) -> Result<Vec<u8>, NikonError> {
        match self
            .session
            .receive_bounded(op::GET_LIVE_VIEW_IMG, &[], MAX_RESPONSE_BYTES)
            .await
        {
            Ok(outcome) => Ok(outcome.data),
            Err(SessionError::Response { code, .. })
                if code == response::DEVICE_BUSY || code == response::NOT_LIVE_VIEW =>
            {
                Err(NikonError::LiveViewNotReady)
            }
            Err(err) => Err(err.into()),
        }
    }

    async fn next_live_view_raw(&mut self) -> Result<Vec<u8>, NikonError> {
        let started = self.session.now();
        let limit = self.config.live_view_timeout;
        while !remaining(&self.session, started, limit).is_zero() {
            match self.fetch_live_view_raw().await {
                Err(NikonError::LiveViewNotReady) => {
                    pause_within(&self.session, &self.config, started, limit).await;
                }
                other => return other,
            }
        }
        Err(NikonError::LiveViewNotReady)
    }

    /// Fetches one live-view JPEG frame via `GetLiveViewImg` (`0x9203`) without retrying,
    /// enforcing the 8 MiB response limit at the session boundary and stripping the Nikon header
    /// via [`decode_live_view_frame`].
    ///
    /// # Errors
    ///
    /// [`NikonError::LiveViewNotReady`] on `0x2019` (`DEVICE_BUSY`) or `0xA00B` (`NOT_LIVE_VIEW`),
    /// [`NikonError::InvalidFrame`] for malformed or oversized frames, or [`NikonError::Session`].
    pub async fn fetch_live_view_frame(&mut self) -> Result<Vec<u8>, NikonError> {
        let raw = self.fetch_live_view_raw().await?;
        Ok(decode_live_view_frame(&raw)?)
    }

    /// Fetches the next live-view JPEG frame, retrying boundedly on `0x2019` (`DEVICE_BUSY`)
    /// and `0xA00B` (`NOT_LIVE_VIEW`) while the [`NikonConfig::live_view_timeout`] admission
    /// budget remains.
    ///
    /// # Errors
    ///
    /// [`NikonError::LiveViewNotReady`] if the retry-admission budget expires, or any other
    /// error from [`NikonCamera::fetch_live_view_frame`].
    pub async fn next_live_view_frame(&mut self) -> Result<Vec<u8>, NikonError> {
        let raw = self.next_live_view_raw().await?;
        Ok(decode_live_view_frame(&raw)?)
    }

    /// Fetches the next live-view JPEG frame directly into a single `Arc<[u8]>` allocation.
    pub(crate) async fn next_live_view_arc(&mut self) -> Result<Arc<[u8]>, NikonError> {
        let raw = self.next_live_view_raw().await?;
        Ok(Arc::from(decode_live_view_slice(&raw)?))
    }

    /// Polls queued Nikon events once via `GetEvent` (`0x90C7`).
    ///
    /// Because `GetEvent` drains the camera's event queue destructively, framing errors do not
    /// discard earlier decoded records; see [`EventBatch`].
    ///
    /// # Errors
    ///
    /// [`NikonError::Session`] if the transaction fails.
    pub async fn pump_events(&mut self) -> Result<EventBatch, NikonError> {
        let outcome = self.session.transaction(op::GET_EVENT, &[], None).await?;
        Ok(parse_events(&outcome.data))
    }

    /// Refreshes [`NikonCamera::battery_level`] via `GetDevicePropValue` (`0x1015`) when the
    /// body advertises `BatteryLevel` (`0x5001`), retrying transient `DeviceBusy` (`0x2019`)
    /// responses within [`NikonConfig::live_view_timeout`].
    ///
    /// # Errors
    ///
    /// [`NikonError::Session`] or [`NikonError::Codec`] if the property read is malformed.
    pub async fn refresh_battery_level(&mut self) -> Result<Option<u8>, NikonError> {
        let started = self.session.now();
        self.refresh_battery_level_within(started).await
    }

    async fn refresh_battery_level_within(
        &mut self, started: Instant,
    ) -> Result<Option<u8>, NikonError> {
        if has_prop(&self.device, prop::BATTERY_LEVEL)
            && has_op(&self.device, op::GET_DEVICE_PROP_VALUE)
        {
            self.state.battery =
                read_battery_level(&mut self.session, &self.config, started).await?;
        }
        Ok(self.state.battery)
    }

    /// Refreshes battery telemetry and drains queued Nikon events, retrying transient
    /// `DeviceBusy` (`0x2019`) responses within a single [`NikonConfig::live_view_timeout`]
    /// budget.
    pub(crate) async fn poll_telemetry(&mut self) -> Result<EventBatch, NikonError> {
        let started = self.session.now();
        self.refresh_battery_level_within(started).await?;
        let outcome = transaction_retrying_busy(
            &mut self.session,
            &self.config,
            op::GET_EVENT,
            &[],
            started,
            BusyTimeout::PreserveBusy,
        )
        .await?;
        Ok(parse_events(&outcome.data))
    }

    /// Whether the camera advertises Nikon SDRAM still capture (`0x90C0`) and `GetObject`
    /// (`0x1009`).
    #[must_use]
    pub fn supports_capture(&self) -> bool {
        self.supports_op(op::INITIATE_CAPTURE_REC_IN_SDRAM) && self.supports_op(op::GET_OBJECT)
    }

    /// Queries `GetObjectInfo` (`0x1008`) for `handle` when advertised and returns its PTP
    /// `object_format` code.
    ///
    /// Returns `Ok(None)` when `GetObjectInfo` is not advertised or the body responds with
    /// `OperationNotSupported` (`0x2005`) or `InvalidObjectHandle` (`0x2009`).
    ///
    /// # Errors
    ///
    /// [`NikonError::Codec`] if the response dataset is malformed, or [`NikonError::Session`]
    /// for transport, size-limit, or other response failures.
    pub(crate) async fn object_format(&mut self, handle: u32) -> Result<Option<u16>, NikonError> {
        if !self.supports_op(op::GET_OBJECT_INFO) {
            return Ok(None);
        }
        let outcome = match self
            .session
            .receive_bounded(op::GET_OBJECT_INFO, &[handle], MAX_OBJECT_INFO_BYTES)
            .await
        {
            Ok(outcome) => outcome,
            Err(SessionError::Response { code, .. })
                if code == ResponseCode::OPERATION_NOT_SUPPORTED.code()
                    || code == ResponseCode::INVALID_OBJECT_HANDLE.code() =>
            {
                return Ok(None);
            }
            Err(err) => return Err(err.into()),
        };
        ObjectInfo::decode(&outcome.data)
            .map(|info| Some(info.object_format))
            .map_err(NikonError::from)
    }

    /// Drains stale queued `GetEvent` (`0x90C7`) records, triggers a still capture into camera
    /// SDRAM (`InitiateCaptureRecInSdram` `0x90C0`), waits for `ObjectAddedInSDRAM` (`0xC101`) /
    /// `DeviceReady` (`0x90C8`) within [`NikonConfig::capture_timeout`], downloads the still
    /// boundedly via `GetObject` (`0x1009`) up to [`MAX_STILL_BYTES`], and frees SDRAM via
    /// `DelImageSDRAM` (`0x90C3`) or `DeleteObject` (`0x100B`).
    ///
    /// # Errors
    ///
    /// [`NikonError::CaptureUnsupported`], [`NikonError::CaptureRefused`],
    /// [`NikonError::CaptureTimeout`], [`NikonError::EventStreamMalformed`],
    /// [`NikonError::InvalidStill`], or [`NikonError::Session`].
    pub async fn capture_still(&mut self) -> Result<CapturedStill, NikonError> {
        self.capture_still_inner(false)
            .await
            .map(|(still, _)| still)
    }

    /// Captures a still via [`Self::capture_still`] and queries `GetObjectInfo` (`0x1008`)
    /// before `GetObject` (`0x1009`) and before freeing SDRAM to return the camera-reported
    /// `object_format` when available.
    pub(crate) async fn capture_still_with_format(
        &mut self,
    ) -> Result<(CapturedStill, Option<u16>), NikonError> {
        self.capture_still_inner(true).await
    }

    async fn capture_still_inner(
        &mut self, query_format: bool,
    ) -> Result<(CapturedStill, Option<u16>), NikonError> {
        if !self.supports_capture() {
            return Err(NikonError::CaptureUnsupported);
        }
        let started = self.session.now();
        let limit = self.config.capture_timeout;
        self.drain_queued_events(started, limit).await?;
        self.initiate_capture_sdram(started, limit).await?;
        let handle = self.wait_for_sdram_handle(started, limit).await?;
        let object_format = if query_format {
            self.object_format(handle).await
        } else {
            Ok(None)
        };
        let result = match object_format {
            Ok(format) => self
                .session
                .receive_bounded(op::GET_OBJECT, &[handle], MAX_STILL_BYTES)
                .await
                .map(|outcome| (outcome.data, format))
                .map_err(NikonError::from),
            Err(err) => Err(err),
        };
        let (data, format) = match result {
            Ok(pair) => pair,
            Err(err) => {
                if self.session.is_open() {
                    let _ = self.delete_sdram_object(handle).await;
                }
                return Err(err);
            }
        };
        self.delete_sdram_object(handle).await?;
        if data.is_empty() {
            return Err(NikonError::InvalidStill {
                reason: "empty still payload",
            });
        }
        Ok((CapturedStill { handle, data }, format))
    }

    fn supports_op(&self, code: u16) -> bool {
        has_op(&self.device, code)
    }

    async fn drain_queued_events(
        &mut self, started: Instant, limit: Duration,
    ) -> Result<(), NikonError> {
        let mut drained = 0usize;
        while drained < MAX_EVENT_DRAIN {
            if remaining(&self.session, started, limit).is_zero() {
                return Err(NikonError::CaptureTimeout);
            }
            match self.pump_events().await {
                Ok(batch) => {
                    if let Some(err) = batch.error {
                        return Err(err.into());
                    }
                    if batch.events.is_empty() {
                        return Ok(());
                    }
                    drained += 1;
                }
                Err(NikonError::Session(SessionError::Response { code, .. }))
                    if code == response::DEVICE_BUSY =>
                {
                    pause_within(&self.session, &self.config, started, limit).await;
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    async fn initiate_capture_sdram(
        &mut self, started: Instant, limit: Duration,
    ) -> Result<(), NikonError> {
        while !remaining(&self.session, started, limit).is_zero() {
            match self
                .session
                .transaction(
                    op::INITIATE_CAPTURE_REC_IN_SDRAM,
                    &[SDRAM_CAPTURE_PARAM],
                    None,
                )
                .await
            {
                Ok(_) => return Ok(()),
                Err(SessionError::Response { code, .. }) if code == response::DEVICE_BUSY => {
                    pause_within(&self.session, &self.config, started, limit).await;
                }
                Err(SessionError::Response { code, .. }) if is_capture_refusal(code) => {
                    return Err(NikonError::CaptureRefused {
                        operation: "initiate_capture",
                        code,
                    });
                }
                Err(err) => return Err(err.into()),
            }
        }
        Err(NikonError::CaptureTimeout)
    }

    async fn wait_for_sdram_handle(
        &mut self, started: Instant, limit: Duration,
    ) -> Result<u32, NikonError> {
        while !remaining(&self.session, started, limit).is_zero() {
            if self.supports_op(op::DEVICE_READY) {
                match self.session.transaction(op::DEVICE_READY, &[], None).await {
                    Ok(_) => {}
                    Err(SessionError::Response { code, .. }) if code == response::DEVICE_BUSY => {
                        pause_within(&self.session, &self.config, started, limit).await;
                        continue;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            let batch = match self.pump_events().await {
                Ok(batch) => batch,
                Err(NikonError::Session(SessionError::Response { code, .. }))
                    if code == response::DEVICE_BUSY =>
                {
                    pause_within(&self.session, &self.config, started, limit).await;
                    continue;
                }
                Err(err) => return Err(err),
            };
            if let Some(err) = batch.error {
                return Err(err.into());
            }
            if let Some(handle) = extract_sdram_handle(&batch.events) {
                return Ok(handle);
            }
            pause_within(&self.session, &self.config, started, limit).await;
        }
        Err(NikonError::CaptureTimeout)
    }

    async fn delete_sdram_object(&mut self, handle: u32) -> Result<(), NikonError> {
        if self.supports_op(op::DELETE_IMAGE_SDRAM) {
            self.session
                .transaction(op::DELETE_IMAGE_SDRAM, &[handle], None)
                .await?;
        } else if self.supports_op(op::DELETE_OBJECT) {
            self.session
                .transaction(op::DELETE_OBJECT, &[handle], None)
                .await?;
        }
        Ok(())
    }
}

fn has_op(device: &DeviceInfo, code: u16) -> bool {
    device.operations_supported.contains(&OperationCode(code))
}

fn has_prop(device: &DeviceInfo, code: DevicePropCode) -> bool {
    device.device_properties_supported.contains(&code)
}

const fn is_capture_refusal(code: u16) -> bool {
    const ACCESS_DENIED: u16 = ResponseCode::ACCESS_DENIED.code();
    const GENERAL_ERROR: u16 = ResponseCode::GENERAL_ERROR.code();
    matches!(
        code,
        response::OUT_OF_FOCUS | response::INVALID_STATUS | ACCESS_DENIED | GENERAL_ERROR
    )
}

pub(super) fn extract_sdram_handle(events: &[NikonEvent]) -> Option<u32> {
    let resolve = |h: u32| if h == 0 { SDRAM_OBJECT_HANDLE } else { h };
    let mut added = None;
    let mut complete = false;
    for event in events {
        match *event {
            NikonEvent::ObjectAddedInSdram { handle } => return Some(resolve(handle)),
            NikonEvent::ObjectAdded { handle } if added.is_none() => {
                added = Some(resolve(handle));
            }
            NikonEvent::CaptureCompleteRecInSdram { .. } => complete = true,
            _ => {}
        }
    }
    added.or(complete.then_some(SDRAM_OBJECT_HANDLE))
}

async fn connect_nikon<S: PtpSession>(
    session: &mut S, config: &NikonConfig, reached: &mut TeardownState, state: &mut NikonState,
) -> Result<DeviceInfo, NikonError> {
    let device = DeviceInfo::decode(&session.get_device_info().await?)?;
    let all_supported = REQUIRED_OPERATIONS
        .iter()
        .all(|&code| has_op(&device, code));
    match device.vendor_extension_id {
        PTP_VENDOR_MICROSOFT | PTP_VENDOR_MTP if !config.allow_mtp_alias => {
            return Err(NikonError::IdentityUnverified);
        }
        PTP_VENDOR_NIKON | PTP_VENDOR_MICROSOFT | PTP_VENDOR_MTP if all_supported => {}
        _ => return Err(NikonError::Unsupported),
    }

    if has_op(&device, op::CHANGE_CAMERA_MODE) {
        reached.camera_mode = true;
        change_camera_mode(session, config, 1).await?;
    }

    if has_prop(&device, prop::LIVE_VIEW_PROHIBIT) && has_op(&device, op::GET_DEVICE_PROP_VALUE) {
        let condition = read_live_view_prohibit(session, config).await?;
        state.live_view_prohibit = Some(condition);
        if condition != 0 {
            return Err(NikonError::LiveViewProhibited { condition });
        }
    }

    if has_prop(&device, prop::BATTERY_LEVEL) && has_op(&device, op::GET_DEVICE_PROP_VALUE) {
        let started = session.now();
        state.battery = read_battery_level(session, config, started).await?;
    }

    start_live_view(session, config, reached).await?;
    if has_op(&device, op::DEVICE_READY) {
        let started = session.now();
        transaction_retrying_busy(
            session,
            config,
            op::DEVICE_READY,
            &[],
            started,
            BusyTimeout::LiveViewNotReady,
        )
        .await?;
    }
    Ok(device)
}

async fn change_camera_mode<S: PtpSession>(
    session: &mut S, config: &NikonConfig, mode: u32,
) -> Result<(), NikonError> {
    let started = session.now();
    let limit = config.live_view_timeout;
    while !remaining(session, started, limit).is_zero() {
        match session
            .transaction(op::CHANGE_CAMERA_MODE, &[mode], None)
            .await
        {
            Ok(_) => return Ok(()),
            Err(SessionError::Response { code, .. }) if code == response::DEVICE_BUSY => {
                pause_within(session, config, started, limit).await;
            }
            Err(SessionError::Response { code, .. })
                if code == response::CHANGE_CAMERA_MODE_FAILED
                    || code == response::INVALID_STATUS =>
            {
                return Err(NikonError::LiveViewProhibited { condition: 0 });
            }
            Err(err) => return Err(err.into()),
        }
    }
    Err(NikonError::LiveViewNotReady)
}

async fn start_live_view<S: PtpSession>(
    session: &mut S, config: &NikonConfig, reached: &mut TeardownState,
) -> Result<(), NikonError> {
    let started = session.now();
    let limit = config.live_view_timeout;
    while !remaining(session, started, limit).is_zero() {
        match session.transaction(op::START_LIVE_VIEW, &[], None).await {
            Ok(_) => {
                reached.live_view = true;
                return Ok(());
            }
            Err(SessionError::Response { code, .. }) if code == response::DEVICE_BUSY => {
                pause_within(session, config, started, limit).await;
            }
            Err(SessionError::Response { code, .. }) if code == response::INVALID_STATUS => {
                return Err(NikonError::LiveViewProhibited { condition: 0 });
            }
            Err(err) => return Err(err.into()),
        }
    }
    Err(NikonError::LiveViewNotReady)
}

enum BusyTimeout {
    LiveViewNotReady,
    PreserveBusy,
}

async fn transaction_retrying_busy<S: PtpSession>(
    session: &mut S, config: &NikonConfig, operation: u16, params: &[u32], started: Instant,
    on_timeout: BusyTimeout,
) -> Result<Outcome, NikonError> {
    let limit = config.live_view_timeout;
    let mut last_busy_params = Vec::new();
    let mut attempted = false;
    while !limit.is_zero() && (!attempted || !remaining(session, started, limit).is_zero()) {
        attempted = true;
        match session.transaction(operation, params, None).await {
            Ok(outcome) => return Ok(outcome),
            Err(SessionError::Response {
                code,
                params: err_params,
            }) if code == response::DEVICE_BUSY => {
                last_busy_params = err_params;
                pause_within(session, config, started, limit).await;
            }
            Err(err) => return Err(err.into()),
        }
    }
    Err(match on_timeout {
        BusyTimeout::PreserveBusy if attempted => NikonError::Session(SessionError::Response {
            code: response::DEVICE_BUSY,
            params: last_busy_params,
        }),
        BusyTimeout::LiveViewNotReady | BusyTimeout::PreserveBusy => NikonError::LiveViewNotReady,
    })
}

async fn read_live_view_prohibit<S: PtpSession>(
    session: &mut S, config: &NikonConfig,
) -> Result<u32, NikonError> {
    let started = session.now();
    let outcome = transaction_retrying_busy(
        session,
        config,
        op::GET_DEVICE_PROP_VALUE,
        &[u32::from(prop::LIVE_VIEW_PROHIBIT.0)],
        started,
        BusyTimeout::LiveViewNotReady,
    )
    .await?;
    Ok(Reader::new(&outcome.data).u32()?)
}

async fn read_battery_level<S: PtpSession>(
    session: &mut S, config: &NikonConfig, started: Instant,
) -> Result<Option<u8>, NikonError> {
    let outcome = transaction_retrying_busy(
        session,
        config,
        op::GET_DEVICE_PROP_VALUE,
        &[u32::from(prop::BATTERY_LEVEL.0)],
        started,
        BusyTimeout::PreserveBusy,
    )
    .await?;
    Ok(Some(Reader::new(&outcome.data).u8()?))
}

async fn teardown<S: PtpSession>(
    session: &mut S, reached: TeardownState,
) -> Result<(), NikonError> {
    let mut first = Ok(());
    if reached.live_view && session.is_open() {
        keep_first(
            &mut first,
            session
                .transaction(op::END_LIVE_VIEW, &[], None)
                .await
                .map(|_| ())
                .map_err(NikonError::from),
        );
    }
    if reached.camera_mode && session.is_open() {
        keep_first(
            &mut first,
            session
                .transaction(op::CHANGE_CAMERA_MODE, &[0], None)
                .await
                .map(|_| ())
                .map_err(NikonError::from),
        );
    }
    if (reached.live_view || reached.camera_mode) && !session.is_open() {
        keep_first(&mut first, Err(SessionError::NotOpen.into()));
    }
    first
}

fn keep_first(first: &mut Result<(), NikonError>, next: Result<(), NikonError>) {
    if first.is_ok() {
        *first = next;
    }
}

fn pause_within<S: PtpSession>(
    session: &S, config: &NikonConfig, started: Instant, limit: Duration,
) -> tokio::time::Sleep {
    sleep(config.poll_interval.min(remaining(session, started, limit)))
}

fn remaining<S: PtpSession>(session: &S, started: Instant, limit: Duration) -> Duration {
    limit.saturating_sub(session.now().saturating_duration_since(started))
}

#[cfg(test)]
mod drain_tests {
    use super::*;
    use crate::nikon::error::EventStreamError;
    use crate::nikon::sim::{SimNikonConfig, SimNikonSession};
    use crate::nikon::tests::{count_ops, noop_body, reset_clock, stepping_clock};
    use crate::ptp::session::{Event, Outcome};
    use crate::transport::TransportError;

    struct RepeatingEventSession {
        inner: SimNikonSession,
        drain_events_left: usize,
        busy_events_left: usize,
    }

    impl PtpSession for RepeatingEventSession {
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
        ) -> Result<Outcome, SessionError> {
            if operation == op::GET_EVENT {
                if self.busy_events_left > 0 {
                    self.busy_events_left -= 1;
                    return Err(SessionError::Response {
                        code: response::DEVICE_BUSY,
                        params: Vec::new(),
                    });
                }
                if self.drain_events_left > 0 {
                    self.drain_events_left -= 1;
                    self.inner.push_event(0xC199, 1);
                }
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
            self.inner.poll_event_within(timeout).await
        }
    }

    #[tokio::test]
    async fn capture_still_caps_pre_capture_drain_at_max_event_drain() {
        let mut session = RepeatingEventSession {
            inner: SimNikonSession::new(SimNikonConfig::default()),
            drain_events_left: MAX_EVENT_DRAIN,
            busy_events_left: 1,
        };
        let cfg = NikonConfig::new(
            Duration::ZERO,
            Duration::from_millis(50),
            Duration::from_millis(50),
        );
        let still = NikonCamera::run(&mut session, cfg, async |cam| {
            let still = cam.capture_still().await.unwrap();
            // Exercise remaining `PtpSession` forwarding methods on `RepeatingEventSession`.
            assert_eq!(cam.session_mut().poll_event().await.unwrap(), None);
            assert_eq!(
                cam.session_mut()
                    .poll_event_within(Duration::ZERO)
                    .await
                    .unwrap(),
                None
            );
            let _ = cam
                .session_mut()
                .transaction_within(Duration::from_secs(1), op::GET_EVENT, &[], None)
                .await
                .unwrap();
            Ok(still)
        })
        .await
        .unwrap();
        assert_eq!(still.handle, SDRAM_OBJECT_HANDLE);
        assert_eq!(session.busy_events_left, 0);
        let init_pos = session
            .inner
            .commands()
            .iter()
            .position(|c| c.operation == op::INITIATE_CAPTURE_REC_IN_SDRAM)
            .unwrap();
        let pre_capture_drains = session.inner.commands()[..init_pos]
            .iter()
            .filter(|c| c.operation == op::GET_EVENT)
            .count();
        assert_eq!(pre_capture_drains, MAX_EVENT_DRAIN);
    }

    #[tokio::test]
    async fn drain_queued_events_repeating_session_covers_every_exit_path() {
        let cfg = NikonConfig::new(
            Duration::ZERO,
            Duration::from_millis(50),
            Duration::from_millis(50),
        );
        let mut session = RepeatingEventSession {
            inner: SimNikonSession::new(SimNikonConfig::default()),
            drain_events_left: 0,
            busy_events_left: 0,
        };
        NikonCamera::run(&mut session, cfg.clone(), async |cam| {
            let started = cam.session_mut().now();
            assert_eq!(
                cam.drain_queued_events(started, Duration::ZERO).await,
                Err(NikonError::CaptureTimeout)
            );
            assert_eq!(
                cam.drain_queued_events(started, Duration::from_secs(1))
                    .await,
                Ok(())
            );
            cam.session_mut().inner.push_raw_events(&[0x01]);
            assert_eq!(
                cam.drain_queued_events(started, Duration::from_secs(1))
                    .await,
                Err(NikonError::EventStreamMalformed(
                    EventStreamError::TruncatedCount { available: 1 }
                ))
            );
            Ok(())
        })
        .await
        .unwrap();

        // Both non-busy PTP response and transport error propagate from `drain_queued_events`.
        for drain_err in [
            SessionError::Response {
                code: ResponseCode::GENERAL_ERROR.code(),
                params: Vec::new(),
            },
            SessionError::Transport(TransportError::Timeout),
        ] {
            let mut err_session = RepeatingEventSession {
                inner: SimNikonSession::new(SimNikonConfig {
                    fail_operation: Some((op::GET_EVENT, drain_err.clone())),
                    ..SimNikonConfig::default()
                }),
                drain_events_left: 0,
                busy_events_left: 0,
            };
            let err = NikonCamera::run(&mut err_session, cfg.clone(), async |cam| {
                let started = cam.session_mut().now();
                cam.drain_queued_events(started, Duration::from_secs(1))
                    .await
            })
            .await
            .unwrap_err();
            assert_eq!(err, NikonError::Session(drain_err));
        }

        // Persistent `DEVICE_BUSY` during `GetEvent` retries until budget expires with timeout.
        reset_clock();
        let mut busy_session = RepeatingEventSession {
            inner: SimNikonSession::new(SimNikonConfig::default()).with_clock(stepping_clock),
            drain_events_left: 0,
            busy_events_left: 16,
        };
        let err = NikonCamera::run(&mut busy_session, cfg, async |cam| {
            let started = cam.session_mut().now();
            cam.drain_queued_events(started, Duration::from_millis(50))
                .await
        })
        .await
        .unwrap_err();
        assert_eq!(err, NikonError::CaptureTimeout);
    }

    #[tokio::test]
    async fn wait_for_sdram_handle_reports_malformed_post_capture_events() {
        let mut session = SimNikonSession::new(SimNikonConfig::default());
        let cfg = NikonConfig::new(
            Duration::ZERO,
            Duration::from_millis(50),
            Duration::from_millis(50),
        );
        let err = NikonCamera::run(&mut session, cfg, async |cam| {
            cam.session_mut().push_raw_events(&[0x01]);
            let started = cam.session_mut().now();
            cam.wait_for_sdram_handle(started, Duration::from_secs(1))
                .await
        })
        .await
        .unwrap_err();
        assert_eq!(
            err,
            NikonError::EventStreamMalformed(EventStreamError::TruncatedCount { available: 1 })
        );
    }

    #[tokio::test]
    async fn zero_live_view_timeout_short_circuits_busy_retries() {
        let mut session = SimNikonSession::new(SimNikonConfig::default());
        let cfg = NikonConfig::new(
            Duration::ZERO,
            Duration::from_millis(50),
            Duration::from_millis(50),
        );
        NikonCamera::run(&mut session, cfg, async |cam| {
            cam.config.live_view_timeout = Duration::ZERO;
            let zero_cfg = cam.config.clone();
            assert_eq!(
                read_live_view_prohibit(cam.session_mut(), &zero_cfg).await,
                Err(NikonError::LiveViewNotReady)
            );
            assert_eq!(
                cam.refresh_battery_level().await,
                Err(NikonError::LiveViewNotReady)
            );
            assert_eq!(
                cam.poll_telemetry().await,
                Err(NikonError::LiveViewNotReady)
            );
            Ok(())
        })
        .await
        .unwrap();

        let mut device_info = SimNikonConfig::default().device_info;
        device_info
            .operations_supported
            .retain(|&c| c != OperationCode(op::CHANGE_CAMERA_MODE));
        device_info
            .device_properties_supported
            .retain(|&p| p != prop::LIVE_VIEW_PROHIBIT);
        let mut minimal = SimNikonSession::new(SimNikonConfig {
            device_info,
            ..SimNikonConfig::default()
        });
        let zero_connect_cfg =
            NikonConfig::new(Duration::ZERO, Duration::ZERO, Duration::from_millis(50));
        assert_eq!(
            NikonCamera::run(&mut minimal, zero_connect_cfg, noop_body).await,
            Err(NikonError::LiveViewNotReady)
        );
        assert_eq!(count_ops(&minimal, op::GET_DEVICE_PROP_VALUE), 0);
    }

    #[tokio::test]
    async fn wait_for_sdram_handle_times_out_on_persistent_event_busy() {
        reset_clock();
        let mut session = SimNikonSession::new(SimNikonConfig {
            fail_operation: Some((
                op::GET_EVENT,
                SessionError::Response {
                    code: response::DEVICE_BUSY,
                    params: Vec::new(),
                },
            )),
            ..SimNikonConfig::default()
        })
        .with_clock(stepping_clock);
        let cfg = NikonConfig::new(
            Duration::ZERO,
            Duration::from_millis(50),
            Duration::from_millis(50),
        );
        let err = NikonCamera::run(&mut session, cfg, async |cam| {
            let started = cam.session_mut().now();
            cam.wait_for_sdram_handle(started, Duration::from_millis(50))
                .await
        })
        .await
        .unwrap_err();
        assert_eq!(err, NikonError::CaptureTimeout);
    }
}
