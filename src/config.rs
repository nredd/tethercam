//! Configuration and credential storage.
//!
//! References:
//! - [TOML](https://toml.io/)

#[cfg(test)]
mod concurrency_tests;
#[cfg(test)]
mod diagnostic_tests;
#[cfg(test)]
mod durability_tests;
#[cfg(test)]
mod listener_tests;
#[cfg(test)]
mod slot_tests;
mod slots;
#[cfg(test)]
mod tests;

pub(crate) use slots::{CameraSlot, ValidatedProcessConfig};

use std::fs::{self, File};
use std::io::{self, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;
use zeroize::{Zeroize, Zeroizing};

pub use crate::secret::Secret;
pub(crate) use crate::secret::is_unprintable;

/// Configuration failures.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum Error {
    /// An I/O operation failed.
    #[error("configuration I/O: {0}")]
    Io(#[from] io::Error),
    /// The configuration cannot be parsed.
    #[error("invalid configuration: {0}")]
    Parse(String),
    /// A field failed validation.
    #[error("invalid `{key}`: '{value}'")]
    Validation {
        /// Name of the field.
        key: &'static str,
        /// Invalid value, redacted for credentials.
        value: String,
    },
    /// Owner-only file permissions are required.
    #[error("configuration file must not be accessible by group or others")]
    Permissions,
    /// The platform does not provide a usable configuration directory.
    #[error("cannot determine configuration directory")]
    ConfigDirectory,
    /// The system random number generator failed.
    #[error("system random number generator failed")]
    Random,
    /// Serializing the configuration failed.
    #[error("configuration serialization failed")]
    Serialize,
}

/// Credentials shared by both network protocols.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Credentials {
    /// Generated username.
    pub username: Secret,
    /// Generated password.
    pub password: Secret,
}

/// How stream video frames are captured from the camera.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum CaptureMode {
    /// Continuous live-view JPEG frames (default; zero shutter actuations).
    #[default]
    LiveView,
    /// Opt-in low-FPS full-resolution still capture downscaled to fit within
    /// `still_stream_max_width` x `still_stream_max_height`. Requires
    /// `allow_shutter_stream = true`; enable Silent Shooting on the camera body to avoid
    /// mechanical shutter wear.
    Still,
}

/// Explicit operator confirmation required alongside [`CaptureMode::Still`] because Sony PTP
/// cannot portably verify Silent Shooting across bodies. Serializes and deserializes as a TOML
/// boolean (`false` = [`Self::Denied`], `true` = [`Self::Allowed`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "bool", into = "bool")]
pub enum ShutterStreamConsent {
    /// Still-stream shutter actuation is not acknowledged (default).
    #[default]
    Denied,
    /// Operator explicitly acknowledges mechanical shutter wear risk and Silent Shooting setup.
    Allowed,
}

impl ShutterStreamConsent {
    /// Whether the operator explicitly allowed still-stream shutter actuation.
    #[must_use]
    pub const fn is_allowed(self) -> bool {
        matches!(self, Self::Allowed)
    }
}

impl From<bool> for ShutterStreamConsent {
    fn from(allowed: bool) -> Self {
        if allowed { Self::Allowed } else { Self::Denied }
    }
}

impl From<ShutterStreamConsent> for bool {
    fn from(consent: ShutterStreamConsent) -> Self {
        consent.is_allowed()
    }
}

/// Secondary low-resolution H.264 sub-stream settings (`[streams.sub]`). Disabled by default.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct SubStreamConfig {
    /// Enable the secondary low-resolution H.264 stream on `/live/sub` (default `false`).
    pub enabled: bool,
    /// Maximum sub-stream output width in pixels (default `640`, even, `320..=1_920`).
    pub max_width: u32,
    /// Maximum sub-stream output height in pixels (default `480`, even, `240..=1_080`).
    pub max_height: u32,
    /// Sub-stream H.264 bitrate in bits per second (default `500_000`).
    pub bitrate: u32,
    /// Sub-stream frames per second (default `15`, `1..=120`).
    pub frame_rate: u32,
}

impl Default for SubStreamConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_width: 640,
            max_height: 480,
            bitrate: 500_000,
            frame_rate: 15,
        }
    }
}

/// Preferred H.264 video encoder backend (`[streams].encoder`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum VideoEncoder {
    /// Pure-Rust software H.264 encoder (`"software"`, default).
    #[default]
    Software,
    /// Prefer hardware encoding (VA-API on Linux) when available, falling back to software.
    Auto,
    /// Require Linux VA-API hardware encoding; fail closed if unavailable.
    Vaapi,
    /// Require macOS VideoToolbox hardware encoding (reserved seam; currently fails closed).
    VideoToolbox,
}

impl VideoEncoder {
    /// Canonical lowercase configuration name for this encoder backend.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Software => "software",
            Self::Auto => "auto",
            Self::Vaapi => "vaapi",
            Self::VideoToolbox => "videotoolbox",
        }
    }
}

/// Stream settings.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct Streams {
    /// Frames per second.
    pub frame_rate: u32,
    /// H.264 bitrate in bits per second.
    pub bitrate: u32,
    /// Enable the H.264 stream.
    pub h264: bool,
    /// Enable the JPEG stream.
    pub mjpeg: bool,
    /// Preferred H.264 encoder backend (`"software"` default, `"auto"`, `"vaapi"`, or
    /// `"videotoolbox"`).
    pub encoder: VideoEncoder,
    /// Optional explicit Linux DRM render node path (e.g. `"/dev/dri/renderD128"`). Valid only
    /// when `encoder` is `"vaapi"` or `"auto"`.
    pub vaapi_device: Option<PathBuf>,
    /// Serve ONVIF snapshots as full-resolution stills instead of the newest live-view frame.
    /// Each snapshot releases the shutter and writes to the card; off by default. Non-fatal
    /// still failures (e.g. Movie mode, autofocus miss, RAW-only, or unsupported capture)
    /// fall back to the live-view JPEG.
    pub full_resolution_snapshot: bool,
    /// Stream frame capture source (`"live_view"` default or opt-in `"still"`).
    pub capture_mode: CaptureMode,
    /// Dual opt-in confirmation required when `capture_mode = "still"` (default `false` /
    /// [`ShutterStreamConsent::Denied`]). Sony PTP cannot portably verify Silent Shooting across
    /// bodies; confirm Silent Shooting is enabled on the camera body to avoid mechanical shutter
    /// wear.
    pub allow_shutter_stream: ShutterStreamConsent,
    /// Delay in milliseconds after each completed still capture before taking the next still
    /// when `capture_mode = "still"` (default `5000`, `2_000..=3_600_000`).
    pub still_interval_ms: u64,
    /// Maximum downscaled output width in pixels for `capture_mode = "still"` (default `1920`,
    /// even, `320..=1920`).
    pub still_stream_max_width: u32,
    /// Maximum downscaled output height in pixels for `capture_mode = "still"` (default `1080`,
    /// even, `240..=1080`).
    pub still_stream_max_height: u32,
    /// Optional maximum output stream width in pixels (even, `320..=4096`, or `320..=2040` when
    /// `mjpeg = true` to satisfy RFC 2435). Must be paired with `max_height`.
    pub max_width: Option<u32>,
    /// Optional maximum output stream height in pixels (even, `320..=4096`, or `320..=2040` when
    /// `mjpeg = true` to satisfy RFC 2435). Must be paired with `max_width`.
    pub max_height: Option<u32>,
    /// Secondary low-resolution H.264 sub-stream (`/live/sub`, `[streams.sub]`).
    pub sub: SubStreamConfig,
}

impl Default for Streams {
    fn default() -> Self {
        Self {
            frame_rate: 15,
            bitrate: 2_000_000,
            h264: true,
            mjpeg: true,
            encoder: VideoEncoder::Software,
            vaapi_device: None,
            full_resolution_snapshot: false,
            capture_mode: CaptureMode::LiveView,
            allow_shutter_stream: ShutterStreamConsent::Denied,
            still_interval_ms: 5_000,
            still_stream_max_width: 1_920,
            still_stream_max_height: 1_080,
            max_width: None,
            max_height: None,
            sub: SubStreamConfig::default(),
        }
    }
}

