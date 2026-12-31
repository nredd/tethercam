//! Still capture: settle memory, press and hold through autofocus, release, wait, download, drain.
//!
//! The sequence follows `libgphoto2` and real Sony A7 III (`ILCE-7M3`, protocol `V200`) wire
//! traces:
//! 1. Stabilize camera memory (`0xD215`) before pressing: while `0xD215` is in `1..0x8000`
//!    (capture or write in progress from an earlier timed-out shot), wait up to
//!    [`SonyConfig::capture_timeout`](super::SonyConfig::capture_timeout) for it to finish or
//!    return to `0`; while `0xD215 >= 0x8000`, drain queued stale objects at `0xFFFFC001`
//!    (bounded to [`MAX_DRAIN_OBJECTS`]) and drain pending events so a late still cannot land
//!    inside the next capture's window.
//! 2. Half-press (`0xD2C1 = 2`) and full-press (`0xD2C2 = 2`), then look for the image. When
//!    focus indication (`0xD213`) is present and reads `1` (focusing), hold the shutter while
//!    polling `0xD213` and `0xD215` / `ObjectAdded` up to [`SHUTTER_HOLD_TIMEOUT`] (capped by
//!    `capture_timeout`), breaking once `0xD213` leaves `1` (`2`, `3`, `6`, etc.), an image
//!    appears, or the hold budget expires. Release full (`0xD2C2 = 1`) then half (`0xD2C1 = 1`)
//!    on every exit path.
//! 3. Wait up to the remaining capture budget if no image appeared yet, watching both
//!    `ObjectAdded` and `0xD215 >= 0x8000` because either can be missed. Reading `0xFFFFC001`
//!    before one signals readiness crashes the camera.
//! 4. Fetch `ObjectInfo` and download `0xFFFFC001`, then drain any trailing objects queued by
//!    the same shot (for example the `.ARW` following `.JPG` in `RAW+JPEG`, bounded to
//!    [`MAX_DRAIN_OBJECTS`]) and their events so `0xD215` returns to `0`.
//!
//! References:
//! - libgphoto2 `camlibs/ptp2/library.c`, Sony capture
//! - `watsonmw/alphawire` `src/aw/aw-control.c`, `AwControl_SetControlToggle`

use std::fmt;
use std::time::{Duration, Instant};

use super::camera::{SonyCamera, SonyDriver, SonyEvent};
use super::capability::Capability;
use super::error::SonyError;
use super::{handle, op, prop};
use crate::ptp::session::{PtpSession, RetryBudget, SessionError};
use crate::ptp::{ObjectInfo, ResponseCode, Value};

/// Maps device-refusal / busy PTP responses to [`SonyError::CaptureRefused`], preserving
/// transport failures and other session errors as fatal [`SonyError::Session`].
fn map_capture_refusal(operation: &'static str, error: SonyError) -> SonyError {
    const ACCESS_DENIED: u16 = ResponseCode::ACCESS_DENIED.code();
    const DEVICE_BUSY: u16 = ResponseCode::DEVICE_BUSY.code();
    const GENERAL_ERROR: u16 = ResponseCode::GENERAL_ERROR.code();

    match error {
        SonyError::Session(SessionError::Response {
            code: code @ (ACCESS_DENIED | DEVICE_BUSY | GENERAL_ERROR),
            ..
        }) => SonyError::CaptureRefused { operation, code },
        other => other,
    }
}

/// Value of `0xD215` from which an image waits in camera memory.
const IMAGE_IN_MEMORY: i128 = 0x8000;

/// Value of `0xD213` while autofocus is still focusing / not yet settled.
const FOCUS_IN_PROGRESS: i128 = 1;

/// Longest time the shutter stays held down waiting for autofocus (`0xD213`) to leave `1`,
/// capped by [`SonyConfig::capture_timeout`](super::SonyConfig::capture_timeout).
const SHUTTER_HOLD_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum number of stale or trailing objects (`0xFFFFC001`) drained in a single capture call.
const MAX_DRAIN_OBJECTS: usize = 4;

