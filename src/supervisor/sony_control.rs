//! Sony PTP/SDIO property mapping for ONVIF Imaging controls.
//!
//! Translates standard ISO 15740 / Sony SDIO properties exposed through [`PropertyTable`] and
//! [`Capabilities`] into validated, strictly clamped [`ImagingOptions`], [`ImagingSettings`],
//! [`ImagingStatus`], and typed property-write pairs without touching Sony V300 driver
//! internals.
//!
//! References:
//! - ISO 15740 / PIMA 15740:2000 section 13 "Device properties"
//! - [ONVIF Imaging Service Specification](https://www.onvif.org/specs/srv/img/ONVIF-Imaging-Service-Spec.pdf)

use crate::onvif::imaging::{
    ExposureMode, FloatRange, FocusMode, FocusMoveStatus, ImagingError, ImagingOptions,
    ImagingSettings, ImagingStatus, MAX_CONTRAST, MAX_EXPOSURE_TIME_US, MIN_CONTRAST,
    MIN_EXPOSURE_TIME_US, WhiteBalanceMode,
};
use crate::ptp::{DataType, DevicePropCode, Value};
use crate::sony::{Capabilities, Capability, PropertyTable, SonyForm, SonyProperty, prop};

/// Standard PTP `ExposureTime` (`0x500D`) unit in microseconds (`0.1 ms` per tick).
const EXPOSURE_TIME_TICK_US_F32: f32 = 100.0;

/// Maximum PTP `ExposureTime` ticks within `MAX_EXPOSURE_TIME_US` (`600 s`).
const MAX_EXPOSURE_TIME_TICKS: u32 = 6_000_000;

/// Hundredths of a percent (`100.00%` -> `10_000`) for integer contrast scaling.
const CONTRAST_SCALE_BPS: i128 = 10_000;

fn value_to_i128(value: &Value) -> Option<i128> {
    match *value {
        Value::Int8(v) => Some(i128::from(v)),
        Value::UInt8(v) => Some(i128::from(v)),
        Value::Int16(v) => Some(i128::from(v)),
        Value::UInt16(v) => Some(i128::from(v)),
        Value::Int32(v) => Some(i128::from(v)),
        Value::UInt32(v) => Some(i128::from(v)),
        Value::Int64(v) => Some(i128::from(v)),
        Value::UInt64(v) => Some(i128::from(v)),
        _ => None,
    }
}

