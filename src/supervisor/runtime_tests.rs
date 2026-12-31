//! Startup, failure propagation and discovery worker lifecycle over synthetic inputs.
//!
//! References:
//! - `docs/architecture.md`, CLI and supervisor contract

#[tokio::test]
async fn shutdown_arriving_at_ready_output_stops_before_the_first_rtsp_poll() {
    let logs = LogCapture::new();
    let cfg = cfg();
    let (ready, ready_rx) = oneshot::channel();
    let mut out = Ready(Some(ready));
    let (tx, ports) = ephemeral_ports();
    Box::pin(with_ephemeral_listeners(
        tx,
        serve(
            Factory::new(vec![camera()]),
            &cfg,
            None,
            async {
                ready_rx.await.unwrap();
            },
            &mut out,
        )
        .with_subscriber(logs.dispatch()),
    ))
    .await
    .unwrap();
    let ports = ports.borrow().unwrap();
    let logs = logs.text();
    assert!(logs.contains("waiting_camera"));
    assert!(logs.contains("runtime_listening"));
    assert!(logs.contains("runtime_ready"));
    assert!(logs.contains("encoder=\"software\""), "{logs}");
    assert!(!logs.contains("sub_encoder"), "{logs}");
    assert_eq!(logs.matches("runtime_stopped").count(), 1);
    assert!(!logs.contains("runtime_failed"));
    // One final counts line, after the actor finished, and none from the five-minute reporter.
    assert_eq!(logs.matches("event=\"run_counters_final\"").count(), 1);
    assert_eq!(logs.matches("event=\"run_counters\"").count(), 0);
    assert!(logs.contains("camera=stopped"));
    assert!(!logs.contains(cfg.credentials.username.expose()));
    assert!(!logs.contains(cfg.credentials.password.expose()));
    // The ready notification is one-shot, but subsequent diagnostic writes remain valid.
    out.write_all(b"secondary diagnostic").unwrap();
    assert!(std::net::TcpListener::bind((cfg.rtsp_address, ports.rtsp)).is_ok());
    assert!(std::net::TcpListener::bind((cfg.onvif_address, ports.onvif)).is_ok());
}

/// Shared operator output sink that counts `"Serving"` lines and signals once `remaining`
/// slots have reached the serving state.
struct ServingCountdown {
    remaining: usize,
    ready: Option<oneshot::Sender<()>>,
    written: Vec<u8>,
}

impl ServingCountdown {
    fn new(slots: usize) -> (Self, oneshot::Receiver<()>) {
        let (tx, rx) = oneshot::channel();
        (
            Self {
                remaining: slots,
                ready: Some(tx),
                written: Vec::new(),
            },
            rx,
        )
    }
}

impl Write for ServingCountdown {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.written.extend_from_slice(bytes);
        if bytes.starts_with(b"Serving") {
            self.remaining = self.remaining.saturating_sub(1);
            if self.remaining == 0
                && let Some(tx) = self.ready.take()
            {
                let _ = tx.send(());
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn v4l2_slot_fixture(
    width: u16, height: u16,
) -> (
    Config,
    crate::supervisor::V4l2Source<crate::transport::v4l2::SimV4l2Bus>,
) {
    let mut slot_cfg = cfg();
    slot_cfg.camera_backend = crate::config::CameraBackend::V4l2;
    slot_cfg.camera.pixel_format = crate::config::V4l2PixelFormat::Mjpeg;
    let bus = crate::transport::v4l2::SimV4l2Bus::brio_4k_usb2();
    bus.set_mjpeg_payload(
        &jpeg(width, height).into(),
        (u32::from(width), u32::from(height)),
    );
    let source = crate::supervisor::V4l2Source::from_config(bus, &slot_cfg);
    (slot_cfg, source)
}

pub(crate) async fn verify_distinct_slot_dims(
    cfg: &Config, rtsp_width: u32, rtsp_height: u32, snap_width: u32, snap_height: u32,
) -> String {
    let (code, info) = http_digest_request(
        cfg,
        "POST",
        "/onvif/device_service",
        &soap_body(
            r#"xmlns:tds="http://www.onvif.org/ver10/device/wsdl""#,
            "<tds:GetDeviceInformation/>",
        ),
    )
    .await;
    assert_eq!(code, 200, "{info}");
    assert!(
        info.contains(&format!(
            "<tds:SerialNumber>{}</tds:SerialNumber>",
            cfg.endpoint_uuid
        )),
        "{info}"
    );
    let rtsp_client = verify_profile_and_h264(cfg, rtsp_width, rtsp_height).await;
    drop(rtsp_client);
    let (snap_code, snap_bytes) = http_digest_bytes(cfg, "GET", "/onvif/snapshot/main", "").await;
    assert_eq!(snap_code, 200);
    assert_eq!(
        crate::media::JpegDecoder::dimensions(&snap_bytes),
        Ok((snap_width, snap_height))
    );
    let status = get_status_json(cfg).await;
    assert_eq!(status["camera"], "ready");
    assert!(
        status["frames_served"].as_u64().unwrap_or(0) >= 1,
        "{status}"
    );
    assert!(
        status["snapshots_served"].as_u64().unwrap_or(0) >= 1,
        "{status}"
    );
    status["run_id"].as_str().unwrap().to_owned()
}

pub(crate) async fn verify_distinct_slot(cfg: &Config, width: u32, height: u32) -> String {
    verify_distinct_slot_dims(cfg, width, height, width, height).await
}

#[tokio::test]
async fn coordinator_keeps_two_cameras_alive_after_a_peer_fails_and_joins_on_shutdown() {
    use crate::supervisor::coordinator::{PreparedSlot, SlotFailure, coordinate_slots};

    let logs = LogCapture::new();
    let cfgs = [cfg(), cfg(), cfg()];
    let bad_cam = sony_camera(SonySimConfig {
        warmup_reads: 0,
        ..SonySimConfig::default()
    });
    let factories = [
        Factory::new(vec![bad_cam]),
        Factory::new(vec![camera()]),
        Factory::new(vec![camera()]),
    ];
    let releases: Vec<_> = factories
        .iter()
        .map(|factory| Arc::clone(&factory.released))
        .collect();
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let (mut out, ready_rx) = ServingCountdown::new(2);
    let mut peer_ports = Vec::new();
    let mut slots = Vec::new();
    for (index, factory) in factories.into_iter().enumerate() {
        let (ports, bound) = ephemeral_ports();
        if index != 0 {
            peer_ports.push((index, bound));
        }
        slots.push(
            PreparedSlot::new(
                format!("cam-{index}"),
                SonySource::new(factory),
                &cfgs[index],
                None,
            )
            .with_ephemeral_listeners(ports),
        );
    }
    let process = coordinate_slots(
        slots,
        Box::pin(async {
            let _ = shutdown_rx.await;
        }),
        &mut out,
    )
    .with_subscriber(logs.dispatch());
    let clients = async {
        ready_rx.await.unwrap();
        for (index, ports) in &peer_ports {
            let resolved = bound_cfg(&cfgs[*index], ports);
            verify_distinct_slot(&resolved, 32, 32).await;
        }
        assert!(
            releases
                .iter()
                .skip(1)
                .all(|cameras| cameras.lock().unwrap().is_empty())
        );
        shutdown_tx.send(()).unwrap();
    };
    let (outcomes, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(process, clients)
    })
    .await
    .unwrap();
    assert_eq!(outcomes.len(), 3);
    assert_eq!(outcomes[0].slot_id(), "cam-0");
    assert_eq!(outcomes[0].status(), Err(SlotFailure::Media));
    assert_eq!(outcomes[1].slot_id(), "cam-1");
    assert_eq!(outcomes[1].status(), Ok(()));
    assert_eq!(outcomes[2].slot_id(), "cam-2");
    assert_eq!(outcomes[2].status(), Ok(()));
    for cameras in releases {
        let cameras = cameras.lock().unwrap();
        assert_eq!(cameras.len(), 1);
        assert_eq!(
            cameras[0].commands().last().unwrap().code,
            crate::ptp::session::code::CLOSE_SESSION
        );
    }
    let logs = logs.text();
    assert!(logs.contains("event=\"slot_failed\""), "{logs}");
    assert!(logs.contains("slot=\"cam-0\""), "{logs}");
    assert!(logs.contains("category=\"media\""), "{logs}");
    assert!(logs.contains("reason=\"pipeline_jpeg\""), "{logs}");
    assert_eq!(logs.matches("event=\"slot_stopped\"").count(), 2, "{logs}");
    assert!(!logs.contains(cfgs[0].credentials.password.expose()));
}

#[tokio::test]
async fn coordinator_serves_three_heterogeneous_distinct_cameras_and_joins_cleanly() {
    use crate::supervisor::coordinator::{PreparedSlot, coordinate_slots};
    use crate::supervisor::testing::{FakeCamera, FakeSource, yuyv_payload};

    let sony_cfg = cfg();
    let sony_factory = Factory::new(vec![sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: jpeg(64, 48),
        ..SonySimConfig::default()
    })]);
    let sony_released = Arc::clone(&sony_factory.released);

    let (v4l2_cfg, v4l2_source) = v4l2_slot_fixture(96, 64);

    let fake_cfg = cfg();
    let fake_source = FakeSource::new(vec![FakeCamera::new(vec![yuyv_payload(128, 96)])]);
    let fake_released = Arc::clone(&fake_source.released);

    let (ports_0, bound_0) = ephemeral_ports();
    let (ports_1, bound_1) = ephemeral_ports();
    let (ports_2, bound_2) = ephemeral_ports();
    let slots = vec![
        PreparedSlot::new("sony-alpha", SonySource::new(sony_factory), &sony_cfg, None)
            .with_ephemeral_listeners(ports_0),
        PreparedSlot::new("uvc-webcam", v4l2_source, &v4l2_cfg, None)
            .with_ephemeral_listeners(ports_1),
        PreparedSlot::new("raw-yuyv", fake_source, &fake_cfg, None)
            .with_ephemeral_listeners(ports_2),
    ];

    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let (mut out, ready_rx) = ServingCountdown::new(3);
    let process = coordinate_slots(
        slots,
        Box::pin(async {
            let _ = shutdown_rx.await;
        }),
        &mut out,
    );
    let clients = async {
        ready_rx.await.unwrap();
        let resolved_0 = bound_cfg(&sony_cfg, &bound_0);
        let resolved_1 = bound_cfg(&v4l2_cfg, &bound_1);
        let resolved_2 = bound_cfg(&fake_cfg, &bound_2);
        let run_0 = verify_distinct_slot(&resolved_0, 64, 48).await;
        let run_1 = verify_distinct_slot(&resolved_1, 96, 64).await;
        let run_2 = verify_distinct_slot(&resolved_2, 128, 96).await;
        assert_ne!(run_0, run_1);
        assert_ne!(run_1, run_2);
        assert_ne!(run_0, run_2);
        shutdown_tx.send(()).unwrap();
    };
    let (outcomes, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(process, clients)
    })
    .await
    .unwrap();
    assert_eq!(outcomes.len(), 3);
    assert_eq!(
        String::from_utf8_lossy(&out.written)
            .matches("Serving authenticated RTSP and ONVIF")
            .count(),
        3
    );
    for (outcome, expected_id) in outcomes
        .iter()
        .zip(["sony-alpha", "uvc-webcam", "raw-yuyv"])
    {
        assert_eq!(outcome.slot_id(), expected_id);
        assert_eq!(outcome.status(), Ok(()));
    }
    let sony_cams = sony_released.lock().unwrap();
    assert_eq!(sony_cams.len(), 1);
    assert_eq!(
        sony_cams[0].commands().last().unwrap().code,
        crate::ptp::session::code::CLOSE_SESSION
    );
    assert_eq!(fake_released.lock().unwrap().len(), 1);
    for (slot_cfg, bound) in [
        (&sony_cfg, &bound_0),
        (&v4l2_cfg, &bound_1),
        (&fake_cfg, &bound_2),
    ] {
        let ports = bound.borrow().unwrap();
        assert!(std::net::TcpListener::bind((slot_cfg.rtsp_address, ports.rtsp)).is_ok());
        assert!(std::net::TcpListener::bind((slot_cfg.onvif_address, ports.onvif)).is_ok());
    }
}

#[tokio::test]
async fn coordinator_isolates_startup_failure_and_cleans_up_all_slots() {
    use crate::supervisor::coordinator::{PreparedSlot, SlotFailure, coordinate_slots};

    let logs = LogCapture::new();
    let occupied = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).unwrap();
    let mut conflict_cfg = cfg();
    conflict_cfg.rtsp_port = occupied.local_addr().unwrap().port();
    conflict_cfg.onvif_port = (conflict_cfg.rtsp_port % (u16::MAX - 1)) + 1;

    let sony_cfg = cfg();
    let sony_factory = Factory::new(vec![sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: jpeg(64, 48),
        ..SonySimConfig::default()
    })]);
    let sony_released = Arc::clone(&sony_factory.released);
    let (v4l2_cfg, v4l2_source) = v4l2_slot_fixture(96, 64);

    let (ports_1, bound_1) = ephemeral_ports();
    let (ports_2, bound_2) = ephemeral_ports();
    let slots = vec![
        PreparedSlot::new(
            "port-conflict",
            SonySource::new(Factory::new(Vec::new())),
            &conflict_cfg,
            None,
        ),
        PreparedSlot::new("sony-peer", SonySource::new(sony_factory), &sony_cfg, None)
            .with_ephemeral_listeners(ports_1),
        PreparedSlot::new("v4l2-peer", v4l2_source, &v4l2_cfg, None)
            .with_ephemeral_listeners(ports_2),
    ];

    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let (mut out, ready_rx) = ServingCountdown::new(2);
    let process = coordinate_slots(
        slots,
        Box::pin(async {
            let _ = shutdown_rx.await;
        }),
        &mut out,
    )
    .with_subscriber(logs.dispatch());
    let clients = async {
        ready_rx.await.unwrap();
        verify_distinct_slot(&bound_cfg(&sony_cfg, &bound_1), 64, 48).await;
        verify_distinct_slot(&bound_cfg(&v4l2_cfg, &bound_2), 96, 64).await;
        shutdown_tx.send(()).unwrap();
    };
    let (outcomes, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(process, clients)
    })
    .await
    .unwrap();
    drop(occupied);
    assert_eq!(outcomes.len(), 3);
    assert_eq!(outcomes[0].slot_id(), "port-conflict");
    assert_eq!(outcomes[0].status(), Err(SlotFailure::Network));
    assert_eq!(outcomes[1].slot_id(), "sony-peer");
    assert_eq!(outcomes[1].status(), Ok(()));
    assert_eq!(outcomes[2].slot_id(), "v4l2-peer");
    assert_eq!(outcomes[2].status(), Ok(()));
    let sony_cams = sony_released.lock().unwrap();
    assert_eq!(sony_cams.len(), 1);
    assert_eq!(
        sony_cams[0].commands().last().unwrap().code,
        crate::ptp::session::code::CLOSE_SESSION
    );
    let logs = logs.text();
    assert!(logs.contains("event=\"slot_failed\""), "{logs}");
    assert!(logs.contains("slot=\"port-conflict\""), "{logs}");
    assert!(logs.contains("category=\"network\""), "{logs}");
    assert!(logs.contains("reason=\"rtsp\""), "{logs}");
    assert!(!logs.contains(sony_cfg.credentials.password.expose()));
}