/// How the camera is reached. Selected explicitly; there is never an automatic fallback.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum CameraBackend {
    /// Raw USB through `nusb`: the default for Sony Alpha PTP bodies.
    #[default]
    Usb,
    /// Experimental macOS `ImageCaptureCore` (`docs/macos-camera.md`): needs a build with the
    /// `macos-icc` feature. Selects `camera_id`, else the one camera it discovers.
    Icc,
    /// Linux V4L2 (`uvcvideo`) capture for UVC webcams, USB-HDMI capture dongles, and native-UVC
    /// cameras (issue `#173`).
    V4l2,
}

impl CameraBackend {
    /// Canonical lowercase configuration and CLI name for this backend.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Usb => "usb",
            Self::Icc => "icc",
            Self::V4l2 => "v4l2",
        }
    }
}

/// Which V4L2 video stream to open when a UVC device exposes multiple capture nodes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum V4l2StreamKind {
    /// Standard visible-light RGB/color stream (`"rgb"`, default).
    #[default]
    Rgb,
    /// Monochrome infrared stream (`"ir"`, e.g. 850 nm Windows Hello IR).
    Ir,
}

/// Preferred V4L2 capture pixel format (`[camera].pixel_format`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum V4l2PixelFormat {
    /// Negotiate the best supported capture pixel format automatically (`"auto"`, default).
    #[default]
    Auto,
    /// Motion JPEG (`MJPG`, `"mjpeg"`).
    Mjpeg,
    /// Packed YUV 4:2:2 (`YUYV`, `"yuyv"`).
    Yuyv,
    /// Semi-planar YUV 4:2:0 (`NV12`, `"nv12"`).
    Nv12,
    /// 8-bit monochrome luminance (`GREY`, `"grey"`).
    Grey,
}

/// Whether a V4L2 camera stops streaming when idle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum IdleStreaming {
    /// Stop capture when no clients or idle detectors demand frames (`"stop"`, default).
    #[default]
    Stop,
    /// Keep V4L2 streaming active while idle for faster subscriber startup (`"keep_warm"`).
    KeepWarm,
}

/// Desired infrared illuminator mode for UVC IR streams (`[camera].ir_emitter`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[non_exhaustive]
pub enum V4l2IrEmitter {
    /// Restore device default illumination mode (`"auto"`).
    Auto,
    /// Enable IR illumination (`"on"`).
    On,
    /// Request IR illumination off (`"off"`), only when supported by camera firmware.
    Off,
}

/// Camera multi-device selection and backend-specific capture settings (`[camera]`).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct CameraConfig {
    /// Optional 4-digit hexadecimal USB vendor ID selector (e.g. `"054c"` or `"046d"`).
    pub vendor_id: Option<String>,
    /// Optional 4-digit hexadecimal USB product ID selector (e.g. `"0c34"` or `"085e"`).
    pub product_id: Option<String>,
    /// Optional USB serial number selector (redacted in `Debug`, never logged). Cannot be set
    /// together with legacy top-level `camera_serial`.
    pub serial: Option<Secret>,
    /// Optional USB topology port path selector (e.g. `"2-1"` or `"1-2.3"`).
    pub usb_port: Option<String>,
    /// Explicit V4L2 device node path (e.g. `"/dev/video0"`). Valid only with
    /// `camera_backend = "v4l2"`.
    pub device_path: Option<PathBuf>,
    /// V4L2 stream selection (`"rgb"` default or `"ir"`). Valid only with
    /// `camera_backend = "v4l2"`.
    pub stream: V4l2StreamKind,
    /// Optional V4L2 capture width in pixels (even, `160..=8192`). Must be paired with `height`;
    /// valid only with `camera_backend = "v4l2"`.
    pub width: Option<u32>,
    /// Optional V4L2 capture height in pixels (even, `160..=8192`). Must be paired with `width`;
    /// valid only with `camera_backend = "v4l2"`.
    pub height: Option<u32>,
    /// Preferred V4L2 capture pixel format (`"auto"` default). Valid only with
    /// `camera_backend = "v4l2"`.
    pub pixel_format: V4l2PixelFormat,
    /// V4L2 idle streaming policy (`"stop"` default or `"keep_warm"`). Valid only with
    /// `camera_backend = "v4l2"`.
    pub idle_streaming: IdleStreaming,
    /// Optional Logitech Brio 4K diagonal field of view in degrees (`65`, `78`, or `90`). Valid
    /// only with `camera_backend = "v4l2"`.
    pub fov_degrees: Option<u16>,
    /// Optional HDR toggle (`true` or `false`) applied on V4L2 stream startup. Valid only with
    /// `camera_backend = "v4l2"`.
    pub hdr: Option<bool>,
    /// Optional IR emitter mode (`"auto"`, `"on"`, or `"off"`). Valid only with
    /// `camera_backend = "v4l2"`.
    pub ir_emitter: Option<V4l2IrEmitter>,
}

impl CameraConfig {
    /// Parse `vendor_id` as a `u16` when set to four ASCII hexadecimal digits.
    #[must_use]
    pub fn vendor_id_u16(&self) -> Option<u16> {
        self.vendor_id.as_deref().and_then(parse_hex_u16)
    }

    /// Parse `product_id` as a `u16` when set to four ASCII hexadecimal digits.
    #[must_use]
    pub fn product_id_u16(&self) -> Option<u16> {
        self.product_id.as_deref().and_then(parse_hex_u16)
    }
}

/// Model architecture and input resolution for local object detection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum DetectModelFormat {
    /// `NanoDet-Plus` 320x320.
    #[default]
    #[serde(rename = "nanodet_plus_320")]
    NanoDetPlus320,
    /// `NanoDet-Plus` 416x416.
    #[serde(rename = "nanodet_plus_416")]
    NanoDetPlus416,
    /// `YOLOX-Nano` 416x416.
    #[serde(rename = "yolox_nano_416")]
    YoloxNano416,
}

impl DetectModelFormat {
    /// Canonical lowercase configuration and CLI name for this model format.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NanoDetPlus320 => "nanodet_plus_320",
            Self::NanoDetPlus416 => "nanodet_plus_416",
            Self::YoloxNano416 => "yolox_nano_416",
        }
    }

    /// Convert to the ONNX detector [`crate::detect::ModelFormat`].
    #[cfg(feature = "detect-onnx")]
    #[must_use]
    pub const fn to_onnx_format(self) -> crate::detect::ModelFormat {
        match self {
            Self::NanoDetPlus320 => crate::detect::ModelFormat::NanoDetPlus320,
            Self::NanoDetPlus416 => crate::detect::ModelFormat::NanoDetPlus416,
            Self::YoloxNano416 => crate::detect::ModelFormat::YoloxNano416,
        }
    }
}

/// Object categories tracked by local object detection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum DetectClass {
    /// A human person (`COCO-80` class `0`).
    Person,
    /// A road or rail vehicle (`COCO-80` classes `1`, `2`, `3`, `5`, `6`, `7`).
    Vehicle,
}

impl DetectClass {
    /// Convert to [`crate::detect::ObjectClass`].
    #[must_use]
    pub const fn to_object_class(self) -> crate::detect::ObjectClass {
        match self {
            Self::Person => crate::detect::ObjectClass::Person,
            Self::Vehicle => crate::detect::ObjectClass::Vehicle,
        }
    }
}

