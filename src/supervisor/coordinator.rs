//! Locally polled process coordinator for a variable number of prepared camera slots.
//!
//! Each slot runs an independent [`CameraSource`] runtime through a shared operator output and
//! process shutdown signal. A slot failure is logged and retained as a sanitized [`SlotOutcome`]
//! without interrupting healthy peers; process shutdown requests every active slot to stop and
//! awaits joined cleanup before returning outcomes in slot order.
//!
//! References:
//! - `docs/architecture.md`, CLI and supervisor contract

use std::cell::RefCell;
use std::fmt;
use std::future::Future;
use std::io::{self, Write};
use std::pin::Pin;
use std::rc::Rc;
use std::task::Poll;

use tracing::Instrument;

use super::CameraSource;
#[cfg(test)]
use super::runtime::BoundPorts;
use super::runtime::{RunError, RuntimeAttachments, Shutdown, serve_source_attached};
use crate::config::Config;
use crate::onvif::discovery;

type SlotFuture<'a> = Pin<Box<dyn Future<Output = Result<(), RunError>> + 'a>>;

type SlotRunner<'a, 'w> = Box<
    dyn FnOnce(
            tokio::sync::watch::Receiver<bool>,
            SharedOutput<'a, 'w>,
            RuntimeAttachments,
            bool,
        ) -> SlotFuture<'a>
        + 'a,
>;

/// Shared operator output adapter for locally polled slot futures on one task.
///
/// Each `Write` call borrows the underlying sink synchronously and never across an `.await`.
#[derive(Clone)]
struct SharedOutput<'a, 'w> {
    out: Rc<RefCell<&'a mut (dyn Write + 'w)>>,
}

impl<'a, 'w: 'a> SharedOutput<'a, 'w> {
    fn new(out: &'a mut (dyn Write + 'w)) -> Self {
        Self {
            out: Rc::new(RefCell::new(out)),
        }
    }
}

impl Write for SharedOutput<'_, '_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.out.borrow_mut().write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.out.borrow_mut().flush()
    }
}

/// Line-prefixing adapter for multi-camera operator output on one shared sink.
struct PrefixWriter<W> {
    inner: W,
    prefix: String,
    prefix_pos: usize,
}

impl<W: Write> PrefixWriter<W> {
    fn new(inner: W, slot: &str) -> Self {
        Self {
            inner,
            prefix: format!("[{slot}] "),
            prefix_pos: 0,
        }
    }

    fn write_prefix(&mut self) -> io::Result<()> {
        while let Some(remaining) = self
            .prefix
            .as_bytes()
            .get(self.prefix_pos..)
            .filter(|slice| !slice.is_empty())
        {
            match self.inner.write(remaining) {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "failed to write slot output prefix",
                    ));
                }
                Ok(written) => self.prefix_pos = self.prefix_pos.saturating_add(written),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }
}

impl<W: Write> Write for PrefixWriter<W> {
    fn write(&mut self, mut buf: &[u8]) -> io::Result<usize> {
        let mut total = 0;
        while let Some(chunk) = buf.split_inclusive(|&byte| byte == b'\n').next() {
            if let Err(err) = self.write_prefix() {
                return if total == 0 { Err(err) } else { Ok(total) };
            }
            match self.inner.write(chunk) {
                Ok(0) => return Ok(total),
                Ok(written) => {
                    total += written;
                    if written < chunk.len() {
                        return Ok(total);
                    }
                    if chunk.ends_with(b"\n") {
                        self.prefix_pos = 0;
                    }
                    buf = buf.get(chunk.len()..).unwrap_or_default();
                }
                Err(err) => return if total == 0 { Err(err) } else { Ok(total) },
            }
        }
        Ok(total)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

enum SlotOutput<'a, 'w> {
    Plain(SharedOutput<'a, 'w>),
    Prefixed(PrefixWriter<SharedOutput<'a, 'w>>),
}

impl Write for SlotOutput<'_, '_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(out) => out.write(buf),
            Self::Prefixed(out) => out.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(out) => out.flush(),
            Self::Prefixed(out) => out.flush(),
        }
    }
}