#[tokio::test]
async fn coordinator_exits_without_shutdown_when_all_slots_fail_startup() {
    use crate::supervisor::coordinator::{PreparedSlot, SlotFailure, coordinate_slots};

    let mut bad_cfgs = [cfg(), cfg(), cfg()];
    for bad in &mut bad_cfgs {
        bad.rtsp_port = 0;
    }
    let slots: Vec<_> = bad_cfgs
        .iter()
        .enumerate()
        .map(|(index, slot_cfg)| {
            PreparedSlot::new(
                format!("bad-{index}"),
                SonySource::new(Factory::new(Vec::new())),
                slot_cfg,
                None,
            )
        })
        .collect();
    let mut out = Vec::new();
    let outcomes = tokio::time::timeout(
        Duration::from_secs(10),
        coordinate_slots(slots, Box::pin(std::future::pending()), &mut out),
    )
    .await
    .unwrap();
    assert_eq!(outcomes.len(), 3);
    for (index, outcome) in outcomes.iter().enumerate() {
        assert_eq!(outcome.slot_id(), format!("bad-{index}"));
        assert_eq!(outcome.status(), Err(SlotFailure::Config));
    }
    assert_eq!(out, [] as [u8; 0]);
}

use crate::ptp::session::SessionConfig;

fn actor_control() -> (Supervisor<SonySource<Factory>>, Control) {
    Supervisor::new(
        Factory::new(vec![camera()]),
        crate::sony::SonyConfig::default(),
        SessionConfig::default(),
        Duration::from_millis(10),
    )
    .unwrap()
}

#[tokio::test(start_paused = true)]
async fn counters_are_logged_on_a_fixed_period_until_stop() {
    let logs = LogCapture::new();
    let (_actor, control) = actor_control();
    let work = async {
        tokio::time::sleep(Duration::from_secs(650)).await;
        control.shutdown();
    };
    async { tokio::join!(report_counters(&control, COUNTERS_INTERVAL), work) }
        .with_subscriber(logs.dispatch())
        .await;
    let logs = logs.text();
    // The first line is one period after start, not at start: 300 s and 600 s, not 650 s.
    assert_eq!(logs.matches("event=\"run_counters\"").count(), 2);
    assert!(logs.contains("camera=waiting"));
    assert!(logs.contains("battery_percent=n/a power=n/a"));
    assert!(logs.contains("uptime_secs="));
    assert!(logs.contains("frames_fetched=0 frames_served=0 frames_dropped=0"));
    assert!(logs.contains("reconnects=0 session_restarts=0 connect_misses=0"));
    assert!(logs.contains("snapshots_served=0 snapshots_refused=0 snapshots_fallback=0"));
    assert!(logs.contains("resolution_changes=0"));
    assert!(logs.contains(
        "event_stills_captured=0 event_stills_skipped=0 event_stills_failed=0 queue_drops=0"
    ));
    assert_eq!(COUNTERS_INTERVAL, Duration::from_secs(300));

    // Already stopped: no wait for a period, no line.
    let quiet = LogCapture::new();
    let (_actor, control) = actor_control();
    control.shutdown();
    report_counters(&control, COUNTERS_INTERVAL)
        .with_subscriber(quiet.dispatch())
        .await;
    assert_eq!(quiet.text(), "");
}

#[tokio::test(start_paused = true)]
async fn the_counts_line_reports_battery_and_power_without_identity() {
    let logs = LogCapture::new();
    let (actor, control) = actor_control();
    let work = async {
        // Ready at once, and past the first telemetry refresh, which reads a settled battery.
        tokio::time::sleep(Duration::from_secs(6)).await;
        log_counters(&control, "run_counters");
        control.shutdown();
    };
    let _ = tokio::join!(Box::pin(actor.run()), work.with_subscriber(logs.dispatch()));
    let logs = logs.text();
    assert!(logs.contains("camera=ready"), "{logs}");
    assert!(!logs.contains("battery_percent=n/a"), "{logs}");
    assert!(!logs.contains("power=n/a"), "{logs}");
    assert!(logs.contains("frames_fetched=1"), "{logs}");
}

#[tokio::test]
async fn malformed_live_frame_through_ptp_stops_networks_and_closes_the_camera() {
    use crate::transport::sim::sony::Defect;
    use tokio::io::AsyncReadExt;
    let cfg = cfg();
    let camera = sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: jpeg(32, 32),
        defect: Defect::BadLiveViewAfterFirst,
        ..SonySimConfig::default()
    });
    let factory = Factory::new(vec![camera]);
    let released = Arc::clone(&factory.released);
    let (ready, ready_rx) = oneshot::channel();
    let mut out = Ready(Some(ready));
    let (tx, ports) = ephemeral_ports();
    let (result, ()) = with_ephemeral_listeners(tx, async {
        let server = Box::pin(serve(factory, &cfg, None, std::future::pending(), &mut out));
        tokio::join!(server, async {
            ready_rx.await.unwrap();
            let cfg = bound_cfg(&cfg, &ports);
            let address = SocketAddr::new(cfg.rtsp_address, cfg.rtsp_port);
            let uri = format!("rtsp://{address}/live/main");
            let mut consumer = client::Client::open(address).await.unwrap();
            consumer.authenticate(&uri).await.unwrap();
            consumer.play(&uri).await.unwrap();
            let mut tail = Vec::new();
            tokio::time::timeout(
                Duration::from_secs(5),
                consumer.socket.read_to_end(&mut tail),
            )
            .await
            .unwrap()
            .unwrap();
        })
    })
    .await;
    assert!(result.is_err());
    let cameras = released.lock().unwrap();
    assert_eq!(cameras.len(), 1);
    assert_eq!(cameras[0].reset_count(), 0);
    assert_eq!(
        cameras[0].commands().last().unwrap().code,
        crate::ptp::session::code::CLOSE_SESSION
    );
}

/// Fails the write, or the flush after it, of the line starting with `line`.
struct LineFailure {
    line: &'static [u8],
    on_flush: bool,
    hit: bool,
}
impl LineFailure {
    fn new(line: &'static str, on_flush: bool) -> Self {
        Self {
            line: line.as_bytes(),
            on_flush,
            hit: false,
        }
    }
}
impl Write for LineFailure {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        // `writeln!` with arguments arrives in pieces; only the first starts with the line.
        self.hit |= bytes.starts_with(self.line);
        if self.hit && !self.on_flush {
            return Err(io::Error::other("synthetic write failure"));
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        if self.hit {
            return Err(io::Error::other("synthetic flush failure"));
        }
        Ok(())
    }
}

#[tokio::test]
async fn ready_output_flush_failure_closes_started_listeners_and_session() {
    let logs = LogCapture::new();
    let cfg = cfg();
    let factory = Factory::new(vec![camera()]);
    let released = Arc::clone(&factory.released);
    let (tx, ports) = ephemeral_ports();
    assert!(
        Box::pin(with_ephemeral_listeners(
            tx,
            serve(
                factory,
                &cfg,
                None,
                std::future::pending(),
                &mut LineFailure::new("Serving", true)
            )
            .with_subscriber(logs.dispatch())
        ))
        .await
        .is_err()
    );
    let ports = ports.borrow().unwrap();
    let logs = logs.text();
    assert_eq!(logs.matches("runtime_failed").count(), 1);
    assert!(logs.contains("reason=\"output\""), "{logs}");
    assert!(!logs.contains("runtime_stopped"));
    assert!(!logs.contains("synthetic flush failure"));
    assert!(!logs.contains(&format!("{:?}", jpeg(32, 32))));
    assert!(!logs.contains(cfg.credentials.username.expose()));
    assert!(!logs.contains(cfg.credentials.password.expose()));
    let cameras = released.lock().unwrap();
    assert_eq!(cameras.len(), 1);
    assert_eq!(cameras[0].reset_count(), 0);
    assert_eq!(
        cameras[0].commands().last().unwrap().code,
        crate::ptp::session::code::CLOSE_SESSION
    );
    assert!(std::net::TcpListener::bind((cfg.rtsp_address, ports.rtsp)).is_ok());
    assert!(std::net::TcpListener::bind((cfg.onvif_address, ports.onvif)).is_ok());
}

use crate as camera_api;
#[path = "../../tests/support/runtime_client.rs"]
mod client;

use super::*;
use crate::config::Secret;
use crate::supervisor::testing::{Factory, LogCapture, camera, jpeg};
use crate::transport::sim::sony::{SonySimConfig, sony_camera};
use tokio::sync::oneshot;
use tracing::instrument::WithSubscriber;

fn cfg() -> Config {
    let mut cfg = Config::generate().unwrap();
    cfg.rtsp_address = "127.0.0.1".parse().unwrap();
    cfg.onvif_address = cfg.rtsp_address;
    cfg.credentials.username = Secret::new(client::USER.into());
    cfg.credentials.password = Secret::new(client::PASSWORD.into());
    cfg
}

fn bound_cfg(base: &Config, ports: &tokio::sync::watch::Receiver<Option<BoundPorts>>) -> Config {
    let bound = ports.borrow().unwrap();
    let mut cfg = base.clone();
    cfg.rtsp_port = bound.rtsp;
    cfg.onvif_port = bound.onvif;
    cfg
}

#[test]
fn the_onvif_identity_is_a_pure_function_of_the_endpoint_uuid() {
    // What Protect can see over ONVIF must not drift between runs (#112): the serial and the
    // fallback network `HwAddress` come from `endpoint_uuid` alone, never from the clock or
    // entropy. The fallback address is locally administered and unicast, and Linux `run` resolves
    // the serving interface's real unicast L2 MAC on top of it when available.
    let mut config = cfg();
    config.endpoint_uuid = uuid::Uuid::from_u128(0x0123_4567_89ab_4def_8123_4567_89ab_cdef);
    let first = device_description(&config);
    assert_eq!(first.serial_number, "01234567-89ab-4def-8123-456789abcdef");
    assert_eq!(first.interface.hw_address, "02:23:45:67:89:ab");
    let reloaded = device_description(&config);
    assert_eq!(first.serial_number, reloaded.serial_number);
    assert_eq!(first.interface.hw_address, reloaded.interface.hw_address);
    config.endpoint_uuid = uuid::Uuid::from_u128(0x0133_4567_89ab_4def_8123_4567_89ab_cdef);
    let other = device_description(&config);
    assert_ne!(first.serial_number, other.serial_number);
    assert_ne!(first.interface.hw_address, other.interface.hw_address);
}

fn control() -> Control {
    Supervisor::new(
        Factory::new(Vec::new()),
        crate::sony::SonyConfig::default(),
        SessionConfig::default(),
        Duration::from_millis(10),
    )
    .unwrap()
    .1
}

fn discovery_cfg(address: &str) -> discovery::Config {
    discovery::Config::new(
        discovery::EndpointReference::from_uuid(uuid::Uuid::from_u128(1)),
        Vec::new(),
        vec![discovery::Interface {
            addr: address.parse().unwrap(),
            prefix_len: 32,
            index: 0,
        }],
        discovery::ServiceAddress {
            port: 8080,
            path: "/onvif/device_service".into(),
        },
    )
    .unwrap()
}

#[test]
fn profiles_match_enabled_codecs_actual_dimensions_rate_and_mounts() {
    let mut cfg = cfg();
    for flags in [(true, true), (true, false), (false, true)] {
        cfg.streams.h264 = flags.0;
        cfg.streams.mjpeg = flags.1;
        let model = model(&cfg, (64, 48), None).unwrap();
        assert_eq!(
            model.profiles().len(),
            usize::from(flags.0) + usize::from(flags.1)
        );
        assert_eq!(model.rtsp_port(), cfg.rtsp_port);
        if flags.0 {
            assert_eq!(
                model.profile("main").unwrap().codec,
                crate::onvif::model::VideoCodec::H264(crate::onvif::model::H264Profile::Baseline)
            );
        }
        for profile in model.profiles() {
            assert_eq!(
                (profile.width, profile.height, profile.frame_rate),
                (64, 48, cfg.streams.frame_rate)
            );
            assert_eq!(profile.rtsp_path, format!("/live/{}", profile.token));
        }
    }
    cfg.streams.sub.enabled = true;
    cfg.streams.sub.max_width = 320;
    cfg.streams.sub.max_height = 240;
    cfg.streams.sub.frame_rate = 10;
    cfg.streams.sub.bitrate = 400_000;
    let dual = model(&cfg, (1024, 680), Some((320, 208))).unwrap();
    assert_eq!(dual.profiles().len(), 2);
    let sub = dual.profile("sub").unwrap();
    assert_eq!(
        (sub.width, sub.height, sub.frame_rate, sub.bitrate_kbps),
        (320, 208, 10, 400)
    );
    assert_eq!(sub.rtsp_path, "/live/sub");
    assert_eq!(
        sub.codec,
        crate::onvif::model::VideoCodec::H264(crate::onvif::model::H264Profile::Baseline)
    );
    cfg.streams.h264 = true;
    let main_profile_model = model_for_port(
        &cfg,
        cfg.rtsp_port,
        (1024, 680),
        Some((320, 208)),
        crate::media::Profile::Main,
        crate::media::Profile::Main,
    )
    .unwrap();
    assert_eq!(
        main_profile_model.profile("main").unwrap().codec,
        crate::onvif::model::VideoCodec::H264(crate::onvif::model::H264Profile::Main)
    );
    assert_eq!(
        main_profile_model.profile("sub").unwrap().codec,
        crate::onvif::model::VideoCodec::H264(crate::onvif::model::H264Profile::Main)
    );
    cfg.streams.h264 = false;
    cfg.streams.mjpeg = false;
    assert!(model(&cfg, (64, 48), None).is_err());
}

