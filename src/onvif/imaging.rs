//! ONVIF Imaging service (`ver20/imaging/wsdl`) protocol parsers, response builders, and
//! controller trait.
//!
//! This module provides total SOAP 1.2 XML request parsing, strict finite-number and range
//! validation for exposure, focus, white balance, brightness, contrast, and power-line
//! anti-flicker controls, spec-conformant ONVIF Imaging 2.0 XML response serialization, the
//! backend-agnostic [`ImagingController`] trait, and an in-memory [`FakeImagingController`] for
//! hardware-free verification.
//!
//! Supported operations (`http://www.onvif.org/ver20/imaging/wsdl`):
//! - `GetServiceCapabilities`
//! - `GetImagingSettings`
//! - `SetImagingSettings`
//! - `GetOptions`
//! - `GetStatus`
//!
//! References:
//! - [ONVIF Imaging Service Specification](https://www.onvif.org/specs/srv/img/ONVIF-Imaging-Service-Spec.pdf)
//! - [ONVIF Imaging WSDL (`ver20/imaging/wsdl`)](https://www.onvif.org/ver20/imaging/wsdl/imaging.wsdl)
//! - [SOAP 1.2 Part 1](https://www.w3.org/TR/soap12-part1/)

use std::fmt::Write as _;
use std::sync::{Mutex, MutexGuard, PoisonError};

use thiserror::Error;

use super::soap::{Element, Fault, envelope};
use super::xml::{
    checked_finite_range, is_valid_token, non_nil_child, normalize_zero, optional_child_text,
    parse_finite_f32, parse_optional_bool, parse_soap_envelope,
};

/// ONVIF Imaging service WSDL namespace.
pub const NS_IMAGING: &str = "http://www.onvif.org/ver20/imaging/wsdl";
/// Default HTTP path for the ONVIF Imaging service.
pub const IMAGING_PATH: &str = "/onvif/imaging_service";
/// Default video source token matching `media::GetVideoSources`.
pub const DEFAULT_VIDEO_SOURCE_TOKEN: &str = "video_source_0";

/// Minimum normalized brightness percentage.
pub const MIN_BRIGHTNESS: f32 = 0.0;
/// Maximum normalized brightness percentage.
pub const MAX_BRIGHTNESS: f32 = 100.0;
/// Minimum normalized contrast percentage.
pub const MIN_CONTRAST: f32 = 0.0;
/// Maximum normalized contrast percentage.
pub const MAX_CONTRAST: f32 = 100.0;
/// Minimum exposure time in microseconds (1 us).
pub const MIN_EXPOSURE_TIME_US: f32 = 1.0;
/// Maximum exposure time in microseconds (10 s).
pub const MAX_EXPOSURE_TIME_US: f32 = 10_000_000.0;
/// Minimum normalized manual focus position.
pub const MIN_FOCUS_POSITION: f32 = 0.0;
/// Maximum normalized manual focus position.
pub const MAX_FOCUS_POSITION: f32 = 1.0;

/// Validation and controller errors for ONVIF Imaging operations.
#[derive(Debug, Clone, PartialEq, Error)]
#[non_exhaustive]
pub enum ImagingError {
    /// A numeric setting is non-finite or outside its permitted range.
    #[error("invalid imaging `{field}` value '{value}': expected finite value in {min}..={max}")]
    OutOfRange {
        /// Field name.
        field: &'static str,
        /// Rejected value.
        value: f32,
        /// Inclusive minimum allowed value.
        min: f32,
        /// Inclusive maximum allowed value.
        max: f32,
    },
    /// A [`FloatRange`] has non-finite bounds or `min > max`.
    #[error("invalid float range '{min}..={max}': expected finite bounds with min <= max")]
    InvalidRange {
        /// Supplied minimum.
        min: f32,
        /// Supplied maximum.
        max: f32,
    },
    /// An XML numeric element could not be parsed as a finite `f32`.
    #[error("invalid numeric imaging value for `{field}`")]
    InvalidNumber {
        /// Field name.
        field: &'static str,
    },
    /// An XML boolean element was not `true`, `false`, `1`, or `0`.
    #[error("invalid boolean imaging value for `{field}`")]
    InvalidBoolean {
        /// Field name.
        field: &'static str,
    },
    /// An XML enumeration element carried an unrecognised keyword.
    #[error("invalid imaging enum value for `{field}`")]
    InvalidEnum {
        /// Field name.
        field: &'static str,
    },
    /// A required XML element was absent.
    #[error("missing required imaging argument `{field}`")]
    MissingArgument {
        /// Missing element name.
        field: &'static str,
    },
    /// Video source token is empty, too long, or contains illegal characters.
    #[error("invalid imaging video source token")]
    InvalidToken,
    /// Requested video source token does not exist.
    #[error("unknown video source token")]
    NoSource,
    /// Requested setting or mode is not supported by this camera's [`ImagingOptions`].
    #[error("imaging setting `{field}` is not supported")]
    UnsupportedSetting {
        /// Setting field name.
        field: &'static str,
    },
    /// Underlying controller failure (not exposed verbatim on the SOAP wire).
    #[error("imaging controller failure: {0}")]
    Controller(String),
}

/// SOAP 1.2 fault returned by [`parse_imaging_request`] and [`handle_imaging_request`].
pub type ImagingFault = Fault;

impl From<ImagingError> for Fault {
    fn from(err: ImagingError) -> Self {
        match err {
            ImagingError::OutOfRange { .. }
            | ImagingError::InvalidRange { .. }
            | ImagingError::InvalidNumber { .. }
            | ImagingError::InvalidBoolean { .. }
            | ImagingError::InvalidEnum { .. }
            | ImagingError::MissingArgument { .. }
            | ImagingError::InvalidToken
            | ImagingError::UnsupportedSetting { .. } => {
                Self::invalid_arg("ter:SettingsInvalid", &err.to_string())
            }
            ImagingError::NoSource => {
                Self::invalid_arg("ter:NoSource", "The requested VideoSource does not exist")
            }
            ImagingError::Controller(_) => Self::internal(),
        }
    }
}

fn parse_auto_manual<T>(
    raw: &str, field: &'static str, auto: T, manual: T,
) -> Result<T, ImagingError> {
    match raw.trim() {
        "AUTO" => Ok(auto),
        "MANUAL" => Ok(manual),
        _ => Err(ImagingError::InvalidEnum { field }),
    }
}

/// Exposure control mode (`tt:ExposureMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExposureMode {
    /// Automatic exposure (`AUTO`).
    Auto,
    /// Manual exposure (`MANUAL`).
    Manual,
}

impl ExposureMode {
    /// ONVIF XML keyword.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "AUTO",
            Self::Manual => "MANUAL",
        }
    }

    fn parse(raw: &str) -> Result<Self, ImagingError> {
        parse_auto_manual(raw, "Exposure.Mode", Self::Auto, Self::Manual)
    }
}

/// Focus control mode (`tt:AutoFocusMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusMode {
    /// Automatic / continuous focus (`AUTO`).
    Auto,
    /// Manual focus (`MANUAL`).
    Manual,
}

impl FocusMode {
    /// ONVIF XML keyword.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "AUTO",
            Self::Manual => "MANUAL",
        }
    }

    fn parse(raw: &str) -> Result<Self, ImagingError> {
        parse_auto_manual(raw, "Focus.AutoFocusMode", Self::Auto, Self::Manual)
    }
}

/// White balance control mode (`tt:WhiteBalanceMode`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WhiteBalanceMode {
    /// Automatic white balance (`AUTO`).
    Auto,
    /// Manual white balance (`MANUAL`).
    Manual,
}

impl WhiteBalanceMode {
    /// ONVIF XML keyword.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "AUTO",
            Self::Manual => "MANUAL",
        }
    }

    fn parse(raw: &str) -> Result<Self, ImagingError> {
        parse_auto_manual(raw, "WhiteBalance.Mode", Self::Auto, Self::Manual)
    }
}

/// Anti-flicker power-line frequency setting (UVC `power_line_frequency`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerLineFrequency {
    /// Anti-flicker disabled (`0` Hz).
    Disabled,
    /// 50 Hz mains anti-flicker.
    Hz50,
    /// 60 Hz mains anti-flicker.
    Hz60,
}

impl PowerLineFrequency {
    /// Numeric frequency in Hz (`0` for disabled, `50`, or `60`).
    #[must_use]
    pub const fn as_hz(self) -> u16 {
        match self {
            Self::Disabled => 0,
            Self::Hz50 => 50,
            Self::Hz60 => 60,
        }
    }

