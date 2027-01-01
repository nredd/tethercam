//! Isolated, single-in-flight local object detection worker and event sink wiring.
//!
//! Live-view frames arrive through a single latest-frame `watch` slot from the camera actor so
//! slow inference or a stalled MQTT broker can never stall PTP I/O, H.264 encoding, or RTSP
//! delivery. At most one `spawn_blocking` inference job runs at a time, reusing one
//! [`Preprocessor`], one [`RgbFrame`], and one [`Detector`].
//!
//! References:
//! - `docs/architecture.md`, object detection core and supervisor contracts
//! - `docs/detection.md`, sampling, backpressure, and Home Assistant event wiring

#[cfg(test)]
#[path = "detect_tests.rs"]
mod tests;

use std::collections::BTreeSet;
use std::future::Future;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinError, JoinHandle};
use tracing::Instrument;

use super::counters::Counters;
use super::event_still::{EventStillCooldown, EventStillTrigger};
use super::runtime::RunError;
use crate::config::{Config, DetectConfig};
use crate::detect::{
    Detection, DetectionEvent, Detector, EventKind, LifecycleConfig, LifecycleTracker, MqttClient,
    MqttConfig as WireMqttConfig, MqttConnector, MqttEvent, MqttSink, Preprocessor, Qos, RgbFrame,
    SampledFrameMeta,
};
use crate::media::FramePayload;
use crate::onvif::events::EventBroker;

/// How long shutdown waits for a connected MQTT client to flush `End { Shutdown }`, `"offline"`,
/// and `DISCONNECT` after the detection worker drops its [`MqttSink`] before forcing cancellation.
pub(super) const MQTT_SHUTDOWN_DRAIN: Duration = Duration::from_millis(500);

/// One camera frame snapshot sampled for local object detection.
#[derive(Clone)]
pub(crate) struct SampledFrame {
    pub(crate) payload: FramePayload,
    pub(crate) meta: SampledFrameMeta,
}

/// Wall-clock UTC timestamp in milliseconds since the Unix epoch.
pub(crate) fn current_utc_ms() -> i64 {
    utc_ms_from_system_time(SystemTime::now())
}

fn utc_ms_from_system_time(now: SystemTime) -> i64 {
    now.duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InferenceFailure {
    Decode,
    Detect,
}

impl InferenceFailure {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Decode => "decode",
            Self::Detect => "detect",
        }
    }
}

/// Reusable blocking-pool state: one preprocessor, one RGB scratch frame, one detector.
struct InferenceEngine {
    preprocessor: Preprocessor,
    rgb: RgbFrame,
    detector: Box<dyn Detector>,
}

impl InferenceEngine {
    fn new(detector: Box<dyn Detector>) -> Self {
        Self {
            preprocessor: Preprocessor::new(),
            rgb: RgbFrame::default(),
            detector,
        }
    }

    fn infer(&mut self, payload: &FramePayload) -> Result<Vec<Detection>, InferenceFailure> {
        self.preprocessor
            .decode_frame_into(payload, &mut self.rgb)
            .map_err(|_| InferenceFailure::Decode)?;
        self.detector
            .detect(&self.rgb)
            .map_err(|_| InferenceFailure::Detect)
    }
}

type InferOutcome = (InferenceEngine, Result<Vec<Detection>, InferenceFailure>);
type SpawnInference = fn(InferenceEngine, FramePayload) -> JoinHandle<InferOutcome>;

fn spawn_inference(mut engine: InferenceEngine, payload: FramePayload) -> JoinHandle<InferOutcome> {
    crate::spawn_blocking_in_span(move || {
        let result = engine.infer(&payload);
        (engine, result)
    })
}

enum WorkerSlot {
    Idle(InferenceEngine),
    Busy {
        meta: SampledFrameMeta,
        handle: JoinHandle<InferOutcome>,
    },
    Drained,
}

async fn poll_busy(slot: &mut WorkerSlot) -> (SampledFrameMeta, Result<InferOutcome, JoinError>) {
    if let WorkerSlot::Busy { meta, handle } = slot {
        (*meta, handle.await)
    } else {
        std::future::pending().await
    }
}