#[tokio::test]
async fn shutdown_before_camera_only_reports_waiting_and_invalid_config_fails() {
    let mut cfg = cfg();
    let mut out = Vec::new();
    Box::pin(with_ephemeral_listeners(
        ephemeral_ports().0,
        serve(
            Factory::new(Vec::new()),
            &cfg,
            None,
            std::future::ready(()),
            &mut out,
        ),
    ))
    .await
    .unwrap();
    let out_text = String::from_utf8(out.clone()).unwrap();
    assert!(out_text.starts_with("Listening for RTSP and ONVIF; waiting for a camera."));
    assert!(!out_text.contains("Serving"));
    out.clear();
    cfg.onvif_port = 0;
    assert!(
        serve(
            Factory::new(Vec::new()),
            &cfg,
            None,
            std::future::ready(()),
            &mut out
        )
        .await
        .is_err()
    );
    cfg.streams.frame_rate = 0;
    assert!(
        serve(
            Factory::new(Vec::new()),
            &cfg,
            None,
            std::future::ready(()),
            &mut out
        )
        .await
        .is_err()
    );
    cfg.rtsp_port = 0;
    let control = control();
    let mut shutdown: Shutdown<'_> = Box::pin(std::future::pending());
    assert!(
        serve_network(
            &cfg,
            &control,
            None,
            None,
            &mut shutdown,
            &mut out,
            NetworkOptions {
                discovery: None,
                addresses: None,
                attachments: RuntimeAttachments::default(),
            },
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn startup_failures_still_close_the_camera_session() {
    let mut cfg = cfg();
    let released;
    {
        let invalid = sony_camera(SonySimConfig {
            warmup_reads: 0,
            ..SonySimConfig::default()
        });
        let factory = Factory::new(vec![invalid]);
        released = Arc::clone(&factory.released);
        let mut out = Vec::new();
        assert!(
            Box::pin(with_ephemeral_listeners(
                ephemeral_ports().0,
                serve(factory, &cfg, None, std::future::pending(), &mut out),
            ))
            .await
            .is_err()
        );
    }
    assert_eq!(released.lock().unwrap()[0].reset_count(), 0);
    let factory = Factory::new(vec![camera()]);
    let released = Arc::clone(&factory.released);
    let mut failing = LineFailure::new("Serving", false);
    assert!(
        Box::pin(with_ephemeral_listeners(
            ephemeral_ports().0,
            serve(factory, &cfg, None, std::future::pending(), &mut failing),
        ))
        .await
        .is_err()
    );
    assert_eq!(released.lock().unwrap().len(), 1);
    // The waiting line fails before any camera exists; nothing is left bound.
    for on_flush in [false, true] {
        let mut failing = LineFailure::new("Listening", on_flush);
        let (tx, ports) = ephemeral_ports();
        assert!(
            Box::pin(with_ephemeral_listeners(
                tx,
                serve(
                    Factory::new(Vec::new()),
                    &cfg,
                    None,
                    std::future::pending(),
                    &mut failing
                ),
            ))
            .await
            .is_err()
        );
        let ports = ports.borrow().unwrap();
        assert!(std::net::TcpListener::bind((cfg.rtsp_address, ports.rtsp)).is_ok());
        assert!(std::net::TcpListener::bind((cfg.onvif_address, ports.onvif)).is_ok());
    }
    let occupied = std::net::TcpListener::bind((cfg.rtsp_address, 0)).unwrap();
    cfg.rtsp_port = occupied.local_addr().unwrap().port();
    assert!(
        serve(
            Factory::new(vec![camera()]),
            &cfg,
            None,
            std::future::pending(),
            &mut Vec::new()
        )
        .await
        .is_err()
    );
    drop(occupied);
    let occupied = std::net::TcpListener::bind((cfg.onvif_address, 0)).unwrap();
    cfg.rtsp_port = 0;
    cfg.onvif_port = occupied.local_addr().unwrap().port();
    assert!(start_listeners(&cfg, &control(), None).await.is_err());
    drop(occupied);
}

#[tokio::test]
async fn listeners_bind_before_any_camera_and_validate_credentials() {
    let control = control();
    let mut cfg = cfg();
    cfg.rtsp_port = 0;
    cfg.onvif_port = 0;
    let (listeners, http) = start_listeners(&cfg, &control, None).await.unwrap();
    assert_ne!(listeners.rtsp.local_addr().unwrap().port(), 0);
    assert!(listeners.rtsp.fanout().is_none());
    assert_ne!(http.local_addr().port(), 0);
    drop(http);
    cfg.credentials.username = Secret::new("invalid:username".into());
    assert!(start_listeners(&cfg, &control, None).await.is_err());
    cfg.credentials.username = Secret::new(String::new());
    assert!(start_listeners(&cfg, &control, None).await.is_err());
    let error = crate::onvif::service::SetupError::Auth(crate::onvif::auth::AuthError::Entropy);
    assert!(start_http(&cfg, &control, Err(error), None, None).is_err());
}

#[tokio::test]
async fn ephemeral_address_failure_shuts_down_bound_listeners_cleanly() {
    let mut cfg = cfg();
    cfg.rtsp_port = 0;
    cfg.onvif_port = 0;
    let control = control();
    let (listeners, http) = start_listeners(&cfg, &control, None).await.unwrap();
    let (tx, _rx) = oneshot::channel();
    let mut shutdown: Shutdown<'_> = Box::pin(std::future::pending());
    let mut out = Vec::new();
    let result = serve_bound(
        &mut cfg,
        &control,
        None,
        None,
        &mut shutdown,
        &mut out,
        BoundRuntime {
            listeners,
            http,
            event_broker: None,
            detection: None,
            report: Some((
                tx,
                Err(crate::rtsp::ServerError::LocalAddress(io::Error::other(
                    "synthetic local address failure",
                ))),
            )),
        },
    )
    .await;
    assert!(matches!(result, Err(RunError::Rtsp(_))));
    assert!(control.stopping());
}

type Publishers = (
    StreamPublisher<crate::supervisor::RuntimeSource>,
    ModelPublisher,
);

/// Pending RTSP and ONVIF publishers; `mount` is the RTSP primary path.
async fn pending_publishers(
    cfg: &Config, mount: &str,
) -> (RtspServer<crate::supervisor::RuntimeSource>, Publishers) {
    let credentials = crate::rtsp::digest::Credentials::new("user", "password", "test").unwrap();
    let (rtsp, streams) = RtspServer::bind_pending(
        SocketAddr::new(cfg.rtsp_address, 0),
        credentials,
        ServerConfig {
            mount_path: mount.into(),
            ..ServerConfig::default()
        },
    )
    .await
    .unwrap();
    let (_, model) = OnvifService::pending(
        crate::onvif::auth::Credentials::new("user", "password").unwrap(),
        Arc::new(crate::onvif::time::SystemClock),
    )
    .unwrap();
    (rtsp, (streams, model))
}

/// Run the real actor over one synthetic camera and `serve_live` over `publishers` until it
/// finishes on its own (an error) or the camera has produced its first frame.
async fn live_with(cfg: &Config, publishers: Publishers) -> Result<(), RunError> {
    let (actor, control) = Supervisor::new(
        Factory::new(vec![camera()]),
        crate::sony::SonyConfig::default(),
        SessionConfig::default(),
        Duration::from_millis(10),
    )
    .unwrap();
    let mut out = Vec::new();
    let live = async {
        let result = serve_live(
            cfg,
            &control,
            &mut out,
            publishers,
            cfg.rtsp_port,
            None,
            None,
        )
        .await;
        control.shutdown();
        result
    };
    let (_, result) = tokio::join!(Box::pin(actor.run()), live);
    result
}

#[tokio::test]
async fn a_format_the_model_or_mounts_cannot_describe_fails_the_run_not_the_listeners() {
    let mut cfg = cfg();
    // The primary mount collides with the extra JPEG mount: the publisher refuses it.
    let (_rtsp, publishers) = pending_publishers(&cfg, "/live/mjpeg").await;
    assert_eq!(
        live_with(&cfg, publishers).await.unwrap_err().to_string(),
        "RTSP listener unavailable"
    );
    // No codec leaves nothing to describe: the model is refused.
    cfg.streams.h264 = false;
    cfg.streams.mjpeg = false;
    let (_rtsp, publishers) = pending_publishers(&cfg, "/live/main").await;
    assert_eq!(
        live_with(&cfg, publishers).await.unwrap_err().to_string(),
        "invalid network camera description"
    );
}

#[tokio::test]
async fn published_mounts_follow_the_enabled_codecs() {
    for (h264, mjpeg, sub, present, absent) in [
        (
            true,
            true,
            false,
            &["/live/main", "/live/mjpeg"][..],
            &["/live/sub"][..],
        ),
        (
            true,
            false,
            false,
            &["/live/main"][..],
            &["/live/mjpeg", "/live/sub"][..],
        ),
        (
            false,
            true,
            false,
            &["/live/mjpeg"][..],
            &["/live/main", "/live/sub"][..],
        ),
        (
            false,
            true,
            true,
            &["/live/mjpeg", "/live/sub"][..],
            &["/live/main"][..],
        ),
    ] {
        let mut cfg = cfg();
        cfg.streams.h264 = h264;
        cfg.streams.mjpeg = mjpeg;
        cfg.streams.sub.enabled = sub;
        let (stop, stopped) = oneshot::channel();
        let (ready, ready_rx) = oneshot::channel();
        let mut out = Ready(Some(ready));
        let (tx, ports) = ephemeral_ports();
        let (result, ()) = with_ephemeral_listeners(tx, async {
            let runtime = Box::pin(serve(
                Factory::new(vec![camera()]),
                &cfg,
                None,
                async {
                    let _ = stopped.await;
                },
                &mut out,
            ));
            tokio::join!(runtime, async {
                ready_rx.await.unwrap();
                let cfg = bound_cfg(&cfg, &ports);
                let address = SocketAddr::new(cfg.rtsp_address, cfg.rtsp_port);
                let mut consumer = client::Client::open(address).await.unwrap();
                let first = format!("rtsp://{address}{}", present[0]);
                consumer.authenticate(&first).await.unwrap();
                for path in present {
                    let uri = format!("rtsp://{address}{path}");
                    assert_eq!(
                        consumer.request("DESCRIBE", &uri, "").await.unwrap().status,
                        200
                    );
                }
                for path in absent {
                    let uri = format!("rtsp://{address}{path}");
                    assert_eq!(
                        consumer.request("DESCRIBE", &uri, "").await.unwrap().status,
                        404
                    );
                }
                drop(consumer);
                stop.send(()).unwrap();
            })
        })
        .await;
        result.unwrap();
    }
}

/// Fires on the "serving" line, i.e. once a camera defined the streams.
struct Ready(Option<oneshot::Sender<()>>);
impl Write for Ready {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.starts_with(b"Serving")
            && let Some(tx) = self.0.take()
        {
            let _ = tx.send(());
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn startup_serves_only_the_interfaces_that_bound() {
    let loopback = discovery::Interface {
        addr: "127.0.0.1".parse().unwrap(),
        prefix_len: 8,
        index: 0,
    };
    // An IPv6 interface that does not exist: a genuine, unprivileged join failure.
    let missing = discovery::Interface {
        addr: "::1".parse().unwrap(),
        prefix_len: 128,
        index: u32::MAX,
    };
    let cfg = discovery::Config::new(
        discovery::EndpointReference::from_uuid(uuid::Uuid::from_u128(1)),
        Vec::new(),
        vec![missing, loopback],
        discovery::ServiceAddress {
            port: 8080,
            path: "/onvif/device_service".into(),
        },
    )
    .unwrap();
    assert_eq!(cfg.interfaces(), [missing, loopback]);
    let responder = bind_discovery(Some(cfg)).unwrap().unwrap();
    // Without the mask the responder would number and match interfaces the sockets lack.
    assert_eq!(responder.interfaces(), [loopback]);
    assert!(bind_discovery(None).unwrap().is_none());
}

#[tokio::test]
async fn normal_runtime_and_loopback_only_discovery_shut_down_together() {
    let cfg = cfg();
    let (stop, stopped) = oneshot::channel();
    let (ready, ready_rx) = oneshot::channel();
    let mut out = Ready(Some(ready));
    let (tx, ports) = ephemeral_ports();
    let (result, ()) = with_ephemeral_listeners(tx, async {
        let runtime = Box::pin(serve(
            Factory::new(vec![camera()]),
            &cfg,
            Some(discovery_cfg("127.0.0.1")),
            async {
                let _ = stopped.await;
            },
            &mut out,
        ));
        tokio::join!(runtime, async {
            ready_rx.await.unwrap();
            let cfg = bound_cfg(&cfg, &ports);
            let address = SocketAddr::new(cfg.rtsp_address, cfg.rtsp_port);
            let uri = format!("rtsp://{address}/live/main");
            let mut consumer = client::Client::open(address).await.unwrap();
            consumer.authenticate(&uri).await.unwrap();
            let sdp = consumer.request("DESCRIBE", &uri, "").await.unwrap();
            assert!(String::from_utf8(sdp.body).unwrap().contains("H264/90000"));
            consumer.play(&uri).await.unwrap();
            let frame = consumer.frame(96).await.unwrap();
            let bytes = client::annex_b(&frame).unwrap();
            assert!(crate::media::annexb::contains_idr(&bytes));
            drop(consumer);
            stop.send(()).unwrap();
        })
    })
    .await;
    result.unwrap();
    // Socket binding errors are real, deterministic nonlocal-interface failures, not a bypass
    // of the discovery engine or a multicast announcement on a physical interface.
    assert!(
        Box::pin(with_ephemeral_listeners(
            ephemeral_ports().0,
            serve(
                Factory::new(vec![camera()]),
                &cfg,
                Some(discovery_cfg("192.0.2.254")),
                std::future::pending(),
                &mut Vec::new()
            ),
        ))
        .await
        .is_err()
    );
}

#[tokio::test]
async fn discovery_worker_failures_and_prior_shutdown_are_joined() {
    let control = control();
    let failure = tokio::spawn(async {
        Err(discovery::Error::Io(io::Error::other(
            "synthetic receive failure",
        )))
    });
    assert!(
        finish_discovery(&control, failure, Arc::new(AtomicBool::new(false)))
            .await
            .is_err()
    );
    assert!(control.stopping());
    let cancelled = tokio::spawn(std::future::pending::<Result<(), discovery::Error>>());
    cancelled.abort();
    assert!(
        finish_discovery(&control, cancelled, Arc::new(AtomicBool::new(true)))
            .await
            .is_err()
    );
    let handle = tokio::spawn(std::future::pending::<()>());
    handle.abort();
    assert!(worker_result(handle.await).is_err());
    let responder = Responder::new(
        discovery_cfg("127.0.0.1"),
        discovery::SystemEntropy::default(),
        discovery::UdpTransport::bind(&[]).unwrap(),
        discovery::SystemClock,
    );
    run_discovery(&control, Some(responder)).await.unwrap();
    run_discovery(&control, None).await.unwrap();
}

#[tokio::test]
async fn finish_discovery_signals_worker_flag_when_stop_raced_before_join() {
    use std::task::{Context, Waker};

    let control = control();
    let flag = Arc::new(AtomicBool::new(false));
    let worker_flag = Arc::clone(&flag);
    // Simulate `control.shutdown()` landing between `flag` creation and `finish_discovery`.
    control.shutdown();
    let (release_tx, release_rx) = oneshot::channel();
    let handle = tokio::spawn(async move {
        release_rx.await.unwrap();
        assert!(worker_flag.load(Ordering::SeqCst));
        Ok(())
    });
    let mut fut = Box::pin(finish_discovery(&control, handle, Arc::clone(&flag)));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(fut.as_mut().poll(&mut cx).is_pending());
    assert!(flag.load(Ordering::SeqCst));
    release_tx.send(()).unwrap();
    fut.await.unwrap();
}

#[tokio::test]
async fn first_frame_waits_for_a_frame_and_reports_an_actor_that_is_gone() {
    // The supervisor was dropped: no frame can ever come.
    assert_eq!(
        first_frame(&control()).await.unwrap_err().to_string(),
        "camera actor stopped before startup"
    );
    let (actor, control) = Supervisor::new(
        Factory::new(vec![camera()]),
        crate::sony::SonyConfig::default(),
        SessionConfig::default(),
        Duration::from_millis(10),
    )
    .unwrap();
    let work = async {
        let frame = first_frame(&control).await.unwrap().unwrap();
        assert!(frame.bytes().starts_with(&[0xff, 0xd8]));
        control.shutdown();
        // After a stop request there is nothing left to wait for.
        assert!(first_frame(&control).await.unwrap().is_none());
    };
    let _ = tokio::join!(Box::pin(actor.run()), work);
}

#[tokio::test]
async fn waiting_service_answers_rtsp_503_through_the_runtime_source() {
    let cfg = cfg();
    let (stop, stopped) = oneshot::channel();
    let (listening, listening_rx) = oneshot::channel();
    let mut out = Listening(Some(listening));
    let (tx, ports) = ephemeral_ports();
    let (result, ()) = with_ephemeral_listeners(tx, async {
        let runtime = Box::pin(serve(
            Factory::new(Vec::new()),
            &cfg,
            None,
            async {
                let _ = stopped.await;
            },
            &mut out,
        ));
        tokio::join!(runtime, async {
            listening_rx.await.unwrap();
            let cfg = bound_cfg(&cfg, &ports);
            let address = SocketAddr::new(cfg.rtsp_address, cfg.rtsp_port);
            let uri = format!("rtsp://{address}/live/main");
            let mut consumer = client::Client::open(address).await.unwrap();
            consumer.authenticate(&uri).await.unwrap();
            let reply = consumer.request("DESCRIBE", &uri, "").await.unwrap();
            assert_eq!(reply.status, 503);
            assert_eq!(reply.header("retry-after"), Some("5"));
            let setup = "Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n";
            let track = format!("{uri}/trackID=0");
            assert_eq!(
                consumer
                    .request("SETUP", &track, setup)
                    .await
                    .unwrap()
                    .status,
                503
            );
            drop(consumer);
            stop.send(()).unwrap();
        })
    })
    .await;
    result.unwrap();
}

/// Fires on the "waiting" line.
struct Listening(Option<oneshot::Sender<()>>);
impl Write for Listening {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.starts_with(b"Listening")
            && let Some(tx) = self.0.take()
        {
            let _ = tx.send(());
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

type PublishedRecords = Arc<std::sync::Mutex<Vec<(String, bool, String)>>>;

/// Minimal loopback MQTT 3.1.1 broker capturing published `(topic, retain, payload)` tuples and
/// whether a clean `DISCONNECT` packet was received.
struct RecordedBroker {
    addr: SocketAddr,
    publishes: PublishedRecords,
    disconnected: Arc<AtomicBool>,
    task: tokio::task::JoinHandle<()>,
}

trait MockMqttStream: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send {}
impl<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send> MockMqttStream for T {}

async fn serve_mock_mqtt_stream(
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

async fn start_mock_mqtt_broker() -> RecordedBroker {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let publishes = Arc::new(std::sync::Mutex::new(Vec::new()));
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

fn digest_auth_for(cfg: &Config, method: &str, uri: &str, nonce: &str, nc: u32) -> String {
    crate::rtsp::ClientDigest {
        algorithm: crate::rtsp::Algorithm::Md5,
        username: cfg.credentials.username.expose(),
        password: cfg.credentials.password.expose(),
        realm: "tethercam",
        nonce,
        method,
        uri,
        nc,
        cnonce: "synthetic-client",
    }
    .header_value()
}

async fn rtsp_cmd(
    consumer: &mut client::Client, cfg: &Config, cseq: u32, method: &str, uri: &str,
    nonce: Option<&str>, extra: &str,
) -> client::Reply {
    use tokio::io::AsyncWriteExt;
    let auth = nonce.map_or_else(String::new, |n| {
        format!(
            "Authorization: {}\r\n",
            digest_auth_for(cfg, method, uri, n, cseq)
        )
    });
    let req = format!("{method} {uri} RTSP/1.0\r\nCSeq: {cseq}\r\n{auth}{extra}\r\n");
    consumer.socket.write_all(req.as_bytes()).await.unwrap();
    consumer.reply().await.unwrap()
}

async fn http_digest_bytes(cfg: &Config, method: &str, path: &str, body: &str) -> (u16, Vec<u8>) {
    use tokio::io::AsyncWriteExt;
    let mut http = client::Client::open(SocketAddr::new(cfg.onvif_address, cfg.onvif_port))
        .await
        .unwrap();
    let content_type = if method == "POST" {
        "Content-Type: application/soap+xml\r\n"
    } else {
        ""
    };
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{content_type}Content-Length: {}\r\n",
        body.len()
    );
    http.socket
        .write_all(format!("{head}\r\n{body}").as_bytes())
        .await
        .unwrap();
    let challenge = http.reply().await.unwrap();
    assert_eq!(challenge.status, 401);
    let auth = digest_auth_for(
        cfg,
        method,
        path,
        client::nonce(challenge.header("www-authenticate").unwrap()).unwrap(),
        1,
    );
    http.socket
        .write_all(
            format!("{head}Authorization: {auth}\r\nConnection: close\r\n\r\n{body}").as_bytes(),
        )
        .await
        .unwrap();
    let reply = http.reply().await.unwrap();
    (reply.status, reply.body)
}

async fn http_digest_request(cfg: &Config, method: &str, path: &str, body: &str) -> (u16, String) {
    let (status, body) = http_digest_bytes(cfg, method, path, body).await;
    (status, String::from_utf8(body).unwrap())
}

async fn get_status_json(cfg: &Config) -> serde_json::Value {
    let (status, body) = http_digest_request(cfg, "GET", "/tethercam/status", "").await;
    assert_eq!(status, 200);
    serde_json::from_str(&body).unwrap()
}

fn soap_body(xmlns: &str, inner: &str) -> String {
    format!(
        r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" {xmlns}><s:Body>{inner}</s:Body></s:Envelope>"#
    )
}

async fn create_pullpoint(cfg: &Config) -> String {
    use crate::onvif::events::{EVENTS_PATH, SUBSCRIPTION_PREFIX};
    use crate::onvif::soap::{NS_EVENTS, SoapLimits};
    let (code, create_xml) = http_digest_request(
        cfg,
        "POST",
        EVENTS_PATH,
        &soap_body(
            &format!(r#"xmlns:tev="{NS_EVENTS}""#),
            "<tev:CreatePullPointSubscription/>",
        ),
    )
    .await;
    assert_eq!(code, 200, "{create_xml}");
    let env =
        crate::onvif::soap::Envelope::parse(create_xml.as_bytes(), &SoapLimits::default()).unwrap();
    let addr = env
        .operation
        .child("SubscriptionReference")
        .unwrap()
        .child_text("Address")
        .unwrap();
    addr[addr.find(SUBSCRIPTION_PREFIX).unwrap()..].to_owned()
}

async fn pull_messages(cfg: &Config, sub_path: &str, timeout: &str) -> (u16, String) {
    use crate::onvif::soap::NS_EVENTS;
    http_digest_request(
        cfg,
        "POST",
        sub_path,
        &soap_body(
            &format!(r#"xmlns:tev="{NS_EVENTS}""#),
            &format!(
                "<tev:PullMessages><tev:Timeout>{timeout}</tev:Timeout><tev:MessageLimit>10</tev:MessageLimit></tev:PullMessages>"
            ),
        ),
    )
    .await
}

fn configure_mqtt_events(cfg: &mut Config, broker_addr: SocketAddr, qos: u8) {
    cfg.detect.enabled = true;
    cfg.detect.capture_when_idle = true;
    cfg.detect.sample_interval_ms = 500;
    cfg.detect.min_consecutive_hits = 1;
    cfg.mqtt.enabled = true;
    cfg.mqtt.broker_host = broker_addr.ip().to_string();
    cfg.mqtt.broker_port = broker_addr.port();
    cfg.mqtt.username = Secret::new("synthetic-user".into());
    cfg.mqtt.password = Secret::new("synthetic-mqtt-pass".into());
    cfg.mqtt.qos = qos;
    cfg.events.enabled = true;
}

fn assert_mqtt_published(
    publishes: &[(String, bool, String)], topic_prefix: &str, retain: bool, needle: &str,
) {
    assert!(
        publishes
            .iter()
            .any(|(t, r, p)| t.starts_with(topic_prefix) && *r == retain && p.contains(needle)),
        "missing ({topic_prefix}, retain={retain}, {needle}) in {publishes:?}"
    );
}

#[cfg(feature = "detect-onnx")]
#[tokio::test]
async fn end_to_end_onnx_mqtt_onvif_pullpoint_status_and_graceful_shutdown() {
    let broker = start_mock_mqtt_broker().await;
    let (model_bytes, model_sha) = crate::detect::onnx::synthetic_nanodet_model();
    let dir = tempfile::tempdir().unwrap();
    let model_path = dir.path().join("nanodet.onnx");
    std::fs::write(&model_path, &model_bytes).unwrap();

    let mut cfg = cfg();
    configure_mqtt_events(&mut cfg, broker.addr, 1);
    cfg.detect.model_path = Some(model_path);
    cfg.detect.model_sha256 = Some(model_sha);

    let (stop_tx, stop_rx) = oneshot::channel();
    let (ready_tx, ready_rx) = oneshot::channel();
    let mut out = Ready(Some(ready_tx));
    let (tx, ports) = ephemeral_ports();
    let (result, ()) = with_ephemeral_listeners(tx, async {
        let runtime = Box::pin(serve(
            Factory::new(vec![camera()]),
            &cfg,
            None,
            async {
                let _ = stop_rx.await;
            },
            &mut out,
        ));
        tokio::join!(runtime, async {
            ready_rx.await.unwrap();
            let cfg = bound_cfg(&cfg, &ports);
            let sub_path = create_pullpoint(&cfg).await;

            let mut saw_motion_true = false;
            for _ in 0..40 {
                let (pcode, pull_xml) = pull_messages(&cfg, &sub_path, "PT0S").await;
                assert_eq!(pcode, 200);
                if pull_xml.contains(r#"Name="IsMotion" Value="true""#) {
                    assert!(pull_xml.contains(
                        r#"Name="VideoSourceConfigurationToken" Value="video_source_config_0""#
                    ));
                    saw_motion_true = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(
                saw_motion_true,
                "expected ONVIF IsMotion=true from ONNX detector"
            );

            let status = get_status_json(&cfg).await;
            assert!(status["samples_processed"].as_u64().unwrap() >= 1);
            assert!(status["events_emitted"].as_u64().unwrap() >= 1);
            assert_eq!(status["inference_errors"].as_u64().unwrap(), 0);
            assert_eq!(status["events_dropped"].as_u64().unwrap(), 0);

            let cfg_pull = cfg.clone();
            let started_pull = std::time::Instant::now();
            let pull_task =
                tokio::spawn(async move { pull_messages(&cfg_pull, &sub_path, "PT10S").await });
            tokio::time::sleep(Duration::from_millis(100)).await;
            stop_tx.send(()).unwrap();
            let (pull_status, _) = tokio::time::timeout(Duration::from_secs(3), pull_task)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(pull_status, 200);
            assert!(started_pull.elapsed() < Duration::from_secs(3));
        })
    })
    .await;
    result.unwrap();

    tokio::time::timeout(Duration::from_secs(3), broker.task)
        .await
        .unwrap()
        .unwrap();
    assert!(broker.disconnected.load(Ordering::SeqCst));
    let published = broker.publishes.lock().unwrap();
    assert_mqtt_published(&published, "tethercam/availability", true, "online");
    assert_mqtt_published(
        &published,
        "homeassistant/event/",
        true,
        "\"platform\":\"event\"",
    );
    assert_mqtt_published(
        &published,
        "tethercam/events/person",
        false,
        "\"event_type\":\"start\"",
    );
    assert_mqtt_published(
        &published,
        "tethercam/events/person",
        false,
        "\"end_reason\":\"shutdown\"",
    );
    assert_mqtt_published(&published, "tethercam/availability", true, "offline");
}

#[tokio::test]
async fn camera_disconnect_emits_unavailable_to_mqtt_and_clears_onvif_motion() {
    use crate::detect::{Detection, FakeDetector, NormalizedBox, ObjectClass};

    let broker = start_mock_mqtt_broker().await;
    let mut cfg = cfg();
    configure_mqtt_events(&mut cfg, broker.addr, 0);
    cfg.detect.model_path = Some(std::path::PathBuf::from("unused"));
    cfg.detect.model_sha256 = Some("0".repeat(64));

    let det = Detection::new(
        ObjectClass::Person,
        0.92,
        NormalizedBox::new(0.2, 0.2, 0.6, 0.6).unwrap(),
    )
    .unwrap();
    let detector = FakeDetector::from_script((0..16).map(|_| Ok(vec![det])));

    let mut cam = camera();
    // Disconnect on an idle live-view fetch shortly after startup so `IsMotion=true` is emitted
    // from frame 1 and then camera loss emits `Unavailable` / `IsMotion=false`.
    cam.inject(
        crate::transport::Endpoint::BulkOut,
        12,
        crate::transport::sim::Fault::Disconnect,
    );

    let (stop_tx, stop_rx) = oneshot::channel();
    let (ready_tx, ready_rx) = oneshot::channel();
    let mut out = Ready(Some(ready_tx));
    let (tx, ports) = ephemeral_ports();
    let (result, ()) = with_ephemeral_listeners(tx, async {
        let runtime = Box::pin(serve_with_detector(
            SonySource::new(Factory::new(vec![cam])),
            &cfg,
            None,
            Box::pin(async {
                let _ = stop_rx.await;
            }),
            &mut out,
            None,
            Some(Box::new(detector)),
        ));
        tokio::join!(runtime, async {
            ready_rx.await.unwrap();
            let cfg = bound_cfg(&cfg, &ports);
            let sub_path = create_pullpoint(&cfg).await;
            // Check each NotificationMessage independently so Initialized(false) + Changed(true)
            // in one batch never masquerades as Changed(false).
            let mut saw_true = false;
            let mut saw_false_after_true = false;
            for _ in 0..60 {
                let (code, xml) = pull_messages(&cfg, &sub_path, "PT0S").await;
                assert_eq!(code, 200);
                for msg in xml.split("<wsnt:NotificationMessage>").skip(1) {
                    if msg.contains(r#"Name="IsMotion" Value="true""#) {
                        saw_true = true;
                    }
                    if saw_true
                        && msg.contains(r#"PropertyOperation="Changed""#)
                        && msg.contains(r#"Name="IsMotion" Value="false""#)
                    {
                        saw_false_after_true = true;
                    }
                }
                if saw_false_after_true {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert!(saw_true, "expected initial IsMotion=true");
            assert!(
                saw_false_after_true,
                "expected IsMotion=false on camera disconnect"
            );
            stop_tx.send(()).unwrap();
        })
    })
    .await;
    result.unwrap();

    tokio::time::timeout(Duration::from_secs(3), broker.task)
        .await
        .unwrap()
        .unwrap();
    assert!(broker.disconnected.load(Ordering::SeqCst));
    let published = broker.publishes.lock().unwrap();
    assert_mqtt_published(
        &published,
        "tethercam/events/person",
        false,
        "\"event_type\":\"unavailable\"",
    );
}

#[tokio::test]
async fn slow_inference_skips_samples_without_dropping_rtsp_frames_and_errors_stay_isolated() {
    use crate::detect::{DetectError, Detection, NormalizedBox, ObjectClass, RgbFrame};
    use std::sync::atomic::AtomicUsize;

    struct SlowThenFailDetector(AtomicUsize);
    impl crate::detect::Detector for SlowThenFailDetector {
        fn detect(&mut self, _frame: &RgbFrame) -> Result<Vec<Detection>, DetectError> {
            let n = self.0.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                std::thread::sleep(Duration::from_millis(700));
                Ok(vec![
                    Detection::new(
                        ObjectClass::Person,
                        0.9,
                        NormalizedBox::new(0.1, 0.1, 0.5, 0.5).unwrap(),
                    )
                    .unwrap(),
                ])
            } else {
                Err(DetectError::Inference("synthetic error".into()))
            }
        }
    }

    let mut cfg = cfg();
    cfg.streams.frame_rate = 5;
    cfg.detect.enabled = true;
    cfg.detect.sample_interval_ms = 500;
    cfg.detect.min_consecutive_hits = 1;
    cfg.detect.model_path = Some(std::path::PathBuf::from("unused-when-injected"));
    cfg.detect.model_sha256 = Some("0".repeat(64));

    let (stop_tx, stop_rx) = oneshot::channel();
    let (ready_tx, ready_rx) = oneshot::channel();
    let mut out = Ready(Some(ready_tx));
    let (tx, ports) = ephemeral_ports();
    let (result, ()) = with_ephemeral_listeners(tx, async {
        let runtime = Box::pin(serve_with_detector(
            SonySource::new(Factory::new(vec![camera()])),
            &cfg,
            None,
            Box::pin(async {
                let _ = stop_rx.await;
            }),
            &mut out,
            None,
            Some(Box::new(SlowThenFailDetector(AtomicUsize::new(0)))),
        ));
        tokio::join!(runtime, async {
            ready_rx.await.unwrap();
            let cfg = bound_cfg(&cfg, &ports);
            let address = SocketAddr::new(cfg.rtsp_address, cfg.rtsp_port);
            let uri = format!("rtsp://{address}/live/main");
            let mut consumer = client::Client::open(address).await.unwrap();
            consumer.authenticate(&uri).await.unwrap();
            consumer.play(&uri).await.unwrap();

            // Keep draining live H.264 RTP frames continuously while the 700ms first inference runs
            // (> 500ms sample_interval) and the second inference fails. Allow bounded scheduler jitter
            // (up to 2 pacer overruns under `llvm-cov` instrumentation on a shared CI runner) while
            // proving slow inference never starves or stalls the RTSP stream.
            let mut received = 0_u64;
            let mut status = get_status_json(&cfg).await;
            for _ in 0..40 {
                let packets = tokio::time::timeout(Duration::from_secs(5), consumer.frame(96))
                    .await
                    .unwrap()
                    .unwrap();
                assert_ne!(packets.len(), 0);
                received += 1;
                status = get_status_json(&cfg).await;
                if received >= 6
                    && status["samples_processed"].as_u64().unwrap() >= 1
                    && status["samples_skipped"].as_u64().unwrap() >= 1
                    && status["inference_errors"].as_u64().unwrap() >= 1
                {
                    break;
                }
            }
            assert!(received >= 6, "received={received} {status}");
            // Delivery can reach the consumer before the status counter is published.
            status = wait_for_served_frames(received, || get_status_json(&cfg)).await;
            let frames_served = status["frames_served"].as_u64().unwrap();
            let frames_dropped = status["frames_dropped"].as_u64().unwrap();
            assert!(
                status["samples_processed"].as_u64().unwrap() >= 1,
                "{status}"
            );
            assert!(status["samples_skipped"].as_u64().unwrap() >= 1, "{status}");
            assert!(
                status["inference_errors"].as_u64().unwrap() >= 1,
                "{status}"
            );
            assert!(frames_dropped <= 2, "{status}");
            assert!(frames_dropped < frames_served, "{status}");
            drop(consumer);
            stop_tx.send(()).unwrap();
        })
    })
    .await;
    result.unwrap();
}

async fn wait_for_served_frames<F, Fut>(received: u64, mut get_status: F) -> serde_json::Value
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = serde_json::Value>,
{
    let mut poll = tokio::time::interval(Duration::from_millis(20));
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            poll.tick().await;
            let status = get_status().await;
            if status["frames_served"].as_u64().unwrap() >= received {
                break status;
            }
        }
    })
    .await
    .expect("status did not account for all received frames before the deadline")
}

#[tokio::test(start_paused = true)]
async fn status_poll_waits_for_a_stale_counter_to_catch_up() {
    let mut counts = [5, 6].into_iter();
    let status = wait_for_served_frames(6, || {
        std::future::ready(serde_json::json!({ "frames_served": counts.next().unwrap() }))
    })
    .await;
    assert_eq!(status["frames_served"], 6);
    assert_eq!(counts.next(), None);
}

#[tokio::test]
async fn prepare_detection_propagates_model_lifecycle_and_mqtt_errors() {
    let control = control();
    let mut cfg = cfg();
    cfg.detect.enabled = true;
    cfg.detect.model_path = Some(std::path::PathBuf::from("/nonexistent/model.onnx"));
    cfg.detect.model_sha256 = Some("0".repeat(64));

    // Production detector construction failure (missing ONNX file under detect-onnx), both
    // directly and through `serve` before opening USB or binding listeners.
    assert!(prepare_detection(&cfg, &control, None, None).await.is_err());
    assert!(
        serve(
            Factory::new(Vec::new()),
            &cfg,
            None,
            std::future::pending(),
            &mut Vec::new()
        )
        .await
        .is_err()
    );

    // Lifecycle error (bypassing Config::validate).
    cfg.detect.min_consecutive_hits = 0;
    assert!(matches!(
        prepare_detection(
            &cfg,
            &control,
            None,
            Some(Box::new(crate::detect::FakeDetector::default())),
        )
        .await,
        Err(RunError::Lifecycle(_))
    ));
    cfg.detect.min_consecutive_hits = 1;

    // MQTT configuration error (bypassing Config::validate).
    cfg.mqtt.enabled = true;
    cfg.mqtt.username = Secret::new(String::new());
    assert!(matches!(
        prepare_detection(
            &cfg,
            &control,
            None,
            Some(Box::new(crate::detect::FakeDetector::default())),
        )
        .await,
        Err(RunError::Mqtt(_))
    ));

    // MQTT TLS startup error (missing CA file fails fast before USB or listeners).
    cfg.mqtt.username = Secret::new("user".into());
    cfg.mqtt.password = Secret::new("synthetic-pass".into());
    cfg.mqtt.broker_host = "127.0.0.1".into();
    cfg.mqtt.broker_port = 8883;
    cfg.mqtt.tls = true;
    cfg.mqtt.ca_cert_path = Some(std::path::PathBuf::from("/nonexistent/ca.pem"));
    #[cfg(feature = "mqtt-tls")]
    assert!(matches!(
        prepare_detection(
            &cfg,
            &control,
            None,
            Some(Box::new(crate::detect::FakeDetector::default())),
        )
        .await,
        Err(RunError::MqttTls)
    ));
    #[cfg(not(feature = "mqtt-tls"))]
    assert!(matches!(
        prepare_detection(
            &cfg,
            &control,
            None,
            Some(Box::new(crate::detect::FakeDetector::default())),
        )
        .await,
        Err(RunError::MqttTlsUnavailable)
    ));
}

#[tokio::test]
async fn unreachable_mqtt_broker_never_blocks_capture_or_shutdown() {
    let (_closed_socket, closed_port) = crate::test_ports::closed_port();
    let mut cfg = cfg();
    cfg.detect.enabled = true;
    cfg.detect.capture_when_idle = false;
    cfg.detect.sample_interval_ms = 500;
    cfg.detect.min_consecutive_hits = 1;
    cfg.detect.model_path = Some(std::path::PathBuf::from("unused"));
    cfg.detect.model_sha256 = Some("0".repeat(64));
    cfg.mqtt.enabled = true;
    cfg.mqtt.broker_host = "127.0.0.1".into();
    cfg.mqtt.broker_port = closed_port;
    cfg.mqtt.username = Secret::new("user".into());
    cfg.mqtt.password = Secret::new("synthetic-pass".into());

    let det = crate::detect::Detection::new(
        crate::detect::ObjectClass::Person,
        0.9,
        crate::detect::NormalizedBox::new(0.1, 0.1, 0.5, 0.5).unwrap(),
    )
    .unwrap();
    let (stop_tx, stop_rx) = oneshot::channel();
    let (ready_tx, ready_rx) = oneshot::channel();
    let mut out = Ready(Some(ready_tx));
    let (tx, ports) = ephemeral_ports();
    let (result, ()) = with_ephemeral_listeners(tx, async {
        let runtime = Box::pin(serve_with_detector(
            SonySource::new(Factory::new(vec![camera()])),
            &cfg,
            None,
            Box::pin(async {
                let _ = stop_rx.await;
            }),
            &mut out,
            None,
            Some(Box::new(crate::detect::FakeDetector::from_script([Ok(
                vec![det],
            )]))),
        ));
        tokio::join!(runtime, async {
            ready_rx.await.unwrap();
            let cfg = bound_cfg(&cfg, &ports);
            tokio::time::sleep(Duration::from_millis(100)).await;
            let status = get_status_json(&cfg).await;
            // capture_when_idle = false: only the initial frame was fetched with zero RTSP clients.
            assert_eq!(status["frames_fetched"].as_u64().unwrap(), 1);
            assert!(status["events_emitted"].as_u64().unwrap() >= 1);
            stop_tx.send(()).unwrap();
        })
    })
    .await;
    result.unwrap();
}

#[tokio::test]
async fn still_snapshot_fallback_serves_live_view_and_reports_counter_in_status() {
    let mut cfg = cfg();
    cfg.streams.full_resolution_snapshot = true;
    let live = jpeg(32, 32);
    let unsupported = sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: live.clone(),
        shutter: crate::transport::sim::sony::Shutter::NoControls,
        ..SonySimConfig::default()
    });
    let (stop_tx, stop_rx) = oneshot::channel();
    let (ready_tx, ready_rx) = oneshot::channel();
    let mut out = Ready(Some(ready_tx));
    let (tx, ports) = ephemeral_ports();
    let (result, ()) = with_ephemeral_listeners(tx, async {
        let runtime = Box::pin(serve(
            Factory::new(vec![unsupported]),
            &cfg,
            None,
            async {
                let _ = stop_rx.await;
            },
            &mut out,
        ));
        tokio::join!(runtime, async {
            ready_rx.await.unwrap();
            let cfg = bound_cfg(&cfg, &ports);
            let (code, body) = http_digest_bytes(&cfg, "GET", "/onvif/snapshot/main", "").await;
            assert_eq!(code, 200);
            assert_eq!(body, live);
            let status = get_status_json(&cfg).await;
            assert_eq!(status["snapshots_served"].as_u64().unwrap(), 1);
            assert_eq!(status["snapshots_refused"].as_u64().unwrap(), 0);
            assert_eq!(status["snapshots_fallback"].as_u64().unwrap(), 1);
            stop_tx.send(()).unwrap();
        })
    })
    .await;
    result.unwrap();
}

#[cfg(feature = "mqtt-tls")]
async fn start_mock_mqtt_tls_broker() -> (
    RecordedBroker,
    Arc<AtomicBool>,
    tempfile::TempDir,
    std::path::PathBuf,
) {
    use rcgen::{
        BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, Issuer, KeyPair,
        KeyUsagePurpose, SanType,
    };
    use rustls::ServerConfig;
    use rustls_pki_types::PrivateKeyDer;
    use tokio_rustls::TlsAcceptor;

    let ca_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut ca_params = CertificateParams::default();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, "tethercam Runtime Test CA");
    ca_params.distinguished_name = dn;
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = Issuer::new(ca_params, ca_key);

    let leaf_key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut leaf_params = CertificateParams::default();
    leaf_params.subject_alt_names =
        vec![SanType::DnsName("broker.example.test".try_into().unwrap())];
    let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

    let dir = tempfile::tempdir().unwrap();
    let ca_path = dir.path().join("ca.pem");
    std::fs::write(&ca_path, ca_cert.pem()).unwrap();

    let server_cfg =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![leaf_cert.der().clone()],
                PrivateKeyDer::try_from(leaf_key.serialize_der()).unwrap(),
            )
            .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(server_cfg));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let publishes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let disconnected = Arc::new(AtomicBool::new(false));
    let clean_close_notify = Arc::new(AtomicBool::new(false));
    let p_clone = Arc::clone(&publishes);
    let d_clone = Arc::clone(&disconnected);
    let c_clone = Arc::clone(&clean_close_notify);

    let task = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut sock = acceptor.accept(tcp).await.unwrap();
        serve_mock_mqtt_stream(&mut sock, &p_clone, &d_clone, Some(&c_clone)).await;
    });
    (
        RecordedBroker {
            addr,
            publishes,
            disconnected,
            task,
        },
        clean_close_notify,
        dir,
        ca_path,
    )
}

#[cfg(feature = "mqtt-tls")]
#[tokio::test]
async fn end_to_end_mqtt_tls_lifecycle_sends_encrypted_events_and_close_notify() {
    let (broker, clean_close_notify, _dir, ca_path) = start_mock_mqtt_tls_broker().await;

    let mut cfg = cfg();
    configure_mqtt_events(&mut cfg, broker.addr, 1);
    cfg.detect.model_path = Some(std::path::PathBuf::from("unused"));
    cfg.detect.model_sha256 = Some("0".repeat(64));
    cfg.mqtt.tls = true;
    cfg.mqtt.ca_cert_path = Some(ca_path);
    cfg.mqtt.server_name = Some("broker.example.test".into());

    let det = crate::detect::Detection::new(
        crate::detect::ObjectClass::Person,
        0.91,
        crate::detect::NormalizedBox::new(0.1, 0.1, 0.5, 0.5).unwrap(),
    )
    .unwrap();
    let detector = crate::detect::FakeDetector::from_script((0..16).map(|_| Ok(vec![det])));

    let (stop_tx, stop_rx) = oneshot::channel();
    let (ready_tx, ready_rx) = oneshot::channel();
    let mut out = Ready(Some(ready_tx));
    let (result, ()) = with_ephemeral_listeners(ephemeral_ports().0, async {
        let runtime = Box::pin(serve_with_detector(
            SonySource::new(Factory::new(vec![camera()])),
            &cfg,
            None,
            Box::pin(async {
                let _ = stop_rx.await;
            }),
            &mut out,
            None,
            Some(Box::new(detector)),
        ));

        tokio::join!(runtime, async {
            ready_rx.await.unwrap();
            for _ in 0..40 {
                if broker
                    .publishes
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(t, _, p)| t == "tethercam/events/person" && p.contains("\"start\""))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            stop_tx.send(()).unwrap();
        })
    })
    .await;
    result.unwrap();

    tokio::time::timeout(Duration::from_secs(3), broker.task)
        .await
        .unwrap()
        .unwrap();
    assert!(broker.disconnected.load(Ordering::SeqCst));
    assert!(clean_close_notify.load(Ordering::SeqCst));
    let recorded = broker.publishes.lock().unwrap();
    assert_mqtt_published(&recorded, "tethercam/availability", true, "online");
    assert_mqtt_published(
        &recorded,
        "homeassistant/event/",
        true,
        "\"platform\":\"event\"",
    );
    assert_mqtt_published(
        &recorded,
        "tethercam/events/person",
        false,
        "\"event_type\":\"start\"",
    );
    assert_mqtt_published(&recorded, "tethercam/availability", true, "offline");
}

async fn get_profiles_xml(cfg: &Config) -> String {
    let (code, xml) = http_digest_request(
        cfg,
        "POST",
        "/onvif/media_service",
        &soap_body(
            r#"xmlns:trt="http://www.onvif.org/ver10/media/wsdl""#,
            "<trt:GetProfiles/>",
        ),
    )
    .await;
    assert_eq!(code, 200, "{xml}");
    xml
}

fn expected_sps(cfg: &Config, width: u32, height: u32) -> Vec<u8> {
    use crate::media::{Encoder, EncoderConfig, Profile, SoftwareH264Encoder};
    SoftwareH264Encoder::configure(EncoderConfig {
        width,
        height,
        fps: cfg.streams.frame_rate,
        bitrate_bps: cfg.streams.bitrate,
        keyframe_interval: cfg.streams.frame_rate * 2,
        profile: Profile::Baseline,
    })
    .unwrap()
    .sps()
    .to_vec()
}

async fn connect_and_verify_h264(cfg: &Config, width: u32, height: u32) -> client::Client {
    use base64::Engine;
    let address = SocketAddr::new(cfg.rtsp_address, cfg.rtsp_port);
    let uri = format!("rtsp://{address}/live/main");
    let mut consumer = client::Client::open(address).await.unwrap();
    let challenge = rtsp_cmd(&mut consumer, cfg, 1, "OPTIONS", &uri, None, "").await;
    assert_eq!(challenge.status, 401);
    let nonce = client::nonce(challenge.header("www-authenticate").unwrap())
        .unwrap()
        .to_owned();
    let describe = rtsp_cmd(&mut consumer, cfg, 2, "DESCRIBE", &uri, Some(&nonce), "").await;
    assert_eq!(describe.status, 200);
    let sdp = String::from_utf8(describe.body).unwrap();
    let sps = expected_sps(cfg, width, height);
    let sps_b64 = base64::engine::general_purpose::STANDARD.encode(&sps);
    assert!(
        sdp.contains(&sps_b64),
        "SDP missing expected {width}x{height} SPS {sps_b64}: {sdp}"
    );
    let setup = rtsp_cmd(
        &mut consumer,
        cfg,
        3,
        "SETUP",
        &format!("{uri}/trackID=0"),
        Some(&nonce),
        "Transport: RTP/AVP/TCP;unicast;interleaved=0-1\r\n",
    )
    .await;
    assert_eq!(setup.status, 200);
    let session = setup
        .header("session")
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let play = rtsp_cmd(
        &mut consumer,
        cfg,
        4,
        "PLAY",
        &uri,
        Some(&nonce),
        &format!("Session: {session}\r\n"),
    )
    .await;
    assert_eq!(play.status, 200);
    let packets = tokio::time::timeout(Duration::from_secs(10), consumer.frame(96))
        .await
        .unwrap()
        .unwrap();
    let access_unit = client::annex_b(&packets).unwrap();
    assert!(crate::media::annexb::contains_idr(&access_unit));
    let actual_sps = crate::media::annexb::nal_units(&access_unit)
        .find(|n| crate::media::annexb::nal_unit_type(n) == Some(7))
        .unwrap();
    assert_eq!(actual_sps, sps.as_slice());
    consumer
}

async fn assert_rtsp_eof(mut consumer: client::Client) {
    use tokio::io::AsyncReadExt;
    let mut tail = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(5),
        consumer.socket.read_to_end(&mut tail),
    )
    .await
    .expect("old RTSP client must observe clean EOF promptly, not hang until session_timeout")
    .unwrap();
}

async fn verify_profile_and_h264(cfg: &Config, width: u32, height: u32) -> client::Client {
    let profiles = get_profiles_xml(cfg).await;
    assert!(
        profiles.contains(&format!("Width>{width}<"))
            && profiles.contains(&format!("Height>{height}<")),
        "expected {width}x{height} in {profiles}"
    );
    connect_and_verify_h264(cfg, width, height).await
}

#[tokio::test]
async fn live_resolution_change_reconfigures_rtsp_and_onvif_while_keeping_session_mqtt_and_pullpoint()
 {
    use crate::detect::{Detection, FakeDetector, NormalizedBox, ObjectClass};
    use crate::transport::sim::sony::sony_camera_with_live_view;

    let broker = start_mock_mqtt_broker().await;
    let mut cfg = cfg();
    cfg.streams.frame_rate = 10;
    configure_mqtt_events(&mut cfg, broker.addr, 0);
    cfg.detect.model_path = Some(std::path::PathBuf::from("unused"));
    cfg.detect.model_sha256 = Some("0".repeat(64));

    let det = Detection::new(
        ObjectClass::Person,
        0.92,
        NormalizedBox::new(0.2, 0.2, 0.6, 0.6).unwrap(),
    )
    .unwrap();
    let detector = FakeDetector::from_script((0..128).map(|_| Ok(vec![det])));

    let frame_3_2 = jpeg(1024, 680);
    let frame_16_9 = jpeg(1024, 576);
    let (cam, live_view) = sony_camera_with_live_view(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: frame_3_2.clone(),
        ..SonySimConfig::default()
    });
    let factory = Factory::new(vec![cam]);
    let released = Arc::clone(&factory.released);

    let logs = LogCapture::new();
    let (stop_tx, stop_rx) = oneshot::channel();
    let (ready_tx, ready_rx) = oneshot::channel();
    let mut out = Ready(Some(ready_tx));
    let (tx, ports) = ephemeral_ports();
    let (result, ()) = with_ephemeral_listeners(tx, async {
        let runtime = Box::pin(
            serve_with_detector(
                SonySource::new(factory),
                &cfg,
                None,
                Box::pin(async {
                    let _ = stop_rx.await;
                }),
                &mut out,
                None,
                Some(Box::new(detector)),
            )
            .with_subscriber(logs.dispatch()),
        );

        tokio::join!(runtime, async {
            ready_rx.await.unwrap();
            let cfg = bound_cfg(&cfg, &ports);
            let sub_path = create_pullpoint(&cfg).await;

            let client_1 = verify_profile_and_h264(&cfg, 1024, 680).await;

            // Transition 1: 1024x680 -> 1024x576 on the same live USB session.
            *live_view.lock().unwrap() = frame_16_9.clone();
            assert_rtsp_eof(client_1).await;
            let client_2 = verify_profile_and_h264(&cfg, 1024, 576).await;
            let (snap_code, snap_bytes) =
                http_digest_bytes(&cfg, "GET", "/onvif/snapshot/main", "").await;
            assert_eq!(snap_code, 200);
            assert_eq!(snap_bytes, frame_16_9);

            // Transition 2: 1024x576 -> 1024x680 back on the same live USB session.
            *live_view.lock().unwrap() = frame_3_2.clone();
            assert_rtsp_eof(client_2).await;
            let client_3 = verify_profile_and_h264(&cfg, 1024, 680).await;
            drop(client_3);

            // Original ONVIF PullPoint subscription is still valid and MQTT stayed connected.
            assert_eq!(pull_messages(&cfg, &sub_path, "PT0S").await.0, 200);
            assert!(!broker.disconnected.load(Ordering::SeqCst));

            // Counters show 2 seamless resolution changes and 0 camera reconnects/restarts.
            let status = get_status_json(&cfg).await;
            assert_eq!(
                status["resolution_changes"].as_u64().unwrap(),
                2,
                "{status}"
            );
            assert_eq!(status["reconnects"].as_u64().unwrap(), 0, "{status}");
            assert_eq!(status["session_restarts"].as_u64().unwrap(), 0, "{status}");
            assert_eq!(released.lock().unwrap().len(), 0);
            stop_tx.send(()).unwrap();
        })
    })
    .await;
    result.unwrap();

    tokio::time::timeout(Duration::from_secs(3), broker.task)
        .await
        .unwrap()
        .unwrap();
    assert!(broker.disconnected.load(Ordering::SeqCst));
    let published = broker.publishes.lock().unwrap();
    assert_eq!(
        published
            .iter()
            .filter(|(t, _, p)| t == "tethercam/availability" && p == "online")
            .count(),
        1
    );
    assert_mqtt_published(
        &published,
        "tethercam/events/person",
        false,
        "\"event_type\":\"start\"",
    );
    let logs = logs.text();
    assert_eq!(logs.matches("stream_resolution_changed").count(), 2);
    assert!(logs.contains("resolution_changes=2"));
    assert_eq!(released.lock().unwrap().len(), 1);
    assert_eq!(released.lock().unwrap()[0].reset_count(), 0);
}

#[tokio::test]
async fn invalid_mid_stream_resolution_still_fails_closed_and_closes_camera() {
    use crate::transport::sim::sony::sony_camera_with_live_view;

    let cfg = cfg();
    let (cam, live_view) = sony_camera_with_live_view(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: jpeg(32, 32),
        ..SonySimConfig::default()
    });
    let factory = Factory::new(vec![cam]);
    let released = Arc::clone(&factory.released);
    let (ready_tx, ready_rx) = oneshot::channel();
    let mut out = Ready(Some(ready_tx));
    let (tx, ports) = ephemeral_ports();
    let (result, ()) = with_ephemeral_listeners(tx, async {
        let runtime = Box::pin(serve(factory, &cfg, None, std::future::pending(), &mut out));
        tokio::join!(runtime, async {
            ready_rx.await.unwrap();
            let cfg = bound_cfg(&cfg, &ports);
            let client = connect_and_verify_h264(&cfg, 32, 32).await;
            // Odd dimensions fail H.264/MJPEG validation and must fail closed.
            *live_view.lock().unwrap() = jpeg(33, 33);
            assert_rtsp_eof(client).await;
        })
    })
    .await;
    assert!(matches!(result, Err(RunError::Pipeline(_))));
    let cameras = released.lock().unwrap();
    assert_eq!(cameras.len(), 1);
    assert_eq!(cameras[0].reset_count(), 0);
    assert_eq!(
        cameras[0].commands().last().unwrap().code,
        crate::ptp::session::code::CLOSE_SESSION
    );
}

async fn raw_http_status(cfg: &Config, request: &[u8]) -> u16 {
    use tokio::io::AsyncWriteExt;
    let mut raw = client::Client::open(SocketAddr::new(cfg.onvif_address, cfg.onvif_port))
        .await
        .unwrap();
    raw.socket.write_all(request).await.unwrap();
    raw.reply().await.unwrap().status
}

fn assert_event_still_recorded(
    recorded: &[(String, bool, String)], still_len: usize, logs: &LogCapture,
) {
    assert_mqtt_published(recorded, "tethercam/events/person", false, "\"start\"");
    let (_, still_retain, still_payload) = recorded
        .iter()
        .find(|(t, _, _)| t == "tethercam/events/still")
        .expect("expected MQTT publish on tethercam/events/still");
    assert!(!still_retain, "events/still must not be retained");
    let still_json: serde_json::Value = serde_json::from_str(still_payload).unwrap();
    assert_eq!(still_json["class"], "person");
    assert_eq!(still_json["width"], 64);
    assert_eq!(still_json["height"], 48);
    assert_eq!(still_json["bytes"], still_len);
    assert_eq!(still_json["snapshot_path"], "/tethercam/event-snapshot");
    assert!(logs.text().contains("event_stills_captured=1"));
}

#[tokio::test]
async fn end_to_end_event_still_capture_serves_http_status_and_mqtt_still_topic() {
    let broker = start_mock_mqtt_broker().await;
    let still = jpeg(64, 48);
    let sim = sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: jpeg(32, 32),
        still: still.clone(),
        ..SonySimConfig::default()
    });

    let mut cfg = cfg();
    configure_mqtt_events(&mut cfg, broker.addr, 1);
    cfg.detect.model_path = Some(std::path::PathBuf::from("unused"));
    cfg.detect.model_sha256 = Some("0".repeat(64));
    cfg.detect.capture_still_on_event = true;
    cfg.detect.still_cooldown_secs = 10;

    let det = |class, conf| {
        crate::detect::Detection::new(
            class,
            conf,
            crate::detect::NormalizedBox::new(0.1, 0.1, 0.5, 0.5).unwrap(),
        )
        .unwrap()
    };
    let person = det(crate::detect::ObjectClass::Person, 0.91);
    let vehicle = det(crate::detect::ObjectClass::Vehicle, 0.87);
    let detector = crate::detect::FakeDetector::from_script(
        std::iter::once(Ok(vec![person, vehicle])).chain((0..16).map(|_| Ok(vec![person]))),
    );

    let logs = LogCapture::new();
    let (stop_tx, stop_rx) = oneshot::channel();
    let (ready_tx, ready_rx) = oneshot::channel();
    let mut out = Ready(Some(ready_tx));
    let (tx, ports) = ephemeral_ports();
    let (result, ()) = with_ephemeral_listeners(tx, async {
        let runtime = Box::pin(
            serve_with_detector(
                SonySource::new(Factory::new(vec![sim])),
                &cfg,
                None,
                Box::pin(async {
                    let _ = stop_rx.await;
                }),
                &mut out,
                None,
                Some(Box::new(detector)),
            )
            .with_subscriber(logs.dispatch()),
        );

        tokio::join!(runtime, async {
            ready_rx.await.unwrap();
            let cfg = bound_cfg(&cfg, &ports);
            let post_status = raw_http_status(
                &cfg,
                b"POST /tethercam/event-snapshot HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
            assert_eq!(post_status, 405);

            for _ in 0..80 {
                if broker
                    .publishes
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(t, _, _)| t == "tethercam/events/still")
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }

            let (code, body) = http_digest_bytes(&cfg, "GET", "/tethercam/event-snapshot", "").await;
            assert_eq!(code, 200);
            assert_eq!(body, still);

            let status = get_status_json(&cfg).await;
            assert_eq!(status["event_stills_captured"].as_u64().unwrap(), 1);
            assert!(status["event_stills_skipped"].as_u64().unwrap() >= 1);
            assert_eq!(status["event_stills_failed"].as_u64().unwrap(), 0);
            assert_eq!(status["event_still"]["class"], "person");
            assert_eq!(status["event_still"]["width"], 64);
            assert_eq!(status["event_still"]["height"], 48);
            assert_eq!(status["event_still"]["bytes"], still.len());
            assert_eq!(status["event_still"]["in_flight"], false);
            stop_tx.send(()).unwrap();
        })
    })
    .await;
    result.unwrap();

    tokio::time::timeout(Duration::from_secs(3), broker.task)
        .await
        .unwrap()
        .unwrap();
    let recorded = broker.publishes.lock().unwrap();
    assert_event_still_recorded(&recorded, still.len(), &logs);
}

