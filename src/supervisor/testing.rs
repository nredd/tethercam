//! Shared synthetic camera factory for actor, CLI and pipeline tests.
//!
//! References:
//! - `docs/architecture.md`, CLI and supervisor contract

use std::collections::VecDeque;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
use tokio::sync::watch;
use tracing::Dispatch;
use tracing::subscriber::NoSubscriber;

use super::{
    CameraError, CameraFactory, CameraSession, CameraSource, OpenError, ProbeSummary, SessionBody,
    SourceCapabilities, StillObject,
};
use crate::media::{ColorRange, FramePayload};
use crate::onvif::imaging::{ImagingError, ImagingSettings};
use crate::transport::sim::{
    SimCamera,
    sony::{SonySimConfig, sony_camera},
};

/// Two process-lifetime dispatchers. `tracing-core` only consults every registered dispatcher
/// when callsite interest is computed while at least two exist; with exactly one, a callsite
/// first reached on a thread without a scoped default caches "never" and silences the scoped
/// capture of a concurrently running test. Keeping two alive makes capture independent of
/// test scheduling.
static ANCHORS: OnceLock<[Dispatch; 2]> = OnceLock::new();

/// Scoped capture of `tracing` output for one test, safe next to concurrently running tests.
pub(crate) struct LogCapture {
    file: tempfile::NamedTempFile,
    dispatch: Dispatch,
}

impl LogCapture {
    pub(crate) fn new() -> Self {
        Self::with_level(tracing::Level::INFO)
    }

    pub(crate) fn with_level(level: tracing::Level) -> Self {
        ANCHORS.get_or_init(|| {
            [
                Dispatch::new(NoSubscriber::default()),
                Dispatch::new(NoSubscriber::default()),
            ]
        });
        let file = tempfile::NamedTempFile::new().unwrap();
        let dispatch = Dispatch::new(
            tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_max_level(level)
                .with_writer(file.reopen().unwrap())
                .finish(),
        );
        Self { file, dispatch }
    }

    /// Dispatcher to install with `with_subscriber` or `tracing::dispatcher::with_default`.
    pub(crate) fn dispatch(&self) -> Dispatch {
        self.dispatch.clone()
    }

    /// Everything captured so far.
    pub(crate) fn text(&self) -> String {
        std::fs::read_to_string(self.file.path()).unwrap()
    }
}

pub(crate) fn jpeg(width: u16, height: u16) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = Encoder::new(&mut bytes, 80);
    encoder.set_sampling_factor(SamplingFactor::F_2_2);
    encoder
        .encode(
            &vec![127; usize::from(width) * usize::from(height) * 3],
            width,
            height,
            ColorType::Rgb,
        )
        .unwrap();
    bytes
}

pub(crate) fn camera() -> SimCamera {
    sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: jpeg(32, 32),
        still: jpeg(64, 64),
        ..SonySimConfig::default()
    })
}

pub(crate) struct Factory {
    pub(crate) steps: VecDeque<Result<Option<SimCamera>, OpenError>>,
    pub(crate) released: Arc<Mutex<Vec<SimCamera>>>,
    pub(crate) stop_on_connect: Option<watch::Sender<bool>>,
    pub(crate) pauses: Arc<Mutex<Vec<Duration>>>,
}

impl Factory {
    pub(crate) fn new(cameras: Vec<SimCamera>) -> Self {
        Self {
            steps: cameras.into_iter().map(|camera| Ok(Some(camera))).collect(),
            released: Arc::default(),
            stop_on_connect: None,
            pauses: Arc::default(),
        }
    }
}

impl CameraFactory for Factory {
    type Camera = SimCamera;
    type Session = crate::ptp::session::Session<Self::Camera>;

    fn session(
        &self, camera: Self::Camera, mut cfg: crate::ptp::session::SessionConfig,
        clock: fn() -> std::time::Instant,
    ) -> Self::Session {
        let _ = &mut cfg;
        Self::Session::new(camera, cfg).with_clock(clock)
    }
    fn recover(&self, session: Self::Session) -> Self::Camera {
        session.into_transport()
    }

