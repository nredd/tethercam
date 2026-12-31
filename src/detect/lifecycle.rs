//! Pure, deterministic, clock-independent object detection event lifecycle state machine.
//!
//! [`LifecycleTracker`] turns per-frame detections and [`SampledFrameMeta`] into coalesced
//! [`DetectionEvent`] transitions (`Start`, `Update`, `End`, `Unavailable`):
//!
//! - Uses `captured_mono` ([`Instant`]) exclusively for hysteresis, update intervals, and idle
//!   timeouts so wall-clock NTP jumps cannot skew presence state
//! - Stamps wall-clock `started_utc_ms` and `event_utc_ms` onto emitted events
//! - Applies dual-threshold hysteresis (`enter_confidence` >= `hold_confidence`) and
//!   `min_consecutive_hits` before starting an event
//! - Deduplicates repeated or out-of-order `frame_seq` values within a session
//! - Isolates camera sessions by `session_gen`, rejecting stale in-flight results from older or
//!   disconnected sessions and emitting [`EventKind::Unavailable`] rather than fabricated clean
//!   object-left endings when visibility is lost
//!
//! References:
//! - `docs/architecture.md`, object detection core contract

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use thiserror::Error;

use super::preprocess::compare_detections_desc;
use super::types::{
    Detection, DetectionEvent, EndReason, EventKind, ObjectClass, SampledFrameMeta,
};

/// Configuration errors for [`LifecycleConfig`] and [`LifecycleTracker`].
#[derive(Debug, Clone, PartialEq, Error)]
#[non_exhaustive]
pub enum LifecycleError {
    /// Run identifier was empty or contained unsupported characters.
    #[error("invalid run_id: expected non-empty ASCII alphanumeric, '-' or '_' characters")]
    InvalidRunId,
    /// Entry or hold confidence threshold was invalid, or `hold > enter`.
    #[error(
        "invalid confidence thresholds (enter={enter}, hold={hold}): expected finite 0.0..=1.0 with hold <= enter"
    )]
    InvalidConfidenceThreshold {
        /// Configured entry threshold.
        enter: f32,
        /// Configured hold threshold.
        hold: f32,
    },
    /// `min_consecutive_hits` was zero.
    #[error("min_consecutive_hits must be at least 1")]
    ZeroMinHits,
    /// `update_interval` was zero.
    #[error("update_interval must be greater than zero")]
    ZeroUpdateInterval,
    /// `idle_timeout` was zero.
    #[error("idle_timeout must be greater than zero")]
    ZeroIdleTimeout,
}

/// Tuning parameters for [`LifecycleTracker`].
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct LifecycleConfig {
    /// Minimum confidence required to accumulate hits and start an event (default `0.55`).
    pub enter_confidence: f32,
    /// Minimum confidence required to keep an already-active event alive (default `0.40`).
    pub hold_confidence: f32,
    /// Number of consecutive qualifying frames required before emitting [`EventKind::Start`]
    /// (default `2`, must be `>= 1`).
    pub min_consecutive_hits: u32,
    /// Minimum monotonic interval between periodic [`EventKind::Update`] emissions for an active
    /// class (default `5s`).
    pub update_interval: Duration,
    /// Monotonic duration without a qualifying detection before an active class expires with
    /// [`EndReason::IdleTimeout`] (default `5s`).
    pub idle_timeout: Duration,
    /// Allowlist of [`ObjectClass`] values tracked by the state machine (default: all classes).
    pub enabled_classes: BTreeSet<ObjectClass>,
}

impl Default for LifecycleConfig {
    fn default() -> Self {
        Self {
            enter_confidence: 0.55,
            hold_confidence: 0.40,
            min_consecutive_hits: 2,
            update_interval: Duration::from_secs(5),
            idle_timeout: Duration::from_secs(5),
            enabled_classes: ObjectClass::ALL.iter().copied().collect(),
        }
    }
}

