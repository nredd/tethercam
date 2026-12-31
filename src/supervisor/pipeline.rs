//! Paced media processing, isolated from the PTP actor by a single latest-frame slot.
//!
//! References:
//! - [RFC 6184](https://www.rfc-editor.org/rfc/rfc6184)
//! - [RFC 2435](https://www.rfc-editor.org/rfc/rfc2435)

use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError, RwLock};
use std::time::Duration;

use thiserror::Error;
use tokio::sync::{Notify, watch};

use super::Control;
#[cfg(test)]
use super::actor::jpeg_payload_from_bytes;
use super::actor::{DemandSlot, SampleSlot, SessionFrame};
use super::counters::Counters;

#[cfg(test)]
#[path = "pipeline_tests.rs"]
mod tests;
use crate::config::{CaptureMode, Streams, VideoEncoder};
use crate::media::frame::MAX_DIMENSION;
use crate::media::jpeg::DEFAULT_MAX_PIXELS;
use crate::media::scale::MIN_SCALE_BOUND;
use crate::media::select::configure_encoder_for_stream;
use crate::media::{
    ConfiguredEncoder, DEFAULT_KEYFRAME_INTERVAL_SECS, Encoder, EncoderConfig, EncoderPreference,
    FramePayload, I420Frame, JpegDecoder, ManualClock, Pacer, Profile, STILL_MAX_PIXELS,
    encode_i420_jpeg, frame_to_i420, scale_i420, scaled_dimensions,
};
use crate::rtp::{
    PacketPool, StreamConfig,
    h264::{H264Packetizer, ParameterSets},
    jpeg::{JpegPacketizer, ParsedJpeg},
};
use crate::rtsp::sdp::{MediaKind, TrackInfo};
use crate::rtsp::source::{MediaSource, Packet};
use crate::spawn_blocking_in_span;

/// Baseline JPEG quality used when re-encoding downscaled, raw, or non-RFC-2435 frames for
/// RFC 2435 MJPEG and local detection sampling.
const REENCODE_JPEG_QUALITY: u8 = 85;

/// Maximum per-axis dimension representable in an RFC 2435 RTP JPEG header (`2040` pixels).
const RFC2435_MAX_DIM: u32 = crate::rtp::jpeg::MAX_DIMENSION as u32;

/// Sub-stream media pipeline settings (`[streams.sub]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SubStreamSettings {
    pub(crate) max_width: u32,
    pub(crate) max_height: u32,
    pub(crate) bitrate: u32,
    pub(crate) frame_rate: u32,
}

/// Parameterized media pipeline settings decoupled from TOML config schema.
///
/// Populated from [`Streams`] via [`Self::from_streams`]: `CaptureMode::Still` keeps precedence
/// for `still_stream_max_width`/`still_stream_max_height`, while `CaptureMode::LiveView` wires
/// optional `streams.max_width`/`max_height` into `output_max_dims`.
#[derive(Debug, Clone)]
pub(crate) struct PipelineSettings {
    pub(crate) frame_rate: u32,
    pub(crate) bitrate: u32,
    pub(crate) h264: bool,
    pub(crate) mjpeg: bool,
    pub(crate) encoder: EncoderPreference,
    pub(crate) vaapi_device: Option<PathBuf>,
    pub(crate) output_max_dims: Option<(u32, u32)>,
    pub(crate) max_pixels: u64,
    pub(crate) publish_downscaled_samples: bool,
    pub(crate) sub: Option<SubStreamSettings>,
}

const fn map_encoder_preference(encoder: VideoEncoder) -> EncoderPreference {
    match encoder {
        VideoEncoder::Software => EncoderPreference::Software,
        VideoEncoder::Auto => EncoderPreference::Auto,
        VideoEncoder::Vaapi => EncoderPreference::Vaapi,
        VideoEncoder::VideoToolbox => EncoderPreference::VideoToolbox,
    }
}

impl PipelineSettings {
    pub(crate) fn from_streams(streams: &Streams) -> Self {
        let still_mode = streams.capture_mode == CaptureMode::Still;
        let output_max_dims = if still_mode {
            Some((
                streams.still_stream_max_width,
                streams.still_stream_max_height,
            ))
        } else {
            streams.max_width.zip(streams.max_height)
        };
        Self {
            frame_rate: streams.frame_rate,
            bitrate: streams.bitrate,
            h264: streams.h264,
            mjpeg: streams.mjpeg,
            encoder: map_encoder_preference(streams.encoder),
            vaapi_device: streams.vaapi_device.clone(),
            output_max_dims,
            max_pixels: if still_mode {
                STILL_MAX_PIXELS
            } else {
                DEFAULT_MAX_PIXELS
            },
            publish_downscaled_samples: still_mode,
            sub: streams.sub.enabled.then_some(SubStreamSettings {
                max_width: streams.sub.max_width,
                max_height: streams.sub.max_height,
                bitrate: streams.sub.bitrate,
                frame_rate: streams.sub.frame_rate,
            }),
        }
    }
}

