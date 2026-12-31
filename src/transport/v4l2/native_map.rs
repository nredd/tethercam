//! Pure conversions, parsers, and error mappings for the Linux native V4L2 leaf.
//!
//! Every decision, sanitization, range expansion, format/parameter builder, and error translation
//! lives here so unit tests cover 100% of every line, function, and region on Linux without
//! needing hardware or kernel modules.
//!
//! References:
//! - [Linux V4L2 Userspace API](https://docs.kernel.org/userspace-api/media/v4l/v4l2.html)
//! - [`linux-video-core` crate](https://docs.rs/linux-video-core/0.1.1)

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use linux_video_core::{
    BufferType, CaptureParm, ColorSpace, CtrlFlag, CtrlType, Format, FourCc as CoreFourCc, Fract,
    PixFormat, Quantization as CoreQuantization, StreamParm,
};

use super::V4l2Error;
use super::bus::{
    FourCc, FrameInterval, NegotiatedFormat, Quantization, V4l2Buffer, V4l2DeviceInfo,
};
use super::controls::{V4l2ControlDesc, V4l2ControlKind};
use super::sysfs::{SelectFilter, SysfsVideoNode};
use super::xu::{MAX_XU_PAYLOAD_LEN, UvcXuRequest};
use crate::secret::is_unprintable;

/// Maximum characters retained from V4L2 capability strings (`driver`, `card`, `bus_info`, format
/// description).
const MAX_CAP_TEXT_LEN: usize = 128;

/// Standard capture dimensions sampled when a driver reports stepwise frame sizes.
const STANDARD_SIZES: [(u32, u32); 6] = [
    (3840, 2160),
    (1920, 1080),
    (1280, 720),
    (640, 480),
    (340, 340),
    (320, 240),
];

/// Standard capture frame intervals sampled when a driver reports stepwise intervals.
const STANDARD_INTERVALS: [(u32, u32); 6] = [(1, 60), (1, 30), (1, 25), (1, 15), (1, 10), (1, 5)];

/// Result of one non-blocking `VIDIOC_DQBUF` / bounded `poll(2)` iteration.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum PollOutcome {
    /// No frame was ready within the poll slice; retry while not cancelled.
    Pending,
    /// One frame was dequeued (`Some(buf)` when copied, `None` when drained).
    Ready(Option<V4l2Buffer>),
}

/// Convert an OS/ioctl error into a sanitized [`V4l2Error`] without generic monomorphization or
/// per-call closures.
pub(super) trait IntoV4l2Error {
    fn into_v4l2(self) -> V4l2Error;
}

impl IntoV4l2Error for io::Error {
    fn into_v4l2(self) -> V4l2Error {
        V4l2Error::from_io(&self)
    }
}

impl IntoV4l2Error for rustix::io::Errno {
    fn into_v4l2(self) -> V4l2Error {
        V4l2Error::from_os_error(self.raw_os_error())
    }
}

/// Convert a portable [`FourCc`] into a `linux-video-core` [`CoreFourCc`].
pub(super) fn to_core_fourcc(fourcc: FourCc) -> Result<CoreFourCc, V4l2Error> {
    CoreFourCc::try_from(fourcc.as_bytes()).map_err(|_| V4l2Error::Unsupported)
}

/// Convert a `linux-video-core` [`CoreFourCc`] into a portable [`FourCc`].
pub(super) const fn from_core_fourcc(pf: CoreFourCc) -> FourCc {
    FourCc::new((pf as u32).to_le_bytes())
}

/// Convert a validated [`FrameInterval`] into a `linux-video-core` [`Fract`].
pub(super) fn to_fract(interval: FrameInterval) -> Result<Fract, V4l2Error> {
    if !interval.is_valid() {
        return Err(V4l2Error::InvalidSelector(
            "frame interval numerator and denominator must be non-zero",
        ));
    }
    let mut fract = Fract::default();
    fract.set_numerator(interval.numerator);
    fract.set_denominator(interval.denominator);
    Ok(fract)
}

/// Convert a `linux-video-core` [`Fract`] into a validated [`FrameInterval`].
pub(super) fn from_fract(fract: Fract) -> Option<FrameInterval> {
    FrameInterval::new(fract.numerator(), fract.denominator())
}

/// Build a single-planar capture [`Format`] request for `VIDIOC_S_FMT`.
pub(super) fn build_capture_format(
    fourcc: FourCc, width: u32, height: u32,
) -> Result<Format, V4l2Error> {
    build_format_for(BufferType::VideoCapture, fourcc, width, height)
}

/// Build a single-planar [`Format`] for `buf_type` with the given pixel format and dimensions.
fn build_format_for(
    buf_type: BufferType, fourcc: FourCc, width: u32, height: u32,
) -> Result<Format, V4l2Error> {
    let pf = to_core_fourcc(fourcc)?;
    let mut fmt = Format::from(buf_type);
    let pix = fmt.try_mut::<PixFormat>().ok_or(V4l2Error::Unsupported)?;
    pix.set_width(width);
    pix.set_height(height);
    pix.set_pixel_format(pf);
    Ok(fmt)
}

/// Extract a [`NegotiatedFormat`] from the driver-confirmed `VIDIOC_S_FMT` [`Format`].
pub(super) fn extract_negotiated_format(fmt: &Format) -> Result<NegotiatedFormat, V4l2Error> {
    let pix = fmt.try_ref::<PixFormat>().ok_or(V4l2Error::Unsupported)?;
    Ok(NegotiatedFormat {
        fourcc: from_core_fourcc(pix.pixel_format()),
        width: pix.width(),
        height: pix.height(),
        bytes_per_line: pix.bytes_per_line(),
        size_image: pix.size_image(),
        quantization: map_quantization(pix.quantization(), pix.color_space()),
        interval: None,
    })
}

/// Resolve driver `V4L2_QUANTIZATION_DEFAULT` per the V4L2 colorspace rules: `YCbCr` is limited
/// range except for the JPEG colorspace.
const fn map_quantization(quantization: CoreQuantization, space: ColorSpace) -> Quantization {
    match quantization {
        CoreQuantization::FullRange => Quantization::Full,
        CoreQuantization::LimRange => Quantization::Limited,
        _ => match space {
            ColorSpace::Jpeg => Quantization::Full,
            _ => Quantization::Limited,
        },
    }
}

/// Build a capture [`StreamParm`] request for `VIDIOC_S_PARM`.
pub(super) fn build_capture_parm(interval: FrameInterval) -> Result<StreamParm, V4l2Error> {
    build_parm_for(BufferType::VideoCapture, interval)
}

/// Build a [`StreamParm`] for `buf_type` with `time_per_frame` populated.
fn build_parm_for(buf_type: BufferType, interval: FrameInterval) -> Result<StreamParm, V4l2Error> {
    let fract = to_fract(interval)?;
    let mut parm = StreamParm::from(buf_type);
    let cap = parm
        .try_mut::<CaptureParm>()
        .ok_or(V4l2Error::Unsupported)?;
    cap.set_time_per_frame(fract);
    Ok(parm)
}

/// Extract the driver-confirmed frame interval from `VIDIOC_S_PARM`, falling back to `requested`
/// if the driver returned a zero fraction.
pub(super) fn extract_applied_interval(
    parm: &StreamParm, requested: FrameInterval,
) -> FrameInterval {
    parm.try_ref::<CaptureParm>()
        .and_then(|cap| from_fract(cap.time_per_frame()))
        .unwrap_or(requested)
}