/// Static, sanitized failure category for one coordinated camera slot.
///
/// Carries no nested transport, I/O, or configuration text so multi-slot logs and outcomes never
/// expose untrusted device strings or credentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SlotFailure {
    /// Invalid slot configuration, detection, or MQTT settings.
    Config,
    /// Camera actor or media pipeline failed.
    Media,
    /// RTSP, ONVIF HTTP, authentication, or discovery listener failed.
    Network,
    /// Operator output could not be written.
    Output,
    /// A joined worker task or camera actor stopped unexpectedly.
    Worker,
}

impl SlotFailure {
    /// Classify a [`RunError`] into a static, sanitized failure category.
    pub(crate) const fn of(error: &RunError) -> Self {
        match error {
            RunError::Config(_)
            | RunError::DetectionUnavailable
            | RunError::DetectionModel
            | RunError::Mqtt(_)
            | RunError::MqttTlsUnavailable
            | RunError::MqttTls
            | RunError::Lifecycle(_) => Self::Config,
            RunError::Supervisor(_) | RunError::Pipeline(_) => Self::Media,
            RunError::Rtsp(_)
            | RunError::Http(_)
            | RunError::Model(_)
            | RunError::Auth(_)
            | RunError::OnvifAuth(_)
            | RunError::OnvifSetup(_)
            | RunError::Discovery => Self::Network,
            RunError::Output(_) => Self::Output,
            RunError::CameraStopped | RunError::Worker => Self::Worker,
        }
    }

    /// Static machine-readable category label for structured logs.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Config => "config",
            Self::Media => "media",
            Self::Network => "network",
            Self::Output => "output",
            Self::Worker => "worker",
        }
    }
}

/// Sanitized terminal outcome for one coordinated camera slot.
///
/// `Debug` prints only the logical `slot_id`, static [`SlotFailure`] category, and static
/// `reason`, never the underlying [`RunError`] which may wrap untrusted device or I/O text.
pub(crate) struct SlotOutcome {
    slot_id: String,
    error: Option<RunError>,
}

impl SlotOutcome {
    fn from_result(slot_id: String, result: Result<(), RunError>) -> Self {
        Self {
            slot_id,
            error: result.err(),
        }
    }

    /// Logical slot identifier assigned when the slot was prepared.
    pub(crate) fn slot_id(&self) -> &str {
        &self.slot_id
    }

    /// Sanitized terminal status for this slot.
    pub(crate) const fn status(&self) -> Result<(), SlotFailure> {
        match &self.error {
            None => Ok(()),
            Some(error) => Err(SlotFailure::of(error)),
        }
    }

    /// Static sanitized failure reason for this slot, or `None` when stopped cleanly.
    pub(crate) const fn reason(&self) -> Option<&'static str> {
        match &self.error {
            None => None,
            Some(error) => Some(error.reason()),
        }
    }

    /// Extract the underlying [`RunError`] for legacy single-camera CLI propagation.
    pub(crate) fn into_error(self) -> Option<RunError> {
        self.error
    }
}

impl fmt::Debug for SlotOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SlotOutcome")
            .field("slot_id", &self.slot_id)
            .field("status", &self.status())
            .field("reason", &self.reason())
            .finish_non_exhaustive()
    }
}

/// Type-erased, prepared camera slot ready to be polled by [`coordinate_slots`].
pub(crate) struct PreparedSlot<'a, 'w> {
    id: String,
    run: SlotRunner<'a, 'w>,
    attachments: RuntimeAttachments,
}

