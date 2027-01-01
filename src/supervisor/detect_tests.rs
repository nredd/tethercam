//! Unit tests for the isolated detection worker, backpressure, fault handling, and builders.
//!
//! References:
//! - `docs/architecture.md`, object detection core and supervisor contracts
//! - `docs/detection.md`, sampling, backpressure, and Home Assistant event wiring

use std::collections::VecDeque;
#[cfg(any(feature = "detect-onnx", feature = "mqtt-tls"))]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

use tokio::sync::{oneshot, watch};

use super::*;
use crate::config::{Config, DetectClass, DetectConfig, Secret};
use crate::detect::{
    DetectError, Detection, EndReason, EventKind, FakeDetector, MqttClient, MqttConfig,
    NormalizedBox, ObjectClass, RgbFrame, SampledFrameMeta,
};
use crate::onvif::events::EventBroker;
use crate::onvif::time::ManualClock;
use crate::supervisor::counters::Counters;
use crate::supervisor::testing::{LogCapture, jpeg};
use tracing::instrument::WithSubscriber;

fn person_det(confidence: f32) -> Detection {
    Detection::new(
        ObjectClass::Person,
        confidence,
        NormalizedBox::new(0.1, 0.1, 0.5, 0.5).unwrap(),
    )
    .unwrap()
}

fn sample_payload(session_gen: u64, frame_seq: u64, payload: FramePayload) -> SampledFrame {
    SampledFrame {
        payload,
        meta: SampledFrameMeta {
            session_gen,
            frame_seq,
            captured_mono: Instant::now(),
            captured_utc_ms: 1_750_000_000_000,
        },
    }
}

fn sample_frame(session_gen: u64, frame_seq: u64, jpeg_bytes: Vec<u8>) -> SampledFrame {
    let payload = crate::supervisor::actor::jpeg_payload_from_bytes(Arc::from(jpeg_bytes));
    sample_payload(session_gen, frame_seq, payload)
}

fn fast_tracker() -> LifecycleTracker {
    LifecycleTracker::new(
        "testrun1",
        LifecycleConfig {
            enter_confidence: 0.55,
            hold_confidence: 0.40,
            min_consecutive_hits: 1,
            update_interval: Duration::from_secs(5),
            idle_timeout: Duration::from_millis(60),
            enabled_classes: BTreeSet::from([ObjectClass::Person, ObjectClass::Vehicle]),
        },
    )
    .unwrap()
}

/// Detector that blocks on an optional barrier and returns scripted outcomes.
struct ScriptedDetector {
    gate: Option<Arc<AtomicBool>>,
    calls: Arc<AtomicUsize>,
    results: Mutex<VecDeque<Result<Vec<Detection>, DetectError>>>,
}

impl Detector for ScriptedDetector {
    fn detect(&mut self, _frame: &RgbFrame) -> Result<Vec<Detection>, DetectError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = &self.gate {
            while !gate.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        self.results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| Ok(vec![person_det(0.9)]))
    }
}

#[test]
fn utc_ms_handles_pre_epoch_and_current_times() {
    assert_eq!(
        utc_ms_from_system_time(UNIX_EPOCH - Duration::from_secs(10)),
        0
    );
    assert!(current_utc_ms() > 1_000_000_000_000);
}

