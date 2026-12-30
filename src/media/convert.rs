//! Pure-Rust raw pixel to BT.601 limited-range [`I420Frame`] converters.
//!
//! Converts uncompressed V4L2 / UVC pixel buffers ([`FramePayload::Yuyv`], [`FramePayload::Nv12`],
//! [`FramePayload::Grey8`], [`FramePayload::Y16`]) into planar limited-range 4:2:0 frames
//! (`Y: 16..=235`, `Cb`/`Cr: 16..=240`) ready for [`crate::media::Encoder`] and
//! [`crate::media::scale_i420`], using the exact same integer full-to-limited range scaling as
//! [`JpegDecoder`].
//!
//! Every converter validates dimensions and exact byte length before touching `dst`, leaves `dst`
//! unchanged on error, and reuses `dst`'s backing planes and strides when its dimensions already
//! match. [`i420_to_nv12`] performs the inverse semi-planar pack for hardware encoders that accept
//! tightly-packed `NV12`.
//!
//! References:
//! - [Linux V4L2 YUV formats (`V4L2_PIX_FMT_YUYV`, `V4L2_PIX_FMT_NV12`)](https://docs.kernel.org/userspace-api/media/v4l/pixfmt-yuv-packed.html)
//! - [Linux V4L2 Luma-only formats (`V4L2_PIX_FMT_GREY`, `V4L2_PIX_FMT_Y16`)](https://docs.kernel.org/userspace-api/media/v4l/pixfmt-y8i.html)
//! - [FourCC `I420`](https://fourcc.org/pixel-format/yuv-i420/), planar YUV 4:2:0
//! - ITU-R BT.601-7, studio encoding parameters of digital television
//! - ITU-T H.264 Annex E, `video_full_range_flag` default

use super::frame::{
    ColorRange, FrameError, FramePayload, I420Frame, validate_grey8, validate_nv12, validate_y16,
    validate_yuyv,
};
use super::jpeg::{JpegDecoder, JpegError, limited_chroma, limited_luma};

/// Convert packed 4:2:2 `YUYV` bytes (`Y0 U Y1 V`) into a limited-range [`I420Frame`].
///
/// Chroma samples are averaged across vertical 2x1 pixel pairs with round-half-up integer math
/// (an odd final row reuses itself). When `range` is [`ColorRange::Full`], luma and chroma are
/// rescaled to BT.601 limited range; when [`ColorRange::Limited`], luma is copied and averaged
/// chroma is preserved directly.
///
/// # Errors
/// [`FrameError::InvalidDimensions`] when `width` or `height` is outside `2..=MAX_DIMENSION`;
/// [`FrameError::OddDimensions`] when `width` is odd; [`FrameError::ByteLengthMismatch`] when
/// `bytes.len() != width * height * 2`. `dst` is unchanged on error.
pub fn yuyv_to_i420(
    bytes: &[u8], width: u32, height: u32, range: ColorRange, dst: &mut I420Frame,
) -> Result<(), FrameError> {
    validate_yuyv(bytes, width, height)?;
    prepare_dst(dst, width, height).map(|()| {
        let row_bytes = to_usize(width) * 2;
        match range {
            ColorRange::Full => yuyv_to_i420_full(bytes, row_bytes, dst),
            ColorRange::Limited => yuyv_to_i420_limited(bytes, row_bytes, dst),
        }
    })
}

fn yuyv_to_i420_full(bytes: &[u8], row_bytes: usize, dst: &mut I420Frame) {
    let pair_bytes = row_bytes * 2;
    let stride_y = to_usize(dst.stride_y());
    let stride_c = to_usize(dst.stride_c());
    let (y_plane, u_plane, v_plane) = dst.planes_mut();

    let chroma_rows = u_plane
        .chunks_mut(stride_c)
        .zip(v_plane.chunks_mut(stride_c));
    for ((y_pair, (u_row, v_row)), pair) in y_plane
        .chunks_mut(stride_y * 2)
        .zip(chroma_rows)
        .zip(bytes.chunks(pair_bytes))
    {
        let (y_top, y_bot) = y_pair.split_at_mut(stride_y);
        if pair.len() == pair_bytes {
            let (top, bottom) = pair.split_at(row_bytes);
            for (((yt, yb), (dst_u, dst_v)), (&[y0, u0, y1, v0], &[y2, u1, y3, v1])) in y_top
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(y_bot.as_chunks_mut::<2>().0)
                .zip(u_row.iter_mut().zip(v_row.iter_mut()))
                .zip(top.as_chunks::<4>().0.iter().zip(bottom.as_chunks::<4>().0))
            {
                *yt = [limited_luma(y0), limited_luma(y1)];
                *yb = [limited_luma(y2), limited_luma(y3)];
                *dst_u = limited_chroma((u32::from(u0) + u32::from(u1) + 1) >> 1);
                *dst_v = limited_chroma((u32::from(v0) + u32::from(v1) + 1) >> 1);
            }
        } else {
            for ((yt, (dst_u, dst_v)), &[y0, u0, y1, v0]) in y_top
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(u_row.iter_mut().zip(v_row.iter_mut()))
                .zip(pair.as_chunks::<4>().0)
            {
                *yt = [limited_luma(y0), limited_luma(y1)];
                *dst_u = limited_chroma(u32::from(u0));
                *dst_v = limited_chroma(u32::from(v0));
            }
        }
    }
}

