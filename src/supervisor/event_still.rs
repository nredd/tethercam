//! Bounded in-memory storage and validation for event-triggered full-resolution stills.
//!
//! Holds at most one validated JPEG and its metadata in memory behind an `Arc<RwLock<_>>` with
//! zero disk writes and a manual `Debug` implementation that reports byte length rather than
//! image bytes.
//!
//! References:
//! - `docs/detection.md`, event-triggered full-resolution still capture
//! - ITU-T T.81 / ISO 10918-1 (JPEG)

use std::fmt::{self, Write as _};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{Duration, Instant};

use thiserror::Error;

use super::source::StillObject;
use crate::detect::ObjectClass;
use crate::detect::mqtt::{EventStillJson, push_event_still_fields};
use crate::media::{JpegDecoder, validate_jpeg_structure};
use crate::onvif::service::{EventSnapshot, EventSnapshotSource};
use crate::ptp::codes::FORMAT_EXIF_JPEG;

/// Maximum accepted byte length of an event-triggered full-resolution JPEG still (`32 MiB`).
pub(crate) const EVENT_STILL_MAX_BYTES: usize = 32 * 1024 * 1024;

/// Maximum accepted pixel count declared in an event-triggered still JPEG header (`100 MP`).
pub(crate) const EVENT_STILL_MAX_PIXELS: u64 = crate::media::STILL_MAX_PIXELS;

/// Attempt-based cooldown tracker shared by the detection worker and supervisor actor.
#[derive(Debug)]
pub(crate) struct EventStillCooldown {
    cooldown: Duration,
    last_attempt: Option<Instant>,
}

impl EventStillCooldown {
    pub(crate) const fn new(cooldown: Duration) -> Self {
        Self {
            cooldown,
            last_attempt: None,
        }
    }

    pub(crate) fn is_cooling_down(&self, now: Instant) -> bool {
        self.last_attempt
            .is_some_and(|prev| now.saturating_duration_since(prev) < self.cooldown)
    }

    pub(crate) fn record_attempt(&mut self, now: Instant) {
        self.last_attempt = Some(now);
    }
}

/// Trigger handed from [`DetectionWorker`](super::detect::DetectionWorker) to
/// [`Supervisor`](super::Supervisor) on a tracked detection `EventKind::Start`.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EventStillTrigger {
    pub(crate) event_id: String,
    pub(crate) class: ObjectClass,
    pub(crate) confidence: f32,
    pub(crate) session_gen: u64,
}

/// Validated latest event-triggered full-resolution still and its metadata.
#[derive(Clone, PartialEq)]
pub(crate) struct EventStill {
    pub(crate) event_id: String,
    pub(crate) class: ObjectClass,
    pub(crate) confidence: f32,
    pub(crate) captured_utc_ms: i64,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) jpeg: Arc<[u8]>,
}

impl fmt::Debug for EventStill {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventStill")
            .field("event_id", &self.event_id)
            .field("class", &self.class)
            .field("confidence", &self.confidence)
            .field("captured_utc_ms", &self.captured_utc_ms)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("bytes", &self.jpeg.len())
            .finish()
    }
}

/// Bounded in-memory state holding at most one event-triggered still and an in-flight flag.
#[derive(Default)]
pub(crate) struct EventStillState {
    pub(crate) latest: Option<EventStill>,
    pub(crate) in_flight: bool,
}

impl fmt::Debug for EventStillState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EventStillState")
            .field("in_flight", &self.in_flight)
            .field("bytes", &self.latest.as_ref().map_or(0, |s| s.jpeg.len()))
            .field("latest", &self.latest)
            .finish()
    }
}

/// Shared handle to [`EventStillState`] implementing [`EventSnapshotSource`].
#[derive(Clone)]
pub(crate) struct EventStillStore(Arc<RwLock<EventStillState>>);

impl fmt::Debug for EventStillStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.0.read().unwrap_or_else(PoisonError::into_inner);
        f.debug_tuple("EventStillStore").field(&*state).finish()
    }
}

/// Clears [`EventStillState::in_flight`] on every exit path from a still capture.
pub(crate) struct InFlightGuard<'a> {
    lock: &'a RwLock<EventStillState>,
    armed: bool,
}