#[test]
fn builders_validate_and_map_all_options() {
    let mut cfg = Config::generate().unwrap();
    cfg.detect.enabled = true;
    cfg.detect.classes = vec![DetectClass::Person];
    cfg.mqtt.enabled = true;
    cfg.mqtt.broker_host = "192.0.2.20".into();
    cfg.mqtt.username = Secret::new("user".into());
    cfg.mqtt.password = Secret::new("synthetic-pass".into());

    cfg.mqtt.qos = 0;
    let wire0 = build_mqtt_config(&cfg, "0000000000000001".into());
    assert_eq!(wire0.qos, Qos::AtMostOnce);
    assert_eq!(wire0.enabled_classes.len(), 1);

    cfg.mqtt.qos = 1;
    let wire1 = build_mqtt_config(&cfg, "0000000000000002".into());
    assert_eq!(wire1.qos, Qos::AtLeastOnce);

    let tracker = build_lifecycle_tracker(&cfg.detect, "0000000000000001".into()).unwrap();
    assert_eq!(tracker.run_id(), "0000000000000001");

    let bad_detect = DetectConfig {
        min_consecutive_hits: 0,
        ..DetectConfig::default()
    };
    assert!(build_lifecycle_tracker(&bad_detect, "run1".into()).is_err());

    #[cfg(feature = "detect-onnx")]
    {
        // Missing model_path, missing sha256, invalid sha256, missing file, and valid file.
        let mut d = DetectConfig::default();
        assert!(matches!(build_detector(&d), Err(RunError::DetectionModel)));
        d.model_path = Some(PathBuf::from("/nonexistent/model.onnx"));
        assert!(matches!(build_detector(&d), Err(RunError::DetectionModel)));
        d.model_sha256 = Some("not-hex".into());
        assert!(matches!(build_detector(&d), Err(RunError::DetectionModel)));
        d.model_sha256 = Some("0".repeat(64));
        assert!(matches!(build_detector(&d), Err(RunError::DetectionModel)));

        let (bytes, sha) = crate::detect::onnx::synthetic_nanodet_model();
        let dir = tempfile::tempdir().unwrap();
        let model_file = dir.path().join("nanodet.onnx");
        std::fs::write(&model_file, &bytes).unwrap();
        d.model_path = Some(model_file);
        d.model_sha256 = Some(sha);
        let mut detector = build_detector(&d).unwrap();
        let frame = RgbFrame::new(320, 320, vec![64; 320 * 320 * 3]).unwrap();
        let dets = detector.detect(&frame).unwrap();
        assert_eq!(dets.len(), 1);
        assert_eq!(dets[0].class(), ObjectClass::Person);
    }

    assert!(
        RunError::DetectionUnavailable
            .to_string()
            .contains("detect-onnx")
    );
    assert!(RunError::DetectionModel.to_string().contains("model"));
    assert!(
        RunError::MqttTlsUnavailable
            .to_string()
            .contains("mqtt-tls")
    );
    assert!(RunError::MqttTls.to_string().contains("TLS"));

    // Plain and TLS broker connector builder coverage.
    assert!(matches!(
        build_broker_connector(&cfg.mqtt),
        Ok(BrokerConnector::Plain(_))
    ));
    let mut tls_mqtt = cfg.mqtt.clone();
    tls_mqtt.tls = true;
    tls_mqtt.broker_port = 8883;
    #[cfg(feature = "mqtt-tls")]
    {
        assert!(matches!(
            build_broker_connector(&tls_mqtt),
            Ok(BrokerConnector::Tls(_))
        ));
        tls_mqtt.ca_cert_path = Some(PathBuf::from("/nonexistent/ca.pem"));
        assert!(matches!(
            build_broker_connector(&tls_mqtt),
            Err(RunError::MqttTls)
        ));
    }
    #[cfg(not(feature = "mqtt-tls"))]
    assert!(matches!(
        build_broker_connector(&tls_mqtt),
        Err(RunError::MqttTlsUnavailable)
    ));
}