#[tokio::test]
async fn disabled_event_still_returns_404_and_omits_status_metadata() {
    let cfg_off = cfg();
    let (stop_tx, stop_rx) = oneshot::channel();
    let (ready_tx, ready_rx) = oneshot::channel();
    let mut out = Ready(Some(ready_tx));
    let (tx, ports) = ephemeral_ports();
    let (result, ()) = with_ephemeral_listeners(tx, async {
        let runtime = Box::pin(serve(
            Factory::new(vec![camera()]),
            &cfg_off,
            None,
            async {
                let _ = stop_rx.await;
            },
            &mut out,
        ));
        tokio::join!(runtime, async {
            ready_rx.await.unwrap();
            let cfg_off = bound_cfg(&cfg_off, &ports);
            let status_code = raw_http_status(
                &cfg_off,
                b"GET /tethercam/event-snapshot HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
            .await;
            assert_eq!(status_code, 404);
            let status = get_status_json(&cfg_off).await;
            assert!(status.get("event_still").is_none());
            stop_tx.send(()).unwrap();
        })
    })
    .await;
    result.unwrap();
}

#[tokio::test]
async fn movie_mode_event_still_refusal_keeps_rtsp_stream_alive() {
    let mut cfg_movie = cfg();
    cfg_movie.streams.frame_rate = 5;
    cfg_movie.detect.enabled = true;
    cfg_movie.detect.sample_interval_ms = 500;
    cfg_movie.detect.min_consecutive_hits = 1;
    cfg_movie.detect.model_path = Some(std::path::PathBuf::from("unused"));
    cfg_movie.detect.model_sha256 = Some("0".repeat(64));
    cfg_movie.detect.capture_still_on_event = true;
    cfg_movie.detect.still_cooldown_secs = 10;

    let sim = sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: jpeg(32, 32),
        shutter: crate::transport::sim::sony::Shutter::PressRefused(0x200F),
        ..SonySimConfig::default()
    });
    let det = crate::detect::Detection::new(
        crate::detect::ObjectClass::Person,
        0.92,
        crate::detect::NormalizedBox::new(0.1, 0.1, 0.5, 0.5).unwrap(),
    )
    .unwrap();
    let detector = crate::detect::FakeDetector::from_script((0..16).map(|_| Ok(vec![det])));

    let (stop_tx, stop_rx) = oneshot::channel();
    let (ready_tx, ready_rx) = oneshot::channel();
    let mut out = Ready(Some(ready_tx));
    let (tx, ports) = ephemeral_ports();
    let (result, ()) = with_ephemeral_listeners(tx, async {
        let runtime = Box::pin(serve_with_detector(
            SonySource::new(Factory::new(vec![sim])),
            &cfg_movie,
            None,
            Box::pin(async {
                let _ = stop_rx.await;
            }),
            &mut out,
            None,
            Some(Box::new(detector)),
        ));
        tokio::join!(runtime, async {
            ready_rx.await.unwrap();
            let cfg_movie = bound_cfg(&cfg_movie, &ports);
            let address = SocketAddr::new(cfg_movie.rtsp_address, cfg_movie.rtsp_port);
            let uri = format!("rtsp://{address}/live/main");
            let mut consumer = client::Client::open(address).await.unwrap();
            consumer.authenticate(&uri).await.unwrap();
            consumer.play(&uri).await.unwrap();

            // Receive live H.264 RTP frames continuously across the Movie-mode refusal.
            let mut frames_after_failure = 0_u32;
            let mut status = get_status_json(&cfg_movie).await;
            for _ in 0..40 {
                let packets = tokio::time::timeout(Duration::from_secs(5), consumer.frame(96))
                    .await
                    .unwrap()
                    .unwrap();
                assert_ne!(packets.len(), 0);
                status = get_status_json(&cfg_movie).await;
                frames_after_failure +=
                    u32::from(status["event_stills_failed"].as_u64().unwrap() >= 1);
                if frames_after_failure >= 2 {
                    break;
                }
            }
            assert!(frames_after_failure >= 2);
            assert_eq!(status["camera"], "ready");
            assert_eq!(status["session_restarts"].as_u64().unwrap(), 0);
            assert_eq!(status["event_stills_captured"].as_u64().unwrap(), 0);
            assert_eq!(status["event_still"]["in_flight"], false);
            // Still empty -> authenticated GET returns 404.
            let (code, _) =
                http_digest_bytes(&cfg_movie, "GET", "/tethercam/event-snapshot", "").await;
            assert_eq!(code, 404);
            stop_tx.send(()).unwrap();
        })
    })
    .await;
    result.unwrap();
}

