//! The experimental `ImageCaptureCore` camera backend (`camera_backend = "icc"`).
//!
//! Threading: `ImageCaptureCore` requires the process main thread for its run loop, and only one
//! native runtime may ever exist in a process. [`launch`] therefore hands the *whole* async
//! application (supervisor, RTSP, ONVIF, discovery, signal handling, graceful shutdown) to
//! [`transport::icc::run`](icc::run) as one closure. The main thread runs the native run loop and
//! the joined worker side builds its own tokio runtime around [`IccFactory`]; shutdown stays
//! joined (stop, close the session with confirmation, native runtime returns). Output goes to
//! the process stdout and the tracing dispatcher is re-installed on the worker, because
//! the main thread is parked in the run loop and holds neither.
//!
//! Selection: `camera_id` names one device exactly. The others attached are ignored and never
//! opened, and an absent one waits, never falling back. Without it the one camera discovery
//! returns is used: zero waits and several are refused (a count, naming `tethercam cameras`).
//! Never the first of several, and never logged. `camera_serial` is a raw-USB identity and is
//! rejected rather than ignored (`config`); identifiers are printed only by `cameras`.
//!
//! One-shot commands also discover again after an *empty* snapshot, a bounded few times (`empty`);
//! the service does not, and a non-empty snapshot without the selected camera is never retried.
//!
//! Reconnect: the supervisor's loop reuses the one runtime. After a confirmed close the next
//! session reopens on it. A deadline retires the session and the next attempt reports busy until
//! native cleanup settles; busy for [`BUSY_LIMIT`] without a break means the completion is never
//! coming and counts as a quarantine. A *quarantine* (camera removed, failed close, owner gone) is terminal
//! for the process: the native run loop can then never return, so after the application has shut
//! down in order the process exits with [`QUARANTINE_EXIT`] and the service manager restarts it.
//! That is the one deliberate departure from joined shutdown; it is taken only when the native
//! owner has declared its state unresolvable.
//!
//! One-shot commands (`cameras`, `probe`, `doctor`): `native::run` returns only once native
//! cleanup settles, which after a timed-out step may be never, and the command's result would be
//! printed by a process that then never exits. When the work is done and its result is written
//! and flushed, the process therefore waits [`SETTLE_LIMIT`] for the native side to settle. Past
//! it, a counts-only notice is printed and the process exits through the same `terminate` path
//! with [`UNSETTLED_EXIT`]. A command that settles in time is a joined, clean exit with status 0.
//! The service keeps its own policy (the busy limit) and is not watched this way.
//!
//! References:
//! - `docs/macos-camera.md`, Ownership and deadlines
//! - `docs/service.md`, Shutdown and validation

use std::future::Future;
use std::io::{self, Write};
use std::pin::Pin;
use std::sync::OnceLock;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::watch;
use tracing::Dispatch;

use super::empty::{self, EmptyRecovery};
use super::{Command, Error, Options, cameras, command_until, diagnostics};
use crate::config::{self, Config};
use crate::ptp::session::SessionConfig;
use crate::supervisor::{CameraFactory, OpenError, SonySource};
use crate::transport::icc::{
    self as icc, Effect, IccDeviceId, IccError, IccHandle, IccSession, Selector, distinct,
};

#[cfg(test)]
#[path = "selection_tests.rs"]
mod selection_tests;
#[cfg(test)]
#[path = "icc_tests.rs"]
mod tests;

/// Exit status after a quarantine (`EX_TEMPFAIL`): the process cannot recover, a restart can.
pub(super) const QUARANTINE_EXIT: u8 = 75;

/// Exit status of a one-shot command whose own result is complete but whose native cleanup had
/// not settled within [`SETTLE_LIMIT`] (`EX_UNAVAILABLE`): the output can be trusted, the native
/// runtime cannot be reused or joined. Distinct from [`QUARANTINE_EXIT`], which a service
/// manager answers with a restart, and from the generic failure status 1.
pub(super) const UNSETTLED_EXIT: u8 = 69;