    /// Construct from a numeric frequency (`0`, `50`, or `60`).
    #[must_use]
    pub const fn from_hz(hz: u16) -> Option<Self> {
        match hz {
            0 => Some(Self::Disabled),
            50 => Some(Self::Hz50),
            60 => Some(Self::Hz60),
            _ => None,
        }
    }

    fn parse(raw: &str) -> Result<Self, ImagingError> {
        let hz = raw
            .trim()
            .parse::<u16>()
            .map_err(|_| ImagingError::InvalidEnum {
                field: "PowerLineFrequency",
            })?;
        Self::from_hz(hz).ok_or(ImagingError::InvalidEnum {
            field: "PowerLineFrequency",
        })
    }
}

/// Focus actuator movement state (`tt:MoveStatus`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FocusMoveStatus {
    /// Focus actuator is stationary (`IDLE`).
    #[default]
    Idle,
    /// Focus actuator is moving (`MOVING`).
    Moving,
    /// Focus actuator state is unknown (`UNKNOWN`).
    Unknown,
}

impl FocusMoveStatus {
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

/// Inclusive finite floating-point range (`tt:FloatRange`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct FloatRange {
    /// Minimum inclusive bound (finite).
    pub min: f32,
    /// Maximum inclusive bound (finite, `>= min`).
    pub max: f32,
}

impl FloatRange {
    /// Validate and construct a [`FloatRange`].
    ///
    /// # Errors
    ///
    /// Returns [`ImagingError::InvalidRange`] if `min` or `max` is non-finite or `min > max`.
    pub fn new(min: f32, max: f32) -> Result<Self, ImagingError> {
        if !min.is_finite() || !max.is_finite() || min > max {
            return Err(ImagingError::InvalidRange { min, max });
        }
        Ok(Self {
            min: normalize_zero(min),
            max: normalize_zero(max),
        })
    }

    /// Whether `value` is finite and within `self.min..=self.max`.
    #[must_use]
    pub fn contains(&self, value: f32) -> bool {
        value.is_finite() && value >= self.min && value <= self.max
    }
}

fn check_imaging_range(
    field: &'static str, value: f32, min: f32, max: f32,
) -> Result<f32, ImagingError> {
    checked_finite_range(value, min, max).ok_or(ImagingError::OutOfRange {
        field,
        value,
        min,
        max,
    })
}

/// Validated ONVIF imaging settings snapshot or partial update (`tt:ImagingSettings20`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[non_exhaustive]
pub struct ImagingSettings {
    /// Exposure mode (`AUTO` / `MANUAL`).
    pub exposure_mode: Option<ExposureMode>,
    /// Manual exposure time in microseconds (`1.0..=10_000_000.0`).
    pub exposure_time_us: Option<f32>,
    /// Focus mode (`AUTO` / `MANUAL`).
    pub focus_mode: Option<FocusMode>,
    /// Normalized manual focus position (`0.0..=1.0`).
    pub focus_position: Option<f32>,
    /// White balance mode (`AUTO` / `MANUAL`).
    pub white_balance_mode: Option<WhiteBalanceMode>,
    /// Normalized brightness (`0.0..=100.0`).
    pub brightness: Option<f32>,
    /// Normalized contrast (`0.0..=100.0`).
    pub contrast: Option<f32>,
    /// Anti-flicker power-line frequency (`0` / `50` / `60` Hz).
    pub power_line_hz: Option<PowerLineFrequency>,
}

impl ImagingSettings {
    /// Validate that every populated numeric field is finite and within global ONVIF bounds.
    ///
    /// # Errors
    ///
    /// Returns [`ImagingError::OutOfRange`] on any non-finite or out-of-bounds value.
    pub fn validate(&self) -> Result<(), ImagingError> {
        if let Some(v) = self.brightness {
            let _ = check_imaging_range("brightness", v, MIN_BRIGHTNESS, MAX_BRIGHTNESS)?;
        }
        if let Some(v) = self.contrast {
            let _ = check_imaging_range("contrast", v, MIN_CONTRAST, MAX_CONTRAST)?;
        }
        if let Some(v) = self.exposure_time_us {
            let _ = check_imaging_range(
                "exposure_time_us",
                v,
                MIN_EXPOSURE_TIME_US,
                MAX_EXPOSURE_TIME_US,
            )?;
        }
        if let Some(v) = self.focus_position {
            let _ =
                check_imaging_range("focus_position", v, MIN_FOCUS_POSITION, MAX_FOCUS_POSITION)?;
        }
        Ok(())
    }

    /// Merge all populated fields from `update` onto `self`.
    pub fn apply_update(&mut self, update: &Self) {
        if let Some(v) = update.exposure_mode {
            self.exposure_mode = Some(v);
        }
        if let Some(v) = update.exposure_time_us {
            self.exposure_time_us = Some(normalize_zero(v));
        }
        if let Some(v) = update.focus_mode {
            self.focus_mode = Some(v);
        }
        if let Some(v) = update.focus_position {
            self.focus_position = Some(normalize_zero(v));
        }
        if let Some(v) = update.white_balance_mode {
            self.white_balance_mode = Some(v);
        }
        if let Some(v) = update.brightness {
            self.brightness = Some(normalize_zero(v));
        }
        if let Some(v) = update.contrast {
            self.contrast = Some(normalize_zero(v));
        }
        if let Some(v) = update.power_line_hz {
            self.power_line_hz = Some(v);
        }
    }
}

/// Supported imaging ranges and enum modes (`tt:ImagingOptions20`).
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ImagingOptions {
    /// Supported brightness range (`tt:Brightness`), if adjustable.
    pub brightness: Option<FloatRange>,
    /// Supported contrast range (`tt:Contrast`), if adjustable.
    pub contrast: Option<FloatRange>,
    /// Supported exposure modes (`tt:Exposure/tt:Mode`).
    pub exposure_modes: Vec<ExposureMode>,
    /// Supported exposure time range in microseconds (`tt:Exposure/tt:ExposureTime`).
    pub exposure_time_us: Option<FloatRange>,
    /// Supported focus modes (`tt:Focus/tt:AutoFocusModes`).
    pub focus_modes: Vec<FocusMode>,
    /// Supported normalized focus position range (`0.0..=1.0`).
    pub focus_position: Option<FloatRange>,
    /// Supported white balance modes (`tt:WhiteBalance/tt:Mode`).
    pub white_balance_modes: Vec<WhiteBalanceMode>,
    /// Supported anti-flicker power-line frequencies.
    pub power_line_hz: Vec<PowerLineFrequency>,
}

impl Default for ImagingOptions {
    fn default() -> Self {
        Self {
            brightness: Some(FloatRange {
                min: MIN_BRIGHTNESS,
                max: MAX_BRIGHTNESS,
            }),
            contrast: Some(FloatRange {
                min: MIN_CONTRAST,
                max: MAX_CONTRAST,
            }),
            exposure_modes: vec![ExposureMode::Auto, ExposureMode::Manual],
            exposure_time_us: Some(FloatRange {
                min: 100.0,
                max: 1_000_000.0,
            }),
            focus_modes: vec![FocusMode::Auto, FocusMode::Manual],
            focus_position: Some(FloatRange {
                min: MIN_FOCUS_POSITION,
                max: MAX_FOCUS_POSITION,
            }),
            white_balance_modes: vec![WhiteBalanceMode::Auto, WhiteBalanceMode::Manual],
            power_line_hz: vec![
                PowerLineFrequency::Disabled,
                PowerLineFrequency::Hz50,
                PowerLineFrequency::Hz60,
            ],
        }
    }
}

impl ImagingOptions {
    /// Validate `settings` against both global bounds and this camera's advertised options.
    ///
    /// # Errors
    ///
    /// Returns [`ImagingError::OutOfRange`] when a value falls outside its advertised range, or
    /// [`ImagingError::UnsupportedSetting`] when a setting or mode is not supported.
    pub fn validate_settings(&self, settings: &ImagingSettings) -> Result<(), ImagingError> {
        settings.validate()?;
        check_optional_range("brightness", settings.brightness, self.brightness)?;
        check_optional_range("contrast", settings.contrast, self.contrast)?;
        check_optional_range(
            "exposure_time_us",
            settings.exposure_time_us,
            self.exposure_time_us,
        )?;
        check_optional_range(
            "focus_position",
            settings.focus_position,
            self.focus_position,
        )?;
        check_optional_choice(
            "exposure_mode",
            settings.exposure_mode,
            &self.exposure_modes,
        )?;
        check_optional_choice("focus_mode", settings.focus_mode, &self.focus_modes)?;
        check_optional_choice(
            "white_balance_mode",
            settings.white_balance_mode,
            &self.white_balance_modes,
        )?;
        check_optional_choice("power_line_hz", settings.power_line_hz, &self.power_line_hz)?;
        Ok(())
    }
}

