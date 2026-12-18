//! Portable V4L2/UVC control descriptors, clamping, and ONVIF PTZ & Imaging mappings.
//!
//! Translates standard Linux V4L2 user and camera-class controls (`VIDIOC_QUERY_EXT_CTRL`,
//! `VIDIOC_G_EXT_CTRLS`, `VIDIOC_S_EXT_CTRLS`) into validated, strictly clamped ONVIF
//! `PTZService` and `ImagingService` types with zero platform-specific `ioctl` dependencies.
//!
//! References:
//! - [Linux V4L2 Extended Controls API](https://docs.kernel.org/userspace-api/media/v4l/extended-controls.html)
//! - [USB Video Class (UVC) 1.5 specification](https://www.usb.org/document-library/video-class-v15-document-set)
//! - [ONVIF PTZ Service Specification](https://www.onvif.org/specs/srv/ptz/ONVIF-PTZ-Service-Spec.pdf)
//! - [ONVIF Imaging Service Specification](https://www.onvif.org/specs/srv/img/ONVIF-Imaging-Service-Spec.pdf)

use std::collections::BTreeMap;

use crate::onvif::imaging::{
    ExposureMode, FloatRange, FocusMode, FocusMoveStatus, ImagingError, ImagingOptions,
    ImagingSettings, ImagingStatus, MAX_BRIGHTNESS, MAX_CONTRAST, MAX_EXPOSURE_TIME_US,
    MAX_FOCUS_POSITION, MIN_BRIGHTNESS, MIN_CONTRAST, MIN_EXPOSURE_TIME_US, MIN_FOCUS_POSITION,
    PowerLineFrequency, WhiteBalanceMode,
};
use crate::onvif::ptz::{
    MAX_PRESETS, PtzAxes, PtzCapabilities, PtzError, PtzMoveModes, PtzPosition, PtzPreset,
};
use crate::onvif::xml::{is_valid_label, is_valid_token};

/// Standard Linux V4L2 control IDs (`V4L2_CID_*`) probed for UVC PTZ and Imaging mapping.
pub(crate) mod ctrl_id {
    /// `V4L2_CID_BRIGHTNESS` (`0x0098_0900`).
    pub(crate) const BRIGHTNESS: u32 = 0x0098_0900;
    /// `V4L2_CID_CONTRAST` (`0x0098_0901`).
    pub(crate) const CONTRAST: u32 = 0x0098_0901;
    /// `V4L2_CID_SATURATION` (`0x0098_0902`).
    pub(crate) const SATURATION: u32 = 0x0098_0902;
    /// `V4L2_CID_AUTO_WHITE_BALANCE` (`0x0098_090c`).
    pub(crate) const AUTO_WHITE_BALANCE: u32 = 0x0098_090c;
    /// `V4L2_CID_POWER_LINE_FREQUENCY` (`0x0098_0918`).
    pub(crate) const POWER_LINE_FREQUENCY: u32 = 0x0098_0918;
    /// `V4L2_CID_WHITE_BALANCE_TEMPERATURE` (`0x0098_091a`).
    pub(crate) const WHITE_BALANCE_TEMPERATURE: u32 = 0x0098_091a;
    /// `V4L2_CID_SHARPNESS` (`0x0098_091b`).
    pub(crate) const SHARPNESS: u32 = 0x0098_091b;
    /// `V4L2_CID_EXPOSURE_AUTO` (`0x009a_0901`).
    pub(crate) const EXPOSURE_AUTO: u32 = 0x009a_0901;
    /// `V4L2_CID_EXPOSURE_ABSOLUTE` (`0x009a_0902`).
    pub(crate) const EXPOSURE_ABSOLUTE: u32 = 0x009a_0902;
    /// `V4L2_CID_PAN_ABSOLUTE` (`0x009a_0908`).
    pub(crate) const PAN_ABSOLUTE: u32 = 0x009a_0908;
    /// `V4L2_CID_TILT_ABSOLUTE` (`0x009a_0909`).
    pub(crate) const TILT_ABSOLUTE: u32 = 0x009a_0909;
    /// `V4L2_CID_FOCUS_ABSOLUTE` (`0x009a_090a`).
    pub(crate) const FOCUS_ABSOLUTE: u32 = 0x009a_090a;
    /// `V4L2_CID_FOCUS_AUTO` (`0x009a_090c`).
    pub(crate) const FOCUS_AUTO: u32 = 0x009a_090c;
    /// `V4L2_CID_ZOOM_ABSOLUTE` (`0x009a_090d`).
    pub(crate) const ZOOM_ABSOLUTE: u32 = 0x009a_090d;
}

/// Ordered list of all standard V4L2 control IDs probed when opening a [`super::V4l2Camera`].
pub(crate) const STANDARD_CONTROL_IDS: [u32; 14] = [
    ctrl_id::BRIGHTNESS,
    ctrl_id::CONTRAST,
    ctrl_id::SATURATION,
    ctrl_id::AUTO_WHITE_BALANCE,
    ctrl_id::POWER_LINE_FREQUENCY,
    ctrl_id::WHITE_BALANCE_TEMPERATURE,
    ctrl_id::SHARPNESS,
    ctrl_id::EXPOSURE_AUTO,
    ctrl_id::EXPOSURE_ABSOLUTE,
    ctrl_id::PAN_ABSOLUTE,
    ctrl_id::TILT_ABSOLUTE,
    ctrl_id::FOCUS_ABSOLUTE,
    ctrl_id::FOCUS_AUTO,
    ctrl_id::ZOOM_ABSOLUTE,
];

/// V4L2 `EXPOSURE_AUTO` value for manual exposure (`V4L2_EXPOSURE_MANUAL`).
const V4L2_EXPOSURE_MANUAL: i32 = 1;
/// V4L2 `EXPOSURE_AUTO` value for auto exposure (`V4L2_EXPOSURE_APERTURE_PRIORITY`).
const V4L2_EXPOSURE_APERTURE_PRIORITY: i32 = 3;
/// V4L2 `EXPOSURE_AUTO` fallback value for auto exposure (`V4L2_EXPOSURE_AUTO`).
const V4L2_EXPOSURE_AUTO: i32 = 0;

/// Maximum `EXPOSURE_ABSOLUTE` ticks (`100 us` per tick) fitting `MAX_EXPOSURE_TIME_US` (`10 s`).
const MAX_EXPOSURE_TICKS: i64 = 100_000;
/// `EXPOSURE_ABSOLUTE` tick duration in microseconds (`100 us` per V4L2 spec).
const EXPOSURE_TICK_US_F32: f32 = 100.0;
/// Fixed-point basis-points denominator (`10_000` = `100.00%`).
const SCALE_BPS: i64 = 10_000;

/// Value representation kind of a supported V4L2 scalar or menu control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum V4l2ControlKind {
    /// Signed 32-bit integer range (`V4L2_CTRL_TYPE_INTEGER`).
    Integer,
    /// Boolean toggle (`V4L2_CTRL_TYPE_BOOLEAN`, `0` or `1`).
    Boolean,
    /// Discrete menu selector (`V4L2_CTRL_TYPE_MENU` or `V4L2_CTRL_TYPE_INTEGER_MENU`).
    Menu,
}

/// Sanitized descriptor for one V4L2 control discovered via `VIDIOC_QUERY_EXT_CTRL`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct V4l2ControlDesc {
    /// V4L2 control identifier (`V4L2_CID_*`).
    pub id: u32,
    /// Control value kind (`Integer`, `Boolean`, or `Menu`).
    pub kind: V4l2ControlKind,
    /// Inclusive minimum value.
    pub min: i32,
    /// Inclusive maximum value.
    pub max: i32,
    /// Step size (`1` for continuous integers; `> 0` for discrete steps).
    pub step: i32,
    /// Driver-reported default value.
    pub default: i32,
    /// Whether the driver marked the control read-only or grabbed.
    pub read_only: bool,
}

impl V4l2ControlDesc {
    /// Whether this control is writable and spans at least two distinct values (`min < max`).
    #[must_use]
    pub const fn is_writable(&self) -> bool {
        !self.read_only && self.min < self.max
    }