/// How long a finished one-shot command waits for native cleanup before it exits with
/// [`UNSETTLED_EXIT`].
///
/// A heuristic, not a guarantee. Every step of `cameras` is bounded at 10 s, and `probe` and
/// `doctor` at their 60 s whole-transaction deadline. A step that hit its deadline leaves one
/// retired command to complete and then the confirming close to run, so a merely slow camera is
/// expected to settle within a few such steps. 60 s is six of the `cameras` steps and as long as
/// the longest single `probe` step: long enough that a slow cleanup is not cut off for the 10 s
/// steps, short enough that a command that has already printed its answer does not appear hung.
/// A camera slow enough to need two full 60 s `probe` steps exits with [`UNSETTLED_EXIT`] and can
/// simply be run again. It is well under the service's [`BUSY_LIMIT`]: nothing here waits on a
/// 300 s download.
pub(super) const SETTLE_LIMIT: Duration = Duration::from_secs(60);

/// The settle bound for `command`: one-shot commands only, never the long-running service.
fn settle_bound(command: &Command) -> Option<Duration> {
    (*command != Command::Run).then_some(SETTLE_LIMIT)
}

/// Longest a run of consecutive busy answers may last before the native runtime is declared stuck
/// and the process restarts.
///
/// Busy is the honest answer while a retired command or a close still settles natively. The
/// longest wait this process ever asks of the native side is the Sony driver's 300 s still
/// download (`SonyConfig::download_timeout`); the 60 s `transaction_timeout` and the 30 s
/// discovery wait are shorter. A command retired at its deadline can still be completing, so the
/// native side gets as long again as that longest wait to settle: 300 s. A completion that never
/// arrives (a camera hung or unplugged mid-command) then costs five minutes of `waiting` before
/// the exit-75 restart. It is a wall clock, not a retry count, because the supervisor's backoff
/// (100 ms doubling to 5 s) decides how many attempts fit in it.
const BUSY_LIMIT: Duration = Duration::from_secs(300);

/// Pause after the sole candidate refused the Sony handshake, in place of the 5 s backoff cap. A
/// phone or other non-Sony device is a camera to `ImageCaptureCore`, and every reopen of it can
/// raise a trust prompt on that device; a Sony body outside PC Remote mode is retried at the
/// same slower pace, so after switching mode the service picks the camera up within this time.
const REFUSAL_DELAY: Duration = Duration::from_secs(60);

/// What a discovery failure means to the supervisor, as a category safe to log.
pub(super) fn open_error(error: IccError) -> OpenError {
    match error {
        IccError::Permission => OpenError::Permission,
        IccError::Busy | IccError::AdmissionExpired | IccError::DeadlineExceeded => OpenError::Busy,
        IccError::Removed | IccError::Disconnected | IccError::NotFound | IccError::Quarantined => {
            OpenError::Disconnected
        }
        IccError::Ambiguous => OpenError::Ambiguous,
        _ => OpenError::Discovery,
    }
}

/// The selection `cfg` asks for. `Config::validate` already bounded `camera_id`, so a failure
/// here means an unvalidated configuration; it is reported as the same key, never its value.
pub(super) fn selector(cfg: &Config) -> Result<Selector, Error> {
    let Some(id) = &cfg.camera_id else {
        return Ok(Selector::SoleCandidate);
    };
    IccDeviceId::new(id.expose().to_owned())
        .map(Selector::Exact)
        .map_err(|_| {
            Error::Config(config::Error::Validation {
                key: "camera_id",
                value: "[REDACTED]".into(),
            })
        })
}

/// The selected camera and the one bridge handle to it, passed between connect and session.
pub(super) struct IccCamera {
    handle: IccHandle,
    device: IccDeviceId,
    quarantined: bool,
}

/// Camera factory over the one native runtime. It owns the bridge handle while no session does,
/// and reports a quarantine through `fatal`, which the application turns into a shutdown.
pub(super) struct IccFactory {
    handle: Option<IccHandle>,
    selector: Selector,
    fatal: watch::Sender<bool>,
    /// When the current run of consecutive busy answers began, see [`BUSY_LIMIT`].
    busy_since: Option<tokio::time::Instant>,
    /// What an empty snapshot costs: the service discovers once per attempt, a one-shot command
    /// a bounded few times (see `empty`).
    empty: EmptyRecovery,
}

impl IccFactory {
    /// Retain the handle and selection; construction touches nothing native.
    pub(super) fn new(handle: IccHandle, selector: Selector) -> (Self, watch::Receiver<bool>) {
        let (fatal, quarantined) = watch::channel(false);
        (
            Self {
                handle: Some(handle),
                selector,
                fatal,
                busy_since: None,
                empty: EmptyRecovery::OFF,
            },
            quarantined,
        )
    }

