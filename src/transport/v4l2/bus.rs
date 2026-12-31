//! Portable V4L2 bus, device, and stream traits plus sanitized metadata and `FourCC` types.
//!
//! References:
//! - [Linux V4L2 `VIDIOC_QUERYCAP` and capability flags](https://docs.kernel.org/userspace-api/media/v4l/vidioc-querycap.html)
//! - [Linux V4L2 Pixel Formats (`MJPG`, `YUYV`, `NV12`, `GREY`, `Y16 `)](https://docs.kernel.org/userspace-api/media/v4l/pixfmt.html)

use std::cmp::Ordering;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::V4l2Error;
use super::controls::V4l2ControlDesc;
use super::xu::{UvcExtensionUnit, UvcXuRequest};
use crate::secret::Secret;

/// Single-planar video capture capability (`V4L2_CAP_VIDEO_CAPTURE`).
pub const V4L2_CAP_VIDEO_CAPTURE: u32 = 0x0000_0001;

/// Metadata capture capability (`V4L2_CAP_META_CAPTURE`), exposed on companion UVC nodes such as
/// Logitech Brio's `/dev/video1` and `/dev/video3`.
pub const V4L2_CAP_META_CAPTURE: u32 = 0x0080_0000;

/// Streaming I/O (`mmap` / `DMABUF`) capability (`V4L2_CAP_STREAMING`).
pub const V4L2_CAP_STREAMING: u32 = 0x0400_0000;

/// Per-node `device_caps` validity flag (`V4L2_CAP_DEVICE_CAPS`).
pub const V4L2_CAP_DEVICE_CAPS: u32 = 0x8000_0000;

/// A four-character V4L2 pixel format code (`FourCC`), stored in little-endian byte order.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct FourCc([u8; 4]);

impl FourCc {
    /// Motion JPEG (`V4L2_PIX_FMT_MJPEG`).
    pub const MJPG: Self = Self(*b"MJPG");
    /// Packed YUV 4:2:2 (`V4L2_PIX_FMT_YUYV`).
    pub const YUYV: Self = Self(*b"YUYV");
    /// Semi-planar YUV 4:2:0 (`V4L2_PIX_FMT_NV12`).
    pub const NV12: Self = Self(*b"NV12");
    /// 8-bit monochrome luminance (`V4L2_PIX_FMT_GREY`).
    pub const GREY: Self = Self(*b"GREY");
    /// 16-bit little-endian monochrome luminance (`V4L2_PIX_FMT_Y16`).
    pub const Y16: Self = Self(*b"Y16 ");

    /// Construct a `FourCC` from four raw bytes.
    #[must_use]
    pub const fn new(bytes: [u8; 4]) -> Self {
        Self(bytes)
    }

    /// Construct a `FourCC` from a little-endian V4L2 `u32` pixelformat code.
    #[must_use]
    pub const fn from_u32_le(code: u32) -> Self {
        Self(code.to_le_bytes())
    }

    /// Encode this `FourCC` as a little-endian V4L2 `u32` pixelformat code.
    #[must_use]
    pub const fn to_u32_le(self) -> u32 {
        u32::from_le_bytes(self.0)
    }

    /// Return the four raw bytes of this `FourCC`.
    #[must_use]
    pub const fn as_bytes(self) -> [u8; 4] {
        self.0
    }

    /// Whether this format is a monochrome infrared capture format (`GREY` or `Y16 `).
    #[must_use]
    pub const fn is_ir_format(self) -> bool {
        matches!(self, Self::GREY | Self::Y16)
    }

    /// Whether this format is a supported visible-light color capture format (`MJPG`, `YUYV`, or
    /// `NV12`).
    #[must_use]
    pub const fn is_color_format(self) -> bool {
        matches!(self, Self::MJPG | Self::YUYV | Self::NV12)
    }

    /// Whether `tethercam` supports capturing frames in this pixel format.
    #[must_use]
    pub const fn is_supported(self) -> bool {
        self.is_color_format() || self.is_ir_format()
    }

    /// Whether this format carries compressed bitstream frames rather than fixed-size pixels.
    #[must_use]
    pub const fn is_compressed(self) -> bool {
        matches!(self, Self::MJPG)
    }