/// Sanitize a V4L2 capability or format description string into bounded printable text.
pub(super) fn sanitize_cap_text(raw: &str) -> String {
    let mut cleaned = String::new();
    for ch in raw.trim().chars() {
        if !is_unprintable(ch) {
            if cleaned.len() + ch.len_utf8() > MAX_CAP_TEXT_LEN {
                break;
            }
            cleaned.push(ch);
        }
    }
    cleaned.trim().to_owned()
}

/// Build the `/dev/videoN` path below `dev_root` for `video_number`.
pub(super) fn node_dev_path(dev_root: &Path, video_number: u32) -> PathBuf {
    dev_root.join(format!("video{video_number}"))
}

/// Assemble a [`V4l2DeviceInfo`] from `VIDIOC_QUERYCAP` fields and a [`SysfsVideoNode`].
pub(super) fn device_info(
    path: PathBuf, driver: &str, card: &str, bus_info: &str, device_caps: u32,
    sysfs: &SysfsVideoNode,
) -> V4l2DeviceInfo {
    let mut info = V4l2DeviceInfo {
        path,
        driver: sanitize_cap_text(driver),
        card: sanitize_cap_text(card),
        bus_info: sanitize_cap_text(bus_info),
        device_caps,
        vendor_id: None,
        product_id: None,
        serial: None,
        usb_port: None,
        node_index: None,
    };
    sysfs.enrich(&mut info);
    info
}

/// Parse two positive `u32` values separated by `sep` (e.g. `640x480` or `1/30`).
fn parse_pos_pair(text: &str, sep: char) -> Option<(u32, u32)> {
    let (left, right) = text.trim().split_once(sep)?;
    let a = left.parse::<u32>().ok()?;
    let b = right.parse::<u32>().ok()?;
    (a > 0 && b > 0).then_some((a, b))
}

/// Parse the `Display` representation of a `linux-video-core` `FrmSizeEnum` into discrete
/// `(width, height)` candidates.
///
/// Format produced by `linux-video-core`:
/// - Discrete: `#<idx> <fourcc> Discrete <w>x<h>`
/// - Stepwise: `#<idx> <fourcc> Stepwise <min_w>x<min_h>..=<max_w>x<max_h>+<step_w>x<step_h>`
pub(super) fn parse_frame_size(display: &str) -> Vec<(u32, u32)> {
    if let Some((_, tail)) = display.rsplit_once(" Discrete ") {
        return parse_pos_pair(tail, 'x').into_iter().collect();
    }
    if let Some((_, tail)) = display.rsplit_once(" Stepwise ")
        && let Some((range, step)) = tail.split_once('+')
        && let Some((min_s, max_s)) = range.split_once("..=")
        && let Some((min_w, min_h)) = parse_pos_pair(min_s, 'x')
        && let Some((max_w, max_h)) = parse_pos_pair(max_s, 'x')
        && let Some((step_w, step_h)) = parse_pos_pair(step, 'x')
    {
        return expand_stepwise_sizes(min_w, max_w, step_w, min_h, max_h, step_h);
    }
    Vec::new()
}

/// Parse the `Display` representation of a `linux-video-core` `FrmIvalEnum` into discrete
/// [`FrameInterval`] candidates.
///
/// Format produced by `linux-video-core`:
/// - Discrete: `#<idx> <fourcc> Discrete <num>/<den>`
/// - Stepwise: `#<idx> <fourcc> Stepwise <min_n>/<min_d>..=<max_n>/<max_d>+<step_n>/<step_d>`
pub(super) fn parse_frame_interval(display: &str) -> Vec<FrameInterval> {
    if let Some((_, tail)) = display.rsplit_once(" Discrete ") {
        return parse_pos_pair(tail, '/')
            .and_then(|(n, d)| FrameInterval::new(n, d))
            .into_iter()
            .collect();
    }
    if let Some((_, tail)) = display.rsplit_once(" Stepwise ")
        && let Some((range, _step)) = tail.split_once('+')
        && let Some((min_s, max_s)) = range.split_once("..=")
        && let Some((min_n, min_d)) = parse_pos_pair(min_s, '/')
        && let Some((max_n, max_d)) = parse_pos_pair(max_s, '/')
    {
        return expand_stepwise_intervals((min_n, min_d), (max_n, max_d));
    }
    Vec::new()
}

/// Expand stepwise V4L2 frame size bounds into candidate discrete dimensions.
pub(super) fn expand_stepwise_sizes(
    min_w: u32, max_w: u32, step_w: u32, min_h: u32, max_h: u32, step_h: u32,
) -> Vec<(u32, u32)> {
    if min_w == 0 || min_h == 0 || min_w > max_w || min_h > max_h {
        return Vec::new();
    }
    let step_w = step_w.max(1);
    let step_h = step_h.max(1);
    let mut out = Vec::new();
    for (w, h) in STANDARD_SIZES {
        if (min_w..=max_w).contains(&w)
            && (min_h..=max_h).contains(&h)
            && (w - min_w).is_multiple_of(step_w)
            && (h - min_h).is_multiple_of(step_h)
        {
            out.push((w, h));
        }
    }
    if out.is_empty() {
        out.push((min_w, min_h));
    }
    out
}

/// Compare two rational fractions `a = (an, ad)` and `b = (bn, bd)` without overflowing `u32`.
fn fract_le(an: u32, ad: u32, bn: u32, bd: u32) -> bool {
    u64::from(an) * u64::from(bd) <= u64::from(bn) * u64::from(ad)
}

/// Expand stepwise V4L2 frame interval bounds into candidate discrete intervals.
pub(super) fn expand_stepwise_intervals(min: (u32, u32), max: (u32, u32)) -> Vec<FrameInterval> {
    let (min_n, min_d) = min;
    let (max_n, max_d) = max;
    if min_n == 0 || min_d == 0 || max_n == 0 || max_d == 0 || !fract_le(min_n, min_d, max_n, max_d)
    {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (n, d) in STANDARD_INTERVALS {
        if fract_le(min_n, min_d, n, d)
            && fract_le(n, d, max_n, max_d)
            && let Some(interval) = FrameInterval::new(n, d)
        {
            out.push(interval);
        }
    }
    if out.is_empty()
        && let Some(interval) = FrameInterval::new(min_n, min_d)
    {
        out.push(interval);
    }
    out
}

/// Remember the first actionable open error (`PermissionDenied` or `Busy`) encountered while
/// scanning `/dev/videoN` nodes so an inaccessible device is not silently reported as absent.
pub(super) fn record_list_error(slot: &mut Option<V4l2Error>, err: V4l2Error) {
    if slot.is_none() && matches!(err, V4l2Error::PermissionDenied | V4l2Error::Busy) {
        *slot = Some(err);
    }
}

/// Complete `list_matching_devices`: retain only video-capture streaming nodes
/// (`is_video_capture()`), return `Err(err)` when no capture nodes opened and an actionable
/// `PermissionDenied`/`Busy` error occurred, and otherwise keep that error alongside the opened
/// capture nodes so callers selecting a specific stream can still surface it when nothing matches.
pub(super) fn finish_list_with_error(
    mut devices: Vec<V4l2DeviceInfo>, open_err: Option<V4l2Error>,
) -> Result<(Vec<V4l2DeviceInfo>, Option<V4l2Error>), V4l2Error> {
    devices.retain(V4l2DeviceInfo::is_video_capture);
    if devices.is_empty()
        && let Some(err) = open_err
    {
        return Err(err);
    }
    Ok((devices, open_err))
}

/// Accept `WouldBlock` (`EAGAIN`) from a non-blocking `VIDIOC_DQBUF` so the caller can sleep in
/// `poll(2)`, and translate every other I/O error into [`V4l2Error`].
pub(super) fn check_would_block(err: io::Error) -> Result<(), V4l2Error> {
    if err.kind() == io::ErrorKind::WouldBlock {
        Ok(())
    } else {
        Err(err.into_v4l2())
    }
}

/// Convert monotonic stream elapsed time into saturating microseconds.
pub(super) fn elapsed_us(elapsed: Duration) -> u64 {
    u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX)
}