fn clamp_i128_to_value(data_type: DataType, raw: i128) -> Option<Value> {
    let clamped = match data_type {
        DataType::Int8 => Value::Int8(
            i8::try_from(raw.clamp(i128::from(i8::MIN), i128::from(i8::MAX))).unwrap_or(0),
        ),
        DataType::UInt8 => {
            Value::UInt8(u8::try_from(raw.clamp(0, i128::from(u8::MAX))).unwrap_or(0))
        }
        DataType::Int16 => Value::Int16(
            i16::try_from(raw.clamp(i128::from(i16::MIN), i128::from(i16::MAX))).unwrap_or(0),
        ),
        DataType::UInt16 => {
            Value::UInt16(u16::try_from(raw.clamp(0, i128::from(u16::MAX))).unwrap_or(0))
        }
        DataType::Int32 => Value::Int32(
            i32::try_from(raw.clamp(i128::from(i32::MIN), i128::from(i32::MAX))).unwrap_or(0),
        ),
        DataType::UInt32 => {
            Value::UInt32(u32::try_from(raw.clamp(0, i128::from(u32::MAX))).unwrap_or(0))
        }
        DataType::Int64 => Value::Int64(
            i64::try_from(raw.clamp(i128::from(i64::MIN), i128::from(i64::MAX))).unwrap_or(0),
        ),
        DataType::UInt64 => {
            Value::UInt64(u64::try_from(raw.clamp(0, i128::from(u64::MAX))).unwrap_or(0))
        }
        _ => return None,
    };
    Some(clamped)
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

fn ticks_to_exposure_us(raw_ticks: i128) -> f32 {
    let ticks = raw_ticks.clamp(1, i128::from(MAX_EXPOSURE_TIME_TICKS));
    let us = u32::try_from(ticks.saturating_mul(100)).unwrap_or(u32::MAX);
    u32_to_f32_bounded(us).clamp(MIN_EXPOSURE_TIME_US, MAX_EXPOSURE_TIME_US)
}

fn is_writable_prop(caps: &Capabilities, property: &SonyProperty) -> bool {
    caps.supports(Capability::SetProperty) && property.is_writable() && property.is_enabled()
}

fn scalar_bounds(property: &SonyProperty) -> Option<(i128, i128)> {
    match &property.form {
        SonyForm::Range {
            minimum, maximum, ..
        } => {
            let min = value_to_i128(minimum)?;
            let max = value_to_i128(maximum)?;
            (min <= max).then_some((min, max))
        }
        SonyForm::Enumeration { settable, .. } => {
            let mut iter = settable.iter().filter_map(value_to_i128);
            let first = iter.next()?;
            let (mut min, mut max) = (first, first);
            for value in iter {
                min = min.min(value);
                max = max.max(value);
            }
            Some((min, max))
        }
        SonyForm::None => None,
    }
}

fn snap_to_range(target: i128, min: i128, max: i128, step: i128) -> i128 {
    let clamped = target.clamp(min, max);
    if step <= 0 {
        return clamped;
    }
    let offset = clamped.saturating_sub(min);
    let remainder = offset % step;
    let down = clamped.saturating_sub(remainder);
    let up = down.saturating_add(step);
    let snapped = if up <= max && remainder.saturating_mul(2) >= step {
        up
    } else {
        down
    };
    snapped.clamp(min, max)
}

fn nearest_enum_value(settable: &[Value], target: i128) -> Option<i128> {
    settable
        .iter()
        .filter_map(value_to_i128)
        .min_by_key(|&candidate| candidate.abs_diff(target))
}

fn encode_ranged_target(property: &SonyProperty, target: i128) -> Option<Value> {
    let encoded = match &property.form {
        SonyForm::Range {
            minimum,
            maximum,
            step,
        } => {
            let min = value_to_i128(minimum)?;
            let max = value_to_i128(maximum)?;
            if min > max {
                return None;
            }
            let step = value_to_i128(step).unwrap_or(1);
            snap_to_range(target, min, max, step)
        }
        SonyForm::Enumeration { settable, .. } => nearest_enum_value(settable, target)?,
        SonyForm::None => target,
    };
    clamp_i128_to_value(property.data_type(), encoded)
}

fn binary_mode_options<T: Copy + PartialEq>(
    caps: &Capabilities, property: &SonyProperty, primary_raw: i128, primary: T, secondary: T,
) -> Vec<T> {
    if !is_writable_prop(caps, property) {
        return Vec::new();
    }
    let mut modes = Vec::new();
    match &property.form {
        SonyForm::None => {
            modes.push(primary);
            modes.push(secondary);
        }
        SonyForm::Range {
            minimum, maximum, ..
        } => {
            if let (Some(min), Some(max)) = (value_to_i128(minimum), value_to_i128(maximum))
                && min <= max
            {
                if primary_raw >= min && primary_raw <= max {
                    modes.push(primary);
                }
                if min != primary_raw || max != primary_raw {
                    modes.push(secondary);
                }
            }
        }
        SonyForm::Enumeration { settable, .. } => {
            let mut has_primary = false;
            let mut has_secondary = false;
            for raw in settable.iter().filter_map(value_to_i128) {
                if raw == primary_raw {
                    has_primary = true;
                } else {
                    has_secondary = true;
                }
            }
            if has_primary {
                modes.push(primary);
            }
            if has_secondary {
                modes.push(secondary);
            }
        }
    }
    modes
}

fn encode_binary_mode(
    property: &SonyProperty, want_primary: bool, primary_raw: i128, default_secondary_raw: i128,
) -> Option<Value> {
    let target = match &property.form {
        SonyForm::Enumeration { settable, .. } => {
            if want_primary {
                settable
                    .iter()
                    .filter_map(value_to_i128)
                    .find(|&v| v == primary_raw)?
            } else {
                let mut candidates = settable
                    .iter()
                    .filter_map(value_to_i128)
                    .filter(|&v| v != primary_raw);
                let first = candidates.next()?;
                if first == default_secondary_raw || candidates.any(|v| v == default_secondary_raw)
                {
                    default_secondary_raw
                } else {
                    first
                }
            }
        }
        SonyForm::Range {
            minimum, maximum, ..
        } => {
            let min = value_to_i128(minimum)?;
            let max = value_to_i128(maximum)?;
            if min > max {
                return None;
            }
            if want_primary {
                if primary_raw < min || primary_raw > max {
                    return None;
                }
                primary_raw
            } else if default_secondary_raw >= min
                && default_secondary_raw <= max
                && default_secondary_raw != primary_raw
            {
                default_secondary_raw
            } else if min != primary_raw {
                min
            } else if max != primary_raw {
                max
            } else {
                return None;
            }
        }
        SonyForm::None => {
            if want_primary {
                primary_raw
            } else {
                default_secondary_raw
            }
        }
    };
    clamp_i128_to_value(property.data_type(), target)
}

fn exposure_time_range(caps: &Capabilities, property: &SonyProperty) -> Option<FloatRange> {
    if !is_writable_prop(caps, property) {
        return None;
    }
    match &property.form {
        SonyForm::None => FloatRange::new(EXPOSURE_TIME_TICK_US_F32, MAX_EXPOSURE_TIME_US).ok(),
        SonyForm::Range { .. } | SonyForm::Enumeration { .. } => {
            let (raw_min, raw_max) = scalar_bounds(property)?;
            let lo = raw_min.max(1);
            let hi = raw_max.max(lo);
            let min_us = ticks_to_exposure_us(lo);
            let max_us = ticks_to_exposure_us(hi);
            FloatRange::new(min_us.min(max_us), max_us).ok()
        }
    }
}

fn contrast_range(caps: &Capabilities, property: &SonyProperty) -> Option<FloatRange> {
    if !is_writable_prop(caps, property) {
        return None;
    }
    let (min, max) = scalar_bounds(property)?;
    (min < max).then_some(FloatRange {
        min: MIN_CONTRAST,
        max: MAX_CONTRAST,
    })
}

/// Derive ONVIF [`ImagingOptions`] from a Sony [`PropertyTable`], or `None` when the camera
/// exposes no mapped imaging properties.
#[must_use]
pub(crate) fn sony_imaging_options(
    caps: &Capabilities, table: &PropertyTable,
) -> Option<ImagingOptions> {
    let exposure_prop = table
        .get(DevicePropCode::EXPOSURE_PROGRAM_MODE)
        .filter(|p| p.integer().is_some());
    let exposure_time_prop = table
        .get(DevicePropCode::EXPOSURE_TIME)
        .filter(|p| p.integer().is_some());
    let focus_prop = table
        .get(DevicePropCode::FOCUS_MODE)
        .filter(|p| p.integer().is_some());
    let wb_prop = table
        .get(DevicePropCode::WHITE_BALANCE)
        .filter(|p| p.integer().is_some());
    let contrast_prop = table
        .get(DevicePropCode::CONTRAST)
        .filter(|p| p.integer().is_some())
        .filter(|p| scalar_bounds(p).is_some_and(|(min, max)| min < max));

    if exposure_prop.is_none()
        && exposure_time_prop.is_none()
        && focus_prop.is_none()
        && wb_prop.is_none()
        && contrast_prop.is_none()
    {
        return None;
    }

    Some(ImagingOptions {
        brightness: None,
        contrast: contrast_prop.and_then(|p| contrast_range(caps, p)),
        exposure_modes: exposure_prop
            .map(|p| binary_mode_options(caps, p, 1, ExposureMode::Manual, ExposureMode::Auto))
            .unwrap_or_default(),
        exposure_time_us: exposure_time_prop.and_then(|p| exposure_time_range(caps, p)),
        focus_modes: focus_prop
            .map(|p| binary_mode_options(caps, p, 1, FocusMode::Manual, FocusMode::Auto))
            .unwrap_or_default(),
        focus_position: None,
        white_balance_modes: wb_prop
            .map(|p| {
                binary_mode_options(caps, p, 2, WhiteBalanceMode::Auto, WhiteBalanceMode::Manual)
            })
            .unwrap_or_default(),
        power_line_hz: Vec::new(),
    })
}

/// Read and strictly clamp current ONVIF [`ImagingSettings`] from a Sony [`PropertyTable`].
#[must_use]
pub(crate) fn sony_imaging_settings(table: &PropertyTable) -> ImagingSettings {
    let exposure_mode = table
        .integer(DevicePropCode::EXPOSURE_PROGRAM_MODE)
        .map(|raw| {
            if raw == 1 {
                ExposureMode::Manual
            } else {
                ExposureMode::Auto
            }
        });
    let exposure_time_us = table
        .integer(DevicePropCode::EXPOSURE_TIME)
        .map(ticks_to_exposure_us);
    let focus_mode = table.integer(DevicePropCode::FOCUS_MODE).map(|raw| {
        if raw == 1 {
            FocusMode::Manual
        } else {
            FocusMode::Auto
        }
    });
    let white_balance_mode = table.integer(DevicePropCode::WHITE_BALANCE).map(|raw| {
        if raw == 2 {
            WhiteBalanceMode::Auto
        } else {
            WhiteBalanceMode::Manual
        }
    });
    let contrast = table.get(DevicePropCode::CONTRAST).and_then(|property| {
        let (min, max) = scalar_bounds(property)?;
        if min >= max {
            return None;
        }
        let cur = property.integer()?.clamp(min, max);
        let span = max.saturating_sub(min);
        let offset = cur.saturating_sub(min);
        let bps_i128 = (offset.saturating_mul(CONTRAST_SCALE_BPS) + span / 2) / span;
        let bps = u16::try_from(bps_i128.clamp(0, CONTRAST_SCALE_BPS)).unwrap_or(10_000);
        Some((f32::from(bps) / 100.0).clamp(MIN_CONTRAST, MAX_CONTRAST))
    });

    ImagingSettings {
        exposure_mode,
        exposure_time_us,
        focus_mode,
        focus_position: None,
        white_balance_mode,
        brightness: None,
        contrast,
        power_line_hz: None,
    }
}

/// Read current ONVIF [`ImagingStatus`] from Sony's `FOCUS_INDICATION` (`0xD213`) property.
#[must_use]
pub(crate) fn sony_imaging_status(table: &PropertyTable) -> ImagingStatus {
    let focus_move_status = match table.integer(prop::FOCUS_INDICATION) {
        Some(1) => FocusMoveStatus::Moving,
        Some(_) => FocusMoveStatus::Idle,
        None => FocusMoveStatus::Unknown,
    };
    ImagingStatus {
        focus_position: 0.0,
        focus_move_status,
    }
}

fn require_writable_prop<'a>(
    caps: &Capabilities, table: &'a PropertyTable, code: DevicePropCode, field: &'static str,
) -> Result<&'a SonyProperty, ImagingError> {
    let property = table
        .get(code)
        .filter(|p| is_writable_prop(caps, p))
        .ok_or(ImagingError::UnsupportedSetting { field })?;
    Ok(property)
}

