//! Core domain types for local object detection.
//!
//! All spatial coordinates use validated normalized `[0.0, 1.0]` frame fractions, confidence
//! scores are finite `[0.0, 1.0]` values, and [`RgbFrame`] enforces bounded dimensions and exact
//! byte-length invariants before any inference or preprocessing runs.
//!
//! [`RgbFrame`]'s `Debug` implementation reports dimensions and byte count only, never pixel
//! contents, matching the crate's privacy boundary.
//!
//! References:
//! - [COCO detection categories (80-class label map)](https://cocodataset.org/)
//! - `docs/architecture.md`, object detection core contract

use std::fmt;
use std::time::Instant;

use thiserror::Error;

use crate::media::frame::MAX_DIMENSION;
use crate::media::jpeg::DEFAULT_MAX_PIXELS;

/// Largest accepted width or height in pixels for an [`RgbFrame`].
pub const MAX_FRAME_DIMENSION: u32 = MAX_DIMENSION;

/// Default upper bound on pixels in an [`RgbFrame`] (`4096 * 4096`, matching
/// [`crate::media::jpeg::DEFAULT_MAX_PIXELS`]).
pub const MAX_FRAME_PIXELS: u64 = DEFAULT_MAX_PIXELS;

/// Validation failures when constructing detection domain values.
#[derive(Debug, Clone, PartialEq, Error)]
#[non_exhaustive]
pub enum TypeError {
    /// Bounding box coordinates are non-finite, outside `0.0..=1.0`, or non-positive in size.
    #[error(
        "invalid normalized box '({x_min}, {y_min})..({x_max}, {y_max})': expected finite 0.0..=1.0 with min < max"
    )]
    InvalidBox {
        /// Left edge.
        x_min: f32,
        /// Top edge.
        y_min: f32,
        /// Right edge.
        x_max: f32,
        /// Bottom edge.
        y_max: f32,
    },
    /// Confidence score is non-finite or outside `0.0..=1.0`.
    #[error("invalid confidence '{confidence}': expected finite 0.0..=1.0")]
    InvalidConfidence {
        /// Supplied score.
        confidence: f32,
    },
    /// Frame width or height is zero or exceeds [`MAX_FRAME_DIMENSION`].
    #[error("frame dimensions '{width}x{height}' must be 1..={MAX_FRAME_DIMENSION} in both axes")]
    InvalidFrameDimensions {
        /// Requested width in pixels.
        width: u32,
        /// Requested height in pixels.
        height: u32,
    },
    /// Frame pixel count exceeds [`MAX_FRAME_PIXELS`].
    #[error("frame of '{width}x{height}' exceeds the limit of '{max_pixels}' pixels")]
    FrameTooLarge {
        /// Requested width in pixels.
        width: u32,
        /// Requested height in pixels.
        height: u32,
        /// Pixel cap that was exceeded.
        max_pixels: u64,
    },
    /// Backing RGB buffer does not match `width * height * 3`.
    #[error("RGB buffer length '{actual}' does not match expected '{expected}' bytes")]
    FrameByteLengthMismatch {
        /// Expected byte count (`width * height * 3`).
        expected: usize,
        /// Actual byte count supplied.
        actual: usize,
    },
}

/// Coarse object categories emitted by the local detection pipeline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum ObjectClass {
    /// A human person (`COCO-80` class `0`).
    Person,
    /// A road or rail vehicle (`COCO-80` classes `1`, `2`, `3`, `5`, `6`, `7`).
    Vehicle,
}

impl ObjectClass {
    /// All supported object classes in deterministic canonical order.
    pub const ALL: &[Self] = &[Self::Person, Self::Vehicle];

