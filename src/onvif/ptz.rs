//! ONVIF PTZ service (`ver20/ptz/wsdl`) protocol parsers, response builders, and controller trait.
//!
//! This module provides total SOAP 1.2 XML request parsing, strict finite-number and range
//! validation, spec-conformant ONVIF PTZ XML response serialization, the backend-agnostic
//! [`PtzController`] trait, and an in-memory [`FakePtzController`] with bounded presets and
//! clamped state for hardware-free verification.
//!
//! Supported operations (`http://www.onvif.org/ver20/ptz/wsdl`):
//! - Configuration and discovery: `GetServiceCapabilities`, `GetConfigurations`,
//!   `GetConfiguration`, `GetConfigurationOptions`, `GetNodes`, `GetNode`, `GetStatus`
//! - Movement: `AbsoluteMove`, `RelativeMove`, `ContinuousMove`, `Stop`
//! - Presets: `GetPresets`, `SetPreset`, `GotoPreset`, `RemovePreset`
//!
//! References:
//! - [ONVIF PTZ Service Specification](https://www.onvif.org/specs/srv/ptz/ONVIF-PTZ-Service-Spec.pdf)
//! - [ONVIF PTZ WSDL (`ver20/ptz/wsdl`)](https://www.onvif.org/ver20/ptz/wsdl/ptz.wsdl)
//! - [SOAP 1.2 Part 1](https://www.w3.org/TR/soap12-part1/)

use std::fmt::Write as _;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use thiserror::Error;

use super::events::parse_xs_duration;
use super::soap::{Element, Fault, envelope, escape};
use super::time::format_datetime;
use super::xml::{
    checked_finite_range, is_valid_label, is_valid_token, non_nil_child, normalize_zero,
    optional_child_text, parse_finite_f32, parse_optional_bool, parse_soap_envelope,
};

/// ONVIF PTZ service WSDL namespace.
pub const NS_PTZ: &str = "http://www.onvif.org/ver20/ptz/wsdl";
/// Default HTTP path for the ONVIF PTZ service.
pub const PTZ_PATH: &str = "/onvif/ptz_service";
/// Hard upper bound on stored PTZ presets per controller.
pub const MAX_PRESETS: usize = 16;

/// Default ONVIF PTZ configuration token.
pub const DEFAULT_CONFIG_TOKEN: &str = "ptz_config_0";
/// Default ONVIF PTZ node token.
pub const DEFAULT_NODE_TOKEN: &str = "ptz_node_0";

/// Generic absolute pan/tilt space URI (`-1.0..=1.0`).
pub const SPACE_ABS_PAN_TILT: &str =
    "http://www.onvif.org/ver10/tptz/PanTiltSpaces/PositionGenericSpace";
/// Generic absolute zoom space URI (`0.0..=1.0`).
pub const SPACE_ABS_ZOOM: &str = "http://www.onvif.org/ver10/tptz/ZoomSpaces/PositionGenericSpace";
/// Generic relative pan/tilt translation space URI (`-1.0..=1.0`).
pub const SPACE_REL_PAN_TILT: &str =
    "http://www.onvif.org/ver10/tptz/PanTiltSpaces/TranslationGenericSpace";
/// Generic relative zoom translation space URI (`-1.0..=1.0`).
pub const SPACE_REL_ZOOM: &str =
    "http://www.onvif.org/ver10/tptz/ZoomSpaces/TranslationGenericSpace";
/// Generic continuous pan/tilt velocity space URI (`-1.0..=1.0`).
pub const SPACE_VEL_PAN_TILT: &str =
    "http://www.onvif.org/ver10/tptz/PanTiltSpaces/VelocityGenericSpace";
/// Generic continuous zoom velocity space URI (`-1.0..=1.0`).
pub const SPACE_VEL_ZOOM: &str = "http://www.onvif.org/ver10/tptz/ZoomSpaces/VelocityGenericSpace";
/// Generic pan/tilt speed space URI (`0.0..=1.0`).
pub const SPACE_SPEED_PAN_TILT: &str =
    "http://www.onvif.org/ver10/tptz/PanTiltSpaces/GenericSpeedSpace";
/// Generic zoom speed space URI (`0.0..=1.0`).
pub const SPACE_SPEED_ZOOM: &str =
    "http://www.onvif.org/ver10/tptz/ZoomSpaces/ZoomGenericSpeedSpace";

/// Validation and controller errors for ONVIF PTZ operations.
#[derive(Debug, Clone, PartialEq, Error)]
#[non_exhaustive]
pub enum PtzError {
    /// A coordinate, delta, velocity, or speed is non-finite or outside its allowed range.
    #[error("invalid PTZ `{field}` value '{value}': expected finite value in {min}..={max}")]
    OutOfRange {
        /// Field name (`pan`, `tilt`, `zoom`, `speed.pan`, etc.).
        field: &'static str,
        /// Rejected numeric value.
        value: f32,
        /// Inclusive minimum allowed value.
        min: f32,
        /// Inclusive maximum allowed value.
        max: f32,
    },
    /// An XML numeric attribute or element could not be parsed as a finite `f32`.
    #[error("invalid numeric PTZ value for `{field}`")]
    InvalidNumber {
        /// Field name.
        field: &'static str,
    },
    /// An XML boolean element was not `true`, `false`, `1`, or `0`.
    #[error("invalid boolean PTZ value for `{field}`")]
    InvalidBoolean {
        /// Field name.
        field: &'static str,
    },
    /// A required XML element or attribute was absent.
    #[error("missing required PTZ argument `{field}`")]
    MissingArgument {
        /// Missing element or attribute name.
        field: &'static str,
    },
    /// A profile, node, configuration, or preset token is empty, too long, or has illegal bytes.
    #[error("invalid PTZ token for `{field}`")]
    InvalidToken {
        /// Token field name.
        field: &'static str,
    },
    /// A preset display name is empty, too long, or contains control characters.
    #[error("invalid PTZ preset name")]
    InvalidPresetName,
    /// A `ContinuousMove` timeout could not be parsed as a non-negative `xs:duration`.
    #[error("invalid PTZ timeout duration")]
    InvalidTimeout,
    /// Requested profile token does not exist.
    #[error("unknown PTZ profile token")]
    NoProfile,
    /// Requested PTZ configuration token does not exist.
    #[error("unknown PTZ configuration token")]
    NoConfig,
    /// Requested PTZ node token does not exist.
    #[error("unknown PTZ node token")]
    NoNode,
    /// Requested PTZ preset token does not exist.
    #[error("unknown PTZ preset token")]
    NoPreset,
    /// Preset table is at capacity.
    #[error("maximum number of PTZ presets ({max}) reached")]
    TooManyPresets {
        /// Maximum supported presets.
        max: usize,
    },
    /// Operation or axis mode is not supported by this camera.
    #[error("PTZ operation not supported")]
    Unsupported,
    /// Backend controller failure (not exposed verbatim on the SOAP wire).
    #[error("PTZ controller failure: {0}")]
    Controller(String),
}

/// SOAP 1.2 fault returned by [`parse_ptz_request`] and [`handle_ptz_request`].
pub type PtzFault = Fault;

impl From<PtzError> for Fault {
    fn from(err: PtzError) -> Self {
        match err {
            PtzError::OutOfRange { .. }
            | PtzError::InvalidNumber { .. }
            | PtzError::InvalidBoolean { .. }
            | PtzError::MissingArgument { .. }
            | PtzError::InvalidToken { .. }
            | PtzError::InvalidPresetName
            | PtzError::InvalidTimeout => Self::invalid_arg("ter:InvalidArgs", &err.to_string()),
            PtzError::NoProfile => Self::invalid_arg(
                "ter:NoProfile",
                "The requested profile token does not exist",
            ),
            PtzError::NoConfig => Self::invalid_arg(
                "ter:NoConfig",
                "The requested PTZ configuration does not exist",
            ),
            PtzError::NoNode => {
                Self::invalid_arg("ter:NoEntity", "The requested PTZ node does not exist")
            }
            PtzError::NoPreset => Self::invalid_arg(
                "ter:NoToken",
                "The requested PTZ preset token does not exist",
            ),
            PtzError::TooManyPresets { .. } => Self::receiver(
                &["ter:Action", "ter:TooManyPresets"],
                "Maximum number of presets reached",
            ),
            PtzError::Unsupported => Self::action_not_supported(),
            PtzError::Controller(_) => Self::internal(),
        }
    }
}

fn check_range(field: &'static str, value: f32, min: f32, max: f32) -> Result<f32, PtzError> {
    checked_finite_range(value, min, max).ok_or(PtzError::OutOfRange {
        field,
        value,
        min,
        max,
    })
}

fn check_token(field: &'static str, value: &str) -> Result<(), PtzError> {
    if is_valid_token(value) {
        Ok(())
    } else {
        Err(PtzError::InvalidToken { field })
    }
}

fn check_label(value: &str) -> Result<(), PtzError> {
    if is_valid_label(value) {
        Ok(())
    } else {
        Err(PtzError::InvalidPresetName)
    }
}

/// Normalized absolute PTZ position (`pan` and `tilt` in `-1.0..=1.0`, `zoom` in `0.0..=1.0`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PtzPosition {
    /// Horizontal pan position (`-1.0..=1.0`).
    pub pan: f32,
    /// Vertical tilt position (`-1.0..=1.0`).
    pub tilt: f32,
    /// Zoom factor (`0.0..=1.0`).
    pub zoom: f32,
}

impl PtzPosition {
    /// Validate and construct a [`PtzPosition`].
    ///
    /// # Errors
    ///
    /// Returns [`PtzError::OutOfRange`] if any component is non-finite or outside its bounds.
    pub fn new(pan: f32, tilt: f32, zoom: f32) -> Result<Self, PtzError> {
        Ok(Self {
            pan: check_range("pan", pan, -1.0, 1.0)?,
            tilt: check_range("tilt", tilt, -1.0, 1.0)?,
            zoom: check_range("zoom", zoom, 0.0, 1.0)?,
        })
    }

    /// Re-validate all coordinates of this position.
    ///
    /// # Errors
    ///
    /// Returns [`PtzError::OutOfRange`] if any coordinate is non-finite or outside bounds.
    pub fn validate(&self) -> Result<(), PtzError> {
        let _ = Self::new(self.pan, self.tilt, self.zoom)?;
        Ok(())
    }
}

/// Normalized relative PTZ translation delta (`-1.0..=1.0` on every axis).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PtzTranslation {
    /// Horizontal pan delta (`-1.0..=1.0`).
    pub pan: f32,
    /// Vertical tilt delta (`-1.0..=1.0`).
    pub tilt: f32,
    /// Zoom delta (`-1.0..=1.0`).
    pub zoom: f32,
}

impl PtzTranslation {
    /// Validate and construct a [`PtzTranslation`].
    ///
    /// # Errors
    ///
    /// Returns [`PtzError::OutOfRange`] if any delta is non-finite or outside `-1.0..=1.0`.
    pub fn new(pan: f32, tilt: f32, zoom: f32) -> Result<Self, PtzError> {
        Ok(Self {
            pan: check_range("translation.pan", pan, -1.0, 1.0)?,
            tilt: check_range("translation.tilt", tilt, -1.0, 1.0)?,
            zoom: check_range("translation.zoom", zoom, -1.0, 1.0)?,
        })
    }

    /// Re-validate all deltas of this translation.
    ///
    /// # Errors
    ///
    /// Returns [`PtzError::OutOfRange`] if any delta is non-finite or outside `-1.0..=1.0`.
    pub fn validate(&self) -> Result<(), PtzError> {
        let _ = Self::new(self.pan, self.tilt, self.zoom)?;
        Ok(())
    }
}

/// Normalized continuous PTZ velocity (`-1.0..=1.0` on every axis).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PtzVelocity {
    /// Horizontal pan velocity (`-1.0..=1.0`).
    pub pan: f32,
    /// Vertical tilt velocity (`-1.0..=1.0`).
    pub tilt: f32,
    /// Zoom velocity (`-1.0..=1.0`).
    pub zoom: f32,
}

impl PtzVelocity {
    /// Validate and construct a [`PtzVelocity`].
    ///
    /// # Errors
    ///
    /// Returns [`PtzError::OutOfRange`] if any component is non-finite or outside `-1.0..=1.0`.
    pub fn new(pan: f32, tilt: f32, zoom: f32) -> Result<Self, PtzError> {
        Ok(Self {
            pan: check_range("velocity.pan", pan, -1.0, 1.0)?,
            tilt: check_range("velocity.tilt", tilt, -1.0, 1.0)?,
            zoom: check_range("velocity.zoom", zoom, -1.0, 1.0)?,
        })
    }

    /// Re-validate all velocity components.
    ///
    /// # Errors
    ///
    /// Returns [`PtzError::OutOfRange`] if any component is non-finite or outside `-1.0..=1.0`.
    pub fn validate(&self) -> Result<(), PtzError> {
        let _ = Self::new(self.pan, self.tilt, self.zoom)?;
        Ok(())
    }
}

/// Optional move speed (`0.0..=1.0` on every axis).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PtzSpeed {
    /// Pan speed (`0.0..=1.0`).
    pub pan: f32,
    /// Tilt speed (`0.0..=1.0`).
    pub tilt: f32,
    /// Zoom speed (`0.0..=1.0`).
    pub zoom: f32,
}

impl Default for PtzSpeed {
    fn default() -> Self {
        Self {
            pan: 1.0,
            tilt: 1.0,
            zoom: 1.0,
        }
    }
}

impl PtzSpeed {
    /// Validate and construct a [`PtzSpeed`].
    ///
    /// # Errors
    ///
    /// Returns [`PtzError::OutOfRange`] if any component is non-finite or outside `0.0..=1.0`.
    pub fn new(pan: f32, tilt: f32, zoom: f32) -> Result<Self, PtzError> {
        Ok(Self {
            pan: check_range("speed.pan", pan, 0.0, 1.0)?,
            tilt: check_range("speed.tilt", tilt, 0.0, 1.0)?,
            zoom: check_range("speed.zoom", zoom, 0.0, 1.0)?,
        })
    }

    /// Re-validate all speed components.
    ///
    /// # Errors
    ///
    /// Returns [`PtzError::OutOfRange`] if any component is non-finite or outside `0.0..=1.0`.
    pub fn validate(&self) -> Result<(), PtzError> {
        let _ = Self::new(self.pan, self.tilt, self.zoom)?;
        Ok(())
    }
}

/// Movement state of an actuator group (`tt:MoveStatus`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PtzMoveStatus {
    /// Actuator is stationary (`IDLE`).
    #[default]
    Idle,
    /// Actuator is actively moving (`MOVING`).
    Moving,
    /// Actuator state is unknown (`UNKNOWN`).
    Unknown,
}

impl PtzMoveStatus {
    /// ONVIF `tt:MoveStatus` XML keyword.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "IDLE",
            Self::Moving => "MOVING",
            Self::Unknown => "UNKNOWN",
        }
    }
}

/// Supported physical or digital PTZ axes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtzAxes {
    /// Pan and tilt axes supported.
    pub pan_tilt: bool,
    /// Zoom axis supported.
    pub zoom: bool,
}

impl PtzAxes {
    /// Whether at least one pan/tilt or zoom axis is supported.
    pub(crate) const fn has_any_axis(self) -> bool {
        self.pan_tilt || self.zoom
    }
}

impl Default for PtzAxes {
    fn default() -> Self {
        Self {
            pan_tilt: true,
            zoom: true,
        }
    }
}

/// Supported PTZ movement command modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PtzMoveModes {
    /// `AbsoluteMove` supported.
    pub absolute: bool,
    /// `RelativeMove` supported.
    pub relative: bool,
    /// `ContinuousMove` supported.
    pub continuous: bool,
}

impl Default for PtzMoveModes {
    fn default() -> Self {
        Self {
            absolute: true,
            relative: true,
            continuous: true,
        }
    }
}