fn try_dispatch(
    slot: &mut WorkerSlot, frame: SampledFrame, last_dispatched: &mut Option<(u64, u64)>,
    spawn: SpawnInference,
) -> bool {
    let key = (frame.meta.session_gen, frame.meta.frame_seq);
    if *last_dispatched == Some(key) {
        return false;
    }
    match std::mem::replace(slot, WorkerSlot::Drained) {
        WorkerSlot::Idle(engine) => {
            *last_dispatched = Some(key);
            *slot = WorkerSlot::Busy {
                meta: frame.meta,
                handle: spawn(engine, frame.payload),
            };
            true
        }
        other => {
            *slot = other;
            false
        }
    }
}

/// Worker-side cooldown gate and capacity-1 sender for event-triggered still captures.
struct EventStillGate {
    tx: mpsc::Sender<EventStillTrigger>,
    cooldown: EventStillCooldown,
}

/// Dependencies bundled for constructing a [`DetectionWorker`].
pub(crate) struct WorkerParts {
    pub(crate) detector: Box<dyn Detector>,
    pub(crate) tracker: LifecycleTracker,
    pub(crate) samples: watch::Receiver<Option<SampledFrame>>,
    pub(crate) stop: watch::Receiver<bool>,
    pub(crate) sample_interval: Duration,
    pub(crate) clock: fn() -> Instant,
    pub(crate) mqtt: Option<MqttSink>,
    pub(crate) events: Option<EventBroker>,
    pub(crate) still_triggers: Option<(mpsc::Sender<EventStillTrigger>, Duration)>,
    pub(crate) counters: Arc<Counters>,
}

/// Async single-in-flight detection coordinator driving [`LifecycleTracker`] and event sinks.
pub(crate) struct DetectionWorker {
    slot: WorkerSlot,
    samples: watch::Receiver<Option<SampledFrame>>,
    stop: watch::Receiver<bool>,
    tracker: LifecycleTracker,
    sample_interval: Duration,
    clock: fn() -> Instant,
    origin: Instant,
    mqtt: Option<MqttSink>,
    events: Option<EventBroker>,
    still_gate: Option<EventStillGate>,
    counters: Arc<Counters>,
    min_valid_session_gen: u64,
}

impl DetectionWorker {
    pub(crate) fn new(parts: WorkerParts) -> Self {
        let still_gate = parts.still_triggers.map(|(tx, cooldown)| EventStillGate {
            tx,
            cooldown: EventStillCooldown::new(cooldown),
        });
        Self {
            slot: WorkerSlot::Idle(InferenceEngine::new(parts.detector)),
            samples: parts.samples,
            stop: parts.stop,
            tracker: parts.tracker,
            sample_interval: parts.sample_interval,
            clock: parts.clock,
            origin: (parts.clock)(),
            mqtt: parts.mqtt,
            events: parts.events,
            still_gate,
            counters: parts.counters,
            min_valid_session_gen: 0,
        }
    }

    pub(crate) async fn run(self) {
        self.run_with(spawn_inference).await;
    }

    async fn run_with(mut self, spawn: SpawnInference) {
        let mut last_dispatched: Option<(u64, u64)> = None;
        let mut session_connected = false;
        let mut next_sample = tokio::time::Instant::now();
        let mut pending_check = true;

        loop {
            if *self.stop.borrow() {
                break;
            }
            if pending_check {
                pending_check = false;
                self.inspect_sample(
                    false,
                    &mut next_sample,
                    &mut session_connected,
                    &mut last_dispatched,
                    spawn,
                );
            }

            tokio::select! {
                biased;
                _ = self.stop.changed() => break,
                (meta, res) = poll_busy(&mut self.slot) => {
                    if !self.complete_inference(meta, res) {
                        break;
                    }
                    pending_check = true;
                }
                changed = self.samples.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    pending_check = true;
                }
                () = tokio::time::sleep_until(next_sample), if session_connected => {
                    next_sample = tokio::time::Instant::now() + self.sample_interval;
                    self.tick_idle();
                    self.inspect_sample(
                        true,
                        &mut next_sample,
                        &mut session_connected,
                        &mut last_dispatched,
                        spawn,
                    );
                }
            }
        }

