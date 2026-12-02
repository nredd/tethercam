//! Paced media processing, isolated from the PTP actor by a single latest-frame slot.
//!
//! References:
//! - [RFC 6184](https://www.rfc-editor.org/rfc/rfc6184)
//! - [RFC 2435](https://www.rfc-editor.org/rfc/rfc2435)

use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError, RwLock};
use std::time::Duration;

use base64::Engine;
use thiserror::Error;
use tokio::sync::{Notify, watch};

use super::Control;
use super::actor::{SampleSlot, SessionFrame};
use super::counters::Counters;

#[cfg(test)]
#[path = "pipeline_tests.rs"]
mod tests;
use crate::config::{CaptureMode, Streams};
use crate::media::{
    Encoder, EncoderConfig, I420Frame, JpegDecoder, ManualClock, Pacer, Profile, STILL_MAX_PIXELS,
    SoftwareH264Encoder, encode_i420_jpeg, scale_i420, scaled_dimensions,
};
use crate::rtp::{PacketPool, StreamConfig, h264::H264Packetizer, jpeg::JpegPacketizer};
use crate::rtsp::sdp::{MediaKind, TrackInfo};
use crate::rtsp::source::{MediaSource, Packet};

/// Baseline JPEG quality used when re-encoding downscaled still-stream frames for RFC 2435 MJPEG
/// and local detection sampling.
const STILL_STREAM_JPEG_QUALITY: u8 = 85;

/// A media/configuration failure, never containing camera bytes or authentication material.
#[derive(Debug, Error)]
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
    fn try_send(&self, item: Queued) -> bool {
        let mut state = self.0.lock();
        if state.receiver_closed || state.packets.len() >= QUEUE_CAPACITY {
            return false;
        }
        state.packets.push_back(item);
        drop(state);
        self.0.notify.notify_one();
        true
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
    jpeg: bool,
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
        self.control.demand.send_modify(|[main, jpeg]| {
            *if self.jpeg { jpeg } else { main } = epoch;
        });
    }

    fn on_last_unsubscribe(&self) {
        self.control.demand.send_modify(|[main, jpeg]| {
            *if self.jpeg { jpeg } else { main } = 0;
        });
    }
}

type CachedJpeg = (Arc<[u8]>, Arc<[u8]>);

/// Reusable decode, downscale, and RFC 2435 JPEG re-encode cache keyed by incoming `Arc<[u8]>`
/// pointer identity so duplicate pacer ticks skip decoding and downscaling.
struct DecodeCache {
    decoder: JpegDecoder,
    decode_buf: I420Frame,
    frame: I420Frame,
    scale: Option<(u32, u32)>,
    cached_i420: Option<Arc<[u8]>>,
    cached_jpeg: Option<CachedJpeg>,
    last_sampled_source: Option<Arc<[u8]>>,
    jpeg_scratch: Vec<u8>,
    #[cfg(test)]
    decode_count: u64,
    #[cfg(test)]
    jpeg_reencode_count: u64,
}

impl DecodeCache {
    fn clear(&mut self) {
        self.cached_i420 = None;
        self.cached_jpeg = None;
        self.last_sampled_source = None;
    }

    fn ensure_i420(&mut self, jpeg: &Arc<[u8]>) -> Result<(), PipelineError> {
        if self
            .cached_i420
            .as_ref()
            .is_some_and(|prev| Arc::ptr_eq(prev, jpeg))
        {
            return Ok(());
        }
        self.cached_i420 = None;
        self.cached_jpeg = None;
        #[cfg(test)]
        {
            self.decode_count += 1;
        }
        if let Some((max_w, max_h)) = self.scale {
            self.decoder.decode_into(jpeg, &mut self.decode_buf)?;
            scale_i420(&self.decode_buf, &mut self.frame, max_w, max_h)
                .map_err(crate::media::JpegError::from)
                .map_err(PipelineError::from)
                .map(|()| {
                    self.cached_i420 = Some(Arc::clone(jpeg));
                })
        } else {
            self.decoder.decode_into(jpeg, &mut self.frame)?;
            self.cached_i420 = Some(Arc::clone(jpeg));
            Ok(())
        }
    }

