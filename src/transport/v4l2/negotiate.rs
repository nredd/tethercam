//! Pure V4L2 mode, pixel format, resolution, and frame-rate negotiation plus frame validation.
//!
//! References:
//! - [Linux V4L2 `VIDIOC_ENUM_FMT`, `VIDIOC_ENUM_FRAMESIZES`, `VIDIOC_ENUM_FRAMEINTERVALS`](https://docs.kernel.org/userspace-api/media/v4l/vidioc-enum-fmt.html)
//! - [RFC 2435 section 3.1.3 / 3.1.4 (JPEG RTP `<= 2040` and `% 8 == 0` dimensions)](https://datatracker.ietf.org/doc/html/rfc2435)

use std::cmp::Ordering;
use std::sync::Arc;

use super::bus::{
    FormatDesc, FourCc, FrameInterval, NegotiatedFormat, PixelFormatPreference, RawV4l2Frame,
    StreamKind, V4l2Buffer,
};
use super::{V4L2_MAX_FRAME_BYTES, V4l2Error};

/// Default target capture width in pixels for visible-light RGB streams when unset.
pub const DEFAULT_RGB_WIDTH: u32 = 1280;

/// Default target capture height in pixels for visible-light RGB streams when unset.
pub const DEFAULT_RGB_HEIGHT: u32 = 720;

/// Maximum width or height directly expressible in an RFC 2435 RTP/JPEG header (`255 * 8`).
pub const RFC2435_MAX_DIM: u32 = 2040;

/// Inputs to [`negotiate_mode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NegotiateRequest {
    /// Optional operator-requested capture dimensions `(width, height)`.
    ///
    /// When `None`, [`StreamKind::Rgb`] targets `1280x720` and [`StreamKind::Ir`] selects the
    /// largest native IR resolution advertised by the node (e.g. `340x340` on Logitech Brio).
    pub requested_dims: Option<(u32, u32)>,
    /// Target frame rate in frames per second (must be `>= 1`).
    pub requested_fps: u32,
    /// Preferred capture pixel format (`Auto` or an explicit `FourCC`).
    pub preferred_format: PixelFormatPreference,
    /// Whether the MJPEG stream is enabled (influences `Auto` format priority for RFC 2435 sizes).
    pub mjpeg_enabled: bool,
    /// Requested stream kind (`Rgb` or `Ir`).
    pub stream_kind: StreamKind,
}

impl Default for NegotiateRequest {
    fn default() -> Self {
        Self {
            requested_dims: None,
            requested_fps: 15,
            preferred_format: PixelFormatPreference::Auto,
            mjpeg_enabled: true,
            stream_kind: StreamKind::Rgb,
        }
    }
}

/// The selected V4L2 capture format, dimensions, and optional frame interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NegotiatedPlan {
    /// Chosen pixel format `FourCC`.
    pub fourcc: FourCc,
    /// Chosen width in pixels.
    pub width: u32,
    /// Chosen height in pixels.
    pub height: u32,
    /// Chosen frame interval (`None` when the driver did not advertise discrete intervals).
    pub interval: Option<FrameInterval>,
}

/// Resolution-closeness key for comparing two candidate sizes against `(target_w, target_h)`.
///
/// Smaller keys win:
/// 0. Exact `(w, h) == (target_w, target_h)`
/// 1. Smallest `w >= target_w && h >= target_h` (by area, then Manhattan distance)
/// 2. Largest `w <= target_w && h <= target_h` (by descending area, then Manhattan distance)
/// 3. Nearest mixed-axis size (by Manhattan distance, then area difference)
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ResolutionKey {
    tier: u8,
    primary: u64,
    secondary: u64,
    width: u32,
    height: u32,
}

impl ResolutionKey {
    fn for_target(width: u32, height: u32, target_w: u32, target_h: u32) -> Self {
        let area = u64::from(width) * u64::from(height);
        let target_area = u64::from(target_w) * u64::from(target_h);
        let manhattan = u64::from(width.abs_diff(target_w)) + u64::from(height.abs_diff(target_h));
        if width == target_w && height == target_h {
            Self {
                tier: 0,
                primary: 0,
                secondary: 0,
                width,
                height,
            }
        } else if width >= target_w && height >= target_h {
            Self {
                tier: 1,
                primary: area,
                secondary: manhattan,
                width,
                height,
            }
        } else if width <= target_w && height <= target_h {
            Self {
                tier: 2,
                primary: u64::MAX - area,
                secondary: manhattan,
                width,
                height,
            }
        } else {
            Self {
                tier: 3,
                primary: manhattan,
                secondary: area.abs_diff(target_area),
                width,
                height,
            }
        }
    }

    /// Key for `StreamKind::Ir` with no explicit requested dimensions: prefer the largest native
    /// resolution.
    fn largest_native(width: u32, height: u32) -> Self {
        let area = u64::from(width) * u64::from(height);
        Self {
            tier: 0,
            primary: u64::MAX - area,
            secondary: 0,
            width,
            height,
        }
    }
}

/// Return whether a `(fourcc, width, height)` size is structurally valid and fits within
/// [`V4L2_MAX_FRAME_BYTES`].
fn size_is_usable(fourcc: FourCc, width: u32, height: u32) -> bool {
    if width == 0 || height == 0 {
        return false;
    }
    if fourcc.is_compressed() {
        return true;
    }
    fourcc
        .expected_raw_bytes(width, height)
        .is_some_and(|len| len <= V4L2_MAX_FRAME_BYTES)
}

/// Outcome of evaluating a frame size's discrete intervals against `requested_fps`.
///
/// Encoding the two states as an enum makes it impossible to represent a below-FPS mode without
/// a concrete maximum-FPS interval.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IntervalChoice {
    /// Achieves `requested_fps` (or the driver omitted discrete intervals, represented by `None`).
    Meets(Option<FrameInterval>),
    /// Below `requested_fps`, carrying the fastest available interval.
    BelowFps(FrameInterval),
}

