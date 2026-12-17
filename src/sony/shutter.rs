//! Silent shooting and shutter-type detection and safe control for Sony `V300` bodies.
//!
//! Sony exposes electronic / silent shutter state on `V300` bodies through two optional `UINT8`
//! properties:
//! - `0xD0DB` (`SILENT_MODE`): `1` Off, `2` On
//! - `0xD0DF` (`SHUTTER_TYPE`): `1` Auto, `2` Mechanical Shutter, `3` Electronic Shutter
//!
//! Either or both may be absent, disabled (`enabled == 0`), or display-only (`enabled == 2`)
//! depending on the body (for example `ILME-FX30` electronic shutter vs `ZV-E10` `SILENT_MODE`) and
//! current shooting mode. [`SilentShooting::is_silent`] returns `Some(true)` only when electronic
//! / silent shooting is unambiguously active, `Some(false)` when mechanical / non-silent mode is
//! active, and `None` when uncertain (`Auto`, conflicting, disabled, or unknown values).
//!
//! References:
//! - `libgphoto2` `camlibs/ptp2/config.c` (`sony_silent_mode`, `sony_shutter_type`)
//! - `watsonmw/alphawire` `src/aw/aw-control.c` (`DPC_SILENT_MODE`, `DPC_SHUTTER_TYPE`)
//! - Sony Camera Remote SDK reference (`CrDeviceProperty_SilentMode`, `CrDeviceProperty_ShutterType`)

use super::prop;
use super::property::{PropertyTable, SonyProperty};
use crate::ptp::{DevicePropCode, Value};

/// Sony `SILENT_MODE` (`0xD0DB`) state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SilentMode {
    /// `0x01`: silent shooting off.
    Off,
    /// `0x02`: silent shooting on (electronic shutter).
    On,
    /// Any undocumented wire value.
    Other(u8),
}

impl SilentMode {
    /// Decodes a raw `0xD0DB` byte. Total over all `u8` values.
    #[must_use]
    pub const fn from_raw(raw: u8) -> Self {
        match raw {
            1 => Self::Off,
            2 => Self::On,
            other => Self::Other(other),
        }
    }

    /// Raw wire byte for this state.
    #[must_use]
    pub const fn to_raw(self) -> u8 {
        match self {
            Self::Off => 1,
            Self::On => 2,
            Self::Other(other) => other,
        }
    }
}

/// Sony `SHUTTER_TYPE` (`0xD0DF`) state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutterType {
    /// `0x01`: camera selects mechanical or electronic shutter automatically.
    Auto,
    /// `0x02`: mechanical shutter.
    Mechanical,
    /// `0x03`: electronic shutter.
    Electronic,
    /// Any undocumented wire value.
    Other(u8),
}

impl ShutterType {
    /// Decodes a raw `0xD0DF` byte. Total over all `u8` values.
    #[must_use]
    pub const fn from_raw(raw: u8) -> Self {
        match raw {
            1 => Self::Auto,
            2 => Self::Mechanical,
            3 => Self::Electronic,
            other => Self::Other(other),
        }
    }

    /// Raw wire byte for this state.
    #[must_use]
    pub const fn to_raw(self) -> u8 {
        match self {
            Self::Auto => 1,
            Self::Mechanical => 2,
            Self::Electronic => 3,
            Self::Other(other) => other,
        }
    }
}

/// Safe silent-shooting state read from `SILENT_MODE` (`0xD0DB`) and `SHUTTER_TYPE` (`0xD0DF`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SilentShooting {
    /// Active `SILENT_MODE` (`0xD0DB`) when exposed and enabled (`enabled != 0`).
    pub silent_mode: Option<SilentMode>,
    /// Whether `SILENT_MODE` (`0xD0DB`) is currently writable (`get_set == 1 && enabled == 1`).
    pub silent_mode_writable: bool,
    /// Active `SHUTTER_TYPE` (`0xD0DF`) when exposed and enabled (`enabled != 0`).
    pub shutter_type: Option<ShutterType>,
    /// Whether `SHUTTER_TYPE` (`0xD0DF`) is currently writable (`get_set == 1 && enabled == 1`).
    pub shutter_type_writable: bool,
}

