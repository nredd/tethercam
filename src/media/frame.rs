//! Frame types with reusable buffers and validated camera frame payloads.
//!
//! - [`JpegFrame`]: one compressed live-view frame and the instant it was captured
//! - [`I420Frame`]: a planar 4:2:0 frame (Y, then Cb, then Cr) with explicit strides
//! - [`ColorRange`]: full (`0..=255`) versus BT.601 limited (`Y: 16..=235`, `CbCr: 16..=240`)
//! - [`FramePayload`]: shared immutable camera frame buffer (`Jpeg`, `Yuyv`, `Nv12`, `Grey8`,
//!   `Y16`) with validated smart constructors and a byte-redacting `Debug` implementation
//!
//! [`JpegFrame`] and [`I420Frame`] are plain owned buffers that steady-state code recycles:
//! [`JpegFrame::data`] is cleared and refilled, [`I420Frame::resize`] keeps capacity when the
//! dimensions do not grow.
//!
//! References:
//! - [FourCC `I420`](https://fourcc.org/pixel-format/yuv-i420/), planar YUV 4:2:0
//! - [Linux V4L2 YUV formats (`V4L2_PIX_FMT_YUYV`, `V4L2_PIX_FMT_NV12`)](https://docs.kernel.org/userspace-api/media/v4l/pixfmt-yuv-packed.html)
//! - [Linux V4L2 Luma-only formats (`V4L2_PIX_FMT_GREY`, `V4L2_PIX_FMT_Y16`)](https://docs.kernel.org/userspace-api/media/v4l/pixfmt-y8i.html)
//! - ITU-R BT.601-7, studio encoding parameters of digital television

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;

/// Largest accepted width or height in pixels. Bounds allocation from untrusted dimensions.
pub const MAX_DIMENSION: u32 = 16_384;

/// Largest accepted size of one plane in bytes (512 MiB). Bounds allocation from caller-supplied
/// strides, which the dimension limit alone does not.
pub const MAX_PLANE_BYTES: u64 = 1 << 29;

/// Minimum width or height in pixels for raw uncompressed pixel payloads.
const MIN_RAW_DIMENSION: u32 = 2;

/// Why an [`I420Frame`] or [`FramePayload`] could not be created, resized, or converted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum FrameError {
    /// Width or height is outside the valid range (`1..=MAX_DIMENSION` for I420/JPEG,
    /// `2..=MAX_DIMENSION` for raw uncompressed pixel payloads, `8..=MAX_DIMENSION` for scale
    /// bounds).
    #[error("invalid frame dimensions '{width}x{height}' (max {MAX_DIMENSION} per axis)")]
    InvalidDimensions {
        /// Requested width in pixels.
        width: u32,
        /// Requested height in pixels.
        height: u32,
    },
    /// Width or height lacks the even alignment required by a subsampled pixel format.
    #[error("frame dimensions '{width}x{height}' require even alignment for this pixel format")]
    OddDimensions {
        /// Requested width in pixels.
        width: u32,
        /// Requested height in pixels.
        height: u32,
    },
    /// A plane would exceed [`MAX_PLANE_BYTES`].
    #[error("plane of '{stride}' bytes x '{rows}' rows exceeds {MAX_PLANE_BYTES} bytes")]
    PlaneTooLarge {
        /// Requested stride in bytes.
        stride: u32,
        /// Rows in the plane.
        rows: u32,
    },
    /// A stride is shorter than the row it has to hold.
    #[error("stride '{stride}' is shorter than the '{row}'-byte row it must hold")]
    StrideTooSmall {
        /// Requested stride in bytes.
        stride: u32,
        /// Bytes needed per row.
        row: u32,
    },
    /// A raw pixel buffer's length did not match the byte size implied by its dimensions and
    /// format.
    #[error("pixel buffer length '{actual}' does not match expected '{expected}' bytes")]
    ByteLengthMismatch {
        /// Expected byte count for the format and dimensions.
        expected: usize,
        /// Actual byte count supplied.
        actual: usize,
    },
    /// A compressed frame payload was empty.
    #[error("frame payload must not be empty")]
    EmptyPayload,
}

/// Quantization range of raw YUV or monochrome pixel samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ColorRange {
    /// Full `0..=255` JFIF / sensor range (rescaled to BT.601 limited range for H.264).
    Full,
    /// BT.601 limited (studio) range (`Y: 16..=235`, `Cb`/`Cr`: `16..=240`).
    Limited,
}

