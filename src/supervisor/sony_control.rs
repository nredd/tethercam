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

use super::control::{MAX_EXPOSURE_TIME_TICKS, round_f32_to_u32_bounded, ticks_to_exposure_us};
use crate::onvif::imaging::{
    ExposureMode, FloatRange, FocusMode, FocusMoveStatus, ImagingError, ImagingOptions,
    ImagingSettings, ImagingStatus, MAX_CONTRAST, MIN_CONTRAST, WhiteBalanceMode,
};
use crate::ptp::{DataType, DevicePropCode, Value};
use crate::sony::{Capabilities, Capability, PropertyTable, SonyForm, SonyProperty, prop};

/// Standard PTP `ExposureTime` (`0x500D`) unit in microseconds (`0.1 ms` per tick).
const EXPOSURE_TIME_TICK_US_F32: f32 = 100.0;

/// Hundredths of a percent (`100.00%` -> `10_000`) for integer contrast scaling.
const CONTRAST_SCALE_BPS: i128 = 10_000;

#[derive(Clone, Copy)]
enum IntDataType {
    Int8,
    UInt8,
    Int16,
    UInt16,
    Int32,
    UInt32,
    Int64,
    UInt64,
}

fn value_int(value: &Value) -> Option<(IntDataType, i128)> {
    match *value {
        Value::Int8(v) => Some((IntDataType::Int8, i128::from(v))),
        Value::UInt8(v) => Some((IntDataType::UInt8, i128::from(v))),
        Value::Int16(v) => Some((IntDataType::Int16, i128::from(v))),
        Value::UInt16(v) => Some((IntDataType::UInt16, i128::from(v))),
        Value::Int32(v) => Some((IntDataType::Int32, i128::from(v))),
        Value::UInt32(v) => Some((IntDataType::UInt32, i128::from(v))),
        Value::Int64(v) => Some((IntDataType::Int64, i128::from(v))),
        Value::UInt64(v) => Some((IntDataType::UInt64, i128::from(v))),
        _ => None,
    }
}

fn value_to_i128(value: &Value) -> Option<i128> {
    value_int(value).map(|(_, v)| v)
}

fn clamp_int_value(kind: IntDataType, raw: i128) -> Value {
    match kind {
        IntDataType::Int8 => Value::Int8(
            i8::try_from(raw.clamp(i128::from(i8::MIN), i128::from(i8::MAX))).unwrap_or(0),
        ),
        IntDataType::UInt8 => {
            Value::UInt8(u8::try_from(raw.clamp(0, i128::from(u8::MAX))).unwrap_or(0))
        }
        IntDataType::Int16 => Value::Int16(
            i16::try_from(raw.clamp(i128::from(i16::MIN), i128::from(i16::MAX))).unwrap_or(0),
        ),
        IntDataType::UInt16 => {
            Value::UInt16(u16::try_from(raw.clamp(0, i128::from(u16::MAX))).unwrap_or(0))
        }
        IntDataType::Int32 => Value::Int32(
            i32::try_from(raw.clamp(i128::from(i32::MIN), i128::from(i32::MAX))).unwrap_or(0),
        ),
        IntDataType::UInt32 => {
            Value::UInt32(u32::try_from(raw.clamp(0, i128::from(u32::MAX))).unwrap_or(0))
        }
        IntDataType::Int64 => Value::Int64(
            i64::try_from(raw.clamp(i128::from(i64::MIN), i128::from(i64::MAX))).unwrap_or(0),
        ),
        IntDataType::UInt64 => {
            Value::UInt64(u64::try_from(raw.clamp(0, i128::from(u64::MAX))).unwrap_or(0))
        }
    }
}

fn clamp_i128_to_value(data_type: DataType, raw: i128) -> Option<Value> {
    let kind = match data_type {
        DataType::Int8 => IntDataType::Int8,
        DataType::UInt8 => IntDataType::UInt8,
        DataType::Int16 => IntDataType::Int16,
        DataType::UInt16 => IntDataType::UInt16,
        DataType::Int32 => IntDataType::Int32,
        DataType::UInt32 => IntDataType::UInt32,
        DataType::Int64 => IntDataType::Int64,
        DataType::UInt64 => IntDataType::UInt64,
        _ => return None,
    };
    Some(clamp_int_value(kind, raw))
}