/// Local object detection settings (`[detect]`). Disabled by default.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct DetectConfig {
    /// Enable local live-view object detection (default `false`).
    pub enabled: bool,
    /// Opt-in low-rate live-view polling at `sample_interval_ms` even when zero RTSP clients are
    /// connected (default `false`).
    pub capture_when_idle: bool,
    /// Target interval between sampled frames in milliseconds (default `1000`, `500..=10_000`).
    pub sample_interval_ms: u64,
    /// ONNX model architecture and input resolution (default `nanodet_plus_320`).
    pub model_format: DetectModelFormat,
    /// Local path to an explicitly installed `.onnx` model file.
    pub model_path: Option<PathBuf>,
    /// Expected 64-character lowercase hexadecimal `SHA-256` digest of `model_path`.
    pub model_sha256: Option<String>,
    /// Inference worker thread count (default `2`, `1..=64`).
    pub num_threads: usize,
    /// Minimum confidence required to accumulate hits and start an event (default `0.55`).
    pub enter_confidence: f32,
    /// Minimum confidence required to keep an active event alive (default `0.40`).
    pub hold_confidence: f32,
    /// Consecutive qualifying frames required before starting an event (default `2`, `>= 1`).
    pub min_consecutive_hits: u32,
    /// Idle duration in milliseconds before an active event ends (default `5000`, `500..=300_000`).
    pub idle_timeout_ms: u64,
    /// Periodic update interval in milliseconds for active events (default `5000`, `500..=300_000`).
    pub update_interval_ms: u64,
    /// Class-wise NMS `IoU` suppression threshold (default `0.45`, finite `0.0..=1.0`).
    pub nms_iou_threshold: f32,
    /// Maximum detections kept per frame after NMS (default `16`, `1..=256`).
    pub max_detections: usize,
    /// Enabled coarse object classes (default `["person", "vehicle"]`, must be non-empty).
    pub classes: Vec<DetectClass>,
    /// Trigger one full-resolution still capture on tracked detection `start` events, gated by
    /// `still_cooldown_secs` (default `false`). Requires `detect.enabled = true`.
    pub capture_still_on_event: bool,
    /// Minimum cooldown in seconds between event-triggered still capture attempts (default `60`,
    /// `10..=86_400` when `capture_still_on_event = true`).
    pub still_cooldown_secs: u64,
}

impl Default for DetectConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            capture_when_idle: false,
            sample_interval_ms: 1_000,
            model_format: DetectModelFormat::NanoDetPlus320,
            model_path: None,
            model_sha256: None,
            num_threads: 2,
            enter_confidence: 0.55,
            hold_confidence: 0.40,
            min_consecutive_hits: 2,
            idle_timeout_ms: 5_000,
            update_interval_ms: 5_000,
            nms_iou_threshold: 0.45,
            max_detections: 16,
            classes: vec![DetectClass::Person, DetectClass::Vehicle],
            capture_still_on_event: false,
            still_cooldown_secs: 60,
        }
    }
}

/// MQTT 3.1.1 Home Assistant event sink settings (`[mqtt]`). Disabled by default.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct MqttConfig {
    /// Enable publishing detection events to an MQTT broker (default `false`).
    pub enabled: bool,
    /// Broker hostname or IP address on a private LAN or tunnel.
    pub broker_host: String,
    /// Broker TCP port (default `1883`; typically `8883` when `tls = true`).
    pub broker_port: u16,
    /// Enable MQTT over TLS (`mqtts://`, default `false`). Requires building with
    /// `--features mqtt-tls`.
    pub tls: bool,
    /// Optional path to PEM-encoded CA certificate(s) to pin exclusively when `tls = true`.
    /// When unset, Mozilla's `webpki-roots` bundle is trusted.
    pub ca_cert_path: Option<PathBuf>,
    /// Optional DNS name or IP address overriding `broker_host` for TLS SNI and SAN verification
    /// when `tls = true`.
    pub server_name: Option<String>,
    /// Required MQTT authentication username (redacted in `Debug`, never logged).
    pub username: Secret,
    /// Required MQTT authentication password (redacted in `Debug`, never logged).
    pub password: Secret,
    /// Topic prefix for availability and event topics (default `"tethercam"`).
    pub topic_prefix: String,
    /// MQTT keep-alive interval in seconds (default `30`, `5..=3_600`).
    pub keep_alive_secs: u16,
    /// Delivery `QoS` (`0` or `1`, default `0`).
    pub qos: u8,
}

impl Default for MqttConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            broker_host: String::new(),
            broker_port: 1883,
            tls: false,
            ca_cert_path: None,
            server_name: None,
            username: Secret::new(String::new()),
            password: Secret::new(String::new()),
            topic_prefix: crate::detect::mqtt::DEFAULT_TOPIC_PREFIX.into(),
            keep_alive_secs: crate::detect::mqtt::DEFAULT_KEEP_ALIVE_SECS,
            qos: 0,
        }
    }
}

/// ONVIF Events / `PullPoint` service settings (`[events]`). Disabled by default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
#[non_exhaustive]
pub struct EventsConfig {
    /// Advertise and serve `/onvif/events_service` and `/onvif/events_subscription/*`
    /// (default `false`).
    pub enabled: bool,
}

/// Complete validated configuration.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[non_exhaustive]
pub struct Config {
    /// RTSP bind address.
    pub rtsp_address: IpAddr,
    /// RTSP bind port.
    pub rtsp_port: u16,
    /// ONVIF bind address.
    pub onvif_address: IpAddr,
    /// ONVIF bind port.
    pub onvif_port: u16,
    /// Optional network interface name.
    pub interface: Option<String>,
    /// Camera access path. Defaults to raw USB when absent.
    #[serde(default)]
    pub camera_backend: CameraBackend,
    /// Optional legacy USB serial selector; absent selects a camera automatically. Redacted when
    /// formatted. Cannot be set together with `[camera].serial`, and rejected with
    /// `camera_backend = "icc"` (which selects by `camera_id`).
    #[serde(default)]
    pub camera_serial: Option<Secret>,
    /// Optional exact `ImageCaptureCore` device identifier, as printed by `tethercam cameras`.
    /// `icc` only: with it set, other attached devices are ignored and an absent device waits,
    /// never falling back. Absent selects the sole discovered camera. Redacted when formatted.
    #[serde(default)]
    pub camera_id: Option<Secret>,
    /// Camera multi-device selection and backend-specific capture settings (`[camera]`).
    #[serde(default)]
    pub camera: CameraConfig,
    /// Device name advertised to clients.
    pub device_name: String,
    /// Logging level.
    pub log_level: String,
    /// Persisted ONVIF endpoint identity.
    pub endpoint_uuid: uuid::Uuid,
    /// Stream configuration.
    pub streams: Streams,
    /// Shared protocol credentials.
    pub credentials: Credentials,
    /// Local object detection configuration (disabled by default).
    #[serde(default)]
    pub detect: DetectConfig,
    /// MQTT 3.1.1 event sink configuration (disabled by default).
    #[serde(default)]
    pub mqtt: MqttConfig,
    /// ONVIF Events / `PullPoint` service configuration (disabled by default).
    #[serde(default)]
    pub events: EventsConfig,
}

/// Longest `camera_id` in UTF-8 bytes, the framework identifier bound
/// (`transport::icc::MAX_ID_BYTES`, which the `icc` feature gate keeps this module from naming; a test
/// pins them together).
pub(crate) const MAX_CAMERA_ID_BYTES: usize = 1024;

/// An exact identifier: nonempty, bounded, no padding (a copy-paste slip would otherwise wait
/// forever for a camera that cannot match) and nothing [`is_unprintable`], NUL included. What
/// `tethercam cameras` prints and what it refuses to print are the same rule.
pub(crate) fn valid_camera_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_CAMERA_ID_BYTES
        && id == id.trim()
        && !id.chars().any(is_unprintable)
}

fn parse_hex_u16(value: &str) -> Option<u16> {
    if value.len() == 4 && value.bytes().all(|b| b.is_ascii_hexdigit()) {
        u16::from_str_radix(value, 16).ok()
    } else {
        None
    }
}

fn is_valid_serial(serial: &str) -> bool {
    !serial.is_empty() && serial == serial.trim() && !serial.chars().any(is_unprintable)
}

fn is_valid_usb_port(port: &str) -> bool {
    !port.is_empty()
        && port.len() <= 64
        && !port.chars().any(|c| c.is_whitespace() || is_unprintable(c))
}