    /// Exact uncompressed byte count for a packed/planar raw format at `width x height`.
    ///
    /// Returns `None` for compressed or unsupported formats, zero dimensions, odd dimensions
    /// forbidden by chroma subsampling (`YUYV` requires even width; `NV12` requires even width
    /// and height), or arithmetic overflow.
    #[must_use]
    pub fn expected_raw_bytes(self, width: u32, height: u32) -> Option<usize> {
        if width == 0 || height == 0 {
            return None;
        }
        let pixels = u64::from(width) * u64::from(height);
        let bytes = match self {
            Self::YUYV => {
                if !width.is_multiple_of(2) {
                    return None;
                }
                pixels.checked_mul(2)?
            }
            Self::NV12 => {
                if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
                    return None;
                }
                pixels.checked_mul(3)? / 2
            }
            Self::GREY => pixels,
            Self::Y16 => pixels.checked_mul(2)?,
            _ => return None,
        };
        usize::try_from(bytes).ok()
    }
}

impl fmt::Display for FourCc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        use std::fmt::Write as _;

        let mut buf = String::with_capacity(16);
        for byte in self.0 {
            if byte.is_ascii_graphic() || byte == b' ' {
                buf.push(char::from(byte));
            } else {
                let _ = write!(buf, "\\x{byte:02x}");
            }
        }
        f.write_str(&buf)
    }
}

impl fmt::Debug for FourCc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FourCc(\"{self}\")")
    }
}

/// Which V4L2 video stream to open when a UVC camera exposes multiple capture nodes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum StreamKind {
    /// Standard visible-light RGB/color stream (default).
    #[default]
    Rgb,
    /// Monochrome infrared stream (e.g. 850 nm Windows Hello IR).
    Ir,
}

/// Preferred V4L2 capture pixel format for mode negotiation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PixelFormatPreference {
    /// Negotiate the best supported pixel format automatically (default).
    #[default]
    Auto,
    /// Require Motion JPEG (`MJPG`).
    Mjpeg,
    /// Require packed YUV 4:2:2 (`YUYV`).
    Yuyv,
    /// Require semi-planar YUV 4:2:0 (`NV12`).
    Nv12,
    /// Require 8-bit monochrome luminance (`GREY`).
    Grey,
}

/// Whether a V4L2 camera stops streaming while idle.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum IdlePolicy {
    /// Stop streaming (`STREAMOFF` + close fd) while idle (default).
    #[default]
    Stop,
    /// Keep streaming active and drain frames without copying pixels while idle.
    KeepWarm,
}

/// A V4L2 discrete frame interval (`numerator / denominator` seconds per frame).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FrameInterval {
    /// Interval numerator (e.g. `1` for `1/30` s).
    pub numerator: u32,
    /// Interval denominator (e.g. `30` for `1/30` s = 30 fps).
    pub denominator: u32,
}

impl FrameInterval {
    /// Construct a validated frame interval, rejecting zero numerator or denominator.
    #[must_use]
    pub const fn new(numerator: u32, denominator: u32) -> Option<Self> {
        if numerator == 0 || denominator == 0 {
            None
        } else {
            Some(Self {
                numerator,
                denominator,
            })
        }
    }

    /// Whether both `numerator` and `denominator` are non-zero.
    #[must_use]
    pub const fn is_valid(self) -> bool {
        self.numerator > 0 && self.denominator > 0
    }

    /// Whether this interval achieves at least `requested_fps` frames per second.
    #[must_use]
    pub fn meets_fps(self, requested_fps: u32) -> bool {
        self.is_valid()
            && u64::from(self.denominator) >= u64::from(requested_fps) * u64::from(self.numerator)
    }

    /// Compare two intervals by frame rate (higher FPS compares greater; valid beats invalid).
    #[must_use]
    pub fn cmp_fps(self, other: Self) -> Ordering {
        match (self.is_valid(), other.is_valid()) {
            (true, true) => {
                let lhs = u64::from(self.denominator) * u64::from(other.numerator);
                let rhs = u64::from(other.denominator) * u64::from(self.numerator);
                lhs.cmp(&rhs)
            }
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => Ordering::Equal,
        }
    }
}

/// One advertised frame size and its supported discrete frame intervals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameSizeDesc {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Advertised discrete frame intervals (may be empty if the driver omits them).
    pub intervals: Vec<FrameInterval>,
}