/// A media/configuration failure, never containing camera bytes or authentication material.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum PipelineError {
    /// Invalid JPEG or unsafe dimensions.
    #[error(transparent)]
    Jpeg(#[from] crate::media::JpegError),
    /// Encoder settings or frame rejected.
    #[error(transparent)]
    Encode(#[from] crate::media::EncodeError),
    /// Invalid pacer frame rate.
    #[error(transparent)]
    Pacer(#[from] crate::media::PacerError),
    /// Invalid H.264 packetization.
    #[error(transparent)]
    H264(#[from] crate::rtp::h264::H264Error),
    /// JPEG cannot be carried by RFC 2435.
    #[error(transparent)]
    RtpJpeg(#[from] crate::rtp::jpeg::JpegError),
    /// System entropy for per-run RTP identifiers was unavailable.
    #[error("RTP entropy unavailable")]
    Random,
    /// The bounded CPU worker terminated unexpectedly.
    #[error("media worker failed")]
    Worker,
}

impl PipelineError {
    /// Static sanitized `snake_case` failure reason for structured logging.
    ///
    /// Never interpolates nested codec, JPEG, or encoder error text.
    #[must_use]
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::Jpeg(_) => "pipeline_jpeg",
            Self::Encode(_) => "pipeline_encode",
            Self::Pacer(_) => "pipeline_pacer",
            Self::H264(_) => "pipeline_h264",
            Self::RtpJpeg(_) => "pipeline_rtp_jpeg",
            Self::Random => "pipeline_random",
            Self::Worker => "pipeline_worker",
        }
    }
}

/// Maximum consecutive transient malformed live-view frames skipped before failing closed.
///
/// Matches `MAX_CONSECUTIVE_ERROR_BUFFERS` in `src/transport/v4l2/native_map.rs`.
const MAX_CONSECUTIVE_MALFORMED_FRAMES: u32 = 8;

/// Whether a [`PipelineError`] reflects a transient malformed/truncated frame that may be skipped
/// up to [`MAX_CONSECUTIVE_MALFORMED_FRAMES`] times before ending the run.
///
/// Dimension, pixel-cap, unsupported-format, encoder, packetizer, worker, and entropy errors are
/// never treated as transient.
const fn is_transient_malformed_frame(err: &PipelineError) -> bool {
    use crate::rtp::jpeg::JpegError as RtpJpegError;
    matches!(
        err,
        PipelineError::Jpeg(crate::media::JpegError::Malformed(_))
            | PipelineError::RtpJpeg(
                RtpJpegError::NotJpeg
                    | RtpJpegError::Malformed
                    | RtpJpegError::BadMarker
                    | RtpJpegError::DuplicateFrame
                    | RtpJpegError::MissingFrame
                    | RtpJpegError::MissingTable(_)
                    | RtpJpegError::BadTableId(_)
                    | RtpJpegError::MissingScan
                    | RtpJpegError::MissingEoi
                    | RtpJpegError::EmptyScan
            )
    )
}

type Queued = (u64, Packet);
const QUEUE_CAPACITY: usize = 512;

#[derive(Default)]
struct QueueState {
    packets: VecDeque<Queued>,
    sender_closed: bool,
    receiver_closed: bool,
}

struct PacketQueue {
    state: StdMutex<QueueState>,
    notify: Notify,
}

impl PacketQueue {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: StdMutex::new(QueueState::default()),
            notify: Notify::new(),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, QueueState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn drain(&self) {
        self.lock().packets.clear();
    }
}

struct PacketSender(Arc<PacketQueue>);

impl PacketSender {
    fn try_send_batch(&self, epoch: u64, pool: &PacketPool) -> bool {
        if pool.is_empty() {
            return true;
        }
        let available = {
            let state = self.0.lock();
            if state.receiver_closed {
                0
            } else {
                QUEUE_CAPACITY.saturating_sub(state.packets.len())
            }
        };
        if available == 0 {
            return false;
        }
        // Build `Arc<[u8]>` packets outside the queue lock so allocation/copying never blocks
        // `RuntimeSource::next_packet()` on the async runtime.
        let batch: Vec<Packet> = pool.iter().take(available).map(Packet::new).collect();
        self.commit_batch(epoch, batch) == pool.len()
    }

    fn commit_batch(&self, epoch: u64, batch: Vec<Packet>) -> usize {
        let pushed = {
            let mut state = self.0.lock();
            let mut pushed = 0_usize;
            for packet in batch {
                if state.receiver_closed || state.packets.len() >= QUEUE_CAPACITY {
                    break;
                }
                state.packets.push_back((epoch, packet));
                pushed += 1;
            }
            pushed
        };
        if pushed > 0 {
            self.0.notify.notify_one();
        }
        pushed
    }

    fn drain(&self) {
        self.0.drain();
    }
}

impl Drop for PacketSender {
    fn drop(&mut self) {
        self.0.lock().sender_closed = true;
        self.0.notify.notify_waiters();
    }
}

/// A cancel-safe RTP source. Cancelling a socket's poll can never cancel camera I/O.
/// The queue is bounded, stale subscription generations are discarded, and hooks only update
/// desired state; they never wait for the camera or encoder.
pub struct RuntimeSource {
    track: Arc<RwLock<TrackInfo>>,
    demand_slot: DemandSlot,
    epoch: AtomicU64,
    queue: Arc<PacketQueue>,
    control: Control,
}

impl Drop for RuntimeSource {
    fn drop(&mut self) {
        let mut state = self.queue.lock();
        state.receiver_closed = true;
        state.packets.clear();
    }
}

#[cfg(test)]
impl RuntimeSource {
    fn queued_len(&self) -> usize {
        self.queue.lock().packets.len()
    }

    fn drain_queued(&self) {
        self.queue.drain();
    }
}

impl MediaSource for RuntimeSource {
    fn track(&self) -> TrackInfo {
        self.track
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    async fn next_packet(&self) -> Option<Packet> {
        loop {
            let notified = self.queue.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut state = self.queue.lock();
                while let Some((epoch, packet)) = state.packets.pop_front() {
                    if epoch == self.epoch.load(Ordering::Relaxed) {
                        return Some(packet);
                    }
                }
                if state.sender_closed {
                    return None;
                }
            }
            notified.await;
        }
    }

    fn on_first_subscriber(&self) {
        let epoch = self
            .epoch
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1)
            .max(1);
        self.epoch.store(epoch, Ordering::Relaxed);
        self.queue.drain();
        self.demand_slot.set(&self.control.demand, epoch);
    }

    fn on_last_unsubscribe(&self) {
        self.demand_slot.set(&self.control.demand, 0);
        self.queue.drain();
    }
}

type CachedJpeg = (Arc<[u8]>, ParsedJpeg);

fn frame_mismatch(expected: (u32, u32), actual: (u32, u32)) -> PipelineError {
    crate::media::EncodeError::FrameMismatch {
        width: expected.0,
        height: expected.1,
        actual_width: actual.0,
        actual_height: actual.1,
    }
    .into()
}

/// Reusable decode, raw-pixel conversion, downscale, and RFC 2435 JPEG re-encode cache keyed by
/// incoming `Arc<[u8]>` pointer identity so duplicate pacer ticks skip decoding, conversion,
/// downscaling, and JPEG re-encoding.
struct DecodeCache {
    decoder: JpegDecoder,
    decode_buf: I420Frame,
    frame: I420Frame,
    output_max_dims: Option<(u32, u32)>,
    mjpeg_enabled: bool,
    cached_i420: Option<Arc<[u8]>>,
    cached_jpeg: Option<CachedJpeg>,
    last_sampled_source: Option<Arc<[u8]>>,
    jpeg_scratch: Vec<u8>,
    #[cfg(test)]
    decode_count: u64,
    #[cfg(test)]
    jpeg_parse_count: u64,
    #[cfg(test)]
    jpeg_reencode_count: u64,
}

impl DecodeCache {
    fn clear(&mut self) {
        self.cached_i420 = None;
        self.cached_jpeg = None;
        self.last_sampled_source = None;
    }

    fn ensure_i420(&mut self, payload: &FramePayload) -> Result<(), PipelineError> {
        let src_arc = payload.bytes_arc();
        if self
            .cached_i420
            .as_ref()
            .is_some_and(|prev| Arc::ptr_eq(prev, src_arc))
        {
            return Ok(());
        }
        self.cached_i420 = None;
        if self
            .cached_jpeg
            .as_ref()
            .is_some_and(|(prev, _)| !Arc::ptr_eq(prev, src_arc))
        {
            self.cached_jpeg = None;
        }
        #[cfg(test)]
        {
            self.decode_count += 1;
        }
        let scale =
            effective_scale_bounds(self.output_max_dims, self.mjpeg_enabled, payload.is_jpeg());
        decode_and_scale(
            payload,
            scale,
            &mut self.decoder,
            &mut self.decode_buf,
            &mut self.frame,
        )?;
        self.cached_i420 = Some(Arc::clone(src_arc));
        Ok(())
    }

    fn try_passthrough_rfc2435_jpeg(
        &mut self, payload: &FramePayload, format: (u32, u32),
    ) -> Result<Option<ParsedJpeg>, PipelineError> {
        let src_arc = payload.bytes_arc();
        if let Some((prev_src, cached)) = &self.cached_jpeg
            && Arc::ptr_eq(prev_src, src_arc)
        {
            return Ok(Some(cached.clone()));
        }
        let FramePayload::Jpeg {
            bytes,
            width,
            height,
        } = payload
        else {
            return Ok(None);
        };
        let dims = (*width, *height);
        let skip_passthrough = self.output_max_dims.is_some() && dims != (0, 0) && dims != format;
        if skip_passthrough {
            return Ok(None);
        }
        #[cfg(test)]
        {
            self.jpeg_parse_count += 1;
        }
        match ParsedJpeg::parse(Arc::clone(bytes)) {
            Ok(parsed) => {
                let actual = (u32::from(parsed.width()), u32::from(parsed.height()));
                if actual == format {
                    self.cached_jpeg = Some((Arc::clone(bytes), parsed.clone()));
                    return Ok(Some(parsed));
                }
                if self.output_max_dims.is_none() {
                    return Err(frame_mismatch(format, actual));
                }
                Ok(None)
            }
            Err(err) if self.output_max_dims.is_none() && !is_reencodable_jpeg_layout(&err) => {
                Err(err.into())
            }
            Err(_) => Ok(None),
        }
    }

    fn ensure_i420_matching(
        &mut self, payload: &FramePayload, format: (u32, u32),
    ) -> Result<(), PipelineError> {
        self.ensure_i420(payload)?;
        let actual = (self.frame.width(), self.frame.height());
        if actual != format {
            return Err(frame_mismatch(format, actual));
        }
        Ok(())
    }

    fn validate_rfc2435_jpeg(
        &mut self, payload: &FramePayload, format: (u32, u32),
    ) -> Result<(), PipelineError> {
        if self.output_max_dims.is_some() || !payload.is_jpeg() {
            return Ok(());
        }
        if self
            .try_passthrough_rfc2435_jpeg(payload, format)?
            .is_none()
        {
            self.ensure_i420_matching(payload, format)?;
        }
        Ok(())
    }

    fn ensure_rfc2435_jpeg(
        &mut self, payload: &FramePayload, format: (u32, u32),
    ) -> Result<ParsedJpeg, PipelineError> {
        if let Some(parsed) = self.try_passthrough_rfc2435_jpeg(payload, format)? {
            return Ok(parsed);
        }
        self.ensure_i420_matching(payload, format)?;
        #[cfg(test)]
        {
            self.jpeg_reencode_count += 1;
        }
        encode_i420_jpeg(&self.frame, REENCODE_JPEG_QUALITY, &mut self.jpeg_scratch)
            .map_err(PipelineError::from)
            .and_then(|()| {
                ParsedJpeg::parse(Arc::from(self.jpeg_scratch.as_slice()))
                    .map_err(PipelineError::from)
            })
            .inspect(|parsed| {
                self.cached_jpeg = Some((Arc::clone(payload.bytes_arc()), parsed.clone()));
            })
    }
}

/// One stateful decode/encode/packetization worker. Only one job can be in flight.
struct Processor {
    cache: DecodeCache,
    format: (u32, u32),
    sub_max_dims: Option<(u32, u32)>,
    sub_frame: I420Frame,
    cached_sub_i420: Option<Arc<[u8]>>,
    publish_downscaled_samples: bool,
    samples: Option<SampleSlot>,
    encoder: Option<ConfiguredEncoder>,
    sub_encoder: Option<ConfiguredEncoder>,
    h264: H264Packetizer,
    jpeg: JpegPacketizer,
    sub_h264: H264Packetizer,
    annex_b: Vec<u8>,
    pool: PacketPool,
    outputs: [PacketSender; 3],
    epochs: [u64; 3],
    counters: Arc<Counters>,
    #[cfg(test)]
    sub_scale_count: u64,
}

impl Processor {
    fn clear_cache(&mut self) {
        self.cache.clear();
        self.cached_sub_i420 = None;
    }

    fn still_sample_slot(&self, payload: &FramePayload) -> Option<SampleSlot> {
        if !self.publish_downscaled_samples
            || self
                .cache
                .last_sampled_source
                .as_ref()
                .is_some_and(|prev| Arc::ptr_eq(prev, payload.bytes_arc()))
        {
            return None;
        }
        self.samples.clone()
    }

    fn prepare_sub_frame(
        &mut self, payload: &FramePayload, max_w: u32, max_h: u32,
    ) -> Result<(), PipelineError> {
        self.cache.ensure_i420(payload)?;
        let src_arc = payload.bytes_arc();
        if !self
            .cached_sub_i420
            .as_ref()
            .is_some_and(|prev| Arc::ptr_eq(prev, src_arc))
        {
            self.cached_sub_i420 = None;
            #[cfg(test)]
            {
                self.sub_scale_count += 1;
            }
            scale_i420(&self.cache.frame, &mut self.sub_frame, max_w, max_h)
                .map_err(crate::media::JpegError::from)?;
            self.cached_sub_i420 = Some(Arc::clone(src_arc));
        }
        Ok(())
    }

    fn install_decoded(&mut self, decoded: DecodedFrame, src_arc: &Arc<[u8]>, clear_sampled: bool) {
        self.sub_frame = decoded.sub_frame;
        self.cache.decoder = decoded.decoder;
        self.cache.decode_buf = decoded.decode_buf;
        self.cache.frame = decoded.frame;
        self.cache.cached_i420 = Some(Arc::clone(src_arc));
        self.cache.cached_jpeg = None;
        self.cached_sub_i420 = self.sub_max_dims.is_some().then(|| Arc::clone(src_arc));
        if clear_sampled {
            self.cache.last_sampled_source = None;
        }
    }

    fn process(
        &mut self, main_work: Option<(&SessionFrame, u32)>, sub_work: Option<(&SessionFrame, u32)>,
        epochs: [u64; 3],
    ) -> Result<(), PipelineError> {
        let [main_epoch, jpeg_epoch, sub_epoch] = epochs;
        let need_i420 = (main_epoch != 0 && self.encoder.is_some())
            || (sub_epoch != 0 && self.sub_encoder.is_some());
        let sub_target = if sub_epoch != 0
            && let Some((frame, _)) = sub_work
            && self.sub_encoder.is_some()
        {
            self.sub_max_dims.map(|dims| (frame, dims))
        } else {
            None
        };

        // Phase 1: decode, validate, scale, and re-encode without publishing or mutating epochs.
        // Sub runs before main so `self.sub_frame` retains `sub_work` and `self.cache.frame` holds
        // `main_work` if they ever differ; identical frames hit `Arc::ptr_eq`.
        if let Some((sub_frame_in, (max_w, max_h))) = sub_target {
            self.prepare_sub_frame(&sub_frame_in.payload, max_w, max_h)?;
        }
        if let Some((frame, _)) = main_work.or(sub_work)
            && need_i420
        {
            self.cache.ensure_i420(&frame.payload)?;
        }
        let validated_mjpeg = if jpeg_epoch != 0
            && let Some((frame, _)) = main_work
        {
            Some(
                self.cache
                    .ensure_rfc2435_jpeg(&frame.payload, self.format)?,
            )
        } else {
            if jpeg_epoch != 0
                && let Some((frame, _)) = sub_work
            {
                self.cache
                    .validate_rfc2435_jpeg(&frame.payload, self.format)?;
            }
            None
        };
        let still_sample = if let Some((frame, _)) = main_work.or(sub_work)
            && let Some(samples) = self.still_sample_slot(&frame.payload)
        {
            Some((
                frame,
                samples,
                self.cache
                    .ensure_rfc2435_jpeg(&frame.payload, self.format)?
                    .bytes(),
            ))
        } else {
            None
        };

        // Phase 2: encode, packetize, publish, and commit active epochs.
        if let Some((_, timestamp)) = main_work {
            if main_epoch != 0 {
                self.main(timestamp, main_epoch)?;
            }
            if let Some(parsed) = validated_mjpeg {
                self.mjpeg(&parsed, timestamp, jpeg_epoch);
            }
            self.epochs[0] = main_epoch;
            self.epochs[1] = jpeg_epoch;
        } else {
            if main_epoch == 0 {
                self.epochs[0] = 0;
            }
            if jpeg_epoch == 0 {
                self.epochs[1] = 0;
            }
        }
        if let Some((_, timestamp)) = sub_work {
            if sub_epoch != 0 {
                self.sub(timestamp, sub_epoch)?;
            }
            self.epochs[2] = sub_epoch;
        } else if sub_epoch == 0 {
            self.epochs[2] = 0;
        }
        if let Some((frame, samples, sampled)) = still_sample {
            self.publish_still_sample(frame, &samples, sampled);
        }
        Ok(())
    }

    fn main(&mut self, timestamp: u32, epoch: u64) -> Result<(), PipelineError> {
        let Some(encoder) = &mut self.encoder else {
            return Ok(());
        };
        if self.epochs[0] != epoch {
            encoder.force_keyframe();
        }
        encoder.encode(&self.cache.frame, &mut self.annex_b)?;
        let [main_tx, _, _] = &self.outputs;
        self.h264
            .packetize(&self.annex_b, timestamp, &mut self.pool)
            .map(|()| publish(main_tx, epoch, &self.pool, &self.counters))
            .map_err(PipelineError::from)
    }

    fn mjpeg(&mut self, parsed: &ParsedJpeg, timestamp: u32, epoch: u64) {
        let [_, jpeg_tx, _] = &self.outputs;
        self.jpeg
            .packetize_info(&parsed.as_info(), timestamp, &mut self.pool);
        publish(jpeg_tx, epoch, &self.pool, &self.counters);
    }

    fn sub(&mut self, timestamp: u32, epoch: u64) -> Result<(), PipelineError> {
        let Some(sub_encoder) = &mut self.sub_encoder else {
            return Ok(());
        };
        if self.epochs[2] != epoch {
            sub_encoder.force_keyframe();
        }
        sub_encoder.encode(&self.sub_frame, &mut self.annex_b)?;
        let [_, _, sub_tx] = &self.outputs;
        self.sub_h264
            .packetize(&self.annex_b, timestamp, &mut self.pool)
            .map(|()| publish(sub_tx, epoch, &self.pool, &self.counters))
            .map_err(PipelineError::from)
    }

    fn publish_still_sample(
        &mut self, frame: &SessionFrame, samples: &SampleSlot, jpeg_bytes: Arc<[u8]>,
    ) {
        let (width, height) = self.format;
        self.cache.last_sampled_source = Some(Arc::clone(frame.payload.bytes_arc()));
        let sampled_payload = FramePayload::Jpeg {
            bytes: jpeg_bytes,
            width,
            height,
        };
        let _ = samples.publish_for_session(frame.session_gen, sampled_payload);
    }
}

fn publish(tx: &PacketSender, epoch: u64, pool: &PacketPool, counters: &Counters) {
    // Never wait for network clients. Once a queue fills, drop the rest of this frame.
    if !tx.try_send_batch(epoch, pool) {
        counters.queue_dropped();
    }
}

/// Count the pacer's overrun drops since `seen`. They only count while someone streams: with no
/// subscriber every refreshed frame replaces an unemitted one, which is not a loss.
fn account_drops(counters: &Counters, active: bool, dropped: u64, seen: &mut u64) {
    if active {
        counters.non_queue_dropped(dropped.saturating_sub(*seen));
    }
    *seen = dropped;
}

#[derive(Clone, Copy)]
struct StreamActivity {
    main_or_mjpeg: bool,
    sub: bool,
}

#[derive(Default)]
struct DropWatermarks {
    main: u64,
    sub: u64,
}

struct StreamPacers {
    main: Pacer<SessionFrame, ManualClock>,
    sub: Option<Pacer<SessionFrame, ManualClock>>,
    seen_drops: DropWatermarks,
}

impl StreamPacers {
    fn new(
        main_fps: u32, sub_fps: Option<u32>, clock: &ManualClock,
    ) -> Result<Self, PipelineError> {
        let main = Pacer::new(main_fps, clock.clone())?;
        let sub = sub_fps
            .map(|fps| Pacer::new(fps, clock.clone()))
            .transpose()?;
        Ok(Self {
            main,
            sub,
            seen_drops: DropWatermarks::default(),
        })
    }

    fn push_and_account(
        &mut self, frame: SessionFrame, counters: &Counters, active: StreamActivity,
    ) {
        if let Some(sub) = &mut self.sub {
            sub.push(frame.clone());
            account_drops(
                counters,
                active.sub,
                sub.stats().dropped,
                &mut self.seen_drops.sub,
            );
        }
        self.main.push(frame);
        account_drops(
            counters,
            active.main_or_mjpeg,
            self.main.stats().dropped,
            &mut self.seen_drops.main,
        );
    }

    fn poll_work(
        &mut self, active: StreamActivity, timestamp_base: u32,
    ) -> (PacedFrame, PacedFrame) {
        let main_work = if active.main_or_mjpeg {
            self.main.poll().map(|paced| {
                (
                    paced.frame.clone(),
                    crate::rtp::timestamp_from_duration(paced.due, timestamp_base),
                )
            })
        } else {
            None
        };
        let sub_work = if active.sub {
            self.sub.as_mut().and_then(|sub| {
                sub.poll().map(|paced| {
                    (
                        paced.frame.clone(),
                        crate::rtp::timestamp_from_duration(paced.due, timestamp_base),
                    )
                })
            })
        } else {
            None
        };
        (main_work, sub_work)
    }

    fn next_due_wait(&self, active: StreamActivity) -> Option<Duration> {
        let main_wait = if active.main_or_mjpeg {
            self.main.time_until_due()
        } else {
            None
        };
        let sub_wait = if active.sub {
            self.sub.as_ref().and_then(Pacer::time_until_due)
        } else {
            None
        };
        match (main_wait, sub_wait) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn clear(&mut self) {
        self.main.clear();
        if let Some(sub) = &mut self.sub {
            sub.clear();
        }
    }

    fn replace_latest(&mut self, frame: SessionFrame) {
        if let Some(sub) = &mut self.sub {
            sub.replace_latest(frame.clone());
        }
        self.main.replace_latest(frame);
    }
}

type PacedFrame = Option<(SessionFrame, u32)>;
type Processed = (Processor, Result<(), PipelineError>);
type WorkTick = (PacedFrame, PacedFrame, [u64; 3]);
type SpawnWorker = fn(Processor, WorkTick) -> tokio::task::JoinHandle<Processed>;

fn spawn_worker(mut processor: Processor, tick: WorkTick) -> tokio::task::JoinHandle<Processed> {
    spawn_blocking_in_span(move || {
        let (main_work, sub_work, epochs) = tick;
        let result = processor.process(
            main_work.as_ref().map(|(f, ts)| (f, *ts)),
            sub_work.as_ref().map(|(f, ts)| (f, *ts)),
            epochs,
        );
        (processor, result)
    })
}

fn worker_result<T>(result: Result<T, tokio::task::JoinError>) -> Result<T, PipelineError> {
    result.map_err(|_| PipelineError::Worker)
}

async fn drop_processor(processor: Processor) {
    // Drop encoders on the blocking pool so thread-backed encoders (such as VA-API) never
    // synchronously join worker threads on the Tokio executor.
    let _ = spawn_blocking_in_span(move || drop(processor)).await;
}

fn finish_blocking<T>(
    result: Result<Result<T, PipelineError>, tokio::task::JoinError>,
) -> Result<T, PipelineError> {
    match result {
        Ok(outcome) => outcome,
        Err(_) => Err(PipelineError::Worker),
    }
}

/// Per-run packetizer settings and the shared random timestamp origin.
type RtpConfig = ([StreamConfig; 3], u32);

/// Draw per-run RTP identities, initial sequence numbers and the timestamp origin. Pair distinct
/// SSRCs by flipping low bits, keeping every local stream distinct without retries.
fn stream_configs(
    fill: &mut dyn FnMut(&mut [u8]) -> Result<(), getrandom::Error>,
) -> Result<RtpConfig, PipelineError> {
    let mut bytes = [0_u8; 14];
    fill(&mut bytes).map_err(|_| PipelineError::Random)?;
    let [
        id0,
        id1,
        id2,
        id3,
        main_hi,
        main_lo,
        jpeg_hi,
        jpeg_lo,
        sub_hi,
        sub_lo,
        ts0,
        ts1,
        ts2,
        ts3,
    ] = bytes;
    let ssrc = u32::from_be_bytes([id0, id1, id2, id3]);
    let config = |payload_type, ssrc, initial_sequence| StreamConfig {
        payload_type,
        ssrc,
        initial_sequence,
        mtu: 1200,
    };
    Ok((
        [
            config(96, ssrc, u16::from_be_bytes([main_hi, main_lo])),
            config(26, ssrc ^ 1, u16::from_be_bytes([jpeg_hi, jpeg_lo])),
            config(96, ssrc ^ 2, u16::from_be_bytes([sub_hi, sub_lo])),
        ],
        u32::from_be_bytes([ts0, ts1, ts2, ts3]),
    ))
}

/// Cap an explicit scale bound to [`RFC2435_MAX_DIM`] when MJPEG is enabled, preserving invalid
/// bounds above [`MAX_DIMENSION`] so `scaled_dimensions` still rejects them.
const fn cap_rfc2435_bound(bound: u32) -> u32 {
    if bound > MAX_DIMENSION {
        bound
    } else if bound > RFC2435_MAX_DIM {
        RFC2435_MAX_DIM
    } else {
        bound
    }
}

/// Compute the `(max_w, max_h)` scaling ceiling for a payload under pipeline settings.
///
/// - Explicit `output_max_dims` applies to every payload (capped to `<= 2040` per axis when
///   `mjpeg` is enabled).
/// - Uncompressed raw payloads (`Yuyv`, `Nv12`, `Grey8`, `Y16`) with `mjpeg = true` and no
///   explicit bound auto-align down to multiples of `8` within `2040x2040` (for example `340x340`
///   IR -> `336x336`).
/// - Unscaled JPEGs return `None` so RFC 2435 compliant JPEGs pass through zero-copy and
///   oversized/unaligned JPEGs remain fail-closed.
fn effective_scale_bounds(
    output_max_dims: Option<(u32, u32)>, mjpeg: bool, is_jpeg: bool,
) -> Option<(u32, u32)> {
    match output_max_dims {
        Some((max_w, max_h)) => {
            if mjpeg {
                Some((cap_rfc2435_bound(max_w), cap_rfc2435_bound(max_h)))
            } else {
                Some((max_w, max_h))
            }
        }
        None if mjpeg && !is_jpeg => Some((RFC2435_MAX_DIM, RFC2435_MAX_DIM)),
        None => None,
    }
}

/// Whether a [`crate::rtp::jpeg::JpegError`] indicates a valid, decodable JPEG encoding layout
/// that RFC 2435 cannot carry verbatim (such as 3 distinct DQT tables, non-standard Huffman
/// tables, 4:4:4 sampling, grayscale, or progressive coding) and may safely fall back to cached
/// baseline `4:2:0` re-encoding when its dimensions already fit RFC 2435.
const fn is_reencodable_jpeg_layout(err: &crate::rtp::jpeg::JpegError) -> bool {
    use crate::rtp::jpeg::JpegError as RtpJpegError;
    matches!(
        err,
        RtpJpegError::UnsupportedTableLayout
            | RtpJpegError::UnsupportedHuffman
            | RtpJpegError::UnsupportedSampling
            | RtpJpegError::UnsupportedComponents
            | RtpJpegError::UnsupportedScan
            | RtpJpegError::Progressive
            | RtpJpegError::MultipleScans
            | RtpJpegError::UnsupportedFrameType(_)
            | RtpJpegError::UnsupportedPrecision
    )
}

/// Whether `(width, height)` are representable in an RFC 2435 header (`8..=2040`, multiples of 8).
fn is_rfc2435_dimensions(width: u32, height: u32) -> bool {
    [width, height]
        .into_iter()
        .all(|dim| (MIN_SCALE_BOUND..=RFC2435_MAX_DIM).contains(&dim) && dim.is_multiple_of(8))
}

fn expected_output_dims(
    output_max_dims: Option<(u32, u32)>, mjpeg: bool, is_jpeg: bool, source: (u32, u32),
) -> Option<(u32, u32)> {
    match effective_scale_bounds(output_max_dims, mjpeg, is_jpeg) {
        Some((max_w, max_h)) => scaled_dimensions(source.0, source.1, max_w, max_h).ok(),
        None => Some(source),
    }
}

struct DecodedFrame {
    decoder: JpegDecoder,
    decode_buf: I420Frame,
    frame: I420Frame,
    sub_frame: I420Frame,
    source_dims: (u32, u32),
}

struct ValidatedFrame {
    decoded: DecodedFrame,
    encoder: Option<ConfiguredEncoder>,
    sub_encoder: Option<ConfiguredEncoder>,
}

enum IngestDecision {
    Push,
    Skip,
}

/// Decode `payload` into `frame`, bypassing `decode_buf` when unscaled or when a raw frame's
/// dimensions already satisfy `scale`, and swapping buffers when a decoded JPEG already fits.
fn decode_and_scale(
    payload: &FramePayload, scale: Option<(u32, u32)>, decoder: &mut JpegDecoder,
    decode_buf: &mut I420Frame, frame: &mut I420Frame,
) -> Result<(u32, u32), PipelineError> {
    let Some((max_w, max_h)) = scale else {
        frame_to_i420(payload, decoder, frame)?;
        return Ok((frame.width(), frame.height()));
    };
    let (raw_w, raw_h) = payload.dimensions();
    let direct_raw =
        !payload.is_jpeg() && scaled_dimensions(raw_w, raw_h, max_w, max_h) == Ok((raw_w, raw_h));
    let source_dims = {
        let target: &mut I420Frame = if direct_raw { frame } else { decode_buf };
        frame_to_i420(payload, decoder, target)?;
        (target.width(), target.height())
    };
    if direct_raw {
        return Ok(source_dims);
    }
    if scaled_dimensions(source_dims.0, source_dims.1, max_w, max_h) == Ok(source_dims) {
        std::mem::swap(decode_buf, frame);
        return Ok(source_dims);
    }
    scale_i420(decode_buf, frame, max_w, max_h).map_err(crate::media::JpegError::from)?;
    Ok(source_dims)
}

/// Decode, optionally scale, and validate a frame (including RFC 2435 and optional sub-stream
/// scaling) without opening or replacing encoders.
fn decode_and_validate_frame(
    first: &FramePayload, settings: &PipelineSettings,
) -> Result<DecodedFrame, PipelineError> {
    let scale = effective_scale_bounds(settings.output_max_dims, settings.mjpeg, first.is_jpeg());
    let mut decoder = JpegDecoder::with_max_pixels(settings.max_pixels);
    let mut decode_buf = I420Frame::default();
    let mut frame = I420Frame::default();
    let source_dims = decode_and_scale(first, scale, &mut decoder, &mut decode_buf, &mut frame)?;
    // `scale` is `None` while `settings.mjpeg` is true only when `first` is `FramePayload::Jpeg`.
    if scale.is_none()
        && settings.mjpeg
        && let Err(err) = crate::rtp::jpeg::JpegInfo::parse(first.bytes())
        && !(is_reencodable_jpeg_layout(&err)
            && is_rfc2435_dimensions(source_dims.0, source_dims.1))
    {
        return Err(err.into());
    }
    let sub_frame = if let Some(sub) = settings.sub {
        let mut sub_frame = I420Frame::default();
        scale_i420(&frame, &mut sub_frame, sub.max_width, sub.max_height)
            .map_err(crate::media::JpegError::from)?;
        sub_frame
    } else {
        I420Frame::default()
    };
    Ok(DecodedFrame {
        decoder,
        decode_buf,
        frame,
        sub_frame,
        source_dims,
    })
}

fn open_validated_encoders(
    decoded: DecodedFrame, settings: &PipelineSettings, main_encoder: EncoderPreference,
    sub_encoder_pref: EncoderPreference,
) -> Result<ValidatedFrame, PipelineError> {
    let encoder = if settings.h264 {
        Some(configure_encoder_for_stream(
            EncoderConfig {
                width: decoded.frame.width(),
                height: decoded.frame.height(),
                fps: settings.frame_rate,
                bitrate_bps: settings.bitrate,
                keyframe_interval: settings
                    .frame_rate
                    .saturating_mul(DEFAULT_KEYFRAME_INTERVAL_SECS),
                profile: Profile::Baseline,
            },
            main_encoder,
            settings.vaapi_device.clone(),
            "main",
        )?)
    } else {
        None
    };
    let sub_encoder = if let Some(sub) = settings.sub {
        Some(configure_encoder_for_stream(
            EncoderConfig {
                width: decoded.sub_frame.width(),
                height: decoded.sub_frame.height(),
                fps: sub.frame_rate,
                bitrate_bps: sub.bitrate,
                keyframe_interval: sub
                    .frame_rate
                    .saturating_mul(DEFAULT_KEYFRAME_INTERVAL_SECS),
                profile: Profile::Baseline,
            },
            sub_encoder_pref,
            settings.vaapi_device.clone(),
            "sub",
        )?)
    } else {
        None
    };
    Ok(ValidatedFrame {
        decoded,
        encoder,
        sub_encoder,
    })
}

/// Everything `prepare` requires of the first frame: decode/convert via [`frame_to_i420`] (with
/// optional scaling or raw-frame RFC 2435 alignment), RFC 2435 validation (with layout-only
/// re-encode fallback for compliant dimensions), and accepted main and optional sub-stream H.264
/// encoder configurations. Returns the pieces `prepare` keeps.
fn validate_first(
    first: &FramePayload, settings: &PipelineSettings,
) -> Result<ValidatedFrame, PipelineError> {
    let decoded = decode_and_validate_frame(first, settings)?;
    open_validated_encoders(decoded, settings, settings.encoder, settings.encoder)
}

/// Whether `run` would accept `first` as its first JPEG frame under `settings`: the same checks as
/// [`Pipeline::prepare`], so `doctor` cannot report ready for a frame `run` rejects.
///
/// # Errors
/// The [`PipelineError`] `prepare` would return.
#[cfg(test)]
pub(crate) fn check_first_frame(first: &[u8], settings: &Streams) -> Result<(), PipelineError> {
    let payload = jpeg_payload_from_bytes(Arc::from(first));
    check_first_payload(&payload, &PipelineSettings::from_streams(settings))
}

/// Whether `run` would accept `first` as its first [`FramePayload`] under `settings`.
///
/// # Errors
/// The [`PipelineError`] [`Pipeline::prepare`] would return.
pub(crate) fn check_first_payload(
    first: &FramePayload, settings: &PipelineSettings,
) -> Result<(), PipelineError> {
    validate_first(first, settings).map(drop)
}

fn encoder_backend_of(
    main: Option<&ConfiguredEncoder>, sub: Option<&ConfiguredEncoder>,
) -> Option<&'static str> {
    main.or(sub).map(ConfiguredEncoder::backend_name)
}

fn encoder_profile(encoder: Option<&ConfiguredEncoder>) -> Profile {
    encoder.map_or(Profile::Baseline, |encoder| encoder.config().profile)
}

fn format_h264_fmtp(sps: &[u8], pps: &[u8]) -> String {
    let sets = ParameterSets {
        sps: vec![sps.to_vec()],
        pps: vec![pps.to_vec()],
    };
    let sprop = sets.sprop_parameter_sets();
    if let Some(profile_level_id) = sets.profile_level_id() {
        format!(
            "packetization-mode=1;profile-level-id={profile_level_id};sprop-parameter-sets={sprop}"
        )
    } else {
        format!("packetization-mode=1;sprop-parameter-sets={sprop}")
    }
}

fn h264_fmtp(encoder: Option<&ConfiguredEncoder>) -> Option<String> {
    encoder.map(|encoder| format_h264_fmtp(encoder.sps(), encoder.pps()))
}

type ResizeHook = Box<dyn Fn(NonZeroU32, NonZeroU32, Option<(NonZeroU32, NonZeroU32)>) + Send>;

pub(crate) struct Pipeline {
    processor: Processor,
    frames: watch::Receiver<Option<SessionFrame>>,
    control: Control,
    settings: PipelineSettings,
    h264_track: Arc<RwLock<TrackInfo>>,
    sub_track: Arc<RwLock<TrackInfo>>,
    reconfigure: Option<ResizeHook>,
    timestamp_base: u32,
    source_dims: (u32, u32),
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) sub_dims: Option<(u32, u32)>,
    pub(crate) main_profile: Profile,
    pub(crate) sub_profile: Profile,
    main_encoder: EncoderPreference,
    sub_encoder: EncoderPreference,
    #[cfg(test)]
    frames_ingested: Arc<AtomicU64>,
}