fn yuyv_to_i420_limited(bytes: &[u8], row_bytes: usize, dst: &mut I420Frame) {
    let pair_bytes = row_bytes * 2;
    let stride_y = to_usize(dst.stride_y());
    let stride_c = to_usize(dst.stride_c());
    let (y_plane, u_plane, v_plane) = dst.planes_mut();

    let chroma_rows = u_plane
        .chunks_mut(stride_c)
        .zip(v_plane.chunks_mut(stride_c));
    for ((y_pair, (u_row, v_row)), pair) in y_plane
        .chunks_mut(stride_y * 2)
        .zip(chroma_rows)
        .zip(bytes.chunks(pair_bytes))
    {
        let (y_top, y_bot) = y_pair.split_at_mut(stride_y);
        if pair.len() == pair_bytes {
            let (top, bottom) = pair.split_at(row_bytes);
            for (((yt, yb), (dst_u, dst_v)), (&[y0, u0, y1, v0], &[y2, u1, y3, v1])) in y_top
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(y_bot.as_chunks_mut::<2>().0)
                .zip(u_row.iter_mut().zip(v_row.iter_mut()))
                .zip(top.as_chunks::<4>().0.iter().zip(bottom.as_chunks::<4>().0))
            {
                *yt = [y0, y1];
                *yb = [y2, y3];
                let [u_avg, _] = ((u16::from(u0) + u16::from(u1) + 1) >> 1).to_le_bytes();
                let [v_avg, _] = ((u16::from(v0) + u16::from(v1) + 1) >> 1).to_le_bytes();
                *dst_u = u_avg;
                *dst_v = v_avg;
            }
        } else {
            for ((yt, (dst_u, dst_v)), &[y0, u0, y1, v0]) in y_top
                .as_chunks_mut::<2>()
                .0
                .iter_mut()
                .zip(u_row.iter_mut().zip(v_row.iter_mut()))
                .zip(pair.as_chunks::<4>().0)
            {
                *yt = [y0, y1];
                *dst_u = u0;
                *dst_v = v0;
            }
        }
    }
}

/// Convert semi-planar 4:2:0 `NV12` bytes (Y plane + interleaved UV plane) into a limited-range
/// [`I420Frame`].
///
/// Deinterleaves the UV plane into separate U and V planes, preserving [`ColorRange::Limited`]
/// samples or rescaling [`ColorRange::Full`] samples to BT.601 limited range.
///
/// # Errors
/// [`FrameError::InvalidDimensions`] when `width` or `height` is outside `2..=MAX_DIMENSION`;
/// [`FrameError::OddDimensions`] when `width` or `height` is odd;
/// [`FrameError::ByteLengthMismatch`] when
/// `bytes.len() != width * height + (width / 2) * 2 * (height / 2)`. `dst` is unchanged on error.
pub fn nv12_to_i420(
    bytes: &[u8], width: u32, height: u32, range: ColorRange, dst: &mut I420Frame,
) -> Result<(), FrameError> {
    validate_nv12(bytes, width, height)?;
    prepare_dst(dst, width, height).map(|()| {
        let w = to_usize(width);
        let h = to_usize(height);
        let stride_y = to_usize(dst.stride_y());
        let stride_c = to_usize(dst.stride_c());
        let (src_y, src_uv) = bytes.split_at(w * h);
        let (y_plane, u_plane, v_plane) = dst.planes_mut();
        copy_or_scale_luma(src_y, w, h, stride_y, range, y_plane);

        for ((u_row, v_row), uv_row) in u_plane
            .chunks_mut(stride_c)
            .zip(v_plane.chunks_mut(stride_c))
            .zip(src_uv.chunks_exact(w))
        {
            for ((dst_u, dst_v), &[u, v]) in u_row
                .iter_mut()
                .zip(v_row.iter_mut())
                .zip(uv_row.as_chunks::<2>().0)
            {
                *dst_u = map_chroma(u32::from(u), range);
                *dst_v = map_chroma(u32::from(v), range);
            }
        }
    })
}