    fn ensure_still_jpeg(
        &mut self, jpeg: &Arc<[u8]>, format: (u32, u32),
    ) -> Result<Arc<[u8]>, PipelineError> {
        if let Some((prev_src, cached)) = &self.cached_jpeg
            && Arc::ptr_eq(prev_src, jpeg)
        {
            return Ok(Arc::clone(cached));
        }
        self.ensure_i420(jpeg)?;
        if (self.decode_buf.width(), self.decode_buf.height()) == format
            && crate::rtp::jpeg::JpegInfo::parse(jpeg).is_ok()
            && jpeg.len() <= crate::detect::DEFAULT_MAX_JPEG_BYTES
        {
            let out_jpeg = Arc::clone(jpeg);
            self.cached_jpeg = Some((Arc::clone(jpeg), Arc::clone(&out_jpeg)));
            return Ok(out_jpeg);
        }
        #[cfg(test)]
        {
            self.jpeg_reencode_count += 1;
        }
        encode_i420_jpeg(
            &self.frame,
            STILL_STREAM_JPEG_QUALITY,
            &mut self.jpeg_scratch,
        )
        .map_err(PipelineError::from)
        .map(|()| {
            let out_jpeg: Arc<[u8]> = Arc::from(self.jpeg_scratch.as_slice());
            self.cached_jpeg = Some((Arc::clone(jpeg), Arc::clone(&out_jpeg)));
            out_jpeg
        })
    }
}

/// One stateful decode/encode/packetization worker. Only one job can be in flight.
struct Processor {
    cache: DecodeCache,
    format: (u32, u32),
    samples: Option<SampleSlot>,
    encoder: Option<SoftwareH264Encoder>,
    h264: H264Packetizer,
    jpeg: JpegPacketizer,
    annex_b: Vec<u8>,
    pool: PacketPool,
    outputs: [PacketSender; 2],
    epochs: [u64; 2],
    counters: Arc<Counters>,
}

impl Processor {
    fn clear_cache(&mut self) {
        self.cache.clear();
    }

    fn process(
        &mut self, frame: &SessionFrame, timestamp: u32, epochs: [u64; 2],
    ) -> Result<(), PipelineError> {
        let [main_epoch, jpeg_epoch] = epochs;
        self.main(&frame.jpeg, timestamp, main_epoch, epochs)
            .and_then(|()| self.mjpeg(&frame.jpeg, timestamp, jpeg_epoch))
            .and_then(|()| self.publish_still_sample(&frame.jpeg, frame.session_gen))
            .map(|()| self.epochs = epochs)
    }

    fn main(
        &mut self, jpeg: &Arc<[u8]>, timestamp: u32, epoch: u64, epochs: [u64; 2],
    ) -> Result<(), PipelineError> {
        let Some(encoder) = &mut self.encoder else {
            return Ok(());
        };
        if epoch == 0 {
            return Ok(());
        }
        if self.epochs != epochs {
            encoder.force_keyframe();
        }
        self.cache.ensure_i420(jpeg)?;
        encoder.encode(&self.cache.frame, &mut self.annex_b)?;
        let [main_tx, _] = &self.outputs;
        self.h264
            .packetize(&self.annex_b, timestamp, &mut self.pool)
            .map(|()| publish(main_tx, epoch, &self.pool, &self.counters))
            .map_err(PipelineError::from)
    }

