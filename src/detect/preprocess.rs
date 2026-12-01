//! JPEG-to-RGB decoding, letterbox tensor packing, coordinate un-letterboxing, and class-wise
//! Non-Maximum Suppression (NMS).
//!
//! [`Preprocessor`] keeps reusable scratch buffers so steady-state preprocessing performs zero
//! per-frame heap growth once warm (note `zune-jpeg` still allocates its internal per-image
//! decoder state on each decode, matching [`crate::media::JpegDecoder`]).
//!
//! [`LetterboxSpec`] supports both `NanoDet-Plus` BGR `ImageNet` normalization and `YOLOX`
//! unnormalized BGR `0.0..=255.0` inputs in either [`PixelLayout::Chw`] or [`PixelLayout::Hwc`]
//! memory order.
//!
//! References:
//! - ITU-T T.81 / ISO 10918-1 (JPEG)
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

/// Fractional precision bits for fixed-point bilinear resampling (`1024` steps per pixel).
const FP_SHIFT: u32 = 10;
const FP_ONE: u32 = 1 << FP_SHIFT;
const FP_HALF: u64 = 1 << (FP_SHIFT - 1);
/// Scale factor from 8-bit fixed-point channels (`0..=65280`) back to `[0.0, 255.0]`.
const INV_SUBPIXEL_SCALE: f32 = 1.0 / 256.0;

/// Errors returned while configuring or running preprocessing.
#[derive(Debug, Clone, PartialEq, Error)]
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
    /// Decoded JPEG dimensions exceed the configured pixel cap.
    #[error("JPEG of '{width}x{height}' exceeds the limit of '{max_pixels}' pixels")]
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
    /// any `mean_bgr` is non-finite, any `std_bgr` is non-finite or `<= 0.0`, or `pad_value` is
    /// outside `0.0..=255.0`.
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
        let valid_norm = mean_bgr.iter().all(|v| v.is_finite())
            && std_bgr
                .iter()
                .all(|v| v.is_finite() && *v > 0.0 && (1.0 / *v).is_finite())
            && (0.0..=255.0).contains(&pad_value);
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

/// Precomputed 1-D fixed-point bilinear interpolation sample.
#[derive(Debug, Clone, Copy)]
struct SampleCoord {
    lo: usize,
    hi: usize,
    w_lo: u32,
    w_hi: u32,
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
    x_lut: Vec<SampleCoord>,
    max_pixels: u64,
    max_jpeg_bytes: usize,
}