async fn wait_until(mut cond: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while !cond() && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn slow_inference_skips_intervals_and_shutdown_joins_in_flight() {
    let gate = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let detector = ScriptedDetector {
        gate: Some(Arc::clone(&gate)),
        calls: Arc::clone(&calls),
        results: Mutex::new(VecDeque::new()),
    };

    let (samples_tx, samples_rx) = watch::channel(None);
    let (stop_tx, stop_rx) = watch::channel(false);
    let counters = Arc::new(Counters::new());
    let broker = EventBroker::new(Arc::new(ManualClock::new(1_750_000_000)));
    let worker = DetectionWorker::new(WorkerParts {
        detector: Box::new(detector),
        tracker: fast_tracker(),
        samples: samples_rx,
        stop: stop_rx,
        sample_interval: Duration::from_millis(25),
        clock: Instant::now,
        mqtt: None,
        events: Some(broker.clone()),
        still_triggers: None,
        counters: Arc::clone(&counters),
    });

    let task = tokio::spawn(worker.run());
    let valid_jpeg = jpeg(32, 32);
    // Frame 1 starts inference and blocks on `gate`.
    samples_tx.send_replace(Some(sample_frame(1, 1, valid_jpeg.clone())));
    wait_until(|| calls.load(Ordering::SeqCst) == 1).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Wait one sample_interval with NO newer frame arriving: busy + same frame_seq does NOT skip.
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(counters.snapshot().samples_skipped, 0);

    // Frame 2 arrives while inference 1 is still in flight; ticks elapse -> samples_skipped > 0.
    samples_tx.send_replace(Some(sample_frame(1, 2, valid_jpeg)));
    wait_until(|| counters.snapshot().samples_skipped > 0).await;
    assert!(counters.snapshot().samples_skipped > 0);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Request shutdown while inference 1 is STILL in flight, then release gate: worker joins it cleanly.
    stop_tx.send_replace(true);
    tokio::time::sleep(Duration::from_millis(15)).await;
    assert!(!task.is_finished());
    gate.store(true, Ordering::SeqCst);
    task.await.unwrap();
}

#[tokio::test]
async fn duplicate_frame_skipped_idle_timeout_and_errors_do_not_crash() {
    let logs = LogCapture::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let detector = ScriptedDetector {
        gate: None,
        calls: Arc::clone(&calls),
        results: Mutex::new(VecDeque::from([
            Ok(vec![person_det(0.9)]),
            Err(DetectError::Inference("synthetic failure".into())),
        ])),
    };

    let (samples_tx, samples_rx) = watch::channel(None);
    let (stop_tx, stop_rx) = watch::channel(false);
    let counters = Arc::new(Counters::new());
    let broker = EventBroker::new(Arc::new(ManualClock::new(1_750_000_000)));
    let worker = DetectionWorker::new(WorkerParts {
        detector: Box::new(detector),
        tracker: fast_tracker(),
        samples: samples_rx,
        stop: stop_rx,
        sample_interval: Duration::from_millis(25),
        clock: Instant::now,
        mqtt: None,
        events: Some(broker.clone()),
        still_triggers: None,
        counters: Arc::clone(&counters),
    });
    let task = tokio::spawn(worker.run().with_subscriber(logs.dispatch()));

    let valid_jpeg = jpeg(32, 32);
    // Frame 1: person detected -> Start -> IsMotion=true.
    samples_tx.send_replace(Some(sample_frame(1, 1, valid_jpeg.clone())));
    wait_until(|| broker.motion_active()).await;
    assert!(broker.motion_active());
    assert_eq!(counters.snapshot().samples_processed, 1);
    assert_eq!(counters.snapshot().events_emitted, 1);

    // No new frame for > idle_timeout (60ms): duplicate (1, 1) must NOT re-run detector,
    // and periodic tick expires the active event (`End { IdleTimeout }`) -> IsMotion=false.
    wait_until(|| !broker.motion_active()).await;
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!broker.motion_active());
    assert_eq!(counters.snapshot().events_emitted, 2);

    // Frame 2: detector returns Err -> inference_errors == 1, worker stays alive.
    samples_tx.send_replace(Some(sample_frame(1, 2, valid_jpeg)));
    wait_until(|| counters.snapshot().inference_errors >= 1).await;
    assert_eq!(counters.snapshot().inference_errors, 1);

    // Frame 3: corrupt JPEG -> decode failure -> inference_errors == 2, worker stays alive.
    samples_tx.send_replace(Some(sample_frame(1, 3, vec![0x00, 0x01, 0x02])));
    wait_until(|| counters.snapshot().inference_errors >= 2).await;
    assert_eq!(counters.snapshot().inference_errors, 2);

    stop_tx.send_replace(true);
    task.await.unwrap();
    let logged = logs.text();
    assert!(logged.contains("detect_inference_failed"), "{logged}");
    assert!(logged.contains("reason=\"detect\""), "{logged}");
    assert!(logged.contains("reason=\"decode\""), "{logged}");
}