    fn mjpeg(&mut self, jpeg: &Arc<[u8]>, timestamp: u32, epoch: u64) -> Result<(), PipelineError> {
        if epoch == 0 {
            return Ok(());
        }
        let payload = if self.cache.scale.is_some() {
            self.cache.ensure_still_jpeg(jpeg, self.format)?
        } else {
            Arc::clone(jpeg)
        };
        let info = crate::rtp::jpeg::JpegInfo::parse(&payload)?;
        if (u32::from(info.width), u32::from(info.height)) != self.format {
            return Err(crate::media::EncodeError::FrameMismatch {
                width: self.format.0,
                height: self.format.1,
                actual_width: u32::from(info.width),
                actual_height: u32::from(info.height),
            }
            .into());
        }
        let [_, jpeg_tx] = &self.outputs;
        self.jpeg
            .packetize(&payload, timestamp, &mut self.pool)
            .map(|()| publish(jpeg_tx, epoch, &self.pool, &self.counters))
            .map_err(PipelineError::from)
    }

    fn publish_still_sample(
        &mut self, jpeg: &Arc<[u8]>, session_gen: u64,
    ) -> Result<(), PipelineError> {
        if self.cache.scale.is_none()
            || self
                .cache
                .last_sampled_source
                .as_ref()
                .is_some_and(|prev| Arc::ptr_eq(prev, jpeg))
        {
            return Ok(());
        }
        let Some(samples) = self.samples.clone() else {
            return Ok(());
        };
        self.cache
            .ensure_still_jpeg(jpeg, self.format)
            .map(|sampled| {
                self.cache.last_sampled_source = Some(Arc::clone(jpeg));
                let _ = samples.publish_for_session(session_gen, sampled);
            })
    }
}

fn publish(tx: &PacketSender, epoch: u64, pool: &PacketPool, counters: &Counters) {
    // Never wait for network clients. Once a queue fills, drop the rest of this frame.
    for packet in pool.iter() {
        if !tx.try_send((epoch, Packet::new(packet.to_vec()))) {
            counters.frames_dropped(1);
            break;
        }
    }
}

/// Count the pacer's overrun drops since `seen`. They only count while someone streams: with no
/// subscriber every refreshed frame replaces an unemitted one, which is not a loss.
fn account_drops(counters: &Counters, active: bool, dropped: u64, seen: &mut u64) {
    if active {
        counters.frames_dropped(dropped.saturating_sub(*seen));
    }
    *seen = dropped;
}

type Processed = (Processor, Result<(), PipelineError>);
type SpawnWorker = fn(Processor, SessionFrame, u32, [u64; 2]) -> tokio::task::JoinHandle<Processed>;

fn spawn_worker(
    mut processor: Processor, frame: SessionFrame, timestamp: u32, epochs: [u64; 2],
) -> tokio::task::JoinHandle<Processed> {
    tokio::task::spawn_blocking(move || {
        let result = processor.process(&frame, timestamp, epochs);
        (processor, result)
    })
}

fn worker_result<T>(result: Result<T, tokio::task::JoinError>) -> Result<T, PipelineError> {
    result.map_err(|_| PipelineError::Worker)
}

/// Per-run packetizer settings and the shared random timestamp origin.
type RtpConfig = ([StreamConfig; 2], u32);

/// Draw per-run RTP identities, initial sequence numbers and the timestamp origin. Pair the
/// second SSRC by flipping one bit, keeping both local streams distinct without retries.
fn stream_configs(
    fill: &mut dyn FnMut(&mut [u8]) -> Result<(), getrandom::Error>,
) -> Result<RtpConfig, PipelineError> {
    let mut bytes = [[0; 4]; 3];
    fill(bytes.as_flattened_mut()).map_err(|_| PipelineError::Random)?;
    let [identity, sequences, timestamp] = bytes;
    let [main_hi, main_lo, jpeg_hi, jpeg_lo] = sequences;
    let ssrc = u32::from_be_bytes(identity);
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
        ],
        u32::from_be_bytes(timestamp),
    ))
}

fn scale_bounds(settings: &Streams) -> Option<(u32, u32)> {
    (settings.capture_mode == CaptureMode::Still).then_some((
        settings.still_stream_max_width,
        settings.still_stream_max_height,
    ))
}

