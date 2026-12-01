//! Runtime-independent local object detection core.
//!
//! This layer holds the pure-Rust building blocks shared by every future detector backend and
//! event sink:
//!
//! - [`types`]: validated [`ObjectClass`], [`NormalizedBox`], [`Detection`], [`RgbFrame`], and
//!   lifecycle event types
//! - [`preprocess`]: reusable [`Preprocessor`] (total `zune-jpeg` decode to RGB plus bilinear
//!   letterbox tensor packing and coordinate un-letterboxing) and deterministic class-wise [`nms`]
//! - [`lifecycle`]: clock-independent [`LifecycleTracker`] state machine with dual-threshold
//!   hysteresis, duplicate-frame dedupe, monotonic-time expiry, and session-generation isolation
//! - [`fake`]: deterministic [`FakeDetector`] implementing [`Detector`] with zero ML weights
//!
//! Inference backends (for example CPU ONNX runtimes), bounded live-view sampling, MQTT event
//! publishing, and ONVIF `PullPoint` events sit above this core in subsequent changes.
//!
//! References:
//! - [COCO detection categories (80-class label map)](https://cocodataset.org/)
//! - ITU-T T.81 / ISO 10918-1 (JPEG)
//! - `docs/architecture.md`, object detection core contract

use thiserror::Error;

pub mod fake;
pub mod lifecycle;
pub mod preprocess;
pub mod types;

pub use fake::FakeDetector;
pub use lifecycle::{LifecycleConfig, LifecycleError, LifecycleStats, LifecycleTracker};
pub use preprocess::{
    DEFAULT_MAX_JPEG_BYTES, DEFAULT_MAX_PIXELS, LetterboxSpec, LetterboxTransform,
    MAX_TARGET_DIMENSION, PixelLayout, PreprocessError, Preprocessor, nms,
};
pub use types::{
    Detection, DetectionEvent, EndReason, EventKind, MAX_FRAME_DIMENSION, MAX_FRAME_PIXELS,
    NormalizedBox, ObjectClass, RgbFrame, SampledFrameMeta, TypeError,
};

/// Errors returned by a [`Detector`] implementation.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DetectError {
    /// The input frame did not meet the detector's requirements.
    #[error("invalid detection frame: {0}")]
    InvalidFrame(String),
    /// The detector backend failed while running inference.
    #[error("detector inference failed: {0}")]
    Inference(String),
    /// The detector is currently unavailable (for example not initialized or unloaded).
    #[error("detector unavailable: {0}")]
    Unavailable(String),
}

/// Synchronous object detector operating on decoded [`RgbFrame`] images.
///
/// Implementations run off the async executor (such as on a dedicated inference thread or
/// blocking pool) and return validated [`Detection`] items in normalized source-frame coordinates.
pub trait Detector: Send {
    /// Run object detection on `frame`.
    ///
    /// # Errors
    /// Returns [`DetectError`] when the frame is rejected, inference fails, or the detector is
    /// unavailable.
    fn detect(&mut self, frame: &RgbFrame) -> Result<Vec<Detection>, DetectError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_error_formats_clearly() {
        assert!(
            DetectError::InvalidFrame("wrong size".into())
                .to_string()
                .contains("wrong size")
        );
        assert!(
            DetectError::Inference("bad tensor".into())
                .to_string()
                .contains("bad tensor")
        );
        assert!(
            DetectError::Unavailable("unloaded".into())
                .to_string()
                .contains("unloaded")
        );
    }
}
