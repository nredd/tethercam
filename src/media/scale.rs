//! Aspect-ratio-preserving pure-Rust [`I420Frame`] bilinear downscaler and baseline 4:2:0 JPEG
//! re-encoder.
//!
//! Designed for downscaling full-resolution camera stills (e.g. `6000x4000` -> `1616x1080`) into
//! 8-pixel-aligned dimensions suitable for both H.264 macroblocks and RFC 2435 JPEG packetization
//! (`<= 2040`, `% 8 == 0`), while passing already-fitting aligned frames (e.g. `1024x680`) through
//! with a plain row copy.
//!
//! References:
//! - [FourCC `I420`](https://fourcc.org/pixel-format/yuv-i420/), planar YUV 4:2:0
//! - [RTP payload for JPEG, RFC 2435](https://www.rfc-editor.org/rfc/rfc2435)
//! - ITU-T T.81 / ISO 10918-1 (JPEG) and JFIF 1.02

use jpeg_encoder::{Encoder as JpegEncoder, ImageBuffer, JfifWrite, JpegColorType, SamplingFactor};

use super::frame::{FrameError, I420Frame, MAX_DIMENSION};
use super::jpeg::JpegError;

/// Maximum pixel count accepted when decoding or validating full-resolution still JPEGs (`100 MP`).
pub(crate) const STILL_MAX_PIXELS: u64 = 100_000_000;

/// Fractional precision bits for fixed-point bilinear resampling (`1024` steps per pixel).
pub(crate) const FP_SHIFT: u32 = 10;
const FP_ONE: u16 = 1 << FP_SHIFT;
const FP_HALF: u64 = 1 << (FP_SHIFT - 1);
const ROUND_2D: i32 = 1 << (FP_SHIFT * 2 - 1);
const SHIFT_2D: u32 = FP_SHIFT * 2;
/// Maximum output width served by the stack-allocated horizontal LUT in [`scale_i420`].
const STACK_LUT_LEN: usize = 2048;

/// Minimum supported `max_w` / `max_h` bound (smallest positive multiple of `8`).
pub const MIN_SCALE_BOUND: u32 = 8;

/// Compute the 8-pixel-aligned output dimensions for scaling `(src_w, src_h)` to fit within
/// `(max_w, max_h)` while preserving aspect ratio.
///
/// - When the source already fits within `max_w x max_h` and both axes are multiples of `8`,
///   returns `(src_w, src_h)` unchanged.
/// - Otherwise scales down to fit the 8-pixel-aligned bounding box `(max_w & !7, max_h & !7)`,
///   aligns both output axes down to multiples of `8`, and clamps each axis to `>= 8`.
///
/// # Errors
/// [`FrameError::InvalidDimensions`] when `src_w` or `src_h` is outside `1..=MAX_DIMENSION`, or
/// when `max_w` or `max_h` is outside `8..=MAX_DIMENSION`.
pub fn scaled_dimensions(
    src_w: u32, src_h: u32, max_w: u32, max_h: u32,
) -> Result<(u32, u32), FrameError> {
    if !(1..=MAX_DIMENSION).contains(&src_w) || !(1..=MAX_DIMENSION).contains(&src_h) {
        return Err(FrameError::InvalidDimensions {
            width: src_w,
            height: src_h,
        });
    }
    if !(MIN_SCALE_BOUND..=MAX_DIMENSION).contains(&max_w)
        || !(MIN_SCALE_BOUND..=MAX_DIMENSION).contains(&max_h)
    {
        return Err(FrameError::InvalidDimensions {
            width: max_w,
            height: max_h,
        });
    }
    let bound_w = max_w & !7;
    let bound_h = max_h & !7;
    if src_w <= bound_w && src_h <= bound_h {
        let out_w = (src_w & !7).clamp(MIN_SCALE_BOUND, bound_w);
        let out_h = (src_h & !7).clamp(MIN_SCALE_BOUND, bound_h);
        return Ok((out_w, out_h));
    }
    let lhs = u64::from(src_w) * u64::from(bound_h);
    let rhs = u64::from(src_h) * u64::from(bound_w);
    let (raw_w, raw_h) = if lhs >= rhs {
        let h = u32::try_from((u64::from(bound_w) * u64::from(src_h)) / u64::from(src_w))
            .unwrap_or(bound_h);
        (bound_w, h)
    } else {
        let w = u32::try_from((u64::from(bound_h) * u64::from(src_w)) / u64::from(src_h))
            .unwrap_or(bound_w);
        (w, bound_h)
    };
    let out_w = (raw_w & !7).clamp(MIN_SCALE_BOUND, bound_w);
    let out_h = (raw_h & !7).clamp(MIN_SCALE_BOUND, bound_h);
    Ok((out_w, out_h))
}