fn is_valid_sha256_lower_hex(hex: &str) -> bool {
    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Validate a broker hostname or TLS server name (IPv4/IPv6 literal or RFC 1035 / WHATWG DNS
/// name) matching `rustls_pki_types::ServerName::try_from` semantics without requiring TLS crates
/// at default features.
fn is_valid_host_or_ip(name: &str) -> bool {
    if name.parse::<IpAddr>().is_ok() {
        return true;
    }
    if name.is_empty() || name.len() > 253 {
        return false;
    }
    let trimmed = name.strip_suffix('.').unwrap_or(name);
    if trimmed.is_empty() {
        return false;
    }
    let mut last_label = "";
    for label in trimmed.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return false;
        }
        last_label = label;
    }
    !is_numeric_or_hex_label(last_label)
}

fn is_numeric_or_hex_label(label: &str) -> bool {
    if label.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    label
        .strip_prefix("0x")
        .or_else(|| label.strip_prefix("0X"))
        .is_some_and(|rest| rest.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn check_field(
    ok: bool, key: &'static str, value: &dyn ToString,
) -> Result<(), slots::ValidationFailure> {
    if ok {
        Ok(())
    } else {
        Err(slots::ValidationFailure {
            key,
            value: value.to_string(),
        })
    }
}

fn check_paired_even_dimensions(
    width: Option<u32>, height: Option<u32>, width_key: &'static str, height_key: &'static str,
    min: u32, max: u32,
) -> Result<(), slots::ValidationFailure> {
    match (width, height) {
        (None, None) => Ok(()),
        (Some(w), Some(h)) => {
            check_field(
                (min..=max).contains(&w) && w.is_multiple_of(2),
                width_key,
                &w,
            )?;
            check_field(
                (min..=max).contains(&h) && h.is_multiple_of(2),
                height_key,
                &h,
            )
        }
        (Some(_), None) => Err(slots::ValidationFailure {
            key: height_key,
            value: format!("must be set when {width_key} is set"),
        }),
        (None, Some(_)) => Err(slots::ValidationFailure {
            key: width_key,
            value: format!("must be set when {height_key} is set"),
        }),
    }
}

fn random_hex(
    bytes: usize, fill: &mut dyn FnMut(&mut [u8]) -> Result<(), getrandom::Error>,
) -> Result<String, Error> {
    let mut random = Zeroizing::new(vec![0_u8; bytes]);
    fill(&mut random).map_err(|_| Error::Random)?;
    let mut result = String::with_capacity(bytes * 2);
    for byte in random.iter() {
        for nibble in [byte >> 4, byte & 0x0f] {
            result.push(char::from(if nibble < 10 {
                b'0' + nibble
            } else {
                b'a' + nibble - 10
            }));
        }
    }
    Ok(result)
}

impl Config {
    /// Generate defaults with fresh credentials and identity.
    ///
    /// # Errors
    /// Returns an error if the operating system cannot provide randomness.
    pub fn generate() -> Result<Self, Error> {
        Self::generate_with(&mut getrandom::fill)
    }

    fn generate_with(
        fill: &mut dyn FnMut(&mut [u8]) -> Result<(), getrandom::Error>,
    ) -> Result<Self, Error> {
        let mut id = [0_u8; 16];
        fill(&mut id).map_err(|_| Error::Random)?;
        let endpoint_uuid = uuid::Builder::from_random_bytes(id).into_uuid();
        let credentials = Credentials {
            username: Secret::new(random_hex(16, fill)?),
            password: Secret::new(random_hex(32, fill)?),
        };
        Ok(Self {
            endpoint_uuid,
            credentials,
            ..Self::unconfigured(CameraBackend::Usb)
        })
    }
    /// In-memory defaults for read-only `tethercam cameras` discovery when no configuration file
    /// exists yet. Never persisted or used for network listeners.
    pub(crate) fn unconfigured(camera_backend: CameraBackend) -> Self {
        Self {
            rtsp_address: IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            rtsp_port: 8554,
            onvif_address: IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED),
            onvif_port: 8080,
            interface: None,
            camera_backend,
            camera_serial: None,
            camera_id: None,
            camera: CameraConfig::default(),
            device_name: "tethercam".into(),
            log_level: "info".into(),
            endpoint_uuid: uuid::Uuid::nil(),
            streams: Streams::default(),
            credentials: Credentials {
                username: Secret::new(String::new()),
                password: Secret::new(String::new()),
            },
            detect: DetectConfig::default(),
            mqtt: MqttConfig::default(),
            events: EventsConfig::default(),
        }
    }

    /// Effective USB/V4L2 serial selector, combining `[camera].serial` and legacy top-level
    /// `camera_serial`. Validation guarantees both cannot be set simultaneously.
    #[must_use]
    pub fn effective_camera_serial(&self) -> Option<&Secret> {
        self.camera.serial.as_ref().or(self.camera_serial.as_ref())
    }

    /// Validate every configurable value.
    ///
    /// # Errors
    /// Returns the invalid key and value, with credentials and selectors redacted.
    pub fn validate(&self) -> Result<(), Error> {
        slots::validate_single_config(self)
    }

    /// Resolve a legacy single-camera configuration into a validated one-slot process plan.
    pub(crate) fn resolve_slots(&self) -> Result<ValidatedProcessConfig, Error> {
        slots::resolve_single_config(self)
    }
    /// Load and validate a protected file.
    ///
    /// # Errors
    /// Returns an error for I/O, unsafe permissions, parse errors or invalid values.
    pub fn load(path: &Path) -> Result<Self, Error> {
        let contents = read_protected_config(path)?;
        let config: Self = parse_toml_with_redaction(&contents)?;
        config.validate()?;
        Ok(config)
    }
    /// Load an existing configuration or create one with fresh credentials.
    ///
    /// # Errors
    /// Returns an error if generation, creation, loading, or validation fails.
    pub fn load_or_create(path: &Path) -> Result<Self, Error> {
        Self::load_or_create_with(
            path,
            &mut Self::load,
            &mut Self::generate,
            &mut Self::create,
            &mut sync_directory,
        )
    }

    fn load_or_create_with(
        path: &Path, load: &mut dyn FnMut(&Path) -> Result<Self, Error>,
        generate: &mut dyn FnMut() -> Result<Self, Error>,
        create: &mut dyn FnMut(&Self, &Path) -> Result<(), Error>,
        sync: &mut dyn FnMut(&Path) -> io::Result<()>,
    ) -> Result<Self, Error> {
        load_or_create_generic(path, load, generate, create, sync, Ok)
    }

    fn load_or_create_single_slot_with(
        path: &Path, load: &mut dyn FnMut(&Path) -> Result<Option<Self>, Error>,
        generate: &mut dyn FnMut() -> Result<Self, Error>,
        create: &mut dyn FnMut(&Self, &Path) -> Result<(), Error>,
        sync: &mut dyn FnMut(&Path) -> io::Result<()>,
    ) -> Result<Option<Self>, Error> {
        load_or_create_generic(path, load, generate, create, sync, |cfg| Ok(Some(cfg)))
    }
    /// Atomically create a new configuration without overwriting an existing one.
    ///
    /// # Errors
    /// Returns an error if validation or file creation fails.
    pub fn create(&self, path: &Path) -> Result<(), Error> {
        self.create_with_sync(path, &mut sync_directory)
    }

    fn create_with_sync(
        &self, path: &Path, sync: &mut dyn FnMut(&Path) -> io::Result<()>,
    ) -> Result<(), Error> {
        self.create_with_storage(path, sync, cfg!(unix), &mut FileStorage)
    }

    fn create_with_storage(
        &self, path: &Path, sync: &mut dyn FnMut(&Path) -> io::Result<()>, unix: bool,
        storage: &mut dyn Storage,
    ) -> Result<(), Error> {
        self.validate()?;
        check_supported_permissions(unix)?;
        let parent = config_parent(path);
        create_directories(parent, sync)?;
        let mut temp = storage.new_file(parent)?;
        let contents = Zeroizing::new(storage.serialize(self).map_err(|_| Error::Serialize)?);
        storage.write(&mut temp, contents.as_bytes())?;
        storage.sync(&temp)?;
        temp.persist_noclobber(path)
            .map_err(|e| Error::Io(e.error))?;
        sync(parent)?;
        Ok(())
    }
}

fn validate_log_level(level: &str) -> Result<(), slots::ValidationFailure> {
    check_field(
        ["error", "warn", "info", "debug", "trace"].contains(&level),
        "log_level",
        &level,
    )
}

/// Maximum UTF-8 byte length for a camera `device_name`.
const MAX_DEVICE_NAME_LEN: usize = 256;

fn validate_camera_bundle(
    bundle: &slots::CameraBundleRef<'_>,
) -> Result<(), slots::ValidationFailure> {
    validate_streams(bundle.streams)?;
    check_field(
        bundle.device_name.len() <= MAX_DEVICE_NAME_LEN,
        "device_name",
        &"exceeds 256 bytes",
    )?;
    check_field(
        !bundle.device_name.chars().any(is_unprintable),
        "device_name",
        &"contains unprintable characters",
    )?;
    check_field(
        !bundle.device_name.trim().is_empty(),
        "device_name",
        &bundle.device_name,
    )?;
    if let Some(value) = bundle.interface {
        check_field(
            !value.chars().any(is_unprintable),
            "interface",
            &"contains unprintable characters",
        )?;
        check_field(!value.trim().is_empty(), "interface", &value)?;
    }
    validate_camera_selectors(bundle)?;
    validate_v4l2_camera(bundle)?;
    check_field(
        !bundle.credentials.username.expose().is_empty(),
        "credentials.username",
        &"[REDACTED]",
    )?;
    check_field(
        !bundle.credentials.password.expose().is_empty(),
        "credentials.password",
        &"[REDACTED]",
    )?;
    crate::rtsp::digest::Credentials::validate(
        bundle.credentials.username.expose(),
        bundle.credentials.password.expose(),
        "tethercam",
    )
    .map_err(|_| slots::ValidationFailure {
        key: "credentials",
        value: "[REDACTED]".into(),
    })?;
    check_field(
        !bundle.endpoint_uuid.is_nil(),
        "endpoint_uuid",
        &bundle.endpoint_uuid,
    )?;
    validate_detect(bundle.detect)?;
    validate_mqtt(bundle.mqtt, bundle.detect)?;
    Ok(())
}

fn validate_camera_selectors(
    bundle: &slots::CameraBundleRef<'_>,
) -> Result<(), slots::ValidationFailure> {
    let c = bundle.camera;
    if let Some(serial) = bundle.camera_serial {
        check_field(
            is_valid_serial(serial.expose()),
            "camera_serial",
            &"[REDACTED]",
        )?;
        check_field(
            bundle.camera_backend != CameraBackend::Icc,
            "camera_serial",
            &"unused with camera_backend = \"icc\"",
        )?;
    }
    if let Some(id) = bundle.camera_id {
        // Never echo the identifier: it names a private device.
        check_field(
            valid_camera_id(id.expose()),
            "camera_id",
            &"empty, padded, over 1024 bytes or containing control, format or separator characters",
        )?;
        check_field(
            bundle.camera_backend == CameraBackend::Icc,
            "camera_id",
            &format!(
                "unused with camera_backend = \"{}\"",
                bundle.camera_backend.as_str()
            ),
        )?;
    }
    for (key, hex_id) in [
        ("camera.vendor_id", &c.vendor_id),
        ("camera.product_id", &c.product_id),
    ] {
        if let Some(hex_id) = hex_id {
            check_field(
                bundle.camera_backend != CameraBackend::Icc,
                key,
                &"unused with camera_backend = \"icc\"",
            )?;
            check_field(
                parse_hex_u16(hex_id).is_some(),
                key,
                &"expected 4 hexadecimal digits",
            )?;
        }
    }
    if let Some(serial) = &c.serial {
        check_field(
            bundle.camera_backend != CameraBackend::Icc,
            "camera.serial",
            &"unused with camera_backend = \"icc\"",
        )?;
        check_field(
            bundle.camera_serial.is_none(),
            "camera.serial",
            &"cannot be set together with `camera_serial`",
        )?;
        check_field(
            is_valid_serial(serial.expose()),
            "camera.serial",
            &"[REDACTED]",
        )?;
    }
    if let Some(usb_port) = &c.usb_port {
        check_field(
            bundle.camera_backend != CameraBackend::Icc,
            "camera.usb_port",
            &"unused with camera_backend = \"icc\"",
        )?;
        check_field(
            is_valid_usb_port(usb_port),
            "camera.usb_port",
            &"must be a non-empty USB port path without whitespace or control characters",
        )?;
    }
    Ok(())
}

fn validate_v4l2_camera(
    bundle: &slots::CameraBundleRef<'_>,
) -> Result<(), slots::ValidationFailure> {
    let c = bundle.camera;
    if bundle.camera_backend != CameraBackend::V4l2 {
        for (key, is_default) in [
            ("camera.device_path", c.device_path.is_none()),
            ("camera.stream", c.stream == V4l2StreamKind::Rgb),
            ("camera.width", c.width.is_none()),
            ("camera.height", c.height.is_none()),
            (
                "camera.pixel_format",
                c.pixel_format == V4l2PixelFormat::Auto,
            ),
            (
                "camera.idle_streaming",
                c.idle_streaming == IdleStreaming::Stop,
            ),
            ("camera.fov_degrees", c.fov_degrees.is_none()),
            ("camera.hdr", c.hdr.is_none()),
            ("camera.ir_emitter", c.ir_emitter.is_none()),
        ] {
            check_field(is_default, key, &"requires camera_backend = \"v4l2\"")?;
        }
        return Ok(());
    }
    if let Some(fov) = c.fov_degrees {
        check_field(
            matches!(fov, 65 | 78 | 90),
            "camera.fov_degrees",
            &"must be 65, 78, or 90",
        )?;
    }
    if let Some(path) = &c.device_path {
        check_field(
            path.is_absolute(),
            "camera.device_path",
            &"must be a non-empty absolute path",
        )?;
    }
    check_paired_even_dimensions(
        c.width,
        c.height,
        "camera.width",
        "camera.height",
        160,
        8_192,
    )
}

fn validate_streams(s: &Streams) -> Result<(), slots::ValidationFailure> {
    check_field(
        s.frame_rate > 0 && s.frame_rate <= 120,
        "streams.frame_rate",
        &s.frame_rate,
    )?;
    check_field(
        (1..=crate::media::encoder::MAX_BITRATE_BPS).contains(&s.bitrate),
        "streams.bitrate",
        &s.bitrate,
    )?;
    check_field(s.h264 || s.mjpeg, "streams", &"no streams enabled")?;
    if s.encoder == VideoEncoder::Vaapi && s.h264 {
        check_field(
            crate::media::encoder::vaapi_hrd_bitrate_ok(s.bitrate, s.frame_rate),
            "streams.bitrate",
            &"too low for VA-API 3-frame HRD buffer (require bitrate * 3 >= frame_rate)",
        )?;
    }
    if let Some(path) = &s.vaapi_device {
        check_field(
            matches!(s.encoder, VideoEncoder::Vaapi | VideoEncoder::Auto),
            "streams.vaapi_device",
            &"requires streams.encoder = \"vaapi\" or \"auto\"",
        )?;
        check_field(
            path.is_absolute(),
            "streams.vaapi_device",
            &"must be a non-empty absolute path",
        )?;
    }
    let max_dim = if s.mjpeg { 2_040 } else { 4_096 };
    check_paired_even_dimensions(
        s.max_width,
        s.max_height,
        "streams.max_width",
        "streams.max_height",
        320,
        max_dim,
    )?;
    if s.capture_mode == CaptureMode::Still {
        check_field(
            s.allow_shutter_stream.is_allowed(),
            "streams.allow_shutter_stream",
            &"must be true when streams.capture_mode = \"still\"; repeated still capture causes mechanical shutter wear unless Silent Shooting / Electronic Shutter is enabled on the camera body",
        )?;
        check_field(
            (2_000..=3_600_000).contains(&s.still_interval_ms),
            "streams.still_interval_ms",
            &s.still_interval_ms,
        )?;
        check_field(
            (320..=1_920).contains(&s.still_stream_max_width)
                && s.still_stream_max_width.is_multiple_of(2),
            "streams.still_stream_max_width",
            &s.still_stream_max_width,
        )?;
        check_field(
            (240..=1_080).contains(&s.still_stream_max_height)
                && s.still_stream_max_height.is_multiple_of(2),
            "streams.still_stream_max_height",
            &s.still_stream_max_height,
        )?;
    }
    validate_sub_stream(&s.sub, s.encoder)
}

fn validate_sub_stream(
    sub: &SubStreamConfig, encoder: VideoEncoder,
) -> Result<(), slots::ValidationFailure> {
    check_field(
        sub.frame_rate > 0 && sub.frame_rate <= 120,
        "streams.sub.frame_rate",
        &sub.frame_rate,
    )?;
    check_field(
        (1..=crate::media::encoder::MAX_BITRATE_BPS).contains(&sub.bitrate),
        "streams.sub.bitrate",
        &sub.bitrate,
    )?;
    if encoder == VideoEncoder::Vaapi && sub.enabled {
        check_field(
            crate::media::encoder::vaapi_hrd_bitrate_ok(sub.bitrate, sub.frame_rate),
            "streams.sub.bitrate",
            &"too low for VA-API 3-frame HRD buffer (require bitrate * 3 >= frame_rate)",
        )?;
    }
    check_field(
        (320..=1_920).contains(&sub.max_width) && sub.max_width.is_multiple_of(2),
        "streams.sub.max_width",
        &sub.max_width,
    )?;
    check_field(
        (240..=1_080).contains(&sub.max_height) && sub.max_height.is_multiple_of(2),
        "streams.sub.max_height",
        &sub.max_height,
    )
}

fn validate_detect(d: &DetectConfig) -> Result<(), slots::ValidationFailure> {
    if !d.enabled {
        check_field(
            !d.capture_still_on_event,
            "detect.capture_still_on_event",
            &"requires detect.enabled = true",
        )?;
        return Ok(());
    }
    let path_ok = d
        .model_path
        .as_deref()
        .is_some_and(|p| !p.as_os_str().is_empty());
    check_field(path_ok, "detect.model_path", &"missing or empty model_path")?;
    let sha_ok = d
        .model_sha256
        .as_deref()
        .is_some_and(is_valid_sha256_lower_hex);
    check_field(
        sha_ok,
        "detect.model_sha256",
        &"expected 64 lowercase hexadecimal digits",
    )?;
    check_field(
        (500..=10_000).contains(&d.sample_interval_ms),
        "detect.sample_interval_ms",
        &d.sample_interval_ms,
    )?;
    check_field(
        (1..=64).contains(&d.num_threads),
        "detect.num_threads",
        &d.num_threads,
    )?;
    check_field(
        d.enter_confidence.is_finite() && d.enter_confidence > 0.0 && d.enter_confidence <= 1.0,
        "detect.enter_confidence",
        &d.enter_confidence,
    )?;
    check_field(
        d.hold_confidence.is_finite()
            && d.hold_confidence > 0.0
            && d.hold_confidence <= d.enter_confidence,
        "detect.hold_confidence",
        &d.hold_confidence,
    )?;
    check_field(
        d.min_consecutive_hits >= 1,
        "detect.min_consecutive_hits",
        &d.min_consecutive_hits,
    )?;
    check_field(
        (500..=300_000).contains(&d.idle_timeout_ms),
        "detect.idle_timeout_ms",
        &d.idle_timeout_ms,
    )?;
    check_field(
        (500..=300_000).contains(&d.update_interval_ms),
        "detect.update_interval_ms",
        &d.update_interval_ms,
    )?;
    check_field(
        d.nms_iou_threshold.is_finite() && (0.0..=1.0).contains(&d.nms_iou_threshold),
        "detect.nms_iou_threshold",
        &d.nms_iou_threshold,
    )?;
    check_field(
        (1..=256).contains(&d.max_detections),
        "detect.max_detections",
        &d.max_detections,
    )?;
    check_field(
        !d.classes.is_empty(),
        "detect.classes",
        &"must not be empty",
    )?;
    if d.capture_still_on_event {
        check_field(
            (10..=86_400).contains(&d.still_cooldown_secs),
            "detect.still_cooldown_secs",
            &d.still_cooldown_secs,
        )?;
    }
    Ok(())
}

fn validate_mqtt(m: &MqttConfig, d: &DetectConfig) -> Result<(), slots::ValidationFailure> {
    if !m.enabled {
        return Ok(());
    }
    check_field(d.enabled, "mqtt.enabled", &"requires detect.enabled = true")?;
    check_field(
        is_valid_host_or_ip(&m.broker_host),
        "mqtt.broker_host",
        &m.broker_host,
    )?;
    check_field(m.broker_port != 0, "mqtt.broker_port", &m.broker_port)?;
    let user = m.username.expose();
    let user_ok = !user.is_empty() && !user.contains('\0') && u16::try_from(user.len()).is_ok();
    check_field(user_ok, "mqtt.username", &"[REDACTED]")?;
    let pass = m.password.expose();
    let pass_ok = !pass.is_empty() && !pass.contains('\0') && u16::try_from(pass.len()).is_ok();
    check_field(pass_ok, "mqtt.password", &"[REDACTED]")?;
    check_field(
        crate::detect::mqtt::validate_topic_prefix(&m.topic_prefix).is_ok(),
        "mqtt.topic_prefix",
        &m.topic_prefix,
    )?;
    check_field(
        (5..=3_600).contains(&m.keep_alive_secs),
        "mqtt.keep_alive_secs",
        &m.keep_alive_secs,
    )?;
    check_field(matches!(m.qos, 0 | 1), "mqtt.qos", &m.qos)?;
    if m.tls {
        if let Some(path) = &m.ca_cert_path {
            check_field(
                !path.as_os_str().is_empty(),
                "mqtt.ca_cert_path",
                &"empty ca_cert_path",
            )?;
        }
        if let Some(name) = &m.server_name {
            check_field(is_valid_host_or_ip(name), "mqtt.server_name", name)?;
        }
    } else {
        check_field(
            m.ca_cert_path.is_none(),
            "mqtt.ca_cert_path",
            &"unused with mqtt.tls = false",
        )?;
        check_field(
            m.server_name.is_none(),
            "mqtt.server_name",
            &"unused with mqtt.tls = false",
        )?;
    }
    Ok(())
}

/// Maximum configuration file size read into memory (1 MiB).
const MAX_CONFIG_BYTES: usize = 1024 * 1024;

fn map_config_read_error(error: crate::bounded_file::FileReadError) -> Error {
    match error {
        crate::bounded_file::FileReadError::Io(err) => Error::Io(err),
        crate::bounded_file::FileReadError::NonRegularFile => Error::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            "configuration path is not a regular file",
        )),
        crate::bounded_file::FileReadError::TooLarge { .. } => Error::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            "configuration exceeds maximum size",
        )),
    }
}

