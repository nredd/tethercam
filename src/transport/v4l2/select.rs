//! Multi-device V4L2 capture candidate filtering and stream-kind selection over [`V4l2Bus`].
//!
//! References:
//! - [Linux V4L2 `VIDIOC_QUERYCAP` and `VIDIOC_ENUM_FMT`](https://docs.kernel.org/userspace-api/media/v4l/vidioc-querycap.html)

use std::collections::HashSet;
use std::fmt;
use std::path::PathBuf;

use super::V4l2Error;
use super::bus::{FormatDesc, StreamKind, V4l2Bus, V4l2Device, V4l2DeviceInfo};
use crate::secret::{Secret, is_unprintable};

/// Multi-device selection filter for choosing one V4L2 video capture node.
///
/// Every populated field must match (logical AND). Matching zero candidates fails with
/// [`V4l2Error::NoDevice`] and matching more than one candidate fails closed with
/// [`V4l2Error::Ambiguous`].
#[derive(Clone, Default)]
pub struct SelectFilter {
    /// Required USB vendor ID (`idVendor`).
    pub vendor_id: Option<u16>,
    /// Required USB product ID (`idProduct`).
    pub product_id: Option<u16>,
    /// Required exact USB serial number (compared in constant time; redacted in `Debug`).
    pub serial: Option<Secret>,
    /// Required exact USB topology port path (e.g. `"2-1"` or `"1-2.3"`).
    pub usb_port: Option<String>,
    /// Required exact device node path (e.g. `/dev/video0`).
    pub device_path: Option<PathBuf>,
    /// Required video stream kind (`Rgb` or `Ir`).
    pub stream: StreamKind,
}

impl SelectFilter {
    /// Validate that every populated selector field is non-empty and printable.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error::InvalidSelector`] if any populated selector is empty or contains
    /// unprintable characters.
    pub fn validate(&self) -> Result<(), V4l2Error> {
        if let Some(serial) = &self.serial {
            let raw = serial.expose();
            if raw.is_empty() || raw.chars().any(is_unprintable) {
                return Err(V4l2Error::InvalidSelector(
                    "serial must be non-empty printable text",
                ));
            }
        }
        if let Some(port) = &self.usb_port
            && (port.is_empty() || port.chars().any(is_unprintable))
        {
            return Err(V4l2Error::InvalidSelector(
                "usb_port must be non-empty printable text",
            ));
        }
        if let Some(path) = &self.device_path
            && path.as_os_str().is_empty()
        {
            return Err(V4l2Error::InvalidSelector("device_path must not be empty"));
        }
        Ok(())
    }

    /// Whether `info` satisfies every configured metadata selector in this filter.
    #[must_use]
    pub fn matches_metadata(&self, info: &V4l2DeviceInfo) -> bool {
        self.vendor_id.is_none_or(|vid| info.vendor_id == Some(vid))
            && self
                .product_id
                .is_none_or(|pid| info.product_id == Some(pid))
            && self.serial.as_ref().is_none_or(|wanted| {
                info.serial
                    .as_ref()
                    .is_some_and(|actual| actual.constant_time_eq(wanted))
            })
            && self
                .usb_port
                .as_deref()
                .is_none_or(|wanted| info.usb_port.as_deref() == Some(wanted))
            && self
                .device_path
                .as_deref()
                .is_none_or(|wanted| info.path.as_path() == wanted)
    }
}

impl fmt::Debug for SelectFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SelectFilter")
            .field("vendor_id", &self.vendor_id)
            .field("product_id", &self.product_id)
            .field("serial", &self.serial)
            .field("usb_port", &self.usb_port)
            .field("device_path", &self.device_path)
            .field("stream", &self.stream)
            .finish()
    }
}

/// Whether a node's advertised pixel formats satisfy the requested [`StreamKind`].
///
/// - [`StreamKind::Rgb`]: node advertises at least one color format (`MJPG`, `YUYV`, or `NV12`).
/// - [`StreamKind::Ir`]: node advertises at least one monochrome IR format (`GREY` or `Y16 `) and
///   no color format.
#[must_use]
pub fn formats_match_stream(formats: &[FormatDesc], stream: StreamKind) -> bool {
    let has_color = formats.iter().any(|f| f.fourcc.is_color_format());
    let has_ir = formats.iter().any(|f| f.fourcc.is_ir_format());
    match stream {
        StreamKind::Rgb => has_color,
        StreamKind::Ir => has_ir && !has_color,
    }
}

/// Physical device identity key used to count distinct physical cameras when reporting ambiguity.
fn physical_device_key(info: &V4l2DeviceInfo) -> String {
    if let Some(port) = &info.usb_port {
        return format!("usb:{port}");
    }
    if !info.bus_info.is_empty() {
        return format!("bus:{}", info.bus_info);
    }
    format!("path:{}", info.path.display())
}

/// The sole selected V4L2 capture node along with its probed formats.
#[derive(Debug, Clone)]
pub struct SelectedDevice {
    /// Sanitized device metadata for the selected capture node.
    pub info: V4l2DeviceInfo,
    /// Formats queried from the selected capture node.
    pub formats: Vec<FormatDesc>,
}