impl IntervalChoice {
    const fn interval(self) -> Option<FrameInterval> {
        match self {
            Self::Meets(interval) => interval,
            Self::BelowFps(interval) => Some(interval),
        }
    }
}

/// Evaluate discrete frame intervals for a size against `requested_fps`.
///
/// - When `intervals` has no valid entries, returns [`IntervalChoice::Meets(None)`] so drivers
///   omitting `ENUM_FRAMEINTERVALS` remain eligible.
/// - When at least one interval meets `requested_fps`, picks the lowest-FPS interval that still
///   meets `requested_fps` (avoiding excess USB bandwidth).
/// - Otherwise returns [`IntervalChoice::BelowFps`] with the highest-FPS available interval.
fn pick_interval(intervals: &[FrameInterval], requested_fps: u32) -> IntervalChoice {
    let mut best_meeting: Option<FrameInterval> = None;
    let mut fastest: Option<FrameInterval> = None;

    for &interval in intervals {
        if !interval.is_valid() {
            continue;
        }
        if fastest.is_none_or(|cur| interval.cmp_fps(cur) == Ordering::Greater) {
            fastest = Some(interval);
        }
        if interval.meets_fps(requested_fps)
            && best_meeting.is_none_or(|cur| interval.cmp_fps(cur) == Ordering::Less)
        {
            best_meeting = Some(interval);
        }
    }

    if let Some(meeting) = best_meeting {
        IntervalChoice::Meets(Some(meeting))
    } else if let Some(fast) = fastest {
        IntervalChoice::BelowFps(fast)
    } else {
        IntervalChoice::Meets(None)
    }
}