struct CaptureReady {
    ready: Option<oneshot::Sender<()>>,
    buf: Vec<u8>,
}

impl Write for CaptureReady {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.buf.extend_from_slice(bytes);
        if bytes.starts_with(b"Serving")
            && let Some(tx) = self.ready.take()
        {
            let _ = tx.send(());
        }
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn still_stream_test_config() -> Config {
    let mut cfg = cfg();
    cfg.streams.frame_rate = 10;
    cfg.streams.h264 = true;
    cfg.streams.mjpeg = true;
    cfg.streams.capture_mode = crate::config::CaptureMode::Still;
    cfg.streams.allow_shutter_stream = crate::config::ShutterStreamConsent::Allowed;
    cfg.streams.still_interval_ms = 2_000;
    cfg.streams.still_stream_max_width = 320;
    cfg.streams.still_stream_max_height = 240;
    cfg.detect.enabled = true;
    cfg.detect.sample_interval_ms = 500;
    cfg.detect.min_consecutive_hits = 1;
    cfg.detect.model_path = Some(std::path::PathBuf::from("unused"));
    cfg.detect.model_sha256 = Some("0".repeat(64));
    // Redundant event-still shutter actuations must be skipped cleanly in Still stream mode.
    cfg.detect.capture_still_on_event = true;
    cfg.detect.still_cooldown_secs = 10;
    cfg
}

async fn verify_still_stream_mjpeg_and_snapshot(cfg: &Config, expected_still: &[u8]) {
    let address = SocketAddr::new(cfg.rtsp_address, cfg.rtsp_port);
    let mjpeg_uri = format!("rtsp://{address}/live/mjpeg");
    let mut mjpeg_client = client::Client::open(address).await.unwrap();
    mjpeg_client.authenticate(&mjpeg_uri).await.unwrap();
    mjpeg_client.play(&mjpeg_uri).await.unwrap();
    let mjpeg_packets = tokio::time::timeout(Duration::from_secs(5), mjpeg_client.frame(26))
        .await
        .unwrap()
        .unwrap();
    assert_ne!(mjpeg_packets.len(), 0);
    drop(mjpeg_client);

    let (snap_code, snap_bytes) = http_digest_bytes(cfg, "GET", "/onvif/snapshot/main", "").await;
    assert_eq!(snap_code, 200);
    assert_eq!(snap_bytes, expected_still);
}

#[tokio::test]
async fn still_stream_warns_downscales_serves_cached_snapshot_skips_event_stills_and_falls_back_in_movie_mode()
 {
    use crate::transport::sim::sony::{Shutter, sony_camera_with_controls};

    let cfg = still_stream_test_config();
    let still_640 = jpeg(640, 480);
    let (sim, controls) = sony_camera_with_controls(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: jpeg(64, 48),
        still: still_640.clone(),
        shutter: Shutter::Works,
        ..SonySimConfig::default()
    });
    let det = crate::detect::Detection::new(
        crate::detect::ObjectClass::Person,
        0.92,
        crate::detect::NormalizedBox::new(0.1, 0.1, 0.5, 0.5).unwrap(),
    )
    .unwrap();
    let detector = crate::detect::FakeDetector::from_script((0..32).map(|_| Ok(vec![det])));