/// Convert 8-bit monochrome (`GREY`) bytes into a limited-range [`I420Frame`] with neutral chroma
/// (`128`).
///
/// Handles any dimensions `2..=MAX_DIMENSION` (including non-multiple-of-8 IR sensor sizes such as
/// `340x340`) and honors padded output strides when `dst` already has matching dimensions.
///
/// # Errors
/// [`FrameError::InvalidDimensions`] when `width` or `height` is outside `2..=MAX_DIMENSION`;
/// [`FrameError::ByteLengthMismatch`] when `bytes.len() != width * height`. `dst` is unchanged on
/// error.
pub fn grey8_to_i420(
    bytes: &[u8], width: u32, height: u32, range: ColorRange, dst: &mut I420Frame,
) -> Result<(), FrameError> {
    validate_grey8(bytes, width, height)?;
    prepare_dst(dst, width, height).map(|()| {
        let w = to_usize(width);
        let h = to_usize(height);
        let stride_y = to_usize(dst.stride_y());
        let (y_plane, u_plane, v_plane) = dst.planes_mut();
        copy_or_scale_luma(bytes, w, h, stride_y, range, y_plane);
        u_plane.fill(128);
        v_plane.fill(128);
    })
}

/// Convert 16-bit little-endian monochrome (`Y16`) bytes into a limited-range [`I420Frame`] with
/// neutral chroma (`128`).
///
/// Extracts the most-significant byte (`hi`) of each little-endian `u16` sample, copies or rescales
/// it into the luma plane according to `range`, and fills both chroma planes with `128`.
///
/// # Errors
/// [`FrameError::InvalidDimensions`] when `width` or `height` is outside `2..=MAX_DIMENSION`;
/// [`FrameError::ByteLengthMismatch`] when `bytes.len() != width * height * 2`. `dst` is unchanged
/// on error.
pub fn y16_to_i420(
    bytes: &[u8], width: u32, height: u32, range: ColorRange, dst: &mut I420Frame,
) -> Result<(), FrameError> {
    validate_y16(bytes, width, height)?;
    prepare_dst(dst, width, height).map(|()| {
        let row_bytes = to_usize(width) * 2;
        let stride_y = to_usize(dst.stride_y());
        let (y_plane, u_plane, v_plane) = dst.planes_mut();

        for (y_row, src_row) in y_plane
            .chunks_mut(stride_y)
            .zip(bytes.chunks_exact(row_bytes))
        {
            for (dst_px, &[_, hi]) in y_row.iter_mut().zip(src_row.as_chunks::<2>().0) {
                *dst_px = map_luma(hi, range);
            }
        }
        u_plane.fill(128);
        v_plane.fill(128);
    })
}

/// Decode or convert any [`FramePayload`] into a limited-range [`I420Frame`].
///
/// Dispatches [`FramePayload::Jpeg`] to [`JpegDecoder::decode_into`] and raw variants to
/// [`yuyv_to_i420`], [`nv12_to_i420`], [`grey8_to_i420`], and [`y16_to_i420`].
///
/// # Errors
/// Returns [`JpegError`] when JPEG decoding fails or when a raw payload fails [`FrameError`]
/// validation.
pub fn frame_to_i420(
    payload: &FramePayload, decoder: &mut JpegDecoder, dst: &mut I420Frame,
) -> Result<(), JpegError> {
    match payload {
        FramePayload::Jpeg { bytes, .. } => decoder.decode_into(bytes, dst),
        FramePayload::Yuyv {
            bytes,
            width,
            height,
            range,
        } => yuyv_to_i420(bytes, *width, *height, *range, dst).map_err(JpegError::from),
        FramePayload::Nv12 {
            bytes,
            width,
            height,
            range,
        } => nv12_to_i420(bytes, *width, *height, *range, dst).map_err(JpegError::from),
        FramePayload::Grey8 {
            bytes,
            width,
            height,
            range,
        } => grey8_to_i420(bytes, *width, *height, *range, dst).map_err(JpegError::from),
        FramePayload::Y16 {
            bytes,
            width,
            height,
            range,
        } => y16_to_i420(bytes, *width, *height, *range, dst).map_err(JpegError::from),
    }
}

