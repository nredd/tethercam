//! Counts-only run observability for an unattended run.
//!
//! Every counter is a relaxed atomic, so the frame hot path never takes a lock. Nothing here
//! identifies a device, an address or a payload: only totals since the process started.
//!
//! References:
//! - `docs/service.md`, run counters

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime};

const CORE_COUNTER_KEYS: [&str; 8] = [
    "frames_fetched",
    "frames_served",
    "frames_dropped",
    "reconnects",
    "session_restarts",
    "connect_misses",
    "snapshots_served",
    "snapshots_refused",
];

const OPTIONAL_COUNTER_KEYS: [&str; 11] = [
    "snapshots_fallback",
    "samples_processed",
    "samples_skipped",
    "inference_errors",
    "events_emitted",
    "events_dropped",
    "resolution_changes",
    "event_stills_captured",
    "event_stills_skipped",
    "event_stills_failed",
    "queue_drops",
];

/// The 8 core run counter names emitted on `/tethercam/status`, in wire order.
#[cfg(feature = "test-support")]
pub const STATUS_CORE_COUNTERS: [&str; 8] = CORE_COUNTER_KEYS;

#[cfg(not(feature = "test-support"))]
pub(crate) const STATUS_CORE_COUNTERS: [&str; 8] = CORE_COUNTER_KEYS;

/// The 11 additional `0.0.2+` run counter names emitted on `/tethercam/status`, in wire order.
#[cfg(feature = "test-support")]
pub const STATUS_OPTIONAL_COUNTERS: [&str; 11] = OPTIONAL_COUNTER_KEYS;

#[cfg(not(feature = "test-support"))]
pub(crate) const STATUS_OPTIONAL_COUNTERS: [&str; 11] = OPTIONAL_COUNTER_KEYS;

/// Process-lifetime totals, shared by the camera actor, the media pipeline and snapshot callers.
#[derive(Debug)]
pub(crate) struct Counters {
    started: Instant,
    run_id: u64,
    frames_fetched: AtomicU64,
    frames_served: AtomicU64,
    non_queue_drops: AtomicU64,
    reconnects: AtomicU64,
    ready_sessions: AtomicU64,
    session_restarts: AtomicU64,
    connect_misses: AtomicU64,
    snapshots_served: AtomicU64,
    snapshots_refused: AtomicU64,
    snapshots_fallback: AtomicU64,
    samples_processed: AtomicU64,
    samples_skipped: AtomicU64,
    inference_errors: AtomicU64,
    events_emitted: AtomicU64,
    events_dropped: AtomicU64,
    resolution_changes: AtomicU64,
    event_stills_captured: AtomicU64,
    event_stills_skipped: AtomicU64,
    event_stills_failed: AtomicU64,
    queue_drops: AtomicU64,
}

impl Counters {
    pub(crate) fn new() -> Self {
        Self {
            started: Instant::now(),
            run_id: run_id(&mut getrandom::fill),
            frames_fetched: AtomicU64::new(0),
            frames_served: AtomicU64::new(0),
            non_queue_drops: AtomicU64::new(0),
            reconnects: AtomicU64::new(0),
            ready_sessions: AtomicU64::new(0),
            session_restarts: AtomicU64::new(0),
            connect_misses: AtomicU64::new(0),
            snapshots_served: AtomicU64::new(0),
            snapshots_refused: AtomicU64::new(0),
            snapshots_fallback: AtomicU64::new(0),
            samples_processed: AtomicU64::new(0),
            samples_skipped: AtomicU64::new(0),
            inference_errors: AtomicU64::new(0),
            events_emitted: AtomicU64::new(0),
            events_dropped: AtomicU64::new(0),
            resolution_changes: AtomicU64::new(0),
            event_stills_captured: AtomicU64::new(0),
            event_stills_skipped: AtomicU64::new(0),
            event_stills_failed: AtomicU64::new(0),
            queue_drops: AtomicU64::new(0),
        }
    }

    pub(crate) const fn run_id(&self) -> u64 {
        self.run_id
    }

    fn add(counter: &AtomicU64) {
        counter.fetch_add(1, Ordering::Relaxed);
    }

    /// One live-view frame fetched from the camera.
    pub(crate) fn frame_fetched(&self) {
        Self::add(&self.frames_fetched);
    }

    /// One paced frame processed and offered to the RTP queues of the subscribed streams.
    pub(crate) fn frame_served(&self) {
        Self::add(&self.frames_served);
    }

    /// Non-queue frames dropped before a subscriber saw them (for example, replaced in the pacer
    /// before they were emitted). Summed with `queue_drops` into
    /// [`CounterSnapshot::frames_dropped`].
    pub(crate) fn non_queue_dropped(&self, count: u64) {
        self.non_queue_drops.fetch_add(count, Ordering::Relaxed);
    }