fn read_protected_config(path: &Path) -> Result<Zeroizing<String>, Error> {
    let file = crate::bounded_file::open_regular_nofollow(path).map_err(map_config_read_error)?;
    check_permissions(&file)?;
    let raw = crate::bounded_file::read_opened_regular_file(&file, MAX_CONFIG_BYTES)
        .map_err(map_config_read_error)?;
    match String::from_utf8(raw) {
        Ok(text) => Ok(Zeroizing::new(text)),
        Err(err) => {
            err.into_bytes().zeroize();
            Err(Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "configuration is not valid UTF-8",
            )))
        }
    }
}

fn parse_toml_with_redaction<T: serde::de::DeserializeOwned>(contents: &str) -> Result<T, Error> {
    // Do not return TOML's source excerpt: it can include credentials or selectors.
    let deserializer =
        toml::Deserializer::parse(contents).map_err(|_| Error::Parse("invalid TOML".into()))?;
    serde_path_to_error::deserialize(deserializer)
        .map_err(|error| format_toml_parse_error(&error, contents))
}

fn strip_slot_prefix(key: &str) -> &str {
    key.strip_prefix("cameras[")
        .and_then(|rest| rest.split_once("]."))
        .map_or(key, |(_, tail)| tail)
}

fn is_slot_element(key: &str) -> bool {
    key.strip_prefix("cameras[")
        .and_then(|rest| rest.strip_suffix(']'))
        .is_some_and(|idx| !idx.is_empty() && idx.bytes().all(|b| b.is_ascii_digit()))
}