fn is_writable_prop(caps: &Capabilities, property: &SonyProperty) -> bool {
    caps.supports(Capability::SetProperty) && property.is_currently_writable()
}

enum BoundsSpec<'a> {
    None,
    Range {
        min: i128,
        max: i128,
        step: i128,
    },
    Enum {
        min: i128,
        max: i128,
        values: &'a [Value],
    },
}

fn bounds_spec(property: &SonyProperty) -> Option<BoundsSpec<'_>> {
    match &property.form {
        SonyForm::None => Some(BoundsSpec::None),
        SonyForm::Range {
            minimum,
            maximum,
            step,
        } => {
            let min = value_to_i128(minimum)?;
            let max = value_to_i128(maximum)?;
            let step = value_to_i128(step).unwrap_or(1);
            (min <= max).then_some(BoundsSpec::Range { min, max, step })
        }
        SonyForm::Enumeration { settable, .. } => {
            let mut iter = settable.iter().filter_map(value_to_i128);
            let first = iter.next()?;
            let (mut min, mut max) = (first, first);
            for value in iter {
                min = min.min(value);
                max = max.max(value);
            }
            Some(BoundsSpec::Enum {
                min,
                max,
                values: settable,
            })
        }
    }
}

fn scalar_bounds(property: &SonyProperty) -> Option<(i128, i128)> {
    match bounds_spec(property)? {
        BoundsSpec::None => None,
        BoundsSpec::Range { min, max, .. } | BoundsSpec::Enum { min, max, .. } => Some((min, max)),
    }
}

enum ScalarSpec<'a> {
    Range { min: i128, max: i128, step: i128 },
    Enum { values: &'a [Value] },
}

