//! JPEG and raw-pixel to RGB decoding, letterbox tensor packing, coordinate un-letterboxing, and
//! class-wise Non-Maximum Suppression (NMS).
//!
//! [`Preprocessor`] keeps reusable scratch buffers so steady-state preprocessing performs zero
//! per-frame heap growth once warm (note `zune-jpeg` still allocates its internal per-image
//! decoder state on each decode, matching [`crate::media::JpegDecoder`]). Raw [`FramePayload`]
//! variants (`Yuyv`, `Nv12`, `Grey8`, `Y16`) convert directly to [`RgbFrame`] in pure Rust with
//! no JPEG encode/decode round-trip.
//!
//! [`LetterboxSpec`] supports both `NanoDet-Plus` BGR `ImageNet` normalization and `YOLOX`
//! unnormalized BGR `0.0..=255.0` inputs in either [`PixelLayout::Chw`] or [`PixelLayout::Hwc`]
//! memory order.
//!
//! References:
//! - ITU-T T.81 / ISO 10918-1 (JPEG)
//! - ITU-R BT.601-7, studio encoding parameters of digital television
//! - [Linux V4L2 YUV formats (`V4L2_PIX_FMT_YUYV`, `V4L2_PIX_FMT_NV12`)](https://docs.kernel.org/userspace-api/media/v4l/pixfmt-yuv-packed.html)
//! - [`NanoDet-Plus`](https://github.com/RangiLyu/nanodet), BGR normalization and letterbox layout
//! - [`YOLOX`](https://github.com/Megvii-BaseDetection/YOLOX), unnormalized BGR letterbox with fill `114.0`

use std::cmp::Ordering;
use std::fmt;

use thiserror::Error;
use zune_jpeg::JpegDecoder as ZuneDecoder;
use zune_jpeg::zune_core::bytestream::ZCursor;
use zune_jpeg::zune_core::colorspace::ColorSpace;
use zune_jpeg::zune_core::options::DecoderOptions;

use super::types::{
    Detection, MAX_FRAME_DIMENSION, MAX_FRAME_PIXELS, NormalizedBox, RgbFrame, TypeError,
};
use crate::media::scale::{HorizCoord, fill_x_lut};
use crate::media::{
    ColorRange, FP_SHIFT, FrameError, FramePayload, SampleCoord, full_luma, sample_coord,
    validate_grey8, validate_nv12, validate_y16, validate_yuyv,
};

/// Default cap on decoded pixels (`4096 * 4096`).
pub const DEFAULT_MAX_PIXELS: u64 = MAX_FRAME_PIXELS;

/// Default cap on raw JPEG input bytes (16 MiB).
pub const DEFAULT_MAX_JPEG_BYTES: usize = 16 * 1024 * 1024;

/// Largest accepted letterbox target width or height in pixels (`4096`).
pub const MAX_TARGET_DIMENSION: u32 = 4096;

const NANODET_MEAN_BGR: [f32; 3] = [103.53, 116.28, 123.675];
const NANODET_STD_BGR: [f32; 3] = [57.375, 57.12, 58.395];
const NANODET_PAD_VALUE: f32 = 0.0;
const YOLOX_MEAN_BGR: [f32; 3] = [0.0, 0.0, 0.0];
const YOLOX_STD_BGR: [f32; 3] = [1.0, 1.0, 1.0];
const YOLOX_PAD_VALUE: f32 = 114.0;

/// Scale factor from 8-bit fixed-point channels (`0..=65280`) back to `[0.0, 255.0]`.
const INV_SUBPIXEL_SCALE: f32 = 1.0 / 256.0;
/// Bit shift reducing `2 * FP_SHIFT` bilinear weight bits down to 8 fractional bits inside `u16`.
const SUBPIXEL_SHIFT: u32 = 2 * FP_SHIFT - 8;
const SUBPIXEL_ROUND_I32: i32 = 1 << (SUBPIXEL_SHIFT - 1);
const _: () = assert!(FP_SHIFT >= 5 && FP_SHIFT <= 11);

/// Errors returned while configuring or running preprocessing.
#[derive(Debug, Clone, PartialEq, Error)]
#[non_exhaustive]
pub enum PreprocessError {
    /// Raw JPEG input exceeded the configured byte limit.
    #[error("JPEG input of '{len}' bytes exceeds the limit of '{max_bytes}' bytes")]
    InputTooLarge {
        /// Actual byte length.
        len: usize,
        /// Configured maximum bytes.
        max_bytes: usize,
    },
    /// The input bytes are not a complete, supported JPEG.
    #[error("malformed or unsupported JPEG: {0}")]
    MalformedJpeg(String),
    /// Decoded image dimensions exceed the configured pixel cap.
    #[error("image of '{width}x{height}' exceeds the limit of '{max_pixels}' pixels")]
    ImageTooLarge {
        /// Declared width.
        width: u32,
        /// Declared height.
        height: u32,
        /// Configured pixel limit.
        max_pixels: u64,
    },
    /// Letterbox target dimensions are zero or exceed [`MAX_TARGET_DIMENSION`].
    #[error("target dimensions '{width}x{height}' must be 1..={MAX_TARGET_DIMENSION} in both axes")]
    InvalidTargetDimensions {
        /// Requested target width.
        width: u32,
        /// Requested target height.
        height: u32,
    },
    /// Normalization mean, std, or pad value is non-finite or out of range.
    #[error("invalid normalization parameters: expected finite mean, std > 0, and pad in 0..=255")]
    InvalidNormalization,
    /// Output RGB frame validation failed.
    #[error(transparent)]
    Frame(#[from] TypeError),
    /// Raw pixel payload validation failed.
    #[error(transparent)]
    Payload(#[from] FrameError),
}

/// Memory layout of the packed BGR float32 tensor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PixelLayout {
    /// Channel-first `[3, height, width]` (`B` plane, then `G` plane, then `R` plane).
    Chw,
    /// Channel-last `[height, width, 3]` (interleaved `B, G, R` per pixel).
    Hwc,
}

/// Validated letterbox resize and BGR normalization specification.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LetterboxSpec {
    target_width: u32,
    target_height: u32,
    layout: PixelLayout,
    mean_bgr: [f32; 3],
    std_bgr: [f32; 3],
    pad_value: f32,
}

impl LetterboxSpec {
    /// Construct and validate a custom [`LetterboxSpec`].
    ///
    /// Pixel values in `0.0..=255.0` (including letterbox padding filled with `pad_value`) are
    /// normalized channel-wise in BGR order as `(pixel - mean_bgr[c]) / std_bgr[c]`.
    ///
    /// # Errors
    /// [`PreprocessError::InvalidTargetDimensions`] when `target_width` or `target_height` is
    /// zero or exceeds [`MAX_TARGET_DIMENSION`]; [`PreprocessError::InvalidNormalization`] when
    /// any `mean_bgr` is non-finite, any `std_bgr` is non-finite or `<= 0.0`, the precomputed
    /// scale/bias overflows `f32`, or `pad_value` is outside `0.0..=255.0`.
    pub fn new(
        target_width: u32, target_height: u32, layout: PixelLayout, mean_bgr: [f32; 3],
        std_bgr: [f32; 3], pad_value: f32,
    ) -> Result<Self, PreprocessError> {
        if !(1..=MAX_TARGET_DIMENSION).contains(&target_width)
            || !(1..=MAX_TARGET_DIMENSION).contains(&target_height)
        {
            return Err(PreprocessError::InvalidTargetDimensions {
                width: target_width,
                height: target_height,
            });
        }
        let valid_norm = mean_bgr.iter().zip(std_bgr).all(|(&mean, std)| {
            if !mean.is_finite() || !std.is_finite() || std <= 0.0 {
                return false;
            }
            let inv = 1.0 / std;
            let scaled_max = 255.0 * inv;
            let bias = -mean * inv;
            inv.is_finite()
                && scaled_max.is_finite()
                && bias.is_finite()
                && (scaled_max + bias).is_finite()
        }) && (0.0..=255.0).contains(&pad_value);
        if !valid_norm {
            return Err(PreprocessError::InvalidNormalization);
        }
        Ok(Self {
            target_width,
            target_height,
            layout,
            mean_bgr,
            std_bgr,
            pad_value,
        })
    }

    /// Standard `NanoDet-Plus` BGR CHW specification (`mean = [103.53, 116.28, 123.675]`,
    /// `std = [57.375, 57.12, 58.395]`, `pad_value = 0.0`).
    ///
    /// # Errors
    /// [`PreprocessError::InvalidTargetDimensions`] on invalid target dimensions.
    pub fn nanodet_plus(width: u32, height: u32) -> Result<Self, PreprocessError> {
        Self::new(
            width,
            height,
            PixelLayout::Chw,
            NANODET_MEAN_BGR,
            NANODET_STD_BGR,
            NANODET_PAD_VALUE,
        )
    }

    /// Standard `YOLOX` unnormalized BGR `0..=255` CHW specification (`mean = [0, 0, 0]`,
    /// `std = [1, 1, 1]`, `pad_value = 114.0`).
    ///
    /// # Errors
    /// [`PreprocessError::InvalidTargetDimensions`] on invalid target dimensions.
    pub fn yolox(width: u32, height: u32) -> Result<Self, PreprocessError> {
        Self::new(
            width,
            height,
            PixelLayout::Chw,
            YOLOX_MEAN_BGR,
            YOLOX_STD_BGR,
            YOLOX_PAD_VALUE,
        )
    }

    #[cfg(feature = "detect-onnx")]
    pub(crate) const fn preset_nanodet_plus(size: u32) -> Self {
        Self {
            target_width: size,
            target_height: size,
            layout: PixelLayout::Chw,
            mean_bgr: NANODET_MEAN_BGR,
            std_bgr: NANODET_STD_BGR,
            pad_value: NANODET_PAD_VALUE,
        }
    }

    #[cfg(feature = "detect-onnx")]
    pub(crate) const fn preset_yolox(size: u32) -> Self {
        Self {
            target_width: size,
            target_height: size,
            layout: PixelLayout::Chw,
            mean_bgr: YOLOX_MEAN_BGR,
            std_bgr: YOLOX_STD_BGR,
            pad_value: YOLOX_PAD_VALUE,
        }
    }

    /// Target tensor width in pixels.
    #[must_use]
    pub const fn target_width(&self) -> u32 {
        self.target_width
    }

    /// Target tensor height in pixels.
    #[must_use]
    pub const fn target_height(&self) -> u32 {
        self.target_height
    }

    /// Output tensor channel layout.
    #[must_use]
    pub const fn layout(&self) -> PixelLayout {
        self.layout
    }

    /// Per-channel BGR mean subtracted before division.
    #[must_use]
    pub const fn mean_bgr(&self) -> [f32; 3] {
        self.mean_bgr
    }

    /// Per-channel BGR standard deviation divisor.
    #[must_use]
    pub const fn std_bgr(&self) -> [f32; 3] {
        self.std_bgr
    }

    /// Pre-normalization letterbox border fill value in `0.0..=255.0`.
    #[must_use]
    pub const fn pad_value(&self) -> f32 {
        self.pad_value
    }

    /// Total number of `f32` elements in the packed tensor (`3 * target_width * target_height`).
    #[must_use]
    pub fn tensor_len(&self) -> usize {
        to_usize(self.target_width) * to_usize(self.target_height) * 3
    }