    /// One frame discarded because a stream's bounded client RTP queue was full or closed.
    /// Kept disjoint from `non_queue_drops` and summed into [`CounterSnapshot::frames_dropped`]
    /// in [`Self::snapshot`], guaranteeing `queue_drops <= frames_dropped` under relaxed atomics.
    pub(crate) fn queue_dropped(&self) {
        Self::add(&self.queue_drops);
    }

    /// A camera session reached live view. Every one after the first is a reconnect.
    pub(crate) fn session_ready(&self) {
        if self.ready_sessions.fetch_add(1, Ordering::Relaxed) > 0 {
            Self::add(&self.reconnects);
        }
    }

    /// A camera session ended with an error.
    pub(crate) fn session_restarted(&self) {
        Self::add(&self.session_restarts);
    }

    /// A connection attempt found no usable camera.
    pub(crate) fn connect_missed(&self) {
        Self::add(&self.connect_misses);
    }

    /// A snapshot request was answered with an image.
    pub(crate) fn snapshot_served(&self) {
        Self::add(&self.snapshots_served);
    }

    /// A snapshot request was refused or failed.
    pub(crate) fn snapshot_refused(&self) {
        Self::add(&self.snapshots_refused);
    }

    /// A full-resolution still snapshot request fell back to live view.
    pub(crate) fn snapshot_fallback(&self) {
        Self::add(&self.snapshots_fallback);
    }

    /// One sampled live-view frame completed local object detection.
    pub(crate) fn sample_processed(&self) {
        Self::add(&self.samples_processed);
    }

    /// One detection sample interval was skipped because an inference was still in flight.
    pub(crate) fn sample_skipped(&self) {
        Self::add(&self.samples_skipped);
    }

    /// One sampled live-view frame failed JPEG decode or object detection inference.
    pub(crate) fn inference_error(&self) {
        Self::add(&self.inference_errors);
    }

    /// Lifecycle detection events emitted by the detection worker.
    pub(crate) fn events_emitted(&self, count: u64) {
        self.events_emitted.fetch_add(count, Ordering::Relaxed);
    }

    /// One detection event was dropped because an outbound event sink queue was full or closed.
    pub(crate) fn event_dropped(&self) {
        Self::add(&self.events_dropped);
    }

    /// One mid-stream live-view resolution change was handled in place.
    pub(crate) fn resolution_changed(&self) {
        Self::add(&self.resolution_changes);
    }

    /// One event-triggered full-resolution still was captured, validated, and stored in memory.
    pub(crate) fn event_still_captured(&self) {
        Self::add(&self.event_stills_captured);
    }

    /// One event-triggered still request was skipped (cooldown active, stale `session_gen`, or
    /// capacity-1 trigger channel full/closed).
    pub(crate) fn event_still_skipped(&self) {
        Self::add(&self.event_stills_skipped);
    }

    /// One event-triggered full-resolution still attempt failed capture or JPEG validation.
    pub(crate) fn event_still_failed(&self) {
        Self::add(&self.event_stills_failed);
    }

    pub(crate) fn snapshot(&self) -> CounterSnapshot {
        let load = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
        let non_queue = load(&self.non_queue_drops);
        let queue = load(&self.queue_drops);
        CounterSnapshot {
            // Monotonic, so a wall-clock step cannot move it. It does not advance while the host
            // sleeps; `run_id` is what tells two processes apart.
            uptime_secs: self.started.elapsed().as_secs(),
            run_id: self.run_id,
            frames_fetched: load(&self.frames_fetched),
            frames_served: load(&self.frames_served),
            frames_dropped: non_queue.saturating_add(queue),
            reconnects: load(&self.reconnects),
            session_restarts: load(&self.session_restarts),
            connect_misses: load(&self.connect_misses),
            snapshots_served: load(&self.snapshots_served),
            snapshots_refused: load(&self.snapshots_refused),
            snapshots_fallback: load(&self.snapshots_fallback),
            samples_processed: load(&self.samples_processed),
            samples_skipped: load(&self.samples_skipped),
            inference_errors: load(&self.inference_errors),
            events_emitted: load(&self.events_emitted),
            events_dropped: load(&self.events_dropped),
            resolution_changes: load(&self.resolution_changes),
            event_stills_captured: load(&self.event_stills_captured),
            event_stills_skipped: load(&self.event_stills_skipped),
            event_stills_failed: load(&self.event_stills_failed),
            queue_drops: queue,
        }
    }
}

/// A random identifier for this process run, so a reader can tell a restart from a clock step.
/// It names nothing about the device or the host. If the system source fails, the wall clock in
/// microseconds still differs between two starts.
fn run_id(fill: &mut dyn FnMut(&mut [u8]) -> Result<(), getrandom::Error>) -> u64 {
    let mut bytes = [0; 8];
    match fill(&mut bytes) {
        Ok(()) => u64::from_be_bytes(bytes),
        Err(_) => SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| u64::try_from(since.as_micros()).unwrap_or(0)),
    }
}