/// Scale `src` into `dst` so it fits within `max_w x max_h`, preserving aspect ratio and aligning
/// both output dimensions down to multiples of `8`.
///
/// Uses fixed-point integer bilinear interpolation on each I420 plane (`Y`, `Cb`, `Cr`). When
/// `src` already fits within `max_w x max_h` and is already aligned to multiples of `8`, performs
/// a direct row copy instead of resampling. `dst` is resized in place, reusing its existing
/// capacity when large enough.
///
/// # Errors
/// [`FrameError::InvalidDimensions`] when `max_w` or `max_h` is outside `8..=MAX_DIMENSION`.
pub fn scale_i420(
    src: &I420Frame, dst: &mut I420Frame, max_w: u32, max_h: u32,
) -> Result<(), FrameError> {
    let (out_w, out_h) = scaled_dimensions(src.width(), src.height(), max_w, max_h)?;
    dst.resize(out_w, out_h).map(|()| {
        let (dst_y, dst_u, dst_v) = dst.planes_mut();
        if src.width() == out_w && src.height() == out_h {
            copy_plane(
                src.y(),
                to_usize(src.stride_y()),
                to_usize(out_w),
                to_usize(out_h),
                dst_y,
            );
            let cw = to_usize(out_w / 2);
            let ch = to_usize(out_h / 2);
            let src_stride_c = to_usize(src.stride_c());
            copy_plane(src.u(), src_stride_c, cw, ch, dst_u);
            copy_plane(src.v(), src_stride_c, cw, ch, dst_v);
            return;
        }
        let out_w_usize = to_usize(out_w);
        let mut stack_lut = [HorizCoord::ZERO; STACK_LUT_LEN];
        let mut heap_lut = Vec::new();
        let x_lut: &mut [HorizCoord] = if let Some(buf) = stack_lut.get_mut(..out_w_usize) {
            buf
        } else {
            heap_lut.resize(out_w_usize, HorizCoord::ZERO);
            &mut heap_lut
        };
        fill_x_lut(x_lut, out_w, src.width());
        scale_plane(
            src.y(),
            src.width(),
            src.height(),
            src.stride_y(),
            dst_y,
            x_lut,
            out_h,
        );
        let src_chroma_width = src.chroma_width();
        let src_chroma_height = src.chroma_height();
        let dst_chroma_width = out_w / 2;
        let dst_chroma_height = out_h / 2;
        let c_lut = x_lut
            .get_mut(..to_usize(dst_chroma_width))
            .unwrap_or_default();
        fill_x_lut(c_lut, dst_chroma_width, src_chroma_width);
        scale_plane(
            src.u(),
            src_chroma_width,
            src_chroma_height,
            src.stride_c(),
            dst_u,
            c_lut,
            dst_chroma_height,
        );
        scale_plane(
            src.v(),
            src_chroma_width,
            src_chroma_height,
            src.stride_c(),
            dst_v,
            c_lut,
            dst_chroma_height,
        );
    })
}

/// Encode a limited-range [`I420Frame`] into a standard baseline `4:2:0` JFIF JPEG compatible
/// with RFC 2435 (when dimensions are `<= 2040` and multiples of `8`).
///
/// Clears and reuses `out`. `quality` must be in `1..=100`.
///
/// # Errors
/// [`JpegError::Malformed`] when `quality` is outside `1..=100` or encoding fails.
pub fn encode_i420_jpeg(
    frame: &I420Frame, quality: u8, out: &mut Vec<u8>,
) -> Result<(), JpegError> {
    out.clear();
    encode_i420_jpeg_to(frame, quality, out)
}

fn encode_i420_jpeg_to<W: JfifWrite>(
    frame: &I420Frame, quality: u8, out: W,
) -> Result<(), JpegError> {
    if !(1..=100).contains(&quality) {
        return Err(JpegError::Malformed(format!(
            "JPEG quality '{quality}' must be in 1..=100"
        )));
    }
    let mut encoder = JpegEncoder::new(out, quality);
    encoder.set_sampling_factor(SamplingFactor::F_2_2);
    encoder
        .encode_image(I420JpegBuffer(frame))
        .map_err(|e| JpegError::Malformed(e.to_string()))
}

struct I420JpegBuffer<'a>(&'a I420Frame);

