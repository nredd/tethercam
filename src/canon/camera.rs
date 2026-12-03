//! Connected Canon EOS camera driver: handshake, EVF live view, event pumping, and still capture.
//!
//! [`CanonCamera::run`] opens a PTP session on any [`PtpSession`], verifies the required Canon
//! EOS vendor operations, enables remote mode (`0x9114`), event mode (`0x9115`), EVF mode
//! (`0xD1B3`), and PC EVF output (`0xD1B0 = 2`), executes the caller's closure, and **always**
//! disables EVF output (`0xD1B0 = 0`, when the session is still open) and closes the session on
//! every exit path.
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/library.c`, `ptp.c` (Canon EOS remote capture and live view)
//! - `docs/architecture.md`

use std::fmt;
use std::time::{Duration, Instant};

use tokio::time::sleep;

use super::codes::{evf_output, op, prop, release, response};
use super::error::CanonError;
use super::events::{CanonEvent, parse_events};
use super::live_view::validate_live_view_jpeg;
use crate::ptp::session::{PtpSession, SessionError};
use crate::ptp::{DeviceInfo, DevicePropCode, OperationCode, ResponseCode};

/// Viewfinder transfer size hint passed as parameter 1 of `GetViewFinderData` (`0x9153`),
/// matching `libgphoto2`'s 1 MiB request size.
const VIEWFINDER_REQUEST_BYTES: u32 = 0x0010_0000;

/// Canon EOS vendor operations required to open a live-view/event session.
const REQUIRED_OPERATIONS: [u16; 5] = [
    op::SET_REMOTE_MODE,
    op::SET_EVENT_MODE,
    op::GET_EVENT_DATA,
    op::SET_DEVICE_PROP_VALUE_EX,
    op::GET_VIEWFINDER_DATA,
];

/// Tunables for [`CanonCamera`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonConfig {
    /// Pause between live-view warm-up retries and capture-event polls.
    pub poll_interval: Duration,
    /// Time allowed to wait for a live-view frame while the camera responds with
    /// `EVF_NOT_READY` (`0xA102`) or `DEVICE_BUSY` (`0x2019`).
    pub live_view_timeout: Duration,
    /// Time allowed to wait for an `ObjectAdded` event after shutter release.
    pub capture_timeout: Duration,
    /// Whole-transaction deadline for downloading a captured still via `GetObject`.
    pub download_timeout: Duration,
}

impl Default for CanonConfig {
    /// 50 ms retry pauses, 5 s live-view warm-up budget, 35 s still-capture wait budget, and a
    /// five-minute download budget for full-resolution stills.
    fn default() -> Self {
        Self {
            poll_interval: Duration::from_millis(50),
            live_view_timeout: Duration::from_secs(5),
            capture_timeout: Duration::from_secs(35),
            download_timeout: Duration::from_secs(300),
        }
    }
}

/// Capabilities detected from a Canon EOS body's `DeviceInfo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CanonCapabilities {
    /// Whether the body supports Canon EOS live view (`GetViewFinderData`, `0x9153`).
    pub live_view: bool,
    /// Whether the body supports Canon EOS remote still capture (`0x9128`, `0x9129`, `0x1009`).
    pub still_capture: bool,
    /// Whether the body advertises `GetPartialObjectEx` (`0x9107`).
    pub partial_object_ex: bool,
}

impl CanonCapabilities {
    fn from_device_info(device: &DeviceInfo) -> Self {
        let has = |code: u16| device.operations_supported.contains(&OperationCode(code));
        Self {
            live_view: has(op::GET_VIEWFINDER_DATA),
            still_capture: has(op::REMOTE_RELEASE_ON)
                && has(op::REMOTE_RELEASE_OFF)
                && has(op::GET_OBJECT),
            partial_object_ex: has(op::GET_PARTIAL_OBJECT_EX),
        }
    }
}

/// A full-resolution still downloaded from a Canon EOS camera.
///
/// `Debug` prints the handle, format code, and byte length without exposing image bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct CapturedImage {
    /// PTP object handle of the captured image.
    pub handle: u32,
    /// PTP object format code reported by `ObjectAdded` (`0x3801` for EXIF/JPEG).
    pub format: u16,
    /// Raw encoded object bytes downloaded via `GetObject`.
    pub data: Vec<u8>,
}