    fn inv_std_bgr(&self) -> [f32; 3] {
        [
            1.0 / self.std_bgr[0],
            1.0 / self.std_bgr[1],
            1.0 / self.std_bgr[2],
        ]
    }

    fn subpixel_scale_bias(&self) -> ([f32; 3], [f32; 3]) {
        let inv = self.inv_std_bgr();
        let scale = [
            INV_SUBPIXEL_SCALE * inv[0],
            INV_SUBPIXEL_SCALE * inv[1],
            INV_SUBPIXEL_SCALE * inv[2],
        ];
        let bias = [
            -self.mean_bgr[0] * inv[0],
            -self.mean_bgr[1] * inv[1],
            -self.mean_bgr[2] * inv[2],
        ];
        (scale, bias)
    }

    fn normalized_pad_bgr(&self) -> [f32; 3] {
        let inv = self.inv_std_bgr();
        [
            (self.pad_value - self.mean_bgr[0]) * inv[0],
            (self.pad_value - self.mean_bgr[1]) * inv[1],
            (self.pad_value - self.mean_bgr[2]) * inv[2],
        ]
    }
}

/// Geometry of a letterbox resize, used to map model-space pixel boxes back into normalized
/// source-frame coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LetterboxTransform {
    src_width: u32,
    src_height: u32,
    target_width: u32,
    target_height: u32,
    resized_width: u32,
    resized_height: u32,
    pad_x: u32,
    pad_y: u32,
}

impl LetterboxTransform {
    /// Compute the centered aspect-preserving letterbox placement from `(src_width, src_height)`
    /// into `(target_width, target_height)`.
    fn compute(src_width: u32, src_height: u32, target_width: u32, target_height: u32) -> Self {
        let (sw, sh) = (u64::from(src_width), u64::from(src_height));
        let (tw, th) = (u64::from(target_width), u64::from(target_height));
        let (resized_width, resized_height) = if tw * sh <= th * sw {
            let rh = ((sh * tw * 2 + sw) / (2 * sw)).clamp(1, th);
            (target_width, u32::try_from(rh).unwrap_or(target_height))
        } else {
            let rw = ((sw * th * 2 + sh) / (2 * sh)).clamp(1, tw);
            (u32::try_from(rw).unwrap_or(target_width), target_height)
        };
        let pad_x = (target_width - resized_width) / 2;
        let pad_y = (target_height - resized_height) / 2;
        Self {
            src_width,
            src_height,
            target_width,
            target_height,
            resized_width,
            resized_height,
            pad_x,
            pad_y,
        }
    }

    /// Source frame width in pixels.
    #[must_use]
    pub const fn src_width(&self) -> u32 {
        self.src_width
    }

    /// Source frame height in pixels.
    #[must_use]
    pub const fn src_height(&self) -> u32 {
        self.src_height
    }

    /// Target tensor width in pixels.
    #[must_use]
    pub const fn target_width(&self) -> u32 {
        self.target_width
    }

    /// Target tensor height in pixels.
    #[must_use]
    pub const fn target_height(&self) -> u32 {
        self.target_height
    }

    /// Unpadded resized image width inside the target tensor.
    #[must_use]
    pub const fn resized_width(&self) -> u32 {
        self.resized_width
    }

    /// Unpadded resized image height inside the target tensor.
    #[must_use]
    pub const fn resized_height(&self) -> u32 {
        self.resized_height
    }

    /// Horizontal left padding in target pixels.
    #[must_use]
    pub const fn pad_x(&self) -> u32 {
        self.pad_x
    }

    /// Vertical top padding in target pixels.
    #[must_use]
    pub const fn pad_y(&self) -> u32 {
        self.pad_y
    }

    /// Horizontal resize factor (`resized_width / src_width`).
    #[must_use]
    pub fn scale_x(&self) -> f32 {
        dim_to_f32(self.resized_width) / dim_to_f32(self.src_width)
    }

    /// Vertical resize factor (`resized_height / src_height`).
    #[must_use]
    pub fn scale_y(&self) -> f32 {
        dim_to_f32(self.resized_height) / dim_to_f32(self.src_height)
    }

    /// Map a model-space pixel bounding box `(x_min, y_min, x_max, y_max)` back into a validated
    /// [`NormalizedBox`] in source-frame coordinates.
    ///
    /// Coordinates extending into the letterbox padding are clamped to `[0.0, 1.0]`. Boxes that
    /// are non-finite, inverted, or collapse completely inside the padding return
    /// [`TypeError::InvalidBox`].
    ///
    /// # Errors
    /// [`TypeError::InvalidBox`] when inputs are non-finite or produce an empty/inverted box.
    pub fn to_normalized_box(
        &self, x_min: f32, y_min: f32, x_max: f32, y_max: f32,
    ) -> Result<NormalizedBox, TypeError> {
        if !(x_min.is_finite() && y_min.is_finite() && x_max.is_finite() && y_max.is_finite()) {
            return Err(TypeError::InvalidBox {
                x_min,
                y_min,
                x_max,
                y_max,
            });
        }
        let pad_x = dim_to_f32(self.pad_x);
        let pad_y = dim_to_f32(self.pad_y);
        let rw = dim_to_f32(self.resized_width);
        let rh = dim_to_f32(self.resized_height);
        let left = ((x_min - pad_x) / rw).clamp(0.0, 1.0);
        let top = ((y_min - pad_y) / rh).clamp(0.0, 1.0);
        let right = ((x_max - pad_x) / rw).clamp(0.0, 1.0);
        let bottom = ((y_max - pad_y) / rh).clamp(0.0, 1.0);
        NormalizedBox::new(left, top, right, bottom)
    }
}

/// Reusable JPEG-to-RGB decoder and letterbox tensor packer.
///
/// Holds internal scratch buffers (`jpeg_scratch` for grayscale widening and `x_lut` for
/// horizontal bilinear coordinates) so repeated calls on same-size or smaller inputs avoid
/// per-frame heap growth. Its `Debug` representation reports buffer lengths and limits only,
/// never decoded pixel bytes.
#[derive(Clone)]
pub struct Preprocessor {
    jpeg_scratch: Vec<u8>,
    x_lut: Vec<HorizCoord>,
    x_lut_key: (u32, u32),
    max_pixels: u64,
    max_jpeg_bytes: usize,
}

impl fmt::Debug for Preprocessor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Preprocessor")
            .field("jpeg_scratch_bytes", &self.jpeg_scratch.len())
            .field("x_lut_len", &self.x_lut.len())
            .field("x_lut_key", &self.x_lut_key)
            .field("max_pixels", &self.max_pixels)
            .field("max_jpeg_bytes", &self.max_jpeg_bytes)
            .finish()
    }
}

impl Default for Preprocessor {
    fn default() -> Self {
        Self::new()
    }
}