impl LifecycleConfig {
    /// Validate all threshold and timing invariants.
    ///
    /// # Errors
    /// Returns [`LifecycleError`] if thresholds are non-finite, outside `0.0..=1.0`, inverted
    /// (`hold_confidence > enter_confidence`), or if `min_consecutive_hits`, `update_interval`, or
    /// `idle_timeout` is zero.
    pub fn validate(&self) -> Result<(), LifecycleError> {
        let valid_thresholds = (0.0..=1.0).contains(&self.enter_confidence)
            && (0.0..=1.0).contains(&self.hold_confidence)
            && self.hold_confidence <= self.enter_confidence;
        if !valid_thresholds {
            return Err(LifecycleError::InvalidConfidenceThreshold {
                enter: self.enter_confidence,
                hold: self.hold_confidence,
            });
        }
        if self.min_consecutive_hits == 0 {
            return Err(LifecycleError::ZeroMinHits);
        }
        if self.update_interval.is_zero() {
            return Err(LifecycleError::ZeroUpdateInterval);
        }
        if self.idle_timeout.is_zero() {
            return Err(LifecycleError::ZeroIdleTimeout);
        }
        Ok(())
    }
}

/// Monotonic counters describing what [`LifecycleTracker`] has processed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct LifecycleStats {
    /// Accepted, non-duplicate frames processed across all sessions.
    pub frames_processed: u64,
    /// Frames ignored because `frame_seq <= last_frame_seq` within the active session.
    pub duplicate_frames: u64,
    /// Frames rejected because `session_gen` belonged to an older or disconnected session.
    pub stale_results: u64,
    /// Implicit session transitions triggered by a higher `session_gen` while an earlier session
    /// was still open.
    pub session_resets: u64,
    /// Total lifecycle events emitted across all calls.
    pub events_emitted: u64,
}

#[derive(Debug, Clone)]
enum ClassState {
    Idle,
    Pending {
        hits: u32,
        last_hit_mono: Instant,
    },
    Active {
        event_id: String,
        session_gen: u64,
        started_utc_ms: i64,
        last_seen_mono: Instant,
        last_emitted_mono: Instant,
        peak_confidence: f32,
    },
}

/// Deterministic per-class detection lifecycle state machine.
#[derive(Debug, Clone)]
pub struct LifecycleTracker {
    run_id: String,
    config: LifecycleConfig,
    event_seq: u64,
    current_session_gen: Option<u64>,
    min_accepted_session_gen: u64,
    last_frame_seq: Option<u64>,
    person: ClassState,
    vehicle: ClassState,
    stats: LifecycleStats,
}