    /// Stable lowercase wire label for this class.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Vehicle => "vehicle",
        }
    }

    /// `COCO-80` `(class_id, ObjectClass)` pairs mapped by this pipeline, in ascending class-id
    /// order.
    pub(crate) const COCO_MAPPED_CLASSES: [(usize, Self); 7] = [
        (0, Self::Person),
        (1, Self::Vehicle),
        (2, Self::Vehicle),
        (3, Self::Vehicle),
        (5, Self::Vehicle),
        (6, Self::Vehicle),
        (7, Self::Vehicle),
    ];

    /// Map a `COCO-80` 0-based class index to a coarse [`ObjectClass`].
    ///
    /// - `0` (`person`) maps to [`ObjectClass::Person`]
    /// - `1` (`bicycle`), `2` (`car`), `3` (`motorcycle`), `5` (`bus`), `6` (`train`),
    ///   `7` (`truck`) map to [`ObjectClass::Vehicle`]
    /// - All other indices return `None`.
    #[must_use]
    pub const fn from_coco_id(class_id: usize) -> Option<Self> {
        let mut rest: &[(usize, Self)] = &Self::COCO_MAPPED_CLASSES;
        while let [(id, class), tail @ ..] = rest {
            if *id == class_id {
                return Some(*class);
            }
            rest = tail;
        }
        None
    }
}

impl fmt::Display for ObjectClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A validated axis-aligned bounding box in normalized `[0.0, 1.0]` frame coordinates.
///
/// Invariants guaranteed on every instance:
/// - All four coordinates are finite and in `0.0..=1.0`
/// - `x_min < x_max` and `y_min < y_max`
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NormalizedBox {
    x_min: f32,
    y_min: f32,
    x_max: f32,
    y_max: f32,
}

impl NormalizedBox {
    /// Validate and construct a [`NormalizedBox`].
    ///
    /// # Errors
    /// [`TypeError::InvalidBox`] if any coordinate is non-finite, outside `0.0..=1.0`, or if
    /// `x_min >= x_max` or `y_min >= y_max`.
    pub fn new(x_min: f32, y_min: f32, x_max: f32, y_max: f32) -> Result<Self, TypeError> {
        let valid_range = (0.0..=1.0).contains(&x_min)
            && (0.0..=1.0).contains(&y_min)
            && (0.0..=1.0).contains(&x_max)
            && (0.0..=1.0).contains(&y_max);
        if !(valid_range && x_min < x_max && y_min < y_max) {
            return Err(TypeError::InvalidBox {
                x_min,
                y_min,
                x_max,
                y_max,
            });
        }
        Ok(Self {
            // `+ 0.0` canonicalizes `-0.0` to `+0.0` without branching.
            x_min: x_min + 0.0,
            y_min: y_min + 0.0,
            x_max: x_max + 0.0,
            y_max: y_max + 0.0,
        })
    }

    /// Left edge in `[0.0, 1.0)`.
    #[must_use]
    pub const fn x_min(&self) -> f32 {
        self.x_min
    }

    /// Top edge in `[0.0, 1.0)`.
    #[must_use]
    pub const fn y_min(&self) -> f32 {
        self.y_min
    }

    /// Right edge in `(0.0, 1.0]`.
    #[must_use]
    pub const fn x_max(&self) -> f32 {
        self.x_max
    }

    /// Bottom edge in `(0.0, 1.0]`.
    #[must_use]
    pub const fn y_max(&self) -> f32 {
        self.y_max
    }

    /// Normalized box width (`x_max - x_min`).
    #[must_use]
    pub fn width(&self) -> f32 {
        self.x_max - self.x_min
    }

    /// Normalized box height (`y_max - y_min`).
    #[must_use]
    pub fn height(&self) -> f32 {
        self.y_max - self.y_min
    }

    /// Normalized box area in `[0.0, 1.0]`.
    #[must_use]
    pub fn area(&self) -> f32 {
        self.width() * self.height()
    }

    /// Intersection-over-Union with `other`, clamped to `[0.0, 1.0]`.
    ///
    /// Returns `0.0` when the boxes do not overlap or when subnormal dimensions underflow their
    /// union area to zero.
    #[must_use]
    pub fn iou(&self, other: &Self) -> f32 {
        let inter_w = (self.x_max.min(other.x_max) - self.x_min.max(other.x_min)).max(0.0);
        let inter_h = (self.y_max.min(other.y_max) - self.y_min.max(other.y_min)).max(0.0);
        let inter = inter_w * inter_h;
        let union = self.area() + other.area() - inter;
        if union <= 0.0 {
            0.0
        } else {
            (inter / union).clamp(0.0, 1.0)
        }
    }
}