    let logs = LogCapture::new();
    let (stop_tx, stop_rx) = oneshot::channel();
    let (ready_tx, ready_rx) = oneshot::channel();
    let mut out = CaptureReady {
        ready: Some(ready_tx),
        buf: Vec::new(),
    };
    let (tx, ports) = ephemeral_ports();
    let (result, ()) = with_ephemeral_listeners(tx, async {
        let runtime = Box::pin(serve_with_detector(
            SonySource::new(Factory::new(vec![sim])),
            &cfg,
            None,
            Box::pin(async {
                let _ = stop_rx.await;
            }),
            &mut out,
            None,
            Some(Box::new(detector)),
        ))
        .with_subscriber(logs.dispatch());

        tokio::join!(runtime, async {
            ready_rx.await.unwrap();
            let cfg = bound_cfg(&cfg, &ports);
            assert_eq!(
                controls
                    .shutter_presses
                    .load(std::sync::atomic::Ordering::Relaxed),
                0
            );
            let event_snap_code = raw_http_status(
                &cfg,
                b"GET /tethercam/event-snapshot HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
            .await;
            assert_eq!(event_snap_code, 404);

            let address = SocketAddr::new(cfg.rtsp_address, cfg.rtsp_port);
            let uri = format!("rtsp://{address}/live/main");
            let mut initial = client::Client::open(address).await.unwrap();
            initial.authenticate(&uri).await.unwrap();
            initial.play(&uri).await.unwrap();
            assert_rtsp_eof(initial).await;

            let client_still = verify_profile_and_h264(&cfg, 320, 240).await;
            verify_still_stream_mjpeg_and_snapshot(&cfg, &still_640).await;

            let status = get_status_json(&cfg).await;
            assert_eq!(status["capture_mode"], "still");
            assert_eq!(status["still_stream_fallback"], false);
            assert_eq!(status["resolution_changes"].as_u64().unwrap(), 1);
            assert_eq!(status["event_stills_captured"].as_u64().unwrap(), 0);
            assert_eq!(status["inference_errors"].as_u64().unwrap(), 0);

            *controls.shutter.lock().unwrap() = Shutter::PressRefused(0x200F);
            assert_rtsp_eof(client_still).await;

            let client_fallback = verify_profile_and_h264(&cfg, 64, 48).await;
            drop(client_fallback);
            let status = get_status_json(&cfg).await;
            assert_eq!(status["capture_mode"], "still");
            assert_eq!(status["still_stream_fallback"], true);
            assert_eq!(status["session_restarts"].as_u64().unwrap(), 0);
            assert_eq!(status["resolution_changes"].as_u64().unwrap(), 2);
            assert_eq!(status["event_stills_captured"].as_u64().unwrap(), 0);

            stop_tx.send(()).unwrap();
        })
    })
    .await;
    result.unwrap();

    let notice = String::from_utf8(out.buf).unwrap();
    assert!(notice.contains("Silent Shooting"), "{notice}");
    assert!(notice.contains("mechanical shutter wear"), "{notice}");
    assert!(notice.contains("A7 III"), "{notice}");
    let log_text = logs.text();
    assert!(
        log_text.contains("still_stream_shutter_warning"),
        "{log_text}"
    );
    assert!(
        log_text.contains("event_still_skipped_still_stream_mode"),
        "{log_text}"
    );
    assert!(
        log_text.contains("still_stream_fallback_live_view"),
        "{log_text}"
    );
}

#[tokio::test]
async fn serve_source_streams_non_sony_raw_yuyv_downscaled_by_streams_max_dims() {
    use crate::supervisor::testing::{FakeCamera, FakeSource, yuyv_payload};

    for (src_w, src_h) in [(1_920_u32, 1_080_u32), (3_840, 2_160)] {
        let mut cfg = cfg();
        cfg.streams.max_width = Some(1_280);
        cfg.streams.max_height = Some(720);
        cfg.streams.h264 = true;
        cfg.streams.mjpeg = true;

        let mut cam = FakeCamera::new(vec![yuyv_payload(src_w, src_h)]);
        cam.negotiated_format = Some(format!("{src_w}x{src_h} YUYV @ 15fps"));
        let source = FakeSource::new(vec![cam]);
        let released = Arc::clone(&source.released);

        let (stop_tx, stop_rx) = oneshot::channel();
        let (ready_tx, ready_rx) = oneshot::channel();
        let mut out = CaptureReady {
            ready: Some(ready_tx),
            buf: Vec::new(),
        };
        let (tx, ports) = ephemeral_ports();
        let (result, ()) = with_ephemeral_listeners(tx, async {
            let runtime = Box::pin(serve_source(
                source,
                &cfg,
                None,
                async {
                    let _ = stop_rx.await;
                },
                &mut out,
            ));

            tokio::join!(runtime, async {
                ready_rx.await.unwrap();
                let cfg = bound_cfg(&cfg, &ports);

                // ONVIF GetProfiles advertises 1280x720 and RTSP /live/main streams a real 1280x720 H.264 IDR.
                let rtsp_client = verify_profile_and_h264(&cfg, 1_280, 720).await;
                drop(rtsp_client);

                // Snapshot endpoint encodes the raw YUYV payload into a valid JPEG off-actor.
                let (status, snap) =
                    http_digest_bytes(&cfg, "GET", "/onvif/snapshot/main", "").await;
                assert_eq!(status, 200);
                assert_eq!(
                    crate::media::JpegDecoder::dimensions(&snap),
                    Ok((src_w, src_h))
                );

                stop_tx.send(()).unwrap();
            })
        })
        .await;
        let source = result.unwrap();
        assert_eq!(source.released.lock().unwrap().len(), 1);
        assert_eq!(released.lock().unwrap().len(), 1);
    }
}

#[tokio::test]
async fn still_stream_startup_notice_write_failure_returns_output_error() {
    let mut cfg_fail_out = still_stream_test_config();
    cfg_fail_out.detect.enabled = false;
    cfg_fail_out.detect.capture_still_on_event = false;
    let mut fail_out = LineFailure::new("WARNING:", false);
    let err = Box::pin(with_ephemeral_listeners(
        ephemeral_ports().0,
        serve(
            Factory::new(Vec::new()),
            &cfg_fail_out,
            None,
            std::future::pending::<()>(),
            &mut fail_out,
        ),
    ))
    .await
    .err()
    .unwrap();
    assert!(matches!(err, RunError::Output(_)));
}

async fn verify_dual_stream_onvif_and_sub_rtsp(cfg: &Config) {
    use crate::media::{Encoder, EncoderConfig, Profile, SoftwareH264Encoder};
    use base64::Engine;

    let profiles = get_profiles_xml(cfg).await;
    assert!(profiles.contains("token=\"main\""), "{profiles}");
    assert!(profiles.contains("token=\"sub\""), "{profiles}");
    assert!(!profiles.contains("token=\"mjpeg\""), "{profiles}");

    let (code, sub_profile) = http_digest_request(
        cfg,
        "POST",
        "/onvif/media_service",
        &soap_body(
            r#"xmlns:trt="http://www.onvif.org/ver10/media/wsdl""#,
            "<trt:GetProfile><trt:ProfileToken>sub</trt:ProfileToken></trt:GetProfile>",
        ),
    )
    .await;
    assert_eq!(code, 200, "{sub_profile}");
    assert!(sub_profile.contains("<tt:Width>320</tt:Width>"));
    assert!(sub_profile.contains("<tt:Height>240</tt:Height>"));
    assert!(sub_profile.contains("<tt:FrameRateLimit>10</tt:FrameRateLimit>"));
    assert!(sub_profile.contains("<tt:BitrateLimit>400</tt:BitrateLimit>"));

    let (code, sub_uri_xml) = http_digest_request(
        cfg,
        "POST",
        "/onvif/media_service",
        &soap_body(
            r#"xmlns:trt="http://www.onvif.org/ver10/media/wsdl""#,
            "<trt:GetStreamUri><trt:ProfileToken>sub</trt:ProfileToken></trt:GetStreamUri>",
        ),
    )
    .await;
    assert_eq!(code, 200, "{sub_uri_xml}");
    assert!(sub_uri_xml.contains("/live/sub</tt:Uri>"), "{sub_uri_xml}");

    let (code, encoders_xml) = http_digest_request(
        cfg,
        "POST",
        "/onvif/media_service",
        &soap_body(
            r#"xmlns:trt="http://www.onvif.org/ver10/media/wsdl""#,
            "<trt:GetVideoEncoderConfigurations/>",
        ),
    )
    .await;
    assert_eq!(code, 200, "{encoders_xml}");
    assert!(encoders_xml.contains("token=\"video_encoder_main\""));
    assert!(encoders_xml.contains("token=\"video_encoder_sub\""));

    let address = SocketAddr::new(cfg.rtsp_address, cfg.rtsp_port);
    let sub_uri = format!("rtsp://{address}/live/sub");
    let mut sub_client = client::Client::open(address).await.unwrap();
    sub_client.authenticate(&sub_uri).await.unwrap();
    let describe = sub_client.request("DESCRIBE", &sub_uri, "").await.unwrap();
    assert_eq!(describe.status, 200);
    let sub_sdp = String::from_utf8(describe.body).unwrap();
    let sub_sps = SoftwareH264Encoder::configure(EncoderConfig {
        width: 320,
        height: 240,
        fps: 10,
        bitrate_bps: 400_000,
        keyframe_interval: 20,
        profile: Profile::Baseline,
    })
    .unwrap()
    .sps()
    .to_vec();
    assert!(sub_sdp.contains(&base64::engine::general_purpose::STANDARD.encode(&sub_sps)));
    sub_client.play(&sub_uri).await.unwrap();
    let pkt = tokio::time::timeout(Duration::from_secs(10), sub_client.frame(96))
        .await
        .unwrap()
        .unwrap();
    let au = client::annex_b(&pkt).unwrap();
    assert!(crate::media::annexb::contains_idr(&au));
    let actual_sps = crate::media::annexb::nal_units(&au)
        .find(|n| crate::media::annexb::nal_unit_type(n) == Some(7))
        .unwrap();
    assert_eq!(actual_sps, sub_sps.as_slice());

    // Camera disconnects and reconnects at 640x360 -> sub reconfigures to 320x176.
    assert_rtsp_eof(sub_client).await;
    let updated_profiles = get_profiles_xml(cfg).await;
    assert!(updated_profiles.contains("<tt:Width>640</tt:Width>"));
    assert!(updated_profiles.contains("<tt:Height>360</tt:Height>"));
    assert!(updated_profiles.contains("<tt:Width>320</tt:Width>"));
    assert!(updated_profiles.contains("<tt:Height>176</tt:Height>"));
}

#[tokio::test]
async fn dual_stream_mounts_onvif_profiles_and_live_reconfigure_work_independently() {
    let mut cfg = cfg();
    cfg.streams.h264 = true;
    cfg.streams.mjpeg = false;
    cfg.streams.sub.enabled = true;
    cfg.streams.sub.max_width = 320;
    cfg.streams.sub.max_height = 240;
    cfg.streams.sub.bitrate = 400_000;
    cfg.streams.sub.frame_rate = 10;

    let sim_for = |width, height| SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: jpeg(width, height),
        ..SonySimConfig::default()
    };
    let mut first = sony_camera(sim_for(640, 480));
    first.inject(
        crate::transport::Endpoint::BulkOut,
        30,
        crate::transport::sim::Fault::Disconnect,
    );
    let second = sony_camera(sim_for(640, 360));

