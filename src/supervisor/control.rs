//! Runtime [`CameraControl`] adapter bridging ONVIF `PTZService` and `ImagingService`
//! requests to the single-owner [`Supervisor`](super::Supervisor) camera session.
//!
//! References:
//! - `docs/architecture.md`, Sony driver and streams contracts
//! - [ONVIF PTZ Service Specification](https://www.onvif.org/specs/srv/ptz/ONVIF-PTZ-Service-Spec.pdf)
//! - [ONVIF Imaging Service Specification](https://www.onvif.org/specs/srv/img/ONVIF-Imaging-Service-Spec.pdf)

use std::fmt;
use std::sync::{PoisonError, RwLock, mpsc as blocking};
use std::time::Duration;

use super::actor::Control;
use super::source::{CameraSession, ControlCapabilities};
use crate::onvif::imaging::{
    DEFAULT_VIDEO_SOURCE_TOKEN, ImagingController, ImagingError, ImagingOptions, ImagingSettings,
    ImagingStatus,
};
use crate::onvif::ptz::{
    PtzAxes, PtzCapabilities, PtzController, PtzError, PtzMoveModes, PtzPosition, PtzPreset,
    PtzSpeed, PtzStatus, PtzTranslation, PtzVelocity,
};
use crate::onvif::xml::{is_valid_label, is_valid_token};

/// Reply budget for control requests dispatched from blocking ONVIF HTTP workers to the actor.
const CONTROL_BUDGET: Duration = Duration::from_secs(10);

pub(super) enum ControlOp {
    ImagingSettings(blocking::SyncSender<Result<ImagingSettings, ImagingError>>),
    SetImagingSettings {
        settings: ImagingSettings,
        force_persistence: bool,
        reply: blocking::SyncSender<Result<(), ImagingError>>,
    },
    ImagingStatus(blocking::SyncSender<Result<ImagingStatus, ImagingError>>),
    PtzStatus(blocking::SyncSender<Result<PtzStatus, PtzError>>),
    PtzAbsoluteMove {
        position: PtzPosition,
        speed: Option<PtzSpeed>,
        reply: blocking::SyncSender<Result<(), PtzError>>,
    },
    PtzRelativeMove {
        translation: PtzTranslation,
        speed: Option<PtzSpeed>,
        reply: blocking::SyncSender<Result<(), PtzError>>,
    },
    PtzContinuousMove {
        velocity: PtzVelocity,
        timeout: Option<Duration>,
        reply: blocking::SyncSender<Result<(), PtzError>>,
    },
    PtzStop {
        pan_tilt: bool,
        zoom: bool,
        reply: blocking::SyncSender<Result<(), PtzError>>,
    },
    PtzPresets(blocking::SyncSender<Result<Vec<PtzPreset>, PtzError>>),
    PtzSetPreset {
        name: Option<String>,
        token: Option<String>,
        reply: blocking::SyncSender<Result<String, PtzError>>,
    },
    PtzGotoPreset {
        preset_token: String,
        speed: Option<PtzSpeed>,
        reply: blocking::SyncSender<Result<(), PtzError>>,
    },
}

impl ControlOp {
    pub(super) fn reject(self) {
        match self {
            Self::ImagingSettings(reply) => {
                let _ = reply.send(Err(imaging_unavailable()));
            }
            Self::ImagingStatus(reply) => {
                let _ = reply.send(Err(imaging_unavailable()));
            }
            Self::SetImagingSettings { reply, .. } => {
                let _ = reply.send(Err(imaging_unavailable()));
            }
            Self::PtzStatus(reply) => {
                let _ = reply.send(Err(ptz_unavailable()));
            }
            Self::PtzAbsoluteMove { reply, .. }
            | Self::PtzRelativeMove { reply, .. }
            | Self::PtzContinuousMove { reply, .. }
            | Self::PtzStop { reply, .. }
            | Self::PtzGotoPreset { reply, .. } => {
                let _ = reply.send(Err(ptz_unavailable()));
            }
            Self::PtzPresets(reply) => {
                let _ = reply.send(Err(ptz_unavailable()));
            }
            Self::PtzSetPreset { reply, .. } => {
                let _ = reply.send(Err(ptz_unavailable()));
            }
        }
    }
}