/// A single validated object detection within a frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Detection {
    class: ObjectClass,
    confidence: f32,
    bbox: NormalizedBox,
}

impl Detection {
    /// Construct a validated [`Detection`].
    ///
    /// # Errors
    /// [`TypeError::InvalidConfidence`] when `confidence` is non-finite or outside `0.0..=1.0`.
    pub fn new(
        class: ObjectClass, confidence: f32, bbox: NormalizedBox,
    ) -> Result<Self, TypeError> {
        if !(0.0..=1.0).contains(&confidence) {
            return Err(TypeError::InvalidConfidence { confidence });
        }
        Ok(Self {
            class,
            confidence: confidence + 0.0,
            bbox,
        })
    }

    /// Detected coarse class.
    #[must_use]
    pub const fn class(&self) -> ObjectClass {
        self.class
    }

    /// Detection confidence score in `0.0..=1.0`.
    #[must_use]
    pub const fn confidence(&self) -> f32 {
        self.confidence
    }

    /// Normalized bounding box in source-frame coordinates.
    #[must_use]
    pub const fn bbox(&self) -> NormalizedBox {
        self.bbox
    }
}

/// Validate frame dimensions and return the exact interleaved RGB byte count (`width * height * 3`).
pub(crate) fn validated_rgb_byte_len(width: u32, height: u32) -> Result<usize, TypeError> {
    if !(1..=MAX_FRAME_DIMENSION).contains(&width) || !(1..=MAX_FRAME_DIMENSION).contains(&height) {
        return Err(TypeError::InvalidFrameDimensions { width, height });
    }
    let pixels = u64::from(width) * u64::from(height);
    if pixels > MAX_FRAME_PIXELS {
        return Err(TypeError::FrameTooLarge {
            width,
            height,
            max_pixels: MAX_FRAME_PIXELS,
        });
    }
    // `MAX_FRAME_PIXELS * 3` is 48 MiB, which fits in 32-bit and 64-bit `usize`.
    Ok(usize::try_from(pixels * 3).unwrap_or(usize::MAX))
}

/// A tightly packed 8-bit interleaved RGB image (`3 * width * height` bytes).
///
/// Steady-state callers reuse one [`RgbFrame`] across frames via [`RgbFrame::resize`], keeping its
/// backing allocation when dimensions do not grow.
#[derive(Clone, PartialEq, Eq)]
pub struct RgbFrame {
    width: u32,
    height: u32,
    data: Vec<u8>,
}

impl fmt::Debug for RgbFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RgbFrame")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("bytes", &self.data.len())
            .finish()
    }
}

impl Default for RgbFrame {
    /// A valid 1x1 black scratch frame, ready to be resized in place by a decoder.
    fn default() -> Self {
        Self {
            width: 1,
            height: 1,
            data: vec![0, 0, 0],
        }
    }
}

impl RgbFrame {
    /// Wrap an existing tightly packed RGB byte buffer.
    ///
    /// # Errors
    /// [`TypeError::InvalidFrameDimensions`] for zero or oversized dimensions,
    /// [`TypeError::FrameTooLarge`] above [`MAX_FRAME_PIXELS`], or
    /// [`TypeError::FrameByteLengthMismatch`] when `data.len() != width * height * 3`.
    pub fn new(width: u32, height: u32, data: Vec<u8>) -> Result<Self, TypeError> {
        let expected = validated_rgb_byte_len(width, height)?;
        if data.len() != expected {
            return Err(TypeError::FrameByteLengthMismatch {
                expected,
                actual: data.len(),
            });
        }
        Ok(Self {
            width,
            height,
            data,
        })
    }