        // Joined cleanup: never abandon an in-flight blocking inference task.
        if let WorkerSlot::Busy { handle, .. } =
            std::mem::replace(&mut self.slot, WorkerSlot::Drained)
        {
            let _ = handle.await;
        }
        self.on_shutdown();
    }

    fn inspect_sample(
        &mut self, on_tick: bool, next_sample: &mut tokio::time::Instant,
        session_connected: &mut bool, last_dispatched: &mut Option<(u64, u64)>,
        spawn: SpawnInference,
    ) {
        let current = self.samples.borrow_and_update().clone();
        match current {
            Some(frame) => {
                if *session_connected && frame.meta.session_gen > self.min_valid_session_gen {
                    self.on_disconnect();
                }
                *session_connected = true;
                self.min_valid_session_gen = self.min_valid_session_gen.max(frame.meta.session_gen);
                let now = tokio::time::Instant::now();
                let key = (frame.meta.session_gen, frame.meta.frame_seq);
                if on_tick && matches!(self.slot, WorkerSlot::Busy { .. }) {
                    if *last_dispatched != Some(key) {
                        self.counters.sample_skipped();
                    }
                } else if (on_tick || now >= *next_sample)
                    && try_dispatch(&mut self.slot, frame, last_dispatched, spawn)
                {
                    *next_sample = now + self.sample_interval;
                }
            }
            None => {
                if *session_connected {
                    *session_connected = false;
                    self.min_valid_session_gen = self.min_valid_session_gen.saturating_add(1);
                    self.on_disconnect();
                }
            }
        }
    }

    fn complete_inference(
        &mut self, meta: SampledFrameMeta, res: Result<InferOutcome, JoinError>,
    ) -> bool {
        let Ok((engine, outcome)) = res else {
            self.slot = WorkerSlot::Drained;
            self.counters.inference_error();
            tracing::warn!(event = "detect_worker_failed");
            return false;
        };
        self.slot = WorkerSlot::Idle(engine);
        match outcome {
            Ok(detections) => {
                if meta.session_gen >= self.min_valid_session_gen {
                    let events = self.tracker.on_detections(meta, &detections);
                    self.counters.sample_processed();
                    self.fan_out(events, meta.captured_mono);
                }
            }
            Err(reason) => {
                self.counters.inference_error();
                tracing::warn!(event = "detect_inference_failed", reason = reason.as_str());
            }
        }
        true
    }

    fn tick_idle(&mut self) {
        let now_mono = (self.clock)();
        let events = self.tracker.tick(now_mono, current_utc_ms());
        self.fan_out(events, now_mono);
    }

    fn on_disconnect(&mut self) {
        let now_mono = (self.clock)();
        let events = self.tracker.on_camera_disconnected(current_utc_ms());
        self.fan_out(events, now_mono);
        if let Some(broker) = &self.events {
            broker.set_camera_unavailable();
        }
    }

    fn on_shutdown(&mut self) {
        let now_mono = (self.clock)();
        let events = self.tracker.on_shutdown(current_utc_ms());
        self.fan_out(events, now_mono);
    }

    fn fan_out(&mut self, events: Vec<DetectionEvent>, mono: Instant) {
        if events.is_empty() {
            return;
        }
        self.counters
            .events_emitted(u64::try_from(events.len()).unwrap_or(u64::MAX));
        let mono_ms = u64::try_from(mono.saturating_duration_since(self.origin).as_millis())
            .unwrap_or(u64::MAX);
        for event in events {
            if let Some(mqtt) = &self.mqtt
                && !mqtt.try_publish(MqttEvent::from_detection(event.clone(), mono_ms))
            {
                self.counters.event_dropped();
            }
            if let Some(broker) = &self.events {
                broker.publish_detection_event(&event);
            }
            if matches!(event.kind, EventKind::Start) {
                self.maybe_trigger_still(&event);
            }
        }
    }

    fn maybe_trigger_still(&mut self, event: &DetectionEvent) {
        let Some(gate) = &mut self.still_gate else {
            return;
        };
        let now = (self.clock)();
        if gate.cooldown.is_cooling_down(now) {
            self.counters.event_still_skipped();
            return;
        }
        let trigger = EventStillTrigger {
            event_id: event.event_id.clone(),
            class: event.class,
            confidence: event.confidence,
            session_gen: event.session_gen,
        };
        if gate.tx.try_send(trigger).is_ok() {
            gate.cooldown.record_attempt(now);
        } else {
            self.counters.event_still_skipped();
        }
    }
}