/// Advertised PTZ capabilities (axes, move modes, and preset capacity).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PtzCapabilities {
    /// Supported pan/tilt and zoom axes.
    pub axes: PtzAxes,
    /// Supported move operations.
    pub moves: PtzMoveModes,
    /// Maximum number of stored presets (capped at [`MAX_PRESETS`]).
    pub max_presets: usize,
}

impl Default for PtzCapabilities {
    fn default() -> Self {
        Self {
            axes: PtzAxes::default(),
            moves: PtzMoveModes::default(),
            max_presets: MAX_PRESETS,
        }
    }
}

impl PtzCapabilities {
    /// Effective preset capacity, strictly bounded by [`MAX_PRESETS`].
    #[must_use]
    pub const fn effective_max_presets(&self) -> usize {
        if self.max_presets > MAX_PRESETS {
            MAX_PRESETS
        } else {
            self.max_presets
        }
    }
}

/// Current PTZ position, movement statuses, and timestamp (`tt:PTZStatus`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[non_exhaustive]
pub struct PtzStatus {
    /// Current normalized position.
    pub position: PtzPosition,
    /// Current pan/tilt movement state.
    pub pan_tilt_status: PtzMoveStatus,
    /// Current zoom movement state.
    pub zoom_status: PtzMoveStatus,
    /// UTC timestamp in Unix seconds.
    pub utc_time_secs: i64,
}

/// A validated stored PTZ preset (`tt:PTZPreset`).
#[derive(Debug, Clone, PartialEq)]
pub struct PtzPreset {
    token: String,
    name: String,
    position: PtzPosition,
}

impl PtzPreset {
    /// Validate and construct a [`PtzPreset`].
    ///
    /// # Errors
    ///
    /// Returns [`PtzError`] if `token` is not a valid ONVIF token, `name` is empty/too long or
    /// contains control characters, or `position` is out of bounds.
    pub fn new(
        token: impl Into<String>, name: impl Into<String>, position: PtzPosition,
    ) -> Result<Self, PtzError> {
        let token = token.into();
        check_token("PresetToken", &token)?;
        let name = name.into();
        check_label(&name)?;
        let position = PtzPosition::new(position.pan, position.tilt, position.zoom)?;
        Ok(Self {
            token,
            name,
            position,
        })
    }

    /// Validated preset token.
    #[must_use]
    pub fn token(&self) -> &str {
        &self.token
    }

    /// Validated preset display name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Stored pan/tilt/zoom position.
    #[must_use]
    pub const fn position(&self) -> PtzPosition {
        self.position
    }
}

/// Non-empty target axes parsed from an `AbsoluteMove` `Position` element.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PtzTarget {
    /// Move pan and tilt while preserving current zoom.
    PanTilt {
        /// Target pan (`-1.0..=1.0`).
        pan: f32,
        /// Target tilt (`-1.0..=1.0`).
        tilt: f32,
    },
    /// Move zoom while preserving current pan and tilt.
    Zoom {
        /// Target zoom (`0.0..=1.0`).
        zoom: f32,
    },
    /// Move pan, tilt, and zoom together.
    Full(PtzPosition),
}

/// Parsed and validated ONVIF PTZ service request.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum PtzRequest {
    /// `tptz:GetServiceCapabilities`.
    GetServiceCapabilities,
    /// `tptz:GetConfigurations`.
    GetConfigurations,
    /// `tptz:GetConfiguration`.
    GetConfiguration {
        /// Requested PTZ configuration token.
        configuration_token: String,
    },
    /// `tptz:GetConfigurationOptions`.
    GetConfigurationOptions {
        /// Requested PTZ configuration token.
        configuration_token: String,
    },
    /// `tptz:GetNodes`.
    GetNodes,
    /// `tptz:GetNode`.
    GetNode {
        /// Requested PTZ node token.
        node_token: String,
    },
    /// `tptz:GetStatus`.
    GetStatus {
        /// Profile token.
        profile_token: String,
    },
    /// `tptz:AbsoluteMove`.
    AbsoluteMove {
        /// Profile token.
        profile_token: String,
        /// Target pan/tilt and/or zoom coordinates.
        target: PtzTarget,
        /// Optional move speed.
        speed: Option<PtzSpeed>,
    },
    /// `tptz:RelativeMove`.
    RelativeMove {
        /// Profile token.
        profile_token: String,
        /// Relative translation delta.
        translation: PtzTranslation,
        /// Optional move speed.
        speed: Option<PtzSpeed>,
    },
    /// `tptz:ContinuousMove`.
    ContinuousMove {
        /// Profile token.
        profile_token: String,
        /// Continuous movement velocity.
        velocity: PtzVelocity,
        /// Optional ONVIF `xs:duration` timeout.
        timeout: Option<Duration>,
    },
    /// `tptz:Stop`.
    Stop {
        /// Profile token.
        profile_token: String,
        /// Stop pan/tilt movement (defaults to `true` when omitted).
        pan_tilt: bool,
        /// Stop zoom movement (defaults to `true` when omitted).
        zoom: bool,
    },
    /// `tptz:GetPresets`.
    GetPresets {
        /// Profile token.
        profile_token: String,
    },
    /// `tptz:SetPreset`.
    SetPreset {
        /// Profile token.
        profile_token: String,
        /// Optional preset display name.
        preset_name: Option<String>,
        /// Optional preset token to update or assign.
        preset_token: Option<String>,
    },
    /// `tptz:GotoPreset`.
    GotoPreset {
        /// Profile token.
        profile_token: String,
        /// Preset token to move to.
        preset_token: String,
        /// Optional move speed.
        speed: Option<PtzSpeed>,
    },
    /// `tptz:RemovePreset`.
    RemovePreset {
        /// Profile token.
        profile_token: String,
        /// Preset token to delete.
        preset_token: String,
    },
}

/// Backend contract for driving pan/tilt/zoom hardware or in-memory simulators.
pub trait PtzController: Send + Sync {
    /// Whether PTZ control is currently supported by the underlying camera.
    ///
    /// Dynamic runtime controllers override this so `OnvifService` omits PTZ from
    /// `GetCapabilities` / `GetServices` and returns `404` on `/onvif/ptz_service` when the
    /// attached camera lacks PTZ.
    fn is_supported(&self) -> bool {
        true
    }

    /// Advertised PTZ capabilities (axes, move modes, and preset capacity).
    fn capabilities(&self) -> PtzCapabilities;

    /// Configuration token advertised by `GetConfigurations` / `GetConfiguration`.
    fn configuration_token(&self) -> &str {
        DEFAULT_CONFIG_TOKEN
    }

    /// Node token advertised by `GetNodes` / `GetNode`.
    fn node_token(&self) -> &str {
        DEFAULT_NODE_TOKEN
    }

    /// Current PTZ position and movement status for `profile_token`.
    ///
    /// # Errors
    ///
    /// Returns [`PtzError`] if the profile is unknown or the controller cannot be queried.
    fn status(&self, profile_token: &str) -> Result<PtzStatus, PtzError>;

    /// Move to an absolute pan/tilt/zoom position.
    ///
    /// # Errors
    ///
    /// Returns [`PtzError`] if the profile is unknown, absolute move is unsupported, or inputs
    /// are invalid.
    fn absolute_move(
        &self, profile_token: &str, position: PtzPosition, speed: Option<PtzSpeed>,
    ) -> Result<(), PtzError>;

    /// Apply a relative pan/tilt/zoom translation.
    ///
    /// # Errors
    ///
    /// Returns [`PtzError`] if the profile is unknown, relative move is unsupported, or inputs
    /// are invalid.
    fn relative_move(
        &self, profile_token: &str, translation: PtzTranslation, speed: Option<PtzSpeed>,
    ) -> Result<(), PtzError>;

    /// Start continuous movement at `velocity` with an optional `timeout`.
    ///
    /// # Errors
    ///
    /// Returns [`PtzError`] if the profile is unknown, continuous move is unsupported, or inputs
    /// are invalid.
    fn continuous_move(
        &self, profile_token: &str, velocity: PtzVelocity, timeout: Option<Duration>,
    ) -> Result<(), PtzError>;

    /// Stop active pan/tilt and/or zoom movement.
    ///
    /// # Errors
    ///
    /// Returns [`PtzError`] if the profile is unknown or the controller fails.
    fn stop(&self, profile_token: &str, pan_tilt: bool, zoom: bool) -> Result<(), PtzError>;

    /// List stored presets (bounded by [`MAX_PRESETS`]).
    ///
    /// # Errors
    ///
    /// Returns [`PtzError`] if the profile is unknown or presets are unsupported.
    fn presets(&self, profile_token: &str) -> Result<Vec<PtzPreset>, PtzError>;

    /// Store or update a preset at the current position and return its token.
    ///
    /// # Errors
    ///
    /// Returns [`PtzError`] if the profile is unknown, presets are unsupported or full, or the
    /// token/name is invalid.
    fn set_preset(
        &self, profile_token: &str, name: Option<&str>, token: Option<&str>,
    ) -> Result<String, PtzError>;

    /// Move to the stored preset identified by `preset_token`.
    ///
    /// # Errors
    ///
    /// Returns [`PtzError`] if the profile or preset is unknown, or presets are unsupported.
    fn goto_preset(
        &self, profile_token: &str, preset_token: &str, speed: Option<PtzSpeed>,
    ) -> Result<(), PtzError>;

    /// Delete the stored preset identified by `preset_token`.
    ///
    /// # Errors
    ///
    /// Returns [`PtzError`] if the profile or preset is unknown, the token is invalid, or
    /// presets are unsupported.
    fn remove_preset(&self, profile_token: &str, preset_token: &str) -> Result<(), PtzError>;
}

#[derive(Debug)]
struct FakePtzState {
    position: PtzPosition,
    velocity: PtzVelocity,
    pan_tilt_status: PtzMoveStatus,
    zoom_status: PtzMoveStatus,
    utc_time_secs: i64,
    presets: Vec<PtzPreset>,
    next_preset_id: u32,
}

impl FakePtzState {
    fn stop_axes(&mut self, pan_tilt: bool, zoom: bool) {
        if pan_tilt {
            self.velocity.pan = 0.0;
            self.velocity.tilt = 0.0;
            self.pan_tilt_status = PtzMoveStatus::Idle;
        }
        if zoom {
            self.velocity.zoom = 0.0;
            self.zoom_status = PtzMoveStatus::Idle;
        }
    }
}

/// In-memory [`PtzController`] with clamped axes and bounded presets for hardware-free testing.
#[derive(Debug)]
pub struct FakePtzController {
    capabilities: PtzCapabilities,
    allowed_profiles: Option<Vec<String>>,
    state: Mutex<FakePtzState>,
}

impl Default for FakePtzController {
    fn default() -> Self {
        Self::new(PtzCapabilities::default())
    }
}

impl FakePtzController {
    /// Construct a new [`FakePtzController`] with `capabilities` (clamping `max_presets` to
    /// [`MAX_PRESETS`]).
    #[must_use]
    pub fn new(mut capabilities: PtzCapabilities) -> Self {
        capabilities.max_presets = capabilities.effective_max_presets();
        Self {
            capabilities,
            allowed_profiles: None,
            state: Mutex::new(FakePtzState {
                position: PtzPosition::default(),
                velocity: PtzVelocity::default(),
                pan_tilt_status: PtzMoveStatus::Idle,
                zoom_status: PtzMoveStatus::Idle,
                utc_time_secs: 0,
                presets: Vec::new(),
                next_preset_id: 1,
            }),
        }
    }

    /// Restrict accepted profile tokens to `profiles` (unknown tokens fail with
    /// [`PtzError::NoProfile`]).
    #[must_use]
    pub fn with_allowed_profiles(mut self, profiles: Vec<String>) -> Self {
        self.allowed_profiles = Some(profiles);
        self
    }

    /// Set the UTC timestamp (Unix seconds) reported in [`PtzStatus`].
    #[must_use]
    pub fn with_utc_time(self, utc_time_secs: i64) -> Self {
        self.lock_state().utc_time_secs = utc_time_secs;
        self
    }

    /// Current position held by the fake controller.
    #[must_use]
    pub fn current_position(&self) -> PtzPosition {
        self.lock_state().position
    }

    /// Current velocity held by the fake controller.
    #[must_use]
    pub fn current_velocity(&self) -> PtzVelocity {
        self.lock_state().velocity
    }

    fn lock_state(&self) -> MutexGuard<'_, FakePtzState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn check_profile(&self, profile_token: &str) -> Result<(), PtzError> {
        check_token("ProfileToken", profile_token)?;
        if let Some(allowed) = &self.allowed_profiles
            && !allowed.iter().any(|token| token == profile_token)
        {
            return Err(PtzError::NoProfile);
        }
        Ok(())
    }

    fn check_preset_op(&self, profile_token: &str, preset_token: &str) -> Result<(), PtzError> {
        self.check_profile(profile_token)?;
        if self.capabilities.effective_max_presets() == 0 {
            return Err(PtzError::Unsupported);
        }
        check_token("PresetToken", preset_token)
    }

    fn validate_speed(speed: Option<PtzSpeed>) -> Result<(), PtzError> {
        if let Some(s) = speed {
            s.validate()?;
        }
        Ok(())
    }
}

impl PtzController for FakePtzController {
    fn capabilities(&self) -> PtzCapabilities {
        self.capabilities
    }

    fn status(&self, profile_token: &str) -> Result<PtzStatus, PtzError> {
        self.check_profile(profile_token)?;
        let state = self.lock_state();
        Ok(PtzStatus {
            position: state.position,
            pan_tilt_status: state.pan_tilt_status,
            zoom_status: state.zoom_status,
            utc_time_secs: state.utc_time_secs,
        })
    }

    fn absolute_move(
        &self, profile_token: &str, position: PtzPosition, speed: Option<PtzSpeed>,
    ) -> Result<(), PtzError> {
        self.check_profile(profile_token)?;
        if !self.capabilities.moves.absolute || !self.capabilities.axes.has_any_axis() {
            return Err(PtzError::Unsupported);
        }
        position.validate()?;
        Self::validate_speed(speed)?;
        let mut state = self.lock_state();
        if self.capabilities.axes.pan_tilt {
            state.position.pan = normalize_zero(position.pan.clamp(-1.0, 1.0));
            state.position.tilt = normalize_zero(position.tilt.clamp(-1.0, 1.0));
        }
        if self.capabilities.axes.zoom {
            state.position.zoom = normalize_zero(position.zoom.clamp(0.0, 1.0));
        }
        state.stop_axes(self.capabilities.axes.pan_tilt, self.capabilities.axes.zoom);
        Ok(())
    }

    fn relative_move(
        &self, profile_token: &str, translation: PtzTranslation, speed: Option<PtzSpeed>,
    ) -> Result<(), PtzError> {
        self.check_profile(profile_token)?;
        if !self.capabilities.moves.relative || !self.capabilities.axes.has_any_axis() {
            return Err(PtzError::Unsupported);
        }
        translation.validate()?;
        Self::validate_speed(speed)?;
        let mut state = self.lock_state();
        if self.capabilities.axes.pan_tilt {
            state.position.pan =
                normalize_zero((state.position.pan + translation.pan).clamp(-1.0, 1.0));
            state.position.tilt =
                normalize_zero((state.position.tilt + translation.tilt).clamp(-1.0, 1.0));
        }
        if self.capabilities.axes.zoom {
            state.position.zoom =
                normalize_zero((state.position.zoom + translation.zoom).clamp(0.0, 1.0));
        }
        state.stop_axes(self.capabilities.axes.pan_tilt, self.capabilities.axes.zoom);
        Ok(())
    }