fn format_toml_parse_error(
    error: &serde_path_to_error::Error<toml::de::Error>, contents: &str,
) -> Error {
    let key = error.path().to_string();
    let tail = strip_slot_prefix(&key);
    let message = error.inner().message();
    let in_slot = key != tail;
    if tail.starts_with("credentials") || key == "." {
        // "missing field" names a key from our own schema. "unknown field" echoes what
        // the user typed, which under `credentials` may be a misplaced secret, so it
        // is reported there without the name. Anything else may quote a value.
        if message.starts_with("unknown field") && tail.starts_with("credentials") {
            // The path ends in the typed name too, so report the table only.
            let section = if in_slot {
                "cameras.credentials"
            } else {
                "credentials"
            };
            return Error::Parse(format!(
                "invalid `{section}`: unknown key; expected `username` and `password`"
            ));
        }
        let structural =
            message.starts_with("missing field") || message.starts_with("unknown field");
        let detail = if structural { message } else { "[REDACTED]" };
        Error::Parse(format!("invalid `{key}`: {detail}"))
    } else if matches!(
        tail,
        "cameras"
            | "mqtt"
            | "mqtt.username"
            | "mqtt.password"
            | "camera"
            | "camera.serial"
            | "camera.vendor_id"
            | "camera.product_id"
            | "camera.usb_port"
            | "camera.device_path"
            | "camera_serial"
            | "camera_id"
    ) {
        Error::Parse(format!("invalid `{key}`: [REDACTED]"))
    } else if tail.starts_with("mqtt.") && message.starts_with("unknown field") {
        let section = if in_slot { "cameras.mqtt" } else { "mqtt" };
        Error::Parse(format!("invalid `{section}`: unknown key"))
    } else if tail.starts_with("camera.") && message.starts_with("unknown field") {
        let section = if in_slot { "cameras.camera" } else { "camera" };
        Error::Parse(format!("invalid `{section}`: unknown key"))
    } else if is_slot_element(&key) {
        let detail = if message.starts_with("missing field") {
            message
        } else {
            "[REDACTED]"
        };
        Error::Parse(format!("invalid `{key}`: {detail}"))
    } else if in_slot && message.starts_with("unknown field") {
        Error::Parse("invalid `cameras` slot: unknown key".into())
    } else {
        let value = error
            .inner()
            .span()
            .and_then(|span| contents.get(span))
            .unwrap_or("[unavailable]");
        Error::Parse(format!("invalid `{key}`: {value}: {message}"))
    }
}

