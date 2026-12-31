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
use crate::onvif::imaging::{ImagingError, ImagingOptions, ImagingSettings, ImagingStatus};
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
    imaging_dirty: bool,
}

impl<T: PtpSession> SonySession<T> {
    pub(super) const fn new(driver: SonyDriver<T>) -> Self {
        Self {
            driver,
            ready: false,
            imaging_dirty: false,
        }
    }

    pub(super) fn into_ptp_session(self) -> T {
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
        let bytes = self.driver.next_live_view_arc().await?;
        Ok(jpeg_payload_from_bytes(bytes))
    }

    async fn capture_still(&mut self) -> Result<StillObject, CameraError> {
        let image = self.driver.capture_still().await?;
        Ok(StillObject {
            object_format: image.info.object_format,
            data: image.data,
        })
    }

    async fn poll_events(&mut self) -> Result<bool, CameraError> {
        let (events, changed) = self.driver.pump_events_and_refresh().await?;
        self.imaging_dirty = false;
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

    fn imaging_options(
        &mut self,
    ) -> impl Future<Output = Result<Result<ImagingOptions, ImagingError>, CameraError>> + Send
    {
        if self.imaging_dirty {
            return std::future::ready(Ok(Err(imaging_state_unavailable())));
        }
        std::future::ready(Ok(sony_imaging_options(
            &self.driver.capabilities(),
            self.driver.properties(),
        )
        .ok_or(ImagingError::UnsupportedSetting {
            field: "ImagingOptions",
        })))
    }

    fn imaging_settings(
        &mut self,
    ) -> impl Future<Output = Result<Result<ImagingSettings, ImagingError>, CameraError>> + Send
    {
        if self.imaging_dirty {
            return std::future::ready(Ok(Err(imaging_state_unavailable())));
        }
        if sony_imaging_options(&self.driver.capabilities(), self.driver.properties()).is_none() {
            return std::future::ready(Ok(Err(ImagingError::UnsupportedSetting {
                field: "ImagingSettings",
            })));
        }
        std::future::ready(Ok(Ok(sony_imaging_settings(self.driver.properties()))))
    }

    async fn set_imaging_settings(
        &mut self, settings: &ImagingSettings, _force_persistence: bool,
    ) -> Result<Result<(), ImagingError>, CameraError> {
        if self.imaging_dirty {
            return Ok(Err(imaging_state_unavailable()));
        }
        let writes = match sony_imaging_writes(
            &self.driver.capabilities(),
            self.driver.properties(),
            settings,
        ) {
            Ok(writes) => writes,
            Err(err) => return Ok(Err(err)),
        };
        for (code, value) in &writes {
            self.imaging_dirty = true;
            if let Err(err) = self.driver.set_property(*code, value).await {
                let imaging_err = classify_sony_imaging_error(err)?;
                match self.driver.refresh_properties().await {
                    Ok(_) => self.imaging_dirty = false,
                    Err(refresh_err) => {
                        let _ = classify_sony_imaging_error(refresh_err)?;
                    }
                }
                return Ok(Err(imaging_err));
            }
        }
        if !writes.is_empty() {
            if let Err(err) = self.driver.refresh_properties().await {
                let imaging_err = classify_sony_imaging_error(err)?;
                return Ok(Err(imaging_err));
            }
            self.imaging_dirty = false;
        }
        Ok(Ok(()))
    }

    fn imaging_status(
        &mut self,
    ) -> impl Future<Output = Result<Result<ImagingStatus, ImagingError>, CameraError>> + Send {
        if self.imaging_dirty {
            return std::future::ready(Ok(Err(imaging_state_unavailable())));
        }
        if sony_imaging_options(&self.driver.capabilities(), self.driver.properties()).is_none() {
            return std::future::ready(Ok(Err(ImagingError::UnsupportedSetting {
                field: "Status",
            })));
        }
        std::future::ready(Ok(Ok(sony_imaging_status(self.driver.properties()))))
    }
}

fn imaging_state_unavailable() -> ImagingError {
    ImagingError::Controller("camera imaging state unavailable".to_owned())
}

fn classify_sony_imaging_error(err: SonyError) -> Result<ImagingError, CameraError> {
    match err {
        SonyError::UnknownProperty(_) | SonyError::NotWritable(_) => {
            Ok(ImagingError::UnsupportedSetting {
                field: "ImagingSettings",
            })
        }
        SonyError::Session(SessionError::Response { code, params })
            if matches!(
                code,
                crate::ptp::session::code::SESSION_NOT_OPEN
                    | crate::ptp::session::code::INVALID_TRANSACTION_ID
            ) =>
        {
            Err(CameraError::from(SonyError::Session(
                SessionError::Response { code, params },
            )))
        }
        SonyError::Session(SessionError::Response { code, .. }) => Ok(ImagingError::Controller(
            format!("camera refused property write (0x{code:04x})"),
        )),
        other => Err(CameraError::from(other)),
    }
}

/// Open `ptp` and run the Sony SDIO handshake, closing `ptp` best-effort if the handshake fails.
pub(crate) async fn open_sony_ptp<S: PtpSession>(
    mut ptp: S, sony: SonyConfig,
) -> Result<SonySession<S>, (S, CameraError)> {
    if let Err(err) = ptp.open().await {
        return Err((ptp, CameraError::from(SonyError::from(err))));
    }
    match Box::pin(SonyDriver::connect(ptp, sony)).await {
        Ok(driver) => Ok(SonySession::new(driver)),
        Err((mut ptp, err)) => {
            let _ = ptp.close().await;
            Err((ptp, CameraError::from(err)))
        }
    }
}

/// Close a Sony [`PtpSession`] and recover ownership of `ptp`.
pub(crate) async fn close_sony_ptp<S: PtpSession>(mut ptp: S) -> (S, Result<(), CameraError>) {
    let closed = ptp
        .close()
        .await
        .map_err(|err| CameraError::from(SonyError::from(err)));
    (ptp, closed)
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
        let ptp = self.factory.session(camera, self.session.clone(), clock);
        let (ptp, outcome) = match Box::pin(open_sony_ptp(ptp, self.sony.clone())).await {
            Ok(mut session) => {
                let result = body.run(&mut session).await;
                let (ptp, closed) = close_sony_ptp(session.into_ptp_session()).await;
                let outcome = match result {
                    Ok(value) => closed.map(|()| value),
                    Err(err) => Err(err),
                };
                (ptp, outcome)
            }
            Err((ptp, err)) => (ptp, Err(err)),
        };
        (self.factory.recover(ptp), outcome)
    }