    /// Resize the frame in place, reusing existing capacity whenever it is large enough.
    ///
    /// Pixel contents after resizing are unspecified and should be overwritten by the caller.
    /// On error the frame is left unchanged.
    ///
    /// # Errors
    /// [`TypeError::InvalidFrameDimensions`] or [`TypeError::FrameTooLarge`] on invalid dimensions.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<&mut [u8], TypeError> {
        let expected = validated_rgb_byte_len(width, height)?;
        self.data.resize(expected, 0);
        self.width = width;
        self.height = height;
        Ok(&mut self.data)
    }

    /// Frame width in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Frame height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Interleaved RGB bytes (`R, G, B` per pixel, row-major).
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Mutable interleaved RGB bytes (`R, G, B` per pixel, row-major).
    #[must_use]
    pub fn data_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }
}

/// Metadata attached to a live-view frame when it is sampled for detection.
///
/// Lifecycle timing uses [`Self::captured_mono`] exclusively so wall-clock jumps (NTP steps or
/// manual adjustments) cannot skew hysteresis, update intervals, or idle timeouts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampledFrameMeta {
    /// Monotonically increasing camera session generation.
    pub session_gen: u64,
    /// Monotonically increasing frame sequence number within `session_gen`.
    pub frame_seq: u64,
    /// Monotonic capture timestamp used for all lifecycle timing decisions.
    pub captured_mono: Instant,
    /// Wall-clock UTC capture timestamp in milliseconds since the Unix epoch, stamped onto
    /// emitted events.
    pub captured_utc_ms: i64,
}

/// Why an active detection event ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum EndReason {
    /// No detection above the hold threshold arrived before the idle timeout elapsed.
    IdleTimeout,
    /// The service or detection pipeline shut down cleanly.
    Shutdown,
}

impl EndReason {
    /// Stable lowercase wire label for this end reason.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::IdleTimeout => "idle_timeout",
            Self::Shutdown => "shutdown",
        }
    }
}

impl fmt::Display for EndReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Lifecycle transition represented by a [`DetectionEvent`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum EventKind {
    /// A class crossed the entry threshold for the required consecutive hits.
    Start,
    /// An already-active class remained present past the periodic update interval.
    Update,
    /// An active class ended for a specific [`EndReason`].
    End {
        /// Why the event ended.
        reason: EndReason,
    },
    /// Camera visibility was lost while an event was active; state is unknown rather than cleanly
    /// cleared.
    Unavailable,
}

impl EventKind {
    /// Stable lowercase wire label for this event kind.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Update => "update",
            Self::End { .. } => "end",
            Self::Unavailable => "unavailable",
        }
    }
}