#[tokio::test]
async fn disconnect_emits_unavailable_discards_stale_in_flight_and_counts_mqtt_drops() {
    let gate = Arc::new(AtomicBool::new(true));
    let calls = Arc::new(AtomicUsize::new(0));
    let detector = ScriptedDetector {
        gate: Some(Arc::clone(&gate)),
        calls: Arc::clone(&calls),
        results: Mutex::new(VecDeque::from([
            Ok(vec![person_det(0.9)]),
            Ok(vec![person_det(0.95)]),
        ])),
    };

    // Create a bounded MQTT sink with capacity 1 and NO running client so the 2nd event drops!
    let mut mqtt_cfg = MqttConfig::new(
        Secret::new("user".into()),
        Secret::new("synthetic-pass".into()),
        "tethercam-test",
        "tethercam_test",
        "run1",
    );
    mqtt_cfg.queue_capacity = 1;
    let (mqtt_sink, _unused_client) = MqttClient::new(mqtt_cfg).unwrap();

    let (samples_tx, samples_rx) = watch::channel(None);
    let (_stop_tx, stop_rx) = watch::channel(false);
    let counters = Arc::new(Counters::new());
    let broker = EventBroker::new(Arc::new(ManualClock::new(1_750_000_000)));
    let worker = DetectionWorker::new(WorkerParts {
        detector: Box::new(detector),
        tracker: fast_tracker(),
        samples: samples_rx,
        stop: stop_rx,
        sample_interval: Duration::from_millis(20),
        clock: Instant::now,
        mqtt: Some(mqtt_sink),
        events: Some(broker.clone()),
        still_triggers: None,
        counters: Arc::clone(&counters),
    });
    let task = tokio::spawn(worker.run());
    let valid_jpeg = jpeg(32, 32);

    // Frame (1, 1) succeeds immediately -> Start emitted (fills MQTT queue of capacity 1).
    samples_tx.send_replace(Some(sample_frame(1, 1, valid_jpeg.clone())));
    wait_until(|| broker.motion_active()).await;
    assert!(broker.motion_active());
    assert_eq!(counters.snapshot().events_emitted, 1);
    assert_eq!(counters.snapshot().events_dropped, 0);

    // Hold frame (1, 2) in flight, then disconnect camera (`None` on watch).
    gate.store(false, Ordering::SeqCst);
    samples_tx.send_replace(Some(sample_frame(1, 2, valid_jpeg)));
    wait_until(|| calls.load(Ordering::SeqCst) == 2).await;
    assert_eq!(calls.load(Ordering::SeqCst), 2);

    // Disconnect while (1, 2) is in flight -> emits Unavailable (dropped on full MQTT queue!)
    // and clears ONVIF motion to false.
    samples_tx.send_replace(None);
    wait_until(|| !broker.motion_active() && counters.snapshot().events_dropped == 1).await;
    assert!(!broker.motion_active());
    assert_eq!(counters.snapshot().events_emitted, 2);
    assert_eq!(counters.snapshot().events_dropped, 1);

    // Release stale (1, 2) inference result -> must be discarded without re-activating motion
    // or incrementing samples_processed.
    gate.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(!broker.motion_active());
    assert_eq!(counters.snapshot().samples_processed, 1);

    // Dropping samples_tx closes the watch channel and exits worker cleanly.
    drop(samples_tx);
    task.await.unwrap();
}