/// Hard ceiling on one dequeued payload, independent of the negotiated format.
pub(super) const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Whether a discovered sysfs node satisfies `filter` metadata before opening `/dev/video*`.
pub(super) fn sysfs_matches_filter(
    node: &SysfsVideoNode, path: &Path, filter: &SelectFilter,
) -> bool {
    filter
        .vendor_id
        .is_none_or(|vid| node.vendor_id == Some(vid))
        && filter
            .product_id
            .is_none_or(|pid| node.product_id == Some(pid))
        && filter.serial.as_ref().is_none_or(|wanted| {
            node.serial
                .as_ref()
                .is_some_and(|actual| actual.constant_time_eq(wanted))
        })
        && filter
            .usb_port
            .as_deref()
            .is_none_or(|wanted| node.usb_port.as_deref() == Some(wanted))
        && filter
            .device_path
            .as_deref()
            .is_none_or(|wanted| path == wanted)
}

/// Maximum consecutive `V4L2_BUF_FLAG_ERROR` buffers dropped before aborting the stream.
///
/// UVC devices such as Logitech Brio 4K routinely flag the first buffer after `STREAMON` with
/// `V4L2_BUF_FLAG_ERROR` while synchronizing isochronous transfers.
const MAX_CONSECUTIVE_ERROR_BUFFERS: u32 = 8;

/// Per-buffer driver length ledger for kernel-supplied `VIDIOC_DQBUF` metadata.
///
/// Validates `bytes_used` against `driver_length`, `mapped_capacity`, `size_image`, and
/// [`MAX_FRAME_BYTES`], pins each buffer index to the `driver_length` seen at its first
/// dequeue, and bounds consecutive `V4L2_BUF_FLAG_ERROR` buffers.
#[derive(Debug)]
pub(super) struct BufferLengths {
    first_seen: Vec<Option<usize>>,
    consecutive_errors: u32,
}

impl BufferLengths {
    /// Track `count` buffers, none dequeued yet.
    pub(super) fn new(count: usize) -> Self {
        Self {
            first_seen: vec![None; count],
            consecutive_errors: 0,
        }
    }

    /// Validate one dequeued buffer: `index` in range, `bytes_used` within `driver_length`,
    /// `mapped_capacity`, negotiated `size_image`, and [`MAX_FRAME_BYTES`], and `driver_length`
    /// equal to the first one seen for `index`.
    pub(super) fn check(
        &mut self, index: u32, bytes_used: usize, driver_length: usize, mapped_capacity: usize,
        size_image: usize,
    ) -> Result<(), V4l2Error> {
        let slot = usize::try_from(index)
            .ok()
            .and_then(|index| self.first_seen.get_mut(index))
            .ok_or(V4l2Error::InvalidFrame("V4L2 buffer index out of range"))?;
        if bytes_used > MAX_FRAME_BYTES
            || bytes_used > size_image
            || bytes_used > mapped_capacity
            || bytes_used > driver_length
        {
            return Err(V4l2Error::InvalidFrame(
                "V4L2 buffer exceeds negotiated size",
            ));
        }
        match slot {
            Some(first) if *first != driver_length => Err(V4l2Error::InvalidFrame(
                "V4L2 buffer length changed between dequeues",
            )),
            Some(_) => Ok(()),
            None => {
                *slot = Some(driver_length);
                Ok(())
            }
        }
    }
}

/// Kernel metadata extracted from one dequeued V4L2 buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DequeuedMeta {
    /// V4L2 buffer index.
    pub index: u32,
    /// Whether `V4L2_BUF_FLAG_ERROR` was set on the buffer.
    pub is_error: bool,
    /// Valid payload byte count (`bytesused`).
    pub bytes_used: usize,
    /// Driver-reported total buffer length (`length`).
    pub driver_length: usize,
    /// Actual `mmap(2)` mapping length in bytes.
    pub mapped_capacity: usize,
    /// Negotiated `sizeimage` from `VIDIOC_S_FMT`.
    pub size_image: usize,
    /// V4L2 driver sequence number.
    pub sequence: u32,
    /// Monotonic capture timestamp in microseconds.
    pub timestamp_us: u64,
    /// Whether to copy the buffer payload into a [`V4l2Buffer`].
    pub copy: bool,
}

/// Validate a dequeued buffer and optionally copy its payload into a [`V4l2Buffer`].
///
/// Drops up to [`MAX_CONSECUTIVE_ERROR_BUFFERS`] consecutive `V4L2_BUF_FLAG_ERROR` buffers by
/// returning [`PollOutcome::Pending`] so transient startup/isochronous glitches are skipped.
pub(super) fn process_dequeued(
    lengths: &mut BufferLengths, meta: DequeuedMeta, bytes: &[u8],
) -> Result<PollOutcome, V4l2Error> {
    if meta.is_error {
        lengths.consecutive_errors = lengths.consecutive_errors.saturating_add(1);
        if lengths.consecutive_errors <= MAX_CONSECUTIVE_ERROR_BUFFERS {
            tracing::debug!(
                event = "v4l2_dropped_error_buffer",
                consecutive = lengths.consecutive_errors,
                sequence = meta.sequence
            );
            return Ok(PollOutcome::Pending);
        }
        return Err(V4l2Error::InvalidFrame("V4L2 buffer flagged error"));
    }
    lengths.consecutive_errors = 0;
    lengths.check(
        meta.index,
        meta.bytes_used,
        meta.driver_length,
        meta.mapped_capacity,
        meta.size_image,
    )?;
    if !meta.copy {
        return Ok(PollOutcome::Ready(None));
    }
    Ok(PollOutcome::Ready(Some(copy_view(
        bytes,
        meta.sequence,
        meta.timestamp_us,
    ))))
}

/// Copy a validated dequeued buffer view.
pub(super) fn copy_view(bytes: &[u8], sequence: u32, timestamp_us: u64) -> V4l2Buffer {
    V4l2Buffer {
        bytes: Arc::from(bytes),
        sequence,
        timestamp_us,
    }
}

/// Reject a new dequeue attempt at or after its deadline.
pub(super) fn check_deadline(now: Instant, deadline: Instant) -> Result<(), V4l2Error> {
    if now >= deadline {
        Err(V4l2Error::Io(io::ErrorKind::TimedOut))
    } else {
        Ok(())
    }
}

/// Interpret the result of a bounded `poll(2)` call into a [`PollOutcome`].
///
/// Maps `EINTR` to [`PollOutcome::Pending`], `POLLERR` / `POLLHUP` / `POLLNVAL` to
/// [`V4l2Error::Disconnected`], other OS errors via [`IntoV4l2Error`], and otherwise returns
/// [`PollOutcome::Pending`] so the caller retries non-blocking `VIDIOC_DQBUF`.
pub(super) fn finish_poll(
    res: Result<usize, rustix::io::Errno>, revents: u16,
) -> Result<PollOutcome, V4l2Error> {
    match res {
        Ok(_) => {}
        Err(rustix::io::Errno::INTR) => return Ok(PollOutcome::Pending),
        Err(err) => return Err(err.into_v4l2()),
    }
    if let Some(err) = V4l2Error::from_poll_revents(revents) {
        return Err(err);
    }
    Ok(PollOutcome::Pending)
}