/// Control value that presses a button.
const PRESS: u16 = 2;

/// Control value that releases a button.
const RELEASE: u16 = 1;

/// Interpreted state of Sony property `0xD215` (`OBJECT_IN_MEMORY`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MemoryState {
    /// Idle: no capture in progress and no image queued (`0` or property absent).
    Idle,
    /// Capture or write in progress (`1..0x8000`).
    Busy,
    /// At least one captured object waits at `0xFFFFC001` (`>= 0x8000`).
    ImageReady,
}

/// Outcome of one event-and-property poll for a captured image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImageCheck {
    /// An `ObjectAdded` event arrived or `0xD215 >= 0x8000`.
    Ready,
    /// Properties are fresh and no image is ready yet.
    Pending,
    /// The supplied wait budget expired before an explicit property refresh could start.
    BudgetExpired,
}

/// A downloaded still.
///
/// `Debug` omits the raw image bytes, reporting `data_bytes` instead.
#[derive(Clone, PartialEq, Eq)]
pub struct CapturedImage {
    /// The camera's description of the object (format, size, file name).
    pub info: ObjectInfo,
    /// The image bytes.
    pub data: Vec<u8>,
}

impl fmt::Debug for CapturedImage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CapturedImage")
            .field("info", &self.info)
            .field("data_bytes", &self.data.len())
            .finish()
    }
}

impl<T: PtpSession> SonyCamera<'_, T> {
    /// Captures a still and downloads it.
    ///
    /// Before pressing the shutter, any in-progress capture (`0xD215` in `1..0x8000`) is awaited
    /// up to `capture_timeout` and any stale objects (`0xD215 >= 0x8000`, up to four) are
    /// downloaded and discarded along with pending events, so a late still from an earlier
    /// timed-out capture cannot land inside this capture's window. While the shutter is held,
    /// autofocus (`0xD213 == 1`) is polled up to five seconds (capped by `capture_timeout`). The
    /// shutter is released on every path once pressed, even when waiting fails. After
    /// downloading the primary image, any remaining queued objects from the same shot (such as
    /// the trailing `.ARW` in `RAW+JPEG`, up to four) are drained so camera memory returns to
    /// idle.
    ///
    /// Right after connecting, property values read as zero for a few seconds, which hides a
    /// stale or in-progress image. Call [`SonyCamera::wait_live_view_ready`] first on a body with
    /// live view.
    ///
    /// # Errors
    ///
    /// [`SonyError::CaptureUnsupported`] when the camera does not advertise remote capture,
    /// [`SonyError::CaptureRefused`] when the camera refuses capture with a non-fatal refusal or
    /// busy response (`0x200F`, `0x2019`, or `0x2002`) during memory settle or shutter press while
    /// leaving the shutter released, [`SonyError::CaptureTimeout`] when camera memory fails to
    /// settle before pressing or no image arrives in time, or a session or decoding error.
    pub async fn capture_still(&mut self) -> Result<CapturedImage, SonyError> {
        self.driver.capture_still().await
    }
}

impl<S: PtpSession> SonyDriver<S> {
    pub(crate) async fn capture_still(&mut self) -> Result<CapturedImage, SonyError> {
        if !self.capabilities().supports(Capability::StillCapture) {
            return Err(SonyError::CaptureUnsupported);
        }
        self.settle_memory()
            .await
            .map_err(|error| map_capture_refusal("settle_memory", error))?;
        let held = self.press_and_hold().await;
        let released = self.release_shutter().await;
        let (appeared, hold_elapsed) = match (held, released) {
            (Ok(state), Ok(())) => state,
            (Ok(_), Err(error)) | (Err(error), Err(_)) => return Err(error),
            (Err(error), Ok(())) => return Err(map_capture_refusal("press_and_hold", error)),
        };
        if !appeared {
            let remaining = self.config.capture_timeout.saturating_sub(hold_elapsed);
            self.wait_for_image(remaining).await?;
        }
        let info = self
            .session
            .transaction(op::GET_OBJECT_INFO, &[handle::CAPTURED_IMAGE], None)
            .await?;
        let info = ObjectInfo::decode(&info.data)?;
        let data = self.download_captured().await?;
        self.drain_trailing_objects().await?;
        Ok(CapturedImage { info, data })
    }