    fn connect(&mut self) -> impl Future<Output = Result<Option<SimCamera>, OpenError>> + Send {
        if let Some(stop) = &self.stop_on_connect {
            stop.send_replace(true);
        }
        std::future::ready(self.steps.pop_front().unwrap_or(Ok(None)))
    }
    fn release(&mut self, camera: SimCamera) {
        self.released.lock().unwrap().push(camera);
    }
    fn pause(&self, delay: Duration) -> impl Future<Output = ()> + Send {
        self.pauses.lock().unwrap().push(delay);
        tokio::time::sleep(delay)
    }
}

pub(crate) fn yuyv_payload(width: u32, height: u32) -> FramePayload {
    let bytes = vec![128_u8; (width as usize) * (height as usize) * 2];
    FramePayload::yuyv(Arc::from(bytes), width, height, ColorRange::Limited).unwrap()
}

pub(crate) fn grey8_payload(width: u32, height: u32) -> FramePayload {
    let bytes = vec![180_u8; (width as usize) * (height as usize)];
    FramePayload::grey8(Arc::from(bytes), width, height, ColorRange::Full).unwrap()
}

/// Deterministic non-Sony fake camera handle for exercising [`CameraSource`], [`CameraSession`],
/// raw [`FramePayload`] streaming, `park_idle`, and `StillUnsupported` defaults.
pub(crate) struct FakeCamera {
    pub(crate) frames: VecDeque<Result<FramePayload, CameraError>>,
    pub(crate) last_frame: Option<FramePayload>,
    pub(crate) park_results: VecDeque<Result<(), CameraError>>,
    pub(crate) poll_results: VecDeque<Result<bool, CameraError>>,
    pub(crate) still_results: VecDeque<Result<StillObject, CameraError>>,
    pub(crate) still_capture: bool,
    pub(crate) protocol_label: &'static str,
    pub(crate) negotiated_format: Option<String>,
    pub(crate) open_error: Option<CameraError>,
    pub(crate) close_error: Option<CameraError>,
    pub(crate) control_error: Option<CameraError>,
    pub(crate) stop_on_next_frame: Option<watch::Sender<bool>>,
    pub(crate) park_calls: Arc<Mutex<usize>>,
    pub(crate) closed: Arc<Mutex<usize>>,
}

impl FakeCamera {
    pub(crate) fn new(frames: Vec<FramePayload>) -> Self {
        Self {
            frames: frames.into_iter().map(Ok).collect(),
            last_frame: None,
            park_results: VecDeque::new(),
            poll_results: VecDeque::new(),
            still_results: VecDeque::new(),
            still_capture: false,
            protocol_label: "V4L2",
            negotiated_format: Some("64x48 YUYV @ 30fps".into()),
            open_error: None,
            close_error: None,
            control_error: None,
            stop_on_next_frame: None,
            park_calls: Arc::default(),
            closed: Arc::default(),
        }
    }
}

pub(crate) struct FakeSession {
    camera: FakeCamera,
}

struct ParkFuture(Option<Result<(), CameraError>>);

impl Future for ParkFuture {
    type Output = Result<(), CameraError>;

    fn poll(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.0.take() {
            Some(result) => Poll::Ready(result),
            None => Poll::Pending,
        }
    }
}

impl CameraSession for FakeSession {
    fn capabilities(&self) -> SourceCapabilities {
        SourceCapabilities {
            live_view: true,
            still_capture: self.camera.still_capture,
            telemetry: false,
        }
    }

    fn next_frame(&mut self) -> impl Future<Output = Result<FramePayload, CameraError>> + Send {
        if let Some(stop) = self.camera.stop_on_next_frame.take() {
            stop.send_replace(true);
        }
        let next = if let Some(item) = self.camera.frames.pop_front() {
            if let Ok(payload) = &item {
                self.camera.last_frame = Some(payload.clone());
            }
            item
        } else {
            self.camera
                .last_frame
                .clone()
                .ok_or(CameraError::Disconnected)
        };
        std::future::ready(next)
    }