impl fmt::Debug for CapturedImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CapturedImage")
            .field("handle", &format_args!("{:#010x}", self.handle))
            .field("format", &format_args!("{:#06x}", self.format))
            .field("bytes", &self.data.len())
            .finish()
    }
}

/// A connected Canon EOS camera over any [`PtpSession`].
///
/// Only [`CanonCamera::run`] constructs one, guaranteeing EVF teardown and `CloseSession` on
/// every exit path.
#[derive(Debug)]
pub struct CanonCamera<S> {
    session: S,
    config: CanonConfig,
    device: DeviceInfo,
    capabilities: CanonCapabilities,
    battery_level: Option<u32>,
    evf_output: u32,
    evf_mode: u32,
}

impl<S: PtpSession> CanonCamera<S> {
    /// Opens a PTP session, runs the Canon EOS handshake, invokes `body`, and always disables
    /// EVF output and closes the session before returning.
    ///
    /// On error, `body`'s error wins over EVF-teardown and close errors. After a successful
    /// `body`, an EVF-teardown or close failure is returned (with `session.close()` always
    /// executed even if EVF teardown fails).
    ///
    /// # Errors
    ///
    /// Any [`CanonError`] from opening, handshaking, `body`, EVF teardown, or closing.
    pub async fn run<R>(
        session: &mut S, config: CanonConfig,
        body: impl AsyncFnOnce(&mut CanonCamera<&mut S>) -> Result<R, CanonError>,
    ) -> Result<R, CanonError> {
        session.open().await?;
        let mut evf_attempted = false;
        let result = match connect_canon(session, &mut evf_attempted).await {
            Ok((device, capabilities)) => {
                let mut camera = CanonCamera {
                    session: &mut *session,
                    config,
                    device,
                    capabilities,
                    battery_level: None,
                    evf_output: evf_output::PC,
                    evf_mode: 1,
                };
                body(&mut camera).await
            }
            Err(err) => Err(err),
        };
        let evf_off = if evf_attempted && session.is_open() {
            set_prop_u32(session, prop::EVF_OUTPUT_DEVICE, evf_output::OFF).await
        } else {
            Ok(())
        };
        let closed = session.close().await;
        match result {
            Ok(value) => evf_off
                .and_then(|()| closed.map_err(CanonError::from))
                .map(|()| value),
            Err(err) => Err(err),
        }
    }

    /// The standard `DeviceInfo` dataset reported by the camera.
    #[must_use]
    pub const fn device_info(&self) -> &DeviceInfo {
        &self.device
    }

    /// Capabilities detected from `DeviceInfo`.
    #[must_use]
    pub const fn capabilities(&self) -> CanonCapabilities {
        self.capabilities
    }

    /// Latest battery level reported via `GetEventData` (`0xD111`), if observed.
    #[must_use]
    pub const fn battery_level(&self) -> Option<u32> {
        self.battery_level
    }

    /// Latest known value of `EVF_OUTPUT_DEVICE` (`0xD1B0`).
    #[must_use]
    pub const fn evf_output(&self) -> u32 {
        self.evf_output
    }

    /// Latest known value of `EVF_MODE` (`0xD1B3`).
    #[must_use]
    pub const fn evf_mode(&self) -> u32 {
        self.evf_mode
    }