impl InFlightGuard<'_> {
    /// Store the newly validated still and clear `in_flight` atomically under one write lock.
    pub(crate) fn finish_success(mut self, still: EventStill) {
        let mut state = self.lock.write().unwrap_or_else(PoisonError::into_inner);
        state.latest = Some(still);
        state.in_flight = false;
        self.armed = false;
    }
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.lock
                .write()
                .unwrap_or_else(PoisonError::into_inner)
                .in_flight = false;
        }
    }
}

impl EventStillStore {
    pub(crate) fn new() -> Self {
        Self(Arc::new(RwLock::new(EventStillState::default())))
    }

    /// Mark an event still capture as in flight until the returned guard drops (or
    /// [`InFlightGuard::finish_success`] atomically replaces the still and clears `in_flight`).
    pub(crate) fn begin_capture(&self) -> InFlightGuard<'_> {
        self.0
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .in_flight = true;
        InFlightGuard {
            lock: &self.0,
            armed: true,
        }
    }

    /// Append the leading-comma `"event_still":{...}` JSON member for `/tethercam/status`
    /// directly into `out`.
    pub(crate) fn write_status_json_member(&self, out: &mut String) {
        let state = self.0.read().unwrap_or_else(PoisonError::into_inner);
        out.push_str(",\"event_still\":{");
        if let Some(still) = &state.latest {
            push_event_still_fields(
                out,
                &EventStillJson {
                    event_id: &still.event_id,
                    class: still.class,
                    confidence: still.confidence,
                    captured_utc_ms: still.captured_utc_ms,
                    width: still.width,
                    height: still.height,
                    bytes: still.jpeg.len(),
                },
            );
            let _ = write!(out, ",\"in_flight\":{}", state.in_flight);
        } else {
            let _ = write!(out, "\"in_flight\":{}", state.in_flight);
        }
        out.push('}');
    }
}

impl EventSnapshotSource for EventStillStore {
    fn event_snapshot(&self) -> EventSnapshot {
        let state = self.0.read().unwrap_or_else(PoisonError::into_inner);
        if state.in_flight {
            EventSnapshot::InFlight
        } else if let Some(still) = &state.latest {
            EventSnapshot::Ready(still.jpeg.to_vec())
        } else {
            EventSnapshot::Empty
        }
    }
}

/// Why an event-triggered captured still was rejected before entering [`EventStillStore`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub(crate) enum EventStillValidationError {
    /// PTP `ObjectInfo.object_format` was not EXIF/JPEG (`0x3801`).
    #[error("unsupported object format")]
    UnsupportedObjectFormat,
    /// Payload exceeded [`EVENT_STILL_MAX_BYTES`] (`32 MiB`).
    #[error("still exceeds 32 MiB limit")]
    TooLarge,
    /// Payload did not begin with the JPEG Start-Of-Image (`0xFF 0xD8`) marker.
    #[error("still payload is not JPEG")]
    NotJpeg,
    /// JPEG structural framing (`SOI`..`EOI`) failed validation.
    #[error("still JPEG structure is malformed")]
    MalformedStructure,
    /// JPEG header dimensions were missing, invalid, or exceeded [`EVENT_STILL_MAX_PIXELS`].
    #[error("still JPEG header dimensions are invalid or exceed 100 MP")]
    MalformedHeader,
}

impl EventStillValidationError {
    /// Static `snake_case` category for structured logging.
    pub(crate) const fn reason(self) -> &'static str {
        match self {
            Self::UnsupportedObjectFormat => "object_format",
            Self::TooLarge => "too_large",
            Self::NotJpeg => "not_jpeg",
            Self::MalformedStructure => "malformed_structure",
            Self::MalformedHeader => "malformed_header",
        }
    }
}

