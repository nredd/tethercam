//! Full network runtime over an injected [`CameraSource`](super::CameraSource) (or Sony
//! [`CameraFactory`](super::CameraFactory)).
//!
//! References:
//! - `docs/architecture.md`, streams and security model

use std::future::Future;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use thiserror::Error;

use super::detect::{
    DetectionRuntime, DetectionWorker, MQTT_SHUTDOWN_DRAIN, SampledFrame, WorkerParts,
    build_broker_connector, build_detector, build_lifecycle_tracker, build_mqtt_config,
};
use super::event_still::EventStillTrigger;
use super::pipeline::{Pipeline, PipelineSettings};
use super::{
    CameraFactory, CameraSource, Control, PipelineError, SonySource, Supervisor, SupervisorError,
};

#[cfg(test)]
#[path = "runtime_tests.rs"]
mod tests;
use crate::config::{CaptureMode, Config};
use crate::detect::{Detector, MqttClient, MqttSink};
use crate::media::FramePayload;
use crate::onvif::discovery::{self, Responder};
use crate::onvif::events::EventBroker;
use crate::onvif::http::{HttpLimits, HttpServer};
use crate::onvif::model::{
    DeviceDescription, DeviceModel, H264Profile, NetworkInterface, StreamProfile, VideoCodec,
};
use crate::onvif::service::{ModelPublisher, OnvifService};
use crate::rtsp::{RtspServer, ServerConfig, StreamPublisher};
#[cfg(test)]
pub(crate) use tests::{verify_distinct_slot, verify_distinct_slot_dims};