pub(super) async fn handle_control_op<S: CameraSession>(
    session: &mut S, caps: &RwLock<ControlCapabilities>, op: ControlOp,
) {
    match op {
        ControlOp::ImagingSettings(reply) => {
            let _ = reply.send(session.imaging_settings().await);
        }
        ControlOp::SetImagingSettings {
            settings,
            force_persistence,
            reply,
        } => {
            let result = session
                .set_imaging_settings(&settings, force_persistence)
                .await;
            *caps.write().unwrap_or_else(PoisonError::into_inner) = session.control_capabilities();
            let _ = reply.send(result);
        }
        ControlOp::ImagingStatus(reply) => {
            let _ = reply.send(session.imaging_status().await);
        }
        ControlOp::PtzStatus(reply) => {
            let _ = reply.send(session.ptz_status().await);
        }
        ControlOp::PtzAbsoluteMove {
            position,
            speed,
            reply,
        } => {
            let _ = reply.send(session.ptz_absolute_move(position, speed).await);
        }
        ControlOp::PtzRelativeMove {
            translation,
            speed,
            reply,
        } => {
            let _ = reply.send(session.ptz_relative_move(translation, speed).await);
        }
        ControlOp::PtzContinuousMove {
            velocity,
            timeout,
            reply,
        } => {
            let _ = reply.send(session.ptz_continuous_move(velocity, timeout).await);
        }
        ControlOp::PtzStop {
            pan_tilt,
            zoom,
            reply,
        } => {
            let _ = reply.send(session.ptz_stop(pan_tilt, zoom).await);
        }
        ControlOp::PtzPresets(reply) => {
            let _ = reply.send(session.ptz_presets().await);
        }
        ControlOp::PtzSetPreset { name, token, reply } => {
            let _ = reply.send(
                session
                    .ptz_set_preset(name.as_deref(), token.as_deref())
                    .await,
            );
        }
        ControlOp::PtzGotoPreset {
            preset_token,
            speed,
            reply,
        } => {
            let _ = reply.send(session.ptz_goto_preset(&preset_token, speed).await);
        }
    }
}

/// ONVIF [`PtzController`] and [`ImagingController`] backed by a live [`Supervisor`](super::Supervisor)
/// [`Control`] handle.
#[derive(Clone)]
pub struct CameraControl {
    control: Control,
}

impl fmt::Debug for CameraControl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CameraControl")
            .field("ptz_supported", &self.control.ptz_capabilities().is_some())
            .field(
                "imaging_supported",
                &self.control.imaging_options().is_some(),
            )
            .finish_non_exhaustive()
    }
}

impl CameraControl {
    /// Wrap `control` for ONVIF `PTZService` and `ImagingService` dispatch.
    #[must_use]
    pub fn new(control: Control) -> Self {
        Self { control }
    }

    fn dispatch<T, E>(
        &self, unavailable: fn() -> E,
        build: impl FnOnce(blocking::SyncSender<Result<T, E>>) -> ControlOp,
    ) -> Result<T, E> {
        let (tx, rx) = blocking::sync_channel(1);
        self.control
            .try_send_control(build(tx))
            .map_err(|()| unavailable())?;
        rx.recv_timeout(CONTROL_BUDGET).map_err(|_| unavailable())?
    }

    fn check_video_source(&self, token: &str) -> Result<(), ImagingError> {
        if !is_valid_token(token) {
            return Err(ImagingError::InvalidToken);
        }
        if token != DEFAULT_VIDEO_SOURCE_TOKEN {
            return Err(ImagingError::NoSource);
        }
        let _ = self;
        Ok(())
    }

    fn check_profile(&self, profile_token: &str) -> Result<(), PtzError> {
        if !is_valid_token(profile_token) {
            return Err(PtzError::InvalidToken {
                field: "ProfileToken",
            });
        }
        if !self.control.is_profile_allowed(profile_token) {
            return Err(PtzError::NoProfile);
        }
        Ok(())
    }

    fn require_ptz_caps(&self) -> Result<PtzCapabilities, PtzError> {
        self.control.ptz_capabilities().ok_or(PtzError::Unsupported)
    }

    fn validate_speed(speed: Option<PtzSpeed>) -> Result<(), PtzError> {
        if let Some(s) = speed {
            s.validate()?;
        }
        Ok(())
    }
}

const UNAVAILABLE_REASON: &str = "camera unavailable";

fn clamp_norm(value: f32, min: f32, max: f32) -> f32 {
    let clamped = value.clamp(min, max);
    if clamped == 0.0 { 0.0 } else { clamped }
}