    /// Clamp `raw` into `min..=max` and align to the nearest `step` from `min`.
    ///
    /// Returns `self.min` when `self.min >= self.max`, and skips step alignment when `self.step <= 0`.
    #[must_use]
    pub fn clamp_value(&self, raw: i32) -> i32 {
        if self.min >= self.max {
            return self.min;
        }
        let min = i64::from(self.min);
        let max = i64::from(self.max);
        let clamped = i64::from(raw).clamp(min, max);
        let aligned = align_to_step(clamped, min, max, i64::from(self.step));
        i32::try_from(aligned.clamp(min, max)).unwrap_or(self.min)
    }
}

/// Align an already-clamped `i64` value in `min..=max` to the nearest `step` from `min`.
const fn align_to_step(clamped: i64, min: i64, max: i64, step: i64) -> i64 {
    if step <= 0 {
        return clamped;
    }
    let offset = clamped - min;
    let rem = offset % step;
    let down = clamped - rem;
    let up = down + step;
    if up <= max && rem * 2 >= step {
        up
    } else {
        down
    }
}

/// Deterministic table of probed [`V4l2ControlDesc`] entries keyed by V4L2 control ID.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct V4l2ControlTable {
    controls: BTreeMap<u32, V4l2ControlDesc>,
}

impl V4l2ControlTable {
    /// Create an empty control table.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            controls: BTreeMap::new(),
        }
    }

    /// Insert or replace a control descriptor keyed by `desc.id`.
    pub fn insert(&mut self, desc: V4l2ControlDesc) {
        self.controls.insert(desc.id, desc);
    }

    /// Look up a control descriptor by V4L2 control ID.
    #[must_use]
    pub fn get(&self, id: u32) -> Option<&V4l2ControlDesc> {
        self.controls.get(&id)
    }

    /// Whether `id` is present in this table.
    #[must_use]
    pub fn contains(&self, id: u32) -> bool {
        self.controls.contains_key(&id)
    }

    /// Whether this table holds zero controls.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.controls.is_empty()
    }

    /// Number of controls in this table.
    #[must_use]
    pub fn len(&self) -> usize {
        self.controls.len()
    }

    /// Iterate over all control descriptors in ascending control-ID order.
    pub fn iter(&self) -> impl Iterator<Item = &V4l2ControlDesc> {
        self.controls.values()
    }
}

impl FromIterator<V4l2ControlDesc> for V4l2ControlTable {
    fn from_iter<T: IntoIterator<Item = V4l2ControlDesc>>(iter: T) -> Self {
        let mut table = Self::new();
        for desc in iter {
            table.insert(desc);
        }
        table
    }
}

fn sanitize_f32(value: f32, min: f32, max: f32, nan_fallback: f32) -> f32 {
    if value.is_nan() {
        nan_fallback
    } else {
        let clamped = value.clamp(min, max);
        if clamped == 0.0 { 0.0 } else { clamped }
    }
}

fn u32_to_f32_bounded(value: u32) -> f32 {
    let hi = u16::try_from(value >> 16).unwrap_or(u16::MAX);
    let lo = u16::try_from(value & 0xFFFF).unwrap_or(u16::MAX);
    f32::from(hi) * 65_536.0 + f32::from(lo)
}