/// A validated camera frame payload in compressed JPEG or raw V4L2/UVC pixel format.
///
/// Use the smart constructors ([`Self::jpeg`], [`Self::yuyv`], [`Self::nv12`], [`Self::grey8`],
/// [`Self::y16`]) to enforce dimension bounds, subsampling parity, and exact buffer lengths.
/// Its manual `Debug` implementation prints only the variant, dimensions, range, and byte length,
/// never raw pixel or bitstream bytes.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FramePayload {
    /// Compressed JPEG / MJPEG bitstream with declared dimensions.
    Jpeg {
        /// Compressed JPEG bytes.
        bytes: Arc<[u8]>,
        /// Image width in pixels (`1..=MAX_DIMENSION`).
        width: u32,
        /// Image height in pixels (`1..=MAX_DIMENSION`).
        height: u32,
    },
    /// Packed 4:2:2 YUV (`Y0 U Y1 V`, `FourCC` `YUYV` / `V4L2_PIX_FMT_YUYV`).
    Yuyv {
        /// Packed pixel bytes (`width * height * 2`).
        bytes: Arc<[u8]>,
        /// Image width in pixels (even, `2..=MAX_DIMENSION`).
        width: u32,
        /// Image height in pixels (`2..=MAX_DIMENSION`).
        height: u32,
        /// Sample quantization range.
        range: ColorRange,
    },
    /// Semi-planar 4:2:0 YUV (Y plane followed by interleaved UV plane, `V4L2_PIX_FMT_NV12`).
    Nv12 {
        /// Semi-planar pixel bytes (`width * height + (width / 2) * 2 * (height / 2)`).
        bytes: Arc<[u8]>,
        /// Image width in pixels (even, `2..=MAX_DIMENSION`).
        width: u32,
        /// Image height in pixels (even, `2..=MAX_DIMENSION`).
        height: u32,
        /// Sample quantization range.
        range: ColorRange,
    },
    /// 8-bit monochrome (`V4L2_PIX_FMT_GREY`), e.g. 850 nm IR sensor output.
    Grey8 {
        /// Packed 8-bit luma bytes (`width * height`).
        bytes: Arc<[u8]>,
        /// Image width in pixels (`2..=MAX_DIMENSION`).
        width: u32,
        /// Image height in pixels (`2..=MAX_DIMENSION`).
        height: u32,
        /// Sample quantization range.
        range: ColorRange,
    },
    /// 16-bit little-endian monochrome (`V4L2_PIX_FMT_Y16`).
    Y16 {
        /// Packed little-endian `u16` luma bytes (`width * height * 2`).
        bytes: Arc<[u8]>,
        /// Image width in pixels (`2..=MAX_DIMENSION`).
        width: u32,
        /// Image height in pixels (`2..=MAX_DIMENSION`).
        height: u32,
        /// Sample quantization range.
        range: ColorRange,
    },
}

impl fmt::Debug for FramePayload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Jpeg {
                bytes,
                width,
                height,
            } => f
                .debug_struct("FramePayload::Jpeg")
                .field("width", width)
                .field("height", height)
                .field("bytes", &bytes.len())
                .finish(),
            Self::Yuyv {
                bytes,
                width,
                height,
                range,
            } => debug_raw(
                f,
                "FramePayload::Yuyv",
                *width,
                *height,
                *range,
                bytes.len(),
            ),
            Self::Nv12 {
                bytes,
                width,
                height,
                range,
            } => debug_raw(
                f,
                "FramePayload::Nv12",
                *width,
                *height,
                *range,
                bytes.len(),
            ),
            Self::Grey8 {
                bytes,
                width,
                height,
                range,
            } => debug_raw(
                f,
                "FramePayload::Grey8",
                *width,
                *height,
                *range,
                bytes.len(),
            ),
            Self::Y16 {
                bytes,
                width,
                height,
                range,
            } => debug_raw(f, "FramePayload::Y16", *width, *height, *range, bytes.len()),
        }
    }
}

fn debug_raw(
    f: &mut fmt::Formatter<'_>, name: &str, width: u32, height: u32, range: ColorRange, len: usize,
) -> fmt::Result {
    f.debug_struct(name)
        .field("width", &width)
        .field("height", &height)
        .field("range", &range)
        .field("bytes", &len)
        .finish()
}

impl FramePayload {
    /// Validate and wrap a compressed JPEG payload.
    ///
    /// # Errors
    /// [`FrameError::InvalidDimensions`] when `width` or `height` is outside `1..=MAX_DIMENSION`;
    /// [`FrameError::EmptyPayload`] when `bytes` is empty.
    pub fn jpeg(bytes: Arc<[u8]>, width: u32, height: u32) -> Result<Self, FrameError> {
        if !(1..=MAX_DIMENSION).contains(&width) || !(1..=MAX_DIMENSION).contains(&height) {
            return Err(FrameError::InvalidDimensions { width, height });
        }
        if bytes.is_empty() {
            return Err(FrameError::EmptyPayload);
        }
        Ok(Self::Jpeg {
            bytes,
            width,
            height,
        })
    }