impl Preprocessor {
    /// Construct a preprocessor with [`DEFAULT_MAX_PIXELS`] and [`DEFAULT_MAX_JPEG_BYTES`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(DEFAULT_MAX_PIXELS, DEFAULT_MAX_JPEG_BYTES)
    }

    /// Construct a preprocessor with explicit pixel and raw-byte caps.
    #[must_use]
    pub fn with_limits(max_pixels: u64, max_jpeg_bytes: usize) -> Self {
        Self {
            jpeg_scratch: Vec::new(),
            x_lut: Vec::new(),
            x_lut_key: (0, 0),
            max_pixels,
            max_jpeg_bytes,
        }
    }

    /// Decode `jpeg` bytes into `out`, resizing `out` in place to the image dimensions.
    ///
    /// Total over arbitrary byte slices: never panics. Validates marker structure through `EOI`
    /// before decoding so truncated transfers fail cleanly instead of yielding partial frames.
    /// Supports 4:4:4, 4:2:2, 4:2:0, and grayscale JPEGs; grayscale pixels are widened to RGB
    /// (`[y, y, y]`). `out` is unspecified on error.
    ///
    /// # Errors
    /// - [`PreprocessError::InputTooLarge`] past the configured byte cap
    /// - [`PreprocessError::MalformedJpeg`] on truncated, corrupt, or unsupported JPEG streams
    /// - [`PreprocessError::ImageTooLarge`] past the configured pixel cap
    /// - [`PreprocessError::Frame`] if dimensions violate [`RgbFrame`] bounds
    pub fn decode_jpeg_into(
        &mut self, jpeg: &[u8], out: &mut RgbFrame,
    ) -> Result<(), PreprocessError> {
        if jpeg.len() > self.max_jpeg_bytes {
            return Err(PreprocessError::InputTooLarge {
                len: jpeg.len(),
                max_bytes: self.max_jpeg_bytes,
            });
        }
        crate::media::jpeg::validate_structure(jpeg)
            .map_err(|e| PreprocessError::MalformedJpeg(e.to_string()))?;
        let max_side = to_usize(MAX_FRAME_DIMENSION);
        let options = DecoderOptions::default()
            .jpeg_set_out_colorspace(ColorSpace::RGB)
            .set_max_width(max_side)
            .set_max_height(max_side)
            .set_strict_mode(true);
        let mut decoder = ZuneDecoder::new_with_options(ZCursor::new(jpeg), options);
        decoder.decode_headers().map_err(|e| malformed_jpeg(&e))?;
        let gray = decoder.input_colorspace() == Some(ColorSpace::Luma);
        if gray {
            decoder.set_options(options.jpeg_set_out_colorspace(ColorSpace::Luma));
        }
        required(decoder.dimensions(), "no frame header").and_then(|(w, h)| {
            let width = u32::try_from(w).unwrap_or(u32::MAX);
            let height = u32::try_from(h).unwrap_or(u32::MAX);
            if u64::from(width) * u64::from(height) > self.max_pixels {
                return Err(PreprocessError::ImageTooLarge {
                    width,
                    height,
                    max_pixels: self.max_pixels,
                });
            }
            out.resize(width, height)
                .map_err(PreprocessError::from)
                .and_then(|dst| {
                    if gray {
                        self.jpeg_scratch
                            .resize(to_usize(width) * to_usize(height), 0);
                        decoder
                            .decode_into(&mut self.jpeg_scratch)
                            .map_err(|e| malformed_jpeg(&e))
                            .map(|()| {
                                for (rgb, &luma) in dst
                                    .as_chunks_mut::<3>()
                                    .0
                                    .iter_mut()
                                    .zip(&self.jpeg_scratch)
                                {
                                    *rgb = [luma, luma, luma];
                                }
                            })
                    } else {
                        decoder.decode_into(dst).map_err(|e| malformed_jpeg(&e))
                    }
                })
        })
    }

    /// Decode or convert any [`FramePayload`] directly into `out`, resizing `out` in place.
    ///
    /// Dispatches [`FramePayload::Jpeg`] to [`Self::decode_jpeg_into`] and converts raw variants
    /// (`Yuyv`, `Nv12`, `Grey8`, `Y16`) directly into RGB using pure-Rust BT.601 math (or neutral
    /// `R = G = B` widening for monochrome) with no intermediate JPEG round-trip. Total over
    /// arbitrary payloads: never panics. `out` is unchanged on raw validation or cap errors.
    ///
    /// # Errors
    /// - Any [`PreprocessError`] from [`Self::decode_jpeg_into`] for JPEG payloads
    /// - [`PreprocessError::Payload`] when a raw payload has invalid dimensions, parity, or length
    /// - [`PreprocessError::ImageTooLarge`] when `width * height` exceeds this preprocessor's cap
    /// - [`PreprocessError::Frame`] when dimensions violate [`RgbFrame`] bounds
    pub fn decode_frame_into(
        &mut self, payload: &FramePayload, out: &mut RgbFrame,
    ) -> Result<(), PreprocessError> {
        match payload {
            FramePayload::Jpeg { bytes, .. } => self.decode_jpeg_into(bytes, out),
            FramePayload::Yuyv {
                bytes,
                width,
                height,
                range,
            } => {
                validate_yuyv(bytes, *width, *height)?;
                self.prepare_raw_rgb(*width, *height, out)
                    .map(|dst| yuyv_to_rgb(bytes, *range, dst))
            }
            FramePayload::Nv12 {
                bytes,
                width,
                height,
                range,
            } => {
                validate_nv12(bytes, *width, *height)?;
                self.prepare_raw_rgb(*width, *height, out)
                    .map(|dst| nv12_to_rgb(bytes, *width, *height, *range, dst))
            }
            FramePayload::Grey8 {
                bytes,
                width,
                height,
                range,
            } => {
                validate_grey8(bytes, *width, *height)?;
                self.prepare_raw_rgb(*width, *height, out)
                    .map(|dst| grey8_to_rgb(bytes, *range, dst))
            }
            FramePayload::Y16 {
                bytes,
                width,
                height,
                range,
            } => {
                validate_y16(bytes, *width, *height)?;
                self.prepare_raw_rgb(*width, *height, out)
                    .map(|dst| y16_to_rgb(bytes, *range, dst))
            }
        }
    }

    fn prepare_raw_rgb<'a>(
        &self, width: u32, height: u32, out: &'a mut RgbFrame,
    ) -> Result<&'a mut [u8], PreprocessError> {
        if u64::from(width) * u64::from(height) > self.max_pixels {
            return Err(PreprocessError::ImageTooLarge {
                width,
                height,
                max_pixels: self.max_pixels,
            });
        }
        out.resize(width, height).map_err(PreprocessError::from)
    }

    /// Letterbox-resize and normalize `frame` into the reusable BGR tensor buffer `out`.
    ///
    /// Resizes `out` in place to `spec.tensor_len()`, preserving existing capacity once warm.
    /// Returns the [`LetterboxTransform`] needed to project model-space boxes back onto `frame`.
    pub fn letterbox_into(
        &mut self, frame: &RgbFrame, spec: &LetterboxSpec, out: &mut Vec<f32>,
    ) -> LetterboxTransform {
        let transform = LetterboxTransform::compute(
            frame.width(),
            frame.height(),
            spec.target_width,
            spec.target_height,
        );
        out.resize(spec.tensor_len(), 0.0);

        let x_key = (frame.width(), transform.resized_width);
        if self.x_lut_key != x_key {
            self.x_lut
                .resize(to_usize(transform.resized_width), HorizCoord::ZERO);
            fill_x_lut(&mut self.x_lut, transform.resized_width, frame.width());
            self.x_lut_key = x_key;
        }

        let (scale, bias) = spec.subpixel_scale_bias();
        let pad_bgr = spec.normalized_pad_bgr();
        let src_pixels = frame.data().as_chunks::<3>().0;
        let src_w = to_usize(frame.width());
        let target_w = to_usize(spec.target_width);
        let target_h = to_usize(spec.target_height);
        let pad_x = to_usize(transform.pad_x);
        let pad_y = to_usize(transform.pad_y);
        let resized_w = to_usize(transform.resized_width);
        let resized_h = to_usize(transform.resized_height);

        match spec.layout {
            PixelLayout::Chw => {
                let plane_size = target_w * target_h;
                let (b_plane, g_plane, r_plane) = split_three_mut(out, plane_size, plane_size);
                let b_plane = fill_vertical_pad(b_plane, target_w, pad_y, resized_h, pad_bgr[0]);
                let g_plane = fill_vertical_pad(g_plane, target_w, pad_y, resized_h, pad_bgr[1]);
                let r_plane = fill_vertical_pad(r_plane, target_w, pad_y, resized_h, pad_bgr[2]);
                for (dy, ((b_row, g_row), r_row)) in b_plane
                    .chunks_exact_mut(target_w)
                    .zip(g_plane.chunks_exact_mut(target_w))
                    .zip(r_plane.chunks_exact_mut(target_w))
                    .enumerate()
                {
                    let yc = sample_coord(
                        u32::try_from(dy).unwrap_or(u32::MAX),
                        transform.resized_height,
                        frame.height(),
                    );
                    let row0 = src_row(src_pixels, src_w, usize::from(yc.lo));
                    let row1 = src_row(src_pixels, src_w, usize::from(yc.hi));
                    let b_row = fill_horizontal_pad(b_row, pad_x, resized_w, pad_bgr[0]);
                    let g_row = fill_horizontal_pad(g_row, pad_x, resized_w, pad_bgr[1]);
                    let r_row = fill_horizontal_pad(r_row, pad_x, resized_w, pad_bgr[2]);
                    for (((db, dg), dr), xc) in b_row
                        .iter_mut()
                        .zip(g_row.iter_mut())
                        .zip(r_row.iter_mut())
                        .zip(&self.x_lut)
                    {
                        let [b, g, r] = sample_bgr_normalized(row0, row1, *xc, yc, scale, bias);
                        *db = b;
                        *dg = g;
                        *dr = r;
                    }
                }
            }
            PixelLayout::Hwc => {
                let dst_pixels = out.as_chunks_mut::<3>().0;
                let active = fill_vertical_pad(dst_pixels, target_w, pad_y, resized_h, pad_bgr);
                for (dy, dst_row) in active.chunks_exact_mut(target_w).enumerate() {
                    let yc = sample_coord(
                        u32::try_from(dy).unwrap_or(u32::MAX),
                        transform.resized_height,
                        frame.height(),
                    );
                    let row0 = src_row(src_pixels, src_w, usize::from(yc.lo));
                    let row1 = src_row(src_pixels, src_w, usize::from(yc.hi));
                    let mid = fill_horizontal_pad(dst_row, pad_x, resized_w, pad_bgr);
                    for (dst_px, xc) in mid.iter_mut().zip(&self.x_lut) {
                        *dst_px = sample_bgr_normalized(row0, row1, *xc, yc, scale, bias);
                    }
                }
            }
        }
        transform
    }

    /// Decode `jpeg` into `frame` and letterbox-pack it into `tensor`, reusing both buffers.
    ///
    /// # Errors
    /// Returns any [`PreprocessError`] from [`Self::decode_jpeg_into`].
    pub fn decode_and_letterbox(
        &mut self, jpeg: &[u8], spec: &LetterboxSpec, frame: &mut RgbFrame, tensor: &mut Vec<f32>,
    ) -> Result<LetterboxTransform, PreprocessError> {
        self.decode_jpeg_into(jpeg, frame)?;
        Ok(self.letterbox_into(frame, spec, tensor))
    }
}

/// Pure-Rust deterministic class-wise Non-Maximum Suppression.
///
/// Sorts detections by descending confidence with a deterministic tie-breaker on `(class, x_min,
/// y_min, x_max, y_max)`, then greedily keeps up to `max_detections` items while suppressing any
/// lower-ranked detection of the **same** class whose `IoU` with an already-kept detection is
/// strictly greater than `iou_threshold`.
///
/// Defensively handles out-of-range thresholds: `NaN` and negative values clamp to `0.0`
/// (suppress any positive overlap); values above `1.0` clamp to `1.0` (suppress nothing).
#[must_use]
pub fn nms(
    mut detections: Vec<Detection>, iou_threshold: f32, max_detections: usize,
) -> Vec<Detection> {
    if max_detections == 0 || detections.is_empty() {
        return Vec::new();
    }
    let threshold = if iou_threshold.is_nan() {
        0.0
    } else {
        iou_threshold.clamp(0.0, 1.0)
    };
    detections.sort_by(compare_detections_desc);

    let mut kept = Vec::with_capacity(detections.len().min(max_detections));
    for candidate in detections {
        if kept.len() >= max_detections {
            break;
        }
        let suppressed = kept.iter().any(|prev: &Detection| {
            prev.class() == candidate.class() && prev.bbox().iou(&candidate.bbox()) > threshold
        });
        if !suppressed {
            kept.push(candidate);
        }
    }
    kept
}

/// Deterministic descending sort order for detections: highest confidence first, then class and
/// box coordinates ascending.
pub(crate) fn compare_detections_desc(a: &Detection, b: &Detection) -> Ordering {
    b.confidence()
        .total_cmp(&a.confidence())
        .then_with(|| a.class().cmp(&b.class()))
        .then_with(|| a.bbox().x_min().total_cmp(&b.bbox().x_min()))
        .then_with(|| a.bbox().y_min().total_cmp(&b.bbox().y_min()))
        .then_with(|| a.bbox().x_max().total_cmp(&b.bbox().x_max()))
        .then_with(|| a.bbox().y_max().total_cmp(&b.bbox().y_max()))
}

fn required<T>(value: Option<T>, message: &str) -> Result<T, PreprocessError> {
    value.ok_or_else(|| PreprocessError::MalformedJpeg(message.into()))
}

fn malformed_jpeg(e: &zune_jpeg::errors::DecodeErrors) -> PreprocessError {
    PreprocessError::MalformedJpeg(e.to_string())
}

fn to_usize(v: u32) -> usize {
    usize::try_from(v).unwrap_or(usize::MAX)
}

/// Lossless `u32 -> f32` conversion for validated frame/target dimensions (`<= 16_384 < u16::MAX`).
fn dim_to_f32(v: u32) -> f32 {
    f32::from(u16::try_from(v).unwrap_or(u16::MAX))
}

fn split_three_mut<T>(
    slice: &mut [T], head_len: usize, mid_len: usize,
) -> (&mut [T], &mut [T], &mut [T]) {
    let (head, rest) = slice.split_at_mut_checked(head_len).unwrap_or_default();
    let (mid, tail) = rest.split_at_mut_checked(mid_len).unwrap_or_default();
    (head, mid, tail)
}

fn fill_vertical_pad<T: Copy>(
    plane: &mut [T], target_w: usize, pad_y: usize, resized_h: usize, pad: T,
) -> &mut [T] {
    let (top, active, bottom) = split_three_mut(plane, pad_y * target_w, resized_h * target_w);
    top.fill(pad);
    bottom.fill(pad);
    active
}

fn fill_horizontal_pad<T: Copy>(row: &mut [T], pad_x: usize, resized_w: usize, pad: T) -> &mut [T] {
    let (left, mid, right) = split_three_mut(row, pad_x, resized_w);
    left.fill(pad);
    right.fill(pad);
    mid
}

fn src_row(pixels: &[[u8; 3]], row_width: usize, row: usize) -> &[[u8; 3]] {
    let start = row * row_width;
    pixels.get(start..start + row_width).unwrap_or(&[])
}