impl ImageBuffer for I420JpegBuffer<'_> {
    fn get_jpeg_color_type(&self) -> JpegColorType {
        JpegColorType::Ycbcr
    }

    fn width(&self) -> u16 {
        u16::try_from(self.0.width()).unwrap_or(u16::MAX)
    }

    fn height(&self) -> u16 {
        u16::try_from(self.0.height()).unwrap_or(u16::MAX)
    }

    fn fill_buffers(&self, y: u16, buffers: &mut [Vec<u8>; 4]) {
        let row = u32::from(y);
        let width = to_usize(self.0.width());
        let [luma_buf, blue_buf, red_buf, _] = buffers;
        push_luma_row(luma_buf, self.0.y_row(row).unwrap_or(&[]));
        push_chroma_row(blue_buf, self.0.u_row(row / 2).unwrap_or(&[]), width);
        push_chroma_row(red_buf, self.0.v_row(row / 2).unwrap_or(&[]), width);
    }
}

fn push_luma_row(dst: &mut Vec<u8>, src: &[u8]) {
    let start = dst.len();
    dst.resize(start.saturating_add(src.len()), 0);
    let tail = dst.get_mut(start..).unwrap_or(&mut []);
    for (out, &v) in tail.iter_mut().zip(src) {
        *out = full_luma(v);
    }
}

fn push_chroma_row(dst: &mut Vec<u8>, src: &[u8], width: usize) {
    let start = dst.len();
    let out_len = src.len().saturating_mul(2).min(width);
    dst.resize(start.saturating_add(out_len), 0);
    let tail = dst.get_mut(start..).unwrap_or(&mut []);
    let (pairs, rem) = tail.as_chunks_mut::<2>();
    let mut src_iter = src.iter();
    for (pair, &v) in pairs.iter_mut().zip(&mut src_iter) {
        let c = full_chroma(v);
        *pair = [c, c];
    }
    for (last, &v) in rem.iter_mut().zip(src_iter) {
        *last = full_chroma(v);
    }
}

/// Limited-range luma (`16..=235`) to full-range JFIF luma (`0..=255`).
///
/// Matches `((y.saturating_sub(16) * 255 + 109) / 219).min(255)` in `u32` for all `u8` inputs.
pub(crate) fn full_luma(y: u8) -> u8 {
    let clamped = u32::from(y.saturating_sub(16).min(219));
    let [b, ..] = ((clamped * 4770 + 1972) >> 12).to_le_bytes();
    b
}

/// Limited-range chroma (`16..=240`) to full-range JFIF chroma (`0..=255`).
///
/// Matches `((c.saturating_sub(16) * 255 + 112) / 224).min(255)` in `u32` for all `u8` inputs.
fn full_chroma(c: u8) -> u8 {
    let clamped = u32::from(c.saturating_sub(16).min(224));
    let [b, ..] = ((clamped * 4663 + 2032) >> 12).to_le_bytes();
    b
}

/// 1-D fixed-point horizontal sample coordinate for `src_w >= 2` (`w_hi` in `0..=FP_ONE`).
///
/// Right-edge clamps (`lo == src_w - 1`) fold to `(src_w - 2, FP_ONE)` so every entry addresses
/// a valid two-byte source pair `[lo, lo + 1]` without a per-pixel tail branch.
#[derive(Clone, Copy)]
struct HorizCoord {
    lo: u16,
    w_hi: u16,
}

const _: () = assert!(std::mem::size_of::<HorizCoord>() == 4);

impl HorizCoord {
    const ZERO: Self = Self { lo: 0, w_hi: 0 };

    fn from_sample(coord: SampleCoord, max_idx: u16) -> Self {
        if max_idx > 0 && coord.lo == max_idx {
            Self {
                lo: max_idx - 1,
                w_hi: FP_ONE,
            }
        } else {
            Self {
                lo: coord.lo,
                w_hi: coord.w_hi,
            }
        }
    }
}

/// 1-D fixed-point bilinear sample coordinate (`w_hi` in `0..=1024`; low weight is `1024 - w_hi`).
#[derive(Clone, Copy)]
pub(crate) struct SampleCoord {
    pub(crate) lo: u16,
    pub(crate) hi: u16,
    pub(crate) w_hi: u16,
}

fn fill_x_lut(dst: &mut [HorizCoord], dst_w: u32, src_w: u32) {
    let max_idx = u16::try_from(src_w.clamp(1, u32::from(u16::MAX) + 1) - 1).unwrap_or(u16::MAX);
    for (dx, slot) in dst.iter_mut().enumerate() {
        let coord = sample_coord(u32::try_from(dx).unwrap_or(u32::MAX), dst_w, src_w);
        *slot = HorizCoord::from_sample(coord, max_idx);
    }
}

