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
use super::sony_control::{
    sony_imaging_options, sony_imaging_settings, sony_imaging_status, sony_imaging_writes,
};
use super::source::{
    CameraError, CameraSession, CameraSource, ControlCapabilities, ProbeSummary, SessionBody,
    SourceCapabilities, StillObject,
};
use crate::media::FramePayload;
use crate::onvif::imaging::{ImagingError, ImagingSettings, ImagingStatus};
use crate::ptp::DevicePropCode;
use crate::ptp::session::{PtpSession, SessionConfig, SessionError};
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

    fn control_capabilities(&self) -> ControlCapabilities {
        ControlCapabilities {
            ptz: None,
            imaging: sony_imaging_options(&self.driver.capabilities(), self.driver.properties()),
        }
    }

    fn imaging_settings(
        &mut self,
    ) -> impl Future<Output = Result<ImagingSettings, ImagingError>> + Send {
        if sony_imaging_options(&self.driver.capabilities(), self.driver.properties()).is_none() {
            return std::future::ready(Err(ImagingError::UnsupportedSetting {
                field: "ImagingSettings",
            }));
        }
        std::future::ready(Ok(sony_imaging_settings(self.driver.properties())))
    }

    async fn set_imaging_settings(
        &mut self, settings: &ImagingSettings, _force_persistence: bool,
    ) -> Result<(), ImagingError> {
        let writes = sony_imaging_writes(
            &self.driver.capabilities(),
            self.driver.properties(),
            settings,
        )?;
        for (code, value) in &writes {
            self.driver
                .set_property(*code, value)
                .await
                .map_err(|err| map_sony_imaging_error(&err))?;
        }
        if !writes.is_empty() {
            self.driver
                .refresh_properties()
                .await
                .map_err(|err| map_sony_imaging_error(&err))?;
        }
        Ok(())
    }

    fn imaging_status(
        &mut self,
    ) -> impl Future<Output = Result<ImagingStatus, ImagingError>> + Send {
        if sony_imaging_options(&self.driver.capabilities(), self.driver.properties()).is_none() {
            return std::future::ready(Err(ImagingError::UnsupportedSetting { field: "Status" }));
        }
        std::future::ready(Ok(sony_imaging_status(self.driver.properties())))
    }
}