impl Pipeline {
    pub(crate) fn prepare(
        first: &FramePayload, settings: &PipelineSettings, control: Control,
    ) -> Result<(Self, [Arc<RuntimeSource>; 3]), PipelineError> {
        Self::prepare_with_streams(
            first,
            settings,
            control,
            stream_configs(&mut getrandom::fill),
        )
    }

    pub(crate) async fn prepare_async(
        first: FramePayload, settings: PipelineSettings, control: Control,
    ) -> Result<(Self, [Arc<RuntimeSource>; 3]), PipelineError> {
        finish_blocking(
            spawn_blocking_in_span(move || Self::prepare(&first, &settings, control)).await,
        )
    }

    pub(crate) async fn drop_processor_async(self) {
        drop_processor(self.processor).await;
    }

    pub(crate) fn with_reconfigure(
        mut self,
        reconfigure: impl Fn(NonZeroU32, NonZeroU32, Option<(NonZeroU32, NonZeroU32)>) + Send + 'static,
    ) -> Self {
        self.reconfigure = Some(Box::new(reconfigure));
        self
    }

    pub(crate) fn encoder_backend(&self) -> Option<&'static str> {
        encoder_backend_of(
            self.processor.encoder.as_ref(),
            self.processor.sub_encoder.as_ref(),
        )
    }

    pub(crate) fn sub_encoder_backend(&self) -> Option<&'static str> {
        self.processor
            .sub_encoder
            .as_ref()
            .map(ConfiguredEncoder::backend_name)
    }

    fn prepare_with_streams(
        first: &FramePayload, settings: &PipelineSettings, control: Control,
        streams: Result<RtpConfig, PipelineError>,
    ) -> Result<(Self, [Arc<RuntimeSource>; 3]), PipelineError> {
        let ([main_config, jpeg_config, sub_config], timestamp_base) = streams?;
        let validated = validate_first(first, settings)?;
        let output_dims = (
            validated.decoded.frame.width(),
            validated.decoded.frame.height(),
        );
        let sub_dims = validated.sub_encoder.as_ref().map(|_| {
            (
                validated.decoded.sub_frame.width(),
                validated.decoded.sub_frame.height(),
            )
        });
        let main_profile = encoder_profile(validated.encoder.as_ref());
        let sub_profile = encoder_profile(validated.sub_encoder.as_ref());
        let main_encoder = validated
            .encoder
            .as_ref()
            .map_or(settings.encoder, ConfiguredEncoder::resolved_preference);
        let sub_encoder = validated
            .sub_encoder
            .as_ref()
            .map_or(settings.encoder, ConfiguredEncoder::resolved_preference);
        control.publish_stream_format(
            validated.decoded.source_dims,
            output_dims,
            encoder_backend_of(validated.encoder.as_ref(), validated.sub_encoder.as_ref()),
            validated
                .sub_encoder
                .as_ref()
                .map(ConfiguredEncoder::backend_name),
        );
        let (h264_track, sub_track, queues, sources) =
            build_tracks_and_sources(&validated, &control);
        let [h264_queue, jpeg_queue, sub_queue] = queues;
        let h264 = H264Packetizer::new(main_config)?;
        let jpeg = JpegPacketizer::new(jpeg_config)?;
        let sub_h264 = H264Packetizer::new(sub_config)?;
        let source_dims = validated.decoded.source_dims;
        let processor = build_processor(
            validated,
            settings,
            output_dims,
            (h264, jpeg, sub_h264),
            [
                PacketSender(h264_queue),
                PacketSender(jpeg_queue),
                PacketSender(sub_queue),
            ],
            &control,
        );
        Ok((
            Self {
                source_dims,
                width: output_dims.0,
                height: output_dims.1,
                sub_dims,
                main_profile,
                sub_profile,
                main_encoder,
                sub_encoder,
                processor,
                frames: control.frames.clone(),
                control,
                settings: settings.clone(),
                h264_track,
                sub_track,
                reconfigure: None,
                timestamp_base,
                #[cfg(test)]
                frames_ingested: Arc::new(AtomicU64::new(0)),
            },
            sources,
        ))
    }

    /// Reconfigure the pipeline in place when a frame's target output dimensions differ from the
    /// active format, or update source dimensions (and install the decoded frame into the cache to
    /// avoid a second decode) when only the unscaled input changed. Returns
    /// [`IngestDecision::Push`] when the frame should be pushed to the pacers, or
    /// [`IngestDecision::Skip`] when a transient malformed resize or source-change frame was
    /// skipped without disturbing active encoders, published dimensions, pacers, or `last_good`.
    /// Steady-state frames perform no decode here.
    async fn maybe_reconfigure(
        &mut self, payload: &FramePayload, pacers: &mut StreamPacers, health: &mut FrameHealth,
    ) -> Result<IngestDecision, PipelineError> {
        let actual_source = match payload {
            FramePayload::Jpeg { bytes, .. } => {
                JpegDecoder::with_max_pixels(self.settings.max_pixels)
                    .dimensions_within(bytes)
                    .ok()
            }
            raw => Some(raw.dimensions()),
        };
        let Some((source_dims, target_output)) = actual_source.and_then(|source_dims| {
            expected_output_dims(
                self.settings.output_max_dims,
                self.settings.mjpeg,
                payload.is_jpeg(),
                source_dims,
            )
            .map(|target_output| (source_dims, target_output))
        }) else {
            return Ok(IngestDecision::Push);
        };
        if target_output == self.processor.format && source_dims == self.source_dims {
            return Ok(IngestDecision::Push);
        }
        let payload_clone = payload.clone();
        let settings = self.settings.clone();
        let decoded = match finish_blocking(
            spawn_blocking_in_span(move || decode_and_validate_frame(&payload_clone, &settings))
                .await,
        ) {
            Ok(decoded) => decoded,
            Err(err) => {
                health.record_transient_error(err, &self.control.counters)?;
                return Ok(IngestDecision::Skip);
            }
        };
        if target_output == self.processor.format {
            let source_dims = decoded.source_dims;
            self.processor
                .install_decoded(decoded, payload.bytes_arc(), false);
            self.source_dims = source_dims;
            // Keep `health.last_good` intact so subsequent failures before polling still hold over
            // the last served frame.
            health.consecutive_malformed = 0;
            self.control.publish_stream_format(
                source_dims,
                self.processor.format,
                self.encoder_backend(),
                self.sub_encoder_backend(),
            );
        } else {
            self.reconfigure_decoded(decoded, payload.bytes_arc(), pacers)
                .await?;
            health.clear_frame_state();
        }
        Ok(IngestDecision::Push)
    }

    async fn reconfigure_decoded(
        &mut self, decoded: DecodedFrame, src_arc: &Arc<[u8]>, pacers: &mut StreamPacers,
    ) -> Result<(), PipelineError> {
        // Release active encoders before opening replacements so hardware drivers that disallow
        // concurrent encode contexts can reconfigure cleanly; drop them on the blocking pool so
        // thread-backed encoders (such as VA-API) never join on the Tokio executor.
        let prev_encoder = self.processor.encoder.take();
        let prev_sub_encoder = self.processor.sub_encoder.take();
        let settings = self.settings.clone();
        let main_encoder = self.main_encoder;
        let sub_encoder = self.sub_encoder;
        let validated = finish_blocking(
            spawn_blocking_in_span(move || {
                drop(prev_encoder);
                drop(prev_sub_encoder);
                open_validated_encoders(decoded, &settings, main_encoder, sub_encoder)
            })
            .await,
        )?;
        let (old_width, old_height) = self.processor.format;
        let (width, height) = (
            validated.decoded.frame.width(),
            validated.decoded.frame.height(),
        );
        let sub_dims = validated.sub_encoder.as_ref().map(|_| {
            (
                validated.decoded.sub_frame.width(),
                validated.decoded.sub_frame.height(),
            )
        });
        let fmtp = h264_fmtp(validated.encoder.as_ref());
        let sub_fmtp = h264_fmtp(validated.sub_encoder.as_ref());
        let source_dims = validated.decoded.source_dims;
        self.processor.format = (width, height);
        self.processor
            .install_decoded(validated.decoded, src_arc, true);
        self.processor.encoder = validated.encoder;
        self.processor.sub_encoder = validated.sub_encoder;
        self.processor.epochs = [0; 3];
        for output in &self.processor.outputs {
            output.drain();
        }
        pacers.clear();
        self.source_dims = source_dims;
        self.width = width;
        self.height = height;
        self.sub_dims = sub_dims;
        self.h264_track
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .fmtp = fmtp;
        self.sub_track
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .fmtp = sub_fmtp;
        self.control.publish_stream_format(
            source_dims,
            (width, height),
            self.encoder_backend(),
            self.sub_encoder_backend(),
        );
        if let Some(reconfigure) = &self.reconfigure {
            let w = NonZeroU32::new(width).unwrap_or(NonZeroU32::MIN);
            let h = NonZeroU32::new(height).unwrap_or(NonZeroU32::MIN);
            let sub_nz = sub_dims.map(|(sw, sh)| {
                (
                    NonZeroU32::new(sw).unwrap_or(NonZeroU32::MIN),
                    NonZeroU32::new(sh).unwrap_or(NonZeroU32::MIN),
                )
            });
            reconfigure(w, h, sub_nz);
        }
        self.control.counters.resolution_changed();
        tracing::info!(
            event = "stream_resolution_changed",
            old_width,
            old_height,
            width,
            height,
        );
        Ok(())
    }

    fn reset_stream_state(&mut self, pacers: &mut StreamPacers, health: &mut FrameHealth) {
        // Never repeat a stale frame after unplug or session change, even while clients stay
        // subscribed.
        pacers.clear();
        self.processor.clear_cache();
        self.processor.epochs = [0; 3];
        health.reset();
    }

    pub(crate) async fn run(self) -> Result<(), PipelineError> {
        self.run_with_worker(spawn_worker).await
    }

    async fn run_with_worker(self, spawn: SpawnWorker) -> Result<(), PipelineError> {
        let (processor, result) = self.run_loop(spawn).await;
        if let Some(processor) = processor {
            drop_processor(processor).await;
        }
        result
    }

    async fn run_loop(
        mut self, spawn: SpawnWorker,
    ) -> (Option<Processor>, Result<(), PipelineError>) {
        let clock = ManualClock::new();
        let origin = tokio::time::Instant::now();
        let mut pacers = match StreamPacers::new(
            self.settings.frame_rate,
            self.settings.sub.map(|sub| sub.frame_rate),
            &clock,
        ) {
            Ok(pacers) => pacers,
            Err(err) => return (Some(self.processor), Err(err)),
        };
        let mut demand = self.control.demand.subscribe();
        let mut stop = self.control.stop.subscribe();
        let mut fresh = true;
        let mut health = FrameHealth::default();
        loop {
            if self.control.stopping() {
                return (Some(self.processor), Ok(()));
            }
            let epochs = *demand.borrow();
            let [main_epoch, jpeg_epoch, sub_epoch] = epochs;
            let active = StreamActivity {
                main_or_mjpeg: main_epoch != 0 || jpeg_epoch != 0,
                sub: sub_epoch != 0,
            };
            clock.advance_to(origin.elapsed());
            if fresh {
                let latest = self.frames.borrow_and_update().clone();
                if let Some(frame) = latest {
                    if health
                        .session_gen
                        .is_some_and(|prev| prev != frame.session_gen)
                    {
                        self.reset_stream_state(&mut pacers, &mut health);
                    }
                    health.session_gen = Some(frame.session_gen);
                    match self
                        .maybe_reconfigure(&frame.payload, &mut pacers, &mut health)
                        .await
                    {
                        Ok(IngestDecision::Push) => {
                            pacers.push_and_account(frame, &self.control.counters, active);
                        }
                        Ok(IngestDecision::Skip) => {}
                        Err(err) => return (Some(self.processor), Err(err)),
                    }
                } else {
                    self.reset_stream_state(&mut pacers, &mut health);
                }
                fresh = false;
                #[cfg(test)]
                {
                    self.frames_ingested.fetch_add(1, Ordering::Relaxed);
                }
            }
            let (main_work, sub_work) = pacers.poll_work(active, self.timestamp_base);
            if let Some(worked) = main_work
                .as_ref()
                .or(sub_work.as_ref())
                .map(|(frame, _)| frame.clone())
            {
                // Exactly one bounded CPU job, always joined, including during shutdown.
                // The camera actor stays runnable while decoding/encoding consumes a core.
                let result = spawn(self.processor, (main_work, sub_work, epochs)).await;
                let result = match worker_result(result) {
                    Ok(result) => result,
                    Err(err) => return (None, Err(err)),
                };
                self.processor = result.0;
                if let Err(err) = health.record_worker_outcome(
                    result.1,
                    worked,
                    &mut pacers,
                    &self.control.counters,
                ) {
                    return (Some(self.processor), Err(err));
                }
            }
            clock.advance_to(origin.elapsed());
            let wait = pacers.next_due_wait(active);
            tokio::select! {
                _ = stop.changed() => {},
                _ = demand.changed() => {},
                changed = self.frames.changed() => {
                    if changed.is_err() { return (Some(self.processor), Ok(())); }
                    fresh = true;
                },
                () = tokio::time::sleep(wait.unwrap_or(Duration::from_secs(1))), if wait.is_some() => {},
            }
        }
    }
}