impl<'a, 'w: 'a> PreparedSlot<'a, 'w> {
    /// Prepare one heterogeneous camera source and its configuration for coordinated execution.
    pub(crate) fn new<S: CameraSource + 'a>(
        id: impl Into<String>, source: S, cfg: &'a Config, discovery: Option<discovery::Config>,
    ) -> Self {
        let id = id.into();
        let slot_id = id.clone();
        Self {
            id,
            run: Box::new(move |stop, out, attachments, multi| {
                let span = if multi {
                    tracing::error_span!("camera", slot = slot_id.as_str())
                } else {
                    tracing::Span::none()
                };
                let mut output = if multi {
                    SlotOutput::Prefixed(PrefixWriter::new(out, &slot_id))
                } else {
                    SlotOutput::Plain(out)
                };
                Box::pin(
                    async move {
                        serve_source_attached(
                            source,
                            cfg,
                            discovery,
                            Box::pin(slot_shutdown(stop)),
                            &mut output,
                            attachments,
                        )
                        .await
                        .map(drop)
                    }
                    .instrument(span),
                )
            }),
            attachments: RuntimeAttachments::default(),
        }
    }

    /// Hand pre-bound `(rtsp, onvif)` TCP listeners straight into the slot's servers without a
    /// drop-and-rebind race.
    pub(crate) fn with_listeners(
        mut self, listeners: (std::net::TcpListener, std::net::TcpListener),
    ) -> Self {
        self.attachments.listeners = Some(listeners);
        self
    }

    /// Attach a shared WS-Discovery endpoint handle activated once the first frame is published
    /// and stopped automatically when the slot exits.
    pub(crate) fn with_discovery_handle(mut self, handle: discovery::EndpointHandle) -> Self {
        self.attachments.discovery_handle = Some(handle);
        self
    }

    /// Wrap a prepared slot in an isolated ephemeral loopback listener scope for tests.
    #[cfg(test)]
    pub(crate) fn with_ephemeral_listeners(
        self, ports: tokio::sync::watch::Sender<Option<BoundPorts>>,
    ) -> Self {
        let id = self.id;
        let run = self.run;
        let attachments = self.attachments;
        Self {
            id,
            run: Box::new(move |stop, out, attachments, multi| {
                Box::pin(super::runtime::with_ephemeral_listeners(
                    ports,
                    run(stop, out, attachments, multi),
                ))
            }),
            attachments,
        }
    }
}

async fn slot_shutdown(mut stop: tokio::sync::watch::Receiver<bool>) {
    if !*stop.borrow() {
        let _ = stop.changed().await;
    }
}

fn log_outcome(outcome: &SlotOutcome) {
    match &outcome.error {
        None => tracing::info!(event = "slot_stopped", slot = outcome.slot_id()),
        Some(error) => tracing::error!(
            event = "slot_failed",
            slot = outcome.slot_id(),
            category = SlotFailure::of(error).as_str(),
            reason = error.reason(),
        ),
    }
}