/// One advertised V4L2 pixel format and its discrete frame sizes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormatDesc {
    /// Pixel format `FourCC`.
    pub fourcc: FourCc,
    /// Sanitized human-readable description reported by the driver.
    pub description: String,
    /// Supported discrete frame sizes for this format.
    pub sizes: Vec<FrameSizeDesc>,
}

/// Quantization range negotiated for `YCbCr` samples (`V4L2_QUANTIZATION_*` resolved by the
/// driver colorspace).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Quantization {
    /// Full `0..=255` range.
    #[default]
    Full,
    /// Limited (studio) range, `Y: 16..=235`, `Cb`/`Cr`: `16..=240`.
    Limited,
}

/// The active format and interval confirmed by `VIDIOC_S_FMT` / `VIDIOC_S_PARM`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NegotiatedFormat {
    /// Active pixel format `FourCC`.
    pub fourcc: FourCc,
    /// Active image width in pixels.
    pub width: u32,
    /// Active image height in pixels.
    pub height: u32,
    /// Row stride in bytes reported by the driver (`bytesperline`).
    pub bytes_per_line: u32,
    /// Maximum buffer size in bytes reported by the driver (`sizeimage`).
    pub size_image: u32,
    /// Quantization range of the sample data.
    pub quantization: Quantization,
    /// Confirmed frame interval, when the driver supports `VIDIOC_S_PARM`.
    pub interval: Option<FrameInterval>,
}

/// Sanitized metadata describing one `/dev/videoN` node.
///
/// Its manual `Debug` implementation redacts `serial`.
#[derive(Clone)]
#[non_exhaustive]
pub struct V4l2DeviceInfo {
    /// Device node path (e.g. `/dev/video0`).
    pub path: PathBuf,
    /// Kernel driver name (e.g. `"uvcvideo"`).
    pub driver: String,
    /// Human-readable device card name (e.g. `"Logitech BRIO"`).
    pub card: String,
    /// Kernel bus info string (e.g. `"usb-0000:00:14.0-2"`).
    pub bus_info: String,
    /// Per-node V4L2 `device_caps` bitmask (NOT driver-wide `capabilities`).
    pub device_caps: u32,
    /// Optional USB vendor ID (`idVendor`) from sysfs.
    pub vendor_id: Option<u16>,
    /// Optional USB product ID (`idProduct`) from sysfs.
    pub product_id: Option<u16>,
    /// Optional USB serial number from sysfs (redacted in `Debug`).
    pub serial: Option<Secret>,
    /// Optional USB topology port path (e.g. `"2-1"` or `"1-2.3"`).
    pub usb_port: Option<String>,
    /// Optional V4L2 device node index (`sysfs` `index`, e.g. `0`, `1`, `2`, `3`).
    pub node_index: Option<u32>,
}

impl V4l2DeviceInfo {
    /// Construct a [`V4l2DeviceInfo`] with required device node metadata; optional USB/sysfs
    /// fields (`vendor_id`, `product_id`, `serial`, `usb_port`, `node_index`) default to `None`.
    #[must_use]
    pub fn new(
        path: PathBuf, driver: String, card: String, bus_info: String, device_caps: u32,
    ) -> Self {
        Self {
            path,
            driver,
            card,
            bus_info,
            device_caps,
            vendor_id: None,
            product_id: None,
            serial: None,
            usb_port: None,
            node_index: None,
        }
    }

    /// Whether this node strictly supports single-planar video capture and streaming I/O.
    ///
    /// Inspects `device_caps` so metadata-only companion nodes (`V4L2_CAP_META_CAPTURE`, such as
    /// Logitech Brio's `/dev/video1` and `/dev/video3`) are excluded.
    #[must_use]
    pub const fn is_video_capture(&self) -> bool {
        (self.device_caps & V4L2_CAP_VIDEO_CAPTURE) != 0
            && (self.device_caps & V4L2_CAP_STREAMING) != 0
    }

    /// Whether this node advertises metadata capture (`V4L2_CAP_META_CAPTURE`).
    #[must_use]
    pub const fn is_meta_capture(&self) -> bool {
        (self.device_caps & V4L2_CAP_META_CAPTURE) != 0
    }
}