/// A point-in-time copy of the run counters. Counts only, never a device identity, an address
/// or image bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct CounterSnapshot {
    /// Monotonic seconds since the process started. Does not advance during host sleep.
    pub uptime_secs: u64,
    /// Live-view frames fetched from the camera.
    pub frames_fetched: u64,
    /// Paced frames processed and offered to subscribers' RTP queues, duplicates included. A
    /// frame whose client queue was full or closed counts here and in `frames_dropped`.
    pub frames_served: u64,
    /// Fetched frames replaced before they were emitted (counted per active main/sub pacer),
    /// transient malformed frames skipped, plus frames whose packets met a full or closed client
    /// queue (once per stream).
    pub frames_dropped: u64,
    /// Camera sessions that reached live view again after an earlier one.
    pub reconnects: u64,
    /// Camera sessions that ended with an error.
    pub session_restarts: u64,
    /// Connection attempts that found no usable camera.
    pub connect_misses: u64,
    /// Snapshot requests answered with an image.
    pub snapshots_served: u64,
    /// Snapshot requests refused or failed.
    pub snapshots_refused: u64,
    /// Full-resolution still snapshot requests that fell back to live view.
    pub snapshots_fallback: u64,
    /// Sampled live-view frames processed by local object detection.
    pub samples_processed: u64,
    /// Sample intervals skipped because an inference was still in flight.
    pub samples_skipped: u64,
    /// Sampled frames that failed JPEG decode or detector inference.
    pub inference_errors: u64,
    /// Lifecycle detection events emitted (`start`, `update`, `end`, `unavailable`).
    pub events_emitted: u64,
    /// Detection events dropped because a bounded sink queue was full or closed.
    ///
    /// Tracks outbound MQTT queue drops for detection events in `supervisor::detect` and
    /// event-still notifications in `supervisor::actor`; post-dequeue broker publish failures are
    /// counted only in [`crate::detect::MqttStats::events_dropped`].
    pub events_dropped: u64,
    /// Mid-stream live-view resolution changes handled in place.
    pub resolution_changes: u64,
    /// Event-triggered full-resolution stills captured, validated, and stored in memory.
    pub event_stills_captured: u64,
    /// Event-triggered still requests skipped (cooldown, stale `session_gen`, or full channel).
    pub event_stills_skipped: u64,
    /// Event-triggered full-resolution still attempts that failed capture or validation.
    pub event_stills_failed: u64,
    /// Frames discarded because a stream's bounded client RTP queue was full or closed (a subset
    /// of `frames_dropped`).
    pub queue_drops: u64,
    /// Random identifier of this process run. Differs after every restart.
    pub run_id: u64,
}

impl CounterSnapshot {
    /// Comma-separated JSON members, appended to the status document after the camera state.
    #[must_use]
    pub fn json_members(&self) -> String {
        let mut out = String::with_capacity(512);
        self.write_json_members_before_run_id(&mut out);
        self.write_run_id_member(&mut out);
        out
    }

    const fn core_values(&self) -> [u64; STATUS_CORE_COUNTERS.len()] {
        [
            self.frames_fetched,
            self.frames_served,
            self.frames_dropped,
            self.reconnects,
            self.session_restarts,
            self.connect_misses,
            self.snapshots_served,
            self.snapshots_refused,
        ]
    }

    const fn optional_values(&self) -> [u64; STATUS_OPTIONAL_COUNTERS.len()] {
        [
            self.snapshots_fallback,
            self.samples_processed,
            self.samples_skipped,
            self.inference_errors,
            self.events_emitted,
            self.events_dropped,
            self.resolution_changes,
            self.event_stills_captured,
            self.event_stills_skipped,
            self.event_stills_failed,
            self.queue_drops,
        ]
    }

    /// Write all counter JSON members before `"run_id"` directly into `out`, with neither a
    /// leading nor a trailing comma.
    pub(crate) fn write_json_members_before_run_id(&self, out: &mut String) {
        let _ = write!(out, "\"uptime_secs\":{}", self.uptime_secs);
        for (key, value) in STATUS_CORE_COUNTERS
            .iter()
            .zip(self.core_values())
            .chain(STATUS_OPTIONAL_COUNTERS.iter().zip(self.optional_values()))
        {
            let _ = write!(out, ",\"{key}\":{value}");
        }
    }