trait Storage {
    fn new_file(&mut self, parent: &Path) -> io::Result<tempfile::NamedTempFile>;
    fn serialize(&mut self, config: &Config) -> Result<String, toml::ser::Error>;
    fn write(&mut self, file: &mut tempfile::NamedTempFile, bytes: &[u8]) -> io::Result<()>;
    fn sync(&mut self, file: &tempfile::NamedTempFile) -> io::Result<()>;
}

struct FileStorage;

impl Storage for FileStorage {
    fn new_file(&mut self, parent: &Path) -> io::Result<tempfile::NamedTempFile> {
        tempfile::NamedTempFile::new_in(parent)
    }
    fn serialize(&mut self, config: &Config) -> Result<String, toml::ser::Error> {
        toml::to_string_pretty(config)
    }
    fn write(&mut self, file: &mut tempfile::NamedTempFile, bytes: &[u8]) -> io::Result<()> {
        file.write_all(bytes)
    }
    fn sync(&mut self, file: &tempfile::NamedTempFile) -> io::Result<()> {
        file.as_file().sync_all()
    }
}

fn check_supported_permissions(unix: bool) -> Result<(), Error> {
    if unix {
        Ok(())
    } else {
        Err(Error::Permissions)
    }
}

fn config_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

fn create_directories(
    path: &Path, sync: &mut dyn FnMut(&Path) -> io::Result<()>,
) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if path.is_dir() {
        return sync(parent);
    }
    create_directories(parent, sync)?;
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(path) {
        Ok(()) => sync(parent),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists && path.is_dir() => sync(parent),
        Err(error) => Err(error),
    }
}

#[cfg(unix)]
fn check_permissions(file: &File) -> Result<(), Error> {
    check_permission_metadata(&mut || file.metadata())
}
#[cfg(unix)]
fn check_permission_metadata(
    metadata: &mut dyn FnMut() -> io::Result<fs::Metadata>,
) -> Result<(), Error> {
    use std::os::unix::fs::PermissionsExt;
    if metadata()?.permissions().mode() & 0o077 != 0 {
        return Err(Error::Permissions);
    }
    Ok(())
}
#[cfg(not(unix))]
fn check_permissions(_file: &File) -> Result<(), Error> {
    Err(Error::Permissions)
}

/// Resolve the platform's default path without accessing the file.
///
/// # Errors
/// Returns an error if the required environment variable is absent or not absolute.
pub fn default_path() -> Result<PathBuf, Error> {
    resolve_path(
        std::env::var_os("HOME").map(PathBuf::from),
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        cfg!(target_os = "macos"),
    )
}

fn load_or_create_generic<T, G>(
    path: &Path, load: &mut dyn FnMut(&Path) -> Result<T, Error>,
    generate: &mut dyn FnMut() -> Result<G, Error>,
    create: &mut dyn FnMut(&G, &Path) -> Result<(), Error>,
    sync: &mut dyn FnMut(&Path) -> io::Result<()>, into_loaded: fn(G) -> Result<T, Error>,
) -> Result<T, Error> {
    match load(path) {
        Err(Error::Io(error)) if error.kind() == io::ErrorKind::NotFound => {
            let created = generate()?;
            match create(&created, path) {
                Ok(()) => into_loaded(created),
                Err(Error::Io(error)) if error.kind() == io::ErrorKind::AlreadyExists => {
                    let loaded = load(path)?;
                    sync(config_parent(path))?;
                    Ok(loaded)
                }
                Err(error) => Err(error),
            }
        }
        Ok(loaded) => {
            sync(config_parent(path))?;
            Ok(loaded)
        }
        Err(error) => Err(error),
    }
}

/// Load an existing single-camera or multi-camera `[[cameras]]` configuration, or create a
/// default single-camera configuration with fresh credentials when absent.
///
/// # Errors
/// Returns an error if generation, creation, loading, validation, or directory sync fails.
pub(crate) fn load_or_create_process(path: &Path) -> Result<ValidatedProcessConfig, Error> {
    load_or_create_generic(
        path,
        &mut ValidatedProcessConfig::load,
        &mut Config::generate,
        &mut Config::create,
        &mut sync_directory,
        |cfg| cfg.resolve_slots(),
    )
}