impl fmt::Debug for V4l2DeviceInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("V4l2DeviceInfo")
            .field("path", &self.path)
            .field("driver", &self.driver)
            .field("card", &self.card)
            .field("bus_info", &self.bus_info)
            .field("device_caps", &format_args!("{:#010x}", self.device_caps))
            .field("vendor_id", &self.vendor_id)
            .field("product_id", &self.product_id)
            .field("serial", &self.serial)
            .field("usb_port", &self.usb_port)
            .field("node_index", &self.node_index)
            .finish()
    }
}

/// One dequeued V4L2 buffer before frame validation.
///
/// Its manual `Debug` implementation reports only metadata and byte length, never raw bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct V4l2Buffer {
    /// Captured buffer payload bytes.
    pub bytes: Arc<[u8]>,
    /// V4L2 driver sequence counter.
    pub sequence: u32,
    /// Monotonic capture timestamp in microseconds.
    pub timestamp_us: u64,
}

impl fmt::Debug for V4l2Buffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("V4l2Buffer")
            .field("len", &self.bytes.len())
            .field("sequence", &self.sequence)
            .field("timestamp_us", &self.timestamp_us)
            .finish()
    }
}

/// A validated V4L2 frame ready for conversion into higher-layer media payloads.
///
/// Its manual `Debug` implementation reports only format, dimensions, length, sequence, and
/// timestamp, never raw pixel or bitstream bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct RawV4l2Frame {
    /// Active pixel format `FourCC`.
    pub fourcc: FourCc,
    /// Frame width in pixels.
    pub width: u32,
    /// Frame height in pixels.
    pub height: u32,
    /// Quantization range negotiated for the stream.
    pub quantization: Quantization,
    /// Validated payload bytes, row-packed (driver stride padding removed).
    pub bytes: Arc<[u8]>,
    /// V4L2 driver sequence counter.
    pub sequence: u32,
    /// Monotonic capture timestamp in microseconds.
    pub timestamp_us: u64,
}

impl fmt::Debug for RawV4l2Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RawV4l2Frame")
            .field("fourcc", &self.fourcc)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("quantization", &self.quantization)
            .field("len", &self.bytes.len())
            .field("sequence", &self.sequence)
            .field("timestamp_us", &self.timestamp_us)
            .finish()
    }
}

/// A V4L2 bus capable of enumerating and opening `/dev/video*` nodes.
pub trait V4l2Bus: Send + Sync {
    /// An opened, non-streaming V4L2 capture device.
    type Device: V4l2Device;

    /// Enumerate all discovered V4L2 nodes with sanitized metadata.
    ///
    /// # Errors
    ///
    /// Returns a [`V4l2Error`] if enumeration fails.
    fn list_devices(&self) -> Result<Vec<V4l2DeviceInfo>, V4l2Error>;

    /// Enumerate V4L2 nodes matching `filter` without opening unrelated devices, while preserving
    /// an actionable open error (`PermissionDenied` or `Busy`) when another matching node failed
    /// to open alongside accessible capture nodes.
    ///
    /// Backends that do not override this method fall back to [`Self::list_devices`] with `None`
    /// as the preserved error.
    ///
    /// # Errors
    ///
    /// Returns a [`V4l2Error`] if enumeration fails or no capture node could be opened.
    fn list_matching_devices(
        &self, _filter: &super::select::SelectFilter,
    ) -> Result<(Vec<V4l2DeviceInfo>, Option<V4l2Error>), V4l2Error> {
        self.list_devices().map(|devices| (devices, None))
    }

    /// Open the V4L2 node at `path`.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error::PermissionDenied`], [`V4l2Error::Busy`], [`V4l2Error::Disconnected`],
    /// [`V4l2Error::NoDevice`], or [`V4l2Error::Io`].
    fn open(&self, path: &Path) -> Result<Self::Device, V4l2Error>;

    /// Return parsed UVC `VideoControl` extension units associated with `path`.
    ///
    /// Backends that do not expose USB descriptors return an empty list by default.
    ///
    /// # Errors
    ///
    /// Returns a [`V4l2Error`] if descriptor discovery fails fatally.
    fn extension_units(&self, _path: &Path) -> Result<Vec<UvcExtensionUnit>, V4l2Error> {
        Ok(Vec::new())
    }
}