fn read_u8_prop(table: &PropertyTable, code: DevicePropCode) -> (Option<u8>, bool) {
    let Some(prop) = table.get(code) else {
        return (None, false);
    };
    let value = prop
        .is_enabled()
        .then(|| prop.integer().and_then(|raw| u8::try_from(raw).ok()))
        .flatten();
    (value, prop.is_currently_writable())
}

impl SilentShooting {
    /// Reads silent shooting state from `table`, or `None` when neither `0xD0DB` nor `0xD0DF` is
    /// advertised.
    #[must_use]
    pub fn read(table: &PropertyTable) -> Option<Self> {
        if !table.contains(prop::SILENT_MODE) && !table.contains(prop::SHUTTER_TYPE) {
            return None;
        }
        let (silent_raw, silent_mode_writable) = read_u8_prop(table, prop::SILENT_MODE);
        let (shutter_raw, shutter_type_writable) = read_u8_prop(table, prop::SHUTTER_TYPE);
        Some(Self {
            silent_mode: silent_raw.map(SilentMode::from_raw),
            silent_mode_writable,
            shutter_type: shutter_raw.map(ShutterType::from_raw),
            shutter_type_writable,
        })
    }

    /// Whether silent / electronic shutter is confirmed active (`Some(true)`), confirmed inactive
    /// (`Some(false)`), or unknown / ambiguous (`None`).
    #[must_use]
    pub const fn is_silent(&self) -> Option<bool> {
        match (self.silent_mode, self.shutter_type) {
            (Some(SilentMode::On), Some(ShutterType::Mechanical))
            | (Some(SilentMode::Off), Some(ShutterType::Electronic)) => None,
            (Some(SilentMode::On), _) | (_, Some(ShutterType::Electronic)) => Some(true),
            (Some(SilentMode::Off), _) | (_, Some(ShutterType::Mechanical)) => Some(false),
            _ => None,
        }
    }
}

/// Target `(code, value)` to write to switch silent shooting to `enable`, or the blocking property
/// if a write is not permitted right now.
pub(crate) enum SilentWritePlan {
    /// Already confirmed in the requested state; no write required.
    AlreadySet,
    /// Write `value` to `code`.
    Write { code: DevicePropCode, value: Value },
    /// Present in table, but read-only / disabled.
    NotWritable(DevicePropCode),
    /// Writable, but `settable` enumeration forbids the target value.
    ValueNotAllowed(DevicePropCode),
    /// Neither property is present in the table.
    NotExposed,
}

fn check_candidate(prop: &SonyProperty, target: u8) -> Result<Value, Option<DevicePropCode>> {
    let value = Value::UInt8(target);
    if !prop.is_currently_writable() {
        return Err(Some(prop.code));
    }
    if prop.allows_set(&value) {
        Ok(value)
    } else {
        Err(None)
    }
}