/// Validate an event-triggered captured still without decoding full-sensor pixels.
///
/// Checks PTP EXIF/JPEG `object_format == 0x3801`, size cap ([`EVENT_STILL_MAX_BYTES`]), JPEG
/// `SOI`, structural completeness (`SOI`..`EOI`), and header-only dimensions within
/// [`EVENT_STILL_MAX_PIXELS`] (`100 MP`).
pub(crate) fn validate_event_still(
    image: StillObject,
) -> Result<(Arc<[u8]>, u32, u32), EventStillValidationError> {
    if image.object_format != FORMAT_EXIF_JPEG {
        return Err(EventStillValidationError::UnsupportedObjectFormat);
    }
    if image.data.len() > EVENT_STILL_MAX_BYTES {
        return Err(EventStillValidationError::TooLarge);
    }
    if !image.data.starts_with(&[0xff, 0xd8]) {
        return Err(EventStillValidationError::NotJpeg);
    }
    if validate_jpeg_structure(&image.data).is_err() {
        return Err(EventStillValidationError::MalformedStructure);
    }
    let (width, height) = JpegDecoder::with_max_pixels(EVENT_STILL_MAX_PIXELS)
        .dimensions_within(&image.data)
        .map_err(|_| EventStillValidationError::MalformedHeader)?;
    Ok((Arc::from(image.data), width, height))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::supervisor::testing::jpeg as valid_jpeg;

    fn jpeg_with_sof_dimensions(width: u16, height: u16) -> Vec<u8> {
        let mut jpeg = valid_jpeg(32, 32);
        let sof = jpeg
            .windows(2)
            .position(|w| w[0] == 0xFF && matches!(w[1], 0xC0..=0xC2))
            .expect("valid JPEG carries a SOF marker");
        let h = height.to_be_bytes();
        let w = width.to_be_bytes();
        jpeg[sof + 5] = h[0];
        jpeg[sof + 6] = h[1];
        jpeg[sof + 7] = w[0];
        jpeg[sof + 8] = w[1];
        jpeg
    }

    fn captured(object_format: u16, data: Vec<u8>) -> StillObject {
        StillObject {
            object_format,
            data,
        }
    }

    #[test]
    fn validate_event_still_accepts_valid_and_high_megapixel_headers_without_pixel_decode() {
        let small = valid_jpeg(64, 48);
        let (bytes, w, h) =
            validate_event_still(captured(FORMAT_EXIF_JPEG, small.clone())).unwrap();
        assert_eq!((w, h), (64, 48));
        assert_eq!(&*bytes, small.as_slice());

        // 24 MP (Sony A7 III 6000x4000) and 100 MP (10000x10000) headers pass header-only check.
        let a7iii = jpeg_with_sof_dimensions(6000, 4000);
        let (_, w, h) = validate_event_still(captured(FORMAT_EXIF_JPEG, a7iii)).unwrap();
        assert_eq!((w, h), (6000, 4000));

        let hundred_mp = jpeg_with_sof_dimensions(10_000, 10_000);
        let (_, w, h) = validate_event_still(captured(FORMAT_EXIF_JPEG, hundred_mp)).unwrap();
        assert_eq!((w, h), (10_000, 10_000));
    }

    #[test]
    fn validate_event_still_rejects_bad_format_oversize_non_jpeg_corrupt_and_over_100mp() {
        let jpeg = valid_jpeg(32, 32);
        let mut truncated = jpeg.clone();
        truncated.truncate(jpeg.len() - 4);
        let over_100mp = jpeg_with_sof_dimensions(12_000, 10_000);

        let cases = [
            (
                captured(0x3800, jpeg),
                EventStillValidationError::UnsupportedObjectFormat,
                "object_format",
            ),
            (
                captured(FORMAT_EXIF_JPEG, vec![0; EVENT_STILL_MAX_BYTES + 1]),
                EventStillValidationError::TooLarge,
                "too_large",
            ),
            (
                captured(FORMAT_EXIF_JPEG, b"not a jpeg".to_vec()),
                EventStillValidationError::NotJpeg,
                "not_jpeg",
            ),
            (
                captured(FORMAT_EXIF_JPEG, truncated),
                EventStillValidationError::MalformedStructure,
                "malformed_structure",
            ),
            (
                captured(FORMAT_EXIF_JPEG, vec![0xFF, 0xD8, 0xFF, 0xD9]),
                EventStillValidationError::MalformedHeader,
                "malformed_header",
            ),
            (
                captured(FORMAT_EXIF_JPEG, over_100mp),
                EventStillValidationError::MalformedHeader,
                "malformed_header",
            ),
        ];

        for (image, expected_err, expected_reason) in cases {
            let err = validate_event_still(image).unwrap_err();
            assert_eq!(err, expected_err);
            assert_eq!(err.reason(), expected_reason);
            assert_ne!(err.to_string(), "");
        }
    }

    #[test]
    fn store_tracks_in_flight_latest_debug_redaction_and_status_json() {
        let store = EventStillStore::new();
        let member = || {
            let mut out = String::new();
            store.write_status_json_member(&mut out);
            out
        };
        assert_eq!(store.event_snapshot(), EventSnapshot::Empty);
        assert_eq!(member(), ",\"event_still\":{\"in_flight\":false}");
        assert!(format!("{store:?}").contains("bytes: 0"));

        {
            let _guard = store.begin_capture();
            assert_eq!(store.event_snapshot(), EventSnapshot::InFlight);
            assert_eq!(member(), ",\"event_still\":{\"in_flight\":true}");
        }
        assert_eq!(store.event_snapshot(), EventSnapshot::Empty);

        let jpeg = valid_jpeg(64, 48);
        let sentinel_bytes = format!("{:?}", &jpeg[..8]).trim_end_matches(']').to_owned();
        let guard = store.begin_capture();
        guard.finish_success(EventStill {
            event_id: "run-1-person-1".into(),
            class: ObjectClass::Person,
            confidence: 0.9123,
            captured_utc_ms: 1_750_000_000_123,
            width: 64,
            height: 48,
            jpeg: Arc::from(jpeg.clone()),
        });
        assert_eq!(store.event_snapshot(), EventSnapshot::Ready(jpeg.clone()));
        let debug = format!("{store:?}");
        assert!(debug.contains(&format!("bytes: {}", jpeg.len())));
        assert!(!debug.contains(&sentinel_bytes), "{debug}");
        assert!(!debug.contains("jpeg: ["), "{debug}");

        let json: serde_json::Value =
            serde_json::from_str(&format!("{{{}}}", &member()[1..])).unwrap();
        assert_eq!(json["event_still"]["event_id"], "run-1-person-1");
        assert_eq!(json["event_still"]["class"], "person");
        assert_eq!(json["event_still"]["confidence"], 0.9123);
        assert_eq!(
            json["event_still"]["captured_utc_ms"],
            1_750_000_000_123_i64
        );
        assert_eq!(json["event_still"]["width"], 64);
        assert_eq!(json["event_still"]["height"], 48);
        assert_eq!(json["event_still"]["bytes"], jpeg.len());
        assert_eq!(json["event_still"]["in_flight"], false);

        // Starting a second capture flips in_flight to true while keeping metadata intact.
        let _second = store.begin_capture();
        assert_eq!(store.event_snapshot(), EventSnapshot::InFlight);
        let json: serde_json::Value =
            serde_json::from_str(&format!("{{{}}}", &member()[1..])).unwrap();
        assert_eq!(json["event_still"]["in_flight"], true);
        assert_eq!(json["event_still"]["event_id"], "run-1-person-1");

        let mut cooldown = EventStillCooldown::new(Duration::from_secs(10));
        assert!(format!("{cooldown:?}").contains("EventStillCooldown"));
        let t0 = Instant::now();
        assert!(!cooldown.is_cooling_down(t0));
        cooldown.record_attempt(t0);
        assert!(cooldown.is_cooling_down(t0 + Duration::from_secs(5)));
        assert!(!cooldown.is_cooling_down(t0 + Duration::from_secs(10)));
    }

    proptest::proptest! {
        #[test]
        fn validate_event_still_never_panics_on_arbitrary_bytes(
            data in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..4096),
            format in proptest::prelude::any::<u16>(),
        ) {
            let _ = validate_event_still(captured(format, data.clone()));
            let mut jpeg_prefixed = Vec::with_capacity(data.len() + 2);
            jpeg_prefixed.extend_from_slice(&[0xff, 0xd8]);
            jpeg_prefixed.extend_from_slice(&data);
            let _ = validate_event_still(captured(FORMAT_EXIF_JPEG, jpeg_prefixed));
        }
    }
}