fn map_sony_imaging_error(err: &SonyError) -> ImagingError {
    match err {
        SonyError::UnknownProperty(_) | SonyError::NotWritable(_) => {
            ImagingError::UnsupportedSetting {
                field: "ImagingSettings",
            }
        }
        SonyError::Session(SessionError::Response { code, .. }) => {
            ImagingError::Controller(format!("camera refused property write (0x{code:04x})"))
        }
        _ => ImagingError::Controller("camera imaging control failed".to_owned()),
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onvif::imaging::{ExposureMode, FocusMode, FocusMoveStatus, WhiteBalanceMode};
    use crate::ptp::CodecError;
    use crate::supervisor::testing::Factory;
    use crate::transport::sim::sony::{
        ResolutionControls, SonySimConfig, sony_camera, sony_camera_with_imaging,
    };

    struct CheckImaging {
        expect_supported: bool,
        writable_exposure_time: bool,
    }

    impl
        SessionBody<SonySession<crate::ptp::session::Session<crate::transport::sim::SimCamera>>, ()>
        for CheckImaging
    {
        async fn run(
            self,
            session: &mut SonySession<
                crate::ptp::session::Session<crate::transport::sim::SimCamera>,
            >,
        ) -> Result<(), CameraError> {
            session.wait_ready().await?;
            let caps = session.control_capabilities();
            assert_eq!(caps.ptz, None);
            assert_eq!(caps.imaging.is_some(), self.expect_supported);
            if !self.expect_supported {
                assert!(session.imaging_settings().await.is_err());
                assert!(session.imaging_status().await.is_err());
                assert!(
                    session
                        .set_imaging_settings(&ImagingSettings::default(), false)
                        .await
                        .is_err()
                );
                return Ok(());
            }

            let opts = caps.imaging.unwrap();
            assert_eq!(opts.exposure_time_us.is_some(), self.writable_exposure_time);
            if !self.writable_exposure_time {
                assert_eq!(
                    session
                        .set_imaging_settings(
                            &ImagingSettings {
                                exposure_time_us: Some(5_000.0),
                                ..ImagingSettings::default()
                            },
                            false,
                        )
                        .await,
                    Err(ImagingError::UnsupportedSetting {
                        field: "exposure_time_us",
                    })
                );
                return Ok(());
            }

            let initial = session.imaging_settings().await.unwrap();
            assert_eq!(initial.exposure_mode, Some(ExposureMode::Auto));
            assert_eq!(initial.exposure_time_us, Some(10_000.0));
            assert_eq!(initial.focus_mode, Some(FocusMode::Auto));
            assert_eq!(initial.white_balance_mode, Some(WhiteBalanceMode::Auto));
            assert_eq!(initial.contrast, Some(50.0));
            assert_eq!(
                session.imaging_status().await.unwrap().focus_move_status,
                FocusMoveStatus::Idle
            );

            // Empty write skips refresh cleanly.
            session
                .set_imaging_settings(&ImagingSettings::default(), false)
                .await
                .unwrap();

            // Non-empty write updates Sony properties and refreshes table.
            session
                .set_imaging_settings(
                    &ImagingSettings {
                        exposure_mode: Some(ExposureMode::Manual),
                        exposure_time_us: Some(5_000.0),
                        focus_mode: Some(FocusMode::Manual),
                        white_balance_mode: Some(WhiteBalanceMode::Manual),
                        contrast: Some(100.0),
                        ..ImagingSettings::default()
                    },
                    true,
                )
                .await
                .unwrap();

            let updated = session.imaging_settings().await.unwrap();
            assert_eq!(updated.exposure_mode, Some(ExposureMode::Manual));
            assert_eq!(updated.exposure_time_us, Some(5_000.0));
            assert_eq!(updated.focus_mode, Some(FocusMode::Manual));
            assert_eq!(updated.white_balance_mode, Some(WhiteBalanceMode::Manual));
            assert_eq!(updated.contrast, Some(100.0));
            Ok(())
        }
    }

    #[tokio::test]
    async fn sony_session_maps_imaging_properties_when_present_and_fails_closed_when_absent() {
        let mut source_no_img = SonySource::new(Factory::new(vec![sony_camera(SonySimConfig {
            warmup_reads: 0,
            ..SonySimConfig::default()
        })]));
        let cam = source_no_img.connect().await.unwrap().unwrap();
        let (cam, res) = source_no_img
            .run_session(
                cam,
                Instant::now,
                CheckImaging {
                    expect_supported: false,
                    writable_exposure_time: false,
                },
            )
            .await;
        res.unwrap();
        source_no_img.release(cam);

        for res_ctrl in [ResolutionControls::Absent, ResolutionControls::Present] {
            let cam = sony_camera_with_imaging(SonySimConfig {
                warmup_reads: 0,
                resolution_controls: res_ctrl,
                ..SonySimConfig::default()
            });
            let mut source = SonySource::new(Factory::new(vec![cam]));
            let cam = source.connect().await.unwrap().unwrap();
            let (cam, res) = source
                .run_session(
                    cam,
                    Instant::now,
                    CheckImaging {
                        expect_supported: true,
                        writable_exposure_time: res_ctrl == ResolutionControls::Absent,
                    },
                )
                .await;
            res.unwrap();
            source.release(cam);
        }
    }

    #[test]
    fn maps_sony_imaging_errors_without_exposing_session_secrets() {
        assert_eq!(
            map_sony_imaging_error(&SonyError::UnknownProperty(DevicePropCode(0x500D))),
            ImagingError::UnsupportedSetting {
                field: "ImagingSettings"
            }
        );
        assert_eq!(
            map_sony_imaging_error(&SonyError::NotWritable(DevicePropCode(0x500D))),
            ImagingError::UnsupportedSetting {
                field: "ImagingSettings"
            }
        );
        assert_eq!(
            map_sony_imaging_error(&SonyError::Session(SessionError::Response {
                code: 0x201C,
                params: Vec::new(),
            })),
            ImagingError::Controller("camera refused property write (0x201c)".to_owned())
        );
        assert_eq!(
            map_sony_imaging_error(&SonyError::Codec(CodecError::Truncated {
                needed: 2,
                available: 0,
            })),
            ImagingError::Controller("camera imaging control failed".to_owned())
        );
    }
}