impl fmt::Display for EventKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A deterministic lifecycle event emitted for one [`ObjectClass`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct DetectionEvent {
    /// Stable per-run event identifier (`"{run_id}-{event_seq}"`), shared across `Start`,
    /// `Update`, and terminal `End` / `Unavailable` transitions of the same presence interval.
    pub event_id: String,
    /// Camera session generation that produced this event.
    pub session_gen: u64,
    /// Triggering frame sequence number for frame-driven transitions (`Start`, `Update`), or
    /// `None` for timer, disconnect, and shutdown transitions.
    pub frame_seq: Option<u64>,
    /// Detected object class.
    pub class: ObjectClass,
    /// Lifecycle transition kind.
    pub kind: EventKind,
    /// Triggering detection confidence for `Start`/`Update`, or peak confidence for terminal
    /// transitions.
    pub confidence: f32,
    /// Highest confidence observed across the active presence interval.
    pub peak_confidence: f32,
    /// Best normalized bounding box for frame-driven transitions, or `None` for terminal
    /// transitions without a current frame detection.
    pub bbox: Option<NormalizedBox>,
    /// Wall-clock UTC timestamp (ms since Unix epoch) when this active event started.
    pub started_utc_ms: i64,
    /// Wall-clock UTC timestamp (ms since Unix epoch) of this transition.
    pub event_utc_ms: i64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn object_class_mapping_and_display() {
        assert_eq!(
            ObjectClass::ALL,
            &[ObjectClass::Person, ObjectClass::Vehicle]
        );
        assert_eq!(ObjectClass::Person.as_str(), "person");
        assert_eq!(ObjectClass::Vehicle.as_str(), "vehicle");
        assert_eq!(ObjectClass::Person.to_string(), "person");
        assert_eq!(ObjectClass::Vehicle.to_string(), "vehicle");

        assert_eq!(ObjectClass::from_coco_id(0), Some(ObjectClass::Person));
        for id in [1, 2, 3, 5, 6, 7] {
            assert_eq!(
                ObjectClass::from_coco_id(id),
                Some(ObjectClass::Vehicle),
                "coco id {id}"
            );
        }
        for id in [4, 8, 9, 15, 79, 80, usize::MAX] {
            assert_eq!(ObjectClass::from_coco_id(id), None, "coco id {id}");
        }
    }

    #[test]
    fn coco_mapped_classes_matches_from_coco_id_across_coco_80() {
        for id in 0..80_usize {
            let expected = ObjectClass::COCO_MAPPED_CLASSES
                .iter()
                .find_map(|&(mapped_id, class)| (mapped_id == id).then_some(class));
            assert_eq!(ObjectClass::from_coco_id(id), expected, "coco id {id}");
        }
    }

    #[test]
    fn normalized_box_validates_bounds_and_computes_area_and_iou() {
        let b = NormalizedBox::new(-0.0, -0.0, 0.5, 0.25).unwrap();
        assert_eq!(b.x_min().to_bits(), 0.0_f32.to_bits());
        assert_eq!(b.y_min().to_bits(), 0.0_f32.to_bits());
        assert_eq!(b.x_max(), 0.5);
        assert_eq!(b.y_max(), 0.25);
        assert!((b.width() - 0.5).abs() < 1e-6);
        assert!((b.height() - 0.25).abs() < 1e-6);
        assert!((b.area() - 0.125).abs() < 1e-6);
        assert!((b.iou(&b) - 1.0).abs() < 1e-6);

        let half_overlap = NormalizedBox::new(0.25, 0.0, 0.75, 0.25).unwrap();
        // Intersection = 0.25 * 0.25 = 0.0625; Union = 0.125 + 0.125 - 0.0625 = 0.1875 -> 1/3
        assert!((b.iou(&half_overlap) - (1.0 / 3.0)).abs() < 1e-6);

        let disjoint = NormalizedBox::new(0.6, 0.6, 0.9, 0.9).unwrap();
        assert_eq!(b.iou(&disjoint), 0.0);

        // Subnormal dimensions whose area underflows to 0.0 yield 0.0 IoU instead of NaN.
        let tiny = NormalizedBox::new(0.0, 0.0, 1e-25, 1e-25).unwrap();
        assert_eq!(tiny.area(), 0.0);
        assert_eq!(tiny.iou(&tiny), 0.0);

        for bad in [
            (-0.1, 0.0, 0.5, 0.5),
            (0.0, -0.1, 0.5, 0.5),
            (0.0, 0.0, 1.1, 0.5),
            (0.0, 0.0, 0.5, 1.1),
            (f32::NAN, 0.0, 0.5, 0.5),
            (0.0, f32::INFINITY, 0.5, 0.5),
            (0.5, 0.0, 0.5, 0.5),
            (0.6, 0.0, 0.5, 0.5),
            (0.0, 0.5, 0.5, 0.5),
            (0.0, 0.6, 0.5, 0.5),
        ] {
            let err = NormalizedBox::new(bad.0, bad.1, bad.2, bad.3).unwrap_err();
            assert!(err.to_string().contains("invalid normalized box"));
        }
    }

    #[test]
    fn detection_validates_confidence() {
        let bbox = NormalizedBox::new(0.1, 0.2, 0.3, 0.4).unwrap();
        let det = Detection::new(ObjectClass::Person, -0.0, bbox).unwrap();
        assert_eq!(det.class(), ObjectClass::Person);
        assert_eq!(det.confidence().to_bits(), 0.0_f32.to_bits());
        assert_eq!(det.bbox(), bbox);

        let det_one = Detection::new(ObjectClass::Vehicle, 1.0, bbox).unwrap();
        assert_eq!(det_one.confidence(), 1.0);

        for bad in [-0.01, 1.01, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let err = Detection::new(ObjectClass::Person, bad, bbox).unwrap_err();
            assert!(err.to_string().contains("invalid confidence"));
        }
    }

    #[test]
    fn rgb_frame_validates_reuses_capacity_and_redacts_debug() {
        let default_frame = RgbFrame::default();
        assert_eq!((default_frame.width(), default_frame.height()), (1, 1));
        assert_eq!(default_frame.data(), &[0, 0, 0]);

        let mut frame = RgbFrame::new(4, 3, vec![42_u8; 4 * 3 * 3]).unwrap();
        assert_eq!((frame.width(), frame.height()), (4, 3));
        assert_eq!(frame.data().len(), 36);
        frame.data_mut()[0] = 99;
        assert_eq!(frame.data()[0], 99);

        let dbg = format!("{frame:?}");
        assert!(dbg.contains("width: 4"));
        assert!(dbg.contains("height: 3"));
        assert!(dbg.contains("bytes: 36"));
        assert!(!dbg.contains("99"));
        assert!(!dbg.contains("42"));

        let ptr = frame.data().as_ptr();
        let buf = frame.resize(2, 2).unwrap();
        assert_eq!(buf.len(), 12);
        assert_eq!(frame.data().as_ptr(), ptr);
        assert_eq!((frame.width(), frame.height()), (2, 2));

        // Failed resize leaves frame unchanged.
        let before = frame.clone();
        assert!(matches!(
            frame.resize(0, 2),
            Err(TypeError::InvalidFrameDimensions {
                width: 0,
                height: 2
            })
        ));
        assert!(matches!(
            frame.resize(2, 0),
            Err(TypeError::InvalidFrameDimensions {
                width: 2,
                height: 0
            })
        ));
        assert!(matches!(
            frame.resize(MAX_FRAME_DIMENSION + 1, 1),
            Err(TypeError::InvalidFrameDimensions { .. })
        ));
        assert!(matches!(
            frame.resize(1, MAX_FRAME_DIMENSION + 1),
            Err(TypeError::InvalidFrameDimensions { .. })
        ));
        assert!(matches!(
            frame.resize(5000, 5000),
            Err(TypeError::FrameTooLarge {
                width: 5000,
                height: 5000,
                max_pixels: MAX_FRAME_PIXELS
            })
        ));
        assert_eq!(frame, before);

        let mismatch = RgbFrame::new(2, 2, vec![0; 11]).unwrap_err();
        assert_eq!(
            mismatch,
            TypeError::FrameByteLengthMismatch {
                expected: 12,
                actual: 11
            }
        );
        assert!(mismatch.to_string().contains("expected '12'"));
        assert!(
            RgbFrame::new(0, 2, vec![])
                .unwrap_err()
                .to_string()
                .contains("frame dimensions")
        );
        assert!(
            RgbFrame::new(5000, 5000, vec![])
                .unwrap_err()
                .to_string()
                .contains("exceeds the limit")
        );
    }

    #[test]
    fn event_enums_display_and_labels() {
        assert_eq!(EndReason::IdleTimeout.as_str(), "idle_timeout");
        assert_eq!(EndReason::Shutdown.as_str(), "shutdown");
        assert_eq!(EndReason::IdleTimeout.to_string(), "idle_timeout");
        assert_eq!(EndReason::Shutdown.to_string(), "shutdown");

        assert_eq!(EventKind::Start.as_str(), "start");
        assert_eq!(EventKind::Update.as_str(), "update");
        assert_eq!(
            EventKind::End {
                reason: EndReason::IdleTimeout
            }
            .as_str(),
            "end"
        );
        assert_eq!(EventKind::Unavailable.as_str(), "unavailable");
        assert_eq!(EventKind::Start.to_string(), "start");
        assert_eq!(EventKind::Update.to_string(), "update");
        assert_eq!(
            EventKind::End {
                reason: EndReason::Shutdown
            }
            .to_string(),
            "end"
        );
        assert_eq!(EventKind::Unavailable.to_string(), "unavailable");
    }
}