/// Select the sole V4L2 capture node matching `filter`.
///
/// Non-capture nodes (such as `V4L2_CAP_META_CAPTURE`-only nodes) and devices excluded by
/// metadata selectors are never opened.
///
/// # Errors
///
/// - [`V4l2Error::InvalidSelector`] if `filter` is invalid
/// - [`V4l2Error::NoDevice`] if no capture node matches
/// - [`V4l2Error::Ambiguous`] if more than one capture node / physical device matches
/// - The first probe error (e.g. [`V4l2Error::PermissionDenied`] or [`V4l2Error::Busy`]) when
///   metadata-matching capture nodes could not be opened and zero candidates matched
pub fn select_device<B: V4l2Bus>(
    bus: &B, filter: &SelectFilter,
) -> Result<SelectedDevice, V4l2Error> {
    filter.validate()?;
    let devices = bus.list_matching_devices(filter)?;

    let mut seen_paths = HashSet::new();
    let mut matched = Vec::new();
    let mut first_probe_err: Option<V4l2Error> = None;

    for info in devices {
        if !info.is_video_capture() || !filter.matches_metadata(&info) {
            continue;
        }
        if !seen_paths.insert(info.path.clone()) {
            continue;
        }
        let formats = match bus.open(&info.path).and_then(|dev| dev.query_formats()) {
            Ok(formats) => formats,
            Err(err) => {
                if first_probe_err.is_none() {
                    first_probe_err = Some(err);
                }
                continue;
            }
        };
        if formats_match_stream(&formats, filter.stream) {
            matched.push(SelectedDevice { info, formats });
        }
    }

    match matched.len() {
        0 => Err(first_probe_err.unwrap_or(V4l2Error::NoDevice)),
        1 => Ok(matched.swap_remove(0)),
        _ => {
            let distinct_physical: HashSet<String> = matched
                .iter()
                .map(|item| physical_device_key(&item.info))
                .collect();
            let count = if distinct_physical.len() > 1 {
                distinct_physical.len()
            } else {
                matched.len()
            };
            Err(V4l2Error::Ambiguous { count })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::v4l2::bus::{FourCc, V4L2_CAP_META_CAPTURE};

    #[test]
    fn select_filter_validation_debug_and_formats_matching() {
        let empty = SelectFilter::default();
        assert_eq!(empty.validate(), Ok(()));

        let bad_serial = SelectFilter {
            serial: Some(Secret::new(String::new())),
            ..SelectFilter::default()
        };
        assert!(matches!(
            bad_serial.validate(),
            Err(V4l2Error::InvalidSelector(_))
        ));

        let bad_serial_ctrl = SelectFilter {
            serial: Some(Secret::new("ABC\n".into())),
            ..SelectFilter::default()
        };
        assert!(matches!(
            bad_serial_ctrl.validate(),
            Err(V4l2Error::InvalidSelector(_))
        ));

        let bad_port = SelectFilter {
            usb_port: Some(String::new()),
            ..SelectFilter::default()
        };
        assert!(matches!(
            bad_port.validate(),
            Err(V4l2Error::InvalidSelector(_))
        ));

        let bad_port_ctrl = SelectFilter {
            usb_port: Some("2-1\x1b".into()),
            ..SelectFilter::default()
        };
        assert!(matches!(
            bad_port_ctrl.validate(),
            Err(V4l2Error::InvalidSelector(_))
        ));

        let bad_path = SelectFilter {
            device_path: Some(PathBuf::new()),
            ..SelectFilter::default()
        };
        assert!(matches!(
            bad_path.validate(),
            Err(V4l2Error::InvalidSelector(_))
        ));

        let valid = SelectFilter {
            vendor_id: Some(0x046d),
            product_id: Some(0x085e),
            serial: Some(Secret::new("BRIO-SYNTH-SECRET".into())),
            usb_port: Some("2-1".into()),
            device_path: Some(PathBuf::from("/dev/video0")),
            stream: StreamKind::Rgb,
        };
        assert_eq!(valid.validate(), Ok(()));
        let dbg = format!("{valid:?}");
        assert!(dbg.contains("[REDACTED]"), "{dbg}");
        assert!(!dbg.contains("BRIO-SYNTH-SECRET"), "{dbg}");

        let rgb_only = [FormatDesc {
            fourcc: FourCc::MJPG,
            description: "Motion-JPEG".into(),
            sizes: Vec::new(),
        }];
        let ir_only = [FormatDesc {
            fourcc: FourCc::GREY,
            description: "8-bit Greyscale".into(),
            sizes: Vec::new(),
        }];
        let mixed = [
            FormatDesc {
                fourcc: FourCc::MJPG,
                description: "Motion-JPEG".into(),
                sizes: Vec::new(),
            },
            FormatDesc {
                fourcc: FourCc::GREY,
                description: "8-bit Greyscale".into(),
                sizes: Vec::new(),
            },
        ];

        assert!(formats_match_stream(&rgb_only, StreamKind::Rgb));
        assert!(!formats_match_stream(&rgb_only, StreamKind::Ir));
        assert!(!formats_match_stream(&ir_only, StreamKind::Rgb));
        assert!(formats_match_stream(&ir_only, StreamKind::Ir));
        assert!(formats_match_stream(&mixed, StreamKind::Rgb));
        assert!(!formats_match_stream(&mixed, StreamKind::Ir));

        let mut info = V4l2DeviceInfo {
            path: PathBuf::from("/dev/video0"),
            driver: "uvcvideo".into(),
            card: "Cam".into(),
            bus_info: "usb-0000:00:14.0-1".into(),
            device_caps: V4L2_CAP_META_CAPTURE,
            vendor_id: None,
            product_id: None,
            serial: None,
            usb_port: Some("2-1".into()),
            node_index: None,
        };
        assert_eq!(physical_device_key(&info), "usb:2-1");
        info.usb_port = None;
        assert_eq!(physical_device_key(&info), "bus:usb-0000:00:14.0-1");
        info.bus_info.clear();
        assert_eq!(physical_device_key(&info), "path:/dev/video0");
    }
}