/// Ordered candidate pixel formats derived from `request` and `target_dims`.
enum FormatTargets {
    /// Automatic priority order (static slice, zero allocation).
    Auto(&'static [FourCc]),
    /// Explicitly requested single pixel format.
    Explicit(FourCc),
}

impl FormatTargets {
    fn as_slice(&self) -> &[FourCc] {
        match self {
            Self::Auto(slice) => slice,
            Self::Explicit(fourcc) => std::slice::from_ref(fourcc),
        }
    }
}

/// Compute the ordered `FourCC` targets for `request` and `target_dims`.
fn format_targets(
    request: &NegotiateRequest, target_dims: Option<(u32, u32)>,
) -> Result<FormatTargets, V4l2Error> {
    const IR_AUTO: &[FourCc] = &[FourCc::GREY, FourCc::Y16];
    const RGB_MJPEG_FIRST: &[FourCc] = &[FourCc::MJPG, FourCc::NV12, FourCc::YUYV];
    const RGB_RAW_FIRST: &[FourCc] = &[FourCc::NV12, FourCc::YUYV, FourCc::MJPG];

    match (request.stream_kind, request.preferred_format) {
        (StreamKind::Ir, PixelFormatPreference::Auto) => Ok(FormatTargets::Auto(IR_AUTO)),
        (StreamKind::Ir, PixelFormatPreference::Grey) => Ok(FormatTargets::Explicit(FourCc::GREY)),
        (StreamKind::Ir, PixelFormatPreference::Mjpeg) => Err(V4l2Error::UnsupportedFormat {
            fourcc: FourCc::MJPG,
        }),
        (StreamKind::Ir, PixelFormatPreference::Yuyv) => Err(V4l2Error::UnsupportedFormat {
            fourcc: FourCc::YUYV,
        }),
        (StreamKind::Ir, PixelFormatPreference::Nv12) => Err(V4l2Error::UnsupportedFormat {
            fourcc: FourCc::NV12,
        }),
        (StreamKind::Rgb, PixelFormatPreference::Grey) => Err(V4l2Error::UnsupportedFormat {
            fourcc: FourCc::GREY,
        }),
        (StreamKind::Rgb, PixelFormatPreference::Mjpeg) => {
            Ok(FormatTargets::Explicit(FourCc::MJPG))
        }
        (StreamKind::Rgb, PixelFormatPreference::Yuyv) => Ok(FormatTargets::Explicit(FourCc::YUYV)),
        (StreamKind::Rgb, PixelFormatPreference::Nv12) => Ok(FormatTargets::Explicit(FourCc::NV12)),
        (StreamKind::Rgb, PixelFormatPreference::Auto) => {
            let (tw, th) = target_dims.unwrap_or((DEFAULT_RGB_WIDTH, DEFAULT_RGB_HEIGHT));
            let direct_mjpeg = request.mjpeg_enabled
                && tw <= RFC2435_MAX_DIM
                && th <= RFC2435_MAX_DIM
                && tw.is_multiple_of(8)
                && th.is_multiple_of(8);
            if direct_mjpeg {
                Ok(FormatTargets::Auto(RGB_MJPEG_FIRST))
            } else {
                Ok(FormatTargets::Auto(RGB_RAW_FIRST))
            }
        }
    }
}

/// One scored `(format, size)` candidate evaluated by [`negotiate_mode`].
struct ScoredCandidate {
    interval_choice: IntervalChoice,
    resolution: ResolutionKey,
    format_rank: usize,
    plan: NegotiatedPlan,
}

impl ScoredCandidate {
    /// Whether `self` outranks `best` under the unified mode-negotiation order:
    /// 1. Modes meeting `requested_fps` beat sub-FPS modes.
    /// 2. Closer resolution match to target dimensions wins.
    /// 3. Among sub-FPS modes, higher maximum FPS wins.
    /// 4. Higher-priority pixel format (`format_rank`) wins.
    /// 5. Among tied meeting modes, the slower known interval (closest to `requested_fps`) wins.
    fn is_better_than(&self, best: &Self) -> bool {
        match (self.interval_choice, best.interval_choice) {
            (IntervalChoice::Meets(_), IntervalChoice::BelowFps(_)) => true,
            (IntervalChoice::BelowFps(_), IntervalChoice::Meets(_)) => false,
            (IntervalChoice::Meets(cand_iv), IntervalChoice::Meets(best_iv)) => {
                match self.resolution.cmp(&best.resolution) {
                    Ordering::Less => true,
                    Ordering::Greater => false,
                    Ordering::Equal => {
                        if self.format_rank != best.format_rank {
                            return false;
                        }
                        match (cand_iv, best_iv) {
                            (Some(lhs), Some(rhs)) => lhs.cmp_fps(rhs) == Ordering::Less,
                            (Some(_), None) => true,
                            (None, _) => false,
                        }
                    }
                }
            }
            (IntervalChoice::BelowFps(cand_max), IntervalChoice::BelowFps(best_max)) => {
                match self.resolution.cmp(&best.resolution) {
                    Ordering::Less => true,
                    Ordering::Greater => false,
                    Ordering::Equal => cand_max.cmp_fps(best_max) == Ordering::Greater,
                }
            }
        }
    }
}

/// Negotiate the best `(FourCC, width, height, interval)` plan from a device's advertised formats.
///
/// # Errors
///
/// - [`V4l2Error::InvalidSelector`] if `requested_fps == 0` or `requested_dims` contains a zero
/// - [`V4l2Error::UnsupportedFormat`] if an explicit `preferred_format` is incompatible with
///   `stream_kind` or not advertised with any usable size
/// - [`V4l2Error::NoSupportedFormat`] if no advertised format is supported for `stream_kind`
pub fn negotiate_mode(
    formats: &[FormatDesc], request: &NegotiateRequest,
) -> Result<NegotiatedPlan, V4l2Error> {
    if request.requested_fps == 0 {
        return Err(V4l2Error::InvalidSelector(
            "requested_fps must be at least 1",
        ));
    }
    if let Some((w, h)) = request.requested_dims
        && (w == 0 || h == 0)
    {
        return Err(V4l2Error::InvalidSelector(
            "requested dimensions must be non-zero",
        ));
    }

    let target_dims = match (request.stream_kind, request.requested_dims) {
        (StreamKind::Rgb, None) => Some((DEFAULT_RGB_WIDTH, DEFAULT_RGB_HEIGHT)),
        (_, dims) => dims,
    };
    let targets = format_targets(request, target_dims)?;

    let mut best: Option<ScoredCandidate> = None;

    for (format_rank, &fourcc) in targets.as_slice().iter().enumerate() {
        for desc in formats.iter().filter(|d| d.fourcc == fourcc) {
            for size in &desc.sizes {
                if !size_is_usable(fourcc, size.width, size.height) {
                    continue;
                }
                let resolution = match target_dims {
                    Some((tw, th)) => ResolutionKey::for_target(size.width, size.height, tw, th),
                    None => ResolutionKey::largest_native(size.width, size.height),
                };
                let interval_choice = pick_interval(&size.intervals, request.requested_fps);
                let candidate = ScoredCandidate {
                    interval_choice,
                    resolution,
                    format_rank,
                    plan: NegotiatedPlan {
                        fourcc,
                        width: size.width,
                        height: size.height,
                        interval: interval_choice.interval(),
                    },
                };
                if best
                    .as_ref()
                    .is_none_or(|current| candidate.is_better_than(current))
                {
                    best = Some(candidate);
                }
            }
        }
    }

    if let Some(winner) = best {
        return Ok(winner.plan);
    }

    match targets {
        FormatTargets::Explicit(fourcc) => Err(V4l2Error::UnsupportedFormat { fourcc }),
        FormatTargets::Auto(_) => Err(V4l2Error::NoSupportedFormat),
    }
}

/// Validate the active [`NegotiatedFormat`] returned by the driver from `VIDIOC_S_FMT`.
///
/// Drivers are permitted by V4L2 to adjust requested dimensions or even pixel formats; this check
/// ensures the confirmed mode is supported, matches `stream_kind`, has non-zero dimensions and
/// image size, and has a bounded uncompressed frame size.
///
/// # Errors
///
/// Returns [`V4l2Error::UnsupportedFormat`], [`V4l2Error::InvalidFrame`], or
/// [`V4l2Error::FrameTooLarge`].
pub fn validate_negotiated_format(
    negotiated: &NegotiatedFormat, stream_kind: StreamKind,
) -> Result<(), V4l2Error> {
    let kind_ok = match stream_kind {
        StreamKind::Rgb => negotiated.fourcc.is_color_format(),
        StreamKind::Ir => negotiated.fourcc.is_ir_format(),
    };
    if !kind_ok {
        return Err(V4l2Error::UnsupportedFormat {
            fourcc: negotiated.fourcc,
        });
    }
    if negotiated.width == 0 || negotiated.height == 0 {
        return Err(V4l2Error::InvalidFrame(
            "driver negotiated zero frame dimensions",
        ));
    }
    if negotiated.size_image == 0 {
        return Err(V4l2Error::InvalidFrame("driver negotiated zero size"));
    }
    if !negotiated.fourcc.is_compressed() {
        let Some(expected) = negotiated
            .fourcc
            .expected_raw_bytes(negotiated.width, negotiated.height)
        else {
            return Err(V4l2Error::InvalidFrame(
                "driver negotiated unusable raw dimensions",
            ));
        };
        if expected > V4L2_MAX_FRAME_BYTES {
            return Err(V4l2Error::FrameTooLarge {
                len: expected,
                max: V4L2_MAX_FRAME_BYTES,
            });
        }
    }
    Ok(())
}

/// Strip driver row padding (`bytesperline` greater than the packed row) from a raw buffer.
///
/// `packed_len` is the packed frame size for `format`. `NV12` chroma rows share the luma stride.
/// Returns [`V4l2Error::InvalidFrame`] unless `bytes` is exactly `bytes_per_line * rows` long
/// with `bytes_per_line` larger than the packed row.
fn repack_padded(
    format: &NegotiatedFormat, packed_len: usize, bytes: &[u8],
) -> Result<Vec<u8>, V4l2Error> {
    // Row bytes from a two-row frame (`NV12` spans three rows of equal stride per two lines).
    let two_lines = format
        .fourcc
        .expected_raw_bytes(format.width, 2)
        .unwrap_or_default();
    let rows_per_two_lines = if format.fourcc == FourCc::NV12 { 3 } else { 2 };
    let row_bytes = two_lines / rows_per_two_lines;
    if row_bytes == 0 {
        return Err(V4l2Error::InvalidFrame(
            "raw frame byte length does not match negotiated dimensions",
        ));
    }
    let rows = packed_len.div_ceil(row_bytes);
    let stride = usize::try_from(format.bytes_per_line).unwrap_or(usize::MAX);
    if stride <= row_bytes || stride.checked_mul(rows) != Some(bytes.len()) {
        return Err(V4l2Error::InvalidFrame(
            "raw frame byte length does not match negotiated dimensions",
        ));
    }
    let mut out = Vec::with_capacity(packed_len);
    for row in bytes.chunks_exact(stride) {
        for packed in row.chunks_exact(row_bytes).take(1) {
            out.extend_from_slice(packed);
        }
    }
    Ok(out)
}

/// Validate a dequeued [`V4l2Buffer`] against the active [`NegotiatedFormat`].
///
/// Enforces non-empty buffers, the [`V4L2_MAX_FRAME_BYTES`] cap, JPEG SOI marker presence for
/// `MJPG`, and either packed or `bytesperline`-padded byte lengths for raw formats (`YUYV`, `NV12`, `GREY`,
/// `Y16 `); padded rows are repacked.
///
/// # Errors
///
/// Returns [`V4l2Error::InvalidFrame`] or [`V4l2Error::FrameTooLarge`].
pub fn validate_frame(
    format: &NegotiatedFormat, buffer: V4l2Buffer,
) -> Result<RawV4l2Frame, V4l2Error> {
    if buffer.bytes.is_empty() {
        return Err(V4l2Error::InvalidFrame("empty frame buffer"));
    }
    if buffer.bytes.len() > V4L2_MAX_FRAME_BYTES {
        return Err(V4l2Error::FrameTooLarge {
            len: buffer.bytes.len(),
            max: V4L2_MAX_FRAME_BYTES,
        });
    }
    let mut packed: Option<Vec<u8>> = None;
    if format.fourcc.is_compressed() {
        if !buffer.bytes.starts_with(&[0xFF, 0xD8]) {
            return Err(V4l2Error::InvalidFrame("MJPEG frame missing SOI marker"));
        }
    } else {
        let Some(expected) = format
            .fourcc
            .expected_raw_bytes(format.width, format.height)
        else {
            return Err(V4l2Error::InvalidFrame(
                "invalid raw dimensions in negotiated format",
            ));
        };
        if buffer.bytes.len() != expected {
            packed = Some(repack_padded(format, expected, &buffer.bytes)?);
        }
    }
    Ok(RawV4l2Frame {
        fourcc: format.fourcc,
        width: format.width,
        height: format.height,
        quantization: format.quantization,
        bytes: packed.map_or(buffer.bytes, Arc::from),
        sequence: buffer.sequence,
        timestamp_us: buffer.timestamp_us,
    })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::transport::v4l2::bus::{FrameSizeDesc, Quantization};
    use crate::transport::v4l2::sim::brio_rgb_formats;

    fn fps(den: u32) -> FrameInterval {
        FrameInterval {
            numerator: 1,
            denominator: den,
        }
    }

    fn size(width: u32, height: u32, rates: &[u32]) -> FrameSizeDesc {
        FrameSizeDesc {
            width,
            height,
            intervals: rates.iter().copied().map(fps).collect(),
        }
    }

    fn brio_usb2_rgb_formats() -> Vec<FormatDesc> {
        brio_rgb_formats(false)
    }

    fn brio_usb3_rgb_formats() -> Vec<FormatDesc> {
        brio_rgb_formats(true)
    }

    #[test]
    fn brio_usb2_negotiation_avoids_slow_yuyv_even_when_mjpeg_disabled() {
        let formats = brio_usb2_rgb_formats();

        // Default 1280x720@15 with mjpeg enabled -> MJPG 1280x720@30 (not 60).
        let plan = negotiate_mode(&formats, &NegotiateRequest::default()).expect("default plan");
        assert_eq!(plan.fourcc, FourCc::MJPG);
        assert_eq!((plan.width, plan.height), (1280, 720));
        assert_eq!(plan.interval, Some(fps(30)));

        // H.264-only (mjpeg_enabled = false) at 15 fps: YUYV is only 10 fps so MJPG@30 still wins!
        let h264_only = NegotiateRequest {
            mjpeg_enabled: false,
            ..NegotiateRequest::default()
        };
        let plan = negotiate_mode(&formats, &h264_only).expect("h264 fallback");
        assert_eq!(plan.fourcc, FourCc::MJPG);
        assert_eq!((plan.width, plan.height), (1280, 720));
        assert_eq!(plan.interval, Some(fps(30)));

        // 1920x1080 (both <= 2040 and % 8 == 0) at 15 fps on USB 2.0: YUYV is 5 fps so MJPG@30 wins.
        let full_hd = NegotiateRequest {
            requested_dims: Some((1920, 1080)),
            requested_fps: 15,
            ..NegotiateRequest::default()
        };
        let plan = negotiate_mode(&formats, &full_hd).expect("1080p usb2");
        assert_eq!(plan.fourcc, FourCc::MJPG);
        assert_eq!((plan.width, plan.height), (1920, 1080));
        assert_eq!(plan.interval, Some(fps(30)));

        // If operator only asks for 5 fps and mjpeg_enabled = false, YUYV@10 beats MJPG@30.
        let low_fps = NegotiateRequest {
            requested_fps: 5,
            mjpeg_enabled: false,
            ..NegotiateRequest::default()
        };
        let plan = negotiate_mode(&formats, &low_fps).expect("low fps yuyv");
        assert_eq!(plan.fourcc, FourCc::YUYV);
        assert_eq!(plan.interval, Some(fps(10)));
    }

    #[test]
    fn brio_usb3_prefers_nv12_when_mjpeg_off_or_non_rfc2435_and_mjpeg_for_4k() {
        let formats = brio_usb3_rgb_formats();

        // 1280x720 with mjpeg_enabled = true -> MJPG (direct RFC 2435 size).
        let plan = negotiate_mode(&formats, &NegotiateRequest::default()).expect("usb3 720p mjpg");
        assert_eq!(plan.fourcc, FourCc::MJPG);
        assert_eq!(plan.interval, Some(fps(30)));

        // 1280x720 with mjpeg_enabled = false -> NV12 > YUYV > MJPG.
        let plan = negotiate_mode(
            &formats,
            &NegotiateRequest {
                mjpeg_enabled: false,
                ..NegotiateRequest::default()
            },
        )
        .expect("usb3 720p nv12");
        assert_eq!(plan.fourcc, FourCc::NV12);
        assert_eq!(plan.interval, Some(fps(30)));

        // 1920x1080 (both <= 2040 and % 8 == 0) with mjpeg_enabled = true -> MJPG;
        // non-multiple-of-8 size (e.g. 1366x768) -> NV12 > YUYV > MJPG even with mjpeg_enabled.
        let plan = negotiate_mode(
            &formats,
            &NegotiateRequest {
                requested_dims: Some((1920, 1080)),
                ..NegotiateRequest::default()
            },
        )
        .expect("usb3 1080p mjpg");
        assert_eq!(plan.fourcc, FourCc::MJPG);
        assert_eq!((plan.width, plan.height), (1920, 1080));

        let plan = negotiate_mode(
            &formats,
            &NegotiateRequest {
                requested_dims: Some((1366, 768)),
                ..NegotiateRequest::default()
            },
        )
        .expect("usb3 non-mult8 nv12");
        assert_eq!(plan.fourcc, FourCc::NV12);
        assert_eq!((plan.width, plan.height), (1920, 1080));

        // 4K 3840x2160 (> 2040) at 15 fps -> priority NV12 > YUYV > MJPG, but NV12/YUYV are
        // only 5 fps so MJPG@30 still wins!
        let plan = negotiate_mode(
            &formats,
            &NegotiateRequest {
                requested_dims: Some((3840, 2160)),
                requested_fps: 15,
                ..NegotiateRequest::default()
            },
        )
        .expect("usb3 4k mjpg");
        assert_eq!(plan.fourcc, FourCc::MJPG);
        assert_eq!((plan.width, plan.height), (3840, 2160));
        assert_eq!(plan.interval, Some(fps(30)));
    }

    #[test]
    fn ir_negotiation_and_explicit_preferences() {
        let ir_formats = vec![
            FormatDesc {
                fourcc: FourCc::Y16,
                description: "16-bit Greyscale".into(),
                sizes: vec![size(340, 340, &[30])],
            },
            FormatDesc {
                fourcc: FourCc::GREY,
                description: "8-bit Greyscale".into(),
                sizes: vec![size(340, 340, &[30])],
            },
        ];

        // Auto IR prefers GREY over Y16 at native 340x340.
        let plan = negotiate_mode(
            &ir_formats,
            &NegotiateRequest {
                stream_kind: StreamKind::Ir,
                ..NegotiateRequest::default()
            },
        )
        .expect("ir auto");
        assert_eq!(plan.fourcc, FourCc::GREY);
        assert_eq!((plan.width, plan.height), (340, 340));
        assert_eq!(plan.interval, Some(fps(30)));

        // Explicit Grey works on IR; incompatible preferences fail with UnsupportedFormat.
        let plan = negotiate_mode(
            &ir_formats,
            &NegotiateRequest {
                stream_kind: StreamKind::Ir,
                preferred_format: PixelFormatPreference::Grey,
                ..NegotiateRequest::default()
            },
        )
        .expect("ir grey");
        assert_eq!(plan.fourcc, FourCc::GREY);

        for (stream_kind, preferred_format, expected) in [
            (StreamKind::Ir, PixelFormatPreference::Mjpeg, FourCc::MJPG),
            (StreamKind::Ir, PixelFormatPreference::Yuyv, FourCc::YUYV),
            (StreamKind::Ir, PixelFormatPreference::Nv12, FourCc::NV12),
            (StreamKind::Rgb, PixelFormatPreference::Grey, FourCc::GREY),
        ] {
            let err = negotiate_mode(
                &ir_formats,
                &NegotiateRequest {
                    preferred_format,
                    stream_kind,
                    ..NegotiateRequest::default()
                },
            )
            .expect_err("incompatible");
            assert_eq!(err, V4l2Error::UnsupportedFormat { fourcc: expected });
        }

        // Explicit absent format on RGB returns UnsupportedFormat.
        let usb2 = brio_usb2_rgb_formats();
        assert_eq!(
            negotiate_mode(
                &usb2,
                &NegotiateRequest {
                    preferred_format: PixelFormatPreference::Nv12,
                    ..NegotiateRequest::default()
                }
            ),
            Err(V4l2Error::UnsupportedFormat {
                fourcc: FourCc::NV12
            })
        );
        assert_eq!(
            negotiate_mode(
                &usb2,
                &NegotiateRequest {
                    preferred_format: PixelFormatPreference::Mjpeg,
                    ..NegotiateRequest::default()
                }
            )
            .expect("explicit mjpeg")
            .fourcc,
            FourCc::MJPG
        );
        assert_eq!(
            negotiate_mode(
                &usb2,
                &NegotiateRequest {
                    preferred_format: PixelFormatPreference::Yuyv,
                    ..NegotiateRequest::default()
                }
            )
            .expect("explicit yuyv")
            .fourcc,
            FourCc::YUYV
        );
    }

    #[test]
    fn closest_resolution_tiers_and_unachievable_fps_tiebreakers() {
        // Test smallest >= requested, largest <= requested, and mixed-axis fallback.
        let formats = vec![FormatDesc {
            fourcc: FourCc::MJPG,
            description: "MJPG".into(),
            sizes: vec![
                size(0, 720, &[30]),
                size(640, 480, &[30]),
                size(1600, 900, &[30]),
                size(1920, 1080, &[30]),
            ],
        }];
        let plan = negotiate_mode(
            &formats,
            &NegotiateRequest {
                requested_dims: Some((1280, 720)),
                ..NegotiateRequest::default()
            },
        )
        .expect("smallest >=");
        assert_eq!((plan.width, plan.height), (1600, 900));

        // Only smaller sizes -> largest <= requested.
        let small = vec![FormatDesc {
            fourcc: FourCc::MJPG,
            description: "MJPG".into(),
            sizes: vec![size(320, 240, &[30]), size(640, 480, &[30])],
        }];
        let plan = negotiate_mode(
            &small,
            &NegotiateRequest {
                requested_dims: Some((1280, 720)),
                ..NegotiateRequest::default()
            },
        )
        .expect("largest <=");
        assert_eq!((plan.width, plan.height), (640, 480));

        // Mixed-axis (one larger, one smaller) picks closest Manhattan distance.
        let mixed = vec![FormatDesc {
            fourcc: FourCc::MJPG,
            description: "MJPG".into(),
            sizes: vec![size(1920, 480, &[30]), size(1400, 600, &[30])],
        }];
        let plan = negotiate_mode(
            &mixed,
            &NegotiateRequest {
                requested_dims: Some((1280, 720)),
                ..NegotiateRequest::default()
            },
        )
        .expect("mixed axis");
        assert_eq!((plan.width, plan.height), (1400, 600));

        // Unachievable FPS (120 fps) compares max FPS across formats and picks highest (60 > 10).
        let usb2 = brio_usb2_rgb_formats();
        let plan = negotiate_mode(
            &usb2,
            &NegotiateRequest {
                requested_fps: 120,
                mjpeg_enabled: false,
                ..NegotiateRequest::default()
            },
        )
        .expect("unachievable fps");
        assert_eq!(plan.fourcc, FourCc::MJPG);
        assert_eq!(plan.interval, Some(fps(60)));
    }

    #[test]
    fn duplicate_sizes_within_one_format_pick_best_interval() {
        // Duplicate sizes within one format compare meets_fps and max FPS; empty/invalid intervals.
        let dup = vec![
            FormatDesc {
                fourcc: FourCc::NV12,
                description: "NV12".into(),
                sizes: vec![
                    FrameSizeDesc {
                        width: 1280,
                        height: 720,
                        intervals: vec![FrameInterval {
                            numerator: 0,
                            denominator: 30,
                        }],
                    },
                    size(1280, 720, &[10]),
                    size(1280, 720, &[60, 30]),
                    size(1280, 720, &[60]),
                    FrameSizeDesc {
                        width: 1280,
                        height: 720,
                        intervals: Vec::new(),
                    },
                ],
            },
            FormatDesc {
                fourcc: FourCc::YUYV,
                description: "YUYV".into(),
                sizes: vec![size(640, 480, &[30])],
            },
        ];
        let plan = negotiate_mode(
            &dup,
            &NegotiateRequest {
                mjpeg_enabled: false,
                requested_fps: 15,
                ..NegotiateRequest::default()
            },
        )
        .expect("dup sizes");
        assert_eq!(plan.fourcc, FourCc::NV12);
        assert_eq!(plan.interval, Some(fps(30)));

        // Duplicate sizes where neither meets requested_fps pick the higher max FPS; equal ties
        // keep the first candidate.
        let dup_slow = vec![FormatDesc {
            fourcc: FourCc::NV12,
            description: "NV12".into(),
            sizes: vec![
                size(1280, 720, &[5]),
                size(1280, 720, &[10]),
                size(1280, 720, &[10]),
            ],
        }];
        let plan = negotiate_mode(
            &dup_slow,
            &NegotiateRequest {
                requested_fps: 30,
                mjpeg_enabled: false,
                ..NegotiateRequest::default()
            },
        )
        .expect("dup slow");
        assert_eq!(plan.interval, Some(fps(10)));

        // A closer sub-FPS size inside NV12 (1280x720@10) must not shadow NV12 1920x1080@30
        // and cause fallback to lower-priority YUYV 1920x1080@30.
        let shadowed = vec![
            FormatDesc {
                fourcc: FourCc::NV12,
                description: "NV12".into(),
                sizes: vec![size(1280, 720, &[10]), size(1920, 1080, &[30])],
            },
            FormatDesc {
                fourcc: FourCc::YUYV,
                description: "YUYV".into(),
                sizes: vec![size(1920, 1080, &[30])],
            },
        ];
        let plan = negotiate_mode(
            &shadowed,
            &NegotiateRequest {
                requested_dims: Some((1280, 720)),
                requested_fps: 15,
                mjpeg_enabled: false,
                ..NegotiateRequest::default()
            },
        )
        .expect("sub-fps must not shadow meeting size");
        assert_eq!(plan.fourcc, FourCc::NV12);
        assert_eq!((plan.width, plan.height), (1920, 1080));
        assert_eq!(plan.interval, Some(fps(30)));
    }

    #[test]
    fn resolution_and_fps_cross_format_tiebreakers_and_missing_intervals() {
        // Exact resolution beats non-exact resolution across formats, and higher priority wins tie.
        let res_compare = vec![
            FormatDesc {
                fourcc: FourCc::YUYV,
                description: "YUYV".into(),
                sizes: vec![size(1280, 720, &[30])],
            },
            FormatDesc {
                fourcc: FourCc::NV12,
                description: "NV12".into(),
                sizes: vec![size(640, 480, &[30])],
            },
        ];
        let plan = negotiate_mode(
            &res_compare,
            &NegotiateRequest {
                mjpeg_enabled: false,
                ..NegotiateRequest::default()
            },
        )
        .expect("exact res wins");
        assert_eq!(plan.fourcc, FourCc::YUYV);

        // Unachievable FPS tie across two formats with same max FPS falls through to priority rank.
        let same_low_fps = vec![
            FormatDesc {
                fourcc: FourCc::YUYV,
                description: "YUYV".into(),
                sizes: vec![size(1280, 720, &[10])],
            },
            FormatDesc {
                fourcc: FourCc::NV12,
                description: "NV12".into(),
                sizes: vec![size(1280, 720, &[10])],
            },
            FormatDesc {
                fourcc: FourCc::MJPG,
                description: "MJPG".into(),
                sizes: vec![size(1280, 720, &[5])],
            },
        ];
        let plan = negotiate_mode(
            &same_low_fps,
            &NegotiateRequest {
                requested_fps: 60,
                mjpeg_enabled: false,
                ..NegotiateRequest::default()
            },
        )
        .expect("same low fps tie");
        assert_eq!(plan.fourcc, FourCc::NV12);

        // Driver with no intervals returns interval: None and still succeeds.
        let no_intervals = vec![FormatDesc {
            fourcc: FourCc::YUYV,
            description: "HDMI".into(),
            sizes: vec![FrameSizeDesc {
                width: 1280,
                height: 720,
                intervals: Vec::new(),
            }],
        }];
        let plan = negotiate_mode(&no_intervals, &NegotiateRequest::default()).expect("no iv");
        assert_eq!(plan.interval, None);
    }

    #[test]
    fn negotiate_rejects_invalid_requests_and_unsupported_or_oversized_formats() {
        let formats = brio_usb2_rgb_formats();
        assert!(matches!(
            negotiate_mode(
                &formats,
                &NegotiateRequest {
                    requested_fps: 0,
                    ..NegotiateRequest::default()
                }
            ),
            Err(V4l2Error::InvalidSelector(_))
        ));
        assert!(matches!(
            negotiate_mode(
                &formats,
                &NegotiateRequest {
                    requested_dims: Some((0, 720)),
                    ..NegotiateRequest::default()
                }
            ),
            Err(V4l2Error::InvalidSelector(_))
        ));
        assert!(matches!(
            negotiate_mode(
                &formats,
                &NegotiateRequest {
                    requested_dims: Some((1280, 0)),
                    ..NegotiateRequest::default()
                }
            ),
            Err(V4l2Error::InvalidSelector(_))
        ));

        // Only unknown or oversized raw sizes -> NoSupportedFormat.
        let unusable = vec![
            FormatDesc {
                fourcc: FourCc::new(*b"H264"),
                description: "H.264".into(),
                sizes: vec![size(1280, 720, &[30])],
            },
            FormatDesc {
                fourcc: FourCc::YUYV,
                description: "Huge YUYV".into(),
                sizes: vec![size(7680, 4320, &[30])],
            },
        ];
        assert_eq!(
            negotiate_mode(&unusable, &NegotiateRequest::default()),
            Err(V4l2Error::NoSupportedFormat)
        );
    }

    #[test]
    fn validate_negotiated_format_covers_all_guards() {
        let ok_mjpg = NegotiatedFormat {
            fourcc: FourCc::MJPG,
            width: 1280,
            height: 720,
            bytes_per_line: 0,
            size_image: 100_000,
            quantization: Quantization::Full,
            interval: Some(fps(30)),
        };
        assert_eq!(
            validate_negotiated_format(&ok_mjpg, StreamKind::Rgb),
            Ok(())
        );
        assert_eq!(
            validate_negotiated_format(&ok_mjpg, StreamKind::Ir),
            Err(V4l2Error::UnsupportedFormat {
                fourcc: FourCc::MJPG
            })
        );

        let ok_grey = NegotiatedFormat {
            fourcc: FourCc::GREY,
            width: 340,
            height: 340,
            bytes_per_line: 340,
            size_image: 115_600,
            quantization: Quantization::Full,
            interval: Some(fps(30)),
        };
        assert_eq!(validate_negotiated_format(&ok_grey, StreamKind::Ir), Ok(()));
        assert_eq!(
            validate_negotiated_format(&ok_grey, StreamKind::Rgb),
            Err(V4l2Error::UnsupportedFormat {
                fourcc: FourCc::GREY
            })
        );

        let zero_dims = NegotiatedFormat {
            width: 0,
            ..ok_mjpg
        };
        assert!(matches!(
            validate_negotiated_format(&zero_dims, StreamKind::Rgb),
            Err(V4l2Error::InvalidFrame(_))
        ));

        let zero_size_mjpg = NegotiatedFormat {
            size_image: 0,
            ..ok_mjpg
        };
        assert_eq!(
            validate_negotiated_format(&zero_size_mjpg, StreamKind::Rgb),
            Err(V4l2Error::InvalidFrame("driver negotiated zero size"))
        );
        let zero_size_grey = NegotiatedFormat {
            size_image: 0,
            ..ok_grey
        };
        assert_eq!(
            validate_negotiated_format(&zero_size_grey, StreamKind::Ir),
            Err(V4l2Error::InvalidFrame("driver negotiated zero size"))
        );

        let odd_yuyv = NegotiatedFormat {
            fourcc: FourCc::YUYV,
            width: 1281,
            height: 720,
            bytes_per_line: 2562,
            size_image: 2562 * 720,
            quantization: Quantization::Full,
            interval: None,
        };
        assert!(matches!(
            validate_negotiated_format(&odd_yuyv, StreamKind::Rgb),
            Err(V4l2Error::InvalidFrame(_))
        ));

        let huge_yuyv = NegotiatedFormat {
            fourcc: FourCc::YUYV,
            width: 7680,
            height: 4320,
            bytes_per_line: 15360,
            size_image: 15360 * 4320,
            quantization: Quantization::Full,
            interval: None,
        };
        assert!(matches!(
            validate_negotiated_format(&huge_yuyv, StreamKind::Rgb),
            Err(V4l2Error::FrameTooLarge { .. })
        ));
    }

    #[test]
    fn validate_frame_covers_all_guards() {
        let ok_mjpg = NegotiatedFormat {
            fourcc: FourCc::MJPG,
            width: 1280,
            height: 720,
            bytes_per_line: 0,
            size_image: 100_000,
            quantization: Quantization::Full,
            interval: Some(fps(30)),
        };
        let ok_grey = NegotiatedFormat {
            fourcc: FourCc::GREY,
            width: 340,
            height: 340,
            bytes_per_line: 340,
            size_image: 115_600,
            quantization: Quantization::Full,
            interval: Some(fps(30)),
        };
        let odd_yuyv = NegotiatedFormat {
            fourcc: FourCc::YUYV,
            width: 1281,
            height: 720,
            bytes_per_line: 2562,
            size_image: 2562 * 720,
            quantization: Quantization::Full,
            interval: None,
        };

        assert!(matches!(
            validate_frame(
                &ok_mjpg,
                V4l2Buffer {
                    bytes: Arc::from([]),
                    sequence: 0,
                    timestamp_us: 0,
                }
            ),
            Err(V4l2Error::InvalidFrame(_))
        ));
        assert!(matches!(
            validate_frame(
                &ok_mjpg,
                V4l2Buffer {
                    bytes: Arc::from(vec![0xFF; V4L2_MAX_FRAME_BYTES + 1]),
                    sequence: 0,
                    timestamp_us: 0,
                }
            ),
            Err(V4l2Error::FrameTooLarge { .. })
        ));
        assert!(matches!(
            validate_frame(
                &ok_mjpg,
                V4l2Buffer {
                    bytes: Arc::from([0x00, 0x01, 0x02]),
                    sequence: 0,
                    timestamp_us: 0,
                }
            ),
            Err(V4l2Error::InvalidFrame(_))
        ));
        let good_mjpg = validate_frame(
            &ok_mjpg,
            V4l2Buffer {
                bytes: Arc::from([0xFF, 0xD8, 0xFF, 0xD9]),
                sequence: 1,
                timestamp_us: 100,
            },
        )
        .expect("valid mjpeg");
        assert_eq!(good_mjpg.fourcc, FourCc::MJPG);
        assert_eq!(good_mjpg.sequence, 1);

        for (format, len) in [(&odd_yuyv, 4), (&ok_grey, 10)] {
            let buffer = V4l2Buffer {
                bytes: Arc::from(vec![0u8; len]),
                sequence: 0,
                timestamp_us: 0,
            };
            assert!(matches!(
                validate_frame(format, buffer),
                Err(V4l2Error::InvalidFrame(_))
            ));
        }
        let good_grey = validate_frame(
            &ok_grey,
            V4l2Buffer {
                bytes: Arc::from(vec![0x80; 340 * 340]),
                sequence: 2,
                timestamp_us: 200,
            },
        )
        .expect("valid grey");
        assert_eq!(good_grey.bytes.len(), 340 * 340);
    }

    #[test]
    fn validate_frame_repacks_padded_rows_and_carries_quantization() {
        let fmt = |fourcc, width, height, stride: u32| NegotiatedFormat {
            fourcc,
            width,
            height,
            bytes_per_line: stride,
            size_image: stride.saturating_mul(height).max(64),
            quantization: Quantization::Limited,
            interval: None,
        };
        let buf = |bytes: Vec<u8>| V4l2Buffer {
            bytes: Arc::from(bytes),
            sequence: 1,
            timestamp_us: 2,
        };
        // YUYV 2x2: packed row 4 bytes, stride 6 (2 pad bytes of 0xEE per row).
        let padded = vec![1, 2, 3, 4, 0xEE, 0xEE, 5, 6, 7, 8, 0xEE, 0xEE];
        let frame = validate_frame(&fmt(FourCc::YUYV, 2, 2, 6), buf(padded)).expect("yuyv");
        assert_eq!(&*frame.bytes, &[1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(frame.quantization, Quantization::Limited);
        // NV12 2x2: 3 rows (2 luma + 1 chroma) of stride 4, packed row 2.
        let padded = vec![1, 2, 0, 0, 3, 4, 0, 0, 5, 6, 0, 0];
        let frame = validate_frame(&fmt(FourCc::NV12, 2, 2, 4), buf(padded)).expect("nv12");
        assert_eq!(&*frame.bytes, &[1, 2, 3, 4, 5, 6]);
        // Packed buffers pass through even when the driver reports a stride.
        let frame = validate_frame(&fmt(FourCc::GREY, 2, 2, 4), buf(vec![1, 2, 3, 4])).expect("g");
        assert_eq!(&*frame.bytes, &[1, 2, 3, 4]);
        // Stride at or below the packed row, or a length matching no layout, stays invalid.
        for (stride, len) in [(0, 5), (2, 5), (4, 9), (u32::MAX, 5)] {
            assert!(matches!(
                validate_frame(&fmt(FourCc::GREY, 2, 2, stride), buf(vec![0; len])),
                Err(V4l2Error::InvalidFrame(_))
            ));
        }
        assert_eq!(
            repack_padded(&fmt(FourCc::GREY, 0, 2, 4), 0, &[]),
            Err(V4l2Error::InvalidFrame(
                "raw frame byte length does not match negotiated dimensions",
            ))
        );
    }

    proptest! {
        #[test]
        fn validate_frame_never_panics_on_arbitrary_bytes(
            bytes in prop::collection::vec(any::<u8>(), 0..512),
            fourcc_idx in 0usize..5,
            width in 0u32..32,
            height in 0u32..32,
            stride in prop_oneof![Just(0u32), 0u32..96, Just(u32::MAX)],
        ) {
            let fourcc = [FourCc::MJPG, FourCc::YUYV, FourCc::NV12, FourCc::GREY, FourCc::Y16][fourcc_idx];
            let format = NegotiatedFormat {
                fourcc,
                width,
                height,
                bytes_per_line: stride,
                size_image: 1024,
                quantization: Quantization::Full,
                interval: None,
            };
            let _ = validate_frame(
                &format,
                V4l2Buffer {
                    bytes: Arc::from(bytes),
                    sequence: 0,
                    timestamp_us: 0,
                },
            );
        }
    }
}
