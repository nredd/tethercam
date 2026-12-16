//! The `ImageCaptureCore` backend wiring, driven through scripted and simulated boundaries.
//! No native code runs: `run_with` stands in for the main-thread runtime.
//!
//! References:
//! - `docs/macos-camera.md`, Ownership and deadlines

use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::*;
use crate::cli::Command;
use crate::sony::op;
use crate::supervisor::testing::{LogCapture, camera};
use crate::supervisor::{ephemeral_ports, serve_until, with_ephemeral_listeners};
use crate::transport::icc::fake::{Call, Fake, Script, Shared, SimBoundary, SimFaults, Unsettled};
use crate::transport::icc::run_with;
use crate::transport::icc::{Boundary, IccTimeout};

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn device(name: &str) -> IccDeviceId {
    IccDeviceId::new(name.into()).unwrap()
}

fn script(shared: &Shared) -> std::sync::MutexGuard<'_, Script> {
    shared.lock().unwrap()
}

fn scripted(setup: impl FnOnce(&mut Script)) -> (Fake, Shared) {
    let (fake, shared) = Fake::new();
    setup(&mut script(&shared));
    (fake, shared)
}

fn options(command: Command) -> Options {
    Options {
        command,
        config: None,
        simulate: None,
        no_discovery: true,
        report: false,
    }
}

fn free_cfg() -> Config {
    let mut cfg = Config::generate().unwrap();
    cfg.rtsp_address = "127.0.0.1".parse().unwrap();
    cfg.onvif_address = cfg.rtsp_address;
    // One-shot worker tests never hand ports to `serve_source`; `check_host` binds `:0` directly.
    cfg.rtsp_port = 0;
    cfg.onvif_port = 0;
    cfg
}

fn service_cfg() -> Config {
    let mut cfg = Config::generate().unwrap();
    cfg.rtsp_address = "127.0.0.1".parse().unwrap();
    cfg.onvif_address = cfg.rtsp_address;
    cfg
}

#[test]
fn every_discovery_failure_maps_to_a_sanitized_open_category() {
    for (error, expected) in [
        (IccError::Permission, OpenError::Permission),
        (IccError::Busy, OpenError::Busy),
        (IccError::AdmissionExpired, OpenError::Busy),
        (IccError::DeadlineExceeded, OpenError::Busy),
        (IccError::Removed, OpenError::Disconnected),
        (IccError::Disconnected, OpenError::Disconnected),
        (IccError::NotFound, OpenError::Disconnected),
        (IccError::Quarantined, OpenError::Disconnected),
        (IccError::Ambiguous, OpenError::Ambiguous),
        (IccError::NativeFailure, OpenError::Discovery),
        (IccError::Runtime, OpenError::Discovery),
    ] {
        assert_eq!(open_error(error), expected, "{error:?}");
    }
}

/// The outcome of one connect, reduced to what the policy decides.
async fn attempt(factory: &mut IccFactory) -> Result<bool, OpenError> {
    factory.connect().await.map(|camera| camera.is_none())
}