fn reject_unsupported_fields(settings: &ImagingSettings) -> Result<(), ImagingError> {
    for (present, field) in [
        (settings.brightness.is_some(), "brightness"),
        (settings.focus_position.is_some(), "focus_position"),
        (settings.power_line_hz.is_some(), "power_line_hz"),
    ] {
        if present {
            return Err(ImagingError::UnsupportedSetting { field });
        }
    }
    Ok(())
}

fn check_field_range(
    field: &'static str, value: f32, range: FloatRange,
) -> Result<(), ImagingError> {
    if !range.contains(value) {
        return Err(ImagingError::OutOfRange {
            field,
            value,
            min: range.min,
            max: range.max,
        });
    }
    Ok(())
}

/// Validate `settings` against `table` and build clamped `(DevicePropCode, Value)` writes.
///
/// # Errors
///
/// Returns [`ImagingError`] if imaging controls are unavailable, any requested setting is
/// unsupported or out of range, or a property cannot be encoded in its declared datatype.
pub(crate) fn sony_imaging_writes(
    caps: &Capabilities, table: &PropertyTable, settings: &ImagingSettings,
) -> Result<Vec<(DevicePropCode, Value)>, ImagingError> {
    settings.validate()?;
    if sony_imaging_options(caps, table).is_none() {
        return Err(ImagingError::UnsupportedSetting {
            field: "ImagingSettings",
        });
    }
    reject_unsupported_fields(settings)?;

    let mut writes = Vec::new();
    if let Some(mode) = settings.exposure_mode {
        let property = require_writable_prop(
            caps,
            table,
            DevicePropCode::EXPOSURE_PROGRAM_MODE,
            "exposure_mode",
        )?;
        let value = encode_binary_mode(property, mode == ExposureMode::Manual, 1, 2).ok_or(
            ImagingError::UnsupportedSetting {
                field: "exposure_mode",
            },
        )?;
        writes.push((DevicePropCode::EXPOSURE_PROGRAM_MODE, value));
    }
    if let Some(us) = settings.exposure_time_us {
        let property = require_writable_prop(
            caps,
            table,
            DevicePropCode::EXPOSURE_TIME,
            "exposure_time_us",
        )?;
        let range =
            exposure_time_range(caps, property).ok_or(ImagingError::UnsupportedSetting {
                field: "exposure_time_us",
            })?;
        check_field_range("exposure_time_us", us, range)?;
        let ticks = i128::from(
            round_f32_to_u32_bounded(us / EXPOSURE_TIME_TICK_US_F32, MAX_EXPOSURE_TIME_TICKS)
                .max(1),
        );
        if let Some(value) = encode_ranged_target(property, ticks) {
            writes.push((DevicePropCode::EXPOSURE_TIME, value));
        }
    }
    if let Some(mode) = settings.focus_mode {
        let property =
            require_writable_prop(caps, table, DevicePropCode::FOCUS_MODE, "focus_mode")?;
        let value = encode_binary_mode(property, mode == FocusMode::Manual, 1, 2).ok_or(
            ImagingError::UnsupportedSetting {
                field: "focus_mode",
            },
        )?;
        writes.push((DevicePropCode::FOCUS_MODE, value));
    }
    if let Some(mode) = settings.white_balance_mode {
        let property = require_writable_prop(
            caps,
            table,
            DevicePropCode::WHITE_BALANCE,
            "white_balance_mode",
        )?;
        let value = encode_binary_mode(property, mode == WhiteBalanceMode::Auto, 2, 1).ok_or(
            ImagingError::UnsupportedSetting {
                field: "white_balance_mode",
            },
        )?;
        writes.push((DevicePropCode::WHITE_BALANCE, value));
    }
    if let Some(contrast) = settings.contrast {
        let property = require_writable_prop(caps, table, DevicePropCode::CONTRAST, "contrast")?;
        let range = contrast_range(caps, property)
            .ok_or(ImagingError::UnsupportedSetting { field: "contrast" })?;
        check_field_range("contrast", contrast, range)?;
        let (min, max) = scalar_bounds(property)
            .ok_or(ImagingError::UnsupportedSetting { field: "contrast" })?;
        let span = max.saturating_sub(min);
        let bps = i128::from(round_f32_to_u32_bounded(contrast * 100.0, 10_000));
        let target = min + (span.saturating_mul(bps) + CONTRAST_SCALE_BPS / 2) / CONTRAST_SCALE_BPS;
        if let Some(value) = encode_ranged_target(property, target) {
            writes.push((DevicePropCode::CONTRAST, value));
        }
    }

    Ok(writes)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::ptp::{DeviceInfo, OperationCode};
    use crate::sony::{ExtDeviceInfo, Protocol, op, prop as sony_prop};

    fn caps(set_property: bool) -> Capabilities {
        let ops = if set_property {
            vec![OperationCode(op::SDIO_SET_EXT_DEVICE_PROP_VALUE)]
        } else {
            vec![]
        };
        Capabilities::detect(
            Protocol::V200,
            &DeviceInfo {
                operations_supported: ops,
                ..DeviceInfo::default()
            },
            &ExtDeviceInfo::default(),
            &PropertyTable::new(),
        )
    }

    fn prop_entry(
        code: DevicePropCode, writable: bool, enabled: bool, current: Value, form: SonyForm,
    ) -> SonyProperty {
        SonyProperty {
            code,
            get_set: u8::from(writable),
            enabled: u8::from(enabled),
            factory_default: current.clone(),
            current,
            form,
        }
    }

    fn full_table() -> PropertyTable {
        let mut table = PropertyTable::new();
        table.merge(vec![
            prop_entry(
                DevicePropCode::EXPOSURE_PROGRAM_MODE,
                true,
                true,
                Value::UInt16(2),
                SonyForm::Enumeration {
                    settable: vec![Value::UInt16(1), Value::UInt16(2), Value::UInt16(3)],
                    reported: vec![],
                },
            ),
            prop_entry(
                DevicePropCode::EXPOSURE_TIME,
                true,
                true,
                Value::UInt32(100),
                SonyForm::Range {
                    minimum: Value::UInt32(1),
                    maximum: Value::UInt32(100_000),
                    step: Value::UInt32(1),
                },
            ),
            prop_entry(
                DevicePropCode::FOCUS_MODE,
                true,
                true,
                Value::UInt16(2),
                SonyForm::Enumeration {
                    settable: vec![Value::UInt16(1), Value::UInt16(2)],
                    reported: vec![],
                },
            ),
            prop_entry(
                DevicePropCode::WHITE_BALANCE,
                true,
                true,
                Value::UInt16(2),
                SonyForm::Enumeration {
                    settable: vec![Value::UInt16(2), Value::UInt16(4)],
                    reported: vec![],
                },
            ),
            prop_entry(
                DevicePropCode::CONTRAST,
                true,
                true,
                Value::Int8(0),
                SonyForm::Range {
                    minimum: Value::Int8(-3),
                    maximum: Value::Int8(3),
                    step: Value::Int8(1),
                },
            ),
            prop_entry(
                sony_prop::FOCUS_INDICATION,
                false,
                true,
                Value::UInt16(2),
                SonyForm::None,
            ),
        ]);
        table
    }

    #[test]
    fn maps_empty_and_read_only_tables() {
        let writable_caps = caps(true);
        let read_only_caps = caps(false);
        assert!(sony_imaging_options(&writable_caps, &PropertyTable::new()).is_none());

        let table = full_table();
        let read_only_opts = sony_imaging_options(&read_only_caps, &table).unwrap();
        assert_eq!(read_only_opts.exposure_modes, Vec::<ExposureMode>::new());
        assert!(read_only_opts.exposure_time_us.is_none());
        assert!(read_only_opts.contrast.is_none());

        let writable_opts = sony_imaging_options(&writable_caps, &table).unwrap();
        assert_eq!(
            writable_opts.exposure_modes,
            vec![ExposureMode::Manual, ExposureMode::Auto]
        );
        assert_eq!(
            writable_opts.white_balance_modes,
            vec![WhiteBalanceMode::Auto, WhiteBalanceMode::Manual]
        );
        assert_eq!(
            writable_opts.contrast,
            Some(FloatRange {
                min: 0.0,
                max: 100.0
            })
        );
        assert_eq!(
            writable_opts.exposure_time_us,
            Some(FloatRange {
                min: 100.0,
                max: MAX_EXPOSURE_TIME_US
            })
        );

        let settings = sony_imaging_settings(&table);
        assert_eq!(settings.exposure_mode, Some(ExposureMode::Auto));
        assert_eq!(settings.exposure_time_us, Some(10_000.0));
        assert_eq!(settings.focus_mode, Some(FocusMode::Auto));
        assert_eq!(settings.white_balance_mode, Some(WhiteBalanceMode::Auto));
        assert_eq!(settings.contrast, Some(50.0));

        assert_eq!(
            sony_imaging_status(&PropertyTable::new()).focus_move_status,
            FocusMoveStatus::Unknown
        );
        assert_eq!(
            sony_imaging_status(&table).focus_move_status,
            FocusMoveStatus::Idle
        );

        let mut moving = PropertyTable::new();
        moving.merge(vec![prop_entry(
            sony_prop::FOCUS_INDICATION,
            false,
            true,
            Value::UInt16(1),
            SonyForm::None,
        )]);
        assert_eq!(
            sony_imaging_status(&moving).focus_move_status,
            FocusMoveStatus::Moving
        );
    }

    #[test]
    fn computes_clamped_writes_and_handles_all_integer_forms() {
        let caps_rw = caps(true);
        let table = full_table();
        let writes = sony_imaging_writes(
            &caps_rw,
            &table,
            &ImagingSettings {
                exposure_mode: Some(ExposureMode::Manual),
                exposure_time_us: Some(5000.0),
                focus_mode: Some(FocusMode::Manual),
                white_balance_mode: Some(WhiteBalanceMode::Manual),
                contrast: Some(100.0),
                ..ImagingSettings::default()
            },
        )
        .unwrap();
        assert_eq!(
            writes,
            vec![
                (DevicePropCode::EXPOSURE_PROGRAM_MODE, Value::UInt16(1)),
                (DevicePropCode::EXPOSURE_TIME, Value::UInt32(50)),
                (DevicePropCode::FOCUS_MODE, Value::UInt16(1)),
                // Settable list lacks `1`, so `4` (first manual mode) is chosen.
                (DevicePropCode::WHITE_BALANCE, Value::UInt16(4)),
                (DevicePropCode::CONTRAST, Value::Int8(3)),
            ]
        );

        // Auto modes back.
        let writes_auto = sony_imaging_writes(
            &caps_rw,
            &table,
            &ImagingSettings {
                exposure_mode: Some(ExposureMode::Auto),
                focus_mode: Some(FocusMode::Auto),
                white_balance_mode: Some(WhiteBalanceMode::Auto),
                ..ImagingSettings::default()
            },
        )
        .unwrap();
        assert_eq!(
            writes_auto,
            vec![
                (DevicePropCode::EXPOSURE_PROGRAM_MODE, Value::UInt16(2)),
                (DevicePropCode::FOCUS_MODE, Value::UInt16(2)),
                (DevicePropCode::WHITE_BALANCE, Value::UInt16(2)),
            ]
        );

        // Scalar integer conversion across every supported datatype.
        let scalars = [
            Value::Int8(-5),
            Value::UInt8(5),
            Value::Int16(-50),
            Value::UInt16(50),
            Value::Int32(-500),
            Value::UInt32(500),
            Value::Int64(-5000),
            Value::UInt64(5000),
        ];
        for v in scalars {
            let i = value_to_i128(&v).unwrap();
            assert_eq!(clamp_i128_to_value(v.data_type(), i), Some(v));
        }
        assert_eq!(value_to_i128(&Value::String("x".into())), None);
        assert_eq!(clamp_i128_to_value(DataType::String, 1), None);

        // Range stepping and Form::None / Form::Range / rounding helpers.
        assert_eq!(snap_to_range(13, 10, 20, 5), 15);
        assert_eq!(snap_to_range(12, 10, 20, 5), 10);
        assert_eq!(snap_to_range(12, 10, 20, 0), 12);
        assert_eq!(round_f32_to_u32_bounded(f32::NAN, 100), 0);
        assert_eq!(round_f32_to_u32_bounded(-5.0, 100), 0);
        assert_eq!(round_f32_to_u32_bounded(500.0, 100), 100);
        assert_eq!(round_f32_to_u32_bounded(12.6, 100), 13);
    }

    fn enum_and_range_table() -> PropertyTable {
        let mut t = PropertyTable::new();
        t.merge(vec![
            prop_entry(
                DevicePropCode::EXPOSURE_PROGRAM_MODE,
                true,
                true,
                Value::UInt16(1),
                SonyForm::None,
            ),
            prop_entry(
                DevicePropCode::EXPOSURE_TIME,
                true,
                true,
                Value::UInt32(0),
                SonyForm::Enumeration {
                    settable: vec![Value::UInt32(10), Value::UInt32(200)],
                    reported: vec![],
                },
            ),
            prop_entry(
                DevicePropCode::FOCUS_MODE,
                true,
                true,
                Value::UInt16(1),
                SonyForm::Range {
                    minimum: Value::UInt16(1),
                    maximum: Value::UInt16(2),
                    step: Value::UInt16(1),
                },
            ),
            prop_entry(
                DevicePropCode::WHITE_BALANCE,
                true,
                true,
                Value::UInt16(3),
                SonyForm::Range {
                    minimum: Value::UInt16(3),
                    maximum: Value::UInt16(5),
                    step: Value::UInt16(1),
                },
            ),
            prop_entry(
                DevicePropCode::CONTRAST,
                true,
                true,
                Value::UInt8(10),
                SonyForm::Enumeration {
                    settable: vec![Value::UInt8(0), Value::UInt8(20)],
                    reported: vec![],
                },
            ),
        ]);
        t
    }

    #[test]
    fn maps_enum_and_range_forms_and_writes_nearest_targets() {
        let writable_caps = caps(true);
        let t = enum_and_range_table();
        let opts = sony_imaging_options(&writable_caps, &t).unwrap();
        assert_eq!(
            opts.exposure_modes,
            vec![ExposureMode::Manual, ExposureMode::Auto]
        );
        assert_eq!(opts.white_balance_modes, vec![WhiteBalanceMode::Manual]);
        let settings = sony_imaging_settings(&t);
        assert_eq!(settings.exposure_mode, Some(ExposureMode::Manual));
        assert_eq!(settings.exposure_time_us, Some(100.0));
        assert_eq!(settings.focus_mode, Some(FocusMode::Manual));
        assert_eq!(settings.white_balance_mode, Some(WhiteBalanceMode::Manual));
        assert_eq!(settings.contrast, Some(50.0));

        // Write through Form::None / Form::Range / Enumeration nearest.
        let writes = sony_imaging_writes(
            &writable_caps,
            &t,
            &ImagingSettings {
                exposure_mode: Some(ExposureMode::Auto),
                exposure_time_us: Some(15_000.0),
                focus_mode: Some(FocusMode::Auto),
                white_balance_mode: Some(WhiteBalanceMode::Manual),
                contrast: Some(75.0),
                ..ImagingSettings::default()
            },
        )
        .unwrap();
        assert_eq!(
            writes,
            vec![
                (DevicePropCode::EXPOSURE_PROGRAM_MODE, Value::UInt16(2)),
                (DevicePropCode::EXPOSURE_TIME, Value::UInt32(200)),
                (DevicePropCode::FOCUS_MODE, Value::UInt16(2)),
                (DevicePropCode::WHITE_BALANCE, Value::UInt16(3)),
                (DevicePropCode::CONTRAST, Value::UInt8(20)),
            ]
        );
    }

    #[test]
    fn handles_form_none_and_degenerate_ranges() {
        let writable_caps = caps(true);
        let mut t2 = PropertyTable::new();
        t2.merge(vec![
            prop_entry(
                DevicePropCode::EXPOSURE_TIME,
                true,
                true,
                Value::UInt32(50),
                SonyForm::None,
            ),
            prop_entry(
                DevicePropCode::FOCUS_MODE,
                true,
                true,
                Value::UInt16(1),
                SonyForm::Range {
                    minimum: Value::UInt16(1),
                    maximum: Value::UInt16(1),
                    step: Value::UInt16(1),
                },
            ),
            prop_entry(
                DevicePropCode::WHITE_BALANCE,
                true,
                true,
                Value::UInt16(1),
                SonyForm::Range {
                    minimum: Value::UInt16(1),
                    maximum: Value::UInt16(2),
                    step: Value::UInt16(1),
                },
            ),
        ]);
        let opts2 = sony_imaging_options(&writable_caps, &t2).unwrap();
        assert_eq!(opts2.focus_modes, vec![FocusMode::Manual]);
        assert!(
            sony_imaging_writes(
                &writable_caps,
                &t2,
                &ImagingSettings {
                    exposure_time_us: Some(500.0),
                    focus_mode: Some(FocusMode::Manual),
                    white_balance_mode: Some(WhiteBalanceMode::Manual),
                    ..ImagingSettings::default()
                }
            )
            .is_ok()
        );
        assert_eq!(
            sony_imaging_writes(
                &writable_caps,
                &t2,
                &ImagingSettings {
                    focus_mode: Some(FocusMode::Auto),
                    ..ImagingSettings::default()
                }
            ),
            Err(ImagingError::UnsupportedSetting {
                field: "focus_mode"
            })
        );
    }

    #[test]
    fn ignores_degenerate_and_non_primary_ranges() {
        let writable_caps = caps(true);

        let degenerate_range = prop_entry(
            DevicePropCode::EXPOSURE_PROGRAM_MODE,
            true,
            true,
            Value::UInt16(1),
            SonyForm::Range {
                minimum: Value::UInt16(5),
                maximum: Value::UInt16(1),
                step: Value::UInt16(1),
            },
        );
        assert_eq!(
            binary_mode_options(
                &writable_caps,
                &degenerate_range,
                1,
                ExposureMode::Manual,
                ExposureMode::Auto
            ),
            Vec::<ExposureMode>::new()
        );
        assert!(encode_binary_mode(&degenerate_range, true, 1, 2).is_none());
        assert!(encode_ranged_target(&degenerate_range, 2).is_none());

        let single_val_range = prop_entry(
            DevicePropCode::FOCUS_MODE,
            true,
            true,
            Value::UInt16(1),
            SonyForm::Range {
                minimum: Value::UInt16(1),
                maximum: Value::UInt16(1),
                step: Value::UInt16(1),
            },
        );
        assert!(encode_binary_mode(&single_val_range, false, 1, 2).is_none());

        let non_primary_range = prop_entry(
            DevicePropCode::FOCUS_MODE,
            true,
            true,
            Value::UInt16(4),
            SonyForm::Range {
                minimum: Value::UInt16(4),
                maximum: Value::UInt16(5),
                step: Value::UInt16(1),
            },
        );
        assert!(encode_binary_mode(&non_primary_range, true, 1, 2).is_none());

        let mut contrast_degenerate = PropertyTable::new();
        contrast_degenerate.merge(vec![prop_entry(
            DevicePropCode::CONTRAST,
            true,
            true,
            Value::Int8(1),
            SonyForm::Range {
                minimum: Value::Int8(5),
                maximum: Value::Int8(1),
                step: Value::Int8(1),
            },
        )]);
        assert!(sony_imaging_options(&writable_caps, &contrast_degenerate).is_none());
        assert_eq!(sony_imaging_settings(&contrast_degenerate).contrast, None);
    }

    #[test]
    fn rejects_unsupported_and_out_of_range_writes() {
        let writable_caps = caps(true);
        let t = enum_and_range_table();

        // Empty table rejects writes cleanly.
        assert!(
            sony_imaging_writes(
                &writable_caps,
                &PropertyTable::new(),
                &ImagingSettings::default()
            )
            .is_err()
        );

        assert_eq!(
            sony_imaging_writes(
                &writable_caps,
                &t,
                &ImagingSettings {
                    brightness: Some(50.0),
                    ..ImagingSettings::default()
                }
            ),
            Err(ImagingError::UnsupportedSetting {
                field: "brightness"
            })
        );
        assert_eq!(
            sony_imaging_writes(
                &writable_caps,
                &t,
                &ImagingSettings {
                    focus_position: Some(0.5),
                    ..ImagingSettings::default()
                }
            ),
            Err(ImagingError::UnsupportedSetting {
                field: "focus_position"
            })
        );
        assert_eq!(
            sony_imaging_writes(
                &writable_caps,
                &t,
                &ImagingSettings {
                    power_line_hz: Some(crate::onvif::imaging::PowerLineFrequency::Hz60),
                    ..ImagingSettings::default()
                }
            ),
            Err(ImagingError::UnsupportedSetting {
                field: "power_line_hz"
            })
        );
        assert!(matches!(
            sony_imaging_writes(
                &writable_caps,
                &t,
                &ImagingSettings {
                    exposure_time_us: Some(50.0),
                    ..ImagingSettings::default()
                }
            ),
            Err(ImagingError::OutOfRange {
                field: "exposure_time_us",
                ..
            })
        ));
        assert_eq!(
            sony_imaging_writes(
                &caps(false),
                &t,
                &ImagingSettings {
                    exposure_mode: Some(ExposureMode::Auto),
                    ..ImagingSettings::default()
                }
            ),
            Err(ImagingError::UnsupportedSetting {
                field: "exposure_mode"
            })
        );
        assert_eq!(
            sony_imaging_writes(
                &writable_caps,
                &t,
                &ImagingSettings {
                    white_balance_mode: Some(WhiteBalanceMode::Auto),
                    ..ImagingSettings::default()
                }
            ),
            Err(ImagingError::UnsupportedSetting {
                field: "white_balance_mode"
            })
        );
    }

    #[test]
    fn rejects_empty_enum_and_unbounded_or_readonly_contrast() {
        let writable_caps = caps(true);
        let mut empty_enum = PropertyTable::new();
        empty_enum.merge(vec![prop_entry(
            DevicePropCode::EXPOSURE_TIME,
            true,
            true,
            Value::UInt32(10),
            SonyForm::Enumeration {
                settable: vec![],
                reported: vec![],
            },
        )]);
        assert_eq!(
            sony_imaging_writes(
                &writable_caps,
                &empty_enum,
                &ImagingSettings {
                    exposure_time_us: Some(1000.0),
                    ..ImagingSettings::default()
                }
            ),
            Err(ImagingError::UnsupportedSetting {
                field: "exposure_time_us"
            })
        );
        let mut ro_contrast = PropertyTable::new();
        ro_contrast.merge(vec![prop_entry(
            DevicePropCode::CONTRAST,
            false,
            true,
            Value::Int8(0),
            SonyForm::Range {
                minimum: Value::Int8(-3),
                maximum: Value::Int8(3),
                step: Value::Int8(1),
            },
        )]);
        assert_eq!(
            sony_imaging_writes(
                &writable_caps,
                &ro_contrast,
                &ImagingSettings {
                    contrast: Some(50.0),
                    ..ImagingSettings::default()
                }
            ),
            Err(ImagingError::UnsupportedSetting { field: "contrast" })
        );
        let mut no_bounds_contrast = PropertyTable::new();
        no_bounds_contrast.merge(vec![prop_entry(
            DevicePropCode::CONTRAST,
            true,
            true,
            Value::Int8(0),
            SonyForm::None,
        )]);
        assert!(sony_imaging_options(&writable_caps, &no_bounds_contrast).is_none());
        let mut rw_contrast_plus_wb = full_table();
        rw_contrast_plus_wb.merge(vec![prop_entry(
            DevicePropCode::CONTRAST,
            true,
            true,
            Value::Int8(0),
            SonyForm::None,
        )]);
        assert_eq!(
            sony_imaging_writes(
                &writable_caps,
                &rw_contrast_plus_wb,
                &ImagingSettings {
                    contrast: Some(50.0),
                    ..ImagingSettings::default()
                }
            ),
            Err(ImagingError::UnsupportedSetting { field: "contrast" })
        );
    }

    proptest! {
        #[test]
        fn sony_imaging_mapping_never_panics_and_always_validates(
            exp_mode in any::<u16>(),
            exp_ticks in any::<u32>(),
            focus_mode in any::<u16>(),
            wb_mode in any::<u16>(),
            contrast in any::<i8>(),
            focus_ind in any::<u16>(),
            req_exp_us in any::<f32>(),
            req_contrast in any::<f32>(),
        ) {
            let caps_rw = caps(true);
            let mut table = PropertyTable::new();
            table.merge(vec![
                prop_entry(
                    DevicePropCode::EXPOSURE_PROGRAM_MODE,
                    true,
                    true,
                    Value::UInt16(exp_mode),
                    SonyForm::Enumeration {
                        settable: vec![Value::UInt16(1), Value::UInt16(2)],
                        reported: vec![],
                    },
                ),
                prop_entry(
                    DevicePropCode::EXPOSURE_TIME,
                    true,
                    true,
                    Value::UInt32(exp_ticks),
                    SonyForm::Range {
                        minimum: Value::UInt32(1),
                        maximum: Value::UInt32(100_000),
                        step: Value::UInt32(1),
                    },
                ),
                prop_entry(
                    DevicePropCode::FOCUS_MODE,
                    true,
                    true,
                    Value::UInt16(focus_mode),
                    SonyForm::Enumeration {
                        settable: vec![Value::UInt16(1), Value::UInt16(2)],
                        reported: vec![],
                    },
                ),
                prop_entry(
                    DevicePropCode::WHITE_BALANCE,
                    true,
                    true,
                    Value::UInt16(wb_mode),
                    SonyForm::Enumeration {
                        settable: vec![Value::UInt16(1), Value::UInt16(2)],
                        reported: vec![],
                    },
                ),
                prop_entry(
                    DevicePropCode::CONTRAST,
                    true,
                    true,
                    Value::Int8(contrast),
                    SonyForm::Range {
                        minimum: Value::Int8(-3),
                        maximum: Value::Int8(3),
                        step: Value::Int8(1),
                    },
                ),
                prop_entry(
                    sony_prop::FOCUS_INDICATION,
                    false,
                    true,
                    Value::UInt16(focus_ind),
                    SonyForm::None,
                ),
            ]);

            let opts = sony_imaging_options(&caps_rw, &table).unwrap();
            let settings = sony_imaging_settings(&table);
            prop_assert!(settings.validate().is_ok());
            let _ = sony_imaging_status(&table);

            let candidate = ImagingSettings {
                exposure_time_us: Some(req_exp_us),
                contrast: Some(req_contrast),
                ..ImagingSettings::default()
            };
            if let Ok(writes) = sony_imaging_writes(&caps_rw, &table, &candidate) {
                for (code, val) in writes {
                    if code == DevicePropCode::EXPOSURE_TIME {
                        let v = value_to_i128(&val).unwrap();
                        prop_assert!((1..=100_000).contains(&v));
                    } else if code == DevicePropCode::CONTRAST {
                        let v = value_to_i128(&val).unwrap();
                        prop_assert!((-3..=3).contains(&v));
                    }
                }
            }
            let _ = opts;
        }
    }
}