/// Load an existing single-slot configuration or create one with fresh credentials, returning
/// `Ok(None)` when the path holds a multi-camera `[[cameras]]` configuration.
///
/// # Errors
/// Returns an error if generation, creation, loading, validation, or directory sync fails.
pub(crate) fn load_or_create_single_slot(path: &Path) -> Result<Option<Config>, Error> {
    Config::load_or_create_single_slot_with(
        path,
        &mut |target| {
            let loaded = ValidatedProcessConfig::load(target)?;
            Ok(loaded
                .single_slot()
                .map(|slot| slot.to_runtime_config(loaded.log_level())))
        },
        &mut Config::generate,
        &mut Config::create,
        &mut sync_directory,
    )
}

fn resolve_path(
    home: Option<PathBuf>, xdg: Option<PathBuf>, macos: bool,
) -> Result<PathBuf, Error> {
    let base = if macos {
        home.map(|p| p.join("Library/Application Support"))
    } else {
        xdg.filter(|p| p.is_absolute())
            .or_else(|| home.map(|p| p.join(".config")))
    };
    base.filter(|p| p.is_absolute())
        .map(|p| p.join("tethercam/config.toml"))
        .ok_or(Error::ConfigDirectory)
}

#[cfg(test)]
mod load_or_create_tests {
    use super::*;

    #[test]
    fn single_slot_load_or_create_syncs_parent_and_rejects_racing_multi_camera() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        // Fresh create succeeds and returns `Some(cfg)`.
        let created = load_or_create_single_slot(&path).unwrap().unwrap();
        assert_eq!(
            load_or_create_single_slot(&path)
                .unwrap()
                .unwrap()
                .endpoint_uuid,
            created.endpoint_uuid
        );

        // `AlreadyExists` race returning `Ok(None)` (`[[cameras]]`) still syncs parent and
        // surfaces `Ok(None)` rather than overwriting or ignoring the competing file.
        let mut loads = 0usize;
        let mut syncs = 0usize;
        let raced = Config::load_or_create_single_slot_with(
            &path,
            &mut |_| {
                loads += 1;
                if loads == 1 {
                    Err(Error::Io(io::ErrorKind::NotFound.into()))
                } else {
                    Ok(None)
                }
            },
            &mut Config::generate,
            &mut |_, _| Err(Error::Io(io::ErrorKind::AlreadyExists.into())),
            &mut |parent| {
                assert_eq!(parent, dir.path());
                syncs += 1;
                Ok(())
            },
        )
        .unwrap();
        assert!(raced.is_none());
        assert_eq!((loads, syncs), (2, 1));
    }

    #[test]
    fn process_load_or_create_handles_default_and_multi_camera() {
        let dir = tempfile::tempdir().unwrap();
        let single_path = dir.path().join("single.toml");

        let created = load_or_create_process(&single_path).unwrap();
        assert_eq!(created.slots().len(), 1);
        let reloaded = load_or_create_process(&single_path).unwrap();
        assert_eq!(
            created.slots()[0].endpoint_uuid(),
            reloaded.slots()[0].endpoint_uuid()
        );

        let multi_path = dir.path().join("multi.toml");
        let multi_toml = concat!(
            "log_level = \"info\"\n\n",
            "[[cameras]]\n",
            "id = \"cam-a\"\n",
            "camera_backend = \"usb\"\n",
            "rtsp_address = \"192.0.2.10\"\n",
            "rtsp_port = 8554\n",
            "onvif_address = \"192.0.2.10\"\n",
            "onvif_port = 8080\n",
            "device_name = \"Camera A\"\n",
            "endpoint_uuid = \"01020304-0506-4708-890a-0b0c0d0e0f10\"\n",
            "[cameras.credentials]\n",
            "username = \"synthetic-user-a\"\n",
            "password = \"synthetic-password-a\"\n",
            "[cameras.camera]\n",
            "usb_port = \"1-1\"\n\n",
            "[[cameras]]\n",
            "id = \"cam-b\"\n",
            "camera_backend = \"v4l2\"\n",
            "rtsp_address = \"192.0.2.10\"\n",
            "rtsp_port = 8556\n",
            "onvif_address = \"192.0.2.10\"\n",
            "onvif_port = 8082\n",
            "device_name = \"Camera B\"\n",
            "endpoint_uuid = \"11121314-1516-4718-891a-1b1c1d1e1f20\"\n",
            "[cameras.credentials]\n",
            "username = \"synthetic-user-b\"\n",
            "password = \"synthetic-password-b\"\n",
            "[cameras.camera]\n",
            "device_path = \"/dev/video0\"\n",
        );
        fs::write(&multi_path, multi_toml).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&multi_path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let loaded = load_or_create_process(&multi_path).unwrap();
        assert_eq!(loaded.slots().len(), 2);

        let invalid_path = dir.path().join("invalid.toml");
        let invalid_toml = multi_toml.replace("rtsp_port = 8556", "rtsp_port = 8554");
        fs::write(&invalid_path, invalid_toml).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&invalid_path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let err = load_or_create_process(&invalid_path).unwrap_err();
        let expected = Error::Validation {
            key: "",
            value: String::new(),
        };
        tests::assert_variant(&err, &expected);
    }
}

#[cfg(test)]
mod protected_read_tests {
    use super::*;

    fn assert_io_kind(err: &Error, expected: io::ErrorKind) {
        let io_err = std::error::Error::source(err)
            .unwrap()
            .downcast_ref::<io::Error>()
            .unwrap();
        assert_eq!(io_err.kind(), expected);
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn read_protected_config_bounds_size_confines_file_type_and_rejects_invalid_utf8() {
        let dir = tempfile::tempdir().unwrap();

        let missing = dir.path().join("missing.toml");
        let err = read_protected_config(&missing).unwrap_err();
        assert_io_kind(&err, io::ErrorKind::NotFound);

        let exact = dir.path().join("exact.toml");
        fs::write(&exact, vec![b'a'; MAX_CONFIG_BYTES]).unwrap();
        #[cfg(unix)]
        set_mode(&exact, 0o600);
        let loaded = read_protected_config(&exact).unwrap();
        assert_eq!(loaded.len(), MAX_CONFIG_BYTES);

        let oversized = dir.path().join("oversized.toml");
        fs::write(&oversized, vec![b'a'; MAX_CONFIG_BYTES + 1]).unwrap();
        #[cfg(unix)]
        set_mode(&oversized, 0o600);
        let err = read_protected_config(&oversized).unwrap_err();
        assert_io_kind(&err, io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("maximum size"));

        // Permissions are checked on the opened descriptor before reading bytes.
        #[cfg(unix)]
        {
            set_mode(&oversized, 0o640);
            tests::assert_variant(
                &read_protected_config(&oversized).unwrap_err(),
                &Error::Permissions,
            );
        }

        let bad_utf8 = dir.path().join("bad_utf8.toml");
        fs::write(&bad_utf8, [0xff_u8, 0xfe, 0xfd]).unwrap();
        #[cfg(unix)]
        set_mode(&bad_utf8, 0o600);
        let err = read_protected_config(&bad_utf8).unwrap_err();
        assert_io_kind(&err, io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("UTF-8"));

        // World-readable directories and FIFOs fail with NonRegularFile before check_permissions.
        let subdir = dir.path().join("subdir");
        fs::create_dir(&subdir).unwrap();
        #[cfg(unix)]
        set_mode(&subdir, 0o755);
        let err = read_protected_config(&subdir).unwrap_err();
        assert_io_kind(&err, io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("not a regular file"));

        #[cfg(unix)]
        {
            let link = dir.path().join("link.toml");
            std::os::unix::fs::symlink(&exact, &link).unwrap();
            let err = read_protected_config(&link).unwrap_err();
            assert_io_kind(&err, io::ErrorKind::InvalidData);
            assert!(err.to_string().contains("not a regular file"));

            let fifo = dir.path().join("config.fifo");
            assert!(
                std::process::Command::new("/usr/bin/mkfifo")
                    .arg(&fifo)
                    .status()
                    .unwrap()
                    .success()
            );
            set_mode(&fifo, 0o644);
            let err = read_protected_config(&fifo).unwrap_err();
            assert_io_kind(&err, io::ErrorKind::InvalidData);
            assert!(err.to_string().contains("not a regular file"));
        }
    }
}