    let logs = LogCapture::new();
    let (stop_tx, stop_rx) = oneshot::channel();
    let (ready_tx, ready_rx) = oneshot::channel();
    let mut out = Ready(Some(ready_tx));
    let (tx, ports) = ephemeral_ports();
    let (result, ()) = with_ephemeral_listeners(tx, async {
        let runtime = Box::pin(
            serve(
                Factory::new(vec![first, second]),
                &cfg,
                None,
                async {
                    let _ = stop_rx.await;
                },
                &mut out,
            )
            .with_subscriber(logs.dispatch()),
        );

        tokio::join!(runtime, async {
            ready_rx.await.unwrap();
            let cfg = bound_cfg(&cfg, &ports);
            verify_dual_stream_onvif_and_sub_rtsp(&cfg).await;
            stop_tx.send(()).unwrap();
        })
    })
    .await;
    result.unwrap();
    let log_text = logs.text();
    assert!(log_text.contains("event=\"runtime_ready\""), "{log_text}");
    assert!(log_text.contains("encoder=\"software\""), "{log_text}");
    assert!(log_text.contains("sub_encoder=\"software\""), "{log_text}");
}

#[cfg(feature = "test-support")]
#[tokio::test]
async fn serve_source_ephemeral_reports_bound_loopback_addresses() {
    use crate::supervisor::testing::{FakeCamera, FakeSource, yuyv_payload};

    let mut config = cfg();
    config.rtsp_port = 1;
    config.onvif_port = 2;
    let source = FakeSource::new(vec![FakeCamera::new(vec![yuyv_payload(64, 48)])]);
    let (addr_tx, addr_rx) = oneshot::channel();
    let (stop_tx, stop_rx) = oneshot::channel();
    let mut out = io::sink();

    let runtime = Box::pin(super::serve_source_ephemeral(
        source,
        &config,
        async {
            let _ = stop_rx.await;
        },
        &mut out,
        addr_tx,
    ));

    let (result, ()) = tokio::join!(runtime, async {
        let (rtsp_addr, onvif_addr) = addr_rx.await.unwrap();
        assert_ne!(rtsp_addr.port(), 0);
        assert_ne!(onvif_addr.port(), 0);
        stop_tx.send(()).unwrap();
    });
    assert!(result.is_ok());
}