/// Run `poll` against an active stream slot if the attempt has not been cancelled and the
/// stream has not been closed; otherwise return `Ok(PollOutcome::Pending)`.
pub(super) fn with_active_slot<T>(
    slot: Option<&mut T>, cancelled: bool,
    poll: impl FnOnce(&mut T) -> Result<PollOutcome, V4l2Error>,
) -> Result<PollOutcome, V4l2Error> {
    if cancelled {
        return Ok(PollOutcome::Pending);
    }
    match slot {
        Some(inner) => poll(inner),
        None => Ok(PollOutcome::Pending),
    }
}

/// Advance one iteration of the blocking-pool dequeue loop into either `None` (keep polling) or
/// `Some(final_result)` (return frame, timeout, cancellation, or error).
pub(super) fn loop_step(
    outcome: Result<PollOutcome, V4l2Error>, now: Instant, deadline: Instant, cancelled: bool,
) -> Option<Result<Option<V4l2Buffer>, V4l2Error>> {
    if cancelled {
        return Some(Err(V4l2Error::Io(io::ErrorKind::TimedOut)));
    }
    match outcome {
        Ok(PollOutcome::Pending) => check_deadline(now, deadline).err().map(Err),
        Ok(PollOutcome::Ready(buf)) => Some(Ok(buf)),
        Err(err) => Some(Err(err)),
    }
}

/// Unwrap the blocking-pool dequeue join outcome, mapping any [`tokio::task::JoinError`] to
/// [`V4l2Error::Worker`].
pub(super) fn finish_blocking_dequeue(
    joined: Result<Result<Option<V4l2Buffer>, V4l2Error>, tokio::task::JoinError>,
) -> Result<Option<V4l2Buffer>, V4l2Error> {
    super::finish_blocking(joined)
}

/// Unwrap the copied buffer from a `copy = true` dequeue.
pub(super) fn expect_buffer(buf: Option<V4l2Buffer>) -> Result<V4l2Buffer, V4l2Error> {
    buf.ok_or(V4l2Error::InvalidFrame("V4L2 dequeue produced no buffer"))
}

/// Map `QueryExtCtrl` fields into a portable [`V4l2ControlDesc`], retaining `CtrlFlag::Inactive`
/// controls while returning `None` for disabled, write-only, payload-backed, inverted/out-of-range,
/// or non-scalar controls.
pub(super) fn map_query_ctrl_fields(
    id: u32, type_: CtrlType, min: i64, max: i64, step: u64, default: i64, flags: CtrlFlag,
) -> Option<V4l2ControlDesc> {
    if flags.contains(CtrlFlag::Disabled)
        || flags.contains(CtrlFlag::WriteOnly)
        || flags.contains(CtrlFlag::HasPayload)
    {
        return None;
    }
    let kind = match type_ {
        CtrlType::Integer => V4l2ControlKind::Integer,
        CtrlType::Boolean => V4l2ControlKind::Boolean,
        CtrlType::Menu | CtrlType::IntegerMenu => V4l2ControlKind::Menu,
        _ => return None,
    };
    let min = i32::try_from(min).ok()?;
    let max = i32::try_from(max).ok()?;
    if min > max {
        return None;
    }
    let step = i32::try_from(step).unwrap_or(i32::MAX);
    let default = i32::try_from(default).unwrap_or(min);
    let read_only = flags.contains(CtrlFlag::ReadOnly) || flags.contains(CtrlFlag::Grabbed);
    Some(V4l2ControlDesc::new(
        id, kind, min, max, step, default, read_only,
    ))
}

/// Whether an I/O error from a V4L2 control ioctl indicates an absent or unsupported control ID.
pub(super) fn is_absent_ctrl_err(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::InvalidInput | io::ErrorKind::NotFound | io::ErrorKind::Unsupported
    ) || matches!(
        err.raw_os_error(),
        Some(super::ERRNO_ENOTTY | super::ERRNO_EOPNOTSUPP_LINUX)
    )
}

/// Map a `VIDIOC_QUERY_EXT_CTRL` error: absent/unsupported controls return `Ok(None)`, while
/// disconnect/permission/I/O failures propagate as [`V4l2Error`].
pub(super) fn map_query_ctrl_err(err: io::Error) -> Result<Option<V4l2ControlDesc>, V4l2Error> {
    if is_absent_ctrl_err(&err) {
        Ok(None)
    } else {
        Err(err.into_v4l2())
    }
}

/// Map a `VIDIOC_G_CTRL` or `VIDIOC_S_CTRL` I/O failure to [`V4l2Error`].
pub(super) fn map_ctrl_io_err(err: io::Error) -> V4l2Error {
    if is_absent_ctrl_err(&err) {
        V4l2Error::Unsupported
    } else {
        err.into_v4l2()
    }
}

/// Validate a UVC Extension Unit query before issuing `UVCIOC_CTRL_QUERY` and return the raw
/// UVC request code.
pub(super) const fn validate_xu_query(
    unit: u8, selector: u8, request: UvcXuRequest, data: &[u8],
) -> Result<u8, V4l2Error> {
    if unit == 0 || selector == 0 {
        return Err(V4l2Error::InvalidSelector(
            "UVC XU unit and selector must be non-zero",
        ));
    }
    if data.is_empty() || data.len() > MAX_XU_PAYLOAD_LEN {
        return Err(V4l2Error::InvalidSelector(
            "UVC XU payload length must be between 1 and 64 bytes",
        ));
    }
    Ok(request.code())
}

/// Map a `UVCIOC_CTRL_QUERY` I/O failure to [`V4l2Error`].
pub(super) fn map_xu_io_err(err: io::Error) -> V4l2Error {
    map_ctrl_io_err(err)
}

/// Unwrap a queried control descriptor or fail with [`V4l2Error::Unsupported`].
pub(super) fn require_control_desc(
    desc: Option<V4l2ControlDesc>,
) -> Result<V4l2ControlDesc, V4l2Error> {
    desc.ok_or(V4l2Error::Unsupported)
}

/// Reject writes targeting read-only or grabbed V4L2 controls with [`V4l2Error::PermissionDenied`].
pub(super) const fn require_writable_control(desc: &V4l2ControlDesc) -> Result<(), V4l2Error> {
    if desc.read_only {
        Err(V4l2Error::PermissionDenied)
    } else {
        Ok(())
    }
}