impl fmt::Debug for Preprocessor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Preprocessor")
            .field("jpeg_scratch_bytes", &self.jpeg_scratch.len())
            .field("x_lut_len", &self.x_lut.len())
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

        self.x_lut.clear();
        for dx in 0..transform.resized_width {
            self.x_lut
                .push(sample_coord(dx, transform.resized_width, frame.width()));
        }

        let mean = spec.mean_bgr;
        let inv_std = spec.inv_std_bgr();
        let pad_bgr = spec.normalized_pad_bgr();
        let src_pixels = frame.data().as_chunks::<3>().0;
        let src_w = to_usize(frame.width());
        let target_w = to_usize(spec.target_width);
        let target_h = to_usize(spec.target_height);
        let pad_x = to_usize(transform.pad_x);
        let pad_y = to_usize(transform.pad_y);
        let resized_h = to_usize(transform.resized_height);

        match spec.layout {
            PixelLayout::Chw => {
                let plane_size = target_w * target_h;
                let (b_plane, rest) = out.split_at_mut(plane_size);
                let (g_plane, r_plane) = rest.split_at_mut(plane_size);
                b_plane.fill(pad_bgr[0]);
                g_plane.fill(pad_bgr[1]);
                r_plane.fill(pad_bgr[2]);
                for (dy, ((b_row, g_row), r_row)) in b_plane
                    .chunks_exact_mut(target_w)
                    .zip(g_plane.chunks_exact_mut(target_w))
                    .zip(r_plane.chunks_exact_mut(target_w))
                    .skip(pad_y)
                    .take(resized_h)
                    .enumerate()
                {
                    let yc = sample_coord(
                        u32::try_from(dy).unwrap_or(u32::MAX),
                        transform.resized_height,
                        frame.height(),
                    );
                    let row0 = src_row(src_pixels, src_w, yc.lo);
                    let row1 = src_row(src_pixels, src_w, yc.hi);
                    for (((db, dg), dr), xc) in b_row
                        .iter_mut()
                        .zip(g_row.iter_mut())
                        .zip(r_row.iter_mut())
                        .skip(pad_x)
                        .zip(&self.x_lut)
                    {
                        let [b, g, r] = sample_bgr_normalized(row0, row1, *xc, yc, mean, inv_std);
                        *db = b;
                        *dg = g;
                        *dr = r;
                    }
                }
            }
            PixelLayout::Hwc => {
                let dst_pixels = out.as_chunks_mut::<3>().0;
                dst_pixels.fill(pad_bgr);
                for (dy, dst_row) in dst_pixels
                    .chunks_exact_mut(target_w)
                    .skip(pad_y)
                    .take(resized_h)
                    .enumerate()
                {
                    let yc = sample_coord(
                        u32::try_from(dy).unwrap_or(u32::MAX),
                        transform.resized_height,
                        frame.height(),
                    );
                    let row0 = src_row(src_pixels, src_w, yc.lo);
                    let row1 = src_row(src_pixels, src_w, yc.hi);
                    for (dst_px, xc) in dst_row.iter_mut().skip(pad_x).zip(&self.x_lut) {
                        *dst_px = sample_bgr_normalized(row0, row1, *xc, yc, mean, inv_std);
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

fn src_row(pixels: &[[u8; 3]], row_width: usize, row: usize) -> &[[u8; 3]] {
    let start = row * row_width;
    pixels.get(start..start + row_width).unwrap_or(&[])
}

/// Compute center-aligned 1-D fixed-point bilinear sample coordinates (`align_corners = false`).
fn sample_coord(dst_i: u32, resized_len: u32, src_len: u32) -> SampleCoord {
    let scaled =
        ((2 * u64::from(dst_i) + 1) * u64::from(src_len) * FP_HALF) / u64::from(resized_len);
    let max_pos = u64::from(src_len - 1) << FP_SHIFT;
    let pos = scaled.saturating_sub(FP_HALF).min(max_pos);
    let lo_u32 = u32::try_from(pos >> FP_SHIFT).unwrap_or(src_len - 1);
    let hi_u32 = (lo_u32 + 1).min(src_len - 1);
    let w_hi = u32::try_from(pos & u64::from(FP_ONE - 1)).unwrap_or(0);
    let w_lo = FP_ONE - w_hi;
    SampleCoord {
        lo: to_usize(lo_u32),
        hi: to_usize(hi_u32),
        w_lo,
        w_hi,
    }
}

/// Bilinearly interpolate an RGB pixel from `row0`/`row1` and emit normalized `[B, G, R]`.
fn sample_bgr_normalized(
    row0: &[[u8; 3]], row1: &[[u8; 3]], xc: SampleCoord, yc: SampleCoord, mean_bgr: [f32; 3],
    inv_std_bgr: [f32; 3],
) -> [f32; 3] {
    let [r00, g00, b00] = row0.get(xc.lo).copied().unwrap_or([0, 0, 0]);
    let [r01, g01, b01] = row0.get(xc.hi).copied().unwrap_or([0, 0, 0]);
    let [r10, g10, b10] = row1.get(xc.lo).copied().unwrap_or([0, 0, 0]);
    let [r11, g11, b11] = row1.get(xc.hi).copied().unwrap_or([0, 0, 0]);
    let w00 = yc.w_lo * xc.w_lo;
    let w01 = yc.w_lo * xc.w_hi;
    let w10 = yc.w_hi * xc.w_lo;
    let w11 = yc.w_hi * xc.w_hi;

    let blend = |c00: u8, c01: u8, c10: u8, c11: u8| -> f32 {
        let sum = u32::from(c00) * w00
            + u32::from(c01) * w01
            + u32::from(c10) * w10
            + u32::from(c11) * w11;
        // `sum <= 255 * 1_048_576`; shifting by 12 keeps 8 fractional bits inside `u16`.
        let q8 = u16::try_from((sum + (1 << 11)) >> 12).unwrap_or(u16::MAX);
        f32::from(q8) * INV_SUBPIXEL_SCALE
    };

    let b = (blend(b00, b01, b10, b11) - mean_bgr[0]) * inv_std_bgr[0];
    let g = (blend(g00, g01, g10, g11) - mean_bgr[1]) * inv_std_bgr[1];
    let r = (blend(r00, r01, r10, r11) - mean_bgr[2]) * inv_std_bgr[2];
    [b, g, r]
}

#[cfg(test)]
mod tests {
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
        assert!((tensor[0] - expected_pad_b).abs() < 1e-4);
        assert!((tensor[1] - expected_img_b).abs() < 1e-4);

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