/// Compute center-aligned 1-D fixed-point bilinear sample coordinates (`align_corners = false`).
///
/// Total over all `u32` inputs; zero lengths clamp safely to `1` and source lengths above
/// `u16::MAX + 1` clamp to `u16::MAX + 1`.
pub(crate) fn sample_coord(dst_i: u32, dst_len: u32, src_len: u32) -> SampleCoord {
    let src_len = src_len.clamp(1, u32::from(u16::MAX) + 1);
    let dst_len = dst_len.max(1);
    let max_idx = src_len - 1;
    let max_idx_u16 = u16::try_from(max_idx).unwrap_or(u16::MAX);
    let scaled = ((2 * u64::from(dst_i) + 1) * u64::from(src_len) * FP_HALF) / u64::from(dst_len);
    let max_pos = u64::from(max_idx) << FP_SHIFT;
    let pos = scaled.saturating_sub(FP_HALF).min(max_pos);
    let lo = u16::try_from(pos >> FP_SHIFT).unwrap_or(max_idx_u16);
    let hi = lo.saturating_add(1).min(max_idx_u16);
    let w_hi = u16::try_from(pos & u64::from(FP_ONE - 1)).unwrap_or(0);
    SampleCoord { lo, hi, w_hi }
}

fn plane_row(plane: &[u8], stride: usize, width: usize, row: usize) -> &[u8] {
    let start = row * stride;
    plane.get(start..start + width).unwrap_or(&[])
}

pub(super) fn copy_plane(
    src: &[u8], src_stride: usize, width: usize, height: usize, dst: &mut [u8],
) {
    let total = width * height;
    if src_stride == width && src.len() == total && dst.len() == total {
        dst.copy_from_slice(src);
        return;
    }
    for (dst_row, src_row) in dst
        .chunks_exact_mut(width)
        .zip(src.chunks_exact(src_stride))
        .take(height)
    {
        for src_px in src_row.chunks_exact(width).take(1) {
            dst_row.copy_from_slice(src_px);
        }
    }
}

fn scale_plane(
    src: &[u8], src_w: u32, src_h: u32, src_stride: u32, dst: &mut [u8], x_lut: &[HorizCoord],
    dst_h: u32,
) {
    let src_width = to_usize(src_w);
    let src_stride_bytes = to_usize(src_stride);
    let dst_width = x_lut.len();
    let dst_height = to_usize(dst_h);

    if src_width < 2 {
        for (dy, dst_row) in dst.chunks_exact_mut(dst_width).take(dst_height).enumerate() {
            let yc = sample_coord(u32::try_from(dy).unwrap_or(u32::MAX), dst_h, src_h);
            let row0 = plane_row(src, src_stride_bytes, src_width, usize::from(yc.lo));
            let row1 = plane_row(src, src_stride_bytes, src_width, usize::from(yc.hi));
            let p0 = i32::from(row0.first().copied().unwrap_or(0));
            let p1 = i32::from(row1.first().copied().unwrap_or(0));
            let yw_hi = i32::from(yc.w_hi);
            let top = p0 << FP_SHIFT;
            let bot = p1 << FP_SHIFT;
            let blended = ((top << FP_SHIFT) + (bot - top) * yw_hi + ROUND_2D) >> SHIFT_2D;
            let [px, ..] = blended.to_le_bytes();
            dst_row.fill(px);
        }
        return;
    }

    for (dy, dst_row) in dst.chunks_exact_mut(dst_width).take(dst_height).enumerate() {
        let yc = sample_coord(u32::try_from(dy).unwrap_or(u32::MAX), dst_h, src_h);
        let row0 = plane_row(src, src_stride_bytes, src_width, usize::from(yc.lo));
        let row1 = plane_row(src, src_stride_bytes, src_width, usize::from(yc.hi));
        let yw_hi = i32::from(yc.w_hi);
        for (dst_px, xc) in dst_row.iter_mut().zip(x_lut) {
            let lo = usize::from(xc.lo);
            let &[p00, p01] = row0
                .get(lo..)
                .and_then(<[u8]>::first_chunk::<2>)
                .unwrap_or(&[0, 0]);
            let &[p10, p11] = row1
                .get(lo..)
                .and_then(<[u8]>::first_chunk::<2>)
                .unwrap_or(&[0, 0]);
            let xw_hi = i32::from(xc.w_hi);
            let top = (i32::from(p00) << FP_SHIFT) + (i32::from(p01) - i32::from(p00)) * xw_hi;
            let bot = (i32::from(p10) << FP_SHIFT) + (i32::from(p11) - i32::from(p10)) * xw_hi;
            let blended = ((top << FP_SHIFT) + (bot - top) * yw_hi + ROUND_2D) >> SHIFT_2D;
            let [px, ..] = blended.to_le_bytes();
            *dst_px = px;
        }
    }
}