    /// Validate and wrap a packed 4:2:2 `YUYV` payload (`Y0 U Y1 V`).
    ///
    /// # Errors
    /// [`FrameError::InvalidDimensions`] when `width` or `height` is outside `2..=MAX_DIMENSION`;
    /// [`FrameError::OddDimensions`] when `width` is odd; [`FrameError::ByteLengthMismatch`] when
    /// `bytes.len() != width * height * 2`.
    pub fn yuyv(
        bytes: Arc<[u8]>, width: u32, height: u32, range: ColorRange,
    ) -> Result<Self, FrameError> {
        validate_yuyv(&bytes, width, height)?;
        Ok(Self::Yuyv {
            bytes,
            width,
            height,
            range,
        })
    }

    /// Validate and wrap a semi-planar 4:2:0 `NV12` payload.
    ///
    /// # Errors
    /// [`FrameError::InvalidDimensions`] when `width` or `height` is outside `2..=MAX_DIMENSION`;
    /// [`FrameError::OddDimensions`] when `width` or `height` is odd;
    /// [`FrameError::ByteLengthMismatch`] when
    /// `bytes.len() != width * height + (width / 2) * 2 * (height / 2)`.
    pub fn nv12(
        bytes: Arc<[u8]>, width: u32, height: u32, range: ColorRange,
    ) -> Result<Self, FrameError> {
        validate_nv12(&bytes, width, height)?;
        Ok(Self::Nv12 {
            bytes,
            width,
            height,
            range,
        })
    }

    /// Validate and wrap an 8-bit monochrome (`GREY`) payload.
    ///
    /// # Errors
    /// [`FrameError::InvalidDimensions`] when `width` or `height` is outside `2..=MAX_DIMENSION`;
    /// [`FrameError::ByteLengthMismatch`] when `bytes.len() != width * height`.
    pub fn grey8(
        bytes: Arc<[u8]>, width: u32, height: u32, range: ColorRange,
    ) -> Result<Self, FrameError> {
        validate_grey8(&bytes, width, height)?;
        Ok(Self::Grey8 {
            bytes,
            width,
            height,
            range,
        })
    }

    /// Validate and wrap a 16-bit little-endian monochrome (`Y16`) payload.
    ///
    /// # Errors
    /// [`FrameError::InvalidDimensions`] when `width` or `height` is outside `2..=MAX_DIMENSION`;
    /// [`FrameError::ByteLengthMismatch`] when `bytes.len() != width * height * 2`.
    pub fn y16(
        bytes: Arc<[u8]>, width: u32, height: u32, range: ColorRange,
    ) -> Result<Self, FrameError> {
        validate_y16(&bytes, width, height)?;
        Ok(Self::Y16 {
            bytes,
            width,
            height,
            range,
        })
    }

    /// Frame width in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        match self {
            Self::Jpeg { width, .. }
            | Self::Yuyv { width, .. }
            | Self::Nv12 { width, .. }
            | Self::Grey8 { width, .. }
            | Self::Y16 { width, .. } => *width,
        }
    }

    /// Frame height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        match self {
            Self::Jpeg { height, .. }
            | Self::Yuyv { height, .. }
            | Self::Nv12 { height, .. }
            | Self::Grey8 { height, .. }
            | Self::Y16 { height, .. } => *height,
        }
    }

    /// Frame `(width, height)` in pixels.
    #[must_use]
    pub const fn dimensions(&self) -> (u32, u32) {
        (self.width(), self.height())
    }

    /// Underlying compressed or raw pixel byte slice.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        self.bytes_arc()
    }

    /// Underlying shared byte buffer handle for pointer-identity cache keying.
    #[must_use]
    pub(crate) fn bytes_arc(&self) -> &Arc<[u8]> {
        match self {
            Self::Jpeg { bytes, .. }
            | Self::Yuyv { bytes, .. }
            | Self::Nv12 { bytes, .. }
            | Self::Grey8 { bytes, .. }
            | Self::Y16 { bytes, .. } => bytes,
        }
    }

    /// Returns `true` when this payload holds compressed JPEG bytes.
    #[must_use]
    pub const fn is_jpeg(&self) -> bool {
        matches!(self, Self::Jpeg { .. })
    }
}

fn validate_raw_dims(
    width: u32, height: u32, even_width: bool, even_height: bool,
) -> Result<u64, FrameError> {
    if !(MIN_RAW_DIMENSION..=MAX_DIMENSION).contains(&width)
        || !(MIN_RAW_DIMENSION..=MAX_DIMENSION).contains(&height)
    {
        return Err(FrameError::InvalidDimensions { width, height });
    }
    if (even_width && !width.is_multiple_of(2)) || (even_height && !height.is_multiple_of(2)) {
        return Err(FrameError::OddDimensions { width, height });
    }
    Ok(u64::from(width) * u64::from(height))
}