    /// Discover again after an empty snapshot, as `empty` allows. Only for one-shot commands.
    pub(super) fn recovering(mut self, empty: EmptyRecovery) -> Self {
        self.empty = empty;
        self
    }

    fn quarantine(&self) {
        tracing::error!(event = "icc_runtime_quarantined");
        self.fatal.send_replace(true);
    }

    /// Classify an unsuccessful connect: a run of busy answers is bounded, anything else ends it.
    /// One that outlasts [`BUSY_LIMIT`] means a native completion is never coming. The runtime
    /// is then as unresolvable as after a quarantine and takes the same orderly exit. Nothing is
    /// cancelled.
    fn classify(&mut self, error: OpenError) -> OpenError {
        if error != OpenError::Busy {
            self.busy_since = None;
            return error;
        }
        let since = *self
            .busy_since
            .get_or_insert_with(tokio::time::Instant::now);
        if since.elapsed() >= BUSY_LIMIT {
            tracing::error!(
                event = "icc_busy_limit_exceeded",
                limit_secs = BUSY_LIMIT.as_secs()
            );
            self.quarantine();
        }
        error
    }

    /// Put the handle back and translate a failed discovery.
    fn rejected(
        &mut self, handle: IccHandle, error: IccError,
    ) -> Result<Option<IccCamera>, OpenError> {
        self.handle = Some(handle);
        if error == IccError::NotFound {
            self.busy_since = None;
            return Ok(None);
        }
        if error.effect() == Effect::Quarantine {
            self.quarantine();
        }
        tracing::warn!(event = "icc_connect_failed", category = %error);
        Err(self.classify(open_error(error)))
    }
}

impl CameraFactory for IccFactory {
    type Camera = IccCamera;
    type Session = IccSession;

    async fn connect(&mut self) -> Result<Option<IccCamera>, OpenError> {
        // After a quarantine nothing more may be submitted, not even a discovery.
        if *self.fatal.borrow() {
            return Err(OpenError::Disconnected);
        }
        // Absent only while an earlier camera was never released: native work may be pending.
        let Some(mut handle) = self.handle.take() else {
            return Err(self.classify(OpenError::Busy));
        };
        let snapshot = empty::discover(&mut handle, self.empty).await;
        if let Ok(snapshot) = &snapshot {
            if snapshot.exhausted_empty() {
                // Counts only. One-shot commands name it; the service never gets here.
                self.handle = Some(handle);
                self.busy_since = None;
                return Err(OpenError::EmptyListing {
                    attempts: snapshot.attempts,
                });
            }
            if snapshot.attempts > 1 && !snapshot.found.is_empty() {
                tracing::info!(
                    event = "icc_discovery_recovered",
                    attempts = snapshot.attempts
                );
            }
        }
        let chosen = snapshot.and_then(|snapshot| {
            let found = snapshot.found;
            self.selector.choose(&found).inspect_err(|error| {
                if *error == IccError::Ambiguous {
                    // Distinct devices, as `cameras` counts them: the framework may list one twice.
                    tracing::warn!(
                        event = "icc_ambiguous_cameras",
                        candidates = distinct(&found).len()
                    );
                }
            })
        });
        match chosen {
            Ok(device) => Ok(Some(IccCamera {
                handle,
                device,
                quarantined: false,
            })),
            Err(error) => self.rejected(handle, error),
        }
    }

    fn session(&self, camera: IccCamera, cfg: SessionConfig, clock: fn() -> Instant) -> IccSession {
        IccSession::new(camera.handle, camera.device, cfg, clock)
    }

    fn recover(&self, session: IccSession) -> IccCamera {
        let quarantined = session.is_quarantined();
        let (handle, device) = session.into_parts();
        IccCamera {
            handle,
            device,
            quarantined,
        }
    }

    fn release(&mut self, camera: IccCamera) {
        // A camera was reached: whatever busy run came before it is over.
        self.busy_since = None;
        if camera.quarantined {
            self.quarantine();
        }
        self.handle = Some(camera.handle);
    }

    fn pause(&self, delay: std::time::Duration) -> impl Future<Output = ()> + Send {
        tokio::time::sleep(delay)
    }

    fn refusal_delay(&self) -> Option<Duration> {
        Some(REFUSAL_DELAY)
    }
}