fn check_optional_choice<T: PartialEq>(
    field: &'static str, value: Option<T>, allowed: &[T],
) -> Result<(), ImagingError> {
    if let Some(v) = value
        && !allowed.contains(&v)
    {
        return Err(ImagingError::UnsupportedSetting { field });
    }
    Ok(())
}

fn check_optional_range(
    field: &'static str, value: Option<f32>, allowed: Option<FloatRange>,
) -> Result<(), ImagingError> {
    let Some(v) = value else {
        return Ok(());
    };
    let range = allowed.ok_or(ImagingError::UnsupportedSetting { field })?;
    if !range.contains(v) {
        return Err(ImagingError::OutOfRange {
            field,
            value: v,
            min: range.min,
            max: range.max,
        });
    }
    Ok(())
}

/// Current imaging actuator status (`tt:ImagingStatus20`).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
#[non_exhaustive]
pub struct ImagingStatus {
    /// Current normalized focus position (`0.0..=1.0`).
    pub focus_position: f32,
    /// Current focus motor movement status.
    pub focus_move_status: FocusMoveStatus,
}

/// Parsed and validated ONVIF Imaging service request.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum ImagingRequest {
    /// `timg:GetServiceCapabilities`.
    GetServiceCapabilities,
    /// `timg:GetImagingSettings`.
    GetImagingSettings {
        /// Target video source token.
        video_source_token: String,
    },
    /// `timg:SetImagingSettings`.
    SetImagingSettings {
        /// Target video source token.
        video_source_token: String,
        /// Partial or complete imaging settings update.
        settings: ImagingSettings,
        /// Whether the client requested persistent storage (`ForcePersistence`).
        force_persistence: bool,
    },
    /// `timg:GetOptions`.
    GetOptions {
        /// Target video source token.
        video_source_token: String,
    },
    /// `timg:GetStatus`.
    GetStatus {
        /// Target video source token.
        video_source_token: String,
    },
}

/// Backend contract for reading and updating camera imaging controls.
pub trait ImagingController: Send + Sync {
    /// Whether imaging control is currently supported by the underlying camera.
    ///
    /// Dynamic runtime controllers override this so `OnvifService` omits Imaging from
    /// `GetCapabilities` / `GetServices` and returns `404` on `/onvif/imaging_service` when the
    /// attached camera exposes no imaging controls.
    fn is_supported(&self) -> bool {
        true
    }

    /// Read current imaging settings for `video_source_token`.
    ///
    /// # Errors
    ///
    /// Returns [`ImagingError`] if the video source token is unknown or the device fails.
    fn settings(&self, video_source_token: &str) -> Result<ImagingSettings, ImagingError>;

    /// Apply a validated settings update to `video_source_token`.
    ///
    /// # Errors
    ///
    /// Returns [`ImagingError`] if the video source token is unknown, any field is unsupported or
    /// out of bounds, or the device fails.
    fn set_settings(
        &self, video_source_token: &str, settings: &ImagingSettings, force_persistence: bool,
    ) -> Result<(), ImagingError>;

    /// Query supported imaging ranges and modes for `video_source_token`.
    ///
    /// # Errors
    ///
    /// Returns [`ImagingError`] if the video source token is unknown or the device fails.
    fn options(&self, video_source_token: &str) -> Result<ImagingOptions, ImagingError>;

    /// Query current imaging status for `video_source_token`.
    ///
    /// # Errors
    ///
    /// Returns [`ImagingError`] if the video source token is unknown or the device fails.
    fn status(&self, video_source_token: &str) -> Result<ImagingStatus, ImagingError>;
}

#[derive(Debug)]
struct FakeImagingState {
    settings: ImagingSettings,
    status: ImagingStatus,
    last_force_persistence: bool,
}

/// In-memory [`ImagingController`] enforcing [`ImagingOptions`] bounds for hardware-free testing.
#[derive(Debug)]
pub struct FakeImagingController {
    video_source_token: String,
    options: ImagingOptions,
    state: Mutex<FakeImagingState>,
}

impl Default for FakeImagingController {
    fn default() -> Self {
        let initial = ImagingSettings {
            exposure_mode: Some(ExposureMode::Auto),
            exposure_time_us: Some(16_667.0),
            focus_mode: Some(FocusMode::Auto),
            focus_position: Some(0.5),
            white_balance_mode: Some(WhiteBalanceMode::Auto),
            brightness: Some(50.0),
            contrast: Some(50.0),
            power_line_hz: Some(PowerLineFrequency::Hz60),
        };
        Self::new(ImagingOptions::default(), initial)
    }
}

impl FakeImagingController {
    /// Construct a new [`FakeImagingController`] with advertised `options` and `initial` settings.
    #[must_use]
    pub fn new(options: ImagingOptions, initial: ImagingSettings) -> Self {
        let focus_position = initial.focus_position.unwrap_or(0.0);
        Self {
            video_source_token: DEFAULT_VIDEO_SOURCE_TOKEN.to_owned(),
            options,
            state: Mutex::new(FakeImagingState {
                settings: initial,
                status: ImagingStatus {
                    focus_position,
                    focus_move_status: FocusMoveStatus::Idle,
                },
                last_force_persistence: false,
            }),
        }
    }

    /// Override the single accepted `VideoSourceToken` (defaults to
    /// [`DEFAULT_VIDEO_SOURCE_TOKEN`]).
    #[must_use]
    pub fn with_video_source_token(mut self, token: impl Into<String>) -> Self {
        self.video_source_token = token.into();
        self
    }

    /// Current settings stored by this fake controller.
    #[must_use]
    pub fn current_settings(&self) -> ImagingSettings {
        self.lock_state().settings
    }

    /// Last `ForcePersistence` flag observed in `SetImagingSettings`.
    #[must_use]
    pub fn last_force_persistence(&self) -> bool {
        self.lock_state().last_force_persistence
    }

    fn lock_state(&self) -> MutexGuard<'_, FakeImagingState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn check_source(&self, token: &str) -> Result<(), ImagingError> {
        if !is_valid_token(token) {
            return Err(ImagingError::InvalidToken);
        }
        if token != self.video_source_token {
            return Err(ImagingError::NoSource);
        }
        Ok(())
    }
}

impl ImagingController for FakeImagingController {
    fn settings(&self, video_source_token: &str) -> Result<ImagingSettings, ImagingError> {
        self.check_source(video_source_token)?;
        Ok(self.lock_state().settings)
    }

    fn set_settings(
        &self, video_source_token: &str, settings: &ImagingSettings, force_persistence: bool,
    ) -> Result<(), ImagingError> {
        self.check_source(video_source_token)?;
        self.options.validate_settings(settings)?;
        let mut state = self.lock_state();
        state.settings.apply_update(settings);
        if let Some(pos) = settings.focus_position {
            state.status.focus_position = normalize_zero(pos);
        }
        state.last_force_persistence = force_persistence;
        Ok(())
    }

    fn options(&self, video_source_token: &str) -> Result<ImagingOptions, ImagingError> {
        self.check_source(video_source_token)?;
        Ok(self.options.clone())
    }

    fn status(&self, video_source_token: &str) -> Result<ImagingStatus, ImagingError> {
        self.check_source(video_source_token)?;
        Ok(self.lock_state().status)
    }
}

fn require_source_token(op: &Element) -> Result<String, ImagingError> {
    let el = non_nil_child(op, "VideoSourceToken").ok_or(ImagingError::MissingArgument {
        field: "VideoSourceToken",
    })?;
    let raw = el.text.trim();
    if !is_valid_token(raw) {
        return Err(ImagingError::InvalidToken);
    }
    Ok(raw.to_owned())
}

fn parse_optional_f32_child(
    parent: &Element, child_name: &'static str, field: &'static str, min: f32, max: f32,
) -> Result<Option<f32>, ImagingError> {
    let Some(raw) = optional_child_text(parent, child_name) else {
        return Ok(None);
    };
    let parsed = parse_finite_f32(raw).ok_or(ImagingError::InvalidNumber { field })?;
    check_imaging_range(field, parsed, min, max).map(Some)
}