#[tokio::test]
async fn disconnect_during_first_frame_discards_late_completion_without_starting_motion() {
    let gate = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let detector = ScriptedDetector {
        gate: Some(Arc::clone(&gate)),
        calls: Arc::clone(&calls),
        results: Mutex::new(VecDeque::from([Ok(vec![person_det(0.95)])])),
    };

    let (samples_tx, samples_rx) = watch::channel(None);
    let (_stop_tx, stop_rx) = watch::channel(false);
    let counters = Arc::new(Counters::new());
    let broker = EventBroker::new(Arc::new(ManualClock::new(1_750_000_000)));
    let worker = DetectionWorker::new(WorkerParts {
        detector: Box::new(detector),
        tracker: fast_tracker(),
        samples: samples_rx,
        stop: stop_rx,
        sample_interval: Duration::from_millis(20),
        clock: Instant::now,
        mqtt: None,
        events: Some(broker.clone()),
        still_triggers: None,
        counters: Arc::clone(&counters),
    });
    let task = tokio::spawn(worker.run());

    // Frame (1, 1) is the very first frame of session 1; hold it in flight across disconnect.
    samples_tx.send_replace(Some(sample_frame(1, 1, jpeg(32, 32))));
    wait_until(|| calls.load(Ordering::SeqCst) == 1).await;
    samples_tx.send_replace(None);
    tokio::time::sleep(Duration::from_millis(20)).await;

    // Release frame (1, 1) after disconnect: must be rejected as stale (no Start, no IsMotion).
    gate.store(true, Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert!(!broker.motion_active());
    assert_eq!(counters.snapshot().samples_processed, 0);
    assert_eq!(counters.snapshot().events_emitted, 0);

    drop(samples_tx);
    task.await.unwrap();
}

#[tokio::test]
async fn panicking_blocking_task_exits_worker_cleanly_and_finish_mqtt_handles_both_paths() {
    fn panicking_spawn(
        _engine: InferenceEngine, _payload: FramePayload,
    ) -> JoinHandle<InferOutcome> {
        tokio::task::spawn_blocking(|| panic!("synthetic worker panic"))
    }

    let logs = LogCapture::new();
    let (samples_tx, samples_rx) = watch::channel(Some(sample_frame(1, 1, jpeg(32, 32))));
    let (_stop_tx, stop_rx) = watch::channel(false);
    let counters = Arc::new(Counters::new());
    let worker = DetectionWorker::new(WorkerParts {
        detector: Box::new(FakeDetector::default()),
        tracker: fast_tracker(),
        samples: samples_rx,
        stop: stop_rx,
        sample_interval: Duration::from_millis(20),
        clock: Instant::now,
        mqtt: None,
        events: None,
        still_triggers: None,
        counters: Arc::clone(&counters),
    });
    worker
        .run_with(panicking_spawn)
        .with_subscriber(logs.dispatch())
        .await;
    assert_eq!(counters.snapshot().inference_errors, 1);
    assert!(logs.text().contains("detect_worker_failed"));
    drop(samples_tx);

    // Pre-stopped worker exits immediately on entry, and `on_disconnect` works with `events: None`.
    let (idle_tx, idle_rx) = watch::channel(None);
    let (_halted_tx, halted_rx) = watch::channel(true);
    let mut pre_stopped = DetectionWorker::new(WorkerParts {
        detector: Box::new(FakeDetector::default()),
        tracker: fast_tracker(),
        samples: idle_rx,
        stop: halted_rx,
        sample_interval: Duration::from_millis(20),
        clock: Instant::now,
        mqtt: None,
        events: None,
        still_triggers: None,
        counters: Arc::new(Counters::new()),
    });
    pre_stopped.on_disconnect();
    pre_stopped.run().await;
    drop(idle_tx);

    // Also cover `try_dispatch` returning false when slot is already Busy, and `finish_mqtt`
    // covering both fast-exit (`Ok`) and timeout-cancelled (`Err`) paths.
    let mut busy_slot = WorkerSlot::Busy {
        meta: sample_frame(1, 1, vec![]).meta,
        handle: tokio::spawn(async {
            (
                InferenceEngine::new(Box::new(FakeDetector::default())),
                Ok(Vec::new()),
            )
        }),
    };
    let mut last = Some((1, 1));
    assert!(!try_dispatch(
        &mut busy_slot,
        sample_frame(1, 2, vec![]),
        &mut last,
        spawn_inference
    ));
    let _ = poll_busy(&mut busy_slot).await;

    let (tx1, _rx1) = oneshot::channel();
    let fast = tokio::spawn(async {});
    assert!(finish_mqtt(fast, tx1, Duration::from_secs(1)).await.is_ok());

    let (tx2, rx2) = oneshot::channel();
    let slow = tokio::spawn(async move {
        let _ = rx2.await;
    });
    assert!(
        finish_mqtt(slow, tx2, Duration::from_millis(10))
            .await
            .is_ok()
    );
    assert_eq!(
        EventKind::End {
            reason: EndReason::Shutdown
        }
        .as_str(),
        "end"
    );
}

#[test]
fn worker_triggers_event_still_only_on_start_and_enforces_cooldown_and_capacity() {
    use std::sync::OnceLock;
    use std::sync::atomic::AtomicU64;

    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    static OFFSET_SECS: AtomicU64 = AtomicU64::new(0);
    fn fake_clock() -> Instant {
        *ORIGIN.get_or_init(Instant::now) + Duration::from_secs(OFFSET_SECS.load(Ordering::SeqCst))
    }

    OFFSET_SECS.store(0, Ordering::SeqCst);
    let (_samples_tx, samples_rx) = watch::channel(None);
    let (_stop_tx, stop_rx) = watch::channel(false);
    let (still_tx, mut still_rx) = mpsc::channel(1);
    let counters = Arc::new(Counters::new());
    let mut worker = DetectionWorker::new(WorkerParts {
        detector: Box::new(FakeDetector::default()),
        tracker: fast_tracker(),
        samples: samples_rx,
        stop: stop_rx,
        sample_interval: Duration::from_millis(20),
        clock: fake_clock,
        mqtt: None,
        events: None,
        still_triggers: Some((still_tx, Duration::from_secs(60))),
        counters: Arc::clone(&counters),
    });

    let event = |id: &str, kind: EventKind, class: ObjectClass| DetectionEvent {
        event_id: id.into(),
        session_gen: 3,
        frame_seq: Some(1),
        class,
        kind,
        confidence: 0.88,
        peak_confidence: 0.88,
        bbox: None,
        started_utc_ms: 1_750_000_000_000,
        event_utc_ms: 1_750_000_000_100,
    };

    // Update, End, and Unavailable NEVER trigger stills or increment skipped.
    worker.fan_out(
        vec![
            event("e-upd", EventKind::Update, ObjectClass::Person),
            event(
                "e-end",
                EventKind::End {
                    reason: EndReason::IdleTimeout,
                },
                ObjectClass::Person,
            ),
            event("e-unav", EventKind::Unavailable, ObjectClass::Person),
        ],
        fake_clock(),
    );
    assert!(still_rx.try_recv().is_err());
    assert_eq!(counters.snapshot().event_stills_skipped, 0);

    // First Start triggers immediately into capacity-1 channel.
    worker.fan_out(
        vec![event("e-1", EventKind::Start, ObjectClass::Person)],
        fake_clock(),
    );
    let first = still_rx.try_recv().unwrap();
    assert_eq!(first.event_id, "e-1");
    assert_eq!(first.class, ObjectClass::Person);
    assert_eq!(first.session_gen, 3);
    assert_eq!(counters.snapshot().event_stills_skipped, 0);

    // Second Start at t=59s (within 60s cooldown) is skipped.
    OFFSET_SECS.store(59, Ordering::SeqCst);
    worker.fan_out(
        vec![event("e-2", EventKind::Start, ObjectClass::Vehicle)],
        fake_clock(),
    );
    assert!(still_rx.try_recv().is_err());
    assert_eq!(counters.snapshot().event_stills_skipped, 1);

    // At t=60s (cooldown elapsed), Start sends into channel; leave it unconsumed so capacity-1 is full.
    OFFSET_SECS.store(60, Ordering::SeqCst);
    worker.fan_out(
        vec![event("e-3", EventKind::Start, ObjectClass::Vehicle)],
        fake_clock(),
    );
    // At t=120s (cooldown elapsed again), channel is STILL full -> skipped without blocking!
    OFFSET_SECS.store(120, Ordering::SeqCst);
    worker.fan_out(
        vec![event("e-4", EventKind::Start, ObjectClass::Person)],
        fake_clock(),
    );
    assert_eq!(counters.snapshot().event_stills_skipped, 2);
    assert_eq!(still_rx.try_recv().unwrap().event_id, "e-3");

    // Closed receiver also counts as skipped without panicking.
    drop(still_rx);
    worker.fan_out(
        vec![event("e-5", EventKind::Start, ObjectClass::Person)],
        fake_clock(),
    );
    assert_eq!(counters.snapshot().event_stills_skipped, 3);
}

#[tokio::test]
async fn detection_worker_decodes_raw_yuyv_and_grey8_samples_directly_without_jpeg_roundtrip() {
    use crate::media::ColorRange;

    type ObservedFrames = Arc<Mutex<Vec<(u32, u32, [u8; 3])>>>;

    struct InspectingDetector {
        seen_dims: ObservedFrames,
    }

    impl Detector for InspectingDetector {
        fn detect(&mut self, frame: &RgbFrame) -> Result<Vec<Detection>, DetectError> {
            let first_px = [frame.data()[0], frame.data()[1], frame.data()[2]];
            self.seen_dims
                .lock()
                .unwrap()
                .push((frame.width(), frame.height(), first_px));
            Ok(vec![person_det(0.92)])
        }
    }

    let seen_dims = Arc::new(Mutex::new(Vec::new()));
    let (samples_tx, samples_rx) = watch::channel(None);
    let (stop_tx, stop_rx) = watch::channel(false);
    let counters = Arc::new(Counters::new());
    let broker = EventBroker::new(Arc::new(ManualClock::new(1_750_000_000)));
    let worker = DetectionWorker::new(WorkerParts {
        detector: Box::new(InspectingDetector {
            seen_dims: Arc::clone(&seen_dims),
        }),
        tracker: fast_tracker(),
        samples: samples_rx,
        stop: stop_rx,
        sample_interval: Duration::from_millis(10),
        clock: Instant::now,
        mqtt: None,
        events: Some(broker.clone()),
        still_triggers: None,
        counters: Arc::clone(&counters),
    });
    let task = tokio::spawn(worker.run());

    // Frame 1: Raw YUYV (64x48) full-range pure white (Y=255, U=128, V=128) -> RGB [255, 255, 255].
    let yuyv = FramePayload::yuyv(
        Arc::from([255_u8, 128, 255, 128].repeat(32 * 48)),
        64,
        48,
        ColorRange::Full,
    )
    .unwrap();
    samples_tx.send_replace(Some(sample_payload(1, 1, yuyv)));
    wait_until(|| counters.snapshot().samples_processed >= 1).await;
    assert!(broker.motion_active());

    // Frame 2: Raw Grey8 340x340 IR frame -> RGB [180, 180, 180] with zero JPEG round-trip.
    let grey = FramePayload::grey8(
        Arc::from(vec![180_u8; 340 * 340]),
        340,
        340,
        ColorRange::Full,
    )
    .unwrap();
    samples_tx.send_replace(Some(sample_payload(1, 2, grey)));
    wait_until(|| counters.snapshot().samples_processed >= 2).await;

    stop_tx.send_replace(true);
    task.await.unwrap();

    let seen = seen_dims.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0], (64, 48, [255, 255, 255]));
    assert_eq!(seen[1], (340, 340, [180, 180, 180]));
    assert_eq!(counters.snapshot().inference_errors, 0);
}

