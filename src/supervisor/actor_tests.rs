//! Deterministic session lifecycle, snapshots and reconnect tests.
//!
//! References:
//! - `docs/architecture.md`, CLI and supervisor contract

#[test]
fn snapshots_accept_jpeg_but_never_label_raw_objects_as_jpeg() {
    let logs = LogCapture::new();
    tracing::dispatcher::with_default(&logs.dispatch(), || {
        for (format, data) in [
            (0x3801, vec![0xff, 0xd8, 0xff, 0xd9]),
            (0x3000, vec![0xff, 0xd8]),
            (0x3801, b"synthetic-snapshot-secret".to_vec()),
        ] {
            let image = StillObject {
                object_format: format,
                data: data.clone(),
            };
            let result = snapshot_image(image);
            assert_eq!(
                result.is_ok(),
                format == 0x3801 && data.starts_with(&[0xff, 0xd8])
            );
        }
    });
    let logs = logs.text();
    assert_eq!(logs.matches("snapshot_format_rejected").count(), 2);
    assert!(!logs.contains("[255, 216"));
    assert!(!logs.contains("synthetic-snapshot-secret"));
}

proptest::proptest! {
    #[test]
    fn snapshot_bytes_never_panic(data in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..4096), format in proptest::prelude::any::<u16>()) {
        let _ = snapshot_image(StillObject { object_format: format, data });
    }
}

#[tokio::test]
async fn raw_snapshot_rejection_falls_back_to_live_view_and_keeps_the_session() {
    let live = crate::supervisor::testing::jpeg(32, 32);
    let sim = sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: live.clone(),
        still: vec![1, 2, 3],
        ..SonySimConfig::default()
    });
    let (actor, control) = actor(Factory::new(vec![sim]));
    let actor = actor.with_still_snapshots(true);
    let (factory, ()) = tokio::join!(Box::pin(actor.run()), async {
        ready(&control).await;
        for _ in 0..2 {
            let control = control.clone();
            assert_eq!(
                tokio::task::spawn_blocking(move || control.snapshot("main"))
                    .await
                    .unwrap(),
                Ok(live.clone())
            );
        }
        let counts = control.counters();
        assert_eq!(
            (
                counts.snapshots_served,
                counts.snapshots_refused,
                counts.snapshots_fallback
            ),
            (2, 0, 2)
        );
        assert!(format!("{:?}", control.status()).contains("Ready"));
        control.shutdown();
    });
    assert_eq!(factory.factory.released.lock().unwrap().len(), 1);
    assert_eq!(factory.factory.released.lock().unwrap()[0].reset_count(), 0);
}

#[tokio::test]
async fn stop_during_an_in_flight_frame_finishes_retries_then_closes() {
    let (actor, control) = actor(Factory::new(vec![sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_denied: 2,
        ..SonySimConfig::default()
    })]));
    let (factory, ()) = tokio::join!(Box::pin(actor.run()), async {
        tokio::time::sleep(Duration::from_millis(1)).await;
        control.shutdown();
    });
    let cameras = factory.factory.released.lock().unwrap();
    assert_eq!(cameras[0].reset_count(), 0);
    assert_eq!(
        cameras[0].commands().last().unwrap().code,
        crate::ptp::session::code::CLOSE_SESSION
    );
    assert!(
        cameras[0]
            .commands()
            .iter()
            .filter(|c| c.code == 0x1009)
            .count()
            >= 3
    );
}

#[tokio::test(start_paused = true)]
async fn frame_event_and_telemetry_transport_failures_reconnect_without_cancellation() {
    use crate::transport::sim::sony::Priority;
    use crate::transport::{Endpoint, sim::Fault};
    let cfg = SonySimConfig {
        priority: Priority::Absent,
        warmup_reads: 0,
        live_view_jpeg: crate::supervisor::testing::jpeg(32, 32),
        ..SonySimConfig::default()
    };
    let (baseline, control) = actor(Factory::new(vec![sony_camera(cfg.clone())]));
    let (baseline, ()) = tokio::join!(Box::pin(baseline.run()), async {
        ready(&control).await;
        control.shutdown();
    });
    let startup_commands = baseline.factory.released.lock().unwrap()[0]
        .commands()
        .len()
        - 1;
    for mode in 0..3 {
        let mut camera = sony_camera(cfg.clone());
        let (endpoint, after) = if mode == 1 {
            (Endpoint::InterruptIn, 0)
        } else {
            (Endpoint::BulkOut, startup_commands)
        };
        camera.inject(endpoint, after, Fault::Disconnect);
        let mut factory = Factory::new(vec![camera]);
        if mode == 0 {
            for _ in 0..8 {
                factory.steps.push_front(Ok(None));
            }
        }
        let pauses = Arc::clone(&factory.pauses);
        let (actor, control) = super::tests::actor(factory);
        let (factory, ()) = tokio::join!(Box::pin(actor.run()), async {
            ready(&control).await;
            let mut status = control.status.clone();
            status.borrow_and_update();
            if mode == 0 {
                control.demand.send_replace([1, 0, 0]);
            }
            status.changed().await.unwrap();
            assert_eq!(*status.borrow(), CameraStatus::Disconnected);
            assert_eq!(
                pauses.lock().unwrap().last(),
                Some(&Duration::from_millis(100))
            );
            control.shutdown();
        });
        assert_eq!(factory.factory.released.lock().unwrap().len(), 1);
        assert_eq!(factory.factory.released.lock().unwrap()[0].reset_count(), 0);
    }
}

use crate::transport::sim::sony::LiveViewMode;

#[tokio::test(start_paused = true)]
async fn readiness_and_first_frame_errors_close_before_retry() {
    let unsupported = sony_camera(SonySimConfig {
        live_view: LiveViewMode::Unsupported,
        ..SonySimConfig::default()
    });
    let (actor, control) = actor(Factory::new(vec![unsupported, camera()]));
    let (factory, ()) = tokio::join!(Box::pin(actor.run()), async {
        ready(&control).await;
        control.shutdown();
    });
    assert_eq!(factory.factory.released.lock().unwrap().len(), 2);
    let (mut actor, control) = super::tests::actor(Factory::new(vec![camera()]));
    actor.source.sony.live_view_timeout = Duration::ZERO;
    let released = Arc::clone(&actor.source.factory.released);
    let (factory, ()) = tokio::join!(Box::pin(actor.run()), async {
        tokio::time::sleep(Duration::from_millis(1)).await;
        assert_eq!(released.lock().unwrap().len(), 1);
        control.shutdown();
    });
    assert_eq!(factory.factory.released.lock().unwrap()[0].reset_count(), 0);
}

#[tokio::test]
async fn stop_during_readiness_finishes_the_operation_then_closes() {
    let (actor, control) = actor(Factory::new(vec![sony_camera(SonySimConfig::default())]));
    let (factory, ()) = tokio::join!(Box::pin(actor.run()), async {
        tokio::time::sleep(Duration::from_millis(1)).await;
        control.shutdown();
    });
    let cameras = factory.factory.released.lock().unwrap();
    assert_eq!(
        cameras[0].commands().last().unwrap().code,
        crate::ptp::session::code::CLOSE_SESSION
    );
    assert_eq!(cameras[0].reset_count(), 0);
}

#[tokio::test(start_paused = true)]
async fn shutdown_does_not_cancel_a_shutter_wait_or_skip_release() {
    let no_image = sony_camera(SonySimConfig {
        warmup_reads: 0,
        shutter: Shutter::NoImage,
        ..SonySimConfig::default()
    });
    let (mut actor, control) = actor(Factory::new(vec![no_image]));
    actor.state.still_snapshots.store(true, Ordering::Relaxed);
    actor.source.sony.capture_timeout = Duration::from_millis(100);
    actor.source.sony.poll_interval = Duration::from_millis(10);
    let (factory, ()) = tokio::join!(
        Box::pin(
            actor
                .with_clock(|| tokio::time::Instant::now().into_std())
                .run()
        ),
        async {
            ready(&control).await;
            let (reply, result) = blocking::sync_channel(1);
            control.snapshots.try_send(reply).unwrap();
            tokio::time::sleep(Duration::from_millis(1)).await;
            control.shutdown();
            tokio::time::sleep(Duration::from_millis(110)).await;
            assert!(result.try_recv().unwrap().is_err());
        }
    );
    let cameras = factory.factory.released.lock().unwrap();
    let camera = &cameras[0];
    assert_eq!(camera.reset_count(), 0);
    assert_eq!(
        camera.commands().last().unwrap().code,
        crate::ptp::session::code::CLOSE_SESSION
    );
    let controls: Vec<_> = camera
        .commands()
        .iter()
        .filter(|c| c.code == crate::sony::op::SDIO_CONTROL_DEVICE)
        .collect();
    assert_eq!(controls.len(), 4); // half/full press, then both releases before close
    assert_eq!(
        camera
            .received_data()
            .iter()
            .rev()
            .take(2)
            .cloned()
            .collect::<Vec<_>>(),
        vec![vec![1, 0], vec![1, 0]]
    );
}

fn session_frame(jpeg: Vec<u8>) -> SessionFrame {
    SessionFrame {
        session_gen: 1,
        payload: jpeg_payload_from_bytes(Arc::from(jpeg)),
    }
}

#[test]
fn snapshot_reply_timeout_does_not_cancel_the_queued_operation() {
    let (actor, control) = actor(Factory::new(Vec::new()));
    assert_eq!(control.request_snapshot(Duration::ZERO), Err(SnapshotError));
    actor
        .state
        .frames
        .send_replace(Some(session_frame(vec![1_u8])));
    assert_eq!(control.request_snapshot(Duration::ZERO), Err(SnapshotError));
}

use tracing::instrument::WithSubscriber;

use super::*;
use crate::supervisor::testing::{Factory, LogCapture, camera};
use crate::transport::sim::sony::{Shutter, SonySimConfig, sony_camera};

fn actor(factory: Factory) -> (Supervisor<SonySource<Factory>>, Control) {
    Supervisor::new(
        factory,
        SonyConfig::default(),
        SessionConfig::default(),
        Duration::from_millis(10),
    )
    .unwrap()
}

async fn ready(control: &Control) {
    let mut status = control.status.clone();
    while !matches!(*status.borrow_and_update(), CameraStatus::Ready { .. }) {
        status.changed().await.unwrap();
    }
}

#[test]
fn validates_intervals_and_debug_only_reports_telemetry() {
    for interval in [Duration::ZERO, Duration::from_secs(2)] {
        assert_eq!(
            std::mem::discriminant(
                &Supervisor::new(
                    Factory::new(Vec::new()),
                    SonyConfig::default(),
                    SessionConfig::default(),
                    interval
                )
                .err()
                .unwrap()
            ),
            std::mem::discriminant(&SupervisorError::FrameInterval)
        );
    }
    let (_, control) = actor(Factory::new(Vec::new()));
    assert_eq!(control.status(), CameraStatus::Disconnected);
    assert!(format!("{control:?}").contains("Disconnected"));
    assert_eq!(control.snapshot("main"), Err(SnapshotError));
    assert_eq!(control.counters().snapshots_refused, 1);
}

#[tokio::test(start_paused = true)]
async fn stop_before_start_and_after_factory_open_never_open_sessions() {
    let (actor, control) = actor(Factory::new(vec![camera()]));
    control.shutdown();
    let factory = actor.with_clock(Instant::now).run().await.into_factory();
    assert_eq!(factory.steps.len(), 1);
    assert_eq!(control.status(), CameraStatus::Stopped);
    let (mut actor, control) = super::tests::actor(Factory::new(vec![camera()]));
    actor.source.factory.stop_on_connect = Some(control.stop.clone());
    let factory = actor.run().await.into_factory();
    assert_eq!(factory.released.lock().unwrap()[0].commands(), []);
}