/// Plain TCP connector targeting a configured `broker_host:broker_port` pair (IP literal or
/// hostname).
#[derive(Clone, Debug)]
pub(crate) struct PlainBrokerConnector {
    host: String,
    port: u16,
}

impl MqttConnector for PlainBrokerConnector {
    type Stream = TcpStream;

    fn connect(&self) -> impl Future<Output = io::Result<Self::Stream>> + Send {
        let addr = (self.host.clone(), self.port);
        async move { TcpStream::connect(addr).await }
    }
}

/// Configured MQTT transport connector for the runtime broker session.
#[derive(Clone, Debug)]
pub(crate) enum BrokerConnector {
    /// Plain TCP (`mqtt://`).
    Plain(PlainBrokerConnector),
    /// TLS over TCP (`mqtts://`), enabled via `--features mqtt-tls`.
    #[cfg(feature = "mqtt-tls")]
    Tls(crate::detect::MqttTlsConnector),
}

/// Build the configured MQTT broker connector (plain TCP or opt-in TLS).
pub(crate) fn build_broker_connector(
    cfg: &crate::config::MqttConfig,
) -> Result<BrokerConnector, RunError> {
    if !cfg.tls {
        return Ok(BrokerConnector::Plain(PlainBrokerConnector {
            host: cfg.broker_host.clone(),
            port: cfg.broker_port,
        }));
    }
    build_tls_connector(cfg)
}

#[cfg(feature = "mqtt-tls")]
fn build_tls_connector(cfg: &crate::config::MqttConfig) -> Result<BrokerConnector, RunError> {
    let mut tls_cfg = crate::detect::MqttTlsConfig::new(cfg.broker_host.clone(), cfg.broker_port);
    tls_cfg.ca_cert_path.clone_from(&cfg.ca_cert_path);
    tls_cfg.server_name.clone_from(&cfg.server_name);
    let connector = crate::detect::MqttTlsConnector::new(tls_cfg).map_err(|_| RunError::MqttTls)?;
    Ok(BrokerConnector::Tls(connector))
}

#[cfg(not(feature = "mqtt-tls"))]
fn build_tls_connector(_cfg: &crate::config::MqttConfig) -> Result<BrokerConnector, RunError> {
    Err(RunError::MqttTlsUnavailable)
}

/// Runtime owner joining [`DetectionWorker`] and optional [`MqttClient`] shutdown.
pub(crate) struct DetectionRuntime {
    worker: DetectionWorker,
    mqtt: Option<(MqttClient, BrokerConnector, Duration)>,
}

impl DetectionRuntime {
    pub(crate) fn new(
        worker: DetectionWorker, mqtt: Option<(MqttClient, BrokerConnector, Duration)>,
    ) -> Self {
        Self { worker, mqtt }
    }

    pub(crate) async fn run(self) -> Result<(), RunError> {
        let Some((client, connector, drain_timeout)) = self.mqtt else {
            self.worker.run().await;
            return Ok(());
        };
        let (mqtt_stop_tx, mqtt_stop_rx) = oneshot::channel();
        let stop_fut = async move {
            let _ = mqtt_stop_rx.await;
        };
        let span = tracing::Span::current();
        let mqtt_handle = match connector {
            BrokerConnector::Plain(plain) => {
                tokio::spawn(client.run(plain, stop_fut).instrument(span))
            }
            #[cfg(feature = "mqtt-tls")]
            BrokerConnector::Tls(tls) => tokio::spawn(client.run(tls, stop_fut).instrument(span)),
        };
        self.worker.run().await;
        finish_mqtt(mqtt_handle, mqtt_stop_tx, drain_timeout).await
    }
}