    fn release(&mut self, camera: Self::Camera) -> impl Future<Output = ()> + Send {
        self.factory.release(camera);
        std::future::ready(())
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
    use std::sync::Arc;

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
            session.wait_ready().await.unwrap();
            let caps = session.control_capabilities();
            assert_eq!(caps.ptz, None);
            assert_eq!(caps.imaging.is_some(), self.expect_supported);
            if !self.expect_supported {
                assert!(session.imaging_options().await.unwrap().is_err());
                assert!(session.imaging_settings().await.unwrap().is_err());
                assert!(session.imaging_status().await.unwrap().is_err());
                let def = ImagingSettings::default();
                let res = session.set_imaging_settings(&def, false).await.unwrap();
                assert!(res.is_err());
                return Ok(());
            }

            let opts = caps.imaging.unwrap();
            assert_eq!(opts.exposure_time_us.is_some(), self.writable_exposure_time);
            if !self.writable_exposure_time {
                let write = ImagingSettings {
                    exposure_time_us: Some(5_000.0),
                    ..ImagingSettings::default()
                };
                assert_eq!(
                    session.set_imaging_settings(&write, false).await.unwrap(),
                    Err(ImagingError::UnsupportedSetting {
                        field: "exposure_time_us",
                    })
                );
                return Ok(());
            }

            session.imaging_dirty = true;
            let dirty = imaging_state_unavailable();
            assert_eq!(session.imaging_options().await.unwrap(), Err(dirty.clone()));
            assert_eq!(session.imaging_settings().await.unwrap(), Err(dirty));
            session.poll_events().await.unwrap();
            assert!(!session.imaging_dirty);
            assert!(session.imaging_options().await.unwrap().is_ok());
            let initial = session.imaging_settings().await.unwrap().unwrap();
            assert_eq!(initial.exposure_mode, Some(ExposureMode::Auto));
            assert_eq!(initial.exposure_time_us, Some(10_000.0));
            assert_eq!(initial.focus_mode, Some(FocusMode::Auto));
            assert_eq!(initial.white_balance_mode, Some(WhiteBalanceMode::Auto));
            assert_eq!(initial.contrast, Some(50.0));
            let status = session.imaging_status().await.unwrap().unwrap();
            assert_eq!(status.focus_move_status, FocusMoveStatus::Idle);

            // Empty write skips refresh cleanly.
            let empty = ImagingSettings::default();
            session
                .set_imaging_settings(&empty, false)
                .await
                .unwrap()
                .unwrap();

            // Non-empty write updates Sony properties and refreshes table.
            let update = ImagingSettings {
                exposure_mode: Some(ExposureMode::Manual),
                exposure_time_us: Some(5_000.0),
                focus_mode: Some(FocusMode::Manual),
                white_balance_mode: Some(WhiteBalanceMode::Manual),
                contrast: Some(100.0),
                ..ImagingSettings::default()
            };
            session
                .set_imaging_settings(&update, true)
                .await
                .unwrap()
                .unwrap();

            let updated = session.imaging_settings().await.unwrap().unwrap();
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
        source_no_img.release(cam).await;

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
            source.release(cam).await;
        }
    }

    #[derive(Debug)]
    struct RefuseWriteAndRefresh {
        inner: Box<dyn crate::transport::sim::Responder>,
        refused_write: bool,
        refuse_refresh: Arc<std::sync::atomic::AtomicBool>,
        refuse_next_refresh: bool,
    }

    impl crate::transport::sim::Responder for RefuseWriteAndRefresh {
        fn command(
            &mut self, operation: u16, params: &[u32],
        ) -> Option<crate::transport::sim::Reply> {
            if operation == crate::sony::op::SDIO_GET_ALL_EXT_DEVICE_PROP_INFO
                && self
                    .refuse_refresh
                    .swap(false, std::sync::atomic::Ordering::Relaxed)
            {
                return Some(crate::transport::sim::Reply::with_code(0x2002));
            }
            self.inner.command(operation, params)
        }

        fn data_out(
            &mut self, operation: u16, params: &[u32], payload: &[u8],
        ) -> Option<crate::transport::sim::Reply> {
            if operation == crate::sony::op::SDIO_SET_EXT_DEVICE_PROP_VALUE
                && params.first() == Some(&u32::from(DevicePropCode::EXPOSURE_TIME.0))
                && !self.refused_write
            {
                self.refused_write = true;
                self.refuse_refresh.store(
                    self.refuse_next_refresh,
                    std::sync::atomic::Ordering::Relaxed,
                );
                return Some(crate::transport::sim::Reply::with_code(0x2002));
            }
            self.inner.data_out(operation, params, payload)
        }

        fn session_changed(&mut self, open: bool) {
            self.inner.session_changed(open);
        }

        fn stall(&mut self, operation: u16, params: &[u32]) -> bool {
            self.inner.stall(operation, params)
        }

        fn take_events(&mut self) -> Vec<(u16, Vec<u32>)> {
            self.inner.take_events()
        }
    }

    struct CheckRefusalRecovery;

    impl
        SessionBody<SonySession<crate::ptp::session::Session<crate::transport::sim::SimCamera>>, ()>
        for CheckRefusalRecovery
    {
        async fn run(
            self,
            session: &mut SonySession<
                crate::ptp::session::Session<crate::transport::sim::SimCamera>,
            >,
        ) -> Result<(), CameraError> {
            session.wait_ready().await.unwrap();
            let settings = ImagingSettings {
                exposure_mode: Some(ExposureMode::Manual),
                exposure_time_us: Some(5_000.0),
                ..ImagingSettings::default()
            };
            assert!(
                session
                    .set_imaging_settings(&settings, false)
                    .await
                    .unwrap()
                    .is_err()
            );
            assert_eq!(
                session.imaging_options().await.unwrap(),
                Err(imaging_state_unavailable())
            );
            assert_eq!(
                session.imaging_settings().await.unwrap(),
                Err(imaging_state_unavailable())
            );
            assert_eq!(
                session
                    .set_imaging_settings(&settings, false)
                    .await
                    .unwrap(),
                Err(imaging_state_unavailable())
            );
            session.poll_events().await.unwrap();
            let refreshed = session.imaging_settings().await.unwrap().unwrap();
            assert_eq!(refreshed.exposure_mode, Some(ExposureMode::Manual));
            assert_eq!(refreshed.exposure_time_us, Some(10_000.0));
            session
                .set_imaging_settings(&settings, false)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                session
                    .imaging_settings()
                    .await
                    .unwrap()
                    .unwrap()
                    .exposure_time_us,
                Some(5_000.0)
            );
            Ok(())
        }
    }

    struct CheckWriteRefusalCleanRefresh;

    impl
        SessionBody<SonySession<crate::ptp::session::Session<crate::transport::sim::SimCamera>>, ()>
        for CheckWriteRefusalCleanRefresh
    {
        async fn run(
            self,
            session: &mut SonySession<
                crate::ptp::session::Session<crate::transport::sim::SimCamera>,
            >,
        ) -> Result<(), CameraError> {
            session.wait_ready().await.unwrap();
            let settings = ImagingSettings {
                exposure_mode: Some(ExposureMode::Manual),
                exposure_time_us: Some(5_000.0),
                ..ImagingSettings::default()
            };
            assert!(
                session
                    .set_imaging_settings(&settings, false)
                    .await
                    .unwrap()
                    .is_err()
            );
            assert!(session.imaging_settings().await.unwrap().is_ok());
            Ok(())
        }
    }

    struct CheckPostWriteRefreshRefusal {
        arm_refresh: Arc<std::sync::atomic::AtomicBool>,
    }

    impl
        SessionBody<SonySession<crate::ptp::session::Session<crate::transport::sim::SimCamera>>, ()>
        for CheckPostWriteRefreshRefusal
    {
        async fn run(
            self,
            session: &mut SonySession<
                crate::ptp::session::Session<crate::transport::sim::SimCamera>,
            >,
        ) -> Result<(), CameraError> {
            session.wait_ready().await.unwrap();
            self.arm_refresh
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let contrast = ImagingSettings {
                contrast: Some(100.0),
                ..ImagingSettings::default()
            };
            assert_eq!(
                session
                    .set_imaging_settings(&contrast, false)
                    .await
                    .unwrap(),
                Err(ImagingError::Controller(
                    "camera refused property write (0x2002)".to_owned()
                ))
            );
            assert_eq!(
                session.imaging_settings().await.unwrap(),
                Err(imaging_state_unavailable())
            );
            session.poll_events().await.unwrap();
            assert_eq!(
                session.imaging_settings().await.unwrap().unwrap().contrast,
                Some(100.0)
            );
            Ok(())
        }
    }

    #[tokio::test]
    async fn imaging_refusal_and_failed_refresh_recover_on_telemetry() {
        let camera = sony_camera_with_imaging(SonySimConfig {
            warmup_reads: 0,
            ..SonySimConfig::default()
        })
        .wrap_responder(|inner| {
            Box::new(RefuseWriteAndRefresh {
                inner,
                refused_write: false,
                refuse_refresh: Arc::default(),
                refuse_next_refresh: true,
            })
        });
        let mut source = SonySource::new(Factory::new(vec![camera]));
        let camera = source.connect().await.unwrap().unwrap();
        let (camera, result) = source
            .run_session(camera, Instant::now, CheckRefusalRecovery)
            .await;
        result.unwrap();
        source.release(camera).await;

        let clean_camera = sony_camera_with_imaging(SonySimConfig {
            warmup_reads: 0,
            ..SonySimConfig::default()
        })
        .wrap_responder(|inner| {
            Box::new(RefuseWriteAndRefresh {
                inner,
                refused_write: false,
                refuse_refresh: Arc::default(),
                refuse_next_refresh: false,
            })
        });
        let mut source = SonySource::new(Factory::new(vec![clean_camera]));
        let clean_camera = source.connect().await.unwrap().unwrap();
        let (clean_camera, result) = source
            .run_session(clean_camera, Instant::now, CheckWriteRefusalCleanRefresh)
            .await;
        result.unwrap();
        source.release(clean_camera).await;

        let arm_refresh = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let post_write_refusal_camera = sony_camera_with_imaging(SonySimConfig {
            warmup_reads: 0,
            ..SonySimConfig::default()
        })
        .wrap_responder(|inner| {
            Box::new(RefuseWriteAndRefresh {
                inner,
                refused_write: false,
                refuse_refresh: Arc::clone(&arm_refresh),
                refuse_next_refresh: false,
            })
        });
        let mut source = SonySource::new(Factory::new(vec![post_write_refusal_camera]));
        let cam = source.connect().await.unwrap().unwrap();
        let (cam, result) = source
            .run_session(
                cam,
                Instant::now,
                CheckPostWriteRefreshRefusal { arm_refresh },
            )
            .await;
        result.unwrap();
        source.release(cam).await;
    }

    struct WaitReadyOnly;

    impl
        SessionBody<SonySession<crate::ptp::session::Session<crate::transport::sim::SimCamera>>, ()>
        for WaitReadyOnly
    {
        async fn run(
            self,
            session: &mut SonySession<
                crate::ptp::session::Session<crate::transport::sim::SimCamera>,
            >,
        ) -> Result<(), CameraError> {
            session.wait_ready().await
        }
    }

    struct CheckWriteFailure {
        settings: ImagingSettings,
        checked: Arc<std::sync::atomic::AtomicBool>,
    }

    impl
        SessionBody<SonySession<crate::ptp::session::Session<crate::transport::sim::SimCamera>>, ()>
        for CheckWriteFailure
    {
        async fn run(
            self,
            session: &mut SonySession<
                crate::ptp::session::Session<crate::transport::sim::SimCamera>,
            >,
        ) -> Result<(), CameraError> {
            session.wait_ready().await.unwrap();
            let err = session
                .set_imaging_settings(&self.settings, false)
                .await
                .unwrap_err();
            assert_eq!(
                session.imaging_options().await.unwrap(),
                Err(imaging_state_unavailable())
            );
            assert_eq!(
                session.imaging_settings().await.unwrap(),
                Err(imaging_state_unavailable())
            );
            assert_eq!(
                session.imaging_status().await.unwrap(),
                Err(imaging_state_unavailable())
            );
            assert_eq!(
                session
                    .set_imaging_settings(&self.settings, false)
                    .await
                    .unwrap(),
                Err(imaging_state_unavailable())
            );
            self.checked
                .store(true, std::sync::atomic::Ordering::Relaxed);
            Err(err)
        }
    }

    async fn baseline_wait_ready_transfers() -> usize {
        let baseline = sony_camera_with_imaging(SonySimConfig {
            warmup_reads: 0,
            ..SonySimConfig::default()
        });
        let mut baseline_source = SonySource::new(Factory::new(vec![baseline]));
        let baseline_cam = baseline_source.connect().await.unwrap().unwrap();
        let (baseline_cam, baseline_res) = baseline_source
            .run_session(baseline_cam, Instant::now, WaitReadyOnly)
            .await;
        baseline_res.unwrap();
        let transfers = baseline_cam.bulk_out_transfers().len().saturating_sub(1);
        baseline_source.release(baseline_cam).await;
        transfers
    }

    #[tokio::test]
    async fn sony_session_maps_set_and_refresh_transport_failures() {
        use std::sync::atomic::{AtomicBool, Ordering};

        use crate::transport::{Endpoint, TransportError, sim::Fault};

        let wait_ready_transfers = baseline_wait_ready_transfers().await;

        // Fail on the second `set_property` transaction; fatal `SonyError` aborts without refresh.
        let mut cam_write_fail = sony_camera_with_imaging(SonySimConfig {
            warmup_reads: 0,
            ..SonySimConfig::default()
        });
        // First `set_property` sends 2 BulkOut transfers; `+ 2` disconnects on the second `set_property`.
        cam_write_fail.inject(
            Endpoint::BulkOut,
            wait_ready_transfers + 2,
            Fault::Disconnect,
        );
        let write_checked = Arc::new(AtomicBool::new(false));
        let mut source = SonySource::new(Factory::new(vec![cam_write_fail]));
        let cam = source.connect().await.unwrap().unwrap();
        let (cam, res) = source
            .run_session(
                cam,
                Instant::now,
                CheckWriteFailure {
                    settings: ImagingSettings {
                        exposure_mode: Some(ExposureMode::Manual),
                        exposure_time_us: Some(5_000.0),
                        ..ImagingSettings::default()
                    },
                    checked: Arc::clone(&write_checked),
                },
            )
            .await;
        assert!(write_checked.load(Ordering::Relaxed));
        assert!(matches!(
            res,
            Err(CameraError::Sony(SonyError::Session(
                SessionError::Transport(TransportError::Disconnected)
            )))
        ));
        assert_eq!(cam.bulk_out_transfers().len(), wait_ready_transfers + 2);
        source.release(cam).await;

        // Fail during `refresh_properties` after the single `set_property` succeeds.
        let mut cam_refresh_fail = sony_camera_with_imaging(SonySimConfig {
            warmup_reads: 0,
            ..SonySimConfig::default()
        });
        // Single `set_property` consumes 2 BulkOut transfers, so `+ 2` disconnects during `refresh_properties`.
        cam_refresh_fail.inject(
            Endpoint::BulkOut,
            wait_ready_transfers + 2,
            Fault::Disconnect,
        );
        let refresh_checked = Arc::new(AtomicBool::new(false));
        let mut source = SonySource::new(Factory::new(vec![cam_refresh_fail]));
        let cam = source.connect().await.unwrap().unwrap();
        let (cam, res) = source
            .run_session(
                cam,
                Instant::now,
                CheckWriteFailure {
                    settings: ImagingSettings {
                        contrast: Some(100.0),
                        ..ImagingSettings::default()
                    },
                    checked: Arc::clone(&refresh_checked),
                },
            )
            .await;
        assert!(refresh_checked.load(Ordering::Relaxed));
        assert!(matches!(
            res,
            Err(CameraError::Sony(SonyError::Session(
                SessionError::Transport(TransportError::Disconnected)
            )))
        ));
        assert_eq!(cam.bulk_out_transfers().len(), wait_ready_transfers + 2);
        source.release(cam).await;
    }

    #[tokio::test]
    async fn write_refusal_then_fatal_refresh_propagates_camera_error() {
        use std::sync::atomic::{AtomicBool, Ordering};

        use crate::transport::{Endpoint, TransportError, sim::Fault};

        let wait_ready_transfers = baseline_wait_ready_transfers().await;
        let mut cam = sony_camera_with_imaging(SonySimConfig {
            warmup_reads: 0,
            ..SonySimConfig::default()
        })
        .wrap_responder(|inner| {
            Box::new(RefuseWriteAndRefresh {
                inner,
                refused_write: false,
                refuse_refresh: Arc::default(),
                refuse_next_refresh: false,
            })
        });
        // Single refused `set_property` sends 2 BulkOut transfers; `+ 2` disconnects recovery refresh.
        cam.inject(
            Endpoint::BulkOut,
            wait_ready_transfers + 2,
            Fault::Disconnect,
        );
        let checked = Arc::new(AtomicBool::new(false));
        let mut source = SonySource::new(Factory::new(vec![cam]));
        let cam = source.connect().await.unwrap().unwrap();
        let (cam, res) = source
            .run_session(
                cam,
                Instant::now,
                CheckWriteFailure {
                    settings: ImagingSettings {
                        exposure_time_us: Some(5_000.0),
                        ..ImagingSettings::default()
                    },
                    checked: Arc::clone(&checked),
                },
            )
            .await;
        assert!(checked.load(Ordering::Relaxed));
        assert!(matches!(
            res,
            Err(CameraError::Sony(SonyError::Session(
                SessionError::Transport(TransportError::Disconnected)
            )))
        ));
        assert_eq!(cam.bulk_out_transfers().len(), wait_ready_transfers + 2);
        source.release(cam).await;
    }

    #[test]
    fn maps_sony_imaging_errors_without_exposing_session_secrets() {
        assert_eq!(
            classify_sony_imaging_error(SonyError::UnknownProperty(DevicePropCode(0x500D)))
                .unwrap(),
            ImagingError::UnsupportedSetting {
                field: "ImagingSettings"
            }
        );
        assert_eq!(
            classify_sony_imaging_error(SonyError::NotWritable(DevicePropCode(0x500D))).unwrap(),
            ImagingError::UnsupportedSetting {
                field: "ImagingSettings"
            }
        );
        assert_eq!(
            classify_sony_imaging_error(SonyError::Session(SessionError::Response {
                code: 0x201C,
                params: Vec::new(),
            }))
            .unwrap(),
            ImagingError::Controller("camera refused property write (0x201c)".to_owned())
        );
        for fatal_code in [
            crate::ptp::session::code::SESSION_NOT_OPEN,
            crate::ptp::session::code::INVALID_TRANSACTION_ID,
        ] {
            assert!(matches!(
                classify_sony_imaging_error(SonyError::Session(SessionError::Response {
                    code: fatal_code,
                    params: Vec::new(),
                })),
                Err(CameraError::Sony(SonyError::Session(
                    SessionError::Response { code, .. }
                ))) if code == fatal_code
            ));
        }
        assert!(matches!(
            classify_sony_imaging_error(SonyError::Codec(CodecError::Truncated {
                needed: 2,
                available: 0,
            })),
            Err(CameraError::Sony(SonyError::Codec(CodecError::Truncated {
                needed: 2,
                available: 0,
            })))
        ));
    }

    #[derive(Debug)]
    struct RespondCodeOnSetProp {
        inner: Box<dyn crate::transport::sim::Responder>,
        code: u16,
    }

    impl crate::transport::sim::Responder for RespondCodeOnSetProp {
        fn command(
            &mut self, operation: u16, params: &[u32],
        ) -> Option<crate::transport::sim::Reply> {
            self.inner.command(operation, params)
        }

        fn data_out(
            &mut self, operation: u16, params: &[u32], payload: &[u8],
        ) -> Option<crate::transport::sim::Reply> {
            if operation == crate::sony::op::SDIO_SET_EXT_DEVICE_PROP_VALUE
                && params.first() == Some(&u32::from(DevicePropCode::CONTRAST.0))
            {
                return Some(crate::transport::sim::Reply::with_code(self.code));
            }
            self.inner.data_out(operation, params, payload)
        }

        fn session_changed(&mut self, open: bool) {
            self.inner.session_changed(open);
        }

        fn stall(&mut self, operation: u16, params: &[u32]) -> bool {
            self.inner.stall(operation, params)
        }

        fn take_events(&mut self) -> Vec<(u16, Vec<u32>)> {
            self.inner.take_events()
        }
    }

    #[tokio::test]
    async fn session_not_open_and_invalid_txn_id_on_imaging_write_terminate_session() {
        for expected_code in [
            crate::ptp::session::code::SESSION_NOT_OPEN,
            crate::ptp::session::code::INVALID_TRANSACTION_ID,
        ] {
            let cam = sony_camera_with_imaging(SonySimConfig {
                warmup_reads: 0,
                ..SonySimConfig::default()
            })
            .wrap_responder(move |inner| {
                Box::new(RespondCodeOnSetProp {
                    inner,
                    code: expected_code,
                })
            });
            let checked = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut source = SonySource::new(Factory::new(vec![cam]));
            let cam = source.connect().await.unwrap().unwrap();
            let (cam, res) = source
                .run_session(
                    cam,
                    Instant::now,
                    CheckWriteFailure {
                        settings: ImagingSettings {
                            contrast: Some(100.0),
                            ..ImagingSettings::default()
                        },
                        checked: Arc::clone(&checked),
                    },
                )
                .await;
            assert!(checked.load(std::sync::atomic::Ordering::Relaxed));
            assert!(matches!(
                res,
                Err(CameraError::Sony(SonyError::Session(
                    SessionError::Response { code, .. }
                ))) if code == expected_code
            ));
            source.release(cam).await;
        }
    }

    #[derive(Debug)]
    struct CountingRefreshResponder {
        inner: Box<dyn crate::transport::sim::Responder>,
        refreshes: Arc<std::sync::atomic::AtomicUsize>,
        fail_next_refresh: Arc<std::sync::atomic::AtomicBool>,
    }

    impl crate::transport::sim::Responder for CountingRefreshResponder {
        fn command(
            &mut self, operation: u16, params: &[u32],
        ) -> Option<crate::transport::sim::Reply> {
            if operation == crate::sony::op::SDIO_GET_ALL_EXT_DEVICE_PROP_INFO {
                self.refreshes
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if self
                    .fail_next_refresh
                    .swap(false, std::sync::atomic::Ordering::Relaxed)
                {
                    return Some(crate::transport::sim::Reply::with_code(
                        crate::ptp::ResponseCode::GENERAL_ERROR.code(),
                    ));
                }
            }
            self.inner.command(operation, params)
        }

        fn data_out(
            &mut self, operation: u16, params: &[u32], payload: &[u8],
        ) -> Option<crate::transport::sim::Reply> {
            self.inner.data_out(operation, params, payload)
        }

        fn session_changed(&mut self, open: bool) {
            self.inner.session_changed(open);
        }

        fn stall(&mut self, operation: u16, params: &[u32]) -> bool {
            self.inner.stall(operation, params)
        }

        fn take_events(&mut self) -> Vec<(u16, Vec<u32>)> {
            self.inner.take_events()
        }
    }

    struct CheckSingleRefreshTelemetry {
        refreshes: Arc<std::sync::atomic::AtomicUsize>,
        fail_next_refresh: Arc<std::sync::atomic::AtomicBool>,
    }

    impl
        SessionBody<SonySession<crate::ptp::session::Session<crate::transport::sim::SimCamera>>, ()>
        for CheckSingleRefreshTelemetry
    {
        async fn run(
            self,
            session: &mut SonySession<
                crate::ptp::session::Session<crate::transport::sim::SimCamera>,
            >,
        ) -> Result<(), CameraError> {
            use std::sync::atomic::Ordering;

            session.wait_ready().await.unwrap();

            // Handshake queued `PropertyChanged(PRIORITY_MODE)`: `poll_events` must issue
            // exactly one `SDIO_GET_ALL_EXT_DEVICE_PROP_INFO` refresh (not two).
            session.imaging_dirty = true;
            let before = self.refreshes.load(Ordering::Relaxed);
            assert!(session.poll_events().await.unwrap());
            assert!(!session.imaging_dirty);
            assert_eq!(self.refreshes.load(Ordering::Relaxed), before + 1);

            // With no queued interrupt event, `poll_events` performs one refresh.
            session.imaging_dirty = true;
            let before = self.refreshes.load(Ordering::Relaxed);
            assert!(!session.poll_events().await.unwrap());
            assert!(!session.imaging_dirty);
            assert_eq!(self.refreshes.load(Ordering::Relaxed), before + 1);

            // Refresh failure on the idle-event path surfaces through `poll_events`.
            self.fail_next_refresh.store(true, Ordering::Relaxed);
            assert!(session.poll_events().await.is_err());
            Ok(())
        }
    }

    struct PollEventsOnly;

    impl
        SessionBody<
            SonySession<crate::ptp::session::Session<crate::transport::sim::SimCamera>>,
            bool,
        > for PollEventsOnly
    {
        async fn run(
            self,
            session: &mut SonySession<
                crate::ptp::session::Session<crate::transport::sim::SimCamera>,
            >,
        ) -> Result<bool, CameraError> {
            session.poll_events().await
        }
    }

    #[tokio::test]
    async fn sony_poll_events_issues_single_property_refresh_with_or_without_event() {
        use std::sync::atomic::{AtomicBool, AtomicUsize};

        use crate::transport::{Endpoint, TransportError, sim::Fault};

        let refreshes = Arc::new(AtomicUsize::new(0));
        let fail_next_refresh = Arc::new(AtomicBool::new(false));
        let cam = sony_camera_with_imaging(SonySimConfig {
            warmup_reads: 0,
            ..SonySimConfig::default()
        })
        .wrap_responder({
            let refreshes = Arc::clone(&refreshes);
            let fail_next_refresh = Arc::clone(&fail_next_refresh);
            move |inner| {
                Box::new(CountingRefreshResponder {
                    inner,
                    refreshes,
                    fail_next_refresh,
                })
            }
        });
        let mut source = SonySource::new(Factory::new(vec![cam]));
        let cam = source.connect().await.unwrap().unwrap();
        let (cam, res) = source
            .run_session(
                cam,
                Instant::now,
                CheckSingleRefreshTelemetry {
                    refreshes,
                    fail_next_refresh,
                },
            )
            .await;
        res.unwrap();
        source.release(cam).await;

        let mut interrupt_fail = sony_camera_with_imaging(SonySimConfig {
            warmup_reads: 0,
            ..SonySimConfig::default()
        });
        interrupt_fail.inject(Endpoint::InterruptIn, 0, Fault::Disconnect);
        let mut source = SonySource::new(Factory::new(vec![interrupt_fail]));
        let cam = source.connect().await.unwrap().unwrap();
        let (cam, res) = source.run_session(cam, Instant::now, PollEventsOnly).await;
        assert!(matches!(
            res,
            Err(CameraError::Sony(SonyError::Session(
                SessionError::Transport(TransportError::Disconnected)
            )))
        ));
        source.release(cam).await;
    }
}