impl LifecycleTracker {
    /// Construct a new tracker for one process run.
    ///
    /// `run_id` is prefixed onto every emitted `event_id` (`"{run_id}-{event_seq}"`) so downstream
    /// consumers can deduplicate events across restarts.
    ///
    /// # Errors
    /// [`LifecycleError::InvalidRunId`] if `run_id` is empty or contains characters other than
    /// ASCII alphanumerics, `-`, or `_`; otherwise any validation error from
    /// [`LifecycleConfig::validate`].
    pub fn new(run_id: impl Into<String>, config: LifecycleConfig) -> Result<Self, LifecycleError> {
        let run_id = run_id.into();
        if run_id.is_empty()
            || !run_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(LifecycleError::InvalidRunId);
        }
        config.validate()?;
        Ok(Self {
            run_id,
            config,
            event_seq: 0,
            current_session_gen: None,
            min_accepted_session_gen: 0,
            last_frame_seq: None,
            person: ClassState::Idle,
            vehicle: ClassState::Idle,
            stats: LifecycleStats::default(),
        })
    }

    /// The per-run identifier prefixed onto emitted event IDs.
    #[must_use]
    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    /// Active lifecycle configuration.
    #[must_use]
    pub const fn config(&self) -> &LifecycleConfig {
        &self.config
    }

    /// Snapshot of cumulative tracker counters.
    #[must_use]
    pub const fn stats(&self) -> LifecycleStats {
        self.stats
    }

    /// Whether `class` currently has an active presence interval.
    #[must_use]
    pub const fn is_active(&self, class: ObjectClass) -> bool {
        matches!(self.state(class), ClassState::Active { .. })
    }

    /// Process detections produced for a single sampled frame.
    ///
    /// Returns zero or more [`DetectionEvent`] items in deterministic class order
    /// (`Person`, then `Vehicle`).
    pub fn on_detections(
        &mut self, meta: SampledFrameMeta, detections: &[Detection],
    ) -> Vec<DetectionEvent> {
        if meta.session_gen < self.min_accepted_session_gen {
            self.stats.stale_results = self.stats.stale_results.saturating_add(1);
            return Vec::new();
        }

        let mut events = Vec::new();
        match self.current_session_gen {
            Some(cur_gen) if meta.session_gen == cur_gen => {
                if self
                    .last_frame_seq
                    .is_some_and(|last| meta.frame_seq <= last)
                {
                    self.stats.duplicate_frames = self.stats.duplicate_frames.saturating_add(1);
                    return Vec::new();
                }
            }
            Some(_) => {
                self.finish_all_active(EventKind::Unavailable, meta.captured_utc_ms, &mut events);
                self.stats.session_resets = self.stats.session_resets.saturating_add(1);
                self.current_session_gen = Some(meta.session_gen);
                self.min_accepted_session_gen = meta.session_gen;
                self.last_frame_seq = None;
            }
            None => {
                self.current_session_gen = Some(meta.session_gen);
                self.min_accepted_session_gen = meta.session_gen;
                self.last_frame_seq = None;
            }
        }

        self.last_frame_seq = Some(meta.frame_seq);
        self.stats.frames_processed = self.stats.frames_processed.saturating_add(1);

        for &class in ObjectClass::ALL {
            if !self.config.enabled_classes.contains(&class) {
                continue;
            }
            let best = best_for_class(detections, class);
            self.step_class(class, meta, best, &mut events);
        }

        self.record_emitted(events.len());
        events
    }

    /// Expire any active or pending classes whose monotonic `idle_timeout` has elapsed by
    /// `now_mono`.
    pub fn tick(&mut self, now_mono: Instant, now_utc_ms: i64) -> Vec<DetectionEvent> {
        let mut events = Vec::new();
        for &class in ObjectClass::ALL {
            let expired = match self.state(class) {
                ClassState::Active { last_seen_mono, .. } => {
                    now_mono.saturating_duration_since(*last_seen_mono) >= self.config.idle_timeout
                }
                ClassState::Pending { last_hit_mono, .. } => {
                    now_mono.saturating_duration_since(*last_hit_mono) >= self.config.idle_timeout
                }
                ClassState::Idle => false,
            };
            if expired {
                let prev = std::mem::replace(self.state_mut(class), ClassState::Idle);
                if let ClassState::Active {
                    event_id,
                    session_gen,
                    started_utc_ms,
                    peak_confidence,
                    ..
                } = prev
                {
                    events.push(terminal_event(
                        event_id,
                        session_gen,
                        class,
                        EventKind::End {
                            reason: EndReason::IdleTimeout,
                        },
                        peak_confidence,
                        started_utc_ms,
                        now_utc_ms,
                    ));
                }
            }
        }
        self.record_emitted(events.len());
        events
    }

    /// Handle camera disconnect: emit [`EventKind::Unavailable`] for every active class, clear
    /// all pending/active states, and invalidate the disconnected session generation so late
    /// in-flight inference results from it are rejected as stale.
    pub fn on_camera_disconnected(&mut self, now_utc_ms: i64) -> Vec<DetectionEvent> {
        let mut events = Vec::new();
        self.finish_all_active(EventKind::Unavailable, now_utc_ms, &mut events);
        if let Some(cur_gen) = self.current_session_gen.take() {
            self.min_accepted_session_gen = cur_gen.saturating_add(1);
        }
        self.last_frame_seq = None;
        self.record_emitted(events.len());
        events
    }

    /// Handle clean service shutdown: emit [`EventKind::End`] with [`EndReason::Shutdown`] for
    /// every active class and clear all pending/active states.
    pub fn on_shutdown(&mut self, now_utc_ms: i64) -> Vec<DetectionEvent> {
        let mut events = Vec::new();
        self.finish_all_active(
            EventKind::End {
                reason: EndReason::Shutdown,
            },
            now_utc_ms,
            &mut events,
        );
        self.record_emitted(events.len());
        events
    }

    fn record_emitted(&mut self, count: usize) {
        self.stats.events_emitted = self
            .stats
            .events_emitted
            .saturating_add(u64::try_from(count).unwrap_or(u64::MAX));
    }

    fn next_event_id(&mut self) -> String {
        self.event_seq = self.event_seq.saturating_add(1);
        format!("{}-{}", self.run_id, self.event_seq)
    }

    const fn state(&self, class: ObjectClass) -> &ClassState {
        match class {
            ObjectClass::Person => &self.person,
            ObjectClass::Vehicle => &self.vehicle,
        }
    }

    fn state_mut(&mut self, class: ObjectClass) -> &mut ClassState {
        match class {
            ObjectClass::Person => &mut self.person,
            ObjectClass::Vehicle => &mut self.vehicle,
        }
    }

    fn finish_all_active(
        &mut self, kind: EventKind, now_utc_ms: i64, events: &mut Vec<DetectionEvent>,
    ) {
        for &class in ObjectClass::ALL {
            let prev = std::mem::replace(self.state_mut(class), ClassState::Idle);
            if let ClassState::Active {
                event_id,
                session_gen,
                started_utc_ms,
                peak_confidence,
                ..
            } = prev
            {
                events.push(terminal_event(
                    event_id,
                    session_gen,
                    class,
                    kind,
                    peak_confidence,
                    started_utc_ms,
                    now_utc_ms,
                ));
            }
        }
    }

    fn expire_active_if_idle(
        &mut self, class: ObjectClass, now_mono: Instant, now_utc_ms: i64,
        events: &mut Vec<DetectionEvent>,
    ) {
        let idle_timeout = self.config.idle_timeout;
        let prev = std::mem::replace(self.state_mut(class), ClassState::Idle);
        match prev {
            ClassState::Active {
                event_id,
                session_gen,
                started_utc_ms,
                last_seen_mono,
                peak_confidence,
                ..
            } if now_mono.saturating_duration_since(last_seen_mono) >= idle_timeout => {
                events.push(terminal_event(
                    event_id,
                    session_gen,
                    class,
                    EventKind::End {
                        reason: EndReason::IdleTimeout,
                    },
                    peak_confidence,
                    started_utc_ms,
                    now_utc_ms,
                ));
            }
            other => *self.state_mut(class) = other,
        }
    }

    fn step_class(
        &mut self, class: ObjectClass, meta: SampledFrameMeta, best: Option<Detection>,
        events: &mut Vec<DetectionEvent>,
    ) {
        // First expire any Active event whose monotonic gap already reached `idle_timeout`, so a
        // sparse frame arriving after a long gap closes the old interval before evaluating `best`.
        self.expire_active_if_idle(class, meta.captured_mono, meta.captured_utc_ms, events);

        let enter_conf = self.config.enter_confidence;
        let hold_conf = self.config.hold_confidence;
        let min_hits = self.config.min_consecutive_hits;
        let update_interval = self.config.update_interval;
        let idle_timeout = self.config.idle_timeout;

        match self.state_mut(class) {
            ClassState::Idle => {
                if let Some(det) = best.filter(|d| d.confidence() >= enter_conf) {
                    if min_hits == 1 {
                        self.activate_class(class, meta, det, events);
                    } else {
                        *self.state_mut(class) = ClassState::Pending {
                            hits: 1,
                            last_hit_mono: meta.captured_mono,
                        };
                    }
                }
            }
            ClassState::Pending {
                hits,
                last_hit_mono,
            } => {
                let prior_hits = if meta.captured_mono.saturating_duration_since(*last_hit_mono)
                    >= idle_timeout
                {
                    0
                } else {
                    *hits
                };
                if let Some(det) = best.filter(|d| d.confidence() >= enter_conf) {
                    let new_hits = prior_hits.saturating_add(1);
                    if new_hits >= min_hits {
                        self.activate_class(class, meta, det, events);
                    } else {
                        *self.state_mut(class) = ClassState::Pending {
                            hits: new_hits,
                            last_hit_mono: meta.captured_mono,
                        };
                    }
                } else {
                    *self.state_mut(class) = ClassState::Idle;
                }
            }
            ClassState::Active {
                event_id,
                session_gen,
                started_utc_ms,
                last_seen_mono,
                last_emitted_mono,
                peak_confidence,
            } => {
                if let Some(det) = best.filter(|d| d.confidence() >= hold_conf) {
                    *last_seen_mono = meta.captured_mono;
                    *peak_confidence = peak_confidence.max(det.confidence());
                    if meta
                        .captured_mono
                        .saturating_duration_since(*last_emitted_mono)
                        >= update_interval
                    {
                        *last_emitted_mono = meta.captured_mono;
                        events.push(DetectionEvent {
                            event_id: event_id.clone(),
                            session_gen: *session_gen,
                            frame_seq: Some(meta.frame_seq),
                            class,
                            kind: EventKind::Update,
                            confidence: det.confidence(),
                            peak_confidence: *peak_confidence,
                            bbox: Some(det.bbox()),
                            started_utc_ms: *started_utc_ms,
                            event_utc_ms: meta.captured_utc_ms,
                        });
                    }
                }
            }
        }
    }

    fn activate_class(
        &mut self, class: ObjectClass, meta: SampledFrameMeta, det: Detection,
        events: &mut Vec<DetectionEvent>,
    ) {
        let event_id = self.next_event_id();
        *self.state_mut(class) = ClassState::Active {
            event_id: event_id.clone(),
            session_gen: meta.session_gen,
            started_utc_ms: meta.captured_utc_ms,
            last_seen_mono: meta.captured_mono,
            last_emitted_mono: meta.captured_mono,
            peak_confidence: det.confidence(),
        };
        events.push(DetectionEvent {
            event_id,
            session_gen: meta.session_gen,
            frame_seq: Some(meta.frame_seq),
            class,
            kind: EventKind::Start,
            confidence: det.confidence(),
            peak_confidence: det.confidence(),
            bbox: Some(det.bbox()),
            started_utc_ms: meta.captured_utc_ms,
            event_utc_ms: meta.captured_utc_ms,
        });
    }
}