fn expected_output_dims(scale: Option<(u32, u32)>, source: (u32, u32)) -> Option<(u32, u32)> {
    match scale {
        Some((max_w, max_h)) => scaled_dimensions(source.0, source.1, max_w, max_h).ok(),
        None => Some(source),
    }
}

struct ValidatedFrame {
    decoder: JpegDecoder,
    decode_buf: I420Frame,
    frame: I420Frame,
    source_dims: (u32, u32),
    scale: Option<(u32, u32)>,
    encoder: Option<SoftwareH264Encoder>,
}

/// Everything `prepare` requires of the first frame: RFC 2435 framing when MJPEG is on in live-view
/// mode, a decode (with optional still downscaling), and an accepted encoder configuration for its
/// output size when H.264 is on. Returns the pieces `prepare` keeps.
fn validate_first(first: &[u8], settings: &Streams) -> Result<ValidatedFrame, PipelineError> {
    let scale = scale_bounds(settings);
    let (decoder, decode_buf, frame, source_dims) = if let Some((max_w, max_h)) = scale {
        let mut decoder = JpegDecoder::with_max_pixels(STILL_MAX_PIXELS);
        let mut decode_buf = I420Frame::default();
        decoder.decode_into(first, &mut decode_buf)?;
        let source_dims = (decode_buf.width(), decode_buf.height());
        let mut frame = I420Frame::default();
        scale_i420(&decode_buf, &mut frame, max_w, max_h).map_err(crate::media::JpegError::from)?;
        (decoder, decode_buf, frame, source_dims)
    } else {
        if settings.mjpeg {
            crate::rtp::jpeg::JpegInfo::parse(first)?;
        }
        let mut decoder = JpegDecoder::new();
        let mut frame = I420Frame::default();
        decoder.decode_into(first, &mut frame)?;
        let source_dims = (frame.width(), frame.height());
        (decoder, I420Frame::default(), frame, source_dims)
    };
    let encoder = if settings.h264 {
        Some(SoftwareH264Encoder::configure(EncoderConfig {
            width: frame.width(),
            height: frame.height(),
            fps: settings.frame_rate,
            bitrate_bps: settings.bitrate,
            keyframe_interval: settings.frame_rate.saturating_mul(2),
            profile: Profile::Baseline,
        })?)
    } else {
        None
    };
    Ok(ValidatedFrame {
        decoder,
        decode_buf,
        frame,
        source_dims,
        scale,
        encoder,
    })
}

/// Whether `run` would accept `first` as its first frame under `settings`: the same checks as
/// [`Pipeline::prepare`], so `doctor` cannot report ready for a frame `run` rejects.
///
/// # Errors
/// The [`PipelineError`] `prepare` would return.
pub(crate) fn check_first_frame(first: &[u8], settings: &Streams) -> Result<(), PipelineError> {
    validate_first(first, settings).map(drop)
}

fn h264_fmtp(encoder: Option<&SoftwareH264Encoder>) -> Option<String> {
    encoder.map(|encoder| {
        let b64 = base64::engine::general_purpose::STANDARD;
        format!(
            "packetization-mode=1;sprop-parameter-sets={},{}",
            b64.encode(encoder.sps()),
            b64.encode(encoder.pps())
        )
    })
}

type ResizeHook = Box<dyn Fn(NonZeroU32, NonZeroU32) + Send>;

pub(crate) struct Pipeline {
    processor: Processor,
    frames: watch::Receiver<Option<SessionFrame>>,
    control: Control,
    settings: Streams,
    h264_track: Arc<RwLock<TrackInfo>>,
    reconfigure: Option<ResizeHook>,
    timestamp_base: u32,
    source_dims: (u32, u32),
    pub(crate) width: u32,
    pub(crate) height: u32,
}

impl Pipeline {
    pub(crate) fn prepare(
        first: &[u8], settings: &Streams, control: Control,
    ) -> Result<(Self, [Arc<RuntimeSource>; 2]), PipelineError> {
        Self::prepare_with_streams(
            first,
            settings,
            control,
            stream_configs(&mut getrandom::fill),
        )
    }