/// An opened V4L2 capture device before streaming starts.
pub trait V4l2Device: Send {
    /// Active streaming handle created by [`Self::start_stream`].
    type Stream: V4l2Stream;

    /// Query advertised pixel formats, frame sizes, and discrete frame intervals.
    ///
    /// # Errors
    ///
    /// Returns a [`V4l2Error`] if format enumeration fails.
    fn query_formats(&self) -> Result<Vec<FormatDesc>, V4l2Error>;

    /// Query advertised pixel format `FourCC` codes without enumerating frame sizes or
    /// intervals (`VIDIOC_ENUM_FMT` only).
    ///
    /// Defaults to projecting [`Self::query_formats`]; native backends override this to
    /// avoid redundant frame-size and interval ioctls during stream-kind verification.
    ///
    /// # Errors
    ///
    /// Returns a [`V4l2Error`] if format enumeration fails.
    fn query_pixel_formats(&self) -> Result<Vec<FourCc>, V4l2Error> {
        self.query_formats()
            .map(|formats| formats.into_iter().map(|desc| desc.fourcc).collect())
    }

    /// Configure capture format and dimensions (`VIDIOC_S_FMT`).
    ///
    /// # Errors
    ///
    /// Returns a [`V4l2Error`] if the driver rejects the format or the device disconnected.
    fn set_format(
        &mut self, fourcc: FourCc, width: u32, height: u32,
    ) -> Result<NegotiatedFormat, V4l2Error>;

    /// Request a capture frame interval (`VIDIOC_S_PARM`).
    ///
    /// Implementations should return [`V4l2Error::Unsupported`] when the driver rejects
    /// `VIDIOC_S_PARM` with `ENOTTY` or `EOPNOTSUPP`.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error::Unsupported`] when unsupported, or another [`V4l2Error`] on failure.
    fn set_frame_interval(&mut self, interval: FrameInterval) -> Result<FrameInterval, V4l2Error>;

    /// Allocate `buffer_count` streaming buffers and start capture (`VIDIOC_REQBUFS` +
    /// `VIDIOC_STREAMON`), moving ownership of the device handle into the stream.
    ///
    /// # Errors
    ///
    /// Returns a [`V4l2Error`] if buffer allocation or `STREAMON` fails.
    fn start_stream(self, buffer_count: u32) -> Result<Self::Stream, V4l2Error>;

    /// Query metadata for V4L2 control `id`, returning `Ok(None)` when the device does not expose
    /// that control.
    ///
    /// # Errors
    ///
    /// Returns a [`V4l2Error`] if querying fails due to disconnect, permissions, or I/O.
    fn query_control(&self, _id: u32) -> Result<Option<V4l2ControlDesc>, V4l2Error> {
        Ok(None)
    }

    /// Read the current integer value of V4L2 control `id`.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error::Unsupported`] by default, or another [`V4l2Error`] on failure.
    fn get_control(&self, _id: u32) -> Result<i32, V4l2Error> {
        Err(V4l2Error::Unsupported)
    }

    /// Write a new integer value for V4L2 control `id`.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error::Unsupported`] by default, or another [`V4l2Error`] on failure.
    fn set_control(&mut self, _id: u32, _value: i32) -> Result<(), V4l2Error> {
        Err(V4l2Error::Unsupported)
    }

    /// Execute a UVC Extension Unit (`UVCIOC_CTRL_QUERY`) request on `unit` and `selector`.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error::Unsupported`] by default, or another [`V4l2Error`] on failure.
    fn query_xu(
        &mut self, _unit: u8, _selector: u8, _request: UvcXuRequest, _data: &mut [u8],
    ) -> Result<(), V4l2Error> {
        Err(V4l2Error::Unsupported)
    }
}

/// An active V4L2 capture stream.
pub trait V4l2Stream: Send {
    /// Wait for and copy the next captured frame buffer.
    fn next_frame(&mut self) -> impl Future<Output = Result<V4l2Buffer, V4l2Error>> + Send;

    /// Dequeue and immediately re-queue one frame without copying pixel bytes (used by
    /// [`IdlePolicy::KeepWarm`]).
    fn drain_one(&mut self) -> impl Future<Output = Result<(), V4l2Error>> + Send;