/// Run one command on the ICC backend until `stop` resolves, a quarantine, or the command ends.
///
/// A quarantine wins over any other result: it decides whether the process can go on.
pub(super) async fn drive_until(
    handle: IccHandle, cfg: &Config, options: &Options, recovery: EmptyRecovery,
    out: &mut dyn Write, stop: Pin<Box<dyn Future<Output = ()> + '_>>,
) -> Result<(), Error> {
    if let Command::Cameras { describe, .. } = options.command {
        return cameras::list(handle, cfg, describe, recovery, out, stop).await;
    }
    let (factory, mut fatal) = IccFactory::new(handle, selector(cfg)?);
    let factory = factory.recovering(recovery);
    let quarantined = fatal.clone();
    let shutdown = async move {
        tokio::select! {
            () = stop => {},
            _ = fatal.wait_for(|fatal| *fatal) => {},
        }
    };
    let result = command_until(
        SonySource::new(factory),
        cfg,
        options,
        out,
        Box::pin(shutdown),
    )
    .await;
    if *quarantined.borrow() {
        if options.report {
            return Err(Error::QuarantinedReport(
                result.as_ref().err().map(super::report_error),
            ));
        }
        match result {
            Err(Error::Probe(cause)) => Err(Error::QuarantinedProbe(cause)),
            _ => Err(Error::Quarantined),
        }
    } else {
        result
    }
}

/// Everything the worker needs, owned so it can cross to the thread the native runtime joins.
pub(super) struct Plan {
    options: Options,
    cfg: Config,
    dispatch: Dispatch,
    recovery: EmptyRecovery,
}

type StopSignal = io::Result<Pin<Box<dyn Future<Output = ()>>>>;

/// The worker side: scoped logging, a runtime of its own, and OS signals registered in it.
fn worker_with(
    handle: IccHandle, plan: &Plan, out: &mut dyn Write,
    runtime: io::Result<tokio::runtime::Runtime>, stop: fn() -> StopSignal,
) -> Result<(), Error> {
    tracing::dispatcher::with_default(&plan.dispatch, || {
        runtime?.block_on(async {
            drive_until(
                handle,
                &plan.cfg,
                &plan.options,
                plan.recovery,
                out,
                stop()?,
            )
            .await
        })
    })
}

fn worker(handle: IccHandle, plan: &Plan, out: &mut dyn Write) -> Result<(), Error> {
    worker_with(
        handle,
        plan,
        out,
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build(),
        || diagnostics::Signals::install().map(|signals| Box::pin(signals.wait()) as _),
    )
}

type Entry = Box<dyn FnOnce(IccHandle) -> Result<(), Error> + Send>;

/// What the settle watcher is told.
enum Progress {
    /// The application ended. Carries the rendered error when it failed, whose report belongs
    /// before any notice but would otherwise be printed only after `run` returns.
    Finished(Completion),
    /// `run` returned: native cleanup settled and the process ends normally.
    Settled,
}

/// Reports [`Progress::Finished`] when the entry ends, by return or by unwinding.
struct Finished {
    progress: mpsc::Sender<Progress>,
    completion: Completion,
}

#[derive(Default)]
struct Completion {
    message: Option<String>,
    category: Option<&'static str>,
    flush_failed: bool,
}

/// Flush observations before native cleanup. If the flush fails, record any check failure
/// before the caller reports the I/O error; the watcher retries the category if writing failed.
fn report_completion(result: &mut Result<(), Error>, out: &mut dyn Write) -> Completion {
    let category = result.as_ref().err().map(super::report_error);
    let mut completion = Completion {
        category,
        ..Completion::default()
    };
    if let Err(error) = out.flush() {
        let check = category.filter(|category| *category != "io");
        let written = check
            .into_iter()
            .try_for_each(|category| writeln!(out, "Error: {category}"));
        completion.category = check.filter(|_| written.is_err());
        completion.flush_failed = true;
        *result = Err(Error::Io(written.err().unwrap_or(error)));
    }
    completion
}

impl Drop for Finished {
    fn drop(&mut self) {
        // The service has no watcher: nothing reads the send, which is then simply unobserved.
        drop(
            self.progress
                .send(Progress::Finished(std::mem::take(&mut self.completion))),
        );
    }
}

/// The operator's output, shared between the worker and the settle watcher. A holder that
/// panicked mid-write leaves a usable sink.
type SharedOut<W> = Arc<Mutex<W>>;