fn to_usize(v: u32) -> usize {
    usize::try_from(v).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::media::JpegDecoder;
    use crate::rtp::jpeg::JpegInfo;

    #[test]
    fn scaled_dimensions_preserves_aspect_and_aligns_down_to_8() {
        // Sony A7 III 24 MP 3:2 still -> 1616x1080
        assert_eq!(scaled_dimensions(6000, 4000, 1920, 1080), Ok((1616, 1080)));
        // Sony A7R IV/V 61 MP 3:2 still -> 1616x1080
        assert_eq!(scaled_dimensions(9504, 6336, 1920, 1080), Ok((1616, 1080)));
        // 16:9 full-res still -> 1912x1080
        assert_eq!(scaled_dimensions(6000, 3376, 1920, 1080), Ok((1912, 1080)));
        // Wide aspect (width-limited): 6000x2000 -> 1920x640
        assert_eq!(scaled_dimensions(6000, 2000, 1920, 1080), Ok((1920, 640)));
        // Portrait 2:3: 4000x6000 -> 720x1080
        assert_eq!(scaled_dimensions(4000, 6000, 1920, 1080), Ok((720, 1080)));
        // Pass-through for already-fitting aligned live-view frames
        assert_eq!(scaled_dimensions(1024, 680, 1920, 1080), Ok((1024, 680)));
        assert_eq!(scaled_dimensions(1024, 576, 1920, 1080), Ok((1024, 576)));
        // Small unaligned frame aligns down and clamps >= 8
        assert_eq!(scaled_dimensions(100, 50, 1920, 1080), Ok((96, 48)));
        assert_eq!(scaled_dimensions(4, 4, 1920, 1080), Ok((8, 8)));
        // Even bounds not divisible by 8 align down cleanly
        assert_eq!(scaled_dimensions(6000, 4000, 1918, 1078), Ok((1608, 1072)));
    }

    #[test]
    fn scaled_dimensions_rejects_invalid_inputs() {
        for (sw, sh, mw, mh) in [
            (0, 100, 1920, 1080),
            (100, 0, 1920, 1080),
            (MAX_DIMENSION + 1, 100, 1920, 1080),
            (100, MAX_DIMENSION + 1, 1920, 1080),
            (100, 100, 0, 1080),
            (100, 100, 7, 1080),
            (100, 100, 1920, 7),
            (100, 100, MAX_DIMENSION + 1, 1080),
            (100, 100, 1920, MAX_DIMENSION + 1),
        ] {
            assert!(scaled_dimensions(sw, sh, mw, mh).is_err());
        }
    }

    #[test]
    fn scale_i420_pass_through_preserves_pixels_and_respects_padded_strides() {
        let mut src = I420Frame::default();
        src.resize_with_strides(32, 24, 48, 24).unwrap();
        let (y, u, v) = src.planes_mut();
        y.fill(200);
        u.fill(90);
        v.fill(170);
        // Put sentinel bytes in stride padding to verify they are not copied.
        for row in 0..24 {
            y[row * 48 + 32..row * 48 + 48].fill(0);
        }
        let mut dst = I420Frame::default();
        scale_i420(&src, &mut dst, 1920, 1080).unwrap();
        assert_eq!((dst.width(), dst.height()), (32, 24));
        assert!(dst.y().iter().all(|&p| p == 200));
        assert!(dst.u().iter().all(|&p| p == 90));
        assert!(dst.v().iter().all(|&p| p == 170));
    }

    #[test]
    fn scale_i420_preserves_constant_color_and_smooth_gradient() {
        let mut src = I420Frame::new(640, 480).unwrap();
        let (y, u, v) = src.planes_mut();
        y.fill(180);
        u.fill(64);
        v.fill(210);
        let mut dst = I420Frame::default();
        scale_i420(&src, &mut dst, 320, 240).unwrap();
        assert_eq!((dst.width(), dst.height()), (320, 240));
        assert!(dst.y().iter().all(|&p| p == 180));
        assert!(dst.u().iter().all(|&p| p == 64));
        assert!(dst.v().iter().all(|&p| p == 210));

        // Horizontal ramp: bilinear downscale must stay monotonic.
        let mut ramp = I420Frame::new(256, 128).unwrap();
        let (y, u, v) = ramp.planes_mut();
        for row in 0..128 {
            for col in 0..256 {
                y[row * 256 + col] = u8::try_from(16 + (col * 219) / 255).unwrap();
            }
        }
        u.fill(128);
        v.fill(128);
        scale_i420(&ramp, &mut dst, 64, 64).unwrap();
        assert_eq!((dst.width(), dst.height()), (64, 32));
        let row0 = dst.y_row(0).unwrap();
        assert!(row0.windows(2).all(|w| w[0] <= w[1]));
        assert!(row0[0] <= 24 && row0[63] >= 225);
    }

    #[test]
    fn scale_plane_is_bit_exact_against_reference_for_downscale_and_edge_clamp() {
        for (src_w, src_h, dst_w, dst_h) in [
            (1_u32, 3_u32, 8_u32, 8_u32),
            (2, 3, 8, 8),
            (2, 2, 5, 7),
            (3, 1, 8, 8),
            (3, 5, 9, 4),
            (4, 4, 8, 8),
            (16, 12, 8, 8),
            (16, 15, 2056, 3),
            (17, 13, 8, 8),
            (2064, 5, 2056, 3),
        ] {
            let stride = src_w + 3;
            let mut src = vec![0xEE_u8; to_usize(stride) * to_usize(src_h)];
            for row in 0..to_usize(src_h) {
                for col in 0..to_usize(src_w) {
                    src[row * to_usize(stride) + col] =
                        u8::try_from((row * 53 + col * 37 + 19) % 256).unwrap();
                }
            }
            let mut x_lut = vec![HorizCoord::ZERO; to_usize(dst_w)];
            fill_x_lut(&mut x_lut, dst_w, src_w);
            let mut actual = vec![0_u8; to_usize(dst_w) * to_usize(dst_h)];
            scale_plane(&src, src_w, src_h, stride, &mut actual, &x_lut, dst_h);

            let mut expected = vec![0_u8; actual.len()];
            let round = 1_u32 << (FP_SHIFT * 2 - 1);
            for dy in 0..to_usize(dst_h) {
                let yc = sample_coord(u32::try_from(dy).unwrap(), dst_h, src_h);
                let r0 = &src[usize::from(yc.lo) * to_usize(stride)..];
                let r1 = &src[usize::from(yc.hi) * to_usize(stride)..];
                for dx in 0..to_usize(dst_w) {
                    let xc = sample_coord(u32::try_from(dx).unwrap(), dst_w, src_w);
                    let p00 = u32::from(r0[usize::from(xc.lo)]);
                    let p01 = u32::from(r0[usize::from(xc.hi)]);
                    let p10 = u32::from(r1[usize::from(xc.lo)]);
                    let p11 = u32::from(r1[usize::from(xc.hi)]);
                    let xw_lo = FP_ONE - xc.w_hi;
                    let yw_lo = FP_ONE - yc.w_hi;
                    let top = p00 * u32::from(xw_lo) + p01 * u32::from(xc.w_hi);
                    let bot = p10 * u32::from(xw_lo) + p11 * u32::from(xc.w_hi);
                    let blended =
                        (top * u32::from(yw_lo) + bot * u32::from(yc.w_hi) + round) >> SHIFT_2D;
                    expected[dy * to_usize(dst_w) + dx] = u8::try_from(blended).unwrap();
                }
            }
            assert_eq!(actual, expected, "{src_w}x{src_h} -> {dst_w}x{dst_h}");
        }
    }

    #[test]
    fn scale_i420_covers_stack_boundary_and_heap_lut_fallback() {
        assert_eq!(std::mem::size_of::<SampleCoord>(), 6);
        let zero = sample_coord(0, 0, 0);
        assert_eq!((zero.lo, zero.hi, zero.w_hi), (0, 0, 0));
        let clamped = sample_coord(u32::MAX, 1, u32::MAX);
        assert_eq!(
            (clamped.lo, clamped.hi, clamped.w_hi),
            (u16::MAX, u16::MAX, 0)
        );

        let mut dst = I420Frame::default();
        // Exact stack boundary (`out_w == 2048`) and heap fallback (`out_w == 2056 > 2048`).
        for (src_w, max_w) in [(2056_u32, 2048_u32), (2064_u32, 2056_u32)] {
            let mut src = I420Frame::new(src_w, 16).unwrap();
            let sw = to_usize(src_w);
            let (y, u, v) = src.planes_mut();
            for row in 0..16 {
                for col in 0..sw {
                    y[row * sw + col] = u8::try_from(16 + (col * 219) / (sw - 1)).unwrap();
                }
            }
            u.fill(96);
            v.fill(164);

            scale_i420(&src, &mut dst, max_w, 16).unwrap();
            assert_eq!((dst.width(), dst.height()), (max_w, 8));
            let row0 = dst.y_row(0).unwrap();
            assert!(row0.windows(2).all(|w| w[0] <= w[1]));
            assert!(row0[0] <= 20 && row0[to_usize(max_w) - 1] >= 230);
            assert!(dst.u().iter().all(|&p| p == 96));
            assert!(dst.v().iter().all(|&p| p == 164));
        }
    }

    #[test]
    fn scale_i420_rejects_invalid_bounds_and_leaves_dst_untouched() {
        let src = I420Frame::new(32, 32).unwrap();
        let mut dst = I420Frame::new(16, 16).unwrap();
        let before = dst.clone();
        assert_eq!(
            scale_i420(&src, &mut dst, 4, 32),
            Err(FrameError::InvalidDimensions {
                width: 4,
                height: 32
            })
        );
        assert_eq!(dst, before);
    }

    #[test]
    fn encode_i420_jpeg_produces_rfc2435_compatible_baseline_420_and_roundtrips() {
        let mut src = I420Frame::new(64, 48).unwrap();
        let (y, u, v) = src.planes_mut();
        y.fill(180);
        u.fill(90);
        v.fill(190);
        let mut jpeg = vec![0xAA; 16];
        encode_i420_jpeg(&src, 85, &mut jpeg).unwrap();
        let info = JpegInfo::parse(&jpeg).unwrap();
        assert_eq!((info.width, info.height), (64, 48));

        let mut decoded = I420Frame::default();
        JpegDecoder::new().decode_into(&jpeg, &mut decoded).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (64, 48));
        assert!(decoded.y_row(24).unwrap()[32].abs_diff(180) <= 3);
        assert!(decoded.u_row(12).unwrap()[16].abs_diff(90) <= 3);
        assert!(decoded.v_row(12).unwrap()[16].abs_diff(190) <= 3);
    }

    #[test]
    fn encode_i420_jpeg_handles_odd_width_and_validates_quality_and_writer_errors() {
        struct FailingWriter;
        impl JfifWrite for FailingWriter {
            fn write_all(&mut self, _buf: &[u8]) -> Result<(), jpeg_encoder::EncodingError> {
                Err(jpeg_encoder::EncodingError::Write(
                    "synthetic write failure".into(),
                ))
            }
        }

        let odd = I420Frame::new(17, 15).unwrap();
        let mut out = Vec::new();
        encode_i420_jpeg(&odd, 80, &mut out).unwrap();
        assert_eq!(JpegDecoder::dimensions(&out), Ok((17, 15)));

        assert!(encode_i420_jpeg(&odd, 0, &mut out).is_err());
        assert!(encode_i420_jpeg(&odd, 101, &mut out).is_err());
        assert!(encode_i420_jpeg_to(&odd, 80, FailingWriter).is_err());
    }

    #[test]
    fn full_range_helpers_hit_endpoints() {
        assert_eq!(
            (full_luma(0), full_luma(16), full_luma(235), full_luma(255)),
            (0, 0, 255, 255)
        );
        assert_eq!(
            (
                full_chroma(0),
                full_chroma(16),
                full_chroma(128),
                full_chroma(240),
                full_chroma(255)
            ),
            (0, 0, 128, 255, 255)
        );
    }

    #[test]
    fn full_range_helpers_match_reference_for_all_bytes() {
        for v in 0_u8..=u8::MAX {
            let luma = u32::from(v.saturating_sub(16));
            let expected_luma = u8::try_from(((luma * 255 + 109) / 219).min(255)).unwrap();
            let expected_chroma = u8::try_from(((luma * 255 + 112) / 224).min(255)).unwrap();
            assert_eq!(full_luma(v), expected_luma, "full_luma({v})");
            assert_eq!(full_chroma(v), expected_chroma, "full_chroma({v})");
        }
    }

    #[test]
    fn push_luma_row_appends_mapped_pixels_and_handles_empty_row() {
        let mut dst = vec![7_u8, 8];
        let expected = vec![7, 8, full_luma(16), full_luma(128), full_luma(235)];
        push_luma_row(&mut dst, &[16, 128, 235]);
        assert_eq!(dst, expected);
        push_luma_row(&mut dst, &[]);
        assert_eq!(dst, expected);
    }

    #[test]
    fn push_chroma_row_matches_flat_map_for_even_odd_and_non_empty_dst() {
        struct Case<'a> {
            initial: &'a [u8],
            src: &'a [u8],
            width: usize,
            expected: &'a [u8],
        }

        let cases = [
            Case {
                initial: &[],
                src: &[16, 128, 240],
                width: 6,
                expected: &[0, 0, 128, 128, 255, 255],
            },
            Case {
                initial: &[],
                src: &[16, 128, 240],
                width: 5,
                expected: &[0, 0, 128, 128, 255],
            },
            Case {
                initial: &[7, 9],
                src: &[16, 128, 240],
                width: 6,
                expected: &[7, 9, 0, 0, 128, 128, 255, 255],
            },
            Case {
                initial: &[7, 9],
                src: &[16, 128, 240],
                width: 5,
                expected: &[7, 9, 0, 0, 128, 128, 255],
            },
            Case {
                initial: &[42],
                src: &[128],
                width: 1,
                expected: &[42, 128],
            },
            Case {
                initial: &[7, 9],
                src: &[16],
                width: 0,
                expected: &[7, 9],
            },
            Case {
                initial: &[],
                src: &[],
                width: 4,
                expected: &[],
            },
            Case {
                initial: &[9],
                src: &[128],
                width: 5,
                expected: &[9, 128, 128],
            },
        ];
        for case in cases {
            let mut actual = case.initial.to_vec();
            push_chroma_row(&mut actual, case.src, case.width);

            let mut reference = case.initial.to_vec();
            let src = case.src;
            reference.extend(
                src.iter()
                    .flat_map(|&v| {
                        let c = full_chroma(v);
                        [c, c]
                    })
                    .take(case.width),
            );
            assert_eq!(actual, reference);
            assert_eq!(actual, case.expected);
        }
    }

    proptest! {
        #[test]
        fn scaled_dimensions_always_aligned_and_within_bounds(
            src_w in 1_u32..=10_000,
            src_h in 1_u32..=10_000,
            max_w in 8_u32..=2040,
            max_h in 8_u32..=2040,
        ) {
            let (out_w, out_h) = scaled_dimensions(src_w, src_h, max_w, max_h).unwrap();
            let bound_w = max_w & !7;
            let bound_h = max_h & !7;
            prop_assert!(out_w >= 8 && out_w <= max_w);
            prop_assert!(out_h >= 8 && out_h <= max_h);
            prop_assert_eq!(out_w % 8, 0);
            prop_assert_eq!(out_h % 8, 0);
            // When downscaling, the limiting axis hits the aligned bound and the other axis
            // preserves aspect ratio aligned down to a multiple of 8 (clamped to >= 8).
            if src_w > bound_w || src_h > bound_h {
                let width_limited = u64::from(src_w) * u64::from(bound_h)
                    >= u64::from(src_h) * u64::from(bound_w);
                if width_limited {
                    prop_assert_eq!(out_w, bound_w);
                    let ideal_h = (u64::from(bound_w) * u64::from(src_h)) / u64::from(src_w);
                    prop_assert_eq!(u64::from(out_h), (ideal_h & !7).max(8));
                } else {
                    prop_assert_eq!(out_h, bound_h);
                    let ideal_w = (u64::from(bound_h) * u64::from(src_w)) / u64::from(src_h);
                    prop_assert_eq!(u64::from(out_w), (ideal_w & !7).max(8));
                }
            }
        }

        #[test]
        fn scale_i420_never_panics_on_arbitrary_valid_dimensions(
            src_w in 1_u32..=96,
            src_h in 1_u32..=96,
            max_w in 8_u32..=96,
            max_h in 8_u32..=96,
            fill_y in 16_u8..=235,
            fill_u in 16_u8..=240,
            fill_v in 16_u8..=240,
        ) {
            let mut src = I420Frame::new(src_w, src_h).unwrap();
            let (y, u, v) = src.planes_mut();
            y.fill(fill_y);
            u.fill(fill_u);
            v.fill(fill_v);
            let mut dst = I420Frame::default();
            scale_i420(&src, &mut dst, max_w, max_h).unwrap();
            prop_assert!(dst.width() >= 8 && dst.width() <= max_w);
            prop_assert!(dst.height() >= 8 && dst.height() <= max_h);
            prop_assert_eq!(dst.width() % 8, 0);
            prop_assert_eq!(dst.height() % 8, 0);
            prop_assert!(dst.y().iter().all(|&p| p == fill_y));
            prop_assert!(dst.u().iter().all(|&p| p == fill_u));
            prop_assert!(dst.v().iter().all(|&p| p == fill_v));
        }
    }
}
