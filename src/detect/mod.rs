//! Local object detection core, optional `rten` ONNX detector, and pure-Rust MQTT 3.1.1 sink.
//!
//! This layer holds the pure-Rust building blocks for issue #113:
//!
//! - [`types`]: validated [`ObjectClass`], [`NormalizedBox`], [`Detection`], [`RgbFrame`], and
//!   lifecycle event types
//! - [`preprocess`]: reusable [`Preprocessor`] (total `zune-jpeg` decode to RGB plus bilinear
//!   letterbox tensor packing and coordinate un-letterboxing) and deterministic class-wise [`nms`]
//! - [`lifecycle`]: clock-independent [`LifecycleTracker`] state machine with dual-threshold
//!   hysteresis, duplicate-frame dedupe, monotonic-time expiry, and session-generation isolation
//! - [`fake`]: deterministic [`FakeDetector`] implementing [`Detector`] with zero ML weights
//! - `onnx` (behind off-by-default cargo feature `detect-onnx`): pure-Rust CPU ONNX detector
//!   backed by `rten` with bounded no-follow loading, constant-time `SHA-256` verification, and
//!   `NanoDet-Plus` / `YOLOX-Nano` post-processing
//! - [`mqtt`]: zero-dependency pure-Rust MQTT 3.1.1 client and Home Assistant `event.mqtt`
//!   publisher with mandatory authentication, retained discovery/availability, non-retained
//!   events, and a bounded non-blocking [`MqttSink`]
//!
//! Bounded live-view sampling, opt-in background capture, and runtime wiring to MQTT and ONVIF
//! `PullPoint` events sit above this layer in subsequent changes.
//!
//! References:
//! - [COCO detection categories (80-class label map)](https://cocodataset.org/)
//! - ITU-T T.81 / ISO 10918-1 (JPEG)
//! - [MQTT Version 3.1.1 (OASIS Standard)](https://docs.oasis-open.org/mqtt/mqtt/v3.1.1/os/mqtt-v3.1.1-os.html)
//! - [Home Assistant MQTT Event integration](https://www.home-assistant.io/integrations/event.mqtt/)
//! - `docs/architecture.md`, object detection core contract

use thiserror::Error;

pub mod fake;
pub mod lifecycle;
pub mod mqtt;
#[cfg(feature = "mqtt-tls")]
pub mod mqtt_tls;
#[cfg(feature = "detect-onnx")]
pub mod onnx;
pub mod preprocess;
pub mod types;

pub use fake::FakeDetector;
pub use lifecycle::{LifecycleConfig, LifecycleError, LifecycleStats, LifecycleTracker};
pub use mqtt::{
    ConnackCode, ConnectPacket, MqttClient, MqttConfig, MqttConnector, MqttError, MqttEvent,
    MqttEventStill, MqttSink, MqttStats, Qos, ServerPacket, TcpConnector,
};
#[cfg(feature = "mqtt-tls")]
pub use mqtt_tls::{DEFAULT_MAX_CA_CERT_BYTES, MqttTlsConfig, MqttTlsConnector, MqttTlsError};
#[cfg(feature = "detect-onnx")]
pub use onnx::{
    DEFAULT_MAX_DETECTIONS, DEFAULT_NMS_IOU_THRESHOLD, DEFAULT_NUM_THREADS,
    DEFAULT_SCORE_THRESHOLD, DecodeOptions, MAX_NUM_THREADS, ModelFormat, OnnxConfig, OnnxDetector,
    OnnxError, parse_sha256_hex,
};
pub use preprocess::{
    DEFAULT_MAX_JPEG_BYTES, DEFAULT_MAX_PIXELS, LetterboxSpec, LetterboxTransform,
    MAX_TARGET_DIMENSION, PixelLayout, PreprocessError, Preprocessor, nms,
};
pub use types::{
    Detection, DetectionEvent, EndReason, EventKind, MAX_FRAME_DIMENSION, MAX_FRAME_PIXELS,
    NormalizedBox, ObjectClass, RgbFrame, SampledFrameMeta, TypeError,
};

/// Default maximum `.onnx` model file size read into memory (64 MiB).
pub const DEFAULT_MAX_MODEL_BYTES: usize = 64 * 1024 * 1024;

/// Maximum inference thread count permitted for the ONNX detector (`rten` thread pool).
pub(crate) const MAX_ONNX_THREADS: usize = 64;

/// Errors returned by a [`Detector`] implementation.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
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