fn imaging_unavailable() -> ImagingError {
    ImagingError::Controller(UNAVAILABLE_REASON.to_owned())
}

fn ptz_unavailable() -> PtzError {
    PtzError::Controller(UNAVAILABLE_REASON.to_owned())
}

impl ImagingController for CameraControl {
    fn is_supported(&self) -> bool {
        self.control.imaging_options().is_some()
    }

    fn settings(&self, video_source_token: &str) -> Result<ImagingSettings, ImagingError> {
        self.check_video_source(video_source_token)?;
        let _ = self
            .control
            .imaging_options()
            .ok_or(ImagingError::UnsupportedSetting {
                field: "ImagingSettings",
            })?;
        self.dispatch(imaging_unavailable, ControlOp::ImagingSettings)
    }

    fn set_settings(
        &self, video_source_token: &str, settings: &ImagingSettings, force_persistence: bool,
    ) -> Result<(), ImagingError> {
        self.check_video_source(video_source_token)?;
        let options = self
            .control
            .imaging_options()
            .ok_or(ImagingError::UnsupportedSetting {
                field: "ImagingSettings",
            })?;
        options.validate_settings(settings)?;
        let settings = *settings;
        self.dispatch(imaging_unavailable, |reply| ControlOp::SetImagingSettings {
            settings,
            force_persistence,
            reply,
        })
    }

    fn options(&self, video_source_token: &str) -> Result<ImagingOptions, ImagingError> {
        self.check_video_source(video_source_token)?;
        self.control
            .imaging_options()
            .ok_or(ImagingError::UnsupportedSetting {
                field: "ImagingOptions",
            })
    }

    fn status(&self, video_source_token: &str) -> Result<ImagingStatus, ImagingError> {
        self.check_video_source(video_source_token)?;
        let _ = self
            .control
            .imaging_options()
            .ok_or(ImagingError::UnsupportedSetting { field: "Status" })?;
        self.dispatch(imaging_unavailable, ControlOp::ImagingStatus)
    }
}

impl PtzController for CameraControl {
    fn is_supported(&self) -> bool {
        self.control.ptz_capabilities().is_some()
    }

    fn capabilities(&self) -> PtzCapabilities {
        self.control.ptz_capabilities().unwrap_or(PtzCapabilities {
            axes: PtzAxes {
                pan_tilt: false,
                zoom: false,
            },
            moves: PtzMoveModes {
                absolute: false,
                relative: false,
                continuous: false,
            },
            max_presets: 0,
        })
    }

    fn status(&self, profile_token: &str) -> Result<PtzStatus, PtzError> {
        self.check_profile(profile_token)?;
        let _ = self.require_ptz_caps()?;
        self.dispatch(ptz_unavailable, ControlOp::PtzStatus)
    }

    fn absolute_move(
        &self, profile_token: &str, position: PtzPosition, speed: Option<PtzSpeed>,
    ) -> Result<(), PtzError> {
        self.check_profile(profile_token)?;
        let caps = self.require_ptz_caps()?;
        if !caps.moves.absolute {
            return Err(PtzError::Unsupported);
        }
        position.validate()?;
        Self::validate_speed(speed)?;
        let clamped = PtzPosition {
            pan: clamp_norm(position.pan, -1.0, 1.0),
            tilt: clamp_norm(position.tilt, -1.0, 1.0),
            zoom: clamp_norm(position.zoom, 0.0, 1.0),
        };
        self.dispatch(ptz_unavailable, |reply| ControlOp::PtzAbsoluteMove {
            position: clamped,
            speed,
            reply,
        })
    }

    fn relative_move(
        &self, profile_token: &str, translation: PtzTranslation, speed: Option<PtzSpeed>,
    ) -> Result<(), PtzError> {
        self.check_profile(profile_token)?;
        let caps = self.require_ptz_caps()?;
        if !caps.moves.relative {
            return Err(PtzError::Unsupported);
        }
        translation.validate()?;
        Self::validate_speed(speed)?;
        let clamped = PtzTranslation {
            pan: clamp_norm(translation.pan, -1.0, 1.0),
            tilt: clamp_norm(translation.tilt, -1.0, 1.0),
            zoom: clamp_norm(translation.zoom, -1.0, 1.0),
        };
        self.dispatch(ptz_unavailable, |reply| ControlOp::PtzRelativeMove {
            translation: clamped,
            speed,
            reply,
        })
    }