fn parse_imaging_settings(el: &Element) -> Result<ImagingSettings, ImagingError> {
    let brightness = parse_optional_f32_child(
        el,
        "Brightness",
        "brightness",
        MIN_BRIGHTNESS,
        MAX_BRIGHTNESS,
    )?;
    let contrast =
        parse_optional_f32_child(el, "Contrast", "contrast", MIN_CONTRAST, MAX_CONTRAST)?;

    let (exposure_mode, exposure_time_us) = match el.child("Exposure") {
        Some(exp) if !exp.is_xsi_nil() => (
            optional_child_text(exp, "Mode")
                .map(ExposureMode::parse)
                .transpose()?,
            parse_optional_f32_child(
                exp,
                "ExposureTime",
                "exposure_time_us",
                MIN_EXPOSURE_TIME_US,
                MAX_EXPOSURE_TIME_US,
            )?,
        ),
        _ => (None, None),
    };

    let (focus_mode, mut focus_position) = match el.child("Focus") {
        Some(focus) if !focus.is_xsi_nil() => (
            optional_child_text(focus, "AutoFocusMode")
                .map(FocusMode::parse)
                .transpose()?,
            parse_optional_f32_child(
                focus,
                "Position",
                "focus_position",
                MIN_FOCUS_POSITION,
                MAX_FOCUS_POSITION,
            )?,
        ),
        _ => (None, None),
    };

    let white_balance_mode = match el.child("WhiteBalance") {
        Some(wb) if !wb.is_xsi_nil() => optional_child_text(wb, "Mode")
            .map(WhiteBalanceMode::parse)
            .transpose()?,
        _ => None,
    };

    let mut power_line_hz = optional_child_text(el, "PowerLineFrequency")
        .map(PowerLineFrequency::parse)
        .transpose()?;

    if let Some(ext) = el.child("Extension")
        && !ext.is_xsi_nil()
    {
        if focus_position.is_none() {
            focus_position = parse_optional_f32_child(
                ext,
                "FocusPosition",
                "focus_position",
                MIN_FOCUS_POSITION,
                MAX_FOCUS_POSITION,
            )?;
        }
        if power_line_hz.is_none() {
            power_line_hz = optional_child_text(ext, "PowerLineFrequency")
                .map(PowerLineFrequency::parse)
                .transpose()?;
        }
    }

    Ok(ImagingSettings {
        exposure_mode,
        exposure_time_us,
        focus_mode,
        focus_position,
        white_balance_mode,
        brightness,
        contrast,
        power_line_hz,
    })
}

/// Parse an already-unwrapped SOAP `Body` operation element into an [`ImagingRequest`].
pub(crate) fn parse_imaging_element(op: &Element) -> Result<ImagingRequest, ImagingFault> {
    if op.namespace.as_deref() != Some(NS_IMAGING) {
        return Err(Fault::action_not_supported());
    }
    match op.name.as_str() {
        "GetServiceCapabilities" => Ok(ImagingRequest::GetServiceCapabilities),
        "GetImagingSettings" => Ok(ImagingRequest::GetImagingSettings {
            video_source_token: require_source_token(op)?,
        }),
        "SetImagingSettings" => {
            let video_source_token = require_source_token(op)?;
            let settings_el =
                non_nil_child(op, "ImagingSettings").ok_or(ImagingError::MissingArgument {
                    field: "ImagingSettings",
                })?;
            let settings = parse_imaging_settings(settings_el)?;
            let force_persistence = parse_optional_bool(op, "ForcePersistence", false).ok_or(
                ImagingError::InvalidBoolean {
                    field: "ForcePersistence",
                },
            )?;
            Ok(ImagingRequest::SetImagingSettings {
                video_source_token,
                settings,
                force_persistence,
            })
        }
        "GetOptions" => Ok(ImagingRequest::GetOptions {
            video_source_token: require_source_token(op)?,
        }),
        "GetStatus" => Ok(ImagingRequest::GetStatus {
            video_source_token: require_source_token(op)?,
        }),
        _ => Err(Fault::action_not_supported()),
    }
}

/// Parse raw SOAP 1.2 request bytes into a validated [`ImagingRequest`].
///
/// Total: returns [`ImagingFault`] for every malformed, out-of-range, or hostile input and never
/// panics.
///
/// # Errors
///
/// Returns [`ImagingFault`] on XML/SOAP framing errors, unsupported actions, missing arguments, or
/// out-of-range numeric fields.
pub fn parse_imaging_request(body: &[u8]) -> Result<ImagingRequest, ImagingFault> {
    let env = parse_soap_envelope(body)?;
    parse_imaging_element(&env.operation)
}

fn float_range_xml(tag: &str, range: FloatRange) -> String {
    format!(
        "<{tag}><tt:Min>{}</tt:Min><tt:Max>{}</tt:Max></{tag}>",
        normalize_zero(range.min),
        normalize_zero(range.max),
    )
}

fn imaging_settings_xml(settings: &ImagingSettings) -> String {
    let mut xml = String::new();
    if let Some(v) = settings.brightness {
        let _ = write!(xml, "<tt:Brightness>{}</tt:Brightness>", normalize_zero(v));
    }
    if let Some(v) = settings.contrast {
        let _ = write!(xml, "<tt:Contrast>{}</tt:Contrast>", normalize_zero(v));
    }
    if settings.exposure_mode.is_some() || settings.exposure_time_us.is_some() {
        xml.push_str("<tt:Exposure>");
        if let Some(mode) = settings.exposure_mode {
            let _ = write!(xml, "<tt:Mode>{}</tt:Mode>", mode.as_str());
        }
        if let Some(us) = settings.exposure_time_us {
            let _ = write!(
                xml,
                "<tt:ExposureTime>{}</tt:ExposureTime>",
                normalize_zero(us)
            );
        }
        xml.push_str("</tt:Exposure>");
    }
    if let Some(mode) = settings.focus_mode {
        let _ = write!(
            xml,
            "<tt:Focus><tt:AutoFocusMode>{}</tt:AutoFocusMode></tt:Focus>",
            mode.as_str()
        );
    }
    if let Some(mode) = settings.white_balance_mode {
        let _ = write!(
            xml,
            "<tt:WhiteBalance><tt:Mode>{}</tt:Mode></tt:WhiteBalance>",
            mode.as_str()
        );
    }
    if settings.focus_position.is_some() || settings.power_line_hz.is_some() {
        xml.push_str("<tt:Extension>");
        if let Some(pos) = settings.focus_position {
            let _ = write!(
                xml,
                "<tt:FocusPosition>{}</tt:FocusPosition>",
                normalize_zero(pos)
            );
        }
        if let Some(hz) = settings.power_line_hz {
            let _ = write!(
                xml,
                "<tt:PowerLineFrequency>{}</tt:PowerLineFrequency>",
                hz.as_hz()
            );
        }
        xml.push_str("</tt:Extension>");
    }
    xml
}

fn imaging_options_xml(options: &ImagingOptions) -> String {
    let mut xml = String::new();
    if let Some(range) = options.brightness {
        xml.push_str(&float_range_xml("tt:Brightness", range));
    }
    if let Some(range) = options.contrast {
        xml.push_str(&float_range_xml("tt:Contrast", range));
    }
    if !options.exposure_modes.is_empty() || options.exposure_time_us.is_some() {
        xml.push_str("<tt:Exposure>");
        for mode in &options.exposure_modes {
            let _ = write!(xml, "<tt:Mode>{}</tt:Mode>", mode.as_str());
        }
        if let Some(range) = options.exposure_time_us {
            xml.push_str(&float_range_xml("tt:ExposureTime", range));
        }
        xml.push_str("</tt:Exposure>");
    }
    if !options.focus_modes.is_empty() {
        xml.push_str("<tt:Focus>");
        for mode in &options.focus_modes {
            let _ = write!(
                xml,
                "<tt:AutoFocusModes>{}</tt:AutoFocusModes>",
                mode.as_str()
            );
        }
        xml.push_str("</tt:Focus>");
    }
    if !options.white_balance_modes.is_empty() {
        xml.push_str("<tt:WhiteBalance>");
        for mode in &options.white_balance_modes {
            let _ = write!(xml, "<tt:Mode>{}</tt:Mode>", mode.as_str());
        }
        xml.push_str("</tt:WhiteBalance>");
    }
    if options.focus_position.is_some() || !options.power_line_hz.is_empty() {
        xml.push_str("<tt:Extension>");
        if let Some(range) = options.focus_position {
            xml.push_str(&float_range_xml("tt:FocusPosition", range));
        }
        for hz in &options.power_line_hz {
            let _ = write!(
                xml,
                "<tt:PowerLineFrequency>{}</tt:PowerLineFrequency>",
                hz.as_hz()
            );
        }
        xml.push_str("</tt:Extension>");
    }
    xml
}