/// Convert a planar [`I420Frame`] into tightly-packed semi-planar `NV12` bytes (Y plane followed
/// by interleaved UV plane).
///
/// Truncates and conditionally resizes `out` in place to
/// `width * height + (width / 2) * 2 * (height / 2)`, reusing its existing allocation once warm.
/// Honors padded input strides via
/// [`I420Frame::stride_y`] and [`I420Frame::stride_c`]. Because [`I420Frame`] guarantees both axes
/// lie in `1..=MAX_DIMENSION`, byte sizes fit without overflow on 32-bit and 64-bit targets. For
/// odd dimensions, trailing unpaired chroma samples or luma rows are omitted to match standard
/// 4:2:0 `NV12` packing; `1xN` and `Nx1` frames emit only the Y plane.
pub fn i420_to_nv12(frame: &I420Frame, out: &mut Vec<u8>) {
    let w = to_usize(frame.width());
    let h = to_usize(frame.height());
    let y_len = w * h;
    let cw = w / 2;
    let ch = h / 2;
    let uv_len = cw * 2 * ch;
    let total = y_len + uv_len;
    out.truncate(total);
    if out.len() < total {
        out.resize(total, 0);
    }

    let stride_y = to_usize(frame.stride_y());
    let stride_c = to_usize(frame.stride_c());
    let (dst_y, dst_uv) = out.split_at_mut(y_len);

    super::scale::copy_plane(frame.y(), stride_y, w, h, dst_y);

    if cw == 0 || ch == 0 {
        return;
    }

    for (dst_row, (u_row, v_row)) in dst_uv.chunks_exact_mut(cw * 2).zip(
        frame
            .u()
            .chunks_exact(stride_c)
            .zip(frame.v().chunks_exact(stride_c)),
    ) {
        for (dst_pair, (&u, &v)) in dst_row
            .as_chunks_mut::<2>()
            .0
            .iter_mut()
            .zip(u_row.iter().zip(v_row.iter()))
        {
            *dst_pair = [u, v];
        }
    }
}

fn copy_or_scale_luma(
    src_y: &[u8], width: usize, height: usize, stride_y: usize, range: ColorRange,
    y_plane: &mut [u8],
) {
    match range {
        ColorRange::Limited if stride_y == width => {
            super::scale::copy_plane(src_y, width, width, height, y_plane);
        }
        ColorRange::Limited => {
            for (y_row, src_row) in y_plane.chunks_mut(stride_y).zip(src_y.chunks_exact(width)) {
                for dst_px in y_row.chunks_exact_mut(width).take(1) {
                    dst_px.copy_from_slice(src_row);
                }
            }
        }
        ColorRange::Full => {
            for (y_row, src_row) in y_plane.chunks_mut(stride_y).zip(src_y.chunks_exact(width)) {
                for (dst_px, &y) in y_row.iter_mut().zip(src_row) {
                    *dst_px = limited_luma(y);
                }
            }
        }
    }
}

fn prepare_dst(dst: &mut I420Frame, width: u32, height: u32) -> Result<(), FrameError> {
    if dst.width() == width && dst.height() == height {
        Ok(())
    } else {
        dst.resize(width, height)
    }
}

fn map_luma(y: u8, range: ColorRange) -> u8 {
    match range {
        ColorRange::Full => limited_luma(y),
        ColorRange::Limited => y,
    }
}

fn map_chroma(c: u32, range: ColorRange) -> u8 {
    match range {
        ColorRange::Full => limited_chroma(c),
        ColorRange::Limited => u8::try_from(c).unwrap_or(u8::MAX),
    }
}