    fn park_idle(&mut self) -> impl Future<Output = Result<(), CameraError>> + Send {
        *self.camera.park_calls.lock().unwrap() += 1;
        ParkFuture(self.camera.park_results.pop_front())
    }

    fn capture_still(&mut self) -> impl Future<Output = Result<StillObject, CameraError>> + Send {
        std::future::ready(
            self.camera
                .still_results
                .pop_front()
                .unwrap_or(Err(CameraError::StillUnsupported)),
        )
    }

    fn poll_events(&mut self) -> impl Future<Output = Result<bool, CameraError>> + Send {
        std::future::ready(self.camera.poll_results.pop_front().unwrap_or(Ok(false)))
    }

    fn probe_summary(&self) -> ProbeSummary {
        ProbeSummary {
            protocol_label: self.camera.protocol_label,
            capabilities: self.capabilities(),
            battery: self.telemetry(),
            negotiated_format: self.camera.negotiated_format.clone(),
        }
    }

    fn imaging_settings(
        &mut self,
    ) -> impl Future<Output = Result<Result<ImagingSettings, ImagingError>, CameraError>> + Send
    {
        std::future::ready(match self.camera.control_error.take() {
            Some(err) => Err(err),
            None => Ok(Err(ImagingError::UnsupportedSetting {
                field: "ImagingSettings",
            })),
        })
    }
}

pub(crate) struct FakeSource {
    pub(crate) steps: VecDeque<Result<Option<FakeCamera>, OpenError>>,
    pub(crate) released: Arc<Mutex<Vec<FakeCamera>>>,
    pub(crate) pauses: Arc<Mutex<Vec<Duration>>>,
}

impl FakeSource {
    pub(crate) fn new(cameras: Vec<FakeCamera>) -> Self {
        Self {
            steps: cameras.into_iter().map(|camera| Ok(Some(camera))).collect(),
            released: Arc::default(),
            pauses: Arc::default(),
        }
    }
}

impl CameraSource for FakeSource {
    type Camera = FakeCamera;
    type Session = FakeSession;

    fn connect(&mut self) -> impl Future<Output = Result<Option<Self::Camera>, OpenError>> + Send {
        std::future::ready(self.steps.pop_front().unwrap_or(Ok(None)))
    }

    async fn run_session<R: Send, B: SessionBody<Self::Session, R>>(
        &mut self, mut camera: Self::Camera, _clock: fn() -> Instant, body: B,
    ) -> (Self::Camera, Result<R, CameraError>) {
        if let Some(error) = camera.open_error.take() {
            return (camera, Err(error));
        }
        let mut session = FakeSession { camera };
        let result = body.run(&mut session).await;
        let mut camera = session.camera;
        *camera.closed.lock().unwrap() += 1;
        let close_err = camera.close_error.take();
        let outcome = match result {
            Ok(value) => match close_err {
                Some(err) => Err(err),
                None => Ok(value),
            },
            Err(err) => Err(err),
        };
        (camera, outcome)
    }

    fn release(&mut self, camera: Self::Camera) -> impl Future<Output = ()> + Send {
        self.released.lock().unwrap().push(camera);
        std::future::ready(())
    }

    fn pause(&self, delay: Duration) -> impl Future<Output = ()> + Send {
        self.pauses.lock().unwrap().push(delay);
        tokio::time::sleep(delay)
    }
}

pub(crate) type PublishedRecords = Arc<Mutex<Vec<(String, bool, String)>>>;