fn check_byte_len(actual: usize, expected_u64: u64) -> Result<(), FrameError> {
    // Validated dimensions are `<= MAX_DIMENSION` (16_384), so the maximum raw frame size
    // (`16_384 * 16_384 * 2 == 512 MiB == MAX_PLANE_BYTES`) fits in 32-bit and 64-bit `usize`.
    let expected = usize::try_from(expected_u64).unwrap_or(usize::MAX);
    if actual != expected {
        return Err(FrameError::ByteLengthMismatch { expected, actual });
    }
    Ok(())
}

/// Validate packed `YUYV` dimensions (even `width >= 2`, `height >= 2`) and exact byte length.
pub(crate) fn validate_yuyv(bytes: &[u8], width: u32, height: u32) -> Result<(), FrameError> {
    let pixels = validate_raw_dims(width, height, true, false)?;
    check_byte_len(bytes.len(), pixels * 2)
}

/// Validate semi-planar `NV12` dimensions (even `width >= 2`, even `height >= 2`) and exact byte
/// length.
pub(crate) fn validate_nv12(bytes: &[u8], width: u32, height: u32) -> Result<(), FrameError> {
    let pixels = validate_raw_dims(width, height, true, true)?;
    let uv_bytes = u64::from(width / 2) * 2 * u64::from(height / 2);
    check_byte_len(bytes.len(), pixels + uv_bytes)
}

/// Validate 8-bit monochrome `GREY` dimensions (`width >= 2`, `height >= 2`) and exact byte length.
pub(crate) fn validate_grey8(bytes: &[u8], width: u32, height: u32) -> Result<(), FrameError> {
    let pixels = validate_raw_dims(width, height, false, false)?;
    check_byte_len(bytes.len(), pixels)
}

/// Validate 16-bit little-endian monochrome `Y16` dimensions (`width >= 2`, `height >= 2`) and
/// exact byte length.
pub(crate) fn validate_y16(bytes: &[u8], width: u32, height: u32) -> Result<(), FrameError> {
    let pixels = validate_raw_dims(width, height, false, false)?;
    check_byte_len(bytes.len(), pixels * 2)
}

/// One live-view JPEG frame as received from the camera.
///
/// `Debug` omits the raw JPEG bytes, reporting `data_bytes` instead.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct JpegFrame {
    /// The compressed bytes, a complete JFIF / baseline JPEG stream.
    pub data: Vec<u8>,
    /// When the frame was captured, on the pipeline's [`crate::media::Clock`].
    pub captured_at: Duration,
}

impl fmt::Debug for JpegFrame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("JpegFrame")
            .field("data_bytes", &self.data.len())
            .field("captured_at", &self.captured_at)
            .finish()
    }
}

impl JpegFrame {
    /// Wrap compressed bytes captured at `captured_at`.
    #[must_use]
    pub fn new(data: Vec<u8>, captured_at: Duration) -> Self {
        Self { data, captured_at }
    }
}

/// A planar 4:2:0 frame. Chroma planes are `ceil(width / 2)` by `ceil(height / 2)`, so odd
/// dimensions are representable. Each plane holds `stride * rows` bytes; bytes between the end
/// of a row and its stride are padding and unspecified.
///
/// `Debug` omits raw pixel planes, reporting byte lengths instead.
#[derive(Clone, PartialEq, Eq)]
pub struct I420Frame {
    width: u32,
    height: u32,
    stride_y: u32,
    stride_c: u32,
    y: Vec<u8>,
    u: Vec<u8>,
    v: Vec<u8>,
}

impl fmt::Debug for I420Frame {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("I420Frame")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("stride_y", &self.stride_y)
            .field("stride_c", &self.stride_c)
            .field("y_bytes", &self.y.len())
            .field("u_bytes", &self.u.len())
            .field("v_bytes", &self.v.len())
            .finish()
    }
}

impl Default for I420Frame {
    /// A valid 2x2 black scratch frame. Decoders resize it to the incoming image dimensions.
    fn default() -> Self {
        Self {
            width: 2,
            height: 2,
            stride_y: 2,
            stride_c: 1,
            y: vec![16; 4],
            u: vec![128],
            v: vec![128],
        }
    }
}

impl I420Frame {
    /// A black frame (limited range: Y 16, Cb and Cr 128) with tight strides.
    ///
    /// # Errors
    /// [`FrameError::InvalidDimensions`] when either dimension is zero or above
    /// [`MAX_DIMENSION`].
    pub fn new(width: u32, height: u32) -> Result<Self, FrameError> {
        let mut frame = Self {
            width: 0,
            height: 0,
            stride_y: 0,
            stride_c: 0,
            y: Vec::new(),
            u: Vec::new(),
            v: Vec::new(),
        };
        frame.resize(width, height)?;
        frame.fill_black();
        Ok(frame)
    }