/// Run `op` against an active stream slot or fail with [`V4l2Error::Disconnected`] when closed.
pub(super) fn with_stream_slot<T, R>(
    slot: Option<&mut T>, op: impl FnOnce(&mut T) -> Result<R, V4l2Error>,
) -> Result<R, V4l2Error> {
    match slot {
        Some(inner) => op(inner),
        None => Err(V4l2Error::Disconnected),
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::secret::Secret;
    use crate::transport::v4l2::bus::{V4L2_CAP_STREAMING, V4L2_CAP_VIDEO_CAPTURE};
    use crate::transport::v4l2::{V4L2_POLLERR, V4L2_POLLHUP, V4L2_POLLNVAL};

    #[test]
    fn buffer_lengths_pin_driver_length_and_bound_index_and_payload() {
        let mut ledger = BufferLengths::new(2);
        assert_eq!(ledger.check(0, 10, 90, 100, 100), Ok(()));
        assert_eq!(ledger.check(0, 10, 90, 100, 100), Ok(()));
        assert_eq!(ledger.check(1, 10, 50, 60, 100), Ok(()));
        let changed = Err(V4l2Error::InvalidFrame(
            "V4L2 buffer length changed between dequeues",
        ));
        assert_eq!(ledger.check(0, 10, 89, 100, 100), changed);
        assert_eq!(ledger.check(0, 10, 91, 100, 100), changed);
        let range = Err(V4l2Error::InvalidFrame("V4L2 buffer index out of range"));
        assert_eq!(ledger.check(2, 1, 100, 100, 100), range);
        assert_eq!(ledger.check(u32::MAX, 1, 100, 100, 100), range);
        let size = Err(V4l2Error::InvalidFrame(
            "V4L2 buffer exceeds negotiated size",
        ));
        assert_eq!(ledger.check(0, 91, 90, 100, 200), size);
        assert_eq!(ledger.check(0, 81, 90, 80, 200), size);
        assert_eq!(ledger.check(0, 60, 90, 100, 50), size);
        assert_eq!(
            BufferLengths::new(1).check(0, MAX_FRAME_BYTES + 1, usize::MAX, usize::MAX, usize::MAX),
            size
        );
    }

    #[test]
    fn process_dequeued_validates_flags_lengths_and_copy() {
        let mut ledger = BufferLengths::new(1);
        let err_meta = |sequence| DequeuedMeta {
            index: 0,
            is_error: true,
            bytes_used: 3,
            driver_length: 8,
            mapped_capacity: 8,
            size_image: 8,
            sequence,
            timestamp_us: 10,
            copy: true,
        };
        // Transient V4L2_BUF_FLAG_ERROR buffers within the cap are dropped and retried.
        let dispatch = tracing::Dispatch::new(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_writer(std::io::sink)
                .finish(),
        );
        tracing::dispatcher::with_default(&dispatch, || {
            for seq in 0..MAX_CONSECUTIVE_ERROR_BUFFERS {
                assert_eq!(
                    process_dequeued(&mut ledger, err_meta(seq), &[1, 2, 3]),
                    Ok(PollOutcome::Pending)
                );
            }
        });
        // Exceeding the consecutive cap fails closed.
        assert_eq!(
            process_dequeued(
                &mut ledger,
                err_meta(MAX_CONSECUTIVE_ERROR_BUFFERS),
                &[1, 2, 3]
            ),
            Err(V4l2Error::InvalidFrame("V4L2 buffer flagged error"))
        );
        // A clean buffer resets the consecutive error streak.
        assert_eq!(
            process_dequeued(
                &mut ledger,
                DequeuedMeta {
                    index: 0,
                    is_error: false,
                    bytes_used: 3,
                    driver_length: 8,
                    mapped_capacity: 8,
                    size_image: 8,
                    sequence: 1,
                    timestamp_us: 10,
                    copy: false,
                },
                &[1, 2, 3],
            ),
            Ok(PollOutcome::Ready(None))
        );
        assert_eq!(
            process_dequeued(&mut ledger, err_meta(2), &[1, 2, 3]),
            Ok(PollOutcome::Pending)
        );
    }

    #[test]
    fn process_dequeued_validates_index_and_copy_modes() {
        let mut ledger = BufferLengths::new(1);
        assert_eq!(
            process_dequeued(
                &mut ledger,
                DequeuedMeta {
                    index: 9,
                    is_error: false,
                    bytes_used: 3,
                    driver_length: 8,
                    mapped_capacity: 8,
                    size_image: 8,
                    sequence: 1,
                    timestamp_us: 10,
                    copy: true,
                },
                &[1, 2, 3],
            ),
            Err(V4l2Error::InvalidFrame("V4L2 buffer index out of range"))
        );
        assert_eq!(
            process_dequeued(
                &mut ledger,
                DequeuedMeta {
                    index: 0,
                    is_error: false,
                    bytes_used: 3,
                    driver_length: 8,
                    mapped_capacity: 8,
                    size_image: 8,
                    sequence: 2,
                    timestamp_us: 20,
                    copy: false,
                },
                &[1, 2, 3],
            ),
            Ok(PollOutcome::Ready(None))
        );
        assert_eq!(
            process_dequeued(
                &mut ledger,
                DequeuedMeta {
                    index: 0,
                    is_error: false,
                    bytes_used: 3,
                    driver_length: 8,
                    mapped_capacity: 8,
                    size_image: 8,
                    sequence: 3,
                    timestamp_us: 30,
                    copy: true,
                },
                &[1, 2, 3],
            ),
            Ok(PollOutcome::Ready(Some(V4l2Buffer {
                bytes: Arc::from([1_u8, 2, 3].as_slice()),
                sequence: 3,
                timestamp_us: 30,
            })))
        );
    }

    #[test]
    fn sysfs_matches_filter_checks_every_selector() {
        let node = SysfsVideoNode {
            video_number: 2,
            name: Some("Brio".into()),
            node_index: Some(0),
            vendor_id: Some(0x046d),
            product_id: Some(0x085e),
            serial: Some(Secret::new("SER-42".into())),
            usb_port: Some("1-2.3".into()),
        };
        let path = Path::new("/dev/video2");
        assert!(sysfs_matches_filter(&node, path, &SelectFilter::default()));

        let matching = SelectFilter {
            vendor_id: Some(0x046d),
            product_id: Some(0x085e),
            serial: Some(Secret::new("SER-42".into())),
            usb_port: Some("1-2.3".into()),
            device_path: Some(path.to_path_buf()),
            ..SelectFilter::default()
        };
        assert!(sysfs_matches_filter(&node, path, &matching));

        for mismatch in [
            SelectFilter {
                vendor_id: Some(0x046e),
                ..matching.clone()
            },
            SelectFilter {
                product_id: Some(0x086b),
                ..matching.clone()
            },
            SelectFilter {
                serial: Some(Secret::new("OTHER".into())),
                ..matching.clone()
            },
            SelectFilter {
                usb_port: Some("1-9".into()),
                ..matching.clone()
            },
            SelectFilter {
                device_path: Some(PathBuf::from("/dev/video0")),
                ..matching.clone()
            },
        ] {
            assert!(!sysfs_matches_filter(&node, path, &mismatch));
        }

        let no_serial = SysfsVideoNode {
            serial: None,
            ..node
        };
        assert!(!sysfs_matches_filter(&no_serial, path, &matching));
    }

    proptest! {
        #[test]
        fn buffer_lengths_never_panic(
            count in 0_usize..4,
            calls in proptest::collection::vec(
                (any::<u32>(), any::<usize>(), any::<usize>(), any::<usize>(), any::<usize>()),
                0..16,
            ),
        ) {
            let mut ledger = BufferLengths::new(count);
            for (index, bytes_used, driver_length, mapped_capacity, size_image) in calls {
                let _ = ledger.check(index, bytes_used, driver_length, mapped_capacity, size_image);
            }
        }
    }

    #[test]
    fn fourcc_format_and_parm_round_trips_and_validation() {
        for fourcc in [
            FourCc::MJPG,
            FourCc::YUYV,
            FourCc::NV12,
            FourCc::GREY,
            FourCc::Y16,
        ] {
            let core = to_core_fourcc(fourcc).expect("supported fourcc");
            assert_eq!(from_core_fourcc(core), fourcc);
        }
        assert_eq!(
            build_capture_format(FourCc::new(*b"ZZZZ"), 640, 480).err(),
            Some(V4l2Error::Unsupported)
        );
        assert_eq!(
            build_format_for(BufferType::VbiCapture, FourCc::MJPG, 640, 480).err(),
            Some(V4l2Error::Unsupported)
        );

        let fmt = build_capture_format(FourCc::YUYV, 640, 480).expect("capture format");
        let negotiated = extract_negotiated_format(&fmt).expect("negotiated");
        assert_eq!(negotiated.fourcc, FourCc::YUYV);
        assert_eq!(negotiated.width, 640);
        assert_eq!(negotiated.height, 480);
        assert_eq!(negotiated.bytes_per_line, 0);
        assert_eq!(negotiated.size_image, 0);
        assert_eq!(negotiated.interval, None);

        assert_eq!(negotiated.quantization, Quantization::Limited);
        assert_eq!(
            map_quantization(CoreQuantization::FullRange, ColorSpace::Smpte170M),
            Quantization::Full
        );
        assert_eq!(
            map_quantization(CoreQuantization::LimRange, ColorSpace::Jpeg),
            Quantization::Limited
        );
        assert_eq!(
            map_quantization(CoreQuantization::Default, ColorSpace::Jpeg),
            Quantization::Full
        );
        assert_eq!(
            map_quantization(CoreQuantization::Default, ColorSpace::Smpte170M),
            Quantization::Limited
        );

        let wrong_fmt = Format::from(BufferType::VbiCapture);
        assert_eq!(
            extract_negotiated_format(&wrong_fmt),
            Err(V4l2Error::Unsupported)
        );

        let fps30 = FrameInterval::new(1, 30).expect("1/30");
        let parm = build_capture_parm(fps30).expect("capture parm");
        assert_eq!(extract_applied_interval(&parm, fps30), fps30);

        let zero_parm = StreamParm::from(BufferType::VideoCapture);
        assert_eq!(extract_applied_interval(&zero_parm, fps30), fps30);

        let wrong_parm = StreamParm::from(BufferType::VideoOutput);
        assert_eq!(
            build_parm_for(BufferType::VideoOutput, fps30).err(),
            Some(V4l2Error::Unsupported)
        );
        assert_eq!(extract_applied_interval(&wrong_parm, fps30), fps30);

        assert!(matches!(
            build_capture_parm(FrameInterval {
                numerator: 0,
                denominator: 30,
            }),
            Err(V4l2Error::InvalidSelector(_))
        ));
        assert!(matches!(
            build_capture_parm(FrameInterval {
                numerator: 1,
                denominator: 0,
            }),
            Err(V4l2Error::InvalidSelector(_))
        ));
    }

    #[test]
    fn io_error_errno_and_capability_sanitization_work() {
        assert_eq!(
            io::Error::from_raw_os_error(19).into_v4l2(),
            V4l2Error::Disconnected
        );
        assert_eq!(
            io::Error::new(io::ErrorKind::PermissionDenied, "secret").into_v4l2(),
            V4l2Error::PermissionDenied
        );
        assert_eq!(
            rustix::io::Errno::NODEV.into_v4l2(),
            V4l2Error::Disconnected
        );
        assert_eq!(
            sanitize_cap_text("  Logitech\x1b[31m BRIO\n\t "),
            "Logitech[31m BRIO"
        );
        let long = "A".repeat(200);
        assert_eq!(sanitize_cap_text(&long).len(), MAX_CAP_TEXT_LEN);

        let sysfs = SysfsVideoNode {
            video_number: 2,
            name: Some("Logitech BRIO".into()),
            node_index: Some(0),
            vendor_id: Some(0x046d),
            product_id: Some(0x085e),
            serial: Some(Secret::new("BRIO-SYNTH-SERIAL".into())),
            usb_port: Some("1-2".into()),
        };
        let path = node_dev_path(Path::new("/dev"), sysfs.video_number);
        assert_eq!(path, PathBuf::from("/dev/video2"));

        let info = device_info(
            path,
            "uvcvideo\0",
            "Logitech BRIO",
            "usb-0000:00:14.0-2",
            V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING,
            &sysfs,
        );
        assert_eq!(info.driver, "uvcvideo");
        assert_eq!(info.vendor_id, Some(0x046d));
        assert_eq!(info.product_id, Some(0x085e));
        assert_eq!(info.usb_port.as_deref(), Some("1-2"));
        assert_eq!(info.node_index, Some(0));
        assert!(info.is_video_capture());

        let mut slot = None;
        record_list_error(&mut slot, V4l2Error::NoDevice);
        assert_eq!(slot, None);
        record_list_error(&mut slot, V4l2Error::PermissionDenied);
        assert_eq!(slot, Some(V4l2Error::PermissionDenied));
        record_list_error(&mut slot, V4l2Error::Busy);
        assert_eq!(slot, Some(V4l2Error::PermissionDenied));
        assert_eq!(
            finish_list_with_error(Vec::new(), slot).err(),
            Some(V4l2Error::PermissionDenied)
        );
        let mut busy_slot = None;
        record_list_error(&mut busy_slot, V4l2Error::Busy);
        assert_eq!(
            finish_list_with_error(Vec::new(), busy_slot).err(),
            Some(V4l2Error::Busy)
        );
        let (empty, empty_err) = finish_list_with_error(Vec::new(), None).expect("empty ok");
        assert!(empty.is_empty());
        assert_eq!(empty_err, None);
        let mut meta_only = info.clone();
        meta_only.device_caps = 0x0080_0000;
        assert_eq!(
            finish_list_with_error(vec![meta_only.clone()], Some(V4l2Error::PermissionDenied))
                .err(),
            Some(V4l2Error::PermissionDenied)
        );
        let (retained, preserved_err) =
            finish_list_with_error(vec![meta_only, info], Some(V4l2Error::Busy))
                .expect("capture node retained with open error");
        assert_eq!(retained.len(), 1);
        assert_eq!(preserved_err, Some(V4l2Error::Busy));
    }

    #[test]
    fn frame_size_and_interval_parsers_and_expansions_cover_all_cases() {
        assert_eq!(
            parse_frame_size("#0 Y16  Discrete 340x340"),
            vec![(340, 340)]
        );
        assert_eq!(parse_frame_size("#0 MJPG Discrete 0x480"), []);
        assert_eq!(parse_frame_size("#0 MJPG Discrete bad"), []);
        assert_eq!(parse_frame_size("#0 MJPG Discrete badx480"), []);
        assert_eq!(parse_frame_size("#0 MJPG Discrete 640xbad"), []);
        assert_eq!(parse_frame_size("#0 MJPG Continuous "), []);
        assert_eq!(parse_frame_size("#0 MJPG Stepwise bad"), []);
        let stepwise = parse_frame_size("#0 MJPG Stepwise 48x32..=8192x8192+1x1");
        assert!(stepwise.contains(&(1280, 720)));
        assert!(stepwise.contains(&(640, 480)));
        assert!(stepwise.contains(&(340, 340)));

        assert_eq!(
            parse_frame_interval("#0 Y16  Discrete 1/15"),
            vec![FrameInterval::new(1, 15).expect("1/15")]
        );
        assert_eq!(parse_frame_interval("#0 MJPG Discrete 0/30"), []);
        assert_eq!(parse_frame_interval("#0 MJPG Discrete bad"), []);
        assert_eq!(parse_frame_interval("#0 MJPG Discrete bad/30"), []);
        assert_eq!(parse_frame_interval("#0 MJPG Discrete 1/bad"), []);
        assert_eq!(parse_frame_interval("#0 MJPG Continuous "), []);
        assert_eq!(parse_frame_interval("#0 MJPG Stepwise bad"), []);
        let sw_iv = parse_frame_interval("#0 MJPG Stepwise 1/1000..=1000/1+1/1000");
        assert!(sw_iv.contains(&FrameInterval::new(1, 30).expect("1/30")));
        assert!(sw_iv.contains(&FrameInterval::new(1, 15).expect("1/15")));

        assert_eq!(expand_stepwise_sizes(0, 640, 1, 480, 480, 1), []);
        assert_eq!(expand_stepwise_sizes(640, 640, 1, 0, 480, 1), []);
        assert_eq!(expand_stepwise_sizes(1280, 640, 1, 480, 480, 1), []);
        assert_eq!(expand_stepwise_sizes(640, 640, 1, 720, 480, 1), []);
        assert_eq!(
            expand_stepwise_sizes(160, 200, 8, 120, 160, 8),
            vec![(160, 120)]
        );
        let aligned = expand_stepwise_sizes(640, 1280, 16, 480, 720, 16);
        assert!(aligned.contains(&(640, 480)));
        assert!(aligned.contains(&(1280, 720)));

        assert_eq!(expand_stepwise_intervals((0, 30), (1, 1)), []);
        assert_eq!(expand_stepwise_intervals((1, 0), (1, 1)), []);
        assert_eq!(expand_stepwise_intervals((1, 30), (0, 1)), []);
        assert_eq!(expand_stepwise_intervals((1, 30), (1, 0)), []);
        assert_eq!(expand_stepwise_intervals((1, 5), (1, 30)), []);
        assert_eq!(
            expand_stepwise_intervals((1, 12), (1, 11)),
            vec![FrameInterval::new(1, 12).expect("1/12")]
        );
    }

    async fn wait_then_none(
        ready: tokio::sync::oneshot::Sender<()>, rx: tokio::sync::oneshot::Receiver<()>,
    ) -> Result<Option<V4l2Buffer>, V4l2Error> {
        let _ = ready.send(());
        let _ = rx.await;
        Ok(None)
    }

    #[test]
    fn poll_elapsed_and_dequeue_helpers_cover_all_branches() {
        assert_eq!(
            check_would_block(io::Error::from(io::ErrorKind::WouldBlock)),
            Ok(())
        );
        assert_eq!(
            check_would_block(io::Error::from_raw_os_error(19)),
            Err(V4l2Error::Disconnected)
        );

        assert_eq!(finish_poll(Ok(0), 0), Ok(PollOutcome::Pending));
        assert_eq!(finish_poll(Ok(1), 0x0001), Ok(PollOutcome::Pending));
        assert_eq!(
            finish_poll(Ok(1), V4L2_POLLERR),
            Err(V4l2Error::Disconnected)
        );
        assert_eq!(
            finish_poll(Ok(1), V4L2_POLLHUP),
            Err(V4l2Error::Disconnected)
        );
        assert_eq!(
            finish_poll(Ok(1), V4L2_POLLNVAL),
            Err(V4l2Error::Disconnected)
        );
        assert_eq!(
            finish_poll(Err(rustix::io::Errno::NODEV), 0),
            Err(V4l2Error::Disconnected)
        );

        assert_eq!(elapsed_us(Duration::from_micros(12_345)), 12_345);
        assert_eq!(elapsed_us(Duration::MAX), u64::MAX);
        let before = Instant::now();
        let deadline = before + Duration::from_nanos(1);
        let after = deadline + Duration::from_nanos(1);
        assert_eq!(check_deadline(before, deadline), Ok(()));
        assert_eq!(
            check_deadline(deadline, deadline),
            Err(V4l2Error::Io(io::ErrorKind::TimedOut))
        );
        assert_eq!(
            check_deadline(after, deadline),
            Err(V4l2Error::Io(io::ErrorKind::TimedOut))
        );
        let copied = copy_view(&[1, 2, 3], 7, 99);
        assert_eq!(&*copied.bytes, &[1, 2, 3]);
        assert_eq!(copied.sequence, 7);
        assert_eq!(copied.timestamp_us, 99);

        assert_eq!(expect_buffer(Some(copied.clone())), Ok(copied));
        assert!(matches!(
            expect_buffer(None),
            Err(V4l2Error::InvalidFrame(_))
        ));
    }

    #[tokio::test]
    async fn loop_step_and_finish_blocking_dequeue_cover_all_branches() {
        let before = Instant::now();
        let deadline = before + Duration::from_nanos(1);
        let after = deadline + Duration::from_nanos(1);
        let copied = copy_view(&[1, 2, 3], 7, 99);

        // Cancelled exits immediately regardless of poll outcome or remaining deadline.
        assert_eq!(
            loop_step(Ok(PollOutcome::Pending), before, deadline, true),
            Some(Err(V4l2Error::Io(io::ErrorKind::TimedOut)))
        );
        assert_eq!(
            loop_step(
                Ok(PollOutcome::Ready(Some(copied.clone()))),
                before,
                deadline,
                true
            ),
            Some(Err(V4l2Error::Io(io::ErrorKind::TimedOut)))
        );

        // Pending retries before deadline and times out at or after deadline.
        assert_eq!(
            loop_step(Ok(PollOutcome::Pending), before, deadline, false),
            None
        );
        assert_eq!(
            loop_step(Ok(PollOutcome::Pending), deadline, deadline, false),
            Some(Err(V4l2Error::Io(io::ErrorKind::TimedOut)))
        );
        assert_eq!(
            loop_step(Ok(PollOutcome::Pending), after, deadline, false),
            Some(Err(V4l2Error::Io(io::ErrorKind::TimedOut)))
        );

        // Ready (copied or drained) and errors terminate the loop immediately.
        assert_eq!(
            loop_step(
                Ok(PollOutcome::Ready(Some(copied.clone()))),
                before,
                deadline,
                false
            ),
            Some(Ok(Some(copied.clone())))
        );
        assert_eq!(
            loop_step(Ok(PollOutcome::Ready(None)), before, deadline, false),
            Some(Ok(None))
        );
        assert_eq!(
            loop_step(Err(V4l2Error::Disconnected), before, deadline, false),
            Some(Err(V4l2Error::Disconnected))
        );

        // `finish_blocking_dequeue` unwraps completed tasks and maps JoinError to Worker.
        assert_eq!(
            finish_blocking_dequeue(Ok(Ok(Some(copied.clone())))),
            Ok(Some(copied))
        );
        assert_eq!(finish_blocking_dequeue(Ok(Ok(None))), Ok(None));
        assert_eq!(
            finish_blocking_dequeue(Ok(Err(V4l2Error::Disconnected))),
            Err(V4l2Error::Disconnected)
        );
        let (r1, rr1) = tokio::sync::oneshot::channel();
        let (t1, rx1) = tokio::sync::oneshot::channel();
        let h1 = tokio::spawn(wait_then_none(r1, rx1));
        let _ = rr1.await;
        let _ = t1.send(());
        assert_eq!(finish_blocking_dequeue(h1.await), Ok(None));

        let (r2, rr2) = tokio::sync::oneshot::channel();
        let (_t2, rx2) = tokio::sync::oneshot::channel();
        let h2 = tokio::spawn(wait_then_none(r2, rx2));
        let _ = rr2.await;
        h2.abort();
        assert_eq!(finish_blocking_dequeue(h2.await), Err(V4l2Error::Worker));
    }

    #[test]
    fn finish_poll_maps_eintr_to_pending() {
        assert_eq!(
            finish_poll(Err(rustix::io::Errno::INTR), 0),
            Ok(PollOutcome::Pending)
        );
        assert_eq!(
            finish_poll(Err(rustix::io::Errno::INTR), V4L2_POLLERR),
            Ok(PollOutcome::Pending)
        );
    }

    #[test]
    fn with_active_slot_checks_cancellation_and_slot_presence() {
        fn bump_poll(value: &mut u32) -> Result<PollOutcome, V4l2Error> {
            *value += 1;
            if *value == 1 {
                Ok(PollOutcome::Pending)
            } else {
                Err(V4l2Error::Disconnected)
            }
        }

        let mut value = 0_u32;
        assert_eq!(
            with_active_slot(Some(&mut value), true, bump_poll),
            Ok(PollOutcome::Pending)
        );
        assert_eq!(value, 0);

        assert_eq!(
            with_active_slot(None::<&mut u32>, false, bump_poll),
            Ok(PollOutcome::Pending)
        );
        assert_eq!(
            with_active_slot(Some(&mut value), false, bump_poll),
            Ok(PollOutcome::Pending)
        );
        assert_eq!(value, 1);

        assert_eq!(
            with_active_slot(Some(&mut value), false, bump_poll),
            Err(V4l2Error::Disconnected)
        );
        assert_eq!(value, 2);
    }

    #[test]
    fn map_query_ctrl_fields_and_errors_cover_all_branches() {
        assert_eq!(
            map_query_ctrl_fields(
                0x0098_0900,
                CtrlType::Integer,
                0,
                255,
                1,
                128,
                CtrlFlag::none()
            ),
            Some(V4l2ControlDesc::new(
                0x0098_0900,
                V4l2ControlKind::Integer,
                0,
                255,
                1,
                128,
                false,
            ))
        );
        // Inactive controls must be retained so auto-to-manual mode transitions can discover them.
        assert_eq!(
            map_query_ctrl_fields(
                0x009a_0902,
                CtrlType::Integer,
                3,
                2047,
                1,
                250,
                CtrlFlag::Inactive
            ),
            Some(V4l2ControlDesc::new(
                0x009a_0902,
                V4l2ControlKind::Integer,
                3,
                2047,
                1,
                250,
                false,
            ))
        );
        assert!(
            map_query_ctrl_fields(
                0x009a_090c,
                CtrlType::Boolean,
                0,
                1,
                1,
                1,
                CtrlFlag::ReadOnly
            )
            .expect("boolean")
            .read_only
        );
        assert_eq!(
            map_query_ctrl_fields(0x009a_0901, CtrlType::Menu, 0, 3, 1, 3, CtrlFlag::Grabbed)
                .expect("menu")
                .kind,
            V4l2ControlKind::Menu
        );
        assert_eq!(
            map_query_ctrl_fields(
                0x009a_0901,
                CtrlType::IntegerMenu,
                0,
                2,
                u64::MAX,
                i64::MAX,
                CtrlFlag::none()
            ),
            Some(V4l2ControlDesc::new(
                0x009a_0901,
                V4l2ControlKind::Menu,
                0,
                2,
                i32::MAX,
                0,
                false,
            ))
        );
        for blocked in [
            (CtrlType::Button, 0, 0, CtrlFlag::none()),
            (CtrlType::Integer, 0, 10, CtrlFlag::Disabled),
            (CtrlType::Integer, 0, 10, CtrlFlag::WriteOnly),
            (CtrlType::Integer, 0, 10, CtrlFlag::HasPayload),
            (CtrlType::Integer, 10, 0, CtrlFlag::none()),
            (CtrlType::Integer, i64::MIN, 10, CtrlFlag::none()),
            (CtrlType::Integer, 0, i64::MAX, CtrlFlag::none()),
        ] {
            assert_eq!(
                map_query_ctrl_fields(0x1, blocked.0, blocked.1, blocked.2, 1, 0, blocked.3),
                None
            );
        }
    }

    #[test]
    fn map_ctrl_errors_cover_all_branches() {
        for kind in [
            io::ErrorKind::InvalidInput,
            io::ErrorKind::NotFound,
            io::ErrorKind::Unsupported,
        ] {
            assert!(is_absent_ctrl_err(&io::Error::from(kind)));
            assert_eq!(map_query_ctrl_err(io::Error::from(kind)), Ok(None));
            assert_eq!(
                map_ctrl_io_err(io::Error::from(kind)),
                V4l2Error::Unsupported
            );
        }
        assert_eq!(
            map_query_ctrl_err(io::Error::from_raw_os_error(super::super::ERRNO_ENOTTY)),
            Ok(None)
        );
        assert_eq!(
            map_query_ctrl_err(io::Error::from_raw_os_error(
                super::super::ERRNO_EOPNOTSUPP_LINUX
            )),
            Ok(None)
        );
        assert_eq!(
            map_query_ctrl_err(io::Error::from_raw_os_error(super::super::ERRNO_ENODEV)),
            Err(V4l2Error::Disconnected)
        );
        assert_eq!(
            map_ctrl_io_err(io::Error::from_raw_os_error(super::super::ERRNO_ENODEV)),
            V4l2Error::Disconnected
        );
    }

    #[test]
    fn control_validation_and_with_stream_slot_cover_all_branches() {
        fn step_u32(v: &mut u32) -> Result<u32, V4l2Error> {
            if *v == 0 {
                Err(V4l2Error::Unsupported)
            } else {
                *v += 5;
                Ok(*v)
            }
        }

        let writable =
            V4l2ControlDesc::new(0x0098_0900, V4l2ControlKind::Integer, 0, 255, 1, 128, false);
        let read_only =
            V4l2ControlDesc::new(0x0098_0900, V4l2ControlKind::Integer, 0, 255, 1, 128, true);
        assert_eq!(require_control_desc(Some(writable)), Ok(writable));
        assert_eq!(require_control_desc(None), Err(V4l2Error::Unsupported));
        assert_eq!(require_writable_control(&writable), Ok(()));
        assert_eq!(
            require_writable_control(&read_only),
            Err(V4l2Error::PermissionDenied)
        );

        let mut slot = 10_u32;
        let mut zero = 0_u32;
        assert_eq!(with_stream_slot(Some(&mut slot), step_u32), Ok(15));
        assert_eq!(slot, 15);
        assert_eq!(
            with_stream_slot(Some(&mut zero), step_u32),
            Err(V4l2Error::Unsupported)
        );
        assert_eq!(
            with_stream_slot(None::<&mut u32>, step_u32),
            Err(V4l2Error::Disconnected)
        );
    }

    #[test]
    fn xu_validation_and_error_mapping_cover_all_branches() {
        assert_eq!(
            validate_xu_query(0, 5, UvcXuRequest::GetLen, &[0, 0]),
            Err(V4l2Error::InvalidSelector(
                "UVC XU unit and selector must be non-zero"
            ))
        );
        assert_eq!(
            validate_xu_query(10, 0, UvcXuRequest::GetLen, &[0, 0]),
            Err(V4l2Error::InvalidSelector(
                "UVC XU unit and selector must be non-zero"
            ))
        );
        assert_eq!(
            validate_xu_query(10, 5, UvcXuRequest::GetLen, &[]),
            Err(V4l2Error::InvalidSelector(
                "UVC XU payload length must be between 1 and 64 bytes"
            ))
        );
        assert_eq!(
            validate_xu_query(10, 5, UvcXuRequest::GetLen, &[0; MAX_XU_PAYLOAD_LEN + 1]),
            Err(V4l2Error::InvalidSelector(
                "UVC XU payload length must be between 1 and 64 bytes"
            ))
        );
        assert_eq!(
            validate_xu_query(10, 5, UvcXuRequest::GetLen, &[0; 2]),
            Ok(0x85)
        );
        assert_eq!(
            map_xu_io_err(io::Error::from_raw_os_error(super::super::ERRNO_ENOTTY)),
            V4l2Error::Unsupported
        );
        assert_eq!(
            map_xu_io_err(io::Error::from_raw_os_error(super::super::ERRNO_ENODEV)),
            V4l2Error::Disconnected
        );
    }

    proptest! {
        #[test]
        fn frame_size_and_interval_parsers_never_panic(s in ".*") {
            let _ = parse_frame_size(&s);
            let _ = parse_frame_interval(&s);
        }
    }
}
