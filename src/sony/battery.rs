//! Battery level, power source, and USB power delivery telemetry.
//!
//! `0xD20E` (and `0xD205` for dual/grip total) is a level indicator whose values also say where
//! power comes from (`0x0B..=0x10` are the USB-powered variants, with `0x10` indicating pure
//! USB bus power); `0xD218` (and `0xD204` total) is the remaining percentage. `V300` bodies may
//! also expose `0xD150` (`USB Power Supply`), `0xD03A` (`Power Source`), and `0xE0AF` (`Camera
//! Power Status`). Right after connecting, property values can read as zero for a few seconds, so
//! read battery and power telemetry after
//! [`SonyCamera::wait_live_view_ready`](super::SonyCamera::wait_live_view_ready) or a later
//! refresh.
//!
//! References:
//! - `watsonmw/alphawire` `src/aw/aw-control.c`, `sProp_BatteryLevel`, `0xD150`, `0xD03A`, `0xE0AF`
//! - Sony Camera Remote SDK reference (`CrDeviceProperty_USBPowerSupply`, `CrDeviceProperty_BatteryLevel`)

use super::prop;
use super::property::{PropertyAccess, PropertyTable, SonyProperty};
use super::quirks::Quirks;
use crate::ptp::DevicePropCode;

/// Where the camera draws power from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerSource {
    /// The battery.
    Battery,
    /// USB bus power.
    Usb,
    /// The camera reports no battery.
    NoBattery,
    /// The indicator is missing or not a documented value.
    Unknown,
}

/// A battery reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Battery {
    /// Remaining charge, `0..=100`, when the camera reports one.
    pub percent: Option<u8>,
    /// Raw level indicator, when the camera reports one.
    pub indicator: Option<u8>,
    /// Where power comes from.
    pub source: PowerSource,
}

fn enabled_prop(table: &PropertyTable, code: DevicePropCode) -> Option<&SonyProperty> {
    table.get(code).filter(|prop| prop.is_enabled())
}

fn enabled_u8(table: &PropertyTable, code: DevicePropCode) -> Option<u8> {
    enabled_prop(table, code)
        .and_then(SonyProperty::integer)
        .and_then(|raw| u8::try_from(raw).ok())
}

fn read_indicator(table: &PropertyTable, code: DevicePropCode) -> Option<u8> {
    enabled_prop(table, code)
        .and_then(SonyProperty::integer)
        .map(|raw| u8::try_from(raw).unwrap_or(u8::MAX))
}

fn read_percent(table: &PropertyTable, code: DevicePropCode) -> Option<u8> {
    enabled_u8(table, code).map(|raw| raw.min(100))
}

impl Battery {
    /// Construct a [`Battery`] reading with an optional percentage and power source; the raw
    /// Sony `indicator` defaults to `None`.
    #[must_use]
    pub fn new(percent: Option<u8>, source: PowerSource) -> Self {
        Self {
            percent,
            indicator: None,
            source,
        }
    }

    /// Reads the battery from the property table, or `None` when the camera reports no active
    /// battery property.
    #[must_use]
    pub fn read(table: &PropertyTable) -> Option<Self> {
        let indicator = read_indicator(table, prop::BATTERY_LEVEL_INDICATOR)
            .or_else(|| read_indicator(table, prop::TOTAL_BATTERY_LEVEL_INDICATOR));
        let percent = read_percent(table, prop::BATTERY_REMAINING)
            .or_else(|| read_percent(table, prop::TOTAL_BATTERY_REMAINING));
        if indicator.is_none() && percent.is_none() {
            return None;
        }
        let source = match indicator {
            Some(0x03..=0x0A) => PowerSource::Battery,
            Some(0x0B..=0x10) => PowerSource::Usb,
            Some(0xFF) => PowerSource::NoBattery,
            _ => PowerSource::Unknown,
        };
        Some(Self {
            percent,
            indicator,
            source,
        })
    }
}

/// USB power delivery and external power state detected from Sony properties and [`Quirks`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct UsbPowerStatus {
    /// Whether the body model supports USB Power Delivery (USB-PD) over USB-C
    /// (`ILCE-7M4`, `ILCE-6700`, `ILME-FX30`).
    pub usb_pd_capable: bool,
    /// Whether the body currently reports running on USB power (`0xD20E`/`0xD205` in `0x0B..=0x10`).
    pub usb_power_active: bool,
    /// Whether the indicator specifically reports pure USB bus power without battery bar level
    /// (`0xD20E`/`0xD205` == `0x10`).
    pub bus_power_only: bool,
    /// Raw `USB_POWER_SUPPLY` (`0xD150`) scalar value when exposed and enabled by the camera.
    pub usb_power_supply: Option<u8>,
    /// Access mode (`enabled` byte) reported on `USB_POWER_SUPPLY` (`0xD150`), or `None` when
    /// the property is absent from the table.
    pub usb_power_supply_access: Option<PropertyAccess>,
    /// Raw `POWER_SOURCE` (`0xD03A`) scalar value when exposed and enabled (Cinema/FX bodies).
    pub power_source: Option<u8>,
    /// Raw `CAMERA_POWER_STATUS` (`0xE0AF`) scalar value when exposed and enabled.
    pub camera_power_status: Option<u8>,
}