fn snap_spec_target(spec: &ScalarSpec<'_>, target: i128) -> i128 {
    match spec {
        ScalarSpec::Range { min, max, step } => snap_to_range(target, *min, *max, *step),
        ScalarSpec::Enum { values } => nearest_enum_value(values, target).unwrap_or(target),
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

fn binary_mode_flags(
    caps: &Capabilities, property: &SonyProperty, primary_raw: i128,
) -> (bool, bool) {
    if !is_writable_prop(caps, property) {
        return (false, false);
    }
    match &property.form {
        SonyForm::None => (true, true),
        SonyForm::Range {
            minimum, maximum, ..
        } => {
            if let (Some(min), Some(max)) = (value_to_i128(minimum), value_to_i128(maximum))
                && min <= max
            {
                (
                    primary_raw >= min && primary_raw <= max,
                    min != primary_raw || max != primary_raw,
                )
            } else {
                (false, false)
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
            (has_primary, has_secondary)
        }
    }
}

fn collect_binary<T>(flags: (bool, bool), primary: T, secondary: T) -> Vec<T> {
    [flags.0.then_some(primary), flags.1.then_some(secondary)]
        .into_iter()
        .flatten()
        .collect()
}

fn binary_mode_options<T>(
    caps: &Capabilities, property: &SonyProperty, primary_raw: i128, primary: T, secondary: T,
) -> Vec<T> {
    collect_binary(
        binary_mode_flags(caps, property, primary_raw),
        primary,
        secondary,
    )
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

enum ExposureSpec<'a> {
    Unbounded,
    Range { first: i128, high: i128, step: i128 },
    Enum { values: &'a [Value], fallback: i128 },
}

impl<'a> ExposureSpec<'a> {
    fn from_bounds(spec: &BoundsSpec<'a>) -> Option<Self> {
        let limit = i128::from(MAX_EXPOSURE_TIME_TICKS);
        match *spec {
            BoundsSpec::None => Some(Self::Unbounded),
            BoundsSpec::Range { min, max, step } => {
                let low = min.max(1);
                let high = max.min(limit);
                if low > high {
                    return None;
                }
                let first = if step <= 0 {
                    low
                } else {
                    let offset = low - min;
                    let aligned = low + (step - offset % step) % step;
                    if aligned > high {
                        return None;
                    }
                    aligned
                };
                Some(Self::Range { first, high, step })
            }
            BoundsSpec::Enum { values, .. } => {
                let fallback = values
                    .iter()
                    .filter_map(value_to_i128)
                    .find(|value| (1..=limit).contains(value))?;
                Some(Self::Enum { values, fallback })
            }
        }
    }

    fn snap(&self, target: i128) -> i128 {
        let limit = i128::from(MAX_EXPOSURE_TIME_TICKS);
        match self {
            Self::Unbounded => target.clamp(1, limit),
            Self::Range { first, high, step } => snap_to_range(target, *first, *high, *step),
            Self::Enum { values, fallback } => values
                .iter()
                .filter_map(value_to_i128)
                .filter(|value| (1..=limit).contains(value))
                .min_by_key(|value| value.abs_diff(target))
                .unwrap_or(*fallback),
        }
    }
}

fn exposure_time_spec<'a>(
    caps: &Capabilities, property: &'a SonyProperty,
) -> Option<(IntDataType, FloatRange, ExposureSpec<'a>)> {
    let (kind, _) = value_int(&property.current)?;
    if !is_writable_prop(caps, property) {
        return None;
    }
    let spec = ExposureSpec::from_bounds(&bounds_spec(property)?)?;
    let range = FloatRange {
        min: ticks_to_exposure_us(spec.snap(1)),
        max: ticks_to_exposure_us(spec.snap(i128::from(MAX_EXPOSURE_TIME_TICKS))),
    };
    Some((kind, range, spec))
}

fn exposure_time_range(caps: &Capabilities, property: &SonyProperty) -> Option<FloatRange> {
    exposure_time_spec(caps, property).map(|(_, range, _)| range)
}

fn contrast_spec<'a>(
    caps: &Capabilities, property: &'a SonyProperty,
) -> Option<(IntDataType, ScalarSpec<'a>, i128, i128)> {
    let (kind, _) = value_int(&property.current)?;
    if !is_writable_prop(caps, property) {
        return None;
    }
    let (min, max, spec) = match bounds_spec(property)? {
        BoundsSpec::None => return None,
        BoundsSpec::Range { min, max, step } => (min, max, ScalarSpec::Range { min, max, step }),
        BoundsSpec::Enum { min, max, values } => (min, max, ScalarSpec::Enum { values }),
    };
    (min < max).then_some((kind, spec, min, max))
}

fn contrast_range(caps: &Capabilities, property: &SonyProperty) -> Option<FloatRange> {
    contrast_spec(caps, property).map(|_| FloatRange {
        min: MIN_CONTRAST,
        max: MAX_CONTRAST,
    })
}

fn enabled_prop(table: &PropertyTable, code: DevicePropCode) -> Option<&SonyProperty> {
    table.get(code).filter(|p| p.is_enabled())
}

fn enabled_integer(table: &PropertyTable, code: DevicePropCode) -> Option<i128> {
    enabled_prop(table, code).and_then(SonyProperty::integer)
}

/// Derive ONVIF [`ImagingOptions`] from a Sony [`PropertyTable`], or `None` when the camera
/// exposes no mapped imaging properties.
#[must_use]
pub(crate) fn sony_imaging_options(
    caps: &Capabilities, table: &PropertyTable,
) -> Option<ImagingOptions> {
    let exposure_prop = enabled_prop(table, DevicePropCode::EXPOSURE_PROGRAM_MODE)
        .filter(|p| p.integer().is_some());
    let exposure_time_prop =
        enabled_prop(table, DevicePropCode::EXPOSURE_TIME).filter(|p| p.integer().is_some());
    let focus_prop =
        enabled_prop(table, DevicePropCode::FOCUS_MODE).filter(|p| p.integer().is_some());
    let wb_prop =
        enabled_prop(table, DevicePropCode::WHITE_BALANCE).filter(|p| p.integer().is_some());
    let contrast_prop = enabled_prop(table, DevicePropCode::CONTRAST)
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
    let exposure_mode = enabled_integer(table, DevicePropCode::EXPOSURE_PROGRAM_MODE).map(|raw| {
        if raw == 1 {
            ExposureMode::Manual
        } else {
            ExposureMode::Auto
        }
    });
    let exposure_time_us =
        enabled_integer(table, DevicePropCode::EXPOSURE_TIME).map(ticks_to_exposure_us);
    let focus_mode = enabled_integer(table, DevicePropCode::FOCUS_MODE).map(|raw| {
        if raw == 1 {
            FocusMode::Manual
        } else {
            FocusMode::Auto
        }
    });
    let white_balance_mode = enabled_integer(table, DevicePropCode::WHITE_BALANCE).map(|raw| {
        if raw == 2 {
            WhiteBalanceMode::Auto
        } else {
            WhiteBalanceMode::Manual
        }
    });
    let contrast = enabled_prop(table, DevicePropCode::CONTRAST).and_then(|property| {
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
    let focus_move_status = match enabled_integer(table, prop::FOCUS_INDICATION) {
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
        let (kind, range, spec) =
            exposure_time_spec(caps, property).ok_or(ImagingError::UnsupportedSetting {
                field: "exposure_time_us",
            })?;
        check_field_range("exposure_time_us", us, range)?;
        if settings.exposure_mode != Some(ExposureMode::Auto) {
            let ticks = i128::from(
                round_f32_to_u32_bounded(us / EXPOSURE_TIME_TICK_US_F32, MAX_EXPOSURE_TIME_TICKS)
                    .max(1),
            );
            writes.push((
                DevicePropCode::EXPOSURE_TIME,
                clamp_int_value(kind, spec.snap(ticks)),
            ));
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
        let (kind, spec, min, max) = contrast_spec(caps, property)
            .ok_or(ImagingError::UnsupportedSetting { field: "contrast" })?;
        let span = max.saturating_sub(min);
        let bps = i128::from(round_f32_to_u32_bounded(contrast * 100.0, 10_000));
        let target = min + (span.saturating_mul(bps) + CONTRAST_SCALE_BPS / 2) / CONTRAST_SCALE_BPS;
        let snapped = snap_spec_target(&spec, target);
        writes.push((DevicePropCode::CONTRAST, clamp_int_value(kind, snapped)));
    }

    Ok(writes)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::onvif::imaging::MAX_EXPOSURE_TIME_US;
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
    fn v300_display_only_properties_are_read_only() {
        let writable_caps = caps(true);
        let display_only = |code, current: Value, form| SonyProperty {
            code,
            get_set: 1,
            enabled: 2,
            factory_default: current.clone(),
            current,
            form,
        };
        let mut table = PropertyTable::new();
        table.merge(vec![
            display_only(
                DevicePropCode::EXPOSURE_PROGRAM_MODE,
                Value::UInt16(2),
                SonyForm::Enumeration {
                    settable: Vec::new(),
                    reported: vec![Value::UInt16(1), Value::UInt16(2)],
                },
            ),
            display_only(
                DevicePropCode::EXPOSURE_TIME,
                Value::UInt32(100),
                SonyForm::Range {
                    minimum: Value::UInt32(1),
                    maximum: Value::UInt32(100_000),
                    step: Value::UInt32(1),
                },
            ),
            display_only(
                DevicePropCode::FOCUS_MODE,
                Value::UInt16(2),
                SonyForm::Enumeration {
                    settable: Vec::new(),
                    reported: vec![Value::UInt16(1), Value::UInt16(2)],
                },
            ),
            display_only(
                DevicePropCode::WHITE_BALANCE,
                Value::UInt16(2),
                SonyForm::Enumeration {
                    settable: Vec::new(),
                    reported: vec![Value::UInt16(2), Value::UInt16(4)],
                },
            ),
            display_only(
                DevicePropCode::CONTRAST,
                Value::Int8(0),
                SonyForm::Range {
                    minimum: Value::Int8(-3),
                    maximum: Value::Int8(3),
                    step: Value::Int8(1),
                },
            ),
        ]);
        for property in table.iter() {
            assert!(!is_writable_prop(&writable_caps, property));
        }

        let opts = sony_imaging_options(&writable_caps, &table).unwrap();
        assert_eq!(opts.exposure_modes, Vec::<ExposureMode>::new());
        assert!(opts.exposure_time_us.is_none());
        assert_eq!(opts.focus_modes, Vec::<FocusMode>::new());
        assert_eq!(opts.white_balance_modes, Vec::<WhiteBalanceMode>::new());
        assert!(opts.contrast.is_none());

        let settings = sony_imaging_settings(&table);
        assert_eq!(settings.exposure_mode, Some(ExposureMode::Auto));
        assert_eq!(settings.exposure_time_us, Some(10_000.0));
        assert_eq!(settings.focus_mode, Some(FocusMode::Auto));
        assert_eq!(settings.white_balance_mode, Some(WhiteBalanceMode::Auto));
        assert_eq!(settings.contrast, Some(50.0));

        assert_eq!(
            sony_imaging_writes(
                &writable_caps,
                &table,
                &ImagingSettings {
                    exposure_mode: Some(ExposureMode::Manual),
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
                &table,
                &ImagingSettings {
                    contrast: Some(75.0),
                    ..ImagingSettings::default()
                }
            ),
            Err(ImagingError::UnsupportedSetting { field: "contrast" })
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
                exposure_mode: Some(ExposureMode::Manual),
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
                (DevicePropCode::EXPOSURE_PROGRAM_MODE, Value::UInt16(1)),
                (DevicePropCode::EXPOSURE_TIME, Value::UInt32(200)),
                (DevicePropCode::FOCUS_MODE, Value::UInt16(2)),
                (DevicePropCode::WHITE_BALANCE, Value::UInt16(3)),
                (DevicePropCode::CONTRAST, Value::UInt8(20)),
            ]
        );
    }

    #[test]
    fn auto_exposure_skips_exposure_time_write_after_validating_range() {
        let writable_caps = caps(true);
        let t = enum_and_range_table();
        let writes = sony_imaging_writes(
            &writable_caps,
            &t,
            &ImagingSettings {
                exposure_mode: Some(ExposureMode::Auto),
                exposure_time_us: Some(15_000.0),
                ..ImagingSettings::default()
            },
        )
        .unwrap();
        assert_eq!(
            writes,
            vec![(DevicePropCode::EXPOSURE_PROGRAM_MODE, Value::UInt16(2))]
        );
        assert_eq!(
            sony_imaging_writes(
                &writable_caps,
                &t,
                &ImagingSettings {
                    exposure_mode: Some(ExposureMode::Auto),
                    exposure_time_us: Some(50_000.0),
                    ..ImagingSettings::default()
                },
            ),
            Err(ImagingError::OutOfRange {
                field: "exposure_time_us",
                value: 50_000.0,
                min: 1_000.0,
                max: 20_000.0,
            })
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
        assert!(bounds_spec(&degenerate_range).is_none());

        let range_fallback_max = prop_entry(
            DevicePropCode::FOCUS_MODE,
            true,
            true,
            Value::UInt16(1),
            SonyForm::Range {
                minimum: Value::UInt16(1),
                maximum: Value::UInt16(5),
                step: Value::UInt16(1),
            },
        );
        assert_eq!(
            encode_binary_mode(&range_fallback_max, false, 1, 99),
            Some(Value::UInt16(5))
        );
        let form_none_mode = prop_entry(
            DevicePropCode::FOCUS_MODE,
            true,
            true,
            Value::UInt16(1),
            SonyForm::None,
        );
        assert_eq!(
            encode_binary_mode(&form_none_mode, true, 1, 2),
            Some(Value::UInt16(1))
        );
    }

    #[test]
    fn exposure_options_and_writes_respect_intersected_forms() {
        let caps = caps(true);
        for (form, low, high, request, expected) in [
            (
                SonyForm::Range {
                    minimum: Value::UInt32(5),
                    maximum: Value::UInt32(100_005),
                    step: Value::UInt32(10),
                },
                500.0,
                9_999_500.0,
                9_999_000.0,
                99_995,
            ),
            (
                SonyForm::Enumeration {
                    settable: vec![
                        Value::UInt32(0),
                        Value::UInt32(50),
                        Value::UInt32(90_000),
                        Value::UInt32(100_001),
                    ],
                    reported: vec![],
                },
                5_000.0,
                9_000_000.0,
                8_000_000.0,
                90_000,
            ),
        ] {
            let mut table = PropertyTable::new();
            table.merge(vec![prop_entry(
                DevicePropCode::EXPOSURE_TIME,
                true,
                true,
                Value::UInt32(50),
                form,
            )]);
            let options = sony_imaging_options(&caps, &table).unwrap();
            assert_eq!(
                options.exposure_time_us,
                Some(FloatRange {
                    min: low,
                    max: high
                })
            );
            let writes = sony_imaging_writes(
                &caps,
                &table,
                &ImagingSettings {
                    exposure_time_us: Some(request),
                    ..ImagingSettings::default()
                },
            )
            .unwrap();
            assert_eq!(
                writes,
                vec![(DevicePropCode::EXPOSURE_TIME, Value::UInt32(expected))]
            );
            assert!(
                sony_imaging_writes(
                    &caps,
                    &table,
                    &ImagingSettings {
                        exposure_time_us: Some(high + 100.0),
                        ..ImagingSettings::default()
                    }
                )
                .is_err()
            );
        }
    }

    #[test]
    fn exposure_targets_intersect_camera_and_onvif_limits() {
        let outside = BoundsSpec::Range {
            min: 100_001,
            max: 200_000,
            step: 1,
        };
        assert!(ExposureSpec::from_bounds(&outside).is_none());
        let stepped = BoundsSpec::Range {
            min: -5,
            max: 200_000,
            step: 10,
        };
        let stepped_spec = ExposureSpec::from_bounds(&stepped).unwrap();
        assert_eq!(stepped_spec.snap(1), 5);
        assert_eq!(stepped_spec.snap(100_000), 99_995);
        let values = [Value::UInt32(0), Value::UInt32(50), Value::UInt32(100_001)];
        let choices = BoundsSpec::Enum {
            min: 0,
            max: 100_001,
            values: &values,
        };
        assert_eq!(
            ExposureSpec::from_bounds(&choices).unwrap().snap(100_000),
            50
        );
        let empty = BoundsSpec::Enum {
            min: 0,
            max: 0,
            values: &values[..1],
        };
        assert!(ExposureSpec::from_bounds(&empty).is_none());
        let zero_step = BoundsSpec::Range {
            min: 1,
            max: 500,
            step: 0,
        };
        assert_eq!(
            ExposureSpec::from_bounds(&zero_step).unwrap().snap(250),
            250
        );
        let step_misses_window = BoundsSpec::Range {
            min: 0,
            max: 10,
            step: 20,
        };
        assert!(ExposureSpec::from_bounds(&step_misses_window).is_none());
    }

    #[test]
    fn covers_non_integer_bounds_and_binary_encodings() {
        let writable_caps = caps(true);

        let non_int_min = prop_entry(
            DevicePropCode::FOCUS_MODE,
            true,
            true,
            Value::UInt16(1),
            SonyForm::Range {
                minimum: Value::String("bad".into()),
                maximum: Value::UInt16(5),
                step: Value::UInt16(1),
            },
        );
        assert!(bounds_spec(&non_int_min).is_none());
        assert!(encode_binary_mode(&non_int_min, true, 1, 2).is_none());
        assert_eq!(
            binary_mode_options(&writable_caps, &non_int_min, 1, 1, 2),
            Vec::<i32>::new()
        );

        let non_int_max = prop_entry(
            DevicePropCode::FOCUS_MODE,
            true,
            true,
            Value::UInt16(1),
            SonyForm::Range {
                minimum: Value::UInt16(1),
                maximum: Value::String("bad".into()),
                step: Value::UInt16(1),
            },
        );
        assert!(bounds_spec(&non_int_max).is_none());
        assert!(encode_binary_mode(&non_int_max, true, 1, 2).is_none());
        assert_eq!(
            binary_mode_options(&writable_caps, &non_int_max, 1, 1, 2),
            Vec::<i32>::new()
        );

        let only_secondary_enum = prop_entry(
            DevicePropCode::EXPOSURE_PROGRAM_MODE,
            true,
            true,
            Value::UInt16(2),
            SonyForm::Enumeration {
                settable: vec![Value::UInt16(2)],
                reported: vec![],
            },
        );
        assert!(encode_binary_mode(&only_secondary_enum, true, 1, 2).is_none());

        let only_primary_enum = prop_entry(
            DevicePropCode::EXPOSURE_PROGRAM_MODE,
            true,
            true,
            Value::UInt16(1),
            SonyForm::Enumeration {
                settable: vec![Value::UInt16(1)],
                reported: vec![],
            },
        );
        assert!(encode_binary_mode(&only_primary_enum, false, 1, 2).is_none());

        let finds_default_later = prop_entry(
            DevicePropCode::WHITE_BALANCE,
            true,
            true,
            Value::UInt16(2),
            SonyForm::Enumeration {
                settable: vec![Value::UInt16(2), Value::UInt16(9), Value::UInt16(1)],
                reported: vec![],
            },
        );
        assert_eq!(
            encode_binary_mode(&finds_default_later, false, 2, 1),
            Some(Value::UInt16(1))
        );

        let picks_first_when_default_absent = prop_entry(
            DevicePropCode::WHITE_BALANCE,
            true,
            true,
            Value::UInt16(2),
            SonyForm::Enumeration {
                settable: vec![Value::UInt16(2), Value::UInt16(9), Value::UInt16(10)],
                reported: vec![],
            },
        );
        assert_eq!(
            encode_binary_mode(&picks_first_when_default_absent, false, 2, 1),
            Some(Value::UInt16(9))
        );
    }

    #[test]
    fn covers_contrast_edge_bounds_and_missing_write_targets() {
        let writable_caps = caps(true);

        let non_int_contrast = prop_entry(
            DevicePropCode::CONTRAST,
            true,
            true,
            Value::String("bad".into()),
            SonyForm::Range {
                minimum: Value::Int8(-3),
                maximum: Value::Int8(3),
                step: Value::Int8(1),
            },
        );
        assert!(contrast_spec(&writable_caps, &non_int_contrast).is_none());
        let mut non_int_contrast_table = PropertyTable::new();
        non_int_contrast_table.merge(vec![non_int_contrast]);
        assert_eq!(
            sony_imaging_settings(&non_int_contrast_table).contrast,
            None
        );

        let empty_enum_contrast = prop_entry(
            DevicePropCode::CONTRAST,
            true,
            true,
            Value::Int8(0),
            SonyForm::Enumeration {
                settable: vec![],
                reported: vec![],
            },
        );
        assert!(contrast_spec(&writable_caps, &empty_enum_contrast).is_none());

        let only_secondary_enum = prop_entry(
            DevicePropCode::EXPOSURE_PROGRAM_MODE,
            true,
            true,
            Value::UInt16(2),
            SonyForm::Enumeration {
                settable: vec![Value::UInt16(2)],
                reported: vec![],
            },
        );
        let mut partial_table = PropertyTable::new();
        partial_table.merge(vec![only_secondary_enum]);
        assert_eq!(
            sony_imaging_writes(
                &writable_caps,
                &partial_table,
                &ImagingSettings {
                    exposure_mode: Some(ExposureMode::Manual),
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
                &partial_table,
                &ImagingSettings {
                    focus_mode: Some(FocusMode::Manual),
                    ..ImagingSettings::default()
                }
            ),
            Err(ImagingError::UnsupportedSetting {
                field: "focus_mode"
            })
        );
        assert_eq!(
            sony_imaging_writes(
                &writable_caps,
                &partial_table,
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
    fn rejects_exposure_bounds_outside_onvif_window_via_options_and_writes() {
        let writable_caps = caps(true);
        let mut table = PropertyTable::new();
        table.merge(vec![prop_entry(
            DevicePropCode::EXPOSURE_TIME,
            true,
            true,
            Value::UInt32(0),
            SonyForm::Enumeration {
                settable: vec![Value::UInt32(0)],
                reported: vec![],
            },
        )]);
        assert_eq!(
            sony_imaging_options(&writable_caps, &table)
                .unwrap()
                .exposure_time_us,
            None
        );
        assert_eq!(
            sony_imaging_writes(
                &writable_caps,
                &table,
                &ImagingSettings {
                    exposure_time_us: Some(1_000.0),
                    ..ImagingSettings::default()
                }
            ),
            Err(ImagingError::UnsupportedSetting {
                field: "exposure_time_us"
            })
        );
    }

    #[test]
    fn v300_disabled_properties_are_omitted_while_display_only_remains_readable() {
        let writable_caps = caps(true);
        let mut disabled_table = PropertyTable::new();
        disabled_table.merge(vec![
            prop_entry(
                DevicePropCode::EXPOSURE_PROGRAM_MODE,
                true,
                false,
                Value::UInt16(1),
                SonyForm::Enumeration {
                    settable: vec![Value::UInt16(1), Value::UInt16(2)],
                    reported: vec![],
                },
            ),
            prop_entry(
                DevicePropCode::EXPOSURE_TIME,
                true,
                false,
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
                false,
                Value::UInt16(1),
                SonyForm::Enumeration {
                    settable: vec![Value::UInt16(1), Value::UInt16(2)],
                    reported: vec![],
                },
            ),
            prop_entry(
                DevicePropCode::WHITE_BALANCE,
                true,
                false,
                Value::UInt16(2),
                SonyForm::Enumeration {
                    settable: vec![Value::UInt16(2), Value::UInt16(4)],
                    reported: vec![],
                },
            ),
            prop_entry(
                DevicePropCode::CONTRAST,
                true,
                false,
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
                false,
                Value::UInt16(1),
                SonyForm::None,
            ),
        ]);
        assert!(sony_imaging_options(&writable_caps, &disabled_table).is_none());
        assert_eq!(
            sony_imaging_settings(&disabled_table),
            ImagingSettings::default()
        );
        assert_eq!(
            sony_imaging_status(&disabled_table).focus_move_status,
            FocusMoveStatus::Unknown
        );

        let mut display_only_focus = PropertyTable::new();
        display_only_focus.merge(vec![SonyProperty {
            code: sony_prop::FOCUS_INDICATION,
            get_set: 0,
            enabled: 2,
            factory_default: Value::UInt16(2),
            current: Value::UInt16(1),
            form: SonyForm::None,
        }]);
        assert_eq!(
            sony_imaging_status(&display_only_focus).focus_move_status,
            FocusMoveStatus::Moving
        );
    }

    #[test]
    fn binary_enum_single_choices_and_equal_contrast_bounds() {
        let writable_caps = caps(true);

        let only_primary = prop_entry(
            DevicePropCode::EXPOSURE_PROGRAM_MODE,
            true,
            true,
            Value::UInt16(1),
            SonyForm::Enumeration {
                settable: vec![Value::UInt16(1)],
                reported: vec![],
            },
        );
        let only_secondary = prop_entry(
            DevicePropCode::EXPOSURE_PROGRAM_MODE,
            true,
            true,
            Value::UInt16(2),
            SonyForm::Enumeration {
                settable: vec![Value::UInt16(2)],
                reported: vec![],
            },
        );
        let mut primary_table = PropertyTable::new();
        primary_table.merge(vec![only_primary]);
        assert_eq!(
            sony_imaging_options(&writable_caps, &primary_table)
                .unwrap()
                .exposure_modes,
            vec![ExposureMode::Manual]
        );
        let mut secondary_table = PropertyTable::new();
        secondary_table.merge(vec![only_secondary]);
        assert_eq!(
            sony_imaging_options(&writable_caps, &secondary_table)
                .unwrap()
                .exposure_modes,
            vec![ExposureMode::Auto]
        );

        let mut equal_contrast = PropertyTable::new();
        equal_contrast.merge(vec![prop_entry(
            DevicePropCode::CONTRAST,
            true,
            true,
            Value::Int8(0),
            SonyForm::Range {
                minimum: Value::Int8(0),
                maximum: Value::Int8(0),
                step: Value::Int8(1),
            },
        )]);
        assert!(sony_imaging_options(&writable_caps, &equal_contrast).is_none());
        assert_eq!(sony_imaging_settings(&equal_contrast).contrast, None);
    }

    #[test]
    fn rejects_non_integer_exposure_and_single_or_non_primary_ranges() {
        let writable_caps = caps(true);

        let mut string_exp = PropertyTable::new();
        string_exp.merge(vec![prop_entry(
            DevicePropCode::EXPOSURE_TIME,
            true,
            true,
            Value::String("bad".into()),
            SonyForm::None,
        )]);
        assert!(sony_imaging_options(&writable_caps, &string_exp).is_none());
        assert_eq!(
            exposure_time_range(
                &writable_caps,
                string_exp.get(DevicePropCode::EXPOSURE_TIME).unwrap(),
            ),
            None
        );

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