async fn finish_mqtt(
    mut handle: JoinHandle<()>, stop_tx: oneshot::Sender<()>, drain_timeout: Duration,
) -> Result<(), RunError> {
    let result = if let Ok(result) = tokio::time::timeout(drain_timeout, &mut handle).await {
        result
    } else {
        let _ = stop_tx.send(());
        handle.await
    };
    result.map_err(|_| RunError::Worker)
}

/// Build the configured [`LifecycleTracker`] for one process run.
pub(crate) fn build_lifecycle_tracker(
    cfg: &DetectConfig, run_id_hex: String,
) -> Result<LifecycleTracker, RunError> {
    let enabled_classes: BTreeSet<_> = cfg.classes.iter().map(|c| c.to_object_class()).collect();
    let lifecycle_cfg = LifecycleConfig {
        enter_confidence: cfg.enter_confidence,
        hold_confidence: cfg.hold_confidence,
        min_consecutive_hits: cfg.min_consecutive_hits,
        update_interval: Duration::from_millis(cfg.update_interval_ms),
        idle_timeout: Duration::from_millis(cfg.idle_timeout_ms),
        enabled_classes,
    };
    Ok(LifecycleTracker::new(run_id_hex, lifecycle_cfg)?)
}

/// Build the wire-layer [`WireMqttConfig`] from the operator configuration.
pub(crate) fn build_mqtt_config(cfg: &Config, run_id_hex: String) -> WireMqttConfig {
    let simple_uuid = cfg.endpoint_uuid.simple().to_string();
    let mut wire = WireMqttConfig::new(
        cfg.mqtt.username.clone(),
        cfg.mqtt.password.clone(),
        format!("tethercam-{simple_uuid}"),
        format!("tethercam_{simple_uuid}"),
        run_id_hex,
    );
    wire.topic_prefix.clone_from(&cfg.mqtt.topic_prefix);
    wire.device_name.clone_from(&cfg.device_name);
    wire.enabled_classes = cfg
        .detect
        .classes
        .iter()
        .map(|c| c.to_object_class())
        .collect();
    wire.qos = if cfg.mqtt.qos == 1 {
        Qos::AtLeastOnce
    } else {
        Qos::AtMostOnce
    };
    wire.keep_alive_secs = cfg.mqtt.keep_alive_secs;
    wire
}

/// Construct the production ONNX detector from `[detect]` settings.
#[cfg(feature = "detect-onnx")]
pub(crate) fn build_detector(cfg: &DetectConfig) -> Result<Box<dyn Detector>, RunError> {
    let model_path = cfg.model_path.clone().ok_or(RunError::DetectionModel)?;
    let sha_hex = cfg
        .model_sha256
        .as_deref()
        .ok_or(RunError::DetectionModel)?;
    let model_sha256 =
        crate::detect::parse_sha256_hex(sha_hex).map_err(|_| RunError::DetectionModel)?;
    let mut onnx_cfg =
        crate::detect::OnnxConfig::new(model_path, model_sha256, cfg.model_format.to_onnx_format());
    onnx_cfg.score_threshold = cfg.hold_confidence;
    onnx_cfg.nms_iou_threshold = cfg.nms_iou_threshold;
    onnx_cfg.max_detections = cfg.max_detections;
    onnx_cfg.num_threads = cfg.num_threads;
    let detector =
        crate::detect::OnnxDetector::load(onnx_cfg).map_err(|_| RunError::DetectionModel)?;
    detector
        .verify_shapes()
        .map_err(|_| RunError::DetectionModel)?;
    Ok(Box::new(detector))
}

/// Reject enabled detection cleanly when built without the `detect-onnx` cargo feature.
#[cfg(not(feature = "detect-onnx"))]
pub(crate) fn build_detector(_cfg: &DetectConfig) -> Result<Box<dyn Detector>, RunError> {
    Err(RunError::DetectionUnavailable)
}