#[tokio::test]
async fn serve_source_attached_reuses_prebound_listeners_and_activates_discovery_handle() {
    use crate::onvif::discovery::{
        Clock, Config as DiscConfig, Dispatcher, DispatcherConfig, EndpointReference, Entropy,
        Error as DiscError, Interface, ServiceAddress, Transport,
    };
    use crate::supervisor::testing::{FakeCamera, FakeSource, yuyv_payload};
    use std::net::Ipv4Addr;

    struct NoopTransport;
    impl Transport for NoopTransport {
        fn recv(
            &mut self, _buf: &mut [u8], _timeout: Duration,
        ) -> Result<Option<crate::onvif::discovery::Datagram>, DiscError> {
            Ok(None)
        }
        fn send(
            &mut self, _interface: usize, _dest: SocketAddr, _payload: &[u8],
        ) -> Result<(), DiscError> {
            Ok(())
        }
    }
    struct FixedEntropy(u64);
    impl Entropy for FixedEntropy {
        fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(1);
            self.0
        }
    }
    struct NowClock;
    impl Clock for NowClock {
        fn now(&self) -> std::time::Instant {
            std::time::Instant::now()
        }
    }

    let rtsp_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let onvif_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let rtsp_addr = rtsp_listener.local_addr().unwrap();
    let onvif_addr = onvif_listener.local_addr().unwrap();

    let mut config = cfg();
    config.rtsp_address = rtsp_addr.ip();
    config.rtsp_port = rtsp_addr.port();
    config.onvif_address = onvif_addr.ip();
    config.onvif_port = onvif_addr.port();

    let d_cfg = DispatcherConfig::new(vec![
        DiscConfig::new(
            EndpointReference::from_uuid(config.endpoint_uuid),
            vec!["onvif://www.onvif.org/Profile/Streaming".into()],
            vec![Interface {
                addr: Ipv4Addr::LOCALHOST.into(),
                prefix_len: 8,
                index: 0,
            }],
            ServiceAddress {
                port: onvif_addr.port(),
                path: "/onvif/device_service".into(),
            },
        )
        .unwrap(),
    ])
    .unwrap();
    let (mut disp, mut handles) = Dispatcher::new(d_cfg, FixedEntropy(0), NoopTransport, NowClock);
    disp.step(Duration::ZERO).unwrap();
    let mut e = FixedEntropy(0);
    assert_eq!(e.next_u64(), 1);
    let _ = NowClock.now();
    NoopTransport
        .send(0, "127.0.0.1:9".parse().unwrap(), b"")
        .unwrap();
    let handle = handles.pop().unwrap();
    let observer = handle.state_handle();
    let state_label = || match observer.load(std::sync::atomic::Ordering::Acquire) {
        0 => "dormant",
        1 => "active",
        _ => "stopped",
    };
    assert_eq!(state_label(), "dormant");

    let (ready, ready_rx) = oneshot::channel();
    let mut out = Ready(Some(ready));
    let source = FakeSource::new(vec![FakeCamera::new(vec![yuyv_payload(64, 48)])]);
    let runtime = Box::pin(super::serve_source_attached(
        source,
        &config,
        None,
        Box::pin(async {
            ready_rx.await.unwrap();
            assert_eq!(state_label(), "active");
            let status_http = tokio::net::TcpStream::connect(onvif_addr).await;
            assert!(status_http.is_ok(), "ONVIF pre-bound socket did not accept");
            let rtsp_tcp = tokio::net::TcpStream::connect(rtsp_addr).await;
            assert!(rtsp_tcp.is_ok(), "RTSP pre-bound socket did not accept");
        }),
        &mut out,
        super::RuntimeAttachments {
            listeners: Some((rtsp_listener, onvif_listener)),
            discovery_handle: Some(handle),
        },
    ));
    runtime.await.unwrap();
    assert_eq!(state_label(), "stopped");
}

#[tokio::test]
async fn detect_task_error_in_serve_started_triggers_shutdown_and_returns_error() {
    let mut cfg = cfg();
    cfg.rtsp_port = 0;
    cfg.onvif_port = 0;

    // Both `None` and `Some(Ok(()))` complete cleanly on shutdown without erroring.
    for detect in [None, Some(Box::pin(async { Ok(()) }) as DetectTask<'_>)] {
        let (_actor, control) = actor_control();
        let (listeners, http) = start_listeners(&cfg, &control, None).await.unwrap();
        let mut shutdown: Shutdown<'_> = Box::pin(std::future::ready(()));
        let mut out = Vec::new();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            serve_started(
                &cfg,
                &control,
                None,
                None,
                detect,
                &mut shutdown,
                &mut out,
                listeners,
            ),
        )
        .await
        .expect("shutdown must end serve_started");
        drop(http);
        assert!(control.stopping());
        assert!(result.is_ok());
    }

    // `Some(Err(_))` triggers shutdown even while the external shutdown future stays pending.
    let (_actor, control) = actor_control();
    let (listeners, http) = start_listeners(&cfg, &control, None).await.unwrap();
    let mut shutdown: Shutdown<'_> = Box::pin(std::future::pending());
    let mut out = Vec::new();
    let detect: DetectTask<'_> = Box::pin(async { Err(RunError::Worker) });
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        serve_started(
            &cfg,
            &control,
            None,
            None,
            Some(detect),
            &mut shutdown,
            &mut out,
            listeners,
        ),
    )
    .await
    .expect("detect failure must trigger shutdown");
    drop(http);
    assert!(control.stopping());
    assert!(matches!(result, Err(RunError::Worker)));
}

#[tokio::test(flavor = "current_thread")]
async fn worker_result_and_prepare_detection_handle_offload_and_shape_verification() {
    assert!(
        worker_result::<Result<(), RunError>>(Ok(Ok(())))
            .unwrap()
            .is_ok()
    );
    assert!(matches!(
        worker_result::<Result<(), RunError>>(Ok(Err(RunError::DetectionModel))),
        Ok(Err(RunError::DetectionModel))
    ));
    let aborted = tokio::spawn(std::future::pending::<Result<(), RunError>>());
    aborted.abort();
    assert!(matches!(
        worker_result(aborted.await),
        Err(RunError::Worker)
    ));

    let control = control();
    let mut cfg = cfg();
    cfg.detect.enabled = true;

    #[cfg(feature = "detect-onnx")]
    {
        use crate::config::DetectModelFormat;

        let (model_bytes, model_sha) = crate::detect::onnx::synthetic_nanodet_model();
        let dir = tempfile::tempdir().unwrap();
        let model_path = dir.path().join("nanodet.onnx");
        std::fs::write(&model_path, &model_bytes).unwrap();
        cfg.detect.model_path = Some(model_path);
        cfg.detect.model_sha256 = Some(model_sha);
        cfg.detect.model_format = DetectModelFormat::NanoDetPlus320;

        assert!(RunError::preflight_detection(&cfg.detect).is_ok());
        assert!(
            prepare_detection(&cfg, &control, None, None)
                .await
                .unwrap()
                .is_some()
        );

        cfg.detect.model_format = DetectModelFormat::NanoDetPlus416;
        assert!(matches!(
            RunError::preflight_detection(&cfg.detect),
            Err(RunError::DetectionModel)
        ));
        assert!(matches!(
            prepare_detection(&cfg, &control, None, None).await,
            Err(RunError::DetectionModel)
        ));
    }

    #[cfg(not(feature = "detect-onnx"))]
    {
        assert!(matches!(
            RunError::preflight_detection(&cfg.detect),
            Err(RunError::DetectionUnavailable)
        ));
        assert!(matches!(
            prepare_detection(&cfg, &control, None, None).await,
            Err(RunError::DetectionUnavailable)
        ));
    }
}