#[test]
fn discovery_outcomes_leave_the_handle_with_the_factory() {
    let logs = LogCapture::new();
    let (fake, _) = scripted(|s| {
        s.discover.push_back(Ok(Vec::new()));
        // One device reported twice and another once: three entries, two distinct cameras.
        s.discover.push_back(Ok(vec![
            device("synthetic-secret-a"),
            device("synthetic-secret-b"),
            device("synthetic-secret-a"),
        ]));
        s.discover.push_back(Err(IccError::Permission));
        s.discover.push_back(Err(IccError::DeadlineExceeded));
        s.discover.push_back(Ok(vec![device("synthetic-secret-a")]));
    });
    let dispatch = logs.dispatch();
    let out = run_with(fake, |handle| {
        tracing::dispatcher::with_default(&dispatch, || {
            runtime().block_on(async {
                let (mut factory, fatal) = IccFactory::new(handle, Selector::SoleCandidate);
                let mut seen = Vec::new();
                for _ in 0..4 {
                    seen.push(attempt(&mut factory).await);
                }
                let camera = factory.connect().await.unwrap().unwrap();
                // A second connect while a camera is outstanding must not reach the boundary.
                seen.push(attempt(&mut factory).await);
                factory.release(camera);
                (seen, *fatal.borrow())
            })
        })
    })
    .unwrap();
    assert_eq!(
        out,
        (
            vec![
                Ok(true),
                Err(OpenError::Ambiguous),
                Err(OpenError::Permission),
                Err(OpenError::Busy),
                Err(OpenError::Busy),
            ],
            false
        )
    );
    let text = logs.text();
    assert!(
        text.contains(r#"event="icc_ambiguous_cameras" candidates=2"#),
        "{text}"
    );
    assert!(text.contains(r#"event="icc_connect_failed" category=camera access restricted"#));
    assert!(!text.contains("synthetic-secret"));
}

#[test]
fn an_error_or_a_reached_camera_also_ends_a_run_of_busy_answers() {
    // Every step is 80% of the limit, so two busy answers of one run are not yet fatal but a
    // third would be: each run below is broken by something other than busy, and never is.
    let (fake, _) = scripted(|s| {
        s.discover.push_back(Err(IccError::Busy));
        s.discover.push_back(Err(IccError::Permission));
        s.discover.push_back(Err(IccError::Busy));
        s.discover.push_back(Err(IccError::Busy));
        s.discover.push_back(Ok(vec![device("synthetic-a")]));
        s.discover.push_back(Err(IccError::Busy));
        s.discover.push_back(Err(IccError::Busy));
    });
    let flags = run_with(fake, |handle| {
        paused_runtime().block_on(async {
            let (mut factory, fatal) = IccFactory::new(handle, Selector::SoleCandidate);
            let step = BUSY_LIMIT * 4 / 5;
            let mut flags = Vec::new();
            // Busy, a refusal, busy: the refusal ended the first run.
            for _ in 0..3 {
                let _ = attempt(&mut factory).await;
                tokio::time::advance(step).await;
                flags.push(*fatal.borrow());
            }
            // Busy, then a camera reached and released: that ended the run too.
            let _ = attempt(&mut factory).await;
            tokio::time::advance(step).await;
            let camera = factory.connect().await.unwrap().unwrap();
            factory.release(camera);
            tokio::time::advance(step).await;
            for _ in 0..2 {
                let _ = attempt(&mut factory).await;
                tokio::time::advance(step).await;
                flags.push(*fatal.borrow());
            }
            flags
        })
    })
    .unwrap();
    assert_eq!(flags, [false; 5]);
}

#[test]
fn a_quarantine_is_terminal_and_refuses_every_later_discovery() {
    let logs = LogCapture::new();
    let (fake, shared) = scripted(|s| s.discover.push_back(Err(IccError::Removed)));
    let dispatch = logs.dispatch();
    let out = run_with(fake, |handle| {
        tracing::dispatcher::with_default(&dispatch, || {
            runtime().block_on(async {
                let (mut factory, fatal) = IccFactory::new(handle, Selector::SoleCandidate);
                let first = attempt(&mut factory).await;
                let flagged = *fatal.borrow();
                let second = attempt(&mut factory).await;
                (first, flagged, second)
            })
        })
    })
    .unwrap();
    assert_eq!(
        out,
        (
            Err(OpenError::Disconnected),
            true,
            Err(OpenError::Disconnected)
        )
    );
    // Only the first attempt reached the native boundary.
    assert_eq!(script(&shared).calls, [Call::Discover]);
    assert!(logs.text().contains("icc_runtime_quarantined"));
}

fn paused_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .start_paused(true)
        .build()
        .unwrap()
}

#[test]
fn a_run_of_busy_answers_past_the_limit_is_fatal_through_the_quarantine_flag() {
    let logs = LogCapture::new();
    let (fake, shared) = scripted(|s| s.discover.extend((0..8).map(|_| Err(IccError::Busy))));
    let dispatch = logs.dispatch();
    let out = run_with(fake, |handle| {
        tracing::dispatcher::with_default(&dispatch, || {
            paused_runtime().block_on(async {
                let (mut factory, fatal) = IccFactory::new(handle, Selector::SoleCandidate);
                // Busy at the start of the run, then up to one tick short of the limit.
                let first = attempt(&mut factory).await;
                tokio::time::advance(BUSY_LIMIT.saturating_sub(Duration::from_secs(1))).await;
                let short = attempt(&mut factory).await;
                let before = *fatal.borrow();
                tokio::time::advance(Duration::from_secs(1)).await;
                let limit = attempt(&mut factory).await;
                let after = *fatal.borrow();
                // Fatal is terminal: nothing more reaches the boundary.
                let refused = attempt(&mut factory).await;
                (first, short, before, limit, after, refused)
            })
        })
    })
    .unwrap();
    assert_eq!(
        out,
        (
            Err(OpenError::Busy),
            Err(OpenError::Busy),
            false,
            Err(OpenError::Busy),
            true,
            Err(OpenError::Disconnected)
        )
    );
    assert_eq!(
        script(&shared).calls,
        [Call::Discover, Call::Discover, Call::Discover]
    );
    let text = logs.text();
    assert!(
        text.contains(r#"event="icc_busy_limit_exceeded" limit_secs=300"#),
        "{text}"
    );
    assert!(text.contains("icc_runtime_quarantined"), "{text}");
}

#[test]
fn the_busy_limit_outlasts_every_wait_the_process_asks_of_the_native_side() {
    // A retired command may still be completing: the longest wait gets as long again.
    let sony = crate::sony::SonyConfig::default();
    let session = SessionConfig::default();
    assert!(BUSY_LIMIT >= sony.download_timeout);
    assert!(BUSY_LIMIT >= session.transaction_timeout);
    assert!(BUSY_LIMIT >= IccTimeout::default().wait());
}

#[test]
fn any_other_outcome_ends_a_run_of_busy_answers() {
    let (fake, _) = scripted(|s| {
        s.discover.push_back(Err(IccError::Busy));
        s.discover.push_back(Err(IccError::Busy));
        // Settled: the run ends, so the busy answers after it start a new one.
        s.discover.push_back(Ok(Vec::new()));
        s.discover.extend((0..3).map(|_| Err(IccError::Busy)));
    });
    let flags = run_with(fake, |handle| {
        paused_runtime().block_on(async {
            let (mut factory, fatal) = IccFactory::new(handle, Selector::SoleCandidate);
            let mut flags = Vec::new();
            for _ in 0..6 {
                let _ = attempt(&mut factory).await;
                // Each step is 80% of the limit. Without the reset the fourth answer would
                // already be far past the limit in one run; with it only the sixth is past the limit.
                tokio::time::advance(BUSY_LIMIT * 4 / 5).await;
                flags.push(*fatal.borrow());
            }
            flags
        })
    })
    .unwrap();
    assert_eq!(flags, [false, false, false, false, false, true]);
}

#[test]
fn sessions_reopen_on_the_one_runtime_after_a_confirmed_close() {
    let boundary = SimBoundary::new(camera());
    let out = run_with(boundary, |handle| {
        runtime().block_on(async {
            use crate::sony::{SonyCamera, SonyConfig};
            let (mut factory, fatal) = IccFactory::new(handle, Selector::SoleCandidate);
            let mut protocols = Vec::new();
            for _ in 0..2 {
                let found = factory.connect().await.unwrap().unwrap();
                let mut session =
                    factory.session(found, SessionConfig::default(), std::time::Instant::now);
                let config = SonyConfig {
                    poll_interval: Duration::ZERO,
                    ..SonyConfig::default()
                };
                let ran =
                    SonyCamera::run(&mut session, config, async |camera| Ok(camera.protocol()))
                        .await;
                protocols.push(ran.is_ok());
                let recovered = factory.recover(session);
                factory.release(recovered);
            }
            (protocols, *fatal.borrow())
        })
    })
    .unwrap();
    assert_eq!(out, (vec![true, true], false));
}

#[test]
fn a_quarantined_session_flags_the_factory_when_released() {
    let boundary = SimBoundary::with_faults(
        camera(),
        SimFaults {
            close: Some(IccError::CleanupFailure),
            ..SimFaults::default()
        },
    );
    let out = run_with(boundary, |handle| {
        runtime().block_on(async {
            let (mut factory, fatal) = IccFactory::new(handle, Selector::SoleCandidate);
            let found = factory.connect().await.unwrap().unwrap();
            let mut session =
                factory.session(found, SessionConfig::default(), std::time::Instant::now);
            let opened = crate::ptp::session::PtpSession::open(&mut session).await;
            let closed = crate::ptp::session::PtpSession::close(&mut session).await;
            let recovered = factory.recover(session);
            let before = *fatal.borrow();
            factory.release(recovered);
            (opened.is_ok(), closed.is_err(), before, *fatal.borrow())
        })
    })
    .unwrap();
    assert_eq!(out, (true, true, false, true));
}

fn probe_through(boundary: SimBoundary, logs: &LogCapture) -> (Result<(), Error>, String) {
    let plan = Plan {
        options: options(Command::Probe),
        cfg: free_cfg(),
        dispatch: logs.dispatch(),
        recovery: EmptyRecovery::OFF,
    };
    let mut out = Vec::new();
    let result = run_with(boundary, |handle| worker(handle, &plan, &mut out)).unwrap();
    (result, String::from_utf8(out).unwrap())
}

#[test]
fn probe_reports_cleanup_failure_before_quarantine() {
    let boundary = SimBoundary::with_faults(
        camera(),
        SimFaults {
            close: Some(IccError::CleanupFailure),
            ..SimFaults::default()
        },
    );
    let (result, out) = probe_through(boundary, &LogCapture::new());
    let error = result.unwrap_err();
    assert!(matches!(error, Error::QuarantinedProbe(_)));
    assert!(error.to_string().contains("camera session cleanup failed"));
    assert!(error.to_string().contains("quarantined"));
    assert!(!error.to_string().contains("no first frame"));
    assert_eq!(out, "");
}

#[test]
fn probe_runs_the_production_stack_over_the_boundary() {
    let (result, out) = probe_through(SimBoundary::new(camera()), &LogCapture::new());
    result.unwrap();
    assert!(out.starts_with("Camera: PC Remote; protocol V200"), "{out}");
}

#[test]
fn a_probe_without_the_camera_is_a_plain_failure_not_a_quarantine() {
    let (fake, _) = scripted(|s| s.discover.push_back(Ok(Vec::new())));
    let plan = Plan {
        options: options(Command::Probe),
        cfg: free_cfg(),
        dispatch: LogCapture::new().dispatch(),
        recovery: EmptyRecovery::OFF,
    };
    let mut out = Vec::new();
    let result = run_with(fake, |handle| worker(handle, &plan, &mut out)).unwrap();
    assert!(matches!(result, Err(Error::NoCamera)), "{result:?}");
}

#[test]
fn run_serves_until_stopped_and_closes_the_session_in_order() {
    let boundary = SimBoundary::new(camera());
    let cfg = service_cfg();
    let sink = Sink::default();
    let mut out = sink.clone();
    let result = run_with(boundary, |handle| {
        runtime().block_on(async {
            let stop = served(&sink);
            with_ephemeral_listeners(
                ephemeral_ports().0,
                drive_until(
                    handle,
                    &cfg,
                    &options(Command::Run),
                    EmptyRecovery::OFF,
                    &mut out,
                    Box::pin(stop),
                ),
            )
            .await
        })
    })
    .unwrap();
    result.unwrap();
    // Listeners came up first and answered "not ready"; the ICC session's first frame then made
    // the stream ready.
    let text = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
    let waiting = text.find("waiting for a camera").expect("waiting line");
    let serving = text
        .find("Serving authenticated RTSP and ONVIF")
        .expect("ready line");
    assert!(waiting < serving, "{text}");
}

/// Resolves once the application has printed `needle`.
async fn printed(sink: &Sink, needle: &str) {
    while !String::from_utf8_lossy(&sink.0.lock().unwrap()).contains(needle) {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Resolves once the application reports the stream ready, i.e. the first frame arrived.
async fn served(sink: &Sink) {
    printed(sink, "Serving authenticated").await;
}

#[test]
fn with_no_camera_the_process_comes_up_waiting_and_stops_in_order() {
    let (fake, shared) = Fake::new();
    let cfg = service_cfg();
    let sink = Sink::default();
    let mut out = sink.clone();
    let result = run_with(fake, |handle| {
        runtime().block_on(async {
            let stop = printed(&sink, "waiting for a camera");
            with_ephemeral_listeners(
                ephemeral_ports().0,
                drive_until(
                    handle,
                    &cfg,
                    &options(Command::Run),
                    EmptyRecovery::OFF,
                    &mut out,
                    Box::pin(stop),
                ),
            )
            .await
        })
    })
    .unwrap();
    result.unwrap();
    let text = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
    assert!(!text.contains("Serving authenticated"), "{text}");
    // Only discovery ever reached the boundary: no session was opened without a camera.
    assert!(
        script(&shared)
            .calls
            .iter()
            .all(|call| *call == Call::Discover)
    );
}

/// Run with no stop request: only a quarantine can end it.
fn run_until_quarantined(faults: SimFaults) -> Result<(), Error> {
    let boundary = SimBoundary::with_faults(camera(), faults);
    let cfg = service_cfg();
    let mut out = Vec::new();
    run_with(boundary, |handle| {
        runtime().block_on(with_ephemeral_listeners(
            ephemeral_ports().0,
            drive_until(
                handle,
                &cfg,
                &options(Command::Run),
                EmptyRecovery::OFF,
                &mut out,
                Box::pin(std::future::pending()),
            ),
        ))
    })
    .unwrap()
}

#[test]
fn a_native_command_that_never_completes_ends_the_run_as_quarantined_after_the_busy_limit() {
    // The retired command's completion never arrives, so every discovery is answered busy. The
    // supervisor's backoff keeps retrying until the bound turns it into the orderly exit.
    let logs = LogCapture::new();
    let (fake, shared) = scripted(|s| s.discover.extend((0..1000).map(|_| Err(IccError::Busy))));
    let dispatch = logs.dispatch();
    let cfg = Config::generate().unwrap();
    let mut out = Vec::new();
    let quarantined = run_with(fake, |handle| {
        tracing::dispatcher::with_default(&dispatch, || {
            paused_runtime().block_on(async {
                let (factory, mut fatal) = IccFactory::new(handle, Selector::SoleCandidate);
                let quarantined = fatal.clone();
                let shutdown = async move {
                    let _ = fatal.wait_for(|fatal| *fatal).await;
                };
                // No periodic counts line: its five-minute timer would let the paused clock jump
                // over the backoff, so the attempt count below would not be deterministic.
                with_ephemeral_listeners(
                    ephemeral_ports().0,
                    serve_until(
                        crate::supervisor::SonySource::new(factory),
                        &cfg,
                        None,
                        Box::pin(shutdown),
                        &mut out,
                        None,
                    ),
                )
                .await
                .unwrap();
                *quarantined.borrow()
            })
        })
    })
    .unwrap();
    assert!(quarantined);
    // 100 ms doubling to the 5 s cap: six waits total 6.3 s, then 5 s each. The 300 s limit is
    // reached on the 66th attempt, so a bound that is ignored or doubled leaves this range.
    let attempts = script(&shared).calls.len();
    assert!((60..=70).contains(&attempts), "{attempts}");
    assert!(logs.text().contains("icc_busy_limit_exceeded"));
}

#[test]
fn the_backend_slows_reconnects_after_a_refused_handshake() {
    let (fake, _) = Fake::new();
    let delay = run_with(fake, |handle| {
        IccFactory::new(handle, Selector::SoleCandidate)
            .0
            .refusal_delay()
    })
    .unwrap();
    assert_eq!(delay, Some(REFUSAL_DELAY));
    assert!(REFUSAL_DELAY > Duration::from_secs(5));
}

#[test]
fn a_removal_mid_connect_shuts_the_application_down_as_quarantined() {
    let result = run_until_quarantined(SimFaults {
        transact: Some((op::GET_OBJECT, None, IccError::Removed)),
        ..SimFaults::default()
    });
    assert!(matches!(result, Err(Error::Quarantined)), "{result:?}");
}

#[test]
fn a_failed_close_quarantines_even_when_the_stop_was_requested() {
    let boundary = SimBoundary::with_faults(
        camera(),
        SimFaults {
            close: Some(IccError::CleanupFailure),
            ..SimFaults::default()
        },
    );
    let cfg = service_cfg();
    let sink = Sink::default();
    let mut out = sink.clone();
    let result = run_with(boundary, |handle| {
        runtime().block_on(async {
            let stop = served(&sink);
            with_ephemeral_listeners(
                ephemeral_ports().0,
                drive_until(
                    handle,
                    &cfg,
                    &options(Command::Run),
                    EmptyRecovery::OFF,
                    &mut out,
                    Box::pin(stop),
                ),
            )
            .await
        })
    })
    .unwrap();
    assert!(matches!(result, Err(Error::Quarantined)), "{result:?}");
}

#[test]
fn the_worker_reports_runtime_and_signal_setup_failures() {
    let plan = Plan {
        options: options(Command::Probe),
        cfg: free_cfg(),
        dispatch: LogCapture::new().dispatch(),
        recovery: EmptyRecovery::OFF,
    };
    let mut out = Vec::new();
    // Never reached when the runtime failed first; called once here so it is exercised.
    let idle = || -> StopSignal { Ok(Box::pin(std::future::pending())) };
    assert!(idle().is_ok());
    let (fake, _) = Fake::new();
    let failed = run_with(fake, |handle| {
        worker_with(
            handle,
            &plan,
            &mut out,
            Err(io::Error::other("synthetic reactor failure")),
            idle,
        )
    })
    .unwrap();
    assert!(matches!(failed, Err(Error::Io(_))));
    let (fake, _) = Fake::new();
    let failed = run_with(fake, |handle| {
        worker_with(handle, &plan, &mut out, Ok(runtime()), || {
            Err(io::Error::other("synthetic signal failure"))
        })
    })
    .unwrap();
    assert!(matches!(failed, Err(Error::Io(_))));
}

/// A `Write + Send + 'static` sink the test can read after the entry has consumed it.
#[derive(Clone, Default)]
struct Sink(Arc<Mutex<Vec<u8>>>);

impl Write for Sink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Each test that inspects a termination owns its static: the lib tests may share one process.
static TERMINATED: AtomicU8 = AtomicU8::new(0);
static UNEXPECTED: AtomicU8 = AtomicU8::new(0);

fn record_termination(code: u8) {
    TERMINATED.store(code, Ordering::SeqCst);
}

fn record_unexpected_termination(code: u8) {
    UNEXPECTED.store(code, Ordering::SeqCst);
}

#[test]
fn launch_runs_the_worker_on_the_native_side_with_logging_and_stdout_carried_over() {
    // Reset the sentinel; the call also exercises the recorder a correct run never triggers.
    record_unexpected_termination(0);
    let logs = LogCapture::new();
    let sink = Sink::default();
    let result = launch_with(
        &options(Command::Probe),
        &free_cfg(),
        &logs.dispatch(),
        sink.clone(),
        |entry| run_with(SimBoundary::new(camera()), entry),
        EmptyRecovery::OFF,
        Some(SETTLE_LIMIT),
        record_unexpected_termination,
    );
    result.unwrap();
    assert!(
        String::from_utf8(sink.0.lock().unwrap().clone())
            .unwrap()
            .starts_with("Camera: PC Remote")
    );
    assert_eq!(UNEXPECTED.load(Ordering::SeqCst), 0);
}

#[derive(Clone, Default)]
struct FirstFlushFails {
    sink: Sink,
    calls: Arc<AtomicU8>,
}

impl Write for FirstFlushFails {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.sink.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            return Err(io::Error::other("synthetic-private"));
        }
        Ok(())
    }
}

#[test]
fn report_completion_deduplicates_output_failures() {
    let mut result = Err(Error::Io(io::Error::other("synthetic write")));
    let completion = report_completion(&mut result, &mut FlushFailure);
    assert_eq!(completion.category, None);
    assert!(completion.flush_failed);
    assert!(matches!(result, Err(Error::Io(_))));
}

struct FlushFailure;

impl Write for FlushFailure {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Err(io::Error::other("synthetic-private"))
    }
}

#[test]
fn report_fails_when_flushing_output_fails() {
    let mut opts = options(Command::Doctor);
    opts.report = true;
    let result = launch_with(
        &opts,
        &free_cfg(),
        &LogCapture::new().dispatch(),
        FlushFailure,
        |entry| run_with(SimBoundary::new(camera()), entry),
        EmptyRecovery::OFF,
        Some(SETTLE_LIMIT),
        record_unexpected_termination,
    );
    assert!(matches!(result, Err(Error::Io(_))));
}

#[test]
fn launch_without_a_settle_bound_runs_unwatched() {
    // The service's policy: no watcher, so nothing can end it but its own shutdown.
    record_unexpected_termination(0);
    let sink = Sink::default();
    launch_with(
        &options(Command::Probe),
        &free_cfg(),
        &LogCapture::new().dispatch(),
        sink.clone(),
        |entry| run_with(SimBoundary::new(camera()), entry),
        EmptyRecovery::OFF,
        None,
        record_unexpected_termination,
    )
    .unwrap();
    assert!(written(&sink).starts_with("Camera: PC Remote"));
    assert_eq!(UNEXPECTED.load(Ordering::SeqCst), 0);
}

#[test]
fn launch_terminates_with_the_restart_status_after_a_quarantine() {
    let logs = LogCapture::new();
    let sink = Sink::default();
    TERMINATED.store(0, Ordering::SeqCst);
    let result = launch_with(
        &options(Command::Probe),
        &free_cfg(),
        &logs.dispatch(),
        sink.clone(),
        |entry| {
            let faults = SimFaults {
                close: Some(IccError::CleanupFailure),
                ..SimFaults::default()
            };
            run_with(SimBoundary::with_faults(camera(), faults), entry)
        },
        EmptyRecovery::OFF,
        Some(SETTLE_LIMIT),
        record_termination,
    );
    assert!(
        matches!(result, Err(Error::QuarantinedProbe(_))),
        "{result:?}"
    );
    assert_eq!(TERMINATED.load(Ordering::SeqCst), QUARANTINE_EXIT);
    let text = String::from_utf8(sink.0.lock().unwrap().clone()).unwrap();
    assert!(text.contains("native camera runtime quarantined"), "{text}");
    assert!(text.contains("camera session cleanup failed"), "{text}");
    // The worker thread logged into the dispatcher it was handed, not the main thread's.
    assert!(logs.text().contains("icc_runtime_quarantined"));
    let sink = Sink::default();
    let mut opts = options(Command::Doctor);
    opts.report = true;
    let result = launch_with(
        &opts,
        &free_cfg(),
        &logs.dispatch(),
        sink.clone(),
        |entry| {
            run_with(
                SimBoundary::with_faults(
                    camera(),
                    SimFaults {
                        close: Some(IccError::CleanupFailure),
                        ..SimFaults::default()
                    },
                ),
                entry,
            )
        },
        EmptyRecovery::OFF,
        Some(SETTLE_LIMIT),
        record_termination,
    );
    assert!(
        matches!(result, Err(Error::QuarantinedReport(Some("camera_close")))),
        "{result:?}"
    );
    let report = written(&sink);
    assert!(report.contains("Error: camera_close\nError: backend\n"));
    assert!(report.contains("protocol: V"));
    assert!(report.contains("frame: "));
    let sink = Sink::default();
    let result = launch_with(
        &opts,
        &free_cfg(),
        &logs.dispatch(),
        sink.clone(),
        |entry| {
            let body = crate::transport::sim::sony::sony_camera(
                crate::transport::sim::sony::SonySimConfig {
                    advertise_sdio: false,
                    ..Default::default()
                },
            );
            run_with(
                SimBoundary::with_faults(
                    body,
                    SimFaults {
                        close: Some(IccError::CleanupFailure),
                        ..Default::default()
                    },
                ),
                entry,
            )
        },
        EmptyRecovery::OFF,
        Some(SETTLE_LIMIT),
        record_termination,
    );
    assert!(matches!(
        result,
        Err(Error::QuarantinedReport(Some("not_remote")))
    ));
    assert!(written(&sink).contains("Error: not_remote\nError: backend\n"));
}

struct RejectReport;
impl Write for RejectReport {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::Error::other("synthetic"))
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn borrowed_report_forwards_worker_output_and_checks_the_caller_sink() {
    fn run_report(sink: &mut dyn Write) -> Result<(), Error> {
        let mut opts = options(Command::Doctor);
        opts.report = true;
        forward_report(sink, |writer| {
            launch_with(
                &opts,
                &free_cfg(),
                &LogCapture::new().dispatch(),
                writer,
                |entry| run_with(SimBoundary::new(camera()), entry),
                EmptyRecovery::OFF,
                Some(SETTLE_LIMIT),
                record_unexpected_termination,
            )
        })
    }

    let mut out = b"backend: icc\n".to_vec();
    run_report(&mut out).unwrap();
    assert!(out.starts_with(b"backend: icc\nprotocol: V"));
    assert!(matches!(run_report(&mut RejectReport), Err(Error::Io(_))));
}

#[test]
fn quarantine_report_write_failure_is_reported() {
    RejectReport.flush().unwrap();
    let mut opts = options(Command::Doctor);
    opts.report = true;
    let body =
        crate::transport::sim::sony::sony_camera(crate::transport::sim::sony::SonySimConfig {
            advertise_sdio: false,
            ..Default::default()
        });
    let result = run_with(
        SimBoundary::with_faults(
            body,
            SimFaults {
                close: Some(IccError::CleanupFailure),
                ..Default::default()
            },
        ),
        |handle| {
            runtime().block_on(drive_until(
                handle,
                &free_cfg(),
                &opts,
                EmptyRecovery::OFF,
                &mut RejectReport,
                Box::pin(std::future::pending()),
            ))
        },
    );
    assert!(matches!(
        result,
        Ok(Err(Error::QuarantinedReport(Some("not_remote"))))
    ));
    let result = launch_with(
        &opts,
        &free_cfg(),
        &LogCapture::new().dispatch(),
        RejectReport,
        |entry| {
            let body = crate::transport::sim::sony::sony_camera(
                crate::transport::sim::sony::SonySimConfig {
                    advertise_sdio: false,
                    ..Default::default()
                },
            );
            run_with(
                SimBoundary::with_faults(
                    body,
                    SimFaults {
                        close: Some(IccError::CleanupFailure),
                        ..Default::default()
                    },
                ),
                entry,
            )
        },
        EmptyRecovery::OFF,
        Some(SETTLE_LIMIT),
        |code| assert_eq!(code, QUARANTINE_EXIT),
    );
    assert!(matches!(result, Err(Error::Io(_))));
}

#[test]
fn launch_reports_an_unavailable_runtime_without_running_anything() {
    let result = launch_with(
        &options(Command::Probe),
        &free_cfg(),
        &LogCapture::new().dispatch(),
        Sink::default(),
        |_entry| Err(IccError::Runtime),
        EmptyRecovery::OFF,
        Some(SETTLE_LIMIT),
        record_unexpected_termination,
    );
    assert!(matches!(result, Err(Error::IccUnavailable)));
}

#[test]
fn launch_does_not_blame_the_platform_when_the_worker_failed_after_it_ran() {
    let sink = Sink::default();
    let result = launch_with(
        &options(Command::Probe),
        &free_cfg(),
        &LogCapture::new().dispatch(),
        sink.clone(),
        |entry| {
            run_with(SimBoundary::new(camera()), |handle| {
                // The application ran to completion, then the worker thread failed.
                let _ = entry(handle);
                std::panic::resume_unwind(Box::new("synthetic worker failure"))
            })
        },
        EmptyRecovery::OFF,
        Some(SETTLE_LIMIT),
        record_unexpected_termination,
    );
    let error = result.unwrap_err();
    assert!(matches!(error, Error::IccFailed), "{error:?}");
    assert!(!error.to_string().contains("unavailable"), "{error}");
    assert!(
        String::from_utf8(sink.0.lock().unwrap().clone())
            .unwrap()
            .starts_with("Camera: PC Remote")
    );
}

/// The two in-process hung-runtime tests share `SETTLE` and `EXITED`: they run one at a time even
/// when the lib tests share a process.
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// Releases the hung native side, standing in for the process ending.
static SETTLE: Mutex<Option<Sender<()>>> = Mutex::new(None);
static EXITED: AtomicU8 = AtomicU8::new(0);

/// Records the status `terminate` was given, then lets the native side return so the test ends.
fn exit_and_settle(code: u8) {
    EXITED.store(code, Ordering::SeqCst);
    SETTLE.lock().unwrap_or_else(PoisonError::into_inner).take();
}

/// `native::run` over `boundary` whose cleanup settles only once `terminate` is called.
fn hung<B: Boundary + Send>(
    boundary: impl FnOnce(Receiver<()>) -> B, entry: Entry,
) -> Result<Result<(), Error>, IccError> {
    let (release, settle) = mpsc::channel();
    *SETTLE.lock().unwrap_or_else(PoisonError::into_inner) = Some(release);
    run_with(boundary(settle), entry)
}

fn hung_with_camera(entry: Entry) -> Result<Result<(), Error>, IccError> {
    hung(
        |settle| Unsettled::new(SimBoundary::new(camera()), settle),
        entry,
    )
}

fn hung_without_camera(entry: Entry) -> Result<Result<(), Error>, IccError> {
    hung(|settle| Unsettled::new(Fake::new().0, settle), entry)
}

fn written(sink: &Sink) -> String {
    String::from_utf8(sink.0.lock().unwrap().clone()).unwrap()
}

#[test]
fn a_one_shot_command_that_leaves_cleanup_pending_reports_then_exits_with_the_distinct_status() {
    let _serial = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let logs = LogCapture::new();
    let sink = Sink::default();
    EXITED.store(0, Ordering::SeqCst);
    let result = launch_with(
        &options(Command::Probe),
        &free_cfg(),
        &logs.dispatch(),
        sink.clone(),
        hung_with_camera,
        EmptyRecovery::OFF,
        Some(Duration::from_millis(50)),
        exit_and_settle,
    );
    result.unwrap();
    assert_eq!(EXITED.load(Ordering::SeqCst), UNSETTLED_EXIT);
    assert_ne!(UNSETTLED_EXIT, QUARANTINE_EXIT);
    let text = written(&sink);
    // The command's own result is written first, the counts-only notice after it.
    let (before, notice) = text.split_once("Camera: PC Remote").unwrap();
    assert!(before.is_empty(), "{text}");
    assert!(
        notice.contains("Native cleanup did not settle within 50ms; exiting with status 69."),
        "{text}"
    );
    assert!(notice.contains("The result above is complete."), "{text}");
    assert!(!text.contains("synthetic"), "{text}");
    assert!(
        logs.text()
            .contains(r#"event="icc_cleanup_unsettled" limit=50ms"#),
        "{}",
        logs.text()
    );
    let sink = Sink::default();
    let mut opts = options(Command::Doctor);
    opts.report = true;
    launch_with(
        &opts,
        &free_cfg(),
        &logs.dispatch(),
        sink.clone(),
        hung_with_camera,
        EmptyRecovery::OFF,
        Some(Duration::from_millis(50)),
        exit_and_settle,
    )
    .unwrap();
    assert!(written(&sink).contains("Error: backend_cleanup\n"));
    assert!(!written(&sink).contains("Native cleanup"));
    let sink = Sink::default();
    let result = launch_with(
        &opts,
        &free_cfg(),
        &logs.dispatch(),
        sink.clone(),
        hung_without_camera,
        EmptyRecovery::OFF,
        Some(Duration::from_millis(50)),
        exit_and_settle,
    );
    assert!(matches!(result, Err(Error::NoCamera)));
    assert_eq!(written(&sink), "Error: no_camera\nError: backend_cleanup\n");
    let flaky = FirstFlushFails::default();
    let result = launch_with(
        &opts,
        &free_cfg(),
        &logs.dispatch(),
        flaky.clone(),
        hung_without_camera,
        EmptyRecovery::OFF,
        Some(Duration::from_millis(50)),
        exit_and_settle,
    );
    assert!(matches!(result, Err(Error::Io(_))));
    assert_eq!(flaky.calls.load(Ordering::SeqCst), 2);
    assert_eq!(
        written(&flaky.sink),
        "Error: no_camera\nError: io\nError: backend_cleanup\n"
    );
    let result = launch_with(
        &opts,
        &free_cfg(),
        &logs.dispatch(),
        RejectReport,
        hung_without_camera,
        EmptyRecovery::OFF,
        Some(Duration::from_millis(50)),
        exit_and_settle,
    );
    assert!(matches!(result, Err(Error::Io(_))));
}

/// Panics on its first write, like a worker that dies mid-command, and accepts the rest. Only
/// meaningful where panics unwind: the release profile aborts instead.
#[derive(Clone, Default)]
struct PanicsOnce {
    armed: Arc<AtomicU8>,
    sink: Sink,
}

impl Write for PanicsOnce {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        assert!(
            self.armed.fetch_add(1, Ordering::SeqCst) != 0,
            "synthetic worker panic"
        );
        self.sink.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn a_one_shot_command_that_panics_when_unwinding_still_reports_an_error_before_the_unsettled_exit()
{
    let _serial = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let out = PanicsOnce::default();
    EXITED.store(0, Ordering::SeqCst);
    let result = launch_with(
        &options(Command::Probe),
        &free_cfg(),
        &LogCapture::new().dispatch(),
        out.clone(),
        hung_with_camera,
        EmptyRecovery::OFF,
        Some(Duration::from_millis(50)),
        exit_and_settle,
    );
    // The worker died after it started, which is not an unavailable platform.
    assert!(matches!(result, Err(Error::IccFailed)), "{result:?}");
    assert_eq!(EXITED.load(Ordering::SeqCst), UNSETTLED_EXIT);
    let text = written(&out.sink);
    // Without a recorded failure the notice would claim a complete result that never existed.
    let error = text
        .find("Error: camera_backend `icc` failed after it started")
        .unwrap();
    let notice = text.find("Native cleanup did not settle").unwrap();
    assert!(error < notice, "{text}");
    assert!(text.contains("The command did not succeed."), "{text}");
    assert!(!text.contains("complete"), "{text}");
    assert!(!text.contains("trustworthy"), "{text}");
}

#[test]
fn a_failed_one_shot_command_still_reports_its_error_before_the_unsettled_exit() {
    let _serial = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    let sink = Sink::default();
    EXITED.store(0, Ordering::SeqCst);
    let result = launch_with(
        &options(Command::Probe),
        &free_cfg(),
        &LogCapture::new().dispatch(),
        sink.clone(),
        hung_without_camera,
        EmptyRecovery::OFF,
        Some(Duration::from_millis(50)),
        exit_and_settle,
    );
    // Reached only because the stand-in `terminate` returns; the real one never does.
    assert!(matches!(result, Err(Error::NoCamera)), "{result:?}");
    assert_eq!(EXITED.load(Ordering::SeqCst), UNSETTLED_EXIT);
    let text = written(&sink);
    let error = text.find("Error: no selected camera").unwrap();
    assert!(
        text.find("Native cleanup did not settle").unwrap() > error,
        "{text}"
    );
    assert!(text.contains("The command did not succeed."), "{text}");
    assert!(!text.contains("complete"), "{text}");
    assert!(!text.contains("trustworthy"), "{text}");
}

#[test]
fn a_watcher_that_cannot_start_fails_the_command_before_any_native_work() {
    let sink = Sink::default();
    let plan = Plan {
        options: options(Command::Probe),
        cfg: free_cfg(),
        dispatch: LogCapture::new().dispatch(),
        recovery: EmptyRecovery::OFF,
    };
    let result = launch_spawning(
        plan,
        sink.clone(),
        hung_with_camera,
        Some(SETTLE_LIMIT),
        record_unexpected_termination,
        |_task| Err(io::Error::other("synthetic thread limit")),
    );
    assert!(matches!(result, Err(Error::Io(_))), "{result:?}");
    // The application never ran, so nothing was printed or opened.
    assert_eq!(written(&sink), "");
}

#[test]
fn the_unsettled_boundary_serves_like_its_inner_one_until_released() {
    let (release, settle) = mpsc::channel();
    let (fake, _) = Fake::new();
    let polled = run_with(Unsettled::new(fake, settle), |mut handle| {
        let polled = runtime().block_on(handle.poll_event());
        drop(release);
        polled
    });
    assert_eq!(polled, Ok(Ok(None)));
}

#[test]
fn the_settle_bound_covers_one_shot_commands_but_never_the_service() {
    assert_eq!(settle_bound(Command::Run), None);
    for command in [
        Command::Probe,
        Command::Doctor,
        Command::Cameras {
            describe: false,
            backend: None,
        },
        Command::Cameras {
            describe: true,
            backend: None,
        },
    ] {
        assert_eq!(settle_bound(command), Some(SETTLE_LIMIT));
    }
    // Longer than the longest single step any one-shot command waits on, `probe` and `doctor`'s
    // 60 s whole-transaction deadline, and shorter than the service's busy limit.
    assert!(SETTLE_LIMIT >= SessionConfig::default().transaction_timeout);
    assert!(SETTLE_LIMIT < BUSY_LIMIT);
}

#[test]
fn a_hung_one_shot_command_really_exits_with_the_distinct_status() {
    const CHILD: &str = "TETHERCAM_TEST_UNSETTLED_CHILD";
    if std::env::var_os(CHILD).is_some() {
        // `terminate` is the real one: it ends this process before the `Ok` below is reached.
        let result = launch_with(
            &options(Command::Probe),
            &free_cfg(),
            &LogCapture::new().dispatch(),
            io::stdout(),
            hung_with_camera,
            EmptyRecovery::OFF,
            Some(Duration::from_millis(200)),
            terminate,
        );
        result.unwrap();
        return;
    }
    let (_, module) = module_path!().split_once("::").unwrap();
    let started = Instant::now();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("{module}::a_hung_one_shot_command_really_exits_with_the_distinct_status"),
            "--nocapture",
        ])
        .env(CHILD, "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(i32::from(UNSETTLED_EXIT)));
    // The fake would have held for its whole limit: the exit was the bound, not the hang ending.
    assert!(started.elapsed() < crate::transport::icc::fake::HOLD_LIMIT);
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Camera: PC Remote"), "{stdout}");
    assert!(stdout.contains("Native cleanup did not settle"), "{stdout}");
}

#[test]
fn the_real_entry_point_refuses_before_any_camera_access_off_the_main_thread() {
    // Off macOS the native entry point is a stub. On macOS the real one checks for the main thread
    // before it touches anything native, so a test thread (never `main`) cannot start it.
    // The guard keeps that true even if a harness ever ran a test inline.
    assert_ne!(std::thread::current().name(), Some("main"));
    let result = launch(
        &options(Command::Run),
        &free_cfg(),
        &LogCapture::new().dispatch(),
        &mut Vec::new(),
    );
    assert!(matches!(result, Err(Error::IccUnavailable)));
    let mut opts = options(Command::Doctor);
    opts.report = true;
    let dispatch = LogCapture::new().dispatch();
    let result = launch(&opts, &free_cfg(), &dispatch, &mut Vec::new());
    assert!(matches!(result, Err(Error::IccUnavailable)));
    let code = run_on_stdout(&mut |out, shared_launch| {
        let result = shared_launch(&opts, &free_cfg(), &dispatch, out);
        assert!(matches!(result, Err(Error::IccUnavailable)));
        assert!(out.flush().is_ok());
        std::process::ExitCode::FAILURE
    });
    assert_eq!(code, std::process::ExitCode::FAILURE);
}

#[test]
fn terminate_exits_the_process_with_the_given_status() {
    const CHILD: &str = "TETHERCAM_TEST_TERMINATE_CHILD";
    if std::env::var_os(CHILD).is_some() {
        terminate(QUARANTINE_EXIT);
        return;
    }
    let (_, module) = module_path!().split_once("::").unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            &format!("{module}::terminate_exits_the_process_with_the_given_status"),
        ])
        .arg("--nocapture")
        .env(CHILD, "1")
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(i32::from(QUARANTINE_EXIT)));
}

#[test]
fn backend_errors_are_static_and_name_no_device() {
    for error in [Error::IccUnavailable, Error::IccFailed, Error::Quarantined] {
        let text = error.to_string();
        assert!(text.contains("icc") || text.contains("native"), "{text}");
    }
}