/// Bilinearly interpolate an RGB pixel from `row0`/`row1` and emit normalized `[B, G, R]`.
///
/// Uses precomputed `scale[c] = INV_SUBPIXEL_SCALE * inv_std_bgr[c]` and
/// `bias[c] = -mean_bgr[c] * inv_std_bgr[c]` with non-FMA multiply-add for cross-architecture
/// reproducibility across `armv7`, `aarch64`, and `x86_64`.
///
/// Invariants from `sample_coord` and [`src_row`]: `row0.len() == row1.len()`,
/// `lo + 2 > len => xc.hi == xc.lo && xc.w_hi == 0`, and `xc.w_hi`/`yc.w_hi` satisfy
/// `w_hi <= FP_ONE` (`1 << FP_SHIFT`). Therefore `top`, `bot`, and `sum` are non-negative and
/// `255 * 2^(2 * FP_SHIFT) + SUBPIXEL_ROUND_I32 <= i32::MAX` (checked for `FP_SHIFT <= 11`), so
/// `((sum + SUBPIXEL_ROUND_I32) >> SUBPIXEL_SHIFT)` fits in `0..=65_280` (`u16`).
fn sample_bgr_normalized(
    row0: &[[u8; 3]], row1: &[[u8; 3]], xc: HorizCoord, yc: SampleCoord, scale: [f32; 3],
    bias: [f32; 3],
) -> [f32; 3] {
    let lo = usize::from(xc.lo);
    let yw_hi = i32::from(yc.w_hi);
    let finish = |top: i32, bot: i32, ch_scale: f32, ch_bias: f32| -> f32 {
        let sum = (top << FP_SHIFT) + (bot - top) * yw_hi;
        // `sum <= 255 * 2^(2 * FP_SHIFT)`, so `>> SUBPIXEL_SHIFT` keeps 8 fractional bits in `u16`.
        let [b0, b1, ..] = ((sum + SUBPIXEL_ROUND_I32) >> SUBPIXEL_SHIFT).to_le_bytes();
        let q8 = u16::from_le_bytes([b0, b1]);
        f32::from(q8) * ch_scale + ch_bias
    };
    if let (Some(&[p00, p01]), Some(&[p10, p11])) = (row0.get(lo..lo + 2), row1.get(lo..lo + 2)) {
        let xw_hi = i32::from(xc.w_hi);
        let [r00, g00, b00] = p00;
        let [r01, g01, b01] = p01;
        let [r10, g10, b10] = p10;
        let [r11, g11, b11] = p11;
        let interp = |c00: u8, c01: u8, c10: u8, c11: u8, ch_scale: f32, ch_bias: f32| -> f32 {
            let top = (i32::from(c00) << FP_SHIFT) + (i32::from(c01) - i32::from(c00)) * xw_hi;
            let bot = (i32::from(c10) << FP_SHIFT) + (i32::from(c11) - i32::from(c10)) * xw_hi;
            finish(top, bot, ch_scale, ch_bias)
        };
        [
            interp(b00, b01, b10, b11, scale[0], bias[0]),
            interp(g00, g01, g10, g11, scale[1], bias[1]),
            interp(r00, r01, r10, r11, scale[2], bias[2]),
        ]
    } else {
        let [r00, g00, b00] = row0.get(lo).copied().unwrap_or([0, 0, 0]);
        let [r10, g10, b10] = row1.get(lo).copied().unwrap_or([0, 0, 0]);
        let vert = |c00: u8, c10: u8, ch_scale: f32, ch_bias: f32| -> f32 {
            finish(
                i32::from(c00) << FP_SHIFT,
                i32::from(c10) << FP_SHIFT,
                ch_scale,
                ch_bias,
            )
        };
        [
            vert(b00, b10, scale[0], bias[0]),
            vert(g00, g10, scale[1], bias[1]),
            vert(r00, r10, scale[2], bias[2]),
        ]
    }
}

/// Precomputed 16.16 fixed-point full-range BT.601 RGB chroma offsets for `(Cb, Cr)`.
fn chroma_offsets_full(cb: u8, cr: u8) -> (i32, i32, i32) {
    let cb = i32::from(cb) - 128;
    let cr = i32::from(cr) - 128;
    (
        91_881 * cr + 32_768,
        -22_554 * cb - 46_802 * cr + 32_768,
        116_130 * cb + 32_768,
    )
}

/// Precomputed 16.16 fixed-point limited-range BT.601 RGB chroma offsets for `(Cb, Cr)`.
fn chroma_offsets_limited(cb: u8, cr: u8) -> (i32, i32, i32) {
    let cb = i32::from(cb) - 128;
    let cr = i32::from(cr) - 128;
    (
        104_597 * cr + 32_768,
        -25_675 * cb - 53_279 * cr + 32_768,
        132_201 * cb + 32_768,
    )
}

fn luma_term_full(y: u8) -> i32 {
    i32::from(y) << 16
}

fn luma_term_limited(y: u8) -> i32 {
    76_309 * (i32::from(y) - 16)
}

/// Combine a pre-scaled 16.16 BT.601 luma term with chroma offsets into `[R, G, B]`.
fn combine_yuv_rgb(y_term: i32, r_off: i32, g_off: i32, b_off: i32) -> [u8; 3] {
    [
        clamp_q16_u8(y_term + r_off),
        clamp_q16_u8(y_term + g_off),
        clamp_q16_u8(y_term + b_off),
    ]
}

fn clamp_q16_u8(v: i32) -> u8 {
    u8::try_from((v >> 16).clamp(0, 255)).unwrap_or(0)
}

fn yuyv_to_rgb(bytes: &[u8], range: ColorRange, dst: &mut [u8]) {
    match range {
        ColorRange::Full => yuyv_to_rgb_with(bytes, dst, luma_term_full, chroma_offsets_full),
        ColorRange::Limited => {
            yuyv_to_rgb_with(bytes, dst, luma_term_limited, chroma_offsets_limited);
        }
    }
}

fn yuyv_to_rgb_with(
    bytes: &[u8], dst: &mut [u8], map_luma: impl Fn(u8) -> i32,
    map_chroma: impl Fn(u8, u8) -> (i32, i32, i32),
) {
    let dst_pixels = dst.as_chunks_mut::<3>().0;
    for ([p0, p1], &[y0, u, y1, v]) in dst_pixels
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .zip(bytes.as_chunks::<4>().0)
    {
        let (r_off, g_off, b_off) = map_chroma(u, v);
        *p0 = combine_yuv_rgb(map_luma(y0), r_off, g_off, b_off);
        *p1 = combine_yuv_rgb(map_luma(y1), r_off, g_off, b_off);
    }
}

fn nv12_to_rgb(bytes: &[u8], width: u32, height: u32, range: ColorRange, dst: &mut [u8]) {
    match range {
        ColorRange::Full => {
            nv12_to_rgb_with(
                bytes,
                width,
                height,
                dst,
                luma_term_full,
                chroma_offsets_full,
            );
        }
        ColorRange::Limited => {
            nv12_to_rgb_with(
                bytes,
                width,
                height,
                dst,
                luma_term_limited,
                chroma_offsets_limited,
            );
        }
    }
}

fn nv12_to_rgb_with(
    bytes: &[u8], width: u32, height: u32, dst: &mut [u8], map_luma: impl Fn(u8) -> i32,
    map_chroma: impl Fn(u8, u8) -> (i32, i32, i32),
) {
    let w = to_usize(width);
    let h = to_usize(height);
    let (src_y, src_uv) = bytes.split_at(w * h);
    let dst_pixels = dst.as_chunks_mut::<3>().0;
    for ((dst_pair, y_pair), uv_row) in dst_pixels
        .chunks_exact_mut(w * 2)
        .zip(src_y.chunks_exact(w * 2))
        .zip(src_uv.chunks_exact(w))
    {
        let (dst_top, dst_bot) = dst_pair.split_at_mut(w);
        let (y_top, y_bot) = y_pair.split_at(w);
        for (([t0, t1], [b0, b1]), ((&[yt0, yt1], &[yb0, yb1]), &[u, v])) in dst_top
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(dst_bot.as_chunks_mut::<2>().0.iter_mut())
            .zip(
                y_top
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .zip(y_bot.as_chunks::<2>().0)
                    .zip(uv_row.as_chunks::<2>().0),
            )
        {
            let (r_off, g_off, b_off) = map_chroma(u, v);
            *t0 = combine_yuv_rgb(map_luma(yt0), r_off, g_off, b_off);
            *t1 = combine_yuv_rgb(map_luma(yt1), r_off, g_off, b_off);
            *b0 = combine_yuv_rgb(map_luma(yb0), r_off, g_off, b_off);
            *b1 = combine_yuv_rgb(map_luma(yb1), r_off, g_off, b_off);
        }
    }
}

fn grey8_to_rgb(bytes: &[u8], range: ColorRange, dst: &mut [u8]) {
    match range {
        ColorRange::Full => grey8_to_rgb_with(bytes, dst, std::convert::identity),
        ColorRange::Limited => grey8_to_rgb_with(bytes, dst, full_luma),
    }
}

fn grey8_to_rgb_with(bytes: &[u8], dst: &mut [u8], map_mono: impl Fn(u8) -> u8) {
    for (rgb, &y) in dst.as_chunks_mut::<3>().0.iter_mut().zip(bytes) {
        let v = map_mono(y);
        *rgb = [v, v, v];
    }
}

fn y16_to_rgb(bytes: &[u8], range: ColorRange, dst: &mut [u8]) {
    match range {
        ColorRange::Full => y16_to_rgb_with(bytes, dst, std::convert::identity),
        ColorRange::Limited => y16_to_rgb_with(bytes, dst, full_luma),
    }
}