    fn continuous_move(
        &self, profile_token: &str, velocity: PtzVelocity, timeout: Option<Duration>,
    ) -> Result<(), PtzError> {
        self.check_profile(profile_token)?;
        let caps = self.require_ptz_caps()?;
        if !caps.moves.continuous {
            return Err(PtzError::Unsupported);
        }
        velocity.validate()?;
        let clamped = PtzVelocity {
            pan: clamp_norm(velocity.pan, -1.0, 1.0),
            tilt: clamp_norm(velocity.tilt, -1.0, 1.0),
            zoom: clamp_norm(velocity.zoom, -1.0, 1.0),
        };
        self.dispatch(ptz_unavailable, |reply| ControlOp::PtzContinuousMove {
            velocity: clamped,
            timeout,
            reply,
        })
    }

    fn stop(&self, profile_token: &str, pan_tilt: bool, zoom: bool) -> Result<(), PtzError> {
        self.check_profile(profile_token)?;
        let _ = self.require_ptz_caps()?;
        self.dispatch(ptz_unavailable, |reply| ControlOp::PtzStop {
            pan_tilt,
            zoom,
            reply,
        })
    }

    fn presets(&self, profile_token: &str) -> Result<Vec<PtzPreset>, PtzError> {
        self.check_profile(profile_token)?;
        let caps = self.require_ptz_caps()?;
        if caps.effective_max_presets() == 0 {
            return Err(PtzError::Unsupported);
        }
        self.dispatch(ptz_unavailable, ControlOp::PtzPresets)
    }

    fn set_preset(
        &self, profile_token: &str, name: Option<&str>, token: Option<&str>,
    ) -> Result<String, PtzError> {
        self.check_profile(profile_token)?;
        let caps = self.require_ptz_caps()?;
        if caps.effective_max_presets() == 0 {
            return Err(PtzError::Unsupported);
        }
        if let Some(raw_token) = token
            && !is_valid_token(raw_token)
        {
            return Err(PtzError::InvalidToken {
                field: "PresetToken",
            });
        }
        if let Some(raw_name) = name
            && !is_valid_label(raw_name)
        {
            return Err(PtzError::InvalidPresetName);
        }
        let name = name.map(str::to_owned);
        let token = token.map(str::to_owned);
        self.dispatch(ptz_unavailable, |reply| ControlOp::PtzSetPreset {
            name,
            token,
            reply,
        })
    }