    /// Read the current integer value of V4L2 control `id` on an active stream.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error::Unsupported`] by default, or another [`V4l2Error`] on failure.
    fn get_control(&self, _id: u32) -> Result<i32, V4l2Error> {
        Err(V4l2Error::Unsupported)
    }

    /// Write a new integer value for V4L2 control `id` on an active stream.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error::Unsupported`] by default, or another [`V4l2Error`] on failure.
    fn set_control(&mut self, _id: u32, _value: i32) -> Result<(), V4l2Error> {
        Err(V4l2Error::Unsupported)
    }

    /// Stop streaming (`VIDIOC_STREAMOFF`), release buffers, and drop the underlying descriptor.
    ///
    /// # Errors
    ///
    /// Returns a [`V4l2Error`] if stopping the stream fails.
    fn stop(self) -> Result<(), V4l2Error>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fourcc_round_trip_classification_and_display() {
        assert_eq!(FourCc::new(*b"MJPG"), FourCc::MJPG);
        let code = FourCc::YUYV.to_u32_le();
        assert_eq!(FourCc::from_u32_le(code), FourCc::YUYV);
        assert_eq!(FourCc::Y16.as_bytes(), *b"Y16 ");

        assert!(FourCc::MJPG.is_color_format());
        assert!(FourCc::YUYV.is_color_format());
        assert!(FourCc::NV12.is_color_format());
        assert!(!FourCc::GREY.is_color_format());
        assert!(!FourCc::Y16.is_color_format());

        assert!(FourCc::GREY.is_ir_format());
        assert!(FourCc::Y16.is_ir_format());
        assert!(!FourCc::MJPG.is_ir_format());

        assert!(FourCc::MJPG.is_supported());
        assert!(FourCc::GREY.is_supported());
        assert!(!FourCc::new(*b"H264").is_supported());

        assert!(FourCc::MJPG.is_compressed());
        assert!(!FourCc::NV12.is_compressed());

        assert_eq!(FourCc::MJPG.to_string(), "MJPG");
        assert_eq!(FourCc::Y16.to_string(), "Y16 ");
        assert_eq!(format!("{:?}", FourCc::NV12), "FourCc(\"NV12\")");
        let binary = FourCc::new([0x00, b'A', 0x7f, 0xff]);
        assert_eq!(binary.to_string(), "\\x00A\\x7f\\xff");
    }

    #[test]
    fn fourcc_expected_raw_bytes_checks_dimensions_and_overflow() {
        assert_eq!(FourCc::YUYV.expected_raw_bytes(1280, 720), Some(1_843_200));
        assert_eq!(FourCc::YUYV.expected_raw_bytes(1281, 720), None);
        assert_eq!(FourCc::NV12.expected_raw_bytes(1280, 720), Some(1_382_400));
        assert_eq!(FourCc::NV12.expected_raw_bytes(1281, 720), None);
        assert_eq!(FourCc::NV12.expected_raw_bytes(1280, 721), None);
        assert_eq!(FourCc::GREY.expected_raw_bytes(340, 340), Some(115_600));
        assert_eq!(FourCc::Y16.expected_raw_bytes(340, 340), Some(231_200));
        assert_eq!(FourCc::MJPG.expected_raw_bytes(1280, 720), None);
        assert_eq!(FourCc::GREY.expected_raw_bytes(0, 720), None);
        assert_eq!(FourCc::GREY.expected_raw_bytes(720, 0), None);
        assert_eq!(
            FourCc::YUYV.expected_raw_bytes(u32::MAX - 1, u32::MAX),
            None
        );
        assert_eq!(
            FourCc::NV12.expected_raw_bytes(u32::MAX - 1, u32::MAX - 1),
            None
        );
        assert_eq!(FourCc::Y16.expected_raw_bytes(u32::MAX, u32::MAX), None);
    }

