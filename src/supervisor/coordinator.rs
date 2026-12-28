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

#[derive(Clone, Copy)]
enum SlotState {
    Stopped,
    Failed {
        category: SlotFailure,
        reason: &'static str,
    },
}

/// Sanitized terminal outcome for one coordinated camera slot.
///
/// `Debug` prints only the logical `slot_id`, static [`SlotFailure`] category, and static
/// `reason`, never the underlying [`RunError`] which may wrap untrusted device or I/O text.
pub(crate) struct SlotOutcome {
    slot_id: String,
    state: SlotState,
    error: Option<RunError>,
}

impl SlotOutcome {
    fn from_result(slot_id: String, result: Result<(), RunError>) -> Self {
        match result {
            Ok(()) => Self {
                slot_id,
                state: SlotState::Stopped,
                error: None,
            },
            Err(error) => Self {
                slot_id,
                state: SlotState::Failed {
                    category: SlotFailure::of(&error),
                    reason: error.reason(),
                },
                error: Some(error),
            },
        }
    }

    /// Logical slot identifier assigned when the slot was prepared.
    pub(crate) fn slot_id(&self) -> &str {
        &self.slot_id
    }

    /// Sanitized terminal status for this slot.
    pub(crate) const fn status(&self) -> Result<(), SlotFailure> {
        match self.state {
            SlotState::Stopped => Ok(()),
            SlotState::Failed { category, .. } => Err(category),
        }
    }

    /// Static sanitized failure reason for this slot, or `None` when stopped cleanly.
    pub(crate) const fn reason(&self) -> Option<&'static str> {
        match self.state {
            SlotState::Stopped => None,
            SlotState::Failed { reason, .. } => Some(reason),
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
        Self {
            id: id.into(),
            run: Box::new(move |stop, mut out, attachments| {
                Box::pin(async move {
                    serve_source_attached(
                        source,
                        cfg,
                        discovery,
                        Box::pin(slot_shutdown(stop)),
                        &mut out,
                        attachments,
                    )
                    .await
                    .map(drop)
                })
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
            run: Box::new(move |stop, out, attachments| {
                Box::pin(super::runtime::with_ephemeral_listeners(
                    ports,
                    run(stop, out, attachments),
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
    match outcome.state {
        SlotState::Stopped => tracing::info!(event = "slot_stopped", slot = outcome.slot_id()),
        SlotState::Failed { category, reason } => tracing::error!(
            event = "slot_failed",
            slot = outcome.slot_id(),
            category = category.as_str(),
            reason,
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
    let mut active: Vec<(usize, String, Option<SlotFuture<'a>>)> = slots
        .into_iter()
        .enumerate()
        .map(|(index, slot)| {
            let future = (slot.run)(stop_rx.clone(), shared_out.clone(), slot.attachments);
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
}
