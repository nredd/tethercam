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
use super::counters::Counters;

#[cfg(test)]
#[path = "pipeline_tests.rs"]
mod tests;
use crate::config::Streams;
use crate::media::{
    Encoder, EncoderConfig, I420Frame, JpegDecoder, ManualClock, Pacer, Profile,
    SoftwareH264Encoder,
};
use crate::rtp::{PacketPool, StreamConfig, h264::H264Packetizer, jpeg::JpegPacketizer};
use crate::rtsp::sdp::{MediaKind, TrackInfo};
use crate::rtsp::source::{MediaSource, Packet};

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

/// One stateful decode/encode/packetization worker. Only one job can be in flight.
struct Processor {
    decoder: JpegDecoder,
    frame: I420Frame,
    format: (u32, u32),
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
    fn process(
        &mut self, jpeg: &[u8], timestamp: u32, epochs: [u64; 2],
    ) -> Result<(), PipelineError> {
        let [main_epoch, jpeg_epoch] = epochs;
        self.main(jpeg, timestamp, main_epoch, epochs)
            .and_then(|()| self.mjpeg(jpeg, timestamp, jpeg_epoch))
            .map(|()| self.epochs = epochs)
    }

    fn main(
        &mut self, jpeg: &[u8], timestamp: u32, epoch: u64, epochs: [u64; 2],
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
        self.decoder.decode_into(jpeg, &mut self.frame)?;
        encoder.encode(&self.frame, &mut self.annex_b)?;
        let [main_tx, _] = &self.outputs;
        self.h264
            .packetize(&self.annex_b, timestamp, &mut self.pool)
            .map(|()| publish(main_tx, epoch, &self.pool, &self.counters))
            .map_err(PipelineError::from)
    }

    fn mjpeg(&mut self, jpeg: &[u8], timestamp: u32, epoch: u64) -> Result<(), PipelineError> {
        if epoch == 0 {
            return Ok(());
        }
        let info = crate::rtp::jpeg::JpegInfo::parse(jpeg)?;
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
            .packetize(jpeg, timestamp, &mut self.pool)
            .map(|()| publish(jpeg_tx, epoch, &self.pool, &self.counters))
            .map_err(PipelineError::from)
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
type SpawnWorker = fn(Processor, Arc<[u8]>, u32, [u64; 2]) -> tokio::task::JoinHandle<Processed>;

fn spawn_worker(
    mut processor: Processor, frame: Arc<[u8]>, timestamp: u32, epochs: [u64; 2],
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

/// Everything `prepare` requires of the first frame: RFC 2435 framing when MJPEG is on, a decode,
/// and an accepted encoder configuration for its size when H.264 is on. Returns the pieces
/// `prepare` keeps.
fn validate_first(
    first: &[u8], settings: &Streams,
) -> Result<(JpegDecoder, I420Frame, Option<SoftwareH264Encoder>), PipelineError> {
    if settings.mjpeg {
        crate::rtp::jpeg::JpegInfo::parse(first)?;
    }
    let mut decoder = JpegDecoder::new();
    let mut frame = I420Frame::default();
    decoder.decode_into(first, &mut frame)?;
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
    Ok((decoder, frame, encoder))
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
    frames: watch::Receiver<Option<Arc<[u8]>>>,
    control: Control,
    settings: Streams,
    h264_track: Arc<RwLock<TrackInfo>>,
    reconfigure: Option<ResizeHook>,
    timestamp_base: u32,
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
        let (decoder, frame, encoder) = validate_first(first, settings)?;
        control.publish_format(frame.width(), frame.height());
        let fmtp = h264_fmtp(encoder.as_ref());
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
                            format: (frame.width(), frame.height()),
                            decoder,
                            encoder,
                            frame,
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
                                width: processor.frame.width(),
                                height: processor.frame.height(),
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

    /// Reconfigure the pipeline in place when a frame's declared JPEG dimensions differ from the
    /// active format. Invalid dimensions still fail closed via [`validate_first`]; unreadable
    /// headers are left to processing, which reports them.
    fn maybe_reconfigure(
        &mut self, frame: &[u8], pacer: &mut Pacer<Arc<[u8]>, ManualClock>,
    ) -> Result<(), PipelineError> {
        if let Ok(actual) = JpegDecoder::dimensions(frame)
            && actual != self.processor.format
        {
            self.reconfigure(frame, pacer)?;
        }
        Ok(())
    }

    fn reconfigure(
        &mut self, frame: &[u8], pacer: &mut Pacer<Arc<[u8]>, ManualClock>,
    ) -> Result<(), PipelineError> {
        let (decoder, i420, encoder) = validate_first(frame, &self.settings)?;
        let (old_width, old_height) = self.processor.format;
        let (width, height) = (i420.width(), i420.height());
        let fmtp = h264_fmtp(encoder.as_ref());
        self.processor.format = (width, height);
        self.processor.decoder = decoder;
        self.processor.frame = i420;
        self.processor.encoder = encoder;
        self.processor.epochs = [0; 2];
        for output in &self.processor.outputs {
            output.drain();
        }
        pacer.clear();
        self.width = width;
        self.height = height;
        self.h264_track
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .fmtp = fmtp;
        self.control.publish_format(width, height);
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
                    self.maybe_reconfigure(&frame, &mut pacer)?;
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
                    self.processor.epochs = [0; 2];
                }
                fresh = false;
            }
            if active && let Some(paced) = pacer.poll() {
                let frame = Arc::clone(paced.frame);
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