#[tokio::test(flavor = "current_thread")]
async fn stop_after_connect_awaits_async_release_off_runtime_thread() {
    use crate::supervisor::source::CameraSource;
    use crate::supervisor::testing::{FakeCamera, FakeSession, FakeSource};

    struct AsyncReleaseSource {
        inner: FakeSource,
        stop: tokio::sync::watch::Sender<bool>,
        runtime_thread: std::thread::ThreadId,
        connects: usize,
        sessions: usize,
        released: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl CameraSource for AsyncReleaseSource {
        type Camera = FakeCamera;
        type Session = FakeSession;

        fn connect(&mut self) -> impl Future<Output = Result<Option<Self::Camera>, OpenError>> {
            self.connects += 1;
            if self.connects == 2 {
                self.stop.send_replace(true);
            }
            std::future::ready(Ok(Some(FakeCamera::new(Vec::new()))))
        }

        async fn run_session<
            R: Send,
            B: crate::supervisor::source::SessionBody<Self::Session, R>,
        >(
            &mut self, camera: Self::Camera, clock: fn() -> Instant, body: B,
        ) -> (Self::Camera, Result<R, CameraError>) {
            self.sessions += 1;
            self.inner.run_session(camera, clock, body).await
        }

        async fn release(&mut self, _camera: Self::Camera) {
            let runtime_thread = self.runtime_thread;
            let released = Arc::clone(&self.released);
            tokio::task::spawn_blocking(move || {
                assert_ne!(std::thread::current().id(), runtime_thread);
                released.fetch_add(1, std::sync::atomic::Ordering::Release);
            })
            .await
            .expect("join async release");
        }

        fn pause(&self, _delay: Duration) -> impl Future<Output = ()> + Send {
            std::future::ready(())
        }
    }

    let released = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let _keep_rx = stop_rx;
    let source = AsyncReleaseSource {
        inner: FakeSource::new(Vec::new()),
        stop: stop_tx,
        runtime_thread: std::thread::current().id(),
        connects: 0,
        sessions: 0,
        released: Arc::clone(&released),
    };
    let (mut actor, control) = Supervisor::from_source(source, Duration::from_millis(20)).unwrap();
    actor.source.stop = control.stop.clone();
    let source = actor.run().await;
    assert_eq!(source.connects, 2);
    assert_eq!(source.sessions, 1);
    assert_eq!(released.load(std::sync::atomic::Ordering::Acquire), 2);
}

#[tokio::test(start_paused = true)]
async fn reconnects_with_capped_backoff_and_closes_failed_handshakes() {
    let logs = LogCapture::new();
    let bad = sony_camera(SonySimConfig {
        model: "synthetic-private-model".into(),
        advertise_sdio: false,
        ..SonySimConfig::default()
    });
    let mut factory = Factory::new(vec![bad, camera()]);
    for _ in 0..8 {
        factory.steps.push_front(Ok(None));
    }
    factory.steps.push_front(Err(OpenError::Disconnected));
    let pauses = Arc::clone(&factory.pauses);
    let (actor, control) = actor(factory);
    let work = async {
        ready(&control).await;
        assert!(pauses.lock().unwrap().contains(&Duration::from_secs(5)));
        control.shutdown();
    };
    let (factory, ()) = tokio::join!(actor.run().with_subscriber(logs.dispatch()), work);
    let counts = control.counters();
    // Eight absent cameras and one open error, then a handshake that fails, then a good one.
    assert_eq!(
        (
            counts.connect_misses,
            counts.session_restarts,
            counts.reconnects
        ),
        (9, 1, 0)
    );
    assert!(counts.frames_fetched >= 1);
    let logs = logs.text();
    assert_eq!(logs.matches("camera_open_failed").count(), 1);
    assert!(logs.contains("reason=camera disconnected"));
    assert_eq!(logs.matches("camera_disconnected").count(), 1);
    assert!(logs.contains("reason=\"sony_sdio_unsupported\""), "{logs}");
    assert_eq!(logs.matches("camera_ready").count(), 1);
    assert!(!logs.contains("synthetic-private-model"));
    let cameras = factory.factory.released.lock().unwrap();
    assert_eq!(cameras.len(), 2);
    for camera in cameras.iter() {
        assert_eq!(camera.reset_count(), 0);
        assert_eq!(
            camera.commands().last().unwrap().code,
            crate::ptp::session::code::CLOSE_SESSION
        );
    }
}

/// The shared factory with a backend-specific pause after a refused handshake.
struct Refusing(Factory);

impl CameraFactory for Refusing {
    type Camera = <Factory as CameraFactory>::Camera;
    type Session = <Factory as CameraFactory>::Session;

    fn connect(&mut self) -> impl Future<Output = Result<Option<Self::Camera>, OpenError>> + Send {
        self.0.connect()
    }
    fn session(
        &self, camera: Self::Camera, cfg: SessionConfig, clock: fn() -> Instant,
    ) -> Self::Session {
        self.0.session(camera, cfg, clock)
    }
    fn recover(&self, session: Self::Session) -> Self::Camera {
        self.0.recover(session)
    }
    fn release(&mut self, camera: Self::Camera) {
        self.0.release(camera);
    }
    fn pause(&self, delay: Duration) -> impl Future<Output = ()> + Send {
        self.0.pause(delay)
    }
    fn refusal_delay(&self) -> Option<Duration> {
        Some(Duration::from_secs(60))
    }
}

#[tokio::test(start_paused = true)]
async fn a_refused_handshake_waits_the_backends_refusal_delay_not_the_short_backoff() {
    let logs = LogCapture::new();
    let refused = || {
        sony_camera(SonySimConfig {
            advertise_sdio: false,
            ..SonySimConfig::default()
        })
    };
    let factory = Factory::new(vec![refused(), refused(), camera()]);
    let pauses = Arc::clone(&factory.pauses);
    let (actor, control) = Supervisor::new(
        Refusing(factory),
        SonyConfig::default(),
        SessionConfig::default(),
        Duration::from_millis(10),
    )
    .unwrap();
    let work = async {
        ready(&control).await;
        control.shutdown();
    };
    let (_, ()) = tokio::join!(actor.run().with_subscriber(logs.dispatch()), work);
    // Two refusals paused the full delay; the ordinary backoff did not apply to them.
    assert_eq!(
        pauses.lock().unwrap()[..2],
        [Duration::from_secs(60), Duration::from_secs(60)]
    );
    assert_eq!(logs.text().matches("camera_disconnected").count(), 2);
    // A refused handshake is a session that ended with an error, not a missed connection, and
    // the first session that reaches live view afterwards is not a reconnect.
    let counts = control.counters();
    assert_eq!(
        (
            counts.session_restarts,
            counts.connect_misses,
            counts.reconnects
        ),
        (2, 0, 0)
    );
}

#[tokio::test(start_paused = true)]
async fn a_failure_that_is_not_a_refusal_keeps_the_ordinary_backoff() {
    // A backend refusal delay applies only to a refused handshake, never to a lost camera.
    let factory = Factory::new(vec![camera()]);
    let pauses = Arc::clone(&factory.pauses);
    let mut factory = factory;
    factory.steps.push_front(Err(OpenError::Disconnected));
    let (actor, control) = Supervisor::new(
        Refusing(factory),
        SonyConfig::default(),
        SessionConfig::default(),
        Duration::from_millis(10),
    )
    .unwrap();
    let work = async {
        ready(&control).await;
        control.shutdown();
    };
    tokio::join!(actor.run(), work);
    assert_eq!(pauses.lock().unwrap()[0], Duration::from_millis(100));
}

#[tokio::test(start_paused = true)]
async fn a_session_that_fails_for_another_reason_keeps_the_ordinary_backoff() {
    use crate::transport::{Endpoint, sim::Fault};
    // The camera reaches the session and then fails, with an error that is not a refused
    // handshake: the backend's refusal delay must not apply.
    let mut failing = camera();
    failing.inject(Endpoint::BulkOut, 0, Fault::Disconnect);
    let factory = Factory::new(vec![failing, camera()]);
    let pauses = Arc::clone(&factory.pauses);
    let (actor, control) = Supervisor::new(
        Refusing(factory),
        SonyConfig::default(),
        SessionConfig::default(),
        Duration::from_millis(10),
    )
    .unwrap();
    let work = async {
        ready(&control).await;
        control.shutdown();
    };
    tokio::join!(actor.run(), work);
    assert_eq!(control.counters().session_restarts, 1);
    assert_eq!(pauses.lock().unwrap()[0], Duration::from_millis(100));
}

#[tokio::test(start_paused = true)]
async fn pre_ready_session_failures_escalate_past_five_seconds_up_to_sixty_seconds() {
    use crate::supervisor::testing::{FakeCamera, FakeSource, yuyv_payload};

    let mut steps = Vec::new();
    for _ in 0..12 {
        let mut failing = FakeCamera::new(Vec::new());
        failing.open_error = Some(CameraError::Timeout);
        steps.push(failing);
    }
    steps.push(FakeCamera::new(vec![yuyv_payload(64, 48)]));

    let source = FakeSource::new(steps);
    let pauses = Arc::clone(&source.pauses);
    let (actor, control) = Supervisor::from_source(source, Duration::from_millis(10)).unwrap();
    let work = async {
        ready(&control).await;
        control.shutdown();
    };
    tokio::join!(Box::pin(actor.run()), work);

    assert_eq!(
        *pauses.lock().unwrap(),
        vec![
            Duration::from_millis(100),
            Duration::from_millis(200),
            Duration::from_millis(400),
            Duration::from_millis(800),
            Duration::from_millis(1_600),
            Duration::from_millis(3_200),
            Duration::from_millis(6_400),
            Duration::from_millis(12_800),
            Duration::from_millis(25_600),
            Duration::from_millis(51_200),
            Duration::from_secs(60),
            Duration::from_secs(60),
        ]
    );
    let counts = control.counters();
    assert_eq!(
        (
            counts.session_restarts,
            counts.connect_misses,
            counts.reconnects
        ),
        (12, 0, 0)
    );
}

#[tokio::test(start_paused = true)]
async fn connect_miss_resets_pre_ready_backoff_and_caps_absent_polling_at_five_seconds() {
    use crate::supervisor::testing::{FakeCamera, FakeSource, yuyv_payload};

    let mut source = FakeSource::new(Vec::new());
    for _ in 0..7 {
        let mut failing = FakeCamera::new(Vec::new());
        failing.open_error = Some(CameraError::Timeout);
        source.steps.push_back(Ok(Some(failing)));
    }
    for _ in 0..8 {
        source.steps.push_back(Ok(None));
    }
    let mut failing_after_miss = FakeCamera::new(Vec::new());
    failing_after_miss.open_error = Some(CameraError::Timeout);
    source.steps.push_back(Ok(Some(failing_after_miss)));
    source
        .steps
        .push_back(Ok(Some(FakeCamera::new(vec![yuyv_payload(64, 48)]))));

    let pauses = Arc::clone(&source.pauses);
    let (actor, control) = Supervisor::from_source(source, Duration::from_millis(10)).unwrap();
    let work = async {
        ready(&control).await;
        control.shutdown();
    };
    tokio::join!(Box::pin(actor.run()), work);

    assert_eq!(
        *pauses.lock().unwrap(),
        vec![
            Duration::from_millis(100),
            Duration::from_millis(200),
            Duration::from_millis(400),
            Duration::from_millis(800),
            Duration::from_millis(1_600),
            Duration::from_millis(3_200),
            Duration::from_millis(6_400),
            Duration::from_millis(100),
            Duration::from_millis(200),
            Duration::from_millis(400),
            Duration::from_millis(800),
            Duration::from_millis(1_600),
            Duration::from_millis(3_200),
            Duration::from_secs(5),
            Duration::from_secs(5),
            Duration::from_millis(100),
        ]
    );
    let counts = control.counters();
    assert_eq!((counts.session_restarts, counts.connect_misses), (8, 8));
}

#[tokio::test(start_paused = true)]
async fn reaching_ready_resets_both_absent_and_pre_ready_backoffs() {
    use crate::supervisor::testing::{FakeCamera, FakeSource, grey8_payload, yuyv_payload};

    let mut source = FakeSource::new(Vec::new());
    for _ in 0..3 {
        source.steps.push_back(Ok(None));
    }
    for _ in 0..4 {
        let mut failing = FakeCamera::new(Vec::new());
        failing.open_error = Some(CameraError::Timeout);
        source.steps.push_back(Ok(Some(failing)));
    }
    let mut ready_then_drop = FakeCamera::new(vec![yuyv_payload(64, 48)]);
    ready_then_drop
        .park_results
        .push_back(Err(CameraError::Disconnected));
    source.steps.push_back(Ok(Some(ready_then_drop)));
    let mut failing_after_ready = FakeCamera::new(Vec::new());
    failing_after_ready.open_error = Some(CameraError::Timeout);
    source.steps.push_back(Ok(Some(failing_after_ready)));
    source.steps.push_back(Ok(None));
    source
        .steps
        .push_back(Ok(Some(FakeCamera::new(vec![grey8_payload(32, 24)]))));

    let pauses = Arc::clone(&source.pauses);
    let (actor, control) = Supervisor::from_source(source, Duration::from_millis(10)).unwrap();
    let work = async {
        tokio::time::timeout(Duration::from_secs(10), async {
            let mut frames = control.frames.clone();
            loop {
                if frames
                    .borrow_and_update()
                    .as_ref()
                    .is_some_and(|frame| frame.payload.dimensions() == (32, 24))
                {
                    break;
                }
                frames.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        ready(&control).await;
        control.shutdown();
    };
    tokio::join!(Box::pin(actor.run()), work);

    assert_eq!(
        *pauses.lock().unwrap(),
        vec![
            Duration::from_millis(100),
            Duration::from_millis(200),
            Duration::from_millis(400),
            Duration::from_millis(100),
            Duration::from_millis(200),
            Duration::from_millis(400),
            Duration::from_millis(800),
            Duration::from_millis(100),
            Duration::from_millis(100),
            Duration::from_millis(200),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn busy_keeps_pre_ready_backoff_refusal_floors_at_five_seconds_and_disconnect_resets() {
    use crate::supervisor::testing::{FakeCamera, FakeSource, yuyv_payload};

    let failing = |error| {
        let mut cam = FakeCamera::new(Vec::new());
        cam.open_error = Some(error);
        Ok(Some(cam))
    };

    let mut source = FakeSource::new(Vec::new());
    source.steps.push_back(failing(CameraError::Timeout));
    source.steps.push_back(Err(OpenError::Busy));
    source.steps.push_back(failing(CameraError::Timeout));
    source.steps.push_back(Err(OpenError::Busy));
    for _ in 0..4 {
        source.steps.push_back(failing(CameraError::Timeout));
    }
    source.steps.push_back(failing(CameraError::from(
        crate::sony::SonyError::SdioUnsupported,
    )));
    source.steps.push_back(Err(OpenError::Disconnected));
    source.steps.push_back(failing(CameraError::Timeout));
    for _ in 0..3 {
        source.steps.push_back(Err(OpenError::Busy));
    }
    source.steps.push_back(failing(CameraError::Timeout));
    source
        .steps
        .push_back(Ok(Some(FakeCamera::new(vec![yuyv_payload(64, 48)]))));

    let pauses = Arc::clone(&source.pauses);
    let (actor, control) = Supervisor::from_source(source, Duration::from_millis(10)).unwrap();
    let work = async {
        ready(&control).await;
        control.shutdown();
    };
    tokio::join!(Box::pin(actor.run()), work);

    assert_eq!(
        *pauses.lock().unwrap(),
        vec![
            Duration::from_millis(100),
            Duration::from_millis(100),
            Duration::from_millis(200),
            Duration::from_millis(200),
            Duration::from_millis(400),
            Duration::from_millis(800),
            Duration::from_millis(1_600),
            Duration::from_millis(3_200),
            Duration::from_secs(5),
            Duration::from_millis(800),
            Duration::from_millis(100),
            Duration::from_millis(1_600),
            Duration::from_millis(3_200),
            Duration::from_secs(5),
            Duration::from_millis(200),
        ]
    );
    let counts = control.counters();
    assert_eq!((counts.session_restarts, counts.connect_misses), (9, 6));
}

#[tokio::test]
async fn serializes_live_frames_and_full_resolution_snapshots_then_reads_power() {
    let (actor, control) = actor(Factory::new(vec![camera()]));
    let actor = actor.with_still_snapshots(true);
    let work = async {
        ready(&control).await;
        control.demand.send_replace([1, 1, 0]);
        let mut frames = control.frames.clone();
        frames.changed().await.unwrap();
        let snapshot_control = control.clone();
        let still = tokio::task::spawn_blocking(move || snapshot_control.snapshot("main"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(still, crate::supervisor::testing::jpeg(64, 64));
        control.demand.send_replace([0, 0, 0]);
        // A subsequent refresh, not an initial zero-valued warm-up battery read.
        tokio::time::sleep(Duration::from_millis(5100)).await;
        assert!(format!("{:?}", control.status()).contains("battery: Some"));
        control.shutdown();
    };
    let (factory, ()) = tokio::join!(Box::pin(actor.run()), work);
    assert_eq!(factory.factory.released.lock().unwrap()[0].reset_count(), 0);
}

#[tokio::test]
async fn unsupported_still_falls_back_to_live_view_and_keeps_the_session() {
    let live = crate::supervisor::testing::jpeg(32, 32);
    let unsupported = sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: live.clone(),
        shutter: Shutter::NoControls,
        ..SonySimConfig::default()
    });
    // The warning's enabled branch only runs, and is only covered, under a live subscriber.
    let logs = LogCapture::new();
    let (actor, control) = actor(Factory::new(vec![unsupported]));
    let actor = actor.with_still_snapshots(true);
    let released = Arc::clone(&actor.source.factory.released);
    let work = async {
        ready(&control).await;
        let snapshot_control = control.clone();
        assert_eq!(
            tokio::task::spawn_blocking(move || snapshot_control.snapshot("main"))
                .await
                .unwrap(),
            Ok(live)
        );
        let counts = control.counters();
        assert_eq!(
            (
                counts.snapshots_served,
                counts.snapshots_refused,
                counts.snapshots_fallback
            ),
            (1, 0, 1)
        );
        // Same session: nothing was released or reconnected, and live view still advances.
        assert_eq!(released.lock().unwrap().len(), 0);
        assert!(format!("{:?}", control.status()).contains("Ready"));
        let mut frames = control.frames.clone();
        frames.borrow_and_update();
        control.demand.send_replace([1, 0, 0]);
        frames.changed().await.unwrap();
        control.shutdown();
    };
    let (factory, ()) = tokio::join!(actor.run().with_subscriber(logs.dispatch()), work);
    assert_eq!(factory.factory.released.lock().unwrap().len(), 1);
    let logs = logs.text();
    assert_eq!(logs.matches("snapshot_still_failed").count(), 1);
    assert_eq!(logs.matches("snapshot_still_fallback").count(), 1);
}

#[tokio::test]
async fn a_still_that_times_out_after_a_clean_release_falls_back_and_keeps_the_session() {
    let live = crate::supervisor::testing::jpeg(32, 32);
    let no_image = sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: live.clone(),
        shutter: Shutter::NoImage,
        ..SonySimConfig::default()
    });
    let logs = LogCapture::new();
    let (mut actor, control) = actor(Factory::new(vec![no_image]));
    actor.state.still_snapshots.store(true, Ordering::Relaxed);
    actor.source.sony.capture_timeout = Duration::from_millis(50);
    actor.source.sony.poll_interval = Duration::from_millis(10);
    let released = Arc::clone(&actor.source.factory.released);
    let work = async {
        ready(&control).await;
        let snapshot_control = control.clone();
        assert_eq!(
            tokio::task::spawn_blocking(move || snapshot_control.snapshot("main"))
                .await
                .unwrap(),
            Ok(live)
        );
        let counts = control.counters();
        assert_eq!(
            (
                counts.snapshots_served,
                counts.snapshots_refused,
                counts.snapshots_fallback
            ),
            (1, 0, 1)
        );
        // A session that ended would have been released before its slot was cleared, so a live
        // frame in the same session, with nothing released, proves it was kept.
        let mut frames = control.frames.clone();
        frames.borrow_and_update();
        control.demand.send_replace([1, 0, 0]);
        frames.changed().await.unwrap();
        assert_eq!(released.lock().unwrap().len(), 0);
        assert!(format!("{:?}", control.status()).contains("Ready"));
        control.shutdown();
    };
    let (factory, ()) = tokio::join!(actor.run().with_subscriber(logs.dispatch()), work);
    assert_eq!(factory.factory.released.lock().unwrap().len(), 1);
    let logs = logs.text();
    assert_eq!(logs.matches("snapshot_still_failed").count(), 1);
    assert_eq!(logs.matches("snapshot_still_fallback").count(), 1);
}

#[tokio::test(start_paused = true)]
async fn still_fallback_refreshes_stale_live_view_and_refuses_unusable_frames() {
    let live = crate::supervisor::testing::jpeg(32, 32);
    let unsupported = sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: live.clone(),
        shutter: Shutter::NoControls,
        ..SonySimConfig::default()
    });
    let (actor, control) = actor(Factory::new(vec![unsupported]));
    let actor = actor.with_still_snapshots(true);
    let (factory, ()) = tokio::join!(Box::pin(actor.run()), async {
        ready(&control).await;
        tokio::time::sleep(SNAPSHOT_MAX_AGE + Duration::from_millis(200)).await;
        let snapshot_control = control.clone();
        assert_eq!(
            tokio::task::spawn_blocking(move || snapshot_control.snapshot("main"))
                .await
                .unwrap(),
            Ok(live)
        );
        // Published size mismatch makes the live-view fallback unusable: refused, session up.
        control.publish_format(48, 32);
        let snapshot_control = control.clone();
        assert_eq!(
            tokio::task::spawn_blocking(move || snapshot_control.snapshot("main"))
                .await
                .unwrap(),
            Err(SnapshotError)
        );
        let counts = control.counters();
        assert_eq!(
            (
                counts.snapshots_served,
                counts.snapshots_refused,
                counts.snapshots_fallback
            ),
            (1, 1, 2)
        );
        assert!(matches!(control.status(), CameraStatus::Ready { .. }));
        control.shutdown();
    });
    let cameras = factory.factory.released.lock().unwrap();
    assert_eq!(cameras.len(), 1);
    assert_eq!(live_view_fetches(&cameras[0]), 2);
}

#[tokio::test]
async fn a_refused_shutter_release_ends_the_session_instead_of_leaving_it_pressed() {
    let refused = sony_camera(SonySimConfig {
        warmup_reads: 0,
        shutter: Shutter::ReleaseRefused,
        ..SonySimConfig::default()
    });
    let (actor, control) = actor(Factory::new(vec![refused, camera()]));
    let actor = actor.with_still_snapshots(true);
    let work = async {
        ready(&control).await;
        let mut status = control.status.clone();
        status.borrow_and_update();
        let snapshot_control = control.clone();
        assert_eq!(
            tokio::task::spawn_blocking(move || snapshot_control.snapshot("main"))
                .await
                .unwrap(),
            Err(SnapshotError)
        );
        let counts = control.counters();
        assert_eq!(
            (
                counts.snapshots_served,
                counts.snapshots_refused,
                counts.snapshots_fallback
            ),
            (0, 1, 0)
        );
        status.changed().await.unwrap();
        assert_eq!(*status.borrow(), CameraStatus::Disconnected);
        ready(&control).await;
        control.shutdown();
    };
    let (factory, ()) = tokio::join!(Box::pin(actor.run()), work);
    let cameras = factory.factory.released.lock().unwrap();
    assert_eq!(cameras.len(), 2);
    assert_eq!(
        cameras[0].commands().last().unwrap().code,
        crate::ptp::session::code::CLOSE_SESSION
    );
}

#[tokio::test(start_paused = true)]
async fn a_snapshot_that_raced_the_slot_clearing_is_refused_at_the_next_attempt() {
    // The second attempt has a camera. Without the refusal at the top of the attempt, the racing
    // request would be served by it from the live-view slot instead.
    let mut factory = Factory::new(vec![camera()]);
    factory.steps.push_front(Ok(None));
    let (actor, control) = actor(factory);
    let pauses = Arc::clone(&actor.source.factory.pauses);
    let work = async {
        // `join!` polls the actor first, and with no camera it runs straight into its backoff,
        // so its session-end rejection has already happened.
        assert_eq!(pauses.lock().unwrap().len(), 1);
        let (tx, rx) = blocking::sync_channel(1);
        control.snapshots.try_send(tx).unwrap();
        // A blocking task would inhibit the paused clock's auto-advance; step it by hand.
        tokio::time::advance(Duration::from_millis(100)).await;
        let reply = loop {
            match rx.try_recv() {
                Err(blocking::TryRecvError::Empty) => tokio::task::yield_now().await,
                other => break other,
            }
        };
        assert!(reply.unwrap().is_err());
        ready(&control).await;
        control.shutdown();
    };
    let (factory, ()) = tokio::join!(Box::pin(actor.run()), work);
    // Only the startup frame: no fetch answered the racing request.
    let cameras = factory.factory.released.lock().unwrap();
    assert_eq!(live_view_fetches(&cameras[0]), 1);
}

fn shutter_or_still_commands(camera: &crate::transport::sim::SimCamera) -> usize {
    camera
        .commands()
        .iter()
        .filter(|c| {
            c.code == crate::sony::codes::op::SDIO_CONTROL_DEVICE
                || c.params.first() == Some(&crate::sony::codes::handle::CAPTURED_IMAGE)
        })
        .count()
}

fn live_view_fetches(camera: &crate::transport::sim::SimCamera) -> usize {
    camera
        .commands()
        .iter()
        .filter(|c| {
            c.code == crate::sony::codes::op::GET_OBJECT
                && c.params.first() == Some(&crate::sony::codes::handle::LIVE_VIEW)
        })
        .count()
}

#[tokio::test]
async fn live_snapshots_never_release_the_shutter_or_stall_streaming() {
    let (actor, control) = actor(Factory::new(vec![camera()]));
    let work = async {
        ready(&control).await;
        control.demand.send_replace([1, 1, 0]);
        let mut frames = control.frames.clone();
        frames.changed().await.unwrap();
        for _ in 0..5 {
            let snapshot_control = control.clone();
            let snapshot = tokio::task::spawn_blocking(move || snapshot_control.snapshot("main"))
                .await
                .unwrap();
            assert_eq!(snapshot.unwrap(), crate::supervisor::testing::jpeg(32, 32));
        }
        frames.borrow_and_update();
        frames.changed().await.unwrap();
        control.shutdown();
    };
    let (factory, ()) = tokio::join!(Box::pin(actor.run()), work);
    assert_eq!(
        shutter_or_still_commands(&factory.factory.released.lock().unwrap()[0]),
        0
    );
    let counts = control.counters();
    assert_eq!((counts.snapshots_served, counts.snapshots_refused), (5, 0));
}

#[tokio::test]
async fn idle_snapshots_reuse_a_fresh_frame_and_fetch_when_stale() {
    let (actor, control) = actor(Factory::new(vec![camera()]));
    let work = async {
        ready(&control).await;
        let snapshot = || {
            let snapshot_control = control.clone();
            async move {
                tokio::task::spawn_blocking(move || snapshot_control.snapshot("main"))
                    .await
                    .unwrap()
                    .unwrap()
            }
        };
        // Nobody streams: the startup frame is fresh, so no camera I/O happens.
        assert_eq!(snapshot().await, crate::supervisor::testing::jpeg(32, 32));
        tokio::time::sleep(SNAPSHOT_MAX_AGE + Duration::from_millis(200)).await;
        // Stale: one live-view fetch (no shutter), after which the new frame is fresh again.
        assert_eq!(snapshot().await, crate::supervisor::testing::jpeg(32, 32));
        assert_eq!(snapshot().await, crate::supervisor::testing::jpeg(32, 32));
        control.shutdown();
    };
    let (factory, ()) = tokio::join!(Box::pin(actor.run()), work);
    let cameras = factory.factory.released.lock().unwrap();
    assert_eq!(live_view_fetches(&cameras[0]), 2);
    assert_eq!(shutter_or_still_commands(&cameras[0]), 0);
}

#[tokio::test]
async fn failed_stale_refresh_refuses_the_snapshot_and_reconnects() {
    use crate::transport::{Endpoint, sim::Fault};
    let cfg = SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: crate::supervisor::testing::jpeg(32, 32),
        ..SonySimConfig::default()
    };
    let (baseline, control) = actor(Factory::new(vec![sony_camera(cfg.clone())]));
    let (baseline, ()) = tokio::join!(Box::pin(baseline.run()), async {
        ready(&control).await;
        control.shutdown();
    });
    // Bulk-out operations during startup: every command but the close, plus each data phase.
    let startup = {
        let cameras = baseline.factory.released.lock().unwrap();
        let commands = cameras[0].commands();
        let data_phases = commands
            .iter()
            .filter(|c| c.code == crate::sony::codes::op::SDIO_SET_EXT_DEVICE_PROP_VALUE)
            .count();
        commands.len() - 1 + data_phases
    };
    let mut failing = sony_camera(cfg.clone());
    failing.inject(Endpoint::BulkOut, startup, Fault::Disconnect);
    let (actor, control) = actor(Factory::new(vec![failing, sony_camera(cfg)]));
    let work = async {
        ready(&control).await;
        tokio::time::sleep(SNAPSHOT_MAX_AGE + Duration::from_millis(200)).await;
        let snapshot_control = control.clone();
        assert_eq!(
            tokio::task::spawn_blocking(move || snapshot_control.snapshot("main"))
                .await
                .unwrap(),
            Err(SnapshotError)
        );
        ready(&control).await;
        control.shutdown();
    };
    let (factory, ()) = tokio::join!(Box::pin(actor.run()), work);
    assert_eq!(factory.factory.released.lock().unwrap().len(), 2);
}

/// Queues a snapshot request while connecting, i.e. after the top-of-attempt refusal has run, so
/// only the rejection at the end of the session can refuse it.
struct QueueOnConnect {
    inner: Factory,
    snapshots: Arc<std::sync::OnceLock<mpsc::Sender<SnapshotReply>>>,
    reply: Option<SnapshotReply>,
}

impl CameraFactory for QueueOnConnect {
    type Camera = <Factory as CameraFactory>::Camera;
    type Session = <Factory as CameraFactory>::Session;

    fn connect(&mut self) -> impl Future<Output = Result<Option<Self::Camera>, OpenError>> + Send {
        // The test stops the actor during its first backoff, so this runs exactly once.
        let reply = self.reply.take().unwrap();
        self.snapshots.get().unwrap().try_send(reply).unwrap();
        self.inner.connect()
    }
    fn session(
        &self, camera: Self::Camera, cfg: SessionConfig, clock: fn() -> Instant,
    ) -> Self::Session {
        self.inner.session(camera, cfg, clock)
    }
    fn recover(&self, session: Self::Session) -> Self::Camera {
        self.inner.recover(session)
    }
    fn release(&mut self, camera: Self::Camera) {
        self.inner.release(camera);
    }
    fn pause(&self, delay: Duration) -> impl Future<Output = ()> + Send {
        self.inner.pause(delay)
    }
}

#[tokio::test(start_paused = true)]
async fn snapshots_queued_when_a_session_ends_are_refused_before_the_backoff() {
    use crate::transport::{Endpoint, sim::Fault};
    let mut failing = camera();
    failing.inject(Endpoint::BulkOut, 0, Fault::Disconnect);
    let (tx, rx) = blocking::sync_channel(1);
    let slot = Arc::new(std::sync::OnceLock::new());
    let (actor, control) = Supervisor::new(
        QueueOnConnect {
            inner: Factory::new(vec![failing]),
            snapshots: Arc::clone(&slot),
            reply: Some(tx),
        },
        SonyConfig::default(),
        SessionConfig::default(),
        Duration::from_millis(10),
    )
    .unwrap();
    slot.set(control.snapshots.clone()).unwrap();
    let work = async {
        // `join!` polls the actor first: it ran the failed session and sits in its backoff, so
        // the next attempt's refusal has not happened. Only the session end can have refused it.
        assert!(rx.try_recv().unwrap().is_err());
        control.shutdown();
    };
    let (_, ()) = tokio::join!(Box::pin(actor.run()), work);
}

#[tokio::test]
async fn closed_command_channel_and_dropped_handles_clean_up() {
    let (actor, control) = actor(Factory::new(vec![camera()]));
    let work = async {
        ready(&control).await;
        drop(control.snapshots);
        // Keep the other senders alive to exercise the command-channel EOF itself.
        tokio::time::sleep(Duration::from_millis(10)).await;
        control.stop.send_replace(true);
    };
    let (source, ()) = tokio::join!(Box::pin(actor.run()), work);
    assert_eq!(source.into_factory().released.lock().unwrap().len(), 1);
    let (actor, control) = super::tests::actor(Factory::new(Vec::new()));
    drop(control);
    let factory = actor.run().await.into_factory();
    assert_eq!(factory.pauses.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn snapshot_admission_is_bounded_and_shutdown_drains_replies() {
    let (actor, control) = actor(Factory::new(Vec::new()));
    actor
        .state
        .frames
        .send_replace(Some(session_frame(vec![1_u8])));
    let mut replies = Vec::new();
    for _ in 0..4 {
        let (tx, rx) = blocking::sync_channel(1);
        control.snapshots.try_send(tx).unwrap();
        replies.push(rx);
    }
    assert_eq!(control.snapshot("main"), Err(SnapshotError));
    control.shutdown();
    let _ = actor.run().await;
    for reply in replies {
        assert!(reply.recv().unwrap().is_err());
    }
}

#[test]
fn live_view_snapshots_get_a_short_reply_budget_and_stills_the_long_one() {
    let (actor, control) = actor(Factory::new(Vec::new()));
    assert_eq!(control.snapshot_budget(), Duration::from_secs(10));
    let _ = actor.with_still_snapshots(true);
    assert_eq!(control.snapshot_budget(), Duration::from_secs(360));
    let (actor, control) = super::tests::actor(Factory::new(Vec::new()));
    let _ = actor.with_still_snapshots(true).with_still_snapshots(false);
    assert_eq!(control.snapshot_budget(), Duration::from_secs(10));
}

#[test]
fn status_json_reports_state_and_power_without_identity() {
    use crate::sony::{Battery, PowerSource};
    let ready = |battery| CameraStatus::Ready { battery };
    let battery = |percent, source| {
        Some(Battery {
            percent,
            indicator: Some(0x0b),
            source,
        })
    };
    assert_eq!(
        CameraStatus::Disconnected.to_json(),
        r#"{"camera":"waiting"}"#
    );
    assert_eq!(CameraStatus::Stopped.to_json(), r#"{"camera":"stopped"}"#);
    assert_eq!(ready(None).to_json(), r#"{"camera":"ready"}"#);
    assert_eq!(
        ready(battery(Some(87), PowerSource::Usb)).to_json(),
        r#"{"camera":"ready","battery_percent":87,"power":"usb"}"#
    );
    assert_eq!(
        ready(battery(None, PowerSource::Battery)).to_json(),
        r#"{"camera":"ready","power":"battery"}"#
    );
    assert_eq!(
        ready(battery(Some(0), PowerSource::NoBattery)).to_json(),
        r#"{"camera":"ready","battery_percent":0,"power":"no_battery"}"#
    );
    assert_eq!(
        ready(battery(None, PowerSource::Unknown)).to_json(),
        r#"{"camera":"ready","power":"unknown"}"#
    );
}

/// The status document with every count verified as a number and removed, so the camera state
/// members can be compared exactly.
fn state_members(control: &Control) -> (String, serde_json::Map<String, serde_json::Value>) {
    let json = control.status_json();
    let mut document: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(&json).unwrap();
    for key in std::iter::once("uptime_secs")
        .chain(crate::supervisor::counters::STATUS_CORE_COUNTERS)
        .chain(crate::supervisor::counters::STATUS_OPTIONAL_COUNTERS)
    {
        assert!(document.remove(key).unwrap().is_u64(), "{key}");
    }
    // Appended last: a random per-process identifier, 16 hex digits.
    let run_id = document.remove("run_id").unwrap();
    let run_id = run_id.as_str().unwrap();
    assert!(run_id.len() == 16 && run_id.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(json.ends_with(&format!(r#""run_id":"{run_id}"}}"#)));
    // Existing members stay first, in their original order, so older parsers are unaffected.
    assert!(json.starts_with(r#"{"camera":""#));
    (json, document)
}

#[tokio::test]
async fn control_serves_status_json_through_the_status_source_seam() {
    let (actor, control) = actor(Factory::new(vec![camera()]));
    let (_, waiting) = state_members(&control);
    assert_eq!(
        serde_json::Value::from(waiting),
        serde_json::json!({"camera": "waiting"})
    );
    let work = async {
        ready(&control).await;
        let (json, ready) = state_members(&control);
        assert_eq!(ready["camera"], "ready");
        assert!(json.contains("\"frames_fetched\":1"));
        control.shutdown();
    };
    let _ = tokio::join!(Box::pin(actor.run()), work);
    let (_, stopped) = state_members(&control);
    assert_eq!(
        serde_json::Value::from(stopped),
        serde_json::json!({"camera": "stopped"})
    );
}

#[test]
fn status_json_emits_encoder_and_output_dimensions_before_run_id() {
    let (actor, control) = actor(Factory::new(Vec::new()));
    let (json_initial, initial) = state_members(&control);
    assert!(json_initial.len() < 512 && json_initial.capacity() >= STATUS_JSON_INITIAL_CAPACITY);
    assert!(!initial.contains_key("encoder"));
    assert!(!initial.contains_key("output_width"));
    assert!(!initial.contains_key("output_height"));

    control.publish_stream_format((340, 340), (336, 336), None, None);
    let (json_no_enc, no_enc) = state_members(&control);
    assert!(!no_enc.contains_key("encoder"));
    assert_eq!(no_enc["output_width"], 336);
    assert_eq!(no_enc["output_height"], 336);
    assert!(
        json_no_enc.contains(r#""output_width":336,"output_height":336,"run_id":""#),
        "{json_no_enc}"
    );

    control.publish_stream_format((1920, 1080), (1280, 720), Some("software"), None);
    let (json_enc, with_enc) = state_members(&control);
    assert_eq!(with_enc["encoder"], "software");
    assert!(!with_enc.contains_key("sub_encoder"));
    assert_eq!(with_enc["output_width"], 1280);
    assert_eq!(with_enc["output_height"], 720);
    assert!(
        json_enc
            .contains(r#""encoder":"software","output_width":1280,"output_height":720,"run_id":""#),
        "{json_enc}"
    );

    control.publish_stream_format((1920, 1080), (1280, 720), Some("vaapi"), Some("software"));
    let (json_sub, with_sub) = state_members(&control);
    assert_eq!(with_sub["encoder"], "vaapi");
    assert_eq!(with_sub["sub_encoder"], "software");
    let expected_sub = concat!(
        r#""encoder":"vaapi","sub_encoder":"software","#,
        r#""output_width":1280,"output_height":720,"run_id":""#,
    );
    assert!(json_sub.contains(expected_sub), "{json_sub}");
    // CameraStatus::to_json and CounterSnapshot::json_members remain unchanged.
    assert_eq!(
        CameraStatus::Disconnected.to_json(),
        r#"{"camera":"waiting"}"#
    );
    assert!(!control.counters().json_members().contains("encoder"));
    assert!(!control.counters().json_members().contains("output_width"));

    let (_tx, rx) = mpsc::channel(1);
    let actor = actor
        .with_still_stream(Duration::from_secs(1))
        .with_event_still(rx, Duration::from_secs(1), None);
    actor.state.status.send_replace(CameraStatus::Ready {
        battery: Some(Battery {
            percent: Some(100),
            indicator: Some(0x0b),
            source: PowerSource::Usb,
        }),
    });
    let (json_full, full) = state_members(&control);
    assert_eq!(full["camera"], "ready");
    assert_eq!(full["encoder"], "vaapi");
    assert_eq!(full["sub_encoder"], "software");
    assert_eq!(full["capture_mode"], "still");
    assert!(full.contains_key("event_still"));
    assert!(json_full.len() > 512 && json_full.len() <= STATUS_JSON_INITIAL_CAPACITY);
    assert!(json_full.capacity() >= STATUS_JSON_INITIAL_CAPACITY);
}

#[tokio::test(start_paused = true)]
async fn a_session_lost_after_ready_counts_a_restart_and_the_next_ready_a_reconnect() {
    use crate::transport::sim::sony::Priority;
    use crate::transport::{Endpoint, sim::Fault};
    let cfg = SonySimConfig {
        priority: Priority::Absent,
        warmup_reads: 0,
        live_view_jpeg: crate::supervisor::testing::jpeg(32, 32),
        ..SonySimConfig::default()
    };
    let mut first = sony_camera(cfg.clone());
    first.inject(Endpoint::InterruptIn, 0, Fault::Disconnect);
    let (actor, control) = actor(Factory::new(vec![first, sony_camera(cfg)]));
    let work = async {
        ready(&control).await;
        let mut status = control.status.clone();
        status.borrow_and_update();
        status.changed().await.unwrap();
        assert_eq!(*status.borrow(), CameraStatus::Disconnected);
        ready(&control).await;
        control.shutdown();
    };
    let _ = tokio::join!(Box::pin(actor.run()), work);
    let counts = control.counters();
    assert_eq!(
        (
            counts.reconnects,
            counts.session_restarts,
            counts.frames_fetched
        ),
        (1, 1, 2)
    );
}

/// Live-view snapshots are checked against the size the streams were described with, on the
/// fresh-slot path and on the refresh path, before the reply is sent (#103).
#[tokio::test(start_paused = true)]
async fn live_snapshots_are_refused_when_their_size_differs_from_the_published_profile() {
    for age in [Duration::ZERO, Duration::from_secs(60)] {
        for (published, served) in [((32, 32), true), ((48, 32), false), ((32, 48), false)] {
            let (actor, control) = actor(Factory::new(vec![camera()]));
            let logs = LogCapture::new();
            let (factory, ()) = tokio::join!(Box::pin(actor.run()), async {
                ready(&control).await;
                // Unpublished: nothing to compare with, so the frame is served.
                let unpublished = control.clone();
                tokio::time::sleep(age).await;
                let reply = tokio::task::spawn_blocking(move || unpublished.snapshot("main"));
                assert_eq!(
                    reply.await.unwrap().unwrap(),
                    crate::supervisor::testing::jpeg(32, 32)
                );
                control.publish_format(published.0, published.1);
                let _guard = tracing::dispatcher::set_default(&logs.dispatch());
                tokio::time::sleep(age).await;
                let caller = control.clone();
                let reply = tokio::task::spawn_blocking(move || caller.snapshot("main"));
                let reply = reply.await.unwrap();
                assert_eq!(reply.is_ok(), served, "{age:?} {published:?}");
                assert_eq!(control.counters().snapshots_refused, u64::from(!served));
                // A refused snapshot never ends the session or clears the frame slot.
                assert!(matches!(control.status(), CameraStatus::Ready { .. }));
                control.shutdown();
            });
            assert_eq!(factory.factory.released.lock().unwrap().len(), 1);
            assert_eq!(
                logs.text().contains("snapshot_size_mismatch"),
                !served,
                "{age:?} {published:?}"
            );
        }
    }
}

/// A frame without a readable header has no size to compare: it is left to the pipeline, which
/// reports it, exactly as the pipeline's own size check does.
#[tokio::test(start_paused = true)]
async fn a_snapshot_without_a_readable_header_is_not_judged_by_size() {
    use crate::transport::sim::sony::Defect;
    let (actor, control) = actor(Factory::new(vec![sony_camera(SonySimConfig {
        warmup_reads: 0,
        defect: Defect::BadLiveViewAfterFirst,
        live_view_jpeg: crate::supervisor::testing::jpeg(32, 32),
        ..SonySimConfig::default()
    })]));
    let (_factory, ()) = tokio::join!(Box::pin(actor.run()), async {
        ready(&control).await;
        control.publish_format(32, 32);
        tokio::time::sleep(Duration::from_secs(60)).await; // stale: fetches the bad frame
        let caller = control.clone();
        let reply = tokio::task::spawn_blocking(move || caller.snapshot("main"));
        assert_eq!(reply.await.unwrap().unwrap(), vec![0xff, 0xd8, 0xff, 0xd9]);
        control.shutdown();
    });
}

/// A request that passed `Control::snapshot`'s slot check just before the session's slot was
/// cleared reaches `latest_frame` with nothing to serve: refused, published size or not.
#[test]
fn an_empty_frame_slot_refuses_the_snapshot() {
    let (actor, control) = actor(Factory::new(Vec::new()));
    assert!(actor.state.latest_frame().is_err());
    control.publish_format(32, 32);
    assert!(actor.state.latest_frame().is_err());
}

#[tokio::test(start_paused = true)]
async fn opt_in_idle_sampling_polls_live_view_without_rtsp_clients_and_clears_on_disconnect() {
    let mut first = sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: crate::supervisor::testing::jpeg(32, 32),
        ..SonySimConfig::default()
    });
    let second = sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: crate::supervisor::testing::jpeg(32, 32),
        ..SonySimConfig::default()
    });
    first.inject(
        crate::transport::Endpoint::InterruptIn,
        0,
        crate::transport::sim::Fault::Disconnect,
    );
    let (actor, control) = actor(Factory::new(vec![first, second]));
    let (samples_tx, mut samples_rx) = watch::channel(None);
    let actor = actor.with_sampling(samples_tx, Duration::from_millis(500));

    let (_factory, ()) = tokio::join!(Box::pin(actor.run()), async {
        // First session produces idle samples without any RTSP demand (`demand == [0, 0]`).
        samples_rx.changed().await.unwrap();
        let s1 = samples_rx.borrow().clone().unwrap();
        assert_eq!((s1.meta.session_gen, s1.meta.frame_seq), (1, 1));

        // Wait for at least one idle poll to advance `frame_seq` within session 1.
        tokio::time::sleep(Duration::from_millis(600)).await;
        let s2 = samples_rx.borrow_and_update().clone().unwrap();
        assert_eq!(s2.meta.session_gen, 1);
        assert!(s2.meta.frame_seq >= 2, "frame_seq={}", s2.meta.frame_seq);

        // Let the injected disconnect trip, observe `None` on the sample watch, then reconnect as gen 2.
        let mut saw_none = false;
        let mut saw_gen2 = false;
        for _ in 0..40 {
            tokio::select! {
                _ = samples_rx.changed() => {
                    match samples_rx.borrow().clone() {
                        None => saw_none = true,
                        Some(frame) if frame.meta.session_gen == 2 => {
                            assert_eq!(frame.meta.frame_seq, 1);
                            saw_gen2 = true;
                            break;
                        }
                        Some(_) => {}
                    }
                }
                () = tokio::time::sleep(Duration::from_millis(500)) => {}
            }
        }
        assert!(saw_none, "expected None sample on camera disconnect");
        assert!(saw_gen2, "expected session_gen=2 on reconnect");
        control.shutdown();
    });
}

#[tokio::test(start_paused = true)]
async fn disabled_idle_sampling_keeps_zero_idle_fetches_when_no_rtsp_client() {
    let (actor, control) = actor(Factory::new(vec![camera()]));
    let (samples_tx, mut samples_rx) = watch::channel(None);
    let actor = actor.with_sampling(samples_tx, Duration::ZERO);

    let (_factory, ()) = tokio::join!(Box::pin(actor.run()), async {
        samples_rx.changed().await.unwrap();
        let initial = samples_rx.borrow().clone().unwrap();
        assert_eq!((initial.meta.session_gen, initial.meta.frame_seq), (1, 1));
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(control.counters().frames_fetched, 1);
        control.shutdown();
    });
}

#[tokio::test]
async fn manual_still_snapshot_falls_back_on_movie_mode_refusal_and_keeps_session() {
    let live = crate::supervisor::testing::jpeg(32, 32);
    let sim = sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: live.clone(),
        shutter: Shutter::PressRefused(0x200F),
        ..SonySimConfig::default()
    });
    let (actor, control) = actor(Factory::new(vec![sim]));
    let actor = actor.with_still_snapshots(true);
    let (factory, ()) = tokio::join!(Box::pin(actor.run()), async {
        ready(&control).await;
        let snap_control = control.clone();
        let bytes = tokio::task::spawn_blocking(move || snap_control.snapshot("main"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(bytes, live);
        assert_eq!(control.counters().snapshots_served, 1);
        assert_eq!(control.counters().snapshots_fallback, 1);
        assert_eq!(control.counters().session_restarts, 0);
        control.shutdown();
    });
    assert_eq!(factory.factory.released.lock().unwrap().len(), 1);
}

fn event_still_trigger(
    id: &str, session_gen: u64,
) -> crate::supervisor::event_still::EventStillTrigger {
    crate::supervisor::event_still::EventStillTrigger {
        event_id: id.into(),
        class: crate::detect::ObjectClass::Person,
        confidence: 0.92,
        session_gen,
    }
}

async fn poll_until(mut cond: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while !cond() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test(start_paused = true)]
async fn event_still_actor_captures_enforces_cooldown_counts_mqtt_drops_and_handles_sender_close() {
    use tracing::instrument::WithSubscriber as _;

    use crate::config::Secret;
    use crate::detect::{MqttClient, MqttConfig};
    use crate::onvif::service::{EventSnapshot, EventSnapshotSource};

    let live = crate::supervisor::testing::jpeg(32, 32);
    let still = crate::supervisor::testing::jpeg(64, 48);
    let sim = sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: live,
        still: still.clone(),
        ..SonySimConfig::default()
    });
    let mut mqtt_cfg = MqttConfig::new(
        Secret::new("user".into()),
        Secret::new("synthetic-pass".into()),
        "tethercam-actor-test",
        "tethercam_actor_test",
        "run1",
    );
    mqtt_cfg.queue_capacity = 1;
    mqtt_cfg.event_ttl = Duration::from_mins(2);
    let (mqtt_sink, _unused_client) = MqttClient::new(mqtt_cfg).unwrap();
    let (tx, rx) = mpsc::channel(1);
    let (sup, control) = actor(Factory::new(vec![sim]));
    let sup = sup
        .with_clock(|| tokio::time::Instant::now().into_std())
        .with_event_still(rx, Duration::from_secs(60), Some(mqtt_sink));

    let capture = LogCapture::with_level(tracing::Level::DEBUG);
    let (_factory, ()) = tokio::join!(
        Box::pin(sup.run().with_subscriber(capture.dispatch())),
        async {
            ready(&control).await;
            let store = control.event_still_store().unwrap();
            assert_eq!(store.event_snapshot(), EventSnapshot::Empty);
            assert!(
                control
                    .status_json()
                    .contains("\"event_still\":{\"in_flight\":false}")
            );

            tx.send(event_still_trigger("stale-0", 0)).await.unwrap();
            poll_until(|| control.counters().event_stills_skipped == 1).await;
            assert_eq!(control.counters().event_stills_skipped, 1);

            tx.send(event_still_trigger("ev-1", 1)).await.unwrap();
            poll_until(|| control.counters().event_stills_captured == 1).await;
            assert_eq!(control.counters().event_stills_captured, 1);
            assert_eq!(store.event_snapshot(), EventSnapshot::Ready(still));
            assert!(control.status_json().contains("\"event_id\":\"ev-1\""));

            tokio::time::sleep(Duration::from_secs(30)).await;
            tx.send(event_still_trigger("ev-2-cool", 1)).await.unwrap();
            poll_until(|| control.counters().event_stills_skipped == 2).await;
            assert_eq!(control.counters().event_stills_skipped, 2);

            tokio::time::sleep(Duration::from_secs(35)).await;
            tx.send(event_still_trigger("ev-3", 1)).await.unwrap();
            poll_until(|| control.counters().event_stills_captured == 2).await;
            assert_eq!(control.counters().event_stills_captured, 2);
            assert_eq!(control.counters().events_dropped, 1);

            drop(tx);
            tokio::time::sleep(Duration::from_millis(15)).await;
            assert!(matches!(control.status(), CameraStatus::Ready { .. }));
            control.shutdown();
        }
    );
    let logs = capture.text();
    assert!(logs.contains("event_still_skipped_stale"), "{logs}");
    assert!(logs.contains("event_still_skipped_cooldown"), "{logs}");
    assert!(logs.contains("event_still_captured"), "{logs}");
}

#[tokio::test(start_paused = true)]
async fn event_still_actor_handles_refusal_cooldown_validation_and_fatal_reconnect() {
    use tracing::instrument::WithSubscriber as _;

    use crate::onvif::service::{EventSnapshot, EventSnapshotSource};

    let live = crate::supervisor::testing::jpeg(32, 32);
    let capture = LogCapture::with_level(tracing::Level::DEBUG);

    // 1. Movie-mode CaptureRefused keeps session alive AND starts cooldown on attempt.
    let refused_cam = sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: live.clone(),
        shutter: Shutter::PressRefused(0x200F),
        ..SonySimConfig::default()
    });
    let (tx, rx) = mpsc::channel(1);
    let (sup, control) = actor(Factory::new(vec![refused_cam]));
    let sup = sup
        .with_clock(|| tokio::time::Instant::now().into_std())
        .with_event_still(rx, Duration::from_secs(60), None);
    let (factory, ()) = tokio::join!(
        Box::pin(sup.run().with_subscriber(capture.dispatch())),
        async {
            ready(&control).await;
            tx.send(event_still_trigger("refused-1", 1)).await.unwrap();
            poll_until(|| control.counters().event_stills_failed == 1).await;
            assert_eq!(control.counters().event_stills_failed, 1);
            assert_eq!(control.counters().session_restarts, 0);

            tokio::time::sleep(Duration::from_secs(10)).await;
            tx.send(event_still_trigger("refused-2-cool", 1))
                .await
                .unwrap();
            poll_until(|| control.counters().event_stills_skipped == 1).await;
            assert_eq!(control.counters().event_stills_skipped, 1);
            control.shutdown();
        }
    );
    assert_eq!(factory.factory.released.lock().unwrap().len(), 1);

    // 2. Invalid/non-JPEG still payload fails non-fatally and keeps session alive.
    let bad_still_cam = sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: live,
        still: b"not a jpeg".to_vec(),
        ..SonySimConfig::default()
    });
    let (tx, rx) = mpsc::channel(1);
    let (sup, control) = actor(Factory::new(vec![bad_still_cam]));
    let sup = sup
        .with_clock(|| tokio::time::Instant::now().into_std())
        .with_event_still(rx, Duration::from_secs(10), None);
    let (factory, ()) = tokio::join!(
        Box::pin(sup.run().with_subscriber(capture.dispatch())),
        async {
            ready(&control).await;
            tx.send(event_still_trigger("bad-jpeg", 1)).await.unwrap();
            poll_until(|| control.counters().event_stills_failed == 1).await;
            assert_eq!(control.counters().event_stills_failed, 1);
            assert_eq!(control.counters().session_restarts, 0);
            assert_eq!(
                control.event_still_store().unwrap().event_snapshot(),
                EventSnapshot::Empty
            );
            control.shutdown();
        }
    );
    assert_eq!(factory.factory.released.lock().unwrap().len(), 1);
    let logs = capture.text();
    assert!(logs.contains("event_still_rejected"), "{logs}");
    assert!(logs.contains("event_still_failed"), "{logs}");
}

#[tokio::test(start_paused = true)]
async fn event_still_actor_reconnects_on_fatal_shutter_error_and_drops_stale_gen() {
    use tracing::instrument::WithSubscriber as _;

    use crate::onvif::service::{EventSnapshot, EventSnapshotSource};

    let live = crate::supervisor::testing::jpeg(32, 32);
    let capture = LogCapture::with_level(tracing::Level::DEBUG);
    let fatal_cam = sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: live.clone(),
        shutter: Shutter::PressAndReleaseRefused(0x200F),
        ..SonySimConfig::default()
    });
    let healthy_cam = sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: live,
        still: crate::supervisor::testing::jpeg(64, 48),
        ..SonySimConfig::default()
    });
    let (tx, rx) = mpsc::channel(1);
    let (sup, control) = actor(Factory::new(vec![fatal_cam, healthy_cam]));
    let sup = sup
        .with_clock(|| tokio::time::Instant::now().into_std())
        .with_event_still(rx, Duration::from_secs(10), None);
    let (factory, ()) = tokio::join!(
        Box::pin(sup.run().with_subscriber(capture.dispatch())),
        async {
            ready(&control).await;
            tx.send(event_still_trigger("fatal-1", 1)).await.unwrap();
            poll_until(|| control.counters().reconnects >= 1).await;
            assert_eq!(control.counters().event_stills_failed, 1);
            assert_eq!(control.counters().session_restarts, 1);
            assert_eq!(
                control.event_still_store().unwrap().event_snapshot(),
                EventSnapshot::Empty
            );
            tokio::time::sleep(Duration::from_secs(20)).await;
            tx.send(event_still_trigger("stale-after-reconnect", 1))
                .await
                .unwrap();
            poll_until(|| control.counters().event_stills_skipped == 1).await;
            assert_eq!(control.counters().event_stills_skipped, 1);

            // Fresh generation succeeds without MQTT sink attached, and `run_id` stays last.
            tx.send(event_still_trigger("fresh-gen-2", 2))
                .await
                .unwrap();
            poll_until(|| control.counters().event_stills_captured == 1).await;
            let status = control.status_json();
            assert!(status.contains("\"event_id\":\"fresh-gen-2\""));
            assert!(status.ends_with(&format!(
                "\"run_id\":\"{:016x}\"}}",
                control.counters().run_id
            )));
            control.shutdown();
        }
    );
    assert_eq!(factory.factory.released.lock().unwrap().len(), 2);
    let logs = capture.text();
    assert!(logs.contains("event_still_failed"), "{logs}");
}

