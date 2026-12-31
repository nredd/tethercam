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
use super::source::{CameraError, CameraSession, ControlCapabilities};
use crate::onvif::imaging::{
    DEFAULT_VIDEO_SOURCE_TOKEN, ImagingController, ImagingError, ImagingOptions, ImagingSettings,
    ImagingStatus, MAX_EXPOSURE_TIME_US, MIN_EXPOSURE_TIME_US,
};
use crate::onvif::ptz::{
    PtzAxes, PtzCapabilities, PtzController, PtzError, PtzMoveModes, PtzPosition, PtzPreset,
    PtzSpeed, PtzStatus, PtzTranslation, PtzVelocity,
};
use crate::onvif::xml::{is_valid_label, is_valid_token};

/// Maximum exposure duration in `100 us` ticks (`10 s`, matching `MAX_EXPOSURE_TIME_US`).
pub(super) const MAX_EXPOSURE_TIME_TICKS: u32 = 100_000;

fn u32_to_f32_bounded(value: u32) -> f32 {
    let hi = u16::try_from(value >> 16).unwrap_or(u16::MAX);
    let lo = u16::try_from(value & 0xFFFF).unwrap_or(u16::MAX);
    f32::from(hi) * 65_536.0 + f32::from(lo)
}

pub(super) fn round_f32_to_u32_bounded(value: f32, max_bound: u32) -> u32 {
    let rounded = value.round();
    if !rounded.is_finite() || rounded <= 0.0 {
        return 0;
    }
    if rounded >= u32_to_f32_bounded(max_bound) {
        return max_bound;
    }
    let mut lo = 0_u32;
    let mut hi = max_bound;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if u32_to_f32_bounded(mid) < rounded {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

pub(super) fn ticks_to_exposure_us(raw_ticks: i128) -> f32 {
    let ticks = raw_ticks.clamp(1, i128::from(MAX_EXPOSURE_TIME_TICKS));
    let us = u32::try_from(ticks.saturating_mul(100)).unwrap_or(u32::MAX);
    u32_to_f32_bounded(us).clamp(MIN_EXPOSURE_TIME_US, MAX_EXPOSURE_TIME_US)
}

/// Reply budget for control requests dispatched from blocking ONVIF HTTP workers to the actor.
const CONTROL_BUDGET: Duration = Duration::from_secs(10);

pub(super) enum ControlOp {
    ImagingOptions(blocking::SyncSender<Result<ImagingOptions, ImagingError>>),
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
    PtzRemovePreset {
        preset_token: String,
        reply: blocking::SyncSender<Result<(), PtzError>>,
    },
}

impl ControlOp {
    pub(super) fn reject(self) {
        match self {
            Self::ImagingOptions(reply) => {
                let _ = reply.send(Err(imaging_unavailable()));
            }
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
            | Self::PtzGotoPreset { reply, .. }
            | Self::PtzRemovePreset { reply, .. } => {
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

fn finish_control<T, E>(
    reply: &blocking::SyncSender<Result<T, E>>, outcome: Result<Result<T, E>, CameraError>,
    unavailable: fn() -> E,
) -> Result<(), CameraError> {
    match outcome {
        Ok(result) => {
            let _ = reply.send(result);
            Ok(())
        }
        Err(err) => {
            let _ = reply.send(Err(unavailable()));
            Err(err)
        }
    }
}

pub(super) async fn handle_control_op<S: CameraSession>(
    session: &mut S, caps: &RwLock<ControlCapabilities>, op: ControlOp,
) -> Result<(), CameraError> {
    match op {
        ControlOp::ImagingOptions(reply) => {
            finish_control(&reply, session.imaging_options().await, imaging_unavailable)
        }
        ControlOp::ImagingSettings(reply) => finish_control(
            &reply,
            session.imaging_settings().await,
            imaging_unavailable,
        ),
        ControlOp::SetImagingSettings {
            settings,
            force_persistence,
            reply,
        } => {
            let outcome = session
                .set_imaging_settings(&settings, force_persistence)
                .await;
            if outcome.is_ok() {
                *caps.write().unwrap_or_else(PoisonError::into_inner) =
                    session.control_capabilities();
            }
            finish_control(&reply, outcome, imaging_unavailable)
        }
        ControlOp::ImagingStatus(reply) => {
            finish_control(&reply, session.imaging_status().await, imaging_unavailable)
        }
        ControlOp::PtzStatus(reply) => {
            finish_control(&reply, session.ptz_status().await, ptz_unavailable)
        }
        ControlOp::PtzAbsoluteMove {
            position,
            speed,
            reply,
        } => finish_control(
            &reply,
            session.ptz_absolute_move(position, speed).await,
            ptz_unavailable,
        ),
        ControlOp::PtzRelativeMove {
            translation,
            speed,
            reply,
        } => finish_control(
            &reply,
            session.ptz_relative_move(translation, speed).await,
            ptz_unavailable,
        ),
        ControlOp::PtzContinuousMove {
            velocity,
            timeout,
            reply,
        } => finish_control(
            &reply,
            session.ptz_continuous_move(velocity, timeout).await,
            ptz_unavailable,
        ),
        ControlOp::PtzStop {
            pan_tilt,
            zoom,
            reply,
        } => finish_control(
            &reply,
            session.ptz_stop(pan_tilt, zoom).await,
            ptz_unavailable,
        ),
        ControlOp::PtzPresets(reply) => {
            finish_control(&reply, session.ptz_presets().await, ptz_unavailable)
        }
        ControlOp::PtzSetPreset { name, token, reply } => finish_control(
            &reply,
            session
                .ptz_set_preset(name.as_deref(), token.as_deref())
                .await,
            ptz_unavailable,
        ),
        ControlOp::PtzGotoPreset {
            preset_token,
            speed,
            reply,
        } => finish_control(
            &reply,
            session.ptz_goto_preset(&preset_token, speed).await,
            ptz_unavailable,
        ),
        ControlOp::PtzRemovePreset {
            preset_token,
            reply,
        } => finish_control(
            &reply,
            session.ptz_remove_preset(&preset_token).await,
            ptz_unavailable,
        ),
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

    fn require_preset_caps(&self, profile_token: &str) -> Result<(), PtzError> {
        self.check_profile(profile_token)?;
        let caps = self.require_ptz_caps()?;
        if caps.effective_max_presets() == 0 {
            return Err(PtzError::Unsupported);
        }
        Ok(())
    }

    fn validate_speed(speed: Option<PtzSpeed>) -> Result<(), PtzError> {
        if let Some(s) = speed {
            s.validate()?;
        }
        Ok(())
    }
}

const UNAVAILABLE_REASON: &str = "camera unavailable";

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
        let _ = self
            .control
            .imaging_options()
            .ok_or(ImagingError::UnsupportedSetting {
                field: "ImagingOptions",
            })?;
        self.dispatch(imaging_unavailable, ControlOp::ImagingOptions)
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
        if !caps.moves.absolute || !caps.axes.has_any_axis() {
            return Err(PtzError::Unsupported);
        }
        let clamped = PtzPosition::new(position.pan, position.tilt, position.zoom)?;
        Self::validate_speed(speed)?;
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
        if !caps.moves.relative || !caps.axes.has_any_axis() {
            return Err(PtzError::Unsupported);
        }
        let clamped = PtzTranslation::new(translation.pan, translation.tilt, translation.zoom)?;
        Self::validate_speed(speed)?;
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
        if !caps.moves.continuous || !caps.axes.has_any_axis() {
            return Err(PtzError::Unsupported);
        }
        let clamped = PtzVelocity::new(velocity.pan, velocity.tilt, velocity.zoom)?;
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
        self.require_preset_caps(profile_token)?;
        self.dispatch(ptz_unavailable, ControlOp::PtzPresets)
    }

    fn set_preset(
        &self, profile_token: &str, name: Option<&str>, token: Option<&str>,
    ) -> Result<String, PtzError> {
        self.require_preset_caps(profile_token)?;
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
        self.require_preset_caps(profile_token)?;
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

    fn remove_preset(&self, profile_token: &str, preset_token: &str) -> Result<(), PtzError> {
        self.require_preset_caps(profile_token)?;
        if !is_valid_token(preset_token) {
            return Err(PtzError::InvalidToken {
                field: "PresetToken",
            });
        }
        let preset_token = preset_token.to_owned();
        self.dispatch(ptz_unavailable, |reply| ControlOp::PtzRemovePreset {
            preset_token,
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
    use crate::supervisor::source::{ProbeSummary, SourceCapabilities};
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
        assert_eq!(
            cam_ctrl.remove_preset("other", "p1"),
            Err(PtzError::NoProfile)
        );
        assert_eq!(
            cam_ctrl.remove_preset("main", "p1"),
            Err(PtzError::Unsupported)
        );
    }

    #[test]
    fn rejects_all_queued_control_ops() {
        let (tx_io, rx_io) = blocking::sync_channel(1);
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
        let (tx_rp, rx_rp) = blocking::sync_channel(1);

        let ops = [
            ControlOp::ImagingOptions(tx_io),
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
            ControlOp::PtzRemovePreset {
                preset_token: "p1".to_owned(),
                reply: tx_rp,
            },
        ];
        for op in ops {
            op.reject();
        }
        assert!(rx_io.recv().unwrap().is_err());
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
        assert!(rx_rp.recv().unwrap().is_err());
        drop(FakeCamera::new(Vec::new()));
    }

    struct MockControlSession {
        frame: Option<FramePayload>,
        fail_set: Option<CameraError>,
        ptz_caps: PtzCapabilities,
    }

    impl CameraSession for MockControlSession {
        fn capabilities(&self) -> SourceCapabilities {
            SourceCapabilities {
                live_view: true,
                still_capture: false,
                telemetry: false,
            }
        }
        fn next_frame(&mut self) -> impl Future<Output = Result<FramePayload, CameraError>> + Send {
            std::future::ready(self.frame.clone().ok_or(CameraError::Disconnected))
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
                ptz: Some(self.ptz_caps),
                imaging: Some(ImagingOptions::default()),
            }
        }
        fn imaging_options(
            &mut self,
        ) -> impl Future<Output = Result<Result<ImagingOptions, ImagingError>, CameraError>> + Send
        {
            std::future::ready(Ok(Ok(ImagingOptions::default())))
        }
        fn imaging_settings(
            &mut self,
        ) -> impl Future<Output = Result<Result<ImagingSettings, ImagingError>, CameraError>> + Send
        {
            std::future::ready(Ok(Ok(ImagingSettings {
                exposure_mode: Some(ExposureMode::Auto),
                ..ImagingSettings::default()
            })))
        }
        fn set_imaging_settings(
            &mut self, _settings: &ImagingSettings, _force: bool,
        ) -> impl Future<Output = Result<Result<(), ImagingError>, CameraError>> + Send {
            std::future::ready(match self.fail_set.take() {
                Some(err) => Err(err),
                None => Ok(Ok(())),
            })
        }
        fn imaging_status(
            &mut self,
        ) -> impl Future<Output = Result<Result<ImagingStatus, ImagingError>, CameraError>> + Send
        {
            std::future::ready(Ok(Ok(ImagingStatus {
                focus_position: 0.25,
                focus_move_status: FocusMoveStatus::Idle,
            })))
        }
        fn ptz_status(
            &mut self,
        ) -> impl Future<Output = Result<Result<PtzStatus, PtzError>, CameraError>> + Send {
            std::future::ready(Ok(Ok(PtzStatus {
                position: PtzPosition::default(),
                pan_tilt_status: PtzMoveStatus::Idle,
                zoom_status: PtzMoveStatus::Idle,
                utc_time_secs: 42,
            })))
        }
        fn ptz_absolute_move(
            &mut self, _pos: PtzPosition, _speed: Option<PtzSpeed>,
        ) -> impl Future<Output = Result<Result<(), PtzError>, CameraError>> + Send {
            std::future::ready(Ok(Ok(())))
        }
        fn ptz_relative_move(
            &mut self, _tr: PtzTranslation, _speed: Option<PtzSpeed>,
        ) -> impl Future<Output = Result<Result<(), PtzError>, CameraError>> + Send {
            std::future::ready(Ok(Ok(())))
        }
        fn ptz_continuous_move(
            &mut self, _vel: PtzVelocity, _timeout: Option<Duration>,
        ) -> impl Future<Output = Result<Result<(), PtzError>, CameraError>> + Send {
            std::future::ready(Ok(Ok(())))
        }
        fn ptz_stop(
            &mut self, _pt: bool, _z: bool,
        ) -> impl Future<Output = Result<Result<(), PtzError>, CameraError>> + Send {
            std::future::ready(Ok(Ok(())))
        }
        fn ptz_presets(
            &mut self,
        ) -> impl Future<Output = Result<Result<Vec<PtzPreset>, PtzError>, CameraError>> + Send
        {
            std::future::ready(Ok(Ok(Vec::new())))
        }
        fn ptz_set_preset(
            &mut self, _name: Option<&str>, _token: Option<&str>,
        ) -> impl Future<Output = Result<Result<String, PtzError>, CameraError>> + Send {
            std::future::ready(Ok(Ok("preset_1".to_owned())))
        }
        fn ptz_goto_preset(
            &mut self, _token: &str, _speed: Option<PtzSpeed>,
        ) -> impl Future<Output = Result<Result<(), PtzError>, CameraError>> + Send {
            std::future::ready(Ok(Ok(())))
        }
        fn ptz_remove_preset(
            &mut self, token: &str,
        ) -> impl Future<Output = Result<Result<(), PtzError>, CameraError>> + Send {
            std::future::ready(match self.fail_set.take() {
                Some(err) => Err(err),
                None if token == "preset_1" => Ok(Ok(())),
                None => Ok(Err(PtzError::NoPreset)),
            })
        }
    }

    #[tokio::test]
    async fn handle_control_op_dispatches_imaging_and_ptz_status() {
        let mut session = MockControlSession {
            frame: None,
            fail_set: None,
            ptz_caps: PtzCapabilities::default(),
        };
        assert!(session.capabilities().live_view);
        assert!(session.next_frame().await.is_err());
        assert_eq!(session.probe_summary().protocol_label, "mock");
        let caps = RwLock::new(ControlCapabilities::default());

        let (tx, rx) = blocking::sync_channel(1);
        handle_control_op(&mut session, &caps, ControlOp::ImagingOptions(tx))
            .await
            .unwrap();
        assert_eq!(rx.recv().unwrap().unwrap(), ImagingOptions::default());

        let (tx, rx) = blocking::sync_channel(1);
        handle_control_op(&mut session, &caps, ControlOp::ImagingSettings(tx))
            .await
            .unwrap();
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
        .await
        .unwrap();
        rx.recv().unwrap().unwrap();
        assert!(caps.read().unwrap().imaging.is_some());

        // Fatal `CameraError` propagates from `handle_control_op` without refreshing `caps`.
        *caps.write().unwrap() = ControlCapabilities::default();
        session.fail_set = Some(CameraError::Disconnected);
        let (tx, rx) = blocking::sync_channel(1);
        assert!(matches!(
            handle_control_op(
                &mut session,
                &caps,
                ControlOp::SetImagingSettings {
                    settings: ImagingSettings::default(),
                    force_persistence: false,
                    reply: tx,
                },
            )
            .await,
            Err(CameraError::Disconnected)
        ));
        assert_eq!(rx.recv().unwrap(), Err(imaging_unavailable()));
        assert!(caps.read().unwrap().imaging.is_none());

        let (tx, rx) = blocking::sync_channel(1);
        handle_control_op(&mut session, &caps, ControlOp::ImagingStatus(tx))
            .await
            .unwrap();
        assert_eq!(rx.recv().unwrap().unwrap().focus_position, 0.25);

        let (tx, rx) = blocking::sync_channel(1);
        handle_control_op(&mut session, &caps, ControlOp::PtzStatus(tx))
            .await
            .unwrap();
        assert_eq!(rx.recv().unwrap().unwrap().utc_time_secs, 42);
    }

    #[tokio::test]
    async fn handle_control_op_dispatches_ptz_moves_and_presets() {
        let mut session = MockControlSession {
            frame: None,
            fail_set: None,
            ptz_caps: PtzCapabilities::default(),
        };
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
        .await
        .unwrap();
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
        .await
        .unwrap();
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
        .await
        .unwrap();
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
        .await
        .unwrap();
        rx.recv().unwrap().unwrap();

        let (tx, rx) = blocking::sync_channel(1);
        handle_control_op(&mut session, &caps, ControlOp::PtzPresets(tx))
            .await
            .unwrap();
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
        .await
        .unwrap();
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
        .await
        .unwrap();
        rx.recv().unwrap().unwrap();
    }

    #[tokio::test]
    async fn handle_control_op_dispatches_ptz_remove_preset() {
        let mut session = MockControlSession {
            frame: None,
            fail_set: None,
            ptz_caps: PtzCapabilities::default(),
        };
        let caps = RwLock::new(ControlCapabilities::default());

        let (tx, rx) = blocking::sync_channel(1);
        handle_control_op(
            &mut session,
            &caps,
            ControlOp::PtzRemovePreset {
                preset_token: "preset_1".to_owned(),
                reply: tx,
            },
        )
        .await
        .unwrap();
        rx.recv().unwrap().unwrap();

        let (tx, rx) = blocking::sync_channel(1);
        handle_control_op(
            &mut session,
            &caps,
            ControlOp::PtzRemovePreset {
                preset_token: "missing".to_owned(),
                reply: tx,
            },
        )
        .await
        .unwrap();
        assert_eq!(rx.recv().unwrap(), Err(PtzError::NoPreset));

        session.fail_set = Some(CameraError::Disconnected);
        let (tx, rx) = blocking::sync_channel(1);
        assert!(matches!(
            handle_control_op(
                &mut session,
                &caps,
                ControlOp::PtzRemovePreset {
                    preset_token: "preset_1".to_owned(),
                    reply: tx,
                },
            )
            .await,
            Err(CameraError::Disconnected)
        ));
        assert_eq!(rx.recv().unwrap(), Err(ptz_unavailable()));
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

    struct MockControlSource {
        ready: bool,
        ptz_caps: PtzCapabilities,
    }

    impl crate::supervisor::source::CameraSource for MockControlSource {
        type Camera = ();
        type Session = MockControlSession;

        fn connect(
            &mut self,
        ) -> impl Future<Output = Result<Option<Self::Camera>, crate::supervisor::OpenError>> + Send
        {
            let ready = self.ready;
            self.ready = false;
            std::future::ready(Ok(ready.then_some(())))
        }

        async fn run_session<
            R: Send,
            B: crate::supervisor::source::SessionBody<Self::Session, R>,
        >(
            &mut self, _camera: Self::Camera, _clock: fn() -> std::time::Instant, body: B,
        ) -> (Self::Camera, Result<R, CameraError>) {
            let mut session = MockControlSession {
                frame: Some(crate::supervisor::testing::yuyv_payload(32, 32)),
                fail_set: None,
                ptz_caps: self.ptz_caps,
            };
            let outcome = body.run(&mut session).await;
            ((), outcome)
        }

        fn release(&mut self, _camera: Self::Camera) -> impl Future<Output = ()> + Send {
            std::future::ready(())
        }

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
        assert_eq!(
            cam_ctrl.remove_preset("bad space", "p1"),
            Err(PtzError::InvalidToken {
                field: "ProfileToken"
            })
        );
    }

    #[tokio::test]
    async fn validates_positions_speeds_and_velocities_before_dispatch() {
        use crate::supervisor::source::CameraSource as _;

        let source = MockControlSource {
            ready: true,
            ptz_caps: PtzCapabilities::default(),
        };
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

    #[tokio::test]
    async fn zero_axis_moves_return_unsupported_without_dispatch() {
        let zero_axes_source = MockControlSource {
            ready: true,
            ptz_caps: PtzCapabilities {
                axes: PtzAxes {
                    pan_tilt: false,
                    zoom: false,
                },
                moves: PtzMoveModes {
                    absolute: true,
                    relative: true,
                    continuous: true,
                },
                max_presets: 0,
            },
        };
        let (actor, control) =
            Supervisor::from_source(zero_axes_source, Duration::from_millis(20)).unwrap();
        control.set_allowed_profiles(vec!["main".to_owned()]);
        let cam_ctrl = control.camera_control();
        let work = async {
            assert!(PtzController::is_supported(&cam_ctrl));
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
            control.shutdown();
        };
        let (_src, ()) = tokio::join!(Box::pin(actor.run()), work);

        // Even after shutdown (when any actor dispatch would return `ptz_unavailable()`),
        // zero-axis guards fail fast with `Unsupported`.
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
    }

    #[tokio::test]
    async fn remove_preset_enforces_capabilities_and_dispatches_to_session() {
        let source = MockControlSource {
            ready: true,
            ptz_caps: PtzCapabilities::default(),
        };
        let (actor, control) = Supervisor::from_source(source, Duration::from_millis(20)).unwrap();
        control.set_allowed_profiles(vec!["main".to_owned()]);
        let cam_ctrl = control.camera_control();

        let work = async {
            assert!(PtzController::is_supported(&cam_ctrl));
            assert_eq!(
                cam_ctrl.remove_preset("main", "bad token"),
                Err(PtzError::InvalidToken {
                    field: "PresetToken"
                })
            );
            let cc_run = cam_ctrl.clone();
            tokio::task::spawn_blocking(move || {
                cc_run.remove_preset("main", "preset_1").unwrap();
                assert_eq!(
                    cc_run.remove_preset("main", "missing"),
                    Err(PtzError::NoPreset)
                );
            })
            .await
            .unwrap();
            control.shutdown();
        };
        let (_src, ()) = tokio::join!(Box::pin(actor.run()), work);

        // Disconnected/stopped actor keeps published caps but rejects dispatch as unavailable.
        assert_eq!(
            cam_ctrl.remove_preset("main", "preset_1"),
            Err(ptz_unavailable())
        );

        // Zero-preset capabilities fail with Unsupported before dispatch.
        let no_presets_source = MockControlSource {
            ready: true,
            ptz_caps: PtzCapabilities {
                max_presets: 0,
                ..PtzCapabilities::default()
            },
        };
        let (actor, control) =
            Supervisor::from_source(no_presets_source, Duration::from_millis(20)).unwrap();
        control.set_allowed_profiles(vec!["main".to_owned()]);
        let cam_ctrl = control.camera_control();
        let work = async {
            assert!(PtzController::is_supported(&cam_ctrl));
            assert_eq!(
                cam_ctrl.remove_preset("main", "preset_1"),
                Err(PtzError::Unsupported)
            );
            control.shutdown();
        };
        let (_src, ()) = tokio::join!(Box::pin(actor.run()), work);
    }
}