fn best_for_class(detections: &[Detection], class: ObjectClass) -> Option<Detection> {
    detections
        .iter()
        .copied()
        .filter(|d| d.class() == class)
        .min_by(compare_detections_desc)
}

fn terminal_event(
    event_id: String, session_gen: u64, class: ObjectClass, kind: EventKind, peak_confidence: f32,
    started_utc_ms: i64, event_utc_ms: i64,
) -> DetectionEvent {
    DetectionEvent {
        event_id,
        session_gen,
        frame_seq: None,
        class,
        kind,
        confidence: peak_confidence,
        peak_confidence,
        bbox: None,
        started_utc_ms,
        event_utc_ms,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::detect::types::NormalizedBox;

    fn det(class: ObjectClass, conf: f32) -> Detection {
        Detection::new(class, conf, NormalizedBox::new(0.1, 0.2, 0.5, 0.8).unwrap()).unwrap()
    }

    fn meta(session_gen: u64, frame_seq: u64, mono: Instant, utc_ms: i64) -> SampledFrameMeta {
        SampledFrameMeta {
            session_gen,
            frame_seq,
            captured_mono: mono,
            captured_utc_ms: utc_ms,
        }
    }

    #[test]
    fn validates_run_id_and_config() {
        for bad_id in ["", "bad id", "bad/id", "bad\nid"] {
            let err = LifecycleTracker::new(bad_id, LifecycleConfig::default()).unwrap_err();
            assert_eq!(err, LifecycleError::InvalidRunId);
            assert!(err.to_string().contains("invalid run_id"));
        }

        let bad_configs = [
            LifecycleConfig {
                enter_confidence: -0.1,
                ..LifecycleConfig::default()
            },
            LifecycleConfig {
                enter_confidence: 1.1,
                ..LifecycleConfig::default()
            },
            LifecycleConfig {
                hold_confidence: f32::NAN,
                ..LifecycleConfig::default()
            },
            LifecycleConfig {
                enter_confidence: 0.40,
                hold_confidence: 0.55,
                ..LifecycleConfig::default()
            },
        ];
        for cfg in bad_configs {
            let err = LifecycleTracker::new("run_1", cfg).unwrap_err();
            assert!(matches!(
                err,
                LifecycleError::InvalidConfidenceThreshold { .. }
            ));
            assert!(err.to_string().contains("invalid confidence thresholds"));
        }

        let zero_hits = LifecycleConfig {
            min_consecutive_hits: 0,
            ..LifecycleConfig::default()
        };
        assert_eq!(
            LifecycleTracker::new("run-1", zero_hits).unwrap_err(),
            LifecycleError::ZeroMinHits
        );

        let zero_update = LifecycleConfig {
            update_interval: Duration::ZERO,
            ..LifecycleConfig::default()
        };
        assert_eq!(
            LifecycleTracker::new("run-1", zero_update).unwrap_err(),
            LifecycleError::ZeroUpdateInterval
        );

        let zero_idle = LifecycleConfig {
            idle_timeout: Duration::ZERO,
            ..LifecycleConfig::default()
        };
        assert_eq!(
            LifecycleTracker::new("run-1", zero_idle).unwrap_err(),
            LifecycleError::ZeroIdleTimeout
        );
    }

    #[test]
    fn hysteresis_start_update_idle_timeout_and_wall_clock_jump_immunity() {
        let t0 = Instant::now();
        let mut tracker = LifecycleTracker::new("run42", LifecycleConfig::default()).unwrap();
        assert_eq!(tracker.run_id(), "run42");
        assert_eq!(tracker.config().min_consecutive_hits, 2);
        assert!(!tracker.is_active(ObjectClass::Person));

        // Frame 1: single hit below min_consecutive_hits stays Pending (no Start yet).
        let ev = tracker.on_detections(meta(1, 1, t0, 1_000_000), &[det(ObjectClass::Person, 0.7)]);
        assert_eq!(ev, []);
        assert!(!tracker.is_active(ObjectClass::Person));

        // Frame 2: second hit crosses min_consecutive_hits -> emits Start.
        let t1 = t0 + Duration::from_secs(1);
        let ev = tracker.on_detections(
            meta(1, 2, t1, 1_001_000),
            &[
                det(ObjectClass::Person, 0.60),
                det(ObjectClass::Person, 0.80),
            ],
        );
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].event_id, "run42-1");
        assert_eq!(ev[0].kind, EventKind::Start);
        assert_eq!(ev[0].class, ObjectClass::Person);
        assert_eq!(ev[0].frame_seq, Some(2));
        assert_eq!(ev[0].confidence, 0.80);
        assert_eq!(ev[0].peak_confidence, 0.80);
        assert_eq!(ev[0].started_utc_ms, 1_001_000);
        assert_eq!(ev[0].event_utc_ms, 1_001_000);
        assert!(tracker.is_active(ObjectClass::Person));

        // Frame 3: wall-clock jumps BACKWARDS by 1 hour (NTP step), confidence drops between hold
        // (0.40) and enter (0.55) -> event stays active, no Update yet (< 5s monotonic).
        let t2 = t1 + Duration::from_secs(2);
        let ev = tracker.on_detections(
            meta(1, 3, t2, 1_001_000 - 3_600_000),
            &[det(ObjectClass::Person, 0.45)],
        );
        assert_eq!(ev, []);
        assert!(tracker.is_active(ObjectClass::Person));

        // Frame 4: transient miss (below hold_confidence) -> stays active until idle_timeout.
        let t3 = t2 + Duration::from_secs(2);
        let ev =
            tracker.on_detections(meta(1, 4, t3, 1_005_000), &[det(ObjectClass::Person, 0.30)]);
        assert_eq!(ev, []);
        assert!(tracker.is_active(ObjectClass::Person));

        // Frame 5: detection returns >= hold_confidence at +5s since last emission -> Update!
        let t4 = t1 + Duration::from_secs(5);
        let ev =
            tracker.on_detections(meta(1, 5, t4, 1_006_000), &[det(ObjectClass::Person, 0.92)]);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].event_id, "run42-1");
        assert_eq!(ev[0].kind, EventKind::Update);
        assert_eq!(ev[0].confidence, 0.92);
        assert_eq!(ev[0].peak_confidence, 0.92);
        assert_eq!(ev[0].started_utc_ms, 1_001_000);
        assert_eq!(ev[0].event_utc_ms, 1_006_000);

        // Tick before idle_timeout does not expire.
        assert_eq!(tracker.tick(t4 + Duration::from_secs(4), 1_010_000), []);

        // Tick at idle_timeout expires with IdleTimeout.
        let ev = tracker.tick(t4 + Duration::from_secs(5), 1_011_000);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].event_id, "run42-1");
        assert_eq!(
            ev[0].kind,
            EventKind::End {
                reason: EndReason::IdleTimeout
            }
        );
        assert_eq!(ev[0].frame_seq, None);
        assert_eq!(ev[0].bbox, None);
        assert_eq!(ev[0].peak_confidence, 0.92);
        assert_eq!(ev[0].started_utc_ms, 1_001_000);
        assert_eq!(ev[0].event_utc_ms, 1_011_000);
        assert!(!tracker.is_active(ObjectClass::Person));
    }

    #[test]
    fn pending_resets_on_miss_stale_gap_and_tick_and_supports_single_hit() {
        let t0 = Instant::now();
        let cfg = LifecycleConfig {
            min_consecutive_hits: 3,
            enabled_classes: BTreeSet::from([ObjectClass::Person]),
            ..LifecycleConfig::default()
        };
        let mut tracker = LifecycleTracker::new("r1", cfg).unwrap();

        // Hit 1, then miss -> resets to Idle. Vehicle ignored because not in enabled_classes.
        assert_eq!(
            tracker.on_detections(
                meta(1, 1, t0, 100),
                &[
                    det(ObjectClass::Person, 0.8),
                    det(ObjectClass::Vehicle, 0.9)
                ]
            ),
            []
        );
        assert_eq!(
            tracker.on_detections(meta(1, 2, t0 + Duration::from_secs(1), 200), &[]),
            []
        );

        // Hit 1, then Hit 2 -> still Pending (needs 3).
        let t2 = t0 + Duration::from_secs(2);
        let t3 = t0 + Duration::from_secs(3);
        assert_eq!(
            tracker.on_detections(meta(1, 3, t2, 300), &[det(ObjectClass::Person, 0.8)]),
            []
        );
        assert_eq!(
            tracker.on_detections(meta(1, 4, t3, 400), &[det(ObjectClass::Person, 0.8)]),
            []
        );

        // Stale gap >= idle_timeout on Pending resets prior hits to 0, so next hit is hit 1 of 3.
        let t_late = t3 + Duration::from_secs(6);
        assert_eq!(
            tracker.on_detections(meta(1, 5, t_late, 500), &[det(ObjectClass::Person, 0.8)]),
            []
        );
        assert!(!tracker.is_active(ObjectClass::Person));

        // Tick clears stale Pending without emitting any event.
        assert_eq!(tracker.tick(t_late + Duration::from_secs(6), 600), []);

        // Single-hit config starts immediately on first qualifying frame and sparse frame gap
        // closes active event before starting a fresh event_id.
        let single_cfg = LifecycleConfig {
            min_consecutive_hits: 1,
            ..LifecycleConfig::default()
        };
        let mut single = LifecycleTracker::new("r2", single_cfg).unwrap();
        let ev = single.on_detections(meta(1, 1, t0, 1000), &[det(ObjectClass::Vehicle, 0.85)]);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].event_id, "r2-1");
        assert_eq!(ev[0].kind, EventKind::Start);
        assert!(single.is_active(ObjectClass::Vehicle));

        // Frame arrives after >= idle_timeout with a new vehicle -> ends r2-1 and starts r2-2.
        let ev = single.on_detections(
            meta(1, 2, t0 + Duration::from_secs(10), 11_000),
            &[det(ObjectClass::Vehicle, 0.90)],
        );
        assert_eq!(ev.len(), 2);
        assert_eq!(ev[0].event_id, "r2-1");
        assert_eq!(
            ev[0].kind,
            EventKind::End {
                reason: EndReason::IdleTimeout
            }
        );
        assert_eq!(ev[1].event_id, "r2-2");
        assert_eq!(ev[1].kind, EventKind::Start);
    }

    #[test]
    fn duplicate_frames_stale_sessions_disconnect_and_shutdown() {
        let t0 = Instant::now();
        let cfg = LifecycleConfig {
            min_consecutive_hits: 1,
            ..LifecycleConfig::default()
        };
        let mut tracker = LifecycleTracker::new("runA", cfg).unwrap();

        // Disconnect before any session is harmless.
        assert_eq!(tracker.on_camera_disconnected(100), []);

        // Session 10, frame 5 starts Person.
        let ev = tracker.on_detections(meta(10, 5, t0, 1_000), &[det(ObjectClass::Person, 0.75)]);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].event_id, "runA-1");

        // Duplicate and out-of-order frame_seq within session 10 are ignored.
        assert_eq!(
            tracker.on_detections(meta(10, 5, t0 + Duration::from_secs(1), 2_000), &[]),
            []
        );
        assert_eq!(
            tracker.on_detections(meta(10, 4, t0 + Duration::from_secs(2), 3_000), &[]),
            []
        );
        assert_eq!(tracker.stats().duplicate_frames, 2);

        // Stale result from older session 9 is rejected without mutating state.
        assert_eq!(
            tracker.on_detections(meta(9, 99, t0 + Duration::from_secs(2), 3_000), &[]),
            []
        );
        assert_eq!(tracker.stats().stale_results, 1);
        assert!(tracker.is_active(ObjectClass::Person));

        // Camera disconnect emits Unavailable (never End) and invalidates session 10.
        let ev = tracker.on_camera_disconnected(4_000);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].event_id, "runA-1");
        assert_eq!(ev[0].kind, EventKind::Unavailable);
        assert!(!tracker.is_active(ObjectClass::Person));

        // Late in-flight frame from disconnected session 10 is rejected as stale.
        assert_eq!(
            tracker.on_detections(
                meta(10, 6, t0 + Duration::from_secs(3), 4_500),
                &[det(ObjectClass::Person, 0.9)],
            ),
            []
        );
        assert_eq!(tracker.stats().stale_results, 2);

        // Session 11 starts Vehicle; then implicit jump to session 12 emits Unavailable for
        // session 11's Vehicle and starts session 12's Person in one call.
        let ev = tracker.on_detections(
            meta(11, 1, t0 + Duration::from_secs(4), 5_000),
            &[det(ObjectClass::Vehicle, 0.80)],
        );
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].event_id, "runA-2");

        let ev = tracker.on_detections(
            meta(12, 1, t0 + Duration::from_secs(5), 6_000),
            &[det(ObjectClass::Person, 0.88)],
        );
        assert_eq!(ev.len(), 2);
        assert_eq!(ev[0].event_id, "runA-2");
        assert_eq!(ev[0].session_gen, 11);
        assert_eq!(ev[0].class, ObjectClass::Vehicle);
        assert_eq!(ev[0].kind, EventKind::Unavailable);
        assert_eq!(ev[1].event_id, "runA-3");
        assert_eq!(ev[1].session_gen, 12);
        assert_eq!(ev[1].class, ObjectClass::Person);
        assert_eq!(ev[1].kind, EventKind::Start);
        assert_eq!(tracker.stats().session_resets, 1);

        // Clean shutdown emits End { Shutdown } for active Person.
        let ev = tracker.on_shutdown(7_000);
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].event_id, "runA-3");
        assert_eq!(
            ev[0].kind,
            EventKind::End {
                reason: EndReason::Shutdown
            }
        );
        assert!(!tracker.is_active(ObjectClass::Person));
        assert_eq!(tracker.stats().frames_processed, 3);
        assert_eq!(tracker.stats().events_emitted, 6);
    }
}