    async fn download_captured(&mut self) -> Result<Vec<u8>, SonyError> {
        let outcome = self
            .session
            .transaction_within(
                self.config.download_timeout,
                op::GET_OBJECT,
                &[handle::CAPTURED_IMAGE],
                None,
            )
            .await?;
        Ok(outcome.data)
    }

    fn memory_state(&self) -> MemoryState {
        match self.properties.integer(prop::OBJECT_IN_MEMORY) {
            Some(value) if value >= IMAGE_IN_MEMORY => MemoryState::ImageReady,
            Some(value) if value > 0 => MemoryState::Busy,
            _ => MemoryState::Idle,
        }
    }

    fn is_focusing(&self) -> bool {
        self.properties.integer(prop::FOCUS_INDICATION) == Some(FOCUS_IN_PROGRESS)
    }

    /// Refreshes properties when an event pump did not already do so.
    /// Returns `false` if `budget` expired before an explicit refresh could start.
    async fn refresh_if_needed(
        &mut self, refreshed: bool, budget: Option<(Instant, Duration)>,
    ) -> Result<bool, SonyError> {
        if !refreshed {
            if let Some((started, limit)) = budget
                && self.remaining(started, limit).is_zero()
            {
                return Ok(false);
            }
            self.refresh_properties().await?;
        }
        Ok(true)
    }

    /// Drains pending events and ensures the property table is fresh.
    /// Returns `false` if `budget` expired before an explicit refresh could start.
    async fn sync_properties(
        &mut self, budget: Option<(Instant, Duration)>,
    ) -> Result<bool, SonyError> {
        let (_, refreshed) = self.pump_events_inner(budget).await?;
        self.refresh_if_needed(refreshed.is_some(), budget).await
    }

    /// Waits for any in-progress capture (`0xD215` in `1..0x8000`) to settle and drains any
    /// queued stale objects (`0xD215 >= 0x8000`) and their events before pressing the shutter.
    async fn settle_memory(&mut self) -> Result<(), SonyError> {
        let started = self.session.now();
        let limit = self.config.capture_timeout;
        let budget = RetryBudget::new(started, limit, self.config.poll_interval);
        let _ = self.sync_properties(None).await?;
        let mut drained = 0;
        loop {
            match self.memory_state() {
                MemoryState::Idle => return Ok(()),
                MemoryState::ImageReady => {
                    if drained >= MAX_DRAIN_OBJECTS {
                        return Err(SonyError::CaptureTimeout { timeout: limit });
                    }
                    self.download_captured().await?;
                    drained += 1;
                    let _ = self.sync_properties(None).await?;
                }
                MemoryState::Busy => {
                    if !budget.pause_if_remaining(self.session.now()).await {
                        return Err(SonyError::CaptureTimeout { timeout: limit });
                    }
                    if !self.sync_properties(Some((started, limit))).await? {
                        return Err(SonyError::CaptureTimeout { timeout: limit });
                    }
                }
            }
        }
    }