#[test]
fn detection_runtime_propagates_camera_span_to_mqtt_task() {
    use tracing::Instrument;

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    drop(listener);

    let mqtt_cfg = MqttConfig::new(
        Secret::new("user".into()),
        Secret::new("synthetic-pass".into()),
        "tethercam-span-test",
        "tethercam_span_test",
        "run1",
    );
    let (mqtt_sink, client) = MqttClient::new(mqtt_cfg).unwrap();
    let observer = mqtt_sink.clone();
    let (_samples_tx, samples_rx) = watch::channel(None);
    let (stop_tx, stop_rx) = watch::channel(false);
    let worker = DetectionWorker::new(WorkerParts {
        detector: Box::new(FakeDetector::default()),
        tracker: fast_tracker(),
        samples: samples_rx,
        stop: stop_rx,
        sample_interval: Duration::from_millis(20),
        clock: Instant::now,
        mqtt: Some(mqtt_sink),
        events: None,
        still_triggers: None,
        counters: Arc::new(Counters::new()),
    });
    let connector = BrokerConnector::Plain(PlainBrokerConnector {
        host: "127.0.0.1".into(),
        port,
    });
    let runtime =
        DetectionRuntime::new(worker, Some((client, connector, Duration::from_millis(50))));

    let logs = LogCapture::new();
    let dispatch = logs.dispatch();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    tracing::dispatcher::with_default(&dispatch, || {
        rt.block_on(async {
            let span = tracing::error_span!("camera", slot = "cam-a");
            let task = tokio::spawn(runtime.run().instrument(span));
            wait_until(|| observer.stats().connect_failures >= 1).await;
            assert!(observer.stats().connect_failures >= 1);
            drop(observer);
            stop_tx.send_replace(true);
            task.await.unwrap().unwrap();
        });
    });

    let log_text = logs.text();
    assert!(
        log_text.lines().any(|line| {
            line.contains(r#"camera{slot="cam-a"}"#)
                && line.contains(r#"event="mqtt_connect_failed""#)
        }),
        "{log_text}"
    );
}

#[cfg(feature = "detect-onnx")]
#[test]
fn build_detector_rejects_model_format_shape_mismatch() {
    use crate::config::DetectModelFormat;

    let (bytes, sha) = crate::detect::onnx::synthetic_nanodet_model();
    let dir = tempfile::tempdir().unwrap();
    let model_file = dir.path().join("nanodet.onnx");
    std::fs::write(&model_file, &bytes).unwrap();

    let mut cfg = DetectConfig {
        model_path: Some(model_file),
        model_sha256: Some(sha),
        model_format: DetectModelFormat::NanoDetPlus320,
        ..DetectConfig::default()
    };
    assert!(build_detector(&cfg).is_ok());

    cfg.model_format = DetectModelFormat::NanoDetPlus416;
    assert!(matches!(
        build_detector(&cfg),
        Err(RunError::DetectionModel)
    ));
}

async fn spawn_mqtt_capture_broker() -> (u16, Arc<Mutex<Vec<String>>>, JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let published = Arc::new(Mutex::new(Vec::<String>::new()));
    let published_clone = Arc::clone(&published);
    let broker_task = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        loop {
            let header = sock.read_u8().await.unwrap();
            let mut rem = 0_usize;
            let mut mult = 1_usize;
            loop {
                let b = sock.read_u8().await.unwrap();
                rem += usize::from(b & 0x7f) * mult;
                if b & 0x80 == 0 {
                    break;
                }
                mult *= 128;
            }
            let mut body = vec![0_u8; rem];
            sock.read_exact(&mut body).await.unwrap();
            match header >> 4 {
                1 => {
                    sock.write_all(&[0x20, 0x02, 0x00, 0x00]).await.unwrap();
                    sock.flush().await.unwrap();
                }
                3 => {
                    let qos = (header >> 1) & 3;
                    let topic_len = usize::from(u16::from_be_bytes([body[0], body[1]]));
                    let mut p = 2 + topic_len;
                    if qos == 1 {
                        sock.write_all(&[0x40, 0x02, body[p], body[p + 1]])
                            .await
                            .unwrap();
                        sock.flush().await.unwrap();
                        p += 2;
                    }
                    published_clone
                        .lock()
                        .unwrap()
                        .push(String::from_utf8_lossy(&body[p..]).into_owned());
                }
                other => {
                    assert_eq!(other, 14);
                    return;
                }
            }
        }
    });
    (port, published, broker_task)
}