fn lock_out<W>(out: &SharedOut<W>) -> std::sync::MutexGuard<'_, W> {
    out.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Once the application has ended, give native cleanup `limit` to settle. If it does not, the
/// result is already written: report the error if there was one, add the counts-only notice and
/// exit through `terminate`, because `run` may never return. A command that settles exactly at
/// the bound can still lose that race and exit with [`UNSETTLED_EXIT`]; the notice is true when
/// it is printed, and the output is complete either way.
fn watch<W: Write>(
    out: &SharedOut<W>, progress: &mpsc::Receiver<Progress>, limit: Duration, terminate: fn(u8),
    report: bool,
) -> io::Result<()> {
    let Ok(Progress::Finished(completion)) = progress.recv() else {
        // `run` ended before the application ever did: nothing is pending on its account.
        return Ok(());
    };
    if !matches!(progress.recv_timeout(limit), Err(RecvTimeoutError::Timeout)) {
        return Ok(());
    }
    tracing::error!(
        event = "icc_cleanup_unsettled",
        limit = ?limit
    );
    let mut out = lock_out(out);
    // Best effort: the process is about to end and there is nowhere left to report to.
    if report {
        let written = super::finalize_report(
            &mut *out,
            completion
                .category
                .into_iter()
                .chain(completion.flush_failed.then_some("io"))
                .chain(["backend_cleanup"]),
        );
        drop(out);
        terminate(UNSETTLED_EXIT);
        return written;
    }
    if let Some(failure) = &completion.message {
        let _ = writeln!(out, "Error: {failure}");
    }
    // Only a command that succeeded has a complete result to point at.
    let outcome = if completion.message.is_some() {
        "The command did not succeed."
    } else {
        "The result above is complete."
    };
    let _ = writeln!(
        out,
        "Native cleanup did not settle within {limit:?}; exiting with status {UNSETTLED_EXIT}. {outcome}"
    );
    let _ = out.flush();
    drop(out);
    terminate(UNSETTLED_EXIT);
    Ok(())
}

/// The native main-thread runtime: runs the entry and returns once native cleanup has settled.
type Run = fn(Entry) -> Result<Result<(), Error>, IccError>;

/// Starts the settle watcher's thread. A seam only so a refusal of the OS is testable.
type WatchTask = Box<dyn FnOnce() -> io::Result<()> + Send>;
type Spawn = fn(WatchTask) -> io::Result<std::thread::JoinHandle<io::Result<()>>>;

fn spawn_watcher(task: WatchTask) -> io::Result<std::thread::JoinHandle<io::Result<()>>> {
    std::thread::Builder::new()
        .name("icc-settle-watch".into())
        .spawn(task)
}

/// Build the worker entry, run it through `run` (the native main-thread runtime) and report.
/// After a quarantine it writes the error through `out` and calls `terminate`, because the
/// native run loop cannot return. With a `settle` bound, `terminate` is likewise called with
/// [`UNSETTLED_EXIT`] when the application ended but `run` has not returned within it.
fn launch_with<W: Write + Send + 'static>(
    options: &Options, cfg: &Config, dispatch: &Dispatch, out: W, run: Run,
    recovery: EmptyRecovery, settle: Option<Duration>, terminate: fn(u8),
) -> Result<(), Error> {
    let plan = Plan {
        options: options.clone(),
        cfg: cfg.clone(),
        dispatch: dispatch.clone(),
        recovery,
    };
    launch_spawning(plan, out, run, settle, terminate, spawn_watcher)
}