impl UsbPowerStatus {
    /// Reads USB power delivery capability and live power properties from `table` and `quirks`.
    #[must_use]
    pub fn read(table: &PropertyTable, quirks: Quirks) -> Self {
        let battery = Battery::read(table);
        let usb_power_active = battery
            .as_ref()
            .is_some_and(|reading| reading.source == PowerSource::Usb);
        let bus_power_only = battery
            .as_ref()
            .is_some_and(|reading| reading.indicator == Some(0x10));
        let usb_power_supply = enabled_u8(table, prop::USB_POWER_SUPPLY);
        let usb_power_supply_access = table.get(prop::USB_POWER_SUPPLY).map(SonyProperty::access);
        Self {
            usb_pd_capable: quirks.usb_pd_capable,
            usb_power_active,
            bus_power_only,
            usb_power_supply,
            usb_power_supply_access,
            power_source: enabled_u8(table, prop::POWER_SOURCE),
            camera_power_status: enabled_u8(table, prop::CAMERA_POWER_STATUS),
        }
    }

    /// Whether both the model supports USB-PD and the camera currently reports USB power active.
    #[must_use]
    pub const fn is_usb_pd_active(&self) -> bool {
        self.usb_pd_capable && self.usb_power_active
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ptp::{DevicePropCode, Value};
    use crate::sony::property::{SonyForm, SonyProperty};

    fn table(entries: &[(DevicePropCode, Value)]) -> PropertyTable {
        let mut table = PropertyTable::new();
        table.merge(
            entries
                .iter()
                .map(|(code, value)| SonyProperty {
                    code: *code,
                    get_set: 0,
                    enabled: 1,
                    factory_default: value.clone(),
                    current: value.clone(),
                    form: SonyForm::None,
                })
                .collect(),
        );
        table
    }

    #[test]
    fn absent_properties_mean_no_reading() {
        assert_eq!(Battery::read(&PropertyTable::new()), None);
    }

    #[test]
    fn classifies_power_sources() {
        let cases = [
            (0x05, PowerSource::Battery),
            (0x0E, PowerSource::Usb),
            (0x10, PowerSource::Usb),
            (0xFF, PowerSource::NoBattery),
            (0x00, PowerSource::Unknown),
            (0x01, PowerSource::Unknown),
        ];
        for (raw, source) in cases {
            let t = table(&[(prop::BATTERY_LEVEL_INDICATOR, Value::UInt8(raw))]);
            let battery = Battery::read(&t).unwrap();
            assert_eq!(battery.source, source, "indicator {raw:#x}");
            assert_eq!(battery.indicator, Some(raw));
            assert_eq!(battery.percent, None);
        }
    }

    #[test]
    fn percent_is_clamped_and_unknown_is_none() {
        let t = table(&[(prop::BATTERY_REMAINING, Value::Int8(87))]);
        let battery = Battery::read(&t).unwrap();
        assert_eq!(battery.percent, Some(87));
        assert_eq!(battery.source, PowerSource::Unknown);
        assert_eq!(battery.indicator, None);
        let t = table(&[(prop::BATTERY_REMAINING, Value::Int8(-1))]);
        assert_eq!(Battery::read(&t), None);
        let t = table(&[
            (prop::BATTERY_REMAINING, Value::Int8(-1)),
            (prop::BATTERY_LEVEL_INDICATOR, Value::UInt8(5)),
        ]);
        assert_eq!(Battery::read(&t).unwrap().percent, None);
        let t = table(&[(prop::BATTERY_REMAINING, Value::Int16(150))]);
        assert_eq!(Battery::read(&t).unwrap().percent, Some(100));
        let t = table(&[(prop::BATTERY_LEVEL_INDICATOR, Value::Int32(-5))]);
        assert_eq!(Battery::read(&t).unwrap().indicator, Some(u8::MAX));
    }

    fn table_with_access(entries: &[(DevicePropCode, u8, u8, Value)]) -> PropertyTable {
        let mut table = PropertyTable::new();
        table.merge(
            entries
                .iter()
                .map(|(code, get_set, enabled, value)| SonyProperty {
                    code: *code,
                    get_set: *get_set,
                    enabled: *enabled,
                    factory_default: value.clone(),
                    current: value.clone(),
                    form: SonyForm::None,
                })
                .collect(),
        );
        table
    }

    #[test]
    fn total_battery_fallback_and_disabled_properties() {
        // Total battery properties act as fallback when primary properties are absent or -1.
        let t = table(&[
            (prop::BATTERY_REMAINING, Value::Int8(-1)),
            (prop::TOTAL_BATTERY_REMAINING, Value::UInt16(64)),
            (prop::TOTAL_BATTERY_LEVEL_INDICATOR, Value::UInt8(0x10)),
        ]);
        let battery = Battery::read(&t).unwrap();
        assert_eq!(battery.percent, Some(64));
        assert_eq!(battery.indicator, Some(0x10));
        assert_eq!(battery.source, PowerSource::Usb);

        // Untaken 0xFFFF total remaining is ignored.
        let untaken = table(&[(prop::TOTAL_BATTERY_REMAINING, Value::UInt16(0xFFFF))]);
        assert_eq!(Battery::read(&untaken), None);

        // Disabled properties (enabled = 0) are ignored.
        let disabled = table_with_access(&[
            (prop::BATTERY_LEVEL_INDICATOR, 0, 0, Value::UInt8(0x10)),
            (prop::BATTERY_REMAINING, 0, 0, Value::Int8(80)),
        ]);
        assert_eq!(Battery::read(&disabled), None);
    }

    #[test]
    fn usb_power_status_reads_v300_properties_and_pd_quirks() {
        let pd_quirks = Quirks::for_model("ILCE-7M4");
        let non_pd_quirks = Quirks::for_model("ZV-E10");

        let pd_table = table_with_access(&[
            (prop::BATTERY_LEVEL_INDICATOR, 0, 1, Value::UInt8(0x10)),
            (prop::USB_POWER_SUPPLY, 1, 1, Value::UInt8(2)),
            (prop::POWER_SOURCE, 0, 2, Value::UInt8(1)),
            (prop::CAMERA_POWER_STATUS, 0, 2, Value::UInt8(3)),
        ]);
        let pd = UsbPowerStatus::read(&pd_table, pd_quirks);
        assert!(pd.usb_pd_capable);
        assert!(pd.usb_power_active);
        assert!(pd.bus_power_only);
        assert!(pd.is_usb_pd_active());
        assert_eq!(pd.usb_power_supply, Some(2));
        assert_eq!(pd.usb_power_supply_access, Some(PropertyAccess::ReadWrite));
        assert_eq!(pd.power_source, Some(1));
        assert_eq!(pd.camera_power_status, Some(3));

        let non_pd = UsbPowerStatus::read(&pd_table, non_pd_quirks);
        assert!(!non_pd.usb_pd_capable);
        assert!(non_pd.usb_power_active);
        assert!(!non_pd.is_usb_pd_active());

        // Display-only (enabled = 2) USB_POWER_SUPPLY is readable but not writable.
        let ro_table = table_with_access(&[
            (prop::BATTERY_LEVEL_INDICATOR, 0, 1, Value::UInt8(0x06)),
            (prop::USB_POWER_SUPPLY, 1, 2, Value::UInt8(1)),
        ]);
        let ro = UsbPowerStatus::read(&ro_table, pd_quirks);
        assert!(ro.usb_pd_capable);
        assert!(!ro.usb_power_active);
        assert!(!ro.bus_power_only);
        assert!(!ro.is_usb_pd_active());
        assert_eq!(ro.usb_power_supply, Some(1));
        assert_eq!(
            ro.usb_power_supply_access,
            Some(PropertyAccess::DisplayOnly)
        );
        assert_eq!(ro.power_source, None);
        assert_eq!(ro.camera_power_status, None);

        // Disabled (enabled = 0) USB_POWER_SUPPLY omits the scalar while reporting Disabled.
        let disabled_table = table_with_access(&[
            (prop::BATTERY_LEVEL_INDICATOR, 0, 1, Value::UInt8(0x06)),
            (prop::USB_POWER_SUPPLY, 1, 0, Value::UInt8(1)),
        ]);
        let disabled = UsbPowerStatus::read(&disabled_table, pd_quirks);
        assert_eq!(disabled.usb_power_supply, None);
        assert_eq!(
            disabled.usb_power_supply_access,
            Some(PropertyAccess::Disabled)
        );

        let empty = UsbPowerStatus::read(&PropertyTable::new(), Quirks::default());
        assert!(!empty.usb_pd_capable);
        assert!(!empty.usb_power_active);
        assert!(!empty.bus_power_only);
        assert_eq!(empty.usb_power_supply, None);
        assert_eq!(empty.usb_power_supply_access, None);
    }

    #[test]
    fn battery_new_sets_percent_and_source_without_indicator() {
        let reading = Battery::new(Some(75), PowerSource::Battery);
        assert_eq!(reading.percent, Some(75));
        assert_eq!(reading.indicator, None);
        assert_eq!(reading.source, PowerSource::Battery);
    }
}