    /// Change the dimensions, using tight strides and reusing the existing allocations when they
    /// are large enough. Pixel contents afterwards are unspecified; callers overwrite them.
    ///
    /// # Errors
    /// [`FrameError::InvalidDimensions`] as for [`I420Frame::new`]. The frame is unchanged on error.
    pub fn resize(&mut self, width: u32, height: u32) -> Result<(), FrameError> {
        self.resize_with_strides(width, height, width, width.div_ceil(2))
    }

    /// Like [`I420Frame::resize`] with explicit strides, e.g. rows padded to a SIMD multiple.
    ///
    /// # Errors
    /// [`FrameError::InvalidDimensions`] for bad dimensions, [`FrameError::StrideTooSmall`] when
    /// `stride_y < width` or `stride_c < ceil(width / 2)`.
    pub fn resize_with_strides(
        &mut self, width: u32, height: u32, stride_y: u32, stride_c: u32,
    ) -> Result<(), FrameError> {
        if !(1..=MAX_DIMENSION).contains(&width) || !(1..=MAX_DIMENSION).contains(&height) {
            return Err(FrameError::InvalidDimensions { width, height });
        }
        let chroma_width = width.div_ceil(2);
        if stride_y < width {
            return Err(FrameError::StrideTooSmall {
                stride: stride_y,
                row: width,
            });
        }
        if stride_c < chroma_width {
            return Err(FrameError::StrideTooSmall {
                stride: stride_c,
                row: chroma_width,
            });
        }
        let chroma_height = height.div_ceil(2);
        // Strides are caller-supplied: bound the byte size before any allocation.
        let y_len = plane_len(stride_y, height)?;
        let c_len = plane_len(stride_c, chroma_height)?;
        self.y.resize(y_len, 0);
        self.u.resize(c_len, 128);
        self.v.resize(c_len, 128);
        self.width = width;
        self.height = height;
        self.stride_y = stride_y;
        self.stride_c = stride_c;
        Ok(())
    }

    /// Set every pixel to limited-range black.
    pub fn fill_black(&mut self) {
        self.y.fill(16);
        self.u.fill(128);
        self.v.fill(128);
    }

    /// Luma width in pixels.
    #[must_use]
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Luma height in pixels.
    #[must_use]
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Chroma plane width in pixels, `ceil(width / 2)`.
    #[must_use]
    pub fn chroma_width(&self) -> u32 {
        self.width.div_ceil(2)
    }

    /// Chroma plane height in rows, `ceil(height / 2)`.
    #[must_use]
    pub fn chroma_height(&self) -> u32 {
        self.height.div_ceil(2)
    }

    /// Bytes between the starts of consecutive luma rows.
    #[must_use]
    pub fn stride_y(&self) -> u32 {
        self.stride_y
    }

    /// Bytes between the starts of consecutive chroma rows.
    #[must_use]
    pub fn stride_c(&self) -> u32 {
        self.stride_c
    }

    /// The luma plane, `stride_y * height` bytes.
    #[must_use]
    pub fn y(&self) -> &[u8] {
        &self.y
    }

    /// The Cb plane, `stride_c * chroma_height` bytes.
    #[must_use]
    pub fn u(&self) -> &[u8] {
        &self.u
    }

    /// The Cr plane, `stride_c * chroma_height` bytes.
    #[must_use]
    pub fn v(&self) -> &[u8] {
        &self.v
    }

    /// All three planes mutably at once, as `(y, u, v)`.
    pub fn planes_mut(&mut self) -> (&mut [u8], &mut [u8], &mut [u8]) {
        (&mut self.y, &mut self.u, &mut self.v)
    }

    /// The valid bytes of luma row `row`, or `None` past the last row.
    #[must_use]
    pub fn y_row(&self, row: u32) -> Option<&[u8]> {
        plane_row(&self.y, self.stride_y, self.width, row, self.height)
    }

    /// The valid bytes of Cb row `row`, or `None` past the last chroma row.
    #[must_use]
    pub fn u_row(&self, row: u32) -> Option<&[u8]> {
        plane_row(
            &self.u,
            self.stride_c,
            self.chroma_width(),
            row,
            self.chroma_height(),
        )
    }

    /// The valid bytes of Cr row `row`, or `None` past the last chroma row.
    #[must_use]
    pub fn v_row(&self, row: u32) -> Option<&[u8]> {
        plane_row(
            &self.v,
            self.stride_c,
            self.chroma_width(),
            row,
            self.chroma_height(),
        )
    }
}

/// `stride * rows` as a `usize`, or [`FrameError::PlaneTooLarge`] past [`MAX_PLANE_BYTES`].
fn plane_len(stride: u32, rows: u32) -> Result<usize, FrameError> {
    u64::from(stride)
        .checked_mul(u64::from(rows))
        .filter(|&len| len <= MAX_PLANE_BYTES)
        .and_then(|len| usize::try_from(len).ok())
        .ok_or(FrameError::PlaneTooLarge { stride, rows })
}