    fn continuous_move(
        &self, profile_token: &str, velocity: PtzVelocity, _timeout: Option<Duration>,
    ) -> Result<(), PtzError> {
        self.check_profile(profile_token)?;
        if !self.capabilities.moves.continuous || !self.capabilities.axes.has_any_axis() {
            return Err(PtzError::Unsupported);
        }
        velocity.validate()?;
        let mut state = self.lock_state();
        if self.capabilities.axes.pan_tilt {
            state.velocity.pan = normalize_zero(velocity.pan.clamp(-1.0, 1.0));
            state.velocity.tilt = normalize_zero(velocity.tilt.clamp(-1.0, 1.0));
            state.pan_tilt_status = if state.velocity.pan != 0.0 || state.velocity.tilt != 0.0 {
                PtzMoveStatus::Moving
            } else {
                PtzMoveStatus::Idle
            };
        }
        if self.capabilities.axes.zoom {
            state.velocity.zoom = normalize_zero(velocity.zoom.clamp(-1.0, 1.0));
            state.zoom_status = if state.velocity.zoom == 0.0 {
                PtzMoveStatus::Idle
            } else {
                PtzMoveStatus::Moving
            };
        }
        Ok(())
    }

    fn stop(&self, profile_token: &str, pan_tilt: bool, zoom: bool) -> Result<(), PtzError> {
        self.check_profile(profile_token)?;
        self.lock_state().stop_axes(pan_tilt, zoom);
        Ok(())
    }

    fn presets(&self, profile_token: &str) -> Result<Vec<PtzPreset>, PtzError> {
        self.check_profile(profile_token)?;
        if self.capabilities.effective_max_presets() == 0 {
            return Err(PtzError::Unsupported);
        }
        Ok(self.lock_state().presets.clone())
    }

    fn set_preset(
        &self, profile_token: &str, name: Option<&str>, token: Option<&str>,
    ) -> Result<String, PtzError> {
        self.check_profile(profile_token)?;
        let max_presets = self.capabilities.effective_max_presets();
        if max_presets == 0 {
            return Err(PtzError::Unsupported);
        }
        if let Some(raw_token) = token {
            check_token("PresetToken", raw_token)?;
        }
        if let Some(raw_name) = name {
            check_label(raw_name)?;
        }

        let mut state = self.lock_state();
        let current_position = state.position;
        if let Some(existing_token) = token
            && let Some(existing) = state
                .presets
                .iter_mut()
                .find(|preset| preset.token == existing_token)
        {
            existing.position = current_position;
            if let Some(new_name) = name {
                new_name.clone_into(&mut existing.name);
            }
            return Ok(existing.token.clone());
        }

        if state.presets.len() >= max_presets {
            return Err(PtzError::TooManyPresets { max: max_presets });
        }

        let assigned_token = if let Some(explicit) = token {
            explicit.to_owned()
        } else {
            loop {
                let candidate = format!("preset_{}", state.next_preset_id);
                state.next_preset_id = state.next_preset_id.saturating_add(1);
                if !state.presets.iter().any(|p| p.token == candidate) {
                    break candidate;
                }
            }
        };
        let assigned_name = name.unwrap_or(&assigned_token).to_owned();
        let preset = PtzPreset {
            token: assigned_token.clone(),
            name: assigned_name,
            position: current_position,
        };
        state.presets.push(preset);
        Ok(assigned_token)
    }

    fn goto_preset(
        &self, profile_token: &str, preset_token: &str, speed: Option<PtzSpeed>,
    ) -> Result<(), PtzError> {
        self.check_preset_op(profile_token, preset_token)?;
        Self::validate_speed(speed)?;
        let mut state = self.lock_state();
        let target = state
            .presets
            .iter()
            .find(|preset| preset.token == preset_token)
            .map(PtzPreset::position)
            .ok_or(PtzError::NoPreset)?;
        state.position = target;
        state.stop_axes(true, true);
        Ok(())
    }

    fn remove_preset(&self, profile_token: &str, preset_token: &str) -> Result<(), PtzError> {
        self.check_preset_op(profile_token, preset_token)?;
        let mut state = self.lock_state();
        let pos = state
            .presets
            .iter()
            .position(|preset| preset.token == preset_token)
            .ok_or(PtzError::NoPreset)?;
        state.presets.remove(pos);
        Ok(())
    }
}

fn require_token(op: &Element, child_name: &'static str) -> Result<String, PtzError> {
    let el =
        non_nil_child(op, child_name).ok_or(PtzError::MissingArgument { field: child_name })?;
    let raw = el.text.trim();
    check_token(child_name, raw)?;
    Ok(raw.to_owned())
}

fn parse_attr_in_range(
    el: &Element, attr: &'static str, field: &'static str, min: f32, max: f32,
) -> Result<f32, PtzError> {
    let raw = el
        .attribute(attr)
        .ok_or(PtzError::MissingArgument { field })?;
    let value = parse_finite_f32(raw).ok_or(PtzError::InvalidNumber { field })?;
    check_range(field, value, min, max)
}

fn parse_pan_tilt_attrs(
    parent: &Element, pan_field: &'static str, tilt_field: &'static str, min: f32, max: f32,
) -> Result<Option<(f32, f32)>, PtzError> {
    let Some(pt) = non_nil_child(parent, "PanTilt") else {
        return Ok(None);
    };
    let x = parse_attr_in_range(pt, "x", pan_field, min, max)?;
    let y = parse_attr_in_range(pt, "y", tilt_field, min, max)?;
    Ok(Some((x, y)))
}

fn parse_zoom_attr(
    parent: &Element, zoom_field: &'static str, min: f32, max: f32,
) -> Result<Option<f32>, PtzError> {
    let Some(zoom) = non_nil_child(parent, "Zoom") else {
        return Ok(None);
    };
    let x = parse_attr_in_range(zoom, "x", zoom_field, min, max)?;
    Ok(Some(x))
}

fn parse_optional_speed(op: &Element) -> Result<Option<PtzSpeed>, PtzError> {
    let Some(speed_el) = non_nil_child(op, "Speed") else {
        return Ok(None);
    };
    let pan_tilt = parse_pan_tilt_attrs(speed_el, "speed.pan", "speed.tilt", 0.0, 1.0)?;
    let zoom = parse_zoom_attr(speed_el, "speed.zoom", 0.0, 1.0)?;
    if pan_tilt.is_none() && zoom.is_none() {
        return Err(PtzError::MissingArgument { field: "Speed" });
    }
    let (pan, tilt) = pan_tilt.unwrap_or((1.0, 1.0));
    let zoom = zoom.unwrap_or(1.0);
    Ok(Some(PtzSpeed { pan, tilt, zoom }))
}

fn parse_ptz_bool(op: &Element, child_name: &'static str, default: bool) -> Result<bool, PtzError> {
    parse_optional_bool(op, child_name, default)
        .ok_or(PtzError::InvalidBoolean { field: child_name })
}

fn parse_signed_vector(
    op: &Element, container: &'static str, pan_field: &'static str, tilt_field: &'static str,
    zoom_field: &'static str,
) -> Result<(f32, f32, f32), PtzError> {
    let vec_el =
        non_nil_child(op, container).ok_or(PtzError::MissingArgument { field: container })?;
    let pan_tilt = parse_pan_tilt_attrs(vec_el, pan_field, tilt_field, -1.0, 1.0)?;
    let zoom = parse_zoom_attr(vec_el, zoom_field, -1.0, 1.0)?;
    if pan_tilt.is_none() && zoom.is_none() {
        return Err(PtzError::MissingArgument { field: container });
    }
    let (pan, tilt) = pan_tilt.unwrap_or((0.0, 0.0));
    Ok((pan, tilt, zoom.unwrap_or(0.0)))
}

fn parse_absolute_move(op: &Element) -> Result<PtzRequest, PtzError> {
    let profile_token = require_token(op, "ProfileToken")?;
    let pos_el =
        non_nil_child(op, "Position").ok_or(PtzError::MissingArgument { field: "Position" })?;
    let pan_tilt = parse_pan_tilt_attrs(pos_el, "pan", "tilt", -1.0, 1.0)?;
    let zoom = parse_zoom_attr(pos_el, "zoom", 0.0, 1.0)?;
    let target = match (pan_tilt, zoom) {
        (Some((pan, tilt)), Some(zoom)) => PtzTarget::Full(PtzPosition { pan, tilt, zoom }),
        (Some((pan, tilt)), None) => PtzTarget::PanTilt { pan, tilt },
        (None, Some(zoom)) => PtzTarget::Zoom { zoom },
        (None, None) => return Err(PtzError::MissingArgument { field: "Position" }),
    };
    let speed = parse_optional_speed(op)?;
    Ok(PtzRequest::AbsoluteMove {
        profile_token,
        target,
        speed,
    })
}

fn parse_relative_move(op: &Element) -> Result<PtzRequest, PtzError> {
    let profile_token = require_token(op, "ProfileToken")?;
    let (pan, tilt, zoom) = parse_signed_vector(
        op,
        "Translation",
        "translation.pan",
        "translation.tilt",
        "translation.zoom",
    )?;
    let speed = parse_optional_speed(op)?;
    Ok(PtzRequest::RelativeMove {
        profile_token,
        translation: PtzTranslation { pan, tilt, zoom },
        speed,
    })
}

fn parse_continuous_move(op: &Element) -> Result<PtzRequest, PtzError> {
    let profile_token = require_token(op, "ProfileToken")?;
    let (pan, tilt, zoom) = parse_signed_vector(
        op,
        "Velocity",
        "velocity.pan",
        "velocity.tilt",
        "velocity.zoom",
    )?;
    let timeout = match optional_child_text(op, "Timeout") {
        Some(raw) => Some(parse_xs_duration(raw).map_err(|_| PtzError::InvalidTimeout)?),
        None => None,
    };
    Ok(PtzRequest::ContinuousMove {
        profile_token,
        velocity: PtzVelocity { pan, tilt, zoom },
        timeout,
    })
}

fn parse_set_preset(op: &Element) -> Result<PtzRequest, PtzError> {
    let profile_token = require_token(op, "ProfileToken")?;
    let preset_name = match non_nil_child(op, "PresetName") {
        Some(el) if !el.text.is_empty() => {
            let raw = el.text.trim();
            check_label(raw)?;
            Some(raw.to_owned())
        }
        _ => None,
    };
    let preset_token = match non_nil_child(op, "PresetToken") {
        Some(el) if !el.text.is_empty() => {
            let raw = el.text.trim();
            check_token("PresetToken", raw)?;
            Some(raw.to_owned())
        }
        _ => None,
    };
    Ok(PtzRequest::SetPreset {
        profile_token,
        preset_name,
        preset_token,
    })
}

/// Parse an already-unwrapped SOAP `Body` operation element into a [`PtzRequest`].
pub(crate) fn parse_ptz_element(op: &Element) -> Result<PtzRequest, PtzFault> {
    if op.namespace.as_deref() != Some(NS_PTZ) {
        return Err(Fault::action_not_supported());
    }
    let parsed = match op.name.as_str() {
        "GetServiceCapabilities" => Ok(PtzRequest::GetServiceCapabilities),
        "GetConfigurations" => Ok(PtzRequest::GetConfigurations),
        "GetConfiguration" => Ok(PtzRequest::GetConfiguration {
            configuration_token: require_token(op, "PTZConfigurationToken")?,
        }),
        "GetConfigurationOptions" => Ok(PtzRequest::GetConfigurationOptions {
            configuration_token: require_token(op, "ConfigurationToken")?,
        }),
        "GetNodes" => Ok(PtzRequest::GetNodes),
        "GetNode" => Ok(PtzRequest::GetNode {
            node_token: require_token(op, "NodeToken")?,
        }),
        "GetStatus" => Ok(PtzRequest::GetStatus {
            profile_token: require_token(op, "ProfileToken")?,
        }),
        "AbsoluteMove" => parse_absolute_move(op),
        "RelativeMove" => parse_relative_move(op),
        "ContinuousMove" => parse_continuous_move(op),
        "Stop" => Ok(PtzRequest::Stop {
            profile_token: require_token(op, "ProfileToken")?,
            pan_tilt: parse_ptz_bool(op, "PanTilt", true)?,
            zoom: parse_ptz_bool(op, "Zoom", true)?,
        }),
        "GetPresets" => Ok(PtzRequest::GetPresets {
            profile_token: require_token(op, "ProfileToken")?,
        }),
        "SetPreset" => parse_set_preset(op),
        "GotoPreset" => Ok(PtzRequest::GotoPreset {
            profile_token: require_token(op, "ProfileToken")?,
            preset_token: require_token(op, "PresetToken")?,
            speed: parse_optional_speed(op)?,
        }),
        "RemovePreset" => Ok(PtzRequest::RemovePreset {
            profile_token: require_token(op, "ProfileToken")?,
            preset_token: require_token(op, "PresetToken")?,
        }),
        _ => return Err(Fault::action_not_supported()),
    };
    parsed.map_err(PtzFault::from)
}

/// Parse raw SOAP 1.2 request bytes into a validated [`PtzRequest`].
///
/// Total: returns [`PtzFault`] for every malformed, out-of-range, or hostile input and never
/// panics.
///
/// # Errors
///
/// Returns [`PtzFault`] on XML/SOAP framing errors, unsupported actions, missing arguments, or
/// out-of-range numeric fields.
pub fn parse_ptz_request(body: &[u8]) -> Result<PtzRequest, PtzFault> {
    let env = parse_soap_envelope(body)?;
    parse_ptz_element(&env.operation)
}

/// PTZ service `<tptz:Capabilities>` XML element, shared between `GetServices` and
/// `GetServiceCapabilities`.
pub(crate) fn capabilities_xml() -> &'static str {
    r#"<tptz:Capabilities xmlns:tptz="http://www.onvif.org/ver20/ptz/wsdl" EFlip="false" Reverse="false" GetCompatibleConfigurations="false" MoveStatus="true" StatusPosition="true"/>"#
}

const fn supports_continuous_move(caps: PtzCapabilities) -> bool {
    caps.moves.continuous && caps.axes.has_any_axis()
}

pub(crate) fn ptz_configuration_xml(tag: &str, controller: &dyn PtzController) -> String {
    let caps = controller.capabilities();
    let cfg_token = escape(controller.configuration_token());
    let node_token = escape(controller.node_token());
    let mut xml = format!(
        r#"<{tag} token="{cfg_token}"><tt:Name>ptz_config</tt:Name><tt:UseCount>1</tt:UseCount><tt:NodeToken>{node_token}</tt:NodeToken>"#,
    );
    if caps.moves.absolute && caps.axes.pan_tilt {
        let _ = write!(
            xml,
            "<tt:DefaultAbsolutePantTiltPositionSpace>{SPACE_ABS_PAN_TILT}</tt:DefaultAbsolutePantTiltPositionSpace>"
        );
    }
    if caps.moves.absolute && caps.axes.zoom {
        let _ = write!(
            xml,
            "<tt:DefaultAbsoluteZoomPositionSpace>{SPACE_ABS_ZOOM}</tt:DefaultAbsoluteZoomPositionSpace>"
        );
    }
    if caps.moves.relative && caps.axes.pan_tilt {
        let _ = write!(
            xml,
            "<tt:DefaultRelativePanTiltTranslationSpace>{SPACE_REL_PAN_TILT}</tt:DefaultRelativePanTiltTranslationSpace>"
        );
    }
    if caps.moves.relative && caps.axes.zoom {
        let _ = write!(
            xml,
            "<tt:DefaultRelativeZoomTranslationSpace>{SPACE_REL_ZOOM}</tt:DefaultRelativeZoomTranslationSpace>"
        );
    }
    if caps.moves.continuous && caps.axes.pan_tilt {
        let _ = write!(
            xml,
            "<tt:DefaultContinuousPanTiltVelocitySpace>{SPACE_VEL_PAN_TILT}</tt:DefaultContinuousPanTiltVelocitySpace>"
        );
    }
    if caps.moves.continuous && caps.axes.zoom {
        let _ = write!(
            xml,
            "<tt:DefaultContinuousZoomVelocitySpace>{SPACE_VEL_ZOOM}</tt:DefaultContinuousZoomVelocitySpace>"
        );
    }
    if supports_continuous_move(caps) {
        xml.push_str("<tt:DefaultPTZTimeout>PT10S</tt:DefaultPTZTimeout>");
    }
    if caps.axes.pan_tilt {
        xml.push_str("<tt:PanTiltLimits>");
        write_space_2d(&mut xml, "Range", SPACE_ABS_PAN_TILT, -1, 1);
        xml.push_str("</tt:PanTiltLimits>");
    }
    if caps.axes.zoom {
        xml.push_str("<tt:ZoomLimits>");
        write_space_1d(&mut xml, "Range", SPACE_ABS_ZOOM, 0, 1);
        xml.push_str("</tt:ZoomLimits>");
    }
    let _ = write!(xml, "</{tag}>");
    xml
}