#[tokio::test(start_paused = true)]
async fn event_still_capture_timeout_keeps_session_and_live_view_alive_and_starts_cooldown() {
    use crate::onvif::service::{EventSnapshot, EventSnapshotSource};

    let live = crate::supervisor::testing::jpeg(32, 32);
    let no_image = sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: live.clone(),
        shutter: Shutter::NoImage,
        ..SonySimConfig::default()
    });
    let (tx, rx) = mpsc::channel(1);
    let (mut sup, control) = actor(Factory::new(vec![no_image]));
    sup.source.sony.capture_timeout = Duration::from_millis(50);
    sup.source.sony.poll_interval = Duration::from_millis(10);
    let sup = sup
        .with_clock(|| tokio::time::Instant::now().into_std())
        .with_event_still(rx, Duration::from_secs(30), None);
    let (factory, ()) = tokio::join!(Box::pin(sup.run()), async {
        ready(&control).await;
        // Start live-view demand so frames flow before and after the CaptureTimeout.
        control.demand.send_replace([1, 0, 0]);
        let mut frames = control.frames.clone();
        let before = control.counters().frames_fetched;
        poll_until(|| control.counters().frames_fetched > before).await;

        tx.send(event_still_trigger("timeout-1", 1)).await.unwrap();
        poll_until(|| control.counters().event_stills_failed == 1).await;

        assert_eq!(control.counters().event_stills_captured, 0);
        assert_eq!(control.counters().event_stills_failed, 1);
        assert_eq!(control.counters().session_restarts, 0);
        assert_eq!(
            control.event_still_store().unwrap().event_snapshot(),
            EventSnapshot::Empty
        );

        // Cooldown started on attempt even though CaptureTimeout failed.
        tokio::time::sleep(Duration::from_secs(10)).await;
        tx.send(event_still_trigger("timeout-2-cooled", 1))
            .await
            .unwrap();
        poll_until(|| control.counters().event_stills_skipped == 1).await;
        assert_eq!(control.counters().event_stills_failed, 1);

        // Live-view capture continues uninterrupted on the same PTP session.
        let after_timeout = control.counters().frames_fetched;
        poll_until(|| control.counters().frames_fetched > after_timeout).await;
        assert_eq!(
            frames
                .borrow_and_update()
                .as_ref()
                .map(|f| f.payload.bytes()),
            Some(live.as_slice())
        );
        assert_eq!(control.counters().session_restarts, 0);
        control.shutdown();
    });
    assert_eq!(factory.factory.released.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn still_stream_never_fires_shutter_when_idle_even_with_capture_when_idle() {
    use crate::transport::sim::sony::sony_camera_with_controls;

    let live = crate::supervisor::testing::jpeg(32, 32);
    let still = crate::supervisor::testing::jpeg(64, 64);
    let (cam, controls) = sony_camera_with_controls(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: live.clone(),
        still,
        ..SonySimConfig::default()
    });
    let (samples_tx, mut samples_rx) = watch::channel(None);
    let (sup, control) = actor(Factory::new(vec![cam]));
    let sup = sup
        .with_clock(|| tokio::time::Instant::now().into_std())
        .with_still_stream(Duration::from_secs(2))
        .with_sampling(samples_tx, Duration::from_millis(200));

    let (_factory, ()) = tokio::join!(Box::pin(sup.run()), async {
        ready(&control).await;
        let status = control.status_json();
        assert!(status.contains("\"capture_mode\":\"still\""));
        assert!(status.contains("\"still_stream_fallback\":false"));
        assert!(!control.still_stream_fallback());

        // Advance well past multiple idle sample intervals and still intervals while idle.
        for _ in 0..10 {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let sample = samples_rx.borrow_and_update().clone().unwrap();
        assert_eq!(sample.payload.bytes(), live.as_slice());
        assert!(sample.meta.frame_seq >= 4);
        assert_eq!(
            controls
                .shutter_presses
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        control.shutdown();
    });
}

#[tokio::test(start_paused = true)]
async fn still_stream_paces_after_completion_and_serves_cached_high_res_snapshot_within_100mp() {
    use crate::transport::sim::sony::sony_camera_with_controls;

    let live = crate::supervisor::testing::jpeg(32, 32);
    let still = crate::supervisor::testing::jpeg(64, 64);
    let (cam, controls) = sony_camera_with_controls(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: live.clone(),
        still: still.clone(),
        ..SonySimConfig::default()
    });
    let (sup, control) = actor(Factory::new(vec![cam]));
    let sup = sup
        .with_clock(|| tokio::time::Instant::now().into_std())
        .with_still_stream(Duration::from_secs(5));

    let (_factory, ()) = tokio::join!(Box::pin(sup.run()), async {
        ready(&control).await;
        // Idle stale snapshot (> SNAPSHOT_MAX_AGE) refreshes live view with zero shutter clicks.
        tokio::time::sleep(Duration::from_secs(3)).await;
        let idle_snap = tokio::task::spawn_blocking({
            let control = control.clone();
            move || control.snapshot("main")
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(idle_snap, live);
        assert_eq!(
            controls
                .shutter_presses
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
        // Start RTSP demand; first still captures immediately and replaces the frame slot.
        control.demand.send_replace([1, 0, 0]);
        poll_until(|| {
            controls
                .shutter_presses
                .load(std::sync::atomic::Ordering::Relaxed)
                == 1
        })
        .await;
        poll_until(|| {
            control
                .frames
                .borrow()
                .as_ref()
                .is_some_and(|frame| frame.payload.bytes() == still.as_slice())
        })
        .await;
        assert_eq!(
            control
                .frames
                .borrow()
                .as_ref()
                .map(|frame| frame.payload.dimensions()),
            Some((64, 64))
        );
        // Advertise downscaled output_dims (32x32) alongside raw source_dims (64x64).
        control.publish_stream_format((64, 64), (32, 32), None, None);

        // 3s later (> SNAPSHOT_MAX_AGE = 2s, < still_interval = 5s): snapshot serves the cached
        // high-res still without fetching live view or firing a second shutter.
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert_eq!(
            controls
                .shutter_presses
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        let snap = tokio::task::spawn_blocking({
            let control = control.clone();
            move || control.snapshot("main")
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(snap, still);
        assert_eq!(
            controls
                .shutter_presses
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );

        // Next still fires once the 5s post-completion interval elapses.
        tokio::time::sleep(Duration::from_secs(3)).await;
        poll_until(|| {
            controls
                .shutter_presses
                .load(std::sync::atomic::Ordering::Relaxed)
                >= 2
        })
        .await;
        control.shutdown();
    });

    // Header exceeding 100 MP is rejected by latest_frame().
    let (sup_cap, _control_cap) = actor(Factory::new(Vec::new()));
    let mut over_100mp = crate::supervisor::testing::jpeg(32, 32);
    let sof = over_100mp
        .windows(2)
        .position(|w| w[0] == 0xFF && matches!(w[1], 0xC0..=0xC2))
        .unwrap();
    over_100mp[sof + 5..sof + 7].copy_from_slice(&10_000_u16.to_be_bytes());
    over_100mp[sof + 7..sof + 9].copy_from_slice(&12_000_u16.to_be_bytes());
    sup_cap
        .state
        .frames
        .send_replace(Some(session_frame(over_100mp)));
    assert!(sup_cap.state.latest_frame().is_err());
}

#[tokio::test(start_paused = true)]
async fn still_stream_idle_snapshot_returns_live_view_without_mismatch_or_clobbering_still() {
    use crate::transport::sim::sony::sony_camera_with_controls;
    use tracing::instrument::WithSubscriber as _;

    let live = crate::supervisor::testing::jpeg(32, 32);
    let still = crate::supervisor::testing::jpeg(64, 64);
    let (cam, controls) = sony_camera_with_controls(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: live.clone(),
        still: still.clone(),
        ..SonySimConfig::default()
    });
    let (sup, control) = actor(Factory::new(vec![cam]));
    let sup = sup
        .with_clock(|| tokio::time::Instant::now().into_std())
        .with_still_stream(Duration::from_secs(5));
    let capture = LogCapture::new();

    let (_factory, ()) = tokio::join!(
        Box::pin(sup.run()).with_subscriber(capture.dispatch()),
        async {
            ready(&control).await;
            control.demand.send_replace([1, 0, 0]);
            poll_until(|| {
                control
                    .frames
                    .borrow()
                    .as_ref()
                    .is_some_and(|frame| frame.payload.bytes() == still.as_slice())
            })
            .await;
            control.publish_stream_format((64, 64), (32, 32), None, None);
            assert_eq!(
                controls
                    .shutter_presses
                    .load(std::sync::atomic::Ordering::Relaxed),
                1
            );

            // Disconnect RTSP and wait past SNAPSHOT_MAX_AGE.
            control.demand.send_replace([0, 0, 0]);
            tokio::time::sleep(Duration::from_secs(3)).await;
            let snap = tokio::task::spawn_blocking({
                let control = control.clone();
                move || control.snapshot("main")
            })
            .await
            .unwrap()
            .unwrap();
            assert_eq!(snap, live);
            assert_eq!(
                controls
                    .shutter_presses
                    .load(std::sync::atomic::Ordering::Relaxed),
                1
            );
            assert_eq!(
                control
                    .frames
                    .borrow()
                    .as_ref()
                    .map(|frame| frame.payload.bytes()),
                Some(still.as_slice())
            );
            control.shutdown();
        }
    );
    assert!(
        !capture.text().contains("snapshot_size_mismatch"),
        "{}",
        capture.text()
    );
}

#[tokio::test(start_paused = true)]
async fn still_stream_idle_sampling_delivers_live_view_and_retains_cached_still() {
    use crate::transport::sim::sony::sony_camera_with_controls;

    let live = crate::supervisor::testing::jpeg(32, 32);
    let still = crate::supervisor::testing::jpeg(64, 64);
    let (cam, controls) = sony_camera_with_controls(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: live.clone(),
        still: still.clone(),
        ..SonySimConfig::default()
    });
    let (samples_tx, mut samples_rx) = watch::channel(None);
    let (sup, control) = actor(Factory::new(vec![cam]));
    let sup = sup
        .with_clock(|| tokio::time::Instant::now().into_std())
        .with_still_stream(Duration::from_secs(5))
        .with_sampling(samples_tx, Duration::from_millis(200));

    let (_factory, ()) = tokio::join!(Box::pin(sup.run()), async {
        ready(&control).await;
        control.demand.send_replace([1, 0, 0]);
        poll_until(|| {
            control
                .frames
                .borrow()
                .as_ref()
                .is_some_and(|frame| frame.payload.bytes() == still.as_slice())
        })
        .await;
        control.publish_stream_format((64, 64), (32, 32), None, None);
        let seq_before_idle = samples_rx
            .borrow_and_update()
            .as_ref()
            .map_or(0, |sample| sample.meta.frame_seq);

        // Disconnect RTSP; idle CV ticks publish 32x32 live view without overwriting the 64x64
        // still or advancing `last_frame`, so a later idle snapshot also returns live view.
        control.demand.send_replace([0, 0, 0]);
        tokio::time::sleep(Duration::from_secs(3)).await;
        let sample = samples_rx.borrow_and_update().clone().unwrap();
        assert_eq!(sample.payload.bytes(), live.as_slice());
        assert_eq!(sample.payload.dimensions(), (32, 32));
        assert!(sample.meta.frame_seq > seq_before_idle);
        assert_eq!(
            control
                .frames
                .borrow()
                .as_ref()
                .map(|frame| frame.payload.bytes()),
            Some(still.as_slice())
        );
        assert_eq!(
            controls
                .shutter_presses
                .load(std::sync::atomic::Ordering::Relaxed),
            1
        );
        let snap = tokio::task::spawn_blocking({
            let control = control.clone();
            move || control.snapshot("main")
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(snap, live);
        assert_eq!(
            control
                .frames
                .borrow()
                .as_ref()
                .map(|frame| frame.payload.bytes()),
            Some(still.as_slice())
        );
        control.shutdown();
    });
}

#[tokio::test(start_paused = true)]
async fn live_snapshot_and_still_stream_idle_sampling_propagate_errors() {
    use crate::supervisor::testing::{FakeCamera, FakeSource, yuyv_payload};

    // Cover `Err` propagation for `RefreshStaleLiveView` and still-stream `idle_due`.
    let mut cam_live_snap_err = FakeCamera::new(vec![yuyv_payload(64, 48)]);
    cam_live_snap_err
        .frames
        .push_back(Err(CameraError::Timeout));
    let (actor, control) = Supervisor::from_source(
        FakeSource::new(vec![cam_live_snap_err]),
        Duration::from_millis(20),
    )
    .unwrap();
    let (_src, ()) = tokio::join!(Box::pin(actor.run()), async {
        ready(&control).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        let snap_ctrl = control.clone();
        let res = tokio::task::spawn_blocking(move || snap_ctrl.snapshot("main"))
            .await
            .unwrap();
        assert!(res.is_err());
        control.shutdown();
    });

    let mut cam_idle_still_err = FakeCamera::new(vec![yuyv_payload(64, 48), yuyv_payload(64, 48)]);
    cam_idle_still_err
        .frames
        .push_back(Err(CameraError::Disconnected));
    let (samples_tx, _samples_rx) = watch::channel(None);
    let (actor, control) = Supervisor::from_source(
        FakeSource::new(vec![cam_idle_still_err]),
        Duration::from_millis(20),
    )
    .unwrap();
    let actor = actor
        .with_still_stream(Duration::from_secs(5))
        .with_sampling(samples_tx, Duration::from_millis(30));
    let (_src, ()) = tokio::join!(Box::pin(actor.run()), async {
        ready(&control).await;
        tokio::time::sleep(Duration::from_millis(180)).await;
        assert!(control.counters().session_restarts >= 1);
        control.shutdown();
    });
}

#[tokio::test(start_paused = true)]
async fn fake_session_covers_still_stream_idle_direct_and_cached_still_snapshots() {
    use crate::supervisor::testing::{FakeCamera, FakeSource};

    let live = crate::supervisor::testing::jpeg(32, 32);
    let still = crate::supervisor::testing::jpeg(64, 64);
    let live_payload = || jpeg_payload_from_bytes(Arc::from(live.clone()));

    // 1. Idle `with_still_stream` snapshot hits `RefreshIdleLiveViewDirect` success on FakeSession.
    let cam_idle = FakeCamera::new(vec![live_payload(), live_payload()]);
    let (actor, control) =
        Supervisor::from_source(FakeSource::new(vec![cam_idle]), Duration::from_millis(20))
            .unwrap();
    let actor = actor.with_still_stream(Duration::from_secs(5));
    let (_src, ()) = tokio::join!(Box::pin(actor.run()), async {
        ready(&control).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        let snap = tokio::task::spawn_blocking({
            let control = control.clone();
            move || control.snapshot("main")
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(snap, live);
        control.shutdown();
    });

    // 2. Active `with_still_stream` snapshot after SNAPSHOT_MAX_AGE hits `ServeCachedStill` on
    // FakeSession.
    let mut cam_still = FakeCamera::new(vec![live_payload()]);
    cam_still.still_capture = true;
    cam_still.still_results.push_back(Ok(StillObject {
        object_format: FORMAT_EXIF_JPEG,
        data: still.clone(),
    }));
    let (actor, control) =
        Supervisor::from_source(FakeSource::new(vec![cam_still]), Duration::from_millis(20))
            .unwrap();
    let actor = actor.with_still_stream(Duration::from_secs(5));
    let (_src, ()) = tokio::join!(Box::pin(actor.run()), async {
        ready(&control).await;
        control.demand.send_replace([1, 0, 0]);
        poll_until(|| {
            control
                .frames
                .borrow()
                .as_ref()
                .is_some_and(|frame| frame.payload.bytes() == still.as_slice())
        })
        .await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        let snap = tokio::task::spawn_blocking({
            let control = control.clone();
            move || control.snapshot("main")
        })
        .await
        .unwrap()
        .unwrap();
        assert_eq!(snap, still);
        control.shutdown();
    });
}

#[tokio::test(start_paused = true)]
async fn validate_direct_snapshot_and_jpeg_cap_cover_all_outcomes() {
    use crate::supervisor::testing::{FakeCamera, FakeSource, yuyv_payload};
    use tracing::instrument::WithSubscriber as _;

    // Malformed JPEG returns Ok(None) from jpeg_dimensions_within_cap and passes through both
    // validate_direct_snapshot and latest_frame without logging snapshot_size_mismatch.
    assert_eq!(jpeg_dimensions_within_cap(b"not-a-jpeg"), Ok(None));
    let malformed = jpeg_payload_from_bytes(Arc::from(b"not-a-jpeg".to_vec()));
    assert!(validate_direct_snapshot(malformed.clone()).is_ok());
    let (sup, _control) = actor(Factory::new(Vec::new()));
    sup.state.frames.send_replace(Some(SessionFrame {
        session_gen: 1,
        payload: malformed,
    }));
    assert!(matches!(
        sup.state.latest_frame(),
        Ok(SnapshotPayload::Live(_))
    ));

    // Raw non-JPEG FramePayload passes validate_direct_snapshot directly.
    assert!(validate_direct_snapshot(yuyv_payload(64, 48)).is_ok());

    // Over-100 MP SOF0 header returned by RefreshIdleLiveViewDirect is rejected before calling
    // record_sample_only (no frames_fetched bump or SampleSlot publish) and logs
    // snapshot_size_mismatch.
    let live = crate::supervisor::testing::jpeg(32, 32);
    let mut over_100mp = live.clone();
    let sof = over_100mp
        .windows(2)
        .position(|w| w[0] == 0xFF && matches!(w[1], 0xC0..=0xC2))
        .unwrap();
    over_100mp[sof + 5..sof + 7].copy_from_slice(&10_000_u16.to_be_bytes());
    over_100mp[sof + 7..sof + 9].copy_from_slice(&12_000_u16.to_be_bytes());
    let cam = FakeCamera::new(vec![
        jpeg_payload_from_bytes(Arc::from(live)),
        jpeg_payload_from_bytes(Arc::from(over_100mp)),
    ]);
    let (sample_tx, sample_rx) = watch::channel(None);
    let (actor, control) =
        Supervisor::from_source(FakeSource::new(vec![cam]), Duration::from_millis(20)).unwrap();
    let actor = actor
        .with_still_stream(Duration::from_secs(5))
        .with_sampling(sample_tx, Duration::ZERO);
    let capture = LogCapture::new();
    let (_src, ()) = tokio::join!(
        Box::pin(actor.run()).with_subscriber(capture.dispatch()),
        async {
            ready(&control).await;
            let fetched_before = control.counters().frames_fetched;
            let seq_before = sample_rx.borrow().as_ref().unwrap().meta.frame_seq;
            tokio::time::sleep(Duration::from_secs(3)).await;
            let res = tokio::task::spawn_blocking({
                let control = control.clone();
                move || control.snapshot("main")
            })
            .await
            .unwrap();
            assert_eq!(res, Err(SnapshotError));
            assert_eq!(control.counters().frames_fetched, fetched_before);
            assert_eq!(
                sample_rx.borrow().as_ref().unwrap().meta.frame_seq,
                seq_before
            );
            control.shutdown();
        }
    );
    assert!(capture.text().contains("snapshot_size_mismatch"));
}

#[test]
fn sample_slot_rejects_stale_session_publishes_after_disconnect_or_reconnect() {
    let (tx, rx) = watch::channel(None);
    let slot = SampleSlot::new(tx, Instant::now);
    let payload = |b: u8| jpeg_payload_from_bytes(Arc::from(vec![b]));
    assert!(!slot.publish_for_session(1, payload(1)));
    slot.begin_session(1);
    assert!(slot.publish_for_session(1, payload(2)));
    assert_eq!(rx.borrow().as_ref().unwrap().meta.session_gen, 1);
    assert_eq!(rx.borrow().as_ref().unwrap().meta.frame_seq, 1);
    slot.clear();
    assert!(!slot.publish_for_session(1, payload(3)));
    assert!(rx.borrow().is_none());
    slot.begin_session(2);
    assert!(!slot.publish_for_session(1, payload(4)));
    assert!(rx.borrow().is_none());
    assert!(slot.publish_for_session(2, payload(5)));
    assert_eq!(rx.borrow().as_ref().unwrap().meta.session_gen, 2);
    assert_eq!(rx.borrow().as_ref().unwrap().meta.frame_seq, 1);
}

#[tokio::test(start_paused = true)]
async fn still_stream_falls_back_in_movie_mode_and_reprobes_on_relevant_property_change_with_backoff()
 {
    use crate::transport::sim::sony::sony_camera_with_controls;
    use tracing::instrument::WithSubscriber;

    let live = crate::supervisor::testing::jpeg(32, 32);
    let still = crate::supervisor::testing::jpeg(64, 64);

    // Case 1: Movie mode (CaptureRefused) -> live-view fallback -> noisy property ignored ->
    // relevant property triggers backoff-gated re-probe -> recovers to still mode.
    let (cam, controls) = sony_camera_with_controls(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: live.clone(),
        still: still.clone(),
        shutter: Shutter::PressRefused(0x200F),
        ..SonySimConfig::default()
    });
    let (sup, control) = actor(Factory::new(vec![cam]));
    let sup = sup
        .with_clock(|| tokio::time::Instant::now().into_std())
        .with_still_stream(Duration::from_secs(2));
    let capture = LogCapture::new();

    let (_factory, ()) = tokio::join!(
        Box::pin(sup.run()).with_subscriber(capture.dispatch()),
        async {
            ready(&control).await;
            control.demand.send_replace([1, 0, 0]);
            poll_until(|| control.still_stream_fallback()).await;
            assert!(
                control
                    .status_json()
                    .contains("\"still_stream_fallback\":true")
            );
            assert_eq!(control.counters().session_restarts, 0);
            let presses_after_fallback = controls
                .shutter_presses
                .load(std::sync::atomic::Ordering::Relaxed);
            assert_eq!(presses_after_fallback, 1);

            // Noisy battery/focus/memory events do NOT trigger re-probe even past backoff.
            controls.events.lock().unwrap().push((0xC203, vec![0xD20E]));
            controls.events.lock().unwrap().push((0xC203, vec![0xD213]));
            tokio::time::sleep(Duration::from_secs(6)).await;
            assert_eq!(
                controls
                    .shutter_presses
                    .load(std::sync::atomic::Ordering::Relaxed),
                1
            );

            // Relevant property change (ASPECT_RATIO 0xD211) triggers re-probe once backoff has
            // elapsed. Still refused -> backoff doubles to 10s.
            controls.events.lock().unwrap().push((0xC203, vec![0xD211]));
            tokio::time::sleep(Duration::from_secs(6)).await;
            poll_until(|| {
                controls
                    .shutter_presses
                    .load(std::sync::atomic::Ordering::Relaxed)
                    == 2
            })
            .await;
            assert!(control.still_stream_fallback());

            // Switch camera back to Photo mode and emit ASPECT_RATIO change; must wait full 10s
            // doubled backoff before re-probing, then recover to still mode cleanly.
            *controls.shutter.lock().unwrap() = Shutter::Works;
            controls.events.lock().unwrap().push((0xC203, vec![0xD211]));
            tokio::time::sleep(Duration::from_secs(6)).await;
            assert!(control.still_stream_fallback());
            tokio::time::sleep(Duration::from_secs(6)).await;
            poll_until(|| !control.still_stream_fallback()).await;
            poll_until(|| {
                control
                    .frames
                    .borrow()
                    .as_ref()
                    .is_some_and(|frame| frame.payload.bytes() == still.as_slice())
            })
            .await;
            assert_eq!(control.counters().session_restarts, 0);

            // Non-JPEG still payload after clean shutter release also falls back cleanly.
            *controls.still.lock().unwrap() = b"raw-only-not-jpeg".to_vec();
            tokio::time::sleep(Duration::from_secs(3)).await;
            poll_until(|| control.still_stream_fallback()).await;
            assert_eq!(control.counters().session_restarts, 0);

            control.shutdown();
        }
    );
    assert!(
        capture.text().contains("still_stream_fallback_live_view"),
        "{}",
        capture.text()
    );
}

#[tokio::test(start_paused = true)]
async fn still_stream_rejects_still_exceeding_frame_max_dimension_without_restart() {
    let live = crate::supervisor::testing::jpeg(32, 32);
    let mut over_max_dim = crate::supervisor::testing::jpeg(32, 32);
    let sof = over_max_dim
        .windows(2)
        .position(|w| w[0] == 0xFF && matches!(w[1], 0xC0..=0xC2))
        .unwrap();
    over_max_dim[sof + 5..sof + 7].copy_from_slice(&1_u16.to_be_bytes());
    over_max_dim[sof + 7..sof + 9].copy_from_slice(&20_000_u16.to_be_bytes());
    let cam = sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: live,
        still: over_max_dim,
        ..SonySimConfig::default()
    });
    let (sup, control) = actor(Factory::new(vec![cam]));
    let sup = sup
        .with_clock(|| tokio::time::Instant::now().into_std())
        .with_still_stream(Duration::from_secs(2));
    let (_factory, ()) = tokio::join!(Box::pin(sup.run()), async {
        ready(&control).await;
        control.demand.send_replace([1, 0, 0]);
        poll_until(|| control.still_stream_fallback()).await;
        assert_eq!(control.counters().session_restarts, 0);
        control.shutdown();
    });
}

#[tokio::test(start_paused = true)]
async fn still_stream_handles_unsupported_bodies_and_reconnects_after_fatal_shutter_error() {
    let live = crate::supervisor::testing::jpeg(32, 32);
    let still = crate::supervisor::testing::jpeg(64, 64);

    // Body without StillCapture capability falls back immediately with zero restarts.
    let no_controls = sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: live.clone(),
        shutter: Shutter::NoControls,
        ..SonySimConfig::default()
    });
    let (sup_nocap, control_nocap) = actor(Factory::new(vec![no_controls]));
    let sup_nocap = sup_nocap
        .with_clock(|| tokio::time::Instant::now().into_std())
        .with_still_stream(Duration::from_secs(2));
    let (_f_nocap, ()) = tokio::join!(Box::pin(sup_nocap.run()), async {
        ready(&control_nocap).await;
        control_nocap.demand.send_replace([1, 0, 0]);
        poll_until(|| control_nocap.still_stream_fallback()).await;
        assert_eq!(control_nocap.counters().session_restarts, 0);
        control_nocap.shutdown();
    });

    // Fatal press+release failure still ends the session and reconnects cleanly.
    let fatal = sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: live.clone(),
        shutter: Shutter::PressAndReleaseRefused(0x200F),
        ..SonySimConfig::default()
    });
    let recovered = sony_camera(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: live,
        still: still.clone(),
        shutter: Shutter::Works,
        ..SonySimConfig::default()
    });
    let (sup_fatal, control_fatal) = actor(Factory::new(vec![fatal, recovered]));
    let sup_fatal = sup_fatal
        .with_clock(|| tokio::time::Instant::now().into_std())
        .with_still_stream(Duration::from_secs(2));
    let (_f_fatal, ()) = tokio::join!(Box::pin(sup_fatal.run()), async {
        ready(&control_fatal).await;
        control_fatal.demand.send_replace([1, 0, 0]);
        poll_until(|| control_fatal.counters().session_restarts == 1).await;
        poll_until(|| {
            control_fatal
                .frames
                .borrow()
                .as_ref()
                .is_some_and(|frame| frame.payload.bytes() == still.as_slice())
        })
        .await;
        assert!(!control_fatal.still_stream_fallback());
        control_fatal.shutdown();
    });

    // Direct helper coverage for both event- and property-diff-triggered reprobe classification.
    assert!(
        !crate::supervisor::sony_source::has_relevant_still_reprobe_change(
            &[crate::sony::SonyEvent::PropertyChanged(
                crate::sony::prop::BATTERY_REMAINING
            )],
            &[
                crate::sony::prop::LIVE_VIEW_STATUS,
                crate::sony::prop::OBJECT_IN_MEMORY,
                crate::sony::prop::TOTAL_BATTERY_LEVEL_INDICATOR,
                crate::sony::prop::TOTAL_BATTERY_REMAINING,
            ],
        )
    );
    for code in [
        crate::sony::prop::TOTAL_BATTERY_LEVEL_INDICATOR,
        crate::sony::prop::TOTAL_BATTERY_REMAINING,
    ] {
        assert!(
            !crate::supervisor::sony_source::has_relevant_still_reprobe_change(
                &[crate::sony::SonyEvent::PropertyChanged(code)],
                &[],
            )
        );
    }
    assert!(
        crate::supervisor::sony_source::has_relevant_still_reprobe_change(
            &[],
            &[crate::ptp::DevicePropCode(0xD211)],
        )
    );
}

#[test]
fn latest_frame_hands_off_raw_payloads_for_off_actor_jpeg_encoding_and_checks_dimensions() {
    use crate::media::{ColorRange, FramePayload};

    let (mut sup, control) = actor(Factory::new(Vec::new()));
    let logs = LogCapture::new();

    // YUYV 64x48 raw frame hands off via Arc clone from `latest_frame()` and encodes off-actor
    // inside `Control::snapshot` (incrementing `snapshots_served`).
    let yuyv = FramePayload::yuyv(
        Arc::from([160_u8, 100, 160, 150].repeat(32 * 48)),
        64,
        48,
        ColorRange::Limited,
    )
    .unwrap();
    control.publish_stream_format((64, 48), (64, 48), None, None);
    sup.state.frames.send_replace(Some(SessionFrame {
        session_gen: 1,
        payload: yuyv,
    }));
    let snap_control = control.clone();
    let caller = std::thread::spawn(move || snap_control.snapshot("main"));
    let reply = sup.state.snapshots.blocking_recv().unwrap();
    let payload = sup.state.latest_frame().unwrap();
    assert!(matches!(
        payload,
        SnapshotPayload::Live(FramePayload::Yuyv { .. })
    ));
    reply.send(Ok(payload)).unwrap();
    let yuyv_jpeg = caller.join().unwrap().unwrap();
    assert_eq!(JpegDecoder::dimensions(&yuyv_jpeg), Ok((64, 48)));
    assert!(crate::rtp::jpeg::JpegInfo::parse(&yuyv_jpeg).is_ok());
    assert_eq!(control.counters().snapshots_served, 1);

    // Grey8 340x340 IR frame (published source_dims = 340x340, output_dims = 336x336) encodes cleanly.
    let grey = FramePayload::grey8(
        Arc::from(vec![180_u8; 340 * 340]),
        340,
        340,
        ColorRange::Full,
    )
    .unwrap();
    control.publish_stream_format((340, 340), (336, 336), None, None);
    sup.state.frames.send_replace(Some(SessionFrame {
        session_gen: 1,
        payload: grey,
    }));
    let grey_jpeg = sup.state.latest_frame().unwrap().into_jpeg().unwrap();
    assert_eq!(JpegDecoder::dimensions(&grey_jpeg), Ok((340, 340)));

    // NV12 and Y16 also encode cleanly when no format is published yet.
    let (sup_unpub, _) = actor(Factory::new(Vec::new()));
    let nv12 = FramePayload::nv12(
        Arc::from(vec![128_u8; 16 * 16 * 3 / 2]),
        16,
        16,
        ColorRange::Limited,
    )
    .unwrap();
    sup_unpub.state.frames.send_replace(Some(SessionFrame {
        session_gen: 1,
        payload: nv12,
    }));
    assert_eq!(
        JpegDecoder::dimensions(&sup_unpub.state.latest_frame().unwrap().into_jpeg().unwrap()),
        Ok((16, 16))
    );

    let y16 = FramePayload::y16(
        Arc::from(vec![0x80_u8; 16 * 16 * 2]),
        16,
        16,
        ColorRange::Full,
    )
    .unwrap();
    sup_unpub.state.frames.send_replace(Some(SessionFrame {
        session_gen: 1,
        payload: y16,
    }));
    assert_eq!(
        JpegDecoder::dimensions(&sup_unpub.state.latest_frame().unwrap().into_jpeg().unwrap()),
        Ok((16, 16))
    );

    // Mismatched published source_dims refuses raw snapshot and logs snapshot_size_mismatch.
    control.publish_stream_format((64, 48), (64, 48), None, None);
    tracing::dispatcher::with_default(&logs.dispatch(), || {
        assert!(sup.state.latest_frame().is_err());
    });
    assert!(logs.text().contains("snapshot_size_mismatch"));

    // Invalid unvalidated raw buffer fails closed off-actor inside `Control::snapshot` and
    // increments `snapshots_refused`.
    let bad_raw = FramePayload::Yuyv {
        bytes: Arc::from([0_u8; 3]),
        width: 64,
        height: 48,
        range: ColorRange::Limited,
    };
    sup.state.frames.send_replace(Some(SessionFrame {
        session_gen: 1,
        payload: bad_raw,
    }));
    let snap_control = control.clone();
    let caller = std::thread::spawn(move || snap_control.snapshot("main"));
    let reply = sup.state.snapshots.blocking_recv().unwrap();
    reply.send(sup.state.latest_frame()).unwrap();
    assert_eq!(caller.join().unwrap(), Err(SnapshotError));
    assert_eq!(control.counters().snapshots_refused, 1);
}

#[test]
fn camera_error_and_still_object_cover_categories_and_redacted_debug() {
    use crate::sony::SonyError;
    use crate::supervisor::source::CameraError;

    let secret = b"synthetic-still-secret-bytes".to_vec();
    let still = StillObject {
        object_format: 0x3801,
        data: secret.clone(),
    };
    let debug = format!("{still:?}");
    assert!(debug.contains("0x3801"), "{debug}");
    assert!(
        debug.contains(&format!("bytes: {}", secret.len())),
        "{debug}"
    );
    assert!(!debug.contains("synthetic-still-secret"), "{debug}");
    assert!(!debug.contains("115, 121, 110"), "{debug}");
    assert!(!debug.contains("data: ["), "{debug}");

    let non_fatal = [
        CameraError::from(SonyError::CaptureUnsupported),
        CameraError::from(SonyError::CaptureRefused {
            operation: "press_and_hold",
            code: 0x200F,
        }),
        CameraError::from(SonyError::CaptureTimeout {
            timeout: Duration::from_secs(5),
        }),
    ];
    for err in &non_fatal {
        assert!(err.is_non_fatal_still(), "{err:?}");
        assert!(!err.is_handshake_refusal(), "{err:?}");
        assert_ne!(err.to_string(), "");
    }

    let fatal = [
        CameraError::Disconnected,
        CameraError::Timeout,
        CameraError::Busy,
        CameraError::Permission,
        CameraError::Protocol("negotiation"),
        CameraError::Transport("stream_io"),
        CameraError::from(SonyError::SdioUnsupported),
    ];
    for err in &fatal {
        assert!(!err.is_non_fatal_still(), "{err:?}");
        assert_ne!(err.to_string(), "");
    }
    assert!(CameraError::from(SonyError::SdioUnsupported).is_handshake_refusal());
    assert!(!CameraError::Disconnected.is_handshake_refusal());
}

#[tokio::test(start_paused = true)]
async fn non_sony_fake_source_exercises_park_idle_reconnect_and_still_unsupported() {
    use crate::detect::ObjectClass;
    use crate::supervisor::testing::{FakeCamera, FakeSource, grey8_payload, yuyv_payload};

    // Camera 1: parks cleanly once with Ok(()), re-arms after active streaming + stale snapshot,
    // handles StillUnsupported fallback on manual snapshot + event still, then disconnects while
    // parked idle with Err(CameraError::Disconnected).
    let mut cam1 = FakeCamera::new(vec![yuyv_payload(64, 48), yuyv_payload(64, 48)]);
    cam1.park_results.push_back(Ok(()));
    cam1.park_results.push_back(Ok(()));
    cam1.park_results.push_back(Err(CameraError::Disconnected));
    let cam1_parks = Arc::clone(&cam1.park_calls);
    let cam1_closed = Arc::clone(&cam1.closed);

    // Camera 2: handshake refusal exercises CameraSource::refusal_delay default (`None`).
    let mut cam2 = FakeCamera::new(Vec::new());
    cam2.open_error = Some(CameraError::from(crate::sony::SonyError::SdioUnsupported));

    // Camera 3: Grey8 340x340 reconnect recovery.
    let cam3 = FakeCamera::new(vec![grey8_payload(340, 340)]);
    let cam3_closed = Arc::clone(&cam3.closed);

    let source = FakeSource::new(vec![cam1, cam2, cam3]);
    let released = Arc::clone(&source.released);
    let (event_tx, event_rx) = mpsc::channel(1);
    let (actor, control) = Supervisor::from_source(source, Duration::from_millis(20)).unwrap();
    let actor =
        actor
            .with_still_snapshots(true)
            .with_event_still(event_rx, Duration::from_secs(1), None);

    let work = async {
        ready(&control).await;
        // Let park_idle fire once and complete Ok(()) without busy-spinning.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(*cam1_parks.lock().unwrap(), 1);
        assert_eq!(control.status(), CameraStatus::Ready { battery: None });

        // Telemetry tick fires poll_events() default (`Ok(false)`) and keeps session alive.
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(*cam1_parks.lock().unwrap(), 1);

        // Full-resolution snapshot hits CameraSession::capture_still default (`StillUnsupported`),
        // falls back to live-view YUYV encoded off-actor (refreshing stale frame & re-arming park).
        let snap_control = control.clone();
        let snap = tokio::task::spawn_blocking(move || snap_control.snapshot("main"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(JpegDecoder::dimensions(&snap), Ok((64, 48)));
        assert_eq!(control.counters().snapshots_fallback, 1);

        // Second idle park completes Ok(()) after stale snapshot refresh re-armed idle_parked.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(*cam1_parks.lock().unwrap(), 2);

        // Event-still trigger hits StillUnsupported and stays connected.
        event_tx
            .send(EventStillTrigger {
                event_id: "fake-1".into(),
                class: ObjectClass::Person,
                confidence: 0.9,
                session_gen: 1,
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(control.counters().event_stills_failed, 1);

        // Demand active -> inactive re-arms park_idle; third park returns Err(Disconnected) and
        // reconnects past cam2 (refusal_delay default None) to cam3 (Grey8 340x340).
        control.demand.send_replace([1, 0, 0]);
        tokio::time::sleep(Duration::from_millis(30)).await;
        control.demand.send_replace([0, 0, 0]);
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut frames = control.frames.clone();
            loop {
                if frames
                    .borrow_and_update()
                    .as_ref()
                    .is_some_and(|f| f.payload.dimensions() == (340, 340))
                {
                    break;
                }
                frames.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(*cam1_parks.lock().unwrap(), 3);
        assert_eq!(*cam1_closed.lock().unwrap(), 1);
        assert!(control.counters().session_restarts >= 2);
        control.shutdown();
    };
    let (source, ()) = tokio::join!(Box::pin(actor.run()), work);
    assert_eq!(source.released.lock().unwrap().len(), 3);
    assert_eq!(released.lock().unwrap().len(), 3);
    assert_eq!(*cam3_closed.lock().unwrap(), 1);
}

#[tokio::test(start_paused = true)]
async fn independent_sources_keep_frames_and_faults_separate() {
    use crate::supervisor::testing::{FakeCamera, FakeSource, grey8_payload, yuyv_payload};

    let a_frame = yuyv_payload(64, 48);
    let b_frame = grey8_payload(64, 48);
    let b_next = grey8_payload(80, 48);
    let mut a_camera = FakeCamera::new(vec![a_frame.clone()]);
    a_camera.frames.push_back(Err(CameraError::Disconnected));
    let b_camera = FakeCamera::new(vec![b_frame.clone(), b_next.clone()]);
    let (a, a_control) =
        Supervisor::from_source(FakeSource::new(vec![a_camera]), Duration::from_millis(20))
            .unwrap();
    let (b, b_control) =
        Supervisor::from_source(FakeSource::new(vec![b_camera]), Duration::from_millis(20))
            .unwrap();
    let work = async {
        tokio::time::timeout(Duration::from_secs(1), ready(&a_control))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), ready(&b_control))
            .await
            .unwrap();
        assert_eq!(a_control.frames.borrow().as_ref().unwrap().payload, a_frame);
        assert_eq!(b_control.frames.borrow().as_ref().unwrap().payload, b_frame);

        a_control.demand.send_replace([1, 0, 0]);
        tokio::time::timeout(Duration::from_secs(1), async {
            while a_control.status() != CameraStatus::Disconnected {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(a_control.frames.borrow().is_none());
        assert_eq!(b_control.status(), CameraStatus::Ready { battery: None });
        assert_eq!(b_control.frames.borrow().as_ref().unwrap().payload, b_frame);

        b_control.demand.send_replace([1, 0, 0]);
        tokio::time::timeout(Duration::from_secs(1), async {
            let mut frames = b_control.frames.clone();
            loop {
                if frames
                    .borrow_and_update()
                    .as_ref()
                    .is_some_and(|f| f.payload == b_next)
                {
                    break;
                }
                frames.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        assert_eq!(a_control.status(), CameraStatus::Disconnected);
        assert!(a_control.frames.borrow().is_none());
        a_control.shutdown();
        b_control.shutdown();
    };
    let (_, _, ()) = tokio::join!(a.run(), b.run(), work);
}

#[tokio::test(start_paused = true)]
async fn non_sony_fake_source_falls_back_cleanly_in_still_stream_mode() {
    use crate::supervisor::testing::{FakeCamera, FakeSource, yuyv_payload};

    let source = FakeSource::new(vec![FakeCamera::new(vec![yuyv_payload(64, 48)])]);
    let (actor, control) = Supervisor::from_source(source, Duration::from_millis(20)).unwrap();
    let actor = actor.with_still_stream(Duration::from_secs(2));
    let work = async {
        ready(&control).await;
        control.demand.send_replace([1, 0, 0]);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(control.still_stream_fallback());
        control.shutdown();
    };
    let (source, ()) = tokio::join!(Box::pin(actor.run()), work);
    assert_eq!(source.released.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn sony_source_recovers_handle_when_session_open_fails() {
    use crate::transport::{Endpoint, sim::Fault};

    let mut cam = camera();
    cam.inject(Endpoint::BulkOut, 0, Fault::Disconnect);
    let factory = Factory::new(vec![cam]);
    let released = Arc::clone(&factory.released);
    let (actor, control) = actor(factory);
    let work = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        control.shutdown();
    };
    let (source, ()) = tokio::join!(Box::pin(actor.run()), work);
    let _ = source.into_factory();
    assert_eq!(released.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn minimal_camera_source_uses_all_default_trait_methods() {
    use crate::supervisor::source::{
        CameraSession, CameraSource, ProbeSummary, SourceCapabilities,
    };
    use crate::supervisor::testing::yuyv_payload;

    struct MinimalSession(FramePayload);
    impl CameraSession for MinimalSession {
        fn capabilities(&self) -> SourceCapabilities {
            SourceCapabilities {
                live_view: true,
                still_capture: false,
                telemetry: false,
            }
        }
        fn next_frame(&mut self) -> impl Future<Output = Result<FramePayload, CameraError>> + Send {
            std::future::ready(Ok(self.0.clone()))
        }
        fn probe_summary(&self) -> ProbeSummary {
            ProbeSummary {
                protocol_label: "minimal",
                capabilities: self.capabilities(),
                battery: self.telemetry(),
                negotiated_format: None,
            }
        }
    }

    let mut session = MinimalSession(yuyv_payload(16, 16));
    assert_eq!(session.telemetry(), None);
    session.wait_ready().await.unwrap();
    assert!(matches!(
        session.capture_still().await,
        Err(CameraError::StillUnsupported)
    ));
    assert!(!session.poll_events().await.unwrap());
    assert!(session.sony_capabilities().is_none());
    assert_eq!(session.probe_summary().protocol_label, "minimal");
    assert_eq!(session.next_frame().await.unwrap().dimensions(), (16, 16));
    let _park = session.park_idle();
    let source = crate::supervisor::testing::FakeSource::new(Vec::new());
    assert_eq!(source.refusal_delay(), None);
}

#[tokio::test(start_paused = true)]
async fn fake_source_exercises_idle_sampling_and_mid_frame_stop() {
    use crate::supervisor::testing::{FakeCamera, FakeSource, yuyv_payload};

    // Idle CV sampling: Ok then Err ends the session cleanly.
    let mut cam1 = FakeCamera::new(vec![yuyv_payload(64, 48), yuyv_payload(64, 48)]);
    cam1.frames.push_back(Err(CameraError::Disconnected));
    let (samples_tx, _samples_rx) = watch::channel(None);
    let (actor, control) =
        Supervisor::from_source(FakeSource::new(vec![cam1]), Duration::from_millis(20)).unwrap();
    let actor = actor.with_sampling(samples_tx, Duration::from_millis(30));
    let work = async {
        ready(&control).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        control.shutdown();
    };
    let _ = tokio::join!(Box::pin(actor.run()), work);

    // Stop set during `next_frame` hits top-of-loop `*self.stop.borrow()` exit cleanly.
    let (mut actor, control) = Supervisor::from_source(
        FakeSource::new(vec![FakeCamera::new(vec![yuyv_payload(64, 48)])]),
        Duration::from_millis(20),
    )
    .unwrap();
    actor.source.steps[0]
        .as_mut()
        .unwrap()
        .as_mut()
        .unwrap()
        .stop_on_next_frame = Some(control.stop.clone());
    let _ = actor.run().await;
}

#[tokio::test(start_paused = true)]
async fn fake_source_exercises_connected_error_reprobe_and_eof_paths() {
    use crate::detect::ObjectClass;
    use crate::supervisor::testing::{FakeCamera, FakeSource, yuyv_payload};

    let trigger = |session_gen| EventStillTrigger {
        event_id: format!("evt-{session_gen}"),
        class: ObjectClass::Person,
        confidence: 0.9,
        session_gen,
    };

    let mut cam_snap_err = FakeCamera::new(vec![yuyv_payload(64, 48)]);
    cam_snap_err.frames.push_back(Err(CameraError::Timeout));

    let mut cam_active_err = FakeCamera::new(vec![yuyv_payload(64, 48)]);
    cam_active_err.frames.push_back(Err(CameraError::Timeout));

    let mut cam_event_err = FakeCamera::new(vec![yuyv_payload(64, 48)]);
    cam_event_err
        .still_results
        .push_back(Err(CameraError::Disconnected));

    let mut cam_poll_err = FakeCamera::new(vec![yuyv_payload(64, 48)]);
    cam_poll_err.poll_results.push_back(Err(CameraError::Busy));

    let mut cam_reprobe = FakeCamera::new(vec![yuyv_payload(64, 48)]);
    cam_reprobe.still_capture = true;
    cam_reprobe
        .still_results
        .push_back(Err(CameraError::StillRefused {
            operation: "press",
            code: 0x200F,
        }));
    cam_reprobe.poll_results.push_back(Ok(true));
    cam_reprobe.close_error = Some(CameraError::Transport("close"));

    let (event_tx, event_rx) = mpsc::channel(2);
    let source = FakeSource::new(vec![
        cam_snap_err,
        cam_active_err,
        cam_event_err,
        cam_poll_err,
        cam_reprobe,
    ]);
    let (actor, control) = Supervisor::from_source(source, Duration::from_millis(20)).unwrap();
    let actor = actor
        .with_still_stream(Duration::from_secs(2))
        .with_event_still(event_rx, Duration::from_secs(1), None);
    let work = async {
        // 1) Stale snapshot error ends session 1.
        ready(&control).await;
        tokio::time::sleep(Duration::from_secs(3)).await;
        let snap_ctrl = control.clone();
        let res = tokio::task::spawn_blocking(move || snap_ctrl.snapshot("main"))
            .await
            .unwrap();
        assert!(res.is_err());

        // 2) Active fetch error ends session 2.
        tokio::time::sleep(Duration::from_millis(250)).await;
        ready(&control).await;
        control.demand.send_replace([1, 0, 0]);
        tokio::time::sleep(Duration::from_millis(100)).await;
        control.demand.send_replace([0, 0, 0]);

        // 3) Fatal event-still error ends session 3.
        tokio::time::sleep(Duration::from_millis(250)).await;
        ready(&control).await;
        event_tx.send(trigger(3)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        // 4) poll_events error ends session 4.
        tokio::time::sleep(Duration::from_millis(250)).await;
        ready(&control).await;
        tokio::time::sleep(Duration::from_secs(6)).await;

        // 5) Reprobe with still_capture=true + poll_events=Ok(true), drop event_tx, drop snapshots.
        tokio::time::sleep(Duration::from_millis(250)).await;
        ready(&control).await;
        control.demand.send_replace([1, 0, 0]);
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert!(control.still_stream_fallback());
        tokio::time::sleep(Duration::from_secs(6)).await;
        drop(event_tx);
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(control.snapshots);
        tokio::time::sleep(Duration::from_millis(20)).await;
        control.stop.send_replace(true);
    };
    let (source, ()) = tokio::join!(Box::pin(actor.run()), work);
    assert_eq!(source.released.lock().unwrap().len(), 5);
}

#[tokio::test(start_paused = true)]
async fn sub_stream_only_demand_drives_capture_and_stops_when_cleared() {
    let (actor, control) = actor(Factory::new(vec![camera()]));
    let work = async {
        ready(&control).await;
        let baseline = control.counters().frames_fetched;
        control.demand.send_replace([0, 0, 1]);
        tokio::time::sleep(Duration::from_millis(60)).await;
        let after_sub = control.counters().frames_fetched;
        assert!(after_sub > baseline);
        control.demand.send_replace([0, 0, 0]);
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert_eq!(control.counters().frames_fetched, after_sub);
        control.shutdown();
    };
    let (factory, ()) = tokio::join!(Box::pin(actor.run()), work);
    assert_eq!(factory.factory.released.lock().unwrap()[0].reset_count(), 0);
}

struct PtzFakeSession {
    ptz: Arc<crate::onvif::ptz::FakePtzController>,
    frame: FramePayload,
}

impl CameraSession for PtzFakeSession {
    fn capabilities(&self) -> crate::supervisor::source::SourceCapabilities {
        crate::supervisor::source::SourceCapabilities {
            live_view: true,
            still_capture: false,
            telemetry: false,
        }
    }
    fn next_frame(&mut self) -> impl Future<Output = Result<FramePayload, CameraError>> + Send {
        std::future::ready(Ok(self.frame.clone()))
    }
    fn probe_summary(&self) -> crate::supervisor::source::ProbeSummary {
        crate::supervisor::source::ProbeSummary {
            protocol_label: "ptz-fake",
            capabilities: self.capabilities(),
            battery: None,
            negotiated_format: None,
        }
    }
    fn control_capabilities(&self) -> crate::supervisor::source::ControlCapabilities {
        use crate::onvif::ptz::PtzController as _;
        crate::supervisor::source::ControlCapabilities {
            ptz: Some(self.ptz.capabilities()),
            imaging: None,
        }
    }
    fn ptz_status(
        &mut self,
    ) -> impl Future<
        Output = Result<
            Result<crate::onvif::ptz::PtzStatus, crate::onvif::ptz::PtzError>,
            crate::supervisor::source::CameraError,
        >,
    > + Send {
        use crate::onvif::ptz::PtzController as _;
        std::future::ready(Ok(self.ptz.status("main")))
    }
    fn ptz_absolute_move(
        &mut self, pos: crate::onvif::ptz::PtzPosition, speed: Option<crate::onvif::ptz::PtzSpeed>,
    ) -> impl Future<
        Output = Result<
            Result<(), crate::onvif::ptz::PtzError>,
            crate::supervisor::source::CameraError,
        >,
    > + Send {
        use crate::onvif::ptz::PtzController as _;
        std::future::ready(Ok(self.ptz.absolute_move("main", pos, speed)))
    }
    fn ptz_relative_move(
        &mut self, tr: crate::onvif::ptz::PtzTranslation,
        speed: Option<crate::onvif::ptz::PtzSpeed>,
    ) -> impl Future<
        Output = Result<
            Result<(), crate::onvif::ptz::PtzError>,
            crate::supervisor::source::CameraError,
        >,
    > + Send {
        use crate::onvif::ptz::PtzController as _;
        std::future::ready(Ok(self.ptz.relative_move("main", tr, speed)))
    }
    fn ptz_continuous_move(
        &mut self, vel: crate::onvif::ptz::PtzVelocity, timeout: Option<Duration>,
    ) -> impl Future<
        Output = Result<
            Result<(), crate::onvif::ptz::PtzError>,
            crate::supervisor::source::CameraError,
        >,
    > + Send {
        use crate::onvif::ptz::PtzController as _;
        std::future::ready(Ok(self.ptz.continuous_move("main", vel, timeout)))
    }
    fn ptz_stop(
        &mut self, pan_tilt: bool, zoom: bool,
    ) -> impl Future<
        Output = Result<
            Result<(), crate::onvif::ptz::PtzError>,
            crate::supervisor::source::CameraError,
        >,
    > + Send {
        use crate::onvif::ptz::PtzController as _;
        std::future::ready(Ok(self.ptz.stop("main", pan_tilt, zoom)))
    }
    fn ptz_presets(
        &mut self,
    ) -> impl Future<
        Output = Result<
            Result<Vec<crate::onvif::ptz::PtzPreset>, crate::onvif::ptz::PtzError>,
            crate::supervisor::source::CameraError,
        >,
    > + Send {
        use crate::onvif::ptz::PtzController as _;
        std::future::ready(Ok(self.ptz.presets("main")))
    }
    fn ptz_set_preset(
        &mut self, name: Option<&str>, token: Option<&str>,
    ) -> impl Future<
        Output = Result<
            Result<String, crate::onvif::ptz::PtzError>,
            crate::supervisor::source::CameraError,
        >,
    > + Send {
        use crate::onvif::ptz::PtzController as _;
        std::future::ready(Ok(self.ptz.set_preset("main", name, token)))
    }
    fn ptz_goto_preset(
        &mut self, token: &str, speed: Option<crate::onvif::ptz::PtzSpeed>,
    ) -> impl Future<
        Output = Result<
            Result<(), crate::onvif::ptz::PtzError>,
            crate::supervisor::source::CameraError,
        >,
    > + Send {
        use crate::onvif::ptz::PtzController as _;
        std::future::ready(Ok(self.ptz.goto_preset("main", token, speed)))
    }
    fn ptz_remove_preset(
        &mut self, token: &str,
    ) -> impl Future<
        Output = Result<
            Result<(), crate::onvif::ptz::PtzError>,
            crate::supervisor::source::CameraError,
        >,
    > + Send {
        use crate::onvif::ptz::PtzController as _;
        std::future::ready(Ok(self.ptz.remove_preset("main", token)))
    }
}

struct PtzFakeSource(Option<Arc<crate::onvif::ptz::FakePtzController>>);

impl crate::supervisor::source::CameraSource for PtzFakeSource {
    type Camera = Arc<crate::onvif::ptz::FakePtzController>;
    type Session = PtzFakeSession;
    fn connect(&mut self) -> impl Future<Output = Result<Option<Self::Camera>, OpenError>> + Send {
        std::future::ready(Ok(self.0.take()))
    }
    async fn run_session<R: Send, B: crate::supervisor::source::SessionBody<Self::Session, R>>(
        &mut self, ptz: Self::Camera, _clock: fn() -> Instant, body: B,
    ) -> (Self::Camera, Result<R, CameraError>) {
        let mut session = PtzFakeSession {
            ptz: Arc::clone(&ptz),
            frame: super::super::testing::yuyv_payload(32, 32),
        };
        let res = body.run(&mut session).await;
        (ptz, res)
    }
    fn release(&mut self, _camera: Self::Camera) -> impl Future<Output = ()> + Send {
        std::future::ready(())
    }
    fn pause(&self, delay: Duration) -> impl Future<Output = ()> + Send {
        tokio::time::sleep(delay)
    }
}

#[tokio::test]
async fn camera_control_dispatches_sony_imaging_and_stops_on_channel_close() {
    use crate::onvif::imaging::{
        DEFAULT_VIDEO_SOURCE_TOKEN, ExposureMode, ImagingController, ImagingSettings,
    };
    use crate::onvif::ptz::PtzController;
    use crate::supervisor::testing::jpeg;
    use crate::transport::sim::sony::{SonySimConfig, sony_camera_with_imaging};

    let cam = sony_camera_with_imaging(SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: jpeg(32, 32),
        ..SonySimConfig::default()
    });
    let (actor, control) = actor(Factory::new(vec![cam]));
    let work = async {
        ready(&control).await;
        let cc = control.camera_control();
        assert!(ImagingController::is_supported(&cc));
        assert!(!PtzController::is_supported(&cc));

        let cc_read = cc.clone();
        let initial = tokio::task::spawn_blocking(move || {
            cc_read.settings(DEFAULT_VIDEO_SOURCE_TOKEN).unwrap()
        })
        .await
        .unwrap();
        assert_eq!(initial.exposure_mode, Some(ExposureMode::Auto));

        let cc_write = cc.clone();
        tokio::task::spawn_blocking(move || {
            cc_write
                .set_settings(
                    DEFAULT_VIDEO_SOURCE_TOKEN,
                    &ImagingSettings {
                        exposure_mode: Some(ExposureMode::Manual),
                        exposure_time_us: Some(2_500.0),
                        ..ImagingSettings::default()
                    },
                    false,
                )
                .unwrap();
            let updated = cc_write.settings(DEFAULT_VIDEO_SOURCE_TOKEN).unwrap();
            assert_eq!(updated.exposure_mode, Some(ExposureMode::Manual));
            assert_eq!(updated.exposure_time_us, Some(2_500.0));
            let _ = cc_write.options(DEFAULT_VIDEO_SOURCE_TOKEN).unwrap();
            let _ = ImagingController::status(&cc_write, DEFAULT_VIDEO_SOURCE_TOKEN).unwrap();
        })
        .await
        .unwrap();

        // Exercise `op = self.controls.recv() => None` exit cleanly while keeping snapshots/stop alive.
        drop(cc);
        drop(control.controls);
        tokio::time::sleep(Duration::from_millis(10)).await;
        control.stop.send_replace(true);
    };
    let (factory, ()) = tokio::join!(Box::pin(actor.run()), work);
    assert_eq!(factory.factory.released.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn camera_control_dispatches_ptz_session_ops() {
    use crate::onvif::ptz::{
        FakePtzController, PtzController, PtzPosition, PtzPreset, PtzTranslation, PtzVelocity,
    };

    let ptz = Arc::new(FakePtzController::default());
    let ptz_source = PtzFakeSource(Some(ptz));
    ptz_source.pause(Duration::from_millis(1)).await;
    let (actor, control) = Supervisor::from_source(ptz_source, Duration::from_millis(20)).unwrap();
    let work = async {
        ready(&control).await;
        let cc = control.camera_control();
        assert!(PtzController::is_supported(&cc));
        assert!(PtzController::capabilities(&cc).axes.pan_tilt);
        let cc_run = cc.clone();
        tokio::task::spawn_blocking(move || {
            cc_run
                .absolute_move(
                    "main",
                    PtzPosition::new(0.5, -0.25, 0.75).unwrap(),
                    Some(crate::onvif::ptz::PtzSpeed::default()),
                )
                .unwrap();
            let preset = cc_run.set_preset("main", Some("Desk"), None).unwrap();
            cc_run
                .relative_move("main", PtzTranslation::new(0.1, 0.1, -0.1).unwrap(), None)
                .unwrap();
            cc_run
                .continuous_move("main", PtzVelocity::new(0.2, 0.0, 0.0).unwrap(), None)
                .unwrap();
            cc_run.stop("main", true, true).unwrap();
            assert_eq!(cc_run.presets("main").unwrap().len(), 1);
            cc_run.goto_preset("main", &preset, None).unwrap();
            let status = PtzController::status(&cc_run, "main").unwrap();
            assert!((status.position.pan - 0.5).abs() < 1e-5);
            assert!(cc_run.set_preset("main", None, Some("bad space")).is_err());
            assert!(cc_run.set_preset("main", Some("   "), None).is_err());
            assert!(cc_run.goto_preset("main", "bad space", None).is_err());
            assert!(cc_run.remove_preset("main", "bad space").is_err());
            cc_run.remove_preset("main", &preset).unwrap();
            assert_eq!(cc_run.presets("main").unwrap(), Vec::<PtzPreset>::new());
            assert_eq!(
                cc_run.remove_preset("main", &preset),
                Err(crate::onvif::ptz::PtzError::NoPreset)
            );
        })
        .await
        .unwrap();
        control.shutdown();
    };
    let (_src, ()) = tokio::join!(Box::pin(actor.run()), work);

    let mut check_session = PtzFakeSession {
        ptz: Arc::new(FakePtzController::default()),
        frame: super::super::testing::yuyv_payload(32, 32),
    };
    assert!(check_session.capabilities().live_view);
    assert!(check_session.next_frame().await.is_ok());
    assert_eq!(check_session.probe_summary().protocol_label, "ptz-fake");
}

#[tokio::test]
async fn camera_control_rejects_unsupported_ptz_and_drains_queued_ops_on_shutdown() {
    use crate::onvif::imaging::{DEFAULT_VIDEO_SOURCE_TOKEN, ImagingController, ImagingOptions};
    use crate::onvif::ptz::{
        FakePtzController, PtzAxes, PtzCapabilities, PtzController, PtzMoveModes, PtzPosition,
        PtzTranslation, PtzVelocity,
    };
    use crate::supervisor::source::ControlCapabilities;
    use crate::supervisor::testing::FakeSource;

    let limited_ptz = Arc::new(FakePtzController::new(PtzCapabilities {
        axes: PtzAxes::default(),
        moves: PtzMoveModes {
            absolute: false,
            relative: false,
            continuous: false,
        },
        max_presets: 0,
    }));
    let (actor, control) =
        Supervisor::from_source(PtzFakeSource(Some(limited_ptz)), Duration::from_millis(20))
            .unwrap();
    let work = async {
        ready(&control).await;
        let cc = control.camera_control();
        assert!(
            cc.absolute_move("main", PtzPosition::default(), None)
                .is_err()
        );
        assert!(
            cc.relative_move("main", PtzTranslation::default(), None)
                .is_err()
        );
        assert!(
            cc.continuous_move("main", PtzVelocity::default(), None)
                .is_err()
        );
        assert!(cc.presets("main").is_err());
        assert!(cc.set_preset("main", None, None).is_err());
        assert!(cc.goto_preset("main", "p1", None).is_err());
        assert!(cc.remove_preset("main", "p1").is_err());
        control.shutdown();
    };
    let (_src, ()) = tokio::join!(Box::pin(actor.run()), work);

    let (actor, control) =
        Supervisor::from_source(FakeSource::new(Vec::new()), Duration::from_millis(20)).unwrap();
    actor
        .state
        .frames
        .send_replace(Some(session_frame(vec![1_u8])));
    actor
        .state
        .publish_control_capabilities(ControlCapabilities {
            ptz: None,
            imaging: Some(ImagingOptions::default()),
        });
    let mut replies = Vec::new();
    for _ in 0..8 {
        let (tx, rx) = blocking::sync_channel(1);
        control
            .controls
            .try_send((0, super::super::control::ControlOp::ImagingSettings(tx)))
            .unwrap();
        replies.push(rx);
    }
    // Queue is now full while imaging_supported is true -> hits dispatch's try_send_control Err.
    assert!(
        control
            .camera_control()
            .settings(DEFAULT_VIDEO_SOURCE_TOKEN)
            .is_err()
    );
    control.shutdown();
    let _ = actor.run().await;
    for rx in replies {
        assert!(rx.recv().unwrap().is_err());
    }
}

#[tokio::test]
async fn control_capabilities_persist_across_disconnect_and_reject_queued_ops() {
    use crate::onvif::imaging::{DEFAULT_VIDEO_SOURCE_TOKEN, ImagingController, ImagingError};
    use crate::supervisor::testing::jpeg;
    use crate::transport::sim::sony::{SonySimConfig, sony_camera_with_imaging};
    use crate::transport::{Endpoint, sim::Fault};

    let sim = SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: jpeg(32, 32),
        ..SonySimConfig::default()
    };
    let (baseline, ctrl) = actor(Factory::new(vec![sony_camera_with_imaging(sim.clone())]));
    let (baseline, ()) = tokio::join!(Box::pin(baseline.run()), async {
        ready(&ctrl).await;
        ctrl.shutdown();
    });
    let startup_commands = baseline.factory.released.lock().unwrap()[0]
        .commands()
        .len();

    let mut cam = sony_camera_with_imaging(sim);
    cam.inject(Endpoint::BulkOut, startup_commands, Fault::Disconnect);
    let (actor, control) = actor(Factory::new(vec![cam]));
    let work = async {
        ready(&control).await;
        let cc = control.camera_control();
        assert!(ImagingController::is_supported(&cc));

        let mut status = control.status.clone();
        status.borrow_and_update();
        control.demand.send_replace([1, 0, 0]);
        status.changed().await.unwrap();
        assert_eq!(*status.borrow(), super::super::CameraStatus::Disconnected);
        // Capabilities are retained across disconnect, while control requests fail as unavailable.
        assert!(ImagingController::is_supported(&cc));
        assert_eq!(
            cc.options(DEFAULT_VIDEO_SOURCE_TOKEN),
            Err(ImagingError::Controller("camera unavailable".to_owned()))
        );
        assert_eq!(
            cc.settings(DEFAULT_VIDEO_SOURCE_TOKEN),
            Err(ImagingError::Controller("camera unavailable".to_owned()))
        );
        control.shutdown();
    };
    let (_factory, ()) = tokio::join!(Box::pin(actor.run()), work);
}

#[tokio::test]
async fn captured_control_is_rejected_after_actual_reconnect() {
    use crate::onvif::imaging::{
        DEFAULT_VIDEO_SOURCE_TOKEN, ExposureMode, ImagingController, ImagingError, ImagingSettings,
    };
    use crate::supervisor::control::ControlOp;
    use crate::supervisor::testing::jpeg;
    use crate::transport::sim::sony::{SonySimConfig, sony_camera_with_imaging};
    use crate::transport::{Endpoint, sim::Fault};

    let cfg = SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: jpeg(32, 32),
        ..SonySimConfig::default()
    };
    let (baseline, baseline_control) =
        actor(Factory::new(vec![sony_camera_with_imaging(cfg.clone())]));
    let (baseline, ()) = tokio::join!(Box::pin(baseline.run()), async {
        ready(&baseline_control).await;
        baseline_control.shutdown();
    });
    let startup_transfers = baseline.factory.released.lock().unwrap()[0]
        .bulk_out_transfers()
        .len()
        .saturating_sub(1); // Exclude CloseSession after shutdown.
    let mut first = sony_camera_with_imaging(cfg.clone());
    first.inject(Endpoint::BulkOut, startup_transfers, Fault::Disconnect);
    let (actor, control) = actor(Factory::new(vec![first, sony_camera_with_imaging(cfg)]));
    let work = async {
        ready(&control).await;
        let generation = control.control_generation().unwrap();
        control.demand.send_replace([1, 0, 0]);
        poll_until(|| {
            control
                .control_generation()
                .is_some_and(|current| current != generation)
        })
        .await;
        control.demand.send_replace([0, 0, 0]);
        let (tx, rx) = blocking::sync_channel(1);
        control
            .send_control_for_generation(
                generation,
                ControlOp::SetImagingSettings {
                    settings: ImagingSettings {
                        exposure_mode: Some(ExposureMode::Manual),
                        ..ImagingSettings::default()
                    },
                    force_persistence: false,
                    reply: tx,
                },
            )
            .unwrap();
        let result = tokio::task::spawn_blocking(move || rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            result,
            Err(ImagingError::Controller("camera unavailable".to_owned()))
        );
        let cc = control.camera_control();
        let actual = tokio::task::spawn_blocking(move || cc.settings(DEFAULT_VIDEO_SOURCE_TOKEN))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(actual.exposure_mode, Some(ExposureMode::Auto));
        control.shutdown();
    };
    let (_source, ()) = tokio::join!(Box::pin(actor.run()), work);
}

#[tokio::test]
async fn stale_control_is_rejected_by_replacement_session() {
    use crate::onvif::ptz::{FakePtzController, PtzError};
    use crate::supervisor::control::ControlOp;
    use crate::supervisor::testing::FakeSource;

    let (mut actor, control) =
        Supervisor::from_source(FakeSource::new(Vec::new()), Duration::from_millis(20)).unwrap();
    actor.state.session_gen = 2;
    let (tx, rx) = blocking::sync_channel(1);
    control
        .controls
        .try_send((1, ControlOp::PtzStatus(tx)))
        .unwrap();
    let mut session = PtzFakeSession {
        ptz: Arc::new(FakePtzController::default()),
        frame: super::super::testing::yuyv_payload(32, 32),
    };
    let work = async {
        let result = tokio::task::spawn_blocking(move || rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            result,
            Err(PtzError::Controller("camera unavailable".to_owned()))
        );
        control.shutdown();
    };
    let (result, ()) = tokio::join!(actor.state.connected(&mut session), work);
    assert!(result.is_ok());
}

#[tokio::test]
async fn camera_control_rejects_invalid_settings_and_dropped_replies() {
    use crate::onvif::imaging::{
        DEFAULT_VIDEO_SOURCE_TOKEN, ImagingController, ImagingError, ImagingOptions,
        ImagingSettings,
    };
    use crate::onvif::ptz::{PtzCapabilities, PtzController, PtzError};
    use crate::supervisor::source::ControlCapabilities;
    use crate::supervisor::testing::FakeSource;

    let (mut actor, control) =
        Supervisor::from_source(FakeSource::new(Vec::new()), Duration::from_millis(20)).unwrap();
    actor
        .state
        .publish_control_capabilities(ControlCapabilities {
            ptz: Some(PtzCapabilities::default()),
            imaging: Some(ImagingOptions::default()),
        });
    control.set_allowed_profiles(vec!["main".to_owned()]);
    let cam_ctrl = control.camera_control();

    // Invalid imaging settings fail `validate_settings` before dispatch.
    assert!(
        cam_ctrl
            .set_settings(
                DEFAULT_VIDEO_SOURCE_TOKEN,
                &ImagingSettings {
                    contrast: Some(500.0),
                    ..ImagingSettings::default()
                },
                false,
            )
            .is_err()
    );
    // Disconnected PTZ status fails `!has_active_session()`.
    assert_eq!(
        PtzController::status(&cam_ctrl, "main"),
        Err(PtzError::Controller("camera unavailable".to_owned()))
    );

    // Dropping a queued `ControlOp` without sending exercises `recv_timeout` Err.
    actor
        .state
        .frames
        .send_replace(Some(session_frame(vec![1_u8])));
    let cam_drop = cam_ctrl.clone();
    let handle = std::thread::spawn(move || cam_drop.settings(DEFAULT_VIDEO_SOURCE_TOKEN));
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    let popped = loop {
        if let Ok(op) = actor.state.controls.try_recv() {
            break op;
        }
        assert!(std::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(2)).await;
    };
    drop(popped);
    assert_eq!(
        handle.join().unwrap(),
        Err(ImagingError::Controller("camera unavailable".to_owned()))
    );
}

#[tokio::test]
async fn fake_session_connected_handles_control_op_and_channel_close() {
    use crate::supervisor::control::ControlOp;
    use crate::supervisor::testing::{FakeCamera, FakeSource, yuyv_payload};

    struct RunFakeConnected;

    impl SessionBody<crate::supervisor::testing::FakeSession, ()> for RunFakeConnected {
        async fn run(
            self, session: &mut crate::supervisor::testing::FakeSession,
        ) -> Result<(), CameraError> {
            let (mut actor, control) =
                Supervisor::from_source(FakeSource::new(Vec::new()), Duration::from_millis(20))
                    .unwrap();
            let (tx, rx) = blocking::sync_channel(1);
            let Control {
                controls,
                stop: keep_stop,
                snapshots: keep_snapshots,
                ..
            } = control;
            controls
                .try_send((0, ControlOp::ImagingSettings(tx)))
                .unwrap();
            let work = async {
                let reply = tokio::task::spawn_blocking(move || rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(reply.is_err());
                drop(controls);
            };
            let (result, ()) = tokio::join!(actor.state.connected(session), work);
            drop((keep_stop, keep_snapshots));
            assert!(result.is_ok());
            Ok(())
        }
    }

    let mut source = FakeSource::new(vec![FakeCamera::new(vec![yuyv_payload(32, 32)])]);
    let camera = source.connect().await.unwrap().unwrap();
    let (camera, res) = source
        .run_session(camera, Instant::now, RunFakeConnected)
        .await;
    res.unwrap();
    source.release(camera).await;
}

#[tokio::test]
async fn fake_session_fatal_control_error_disconnects_and_reconnects() {
    use crate::onvif::imaging::ImagingError;
    use crate::supervisor::control::ControlOp;
    use crate::supervisor::testing::{FakeCamera, FakeSource, yuyv_payload};

    let mut cam1 = FakeCamera::new(vec![yuyv_payload(32, 32)]);
    cam1.control_error = Some(CameraError::Disconnected);
    let cam2 = FakeCamera::new(vec![yuyv_payload(32, 32)]);
    let (actor, control) =
        Supervisor::from_source(FakeSource::new(vec![cam1, cam2]), Duration::from_millis(20))
            .unwrap();
    let (source, ()) = tokio::join!(Box::pin(actor.run()), async {
        ready(&control).await;
        let gen1 = control.control_generation().unwrap();
        let (tx, rx) = blocking::sync_channel(1);
        control
            .send_control_for_generation(gen1, ControlOp::ImagingSettings(tx))
            .unwrap();
        let reply = tokio::task::spawn_blocking(move || rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            reply,
            Err(ImagingError::Controller("camera unavailable".to_owned()))
        );
        poll_until(|| {
            control
                .control_generation()
                .is_some_and(|current| current != gen1)
        })
        .await;
        ready(&control).await;
        control.shutdown();
    });
    assert_eq!(source.released.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn sony_fatal_imaging_control_disconnects_and_reconnects_immediately() {
    use crate::onvif::imaging::{
        DEFAULT_VIDEO_SOURCE_TOKEN, ExposureMode, ImagingController, ImagingError, ImagingSettings,
    };
    use crate::supervisor::testing::jpeg;
    use crate::transport::sim::sony::{SonySimConfig, sony_camera_with_imaging};
    use crate::transport::{Endpoint, sim::Fault};

    let cfg = SonySimConfig {
        warmup_reads: 0,
        live_view_jpeg: jpeg(32, 32),
        ..SonySimConfig::default()
    };
    let (baseline, baseline_control) =
        actor(Factory::new(vec![sony_camera_with_imaging(cfg.clone())]));
    let (baseline, ()) = tokio::join!(Box::pin(baseline.run()), async {
        ready(&baseline_control).await;
        baseline_control.shutdown();
    });
    let startup_transfers = baseline.factory.released.lock().unwrap()[0]
        .bulk_out_transfers()
        .len()
        .saturating_sub(1);

    let mut first = sony_camera_with_imaging(cfg.clone());
    first.inject(Endpoint::BulkOut, startup_transfers, Fault::Disconnect);
    let (actor, control) = actor(Factory::new(vec![first, sony_camera_with_imaging(cfg)]));
    let (source, ()) = tokio::join!(Box::pin(actor.run()), async {
        ready(&control).await;
        let gen1 = control.control_generation().unwrap();
        let cc = control.camera_control();
        let write_result = tokio::task::spawn_blocking(move || {
            cc.set_settings(
                DEFAULT_VIDEO_SOURCE_TOKEN,
                &ImagingSettings {
                    exposure_mode: Some(ExposureMode::Manual),
                    ..ImagingSettings::default()
                },
                false,
            )
        })
        .await
        .unwrap();
        assert_eq!(
            write_result,
            Err(ImagingError::Controller("camera unavailable".to_owned()))
        );
        tokio::time::timeout(
            Duration::from_secs(2),
            poll_until(|| {
                control
                    .control_generation()
                    .is_some_and(|current| current != gen1)
            }),
        )
        .await
        .unwrap();
        ready(&control).await;
        control.shutdown();
    });
    assert_eq!(source.factory.released.lock().unwrap().len(), 2);
}

struct SlowFrameSession {
    delay: Duration,
    origin: tokio::time::Instant,
    frame: FramePayload,
    fetch_starts: Arc<std::sync::Mutex<Vec<Duration>>>,
    telemetry_polls: Arc<std::sync::atomic::AtomicUsize>,
}

impl CameraSession for SlowFrameSession {
    fn capabilities(&self) -> crate::supervisor::source::SourceCapabilities {
        crate::supervisor::source::SourceCapabilities {
            live_view: true,
            still_capture: false,
            telemetry: true,
        }
    }

    async fn next_frame(&mut self) -> Result<FramePayload, CameraError> {
        self.fetch_starts
            .lock()
            .unwrap()
            .push(self.origin.elapsed());
        tokio::time::sleep(self.delay).await;
        Ok(self.frame.clone())
    }

    fn poll_events(&mut self) -> impl Future<Output = Result<bool, CameraError>> + Send {
        self.telemetry_polls.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Ok(false))
    }

    fn probe_summary(&self) -> crate::supervisor::source::ProbeSummary {
        crate::supervisor::source::ProbeSummary {
            protocol_label: "slow-fake",
            capabilities: self.capabilities(),
            battery: None,
            negotiated_format: None,
        }
    }
}

#[tokio::test(start_paused = true)]
async fn live_view_pacing_anchors_to_tick_start_and_absorbs_fetch_latency() {
    use crate::supervisor::testing::{FakeSource, yuyv_payload};

    // Normal live-view mode: 25 ms I/O is absorbed within the 66 ms frame interval.
    let (mut actor, control) =
        Supervisor::from_source(FakeSource::new(Vec::new()), Duration::from_millis(66)).unwrap();
    control.demand.send_replace([1, 0, 0]);
    let fetch_starts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let telemetry_polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut session = SlowFrameSession {
        delay: Duration::from_millis(25),
        origin: tokio::time::Instant::now(),
        frame: yuyv_payload(32, 32),
        fetch_starts: Arc::clone(&fetch_starts),
        telemetry_polls: Arc::clone(&telemetry_polls),
    };
    assert_eq!(session.probe_summary().protocol_label, "slow-fake");
    assert!(session.capabilities().live_view);
    let (result, ()) = tokio::join!(actor.state.connected(&mut session), async {
        tokio::time::sleep(Duration::from_millis(230)).await;
        control.shutdown();
    });
    assert!(result.is_ok());
    assert_eq!(
        *fetch_starts.lock().unwrap(),
        vec![
            Duration::ZERO,
            Duration::from_millis(66),
            Duration::from_millis(132),
            Duration::from_millis(198),
        ]
    );

    // Still-stream fallback live-view path also anchors to tick_start across entry and steady state.
    let (actor, control) =
        Supervisor::from_source(FakeSource::new(Vec::new()), Duration::from_millis(66)).unwrap();
    let mut actor = actor.with_still_stream(Duration::from_secs(10));
    control.demand.send_replace([1, 0, 0]);
    let fallback_starts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut fallback_session = SlowFrameSession {
        delay: Duration::from_millis(25),
        origin: tokio::time::Instant::now(),
        frame: yuyv_payload(32, 32),
        fetch_starts: Arc::clone(&fallback_starts),
        telemetry_polls,
    };
    let (result, ()) = tokio::join!(actor.state.connected(&mut fallback_session), async {
        tokio::time::sleep(Duration::from_millis(170)).await;
        control.shutdown();
    });
    assert!(result.is_ok());
    assert!(control.still_stream_fallback());
    assert_eq!(
        *fallback_starts.lock().unwrap(),
        vec![
            Duration::ZERO,
            Duration::from_millis(66),
            Duration::from_millis(132),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn slow_live_view_fetches_exceeding_frame_interval_do_not_starve_telemetry() {
    use crate::supervisor::testing::{FakeSource, yuyv_payload};

    let (mut actor, control) =
        Supervisor::from_source(FakeSource::new(Vec::new()), Duration::from_millis(50)).unwrap();
    control.demand.send_replace([1, 0, 0]);
    let fetch_starts = Arc::new(std::sync::Mutex::new(Vec::new()));
    let telemetry_polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let mut session = SlowFrameSession {
        delay: Duration::from_millis(80),
        origin: tokio::time::Instant::now(),
        frame: yuyv_payload(32, 32),
        fetch_starts: Arc::clone(&fetch_starts),
        telemetry_polls: Arc::clone(&telemetry_polls),
    };
    let (result, ()) = tokio::join!(actor.state.connected(&mut session), async {
        tokio::time::sleep(Duration::from_secs(11)).await;
        control.shutdown();
    });
    assert!(result.is_ok());
    assert_eq!(telemetry_polls.load(Ordering::SeqCst), 2);
    assert!(fetch_starts.lock().unwrap().len() >= 130);
}

struct NeverConnector;

impl crate::detect::MqttConnector for NeverConnector {
    type Stream = tokio::io::DuplexStream;

    fn connect(&self) -> impl Future<Output = std::io::Result<Self::Stream>> + Send {
        std::future::pending()
    }
}

struct GatedReadySession {
    entered: Arc<tokio::sync::Notify>,
    gate: Arc<tokio::sync::Notify>,
    result: Option<CameraError>,
}

impl CameraSession for GatedReadySession {
    fn capabilities(&self) -> crate::supervisor::source::SourceCapabilities {
        crate::supervisor::source::SourceCapabilities {
            live_view: true,
            still_capture: false,
            telemetry: false,
        }
    }

    async fn wait_ready(&mut self) -> Result<(), CameraError> {
        self.entered.notify_one();
        self.gate.notified().await;
        self.result.take().map_or(Ok(()), Err)
    }

    fn next_frame(&mut self) -> impl Future<Output = Result<FramePayload, CameraError>> + Send {
        std::future::ready(Err(CameraError::Disconnected))
    }

    fn probe_summary(&self) -> crate::supervisor::source::ProbeSummary {
        crate::supervisor::source::ProbeSummary {
            protocol_label: "gated-ready",
            capabilities: self.capabilities(),
            battery: None,
            negotiated_format: None,
        }
    }
}

struct SlowCloseSource {
    connected: bool,
    stop_on_connect: Option<watch::Sender<bool>>,
    ready_entered: Arc<tokio::sync::Notify>,
    ready_gate: Arc<tokio::sync::Notify>,
    ready_result: Option<CameraError>,
    close_started: Arc<tokio::sync::Notify>,
    close_gate: Arc<tokio::sync::Notify>,
    release_gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
}

impl CameraSource for SlowCloseSource {
    type Camera = ();
    type Session = GatedReadySession;

    fn connect(&mut self) -> impl Future<Output = Result<Option<()>, OpenError>> + Send {
        if let Some(stop) = self.stop_on_connect.take() {
            stop.send_replace(true);
        }
        let item = (!self.connected).then_some(());
        self.connected = true;
        std::future::ready(Ok(item))
    }

    async fn run_session<R: Send, B: SessionBody<Self::Session, R>>(
        &mut self, camera: (), _clock: fn() -> Instant, body: B,
    ) -> ((), Result<R, CameraError>) {
        let mut session = GatedReadySession {
            entered: Arc::clone(&self.ready_entered),
            gate: Arc::clone(&self.ready_gate),
            result: self.ready_result.take(),
        };
        let result = body.run(&mut session).await;
        self.close_started.notify_one();
        self.close_gate.notified().await;
        (camera, result)
    }

    async fn release(&mut self, _camera: ()) {
        if let Some((started, gate)) = self.release_gate.take() {
            started.notify_one();
            gate.notified().await;
        }
    }

    fn pause(&self, _delay: Duration) -> impl Future<Output = ()> + Send {
        std::future::ready(())
    }
}

#[tokio::test]
async fn stopping_during_wait_ready_closes_event_still_mqtt_before_slow_close_finishes() {
    use tokio::sync::Notify;

    use crate::config::Secret;
    use crate::detect::{MqttClient, MqttConfig};

    for ready_result in [None, Some(CameraError::Timeout)] {
        let ready_entered = Arc::new(Notify::new());
        let ready_gate = Arc::new(Notify::new());
        let close_started = Arc::new(Notify::new());
        let close_gate = Arc::new(Notify::new());
        let source = SlowCloseSource {
            connected: false,
            stop_on_connect: None,
            ready_entered: Arc::clone(&ready_entered),
            ready_gate: Arc::clone(&ready_gate),
            ready_result,
            close_started: Arc::clone(&close_started),
            close_gate: Arc::clone(&close_gate),
            release_gate: None,
        };
        source.pause(Duration::ZERO).await;
        let mut probe = GatedReadySession {
            entered: Arc::clone(&ready_entered),
            gate: Arc::clone(&ready_gate),
            result: None,
        };
        assert_eq!(probe.probe_summary().protocol_label, "gated-ready");
        assert!(probe.capabilities().live_view);
        assert!(probe.next_frame().await.is_err());

        let mqtt_cfg = MqttConfig::new(
            Secret::new("user".into()),
            Secret::new("synthetic-pass".into()),
            "tethercam-wait-ready-stop",
            "tethercam_wait_ready_stop",
            "run1",
        );
        let (mqtt_sink, mqtt_client) = MqttClient::new(mqtt_cfg).unwrap();
        let mqtt_task = tokio::spawn(mqtt_client.run(NeverConnector, std::future::pending()));
        let (event_tx, event_rx) = mpsc::channel(1);
        let (sup, control) = Supervisor::from_source(source, Duration::from_millis(20)).unwrap();
        let sup = sup.with_event_still(event_rx, Duration::from_secs(60), Some(mqtt_sink));
        let sup_task = tokio::spawn(sup.run());

        ready_entered.notified().await;
        control.shutdown();
        ready_gate.notify_one();
        close_started.notified().await;

        // The event-still MqttSink must close before slow close() returns for Ok and Err exits.
        tokio::time::timeout(Duration::from_secs(2), mqtt_task)
            .await
            .unwrap()
            .unwrap();

        close_gate.notify_one();
        let _ = sup_task.await.unwrap();
        drop(event_tx);
    }
}

#[tokio::test]
async fn stopping_on_connect_closes_event_still_mqtt_before_slow_release_finishes() {
    use tokio::sync::Notify;

    use crate::config::Secret;
    use crate::detect::{MqttClient, MqttConfig};

    let release_started = Arc::new(Notify::new());
    let release_gate = Arc::new(Notify::new());
    let source = SlowCloseSource {
        connected: false,
        stop_on_connect: None,
        ready_entered: Arc::new(Notify::new()),
        ready_gate: Arc::new(Notify::new()),
        ready_result: None,
        close_started: Arc::new(Notify::new()),
        close_gate: Arc::new(Notify::new()),
        release_gate: Some((Arc::clone(&release_started), Arc::clone(&release_gate))),
    };
    let mqtt_cfg = MqttConfig::new(
        Secret::new("user".into()),
        Secret::new("synthetic-pass".into()),
        "tethercam-connect-stop",
        "tethercam_connect_stop",
        "run1",
    );
    let (mqtt_sink, mqtt_client) = MqttClient::new(mqtt_cfg).unwrap();
    let mqtt_task = tokio::spawn(mqtt_client.run(NeverConnector, std::future::pending()));
    let (event_tx, event_rx) = mpsc::channel(1);
    let (mut sup, control) = Supervisor::from_source(source, Duration::from_millis(20)).unwrap();
    sup.source.stop_on_connect = Some(control.stop.clone());
    let sup = sup.with_event_still(event_rx, Duration::from_secs(60), Some(mqtt_sink));
    let sup_task = tokio::spawn(sup.run());

    release_started.notified().await;

    // Supervisor::run must release event-still MQTT before slow source.release() returns.
    tokio::time::timeout(Duration::from_secs(2), mqtt_task)
        .await
        .unwrap()
        .unwrap();

    release_gate.notify_one();
    let _ = sup_task.await.unwrap();
    drop(event_tx);
}