fn y16_to_rgb_with(bytes: &[u8], dst: &mut [u8], map_mono: impl Fn(u8) -> u8) {
    for (rgb, &[_, hi]) in dst
        .as_chunks_mut::<3>()
        .0
        .iter_mut()
        .zip(bytes.as_chunks::<2>().0)
    {
        let v = map_mono(hi);
        *rgb = [v, v, v];
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use jpeg_encoder::{ColorType, Encoder as JpegEncoder, SamplingFactor};
    use proptest::prelude::*;

    use super::*;
    use crate::detect::types::ObjectClass;

    fn solid_jpeg(width: u16, height: u16, rgb: [u8; 3], sampling: SamplingFactor) -> Vec<u8> {
        let mut pixels = Vec::with_capacity(usize::from(width) * usize::from(height) * 3);
        for _ in 0..usize::from(width) * usize::from(height) {
            pixels.extend_from_slice(&rgb);
        }
        let mut out = Vec::new();
        let mut enc = JpegEncoder::new(&mut out, 100);
        enc.set_sampling_factor(sampling);
        enc.encode(&pixels, width, height, ColorType::Rgb).unwrap();
        out
    }

    fn gray_jpeg(width: u16, height: u16, luma: u8) -> Vec<u8> {
        let pixels = vec![luma; usize::from(width) * usize::from(height)];
        let mut out = Vec::new();
        JpegEncoder::new(&mut out, 100)
            .encode(&pixels, width, height, ColorType::Luma)
            .unwrap();
        out
    }

    #[test]
    fn letterbox_spec_presets_and_validation() {
        let nano = LetterboxSpec::nanodet_plus(320, 320).unwrap();
        assert_eq!((nano.target_width(), nano.target_height()), (320, 320));
        assert_eq!(nano.layout(), PixelLayout::Chw);
        assert_eq!(nano.mean_bgr(), [103.53, 116.28, 123.675]);
        assert_eq!(nano.std_bgr(), [57.375, 57.12, 58.395]);
        assert_eq!(nano.pad_value(), 0.0);
        assert_eq!(nano.tensor_len(), 320 * 320 * 3);

        let yolox = LetterboxSpec::yolox(416, 416).unwrap();
        assert_eq!(yolox.mean_bgr(), [0.0, 0.0, 0.0]);
        assert_eq!(yolox.std_bgr(), [1.0, 1.0, 1.0]);
        assert_eq!(yolox.pad_value(), 114.0);

        for (w, h) in [
            (0, 320),
            (320, 0),
            (MAX_TARGET_DIMENSION + 1, 320),
            (320, MAX_TARGET_DIMENSION + 1),
        ] {
            let err = LetterboxSpec::yolox(w, h).unwrap_err();
            assert!(matches!(
                err,
                PreprocessError::InvalidTargetDimensions { .. }
            ));
            assert!(err.to_string().contains("target dimensions"));
        }

        for (mean, std, pad) in [
            ([f32::NAN, 0.0, 0.0], [1.0, 1.0, 1.0], 0.0),
            ([0.0, 0.0, 0.0], [0.0, 1.0, 1.0], 0.0),
            ([0.0, 0.0, 0.0], [-1.0, 1.0, 1.0], 0.0),
            ([0.0, 0.0, 0.0], [f32::INFINITY, 1.0, 1.0], 0.0),
            ([0.0, 0.0, 0.0], [1e-40, 1.0, 1.0], 0.0),
            ([100.0; 3], [1.0e-37; 3], 0.0),
            ([1.0e38, 0.0, 0.0], [0.1, 1.0, 1.0], 0.0),
            ([-200.0; 3], [1.0e-36; 3], 255.0),
            ([0.0, 0.0, 0.0], [1.0, 1.0, 1.0], -1.0),
            ([0.0, 0.0, 0.0], [1.0, 1.0, 1.0], 256.0),
            ([0.0, 0.0, 0.0], [1.0, 1.0, 1.0], f32::NAN),
        ] {
            let err = LetterboxSpec::new(64, 64, PixelLayout::Hwc, mean, std, pad).unwrap_err();
            assert_eq!(err, PreprocessError::InvalidNormalization);
            assert!(err.to_string().contains("invalid normalization"));
        }
    }

    #[test]
    fn decode_jpeg_handles_color_grayscale_errors_and_reuses_buffers() {
        let mut pre = Preprocessor::default();
        let mut frame = RgbFrame::default();

        for sampling in [
            SamplingFactor::F_1_1,
            SamplingFactor::F_2_1,
            SamplingFactor::F_2_2,
        ] {
            let jpeg = solid_jpeg(32, 24, [200, 100, 40], sampling);
            pre.decode_jpeg_into(&jpeg, &mut frame).unwrap();
            assert_eq!((frame.width(), frame.height()), (32, 24));
            let px = &frame.data()[0..3];
            assert!(px[0].abs_diff(200) <= 3);
            assert!(px[1].abs_diff(100) <= 3);
            assert!(px[2].abs_diff(40) <= 3);
        }

        // Reuse check on second decode of same size.
        let jpeg = solid_jpeg(32, 24, [10, 20, 30], SamplingFactor::F_2_2);
        pre.decode_jpeg_into(&jpeg, &mut frame).unwrap();
        let frame_ptr = frame.data().as_ptr();
        pre.decode_jpeg_into(&jpeg, &mut frame).unwrap();
        assert_eq!(frame.data().as_ptr(), frame_ptr);

        // Grayscale widens to `[luma, luma, luma]` and reuses `jpeg_scratch`.
        let gray = gray_jpeg(16, 16, 180);
        pre.decode_jpeg_into(&gray, &mut frame).unwrap();
        assert_eq!((frame.width(), frame.height()), (16, 16));
        assert!(frame.data()[0].abs_diff(180) <= 2);
        assert_eq!(frame.data()[0], frame.data()[1]);
        assert_eq!(frame.data()[1], frame.data()[2]);
        let scratch_ptr = pre.jpeg_scratch.as_ptr();
        pre.decode_jpeg_into(&gray, &mut frame).unwrap();
        assert_eq!(pre.jpeg_scratch.as_ptr(), scratch_ptr);
        let dbg = format!("{pre:?}");
        assert!(dbg.contains("jpeg_scratch_bytes: 256"));
        assert!(!dbg.contains("180"));

        // Byte cap rejection before scanning.
        let mut tight_bytes = Preprocessor::with_limits(DEFAULT_MAX_PIXELS, 10);
        let err = tight_bytes.decode_jpeg_into(&jpeg, &mut frame).unwrap_err();
        assert!(matches!(err, PreprocessError::InputTooLarge { .. }));
        assert!(err.to_string().contains("exceeds the limit"));

        // Pixel cap rejection before allocating output.
        let mut tight_pixels = Preprocessor::with_limits(100, DEFAULT_MAX_JPEG_BYTES);
        let err = tight_pixels
            .decode_jpeg_into(&jpeg, &mut frame)
            .unwrap_err();
        assert_eq!(
            err,
            PreprocessError::ImageTooLarge {
                width: 32,
                height: 24,
                max_pixels: 100
            }
        );
        assert!(err.to_string().contains("32x24"));

        // Malformed / truncated / structurally-valid-empty JPEGs fail cleanly.
        assert!(matches!(
            pre.decode_jpeg_into(&[], &mut frame),
            Err(PreprocessError::MalformedJpeg(_))
        ));
        assert!(matches!(
            pre.decode_jpeg_into(&jpeg[..jpeg.len() / 2], &mut frame),
            Err(PreprocessError::MalformedJpeg(_))
        ));
        assert!(matches!(
            pre.decode_jpeg_into(&[0xFF, 0xD8, 0xFF, 0xD9], &mut frame),
            Err(PreprocessError::MalformedJpeg(_))
        ));

        // Corrupt entropy data that passes structural validation fails inside `zune-jpeg` decode
        // for both color and grayscale paths.
        for bad_src in [jpeg.clone(), gray] {
            let sos = bad_src.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
            let hdr_len = usize::from(u16::from_be_bytes([bad_src[sos + 2], bad_src[sos + 3]]));
            let start = sos + 2 + hdr_len;
            let end = bad_src.len() - 2;
            let mut corrupt = bad_src;
            corrupt[start..end].fill(0xFF);
            for b in corrupt[start..end].iter_mut().skip(1).step_by(2) {
                *b = 0x00;
            }
            let err = pre.decode_jpeg_into(&corrupt, &mut frame).unwrap_err();
            assert!(matches!(err, PreprocessError::MalformedJpeg(_)));
            assert!(err.to_string().contains("malformed or unsupported JPEG"));
        }

        assert_eq!(
            required::<(usize, usize)>(None, "missing"),
            Err(PreprocessError::MalformedJpeg("missing".into()))
        );
    }

    #[test]
    fn letterbox_chw_and_hwc_pack_bgr_normalization_and_reuse_buffers() {
        // Landscape 4x2 source into 4x4 target -> resized 4x2, pad_x=0, pad_y=1.
        let mut rgb = Vec::new();
        for _ in 0..8 {
            rgb.extend_from_slice(&[200, 100, 50]); // R=200, G=100, B=50 -> BGR=[50, 100, 200]
        }
        let frame = RgbFrame::new(4, 2, rgb).unwrap();
        let mut pre = Preprocessor::new();
        let mut tensor = Vec::new();

        // YOLOX CHW (unnormalized BGR, pad 114.0)
        let yolox = LetterboxSpec::yolox(4, 4).unwrap();
        let tf = pre.letterbox_into(&frame, &yolox, &mut tensor);
        assert_eq!(tf.src_width(), 4);
        assert_eq!(tf.src_height(), 2);
        assert_eq!(tf.target_width(), 4);
        assert_eq!(tf.target_height(), 4);
        assert_eq!((tf.resized_width(), tf.resized_height()), (4, 2));
        assert_eq!((tf.pad_x(), tf.pad_y()), (0, 1));
        assert!((tf.scale_x() - 1.0).abs() < 1e-6);
        assert!((tf.scale_y() - 1.0).abs() < 1e-6);

        let plane = 16;
        // Row 0 is top padding (114.0), rows 1..=2 are image, row 3 is bottom padding (114.0).
        assert_eq!(&tensor[0..4], &[114.0; 4]);
        assert_eq!(&tensor[4..8], &[50.0; 4]); // B plane
        assert_eq!(&tensor[plane + 4..plane + 8], &[100.0; 4]); // G plane
        assert_eq!(&tensor[2 * plane + 4..2 * plane + 8], &[200.0; 4]); // R plane
        assert_eq!(&tensor[12..16], &[114.0; 4]);

        // Reusing tensor and x_lut preserves heap pointers.
        let tensor_ptr = tensor.as_ptr();
        let lut_ptr = pre.x_lut.as_ptr();
        let _ = pre.letterbox_into(&frame, &yolox, &mut tensor);
        assert_eq!(tensor.as_ptr(), tensor_ptr);
        assert_eq!(pre.x_lut.as_ptr(), lut_ptr);

        // Portrait 2x4 source into 4x4 target -> height-constrained: resized 2x4, pad_x=1, pad_y=0.
        let portrait = RgbFrame::new(2, 4, [200, 100, 50].repeat(8)).unwrap();
        let nano = LetterboxSpec::nanodet_plus(4, 4).unwrap();
        let tf_p = pre.letterbox_into(&portrait, &nano, &mut tensor);
        assert_eq!((tf_p.resized_width(), tf_p.resized_height()), (2, 4));
        assert_eq!((tf_p.pad_x(), tf_p.pad_y()), (1, 0));
        let expected_pad_b = -103.53 / 57.375;
        let expected_img_b = (50.0 - 103.53) / 57.375;
        let expected_img_g = (100.0 - 116.28) / 57.12;
        let expected_img_r = (200.0 - 123.675) / 58.395;
        assert!((tensor[0] - expected_pad_b).abs() < 1e-4);
        assert!((tensor[1] - expected_img_b).abs() < 1e-4);
        assert!((tensor[plane + 1] - expected_img_g).abs() < 1e-4);
        assert!((tensor[2 * plane + 1] - expected_img_r).abs() < 1e-4);

        // HWC layout check.
        let hwc_spec = LetterboxSpec::new(
            4,
            4,
            PixelLayout::Hwc,
            [0.0, 0.0, 0.0],
            [1.0, 1.0, 1.0],
            114.0,
        )
        .unwrap();
        let _ = pre.letterbox_into(&frame, &hwc_spec, &mut tensor);
        // Pixel (0, 0) is pad; pixel (0, 1) is image BGR=[50, 100, 200].
        assert_eq!(&tensor[0..3], &[114.0, 114.0, 114.0]);
        assert_eq!(&tensor[4 * 3..4 * 3 + 3], &[50.0, 100.0, 200.0]);
    }

    fn letterbox_full_fill_reference(frame: &RgbFrame, spec: &LetterboxSpec) -> Vec<f32> {
        let tf = LetterboxTransform::compute(
            frame.width(),
            frame.height(),
            spec.target_width,
            spec.target_height,
        );
        let target_w = to_usize(spec.target_width);
        let target_h = to_usize(spec.target_height);
        let pad_x = to_usize(tf.pad_x);
        let pad_y = to_usize(tf.pad_y);
        let pad_bgr = spec.normalized_pad_bgr();
        let (scale, bias) = spec.subpixel_scale_bias();
        let src_pixels = frame.data().as_chunks::<3>().0;
        let src_w = to_usize(frame.width());
        let mut out = vec![0.0; spec.tensor_len()];
        let plane = target_w * target_h;
        match spec.layout {
            PixelLayout::Chw => {
                out[..plane].fill(pad_bgr[0]);
                out[plane..2 * plane].fill(pad_bgr[1]);
                out[2 * plane..].fill(pad_bgr[2]);
            }
            PixelLayout::Hwc => {
                for px in out.as_chunks_mut::<3>().0 {
                    *px = pad_bgr;
                }
            }
        }
        for dy in 0..tf.resized_height {
            let yc = sample_coord(dy, tf.resized_height, frame.height());
            let row0 = src_row(src_pixels, src_w, usize::from(yc.lo));
            let row1 = src_row(src_pixels, src_w, usize::from(yc.hi));
            let y = pad_y + to_usize(dy);
            for dx in 0..tf.resized_width {
                let xc = sample_coord(dx, tf.resized_width, frame.width());
                let hxc = HorizCoord {
                    lo: xc.lo,
                    w_hi: xc.w_hi,
                };
                let x = pad_x + to_usize(dx);
                let bgr = sample_bgr_normalized(row0, row1, hxc, yc, scale, bias);
                match spec.layout {
                    PixelLayout::Chw => {
                        out[y * target_w + x] = bgr[0];
                        out[plane + y * target_w + x] = bgr[1];
                        out[2 * plane + y * target_w + x] = bgr[2];
                    }
                    PixelLayout::Hwc => {
                        let base = (y * target_w + x) * 3;
                        out[base..base + 3].copy_from_slice(&bgr);
                    }
                }
            }
        }
        out
    }

    fn sample_bgr_reference(
        row0: &[[u8; 3]], row1: &[[u8; 3]], xc: SampleCoord, yc: SampleCoord, scale: [f32; 3],
        bias: [f32; 3],
    ) -> [f32; 3] {
        let [r00, g00, b00] = row0[usize::from(xc.lo)];
        let [r01, g01, b01] = row0[usize::from(xc.hi)];
        let [r10, g10, b10] = row1[usize::from(xc.lo)];
        let [r11, g11, b11] = row1[usize::from(xc.hi)];
        let fp_one: u16 = 1 << FP_SHIFT;
        let xw_lo = fp_one - xc.w_hi;
        let yw_lo = fp_one - yc.w_hi;
        let w00 = u32::from(yw_lo) * u32::from(xw_lo);
        let w01 = u32::from(yw_lo) * u32::from(xc.w_hi);
        let w10 = u32::from(yc.w_hi) * u32::from(xw_lo);
        let w11 = u32::from(yc.w_hi) * u32::from(xc.w_hi);
        let round = 1_u32 << (SUBPIXEL_SHIFT - 1);
        let blend = |c00: u8, c01: u8, c10: u8, c11: u8, ch_scale: f32, ch_bias: f32| -> f32 {
            let sum = u32::from(c00) * w00
                + u32::from(c01) * w01
                + u32::from(c10) * w10
                + u32::from(c11) * w11;
            let q8 = u16::try_from((sum + round) >> SUBPIXEL_SHIFT).unwrap();
            f32::from(q8) * ch_scale + ch_bias
        };
        [
            blend(b00, b01, b10, b11, scale[0], bias[0]),
            blend(g00, g01, g10, g11, scale[1], bias[1]),
            blend(r00, r01, r10, r11, scale[2], bias[2]),
        ]
    }

    #[test]
    fn sample_bgr_normalized_is_bit_exact_across_interior_and_edge_weights() {
        let fp_one: u16 = 1 << FP_SHIFT;
        let spec = LetterboxSpec::nanodet_plus(4, 4).unwrap();
        let (scale, bias) = spec.subpixel_scale_bias();
        let pairs = [
            ([[0, 0, 0], [255, 255, 255]], [[255, 255, 255], [0, 0, 0]]),
            ([[255, 255, 255], [0, 0, 0]], [[0, 0, 0], [255, 255, 255]]),
            ([[0, 255, 0], [255, 0, 255]], [[255, 0, 255], [0, 255, 0]]),
            (
                [[13, 241, 7], [250, 19, 199]],
                [[128, 64, 255], [0, 200, 33]],
            ),
        ];
        for (row0, row1) in pairs {
            for w_hi in 0..=fp_one {
                let xc = SampleCoord { lo: 0, hi: 1, w_hi };
                let hxc = HorizCoord { lo: 0, w_hi };
                for yw_hi in [0, 1, 255, 512, 768, fp_one - 1, fp_one] {
                    let yc = SampleCoord {
                        lo: 0,
                        hi: 1,
                        w_hi: yw_hi,
                    };
                    let got = sample_bgr_normalized(&row0, &row1, hxc, yc, scale, bias);
                    let want = sample_bgr_reference(&row0, &row1, xc, yc, scale, bias);
                    assert_eq!(got.map(f32::to_bits), want.map(f32::to_bits));
                }
            }
            let edge_xc = SampleCoord {
                lo: 1,
                hi: 1,
                w_hi: 0,
            };
            let edge_horiz = HorizCoord { lo: 1, w_hi: 0 };
            for yw_hi in 0..=fp_one {
                let yc = SampleCoord {
                    lo: 0,
                    hi: 1,
                    w_hi: yw_hi,
                };
                let got = sample_bgr_normalized(&row0, &row1, edge_horiz, yc, scale, bias);
                let want = sample_bgr_reference(&row0, &row1, edge_xc, yc, scale, bias);
                assert_eq!(got.map(f32::to_bits), want.map(f32::to_bits));
            }
        }
    }

    #[test]
    fn letterbox_border_fill_matches_full_fill_across_aspect_geometries() {
        let specs = [
            LetterboxSpec::nanodet_plus(6, 6).unwrap(),
            LetterboxSpec::new(
                6,
                6,
                PixelLayout::Hwc,
                [10.0, 20.0, 30.0],
                [2.0, 4.0, 5.0],
                114.0,
            )
            .unwrap(),
        ];
        // Square (0 padding), landscape (symmetric & asymmetric top/bottom), portrait (left/right).
        let shapes = [(6_u32, 6_u32), (6, 3), (7, 3), (3, 6), (3, 7)];
        let mut pre = Preprocessor::new();
        let mut tensor = Vec::new();
        for (w, h) in shapes {
            let mut rgb = Vec::with_capacity(to_usize(w) * to_usize(h) * 3);
            for y in 0..h {
                for x in 0..w {
                    rgb.push(u8::try_from((x * 41 + y * 17 + 5) % 256).unwrap());
                    rgb.push(u8::try_from((x * 13 + y * 59 + 80) % 256).unwrap());
                    rgb.push(u8::try_from((x * 73 + y * 23 + 140) % 256).unwrap());
                }
            }
            let frame = RgbFrame::new(w, h, rgb).unwrap();
            for spec in &specs {
                // Pre-fill with a sentinel to catch any unwritten border or interior element.
                tensor.resize(spec.tensor_len(), 999.0);
                tensor.fill(999.0);
                let _ = pre.letterbox_into(&frame, spec, &mut tensor);
                let expected = letterbox_full_fill_reference(&frame, spec);
                assert_eq!(tensor.len(), expected.len(), "{w}x{h} {:?}", spec.layout());
                for (i, (a, e)) in tensor.iter().zip(&expected).enumerate() {
                    assert_eq!(
                        a.to_bits(),
                        e.to_bits(),
                        "{w}x{h} {:?} idx={i}: got {a}, want {e}",
                        spec.layout()
                    );
                }
            }
        }
    }

    #[test]
    fn decode_and_letterbox_round_trips_jpeg_and_unletterboxes_boxes() {
        let jpeg = solid_jpeg(64, 32, [255, 0, 128], SamplingFactor::F_2_2);
        let spec = LetterboxSpec::yolox(64, 64).unwrap();
        let mut pre = Preprocessor::new();
        let mut frame = RgbFrame::default();
        let mut tensor = Vec::new();
        let tf = pre
            .decode_and_letterbox(&jpeg, &spec, &mut frame, &mut tensor)
            .unwrap();
        assert!(
            pre.decode_and_letterbox(&[], &spec, &mut frame, &mut tensor)
                .is_err()
        );
        assert_eq!((tf.resized_width(), tf.resized_height()), (64, 32));
        assert_eq!((tf.pad_x(), tf.pad_y()), (0, 16));

        // Full active region in target pixels maps cleanly to (0.0, 0.0)..(1.0, 1.0).
        let full = tf.to_normalized_box(0.0, 16.0, 64.0, 48.0).unwrap();
        assert_eq!(full, NormalizedBox::new(0.0, 0.0, 1.0, 1.0).unwrap());

        // Box overhanging padding clamps into [0.0, 1.0].
        let clamped = tf.to_normalized_box(-10.0, 0.0, 32.0, 32.0).unwrap();
        assert_eq!(clamped, NormalizedBox::new(0.0, 0.0, 0.5, 0.5).unwrap());

        // Box completely inside top padding collapses to empty and errors.
        assert!(tf.to_normalized_box(0.0, 0.0, 64.0, 10.0).is_err());
        // Non-finite input errors.
        assert!(tf.to_normalized_box(f32::NAN, 16.0, 32.0, 32.0).is_err());
        assert!(
            tf.to_normalized_box(0.0, f32::INFINITY, 32.0, 32.0)
                .is_err()
        );
        assert!(tf.to_normalized_box(0.0, 16.0, f32::NAN, 32.0).is_err());
        assert!(
            tf.to_normalized_box(0.0, 16.0, 32.0, f32::NEG_INFINITY)
                .is_err()
        );
    }

    #[test]
    fn nms_is_class_wise_deterministic_and_handles_edge_cases() {
        let b1 = NormalizedBox::new(0.1, 0.1, 0.5, 0.5).unwrap();
        let b2 = NormalizedBox::new(0.12, 0.12, 0.52, 0.52).unwrap(); // high overlap with b1
        let b3 = NormalizedBox::new(0.6, 0.6, 0.9, 0.9).unwrap(); // disjoint

        let p_hi = Detection::new(ObjectClass::Person, 0.90, b1).unwrap();
        let p_lo = Detection::new(ObjectClass::Person, 0.80, b2).unwrap();
        let v_same_box = Detection::new(ObjectClass::Vehicle, 0.85, b1).unwrap();
        let p_disjoint = Detection::new(ObjectClass::Person, 0.70, b3).unwrap();

        // Empty / zero max_detections edge cases.
        assert_eq!(nms(vec![], 0.5, 10), []);
        assert_eq!(nms(vec![p_hi], 0.5, 0), []);

        // Overlapping same-class suppressed, different-class preserved, disjoint preserved.
        let kept = nms(vec![p_disjoint, p_lo, v_same_box, p_hi], 0.5, 10);
        assert_eq!(kept, vec![p_hi, v_same_box, p_disjoint]);

        // `max_detections` caps output after sorting.
        let capped = nms(vec![p_disjoint, v_same_box, p_hi], 0.5, 2);
        assert_eq!(capped, vec![p_hi, v_same_box]);

        // Deterministic tie-breaking on equal confidence across class and coordinates.
        let t1 = Detection::new(
            ObjectClass::Person,
            0.75,
            NormalizedBox::new(0.1, 0.1, 0.2, 0.2).unwrap(),
        )
        .unwrap();
        let t2 = Detection::new(
            ObjectClass::Person,
            0.75,
            NormalizedBox::new(0.1, 0.1, 0.2, 0.25).unwrap(),
        )
        .unwrap();
        let t3 = Detection::new(
            ObjectClass::Person,
            0.75,
            NormalizedBox::new(0.1, 0.1, 0.25, 0.2).unwrap(),
        )
        .unwrap();
        let t4 = Detection::new(
            ObjectClass::Person,
            0.75,
            NormalizedBox::new(0.1, 0.15, 0.2, 0.2).unwrap(),
        )
        .unwrap();
        let t5 = Detection::new(
            ObjectClass::Person,
            0.75,
            NormalizedBox::new(0.15, 0.1, 0.2, 0.2).unwrap(),
        )
        .unwrap();
        let tv = Detection::new(
            ObjectClass::Vehicle,
            0.75,
            NormalizedBox::new(0.1, 0.1, 0.2, 0.2).unwrap(),
        )
        .unwrap();
        let forward = nms(vec![t1, t2, t3, t4, t5, tv], 1.5, 10);
        let reversed = nms(vec![tv, t5, t4, t3, t2, t1], 1.5, 10);
        assert_eq!(forward, reversed);
        assert_eq!(forward, vec![t1, t2, t3, t4, t5, tv]);

        // NaN threshold suppresses any overlapping same-class box (treated as 0.0) while keeping
        // disjoint boxes.
        let nan_kept = nms(vec![p_hi, p_lo, p_disjoint], f32::NAN, 10);
        assert_eq!(nan_kept, vec![p_hi, p_disjoint]);
    }

    fn assert_rgb_close(actual: &[u8], expected: [u8; 3], tol: u8, what: &str) {
        assert_eq!(actual.len(), 3, "{what}");
        for (a, e) in actual.iter().zip(expected) {
            assert!(
                a.abs_diff(e) <= tol,
                "{what}: got {actual:?}, want {expected:?}"
            );
        }
    }

    #[test]
    fn decode_frame_into_converts_jpeg_yuyv_and_nv12_accurately() {
        let mut pre = Preprocessor::new();
        let mut rgb = RgbFrame::default();

        // 1. JPEG dispatch
        let jpeg = solid_jpeg(16, 16, [220, 90, 30], SamplingFactor::F_2_2);
        let p_jpeg = FramePayload::jpeg(Arc::from(jpeg), 16, 16).unwrap();
        pre.decode_frame_into(&p_jpeg, &mut rgb).unwrap();
        assert_eq!((rgb.width(), rgb.height()), (16, 16));
        assert_rgb_close(&rgb.data()[0..3], [220, 90, 30], 3, "jpeg");

        // 2. YUYV Full-range primary colors: black, white, red, green, blue, gray (4x3 odd height).
        // Full BT.601 YCbCr: black=(0,128,128), white=(255,128,128), red=(76,85,255),
        // green=(150,44,21), blue=(29,255,107), gray=(128,128,128).
        let yuyv_full = vec![
            0, 128, 255, 128, 76, 85, 76, 255, // row 0: black, white, red, red
            150, 44, 150, 21, 29, 255, 29, 107, // row 1: green, green, blue, blue
            128, 128, 128, 128, 0, 128, 255, 128, // row 2: gray, gray, black, white
        ];
        let p_yuyv_full = FramePayload::yuyv(Arc::from(yuyv_full), 4, 3, ColorRange::Full).unwrap();
        pre.decode_frame_into(&p_yuyv_full, &mut rgb).unwrap();
        assert_eq!((rgb.width(), rgb.height()), (4, 3));
        assert_rgb_close(&rgb.data()[0..3], [0, 0, 0], 0, "yuyv full black");
        assert_rgb_close(&rgb.data()[3..6], [255, 255, 255], 0, "yuyv full white");
        assert_rgb_close(&rgb.data()[6..9], [255, 0, 0], 1, "yuyv full red");
        assert_rgb_close(&rgb.data()[12..15], [0, 255, 0], 1, "yuyv full green");
        assert_rgb_close(&rgb.data()[18..21], [0, 0, 255], 1, "yuyv full blue");
        assert_rgb_close(&rgb.data()[24..27], [128, 128, 128], 0, "yuyv full gray");

        // 3. YUYV Limited-range (black=16, white=235, red=(81,90,240), green=(145,54,34),
        // blue=(41,240,110), gray=(126,128,128)).
        let yuyv_lim = vec![
            16, 128, 235, 128, 81, 90, 81, 240, // row 0: black, white, red, red
            145, 54, 145, 34, 41, 240, 41, 110, // row 1: green, green, blue, blue
        ];
        let p_yuyv_lim =
            FramePayload::yuyv(Arc::from(yuyv_lim), 4, 2, ColorRange::Limited).unwrap();
        pre.decode_frame_into(&p_yuyv_lim, &mut rgb).unwrap();
        assert_rgb_close(&rgb.data()[0..3], [0, 0, 0], 0, "yuyv lim black");
        assert_rgb_close(&rgb.data()[3..6], [255, 255, 255], 0, "yuyv lim white");
        assert_rgb_close(&rgb.data()[6..9], [255, 0, 0], 1, "yuyv lim red");
        assert_rgb_close(&rgb.data()[12..15], [0, 255, 0], 1, "yuyv lim green");
        assert_rgb_close(&rgb.data()[18..21], [0, 0, 255], 1, "yuyv lim blue");

        // 4. NV12 Full & Limited (4x2: left 2x2 block red, right 2x2 block blue).
        let nv12_full = vec![
            76, 76, 29, 29, // Y row 0
            76, 76, 29, 29, // Y row 1
            85, 255, 255, 107, // UV row 0: red, blue
        ];
        let p_nv12_full = FramePayload::nv12(Arc::from(nv12_full), 4, 2, ColorRange::Full).unwrap();
        pre.decode_frame_into(&p_nv12_full, &mut rgb).unwrap();
        assert_rgb_close(&rgb.data()[0..3], [255, 0, 0], 1, "nv12 full red");
        assert_rgb_close(&rgb.data()[6..9], [0, 0, 255], 1, "nv12 full blue");
        assert_rgb_close(&rgb.data()[18..21], [0, 0, 255], 1, "nv12 full bottom blue");

        let nv12_lim = vec![
            81, 81, 145, 145, // Y row 0
            81, 81, 145, 145, // Y row 1
            90, 240, 54, 34, // UV row 0: red, green
        ];
        let p_nv12_lim =
            FramePayload::nv12(Arc::from(nv12_lim), 4, 2, ColorRange::Limited).unwrap();
        pre.decode_frame_into(&p_nv12_lim, &mut rgb).unwrap();
        assert_rgb_close(&rgb.data()[0..3], [255, 0, 0], 1, "nv12 lim red");
        assert_rgb_close(&rgb.data()[6..9], [0, 255, 0], 1, "nv12 lim green");
    }

    #[test]
    fn x_lut_caches_matching_key_and_recomputes_on_dimension_change() {
        let mut pre = Preprocessor::new();
        assert_eq!(pre.x_lut_key, (0, 0));
        let mut tensor = Vec::new();
        let spec4 = LetterboxSpec::yolox(4, 4).unwrap();
        let spec8 = LetterboxSpec::yolox(8, 8).unwrap();

        let f4x2 = RgbFrame::new(4, 2, [10, 20, 30].repeat(8)).unwrap();
        let _ = pre.letterbox_into(&f4x2, &spec4, &mut tensor);
        assert_eq!(pre.x_lut_key, (4, 4));
        assert_eq!(pre.x_lut.len(), 4);

        // Overwrite slot 0 with a sentinel: matching `(src_width, resized_width)` must skip refill,
        // even when `frame.height()` changes.
        let lut_ptr = pre.x_lut.as_ptr();
        pre.x_lut[0] = HorizCoord { lo: 99, w_hi: 99 };
        let f4x3 = RgbFrame::new(4, 3, [40, 50, 60].repeat(12)).unwrap();
        let _ = pre.letterbox_into(&f4x3, &spec4, &mut tensor);
        assert_eq!(pre.x_lut_key, (4, 4));
        assert_eq!(pre.x_lut.as_ptr(), lut_ptr);
        assert_eq!((pre.x_lut[0].lo, pre.x_lut[0].w_hi), (99, 99));

        // Changing `src_width` recomputes `x_lut` and matches the uncached reference bit-for-bit.
        let mut rgb6x2 = Vec::with_capacity(6 * 2 * 3);
        for i in 0_u8..12 {
            rgb6x2.extend_from_slice(&[i * 19, i * 11 + 5, 250 - i * 13]);
        }
        let f6x2 = RgbFrame::new(6, 2, rgb6x2).unwrap();
        let _ = pre.letterbox_into(&f6x2, &spec4, &mut tensor);
        assert_eq!(pre.x_lut_key, (6, 4));
        assert_ne!((pre.x_lut[0].lo, pre.x_lut[0].w_hi), (99, 99));
        let expected_6_4 = letterbox_full_fill_reference(&f6x2, &spec4);
        assert_eq!(
            tensor.iter().copied().map(f32::to_bits).collect::<Vec<_>>(),
            expected_6_4
                .into_iter()
                .map(f32::to_bits)
                .collect::<Vec<_>>()
        );

        // Changing `resized_width` recomputes `x_lut` and matches the reference bit-for-bit.
        let _ = pre.letterbox_into(&f6x2, &spec8, &mut tensor);
        assert_eq!(pre.x_lut_key, (6, 8));
        assert_eq!(pre.x_lut.len(), 8);
        let expected_6_8 = letterbox_full_fill_reference(&f6x2, &spec8);
        assert_eq!(
            tensor.iter().copied().map(f32::to_bits).collect::<Vec<_>>(),
            expected_6_8
                .into_iter()
                .map(f32::to_bits)
                .collect::<Vec<_>>()
        );
    }

    fn ref_yuv_to_rgb(luma: u8, cb: u8, cr: u8, range: ColorRange) -> [u8; 3] {
        let blue_delta = i32::from(cb) - 128;
        let red_delta = i32::from(cr) - 128;
        let (y_term, r_off, g_off, b_off) = match range {
            ColorRange::Full => (
                i32::from(luma) << 16,
                91_881 * red_delta + 32_768,
                -22_554 * blue_delta - 46_802 * red_delta + 32_768,
                116_130 * blue_delta + 32_768,
            ),
            ColorRange::Limited => (
                76_309 * (i32::from(luma) - 16),
                104_597 * red_delta + 32_768,
                -25_675 * blue_delta - 53_279 * red_delta + 32_768,
                132_201 * blue_delta + 32_768,
            ),
        };
        [
            u8::try_from(((y_term + r_off) >> 16).clamp(0, 255)).unwrap(),
            u8::try_from(((y_term + g_off) >> 16).clamp(0, 255)).unwrap(),
            u8::try_from(((y_term + b_off) >> 16).clamp(0, 255)).unwrap(),
        ]
    }

    #[test]
    fn raw_rgb_converters_are_bit_exact_for_full_and_limited_ranges() {
        let (width, height) = (16_usize, 16_usize);
        let mut yuyv = Vec::with_capacity(width * height * 2);
        let mut ref_yuyv_full = Vec::with_capacity(width * height * 3);
        let mut ref_yuyv_lim = Vec::with_capacity(width * height * 3);
        for pair_idx in 0..(width * height / 2) {
            let y0 = u8::try_from((pair_idx * 2) % 256).unwrap();
            let y1 = u8::try_from((pair_idx * 2 + 1) % 256).unwrap();
            let cb = u8::try_from((pair_idx * 37) % 256).unwrap();
            let cr = u8::try_from((pair_idx * 73 + 19) % 256).unwrap();
            yuyv.extend_from_slice(&[y0, cb, y1, cr]);
            ref_yuyv_full.extend_from_slice(&ref_yuv_to_rgb(y0, cb, cr, ColorRange::Full));
            ref_yuyv_full.extend_from_slice(&ref_yuv_to_rgb(y1, cb, cr, ColorRange::Full));
            ref_yuyv_lim.extend_from_slice(&ref_yuv_to_rgb(y0, cb, cr, ColorRange::Limited));
            ref_yuyv_lim.extend_from_slice(&ref_yuv_to_rgb(y1, cb, cr, ColorRange::Limited));
        }

        let mut nv12 = Vec::with_capacity(width * height * 3 / 2);
        for px_idx in 0..(width * height) {
            nv12.push(u8::try_from(px_idx).unwrap());
        }
        for pair_idx in 0..(width * height / 4) {
            let cb = u8::try_from((pair_idx * 53 + 7) % 256).unwrap();
            let cr = u8::try_from((pair_idx * 97 + 211) % 256).unwrap();
            nv12.extend_from_slice(&[cb, cr]);
        }
        let mut ref_nv12_full = vec![0_u8; width * height * 3];
        let mut ref_nv12_lim = vec![0_u8; width * height * 3];
        for row in 0..height {
            for col in 0..width {
                let idx = row * width + col;
                let luma = nv12[idx];
                let uv_idx = width * height + (row / 2) * width + (col / 2) * 2;
                let (cb, cr) = (nv12[uv_idx], nv12[uv_idx + 1]);
                let base = idx * 3;
                ref_nv12_full[base..base + 3].copy_from_slice(&ref_yuv_to_rgb(
                    luma,
                    cb,
                    cr,
                    ColorRange::Full,
                ));
                ref_nv12_lim[base..base + 3].copy_from_slice(&ref_yuv_to_rgb(
                    luma,
                    cb,
                    cr,
                    ColorRange::Limited,
                ));
            }
        }

        let grey: Vec<u8> = (0_u8..=u8::MAX).collect();
        let y16: Vec<u8> = grey
            .iter()
            .flat_map(|&hi| [hi.wrapping_mul(17), hi])
            .collect();
        let ref_mono_full: Vec<u8> = grey.iter().flat_map(|&luma| [luma, luma, luma]).collect();
        let ref_mono_lim: Vec<u8> = grey
            .iter()
            .flat_map(|&luma| {
                let mapped = full_luma(luma);
                [mapped, mapped, mapped]
            })
            .collect();

        let mut dst = vec![0_u8; width * height * 3];
        for (range, want_yuyv, want_nv12, want_mono) in [
            (
                ColorRange::Full,
                &ref_yuyv_full,
                &ref_nv12_full,
                &ref_mono_full,
            ),
            (
                ColorRange::Limited,
                &ref_yuyv_lim,
                &ref_nv12_lim,
                &ref_mono_lim,
            ),
        ] {
            yuyv_to_rgb(&yuyv, range, &mut dst);
            assert_eq!(&dst, want_yuyv, "yuyv {range:?}");
            nv12_to_rgb(&nv12, 16, 16, range, &mut dst);
            assert_eq!(&dst, want_nv12, "nv12 {range:?}");
            grey8_to_rgb(&grey, range, &mut dst);
            assert_eq!(&dst, want_mono, "grey8 {range:?}");
            y16_to_rgb(&y16, range, &mut dst);
            assert_eq!(&dst, want_mono, "y16 {range:?}");
        }
    }

    #[test]
    fn decode_frame_into_handles_monochrome_caps_and_errors() {
        let mut pre = Preprocessor::new();
        let mut rgb = RgbFrame::default();

        // Grey8 Full (Brio 340x340 IR) & Limited.
        let mut ir = vec![0_u8; 340 * 340];
        ir[0] = 0;
        ir[1] = 128;
        ir[2] = 255;
        let p_ir = FramePayload::grey8(Arc::from(ir), 340, 340, ColorRange::Full).unwrap();
        pre.decode_frame_into(&p_ir, &mut rgb).unwrap();
        assert_eq!((rgb.width(), rgb.height()), (340, 340));
        assert_eq!(&rgb.data()[0..9], &[0, 0, 0, 128, 128, 128, 255, 255, 255]);

        let p_grey_lim =
            FramePayload::grey8(Arc::from([16, 126, 235, 16]), 2, 2, ColorRange::Limited).unwrap();
        pre.decode_frame_into(&p_grey_lim, &mut rgb).unwrap();
        assert_eq!(&rgb.data()[0..9], &[0, 0, 0, 128, 128, 128, 255, 255, 255]);

        // 6. Y16 Full & Limited (MSB extraction).
        let y16_bytes: Vec<u8> = [0x00FF_u16, 0x8012, 0xFF00, 0x10AA]
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect();
        let p_y16_full = FramePayload::y16(Arc::from(y16_bytes), 2, 2, ColorRange::Full).unwrap();
        pre.decode_frame_into(&p_y16_full, &mut rgb).unwrap();
        assert_eq!(
            &rgb.data()[0..12],
            &[0, 0, 0, 128, 128, 128, 255, 255, 255, 16, 16, 16]
        );

        let y16_lim_bytes: Vec<u8> = [0x10FF_u16, 0x7E00, 0xEB55, 0x1000]
            .into_iter()
            .flat_map(u16::to_le_bytes)
            .collect();
        let p_y16_lim =
            FramePayload::y16(Arc::from(y16_lim_bytes), 2, 2, ColorRange::Limited).unwrap();
        pre.decode_frame_into(&p_y16_lim, &mut rgb).unwrap();
        assert_eq!(&rgb.data()[0..9], &[0, 0, 0, 128, 128, 128, 255, 255, 255]);

        // 7. Pixel cap and invalid raw payload errors leave `rgb` unchanged.
        let before = rgb.clone();
        let mut tight = Preprocessor::with_limits(3, DEFAULT_MAX_JPEG_BYTES);
        let cap_err = tight.decode_frame_into(&p_grey_lim, &mut rgb).unwrap_err();
        assert_eq!(
            cap_err,
            PreprocessError::ImageTooLarge {
                width: 2,
                height: 2,
                max_pixels: 3
            }
        );
        assert!(cap_err.to_string().contains("2x2"));

        for bad in [
            FramePayload::Yuyv {
                bytes: Arc::from([0_u8; 2]),
                width: 2,
                height: 2,
                range: ColorRange::Limited,
            },
            FramePayload::Nv12 {
                bytes: Arc::from([0_u8; 2]),
                width: 2,
                height: 2,
                range: ColorRange::Full,
            },
            FramePayload::Grey8 {
                bytes: Arc::from([0_u8; 2]),
                width: 2,
                height: 2,
                range: ColorRange::Full,
            },
            FramePayload::Y16 {
                bytes: Arc::from([0_u8; 2]),
                width: 2,
                height: 2,
                range: ColorRange::Limited,
            },
        ] {
            let err = pre.decode_frame_into(&bad, &mut rgb).unwrap_err();
            assert!(matches!(
                err,
                PreprocessError::Payload(FrameError::ByteLengthMismatch { .. })
            ));
            assert!(err.to_string().contains("pixel buffer length"));
        }
        assert_eq!(rgb, before);
    }

    proptest! {
        #[test]
        fn decode_jpeg_never_panics_on_arbitrary_bytes(
            data in proptest::collection::vec(any::<u8>(), 0..2048),
        ) {
            let mut pre = Preprocessor::new();
            let mut frame = RgbFrame::default();
            let _ = pre.decode_jpeg_into(&data, &mut frame);
        }

        #[test]
        fn decode_frame_into_never_panics_on_arbitrary_payloads(
            data in proptest::collection::vec(any::<u8>(), 0..512),
            width in any::<u32>(),
            height in any::<u32>(),
            full in any::<bool>(),
        ) {
            let range = if full { ColorRange::Full } else { ColorRange::Limited };
            let bytes: Arc<[u8]> = Arc::from(data);
            let mut pre = Preprocessor::new();
            let mut frame = RgbFrame::default();
            for payload in [
                FramePayload::Jpeg { bytes: Arc::clone(&bytes), width, height },
                FramePayload::Yuyv { bytes: Arc::clone(&bytes), width, height, range },
                FramePayload::Nv12 { bytes: Arc::clone(&bytes), width, height, range },
                FramePayload::Grey8 { bytes: Arc::clone(&bytes), width, height, range },
                FramePayload::Y16 { bytes, width, height, range },
            ] {
                let _ = pre.decode_frame_into(&payload, &mut frame);
            }
        }

        #[test]
        fn decode_frame_into_never_panics_on_valid_raw_frames(
            half_w in 1_u32..=16,
            half_h in 1_u32..=16,
            seed in any::<u8>(),
            full in any::<bool>(),
        ) {
            let range = if full { ColorRange::Full } else { ColorRange::Limited };
            let w = half_w * 2;
            let h = half_h * 2;
            let mut pre = Preprocessor::new();
            let mut frame = RgbFrame::default();
            for payload in [
                FramePayload::yuyv(Arc::from(vec![seed; (w * h * 2) as usize]), w, h, range).unwrap(),
                FramePayload::nv12(Arc::from(vec![seed; (w * h * 3 / 2) as usize]), w, h, range).unwrap(),
                FramePayload::grey8(Arc::from(vec![seed; (w * h) as usize]), w, h, range).unwrap(),
                FramePayload::y16(Arc::from(vec![seed; (w * h * 2) as usize]), w, h, range).unwrap(),
            ] {
                prop_assert!(pre.decode_frame_into(&payload, &mut frame).is_ok());
                prop_assert_eq!((frame.width(), frame.height()), (w, h));
            }
        }

        #[test]
        fn decode_jpeg_never_panics_on_mutated_valid_jpeg(
            flips in proptest::collection::vec((0..64_usize, any::<u8>()), 0..16),
            cut in 0..=2048_usize,
        ) {
            let mut data = solid_jpeg(16, 16, [120, 80, 40], SamplingFactor::F_2_2);
            let len = data.len();
            for (idx, val) in flips {
                if idx < len {
                    data[idx] = val;
                }
            }
            data.truncate(cut.min(len));
            let mut pre = Preprocessor::new();
            let mut frame = RgbFrame::default();
            let _ = pre.decode_jpeg_into(&data, &mut frame);
        }
    }
}