/// Imaging service `<timg:Capabilities>` XML element, shared between `GetServices` and
/// `GetServiceCapabilities`.
pub(crate) fn capabilities_xml() -> &'static str {
    r#"<timg:Capabilities xmlns:timg="http://www.onvif.org/ver20/imaging/wsdl" ImageStabilization="false" Presets="false" AdaptablePreset="false"/>"#
}

/// Dispatch a parsed [`ImagingRequest`] against `controller`, returning the inner SOAP body XML.
pub(crate) fn dispatch_imaging_request(
    request: ImagingRequest, controller: &dyn ImagingController,
) -> Result<String, ImagingFault> {
    match request {
        ImagingRequest::GetServiceCapabilities => Ok(format!(
            r#"<timg:GetServiceCapabilitiesResponse xmlns:timg="{NS_IMAGING}">{}</timg:GetServiceCapabilitiesResponse>"#,
            capabilities_xml()
        )),
        ImagingRequest::GetImagingSettings { video_source_token } => {
            let settings = controller.settings(&video_source_token)?;
            Ok(format!(
                r#"<timg:GetImagingSettingsResponse xmlns:timg="{NS_IMAGING}"><timg:ImagingSettings>{}</timg:ImagingSettings></timg:GetImagingSettingsResponse>"#,
                imaging_settings_xml(&settings),
            ))
        }
        ImagingRequest::SetImagingSettings {
            video_source_token,
            settings,
            force_persistence,
        } => {
            controller.set_settings(&video_source_token, &settings, force_persistence)?;
            Ok(format!(
                r#"<timg:SetImagingSettingsResponse xmlns:timg="{NS_IMAGING}"/>"#
            ))
        }
        ImagingRequest::GetOptions { video_source_token } => {
            let options = controller.options(&video_source_token)?;
            Ok(format!(
                r#"<timg:GetOptionsResponse xmlns:timg="{NS_IMAGING}"><timg:ImagingOptions>{}</timg:ImagingOptions></timg:GetOptionsResponse>"#,
                imaging_options_xml(&options),
            ))
        }
        ImagingRequest::GetStatus { video_source_token } => {
            let status = controller.status(&video_source_token)?;
            Ok(format!(
                r#"<timg:GetStatusResponse xmlns:timg="{NS_IMAGING}"><timg:Status><tt:FocusStatus20><tt:Position>{}</tt:Position><tt:MoveStatus>{}</tt:MoveStatus></tt:FocusStatus20></timg:Status></timg:GetStatusResponse>"#,
                normalize_zero(status.focus_position),
                status.focus_move_status.as_str(),
            ))
        }
    }
}