type TrackSources = (
    Arc<RwLock<TrackInfo>>,
    Arc<RwLock<TrackInfo>>,
    [Arc<PacketQueue>; 3],
    [Arc<RuntimeSource>; 3],
);

fn build_tracks_and_sources(validated: &ValidatedFrame, control: &Control) -> TrackSources {
    let h264_queue = PacketQueue::new();
    let jpeg_queue = PacketQueue::new();
    let sub_queue = PacketQueue::new();
    let h264_track = Arc::new(RwLock::new(TrackInfo {
        kind: MediaKind::Video,
        payload_type: 96,
        codec: "H264".into(),
        clock_rate: 90_000,
        fmtp: h264_fmtp(validated.encoder.as_ref()),
        control: "trackID=0".into(),
    }));
    let jpeg_track = Arc::new(RwLock::new(TrackInfo {
        kind: MediaKind::Video,
        payload_type: 26,
        codec: "JPEG".into(),
        clock_rate: 90_000,
        fmtp: None,
        control: "trackID=0".into(),
    }));
    let sub_track = Arc::new(RwLock::new(TrackInfo {
        kind: MediaKind::Video,
        payload_type: 96,
        codec: "H264".into(),
        clock_rate: 90_000,
        fmtp: h264_fmtp(validated.sub_encoder.as_ref()),
        control: "trackID=0".into(),
    }));
    let source = |stream: fn(&mut [u64; 3]) -> &mut u64, track, queue| {
        Arc::new(RuntimeSource {
            track,
            demand_slot: DemandSlot::new(stream),
            epoch: AtomicU64::new(0),
            queue,
            control: control.clone(),
        })
    };
    let sources = [
        source(
            |[main, _, _]| main,
            Arc::clone(&h264_track),
            Arc::clone(&h264_queue),
        ),
        source(|[_, jpeg, _]| jpeg, jpeg_track, Arc::clone(&jpeg_queue)),
        source(
            |[_, _, sub]| sub,
            Arc::clone(&sub_track),
            Arc::clone(&sub_queue),
        ),
    ];
    (
        h264_track,
        sub_track,
        [h264_queue, jpeg_queue, sub_queue],
        sources,
    )
}