    fn goto_preset(
        &self, profile_token: &str, preset_token: &str, speed: Option<PtzSpeed>,
    ) -> Result<(), PtzError> {
        self.check_profile(profile_token)?;
        let caps = self.require_ptz_caps()?;
        if caps.effective_max_presets() == 0 {
            return Err(PtzError::Unsupported);
        }
        if !is_valid_token(preset_token) {
            return Err(PtzError::InvalidToken {
                field: "PresetToken",
            });
        }
        Self::validate_speed(speed)?;
        let preset_token = preset_token.to_owned();
        self.dispatch(ptz_unavailable, |reply| ControlOp::PtzGotoPreset {
            preset_token,
            speed,
            reply,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;

    use super::*;
    use crate::media::FramePayload;
    use crate::onvif::imaging::{ExposureMode, FocusMoveStatus};
    use crate::onvif::ptz::PtzMoveStatus;
    use crate::supervisor::Supervisor;
    use crate::supervisor::source::{CameraError, ProbeSummary, SourceCapabilities};
    use crate::supervisor::testing::{FakeCamera, FakeSource};

    #[test]
    fn rejects_all_queued_control_ops_and_validates_tokens_and_capabilities() {
        let (_actor, control) =
            Supervisor::from_source(FakeSource::new(Vec::new()), Duration::from_millis(20))
                .unwrap();
        let cam_ctrl = control.camera_control();
        assert!(!ImagingController::is_supported(&cam_ctrl));
        assert!(!PtzController::is_supported(&cam_ctrl));
        assert!(!PtzController::capabilities(&cam_ctrl).axes.pan_tilt);
        assert!(format!("{cam_ctrl:?}").contains("ptz_supported: false"));

        // Validation guards before session dispatch.
        assert_eq!(
            cam_ctrl.settings("bad space"),
            Err(ImagingError::InvalidToken)
        );
        assert_eq!(
            cam_ctrl.settings("other_source"),
            Err(ImagingError::NoSource)
        );
        assert!(cam_ctrl.settings(DEFAULT_VIDEO_SOURCE_TOKEN).is_err());
        assert!(
            cam_ctrl
                .set_settings(
                    DEFAULT_VIDEO_SOURCE_TOKEN,
                    &ImagingSettings::default(),
                    false
                )
                .is_err()
        );
        assert!(cam_ctrl.options(DEFAULT_VIDEO_SOURCE_TOKEN).is_err());
        assert!(ImagingController::status(&cam_ctrl, DEFAULT_VIDEO_SOURCE_TOKEN).is_err());

        assert_eq!(
            PtzController::status(&cam_ctrl, "bad space"),
            Err(PtzError::InvalidToken {
                field: "ProfileToken"
            })
        );
        control.set_allowed_profiles(vec!["main".to_owned()]);
        assert_eq!(
            PtzController::status(&cam_ctrl, "other"),
            Err(PtzError::NoProfile)
        );
        assert_eq!(
            PtzController::status(&cam_ctrl, "main"),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            cam_ctrl.absolute_move("main", PtzPosition::default(), None),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            cam_ctrl.relative_move("main", PtzTranslation::default(), None),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            cam_ctrl.continuous_move("main", PtzVelocity::default(), None),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            cam_ctrl.stop("main", true, true),
            Err(PtzError::Unsupported)
        );
        assert_eq!(cam_ctrl.presets("main"), Err(PtzError::Unsupported));
        assert_eq!(
            cam_ctrl.set_preset("main", None, None),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            cam_ctrl.goto_preset("main", "p1", None),
            Err(PtzError::Unsupported)
        );
    }

    #[test]
    fn rejects_all_queued_control_ops() {
        let (tx_is, rx_is) = blocking::sync_channel(1);
        let (tx_set, rx_set) = blocking::sync_channel(1);
        let (tx_st, rx_st) = blocking::sync_channel(1);
        let (tx_ps, rx_ps) = blocking::sync_channel(1);
        let (tx_am, rx_am) = blocking::sync_channel(1);
        let (tx_rm, rx_rm) = blocking::sync_channel(1);
        let (tx_cm, rx_cm) = blocking::sync_channel(1);
        let (tx_sp, rx_sp) = blocking::sync_channel(1);
        let (tx_pr, rx_pr) = blocking::sync_channel(1);
        let (tx_sp2, rx_sp2) = blocking::sync_channel(1);
        let (tx_gp, rx_gp) = blocking::sync_channel(1);

        let ops = [
            ControlOp::ImagingSettings(tx_is),
            ControlOp::SetImagingSettings {
                settings: ImagingSettings::default(),
                force_persistence: false,
                reply: tx_set,
            },
            ControlOp::ImagingStatus(tx_st),
            ControlOp::PtzStatus(tx_ps),
            ControlOp::PtzAbsoluteMove {
                position: PtzPosition::default(),
                speed: None,
                reply: tx_am,
            },
            ControlOp::PtzRelativeMove {
                translation: PtzTranslation::default(),
                speed: None,
                reply: tx_rm,
            },
            ControlOp::PtzContinuousMove {
                velocity: PtzVelocity::default(),
                timeout: None,
                reply: tx_cm,
            },
            ControlOp::PtzStop {
                pan_tilt: true,
                zoom: true,
                reply: tx_sp,
            },
            ControlOp::PtzPresets(tx_pr),
            ControlOp::PtzSetPreset {
                name: None,
                token: None,
                reply: tx_sp2,
            },
            ControlOp::PtzGotoPreset {
                preset_token: "p1".to_owned(),
                speed: None,
                reply: tx_gp,
            },
        ];
        for op in ops {
            op.reject();
        }
        assert!(rx_is.recv().unwrap().is_err());
        assert!(rx_set.recv().unwrap().is_err());
        assert!(rx_st.recv().unwrap().is_err());
        assert!(rx_ps.recv().unwrap().is_err());
        assert!(rx_am.recv().unwrap().is_err());
        assert!(rx_rm.recv().unwrap().is_err());
        assert!(rx_cm.recv().unwrap().is_err());
        assert!(rx_sp.recv().unwrap().is_err());
        assert!(rx_pr.recv().unwrap().is_err());
        assert!(rx_sp2.recv().unwrap().is_err());
        assert!(rx_gp.recv().unwrap().is_err());

        // Also exercise clamp_norm zero normalization.
        assert_eq!(clamp_norm(-0.0, -1.0, 1.0).to_bits(), 0.0_f32.to_bits());
        assert_eq!(clamp_norm(0.5, -1.0, 1.0), 0.5);
        drop(FakeCamera::new(Vec::new()));
    }

    struct MockControlSession(Option<FramePayload>);

    impl CameraSession for MockControlSession {
        fn capabilities(&self) -> SourceCapabilities {
            SourceCapabilities {
                live_view: true,
                still_capture: false,
                telemetry: false,
            }
        }
        fn next_frame(&mut self) -> impl Future<Output = Result<FramePayload, CameraError>> + Send {
            std::future::ready(self.0.clone().ok_or(CameraError::Disconnected))
        }
        fn probe_summary(&self) -> ProbeSummary {
            ProbeSummary {
                protocol_label: "mock",
                capabilities: self.capabilities(),
                battery: None,
                negotiated_format: None,
            }
        }
        fn control_capabilities(&self) -> ControlCapabilities {
            ControlCapabilities {
                ptz: Some(PtzCapabilities::default()),
                imaging: Some(ImagingOptions::default()),
            }
        }
        fn imaging_settings(
            &mut self,
        ) -> impl Future<Output = Result<ImagingSettings, ImagingError>> + Send {
            std::future::ready(Ok(ImagingSettings {
                exposure_mode: Some(ExposureMode::Auto),
                ..ImagingSettings::default()
            }))
        }
        fn set_imaging_settings(
            &mut self, _settings: &ImagingSettings, _force: bool,
        ) -> impl Future<Output = Result<(), ImagingError>> + Send {
            std::future::ready(Ok(()))
        }
        fn imaging_status(
            &mut self,
        ) -> impl Future<Output = Result<ImagingStatus, ImagingError>> + Send {
            std::future::ready(Ok(ImagingStatus {
                focus_position: 0.25,
                focus_move_status: FocusMoveStatus::Idle,
            }))
        }
        fn ptz_status(&mut self) -> impl Future<Output = Result<PtzStatus, PtzError>> + Send {
            std::future::ready(Ok(PtzStatus {
                position: PtzPosition::default(),
                pan_tilt_status: PtzMoveStatus::Idle,
                zoom_status: PtzMoveStatus::Idle,
                utc_time_secs: 42,
            }))
        }
        fn ptz_absolute_move(
            &mut self, _pos: PtzPosition, _speed: Option<PtzSpeed>,
        ) -> impl Future<Output = Result<(), PtzError>> + Send {
            std::future::ready(Ok(()))
        }
        fn ptz_relative_move(
            &mut self, _tr: PtzTranslation, _speed: Option<PtzSpeed>,
        ) -> impl Future<Output = Result<(), PtzError>> + Send {
            std::future::ready(Ok(()))
        }
        fn ptz_continuous_move(
            &mut self, _vel: PtzVelocity, _timeout: Option<Duration>,
        ) -> impl Future<Output = Result<(), PtzError>> + Send {
            std::future::ready(Ok(()))
        }
        fn ptz_stop(
            &mut self, _pt: bool, _z: bool,
        ) -> impl Future<Output = Result<(), PtzError>> + Send {
            std::future::ready(Ok(()))
        }
        fn ptz_presets(&mut self) -> impl Future<Output = Result<Vec<PtzPreset>, PtzError>> + Send {
            std::future::ready(Ok(Vec::new()))
        }
        fn ptz_set_preset(
            &mut self, _name: Option<&str>, _token: Option<&str>,
        ) -> impl Future<Output = Result<String, PtzError>> + Send {
            std::future::ready(Ok("preset_1".to_owned()))
        }
        fn ptz_goto_preset(
            &mut self, _token: &str, _speed: Option<PtzSpeed>,
        ) -> impl Future<Output = Result<(), PtzError>> + Send {
            std::future::ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn handle_control_op_dispatches_imaging_and_ptz_status() {
        let mut session = MockControlSession(None);
        assert!(session.capabilities().live_view);
        assert!(session.next_frame().await.is_err());
        assert_eq!(session.probe_summary().protocol_label, "mock");
        let caps = RwLock::new(ControlCapabilities::default());

        let (tx, rx) = blocking::sync_channel(1);
        handle_control_op(&mut session, &caps, ControlOp::ImagingSettings(tx)).await;
        assert_eq!(
            rx.recv().unwrap().unwrap().exposure_mode,
            Some(ExposureMode::Auto)
        );

        let (tx, rx) = blocking::sync_channel(1);
        handle_control_op(
            &mut session,
            &caps,
            ControlOp::SetImagingSettings {
                settings: ImagingSettings::default(),
                force_persistence: true,
                reply: tx,
            },
        )
        .await;
        rx.recv().unwrap().unwrap();
        assert!(caps.read().unwrap().imaging.is_some());

        let (tx, rx) = blocking::sync_channel(1);
        handle_control_op(&mut session, &caps, ControlOp::ImagingStatus(tx)).await;
        assert_eq!(rx.recv().unwrap().unwrap().focus_position, 0.25);

        let (tx, rx) = blocking::sync_channel(1);
        handle_control_op(&mut session, &caps, ControlOp::PtzStatus(tx)).await;
        assert_eq!(rx.recv().unwrap().unwrap().utc_time_secs, 42);
    }

    #[tokio::test]
    async fn handle_control_op_dispatches_ptz_moves_and_presets() {
        let mut session = MockControlSession(None);
        let caps = RwLock::new(ControlCapabilities::default());

        let (tx, rx) = blocking::sync_channel(1);
        handle_control_op(
            &mut session,
            &caps,
            ControlOp::PtzAbsoluteMove {
                position: PtzPosition::default(),
                speed: None,
                reply: tx,
            },
        )
        .await;
        rx.recv().unwrap().unwrap();

        let (tx, rx) = blocking::sync_channel(1);
        handle_control_op(
            &mut session,
            &caps,
            ControlOp::PtzRelativeMove {
                translation: PtzTranslation::default(),
                speed: None,
                reply: tx,
            },
        )
        .await;
        rx.recv().unwrap().unwrap();

        let (tx, rx) = blocking::sync_channel(1);
        handle_control_op(
            &mut session,
            &caps,
            ControlOp::PtzContinuousMove {
                velocity: PtzVelocity::default(),
                timeout: None,
                reply: tx,
            },
        )
        .await;
        rx.recv().unwrap().unwrap();

        let (tx, rx) = blocking::sync_channel(1);
        handle_control_op(
            &mut session,
            &caps,
            ControlOp::PtzStop {
                pan_tilt: true,
                zoom: false,
                reply: tx,
            },
        )
        .await;
        rx.recv().unwrap().unwrap();

        let (tx, rx) = blocking::sync_channel(1);
        handle_control_op(&mut session, &caps, ControlOp::PtzPresets(tx)).await;
        assert_eq!(rx.recv().unwrap().unwrap(), Vec::<PtzPreset>::new());

        let (tx, rx) = blocking::sync_channel(1);
        handle_control_op(
            &mut session,
            &caps,
            ControlOp::PtzSetPreset {
                name: Some("Home".to_owned()),
                token: None,
                reply: tx,
            },
        )
        .await;
        assert_eq!(rx.recv().unwrap().unwrap(), "preset_1");

        let (tx, rx) = blocking::sync_channel(1);
        handle_control_op(
            &mut session,
            &caps,
            ControlOp::PtzGotoPreset {
                preset_token: "preset_1".to_owned(),
                speed: None,
                reply: tx,
            },
        )
        .await;
        rx.recv().unwrap().unwrap();
    }

    #[test]
    fn validates_speed_both_ok_and_err() {
        assert!(CameraControl::validate_speed(Some(PtzSpeed::default())).is_ok());
        assert!(
            CameraControl::validate_speed(Some(PtzSpeed {
                pan: 2.0,
                tilt: 0.0,
                zoom: 0.0,
            }))
            .is_err()
        );
    }

    struct MockControlSource(bool);

    impl crate::supervisor::source::CameraSource for MockControlSource {
        type Camera = ();
        type Session = MockControlSession;

        fn connect(
            &mut self,
        ) -> impl Future<Output = Result<Option<Self::Camera>, crate::supervisor::OpenError>> + Send
        {
            let ready = self.0;
            self.0 = false;
            std::future::ready(Ok(ready.then_some(())))
        }

        async fn run_session<
            R: Send,
            B: crate::supervisor::source::SessionBody<Self::Session, R>,
        >(
            &mut self, _camera: Self::Camera, _clock: fn() -> std::time::Instant, body: B,
        ) -> (Self::Camera, Result<R, CameraError>) {
            let mut session =
                MockControlSession(Some(crate::supervisor::testing::yuyv_payload(32, 32)));
            let outcome = body.run(&mut session).await;
            ((), outcome)
        }

        fn release(&mut self, _camera: Self::Camera) {}

        fn pause(&self, _delay: Duration) -> impl Future<Output = ()> + Send {
            std::future::ready(())
        }
    }

    #[test]
    fn validates_tokens_before_dispatch() {
        let (_actor, control) =
            Supervisor::from_source(FakeSource::new(Vec::new()), Duration::from_millis(20))
                .unwrap();
        control.set_allowed_profiles(vec!["main".to_owned()]);
        let cam_ctrl = control.camera_control();

        assert_eq!(
            cam_ctrl.set_settings("bad space", &ImagingSettings::default(), false),
            Err(ImagingError::InvalidToken)
        );
        assert_eq!(
            cam_ctrl.options("other_source"),
            Err(ImagingError::NoSource)
        );
        assert_eq!(
            ImagingController::status(&cam_ctrl, "bad space"),
            Err(ImagingError::InvalidToken)
        );

        assert_eq!(
            cam_ctrl.absolute_move("bad space", PtzPosition::default(), None),
            Err(PtzError::InvalidToken {
                field: "ProfileToken"
            })
        );
        assert_eq!(
            cam_ctrl.relative_move("bad space", PtzTranslation::default(), None),
            Err(PtzError::InvalidToken {
                field: "ProfileToken"
            })
        );
        assert_eq!(
            cam_ctrl.continuous_move("bad space", PtzVelocity::default(), None),
            Err(PtzError::InvalidToken {
                field: "ProfileToken"
            })
        );
        assert_eq!(
            cam_ctrl.stop("bad space", true, true),
            Err(PtzError::InvalidToken {
                field: "ProfileToken"
            })
        );
        assert_eq!(
            cam_ctrl.presets("bad space"),
            Err(PtzError::InvalidToken {
                field: "ProfileToken"
            })
        );
        assert_eq!(
            cam_ctrl.set_preset("bad space", None, None),
            Err(PtzError::InvalidToken {
                field: "ProfileToken"
            })
        );
        assert_eq!(
            cam_ctrl.goto_preset("bad space", "p1", None),
            Err(PtzError::InvalidToken {
                field: "ProfileToken"
            })
        );
    }

    #[tokio::test]
    async fn validates_positions_speeds_and_velocities_before_dispatch() {
        use crate::supervisor::source::CameraSource as _;

        let source = MockControlSource(true);
        source.pause(Duration::ZERO).await;
        let (actor, control) = Supervisor::from_source(source, Duration::from_millis(20)).unwrap();
        control.set_allowed_profiles(vec!["main".to_owned()]);
        let cam_ctrl = control.camera_control();

        let work = async {
            assert!(PtzController::is_supported(&cam_ctrl));
            let bad_speed = Some(PtzSpeed {
                pan: f32::NAN,
                tilt: 0.0,
                zoom: 0.0,
            });
            assert!(
                cam_ctrl
                    .absolute_move(
                        "main",
                        PtzPosition {
                            pan: f32::NAN,
                            tilt: 0.0,
                            zoom: 0.0,
                        },
                        None,
                    )
                    .is_err()
            );
            assert!(
                cam_ctrl
                    .absolute_move("main", PtzPosition::default(), bad_speed)
                    .is_err()
            );
            assert!(
                cam_ctrl
                    .relative_move(
                        "main",
                        PtzTranslation {
                            pan: 2.0,
                            tilt: 0.0,
                            zoom: 0.0,
                        },
                        None,
                    )
                    .is_err()
            );
            assert!(
                cam_ctrl
                    .relative_move("main", PtzTranslation::default(), bad_speed)
                    .is_err()
            );
            assert!(
                cam_ctrl
                    .continuous_move(
                        "main",
                        PtzVelocity {
                            pan: 2.0,
                            tilt: 0.0,
                            zoom: 0.0,
                        },
                        None,
                    )
                    .is_err()
            );
            assert!(cam_ctrl.goto_preset("main", "p1", bad_speed).is_err());

            control.shutdown();
        };

        let (_src, ()) = tokio::join!(Box::pin(actor.run()), work);
    }
}