pub(crate) fn plan_silent_write(table: &PropertyTable, enable: bool) -> SilentWritePlan {
    if let Some(state) = SilentShooting::read(table)
        && state.is_silent() == Some(enable)
    {
        return SilentWritePlan::AlreadySet;
    }
    let candidates = [
        (prop::SILENT_MODE, if enable { 2 } else { 1 }),
        (prop::SHUTTER_TYPE, if enable { 3 } else { 2 }),
    ];
    let mut first_read_only = None;
    let mut first_disallowed = None;
    for (code, target) in candidates {
        let Some(prop) = table.get(code) else {
            continue;
        };
        match check_candidate(prop, target) {
            Ok(value) => return SilentWritePlan::Write { code, value },
            Err(Some(ro)) => {
                if first_read_only.is_none() {
                    first_read_only = Some(ro);
                }
            }
            Err(None) => {
                if first_disallowed.is_none() {
                    first_disallowed = Some(code);
                }
            }
        }
    }
    if let Some(code) = first_read_only {
        SilentWritePlan::NotWritable(code)
    } else if let Some(code) = first_disallowed {
        SilentWritePlan::ValueNotAllowed(code)
    } else {
        SilentWritePlan::NotExposed
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::{prop, *};
    use crate::sony::property::SonyForm;

    fn prop_entry(
        code: DevicePropCode, get_set: u8, enabled: u8, value: Value, form: SonyForm,
    ) -> SonyProperty {
        SonyProperty {
            code,
            get_set,
            enabled,
            factory_default: value.clone(),
            current: value,
            form,
        }
    }

    #[test]
    fn wire_conversions_round_trip() {
        for raw in 0..=u8::MAX {
            assert_eq!(SilentMode::from_raw(raw).to_raw(), raw);
            assert_eq!(ShutterType::from_raw(raw).to_raw(), raw);
        }
        assert_eq!(SilentMode::from_raw(1), SilentMode::Off);
        assert_eq!(SilentMode::from_raw(2), SilentMode::On);
        assert_eq!(SilentMode::from_raw(9), SilentMode::Other(9));
        assert_eq!(ShutterType::from_raw(1), ShutterType::Auto);
        assert_eq!(ShutterType::from_raw(2), ShutterType::Mechanical);
        assert_eq!(ShutterType::from_raw(3), ShutterType::Electronic);
        assert_eq!(ShutterType::from_raw(9), ShutterType::Other(9));
    }

    #[test]
    fn silent_shooting_truth_table_and_disabled_properties() {
        assert_eq!(SilentShooting::read(&PropertyTable::new()), None);

        let mut table = PropertyTable::new();
        table.merge(vec![prop_entry(
            prop::SILENT_MODE,
            1,
            0,
            Value::UInt8(2),
            SonyForm::None,
        )]);
        let disabled = SilentShooting::read(&table).unwrap();
        assert_eq!(disabled.silent_mode, None);
        assert!(!disabled.silent_mode_writable);
        assert_eq!(disabled.is_silent(), None);

        let cases = [
            (Some(SilentMode::On), None, Some(true)),
            (Some(SilentMode::Off), None, Some(false)),
            (None, Some(ShutterType::Electronic), Some(true)),
            (None, Some(ShutterType::Mechanical), Some(false)),
            (None, Some(ShutterType::Auto), None),
            (
                Some(SilentMode::Other(9)),
                Some(ShutterType::Other(8)),
                None,
            ),
            (Some(SilentMode::On), Some(ShutterType::Mechanical), None),
            (Some(SilentMode::Off), Some(ShutterType::Electronic), None),
        ];
        for (silent_mode, shutter_type, expected) in cases {
            let state = SilentShooting {
                silent_mode,
                silent_mode_writable: false,
                shutter_type,
                shutter_type_writable: false,
            };
            assert_eq!(state.is_silent(), expected, "{state:?}");
        }
    }

    #[test]
    fn write_planner_covers_idempotent_fallback_and_refusals() {
        assert!(matches!(
            plan_silent_write(&PropertyTable::new(), true),
            SilentWritePlan::NotExposed
        ));

        // Already silent (display-only Electronic shutter, e.g. FX30): safe idempotent Ok.
        let mut fx30 = PropertyTable::new();
        fx30.merge(vec![prop_entry(
            prop::SHUTTER_TYPE,
            1,
            2,
            Value::UInt8(3),
            SonyForm::Enumeration {
                settable: Vec::new(),
                reported: vec![Value::UInt8(3)],
            },
        )]);
        assert!(matches!(
            plan_silent_write(&fx30, true),
            SilentWritePlan::AlreadySet
        ));
        assert!(matches!(
            plan_silent_write(&fx30, false),
            SilentWritePlan::NotWritable(prop::SHUTTER_TYPE)
        ));

        // SILENT_MODE read-only, falls back to writable SHUTTER_TYPE when allowed.
        let mut fallback = PropertyTable::new();
        fallback.merge(vec![
            prop_entry(
                prop::SILENT_MODE,
                0,
                2,
                Value::UInt8(1),
                SonyForm::Enumeration {
                    settable: Vec::new(),
                    reported: vec![Value::UInt8(1), Value::UInt8(2)],
                },
            ),
            prop_entry(
                prop::SHUTTER_TYPE,
                1,
                1,
                Value::UInt8(1),
                SonyForm::Enumeration {
                    settable: vec![Value::UInt8(1), Value::UInt8(2), Value::UInt8(3)],
                    reported: vec![Value::UInt8(1), Value::UInt8(2), Value::UInt8(3)],
                },
            ),
        ]);
        // SILENT_MODE is Off (`Some(false)`) and SHUTTER_TYPE is Auto, so `is_silent` is `Some(false)`.
        // Enabling silent shooting falls back to SHUTTER_TYPE = 3.
        assert!(matches!(
            plan_silent_write(&fallback, true),
            SilentWritePlan::Write {
                code: prop::SHUTTER_TYPE,
                value: Value::UInt8(3),
            }
        ));
    }

    #[test]
    fn write_planner_rejects_unwritable_and_disallowed_values() {
        // Writable SILENT_MODE whose settable list omits 2 returns ValueNotAllowed.
        let mut restricted = PropertyTable::new();
        restricted.merge(vec![prop_entry(
            prop::SILENT_MODE,
            1,
            1,
            Value::UInt8(1),
            SonyForm::Enumeration {
                settable: vec![Value::UInt8(1)],
                reported: vec![Value::UInt8(1), Value::UInt8(2)],
            },
        )]);
        assert!(matches!(
            plan_silent_write(&restricted, true),
            SilentWritePlan::ValueNotAllowed(prop::SILENT_MODE)
        ));

        // Both SILENT_MODE and SHUTTER_TYPE read-only keeps the first NotWritable code.
        let mut both_ro = PropertyTable::new();
        both_ro.merge(vec![
            prop_entry(prop::SILENT_MODE, 0, 2, Value::UInt8(9), SonyForm::None),
            prop_entry(prop::SHUTTER_TYPE, 0, 2, Value::UInt8(1), SonyForm::None),
        ]);
        assert!(matches!(
            plan_silent_write(&both_ro, true),
            SilentWritePlan::NotWritable(prop::SILENT_MODE)
        ));

        // Both disallowed keeps the first ValueNotAllowed code.
        let mut both_disallowed = PropertyTable::new();
        both_disallowed.merge(vec![
            prop_entry(
                prop::SILENT_MODE,
                1,
                1,
                Value::UInt8(9),
                SonyForm::Enumeration {
                    settable: vec![Value::UInt8(1)],
                    reported: vec![Value::UInt8(1), Value::UInt8(2)],
                },
            ),
            prop_entry(
                prop::SHUTTER_TYPE,
                1,
                1,
                Value::UInt8(1),
                SonyForm::Enumeration {
                    settable: vec![Value::UInt8(1)],
                    reported: vec![Value::UInt8(1), Value::UInt8(3)],
                },
            ),
        ]);
        assert!(matches!(
            plan_silent_write(&both_disallowed, true),
            SilentWritePlan::ValueNotAllowed(prop::SILENT_MODE)
        ));
    }

    proptest! {
        #[test]
        fn raw_codes_never_panic(raw in any::<u8>()) {
            let _ = SilentMode::from_raw(raw).to_raw();
            let _ = ShutterType::from_raw(raw).to_raw();
        }
    }
}
