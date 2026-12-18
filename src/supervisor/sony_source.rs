//! Sony PTP/SDIO [`CameraSource`] and [`CameraSession`] adapter over any [`CameraFactory`].
//!
//! Preserves `SonyCamera::run`'s exact open/handshake/close hygiene (closing on every exit path
//! after `open` succeeds, with body errors taking precedence over close errors) and recovers
//! the factory's camera handle (such as `IccHandle` quarantine state) before release.
//!
//! References:
//! - `docs/architecture.md`, Sony driver contract
//! - `docs/architecture.md`, CLI and supervisor contract

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::actor::{CameraFactory, OpenError, jpeg_payload_from_bytes};
use super::source::{
    CameraError, CameraSession, CameraSource, ProbeSummary, SessionBody, SourceCapabilities,
    StillObject,
};
use crate::media::FramePayload;
use crate::ptp::DevicePropCode;
use crate::ptp::session::{PtpSession, SessionConfig};
use crate::sony::{
    Battery, Capabilities, Capability, Protocol, SonyConfig, SonyDriver, SonyError, SonyEvent, prop,
};

/// Adapts any Sony [`CameraFactory`] (`Native`, `IccFactory`, `Simulator`, or test factories)
/// to [`CameraSource`].
pub struct SonySource<F: CameraFactory> {
    pub(super) factory: F,
    pub(super) sony: SonyConfig,
    session: SessionConfig,
}

impl<F: CameraFactory> SonySource<F> {
    /// Wrap `factory` with default [`SonyConfig`] and [`SessionConfig`].
    #[must_use]
    pub fn new(factory: F) -> Self {
        Self::with_configs(factory, SonyConfig::default(), SessionConfig::default())
    }

    /// Wrap `factory` with explicit [`SonyConfig`] and [`SessionConfig`].
    #[must_use]
    pub const fn with_configs(factory: F, sony: SonyConfig, session: SessionConfig) -> Self {
        Self {
            factory,
            sony,
            session,
        }
    }

    /// Consume the adapter and return the wrapped [`CameraFactory`].
    #[must_use]
    pub fn into_factory(self) -> F {
        self.factory
    }
}

/// Active Sony SDIO [`CameraSession`] executing inside [`SonySource::run_session`].
pub struct SonySession<T: PtpSession> {
    driver: SonyDriver<T>,
    ready: bool,
}

impl<T: PtpSession> SonySession<T> {
    const fn new(driver: SonyDriver<T>) -> Self {
        Self {
            driver,
            ready: false,
        }
    }

    fn into_ptp_session(self) -> T {
        self.driver.into_session()
    }
}

const fn sony_protocol_label(protocol: Protocol) -> &'static str {
    match protocol {
        Protocol::V200 => "V200",
        Protocol::V300 => "V300",
    }
}

/// Whether a Sony property change may indicate leaving Movie mode or changing capture settings
/// (ignoring noisy battery, autofocus, object-in-memory, and live-view status properties).
const fn is_relevant_still_reprobe_property(code: DevicePropCode) -> bool {
    !matches!(
        code,
        prop::BATTERY_LEVEL_INDICATOR
            | prop::BATTERY_REMAINING
            | prop::TOTAL_BATTERY_LEVEL_INDICATOR
            | prop::TOTAL_BATTERY_REMAINING
            | prop::FOCUS_INDICATION
            | prop::OBJECT_IN_MEMORY
            | prop::LIVE_VIEW_STATUS
    )
}

pub(super) fn has_relevant_still_reprobe_change(
    events: &[SonyEvent], changed: &[DevicePropCode],
) -> bool {
    events.iter().any(|event| {
        matches!(
            event,
            SonyEvent::PropertyChanged(code) if is_relevant_still_reprobe_property(*code)
        )
    }) || changed
        .iter()
        .any(|code| is_relevant_still_reprobe_property(*code))
}

impl<T: PtpSession> CameraSession for SonySession<T> {
    fn capabilities(&self) -> SourceCapabilities {
        let caps = self.driver.capabilities();
        SourceCapabilities {
            live_view: caps.supports(Capability::LiveView),
            still_capture: caps.supports(Capability::StillCapture),
            telemetry: caps.supports(Capability::Battery),
        }
    }

    fn telemetry(&self) -> Option<Battery> {
        // Property values read as zero during warm-up; expose battery only after live view is ready.
        self.ready.then(|| self.driver.battery()).flatten()
    }

    async fn wait_ready(&mut self) -> Result<(), CameraError> {
        self.driver.wait_live_view_ready().await?;
        self.ready = true;
        Ok(())
    }

    async fn next_frame(&mut self) -> Result<FramePayload, CameraError> {
        let bytes = self.driver.next_live_view_frame().await?;
        Ok(jpeg_payload_from_bytes(Arc::from(bytes)))
    }

    async fn capture_still(&mut self) -> Result<StillObject, CameraError> {
        let image = self.driver.capture_still().await?;
        Ok(StillObject {
            object_format: image.info.object_format,
            data: image.data,
        })
    }

    async fn poll_events(&mut self) -> Result<bool, CameraError> {
        let events = self.driver.pump_events().await?;
        let changed = self.driver.refresh_properties().await?;
        Ok(has_relevant_still_reprobe_change(&events, &changed))
    }

    fn probe_summary(&self) -> ProbeSummary {
        ProbeSummary {
            protocol_label: sony_protocol_label(self.driver.protocol()),
            capabilities: self.capabilities(),
            battery: self.telemetry(),
            negotiated_format: None,
        }
    }

    fn sony_capabilities(&self) -> Option<Capabilities> {
        Some(self.driver.capabilities())
    }
}

impl<F: CameraFactory> CameraSource for SonySource<F> {
    type Camera = F::Camera;
    type Session = SonySession<F::Session>;

    fn connect(&mut self) -> impl Future<Output = Result<Option<Self::Camera>, OpenError>> + Send {
        self.factory.connect()
    }

    async fn run_session<R: Send, B: SessionBody<Self::Session, R>>(
        &mut self, camera: Self::Camera, clock: fn() -> Instant, body: B,
    ) -> (Self::Camera, Result<R, CameraError>) {
        let mut ptp = self.factory.session(camera, self.session.clone(), clock);
        if let Err(err) = ptp.open().await {
            return (
                self.factory.recover(ptp),
                Err(CameraError::from(SonyError::from(err))),
            );
        }
        let (mut ptp, result) = match SonyDriver::connect(ptp, self.sony.clone()).await {
            Ok(driver) => {
                let mut session = SonySession::new(driver);
                let outcome = body.run(&mut session).await;
                (session.into_ptp_session(), outcome)
            }
            Err((ptp, err)) => (ptp, Err(CameraError::from(err))),
        };
        let closed = ptp.close().await;
        let camera = self.factory.recover(ptp);
        let outcome = match result {
            Ok(value) => closed
                .map(|()| value)
                .map_err(|err| CameraError::from(SonyError::from(err))),
            Err(err) => Err(err),
        };
        (camera, outcome)
    }

    fn release(&mut self, camera: Self::Camera) {
        self.factory.release(camera);
    }

    fn pause(&self, delay: Duration) -> impl Future<Output = ()> + Send {
        self.factory.pause(delay)
    }

    fn refusal_delay(&self) -> Option<Duration> {
        self.factory.refusal_delay()
    }
}
