//! Portable V4L2/UVC control descriptors, clamping, and bounded step alignment.
//!
//! Defines driver-independent descriptor types and standard Linux V4L2 control IDs (`V4L2_CID_*`)
//! probed via `VIDIOC_QUERY_EXT_CTRL` with zero `ioctl` or higher-layer service dependencies.
//!
//! References:
//! - [Linux V4L2 Extended Controls API](https://docs.kernel.org/userspace-api/media/v4l/extended-controls.html)
//! - [USB Video Class (UVC) 1.5 specification](https://www.usb.org/document-library/video-class-v15-document-set)

use std::collections::BTreeMap;

/// Standard Linux V4L2 control IDs (`V4L2_CID_*`) probed for UVC PTZ and Imaging mapping.
pub(crate) mod ctrl_id {
    /// `V4L2_CID_BRIGHTNESS` (`0x0098_0900`).
    pub(crate) const BRIGHTNESS: u32 = 0x0098_0900;
    /// `V4L2_CID_CONTRAST` (`0x0098_0901`).
    pub(crate) const CONTRAST: u32 = 0x0098_0901;
    /// `V4L2_CID_AUTO_WHITE_BALANCE` (`0x0098_090c`).
    pub(crate) const AUTO_WHITE_BALANCE: u32 = 0x0098_090c;
    /// `V4L2_CID_POWER_LINE_FREQUENCY` (`0x0098_0918`).
    pub(crate) const POWER_LINE_FREQUENCY: u32 = 0x0098_0918;
    /// `V4L2_CID_BACKLIGHT_COMPENSATION` (`0x0098_091c`).
    pub(crate) const BACKLIGHT_COMPENSATION: u32 = 0x0098_091c;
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
pub(crate) const STANDARD_CONTROL_IDS: [u32; 12] = [
    ctrl_id::BRIGHTNESS,
    ctrl_id::CONTRAST,
    ctrl_id::AUTO_WHITE_BALANCE,
    ctrl_id::POWER_LINE_FREQUENCY,
    ctrl_id::BACKLIGHT_COMPENSATION,
    ctrl_id::EXPOSURE_AUTO,
    ctrl_id::EXPOSURE_ABSOLUTE,
    ctrl_id::PAN_ABSOLUTE,
    ctrl_id::TILT_ABSOLUTE,
    ctrl_id::FOCUS_ABSOLUTE,
    ctrl_id::FOCUS_AUTO,
    ctrl_id::ZOOM_ABSOLUTE,
];

/// Value representation kind of a supported V4L2 scalar or menu control.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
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
#[non_exhaustive]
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
    /// Construct a sanitized V4L2 control descriptor.
    #[must_use]
    pub const fn new(
        id: u32, kind: V4l2ControlKind, min: i32, max: i32, step: i32, default: i32,
        read_only: bool,
    ) -> Self {
        Self {
            id,
            kind,
            min,
            max,
            step,
            default,
            read_only,
        }
    }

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
#[must_use]
pub(crate) const fn align_to_step(clamped: i64, min: i64, max: i64, step: i64) -> i64 {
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

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn control_ids_match_linux_v4l2_and_table_operations_work() {
        assert_eq!(STANDARD_CONTROL_IDS.len(), 12);
        let table: V4l2ControlTable = super::super::sim::brio_rgb_controls().into_iter().collect();
        assert!(!table.is_empty());
        assert_eq!(table.len(), 12);
        for id in STANDARD_CONTROL_IDS {
            assert!(table.contains(id), "missing standard control {id:#010x}");
        }
        assert!(table.get(ctrl_id::ZOOM_ABSOLUTE).is_some());
        assert_eq!(table.iter().count(), 12);
        assert!(V4l2ControlTable::new().is_empty());
    }

    #[test]
    fn clamp_value_handles_step_alignment_and_degenerate_bounds() {
        let pan = V4l2ControlDesc::new(
            ctrl_id::PAN_ABSOLUTE,
            V4l2ControlKind::Integer,
            -36_000,
            36_000,
            3_600,
            0,
            false,
        );
        assert!(pan.is_writable());
        assert_eq!(pan.clamp_value(-99_999), -36_000);
        assert_eq!(pan.clamp_value(99_999), 36_000);
        assert_eq!(pan.clamp_value(0), 0);
        assert_eq!(pan.clamp_value(1_800), 3_600);
        assert_eq!(pan.clamp_value(1_799), 0);

        let partial_top = V4l2ControlDesc::new(
            ctrl_id::FOCUS_ABSOLUTE,
            V4l2ControlKind::Integer,
            0,
            254,
            5,
            0,
            false,
        );
        assert_eq!(partial_top.clamp_value(253), 250);

        let zero_step = V4l2ControlDesc::new(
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

        let inverted = V4l2ControlDesc::new(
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

        let equal = V4l2ControlDesc::new(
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

        let ro = V4l2ControlDesc::new(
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

    proptest! {
        #[test]
        fn control_clamping_never_panics_and_respects_bounds(
            min in any::<i32>(),
            max in any::<i32>(),
            step in any::<i32>(),
            default in any::<i32>(),
            read_only in any::<bool>(),
            raw in any::<i32>(),
        ) {
            let desc = V4l2ControlDesc::new(
                ctrl_id::BRIGHTNESS,
                V4l2ControlKind::Integer,
                min,
                max,
                step,
                default,
                read_only,
            );
            let clamped = desc.clamp_value(raw);
            if min <= max {
                prop_assert!((min..=max).contains(&clamped));
            } else {
                prop_assert_eq!(clamped, min);
            }
        }
    }
}