    #[test]
    fn frame_interval_exact_integer_fps_math() {
        assert_eq!(FrameInterval::new(0, 30), None);
        assert_eq!(FrameInterval::new(1, 0), None);
        let fps30 = FrameInterval::new(1, 30).expect("1/30");
        let fps15 = FrameInterval::new(1, 15).expect("1/15");
        let fps10 = FrameInterval::new(1, 10).expect("1/10");
        let invalid = FrameInterval {
            numerator: 0,
            denominator: 30,
        };
        assert!(fps30.meets_fps(30));
        assert!(fps30.meets_fps(15));
        assert!(!fps10.meets_fps(15));
        assert!(!invalid.meets_fps(1));

        assert_eq!(fps30.cmp_fps(fps15), Ordering::Greater);
        assert_eq!(fps15.cmp_fps(fps30), Ordering::Less);
        assert_eq!(
            fps30.cmp_fps(FrameInterval {
                numerator: 2,
                denominator: 60
            }),
            Ordering::Equal
        );
        assert_eq!(fps30.cmp_fps(invalid), Ordering::Greater);
        assert_eq!(invalid.cmp_fps(fps30), Ordering::Less);
        assert_eq!(invalid.cmp_fps(invalid), Ordering::Equal);
    }

    #[test]
    fn device_info_caps_and_redacted_debug() {
        let capture = V4l2DeviceInfo {
            path: PathBuf::from("/dev/video0"),
            driver: "uvcvideo".into(),
            card: "Logitech BRIO".into(),
            bus_info: "usb-0000:00:14.0-2".into(),
            device_caps: V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING,
            vendor_id: Some(0x046d),
            product_id: Some(0x085e),
            serial: Some(Secret::new("SYNTH-SECRET-999".into())),
            usb_port: Some("2-1".into()),
            node_index: Some(0),
        };
        assert!(capture.is_video_capture());
        assert!(!capture.is_meta_capture());
        let debug = format!("{capture:?}");
        assert!(debug.contains("[REDACTED]"), "{debug}");
        assert!(!debug.contains("SYNTH-SECRET-999"), "{debug}");

        let meta = V4l2DeviceInfo {
            device_caps: V4L2_CAP_META_CAPTURE | V4L2_CAP_STREAMING,
            serial: None,
            ..capture.clone()
        };
        assert!(!meta.is_video_capture());
        assert!(meta.is_meta_capture());

        let no_streaming = V4l2DeviceInfo {
            device_caps: V4L2_CAP_VIDEO_CAPTURE,
            ..capture
        };
        assert!(!no_streaming.is_video_capture());
    }

    #[test]
    fn buffer_and_frame_debug_redact_pixel_bytes() {
        let buf = V4l2Buffer {
            bytes: Arc::from(b"SECRET_PIXELS_123".as_slice()),
            sequence: 7,
            timestamp_us: 42_000,
        };
        let buf_dbg = format!("{buf:?}");
        assert!(buf_dbg.contains("len: 17"), "{buf_dbg}");
        assert!(!buf_dbg.contains("SECRET_PIXELS"), "{buf_dbg}");
        assert!(!buf_dbg.contains("83, 69, 67"), "{buf_dbg}");
        assert!(!buf_dbg.contains("bytes: ["), "{buf_dbg}");

        let frame = RawV4l2Frame {
            fourcc: FourCc::GREY,
            width: 4,
            height: 4,
            quantization: Quantization::Full,
            bytes: Arc::from(vec![0xAA; 16]),
            sequence: 8,
            timestamp_us: 75_000,
        };
        let frame_dbg = format!("{frame:?}");
        assert!(frame_dbg.contains("len: 16"), "{frame_dbg}");
        assert!(frame_dbg.contains("GREY"), "{frame_dbg}");
        assert!(!frame_dbg.contains("170"), "{frame_dbg}");
    }

    struct DefaultDevice(Result<Vec<FormatDesc>, V4l2Error>);
    struct DefaultStream;

    impl V4l2Stream for DefaultStream {
        fn next_frame(&mut self) -> impl Future<Output = Result<V4l2Buffer, V4l2Error>> + Send {
            std::future::ready(Err(V4l2Error::Disconnected))
        }

        fn drain_one(&mut self) -> impl Future<Output = Result<(), V4l2Error>> + Send {
            std::future::ready(Err(V4l2Error::Disconnected))
        }

        fn stop(self) -> Result<(), V4l2Error> {
            Ok(())
        }
    }

    impl V4l2Device for DefaultDevice {
        type Stream = DefaultStream;

        fn query_formats(&self) -> Result<Vec<FormatDesc>, V4l2Error> {
            self.0.clone()
        }