/// Poll a variable number of prepared camera slots locally through a shared operator output
/// and shutdown request, returning sanitized outcomes in deterministic slot order.
///
/// A failed slot completes and releases its resources without stopping healthy peers. When
/// `shutdown` resolves, stop is broadcast to every remaining slot and all cleanup is awaited.
pub(crate) async fn coordinate_slots<'a, 'w: 'a>(
    slots: Vec<PreparedSlot<'a, 'w>>, mut shutdown: Shutdown<'a>, out: &'a mut (dyn Write + 'w),
) -> Vec<SlotOutcome> {
    let (stop, stop_rx) = tokio::sync::watch::channel(false);
    let shared_out = SharedOutput::new(out);
    let multi = slots.len() > 1;
    let mut active: Vec<(usize, String, Option<SlotFuture<'a>>)> = slots
        .into_iter()
        .enumerate()
        .map(|(index, slot)| {
            let future = (slot.run)(stop_rx.clone(), shared_out.clone(), slot.attachments, multi);
            (index, slot.id, Some(future))
        })
        .collect();
    let mut finished: Vec<(usize, SlotOutcome)> = Vec::with_capacity(active.len());
    {
        let all = std::future::poll_fn(|cx| {
            for (index, id, slot) in &mut active {
                if let Some(future) = slot.as_mut()
                    && let Poll::Ready(result) = future.as_mut().poll(cx)
                {
                    let outcome = SlotOutcome::from_result(id.clone(), result);
                    log_outcome(&outcome);
                    finished.push((*index, outcome));
                    *slot = None;
                }
            }
            if finished.len() == active.len() {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        });
        tokio::pin!(all);
        tokio::select! {
            () = &mut all => {},
            () = &mut shutdown => {
                stop.send_replace(true);
                all.await;
            },
        }
    }
    finished.sort_by_key(|(index, _)| *index);
    finished.into_iter().map(|(_, outcome)| outcome).collect()
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::{RunError, SlotFailure, SlotOutcome, coordinate_slots, slot_shutdown};
    use crate::supervisor::SupervisorError;

    #[test]
    fn slot_failure_classifies_every_category_and_outcome_debug_is_sanitized() {
        let cases = [
            (
                RunError::DetectionUnavailable,
                SlotFailure::Config,
                "config",
            ),
            (
                RunError::Supervisor(SupervisorError::FrameInterval),
                SlotFailure::Media,
                "media",
            ),
            (RunError::Discovery, SlotFailure::Network, "network"),
            (
                RunError::Output(io::Error::other("sentinel-untrusted-io-text")),
                SlotFailure::Output,
                "output",
            ),
            (RunError::Worker, SlotFailure::Worker, "worker"),
        ];
        for (error, expected, label) in cases {
            assert_eq!(SlotFailure::of(&error), expected);
            assert_eq!(expected.as_str(), label);
        }

        let failed = SlotOutcome::from_result(
            "cam-a".into(),
            Err(RunError::Output(io::Error::other(
                "sentinel-untrusted-io-text",
            ))),
        );
        let debug = format!("{failed:?}");
        assert!(debug.contains("cam-a"), "{debug}");
        assert!(debug.contains("Output"), "{debug}");
        assert!(debug.contains("output"), "{debug}");
        assert!(!debug.contains("sentinel-untrusted-io-text"), "{debug}");
        assert_eq!(failed.slot_id(), "cam-a");
        assert_eq!(failed.status(), Err(SlotFailure::Output));
        assert_eq!(failed.reason(), Some("output"));
        let logs = crate::supervisor::testing::LogCapture::new();
        tracing::dispatcher::with_default(&logs.dispatch(), || super::log_outcome(&failed));
        let log_text = logs.text();
        assert!(log_text.contains("event=\"slot_failed\""), "{log_text}");
        assert!(log_text.contains("category=\"output\""), "{log_text}");
        assert!(log_text.contains("reason=\"output\""), "{log_text}");
        assert!(
            !log_text.contains("sentinel-untrusted-io-text"),
            "{log_text}"
        );
        assert!(matches!(failed.into_error(), Some(RunError::Output(_))));

        let ok = SlotOutcome::from_result("cam-b".into(), Ok(()));
        assert_eq!(ok.slot_id(), "cam-b");
        assert_eq!(ok.status(), Ok(()));
        assert_eq!(ok.reason(), None);
        assert!(ok.into_error().is_none());
    }

    #[test]
    fn run_error_reason_maps_every_variant_without_leaking_payloads() {
        use crate::supervisor::PipelineError;

        let cases = [
            (
                RunError::Config(crate::config::Error::Parse(
                    "sentinel-untrusted-config".into(),
                )),
                "config",
            ),
            (
                RunError::Supervisor(SupervisorError::FrameInterval),
                "supervisor",
            ),
            (RunError::Pipeline(PipelineError::Worker), "pipeline_worker"),
            (
                RunError::Rtsp(crate::rtsp::ServerError::Bind(io::Error::other(
                    "sentinel-untrusted-rtsp",
                ))),
                "rtsp",
            ),
            (
                RunError::Http(crate::onvif::http::ServerError::Bind(io::Error::other(
                    "sentinel-untrusted-http",
                ))),
                "http",
            ),
            (
                RunError::Model(crate::onvif::model::ModelError::ProfileCount),
                "model",
            ),
            (
                RunError::Auth(crate::rtsp::digest::DigestError::Random(
                    getrandom::Error::UNSUPPORTED,
                )),
                "auth",
            ),
            (
                RunError::OnvifAuth(crate::onvif::auth::AuthError::Missing),
                "onvif_auth",
            ),
            (
                RunError::OnvifSetup(crate::onvif::service::SetupError::Auth(
                    crate::onvif::auth::AuthError::Missing,
                )),
                "onvif_setup",
            ),
            (RunError::CameraStopped, "camera_stopped"),
            (RunError::Worker, "worker"),
            (RunError::Discovery, "discovery"),
            (
                RunError::Output(io::Error::other("sentinel-untrusted-io")),
                "output",
            ),
            (RunError::DetectionUnavailable, "detection_unavailable"),
            (RunError::DetectionModel, "detection_model"),
            (
                RunError::Mqtt(crate::detect::MqttError::InvalidConfig(
                    "sentinel-untrusted-mqtt",
                )),
                "mqtt",
            ),
            (RunError::MqttTlsUnavailable, "mqtt_tls_unavailable"),
            (RunError::MqttTls, "mqtt_tls"),
            (
                RunError::Lifecycle(crate::detect::LifecycleError::InvalidRunId),
                "lifecycle",
            ),
        ];
        for (error, expected) in cases {
            let reason = error.reason();
            assert_eq!(reason, expected);
            assert!(!reason.contains("sentinel"), "{reason}");
        }
    }

    #[tokio::test]
    async fn slot_shutdown_returns_immediately_when_stop_is_already_set() {
        let (tx, rx) = tokio::sync::watch::channel(true);
        slot_shutdown(rx).await;
        drop(tx);
    }

    #[tokio::test]
    async fn coordinate_slots_returns_immediately_when_empty() {
        let mut out = Vec::new();
        let outcomes =
            coordinate_slots(Vec::new(), Box::pin(std::future::pending()), &mut out).await;
        assert!(outcomes.is_empty());
        assert_eq!(out, [] as [u8; 0]);
    }

    struct StubWriter {
        bytes: Vec<u8>,
        max_chunk: usize,
        fail_on_call: Option<usize>,
        fail_kind: io::ErrorKind,
        interrupt_on_call: Option<usize>,
        zero_on_call: Option<usize>,
        calls: usize,
        fail_flush: bool,
    }

    impl StubWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                max_chunk: usize::MAX,
                fail_on_call: None,
                fail_kind: io::ErrorKind::Other,
                interrupt_on_call: None,
                zero_on_call: None,
                calls: 0,
                fail_flush: false,
            }
        }
    }

    impl io::Write for StubWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let call = self.calls;
            self.calls += 1;
            if self.interrupt_on_call == Some(call) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "synthetic interrupt",
                ));
            }
            if self.fail_on_call == Some(call) {
                return Err(io::Error::new(self.fail_kind, "synthetic write error"));
            }
            if self.zero_on_call == Some(call) {
                return Ok(0);
            }
            let take = buf.len().min(self.max_chunk);
            self.bytes.extend_from_slice(&buf[..take]);
            Ok(take)
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.fail_flush {
                Err(io::Error::other("synthetic flush error"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn prefix_writer_handles_boundaries_partial_writes_and_errors() {
        use std::io::Write;

        let mut writer = super::PrefixWriter::new(StubWriter::new(), "cam-a");
        assert_eq!(writer.write(b"").unwrap(), 0);
        assert_eq!(writer.inner.bytes, b"");
        assert_eq!(writer.write(b"alpha\n").unwrap(), 6);
        assert_eq!(writer.write(b"one\ntwo\n").unwrap(), 8);
        assert_eq!(writer.write(b"he").unwrap(), 2);
        assert_eq!(writer.write(b"llo\nwo").unwrap(), 6);
        assert_eq!(writer.write(b"rld").unwrap(), 3);
        writer.flush().unwrap();
        assert_eq!(
            String::from_utf8(writer.inner.bytes).unwrap(),
            "[cam-a] alpha\n[cam-a] one\n[cam-a] two\n[cam-a] hello\n[cam-a] world"
        );

        let mut short = StubWriter::new();
        short.max_chunk = 2;
        let mut short_writer = super::PrefixWriter::new(short, "s");
        assert_eq!(short_writer.write(b"abcd\n").unwrap(), 2);
        assert_eq!(short_writer.write(b"cd\n").unwrap(), 2);
        assert_eq!(short_writer.write(b"\n").unwrap(), 1);
        assert_eq!(
            String::from_utf8(short_writer.inner.bytes).unwrap(),
            "[s] abcd\n"
        );

        let mut zero_first = StubWriter::new();
        zero_first.zero_on_call = Some(1);
        let mut zero_writer = super::PrefixWriter::new(zero_first, "z");
        assert_eq!(zero_writer.write(b"x\n").unwrap(), 0);

        let mut zero_second = StubWriter::new();
        zero_second.zero_on_call = Some(3);
        let mut zero_second_writer = super::PrefixWriter::new(zero_second, "z");
        assert_eq!(zero_second_writer.write(b"a\nb\n").unwrap(), 2);

        let mut err_prefix_first = StubWriter::new();
        err_prefix_first.fail_on_call = Some(0);
        let mut err_writer = super::PrefixWriter::new(err_prefix_first, "e");
        assert!(err_writer.write(b"a\n").is_err());

        let mut err_prefix_second = StubWriter::new();
        err_prefix_second.fail_on_call = Some(2);
        let mut err_writer = super::PrefixWriter::new(err_prefix_second, "e");
        assert_eq!(err_writer.write(b"a\nb\n").unwrap(), 2);

        let mut err_chunk_first = StubWriter::new();
        err_chunk_first.fail_on_call = Some(1);
        let mut err_writer = super::PrefixWriter::new(err_chunk_first, "e");
        assert!(err_writer.write(b"a\n").is_err());

        let mut err_chunk_second = StubWriter::new();
        err_chunk_second.fail_on_call = Some(3);
        let mut err_writer = super::PrefixWriter::new(err_chunk_second, "e");
        assert_eq!(err_writer.write(b"a\nb\n").unwrap(), 2);

        let mut err_flush = StubWriter::new();
        err_flush.fail_flush = true;
        let mut err_writer = super::PrefixWriter::new(err_flush, "e");
        assert!(err_writer.flush().is_err());
    }

    #[test]
    fn prefix_writer_retries_partial_prefix_handles_interrupted_and_write_zero() {
        use std::io::Write;

        let mut partial = StubWriter::new();
        partial.max_chunk = 2;
        partial.fail_on_call = Some(1);
        partial.fail_kind = io::ErrorKind::WouldBlock;
        let mut writer = super::PrefixWriter::new(partial, "cam-a");
        assert_eq!(
            writer.write(b"b\n").unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        writer.inner.fail_on_call = None;
        writer.inner.max_chunk = usize::MAX;
        assert_eq!(writer.write(b"b\n").unwrap(), 2);
        assert_eq!(
            String::from_utf8(writer.inner.bytes).unwrap(),
            "[cam-a] b\n"
        );

        let mut interrupted = StubWriter::new();
        interrupted.interrupt_on_call = Some(0);
        let mut writer = super::PrefixWriter::new(interrupted, "i");
        assert_eq!(writer.write(b"hi\n").unwrap(), 3);
        assert_eq!(String::from_utf8(writer.inner.bytes).unwrap(), "[i] hi\n");

        let mut zero_prefix_first = StubWriter::new();
        zero_prefix_first.zero_on_call = Some(0);
        let mut writer = super::PrefixWriter::new(zero_prefix_first, "z");
        assert_eq!(
            writer.write(b"a\n").unwrap_err().kind(),
            io::ErrorKind::WriteZero
        );

        let mut zero_prefix_second = StubWriter::new();
        zero_prefix_second.zero_on_call = Some(2);
        let mut writer = super::PrefixWriter::new(zero_prefix_second, "z");
        assert_eq!(writer.write(b"a\nb\n").unwrap(), 2);
    }

    struct ListeningCountdown {
        remaining: usize,
        ready: Option<tokio::sync::oneshot::Sender<()>>,
        written: Vec<u8>,
    }

    impl ListeningCountdown {
        fn new(target: usize) -> (Self, tokio::sync::oneshot::Receiver<()>) {
            let (tx, rx) = tokio::sync::oneshot::channel();
            (
                Self {
                    remaining: target,
                    ready: Some(tx),
                    written: Vec::new(),
                },
                rx,
            )
        }
    }

    impl io::Write for ListeningCountdown {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.written.extend_from_slice(buf);
            if buf.starts_with(b"Listening") {
                self.remaining = self.remaining.saturating_sub(1);
                if self.remaining == 0
                    && let Some(tx) = self.ready.take()
                {
                    let _ = tx.send(());
                }
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn loopback_cfg() -> crate::config::Config {
        let mut cfg = crate::config::Config::generate().unwrap();
        cfg.rtsp_address = "127.0.0.1".parse().unwrap();
        cfg.onvif_address = cfg.rtsp_address;
        cfg
    }

    async fn run_slots_until_listening(
        slots: Vec<(&str, &crate::config::Config)>, level: tracing::Level,
    ) -> (String, String) {
        use super::PreparedSlot;
        use crate::supervisor::testing::{Factory, LogCapture};
        use crate::supervisor::{SonySource, ephemeral_ports};
        use tracing::instrument::WithSubscriber;

        let logs = LogCapture::with_level(level);
        let (mut out, ready) = ListeningCountdown::new(slots.len());
        let prepared = slots
            .into_iter()
            .map(|(id, cfg)| {
                PreparedSlot::new(id, SonySource::new(Factory::new(Vec::new())), cfg, None)
                    .with_ephemeral_listeners(ephemeral_ports().0)
            })
            .collect();
        let outcomes = coordinate_slots(
            prepared,
            Box::pin(async {
                ready.await.unwrap();
            }),
            &mut out,
        )
        .with_subscriber(logs.dispatch())
        .await;
        assert!(outcomes.iter().all(|outcome| outcome.status().is_ok()));
        (String::from_utf8(out.written).unwrap(), logs.text())
    }

    #[tokio::test]
    async fn coordinate_slots_prefixes_and_spans_by_slot_count_not_name() {
        let cfg_first = loopback_cfg();
        let cfg_second = loopback_cfg();
        let (multi_text, multi_logs) = run_slots_until_listening(
            vec![("default", &cfg_first), ("cam-b", &cfg_second)],
            tracing::Level::INFO,
        )
        .await;
        for slot in ["default", "cam-b"] {
            let line = format!("[{slot}] Listening for RTSP and ONVIF; waiting for a camera.");
            assert!(multi_text.contains(&line), "{multi_text}");
            let span_tag = format!(r#"camera{{slot="{slot}"}}"#);
            assert!(
                multi_logs
                    .lines()
                    .any(|entry| entry.contains(&span_tag) && entry.contains("waiting_camera")),
                "{multi_logs}"
            );
        }

        for solo_id in ["default", "solo"] {
            let cfg_single = loopback_cfg();
            let (single_text, single_logs) =
                run_slots_until_listening(vec![(solo_id, &cfg_single)], tracing::Level::INFO).await;
            assert!(
                single_text.starts_with("Listening for RTSP and ONVIF; waiting for a camera."),
                "{single_text}"
            );
            assert!(
                !single_text.contains(&format!("[{solo_id}]")),
                "{single_text}"
            );
            assert!(single_logs.contains("waiting_camera"), "{single_logs}");
            assert!(!single_logs.contains("camera{"), "{single_logs}");
        }
    }

    #[tokio::test]
    async fn multi_camera_error_span_captures_warn_events_at_warn_level() {
        let mut cfg_first = loopback_cfg();
        let mut cfg_second = loopback_cfg();
        for cfg in [&mut cfg_first, &mut cfg_second] {
            cfg.streams.capture_mode = crate::config::CaptureMode::Still;
            cfg.streams.allow_shutter_stream = crate::config::ShutterStreamConsent::Allowed;
            cfg.streams.still_interval_ms = 2_000;
            cfg.streams.still_stream_max_width = 320;
            cfg.streams.still_stream_max_height = 240;
        }
        let (out_text, log_text) = run_slots_until_listening(
            vec![("cam-a", &cfg_first), ("cam-b", &cfg_second)],
            tracing::Level::WARN,
        )
        .await;
        for slot in ["cam-a", "cam-b"] {
            assert!(
                out_text.contains(&format!("[{slot}] WARNING:")),
                "{out_text}"
            );
            let span_tag = format!(r#"camera{{slot="{slot}"}}"#);
            assert!(
                log_text.lines().any(|line| {
                    line.contains(&span_tag) && line.contains("still_stream_shutter_warning")
                }),
                "{log_text}"
            );
        }
    }
}