/// Parse and execute a raw SOAP 1.2 ONVIF Imaging request against `controller`, returning a
/// complete SOAP 1.2 XML response envelope.
///
/// Total: never panics on arbitrary bytes.
///
/// # Errors
///
/// Returns [`ImagingFault`] for malformed XML, unsupported actions, invalid settings, or
/// controller failures.
pub fn handle_imaging_request(
    body: &[u8], controller: &dyn ImagingController,
) -> Result<String, ImagingFault> {
    let request = parse_imaging_request(body)?;
    let inner = dispatch_imaging_request(request, controller)?;
    Ok(envelope(&inner))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::onvif::soap::{Envelope, FaultCode, NS_DEVICE, NS_SCHEMA, NS_SOAP12, SoapLimits};
    use proptest::prelude::*;

    fn img_envelope(body: &str) -> String {
        format!(
            r#"<s:Envelope xmlns:s="{NS_SOAP12}" xmlns:timg="{NS_IMAGING}" xmlns:tt="{NS_SCHEMA}" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance"><s:Body>{body}</s:Body></s:Envelope>"#
        )
    }

    fn parse_response(xml: &str) -> Envelope {
        Envelope::parse(xml.as_bytes(), &SoapLimits::default()).unwrap()
    }

    #[test]
    fn validates_domain_types_and_options() {
        let range = FloatRange::new(-0.0, 100.0).unwrap();
        assert_eq!(range.min.to_bits(), 0.0_f32.to_bits());
        assert!(range.contains(50.0));
        assert!(!range.contains(f32::NAN));
        assert!(!range.contains(-1.0));
        assert!(!range.contains(101.0));
        assert!(FloatRange::new(f32::NAN, 1.0).is_err());
        assert!(FloatRange::new(0.0, f32::INFINITY).is_err());
        assert!(FloatRange::new(10.0, 5.0).is_err());

        assert_eq!(FocusMoveStatus::Idle.as_str(), "IDLE");
        assert_eq!(FocusMoveStatus::Moving.as_str(), "MOVING");
        assert_eq!(FocusMoveStatus::Unknown.as_str(), "UNKNOWN");
        assert_eq!(
            PowerLineFrequency::from_hz(0),
            Some(PowerLineFrequency::Disabled)
        );
        assert_eq!(
            PowerLineFrequency::from_hz(50),
            Some(PowerLineFrequency::Hz50)
        );
        assert_eq!(
            PowerLineFrequency::from_hz(60),
            Some(PowerLineFrequency::Hz60)
        );
        assert_eq!(PowerLineFrequency::from_hz(75), None);

        let bad_cases = [
            ImagingSettings {
                brightness: Some(f32::NAN),
                ..ImagingSettings::default()
            },
            ImagingSettings {
                contrast: Some(150.0),
                ..ImagingSettings::default()
            },
            ImagingSettings {
                exposure_time_us: Some(0.0),
                ..ImagingSettings::default()
            },
            ImagingSettings {
                focus_position: Some(1.5),
                ..ImagingSettings::default()
            },
        ];
        for bad in bad_cases {
            assert!(bad.validate().is_err());
        }
    }

    #[test]
    fn validates_settings_against_imaging_options() {
        let empty_opts = ImagingOptions {
            brightness: None,
            contrast: None,
            exposure_modes: vec![],
            exposure_time_us: None,
            focus_modes: vec![],
            focus_position: None,
            white_balance_modes: vec![],
            power_line_hz: vec![],
        };
        assert_eq!(
            empty_opts.validate_settings(&ImagingSettings {
                brightness: Some(50.0),
                ..ImagingSettings::default()
            }),
            Err(ImagingError::UnsupportedSetting {
                field: "brightness"
            })
        );
        assert_eq!(
            empty_opts.validate_settings(&ImagingSettings {
                exposure_mode: Some(ExposureMode::Manual),
                ..ImagingSettings::default()
            }),
            Err(ImagingError::UnsupportedSetting {
                field: "exposure_mode"
            })
        );
        assert_eq!(
            empty_opts.validate_settings(&ImagingSettings {
                focus_mode: Some(FocusMode::Manual),
                ..ImagingSettings::default()
            }),
            Err(ImagingError::UnsupportedSetting {
                field: "focus_mode"
            })
        );
        assert_eq!(
            empty_opts.validate_settings(&ImagingSettings {
                white_balance_mode: Some(WhiteBalanceMode::Manual),
                ..ImagingSettings::default()
            }),
            Err(ImagingError::UnsupportedSetting {
                field: "white_balance_mode"
            })
        );
        assert_eq!(
            empty_opts.validate_settings(&ImagingSettings {
                power_line_hz: Some(PowerLineFrequency::Hz50),
                ..ImagingSettings::default()
            }),
            Err(ImagingError::UnsupportedSetting {
                field: "power_line_hz"
            })
        );

        let narrow_opts = ImagingOptions {
            brightness: Some(FloatRange::new(10.0, 90.0).unwrap()),
            ..ImagingOptions::default()
        };
        assert!(matches!(
            narrow_opts.validate_settings(&ImagingSettings {
                brightness: Some(5.0),
                ..ImagingSettings::default()
            }),
            Err(ImagingError::OutOfRange {
                field: "brightness",
                ..
            })
        ));
    }

    #[test]
    fn get_set_options_and_status_round_trip() {
        let controller = FakeImagingController::default().with_video_source_token("src_0");
        assert!(format!("{controller:?}").contains("FakeImagingState"));

        // GetImagingSettings
        let get_xml = handle_imaging_request(
            img_envelope(
                "<timg:GetImagingSettings><timg:VideoSourceToken>src_0</timg:VideoSourceToken></timg:GetImagingSettings>",
            )
            .as_bytes(),
            &controller,
        )
        .unwrap();
        let get_env = parse_response(&get_xml);
        assert!(
            get_env
                .operation
                .is(NS_IMAGING, "GetImagingSettingsResponse")
        );
        assert!(get_xml.contains("<tt:Brightness>50</tt:Brightness>"));
        assert!(get_xml.contains("<tt:PowerLineFrequency>60</tt:PowerLineFrequency>"));

        // SetImagingSettings with all fields (including Extension and ForcePersistence=true)
        let set_xml = handle_imaging_request(
            img_envelope(
                "<timg:SetImagingSettings><timg:VideoSourceToken>src_0</timg:VideoSourceToken>\
                 <timg:ImagingSettings>\
                 <tt:Brightness>72.5</tt:Brightness>\
                 <tt:Contrast>40</tt:Contrast>\
                 <tt:Exposure><tt:Mode>MANUAL</tt:Mode><tt:ExposureTime>8333</tt:ExposureTime></tt:Exposure>\
                 <tt:Focus><tt:AutoFocusMode>MANUAL</tt:AutoFocusMode><tt:Position>0.75</tt:Position></tt:Focus>\
                 <tt:WhiteBalance><tt:Mode>MANUAL</tt:Mode></tt:WhiteBalance>\
                 <tt:Extension><tt:PowerLineFrequency>50</tt:PowerLineFrequency></tt:Extension>\
                 </timg:ImagingSettings>\
                 <timg:ForcePersistence>true</timg:ForcePersistence>\
                 </timg:SetImagingSettings>",
            )
            .as_bytes(),
            &controller,
        )
        .unwrap();
        assert!(
            parse_response(&set_xml)
                .operation
                .is(NS_IMAGING, "SetImagingSettingsResponse")
        );
        assert!(controller.last_force_persistence());
        assert_eq!(
            controller.current_settings(),
            ImagingSettings {
                exposure_mode: Some(ExposureMode::Manual),
                exposure_time_us: Some(8333.0),
                focus_mode: Some(FocusMode::Manual),
                focus_position: Some(0.75),
                white_balance_mode: Some(WhiteBalanceMode::Manual),
                brightness: Some(72.5),
                contrast: Some(40.0),
                power_line_hz: Some(PowerLineFrequency::Hz50),
            }
        );

        // Partial SetImagingSettings using Extension FocusPosition + top-level PowerLineFrequency=0.
        handle_imaging_request(
            img_envelope(
                "<timg:SetImagingSettings><timg:VideoSourceToken>src_0</timg:VideoSourceToken>\
                 <timg:ImagingSettings>\
                 <tt:PowerLineFrequency>0</tt:PowerLineFrequency>\
                 <tt:Extension><tt:FocusPosition>0.25</tt:FocusPosition></tt:Extension>\
                 </timg:ImagingSettings>\
                 </timg:SetImagingSettings>",
            )
            .as_bytes(),
            &controller,
        )
        .unwrap();
        assert!(!controller.last_force_persistence());
        assert_eq!(controller.current_settings().focus_position, Some(0.25));
        assert_eq!(
            controller.current_settings().power_line_hz,
            Some(PowerLineFrequency::Disabled)
        );
        // Unspecified fields preserved.
        assert_eq!(controller.current_settings().brightness, Some(72.5));

        // GetOptions
        let opts_xml = handle_imaging_request(
            img_envelope(
                "<timg:GetOptions><timg:VideoSourceToken>src_0</timg:VideoSourceToken></timg:GetOptions>",
            )
            .as_bytes(),
            &controller,
        )
        .unwrap();
        let opts_env = parse_response(&opts_xml);
        assert!(opts_env.operation.is(NS_IMAGING, "GetOptionsResponse"));
        assert!(opts_xml.contains("<tt:AutoFocusModes>AUTO</tt:AutoFocusModes>"));
        assert!(opts_xml.contains("<tt:AutoFocusModes>MANUAL</tt:AutoFocusModes>"));

        // GetStatus reflects updated focus position.
        let status_xml = handle_imaging_request(
            img_envelope(
                "<timg:GetStatus><timg:VideoSourceToken>src_0</timg:VideoSourceToken></timg:GetStatus>",
            )
            .as_bytes(),
            &controller,
        )
        .unwrap();
        let status_env = parse_response(&status_xml);
        assert!(status_env.operation.is(NS_IMAGING, "GetStatusResponse"));
        assert!(status_xml.contains("<tt:Position>0.25</tt:Position>"));
        assert!(status_xml.contains("<tt:MoveStatus>IDLE</tt:MoveStatus>"));
    }

    #[test]
    fn empty_settings_and_options_serialize_cleanly() {
        // Empty settings and empty options serialize cleanly.
        let empty = FakeImagingController::new(
            ImagingOptions {
                brightness: None,
                contrast: None,
                exposure_modes: vec![],
                exposure_time_us: None,
                focus_modes: vec![],
                focus_position: None,
                white_balance_modes: vec![],
                power_line_hz: vec![],
            },
            ImagingSettings::default(),
        );
        let empty_settings_xml = handle_imaging_request(
            img_envelope(
                "<timg:GetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken></timg:GetImagingSettings>",
            )
            .as_bytes(),
            &empty,
        )
        .unwrap();
        assert!(empty_settings_xml.contains("<timg:ImagingSettings></timg:ImagingSettings>"));
        let empty_opts_xml = handle_imaging_request(
            img_envelope(
                "<timg:GetOptions><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken></timg:GetOptions>",
            )
            .as_bytes(),
            &empty,
        )
        .unwrap();
        assert!(empty_opts_xml.contains("<timg:ImagingOptions></timg:ImagingOptions>"));
    }

    #[test]
    fn rejects_invalid_xml_namespaces_enums_numbers_and_sources() {
        let controller = FakeImagingController::default();

        // Wrong namespace and unknown action -> Receiver / ActionNotSupported.
        let wrong_ns = format!(
            r#"<s:Envelope xmlns:s="{NS_SOAP12}" xmlns:tds="{NS_DEVICE}"><s:Body><tds:GetOptions/></s:Body></s:Envelope>"#
        );
        let err = handle_imaging_request(wrong_ns.as_bytes(), &controller).unwrap_err();
        assert_eq!(err.code, FaultCode::Receiver);
        assert!(err.to_envelope().contains("ter:ActionNotSupported"));

        let unknown_op = img_envelope("<timg:UnknownOp/>");
        let err = handle_imaging_request(unknown_op.as_bytes(), &controller).unwrap_err();
        assert_eq!(err.code, FaultCode::Receiver);

        // Unknown VideoSourceToken -> ter:NoSource.
        let no_src = handle_imaging_request(
            img_envelope(
                "<timg:GetStatus><timg:VideoSourceToken>missing</timg:VideoSourceToken></timg:GetStatus>",
            )
            .as_bytes(),
            &controller,
        )
        .unwrap_err();
        assert_eq!(no_src.http_status(), 400);
        assert!(no_src.to_envelope().contains("ter:NoSource"));

        for bad_body in [
            "<timg:GetImagingSettings/>",
            "<timg:GetImagingSettings><timg:VideoSourceToken>bad space</timg:VideoSourceToken></timg:GetImagingSettings>",
            "<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken></timg:SetImagingSettings>",
            "<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings><tt:Brightness>NaN</tt:Brightness></timg:ImagingSettings></timg:SetImagingSettings>",
            "<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings><tt:Brightness>inf</tt:Brightness></timg:ImagingSettings></timg:SetImagingSettings>",
            "<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings><tt:Brightness>105</tt:Brightness></timg:ImagingSettings></timg:SetImagingSettings>",
            "<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings><tt:Contrast>-1</tt:Contrast></timg:ImagingSettings></timg:SetImagingSettings>",
            "<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings><tt:Exposure><tt:Mode>BOGUS</tt:Mode></tt:Exposure></timg:ImagingSettings></timg:SetImagingSettings>",
            "<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings><tt:Exposure><tt:ExposureTime>-5</tt:ExposureTime></tt:Exposure></timg:ImagingSettings></timg:SetImagingSettings>",
            "<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings><tt:Focus><tt:AutoFocusMode>FAST</tt:AutoFocusMode></tt:Focus></timg:ImagingSettings></timg:SetImagingSettings>",
            "<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings><tt:Focus><tt:Position>2.0</tt:Position></tt:Focus></timg:ImagingSettings></timg:SetImagingSettings>",
            "<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings><tt:WhiteBalance><tt:Mode>DAYLIGHT</tt:Mode></tt:WhiteBalance></timg:ImagingSettings></timg:SetImagingSettings>",
            "<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings><tt:PowerLineFrequency>abc</tt:PowerLineFrequency></timg:ImagingSettings></timg:SetImagingSettings>",
            "<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings><tt:PowerLineFrequency>99</tt:PowerLineFrequency></timg:ImagingSettings></timg:SetImagingSettings>",
            "<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings/><timg:ForcePersistence>nope</timg:ForcePersistence></timg:SetImagingSettings>",
        ] {
            let err =
                handle_imaging_request(img_envelope(bad_body).as_bytes(), &controller).unwrap_err();
            assert_eq!(err.code, FaultCode::Sender, "{bad_body}");
            assert_eq!(err.http_status(), 400, "{bad_body}");
        }

        // Direct controller validation guard for invalid token and internal error mapping.
        assert_eq!(
            controller.settings("bad space"),
            Err(ImagingError::InvalidToken)
        );
        let fault = ImagingFault::from(ImagingError::Controller("secret driver detail".to_owned()));
        assert_eq!(fault.http_status(), 500);
        assert!(!fault.to_envelope().contains("secret driver detail"));
    }

    #[test]
    fn imaging_settings_accept_xsi_nil_and_empty_optional_fields() {
        for inner in [
            "<tt:Brightness/><tt:Contrast>   </tt:Contrast>\
             <tt:Exposure><tt:Mode/><tt:ExposureTime>  </tt:ExposureTime></tt:Exposure>\
             <tt:Focus><tt:AutoFocusMode>   </tt:AutoFocusMode><tt:Position/></tt:Focus>\
             <tt:WhiteBalance><tt:Mode/></tt:WhiteBalance>\
             <tt:PowerLineFrequency/>\
             <tt:Extension><tt:FocusPosition/><tt:PowerLineFrequency>  </tt:PowerLineFrequency></tt:Extension>",
            r#"<tt:Brightness xsi:nil="true">NaN</tt:Brightness><tt:Contrast xsi:nil="1">bad</tt:Contrast><tt:Exposure><tt:Mode xsi:nil="true">BOGUS</tt:Mode><tt:ExposureTime xsi:nil="1">-5</tt:ExposureTime></tt:Exposure><tt:Focus><tt:AutoFocusMode xsi:nil="true">FAST</tt:AutoFocusMode><tt:Position xsi:nil="1">9</tt:Position></tt:Focus><tt:WhiteBalance><tt:Mode xsi:nil="true">DAYLIGHT</tt:Mode></tt:WhiteBalance><tt:PowerLineFrequency xsi:nil="1">99</tt:PowerLineFrequency><tt:Extension><tt:FocusPosition xsi:nil="true">9</tt:FocusPosition><tt:PowerLineFrequency xsi:nil="1">99</tt:PowerLineFrequency></tt:Extension>"#,
            r#"<tt:Exposure xsi:nil="true"><tt:Mode>BOGUS</tt:Mode></tt:Exposure><tt:Focus xsi:nil="1"><tt:AutoFocusMode>FAST</tt:AutoFocusMode></tt:Focus><tt:WhiteBalance xsi:nil="true"><tt:Mode>DAYLIGHT</tt:Mode></tt:WhiteBalance><tt:Extension xsi:nil="1"><tt:FocusPosition>9</tt:FocusPosition><tt:PowerLineFrequency>99</tt:PowerLineFrequency></tt:Extension>"#,
        ] {
            let body = format!(
                "<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings>{inner}</timg:ImagingSettings></timg:SetImagingSettings>"
            );
            assert_eq!(
                parse_imaging_request(img_envelope(&body).as_bytes()).unwrap(),
                ImagingRequest::SetImagingSettings {
                    video_source_token: "video_source_0".to_owned(),
                    settings: ImagingSettings::default(),
                    force_persistence: false,
                },
                "{inner}"
            );
        }

        for bad_inner in [
            r#"<tt:Brightness xsi:nil="false">NaN</tt:Brightness>"#,
            r#"<tt:Exposure nil="true"><tt:Mode>BOGUS</tt:Mode></tt:Exposure>"#,
            r#"<tt:Focus xmlns:foo="urn:other" foo:nil="1"><tt:AutoFocusMode>FAST</tt:AutoFocusMode></tt:Focus>"#,
            r#"<tt:WhiteBalance xsi:nil="false"><tt:Mode>DAYLIGHT</tt:Mode></tt:WhiteBalance>"#,
            r#"<tt:Extension xsi:nil="false"><tt:PowerLineFrequency>99</tt:PowerLineFrequency></tt:Extension>"#,
        ] {
            let body = format!(
                "<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings>{bad_inner}</timg:ImagingSettings></timg:SetImagingSettings>"
            );
            let err = parse_imaging_request(img_envelope(&body).as_bytes()).unwrap_err();
            assert_eq!(err.code, FaultCode::Sender, "{bad_inner}");
            assert_eq!(err.http_status(), 400, "{bad_inner}");
        }
    }

    #[test]
    fn force_persistence_accepts_xsi_nil_and_empty_text() {
        for elem in [
            "<timg:ForcePersistence/>",
            "<timg:ForcePersistence>   </timg:ForcePersistence>",
            r#"<timg:ForcePersistence xsi:nil="true"/>"#,
            r#"<timg:ForcePersistence xsi:nil="1">nope</timg:ForcePersistence>"#,
            r#"<timg:ForcePersistence xmlns:foo="urn:other" foo:nil="false" xsi:nil="true">nope</timg:ForcePersistence>"#,
        ] {
            let body = format!(
                "<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings/>{elem}</timg:SetImagingSettings>"
            );
            assert_eq!(
                parse_imaging_request(img_envelope(&body).as_bytes()).unwrap(),
                ImagingRequest::SetImagingSettings {
                    video_source_token: "video_source_0".to_owned(),
                    settings: ImagingSettings::default(),
                    force_persistence: false,
                }
            );
        }

        let explicit = parse_imaging_request(
            img_envelope(
                r#"<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings/><timg:ForcePersistence xsi:nil="false">true</timg:ForcePersistence></timg:SetImagingSettings>"#,
            )
            .as_bytes(),
        )
        .unwrap();
        assert_eq!(
            explicit,
            ImagingRequest::SetImagingSettings {
                video_source_token: "video_source_0".to_owned(),
                settings: ImagingSettings::default(),
                force_persistence: true,
            }
        );

        for bad_elem in [
            r#"<timg:ForcePersistence xsi:nil="false">nope</timg:ForcePersistence>"#,
            r#"<timg:ForcePersistence nil="true">nope</timg:ForcePersistence>"#,
            r#"<timg:ForcePersistence xmlns:foo="urn:other" foo:nil="1">nope</timg:ForcePersistence>"#,
        ] {
            let body = format!(
                "<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings/>{bad_elem}</timg:SetImagingSettings>"
            );
            let rejected = parse_imaging_request(img_envelope(&body).as_bytes()).unwrap_err();
            assert_eq!(rejected.code, FaultCode::Sender, "{bad_elem}");
            assert_eq!(rejected.http_status(), 400, "{bad_elem}");
        }
    }

    #[test]
    fn required_source_token_and_settings_reject_xsi_nil() {
        for bad_body in [
            r#"<timg:GetImagingSettings><timg:VideoSourceToken xsi:nil="true">video_source_0</timg:VideoSourceToken></timg:GetImagingSettings>"#,
            r#"<timg:GetOptions><timg:VideoSourceToken xsi:nil="1">video_source_0</timg:VideoSourceToken></timg:GetOptions>"#,
            r#"<timg:GetStatus><timg:VideoSourceToken xsi:nil="true">video_source_0</timg:VideoSourceToken></timg:GetStatus>"#,
            r#"<timg:SetImagingSettings><timg:VideoSourceToken xsi:nil="1">video_source_0</timg:VideoSourceToken><timg:ImagingSettings/></timg:SetImagingSettings>"#,
            r#"<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings xsi:nil="true"><tt:Brightness>50</tt:Brightness></timg:ImagingSettings></timg:SetImagingSettings>"#,
            r#"<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings xsi:nil="1"/></timg:SetImagingSettings>"#,
        ] {
            let err = parse_imaging_request(img_envelope(bad_body).as_bytes()).unwrap_err();
            assert_eq!(err.code, FaultCode::Sender, "{bad_body}");
            assert_eq!(err.http_status(), 400, "{bad_body}");
            assert!(
                err.reason.contains("missing required imaging argument"),
                "{bad_body}"
            );
        }

        let empty_token = parse_imaging_request(
            img_envelope("<timg:GetStatus><timg:VideoSourceToken/></timg:GetStatus>").as_bytes(),
        )
        .unwrap_err();
        assert!(
            empty_token
                .reason
                .contains("invalid imaging video source token")
        );

        let non_nil = parse_imaging_request(
            img_envelope(
                r#"<timg:SetImagingSettings><timg:VideoSourceToken xsi:nil="false">video_source_0</timg:VideoSourceToken><timg:ImagingSettings xsi:nil="false"><tt:Brightness>50</tt:Brightness></timg:ImagingSettings></timg:SetImagingSettings>"#,
            )
            .as_bytes(),
        )
        .unwrap();
        assert!(matches!(
            non_nil,
            ImagingRequest::SetImagingSettings {
                settings: ImagingSettings {
                    brightness: Some(50.0),
                    ..
                },
                ..
            }
        ));
    }

    #[test]
    fn covers_auto_modes_partial_xml_and_remaining_error_paths() {
        let controller = FakeImagingController::default();

        // AUTO modes + brightness-only update (covers None branches for focus_position/power_line_hz).
        handle_imaging_request(
            img_envelope(
                "<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken>\
                 <timg:ImagingSettings>\
                 <tt:Brightness>65</tt:Brightness>\
                 <tt:Exposure><tt:Mode>AUTO</tt:Mode></tt:Exposure>\
                 <tt:Focus><tt:AutoFocusMode>AUTO</tt:AutoFocusMode></tt:Focus>\
                 <tt:WhiteBalance><tt:Mode>AUTO</tt:Mode></tt:WhiteBalance>\
                 </timg:ImagingSettings></timg:SetImagingSettings>",
            )
            .as_bytes(),
            &controller,
        )
        .unwrap();

        // Partial settings/options serialization (mode-only exposure, time-only exposure, single-field extensions).
        let partial_a = FakeImagingController::new(
            ImagingOptions {
                brightness: None,
                contrast: None,
                exposure_modes: vec![ExposureMode::Auto],
                exposure_time_us: None,
                focus_modes: vec![],
                focus_position: None,
                white_balance_modes: vec![],
                power_line_hz: vec![PowerLineFrequency::Hz60],
            },
            ImagingSettings {
                exposure_mode: Some(ExposureMode::Auto),
                focus_position: Some(0.4),
                ..ImagingSettings::default()
            },
        );
        assert!(
            handle_imaging_request(
                img_envelope(
                    "<timg:GetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken></timg:GetImagingSettings>"
                ).as_bytes(),
                &partial_a
            )
            .unwrap()
            .contains("<tt:FocusPosition>0.4</tt:FocusPosition>")
        );
        assert!(
            handle_imaging_request(
                img_envelope(
                    "<timg:GetOptions><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken></timg:GetOptions>"
                ).as_bytes(),
                &partial_a
            )
            .unwrap()
            .contains("<tt:PowerLineFrequency>60</tt:PowerLineFrequency>")
        );

        let partial_b = FakeImagingController::new(
            ImagingOptions::default(),
            ImagingSettings {
                exposure_time_us: Some(5000.0),
                power_line_hz: Some(PowerLineFrequency::Hz50),
                ..ImagingSettings::default()
            },
        );
        assert!(
            handle_imaging_request(
                img_envelope(
                    "<timg:GetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken></timg:GetImagingSettings>"
                ).as_bytes(),
                &partial_b
            )
            .unwrap()
            .contains("<tt:ExposureTime>5000</tt:ExposureTime>")
        );
    }

    #[test]
    fn covers_remaining_imaging_validation_and_dispatch_errors() {
        let controller = FakeImagingController::default();

        // validate_settings failures for invalid global settings, contrast, exposure_time_us, focus_position.
        let opts = ImagingOptions {
            contrast: None,
            exposure_time_us: None,
            focus_position: None,
            ..ImagingOptions::default()
        };
        assert!(
            opts.validate_settings(&ImagingSettings {
                brightness: Some(f32::NAN),
                ..ImagingSettings::default()
            })
            .is_err()
        );
        assert!(
            opts.validate_settings(&ImagingSettings {
                contrast: Some(50.0),
                ..ImagingSettings::default()
            })
            .is_err()
        );
        assert!(
            opts.validate_settings(&ImagingSettings {
                exposure_time_us: Some(1000.0),
                ..ImagingSettings::default()
            })
            .is_err()
        );
        assert!(
            opts.validate_settings(&ImagingSettings {
                focus_position: Some(0.5),
                ..ImagingSettings::default()
            })
            .is_err()
        );

        // Remaining parse and controller error paths across all four Imaging actions.
        for bad_body in [
            "<timg:GetOptions/>",
            "<timg:GetStatus/>",
            "<timg:GetImagingSettings><timg:VideoSourceToken>missing</timg:VideoSourceToken></timg:GetImagingSettings>",
            "<timg:SetImagingSettings><timg:VideoSourceToken>missing</timg:VideoSourceToken><timg:ImagingSettings/></timg:SetImagingSettings>",
            "<timg:GetOptions><timg:VideoSourceToken>missing</timg:VideoSourceToken></timg:GetOptions>",
            "<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings><tt:Exposure><tt:ExposureTime>5</tt:ExposureTime></tt:Exposure></timg:ImagingSettings></timg:SetImagingSettings>",
            "<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings><tt:Extension><tt:FocusPosition>9</tt:FocusPosition></tt:Extension></timg:ImagingSettings></timg:SetImagingSettings>",
            "<timg:SetImagingSettings><timg:VideoSourceToken>video_source_0</timg:VideoSourceToken><timg:ImagingSettings><tt:Extension><tt:PowerLineFrequency>99</tt:PowerLineFrequency></tt:Extension></timg:ImagingSettings></timg:SetImagingSettings>",
        ] {
            let err =
                handle_imaging_request(img_envelope(bad_body).as_bytes(), &controller).unwrap_err();
            assert_eq!(err.code, FaultCode::Sender, "{bad_body}");
        }

        assert!(controller.is_supported());
        let service_caps = handle_imaging_request(
            img_envelope("<timg:GetServiceCapabilities/>").as_bytes(),
            &controller,
        )
        .unwrap();
        assert!(service_caps.contains("GetServiceCapabilitiesResponse"));
        assert!(service_caps.contains("ImageStabilization=\"false\""));
    }

    proptest! {
        #[test]
        fn imaging_parsers_never_panic_on_arbitrary_bytes(
            bytes in prop::collection::vec(any::<u8>(), 0..512),
            val in "[A-Za-z0-9.+\\-eE]{0,16}",
            tok in "[A-Za-z0-9_.-]{0,20}",
        ) {
            let controller = FakeImagingController::default();
            let _ = parse_imaging_request(&bytes);
            let _ = handle_imaging_request(&bytes, &controller);
            let xml = img_envelope(&format!(
                "<timg:SetImagingSettings><timg:VideoSourceToken>{tok}</timg:VideoSourceToken><timg:ImagingSettings><tt:Brightness>{val}</tt:Brightness><tt:Exposure><tt:Mode>{val}</tt:Mode><tt:ExposureTime>{val}</tt:ExposureTime></tt:Exposure><tt:Focus><tt:AutoFocusMode>{val}</tt:AutoFocusMode><tt:Position>{val}</tt:Position></tt:Focus><tt:WhiteBalance><tt:Mode>{val}</tt:Mode></tt:WhiteBalance><tt:PowerLineFrequency>{val}</tt:PowerLineFrequency></timg:ImagingSettings><timg:ForcePersistence>{val}</timg:ForcePersistence></timg:SetImagingSettings>"
            ));
            let _ = parse_imaging_request(xml.as_bytes());
            let _ = handle_imaging_request(xml.as_bytes(), &controller);
        }
    }
}
