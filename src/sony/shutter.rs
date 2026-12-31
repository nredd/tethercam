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
//! active, and `None` when `SHUTTER_TYPE` is `Auto` without a settled `SILENT_MODE`, or when
//! conflicting, disabled, or unknown.
//!
//! References:
//! - `libgphoto2` `camlibs/ptp2/config.c` (`sony_silent_mode`, `sony_shutter_type`)
//! - `watsonmw/alphawire` `src/aw/aw-control.c` (`DPC_SILENT_MODE`, `DPC_SHUTTER_TYPE`)
//! - Sony Camera Remote SDK reference (`CrDeviceProperty_SilentMode`, `CrDeviceProperty_ShutterType`)

use super::prop;
use super::property::PropertyTable;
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
#[non_exhaustive]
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
    /// Write `value` to `code` next.
    Write { code: DevicePropCode, value: Value },
    /// Present in table, but read-only / disabled.
    NotWritable(DevicePropCode),
    /// Writable, but `settable` enumeration forbids the target value.
    ValueNotAllowed(DevicePropCode),
    /// Neither property is present in the table.
    NotExposed,
}

pub(crate) fn plan_silent_write(table: &PropertyTable, enable: bool) -> SilentWritePlan {
    let candidates = [
        (
            prop::SILENT_MODE,
            if enable {
                SilentMode::On.to_raw()
            } else {
                SilentMode::Off.to_raw()
            },
        ),
        (
            prop::SHUTTER_TYPE,
            if enable {
                ShutterType::Electronic.to_raw()
            } else {
                ShutterType::Mechanical.to_raw()
            },
        ),
    ];
    let mut first_write = None;
    let mut blocking_read_only = None;
    let mut blocking_disallowed = None;
    let mut deferred_read_only = None;
    let mut deferred_disallowed = None;
    let mut first_disabled = None;
    for (code, target) in candidates {
        let Some(prop) = table.get(code) else {
            continue;
        };
        if !prop.is_enabled() {
            first_disabled.get_or_insert(code);
            continue;
        }
        if prop.integer() == Some(i128::from(target)) {
            continue;
        }
        let value = Value::UInt8(target);
        let non_conflicting_auto = code == prop::SHUTTER_TYPE
            && prop.integer() == Some(i128::from(ShutterType::Auto.to_raw()));
        if !prop.is_currently_writable() {
            if non_conflicting_auto {
                deferred_read_only.get_or_insert(code);
            } else {
                blocking_read_only.get_or_insert(code);
            }
        } else if prop.allows_set(&value) {
            first_write.get_or_insert((code, value));
        } else if non_conflicting_auto {
            deferred_disallowed.get_or_insert(code);
        } else {
            blocking_disallowed.get_or_insert(code);
        }
    }
    if first_write.is_none()
        && SilentShooting::read(table).is_some_and(|state| state.is_silent() == Some(enable))
    {
        SilentWritePlan::AlreadySet
    } else if let Some(code) = blocking_read_only {
        SilentWritePlan::NotWritable(code)
    } else if let Some(code) = blocking_disallowed {
        SilentWritePlan::ValueNotAllowed(code)
    } else if let Some((code, value)) = first_write {
        SilentWritePlan::Write { code, value }
    } else if let Some(code) = deferred_read_only.or(first_disabled) {
        SilentWritePlan::NotWritable(code)
    } else if let Some(code) = deferred_disallowed {
        SilentWritePlan::ValueNotAllowed(code)
    } else {
        SilentWritePlan::NotExposed
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::{prop, *};
    use crate::sony::property::{SonyForm, SonyProperty};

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

    fn u8_prop(code: DevicePropCode, get_set: u8, enabled: u8, raw: u8) -> SonyProperty {
        prop_entry(code, get_set, enabled, Value::UInt8(raw), SonyForm::None)
    }

    fn table_with(entries: Vec<SonyProperty>) -> PropertyTable {
        let mut table = PropertyTable::new();
        table.merge(entries);
        table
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
    fn write_planner_covers_idempotent_dual_and_conflicting_refusals() {
        assert!(matches!(
            plan_silent_write(&PropertyTable::new(), true),
            SilentWritePlan::NotExposed
        ));

        // Already silent (display-only Electronic shutter, e.g. FX30): safe idempotent Ok.
        let fx30 = table_with(vec![prop_entry(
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

        // A conflicting read-only SILENT_MODE prevents a partial write.
        let fallback = table_with(vec![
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
        // A writable shutter cannot override a conflicting read-only silent mode.
        assert!(matches!(
            plan_silent_write(&fallback, true),
            SilentWritePlan::NotWritable(prop::SILENT_MODE)
        ));

        // Dual writable properties (like A6700/A7 IV): disabling plans SILENT_MODE = 1 first,
        // while a table with SILENT_MODE already matching plans SHUTTER_TYPE = 2 next.
        let dual = table_with(vec![
            u8_prop(prop::SILENT_MODE, 1, 1, 2),
            u8_prop(prop::SHUTTER_TYPE, 1, 1, 3),
        ]);
        assert!(matches!(
            plan_silent_write(&dual, false),
            SilentWritePlan::Write {
                code: prop::SILENT_MODE,
                value: Value::UInt8(1),
            }
        ));
        let conflicted = table_with(vec![
            u8_prop(prop::SILENT_MODE, 1, 1, 1),
            u8_prop(prop::SHUTTER_TYPE, 1, 1, 3),
        ]);
        assert!(matches!(
            plan_silent_write(&conflicted, false),
            SilentWritePlan::Write {
                code: prop::SHUTTER_TYPE,
                value: Value::UInt8(2),
            }
        ));
    }

    #[test]
    fn write_planner_defers_disabled_and_auto_shutter_properties() {
        // Disabled (enabled == 0) property with stale target value is NotWritable, not NotExposed.
        let disabled_only = table_with(vec![u8_prop(prop::SILENT_MODE, 1, 0, 2)]);
        assert!(matches!(
            plan_silent_write(&disabled_only, true),
            SilentWritePlan::NotWritable(prop::SILENT_MODE)
        ));

        // Disabled SILENT_MODE is inactive and does not block writable SHUTTER_TYPE or AlreadySet.
        let disabled_with_writable = table_with(vec![
            u8_prop(prop::SILENT_MODE, 1, 0, 1),
            u8_prop(prop::SHUTTER_TYPE, 1, 1, 1),
        ]);
        assert!(matches!(
            plan_silent_write(&disabled_with_writable, true),
            SilentWritePlan::Write {
                code: prop::SHUTTER_TYPE,
                value: Value::UInt8(3),
            }
        ));
        let disabled_with_electronic = table_with(vec![
            u8_prop(prop::SILENT_MODE, 1, 0, 1),
            u8_prop(prop::SHUTTER_TYPE, 1, 2, 3),
        ]);
        assert!(matches!(
            plan_silent_write(&disabled_with_electronic, true),
            SilentWritePlan::AlreadySet
        ));

        // Confirmed silent state with display-only Auto shutter is AlreadySet, and toggling
        // writable SILENT_MODE is not blocked by non-conflicting Auto shutter.
        let on_with_ro_auto = table_with(vec![
            u8_prop(prop::SILENT_MODE, 1, 1, 2),
            u8_prop(prop::SHUTTER_TYPE, 1, 2, 1),
        ]);
        assert!(matches!(
            plan_silent_write(&on_with_ro_auto, true),
            SilentWritePlan::AlreadySet
        ));
        assert!(matches!(
            plan_silent_write(&on_with_ro_auto, false),
            SilentWritePlan::Write {
                code: prop::SILENT_MODE,
                value: Value::UInt8(1),
            }
        ));

        // Restricted Auto SHUTTER_TYPE alone returns NotWritable / ValueNotAllowed, but does not
        // block writable SILENT_MODE.
        let ro_auto_only = table_with(vec![u8_prop(prop::SHUTTER_TYPE, 1, 2, 1)]);
        assert!(matches!(
            plan_silent_write(&ro_auto_only, true),
            SilentWritePlan::NotWritable(prop::SHUTTER_TYPE)
        ));
        let mut restricted_auto = table_with(vec![prop_entry(
            prop::SHUTTER_TYPE,
            1,
            1,
            Value::UInt8(1),
            SonyForm::Enumeration {
                settable: vec![Value::UInt8(1)],
                reported: vec![Value::UInt8(1), Value::UInt8(2), Value::UInt8(3)],
            },
        )]);
        assert!(matches!(
            plan_silent_write(&restricted_auto, true),
            SilentWritePlan::ValueNotAllowed(prop::SHUTTER_TYPE)
        ));
        restricted_auto.merge(vec![u8_prop(prop::SILENT_MODE, 1, 1, 1)]);
        assert!(matches!(
            plan_silent_write(&restricted_auto, true),
            SilentWritePlan::Write {
                code: prop::SILENT_MODE,
                value: Value::UInt8(2),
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

        // An otherwise writable property must not be changed if the other disallows the target.
        let mut mixed = restricted;
        mixed.merge(vec![prop_entry(
            prop::SHUTTER_TYPE,
            1,
            1,
            Value::UInt8(1),
            SonyForm::None,
        )]);
        assert!(matches!(
            plan_silent_write(&mixed, true),
            SilentWritePlan::ValueNotAllowed(prop::SILENT_MODE)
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