#[tokio::test]
async fn direct_session_gen_jump_emits_unavailable_without_idle_timeout() {
    let (port, published, broker_task) = spawn_mqtt_capture_broker().await;

    let mqtt_cfg = MqttConfig::new(
        Secret::new("user".into()),
        Secret::new("synthetic-pass".into()),
        "tethercam-gen-jump-test",
        "tethercam_gen_jump_test",
        "run1",
    );
    let (mqtt_sink, client) = MqttClient::new(mqtt_cfg).unwrap();
    let mqtt_task = tokio::spawn(client.run(
        PlainBrokerConnector {
            host: "127.0.0.1".into(),
            port,
        },
        std::future::pending(),
    ));

    let gate = Arc::new(AtomicBool::new(true));
    let calls = Arc::new(AtomicUsize::new(0));
    let detector = ScriptedDetector {
        gate: Some(Arc::clone(&gate)),
        calls: Arc::clone(&calls),
        results: Mutex::new(VecDeque::from([
            Ok(vec![person_det(0.9)]),
            Err(DetectError::Inference("synthetic failure".into())),
        ])),
    };

    let (samples_tx, samples_rx) = watch::channel(None);
    let (stop_tx, stop_rx) = watch::channel(false);
    let counters = Arc::new(Counters::new());
    let broker = EventBroker::new(Arc::new(ManualClock::new(1_750_000_000)));
    let worker = DetectionWorker::new(WorkerParts {
        detector: Box::new(detector),
        tracker: fast_tracker(),
        samples: samples_rx,
        stop: stop_rx,
        sample_interval: Duration::from_millis(20),
        clock: Instant::now,
        mqtt: Some(mqtt_sink),
        events: Some(broker.clone()),
        still_triggers: None,
        counters: Arc::clone(&counters),
    });
    let task = tokio::spawn(worker.run());
    let valid_jpeg = jpeg(32, 32);

    // Gen 1 emits Start and activates motion.
    samples_tx.send_replace(Some(sample_frame(1, 1, valid_jpeg.clone())));
    wait_until(|| {
        broker.motion_active()
            && published
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.contains(r#""event_type":"start""#))
    })
    .await;

    // Overwrite watch directly from gen 1 to gen 2 while inference is gated and will fail.
    gate.store(false, Ordering::SeqCst);
    samples_tx.send_replace(Some(sample_frame(2, 1, valid_jpeg)));
    wait_until(|| {
        !broker.motion_active()
            && published
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.contains(r#""event_type":"unavailable""#))
    })
    .await;
    assert_eq!(counters.snapshot().events_emitted, 2);

    // Wait past idle_timeout (60 ms) while gen 2 is gated, then fail gen 2 and wait again.
    tokio::time::sleep(Duration::from_millis(120)).await;
    wait_until(|| calls.load(Ordering::SeqCst) == 2).await;
    gate.store(true, Ordering::SeqCst);
    wait_until(|| counters.snapshot().inference_errors == 1).await;
    tokio::time::sleep(Duration::from_millis(120)).await;

    stop_tx.send_replace(true);
    task.await.unwrap();
    mqtt_task.await.unwrap();
    broker_task.await.unwrap();

    let events: Vec<String> = published
        .lock()
        .unwrap()
        .iter()
        .filter(|p| p.contains(r#""event_type":"#))
        .cloned()
        .collect();
    assert_eq!(events.len(), 2, "{events:?}");
    assert!(events[0].contains(r#""event_type":"start""#), "{events:?}");
    assert!(
        events[1].contains(r#""event_type":"unavailable""#),
        "{events:?}"
    );
    assert!(
        events
            .iter()
            .all(|e| !e.contains("idle_timeout") && !e.contains(r#""event_type":"end""#)),
        "{events:?}"
    );
    assert_eq!(counters.snapshot().events_emitted, 2);
    assert!(!broker.motion_active());
}