fn round_f32_to_u32_bounded(value: f32, max_bound: u32) -> u32 {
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

/// Derive ONVIF [`PtzCapabilities`] from a [`V4l2ControlTable`], or `None` when neither
/// pan/tilt nor zoom is writable.
#[must_use]
pub(crate) fn ptz_capabilities(table: &V4l2ControlTable) -> Option<PtzCapabilities> {
    let pan_ok = table
        .get(ctrl_id::PAN_ABSOLUTE)
        .is_some_and(V4l2ControlDesc::is_writable);
    let tilt_ok = table
        .get(ctrl_id::TILT_ABSOLUTE)
        .is_some_and(V4l2ControlDesc::is_writable);
    let pan_tilt = pan_ok && tilt_ok;
    let zoom = table
        .get(ctrl_id::ZOOM_ABSOLUTE)
        .is_some_and(V4l2ControlDesc::is_writable);
    if !pan_tilt && !zoom {
        return None;
    }
    Some(PtzCapabilities {
        axes: PtzAxes { pan_tilt, zoom },
        moves: PtzMoveModes {
            absolute: true,
            relative: true,
            continuous: false,
        },
        max_presets: MAX_PRESETS,
    })
}

/// Convert an ONVIF normalized pan/tilt coordinate (`-1.0..=1.0`) to a clamped, step-aligned raw
/// V4L2 control value.
#[must_use]
pub(crate) fn pan_tilt_to_raw(desc: &V4l2ControlDesc, normalized: f32) -> i32 {
    if desc.min >= desc.max {
        return desc.min;
    }
    let n = sanitize_f32(normalized, -1.0, 1.0, 0.0);
    let bps = i64::from(round_f32_to_u32_bounded((n + 1.0) * 10_000.0, 20_000));
    let min = i64::from(desc.min);
    let max = i64::from(desc.max);
    let span = max - min;
    let target = min + (span * bps + SCALE_BPS) / (SCALE_BPS * 2);
    desc.clamp_value(i32::try_from(target).unwrap_or(desc.min))
}

/// Convert a raw V4L2 pan/tilt control value into a clamped ONVIF coordinate (`-1.0..=1.0`).
#[must_use]
pub(crate) fn raw_to_pan_tilt(desc: &V4l2ControlDesc, raw: i32) -> f32 {
    if desc.min >= desc.max {
        return 0.0;
    }
    let min = i64::from(desc.min);
    let max = i64::from(desc.max);
    let span = max - min;
    let offset = i64::from(raw).clamp(min, max) - min;
    let scaled = ((offset * (SCALE_BPS * 2) + span / 2) / span) - SCALE_BPS;
    let bps = i16::try_from(scaled.clamp(-SCALE_BPS, SCALE_BPS)).unwrap_or(0);
    let out = (f32::from(bps) / 10_000.0).clamp(-1.0, 1.0);
    if out == 0.0 { 0.0 } else { out }
}

/// Convert an ONVIF normalized zoom coordinate (`0.0..=1.0`) to a clamped, step-aligned raw V4L2
/// control value.
#[must_use]
pub(crate) fn zoom_to_raw(desc: &V4l2ControlDesc, normalized: f32) -> i32 {
    unit_to_raw(desc, normalized)
}

/// Convert a raw V4L2 zoom control value into a clamped ONVIF zoom coordinate (`0.0..=1.0`).
#[must_use]
pub(crate) fn raw_to_zoom(desc: &V4l2ControlDesc, raw: i32) -> f32 {
    raw_to_unit(desc, raw)
}

/// Convert a unit `[0.0, 1.0]` value (zoom or manual focus) to a clamped, step-aligned raw V4L2
/// value.
fn unit_to_raw(desc: &V4l2ControlDesc, unit: f32) -> i32 {
    if desc.min >= desc.max {
        return desc.min;
    }
    let u = sanitize_f32(unit, 0.0, 1.0, 0.0);
    let bps = i64::from(round_f32_to_u32_bounded(u * 10_000.0, 10_000));
    let min = i64::from(desc.min);
    let max = i64::from(desc.max);
    let span = max - min;
    let target = min + (span * bps + SCALE_BPS / 2) / SCALE_BPS;
    desc.clamp_value(i32::try_from(target).unwrap_or(desc.min))
}

/// Convert a raw V4L2 value into a clamped unit `[0.0, 1.0]` value (zoom or manual focus).
fn raw_to_unit(desc: &V4l2ControlDesc, raw: i32) -> f32 {
    if desc.min >= desc.max {
        return 0.0;
    }
    let min = i64::from(desc.min);
    let max = i64::from(desc.max);
    let span = max - min;
    let offset = i64::from(raw).clamp(min, max) - min;
    let bps_i64 = (offset * SCALE_BPS + span / 2) / span;
    let bps = u16::try_from(bps_i64.clamp(0, SCALE_BPS)).unwrap_or(10_000);
    (f32::from(bps) / 10_000.0).clamp(0.0, 1.0)
}

/// Convert an ONVIF percentage (`0.0..=100.0`, e.g. brightness, contrast, saturation, sharpness)
/// to a clamped, step-aligned raw V4L2 value.
fn percent_to_raw(desc: &V4l2ControlDesc, percent: f32) -> i32 {
    if desc.min >= desc.max {
        return desc.min;
    }
    let p = sanitize_f32(percent, MIN_BRIGHTNESS, MAX_BRIGHTNESS, 0.0);
    let bps = i64::from(round_f32_to_u32_bounded(p * 100.0, 10_000));
    let min = i64::from(desc.min);
    let max = i64::from(desc.max);
    let span = max - min;
    let target = min + (span * bps + SCALE_BPS / 2) / SCALE_BPS;
    desc.clamp_value(i32::try_from(target).unwrap_or(desc.min))
}

/// Convert a raw V4L2 value into an ONVIF percentage (`0.0..=100.0`) for brightness, contrast,
/// saturation, or sharpness.
fn raw_to_percent(desc: &V4l2ControlDesc, raw: i32) -> f32 {
    if desc.min >= desc.max {
        return 0.0;
    }
    let min = i64::from(desc.min);
    let max = i64::from(desc.max);
    let span = max - min;
    let offset = i64::from(raw).clamp(min, max) - min;
    let bps_i64 = (offset * SCALE_BPS + span / 2) / span;
    let bps = u16::try_from(bps_i64.clamp(0, SCALE_BPS)).unwrap_or(10_000);
    (f32::from(bps) / 100.0).clamp(MIN_BRIGHTNESS, MAX_BRIGHTNESS)
}

/// Convert raw V4L2 `EXPOSURE_ABSOLUTE` ticks (`100 us` per tick) to clamped microseconds
/// (`MIN_EXPOSURE_TIME_US..=MAX_EXPOSURE_TIME_US`).
fn raw_to_exposure_us(raw: i32) -> f32 {
    ticks_to_exposure_us(i64::from(raw))
}

fn ticks_to_exposure_us(raw_ticks: i64) -> f32 {
    let ticks = raw_ticks.clamp(1, MAX_EXPOSURE_TICKS);
    let us = u32::try_from(ticks * 100).unwrap_or(u32::MAX);
    u32_to_f32_bounded(us).clamp(MIN_EXPOSURE_TIME_US, MAX_EXPOSURE_TIME_US)
}

fn exposure_tick_bounds(desc: &V4l2ControlDesc) -> Option<(i64, i64)> {
    if desc.read_only || desc.min > desc.max {
        return None;
    }
    let min = i64::from(desc.min);
    let max = i64::from(desc.max);
    let low = min.max(1);
    let high = max.min(MAX_EXPOSURE_TICKS);
    if low > high {
        return None;
    }
    if desc.step <= 0 {
        return Some((low, high));
    }
    let step = i64::from(desc.step);
    let first = low + (step - (low - min) % step) % step;
    if first > high {
        return None;
    }
    let last = high - (high - min) % step;
    Some((first, last))
}

/// Convert requested exposure time in microseconds (`100 us` ticks) into a clamped, step-aligned
/// raw `EXPOSURE_ABSOLUTE` tick value (`>= 1`).
fn exposure_us_to_raw(desc: &V4l2ControlDesc, us: f32) -> i32 {
    let Some((first, last)) = exposure_tick_bounds(desc) else {
        return desc.clamp_value(1);
    };
    let clean = sanitize_f32(us, MIN_EXPOSURE_TIME_US, MAX_EXPOSURE_TIME_US, 100.0);
    let ticks = i64::from(round_f32_to_u32_bounded(clean / EXPOSURE_TICK_US_F32, 100_000).max(1));
    let clamped = ticks.clamp(first, last);
    let aligned = align_to_step(clamped, first, last, i64::from(desc.step));
    i32::try_from(aligned.clamp(first, last)).unwrap_or(1)
}

/// Clamp a requested white-balance color temperature in Kelvin to `desc`.
#[cfg(test)]
fn clamp_white_balance_temperature(desc: &V4l2ControlDesc, kelvin: i32) -> i32 {
    desc.clamp_value(kelvin)
}

/// Bounded in-memory ONVIF PTZ preset store (`MAX_PRESETS = 16`).
///
/// Validates preset tokens and display names identically to [`crate::onvif::ptz::PtzPreset`].
#[derive(Debug, Clone)]
pub(crate) struct V4l2PresetStore {
    presets: Vec<PtzPreset>,
    next_id: u32,
}

impl Default for V4l2PresetStore {
    fn default() -> Self {
        Self::new()
    }
}

impl V4l2PresetStore {
    /// Create an empty preset store.
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self {
            presets: Vec::new(),
            next_id: 1,
        }
    }

    /// Snapshot all stored presets.
    #[must_use]
    pub(crate) fn list(&self) -> Vec<PtzPreset> {
        self.presets.clone()
    }

    /// Validate optional `name` and `token` arguments before reading hardware position.
    ///
    /// # Errors
    ///
    /// Returns [`PtzError::InvalidToken`] or [`PtzError::InvalidPresetName`] on invalid inputs.
    pub(crate) fn validate_set_args(
        name: Option<&str>, token: Option<&str>,
    ) -> Result<(), PtzError> {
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
        Ok(())
    }

    /// Store or update a preset at `position` and return its assigned or existing token.
    ///
    /// # Errors
    ///
    /// Returns [`PtzError::InvalidToken`], [`PtzError::InvalidPresetName`],
    /// [`PtzError::OutOfRange`], or [`PtzError::TooManyPresets`].
    pub(crate) fn set_preset(
        &mut self, name: Option<&str>, token: Option<&str>, position: PtzPosition,
    ) -> Result<String, PtzError> {
        if let Some(existing_token) = token
            && let Some(pos) = self
                .presets
                .iter()
                .position(|preset| preset.token() == existing_token)
            && let Some(existing) = self.presets.get_mut(pos)
        {
            let next_name = name.unwrap_or_else(|| existing.name()).to_owned();
            *existing = PtzPreset::new(existing_token, next_name, position)?;
            return Ok(existing_token.to_owned());
        }

        if self.presets.len() >= MAX_PRESETS {
            return Err(PtzError::TooManyPresets { max: MAX_PRESETS });
        }

        let mut next_id = self.next_id;
        let assigned_token = if let Some(explicit) = token {
            explicit.to_owned()
        } else {
            loop {
                let candidate = format!("preset_{next_id}");
                next_id = next_id.saturating_add(1);
                if !self.presets.iter().any(|p| p.token() == candidate) {
                    break candidate;
                }
            }
        };
        let assigned_name = name.unwrap_or(&assigned_token);
        let preset = PtzPreset::new(assigned_token.clone(), assigned_name, position)?;
        self.next_id = next_id;
        self.presets.push(preset);
        Ok(assigned_token)
    }

    /// Look up the [`PtzPosition`] stored for `preset_token`.
    ///
    /// # Errors
    ///
    /// Returns [`PtzError::InvalidToken`] on malformed tokens or [`PtzError::NoPreset`] if absent.
    pub(crate) fn goto_preset(&self, preset_token: &str) -> Result<PtzPosition, PtzError> {
        if !is_valid_token(preset_token) {
            return Err(PtzError::InvalidToken {
                field: "PresetToken",
            });
        }
        self.presets
            .iter()
            .find(|preset| preset.token() == preset_token)
            .map(PtzPreset::position)
            .ok_or(PtzError::NoPreset)
    }

    /// Remove all stored presets and reset auto-generated IDs.
    #[cfg(test)]
    pub(crate) fn clear(&mut self) {
        self.presets.clear();
        self.next_id = 1;
    }
}