/// Row `row` of a plane, trimmed to `width` bytes of real pixels.
fn plane_row(plane: &[u8], stride: u32, width: u32, row: u32, rows: u32) -> Option<&[u8]> {
    if row >= rows {
        return None;
    }
    // Both operands are u32 and `row < rows`, so this sum fits in u64.
    let start = u64::from(row) * u64::from(stride);
    let end = start + u64::from(width);
    usize::try_from(start)
        .ok()
        .zip(usize::try_from(end).ok())
        .and_then(|(start, end)| plane.get(start..end))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn new_frame_is_black_with_tight_strides() {
        let frame = I420Frame::new(8, 4).unwrap();
        assert_eq!((frame.width(), frame.height()), (8, 4));
        assert_eq!((frame.stride_y(), frame.stride_c()), (8, 4));
        assert_eq!(frame.y().len(), 32);
        assert_eq!(frame.u().len(), 8);
        assert_eq!(frame.v().len(), 8);
        assert!(frame.y().iter().all(|&p| p == 16));
        assert!(frame.u().iter().chain(frame.v()).all(|&p| p == 128));
    }

    #[test]
    fn odd_dimensions_round_chroma_up() {
        let frame = I420Frame::new(7, 5).unwrap();
        assert_eq!((frame.chroma_width(), frame.chroma_height()), (4, 3));
        assert_eq!(frame.y().len(), 35);
        assert_eq!(frame.u().len(), 12);
    }

    #[test]
    fn rejects_zero_and_oversized_dimensions() {
        for (w, h) in [
            (0, 8),
            (8, 0),
            (MAX_DIMENSION + 1, 8),
            (8, MAX_DIMENSION + 1),
        ] {
            assert_eq!(
                I420Frame::new(w, h),
                Err(FrameError::InvalidDimensions {
                    width: w,
                    height: h
                })
            );
        }
    }

    #[test]
    fn resize_reuses_capacity_when_shrinking() {
        let mut frame = I420Frame::new(64, 48).unwrap();
        let (y_ptr, cap) = (frame.y().as_ptr(), frame.y.capacity());
        frame.resize(32, 24).unwrap();
        assert_eq!(frame.y().len(), 32 * 24);
        assert_eq!(frame.y().as_ptr(), y_ptr);
        assert_eq!(frame.y.capacity(), cap);
    }

    #[test]
    fn failed_resize_leaves_frame_unchanged() {
        let mut frame = I420Frame::new(8, 8).unwrap();
        let before = frame.clone();
        assert!(frame.resize(0, 8).is_err());
        assert!(frame.resize_with_strides(8, 8, 4, 4).is_err());
        assert_eq!(frame, before);
    }

    #[test]
    fn padded_strides_are_honoured_by_row_accessors() {
        let mut frame = I420Frame::new(2, 2).unwrap();
        frame.resize_with_strides(6, 4, 16, 8).unwrap();
        assert_eq!(frame.y().len(), 64);
        assert_eq!(frame.u().len(), 16);
        let (y, _, _) = frame.planes_mut();
        y.fill(0);
        y[16..22].fill(9);
        assert_eq!(frame.y_row(1), Some(&[9_u8; 6][..]));
        assert_eq!(frame.y_row(4), None);
        assert_eq!(frame.u_row(1).map(<[u8]>::len), Some(3));
        assert_eq!(frame.v_row(2), None);
    }

    #[test]
    fn oversized_chroma_stride_is_rejected() {
        let mut frame = I420Frame::new(2, 2).unwrap();
        assert_eq!(
            frame.resize_with_strides(2, 4, 2, u32::MAX),
            Err(FrameError::PlaneTooLarge {
                stride: u32::MAX,
                rows: 2
            })
        );
    }

    #[test]
    fn huge_strides_are_rejected_before_allocating() {
        let mut frame = I420Frame::new(2, 2).unwrap();
        assert_eq!(
            frame.resize_with_strides(2, 16_384, u32::MAX, u32::MAX),
            Err(FrameError::PlaneTooLarge {
                stride: u32::MAX,
                rows: 16_384
            })
        );
        assert_eq!(frame.y().len(), 4);
    }

    #[test]
    fn stride_shorter_than_row_is_rejected() {
        let mut frame = I420Frame::new(2, 2).unwrap();
        assert_eq!(
            frame.resize_with_strides(10, 4, 9, 5),
            Err(FrameError::StrideTooSmall { stride: 9, row: 10 })
        );
        assert_eq!(
            frame.resize_with_strides(10, 4, 10, 4),
            Err(FrameError::StrideTooSmall { stride: 4, row: 5 })
        );
    }

    #[test]
    fn jpeg_frame_new_keeps_fields() {
        let frame = JpegFrame::new(vec![1, 2, 3], Duration::from_millis(7));
        assert_eq!(frame.data, [1, 2, 3]);
        assert_eq!(frame.captured_at, Duration::from_millis(7));
    }

    #[test]
    fn jpeg_frame_and_i420_frame_debug_redact_raw_bytes() {
        let jpeg = JpegFrame::new(vec![0xDE, 0xAD, 0xBE, 0xEF], Duration::from_millis(7));
        let jpeg_dbg = format!("{jpeg:?}");
        assert!(jpeg_dbg.contains("JpegFrame"));
        assert!(jpeg_dbg.contains("data_bytes: 4"));
        assert!(jpeg_dbg.contains("captured_at: 7ms"));
        assert!(!jpeg_dbg.contains("222"));

        let mut i420 = I420Frame::new(4, 2).unwrap();
        let (y, u, v) = i420.planes_mut();
        y.fill(222);
        u.fill(173);
        v.fill(190);
        let i420_dbg = format!("{i420:?}");
        assert!(i420_dbg.contains("I420Frame"));
        assert!(i420_dbg.contains("width: 4"));
        assert!(i420_dbg.contains("height: 2"));
        assert!(i420_dbg.contains("stride_y: 4"));
        assert!(i420_dbg.contains("stride_c: 2"));
        assert!(i420_dbg.contains("y_bytes: 8"));
        assert!(i420_dbg.contains("u_bytes: 2"));
        assert!(i420_dbg.contains("v_bytes: 2"));
        assert!(!i420_dbg.contains("222"));
        assert!(!i420_dbg.contains("173"));
        assert!(!i420_dbg.contains("190"));
    }

    #[test]
    fn frame_payload_constructors_accessors_and_redacted_debug() {
        let jpeg = FramePayload::jpeg(Arc::from([0xFF_u8, 0xD8, 0xAB, 0xCD]), 640, 480).unwrap();
        assert_eq!(jpeg.width(), 640);
        assert_eq!(jpeg.height(), 480);
        assert_eq!(jpeg.dimensions(), (640, 480));
        assert_eq!(jpeg.bytes(), &[0xFF, 0xD8, 0xAB, 0xCD]);
        assert!(jpeg.is_jpeg());
        let jpeg_dbg = format!("{jpeg:?}");
        assert!(jpeg_dbg.contains("FramePayload::Jpeg"));
        assert!(jpeg_dbg.contains("width: 640"));
        assert!(jpeg_dbg.contains("height: 480"));
        assert!(jpeg_dbg.contains("bytes: 4"));
        assert!(!jpeg_dbg.contains("255"));
        assert!(!jpeg_dbg.contains("171"));

        let yuyv = FramePayload::yuyv(Arc::from(vec![77_u8; 4 * 3 * 2]), 4, 3, ColorRange::Limited)
            .unwrap();
        assert_eq!(yuyv.dimensions(), (4, 3));
        assert_eq!(yuyv.bytes().len(), 24);
        assert!(!yuyv.is_jpeg());
        let yuyv_dbg = format!("{yuyv:?}");
        assert!(yuyv_dbg.contains("FramePayload::Yuyv"));
        assert!(yuyv_dbg.contains("Limited"));
        assert!(yuyv_dbg.contains("bytes: 24"));
        assert!(!yuyv_dbg.contains("77"));

        let nv12 = FramePayload::nv12(
            Arc::from(vec![88_u8; 4 * 4 * 3 / 2]),
            4,
            4,
            ColorRange::Full,
        )
        .unwrap();
        assert_eq!(nv12.dimensions(), (4, 4));
        assert_eq!(nv12.bytes().len(), 24);
        assert!(!nv12.is_jpeg());
        let nv12_dbg = format!("{nv12:?}");
        assert!(nv12_dbg.contains("FramePayload::Nv12"));
        assert!(nv12_dbg.contains("Full"));
        assert!(nv12_dbg.contains("bytes: 24"));
        assert!(!nv12_dbg.contains("88"));

        let grey = FramePayload::grey8(
            Arc::from(vec![99_u8; 340 * 340]),
            340,
            340,
            ColorRange::Full,
        )
        .unwrap();
        assert_eq!(grey.dimensions(), (340, 340));
        assert_eq!(grey.bytes().len(), 340 * 340);
        assert!(!grey.is_jpeg());
        let grey_dbg = format!("{grey:?}");
        assert!(grey_dbg.contains("FramePayload::Grey8"));
        assert!(grey_dbg.contains("bytes: 115600"));
        assert!(!grey_dbg.contains("99"));

        let y16 = FramePayload::y16(Arc::from(vec![55_u8; 3 * 5 * 2]), 3, 5, ColorRange::Limited)
            .unwrap();
        assert_eq!(y16.dimensions(), (3, 5));
        assert_eq!(y16.bytes().len(), 30);
        assert!(!y16.is_jpeg());
        let y16_dbg = format!("{y16:?}");
        assert!(y16_dbg.contains("FramePayload::Y16"));
        assert!(y16_dbg.contains("bytes: 30"));
        assert!(!y16_dbg.contains("55"));
    }

    #[test]
    fn frame_payload_rejects_invalid_dimensions_and_empty() {
        assert_eq!(
            FramePayload::jpeg(Arc::from([]), 4, 4),
            Err(FrameError::EmptyPayload)
        );
        assert!(FrameError::EmptyPayload.to_string().contains("empty"));
        assert!(
            FrameError::InvalidDimensions {
                width: 1,
                height: 2
            }
            .to_string()
            .contains("invalid frame dimensions '1x2'")
        );
        for (w, h) in [
            (0, 4),
            (4, 0),
            (MAX_DIMENSION + 1, 4),
            (4, MAX_DIMENSION + 1),
        ] {
            assert_eq!(
                FramePayload::jpeg(Arc::from([1_u8]), w, h),
                Err(FrameError::InvalidDimensions {
                    width: w,
                    height: h
                })
            );
        }

        for (w, h) in [
            (0, 2),
            (1, 2),
            (2, 1),
            (MAX_DIMENSION + 1, 2),
            (2, MAX_DIMENSION + 1),
        ] {
            assert_eq!(
                FramePayload::yuyv(Arc::from([]), w, h, ColorRange::Limited),
                Err(FrameError::InvalidDimensions {
                    width: w,
                    height: h
                })
            );
            assert_eq!(
                FramePayload::nv12(Arc::from([]), w, h, ColorRange::Limited),
                Err(FrameError::InvalidDimensions {
                    width: w,
                    height: h
                })
            );
            assert_eq!(
                FramePayload::grey8(Arc::from([]), w, h, ColorRange::Full),
                Err(FrameError::InvalidDimensions {
                    width: w,
                    height: h
                })
            );
            assert_eq!(
                FramePayload::y16(Arc::from([]), w, h, ColorRange::Full),
                Err(FrameError::InvalidDimensions {
                    width: w,
                    height: h
                })
            );
        }
    }

    #[test]
    fn frame_payload_rejects_odd_alignment_and_length_mismatch() {
        let odd_yuyv = FramePayload::yuyv(Arc::from(vec![0; 12]), 3, 2, ColorRange::Limited);
        assert_eq!(
            odd_yuyv,
            Err(FrameError::OddDimensions {
                width: 3,
                height: 2
            })
        );
        assert!(odd_yuyv.unwrap_err().to_string().contains("even alignment"));

        assert_eq!(
            FramePayload::nv12(Arc::from(vec![0; 9]), 3, 2, ColorRange::Limited),
            Err(FrameError::OddDimensions {
                width: 3,
                height: 2
            })
        );
        assert_eq!(
            FramePayload::nv12(Arc::from(vec![0; 9]), 2, 3, ColorRange::Limited),
            Err(FrameError::OddDimensions {
                width: 2,
                height: 3
            })
        );

        let short_yuyv = FramePayload::yuyv(Arc::from(vec![0; 7]), 2, 2, ColorRange::Limited);
        assert_eq!(
            short_yuyv,
            Err(FrameError::ByteLengthMismatch {
                expected: 8,
                actual: 7
            })
        );
        assert!(
            short_yuyv
                .unwrap_err()
                .to_string()
                .contains("does not match expected '8'")
        );

        assert_eq!(
            FramePayload::nv12(Arc::from(vec![0; 5]), 2, 2, ColorRange::Full),
            Err(FrameError::ByteLengthMismatch {
                expected: 6,
                actual: 5
            })
        );
        assert_eq!(
            FramePayload::grey8(Arc::from(vec![0; 5]), 2, 2, ColorRange::Full),
            Err(FrameError::ByteLengthMismatch {
                expected: 4,
                actual: 5
            })
        );
        assert_eq!(
            FramePayload::y16(Arc::from(vec![0; 9]), 2, 2, ColorRange::Full),
            Err(FrameError::ByteLengthMismatch {
                expected: 8,
                actual: 9
            })
        );
    }

    proptest! {
        #[test]
        fn frame_payload_constructors_never_panic_on_arbitrary_inputs(
            data in proptest::collection::vec(any::<u8>(), 0..512),
            width in any::<u32>(),
            height in any::<u32>(),
            full in any::<bool>(),
        ) {
            let range = if full { ColorRange::Full } else { ColorRange::Limited };
            let bytes: Arc<[u8]> = Arc::from(data);
            let _ = FramePayload::jpeg(Arc::clone(&bytes), width, height);
            let _ = FramePayload::yuyv(Arc::clone(&bytes), width, height, range);
            let _ = FramePayload::nv12(Arc::clone(&bytes), width, height, range);
            let _ = FramePayload::grey8(Arc::clone(&bytes), width, height, range);
            let _ = FramePayload::y16(bytes, width, height, range);
        }
    }
}