/// Startup, serving and cleanup errors. Log only a static event for these: nested transport
/// errors can contain untrusted device text. CLI diagnostics use their category, not Debug.
#[derive(Debug, Error)]
#[non_exhaustive]
pub enum RunError {
    /// Invalid persisted configuration.
    #[error("invalid configuration")]
    Config(#[from] crate::config::Error),
    /// Invalid actor settings.
    #[error(transparent)]
    Supervisor(#[from] SupervisorError),
    /// Invalid media or encoder settings.
    #[error(transparent)]
    Pipeline(#[from] PipelineError),
    /// RTSP startup failed.
    #[error("RTSP listener unavailable")]
    Rtsp(#[from] crate::rtsp::ServerError),
    /// ONVIF startup failed.
    #[error("ONVIF listener unavailable")]
    Http(#[from] crate::onvif::http::ServerError),
    /// Invalid advertised model.
    #[error("invalid network camera description")]
    Model(#[from] crate::onvif::model::ModelError),
    /// Authentication initialization failed.
    #[error("RTSP authentication initialization failed")]
    Auth(#[from] crate::rtsp::digest::DigestError),
    /// Invalid ONVIF credentials.
    #[error("ONVIF credentials rejected")]
    OnvifAuth(#[from] crate::onvif::auth::AuthError),
    /// ONVIF authentication entropy failed.
    #[error("ONVIF authentication initialization failed")]
    OnvifSetup(#[from] crate::onvif::service::SetupError),
    /// The camera actor ended before providing any metadata.
    #[error("camera actor stopped before startup")]
    CameraStopped,
    /// A joined CPU or cleanup worker failed.
    #[error("runtime worker failed")]
    Worker,
    /// Discovery socket or worker failed.
    #[error("discovery unavailable")]
    Discovery,
    /// Operator output could not be written.
    #[error("cannot write operator output")]
    Output(#[from] io::Error),
    /// Object detection is enabled in configuration, but this binary was built without
    /// `--features detect-onnx`.
    #[error("object detection requires building with `--features detect-onnx`")]
    DetectionUnavailable,
    /// Local ONNX model loading or checksum verification failed.
    #[error("failed to load object detection model")]
    DetectionModel,
    /// MQTT client configuration failed.
    #[error("invalid MQTT configuration")]
    Mqtt(#[from] crate::detect::MqttError),
    /// MQTT TLS is enabled in configuration, but this binary was built without
    /// `--features mqtt-tls`.
    #[error("MQTT TLS requires building with `--features mqtt-tls`")]
    MqttTlsUnavailable,
    /// MQTT TLS configuration or CA certificate loading failed.
    #[error("failed to initialize MQTT TLS")]
    MqttTls,
    /// Detection lifecycle configuration failed.
    #[error("invalid detection lifecycle configuration")]
    Lifecycle(#[from] crate::detect::LifecycleError),
}

impl RunError {
    /// Static sanitized `snake_case` failure reason for structured logging.
    ///
    /// Never interpolates nested transport, I/O, configuration, or device strings.
    #[must_use]
    pub const fn reason(&self) -> &'static str {
        match self {
            Self::Config(_) => "config",
            Self::Supervisor(_) => "supervisor",
            Self::Pipeline(error) => error.reason(),
            Self::Rtsp(_) => "rtsp",
            Self::Http(_) => "http",
            Self::Model(_) => "model",
            Self::Auth(_) => "auth",
            Self::OnvifAuth(_) => "onvif_auth",
            Self::OnvifSetup(_) => "onvif_setup",
            Self::CameraStopped => "camera_stopped",
            Self::Worker => "worker",
            Self::Discovery => "discovery",
            Self::Output(_) => "output",
            Self::DetectionUnavailable => "detection_unavailable",
            Self::DetectionModel => "detection_model",
            Self::Mqtt(_) => "mqtt",
            Self::MqttTlsUnavailable => "mqtt_tls_unavailable",
            Self::MqttTls => "mqtt_tls",
            Self::Lifecycle(_) => "lifecycle",
        }
    }

    /// Preflight local object detection feature availability, model integrity, and ONNX loading
    /// via the same `build_detector` builder used at runtime startup.
    pub(crate) fn preflight_detection(cfg: &crate::config::DetectConfig) -> Result<(), Self> {
        build_detector(cfg).map(drop)
    }

    /// Preflight MQTT TLS feature availability, server name, and optional pinned CA bundle via
    /// the same `build_broker_connector` builder used at runtime startup.
    pub(crate) fn preflight_mqtt_tls(cfg: &crate::config::MqttConfig) -> Result<(), Self> {
        build_broker_connector(cfg).map(drop)
    }

    /// Preflight VideoToolbox hardware encoder build availability via the same encoder selection
    /// seam used at runtime startup.
    pub(crate) fn preflight_videotoolbox() -> Result<(), Self> {
        crate::media::preflight_videotoolbox()
            .map_err(|err| Self::Pipeline(PipelineError::Encode(err)))
    }
}

pub(crate) fn device_description(cfg: &Config) -> DeviceDescription {
    let [first, rest @ ..] = *cfg.endpoint_uuid.as_bytes();
    let hw_address = std::iter::once((first | 0x02) & 0xfe)
        .chain(rest)
        .take(6)
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join(":");
    DeviceDescription {
        manufacturer: "tethercam".into(),
        model: "USB camera bridge".into(),
        firmware_version: env!("CARGO_PKG_VERSION").into(),
        serial_number: cfg.endpoint_uuid.to_string(),
        hardware_id: "tethercam".into(),
        hostname: cfg.device_name.clone(),
        interface: NetworkInterface {
            name: cfg.interface.clone().unwrap_or_else(|| "default".into()),
            hw_address,
        },
    }
}

fn map_h264_profile(profile: crate::media::Profile) -> H264Profile {
    match profile {
        crate::media::Profile::Baseline => H264Profile::Baseline,
        crate::media::Profile::Main => H264Profile::Main,
    }
}

pub(crate) fn model_for_port(
    cfg: &Config, rtsp_port: u16, main_dims: (u32, u32), sub_dims: Option<(u32, u32)>,
    main_profile: crate::media::Profile, sub_profile: crate::media::Profile,
) -> Result<DeviceModel, RunError> {
    let profile =
        |token: &str, codec, (width, height): (u32, u32), frame_rate, bitrate: u32| StreamProfile {
            name: token.into(),
            token: token.into(),
            codec,
            width,
            height,
            frame_rate,
            bitrate_kbps: bitrate.div_ceil(1000),
            rtsp_path: format!("/live/{token}"),
        };
    let mut profiles = Vec::new();
    if cfg.streams.h264 {
        profiles.push(profile(
            "main",
            VideoCodec::H264(map_h264_profile(main_profile)),
            main_dims,
            cfg.streams.frame_rate,
            cfg.streams.bitrate,
        ));
    }
    if cfg.streams.mjpeg {
        profiles.push(profile(
            "mjpeg",
            VideoCodec::Jpeg,
            main_dims,
            cfg.streams.frame_rate,
            cfg.streams.bitrate,
        ));
    }
    if let Some(sub) = sub_dims {
        profiles.push(profile(
            "sub",
            VideoCodec::H264(map_h264_profile(sub_profile)),
            sub,
            cfg.streams.sub.frame_rate,
            cfg.streams.sub.bitrate,
        ));
    }
    Ok(DeviceModel::new(
        device_description(cfg),
        profiles,
        rtsp_port,
    )?)
}

#[cfg(test)]
pub(crate) fn model(
    cfg: &Config, main_dims: (u32, u32), sub_dims: Option<(u32, u32)>,
) -> Result<DeviceModel, RunError> {
    model_for_port(
        cfg,
        cfg.rtsp_port,
        main_dims,
        sub_dims,
        crate::media::Profile::Baseline,
        crate::media::Profile::Baseline,
    )
}

/// Serve the actual media/network pipeline over a Sony camera factory. `shutdown` is a request:
/// after it resolves, this future waits for all camera operations, `CloseSession`, RTSP
/// connections and the CPU/discovery workers. Never abort/drop this future to stop it.
/// `discovery: None` disables only multicast announcements, useful for isolated simulator runs.
///
/// # Errors
/// Returns a typed startup/media failure after the actor's cleanup has completed.
pub async fn serve<F: CameraFactory>(
    factory: F, cfg: &Config, discovery: Option<discovery::Config>,
    shutdown: impl Future<Output = ()>, out: &mut dyn Write,
) -> Result<F, RunError> {
    serve_source(SonySource::new(factory), cfg, discovery, shutdown, out)
        .await
        .map(SonySource::into_factory)
}

/// Serve the actual media/network pipeline over any [`CameraSource`]. `shutdown` is a request:
/// after it resolves, this future waits for all camera operations, session close, RTSP
/// connections and the CPU/discovery workers. Never abort/drop this future to stop it.
/// `discovery: None` disables only multicast announcements, useful for isolated simulator runs.
///
/// # Errors
/// Returns a typed startup/media failure after the actor's cleanup has completed.
pub async fn serve_source<S: CameraSource>(
    source: S, cfg: &Config, discovery: Option<discovery::Config>,
    shutdown: impl Future<Output = ()>, out: &mut dyn Write,
) -> Result<S, RunError> {
    serve_until(
        source,
        cfg,
        discovery,
        Box::pin(shutdown),
        out,
        Some(COUNTERS_INTERVAL),
    )
    .await
}

/// [`serve_source`] with a boxed `shutdown` and the counts line's period. `counters_every: None`
/// logs no periodic line, only the final one: a seam for tests that must not have the periodic
/// timer move a paused clock.
pub(crate) async fn serve_until<S: CameraSource>(
    source: S, cfg: &Config, discovery: Option<discovery::Config>, shutdown: Shutdown<'_>,
    out: &mut dyn Write, counters_every: Option<Duration>,
) -> Result<S, RunError> {
    serve_with_detector(source, cfg, discovery, shutdown, out, counters_every, None).await
}

/// Optional pre-bound sockets and shared WS-Discovery handle supplied by [`PreparedSlot`].
#[derive(Default)]
pub(crate) struct RuntimeAttachments {
    pub(crate) listeners: Option<(std::net::TcpListener, std::net::TcpListener)>,
    pub(crate) discovery_handle: Option<discovery::EndpointHandle>,
}

struct ServeOptions {
    discovery: Option<discovery::Config>,
    counters_every: Option<Duration>,
    injected_detector: Option<Box<dyn Detector>>,
    addresses: Option<AddressSender>,
    attachments: RuntimeAttachments,
}

/// [`serve_source`] accepting pre-bound `(rtsp, onvif)` listeners and an optional shared
/// WS-Discovery endpoint handle without changing the public `serve_source` signature.
pub(crate) async fn serve_source_attached<S: CameraSource>(
    source: S, cfg: &Config, discovery: Option<discovery::Config>, shutdown: Shutdown<'_>,
    out: &mut dyn Write, attachments: RuntimeAttachments,
) -> Result<S, RunError> {
    serve_with_options(
        source,
        cfg,
        shutdown,
        out,
        ServeOptions {
            discovery,
            counters_every: Some(COUNTERS_INTERVAL),
            injected_detector: None,
            addresses: None,
            attachments,
        },
    )
    .await
}

type PreparedEventStill = (
    tokio::sync::mpsc::Receiver<EventStillTrigger>,
    Duration,
    Option<MqttSink>,
);

struct PreparedDetection {
    samples_tx: tokio::sync::watch::Sender<Option<SampledFrame>>,
    idle_interval: Duration,
    event_still: Option<PreparedEventStill>,
    runtime: DetectionRuntime,
}

async fn prepare_detection(
    cfg: &Config, control: &Control, event_broker: Option<EventBroker>,
    injected_detector: Option<Box<dyn Detector>>,
) -> Result<Option<PreparedDetection>, RunError> {
    if !cfg.detect.enabled {
        return Ok(None);
    }
    let detector = if let Some(detector) = injected_detector {
        detector
    } else {
        let detect_cfg = cfg.detect.clone();
        finish_blocking(crate::spawn_blocking_in_span(move || build_detector(&detect_cfg)).await)?
    };
    let run_id_hex = format!("{:016x}", control.counters.run_id());
    let tracker = build_lifecycle_tracker(&cfg.detect, run_id_hex.clone())?;
    let (mqtt_sink, mqtt_runner) = if cfg.mqtt.enabled {
        let wire_cfg = build_mqtt_config(cfg, run_id_hex);
        let (sink, client) = MqttClient::new(wire_cfg)?;
        let connector = build_broker_connector(&cfg.mqtt)?;
        (Some(sink), Some((client, connector, MQTT_SHUTDOWN_DRAIN)))
    } else {
        (None, None)
    };
    let (still_triggers, event_still) = if cfg.detect.capture_still_on_event {
        if cfg.streams.capture_mode == CaptureMode::Still {
            tracing::info!(event = "event_still_skipped_still_stream_mode");
            (None, None)
        } else {
            let (tx, rx) = tokio::sync::mpsc::channel(1);
            let cooldown = Duration::from_secs(cfg.detect.still_cooldown_secs);
            (
                Some((tx, cooldown)),
                Some((rx, cooldown, mqtt_sink.clone())),
            )
        }
    } else {
        (None, None)
    };
    let (samples_tx, samples_rx) = tokio::sync::watch::channel(None);
    let sample_interval = Duration::from_millis(cfg.detect.sample_interval_ms);
    let idle_interval = if cfg.detect.capture_when_idle {
        sample_interval
    } else {
        Duration::ZERO
    };
    let worker = DetectionWorker::new(WorkerParts {
        detector,
        tracker,
        samples: samples_rx,
        stop: control.stop.subscribe(),
        sample_interval,
        clock: std::time::Instant::now,
        mqtt: mqtt_sink,
        events: event_broker,
        still_triggers,
        counters: Arc::clone(&control.counters),
    });
    Ok(Some(PreparedDetection {
        samples_tx,
        idle_interval,
        event_still,
        runtime: DetectionRuntime::new(worker, mqtt_runner),
    }))
}

pub(crate) async fn serve_with_detector<S: CameraSource>(
    source: S, cfg: &Config, discovery: Option<discovery::Config>, shutdown: Shutdown<'_>,
    out: &mut dyn Write, counters_every: Option<Duration>,
    injected_detector: Option<Box<dyn Detector>>,
) -> Result<S, RunError> {
    serve_with_options(
        source,
        cfg,
        shutdown,
        out,
        ServeOptions {
            discovery,
            counters_every,
            injected_detector,
            addresses: None,
            attachments: RuntimeAttachments::default(),
        },
    )
    .await
}

/// Run a source using OS-selected listeners and report their `(rtsp, onvif)` addresses once bound.
///
/// # Errors
/// Returns a typed startup or runtime error after cleanup.
#[cfg(feature = "test-support")]
pub async fn serve_source_ephemeral<S: CameraSource>(
    source: S, cfg: &Config, shutdown: impl Future<Output = ()>, out: &mut dyn Write,
    addresses: tokio::sync::oneshot::Sender<(SocketAddr, SocketAddr)>,
) -> Result<S, RunError> {
    serve_with_options(
        source,
        cfg,
        Box::pin(shutdown),
        out,
        ServeOptions {
            discovery: None,
            counters_every: Some(COUNTERS_INTERVAL),
            injected_detector: None,
            addresses: Some(addresses),
            attachments: RuntimeAttachments::default(),
        },
    )
    .await
}

type AddressSender = tokio::sync::oneshot::Sender<(SocketAddr, SocketAddr)>;

struct NetworkOptions {
    discovery: Option<discovery::Config>,
    addresses: Option<AddressSender>,
    attachments: RuntimeAttachments,
}

async fn serve_with_options<S: CameraSource>(
    source: S, cfg: &Config, mut shutdown: Shutdown<'_>, out: &mut dyn Write, options: ServeOptions,
) -> Result<S, RunError> {
    let ServeOptions {
        discovery,
        counters_every,
        injected_detector,
        addresses,
        attachments,
    } = options;
    let interval = Duration::from_secs(1)
        .checked_div(cfg.streams.frame_rate)
        .unwrap_or(Duration::ZERO);
    // Construct only bounded channels before validation; no source call or camera I/O occurs.
    let (actor, control) = Supervisor::from_source(source, interval)?;
    let mut actor = actor.with_still_snapshots(cfg.streams.full_resolution_snapshot);
    cfg.validate()?;
    if cfg.streams.capture_mode == CaptureMode::Still {
        actor = actor.with_still_stream(Duration::from_millis(cfg.streams.still_interval_ms));
    }
    let event_broker = cfg
        .events
        .enabled
        .then(|| EventBroker::new(Arc::new(crate::onvif::time::SystemClock)));
    let detection = if let Some(prepared) =
        prepare_detection(cfg, &control, event_broker.clone(), injected_detector).await?
    {
        actor = actor.with_sampling(prepared.samples_tx, prepared.idle_interval);
        if let Some((still_rx, cooldown, still_mqtt)) = prepared.event_still {
            actor = actor.with_event_still(still_rx, cooldown, still_mqtt);
        }
        Some(prepared.runtime)
    } else {
        None
    };
    tracing::info!(event = "waiting_camera");
    let network = async {
        let result = Box::pin(serve_network(
            cfg,
            &control,
            event_broker,
            detection,
            &mut shutdown,
            out,
            NetworkOptions {
                discovery,
                addresses,
                attachments,
            },
        ))
        .await;
        control.shutdown();
        result
    };
    // Neither sibling is abandoned when the other finishes. Only the actor owns camera I/O.
    let (source, result, ()) = tokio::join!(actor.run(), network, async {
        if let Some(period) = counters_every {
            report_counters(&control, period).await;
        }
    });
    log_counters(&control, "run_counters_final");
    result
        .inspect(|()| tracing::info!(event = "runtime_stopped"))
        .inspect_err(|error| tracing::error!(event = "runtime_failed", reason = error.reason()))
        .map(|()| source)
}

/// Period of the counts-only log line: 288 lines a day, enough to see a stall or a restart
/// loop afterwards without making the service log chatty.
const COUNTERS_INTERVAL: Duration = Duration::from_secs(300);

/// Log the run counters, the camera state and its battery/power. Counts only: no device
/// identity, address or payload. `n/a` marks a value the camera does not report.
fn log_counters(control: &Control, event: &'static str) {
    let status = control.status();
    let counts = control.counters();
    tracing::info!(
        event,
        camera = %status.state(),
        battery_percent = %status.battery_percent().map_or_else(|| "n/a".to_owned(), |percent| percent.to_string()),
        power = %status.power().unwrap_or("n/a"),
        uptime_secs = counts.uptime_secs,
        frames_fetched = counts.frames_fetched,
        frames_served = counts.frames_served,
        frames_dropped = counts.frames_dropped,
        reconnects = counts.reconnects,
        session_restarts = counts.session_restarts,
        connect_misses = counts.connect_misses,
        snapshots_served = counts.snapshots_served,
        snapshots_refused = counts.snapshots_refused,
        snapshots_fallback = counts.snapshots_fallback,
        samples_processed = counts.samples_processed,
        samples_skipped = counts.samples_skipped,
        inference_errors = counts.inference_errors,
        events_emitted = counts.events_emitted,
        events_dropped = counts.events_dropped,
        resolution_changes = counts.resolution_changes,
        event_stills_captured = counts.event_stills_captured,
        event_stills_skipped = counts.event_stills_skipped,
        event_stills_failed = counts.event_stills_failed,
        queue_drops = counts.queue_drops,
    );
}

/// Log the counters every `period` until a stop is requested. The first line is one `period`
/// after start, and the final line is the caller's, after the actor has finished.
async fn report_counters(control: &Control, period: Duration) {
    let mut stop = control.stop.subscribe();
    let mut ticker = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    while !control.stopping() {
        tokio::select! {
            biased;
            _ = stop.changed() => {},
            _ = ticker.tick() => log_counters(control, "run_counters"),
        }
    }
}

fn worker_result<T>(result: Result<T, tokio::task::JoinError>) -> Result<T, RunError> {
    result.map_err(|_| RunError::Worker)
}

fn finish_blocking<T>(
    result: Result<Result<T, RunError>, tokio::task::JoinError>,
) -> Result<T, RunError> {
    match result {
        Ok(outcome) => outcome,
        Err(_) => Err(RunError::Worker),
    }
}

async fn run_discovery(
    control: &Control,
    responder: Option<
        Responder<discovery::UdpTransport, discovery::SystemEntropy, discovery::SystemClock>,
    >,
) -> Result<(), RunError> {
    let Some(mut responder) = responder else {
        return Ok(());
    };
    let flag = Arc::new(AtomicBool::new(control.stopping()));
    let worker_flag = Arc::clone(&flag);
    let handle = crate::spawn_blocking_in_span(move || responder.run(&worker_flag));
    finish_discovery(control, handle, flag).await
}

async fn finish_discovery(
    control: &Control, mut handle: tokio::task::JoinHandle<Result<(), discovery::Error>>,
    flag: Arc<AtomicBool>,
) -> Result<(), RunError> {
    let mut stop = control.stop.subscribe();
    let result = if control.stopping() {
        flag.store(true, Ordering::SeqCst);
        handle.await
    } else {
        tokio::select! {
            result = &mut handle => { control.shutdown(); result },
            _ = stop.changed() => {
                flag.store(true, Ordering::SeqCst);
                handle.await
            },
        }
    };
    worker_result(result)?.map_err(|_| RunError::Discovery)
}

/// Wait for the first live-view frame, which defines the stream format. `None` means a stop was
/// requested first.
async fn first_frame(control: &Control) -> Result<Option<FramePayload>, RunError> {
    let mut frames = control.frames.clone();
    let mut stop = control.stop.subscribe();
    loop {
        if control.stopping() {
            return Ok(None);
        }
        if let Some(frame) = frames.borrow_and_update().clone() {
            return Ok(Some(frame.payload));
        }
        // Stop first: the actor drops the frame slot on its way out of a stop request, and a
        // closed slot during shutdown is not an error.
        tokio::select! {
            biased;
            _ = stop.changed() => {},
            changed = frames.changed() => changed.map_err(|_| RunError::CameraStopped)?,
        }
    }
}

pub(super) type Shutdown<'a> = Pin<Box<dyn Future<Output = ()> + 'a>>;
type DetectTask<'a> = Pin<Box<dyn Future<Output = Result<(), RunError>> + 'a>>;

#[cfg(test)]
#[derive(Clone, Copy)]
pub(crate) struct BoundPorts {
    pub(crate) rtsp: u16,
    pub(crate) onvif: u16,
}

// Scope ephemeral loopback binding to test fixtures without relaxing configuration validation.
#[cfg(test)]
tokio::task_local! {
    static EPHEMERAL_LISTENERS: tokio::sync::watch::Sender<Option<BoundPorts>>;
}

#[cfg(test)]
pub(crate) fn ephemeral_ports() -> (
    tokio::sync::watch::Sender<Option<BoundPorts>>,
    tokio::sync::watch::Receiver<Option<BoundPorts>>,
) {
    tokio::sync::watch::channel(None)
}

#[cfg(test)]
pub(crate) async fn with_ephemeral_listeners<F: Future>(
    tx: tokio::sync::watch::Sender<Option<BoundPorts>>, future: F,
) -> F::Output {
    EPHEMERAL_LISTENERS.scope(tx, future).await
}

#[cfg(test)]
fn resolve_test_ports(
    rtsp: &RtspServer<super::RuntimeSource>, http: &HttpServer, configured_rtsp: u16,
) -> u16 {
    let mut rtsp_port = configured_rtsp;
    let _ = EPHEMERAL_LISTENERS.try_with(|tx| {
        rtsp_port = rtsp.local_addr().unwrap().port();
        tx.send_replace(Some(BoundPorts {
            rtsp: rtsp_port,
            onvif: http.local_addr().port(),
        }));
    });
    rtsp_port
}

pub(crate) fn listener_address(address: std::net::IpAddr, port: u16) -> SocketAddr {
    #[cfg(test)]
    if EPHEMERAL_LISTENERS.try_with(|_| ()).is_ok() {
        return SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, 0));
    }
    SocketAddr::new(address, port)
}

/// Listeners bound before any camera exists, and the one-shot publishers that give them their
/// streams and model once the first frame defines the format.
struct Listeners {
    rtsp: RtspServer<super::RuntimeSource>,
    streams: StreamPublisher<super::RuntimeSource>,
    model: ModelPublisher,
    rtsp_port: u16,
}

struct BoundRuntime {
    listeners: Listeners,
    http: HttpServer,
    event_broker: Option<EventBroker>,
    detection: Option<DetectionRuntime>,
    report: Option<(AddressSender, Result<SocketAddr, crate::rtsp::ServerError>)>,
}

fn apply_ephemeral_addresses(
    cfg: &mut Config, rtsp_port: &mut u16,
    report: Option<(AddressSender, Result<SocketAddr, crate::rtsp::ServerError>)>,
    http_addr: SocketAddr,
) -> Result<(), RunError> {
    if let Some((addresses, rtsp)) = report {
        let rtsp = rtsp?;
        cfg.rtsp_port = rtsp.port();
        cfg.onvif_port = http_addr.port();
        *rtsp_port = rtsp.port();
        let _ = addresses.send((rtsp, http_addr));
    }
    Ok(())
}

async fn serve_network(
    cfg: &Config, control: &Control, event_broker: Option<EventBroker>,
    detection: Option<DetectionRuntime>, shutdown: &mut Shutdown<'_>, out: &mut dyn Write,
    options: NetworkOptions,
) -> Result<(), RunError> {
    let NetworkOptions {
        discovery: discovery_cfg,
        addresses,
        attachments,
    } = options;
    let mut bound_cfg = cfg.clone();
    if addresses.is_some() {
        bound_cfg.rtsp_port = 0;
        bound_cfg.onvif_port = 0;
    }
    let RuntimeAttachments {
        listeners: prebound,
        discovery_handle,
    } = attachments;
    let (listeners, http) =
        start_listeners_from(&bound_cfg, control, event_broker.clone(), prebound).await?;
    let report = addresses.map(|tx| (tx, listeners.rtsp.local_addr()));
    serve_bound(
        &mut bound_cfg,
        control,
        discovery_cfg,
        discovery_handle,
        shutdown,
        out,
        BoundRuntime {
            listeners,
            http,
            event_broker,
            detection,
            report,
        },
    )
    .await
}

async fn serve_bound(
    cfg: &mut Config, control: &Control, discovery_cfg: Option<discovery::Config>,
    discovery_handle: Option<discovery::EndpointHandle>, shutdown: &mut Shutdown<'_>,
    out: &mut dyn Write, runtime: BoundRuntime,
) -> Result<(), RunError> {
    let BoundRuntime {
        mut listeners,
        http,
        event_broker,
        detection,
        report,
    } = runtime;
    let http_addr = http.local_addr();
    let result = match apply_ephemeral_addresses(cfg, &mut listeners.rtsp_port, report, http_addr) {
        Ok(()) => {
            Box::pin(serve_started(
                cfg,
                control,
                discovery_cfg,
                discovery_handle,
                detection.map(|runtime| Box::pin(runtime.run()) as DetectTask<'_>),
                shutdown,
                out,
                listeners,
            ))
            .await
        }
        Err(error) => {
            drop(discovery_handle);
            Err(error)
        }
    };
    control.shutdown();
    // Wake every blocked ONVIF PullMessages long-poll before joining HTTP threads.
    if let Some(broker) = &event_broker {
        broker.shutdown();
    }
    // HTTP connections may be waiting for an actor snapshot. Join them off the executor so
    // the actor remains runnable through shutter release and CloseSession, even on an error.
    worker_result(crate::spawn_blocking_in_span(move || drop(http)).await).and(result)
}

/// The path of the primary RTSP mount.
fn primary_path(cfg: &Config) -> &'static str {
    if cfg.streams.h264 {
        "/live/main"
    } else {
        "/live/mjpeg"
    }
}

/// Bind RTSP and ONVIF HTTP now, with no stream or model. Their format comes from the first
/// frame, never a guess, so until then RTSP answers `503` to `DESCRIBE`/`SETUP`, the ONVIF
/// Device and Media services answer `503`, and only the status endpoint reports state. Binding
/// early also fails a busy port or bad address at startup instead of whenever a camera appears.
#[cfg(test)]
async fn start_listeners(
    cfg: &Config, control: &Control, event_broker: Option<EventBroker>,
) -> Result<(Listeners, HttpServer), RunError> {
    start_listeners_from(cfg, control, event_broker, None).await
}

async fn start_listeners_from(
    cfg: &Config, control: &Control, event_broker: Option<EventBroker>,
    prebound: Option<(std::net::TcpListener, std::net::TcpListener)>,
) -> Result<(Listeners, HttpServer), RunError> {
    let (rtsp_prebound, onvif_prebound) = match prebound {
        Some((rtsp, onvif)) => (Some(rtsp), Some(onvif)),
        None => (None, None),
    };
    let onvif_credentials = crate::onvif::auth::Credentials::new(
        cfg.credentials.username.expose(),
        cfg.credentials.password.expose(),
    )?;
    let credentials = crate::rtsp::digest::Credentials::new(
        cfg.credentials.username.expose(),
        cfg.credentials.password.expose(),
        "tethercam",
    )?;
    let rtsp_cfg = ServerConfig {
        mount_path: primary_path(cfg).into(),
        ..ServerConfig::default()
    };
    let (rtsp, streams) = match rtsp_prebound {
        Some(listener) => RtspServer::bind_pending_listener(listener, credentials, rtsp_cfg),
        None => {
            RtspServer::bind_pending(
                listener_address(cfg.rtsp_address, cfg.rtsp_port),
                credentials,
                rtsp_cfg,
            )
            .await
        }
    }?;
    let pending =
        OnvifService::pending(onvif_credentials, Arc::new(crate::onvif::time::SystemClock));
    let (http, model) = start_http(cfg, control, pending, event_broker, onvif_prebound)?;
    #[cfg(test)]
    let rtsp_port = resolve_test_ports(&rtsp, &http, cfg.rtsp_port);
    #[cfg(not(test))]
    let rtsp_port = cfg.rtsp_port;
    Ok((
        Listeners {
            rtsp,
            streams,
            model,
            rtsp_port,
        },
        http,
    ))
}

fn start_http(
    cfg: &Config, control: &Control,
    pending: Result<(OnvifService, ModelPublisher), crate::onvif::service::SetupError>,
    event_broker: Option<EventBroker>, prebound: Option<std::net::TcpListener>,
) -> Result<(HttpServer, ModelPublisher), RunError> {
    let (service, model) = pending?;
    let camera_control = Arc::new(control.camera_control());
    let mut service = service
        .with_snapshot_source(Arc::new(control.clone()))
        .with_status_source(Arc::new(control.clone()))
        .with_network_interface_source(Arc::new(crate::onvif::service::HostNetworkInterfaces))
        .with_ptz(Arc::clone(&camera_control) as Arc<dyn crate::onvif::ptz::PtzController>)
        .with_imaging(camera_control as Arc<dyn crate::onvif::imaging::ImagingController>);
    if let Some(broker) = event_broker {
        service = service.with_events(broker);
    }
    if let Some(store) = control.event_still_store() {
        service = service.with_event_snapshot_source(Arc::new(store));
    }
    let http = match prebound {
        Some(listener) => {
            HttpServer::start_listener(listener, Arc::new(service), HttpLimits::default())
        }
        None => HttpServer::start(
            listener_address(cfg.onvif_address, cfg.onvif_port),
            Arc::new(service),
            HttpLimits::default(),
        ),
    }?;
    Ok((http, model))
}

type DiscoveryResponder =
    Responder<discovery::UdpTransport, discovery::SystemEntropy, discovery::SystemClock>;

fn bind_discovery(
    discovery_cfg: Option<discovery::Config>,
) -> Result<Option<DiscoveryResponder>, RunError> {
    discovery_cfg
        .map(|cfg| {
            discovery::UdpTransport::bind(cfg.interfaces())
                .map(|mut transport| {
                    // Interfaces that failed to bind must not claim a subnet in the responder,
                    // and the responder's numbering must stay the sockets' numbering.
                    let usable = transport.usable().to_vec();
                    let cfg = cfg.serving(&mut transport, usable);
                    Responder::new(
                        cfg,
                        discovery::SystemEntropy::default(),
                        transport,
                        discovery::SystemClock,
                    )
                })
                .map_err(|_| RunError::Discovery)
        })
        .transpose()
}

async fn serve_started(
    cfg: &Config, control: &Control, discovery_cfg: Option<discovery::Config>,
    discovery_handle: Option<discovery::EndpointHandle>, detect: Option<DetectTask<'_>>,
    shutdown: &mut Shutdown<'_>, out: &mut dyn Write, listeners: Listeners,
) -> Result<(), RunError> {
    let Listeners {
        rtsp,
        streams,
        model,
        rtsp_port,
    } = listeners;
    // Bound now so a bad interface fails at startup, but announced only once there is a camera
    // to adopt: a device Protect lists before it can serve video would fail adoption.
    let discovery = bind_discovery(discovery_cfg)?;
    if cfg.streams.capture_mode == CaptureMode::Still {
        tracing::warn!(
            event = "still_stream_shutter_warning",
            still_interval_ms = cfg.streams.still_interval_ms,
            max_width = cfg.streams.still_stream_max_width,
            max_height = cfg.streams.still_stream_max_height,
            "streams.capture_mode = \"still\" active: Sony PTP cannot verify Silent Shooting / Electronic Shutter across camera bodies (including Sony A7 III / V200); enable Silent Shooting on the camera body to avoid mechanical shutter wear",
        );
        writeln!(
            out,
            "WARNING: streams.capture_mode = \"still\" is active (interval {} ms, max {}x{}). Sony PTP cannot verify Silent Shooting / Electronic Shutter on bodies such as Sony A7 III (V200); enable Silent Shooting on the camera body to avoid mechanical shutter wear.",
            cfg.streams.still_interval_ms,
            cfg.streams.still_stream_max_width,
            cfg.streams.still_stream_max_height,
        )?;
    }
    writeln!(
        out,
        "Listening for RTSP and ONVIF; waiting for a camera. Status: GET {}",
        crate::onvif::media::STATUS_PATH
    )?;
    out.flush()?;
    tracing::info!(event = "runtime_listening");
    let mut stop = control.stop.subscribe();
    let stop_signal = async {
        tokio::select! {
            () = &mut *shutdown => control.shutdown(),
            _ = stop.changed() => {},
        }
    };
    let mut rtsp_stop = control.stop.subscribe();
    let rtsp = rtsp.serve(async {
        if !*rtsp_stop.borrow() {
            let _ = rtsp_stop.changed().await;
        }
    });
    let live = async {
        let result = Box::pin(serve_live(
            cfg,
            control,
            out,
            (streams, model),
            rtsp_port,
            discovery,
            discovery_handle,
        ))
        .await;
        control.shutdown();
        result
    };
    let detect_task = async {
        let Some(detect) = detect else {
            return Ok(());
        };
        let result = detect.await;
        if result.is_err() {
            control.shutdown();
        }
        result
    };
    let ((), (), live, detect_res) = tokio::join!(stop_signal, rtsp, live, detect_task);
    live.and(detect_res)
}

struct LiveReconfigure {
    model_slot: ModelPublisher,
    description: DeviceModel,
    rtsp: crate::rtsp::StreamReconfigure<super::RuntimeSource>,
}

fn publish_live_streams(
    cfg: &Config, control: &Control, out: &mut dyn Write,
    publishers: (StreamPublisher<super::RuntimeSource>, ModelPublisher), rtsp_port: u16,
    pipeline: &Pipeline, sources: [Arc<super::RuntimeSource>; 3],
) -> Result<LiveReconfigure, RunError> {
    let (streams, model_slot) = publishers;
    let description = model_for_port(
        cfg,
        rtsp_port,
        (pipeline.width, pipeline.height),
        pipeline.sub_dims,
        pipeline.main_profile,
        pipeline.sub_profile,
    )?;
    let [main, jpeg, sub] = sources;
    let (primary, mut additional) = if cfg.streams.h264 {
        let additional = if cfg.streams.mjpeg {
            vec![("/live/mjpeg".into(), jpeg)]
        } else {
            Vec::new()
        };
        (main, additional)
    } else {
        (jpeg, Vec::new())
    };
    if cfg.streams.sub.enabled {
        additional.push(("/live/sub".into(), sub));
    }
    let rtsp = streams.reconfigure_handle();
    streams.publish(primary, additional)?;
    control.set_allowed_profiles(
        description
            .profiles()
            .iter()
            .map(|p| p.token.clone())
            .collect(),
    );
    model_slot.publish(description.clone());
    writeln!(
        out,
        "Serving authenticated RTSP and ONVIF; interrupt to stop."
    )?;
    out.flush()?;
    Ok(LiveReconfigure {
        model_slot,
        description,
        rtsp,
    })
}

/// Wait for the camera, publish the streams and model its first frame defines, start
/// discovery, and run the media pipeline until stopped.
async fn serve_live(
    cfg: &Config, control: &Control, out: &mut dyn Write,
    publishers: (StreamPublisher<super::RuntimeSource>, ModelPublisher), rtsp_port: u16,
    discovery: Option<DiscoveryResponder>, discovery_handle: Option<discovery::EndpointHandle>,
) -> Result<(), RunError> {
    let Some(first) = first_frame(control).await? else {
        return Ok(());
    };
    let (pipeline, sources) = Pipeline::prepare_async(
        first,
        PipelineSettings::from_streams(&cfg.streams),
        control.clone(),
    )
    .await?;
    let LiveReconfigure {
        model_slot,
        description,
        rtsp,
    } = match publish_live_streams(cfg, control, out, publishers, rtsp_port, &pipeline, sources) {
        Ok(reconfigure) => reconfigure,
        Err(error) => {
            pipeline.drop_processor_async().await;
            return Err(error);
        }
    };
    let pipeline = pipeline.with_reconfigure(move |width, height, sub_dims| {
        model_slot.publish(description.with_stream_dimensions((width, height), sub_dims));
        rtsp.reconfigure();
    });
    if let Some(handle) = &discovery_handle {
        handle.activate();
    }
    let encoder = pipeline.encoder_backend().unwrap_or("none");
    if let Some(sub_encoder) = pipeline.sub_encoder_backend() {
        tracing::info!(
            event = "runtime_ready",
            width = pipeline.width,
            height = pipeline.height,
            encoder,
            sub_encoder,
        );
    } else {
        tracing::info!(
            event = "runtime_ready",
            width = pipeline.width,
            height = pipeline.height,
            encoder,
        );
    }
    let media = async {
        let result = Box::pin(pipeline.run()).await;
        control.shutdown();
        result
    };
    let (media, discovery) = tokio::join!(media, run_discovery(control, discovery));
    drop(discovery_handle);
    media.map_err(RunError::from).and(discovery)
}