    pub(crate) fn with_reconfigure(
        mut self, reconfigure: impl Fn(NonZeroU32, NonZeroU32) + Send + 'static,
    ) -> Self {
        self.reconfigure = Some(Box::new(reconfigure));
        self
    }

    fn prepare_with_streams(
        first: &[u8], settings: &Streams, control: Control,
        streams: Result<RtpConfig, PipelineError>,
    ) -> Result<(Self, [Arc<RuntimeSource>; 2]), PipelineError> {
        let ([main_config, jpeg_config], timestamp_base) = streams?;
        let validated = validate_first(first, settings)?;
        let output_dims = (validated.frame.width(), validated.frame.height());
        control.publish_dimensions(validated.source_dims, output_dims);
        let fmtp = h264_fmtp(validated.encoder.as_ref());
        let h264_queue = PacketQueue::new();
        let jpeg_queue = PacketQueue::new();
        let h264_track = Arc::new(RwLock::new(TrackInfo {
            kind: MediaKind::Video,
            payload_type: 96,
            codec: "H264".into(),
            clock_rate: 90_000,
            fmtp,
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
        let source = |stream, track, queue| {
            Arc::new(RuntimeSource {
                track,
                jpeg: stream,
                epoch: AtomicU64::new(0),
                queue,
                control: control.clone(),
            })
        };
        let sources = [
            source(false, Arc::clone(&h264_track), Arc::clone(&h264_queue)),
            source(true, jpeg_track, Arc::clone(&jpeg_queue)),
        ];
        H264Packetizer::new(main_config)
            .map_err(PipelineError::from)
            .and_then(|h264| {
                JpegPacketizer::new(jpeg_config)
                    .map_err(PipelineError::from)
                    .map(|jpeg| {
                        let processor = Processor {
                            format: output_dims,
                            cache: DecodeCache {
                                decoder: validated.decoder,
                                decode_buf: validated.decode_buf,
                                frame: validated.frame,
                                scale: validated.scale,
                                cached_i420: None,
                                cached_jpeg: None,
                                last_sampled_source: None,
                                jpeg_scratch: Vec::new(),
                                #[cfg(test)]
                                decode_count: 0,
                                #[cfg(test)]
                                jpeg_reencode_count: 0,
                            },
                            samples: control.sample_slot(),
                            encoder: validated.encoder,
                            h264,
                            jpeg,
                            annex_b: Vec::new(),
                            pool: PacketPool::new(),
                            outputs: [PacketSender(h264_queue), PacketSender(jpeg_queue)],
                            epochs: [0; 2],
                            counters: Arc::clone(&control.counters),
                        };
                        (
                            Self {
                                source_dims: validated.source_dims,
                                width: output_dims.0,
                                height: output_dims.1,
                                processor,
                                frames: control.frames.clone(),
                                control,
                                settings: settings.clone(),
                                h264_track,
                                reconfigure: None,
                                timestamp_base,
                            },
                            sources,
                        )
                    })
            })
    }

    /// Reconfigure the pipeline in place when a frame's target output dimensions differ from the
    /// active format. Invalid dimensions still fail closed via [`validate_first`]; unreadable
    /// headers are left to processing, which reports them.
    fn maybe_reconfigure(
        &mut self, frame: &[u8], pacer: &mut Pacer<SessionFrame, ManualClock>,
    ) -> Result<(), PipelineError> {
        let actual_source = if self.processor.cache.scale.is_some() {
            JpegDecoder::with_max_pixels(STILL_MAX_PIXELS)
                .dimensions_within(frame)
                .ok()
        } else {
            JpegDecoder::dimensions(frame).ok()
        };
        let Some((source_dims, target_output)) = actual_source.and_then(|source_dims| {
            expected_output_dims(self.processor.cache.scale, source_dims)
                .map(|target_output| (source_dims, target_output))
        }) else {
            return Ok(());
        };
        if target_output != self.processor.format {
            self.reconfigure(frame, pacer)?;
        } else if source_dims != self.source_dims {
            self.source_dims = source_dims;
            self.control
                .publish_dimensions(source_dims, self.processor.format);
        }
        Ok(())
    }

    fn reconfigure(
        &mut self, frame: &[u8], pacer: &mut Pacer<SessionFrame, ManualClock>,
    ) -> Result<(), PipelineError> {
        let validated = validate_first(frame, &self.settings)?;
        let (old_width, old_height) = self.processor.format;
        let (width, height) = (validated.frame.width(), validated.frame.height());
        let fmtp = h264_fmtp(validated.encoder.as_ref());
        self.processor.format = (width, height);
        self.processor.cache.decoder = validated.decoder;
        self.processor.cache.decode_buf = validated.decode_buf;
        self.processor.cache.frame = validated.frame;
        self.processor.cache.clear();
        self.processor.encoder = validated.encoder;
        self.processor.epochs = [0; 2];
        for output in &self.processor.outputs {
            output.drain();
        }
        pacer.clear();
        self.source_dims = validated.source_dims;
        self.width = width;
        self.height = height;
        self.h264_track
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .fmtp = fmtp;
        self.control
            .publish_dimensions(validated.source_dims, (width, height));
        if let Some(reconfigure) = &self.reconfigure {
            let w = NonZeroU32::new(width).unwrap_or(NonZeroU32::MIN);
            let h = NonZeroU32::new(height).unwrap_or(NonZeroU32::MIN);
            reconfigure(w, h);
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

    pub(crate) async fn run(self) -> Result<(), PipelineError> {
        self.run_with_worker(spawn_worker).await
    }

    async fn run_with_worker(mut self, spawn: SpawnWorker) -> Result<(), PipelineError> {
        let clock = ManualClock::new();
        let origin = tokio::time::Instant::now();
        let mut pacer = Pacer::new(self.settings.frame_rate, clock.clone())?;
        let mut demand = self.control.demand.subscribe();
        let mut stop = self.control.stop.subscribe();
        let mut fresh = true;
        let mut seen_dropped = 0;
        loop {
            if self.control.stopping() {
                return Ok(());
            }
            let epochs = *demand.borrow();
            let active = epochs.iter().any(|epoch| *epoch != 0);
            clock.advance_to(origin.elapsed());
            if fresh {
                let latest = self.frames.borrow_and_update().clone();
                if let Some(frame) = latest {
                    self.maybe_reconfigure(&frame.jpeg, &mut pacer)?;
                    pacer.push(frame);
                    account_drops(
                        &self.control.counters,
                        active,
                        pacer.stats().dropped,
                        &mut seen_dropped,
                    );
                } else {
                    // Never repeat a stale frame after unplug, even while clients stay subscribed.
                    pacer.clear();
                    self.processor.clear_cache();
                    self.processor.epochs = [0; 2];
                }
                fresh = false;
            }
            if active && let Some(paced) = pacer.poll() {
                let frame = paced.frame.clone();
                let timestamp = u32::try_from(
                    (paced.due.as_nanos() * 90_000 / 1_000_000_000) & u128::from(u32::MAX),
                )
                .unwrap_or(0)
                .wrapping_add(self.timestamp_base);
                // Exactly one bounded CPU job, always joined, including during shutdown.
                // The camera actor stays runnable while decoding/encoding consumes a core.
                let result = spawn(self.processor, frame, timestamp, epochs).await;
                let result = worker_result(result)?;
                self.processor = result.0;
                result.1?;
                self.control.counters.frame_served();
            }
            clock.advance_to(origin.elapsed());
            let wait = pacer.time_until_due().unwrap_or(Duration::from_secs(1));
            tokio::select! {
                _ = stop.changed() => {},
                _ = demand.changed() => {},
                changed = self.frames.changed() => {
                    if changed.is_err() { return Ok(()); }
                    fresh = true;
                },
                () = tokio::time::sleep(wait), if active && pacer.next_due().is_some() => {},
            }
        }
    }
}