        fn set_format(
            &mut self, _fourcc: FourCc, _width: u32, _height: u32,
        ) -> Result<NegotiatedFormat, V4l2Error> {
            Err(V4l2Error::Unsupported)
        }

        fn set_frame_interval(
            &mut self, _interval: FrameInterval,
        ) -> Result<FrameInterval, V4l2Error> {
            Err(V4l2Error::Unsupported)
        }

        fn start_stream(self, _buffer_count: u32) -> Result<Self::Stream, V4l2Error> {
            Ok(DefaultStream)
        }
    }

    struct DefaultBus;
    impl V4l2Bus for DefaultBus {
        type Device = DefaultDevice;

        fn list_devices(&self) -> Result<Vec<V4l2DeviceInfo>, V4l2Error> {
            Ok(Vec::new())
        }

        fn open(&self, _path: &Path) -> Result<Self::Device, V4l2Error> {
            Ok(DefaultDevice(Ok(Vec::new())))
        }
    }

    #[tokio::test]
    async fn default_control_methods_fail_closed() {
        let bus = DefaultBus;
        assert!(bus.list_devices().expect("list").is_empty());
        let (devices, open_err) = bus
            .list_matching_devices(&super::super::select::SelectFilter::default())
            .expect("list matching");
        assert!(devices.is_empty());
        assert_eq!(open_err, None);
        assert_eq!(
            bus.extension_units(Path::new("/dev/video0")),
            Ok(Vec::new())
        );
        let mut dev = bus.open(Path::new("/dev/video0")).expect("open");
        assert_eq!(dev.query_formats(), Ok(Vec::new()));
        assert_eq!(dev.query_pixel_formats(), Ok(Vec::new()));
        let populated = DefaultDevice(Ok(vec![FormatDesc {
            fourcc: FourCc::MJPG,
            description: "Motion-JPEG".into(),
            sizes: Vec::new(),
        }]));
        assert_eq!(populated.query_pixel_formats(), Ok(vec![FourCc::MJPG]));
        let failing = DefaultDevice(Err(V4l2Error::Disconnected));
        assert_eq!(failing.query_pixel_formats(), Err(V4l2Error::Disconnected));
        assert_eq!(
            dev.set_format(FourCc::MJPG, 1, 1),
            Err(V4l2Error::Unsupported)
        );
        assert_eq!(
            dev.set_frame_interval(FrameInterval {
                numerator: 1,
                denominator: 30,
            }),
            Err(V4l2Error::Unsupported)
        );
        assert_eq!(dev.query_control(0), Ok(None));
        assert_eq!(dev.get_control(0), Err(V4l2Error::Unsupported));
        assert_eq!(dev.set_control(0, 1), Err(V4l2Error::Unsupported));
        assert_eq!(
            dev.query_xu(10, 5, UvcXuRequest::GetLen, &mut [0; 2]),
            Err(V4l2Error::Unsupported)
        );
        let mut stream = dev.start_stream(2).expect("start");
        assert_eq!(stream.next_frame().await, Err(V4l2Error::Disconnected));
        assert_eq!(stream.drain_one().await, Err(V4l2Error::Disconnected));
        assert_eq!(stream.get_control(0), Err(V4l2Error::Unsupported));
        assert_eq!(stream.set_control(0, 1), Err(V4l2Error::Unsupported));
        stream.stop().expect("stop");
    }

    #[test]
    fn v4l2_device_info_new_defaults_optional_fields() {
        let info = V4l2DeviceInfo::new(
            PathBuf::from("/dev/video0"),
            "uvcvideo".into(),
            "Synthetic Cam".into(),
            "usb-0000:00:14.0-1".into(),
            V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING,
        );
        assert_eq!(info.path, PathBuf::from("/dev/video0"));
        assert_eq!(info.driver, "uvcvideo");
        assert_eq!(info.card, "Synthetic Cam");
        assert_eq!(info.bus_info, "usb-0000:00:14.0-1");
        assert!(info.is_video_capture());
        assert!(!info.is_meta_capture());
        assert_eq!(info.vendor_id, None);
        assert_eq!(info.product_id, None);
        assert!(info.serial.is_none());
        assert_eq!(info.usb_port, None);
        assert_eq!(info.node_index, None);
    }
}