/// [`launch_with`], with the watcher's thread start injectable. A watcher that cannot start fails
/// the command before the native runtime is touched: silently running unbounded would be the hang
/// this exists to prevent.
fn launch_spawning<W: Write + Send + 'static>(
    plan: Plan, out: W, run: Run, settle: Option<Duration>, terminate: fn(u8), spawn: Spawn,
) -> Result<(), Error> {
    let out: SharedOut<W> = Arc::new(Mutex::new(out));
    let (progress, observed) = mpsc::channel();
    let watcher = settle
        .map(|limit| {
            let out = Arc::clone(&out);
            let dispatch = plan.dispatch.clone();
            let report = plan.options.report;
            spawn(Box::new(move || {
                tracing::dispatcher::with_default(&dispatch, || {
                    watch(&out, &observed, limit, terminate, report)
                })
            }))
        })
        .transpose()?;
    // Set once the application is about to run: a later failure of the native runtime is then not
    // "never started", which would send the operator looking at the platform and the build.
    let started = Arc::new(OnceLock::<fn() -> Error>::new());
    let ran = Arc::clone(&started);
    let finished = progress.clone();
    let entry: Entry = Box::new(move |handle| {
        ran.get_or_init(|| || Error::IccFailed);
        // Start failed and overwrite on a normal return. Only where panics unwind (debug and test
        // builds): a panic then skips the overwrite and the watcher reports an error. The release
        // profile uses `panic = "abort"`, so there a panic ends the process before any of this runs.
        let mut report = Finished {
            progress: finished,
            completion: Completion {
                message: Some(Error::IccFailed.to_string()),
                category: Some("backend"),
                flush_failed: false,
            },
        };
        let mut out = lock_out(&out);
        let mut result = worker(handle, &plan, &mut *out);
        if let Err(Error::QuarantinedReport(category)) = &result {
            let result =
                super::finalize_report(&mut *out, category.iter().copied().chain(["backend"]))
                    .map_err(Error::Io)
                    .and(result);
            // Output failure cannot make a quarantined runtime safe to keep running.
            terminate(QUARANTINE_EXIT);
            return result;
        }
        if let Err(error @ (Error::Quarantined | Error::QuarantinedProbe(_))) = &result {
            let _ = writeln!(out, "Error: {error}");
            let _ = out.flush();
            terminate(QUARANTINE_EXIT);
        }
        // Flush even failed commands before native cleanup can stall.
        report.completion = if plan.options.report {
            report_completion(&mut result, &mut *out)
        } else {
            let _ = out.flush();
            Completion {
                message: result.as_ref().err().map(ToString::to_string),
                ..Completion::default()
            }
        };
        result
    });
    let outcome = run(entry);
    drop(progress.send(Progress::Settled));
    let written = watcher
        .and_then(|watcher| watcher.join().ok())
        .unwrap_or(Ok(()));
    let error = started.get().copied().unwrap_or(icc_unavailable);
    let outcome = outcome.map_err(|_| error());
    written
        .map_err(Error::Io)
        .and(outcome)
        .and_then(std::convert::identity)
}

fn icc_unavailable() -> Error {
    Error::IccUnavailable
}

fn terminate(code: u8) {
    std::process::exit(i32::from(code));
}

/// An owned sink used by both the calling thread and native worker.
struct Writer<W>(SharedOut<W>);

impl<W: Write> Write for Writer<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        lock_out(&self.0).write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        lock_out(&self.0).flush()
    }
}

pub(super) fn run_stdout() -> std::process::ExitCode {
    run_on_stdout(&mut super::run_using)
}

fn run_on_stdout(
    runner: &mut dyn FnMut(&mut dyn Write, &super::IccLaunch<'_>) -> std::process::ExitCode,
) -> std::process::ExitCode {
    let stdout = Arc::new(Mutex::new(io::stdout()));
    runner(
        &mut Writer(Arc::clone(&stdout)),
        &|options, cfg, dispatch, _| {
            launch_native(options, cfg, dispatch, Writer(Arc::clone(&stdout)))
        },
    )
}

/// A borrowed report sink cannot cross into the native worker. Collect its bounded output
/// and forward it to the same caller sink after native cleanup, never to stdout.
pub(super) fn launch(
    options: &Options, cfg: &Config, dispatch: &Dispatch, out: &mut dyn Write,
) -> Result<(), Error> {
    if !options.report {
        return launch_native(options, cfg, dispatch, io::stdout());
    }
    forward_report(out, |writer| launch_native(options, cfg, dispatch, writer))
}

fn forward_report(
    out: &mut dyn Write, launch: impl FnOnce(Writer<Vec<u8>>) -> Result<(), Error>,
) -> Result<(), Error> {
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let result = launch(Writer(Arc::clone(&bytes)));
    out.write_all(&lock_out(&bytes))
        .map_err(Error::Io)
        .and(result)
}

fn launch_native<W: Write + Send + 'static>(
    options: &Options, cfg: &Config, dispatch: &Dispatch, out: W,
) -> Result<(), Error> {
    launch_with(
        options,
        cfg,
        dispatch,
        out,
        icc::run::<Entry, Result<(), Error>>,
        EmptyRecovery::for_command(&options.command),
        settle_bound(&options.command),
        terminate,
    )
}