/// Raw V4L2 control values read for ONVIF [`ImagingSettings`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct V4l2ImagingRaw {
    /// Raw `V4L2_CID_BRIGHTNESS`.
    pub(crate) brightness: Option<i32>,
    /// Raw `V4L2_CID_CONTRAST`.
    pub(crate) contrast: Option<i32>,
    /// Raw `V4L2_CID_EXPOSURE_AUTO`.
    pub(crate) exposure_auto: Option<i32>,
    /// Raw `V4L2_CID_EXPOSURE_ABSOLUTE`.
    pub(crate) exposure_absolute: Option<i32>,
    /// Raw `V4L2_CID_FOCUS_AUTO`.
    pub(crate) focus_auto: Option<i32>,
    /// Raw `V4L2_CID_FOCUS_ABSOLUTE`.
    pub(crate) focus_absolute: Option<i32>,
    /// Raw `V4L2_CID_AUTO_WHITE_BALANCE`.
    pub(crate) auto_white_balance: Option<i32>,
    /// Raw `V4L2_CID_POWER_LINE_FREQUENCY`.
    pub(crate) power_line_frequency: Option<i32>,
}

const fn desc_contains(desc: &V4l2ControlDesc, value: i32) -> bool {
    desc.min <= value && value <= desc.max
}

fn exposure_mode_options(table: &V4l2ControlTable) -> Vec<ExposureMode> {
    let Some(desc) = table.get(ctrl_id::EXPOSURE_AUTO) else {
        return Vec::new();
    };
    if desc.read_only || desc.min > desc.max {
        return Vec::new();
    }
    let mut modes = Vec::new();
    if desc_contains(desc, V4L2_EXPOSURE_APERTURE_PRIORITY)
        || desc_contains(desc, V4L2_EXPOSURE_AUTO)
    {
        modes.push(ExposureMode::Auto);
    }
    if desc_contains(desc, V4L2_EXPOSURE_MANUAL) {
        modes.push(ExposureMode::Manual);
    }
    modes
}

fn exposure_auto_raw_value(desc: &V4l2ControlDesc, mode: ExposureMode) -> Option<i32> {
    if desc.read_only || desc.min > desc.max {
        return None;
    }
    match mode {
        ExposureMode::Auto => {
            if desc_contains(desc, V4L2_EXPOSURE_APERTURE_PRIORITY) {
                Some(V4L2_EXPOSURE_APERTURE_PRIORITY)
            } else if desc_contains(desc, V4L2_EXPOSURE_AUTO) {
                Some(V4L2_EXPOSURE_AUTO)
            } else {
                None
            }
        }
        ExposureMode::Manual => desc_contains(desc, V4L2_EXPOSURE_MANUAL).then_some(1),
    }
}

fn binary_auto_modes<T>(desc: Option<&V4l2ControlDesc>, auto: T, manual: T) -> Vec<T> {
    let Some(desc) = desc else {
        return Vec::new();
    };
    if desc.read_only || desc.min > desc.max {
        return Vec::new();
    }
    let mut out = Vec::new();
    if desc_contains(desc, 1) {
        out.push(auto);
    }
    if desc_contains(desc, 0) {
        out.push(manual);
    }
    out
}

fn power_line_options(table: &V4l2ControlTable) -> Vec<PowerLineFrequency> {
    let Some(desc) = table.get(ctrl_id::POWER_LINE_FREQUENCY) else {
        return Vec::new();
    };
    if desc.read_only || desc.min > desc.max {
        return Vec::new();
    }
    let mut out = Vec::new();
    if desc_contains(desc, 0) {
        out.push(PowerLineFrequency::Disabled);
    }
    if desc_contains(desc, 1) {
        out.push(PowerLineFrequency::Hz50);
    }
    if desc_contains(desc, 2) {
        out.push(PowerLineFrequency::Hz60);
    }
    out
}

/// Derive ONVIF [`ImagingOptions`] from a [`V4l2ControlTable`], or `None` when no writable
/// imaging controls are present.
#[must_use]
pub(crate) fn imaging_options(table: &V4l2ControlTable) -> Option<ImagingOptions> {
    let brightness = table
        .get(ctrl_id::BRIGHTNESS)
        .filter(|d| d.is_writable())
        .map(|_| FloatRange {
            min: MIN_BRIGHTNESS,
            max: MAX_BRIGHTNESS,
        });
    let contrast = table
        .get(ctrl_id::CONTRAST)
        .filter(|d| d.is_writable())
        .map(|_| FloatRange {
            min: MIN_CONTRAST,
            max: MAX_CONTRAST,
        });
    let exposure_modes = exposure_mode_options(table);
    let exposure_time_us = table
        .get(ctrl_id::EXPOSURE_ABSOLUTE)
        .and_then(exposure_tick_bounds)
        .map(|(first, last)| FloatRange {
            min: ticks_to_exposure_us(first),
            max: ticks_to_exposure_us(last),
        });
    let focus_modes = binary_auto_modes(
        table.get(ctrl_id::FOCUS_AUTO),
        FocusMode::Auto,
        FocusMode::Manual,
    );
    let focus_position = table
        .get(ctrl_id::FOCUS_ABSOLUTE)
        .filter(|d| d.is_writable())
        .map(|_| FloatRange {
            min: MIN_FOCUS_POSITION,
            max: MAX_FOCUS_POSITION,
        });
    let white_balance_modes = binary_auto_modes(
        table.get(ctrl_id::AUTO_WHITE_BALANCE),
        WhiteBalanceMode::Auto,
        WhiteBalanceMode::Manual,
    );
    let power_line_hz = power_line_options(table);

    if brightness.is_none()
        && contrast.is_none()
        && exposure_modes.is_empty()
        && exposure_time_us.is_none()
        && focus_modes.is_empty()
        && focus_position.is_none()
        && white_balance_modes.is_empty()
        && power_line_hz.is_empty()
    {
        return None;
    }

    Some(ImagingOptions {
        brightness,
        contrast,
        exposure_modes,
        exposure_time_us,
        focus_modes,
        focus_position,
        white_balance_modes,
        power_line_hz,
    })
}

/// Convert raw V4L2 imaging readings and descriptors into clamped ONVIF [`ImagingSettings`].
#[must_use]
pub(crate) fn imaging_settings(table: &V4l2ControlTable, raw: &V4l2ImagingRaw) -> ImagingSettings {
    let brightness = raw
        .brightness
        .zip(table.get(ctrl_id::BRIGHTNESS))
        .filter(|(_, d)| d.min < d.max)
        .map(|(val, d)| raw_to_percent(d, val));
    let contrast = raw
        .contrast
        .zip(table.get(ctrl_id::CONTRAST))
        .filter(|(_, d)| d.min < d.max)
        .map(|(val, d)| raw_to_percent(d, val));
    let exposure_mode = raw.exposure_auto.map(|val| {
        if val == V4L2_EXPOSURE_MANUAL {
            ExposureMode::Manual
        } else {
            ExposureMode::Auto
        }
    });
    let exposure_time_us = raw.exposure_absolute.map(raw_to_exposure_us);
    let focus_mode = raw.focus_auto.map(|val| {
        if val == 0 {
            FocusMode::Manual
        } else {
            FocusMode::Auto
        }
    });
    let focus_position = raw
        .focus_absolute
        .zip(table.get(ctrl_id::FOCUS_ABSOLUTE))
        .filter(|(_, d)| d.min < d.max)
        .map(|(val, d)| raw_to_unit(d, val));
    let white_balance_mode = raw.auto_white_balance.map(|val| {
        if val == 0 {
            WhiteBalanceMode::Manual
        } else {
            WhiteBalanceMode::Auto
        }
    });
    let power_line_hz = raw.power_line_frequency.and_then(|val| match val {
        0 => Some(PowerLineFrequency::Disabled),
        1 => Some(PowerLineFrequency::Hz50),
        2 => Some(PowerLineFrequency::Hz60),
        _ => None,
    });

    ImagingSettings {
        exposure_mode,
        exposure_time_us,
        focus_mode,
        focus_position,
        white_balance_mode,
        brightness,
        contrast,
        power_line_hz,
    }
}