    /// Fetches one live-view JPEG frame via `GetViewFinderData` (`0x9153`), without retrying.
    ///
    /// # Errors
    ///
    /// [`CanonError::LiveViewNotReady`] on `0xA102` (`EVF_NOT_READY`) or `0x2019` (`DEVICE_BUSY`),
    /// [`CanonError::InvalidFrame`] for malformed or oversized frames, or [`CanonError::Session`].
    pub async fn fetch_live_view_frame(&mut self) -> Result<Vec<u8>, CanonError> {
        let not_ready = [response::EVF_NOT_READY, response::DEVICE_BUSY];
        match self
            .session
            .transaction(op::GET_VIEWFINDER_DATA, &[VIEWFINDER_REQUEST_BYTES], None)
            .await
        {
            Ok(outcome) => Ok(validate_live_view_jpeg(outcome.data)?),
            Err(SessionError::Response { code, .. }) if not_ready.contains(&code) => {
                Err(CanonError::LiveViewNotReady)
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Fetches the next live-view JPEG frame, retrying boundedly on `0xA102` (`EVF_NOT_READY`)
    /// and `0x2019` (`DEVICE_BUSY`) up to [`CanonConfig::live_view_timeout`].
    ///
    /// # Errors
    ///
    /// [`CanonError::LiveViewNotReady`] if the budget expires before a frame arrives, or any
    /// other error from [`CanonCamera::fetch_live_view_frame`].
    pub async fn next_live_view_frame(&mut self) -> Result<Vec<u8>, CanonError> {
        let started = self.session.now();
        let limit = self.config.live_view_timeout;
        while !self.remaining(started, limit).is_zero() {
            match self.fetch_live_view_frame().await {
                Err(CanonError::LiveViewNotReady) => self.pause_within(started, limit).await,
                other => return other,
            }
        }
        Err(CanonError::LiveViewNotReady)
    }

    /// Drains queued Canon EOS events via `GetEventData` (`0x9116`), updating tracked battery
    /// and EVF state and returning the parsed events.
    ///
    /// # Errors
    ///
    /// [`CanonError::Session`] or [`CanonError::EventStream`].
    pub async fn pump_events(&mut self) -> Result<Vec<CanonEvent>, CanonError> {
        let outcome = self
            .session
            .transaction(op::GET_EVENT_DATA, &[], None)
            .await?;
        let events = parse_events(&outcome.data)?;
        for event in &events {
            if let CanonEvent::PropertyChanged { code, value } = *event {
                if code == prop::BATTERY_LEVEL {
                    self.battery_level = Some(value);
                } else if code == prop::EVF_OUTPUT_DEVICE {
                    self.evf_output = value;
                } else if code == prop::EVF_MODE {
                    self.evf_mode = value;
                }
            }
        }
        Ok(events)
    }

    /// Captures a full-resolution still via `RemoteReleaseOn` (`0x9128`) and `RemoteReleaseOff`
    /// (`0x9129`), waits for `ObjectAdded` in `GetEventData`, and downloads it with `GetObject`.
    ///
    /// Both `RemoteReleaseOff(FULL_PRESS)` and `RemoteReleaseOff(HALF_PRESS)` are always
    /// attempted after pressing. Cleanly released device refusals (`0x200F`, `0x2019`, `0x2002`,
    /// `0xA102`) are mapped to [`CanonError::CaptureRefused`]; any release failure propagates as
    /// a fatal [`CanonError::Session`].
    ///
    /// # Errors
    ///
    /// [`CanonError::CaptureUnsupported`], [`CanonError::CaptureRefused`],
    /// [`CanonError::CaptureTimeout`], [`CanonError::EventStream`], or [`CanonError::Session`].
    pub async fn capture_still(&mut self) -> Result<CapturedImage, CanonError> {
        if !self.capabilities.still_capture {
            return Err(CanonError::CaptureUnsupported);
        }
        let pressed = self.press_shutter().await;
        let released = self.release_shutter().await;
        match (pressed, released) {
            (Ok(()), Ok(())) => {}
            (Err(err @ CanonError::Session(SessionError::Transport(_))), Err(_)) => {
                return Err(err);
            }
            (_, Err(err)) => return Err(err),
            (Err(err), Ok(())) => return Err(map_capture_refusal("remote_release_on", err)),
        }
        let (handle, format) = self.wait_for_object().await?;
        let outcome = self
            .session
            .transaction_within(
                self.config.download_timeout,
                op::GET_OBJECT,
                &[handle],
                None,
            )
            .await?;
        Ok(CapturedImage {
            handle,
            format,
            data: outcome.data,
        })
    }

    async fn press_shutter(&mut self) -> Result<(), CanonError> {
        self.session
            .transaction(op::REMOTE_RELEASE_ON, &[release::HALF_PRESS, 0], None)
            .await?;
        self.session
            .transaction(op::REMOTE_RELEASE_ON, &[release::FULL_PRESS, 0], None)
            .await?;
        Ok(())
    }

    async fn release_shutter(&mut self) -> Result<(), CanonError> {
        let full = self
            .session
            .transaction(op::REMOTE_RELEASE_OFF, &[release::FULL_PRESS], None)
            .await;
        let half = self
            .session
            .transaction(op::REMOTE_RELEASE_OFF, &[release::HALF_PRESS], None)
            .await;
        full.and(half).map(|_| ()).map_err(CanonError::from)
    }

    async fn wait_for_object(&mut self) -> Result<(u32, u16), CanonError> {
        let started = self.session.now();
        let limit = self.config.capture_timeout;
        while !self.remaining(started, limit).is_zero() {
            let events = self.pump_events().await?;
            if let Some(found) = events.into_iter().find_map(|event| match event {
                CanonEvent::ObjectAdded { handle, format } => Some((handle, format)),
                CanonEvent::PropertyChanged { .. } | CanonEvent::Unknown { .. } => None,
            }) {
                return Ok(found);
            }
            self.pause_within(started, limit).await;
        }
        Err(CanonError::CaptureTimeout {
            waited: self.waited(started),
        })
    }

    fn pause_within(&self, started: Instant, limit: Duration) -> tokio::time::Sleep {
        sleep(
            self.config
                .poll_interval
                .min(self.remaining(started, limit)),
        )
    }

    fn remaining(&self, started: Instant, limit: Duration) -> Duration {
        limit.saturating_sub(self.waited(started))
    }

    fn waited(&self, started: Instant) -> Duration {
        self.session.now().saturating_duration_since(started)
    }
}

async fn connect_canon<S: PtpSession>(
    session: &mut S, evf_attempted: &mut bool,
) -> Result<(DeviceInfo, CanonCapabilities), CanonError> {
    let device = DeviceInfo::decode(&session.get_device_info().await?)?;
    let all_supported = REQUIRED_OPERATIONS
        .iter()
        .all(|&code| device.operations_supported.contains(&OperationCode(code)));
    if !all_supported {
        return Err(CanonError::Unsupported);
    }
    let capabilities = CanonCapabilities::from_device_info(&device);
    session.transaction(op::SET_REMOTE_MODE, &[1], None).await?;
    session.transaction(op::SET_EVENT_MODE, &[1], None).await?;
    set_prop_u32(session, prop::EVF_MODE, 1).await?;
    *evf_attempted = true;
    set_prop_u32(session, prop::EVF_OUTPUT_DEVICE, evf_output::PC).await?;
    Ok((device, capabilities))
}

/// Encodes a Canon EOS `SetDevicePropValueEx` (`0x9110`) payload for a 32-bit property value:
/// `[12u32, prop_code as u32, value]` in little-endian order.
pub(crate) fn encode_set_prop_u32(code: DevicePropCode, value: u32) -> [u8; 12] {
    let [s0, s1, s2, s3] = 12u32.to_le_bytes();
    let [c0, c1, c2, c3] = u32::from(code.0).to_le_bytes();
    let [v0, v1, v2, v3] = value.to_le_bytes();
    [s0, s1, s2, s3, c0, c1, c2, c3, v0, v1, v2, v3]
}

async fn set_prop_u32<S: PtpSession>(
    session: &mut S, code: DevicePropCode, value: u32,
) -> Result<(), CanonError> {
    let payload = encode_set_prop_u32(code, value);
    session
        .transaction(op::SET_DEVICE_PROP_VALUE_EX, &[], Some(&payload))
        .await?;
    Ok(())
}

/// Maps non-fatal Canon EOS capture refusal / busy response codes to
/// [`CanonError::CaptureRefused`], preserving transport and other session errors as fatal.
fn map_capture_refusal(operation: &'static str, error: CanonError) -> CanonError {
    const ACCESS_DENIED: u16 = ResponseCode::ACCESS_DENIED.code();
    const DEVICE_BUSY: u16 = ResponseCode::DEVICE_BUSY.code();
    const GENERAL_ERROR: u16 = ResponseCode::GENERAL_ERROR.code();
    const EVF_NOT_READY: u16 = response::EVF_NOT_READY;

    match error {
        CanonError::Session(SessionError::Response {
            code: code @ (ACCESS_DENIED | DEVICE_BUSY | GENERAL_ERROR | EVF_NOT_READY),
            ..
        }) => CanonError::CaptureRefused { operation, code },
        other => other,
    }
}