fn write_space_2d(out: &mut String, tag: &str, uri: &str, min: i8, max: i8) {
    let _ = write!(
        out,
        "<tt:{tag}><tt:URI>{uri}</tt:URI>\
         <tt:XRange><tt:Min>{min}</tt:Min><tt:Max>{max}</tt:Max></tt:XRange>\
         <tt:YRange><tt:Min>{min}</tt:Min><tt:Max>{max}</tt:Max></tt:YRange></tt:{tag}>"
    );
}

fn write_space_1d(out: &mut String, tag: &str, uri: &str, min: i8, max: i8) {
    let _ = write!(
        out,
        "<tt:{tag}><tt:URI>{uri}</tt:URI>\
         <tt:XRange><tt:Min>{min}</tt:Min><tt:Max>{max}</tt:Max></tt:XRange></tt:{tag}>"
    );
}

fn supported_spaces_xml(caps: PtzCapabilities) -> String {
    let mut spaces = String::new();
    if caps.moves.absolute && caps.axes.pan_tilt {
        write_space_2d(
            &mut spaces,
            "AbsolutePanTiltPositionSpace",
            SPACE_ABS_PAN_TILT,
            -1,
            1,
        );
    }
    if caps.moves.absolute && caps.axes.zoom {
        write_space_1d(
            &mut spaces,
            "AbsoluteZoomPositionSpace",
            SPACE_ABS_ZOOM,
            0,
            1,
        );
    }
    if caps.moves.relative && caps.axes.pan_tilt {
        write_space_2d(
            &mut spaces,
            "RelativePanTiltTranslationSpace",
            SPACE_REL_PAN_TILT,
            -1,
            1,
        );
    }
    if caps.moves.relative && caps.axes.zoom {
        write_space_1d(
            &mut spaces,
            "RelativeZoomTranslationSpace",
            SPACE_REL_ZOOM,
            -1,
            1,
        );
    }
    if caps.moves.continuous && caps.axes.pan_tilt {
        write_space_2d(
            &mut spaces,
            "ContinuousPanTiltVelocitySpace",
            SPACE_VEL_PAN_TILT,
            -1,
            1,
        );
    }
    if caps.moves.continuous && caps.axes.zoom {
        write_space_1d(
            &mut spaces,
            "ContinuousZoomVelocitySpace",
            SPACE_VEL_ZOOM,
            -1,
            1,
        );
    }
    if (caps.moves.absolute || caps.moves.relative) && caps.axes.pan_tilt {
        write_space_1d(&mut spaces, "PanTiltSpeedSpace", SPACE_SPEED_PAN_TILT, 0, 1);
    }
    if (caps.moves.absolute || caps.moves.relative) && caps.axes.zoom {
        write_space_1d(&mut spaces, "ZoomSpeedSpace", SPACE_SPEED_ZOOM, 0, 1);
    }
    spaces
}

fn ptz_node_xml(controller: &dyn PtzController) -> String {
    let caps = controller.capabilities();
    let node_token = escape(controller.node_token());
    let spaces = supported_spaces_xml(caps);
    format!(
        r#"<tptz:PTZNode token="{node_token}" FixedHomePosition="false"><tt:Name>ptz_node</tt:Name><tt:SupportedPTZSpaces>{spaces}</tt:SupportedPTZSpaces><tt:MaximumNumberOfPresets>{}</tt:MaximumNumberOfPresets><tt:HomeSupported>false</tt:HomeSupported></tptz:PTZNode>"#,
        caps.effective_max_presets(),
    )
}

// `onvif.xsd` makes `tt:PTZConfigurationOptions/tt:PTZTimeout` mandatory (implicit
// `minOccurs="1"`), so always emit the default advisory `PT1S..=PT60S` range
// (`parse_continuous_move` accepts any non-negative fixed-length `xs:duration`).
fn ptz_configuration_options_xml(controller: &dyn PtzController) -> String {
    let spaces = supported_spaces_xml(controller.capabilities());
    format!(
        "<tptz:PTZConfigurationOptions><tt:Spaces>{spaces}</tt:Spaces><tt:PTZTimeout><tt:Min>PT1S</tt:Min><tt:Max>PT60S</tt:Max></tt:PTZTimeout></tptz:PTZConfigurationOptions>"
    )
}

fn position_xml(tag: &str, pos: PtzPosition) -> String {
    format!(
        r#"<{tag}><tt:PanTilt x="{pan}" y="{tilt}" space="{SPACE_ABS_PAN_TILT}"/><tt:Zoom x="{zoom}" space="{SPACE_ABS_ZOOM}"/></{tag}>"#,
        pan = normalize_zero(pos.pan),
        tilt = normalize_zero(pos.tilt),
        zoom = normalize_zero(pos.zoom),
    )
}