/// Minimal loopback MQTT 3.1.1 broker capturing published `(topic, retain, payload)` tuples and
/// whether a clean `DISCONNECT` packet was received.
pub(crate) struct RecordedBroker {
    pub(crate) addr: SocketAddr,
    pub(crate) publishes: PublishedRecords,
    pub(crate) disconnected: Arc<AtomicBool>,
    pub(crate) task: tokio::task::JoinHandle<()>,
}

pub(crate) trait MockMqttStream:
    tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send
{
}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> MockMqttStream for T {}

pub(crate) async fn serve_mock_mqtt_stream(
    sock: &mut dyn MockMqttStream, publishes: &PublishedRecords, disconnected: &Arc<AtomicBool>,
    clean_eof: Option<&Arc<AtomicBool>>,
) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut buf = Vec::new();
    let mut tmp = [0_u8; 4096];
    loop {
        let n = sock.read(&mut tmp).await.unwrap();
        buf.extend_from_slice(&tmp[..n]);
        while let Some((header, body, consumed)) = decode_client_packet(&buf) {
            let ptype = header >> 4;
            if ptype == 1 {
                // CONNECT -> CONNACK accepted
                let _ = sock.write_all(&[0x20, 0x02, 0x00, 0x00]).await;
                let _ = sock.flush().await;
            } else if ptype == 3 {
                // PUBLISH
                let retain = (header & 1) != 0;
                let qos = (header >> 1) & 3;
                let topic_len = usize::from(u16::from_be_bytes([body[0], body[1]]));
                let topic = std::str::from_utf8(&body[2..2 + topic_len])
                    .unwrap()
                    .to_owned();
                let mut idx = 2 + topic_len;
                if qos == 1 {
                    let pid_hi = body[idx];
                    let pid_lo = body[idx + 1];
                    idx += 2;
                    let _ = sock.write_all(&[0x40, 0x02, pid_hi, pid_lo]).await;
                    let _ = sock.flush().await;
                }
                let payload = String::from_utf8_lossy(&body[idx..]).into_owned();
                publishes.lock().unwrap().push((topic, retain, payload));
            } else {
                assert_eq!(ptype, 14);
                disconnected.store(true, Ordering::SeqCst);
                buf.drain(..consumed);
                if let Some(eof_flag) = clean_eof {
                    // Wait for TLS close_notify (clean EOF = Ok(0) on rustls server stream).
                    let eof = sock.read(&mut tmp).await.unwrap();
                    eof_flag.store(eof == 0, Ordering::SeqCst);
                }
                return;
            }
            buf.drain(..consumed);
        }
    }
}

pub(crate) async fn start_mock_mqtt_broker() -> RecordedBroker {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let publishes = Arc::new(Mutex::new(Vec::new()));
    let disconnected = Arc::new(AtomicBool::new(false));
    let p_clone = Arc::clone(&publishes);
    let d_clone = Arc::clone(&disconnected);
    let task = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        serve_mock_mqtt_stream(&mut sock, &p_clone, &d_clone, None).await;
    });
    RecordedBroker {
        addr,
        publishes,
        disconnected,
        task,
    }
}

fn decode_client_packet(buf: &[u8]) -> Option<(u8, Vec<u8>, usize)> {
    let &header = buf.first()?;
    let (rem, var_len) = crate::detect::mqtt::decode_remaining_len(&buf[1..]).unwrap();
    let total = 1 + var_len + rem;
    Some((header, buf[1 + var_len..total].to_vec(), total))
}

#[cfg(test)]
mod tests {
    use super::LogCapture;

    fn emit() {
        tracing::info!(event = "capture_probe");
    }

    /// A callsite first reached on a thread with no scoped dispatcher must still be captured.
    /// Run alone (e.g. under nextest) this is red without the process-lifetime anchors.
    #[test]
    fn capture_survives_a_callsite_first_registered_on_another_thread() {
        let logs = LogCapture::new();
        std::thread::spawn(emit).join().unwrap();
        tracing::dispatcher::with_default(&logs.dispatch(), emit);
        assert_eq!(logs.text().matches("capture_probe").count(), 1);
    }
}