fn build_processor(
    validated: ValidatedFrame, settings: &PipelineSettings, output_dims: (u32, u32),
    packetizers: (H264Packetizer, JpegPacketizer, H264Packetizer), outputs: [PacketSender; 3],
    control: &Control,
) -> Processor {
    let (h264, jpeg, sub_h264) = packetizers;
    Processor {
        format: output_dims,
        sub_max_dims: settings.sub.map(|sub| (sub.max_width, sub.max_height)),
        sub_frame: validated.decoded.sub_frame,
        cached_sub_i420: None,
        publish_downscaled_samples: settings.publish_downscaled_samples,
        cache: DecodeCache {
            decoder: validated.decoded.decoder,
            decode_buf: validated.decoded.decode_buf,
            frame: validated.decoded.frame,
            output_max_dims: settings.output_max_dims,
            mjpeg_enabled: settings.mjpeg,
            cached_i420: None,
            cached_jpeg: None,
            last_sampled_source: None,
            jpeg_scratch: Vec::new(),
            #[cfg(test)]
            decode_count: 0,
            #[cfg(test)]
            jpeg_parse_count: 0,
            #[cfg(test)]
            jpeg_reencode_count: 0,
        },
        samples: control.sample_slot(),
        encoder: validated.encoder,
        sub_encoder: validated.sub_encoder,
        h264,
        jpeg,
        sub_h264,
        annex_b: Vec::new(),
        pool: PacketPool::new(),
        outputs,
        epochs: [0; 3],
        counters: Arc::clone(&control.counters),
        #[cfg(test)]
        sub_scale_count: 0,
    }
}