    /// Append the leading-comma `"run_id"` JSON member directly into `out`.
    pub(crate) fn write_run_id_member(&self, out: &mut String) {
        let _ = write!(out, ",\"run_id\":\"{:016x}\"", self.run_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_counter_increments_independently_and_reads_back() {
        let counters = Counters::new();
        assert_eq!(counters.snapshot().frames_fetched, 0);
        assert_eq!(counters.run_id(), counters.snapshot().run_id);
        counters.frame_fetched();
        counters.frame_served();
        counters.frame_served();
        counters.non_queue_dropped(3);
        counters.non_queue_dropped(1);
        let before_queue = counters.snapshot();
        assert_eq!(
            (before_queue.frames_dropped, before_queue.queue_drops),
            (4, 0)
        );
        counters.queue_dropped();
        counters.queue_dropped();
        assert_eq!(counters.non_queue_drops.load(Ordering::Relaxed), 4);
        counters.session_restarted();
        counters.connect_missed();
        counters.snapshot_served();
        counters.snapshot_refused();
        counters.snapshot_refused();
        counters.snapshot_fallback();
        counters.snapshot_fallback();
        counters.snapshot_fallback();
        counters.sample_processed();
        counters.sample_skipped();
        counters.sample_skipped();
        counters.inference_error();
        counters.events_emitted(3);
        counters.event_dropped();
        counters.resolution_changed();
        counters.resolution_changed();
        counters.event_still_captured();
        counters.event_still_skipped();
        counters.event_still_skipped();
        counters.event_still_failed();
        counters.event_still_failed();
        counters.event_still_failed();
        let snapshot = counters.snapshot();
        assert_eq!(
            [
                snapshot.frames_fetched,
                snapshot.frames_served,
                snapshot.frames_dropped,
                snapshot.reconnects,
                snapshot.session_restarts,
                snapshot.connect_misses,
                snapshot.snapshots_served,
                snapshot.snapshots_refused,
                snapshot.snapshots_fallback,
                snapshot.samples_processed,
                snapshot.samples_skipped,
                snapshot.inference_errors,
                snapshot.events_emitted,
                snapshot.events_dropped,
                snapshot.resolution_changes,
                snapshot.event_stills_captured,
                snapshot.event_stills_skipped,
                snapshot.event_stills_failed,
                snapshot.queue_drops,
            ],
            [1, 2, 6, 0, 1, 1, 1, 2, 3, 1, 2, 1, 3, 1, 2, 1, 2, 3, 2]
        );
    }

    #[test]
    fn only_the_second_ready_session_onward_is_a_reconnect() {
        let counters = Counters::new();
        counters.session_ready();
        assert_eq!(counters.snapshot().reconnects, 0);
        counters.session_ready();
        counters.session_ready();
        assert_eq!(counters.snapshot().reconnects, 2);
    }

    #[test]
    fn uptime_counts_from_the_start() {
        let mut counters = Counters::new();
        counters.started = Instant::now()
            .checked_sub(std::time::Duration::from_secs(90))
            .expect("monotonic clock far enough from its origin");
        assert!(counters.snapshot().uptime_secs >= 90);
    }

    #[test]
    fn the_run_id_is_random_and_falls_back_to_the_clock() {
        let a = run_id(&mut |bytes| {
            bytes.copy_from_slice(&[0, 0, 0, 0, 0, 0, 1, 2]);
            Ok(())
        });
        assert_eq!(a, 0x0102);
        assert_ne!(Counters::new().run_id, Counters::new().run_id);
        let fallback = run_id(&mut |_| Err(getrandom::Error::UNSUPPORTED));
        assert!(fallback > 1_000_000_000_000_000);
    }

    #[test]
    fn json_members_name_every_count_and_nothing_else() {
        let snapshot = CounterSnapshot {
            uptime_secs: 1,
            frames_fetched: 2,
            frames_served: 3,
            frames_dropped: 4,
            reconnects: 5,
            session_restarts: 6,
            connect_misses: 7,
            snapshots_served: 8,
            snapshots_refused: 9,
            snapshots_fallback: 10,
            samples_processed: 11,
            samples_skipped: 12,
            inference_errors: 13,
            events_emitted: 14,
            events_dropped: 15,
            resolution_changes: 16,
            event_stills_captured: 17,
            event_stills_skipped: 18,
            event_stills_failed: 19,
            queue_drops: 20,
            run_id: 0xabc,
        };
        assert_eq!(
            snapshot.json_members(),
            "\"uptime_secs\":1,\"frames_fetched\":2,\"frames_served\":3,\"frames_dropped\":4,\
             \"reconnects\":5,\"session_restarts\":6,\"connect_misses\":7,\
             \"snapshots_served\":8,\"snapshots_refused\":9,\"snapshots_fallback\":10,\
             \"samples_processed\":11,\"samples_skipped\":12,\"inference_errors\":13,\
             \"events_emitted\":14,\"events_dropped\":15,\"resolution_changes\":16,\
             \"event_stills_captured\":17,\"event_stills_skipped\":18,\"event_stills_failed\":19,\
             \"queue_drops\":20,\"run_id\":\"0000000000000abc\""
        );
    }
}