fn empty_ptz_response(tag: &str) -> String {
    format!(r#"<tptz:{tag} xmlns:tptz="{NS_PTZ}"/>"#)
}

fn format_status_response(status: PtzStatus) -> String {
    format!(
        r#"<tptz:GetStatusResponse xmlns:tptz="{NS_PTZ}"><tptz:PTZStatus>{}<tt:MoveStatus><tt:PanTilt>{}</tt:PanTilt><tt:Zoom>{}</tt:Zoom></tt:MoveStatus><tt:UtcTime>{}</tt:UtcTime></tptz:PTZStatus></tptz:GetStatusResponse>"#,
        position_xml("tt:Position", status.position),
        status.pan_tilt_status.as_str(),
        status.zoom_status.as_str(),
        format_datetime(status.utc_time_secs),
    )
}

fn dispatch_absolute_move(
    profile_token: &str, target: PtzTarget, speed: Option<PtzSpeed>, controller: &dyn PtzController,
) -> Result<String, PtzFault> {
    let caps = controller.capabilities();
    let position = match target {
        PtzTarget::Full(pos) => pos,
        PtzTarget::PanTilt { pan, tilt } => {
            let zoom = if caps.moves.absolute && caps.axes.zoom {
                controller.status(profile_token)?.position.zoom
            } else {
                0.0
            };
            PtzPosition { pan, tilt, zoom }
        }
        PtzTarget::Zoom { zoom } => {
            let (pan, tilt) = if caps.moves.absolute && caps.axes.pan_tilt {
                let current = controller.status(profile_token)?.position;
                (current.pan, current.tilt)
            } else {
                (0.0, 0.0)
            };
            PtzPosition { pan, tilt, zoom }
        }
    };
    controller.absolute_move(profile_token, position, speed)?;
    Ok(empty_ptz_response("AbsoluteMoveResponse"))
}

fn format_presets_response(presets: &[PtzPreset]) -> String {
    let mut items = String::new();
    for preset in presets.iter().take(MAX_PRESETS) {
        let _ = write!(
            items,
            r#"<tptz:Preset token="{}"><tt:Name>{}</tt:Name>{}</tptz:Preset>"#,
            escape(preset.token()),
            escape(preset.name()),
            position_xml("tt:PTZPosition", preset.position()),
        );
    }
    format!(r#"<tptz:GetPresetsResponse xmlns:tptz="{NS_PTZ}">{items}</tptz:GetPresetsResponse>"#)
}

fn ptz_response(tag: &str, inner: &str) -> String {
    format!(r#"<tptz:{tag} xmlns:tptz="{NS_PTZ}">{inner}</tptz:{tag}>"#)
}

fn check_config_token(controller: &dyn PtzController, token: &str) -> Result<(), PtzFault> {
    if token != controller.configuration_token() {
        return Err(PtzError::NoConfig.into());
    }
    Ok(())
}

fn dispatch_get_configuration(
    token: &str, controller: &dyn PtzController,
) -> Result<String, PtzFault> {
    check_config_token(controller, token)?;
    Ok(ptz_response(
        "GetConfigurationResponse",
        &ptz_configuration_xml("tptz:PTZConfiguration", controller),
    ))
}

fn dispatch_get_configuration_options(
    token: &str, controller: &dyn PtzController,
) -> Result<String, PtzFault> {
    check_config_token(controller, token)?;
    Ok(ptz_response(
        "GetConfigurationOptionsResponse",
        &ptz_configuration_options_xml(controller),
    ))
}

fn dispatch_get_node(token: &str, controller: &dyn PtzController) -> Result<String, PtzFault> {
    if token != controller.node_token() {
        return Err(PtzError::NoNode.into());
    }
    Ok(ptz_response("GetNodeResponse", &ptz_node_xml(controller)))
}

fn dispatch_set_preset(
    profile_token: &str, preset_name: Option<&str>, preset_token: Option<&str>,
    controller: &dyn PtzController,
) -> Result<String, PtzFault> {
    let assigned = controller.set_preset(profile_token, preset_name, preset_token)?;
    Ok(ptz_response(
        "SetPresetResponse",
        &format!("<tptz:PresetToken>{}</tptz:PresetToken>", escape(&assigned)),
    ))
}

/// Dispatch a parsed [`PtzRequest`] against `controller`, returning the inner SOAP body XML.
pub(crate) fn dispatch_ptz_request(
    request: PtzRequest, controller: &dyn PtzController,
) -> Result<String, PtzFault> {
    match request {
        PtzRequest::GetServiceCapabilities => Ok(ptz_response(
            "GetServiceCapabilitiesResponse",
            capabilities_xml(),
        )),
        PtzRequest::GetConfigurations => Ok(ptz_response(
            "GetConfigurationsResponse",
            &ptz_configuration_xml("tptz:PTZConfiguration", controller),
        )),
        PtzRequest::GetConfiguration {
            configuration_token,
        } => dispatch_get_configuration(&configuration_token, controller),
        PtzRequest::GetConfigurationOptions {
            configuration_token,
        } => dispatch_get_configuration_options(&configuration_token, controller),
        PtzRequest::GetNodes => Ok(ptz_response("GetNodesResponse", &ptz_node_xml(controller))),
        PtzRequest::GetNode { node_token } => dispatch_get_node(&node_token, controller),
        PtzRequest::GetStatus { profile_token } => {
            Ok(format_status_response(controller.status(&profile_token)?))
        }
        PtzRequest::AbsoluteMove {
            profile_token,
            target,
            speed,
        } => dispatch_absolute_move(&profile_token, target, speed, controller),
        PtzRequest::RelativeMove {
            profile_token,
            translation,
            speed,
        } => {
            controller.relative_move(&profile_token, translation, speed)?;
            Ok(empty_ptz_response("RelativeMoveResponse"))
        }
        PtzRequest::ContinuousMove {
            profile_token,
            velocity,
            timeout,
        } => {
            controller.continuous_move(&profile_token, velocity, timeout)?;
            Ok(empty_ptz_response("ContinuousMoveResponse"))
        }
        PtzRequest::Stop {
            profile_token,
            pan_tilt,
            zoom,
        } => {
            controller.stop(&profile_token, pan_tilt, zoom)?;
            Ok(empty_ptz_response("StopResponse"))
        }
        PtzRequest::GetPresets { profile_token } => Ok(format_presets_response(
            &controller.presets(&profile_token)?,
        )),
        PtzRequest::SetPreset {
            profile_token,
            preset_name,
            preset_token,
        } => dispatch_set_preset(
            &profile_token,
            preset_name.as_deref(),
            preset_token.as_deref(),
            controller,
        ),
        PtzRequest::GotoPreset {
            profile_token,
            preset_token,
            speed,
        } => {
            controller.goto_preset(&profile_token, &preset_token, speed)?;
            Ok(empty_ptz_response("GotoPresetResponse"))
        }
        PtzRequest::RemovePreset {
            profile_token,
            preset_token,
        } => {
            controller.remove_preset(&profile_token, &preset_token)?;
            Ok(empty_ptz_response("RemovePresetResponse"))
        }
    }
}

/// Parse and execute a raw SOAP 1.2 ONVIF PTZ request against `controller`, returning a complete
/// SOAP 1.2 XML response envelope.
///
/// Total: never panics on arbitrary bytes.
///
/// # Errors
///
/// Returns [`PtzFault`] for malformed XML, unsupported actions, invalid arguments, or controller
/// failures.
pub fn handle_ptz_request(body: &[u8], controller: &dyn PtzController) -> Result<String, PtzFault> {
    let request = parse_ptz_request(body)?;
    let inner = dispatch_ptz_request(request, controller)?;
    Ok(envelope(&inner))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onvif::soap::{Envelope, FaultCode, NS_DEVICE, NS_SCHEMA, NS_SOAP12, SoapLimits};
    use proptest::prelude::*;

    fn ptz_envelope(body: &str) -> String {
        format!(
            r#"<s:Envelope xmlns:s="{NS_SOAP12}" xmlns:tptz="{NS_PTZ}" xmlns:tt="{NS_SCHEMA}" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><s:Body>{body}</s:Body></s:Envelope>"#
        )
    }

    fn parse_response(xml: &str) -> Envelope {
        Envelope::parse(xml.as_bytes(), &SoapLimits::default()).unwrap()
    }

    #[test]
    fn validates_domain_types_and_bounds() {
        let pos = PtzPosition::new(-0.0, 0.5, 0.25).unwrap();
        assert_eq!(pos.pan.to_bits(), 0.0_f32.to_bits());
        pos.validate().unwrap();
        assert!(PtzPosition::new(f32::NAN, 0.0, 0.0).is_err());
        assert!(PtzPosition::new(f32::INFINITY, 0.0, 0.0).is_err());
        assert!(PtzPosition::new(-1.1, 0.0, 0.0).is_err());
        assert!(PtzPosition::new(0.0, 1.1, 0.0).is_err());
        assert!(PtzPosition::new(0.0, 0.0, -0.1).is_err());
        assert!(PtzPosition::new(0.0, 0.0, 1.1).is_err());

        let tr = PtzTranslation::new(-0.5, 0.5, -1.0).unwrap();
        tr.validate().unwrap();
        assert!(PtzTranslation::new(1.5, 0.0, 0.0).is_err());

        let vel = PtzVelocity::new(-1.0, 1.0, -0.5).unwrap();
        vel.validate().unwrap();
        assert!(PtzVelocity::new(0.0, f32::NEG_INFINITY, 0.0).is_err());

        let speed = PtzSpeed::default();
        speed.validate().unwrap();
        assert!(PtzSpeed::new(-0.1, 0.5, 0.5).is_err());
        assert!(PtzSpeed::new(0.5, 0.5, 1.5).is_err());

        assert_eq!(PtzMoveStatus::Idle.as_str(), "IDLE");
        assert_eq!(PtzMoveStatus::Moving.as_str(), "MOVING");
        assert_eq!(PtzMoveStatus::Unknown.as_str(), "UNKNOWN");

        let preset = PtzPreset::new("p1", "Front Door", pos).unwrap();
        assert_eq!(preset.token(), "p1");
        assert_eq!(preset.name(), "Front Door");
        assert_eq!(preset.position(), pos);
        assert!(PtzPreset::new("bad token", "Door", pos).is_err());
        assert!(PtzPreset::new("p1", "bad\nname", pos).is_err());

        let capped = PtzCapabilities {
            max_presets: 99,
            ..PtzCapabilities::default()
        };
        assert_eq!(capped.effective_max_presets(), MAX_PRESETS);
    }

    #[test]
    fn configurations_nodes_and_status_round_trip() {
        let controller = FakePtzController::default()
            .with_allowed_profiles(vec!["main".to_owned()])
            .with_utc_time(1_735_689_600);
        assert!(format!("{controller:?}").contains("FakePtzState"));

        let cfgs = handle_ptz_request(
            ptz_envelope("<tptz:GetConfigurations/>").as_bytes(),
            &controller,
        )
        .unwrap();
        let cfgs_env = parse_response(&cfgs);
        assert!(cfgs_env.operation.is(NS_PTZ, "GetConfigurationsResponse"));
        assert_eq!(
            cfgs_env
                .operation
                .child("PTZConfiguration")
                .unwrap()
                .attribute("token"),
            Some(DEFAULT_CONFIG_TOKEN)
        );

        let cfg = handle_ptz_request(
            ptz_envelope(&format!(
                "<tptz:GetConfiguration><tptz:PTZConfigurationToken>{DEFAULT_CONFIG_TOKEN}</tptz:PTZConfigurationToken></tptz:GetConfiguration>"
            ))
            .as_bytes(),
            &controller,
        )
        .unwrap();
        assert!(
            parse_response(&cfg)
                .operation
                .is(NS_PTZ, "GetConfigurationResponse")
        );

        let bad_cfg = handle_ptz_request(
            ptz_envelope(
                "<tptz:GetConfiguration><tptz:PTZConfigurationToken>missing</tptz:PTZConfigurationToken></tptz:GetConfiguration>",
            )
            .as_bytes(),
            &controller,
        )
        .unwrap_err();
        assert_eq!(bad_cfg.http_status(), 400);
        assert!(bad_cfg.to_envelope().contains("ter:NoConfig"));

        let nodes =
            handle_ptz_request(ptz_envelope("<tptz:GetNodes/>").as_bytes(), &controller).unwrap();
        let nodes_env = parse_response(&nodes);
        assert!(nodes_env.operation.is(NS_PTZ, "GetNodesResponse"));
        assert!(nodes.contains("<tt:MaximumNumberOfPresets>16</tt:MaximumNumberOfPresets>"));

        let node = handle_ptz_request(
            ptz_envelope(&format!(
                "<tptz:GetNode><tptz:NodeToken>{DEFAULT_NODE_TOKEN}</tptz:NodeToken></tptz:GetNode>"
            ))
            .as_bytes(),
            &controller,
        )
        .unwrap();
        assert!(
            parse_response(&node)
                .operation
                .is(NS_PTZ, "GetNodeResponse")
        );

        let bad_node = handle_ptz_request(
            ptz_envelope("<tptz:GetNode><tptz:NodeToken>wrong</tptz:NodeToken></tptz:GetNode>")
                .as_bytes(),
            &controller,
        )
        .unwrap_err();
        assert!(bad_node.to_envelope().contains("ter:NoEntity"));

        let status = handle_ptz_request(
            ptz_envelope(
                "<tptz:GetStatus><tptz:ProfileToken>main</tptz:ProfileToken></tptz:GetStatus>",
            )
            .as_bytes(),
            &controller,
        )
        .unwrap();
        let status_env = parse_response(&status);
        assert!(status_env.operation.is(NS_PTZ, "GetStatusResponse"));
        assert!(status.contains("2025-01-01T00:00:00Z"));
        assert!(status.contains("<tt:PanTilt>IDLE</tt:PanTilt>"));

        let no_profile = handle_ptz_request(
            ptz_envelope(
                "<tptz:GetStatus><tptz:ProfileToken>other</tptz:ProfileToken></tptz:GetStatus>",
            )
            .as_bytes(),
            &controller,
        )
        .unwrap_err();
        assert!(no_profile.to_envelope().contains("ter:NoProfile"));
    }

    #[test]
    fn absolute_relative_continuous_move_and_stop() {
        let controller = FakePtzController::default();

        // Full AbsoluteMove with speed.
        let abs = handle_ptz_request(
            ptz_envelope(
                r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:PanTilt x="0.4" y="-0.5"/><tt:Zoom x="0.6"/></tptz:Position><tptz:Speed><tt:PanTilt x="0.8" y="0.7"/><tt:Zoom x="0.5"/></tptz:Speed></tptz:AbsoluteMove>"#,
            )
            .as_bytes(),
            &controller,
        )
        .unwrap();
        assert!(
            parse_response(&abs)
                .operation
                .is(NS_PTZ, "AbsoluteMoveResponse")
        );
        assert_eq!(
            controller.current_position(),
            PtzPosition {
                pan: 0.4,
                tilt: -0.5,
                zoom: 0.6
            }
        );

        // PanTilt-only AbsoluteMove preserves zoom.
        handle_ptz_request(
            ptz_envelope(
                r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:PanTilt x="-0.2" y="0.3"/></tptz:Position></tptz:AbsoluteMove>"#,
            )
            .as_bytes(),
            &controller,
        )
        .unwrap();
        assert_eq!(
            controller.current_position(),
            PtzPosition {
                pan: -0.2,
                tilt: 0.3,
                zoom: 0.6
            }
        );

        // Zoom-only AbsoluteMove preserves pan/tilt.
        handle_ptz_request(
            ptz_envelope(
                r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:Zoom x="0.9"/></tptz:Position></tptz:AbsoluteMove>"#,
            )
            .as_bytes(),
            &controller,
        )
        .unwrap();
        assert_eq!(
            controller.current_position(),
            PtzPosition {
                pan: -0.2,
                tilt: 0.3,
                zoom: 0.9
            }
        );

        // RelativeMove clamps cleanly to [-1..1] / [0..1].
        let rel = handle_ptz_request(
            ptz_envelope(
                r#"<tptz:RelativeMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Translation><tt:PanTilt x="-0.95" y="0.9"/><tt:Zoom x="0.5"/></tptz:Translation></tptz:RelativeMove>"#,
            )
            .as_bytes(),
            &controller,
        )
        .unwrap();
        assert!(
            parse_response(&rel)
                .operation
                .is(NS_PTZ, "RelativeMoveResponse")
        );
        assert_eq!(
            controller.current_position(),
            PtzPosition {
                pan: -1.0,
                tilt: 1.0,
                zoom: 1.0
            }
        );
    }

    #[test]
    fn continuous_move_and_stop_update_status() {
        let controller = FakePtzController::default();

        // ContinuousMove sets Moving status and velocity; zero velocity returns to Idle.
        let cont = handle_ptz_request(
            ptz_envelope(
                r#"<tptz:ContinuousMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Velocity><tt:PanTilt x="0.3" y="0.0"/><tt:Zoom x="-0.2"/></tptz:Velocity><tptz:Timeout>PT5S</tptz:Timeout></tptz:ContinuousMove>"#,
            )
            .as_bytes(),
            &controller,
        )
        .unwrap();
        assert!(
            parse_response(&cont)
                .operation
                .is(NS_PTZ, "ContinuousMoveResponse")
        );
        assert_eq!(
            controller.current_velocity(),
            PtzVelocity {
                pan: 0.3,
                tilt: 0.0,
                zoom: -0.2
            }
        );
        let st = controller.status("main").unwrap();
        assert_eq!(st.pan_tilt_status, PtzMoveStatus::Moving);
        assert_eq!(st.zoom_status, PtzMoveStatus::Moving);

        // Stop PanTilt only leaves Zoom moving.
        let stop_pt = handle_ptz_request(
            ptz_envelope(
                "<tptz:Stop><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PanTilt>true</tptz:PanTilt><tptz:Zoom>false</tptz:Zoom></tptz:Stop>",
            )
            .as_bytes(),
            &controller,
        )
        .unwrap();
        assert!(
            parse_response(&stop_pt)
                .operation
                .is(NS_PTZ, "StopResponse")
        );
        let st = controller.status("main").unwrap();
        assert_eq!(st.pan_tilt_status, PtzMoveStatus::Idle);
        assert_eq!(st.zoom_status, PtzMoveStatus::Moving);

        // Stop with omitted flags defaults both to true.
        handle_ptz_request(
            ptz_envelope("<tptz:Stop><tptz:ProfileToken>main</tptz:ProfileToken></tptz:Stop>")
                .as_bytes(),
            &controller,
        )
        .unwrap();
        let st = controller.status("main").unwrap();
        assert_eq!(st.pan_tilt_status, PtzMoveStatus::Idle);
        assert_eq!(st.zoom_status, PtzMoveStatus::Idle);

        // Zero continuous velocity leaves both axes Idle.
        handle_ptz_request(
            ptz_envelope(
                r#"<tptz:ContinuousMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Velocity><tt:PanTilt x="0.0" y="0.0"/><tt:Zoom x="0.0"/></tptz:Velocity></tptz:ContinuousMove>"#,
            )
            .as_bytes(),
            &controller,
        )
        .unwrap();
        let st = controller.status("main").unwrap();
        assert_eq!(st.pan_tilt_status, PtzMoveStatus::Idle);
        assert_eq!(st.zoom_status, PtzMoveStatus::Idle);
    }

    #[test]
    fn presets_crud_and_capacity_bounds() {
        let controller = FakePtzController::default();
        controller
            .absolute_move("main", PtzPosition::new(0.25, -0.5, 0.75).unwrap(), None)
            .unwrap();

        // Explicit token collides with auto-generated `preset_1` so auto allocator must skip it.
        let set_explicit = handle_ptz_request(
            ptz_envelope(
                "<tptz:SetPreset><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PresetToken>preset_1</tptz:PresetToken><tptz:PresetName>Desk &amp; Lamp</tptz:PresetName></tptz:SetPreset>",
            )
            .as_bytes(),
            &controller,
        )
        .unwrap();
        assert_eq!(
            parse_response(&set_explicit)
                .operation
                .child_text("PresetToken"),
            Some("preset_1")
        );

        // Update existing preset without changing name, then with new name.
        controller
            .absolute_move("main", PtzPosition::new(0.5, 0.5, 0.2).unwrap(), None)
            .unwrap();
        controller
            .set_preset("main", None, Some("preset_1"))
            .unwrap();
        controller
            .set_preset("main", Some("Desk Updated"), Some("preset_1"))
            .unwrap();

        // Fill remaining 15 slots via auto-allocation (should assign preset_2..preset_16).
        for idx in 2..=MAX_PRESETS {
            let resp = handle_ptz_request(
                ptz_envelope(
                    "<tptz:SetPreset><tptz:ProfileToken>main</tptz:ProfileToken></tptz:SetPreset>",
                )
                .as_bytes(),
                &controller,
            )
            .unwrap();
            assert_eq!(
                parse_response(&resp).operation.child_text("PresetToken"),
                Some(format!("preset_{idx}").as_str())
            );
        }

        // 17th preset fails with TooManyPresets (Receiver fault, HTTP 500).
        let full_err = handle_ptz_request(
            ptz_envelope(
                "<tptz:SetPreset><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PresetName>Overflow</tptz:PresetName></tptz:SetPreset>",
            )
            .as_bytes(),
            &controller,
        )
        .unwrap_err();
        assert_eq!(full_err.http_status(), 500);
        assert!(full_err.to_envelope().contains("ter:TooManyPresets"));

        // GetPresets returns all 16 presets with escaped XML names.
        let list = handle_ptz_request(
            ptz_envelope(
                "<tptz:GetPresets><tptz:ProfileToken>main</tptz:ProfileToken></tptz:GetPresets>",
            )
            .as_bytes(),
            &controller,
        )
        .unwrap();
        let list_env = parse_response(&list);
        assert!(list_env.operation.is(NS_PTZ, "GetPresetsResponse"));
        assert_eq!(list_env.operation.children.len(), MAX_PRESETS);

        // Move away, then GotoPreset returns to stored position.
        controller
            .absolute_move("main", PtzPosition::default(), None)
            .unwrap();
        let goto = handle_ptz_request(
            ptz_envelope(
                r#"<tptz:GotoPreset><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PresetToken>preset_1</tptz:PresetToken><tptz:Speed><tt:Zoom x="0.5"/></tptz:Speed></tptz:GotoPreset>"#,
            )
            .as_bytes(),
            &controller,
        )
        .unwrap();
        assert!(
            parse_response(&goto)
                .operation
                .is(NS_PTZ, "GotoPresetResponse")
        );
        assert_eq!(
            controller.current_position(),
            PtzPosition {
                pan: 0.5,
                tilt: 0.5,
                zoom: 0.2
            }
        );

        // Unknown preset returns ter:NoToken.
        let missing = handle_ptz_request(
            ptz_envelope(
                "<tptz:GotoPreset><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PresetToken>nope</tptz:PresetToken></tptz:GotoPreset>",
            )
            .as_bytes(),
            &controller,
        )
        .unwrap_err();
        assert!(missing.to_envelope().contains("ter:NoToken"));
    }

    #[test]
    fn capability_restrictions_and_disabled_axes() {
        let minimal = FakePtzController::new(PtzCapabilities {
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
        });

        let cfgs = handle_ptz_request(
            ptz_envelope("<tptz:GetConfigurations/>").as_bytes(),
            &minimal,
        )
        .unwrap();
        assert!(!cfgs.contains("PanTiltLimits"));
        assert!(!cfgs.contains("ZoomLimits"));

        let nodes =
            handle_ptz_request(ptz_envelope("<tptz:GetNodes/>").as_bytes(), &minimal).unwrap();
        assert!(nodes.contains("<tt:MaximumNumberOfPresets>0</tt:MaximumNumberOfPresets>"));
        assert!(!nodes.contains("AbsolutePanTiltPositionSpace"));

        assert_eq!(
            minimal.absolute_move("main", PtzPosition::default(), None),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            minimal.relative_move("main", PtzTranslation::default(), None),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            minimal.continuous_move("main", PtzVelocity::default(), None),
            Err(PtzError::Unsupported)
        );
        assert_eq!(minimal.presets("main"), Err(PtzError::Unsupported));
        assert_eq!(
            minimal.set_preset("main", None, None),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            minimal.goto_preset("main", "p1", None),
            Err(PtzError::Unsupported)
        );
    }

    #[test]
    fn disabled_axes_ignore_unsupported_components() {
        // PanTilt-only controller ignores zoom updates, and zoom-only ignores pan/tilt.
        let zoom_only = FakePtzController::new(PtzCapabilities {
            axes: PtzAxes {
                pan_tilt: false,
                zoom: true,
            },
            moves: PtzMoveModes::default(),
            max_presets: 4,
        });
        zoom_only
            .absolute_move("main", PtzPosition::new(0.8, 0.8, 0.5).unwrap(), None)
            .unwrap();
        assert_eq!(
            zoom_only.current_position(),
            PtzPosition {
                pan: 0.0,
                tilt: 0.0,
                zoom: 0.5
            }
        );
        zoom_only
            .relative_move("main", PtzTranslation::new(0.5, 0.5, 0.25).unwrap(), None)
            .unwrap();
        assert_eq!(
            zoom_only.current_position(),
            PtzPosition {
                pan: 0.0,
                tilt: 0.0,
                zoom: 0.75
            }
        );
        zoom_only
            .continuous_move("main", PtzVelocity::new(0.5, 0.5, 0.2).unwrap(), None)
            .unwrap();
        assert_eq!(zoom_only.current_velocity().pan, 0.0);
        assert_eq!(zoom_only.current_velocity().zoom, 0.2);

        let pt_only = FakePtzController::new(PtzCapabilities {
            axes: PtzAxes {
                pan_tilt: true,
                zoom: false,
            },
            moves: PtzMoveModes::default(),
            max_presets: 4,
        });
        pt_only
            .absolute_move("main", PtzPosition::new(0.4, -0.4, 0.9).unwrap(), None)
            .unwrap();
        assert_eq!(pt_only.current_position().zoom, 0.0);
        pt_only
            .relative_move("main", PtzTranslation::new(0.1, 0.1, 0.5).unwrap(), None)
            .unwrap();
        assert_eq!(pt_only.current_position().zoom, 0.0);
        pt_only
            .continuous_move("main", PtzVelocity::new(0.0, 0.5, 0.5).unwrap(), None)
            .unwrap();
        assert_eq!(pt_only.current_velocity().zoom, 0.0);
        assert_eq!(
            pt_only.status("main").unwrap().pan_tilt_status,
            PtzMoveStatus::Moving
        );
    }

    #[test]
    fn rejects_invalid_xml_namespaces_numbers_and_tokens() {
        let controller = FakePtzController::default();

        // Wrong namespace and unknown action -> Receiver / ActionNotSupported.
        let wrong_ns = format!(
            r#"<s:Envelope xmlns:s="{NS_SOAP12}" xmlns:tds="{NS_DEVICE}"><s:Body><tds:GetNodes/></s:Body></s:Envelope>"#
        );
        let err = handle_ptz_request(wrong_ns.as_bytes(), &controller).unwrap_err();
        assert_eq!(err.code, FaultCode::Receiver);
        assert!(err.to_envelope().contains("ter:ActionNotSupported"));

        let unknown_op = ptz_envelope("<tptz:NotARealOperation/>");
        let err = handle_ptz_request(unknown_op.as_bytes(), &controller).unwrap_err();
        assert_eq!(err.code, FaultCode::Receiver);

        // Bad numeric / NaN / inf / out-of-range / missing / bad bool / bad timeout / bad tokens.
        for bad_body in [
            "<tptz:GetStatus/>",
            "<tptz:GetStatus><tptz:ProfileToken>bad space</tptz:ProfileToken></tptz:GetStatus>",
            "<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken></tptz:AbsoluteMove>",
            "<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position/></tptz:AbsoluteMove>",
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:PanTilt x="NaN" y="0"/></tptz:Position></tptz:AbsoluteMove>"#,
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:PanTilt x="inf" y="0"/></tptz:Position></tptz:AbsoluteMove>"#,
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:PanTilt x="2.0" y="0"/></tptz:Position></tptz:AbsoluteMove>"#,
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:PanTilt x="0"/></tptz:Position></tptz:AbsoluteMove>"#,
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:Zoom x="-0.5"/></tptz:Position></tptz:AbsoluteMove>"#,
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:Zoom x="0.5"/></tptz:Position><tptz:Speed/></tptz:AbsoluteMove>"#,
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:Zoom x="0.5"/></tptz:Position><tptz:Speed><tt:Zoom x="2.0"/></tptz:Speed></tptz:AbsoluteMove>"#,
            "<tptz:RelativeMove><tptz:ProfileToken>main</tptz:ProfileToken></tptz:RelativeMove>",
            "<tptz:RelativeMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Translation/></tptz:RelativeMove>",
            "<tptz:ContinuousMove><tptz:ProfileToken>main</tptz:ProfileToken></tptz:ContinuousMove>",
            "<tptz:ContinuousMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Velocity/></tptz:ContinuousMove>",
            r#"<tptz:ContinuousMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Velocity><tt:Zoom x="0.2"/></tptz:Velocity><tptz:Timeout>bad</tptz:Timeout></tptz:ContinuousMove>"#,
            "<tptz:Stop><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PanTilt>maybe</tptz:PanTilt></tptz:Stop>",
            "<tptz:SetPreset><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PresetName>bad\x01</tptz:PresetName></tptz:SetPreset>",
            "<tptz:SetPreset><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PresetToken>bad token</tptz:PresetToken></tptz:SetPreset>",
        ] {
            let err =
                handle_ptz_request(ptz_envelope(bad_body).as_bytes(), &controller).unwrap_err();
            assert_eq!(err.code, FaultCode::Sender, "{bad_body}");
            assert_eq!(err.http_status(), 400, "{bad_body}");
        }

        // Direct controller validation guards.
        assert!(controller.status("bad token").is_err());
        assert!(
            controller
                .set_preset("main", None, Some("bad token"))
                .is_err()
        );
        assert!(
            controller
                .set_preset("main", Some("bad\x00"), None)
                .is_err()
        );
        assert!(controller.goto_preset("main", "bad token", None).is_err());

        // Internal controller error maps to opaque Receiver fault (never leaks internal string).
        let fault = PtzFault::from(PtzError::Controller("secret driver detail".to_owned()));
        assert_eq!(fault.http_status(), 500);
        assert!(!fault.to_envelope().contains("secret driver detail"));
    }

    #[test]
    fn optional_speed_and_timeout_accept_xsi_nil() {
        // Speed accepts xsi:nil="true" and xsi:nil="1" as omitted, while bare <Speed/> and
        // xsi:nil="false" remain rejected.
        for body in [
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:Zoom x="0.5"/></tptz:Position><tptz:Speed xsi:nil="true"/></tptz:AbsoluteMove>"#,
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:Zoom x="0.5"/></tptz:Position><tptz:Speed xmlns:foo="urn:other" foo:nil="false" xsi:nil="true"/></tptz:AbsoluteMove>"#,
            r#"<tptz:RelativeMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Translation><tt:Zoom x="0.2"/></tptz:Translation><tptz:Speed xsi:nil="1"/></tptz:RelativeMove>"#,
            r#"<tptz:GotoPreset><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PresetToken>p1</tptz:PresetToken><tptz:Speed xsi:nil="true"/></tptz:GotoPreset>"#,
        ] {
            let req = parse_ptz_request(ptz_envelope(body).as_bytes()).unwrap();
            assert!(
                matches!(
                    req,
                    PtzRequest::AbsoluteMove { speed: None, .. }
                        | PtzRequest::RelativeMove { speed: None, .. }
                        | PtzRequest::GotoPreset { speed: None, .. }
                ),
                "{body}"
            );
        }
        for bad_speed in [
            r#"<tptz:Speed xsi:nil="false"/>"#,
            r#"<tptz:Speed nil="true"/>"#,
            r#"<tptz:Speed xmlns:foo="urn:other" foo:nil="1"/>"#,
        ] {
            let body = format!(
                r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:Zoom x="0.5"/></tptz:Position>{bad_speed}</tptz:AbsoluteMove>"#
            );
            let err = parse_ptz_request(ptz_envelope(&body).as_bytes()).unwrap_err();
            assert_eq!(err.code, FaultCode::Sender, "{bad_speed}");
        }

        // ContinuousMove Timeout accepts empty, whitespace, xsi:nil="true", and xsi:nil="1".
        for timeout in [
            "<tptz:Timeout/>",
            "<tptz:Timeout>   </tptz:Timeout>",
            r#"<tptz:Timeout xsi:nil="true"/>"#,
            r#"<tptz:Timeout xsi:nil="1">bad</tptz:Timeout>"#,
        ] {
            let body = format!(
                r#"<tptz:ContinuousMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Velocity><tt:Zoom x="0.2"/></tptz:Velocity>{timeout}</tptz:ContinuousMove>"#
            );
            assert_eq!(
                parse_ptz_request(ptz_envelope(&body).as_bytes()).unwrap(),
                PtzRequest::ContinuousMove {
                    profile_token: "main".to_owned(),
                    velocity: PtzVelocity {
                        pan: 0.0,
                        tilt: 0.0,
                        zoom: 0.2,
                    },
                    timeout: None,
                }
            );
        }
    }

    #[test]
    fn pan_tilt_and_zoom_accept_xsi_nil_as_omitted() {
        for (body, expected) in [
            (
                r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:PanTilt xsi:nil="true"/><tt:Zoom x="0.5"/></tptz:Position></tptz:AbsoluteMove>"#,
                PtzRequest::AbsoluteMove {
                    profile_token: "main".to_owned(),
                    target: PtzTarget::Zoom { zoom: 0.5 },
                    speed: None,
                },
            ),
            (
                r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:PanTilt x="0.4" y="-0.2"/><tt:Zoom xsi:nil="1"/></tptz:Position></tptz:AbsoluteMove>"#,
                PtzRequest::AbsoluteMove {
                    profile_token: "main".to_owned(),
                    target: PtzTarget::PanTilt {
                        pan: 0.4,
                        tilt: -0.2,
                    },
                    speed: None,
                },
            ),
            (
                r#"<tptz:RelativeMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Translation><tt:PanTilt xsi:nil="true"/><tt:Zoom x="0.3"/></tptz:Translation><tptz:Speed><tt:PanTilt xsi:nil="true"/><tt:Zoom x="0.5"/></tptz:Speed></tptz:RelativeMove>"#,
                PtzRequest::RelativeMove {
                    profile_token: "main".to_owned(),
                    translation: PtzTranslation {
                        pan: 0.0,
                        tilt: 0.0,
                        zoom: 0.3,
                    },
                    speed: Some(PtzSpeed {
                        pan: 1.0,
                        tilt: 1.0,
                        zoom: 0.5,
                    }),
                },
            ),
            (
                r#"<tptz:ContinuousMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Velocity><tt:PanTilt x="0.2" y="-0.1"/><tt:Zoom xsi:nil="true"/></tptz:Velocity></tptz:ContinuousMove>"#,
                PtzRequest::ContinuousMove {
                    profile_token: "main".to_owned(),
                    velocity: PtzVelocity {
                        pan: 0.2,
                        tilt: -0.1,
                        zoom: 0.0,
                    },
                    timeout: None,
                },
            ),
            (
                r#"<tptz:GotoPreset><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PresetToken>p1</tptz:PresetToken><tptz:Speed><tt:PanTilt x="0.8" y="0.7"/><tt:Zoom xsi:nil="1"/></tptz:Speed></tptz:GotoPreset>"#,
                PtzRequest::GotoPreset {
                    profile_token: "main".to_owned(),
                    preset_token: "p1".to_owned(),
                    speed: Some(PtzSpeed {
                        pan: 0.8,
                        tilt: 0.7,
                        zoom: 1.0,
                    }),
                },
            ),
        ] {
            assert_eq!(
                parse_ptz_request(ptz_envelope(body).as_bytes()).unwrap(),
                expected,
                "{body}"
            );
        }

        for bad_body in [
            "<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:PanTilt/></tptz:Position></tptz:AbsoluteMove>",
            "<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:Zoom/></tptz:Position></tptz:AbsoluteMove>",
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:PanTilt xsi:nil="false"/><tt:Zoom x="0.5"/></tptz:Position></tptz:AbsoluteMove>"#,
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:PanTilt xsi:nil="true"/><tt:Zoom xsi:nil="true"/></tptz:Position></tptz:AbsoluteMove>"#,
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:Zoom x="0.5"/></tptz:Position><tptz:Speed><tt:PanTilt xsi:nil="true"/><tt:Zoom xsi:nil="true"/></tptz:Speed></tptz:AbsoluteMove>"#,
        ] {
            let err = parse_ptz_request(ptz_envelope(bad_body).as_bytes()).unwrap_err();
            assert_eq!(err.code, FaultCode::Sender, "{bad_body}");
            assert_eq!(err.http_status(), 400, "{bad_body}");
        }
    }

    #[test]
    fn move_containers_reject_xsi_nil() {
        for bad_body in [
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position xsi:nil="true"><tt:Zoom x="0.5"/></tptz:Position></tptz:AbsoluteMove>"#,
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position xsi:nil="1"/></tptz:AbsoluteMove>"#,
            r#"<tptz:RelativeMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Translation xsi:nil="true"><tt:Zoom x="0.2"/></tptz:Translation></tptz:RelativeMove>"#,
            r#"<tptz:RelativeMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Translation xsi:nil="1"/></tptz:RelativeMove>"#,
            r#"<tptz:ContinuousMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Velocity xsi:nil="true"><tt:Zoom x="0.2"/></tptz:Velocity></tptz:ContinuousMove>"#,
            r#"<tptz:ContinuousMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Velocity xsi:nil="1"/></tptz:ContinuousMove>"#,
        ] {
            let err = parse_ptz_request(ptz_envelope(bad_body).as_bytes()).unwrap_err();
            assert_eq!(err.code, FaultCode::Sender, "{bad_body}");
            assert_eq!(err.http_status(), 400, "{bad_body}");
            assert!(
                err.reason.contains("missing required PTZ argument"),
                "{bad_body}"
            );
        }

        for ok_body in [
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position xsi:nil="false"><tt:Zoom x="0.5"/></tptz:Position></tptz:AbsoluteMove>"#,
            r#"<tptz:RelativeMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Translation xsi:nil="false"><tt:Zoom x="0.2"/></tptz:Translation></tptz:RelativeMove>"#,
            r#"<tptz:ContinuousMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Velocity xsi:nil="false"><tt:Zoom x="0.2"/></tptz:Velocity></tptz:ContinuousMove>"#,
        ] {
            assert!(
                parse_ptz_request(ptz_envelope(ok_body).as_bytes()).is_ok(),
                "{ok_body}"
            );
        }
    }

    #[test]
    fn set_preset_and_stop_handle_xsi_nil_and_empty_text() {
        // SetPreset PresetName and PresetToken accept xsi:nil and truly empty elements as omitted,
        // while non-nil whitespace-only elements remain rejected.
        for fields in [
            "<tptz:PresetName/><tptz:PresetToken/>",
            "<tptz:PresetName></tptz:PresetName><tptz:PresetToken></tptz:PresetToken>",
            r#"<tptz:PresetName xsi:nil="true"/><tptz:PresetToken xsi:nil="1"/>"#,
            r#"<tptz:PresetName xsi:nil="true">bad&#x0A;name</tptz:PresetName><tptz:PresetToken xsi:nil="1">bad token</tptz:PresetToken>"#,
        ] {
            let body = format!(
                "<tptz:SetPreset><tptz:ProfileToken>main</tptz:ProfileToken>{fields}</tptz:SetPreset>"
            );
            assert_eq!(
                parse_ptz_request(ptz_envelope(&body).as_bytes()).unwrap(),
                PtzRequest::SetPreset {
                    profile_token: "main".to_owned(),
                    preset_name: None,
                    preset_token: None,
                }
            );
        }
        for bad_preset in [
            "<tptz:PresetName>   </tptz:PresetName>",
            r#"<tptz:PresetName xsi:nil="false">   </tptz:PresetName>"#,
            "<tptz:PresetToken>   </tptz:PresetToken>",
            r#"<tptz:PresetToken xsi:nil="false">   </tptz:PresetToken>"#,
        ] {
            let body = format!(
                "<tptz:SetPreset><tptz:ProfileToken>main</tptz:ProfileToken>{bad_preset}</tptz:SetPreset>"
            );
            let err = parse_ptz_request(ptz_envelope(&body).as_bytes()).unwrap_err();
            assert_eq!(err.code, FaultCode::Sender, "{bad_preset}");
        }

        // Stop PanTilt and Zoom accept empty, whitespace, and xsi:nil, defaulting to true.
        for flags in [
            "<tptz:PanTilt/><tptz:Zoom>   </tptz:Zoom>",
            r#"<tptz:PanTilt xsi:nil="true"/><tptz:Zoom xsi:nil="1">maybe</tptz:Zoom>"#,
        ] {
            let body = format!(
                "<tptz:Stop><tptz:ProfileToken>main</tptz:ProfileToken>{flags}</tptz:Stop>"
            );
            assert_eq!(
                parse_ptz_request(ptz_envelope(&body).as_bytes()).unwrap(),
                PtzRequest::Stop {
                    profile_token: "main".to_owned(),
                    pan_tilt: true,
                    zoom: true,
                }
            );
        }
        for bad_stop in [
            r#"<tptz:PanTilt xsi:nil="false">maybe</tptz:PanTilt>"#,
            r#"<tptz:PanTilt nil="true">maybe</tptz:PanTilt>"#,
            r#"<tptz:PanTilt xmlns:foo="urn:other" foo:nil="1">maybe</tptz:PanTilt>"#,
        ] {
            let body = format!(
                "<tptz:Stop><tptz:ProfileToken>main</tptz:ProfileToken>{bad_stop}</tptz:Stop>"
            );
            let err = parse_ptz_request(ptz_envelope(&body).as_bytes()).unwrap_err();
            assert_eq!(err.code, FaultCode::Sender, "{bad_stop}");
        }
    }

    #[test]
    fn covers_remaining_validation_and_dispatch_error_paths() {
        // Explicit validate() failure paths and remaining field checks.
        let bad_pos = PtzPosition {
            pan: 2.0,
            tilt: 0.0,
            zoom: 0.0,
        };
        assert!(bad_pos.validate().is_err());
        assert!(PtzPreset::new("p1", "Door", bad_pos).is_err());
        assert!(PtzTranslation::new(0.0, 2.0, 0.0).is_err());
        assert!(PtzTranslation::new(0.0, 0.0, -2.0).is_err());
        assert!(
            (PtzTranslation {
                pan: 2.0,
                tilt: 0.0,
                zoom: 0.0
            })
            .validate()
            .is_err()
        );
        assert!(PtzVelocity::new(2.0, 0.0, 0.0).is_err());
        assert!(PtzVelocity::new(0.0, 0.0, 2.0).is_err());
        assert!(
            (PtzVelocity {
                pan: 0.0,
                tilt: 0.0,
                zoom: 2.0
            })
            .validate()
            .is_err()
        );
        assert!(PtzSpeed::new(0.5, 2.0, 0.5).is_err());
        let bad_speed = PtzSpeed {
            pan: 0.5,
            tilt: 2.0,
            zoom: 0.5,
        };
        assert!(bad_speed.validate().is_err());

        // Direct FakePtzController error paths and pan_tilt=false Stop branch.
        let ctrl = FakePtzController::default().with_allowed_profiles(vec!["main".to_owned()]);
        assert!(
            ctrl.absolute_move("other", PtzPosition::default(), None)
                .is_err()
        );
        assert!(ctrl.absolute_move("main", bad_pos, None).is_err());
        assert!(
            ctrl.absolute_move("main", PtzPosition::default(), Some(bad_speed))
                .is_err()
        );
        assert!(
            ctrl.relative_move("other", PtzTranslation::default(), None)
                .is_err()
        );
        assert!(
            ctrl.relative_move(
                "main",
                PtzTranslation {
                    pan: 2.0,
                    tilt: 0.0,
                    zoom: 0.0
                },
                None
            )
            .is_err()
        );
        assert!(
            ctrl.relative_move("main", PtzTranslation::default(), Some(bad_speed))
                .is_err()
        );
        assert!(
            ctrl.continuous_move("other", PtzVelocity::default(), None)
                .is_err()
        );
        assert!(
            ctrl.continuous_move(
                "main",
                PtzVelocity {
                    pan: 2.0,
                    tilt: 0.0,
                    zoom: 0.0
                },
                None
            )
            .is_err()
        );
        assert!(ctrl.stop("other", true, true).is_err());
        ctrl.stop("main", false, true).unwrap();
        assert!(ctrl.presets("other").is_err());
        assert!(ctrl.set_preset("other", None, None).is_err());
        assert!(ctrl.goto_preset("other", "p1", None).is_err());
        assert!(ctrl.goto_preset("main", "p1", Some(bad_speed)).is_err());
    }

    #[test]
    fn covers_remaining_ptz_parser_and_handler_fault_paths() {
        let restricted =
            FakePtzController::default().with_allowed_profiles(vec!["main".to_owned()]);
        let unsupported = FakePtzController::new(PtzCapabilities {
            axes: PtzAxes::default(),
            moves: PtzMoveModes {
                absolute: false,
                relative: false,
                continuous: false,
            },
            max_presets: 0,
        });

        // Parse failures across every remaining operation and argument.
        for bad_body in [
            "<tptz:GetConfiguration/>",
            "<tptz:GetNode/>",
            "<tptz:RelativeMove/>",
            r#"<tptz:RelativeMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Translation><tt:PanTilt x="2" y="0"/></tptz:Translation></tptz:RelativeMove>"#,
            r#"<tptz:RelativeMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Translation><tt:Zoom x="2"/></tptz:Translation></tptz:RelativeMove>"#,
            r#"<tptz:RelativeMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Translation><tt:Zoom x="0.1"/></tptz:Translation><tptz:Speed><tt:PanTilt x="2" y="0"/></tptz:Speed></tptz:RelativeMove>"#,
            "<tptz:ContinuousMove/>",
            r#"<tptz:ContinuousMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Velocity><tt:PanTilt x="2" y="0"/></tptz:Velocity></tptz:ContinuousMove>"#,
            r#"<tptz:ContinuousMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Velocity><tt:Zoom x="2"/></tptz:Velocity></tptz:ContinuousMove>"#,
            "<tptz:Stop/>",
            "<tptz:Stop><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Zoom>nope</tptz:Zoom></tptz:Stop>",
            "<tptz:GetPresets/>",
            "<tptz:SetPreset/>",
            "<tptz:SetPreset><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PresetName>   </tptz:PresetName></tptz:SetPreset>",
            "<tptz:GotoPreset/>",
            "<tptz:GotoPreset><tptz:ProfileToken>main</tptz:ProfileToken></tptz:GotoPreset>",
            r#"<tptz:GotoPreset><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PresetToken>p1</tptz:PresetToken><tptz:Speed><tt:Zoom x="9"/></tptz:Speed></tptz:GotoPreset>"#,
        ] {
            let err =
                handle_ptz_request(ptz_envelope(bad_body).as_bytes(), &restricted).unwrap_err();
            assert_eq!(err.code, FaultCode::Sender, "{bad_body}");
        }

        // Dispatch controller failures (unknown profile + unsupported action).
        for bad_profile_body in [
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>other</tptz:ProfileToken><tptz:Position><tt:PanTilt x="0" y="0"/></tptz:Position></tptz:AbsoluteMove>"#,
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>other</tptz:ProfileToken><tptz:Position><tt:Zoom x="0.5"/></tptz:Position></tptz:AbsoluteMove>"#,
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>other</tptz:ProfileToken><tptz:Position><tt:PanTilt x="0" y="0"/><tt:Zoom x="0.5"/></tptz:Position></tptz:AbsoluteMove>"#,
            r#"<tptz:RelativeMove><tptz:ProfileToken>other</tptz:ProfileToken><tptz:Translation><tt:Zoom x="0.1"/></tptz:Translation></tptz:RelativeMove>"#,
            r#"<tptz:ContinuousMove><tptz:ProfileToken>other</tptz:ProfileToken><tptz:Velocity><tt:Zoom x="0.1"/></tptz:Velocity></tptz:ContinuousMove>"#,
            "<tptz:Stop><tptz:ProfileToken>other</tptz:ProfileToken></tptz:Stop>",
            "<tptz:GetPresets><tptz:ProfileToken>other</tptz:ProfileToken></tptz:GetPresets>",
        ] {
            let err = handle_ptz_request(ptz_envelope(bad_profile_body).as_bytes(), &restricted)
                .unwrap_err();
            assert!(
                err.to_envelope().contains("ter:NoProfile"),
                "{bad_profile_body}"
            );
        }

        let unsup_err = handle_ptz_request(
            ptz_envelope(
                "<tptz:GetPresets><tptz:ProfileToken>main</tptz:ProfileToken></tptz:GetPresets>",
            )
            .as_bytes(),
            &unsupported,
        )
        .unwrap_err();
        assert_eq!(unsup_err.code, FaultCode::Receiver);
        assert!(unsup_err.to_envelope().contains("ter:ActionNotSupported"));

        assert!(restricted.is_supported());
        let service_caps = handle_ptz_request(
            ptz_envelope("<tptz:GetServiceCapabilities/>").as_bytes(),
            &restricted,
        )
        .unwrap();
        assert!(service_caps.contains("GetServiceCapabilitiesResponse"));
        assert!(service_caps.contains("MoveStatus=\"true\""));
    }

    #[test]
    fn get_configuration_options_round_trip_and_validation() {
        let controller = FakePtzController::default();
        let req = ptz_envelope(&format!(
            "<tptz:GetConfigurationOptions><tptz:ConfigurationToken>{DEFAULT_CONFIG_TOKEN}</tptz:ConfigurationToken></tptz:GetConfigurationOptions>"
        ));
        let xml = handle_ptz_request(req.as_bytes(), &controller).unwrap();
        let env = parse_response(&xml);
        assert!(env.operation.is(NS_PTZ, "GetConfigurationOptionsResponse"));
        assert!(xml.contains("<tptz:PTZConfigurationOptions><tt:Spaces>"));
        let expected_timeout =
            "<tt:PTZTimeout><tt:Min>PT1S</tt:Min><tt:Max>PT60S</tt:Max></tt:PTZTimeout>";
        assert!(xml.contains(expected_timeout));
        for space in [
            "AbsolutePanTiltPositionSpace",
            "AbsoluteZoomPositionSpace",
            "RelativePanTiltTranslationSpace",
            "RelativeZoomTranslationSpace",
            "ContinuousPanTiltVelocitySpace",
            "ContinuousZoomVelocitySpace",
            "PanTiltSpeedSpace",
            "ZoomSpeedSpace",
        ] {
            assert!(xml.contains(space), "missing {space}: {xml}");
        }

        // xsi:nil="false" is accepted normally.
        let non_nil = ptz_envelope(&format!(
            r#"<tptz:GetConfigurationOptions><tptz:ConfigurationToken xsi:nil="false">{DEFAULT_CONFIG_TOKEN}</tptz:ConfigurationToken></tptz:GetConfigurationOptions>"#
        ));
        assert!(handle_ptz_request(non_nil.as_bytes(), &controller).is_ok());

        // Unknown configuration token -> ter:NoConfig.
        let unknown = handle_ptz_request(
            ptz_envelope(
                "<tptz:GetConfigurationOptions><tptz:ConfigurationToken>missing</tptz:ConfigurationToken></tptz:GetConfigurationOptions>",
            )
            .as_bytes(),
            &controller,
        )
        .unwrap_err();
        assert_eq!(unknown.http_status(), 400);
        assert!(unknown.to_envelope().contains("ter:NoConfig"));

        // Missing/nil -> MissingArgument; malformed/empty -> InvalidToken (all ter:InvalidArgs).
        for (bad_body, expected_reason) in [
            (
                "<tptz:GetConfigurationOptions/>",
                "missing required PTZ argument",
            ),
            (
                r#"<tptz:GetConfigurationOptions><tptz:ConfigurationToken xsi:nil="true">ptz_config_0</tptz:ConfigurationToken></tptz:GetConfigurationOptions>"#,
                "missing required PTZ argument",
            ),
            (
                r#"<tptz:GetConfigurationOptions><tptz:ConfigurationToken xsi:nil="1"/></tptz:GetConfigurationOptions>"#,
                "missing required PTZ argument",
            ),
            (
                "<tptz:GetConfigurationOptions><tptz:ConfigurationToken/></tptz:GetConfigurationOptions>",
                "invalid PTZ token",
            ),
            (
                "<tptz:GetConfigurationOptions><tptz:ConfigurationToken>bad token</tptz:ConfigurationToken></tptz:GetConfigurationOptions>",
                "invalid PTZ token",
            ),
        ] {
            let err =
                handle_ptz_request(ptz_envelope(bad_body).as_bytes(), &controller).unwrap_err();
            assert_eq!(err.code, FaultCode::Sender, "{bad_body}");
            assert_eq!(err.http_status(), 400, "{bad_body}");
            assert!(err.subcodes.contains(&"ter:InvalidArgs"), "{bad_body}");
            assert!(
                err.reason.contains(expected_reason),
                "{bad_body}: {}",
                err.reason
            );
        }
    }

    #[test]
    fn get_configuration_options_capability_conditioned_spaces() {
        let req = ptz_envelope(&format!(
            "<tptz:GetConfigurationOptions><tptz:ConfigurationToken>{DEFAULT_CONFIG_TOKEN}</tptz:ConfigurationToken></tptz:GetConfigurationOptions>"
        ));

        // PanTilt-only omits zoom spaces.
        let pt_only = FakePtzController::new(PtzCapabilities {
            axes: PtzAxes {
                pan_tilt: true,
                zoom: false,
            },
            ..PtzCapabilities::default()
        });
        let pt_xml = handle_ptz_request(req.as_bytes(), &pt_only).unwrap();
        assert!(pt_xml.contains("AbsolutePanTiltPositionSpace"));
        assert!(pt_xml.contains("PanTiltSpeedSpace"));
        let expected_timeout =
            "<tt:PTZTimeout><tt:Min>PT1S</tt:Min><tt:Max>PT60S</tt:Max></tt:PTZTimeout>";
        assert!(pt_xml.contains(expected_timeout));
        assert!(!pt_xml.contains("AbsoluteZoomPositionSpace"));
        assert!(!pt_xml.contains("ZoomSpeedSpace"));

        // Zoom-only omits pan/tilt spaces.
        let zoom_only = FakePtzController::new(PtzCapabilities {
            axes: PtzAxes {
                pan_tilt: false,
                zoom: true,
            },
            ..PtzCapabilities::default()
        });
        let zoom_xml = handle_ptz_request(req.as_bytes(), &zoom_only).unwrap();
        assert!(zoom_xml.contains("AbsoluteZoomPositionSpace"));
        assert!(zoom_xml.contains("ZoomSpeedSpace"));
        assert!(zoom_xml.contains(expected_timeout));
        assert!(!zoom_xml.contains("AbsolutePanTiltPositionSpace"));
        assert!(!zoom_xml.contains("PanTiltSpeedSpace"));

        // No-continuous omits velocity spaces while retaining speed spaces and mandatory
        // PTZTimeout; relative-only omits absolute spaces while still emitting speed spaces and
        // mandatory PTZTimeout.
        let no_cont = FakePtzController::new(PtzCapabilities {
            moves: PtzMoveModes {
                absolute: true,
                relative: true,
                continuous: false,
            },
            ..PtzCapabilities::default()
        });
        let no_cont_xml = handle_ptz_request(req.as_bytes(), &no_cont).unwrap();
        assert!(no_cont_xml.contains("AbsolutePanTiltPositionSpace"));
        assert!(no_cont_xml.contains("RelativeZoomTranslationSpace"));
        assert!(!no_cont_xml.contains("ContinuousPanTiltVelocitySpace"));
        assert!(!no_cont_xml.contains("ContinuousZoomVelocitySpace"));
        assert!(no_cont_xml.contains(expected_timeout));

        let rel_only = FakePtzController::new(PtzCapabilities {
            moves: PtzMoveModes {
                absolute: false,
                relative: true,
                continuous: false,
            },
            ..PtzCapabilities::default()
        });
        let rel_xml = handle_ptz_request(req.as_bytes(), &rel_only).unwrap();
        assert!(!rel_xml.contains("AbsolutePanTiltPositionSpace"));
        assert!(rel_xml.contains("RelativePanTiltTranslationSpace"));
        assert!(rel_xml.contains("PanTiltSpeedSpace"));
        assert!(rel_xml.contains("ZoomSpeedSpace"));
        assert!(rel_xml.contains(expected_timeout));
    }

    #[test]
    fn default_ptz_timeout_follows_supports_continuous_move() {
        let cfgs_req = ptz_envelope("<tptz:GetConfigurations/>");
        let opts_req = ptz_envelope(&format!(
            "<tptz:GetConfigurationOptions><tptz:ConfigurationToken>{DEFAULT_CONFIG_TOKEN}</tptz:ConfigurationToken></tptz:GetConfigurationOptions>"
        ));
        let expected_timeout =
            "<tt:PTZTimeout><tt:Min>PT1S</tt:Min><tt:Max>PT60S</tt:Max></tt:PTZTimeout>";
        let expected_default = "<tt:DefaultPTZTimeout>PT10S</tt:DefaultPTZTimeout>";

        for (axes, continuous, expect_default) in [
            (
                PtzAxes {
                    pan_tilt: true,
                    zoom: true,
                },
                true,
                true,
            ),
            (
                PtzAxes {
                    pan_tilt: true,
                    zoom: false,
                },
                true,
                true,
            ),
            (
                PtzAxes {
                    pan_tilt: false,
                    zoom: true,
                },
                true,
                true,
            ),
            (PtzAxes::default(), false, false),
            (
                PtzAxes {
                    pan_tilt: false,
                    zoom: false,
                },
                true,
                false,
            ),
        ] {
            let controller = FakePtzController::new(PtzCapabilities {
                axes,
                moves: PtzMoveModes {
                    continuous,
                    ..PtzMoveModes::default()
                },
                ..PtzCapabilities::default()
            });
            let cfgs_xml = handle_ptz_request(cfgs_req.as_bytes(), &controller).unwrap();
            let opts_xml = handle_ptz_request(opts_req.as_bytes(), &controller).unwrap();
            assert!(
                parse_response(&cfgs_xml)
                    .operation
                    .is(NS_PTZ, "GetConfigurationsResponse")
            );
            assert!(
                parse_response(&opts_xml)
                    .operation
                    .is(NS_PTZ, "GetConfigurationOptionsResponse")
            );
            assert!(opts_xml.contains(expected_timeout), "{opts_xml}");
            if expect_default {
                assert!(cfgs_xml.contains(expected_default), "{cfgs_xml}");
            } else {
                assert!(!cfgs_xml.contains("DefaultPTZTimeout"), "{cfgs_xml}");
            }
        }
    }

    struct StatusSpy {
        inner: FakePtzController,
        status_calls: std::sync::atomic::AtomicUsize,
    }

    impl StatusSpy {
        fn new(caps: PtzCapabilities) -> Self {
            Self {
                inner: FakePtzController::new(caps).with_allowed_profiles(vec!["main".to_owned()]),
                status_calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.status_calls.load(std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl PtzController for StatusSpy {
        fn capabilities(&self) -> PtzCapabilities {
            self.inner.capabilities()
        }
        fn status(&self, profile_token: &str) -> Result<PtzStatus, PtzError> {
            self.status_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.inner.status(profile_token)
        }
        fn absolute_move(
            &self, profile_token: &str, position: PtzPosition, speed: Option<PtzSpeed>,
        ) -> Result<(), PtzError> {
            self.inner.absolute_move(profile_token, position, speed)
        }
        fn relative_move(
            &self, profile_token: &str, translation: PtzTranslation, speed: Option<PtzSpeed>,
        ) -> Result<(), PtzError> {
            self.inner.relative_move(profile_token, translation, speed)
        }
        fn continuous_move(
            &self, profile_token: &str, velocity: PtzVelocity, timeout: Option<Duration>,
        ) -> Result<(), PtzError> {
            self.inner.continuous_move(profile_token, velocity, timeout)
        }
        fn stop(&self, profile_token: &str, pan_tilt: bool, zoom: bool) -> Result<(), PtzError> {
            self.inner.stop(profile_token, pan_tilt, zoom)
        }
        fn presets(&self, profile_token: &str) -> Result<Vec<PtzPreset>, PtzError> {
            self.inner.presets(profile_token)
        }
        fn set_preset(
            &self, profile_token: &str, name: Option<&str>, token: Option<&str>,
        ) -> Result<String, PtzError> {
            self.inner.set_preset(profile_token, name, token)
        }
        fn goto_preset(
            &self, profile_token: &str, preset_token: &str, speed: Option<PtzSpeed>,
        ) -> Result<(), PtzError> {
            self.inner.goto_preset(profile_token, preset_token, speed)
        }
        fn remove_preset(&self, profile_token: &str, preset_token: &str) -> Result<(), PtzError> {
            self.inner.remove_preset(profile_token, preset_token)
        }
    }

    #[test]
    fn absolute_move_skips_status_when_omitted_axis_or_move_mode_unsupported() {
        let pan_tilt_move = ptz_envelope(
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:PanTilt x="0.3" y="-0.2"/></tptz:Position></tptz:AbsoluteMove>"#,
        );
        let zoom_move = ptz_envelope(
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:Zoom x="0.6"/></tptz:Position></tptz:AbsoluteMove>"#,
        );
        let bad_profile_pt = ptz_envelope(
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>missing</tptz:ProfileToken><tptz:Position><tt:PanTilt x="0.1" y="0.2"/></tptz:Position></tptz:AbsoluteMove>"#,
        );
        let bad_profile_zoom = ptz_envelope(
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>missing</tptz:ProfileToken><tptz:Position><tt:Zoom x="0.5"/></tptz:Position></tptz:AbsoluteMove>"#,
        );

        let pt_only = StatusSpy::new(PtzCapabilities {
            axes: PtzAxes {
                pan_tilt: true,
                zoom: false,
            },
            ..PtzCapabilities::default()
        });
        assert!(handle_ptz_request(pan_tilt_move.as_bytes(), &pt_only).is_ok());
        assert_eq!(pt_only.calls(), 0);
        assert_eq!(
            pt_only.inner.current_position(),
            PtzPosition {
                pan: 0.3,
                tilt: -0.2,
                zoom: 0.0,
            }
        );

        let zoom_only = StatusSpy::new(PtzCapabilities {
            axes: PtzAxes {
                pan_tilt: false,
                zoom: true,
            },
            ..PtzCapabilities::default()
        });
        assert!(handle_ptz_request(zoom_move.as_bytes(), &zoom_only).is_ok());
        assert_eq!(zoom_only.calls(), 0);
        assert_eq!(
            zoom_only.inner.current_position(),
            PtzPosition {
                pan: 0.0,
                tilt: 0.0,
                zoom: 0.6,
            }
        );

        let no_abs = StatusSpy::new(PtzCapabilities {
            moves: PtzMoveModes {
                absolute: false,
                relative: true,
                continuous: true,
            },
            ..PtzCapabilities::default()
        });
        for req in [bad_profile_pt.as_str(), bad_profile_zoom.as_str()] {
            let err = handle_ptz_request(req.as_bytes(), &no_abs).unwrap_err();
            assert!(err.subcodes.contains(&"ter:NoProfile"));
        }
        for req in [pan_tilt_move.as_str(), zoom_move.as_str()] {
            let err = handle_ptz_request(req.as_bytes(), &no_abs).unwrap_err();
            assert!(err.subcodes.contains(&"ter:ActionNotSupported"));
        }
        assert_eq!(no_abs.calls(), 0);
    }

    #[test]
    fn absolute_move_queries_status_when_omitted_axis_supported() {
        let pan_tilt_move = ptz_envelope(
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:PanTilt x="0.3" y="-0.2"/></tptz:Position></tptz:AbsoluteMove>"#,
        );
        let zoom_move = ptz_envelope(
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>main</tptz:ProfileToken><tptz:Position><tt:Zoom x="0.6"/></tptz:Position></tptz:AbsoluteMove>"#,
        );
        let bad_profile_pt = ptz_envelope(
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>missing</tptz:ProfileToken><tptz:Position><tt:PanTilt x="0.1" y="0.2"/></tptz:Position></tptz:AbsoluteMove>"#,
        );
        let bad_profile_zoom = ptz_envelope(
            r#"<tptz:AbsoluteMove><tptz:ProfileToken>missing</tptz:ProfileToken><tptz:Position><tt:Zoom x="0.5"/></tptz:Position></tptz:AbsoluteMove>"#,
        );

        let both = StatusSpy::new(PtzCapabilities::default());
        both.inner
            .absolute_move("main", PtzPosition::new(0.2, -0.3, 0.7).unwrap(), None)
            .unwrap();
        assert!(handle_ptz_request(pan_tilt_move.as_bytes(), &both).is_ok());
        assert_eq!(both.calls(), 1);
        assert_eq!(
            both.inner.current_position(),
            PtzPosition {
                pan: 0.3,
                tilt: -0.2,
                zoom: 0.7,
            }
        );
        assert!(handle_ptz_request(zoom_move.as_bytes(), &both).is_ok());
        assert_eq!(both.calls(), 2);
        assert_eq!(
            both.inner.current_position(),
            PtzPosition {
                pan: 0.3,
                tilt: -0.2,
                zoom: 0.6,
            }
        );
        assert!(
            handle_ptz_request(bad_profile_pt.as_bytes(), &both)
                .unwrap_err()
                .subcodes
                .contains(&"ter:NoProfile")
        );
        assert!(
            handle_ptz_request(bad_profile_zoom.as_bytes(), &both)
                .unwrap_err()
                .subcodes
                .contains(&"ter:NoProfile")
        );

        // Exercise remaining trait delegations for full coverage of the test spy.
        assert!(
            both.relative_move("main", PtzTranslation::default(), None)
                .is_ok()
        );
        assert!(
            both.continuous_move("main", PtzVelocity::default(), None)
                .is_ok()
        );
        assert!(both.stop("main", true, true).is_ok());
        let tok = both.set_preset("main", Some("Home"), None).unwrap();
        assert_eq!(both.presets("main").unwrap().len(), 1);
        assert!(both.goto_preset("main", &tok, None).is_ok());
        assert!(both.remove_preset("main", &tok).is_ok());
    }

    #[test]
    fn fake_ptz_controller_rejects_moves_when_all_axes_disabled() {
        let controller = FakePtzController::new(PtzCapabilities {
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
        });
        assert_eq!(
            controller.absolute_move(
                "main",
                PtzPosition {
                    pan: 0.1,
                    tilt: 0.2,
                    zoom: 0.3,
                },
                None,
            ),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            controller.relative_move(
                "main",
                PtzTranslation {
                    pan: 0.1,
                    tilt: -0.1,
                    zoom: 0.2,
                },
                None,
            ),
            Err(PtzError::Unsupported)
        );
        assert_eq!(
            controller.continuous_move(
                "main",
                PtzVelocity {
                    pan: 0.1,
                    tilt: 0.0,
                    zoom: 0.0,
                },
                None,
            ),
            Err(PtzError::Unsupported)
        );
    }

    #[test]
    fn remove_preset_round_trip_capacity_and_error_paths() {
        let controller =
            FakePtzController::default().with_allowed_profiles(vec!["main".to_owned()]);
        for idx in 1..=MAX_PRESETS {
            let tok = controller.set_preset("main", None, None).unwrap();
            assert_eq!(tok, format!("preset_{idx}"));
        }
        assert_eq!(
            controller.set_preset("main", None, None),
            Err(PtzError::TooManyPresets { max: MAX_PRESETS })
        );

        // Removing frees capacity without resetting monotonic auto-IDs.
        let removed = handle_ptz_request(
            ptz_envelope(
                "<tptz:RemovePreset><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PresetToken>preset_2</tptz:PresetToken></tptz:RemovePreset>",
            )
            .as_bytes(),
            &controller,
        )
        .unwrap();
        assert!(
            parse_response(&removed)
                .operation
                .is(NS_PTZ, "RemovePresetResponse")
        );
        assert_eq!(controller.presets("main").unwrap().len(), MAX_PRESETS - 1);

        let next = controller
            .set_preset("main", Some("After Delete"), None)
            .unwrap();
        assert_eq!(next, format!("preset_{}", MAX_PRESETS + 1));

        // Unknown preset returns ter:NoToken.
        let missing = handle_ptz_request(
            ptz_envelope(
                "<tptz:RemovePreset><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PresetToken>preset_2</tptz:PresetToken></tptz:RemovePreset>",
            )
            .as_bytes(),
            &controller,
        )
        .unwrap_err();
        assert_eq!(missing.http_status(), 400);
        assert!(missing.to_envelope().contains("ter:NoToken"));

        // Unknown profile returns ter:NoProfile.
        let bad_profile = handle_ptz_request(
            ptz_envelope(
                "<tptz:RemovePreset><tptz:ProfileToken>other</tptz:ProfileToken><tptz:PresetToken>preset_1</tptz:PresetToken></tptz:RemovePreset>",
            )
            .as_bytes(),
            &controller,
        )
        .unwrap_err();
        assert!(bad_profile.to_envelope().contains("ter:NoProfile"));

        // Direct controller validation guards and max_presets == 0 -> ActionNotSupported.
        assert_eq!(
            controller.remove_preset("main", "bad token"),
            Err(PtzError::InvalidToken {
                field: "PresetToken"
            })
        );
        let no_presets = FakePtzController::new(PtzCapabilities {
            max_presets: 0,
            ..PtzCapabilities::default()
        });
        assert_eq!(
            no_presets.remove_preset("main", "preset_1"),
            Err(PtzError::Unsupported)
        );
        let unsup = handle_ptz_request(
            ptz_envelope(
                "<tptz:RemovePreset><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PresetToken>preset_1</tptz:PresetToken></tptz:RemovePreset>",
            )
            .as_bytes(),
            &no_presets,
        )
        .unwrap_err();
        assert_eq!(unsup.code, FaultCode::Receiver);
        assert!(unsup.to_envelope().contains("ter:ActionNotSupported"));
    }

    #[test]
    fn remove_preset_rejects_missing_nil_and_invalid_tokens() {
        let controller = FakePtzController::default();
        for (bad_body, expected_reason) in [
            ("<tptz:RemovePreset/>", "missing required PTZ argument"),
            (
                "<tptz:RemovePreset><tptz:ProfileToken>main</tptz:ProfileToken></tptz:RemovePreset>",
                "missing required PTZ argument",
            ),
            (
                r#"<tptz:RemovePreset><tptz:ProfileToken xsi:nil="true">main</tptz:ProfileToken><tptz:PresetToken>preset_1</tptz:PresetToken></tptz:RemovePreset>"#,
                "missing required PTZ argument",
            ),
            (
                r#"<tptz:RemovePreset><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PresetToken xsi:nil="1">preset_1</tptz:PresetToken></tptz:RemovePreset>"#,
                "missing required PTZ argument",
            ),
            (
                "<tptz:RemovePreset><tptz:ProfileToken/><tptz:PresetToken>preset_1</tptz:PresetToken></tptz:RemovePreset>",
                "invalid PTZ token",
            ),
            (
                "<tptz:RemovePreset><tptz:ProfileToken>bad space</tptz:ProfileToken><tptz:PresetToken>preset_1</tptz:PresetToken></tptz:RemovePreset>",
                "invalid PTZ token",
            ),
            (
                "<tptz:RemovePreset><tptz:ProfileToken>main</tptz:ProfileToken><tptz:PresetToken>bad token</tptz:PresetToken></tptz:RemovePreset>",
                "invalid PTZ token",
            ),
        ] {
            let err =
                handle_ptz_request(ptz_envelope(bad_body).as_bytes(), &controller).unwrap_err();
            assert_eq!(err.code, FaultCode::Sender, "{bad_body}");
            assert_eq!(err.http_status(), 400, "{bad_body}");
            assert!(err.subcodes.contains(&"ter:InvalidArgs"), "{bad_body}");
            assert!(
                err.reason.contains(expected_reason),
                "{bad_body}: {}",
                err.reason
            );
        }
    }

    proptest! {
        #[test]
        fn ptz_parsers_never_panic_on_arbitrary_bytes(
            bytes in prop::collection::vec(any::<u8>(), 0..512),
            x in "[A-Za-z0-9.+\\-eE]{0,16}",
            tok in "[A-Za-z0-9_.-]{0,20}",
        ) {
            let controller = FakePtzController::default();
            let _ = parse_ptz_request(&bytes);
            let _ = handle_ptz_request(&bytes, &controller);
            let xml = ptz_envelope(&format!(
                r#"<tptz:AbsoluteMove><tptz:ProfileToken>{tok}</tptz:ProfileToken><tptz:Position><tt:PanTilt x="{x}" y="{x}"/><tt:Zoom x="{x}"/></tptz:Position></tptz:AbsoluteMove>"#
            ));
            let _ = parse_ptz_request(xml.as_bytes());
            let _ = handle_ptz_request(xml.as_bytes(), &controller);
        }
    }
}