/// Build an ONVIF [`ImagingStatus`] from the probed control table and optional `FOCUS_ABSOLUTE`
/// reading.
#[must_use]
pub(crate) fn imaging_status(
    table: &V4l2ControlTable, focus_abs_raw: Option<i32>,
) -> ImagingStatus {
    let focus_position = focus_abs_raw
        .zip(table.get(ctrl_id::FOCUS_ABSOLUTE))
        .filter(|(_, d)| d.min < d.max)
        .map_or(0.0, |(val, d)| raw_to_unit(d, val));
    let focus_move_status =
        if table.contains(ctrl_id::FOCUS_ABSOLUTE) || table.contains(ctrl_id::FOCUS_AUTO) {
            FocusMoveStatus::Idle
        } else {
            FocusMoveStatus::Unknown
        };
    ImagingStatus {
        focus_position,
        focus_move_status,
    }
}

/// Validate `settings` against `table` and return ordered `(ctrl_id, raw_value)` writes.
///
/// Validates all fields before returning any write so invalid, out-of-range, or read-only
/// settings fail cleanly without partial hardware updates. Orders auto-mode switches
/// (`EXPOSURE_AUTO`, `FOCUS_AUTO`) before manual value writes (`EXPOSURE_ABSOLUTE`,
/// `FOCUS_ABSOLUTE`) so `uvcvideo` accepts mode + value updates in one `SetImagingSettings` call.
///
/// # Errors
///
/// Returns [`ImagingError::OutOfRange`] or [`ImagingError::UnsupportedSetting`] if any requested
/// field is invalid, out of bounds, unsupported, or read-only.
pub(crate) fn plan_imaging_writes(
    table: &V4l2ControlTable, settings: &ImagingSettings,
) -> Result<Vec<(u32, i32)>, ImagingError> {
    settings.validate()?;
    let options = imaging_options(table).ok_or(ImagingError::UnsupportedSetting {
        field: "ImagingSettings",
    })?;
    options.validate_settings(settings)?;

    let mut writes = Vec::new();
    if let Some(brightness) = settings.brightness
        && let Some(desc) = table.get(ctrl_id::BRIGHTNESS)
    {
        writes.push((ctrl_id::BRIGHTNESS, percent_to_raw(desc, brightness)));
    }
    if let Some(contrast) = settings.contrast
        && let Some(desc) = table.get(ctrl_id::CONTRAST)
    {
        writes.push((ctrl_id::CONTRAST, percent_to_raw(desc, contrast)));
    }
    if let Some(mode) = settings.exposure_mode
        && let Some(desc) = table.get(ctrl_id::EXPOSURE_AUTO)
        && let Some(raw) = exposure_auto_raw_value(desc, mode)
    {
        writes.push((ctrl_id::EXPOSURE_AUTO, raw));
    }
    if let Some(us) = settings.exposure_time_us
        && let Some(desc) = table.get(ctrl_id::EXPOSURE_ABSOLUTE)
    {
        writes.push((ctrl_id::EXPOSURE_ABSOLUTE, exposure_us_to_raw(desc, us)));
    }
    if let Some(mode) = settings.focus_mode {
        writes.push((ctrl_id::FOCUS_AUTO, i32::from(mode == FocusMode::Auto)));
    }
    if let Some(pos) = settings.focus_position
        && let Some(desc) = table.get(ctrl_id::FOCUS_ABSOLUTE)
    {
        writes.push((ctrl_id::FOCUS_ABSOLUTE, unit_to_raw(desc, pos)));
    }
    if let Some(mode) = settings.white_balance_mode {
        writes.push((
            ctrl_id::AUTO_WHITE_BALANCE,
            i32::from(mode == WhiteBalanceMode::Auto),
        ));
    }
    if let Some(freq) = settings.power_line_hz {
        let raw = match freq {
            PowerLineFrequency::Disabled => 0,
            PowerLineFrequency::Hz50 => 1,
            PowerLineFrequency::Hz60 => 2,
        };
        writes.push((ctrl_id::POWER_LINE_FREQUENCY, raw));
    }
    Ok(writes)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn desc(
        id: u32, kind: V4l2ControlKind, min: i32, max: i32, step: i32, default: i32,
        read_only: bool,
    ) -> V4l2ControlDesc {
        V4l2ControlDesc {
            id,
            kind,
            min,
            max,
            step,
            default,
            read_only,
        }
    }

    fn brio_table() -> V4l2ControlTable {
        [
            (
                ctrl_id::BRIGHTNESS,
                V4l2ControlKind::Integer,
                0,
                255,
                1,
                128,
            ),
            (ctrl_id::CONTRAST, V4l2ControlKind::Integer, 0, 255, 1, 128),
            (
                ctrl_id::SATURATION,
                V4l2ControlKind::Integer,
                0,
                255,
                1,
                128,
            ),
            (
                ctrl_id::AUTO_WHITE_BALANCE,
                V4l2ControlKind::Boolean,
                0,
                1,
                1,
                1,
            ),
            (
                ctrl_id::POWER_LINE_FREQUENCY,
                V4l2ControlKind::Menu,
                0,
                2,
                1,
                2,
            ),
            (
                ctrl_id::WHITE_BALANCE_TEMPERATURE,
                V4l2ControlKind::Integer,
                2800,
                6500,
                10,
                4000,
            ),
            (ctrl_id::SHARPNESS, V4l2ControlKind::Integer, 0, 255, 1, 128),
            (ctrl_id::EXPOSURE_AUTO, V4l2ControlKind::Menu, 0, 3, 1, 3),
            (
                ctrl_id::EXPOSURE_ABSOLUTE,
                V4l2ControlKind::Integer,
                3,
                2047,
                1,
                250,
            ),
            (
                ctrl_id::PAN_ABSOLUTE,
                V4l2ControlKind::Integer,
                -36_000,
                36_000,
                3_600,
                0,
            ),
            (
                ctrl_id::TILT_ABSOLUTE,
                V4l2ControlKind::Integer,
                -36_000,
                36_000,
                3_600,
                0,
            ),
            (
                ctrl_id::FOCUS_ABSOLUTE,
                V4l2ControlKind::Integer,
                0,
                255,
                5,
                0,
            ),
            (ctrl_id::FOCUS_AUTO, V4l2ControlKind::Boolean, 0, 1, 1, 1),
            (
                ctrl_id::ZOOM_ABSOLUTE,
                V4l2ControlKind::Integer,
                100,
                500,
                1,
                100,
            ),
        ]
        .into_iter()
        .map(|(id, kind, min, max, step, default)| desc(id, kind, min, max, step, default, false))
        .collect()
    }

    #[test]
    fn control_ids_match_linux_v4l2_and_table_operations_work() {
        assert_eq!(STANDARD_CONTROL_IDS.len(), 14);
        let table = brio_table();
        assert!(!table.is_empty());
        assert_eq!(table.len(), 14);
        for id in STANDARD_CONTROL_IDS {
            assert!(table.contains(id), "missing standard control {id:#010x}");
        }
        assert_eq!(table.iter().count(), 14);
        assert!(V4l2ControlTable::new().is_empty());
    }

    #[test]
    fn clamp_value_handles_step_alignment_and_degenerate_bounds() {
        let pan = desc(
            ctrl_id::PAN_ABSOLUTE,
            V4l2ControlKind::Integer,
            -36_000,
            36_000,
            3_600,
            0,
            false,
        );
        assert_eq!(pan.clamp_value(-99_999), -36_000);
        assert_eq!(pan.clamp_value(99_999), 36_000);
        assert_eq!(pan.clamp_value(0), 0);
        assert_eq!(pan.clamp_value(1_800), 3_600);
        assert_eq!(pan.clamp_value(1_799), 0);

        let partial_top = desc(
            ctrl_id::FOCUS_ABSOLUTE,
            V4l2ControlKind::Integer,
            0,
            254,
            5,
            0,
            false,
        );
        assert_eq!(partial_top.clamp_value(253), 250);

        let zero_step = desc(
            ctrl_id::BRIGHTNESS,
            V4l2ControlKind::Integer,
            10,
            20,
            0,
            15,
            false,
        );
        assert_eq!(zero_step.clamp_value(13), 13);
        assert_eq!(zero_step.clamp_value(0), 10);
        assert_eq!(zero_step.clamp_value(99), 20);

        let inverted = desc(
            ctrl_id::BRIGHTNESS,
            V4l2ControlKind::Integer,
            20,
            10,
            1,
            20,
            false,
        );
        assert_eq!(inverted.clamp_value(15), 20);
        assert!(!inverted.is_writable());

        let equal = desc(
            ctrl_id::BRIGHTNESS,
            V4l2ControlKind::Integer,
            5,
            5,
            1,
            5,
            false,
        );
        assert_eq!(equal.clamp_value(10), 5);
        assert!(!equal.is_writable());

        let ro = desc(
            ctrl_id::BRIGHTNESS,
            V4l2ControlKind::Integer,
            0,
            255,
            1,
            128,
            true,
        );
        assert!(!ro.is_writable());
    }

    #[test]
    fn ptz_capabilities_and_scaling_cover_all_axes_and_edge_cases() {
        let full = brio_table();
        let caps = ptz_capabilities(&full).expect("full ptz");
        assert_eq!(
            caps,
            PtzCapabilities {
                axes: PtzAxes {
                    pan_tilt: true,
                    zoom: true,
                },
                moves: PtzMoveModes {
                    absolute: true,
                    relative: true,
                    continuous: false,
                },
                max_presets: MAX_PRESETS,
            }
        );

        let mut pan_only = V4l2ControlTable::new();
        pan_only.insert(desc(
            ctrl_id::PAN_ABSOLUTE,
            V4l2ControlKind::Integer,
            -36_000,
            36_000,
            3_600,
            0,
            false,
        ));
        assert_eq!(ptz_capabilities(&pan_only), None);

        let mut zoom_only = V4l2ControlTable::new();
        zoom_only.insert(desc(
            ctrl_id::ZOOM_ABSOLUTE,
            V4l2ControlKind::Integer,
            100,
            500,
            1,
            100,
            false,
        ));
        assert_eq!(
            ptz_capabilities(&zoom_only).expect("zoom only").axes,
            PtzAxes {
                pan_tilt: false,
                zoom: true,
            }
        );

        let pan_desc = full.get(ctrl_id::PAN_ABSOLUTE).expect("pan");
        assert_eq!(pan_tilt_to_raw(pan_desc, -1.0), -36_000);
        assert_eq!(pan_tilt_to_raw(pan_desc, 0.0), 0);
        assert_eq!(pan_tilt_to_raw(pan_desc, 1.0), 36_000);
        assert_eq!(pan_tilt_to_raw(pan_desc, f32::NAN), 0);
        assert_eq!(pan_tilt_to_raw(pan_desc, f32::INFINITY), 36_000);
        assert_eq!(pan_tilt_to_raw(pan_desc, f32::NEG_INFINITY), -36_000);
        assert_eq!(raw_to_pan_tilt(pan_desc, -36_000), -1.0);
        assert_eq!(raw_to_pan_tilt(pan_desc, 0), 0.0);
        assert_eq!(raw_to_pan_tilt(pan_desc, 36_000), 1.0);

        let zoom_desc = full.get(ctrl_id::ZOOM_ABSOLUTE).expect("zoom");
        assert_eq!(zoom_to_raw(zoom_desc, 0.0), 100);
        assert_eq!(zoom_to_raw(zoom_desc, 0.5), 300);
        assert_eq!(zoom_to_raw(zoom_desc, 1.0), 500);
        assert_eq!(zoom_to_raw(zoom_desc, -0.5), 100);
        assert_eq!(zoom_to_raw(zoom_desc, 2.0), 500);
        assert_eq!(raw_to_zoom(zoom_desc, 100), 0.0);
        assert_eq!(raw_to_zoom(zoom_desc, 300), 0.5);
        assert_eq!(raw_to_zoom(zoom_desc, 500), 1.0);

        let degenerate = desc(
            ctrl_id::ZOOM_ABSOLUTE,
            V4l2ControlKind::Integer,
            10,
            10,
            1,
            10,
            false,
        );
        assert_eq!(pan_tilt_to_raw(&degenerate, 0.5), 10);
        assert_eq!(raw_to_pan_tilt(&degenerate, 10), 0.0);
        assert_eq!(zoom_to_raw(&degenerate, 0.5), 10);
        assert_eq!(raw_to_zoom(&degenerate, 10), 0.0);
        assert_eq!(percent_to_raw(&degenerate, 50.0), 10);
        assert_eq!(raw_to_percent(&degenerate, 10), 0.0);

        let wb_desc = full.get(ctrl_id::WHITE_BALANCE_TEMPERATURE).expect("wb");
        assert_eq!(clamp_white_balance_temperature(wb_desc, 4126), 4130);
    }

    #[test]
    fn preset_store_validates_updates_and_bounds_at_max_presets() {
        let mut store = V4l2PresetStore::default();
        assert_eq!(store.list(), []);
        assert_eq!(
            V4l2PresetStore::validate_set_args(None, Some("bad token")),
            Err(PtzError::InvalidToken {
                field: "PresetToken"
            })
        );
        assert_eq!(
            V4l2PresetStore::validate_set_args(Some("   "), None),
            Err(PtzError::InvalidPresetName)
        );
        assert_eq!(
            store.goto_preset("bad token"),
            Err(PtzError::InvalidToken {
                field: "PresetToken"
            })
        );
        assert_eq!(store.goto_preset("missing"), Err(PtzError::NoPreset));

        assert_eq!(
            store.set_preset(None, Some("bad token"), PtzPosition::default()),
            Err(PtzError::InvalidToken {
                field: "PresetToken"
            })
        );
        assert_eq!(
            store.set_preset(Some("   "), None, PtzPosition::default()),
            Err(PtzError::InvalidPresetName)
        );
        assert_eq!(
            store.set_preset(
                Some("Home"),
                None,
                PtzPosition {
                    pan: 2.0,
                    tilt: 0.0,
                    zoom: 0.0,
                }
            ),
            Err(PtzError::OutOfRange {
                field: "pan",
                value: 2.0,
                min: -1.0,
                max: 1.0,
            })
        );
        let t1 = store
            .set_preset(
                Some("Home"),
                None,
                PtzPosition::new(0.0, 0.0, 0.25).expect("pos"),
            )
            .expect("preset 1");
        assert_eq!(t1, "preset_1");
        assert_eq!(
            store.set_preset(Some("   "), Some("preset_1"), PtzPosition::default()),
            Err(PtzError::InvalidPresetName)
        );
        assert_eq!(
            store.set_preset(
                None,
                Some("preset_1"),
                PtzPosition {
                    pan: 2.0,
                    tilt: 0.0,
                    zoom: 0.0,
                }
            ),
            Err(PtzError::OutOfRange {
                field: "pan",
                value: 2.0,
                min: -1.0,
                max: 1.0,
            })
        );
        assert_eq!(
            store.goto_preset("preset_1").expect("goto 1"),
            PtzPosition::new(0.0, 0.0, 0.25).expect("pos")
        );
    }

    #[test]
    fn preset_store_updates_and_bounds_at_max_presets() {
        let mut store = V4l2PresetStore::default();
        store
            .set_preset(
                Some("Home"),
                None,
                PtzPosition::new(0.0, 0.0, 0.25).expect("pos"),
            )
            .expect("preset 1");

        let explicit = store
            .set_preset(
                Some("Desk"),
                Some("preset_2"),
                PtzPosition::new(0.5, -0.5, 0.5).expect("pos"),
            )
            .expect("preset 2");
        assert_eq!(explicit, "preset_2");

        // Updating an existing token preserves/updates name and skips collision on auto-IDs.
        let updated = store
            .set_preset(
                None,
                Some("preset_2"),
                PtzPosition::new(-0.25, 0.25, 0.75).expect("pos"),
            )
            .expect("update preset 2");
        assert_eq!(updated, "preset_2");
        let list = store.list();
        assert_eq!(list[1].name(), "Desk");

        let auto_skip = store
            .set_preset(None, None, PtzPosition::default())
            .expect("auto skip preset_2");
        assert_eq!(auto_skip, "preset_3");

        for _ in 3..MAX_PRESETS {
            store
                .set_preset(None, None, PtzPosition::default())
                .expect("fill");
        }
        assert_eq!(store.list().len(), MAX_PRESETS);
        // Updating existing while full succeeds; inserting new returns TooManyPresets.
        store
            .set_preset(Some("Updated"), Some("preset_1"), PtzPosition::default())
            .expect("update at capacity");
        assert_eq!(
            store.set_preset(None, None, PtzPosition::default()),
            Err(PtzError::TooManyPresets { max: MAX_PRESETS })
        );
        store.clear();
        assert_eq!(store.list(), []);
    }

    #[test]
    fn imaging_options_map_brio_controls() {
        let table = brio_table();
        let options = imaging_options(&table).expect("brio imaging options");
        assert_eq!(
            options.brightness,
            Some(FloatRange {
                min: 0.0,
                max: 100.0
            })
        );
        assert_eq!(
            options.contrast,
            Some(FloatRange {
                min: 0.0,
                max: 100.0
            })
        );
        assert_eq!(
            options.exposure_modes,
            vec![ExposureMode::Auto, ExposureMode::Manual]
        );
        assert_eq!(
            options.exposure_time_us,
            Some(FloatRange {
                min: 300.0,
                max: 204_700.0
            })
        );
        assert_eq!(
            options.focus_modes,
            vec![FocusMode::Auto, FocusMode::Manual]
        );
        assert_eq!(
            options.focus_position,
            Some(FloatRange { min: 0.0, max: 1.0 })
        );
        assert_eq!(
            options.white_balance_modes,
            vec![WhiteBalanceMode::Auto, WhiteBalanceMode::Manual]
        );
        assert_eq!(
            options.power_line_hz,
            vec![
                PowerLineFrequency::Disabled,
                PowerLineFrequency::Hz50,
                PowerLineFrequency::Hz60,
            ]
        );
    }

    #[test]
    fn imaging_settings_map_brio_controls() {
        let table = brio_table();
        let raw = V4l2ImagingRaw {
            brightness: Some(255),
            contrast: Some(0),
            exposure_auto: Some(1),
            exposure_absolute: Some(100),
            focus_auto: Some(0),
            focus_absolute: Some(255),
            auto_white_balance: Some(0),
            power_line_frequency: Some(1),
        };
        let current = imaging_settings(&table, &raw);
        assert_eq!(current.brightness, Some(100.0));
        assert_eq!(current.contrast, Some(0.0));
        assert_eq!(current.exposure_mode, Some(ExposureMode::Manual));
        assert_eq!(current.exposure_time_us, Some(10_000.0));
        assert_eq!(current.focus_mode, Some(FocusMode::Manual));
        assert_eq!(current.focus_position, Some(1.0));
        assert_eq!(current.white_balance_mode, Some(WhiteBalanceMode::Manual));
        assert_eq!(current.power_line_hz, Some(PowerLineFrequency::Hz50));

        let auto_settings = imaging_settings(
            &table,
            &V4l2ImagingRaw {
                exposure_auto: Some(3),
                focus_auto: Some(1),
                auto_white_balance: Some(1),
                power_line_frequency: Some(99),
                ..V4l2ImagingRaw::default()
            },
        );
        assert_eq!(auto_settings.exposure_mode, Some(ExposureMode::Auto));
        assert_eq!(auto_settings.focus_mode, Some(FocusMode::Auto));
        assert_eq!(
            auto_settings.white_balance_mode,
            Some(WhiteBalanceMode::Auto)
        );
        assert_eq!(auto_settings.power_line_hz, None);
        assert_eq!(
            imaging_settings(
                &table,
                &V4l2ImagingRaw {
                    power_line_frequency: Some(0),
                    ..V4l2ImagingRaw::default()
                }
            )
            .power_line_hz,
            Some(PowerLineFrequency::Disabled)
        );
        assert_eq!(
            imaging_settings(
                &table,
                &V4l2ImagingRaw {
                    power_line_frequency: Some(2),
                    ..V4l2ImagingRaw::default()
                }
            )
            .power_line_hz,
            Some(PowerLineFrequency::Hz60)
        );
    }

    #[test]
    fn imaging_status_and_write_planning_validate_before_writes() {
        let table = brio_table();
        let status = imaging_status(&table, Some(255));
        assert_eq!(status.focus_position, 1.0);
        assert_eq!(status.focus_move_status, FocusMoveStatus::Idle);
        let empty_status = imaging_status(&V4l2ControlTable::new(), None);
        assert_eq!(empty_status.focus_position, 0.0);
        assert_eq!(empty_status.focus_move_status, FocusMoveStatus::Unknown);

        let update = ImagingSettings {
            brightness: Some(50.0),
            contrast: Some(100.0),
            exposure_mode: Some(ExposureMode::Manual),
            exposure_time_us: Some(10_000.0),
            focus_mode: Some(FocusMode::Manual),
            focus_position: Some(0.5),
            white_balance_mode: Some(WhiteBalanceMode::Manual),
            power_line_hz: Some(PowerLineFrequency::Hz60),
        };
        assert_eq!(
            plan_imaging_writes(&table, &update).expect("writes"),
            vec![
                (ctrl_id::BRIGHTNESS, 128),
                (ctrl_id::CONTRAST, 255),
                (ctrl_id::EXPOSURE_AUTO, 1),
                (ctrl_id::EXPOSURE_ABSOLUTE, 100),
                (ctrl_id::FOCUS_AUTO, 0),
                (ctrl_id::FOCUS_ABSOLUTE, 130),
                (ctrl_id::AUTO_WHITE_BALANCE, 0),
                (ctrl_id::POWER_LINE_FREQUENCY, 2),
            ]
        );
        assert_eq!(
            plan_imaging_writes(
                &table,
                &ImagingSettings {
                    exposure_mode: Some(ExposureMode::Auto),
                    power_line_hz: Some(PowerLineFrequency::Disabled),
                    ..ImagingSettings::default()
                }
            )
            .expect("auto + disabled"),
            vec![
                (ctrl_id::EXPOSURE_AUTO, 3),
                (ctrl_id::POWER_LINE_FREQUENCY, 0),
            ]
        );
        assert_eq!(
            plan_imaging_writes(
                &table,
                &ImagingSettings {
                    power_line_hz: Some(PowerLineFrequency::Hz50),
                    ..ImagingSettings::default()
                }
            )
            .expect("50hz"),
            vec![(ctrl_id::POWER_LINE_FREQUENCY, 1)]
        );
        assert_eq!(
            plan_imaging_writes(&table, &ImagingSettings::default()).expect("empty"),
            []
        );
        assert!(matches!(
            plan_imaging_writes(
                &table,
                &ImagingSettings {
                    exposure_time_us: Some(100.0),
                    ..ImagingSettings::default()
                }
            ),
            Err(ImagingError::OutOfRange {
                field: "exposure_time_us",
                ..
            })
        ));
        assert!(matches!(
            plan_imaging_writes(
                &table,
                &ImagingSettings {
                    brightness: Some(101.0),
                    ..ImagingSettings::default()
                }
            ),
            Err(ImagingError::OutOfRange {
                field: "brightness",
                ..
            })
        ));
    }

    #[test]
    fn imaging_edge_cases_cover_read_only_and_alternative_exposure_ranges() {
        assert_eq!(imaging_options(&V4l2ControlTable::new()), None);
        assert_eq!(
            plan_imaging_writes(&V4l2ControlTable::new(), &ImagingSettings::default()),
            Err(ImagingError::UnsupportedSetting {
                field: "ImagingSettings"
            })
        );

        let ro_table: V4l2ControlTable = [
            (ctrl_id::BRIGHTNESS, V4l2ControlKind::Integer, 0, 255, 1, 0),
            (ctrl_id::EXPOSURE_AUTO, V4l2ControlKind::Menu, 0, 3, 1, 3),
            (
                ctrl_id::EXPOSURE_ABSOLUTE,
                V4l2ControlKind::Integer,
                3,
                2047,
                1,
                250,
            ),
            (ctrl_id::FOCUS_AUTO, V4l2ControlKind::Boolean, 0, 1, 1, 1),
            (
                ctrl_id::POWER_LINE_FREQUENCY,
                V4l2ControlKind::Menu,
                0,
                2,
                1,
                0,
            ),
        ]
        .into_iter()
        .map(|(id, kind, min, max, step, default)| desc(id, kind, min, max, step, default, true))
        .collect();
        assert_eq!(imaging_options(&ro_table), None);

        let mut alt = V4l2ControlTable::new();
        alt.insert(desc(
            ctrl_id::EXPOSURE_AUTO,
            V4l2ControlKind::Menu,
            0,
            0,
            1,
            0,
            false,
        ));
        alt.insert(desc(
            ctrl_id::EXPOSURE_ABSOLUTE,
            V4l2ControlKind::Integer,
            1,
            100,
            0,
            10,
            false,
        ));
        let opts = imaging_options(&alt).expect("alt options");
        assert_eq!(opts.exposure_modes, vec![ExposureMode::Auto]);
        assert_eq!(
            opts.exposure_time_us,
            Some(FloatRange {
                min: 100.0,
                max: 10_000.0
            })
        );
        assert_eq!(
            plan_imaging_writes(
                &alt,
                &ImagingSettings {
                    exposure_mode: Some(ExposureMode::Auto),
                    exposure_time_us: Some(500.0),
                    ..ImagingSettings::default()
                }
            )
            .expect("alt auto"),
            vec![(ctrl_id::EXPOSURE_AUTO, 0), (ctrl_id::EXPOSURE_ABSOLUTE, 5)]
        );
        assert!(matches!(
            plan_imaging_writes(
                &alt,
                &ImagingSettings {
                    exposure_mode: Some(ExposureMode::Manual),
                    ..ImagingSettings::default()
                }
            ),
            Err(ImagingError::UnsupportedSetting {
                field: "exposure_mode"
            })
        ));
    }

    #[test]
    fn imaging_rejects_degenerate_bounds() {
        let bad_exp = [
            (
                ctrl_id::EXPOSURE_ABSOLUTE,
                V4l2ControlKind::Integer,
                0,
                0,
                1,
                0,
            ),
            (
                ctrl_id::EXPOSURE_ABSOLUTE,
                V4l2ControlKind::Integer,
                0,
                5,
                10,
                0,
            ),
            (
                ctrl_id::EXPOSURE_ABSOLUTE,
                V4l2ControlKind::Integer,
                5,
                3,
                1,
                5,
            ),
            (ctrl_id::EXPOSURE_AUTO, V4l2ControlKind::Menu, 2, 2, 1, 2),
            (ctrl_id::EXPOSURE_AUTO, V4l2ControlKind::Menu, 3, 1, 1, 1),
            (ctrl_id::FOCUS_AUTO, V4l2ControlKind::Boolean, 1, 0, 1, 0),
            (
                ctrl_id::POWER_LINE_FREQUENCY,
                V4l2ControlKind::Menu,
                2,
                0,
                1,
                0,
            ),
        ]
        .map(|(id, kind, min, max, step, default)| desc(id, kind, min, max, step, default, false));
        for entry in bad_exp {
            let mut tbl = V4l2ControlTable::new();
            tbl.insert(entry);
            assert_eq!(imaging_options(&tbl), None);
        }
        assert_eq!(exposure_us_to_raw(&bad_exp[0], 500.0), 0);
        assert_eq!(
            exposure_auto_raw_value(&bad_exp[3], ExposureMode::Auto),
            None
        );
        assert_eq!(
            exposure_auto_raw_value(&bad_exp[4], ExposureMode::Manual),
            None
        );
        assert_eq!(
            exposure_auto_raw_value(&bad_exp[3], ExposureMode::Manual),
            None
        );

        let sat = desc(
            ctrl_id::SATURATION,
            V4l2ControlKind::Integer,
            0,
            200,
            2,
            100,
            false,
        );
        assert_eq!(percent_to_raw(&sat, 50.0), 100);
        assert_eq!(raw_to_percent(&sat, 100), 50.0);
        let sharp = desc(
            ctrl_id::SHARPNESS,
            V4l2ControlKind::Integer,
            0,
            100,
            1,
            50,
            false,
        );
        assert_eq!(percent_to_raw(&sharp, 75.0), 75);
        assert_eq!(raw_to_percent(&sharp, 75), 75.0);
    }

    fn arb_desc() -> impl Strategy<Value = V4l2ControlDesc> {
        (
            prop_oneof![
                Just(ctrl_id::BRIGHTNESS),
                Just(ctrl_id::CONTRAST),
                Just(ctrl_id::SATURATION),
                Just(ctrl_id::SHARPNESS),
                Just(ctrl_id::EXPOSURE_AUTO),
                Just(ctrl_id::EXPOSURE_ABSOLUTE),
                Just(ctrl_id::PAN_ABSOLUTE),
                Just(ctrl_id::TILT_ABSOLUTE),
                Just(ctrl_id::FOCUS_ABSOLUTE),
                Just(ctrl_id::FOCUS_AUTO),
                Just(ctrl_id::AUTO_WHITE_BALANCE),
                Just(ctrl_id::WHITE_BALANCE_TEMPERATURE),
                Just(ctrl_id::POWER_LINE_FREQUENCY),
                Just(ctrl_id::ZOOM_ABSOLUTE),
            ],
            prop_oneof![
                Just(V4l2ControlKind::Integer),
                Just(V4l2ControlKind::Boolean),
                Just(V4l2ControlKind::Menu),
            ],
            any::<i32>(),
            any::<i32>(),
            any::<i32>(),
            any::<i32>(),
            any::<bool>(),
        )
            .prop_map(
                |(id, kind, min, max, step, default, read_only)| V4l2ControlDesc {
                    id,
                    kind,
                    min,
                    max,
                    step,
                    default,
                    read_only,
                },
            )
    }

    proptest! {
        #[test]
        fn control_clamping_and_scaling_never_panic_and_respect_bounds(
            d in arb_desc(),
            raw in any::<i32>(),
            val in any::<f32>(),
        ) {
            let clamped = d.clamp_value(raw);
            if d.min <= d.max {
                prop_assert!((d.min..=d.max).contains(&clamped));
            } else {
                prop_assert_eq!(clamped, d.min);
            }

            let pt_raw = pan_tilt_to_raw(&d, val);
            let zoom_raw = zoom_to_raw(&d, val);
            let pct_raw = percent_to_raw(&d, val);
            let exp_raw = exposure_us_to_raw(&d, val);
            let _ = exp_raw;
            if d.min <= d.max {
                prop_assert!((d.min..=d.max).contains(&pt_raw));
                prop_assert!((d.min..=d.max).contains(&zoom_raw));
                prop_assert!((d.min..=d.max).contains(&pct_raw));
            }

            let pt = raw_to_pan_tilt(&d, raw);
            let zoom = raw_to_zoom(&d, raw);
            let pct = raw_to_percent(&d, raw);
            let exp = raw_to_exposure_us(raw);
            prop_assert!(pt.is_finite() && (-1.0..=1.0).contains(&pt));
            prop_assert!(zoom.is_finite() && (0.0..=1.0).contains(&zoom));
            prop_assert!(pct.is_finite() && (0.0..=100.0).contains(&pct));
            prop_assert!(exp.is_finite() && (MIN_EXPOSURE_TIME_US..=MAX_EXPOSURE_TIME_US).contains(&exp));
        }

        #[test]
        fn imaging_plan_and_ptz_caps_never_panic_on_arbitrary_tables(
            descs in proptest::collection::vec(arb_desc(), 0..20),
            brightness in any::<Option<f32>>(),
            contrast in any::<Option<f32>>(),
            exposure_time_us in any::<Option<f32>>(),
            focus_position in any::<Option<f32>>(),
        ) {
            let table: V4l2ControlTable = descs.into_iter().collect();
            let _ = ptz_capabilities(&table);
            let _ = imaging_options(&table);
            let _ = imaging_status(&table, Some(42));
            let settings = ImagingSettings {
                exposure_time_us,
                focus_position,
                brightness,
                contrast,
                ..ImagingSettings::default()
            };
            if let Ok(writes) = plan_imaging_writes(&table, &settings) {
                for (id, value) in writes {
                    if let Some(d) = table.get(id) && d.min <= d.max {
                        prop_assert!((d.min..=d.max).contains(&value));
                    }
                }
            }
        }
    }
}