fn to_usize(v: u32) -> usize {
    usize::try_from(v).unwrap_or(usize::MAX)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use jpeg_encoder::{ColorType, Encoder as JpegEncoder, SamplingFactor};
    use proptest::prelude::*;

    use super::*;
    use crate::media::frame::MAX_DIMENSION;

    fn sample(frame: &I420Frame, x: u32, y: u32) -> [u8; 3] {
        [
            frame.y_row(y).unwrap()[x as usize],
            frame.u_row(y / 2).unwrap()[(x / 2) as usize],
            frame.v_row(y / 2).unwrap()[(x / 2) as usize],
        ]
    }

    #[test]
    fn yuyv_converts_known_colors_full_and_limited_with_vertical_averaging() {
        // 4x2 YUYV frame: top row has [red-pair, green-pair], bottom row has [blue-pair, gray-pair].
        // Full-range BT.601 YCbCr values:
        // red=(76, 85, 255), green=(150, 44, 21), blue=(29, 255, 107), gray=(128, 128, 128).
        let yuyv_full = vec![
            76, 85, 76, 255, 150, 44, 150, 21, // row 0
            29, 255, 29, 107, 128, 128, 128, 128, // row 1
        ];
        let mut dst = I420Frame::default();
        yuyv_to_i420(&yuyv_full, 4, 2, ColorRange::Full, &mut dst).unwrap();
        assert_eq!((dst.width(), dst.height()), (4, 2));
        // Luma is rescaled full -> limited.
        assert_eq!(
            dst.y_row(0).unwrap(),
            &[
                limited_luma(76),
                limited_luma(76),
                limited_luma(150),
                limited_luma(150)
            ]
        );
        assert_eq!(
            dst.y_row(1).unwrap(),
            &[
                limited_luma(29),
                limited_luma(29),
                limited_luma(128),
                limited_luma(128)
            ]
        );
        // Chroma averages vertical pairs: (85+255+1)>>1 = 170, (255+107+1)>>1 = 181;
        // right pair: (44+128+1)>>1 = 86, (21+128+1)>>1 = 75.
        assert_eq!(
            dst.u_row(0).unwrap(),
            &[limited_chroma(170), limited_chroma(86)]
        );
        assert_eq!(
            dst.v_row(0).unwrap(),
            &[limited_chroma(181), limited_chroma(75)]
        );

        // Limited-range preserves studio endpoints exactly (black=16, white=235, chroma=16/128/240).
        let yuyv_limited = vec![
            16, 16, 235, 240, // row 0
            16, 17, 235, 239, // row 1 -> avg u=(16+17+1)>>1=17, v=(240+239+1)>>1=240
        ];
        yuyv_to_i420(&yuyv_limited, 2, 2, ColorRange::Limited, &mut dst).unwrap();
        assert_eq!(sample(&dst, 0, 0), [16, 17, 240]);
        assert_eq!(sample(&dst, 1, 1), [235, 17, 240]);

        // Odd height (4x3): last chroma row repeats row 2 directly.
        let yuyv_odd_h = vec![
            16, 100, 16, 140, 200, 120, 200, 136, // row 0
            16, 100, 16, 140, 200, 120, 200, 136, // row 1
            81, 90, 235, 240, 126, 128, 126, 128, // row 2 (single bottom row)
        ];
        yuyv_to_i420(&yuyv_odd_h, 4, 3, ColorRange::Limited, &mut dst).unwrap();
        assert_eq!((dst.width(), dst.height()), (4, 3));
        assert_eq!((dst.chroma_width(), dst.chroma_height()), (2, 2));
        assert_eq!(sample(&dst, 0, 2), [81, 90, 240]);
        assert_eq!(sample(&dst, 1, 2), [235, 90, 240]);
        assert_eq!(sample(&dst, 2, 2), [126, 128, 128]);

        // Odd height (4x3) full range: last chroma row rescales row 2 directly.
        yuyv_to_i420(&yuyv_odd_h, 4, 3, ColorRange::Full, &mut dst).unwrap();
        assert_eq!(
            sample(&dst, 0, 2),
            [limited_luma(81), limited_chroma(90), limited_chroma(240)]
        );
        assert_eq!(
            sample(&dst, 2, 2),
            [limited_luma(126), limited_chroma(128), limited_chroma(128)]
        );
    }

    #[test]
    fn nv12_deinterleaves_full_and_limited_and_reuses_buffers() {
        // 4x2 NV12: 8 Y bytes + 4 interleaved UV bytes.
        let nv12 = vec![
            0, 128, 255, 76, // Y row 0
            29, 150, 200, 16, // Y row 1
            0, 255, 128, 128, // UV row 0: pair 0=(0, 255), pair 1=(128, 128)
        ];
        let mut dst = I420Frame::default();
        nv12_to_i420(&nv12, 4, 2, ColorRange::Full, &mut dst).unwrap();
        assert_eq!(sample(&dst, 0, 0), [16, 16, 240]);
        assert_eq!(sample(&dst, 2, 0), [235, 128, 128]);

        // Reusing same dimensions keeps buffer pointer.
        let y_ptr = dst.y().as_ptr();
        let nv12_lim = vec![
            16, 81, 145, 235, // Y row 0
            41, 126, 126, 235, // Y row 1
            90, 240, 54, 34, // UV row 0
        ];
        nv12_to_i420(&nv12_lim, 4, 2, ColorRange::Limited, &mut dst).unwrap();
        assert_eq!(dst.y().as_ptr(), y_ptr);
        assert_eq!(sample(&dst, 1, 0), [81, 90, 240]);
        assert_eq!(sample(&dst, 2, 0), [145, 54, 34]);
        assert_eq!(sample(&dst, 0, 1), [41, 90, 240]);
    }

    #[test]
    fn i420_to_nv12_packs_tight_padded_default_and_round_trips_limited() {
        // Default 2x2 black frame packs to 4 Y bytes (16) + 2 UV bytes (128, 128).
        let default_frame = I420Frame::default();
        let mut out = vec![0xAA; 3];
        i420_to_nv12(&default_frame, &mut out);
        assert_eq!(out, vec![16, 16, 16, 16, 128, 128]);

        // Tightly packed 4x2 frame with distinct samples.
        let mut tight = I420Frame::new(4, 2).unwrap();
        {
            let (y, u, v) = tight.planes_mut();
            y.copy_from_slice(&[16, 81, 145, 235, 41, 126, 190, 220]);
            u.copy_from_slice(&[90, 54]);
            v.copy_from_slice(&[240, 34]);
        }
        let mut nv12 = Vec::new();
        i420_to_nv12(&tight, &mut nv12);
        assert_eq!(
            nv12,
            vec![16, 81, 145, 235, 41, 126, 190, 220, 90, 240, 54, 34]
        );
        let cap_ptr = nv12.as_ptr();
        i420_to_nv12(&tight, &mut nv12);
        assert_eq!(nv12.as_ptr(), cap_ptr);

        // Exact round-trip i420_to_nv12 -> nv12_to_i420 (limited range).
        let mut round_trip = I420Frame::default();
        nv12_to_i420(&nv12, 4, 2, ColorRange::Limited, &mut round_trip).unwrap();
        assert_eq!(round_trip, tight);

        // Padded strides (stride_y=8, stride_c=4) ignore padding bytes completely.
        let mut padded = I420Frame::default();
        padded.resize_with_strides(4, 2, 8, 4).unwrap();
        {
            let (y, u, v) = padded.planes_mut();
            y.fill(0xEE);
            y[..4].copy_from_slice(&[16, 81, 145, 235]);
            y[8..12].copy_from_slice(&[41, 126, 190, 220]);
            u.fill(0xDD);
            u[..2].copy_from_slice(&[90, 54]);
            v.fill(0xCC);
            v[..2].copy_from_slice(&[240, 34]);
        }
        i420_to_nv12(&padded, &mut nv12);
        assert_eq!(
            nv12,
            vec![16, 81, 145, 235, 41, 126, 190, 220, 90, 240, 54, 34]
        );

        // Odd dimensions drop the trailing unpaired pixel/row to match 4:2:0 NV12 packing.
        let mut odd = I420Frame::new(3, 3).unwrap();
        {
            let (y, u, v) = odd.planes_mut();
            y.copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9]);
            u.copy_from_slice(&[10, 11, 12, 13]);
            v.copy_from_slice(&[20, 21, 22, 23]);
        }
        i420_to_nv12(&odd, &mut nv12);
        assert_eq!(nv12, vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 20]);

        // Degenerate 1x1, 1x2, and 2x1 frames emit only the Y plane with no panic.
        for (w, h, y_vals) in [
            (1_u32, 1_u32, vec![42_u8]),
            (1, 2, vec![17, 29]),
            (2, 1, vec![55, 88]),
        ] {
            let mut thin = I420Frame::new(w, h).unwrap();
            thin.planes_mut().0.copy_from_slice(&y_vals);
            i420_to_nv12(&thin, &mut nv12);
            assert_eq!(nv12, y_vals);
        }
    }

    #[test]
    fn grey8_handles_brio_340x340_ir_and_padded_even_strides() {
        let mut ir = vec![0_u8; 340 * 340];
        for (idx, px) in ir.iter_mut().enumerate() {
            *px = u8::try_from(idx % 256).unwrap();
        }
        let mut dst = I420Frame::default();
        grey8_to_i420(&ir, 340, 340, ColorRange::Full, &mut dst).unwrap();
        assert_eq!((dst.width(), dst.height()), (340, 340));
        assert_eq!((dst.chroma_width(), dst.chroma_height()), (170, 170));
        assert_eq!(dst.y_row(0).unwrap()[0], 16);
        assert_eq!(dst.y_row(0).unwrap()[255], 235);
        assert!(dst.u().iter().chain(dst.v()).all(|&c| c == 128));

        // Caller-padded even strides (352 luma, 176 chroma) are preserved when dimensions match.
        let mut padded = I420Frame::default();
        padded.resize_with_strides(340, 340, 352, 176).unwrap();
        grey8_to_i420(&ir, 340, 340, ColorRange::Limited, &mut padded).unwrap();
        assert_eq!((padded.stride_y(), padded.stride_c()), (352, 176));
        assert_eq!(padded.y_row(0).unwrap(), &ir[..340]);
        assert_eq!(padded.y_row(339).unwrap(), &ir[339 * 340..]);
        assert!(padded.u().iter().chain(padded.v()).all(|&c| c == 128));
    }

    #[test]
    fn y16_extracts_le_msb_for_full_and_limited_ranges() {
        // 3x2 little-endian u16: [0x00FF, 0x8055, 0xFF00; 0x10AA, 0x7E01, 0xEBFE]
        let samples: [u16; 6] = [0x00FF, 0x8055, 0xFF00, 0x10AA, 0x7E01, 0xEBFE];
        let mut bytes = Vec::with_capacity(12);
        for s in samples {
            bytes.extend_from_slice(&s.to_le_bytes());
        }
        let mut dst = I420Frame::default();
        y16_to_i420(&bytes, 3, 2, ColorRange::Full, &mut dst).unwrap();
        assert_eq!(
            dst.y_row(0).unwrap(),
            &[limited_luma(0x00), limited_luma(0x80), limited_luma(0xFF)]
        );
        assert_eq!(
            dst.y_row(1).unwrap(),
            &[limited_luma(0x10), limited_luma(0x7E), limited_luma(0xEB)]
        );
        assert!(dst.u().iter().chain(dst.v()).all(|&c| c == 128));

        // Same width, different height triggers resize via `dst.height() != height`.
        let small: Vec<u8> = [0x1000_u16, 0x7E55, 0xEBFF]
            .into_iter()
            .cycle()
            .take(9)
            .flat_map(u16::to_le_bytes)
            .collect();
        y16_to_i420(&small, 3, 3, ColorRange::Limited, &mut dst).unwrap();
        assert_eq!((dst.width(), dst.height()), (3, 3));
        assert_eq!(dst.y_row(0).unwrap(), &[0x10, 0x7E, 0xEB]);
        assert_eq!(dst.y_row(2).unwrap(), &[0x10, 0x7E, 0xEB]);
    }

    #[test]
    fn converters_reject_invalid_inputs_without_mutating_dst() {
        let mut dst = I420Frame::new(4, 4).unwrap();
        let before = dst.clone();

        assert_eq!(
            yuyv_to_i420(&[0; 12], 3, 2, ColorRange::Limited, &mut dst),
            Err(FrameError::OddDimensions {
                width: 3,
                height: 2
            })
        );
        assert_eq!(
            nv12_to_i420(&[0; 9], 2, 3, ColorRange::Limited, &mut dst),
            Err(FrameError::OddDimensions {
                width: 2,
                height: 3
            })
        );
        assert_eq!(
            grey8_to_i420(&[0; 3], 2, 2, ColorRange::Full, &mut dst),
            Err(FrameError::ByteLengthMismatch {
                expected: 4,
                actual: 3
            })
        );
        assert_eq!(
            y16_to_i420(&[], MAX_DIMENSION + 1, 2, ColorRange::Full, &mut dst),
            Err(FrameError::InvalidDimensions {
                width: MAX_DIMENSION + 1,
                height: 2
            })
        );
        assert_eq!(dst, before);
    }

    #[test]
    fn frame_to_i420_dispatches_all_variants_and_propagates_errors() {
        let mut jpeg_bytes = Vec::new();
        let mut enc = JpegEncoder::new(&mut jpeg_bytes, 100);
        enc.set_sampling_factor(SamplingFactor::F_2_2);
        enc.encode(&[255_u8, 0, 0].repeat(16 * 16), 16, 16, ColorType::Rgb)
            .unwrap();

        let mut decoder = JpegDecoder::new();
        let mut dst = I420Frame::default();

        let jpeg_payload = FramePayload::jpeg(Arc::from(jpeg_bytes), 16, 16).unwrap();
        frame_to_i420(&jpeg_payload, &mut decoder, &mut dst).unwrap();
        assert_eq!((dst.width(), dst.height()), (16, 16));
        assert!(sample(&dst, 8, 8)[0].abs_diff(81) <= 2);

        let yuyv_payload = FramePayload::yuyv(
            Arc::from([16, 128, 235, 128].repeat(2)),
            2,
            2,
            ColorRange::Limited,
        )
        .unwrap();
        frame_to_i420(&yuyv_payload, &mut decoder, &mut dst).unwrap();
        assert_eq!(sample(&dst, 0, 0), [16, 128, 128]);
        assert_eq!(sample(&dst, 1, 0), [235, 128, 128]);

        let nv12_payload = FramePayload::nv12(
            Arc::from([16, 16, 235, 235, 90, 240]),
            2,
            2,
            ColorRange::Limited,
        )
        .unwrap();
        frame_to_i420(&nv12_payload, &mut decoder, &mut dst).unwrap();
        assert_eq!(sample(&dst, 0, 0), [16, 90, 240]);
        assert_eq!(sample(&dst, 1, 1), [235, 90, 240]);

        let grey_payload =
            FramePayload::grey8(Arc::from([0, 255, 255, 0]), 2, 2, ColorRange::Full).unwrap();
        frame_to_i420(&grey_payload, &mut decoder, &mut dst).unwrap();
        assert_eq!(sample(&dst, 0, 0), [16, 128, 128]);
        assert_eq!(sample(&dst, 1, 0), [235, 128, 128]);

        let y16_payload = FramePayload::y16(
            Arc::from([0x00, 0x00, 0xFF, 0xFF, 0xAA, 0x00, 0x55, 0xFF]),
            2,
            2,
            ColorRange::Full,
        )
        .unwrap();
        frame_to_i420(&y16_payload, &mut decoder, &mut dst).unwrap();
        assert_eq!(sample(&dst, 0, 0), [16, 128, 128]);
        assert_eq!(sample(&dst, 1, 0), [235, 128, 128]);

        // Unvalidated enum variants fail cleanly via JpegError::Frame / JpegError::Malformed.
        let bad_jpeg = FramePayload::Jpeg {
            bytes: Arc::from(b"not a jpeg".as_slice()),
            width: 4,
            height: 4,
        };
        assert!(matches!(
            frame_to_i420(&bad_jpeg, &mut decoder, &mut dst),
            Err(JpegError::Malformed(_))
        ));
        let bad_raw = FramePayload::Yuyv {
            bytes: Arc::from([0_u8; 3]),
            width: 2,
            height: 2,
            range: ColorRange::Limited,
        };
        assert!(matches!(
            frame_to_i420(&bad_raw, &mut decoder, &mut dst),
            Err(JpegError::Frame(FrameError::ByteLengthMismatch {
                expected: 8,
                actual: 3
            }))
        ));
    }

    proptest! {
        #[test]
        fn raw_converters_never_panic_on_arbitrary_bytes_and_dimensions(
            data in proptest::collection::vec(any::<u8>(), 0..512),
            width in any::<u32>(),
            height in any::<u32>(),
            full in any::<bool>(),
        ) {
            let range = if full { ColorRange::Full } else { ColorRange::Limited };
            let mut dst = I420Frame::default();
            let _ = yuyv_to_i420(&data, width, height, range, &mut dst);
            let _ = nv12_to_i420(&data, width, height, range, &mut dst);
            let _ = grey8_to_i420(&data, width, height, range, &mut dst);
            let _ = y16_to_i420(&data, width, height, range, &mut dst);
        }

        #[test]
        fn raw_converters_never_panic_on_valid_small_frames(
            half_w in 1_u32..=16,
            half_h in 1_u32..=16,
            seed in any::<u8>(),
            full in any::<bool>(),
        ) {
            let range = if full { ColorRange::Full } else { ColorRange::Limited };
            let w = half_w * 2;
            let h = half_h * 2;
            let mut dst = I420Frame::default();
            let mut decoder = JpegDecoder::new();

            let yuyv: Arc<[u8]> = Arc::from(vec![seed; (w * h * 2) as usize]);
            let p_yuyv = FramePayload::yuyv(yuyv, w, h, range).unwrap();
            prop_assert!(frame_to_i420(&p_yuyv, &mut decoder, &mut dst).is_ok());
            prop_assert_eq!((dst.width(), dst.height()), (w, h));

            let nv12: Arc<[u8]> = Arc::from(vec![seed; (w * h * 3 / 2) as usize]);
            let p_nv12 = FramePayload::nv12(nv12, w, h, range).unwrap();
            prop_assert!(frame_to_i420(&p_nv12, &mut decoder, &mut dst).is_ok());
            prop_assert_eq!((dst.width(), dst.height()), (w, h));

            let grey: Arc<[u8]> = Arc::from(vec![seed; (w * h) as usize]);
            let p_grey = FramePayload::grey8(grey, w, h, range).unwrap();
            prop_assert!(frame_to_i420(&p_grey, &mut decoder, &mut dst).is_ok());
            prop_assert_eq!((dst.width(), dst.height()), (w, h));

            let y16: Arc<[u8]> = Arc::from(vec![seed; (w * h * 2) as usize]);
            let p_y16 = FramePayload::y16(y16, w, h, range).unwrap();
            prop_assert!(frame_to_i420(&p_y16, &mut decoder, &mut dst).is_ok());
            prop_assert_eq!((dst.width(), dst.height()), (w, h));
        }
    }
}