    /// Presses half then full and holds the shutter while autofocus (`0xD213 == 1`) settles,
    /// returning `(appeared, hold_elapsed)`.
    async fn press_and_hold(&mut self) -> Result<(bool, Duration), SonyError> {
        self.control(prop::SHUTTER_HALF_PRESS, &Value::UInt16(PRESS))
            .await?;
        self.control(prop::SHUTTER_FULL_PRESS, &Value::UInt16(PRESS))
            .await?;
        if self.check_image_within(None).await? == ImageCheck::Ready {
            return Ok((true, Duration::ZERO));
        }
        if !self.is_focusing() {
            return Ok((false, Duration::ZERO));
        }
        let started = self.session.now();
        let limit = SHUTTER_HOLD_TIMEOUT.min(self.config.capture_timeout);
        let budget = RetryBudget::new(started, limit, self.config.poll_interval);
        while self.is_focusing() && !budget.remaining(self.session.now()).is_zero() {
            let _ = budget.pause_if_remaining(self.session.now()).await;
            match self.check_image_within(Some((started, limit))).await? {
                ImageCheck::Ready => return Ok((true, self.waited(started))),
                ImageCheck::Pending => {}
                ImageCheck::BudgetExpired => break,
            }
        }
        Ok((false, self.waited(started)))
    }

    /// Releases full then half press. Both are attempted so a failed first release does not
    /// leave the half-press held.
    async fn release_shutter(&mut self) -> Result<(), SonyError> {
        let full = self
            .control(prop::SHUTTER_FULL_PRESS, &Value::UInt16(RELEASE))
            .await;
        let half = self
            .control(prop::SHUTTER_HALF_PRESS, &Value::UInt16(RELEASE))
            .await;
        full.and(half)
    }

    /// Drains events and checks whether an image appeared (`ObjectAdded` or `0xD215 >= 0x8000`).
    async fn check_image_within(
        &mut self, budget: Option<(Instant, Duration)>,
    ) -> Result<ImageCheck, SonyError> {
        let (events, refreshed) = self.pump_events_inner(budget).await?;
        if events
            .iter()
            .any(|event| matches!(event, SonyEvent::ObjectAdded { .. }))
        {
            return Ok(ImageCheck::Ready);
        }
        if !self.refresh_if_needed(refreshed.is_some(), budget).await? {
            return Ok(ImageCheck::BudgetExpired);
        }
        if self.memory_state() == MemoryState::ImageReady {
            Ok(ImageCheck::Ready)
        } else {
            Ok(ImageCheck::Pending)
        }
    }

    async fn wait_for_image(&mut self, budget: Duration) -> Result<(), SonyError> {
        let started = self.session.now();
        let retry_budget = RetryBudget::new(started, budget, self.config.poll_interval);
        while !retry_budget.remaining(self.session.now()).is_zero() {
            match self.check_image_within(Some((started, budget))).await? {
                ImageCheck::Ready => return Ok(()),
                ImageCheck::Pending => {
                    let _ = retry_budget.pause_if_remaining(self.session.now()).await;
                }
                ImageCheck::BudgetExpired => break,
            }
        }
        Err(SonyError::CaptureTimeout {
            timeout: self.config.capture_timeout,
        })
    }

    /// Drains trailing objects queued by the same shot (e.g. the `.ARW` in `RAW+JPEG`) and their
    /// events so camera memory returns to `0xD215 == 0`.
    async fn drain_trailing_objects(&mut self) -> Result<(), SonyError> {
        let _ = self.sync_properties(None).await?;
        for _ in 0..MAX_DRAIN_OBJECTS {
            if self.memory_state() != MemoryState::ImageReady {
                break;
            }
            self.download_captured().await?;
            let _ = self.sync_properties(None).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captured_image_debug_omits_raw_payload_bytes() {
        let image = CapturedImage {
            info: ObjectInfo {
                object_format: 0x3801,
                filename: "SECRET_STILL.JPG".into(),
                ..ObjectInfo::default()
            },
            data: vec![0xDE, 0xAD, 0xBE, 0xEF, 0x42],
        };
        let shown = format!("{image:?}");
        assert!(shown.contains("CapturedImage"), "{shown}");
        assert!(shown.contains("data_bytes: 5"), "{shown}");
        assert!(shown.contains("object_format: 14337"), "{shown}");
        assert!(!shown.contains("222, 173, 190, 239"), "{shown}");
        assert!(!shown.contains("SECRET_STILL.JPG"), "{shown}");
    }
}