#[derive(Default)]
struct FrameHealth {
    last_good: Option<SessionFrame>,
    consecutive_malformed: u32,
    session_gen: Option<u64>,
}

impl FrameHealth {
    fn reset(&mut self) {
        self.clear_frame_state();
        self.session_gen = None;
    }

    fn clear_frame_state(&mut self) {
        self.last_good = None;
        self.consecutive_malformed = 0;
    }

    fn record_transient_error(
        &mut self, err: PipelineError, counters: &Counters,
    ) -> Result<(), PipelineError> {
        if !is_transient_malformed_frame(&err) {
            return Err(err);
        }
        self.consecutive_malformed = self.consecutive_malformed.saturating_add(1);
        if self.consecutive_malformed > MAX_CONSECUTIVE_MALFORMED_FRAMES {
            return Err(err);
        }
        tracing::warn!(
            event = "frame_decode_skipped",
            consecutive = self.consecutive_malformed,
            reason = err.reason(),
        );
        counters.non_queue_dropped(1);
        Ok(())
    }

    fn record_worker_outcome(
        &mut self, outcome: Result<(), PipelineError>, worked: SessionFrame,
        pacers: &mut StreamPacers, counters: &Counters,
    ) -> Result<(), PipelineError> {
        match outcome {
            Ok(()) => {
                if self.last_good.as_ref().is_none_or(|prev| {
                    !Arc::ptr_eq(prev.payload.bytes_arc(), worked.payload.bytes_arc())
                }) {
                    self.consecutive_malformed = 0;
                }
                self.last_good = Some(worked);
                counters.frame_served();
                Ok(())
            }
            Err(err) => {
                self.record_transient_error(err, counters)?;
                if self.last_good.as_ref().is_some_and(|good| {
                    Arc::ptr_eq(good.payload.bytes_arc(), worked.payload.bytes_arc())
                }) {
                    self.last_good = None;
                }
                if let Some(good) = self.last_good.as_ref() {
                    pacers.replace_latest(good.clone());
                } else {
                    pacers.clear();
                }
                Ok(())
            }
        }
    }
}
