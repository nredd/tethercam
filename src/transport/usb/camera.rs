//! Identifying supported USB PTP cameras and their USB connection mode from plain device data.
//!
//! The adapter over `nusb` reduces each enumerated device to a [`DeviceSummary`]; everything
//! here is pure and tested without hardware.
//!
//! References:
//! - USB Still Image Capture Device Definition 1.0, section 5 (class 6, subclass 1, protocol 1)
//! - USB-IF defined class codes: <https://www.usb.org/defined-class-codes>

use std::fmt;

use super::UsbError;
use crate::secret::Secret;

/// USB vendor id of Sony.
pub const SONY_VENDOR_ID: u16 = 0x054c;

/// USB vendor id of Canon.
pub const CANON_VENDOR_ID: u16 = 0x04a9;

/// USB vendor id of Nikon.
pub const NIKON_VENDOR_ID: u16 = 0x04b0;

/// USB vendor id of Fujifilm.
pub const FUJIFILM_VENDOR_ID: u16 = 0x04cb;

/// `(class, subclass, protocol)` of a USB Still Image Capture Device interface.
pub const STILL_IMAGE: (u8, u8, u8) = (6, 1, 1);

/// Supported USB PTP camera vendors.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbVendor {
    /// Sony Corporation (`0x054c`).
    Sony,
    /// Canon Inc. (`0x04a9`).
    Canon,
    /// Nikon Corporation (`0x04b0`).
    Nikon,
    /// FUJIFILM Corporation (`0x04cb`).
    Fujifilm,
}

impl UsbVendor {
    /// Classify a USB vendor id into a supported PTP camera vendor.
    #[must_use]
    pub const fn from_vendor_id(vendor_id: u16) -> Option<Self> {
        match vendor_id {
            SONY_VENDOR_ID => Some(Self::Sony),
            CANON_VENDOR_ID => Some(Self::Canon),
            NIKON_VENDOR_ID => Some(Self::Nikon),
            FUJIFILM_VENDOR_ID => Some(Self::Fujifilm),
            _ => None,
        }
    }

    /// Lowercase vendor name for operator output and diagnostics.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sony => "sony",
            Self::Canon => "canon",
            Self::Nikon => "nikon",
            Self::Fujifilm => "fujifilm",
        }
    }
}

/// The USB connection mode a camera is in.
///
/// For Sony (`0x054c`), derived from the USB product id (`0x0c34`, `0x0c03`, `0x0c02`, or
/// `Other(pid)` with a `(6, 1, 1)` still-image interface). For Canon, Nikon, and Fujifilm,
/// `PcRemote` indicates the device exposes a `(6, 1, 1)` USB Still Image (PTP) interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Mode {
    /// Ready for PTP remote control (`0x0c34` for Sony, or `(6, 1, 1)` still-image interface for
    /// Canon, Nikon, and Fujifilm). The only mode `tethercam` can drive.
    PcRemote,
    /// Media Transfer Protocol (`0x0c03`).
    Mtp,
    /// USB mass storage (`0x0c02`).
    MassStorage,
    /// A product id not in the table that exposes a still-image interface.
    Other(u16),
}

impl Mode {
    /// Classify a Sony product id.
    #[must_use]
    pub fn from_product_id(product_id: u16) -> Self {
        match product_id {
            0x0c34 => Self::PcRemote,
            0x0c03 => Self::Mtp,
            0x0c02 => Self::MassStorage,
            other => Self::Other(other),
        }
    }
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PcRemote => f.write_str("PC Remote"),
            Self::Mtp => f.write_str("MTP"),
            Self::MassStorage => f.write_str("Mass Storage"),
            Self::Other(id) => write!(f, "unknown (product id {id:#06x})"),
        }
    }
}

/// Negotiated USB bus speed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BusSpeed {
    /// 1.5 Mbit/s.
    Low,
    /// 12 Mbit/s.
    Full,
    /// 480 Mbit/s.
    High,
    /// 5 Gbit/s.
    Super,
    /// 10 Gbit/s and above.
    SuperPlus,
    /// The operating system did not report a speed.
    Unknown,
}

/// Where a device sits on the bus; stable while it stays plugged in.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DeviceAddress {
    /// Operating-system bus identifier.
    pub bus: String,
    /// Device address on that bus.
    pub address: u8,
}

/// Everything enumeration reports about one USB device, as plain data.
#[derive(Clone, PartialEq, Eq)]
pub struct DeviceSummary {
    /// Bus position, used to reopen the device.
    pub address: DeviceAddress,
    /// USB vendor id.
    pub vendor_id: u16,
    /// USB product id.
    pub product_id: u16,
    /// Product string, when the device has one.
    pub product: Option<String>,
    /// Serial number string, when the device has one (redacted in `Debug`).
    pub serial: Option<String>,
    /// Optional USB topology port path (e.g. `"2-1"` or `"1-2.3"`).
    pub usb_port: Option<String>,
    /// Negotiated speed.
    pub speed: BusSpeed,
    /// `(class, subclass, protocol)` of every interface.
    pub interfaces: Vec<(u8, u8, u8)>,
}

impl fmt::Debug for DeviceSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceSummary")
            .field("address", &self.address)
            .field("vendor_id", &self.vendor_id)
            .field("product_id", &self.product_id)
            .field("product", &self.product)
            .field("serial", &self.serial.as_ref().map(|_| "[REDACTED]"))
            .field("usb_port", &self.usb_port)
            .field("speed", &self.speed)
            .field("interfaces", &self.interfaces)
            .finish()
    }
}

/// A supported USB PTP camera found on the bus.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CameraInfo {
    /// Bus position.
    pub address: DeviceAddress,
    /// USB vendor id.
    pub vendor_id: u16,
    /// USB product id.
    pub product_id: u16,
    /// Connection mode.
    pub mode: Mode,
    /// Product string, when reported.
    pub product: Option<String>,
    /// Serial number string, when reported (redacted in `Debug`).
    pub serial: Option<String>,
    /// Optional USB topology port path (e.g. `"2-1"` or `"1-2.3"`).
    pub usb_port: Option<String>,
    /// Negotiated speed.
    pub speed: BusSpeed,
}

impl fmt::Debug for CameraInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CameraInfo")
            .field("address", &self.address)
            .field("vendor_id", &self.vendor_id)
            .field("product_id", &self.product_id)
            .field("mode", &self.mode)
            .field("product", &self.product)
            .field("serial", &self.serial.as_ref().map(|_| "[REDACTED]"))
            .field("usb_port", &self.usb_port)
            .field("speed", &self.speed)
            .finish()
    }
}

impl CameraInfo {
    /// Construct a [`CameraInfo`] with required bus identity and mode fields; optional
    /// metadata fields (`product`, `serial`, `usb_port`) default to `None`.
    #[must_use]
    pub const fn new(
        address: DeviceAddress, vendor_id: u16, product_id: u16, mode: Mode, speed: BusSpeed,
    ) -> Self {
        Self {
            address,
            vendor_id,
            product_id,
            mode,
            product: None,
            serial: None,
            usb_port: None,
            speed,
        }
    }

    /// Recognized USB vendor for this camera, or `None` if an unrecognized vendor id was
    /// constructed outside [`classify`].
    #[must_use]
    pub const fn vendor(&self) -> Option<UsbVendor> {
        UsbVendor::from_vendor_id(self.vendor_id)
    }

    /// Whether the camera is in a mode `tethercam` can drive.
    ///
    /// # Errors
    ///
    /// Returns [`UsbError::WrongMode`] for MTP and Mass Storage, so the user is told to set
    /// "USB Connection" to "PC Remote" instead of seeing a transport error.
    pub fn check_mode(&self) -> Result<(), UsbError> {
        match self.mode {
            Mode::Mtp | Mode::MassStorage => Err(UsbError::WrongMode(self.mode)),
            Mode::PcRemote | Mode::Other(_) => Ok(()),
        }
    }
}

/// Optional selection criteria for choosing one USB camera among attached candidates.
///
/// Every populated field must match (logical AND). Matching zero candidates fails with
/// [`UsbError::NoCamera`] and matching more than one distinct candidate fails closed with
/// [`UsbError::Ambiguous`].
#[derive(Clone, Debug, Default)]
pub struct UsbFilter {
    /// Required USB vendor id (`idVendor`).
    pub vendor_id: Option<u16>,
    /// Required USB product id (`idProduct`).
    pub product_id: Option<u16>,
    /// Required exact USB serial number (redacted in `Debug`).
    pub serial: Option<Secret>,
    /// Required exact USB topology port path (e.g. `"2-1"` or `"1-2.3"`).
    pub usb_port: Option<String>,
}

impl UsbFilter {
    /// Whether no selector fields are configured.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.vendor_id.is_none()
            && self.product_id.is_none()
            && self.serial.is_none()
            && self.usb_port.is_none()
    }

    /// Whether `camera` satisfies every configured field of this filter.
    #[must_use]
    pub fn matches(&self, camera: &CameraInfo) -> bool {
        self.vendor_id.is_none_or(|vid| camera.vendor_id == vid)
            && self.product_id.is_none_or(|pid| camera.product_id == pid)
            && self.serial.as_ref().is_none_or(|wanted| {
                camera.serial.as_deref().is_some_and(|actual| {
                    constant_time_eq::constant_time_eq(
                        actual.as_bytes(),
                        wanted.expose().as_bytes(),
                    )
                })
            })
            && self
                .usb_port
                .as_deref()
                .is_none_or(|wanted| camera.usb_port.as_deref() == Some(wanted))
    }
}

/// Recognise a supported USB PTP camera (Sony, Canon, Nikon, or Fujifilm) alongside its
/// [`UsbVendor`].
#[must_use]
pub(crate) fn classify_with_vendor(device: &DeviceSummary) -> Option<(UsbVendor, CameraInfo)> {
    let vendor = UsbVendor::from_vendor_id(device.vendor_id)?;
    let still_image = device.interfaces.contains(&STILL_IMAGE);
    let mode = match vendor {
        UsbVendor::Sony => {
            let mode = Mode::from_product_id(device.product_id);
            if matches!(mode, Mode::Other(_)) && !still_image {
                return None;
            }
            mode
        }
        UsbVendor::Canon | UsbVendor::Nikon | UsbVendor::Fujifilm => {
            if !still_image {
                return None;
            }
            Mode::PcRemote
        }
    };
    Some((
        vendor,
        CameraInfo {
            address: device.address.clone(),
            vendor_id: device.vendor_id,
            product_id: device.product_id,
            mode,
            product: device.product.clone(),
            serial: device.serial.clone(),
            usb_port: device.usb_port.clone(),
            speed: device.speed,
        },
    ))
}

/// Recognise a supported USB PTP camera (Sony, Canon, Nikon, or Fujifilm).
///
/// Sony bodies match by known Sony mode PID or any PID exposing a [`STILL_IMAGE`] interface.
/// Canon, Nikon, and Fujifilm bodies match when exposing a [`STILL_IMAGE`] interface and report
/// [`Mode::PcRemote`].
#[must_use]
pub fn classify(device: &DeviceSummary) -> Option<CameraInfo> {
    classify_with_vendor(device).map(|(_, info)| info)
}

fn distinct_matching_pairs<'a, T>(
    items: &'a [T], filter: &UsbFilter, project: impl Fn(&T) -> &CameraInfo,
) -> Vec<(&'a T, &'a CameraInfo)> {
    let mut matched: Vec<(&'a T, &'a CameraInfo)> = Vec::new();
    for item in items {
        let cam = project(item);
        if filter.matches(cam) && !matched.iter().any(|(_, seen)| seen.address == cam.address) {
            matched.push((item, cam));
        }
    }
    matched
}

/// Distinct matching cameras, de-duplicated by [`DeviceAddress`] in discovery order.
#[must_use]
pub fn distinct_matching<'a>(cameras: &'a [CameraInfo], filter: &UsbFilter) -> Vec<&'a CameraInfo> {
    distinct_matching_pairs(cameras, filter, |camera| camera)
        .into_iter()
        .map(|(camera, _)| camera)
        .collect()
}

/// Error from selecting a sole vendor-classified USB camera.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SelectVendorError {
    /// More than one distinct candidate matched, carrying the count from that enumeration.
    Ambiguous { candidates: usize },
    /// Any other USB selection or enumeration error.
    Usb(UsbError),
}

impl SelectVendorError {
    /// Drop the candidate count when only a public [`UsbError`] is needed.
    pub(crate) fn into_usb_error(self) -> UsbError {
        match self {
            Self::Ambiguous { .. } => UsbError::Ambiguous,
            Self::Usb(error) => error,
        }
    }
}

fn select_by<'a, T>(
    items: &'a [T], filter: &UsbFilter, project: impl Fn(&T) -> &CameraInfo,
) -> Result<&'a T, SelectVendorError> {
    let matched = distinct_matching_pairs(items, filter, project);
    match matched.as_slice() {
        [] => Err(SelectVendorError::Usb(UsbError::NoCamera)),
        [(only, cam)] => {
            cam.check_mode().map_err(SelectVendorError::Usb)?;
            Ok(*only)
        }
        [_, _, ..] => Err(SelectVendorError::Ambiguous {
            candidates: matched.len(),
        }),
    }
}

/// Select the sole distinct camera matching `filter`.
///
/// # Errors
///
/// [`UsbError::NoCamera`] when no candidate matches, [`UsbError::Ambiguous`] when more than one
/// distinct candidate matches, or [`UsbError::WrongMode`] when the sole match is not in a usable
/// USB mode.
pub fn select<'a>(
    cameras: &'a [CameraInfo], filter: &UsbFilter,
) -> Result<&'a CameraInfo, UsbError> {
    select_by(cameras, filter, |camera| camera).map_err(SelectVendorError::into_usb_error)
}

/// Select the sole distinct `(UsbVendor, CameraInfo)` matching `filter`.
pub(crate) fn select_with_vendor<'a>(
    cameras: &'a [(UsbVendor, CameraInfo)], filter: &UsbFilter,
) -> Result<&'a (UsbVendor, CameraInfo), SelectVendorError> {
    select_by(cameras, filter, |(_, camera)| camera)
}

/// Choose the camera to open: the first usable one, else report why the first one is not.
///
/// # Errors
///
/// [`UsbError::NoCamera`] when the list is empty, or the first mode error when none is usable.
pub fn pick(cameras: &[CameraInfo]) -> Result<&CameraInfo, UsbError> {
    let mut first_error = UsbError::NoCamera;
    for (index, camera) in cameras.iter().enumerate() {
        match camera.check_mode() {
            Ok(()) => return Ok(camera),
            Err(error) if index == 0 => first_error = error,
            Err(_) => {}
        }
    }
    Err(first_error)
}

#[cfg(test)]
pub(crate) mod fixtures {
    use super::*;

    /// A synthetic camera summary in the given mode.
    pub(crate) fn summary(product_id: u16, interfaces: &[(u8, u8, u8)]) -> DeviceSummary {
        DeviceSummary {
            address: DeviceAddress {
                bus: "bus-1".into(),
                address: 7,
            },
            vendor_id: SONY_VENDOR_ID,
            product_id,
            product: Some("ILCE-0000".into()),
            serial: Some("SERIAL0000".into()),
            usb_port: Some("1-1".into()),
            speed: BusSpeed::High,
            interfaces: interfaces.to_vec(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::summary;
    use super::*;

    #[test]
    fn modes_from_product_id() {
        assert_eq!(Mode::from_product_id(0x0c34), Mode::PcRemote);
        assert_eq!(Mode::from_product_id(0x0c03), Mode::Mtp);
        assert_eq!(Mode::from_product_id(0x0c02), Mode::MassStorage);
        assert_eq!(Mode::from_product_id(0x1234), Mode::Other(0x1234));
    }

    #[test]
    fn mode_display_names_the_setting() {
        assert_eq!(Mode::PcRemote.to_string(), "PC Remote");
        assert_eq!(Mode::Mtp.to_string(), "MTP");
        assert_eq!(Mode::MassStorage.to_string(), "Mass Storage");
        assert_eq!(
            Mode::Other(0x1234).to_string(),
            "unknown (product id 0x1234)"
        );
    }

    #[test]
    fn classifies_known_modes_without_still_image_interface() {
        let camera = classify(&summary(0x0c02, &[(8, 6, 80)])).expect("camera");
        assert_eq!(camera.mode, Mode::MassStorage);
        assert_eq!(camera.serial.as_deref(), Some("SERIAL0000"));
        assert_eq!(camera.speed, BusSpeed::High);
        assert_eq!(camera.product_id, 0x0c02);
        assert_eq!(camera.product.as_deref(), Some("ILCE-0000"));
    }

    #[test]
    fn classifies_unknown_product_only_with_still_image_interface() {
        assert!(classify(&summary(0x7777, &[(3, 1, 1)])).is_none());
        let camera = classify(&summary(0x7777, &[(3, 1, 1), STILL_IMAGE])).expect("camera");
        assert_eq!(camera.mode, Mode::Other(0x7777));
    }

    #[test]
    fn ignores_other_vendors() {
        let mut device = summary(0x0c34, &[STILL_IMAGE]);
        device.vendor_id = 0x1234;
        assert!(classify(&device).is_none());
    }

    #[test]
    fn only_pc_remote_and_unknown_modes_are_usable() {
        let usable = |pid| {
            classify(&summary(pid, &[STILL_IMAGE]))
                .expect("camera")
                .check_mode()
        };
        assert_eq!(usable(0x0c34), Ok(()));
        assert_eq!(usable(0x7777), Ok(()));
        assert_eq!(usable(0x0c03), Err(UsbError::WrongMode(Mode::Mtp)));
        assert_eq!(usable(0x0c02), Err(UsbError::WrongMode(Mode::MassStorage)));
        let message = usable(0x0c03).expect_err("wrong mode").to_string();
        assert!(message.contains("PC Remote"), "{message}");
    }

    #[test]
    fn pick_prefers_usable_and_reports_first_mode_error() {
        let camera = |pid| classify(&summary(pid, &[STILL_IMAGE])).expect("camera");
        assert_eq!(pick(&[]), Err(UsbError::NoCamera));
        let mtp = camera(0x0c03);
        let msc = camera(0x0c02);
        let remote = camera(0x0c34);
        assert_eq!(pick(&[mtp.clone(), remote.clone()]), Ok(&remote));
        assert_eq!(
            pick(&[mtp.clone(), msc.clone()]),
            Err(UsbError::WrongMode(Mode::Mtp))
        );
        assert_eq!(
            pick(&[msc, mtp]),
            Err(UsbError::WrongMode(Mode::MassStorage))
        );
    }

    #[test]
    fn debug_formatting_redacts_serial_numbers() {
        let mut device = summary(0x0c34, &[STILL_IMAGE]);
        let shown_device = format!("{device:?}");
        assert!(shown_device.contains("[REDACTED]"), "{shown_device}");
        assert!(!shown_device.contains("SERIAL0000"), "{shown_device}");

        let camera = classify(&device).expect("camera");
        let shown_camera = format!("{camera:?}");
        assert!(shown_camera.contains("[REDACTED]"), "{shown_camera}");
        assert!(!shown_camera.contains("SERIAL0000"), "{shown_camera}");

        device.serial = None;
        let none_device = format!("{device:?}");
        assert!(none_device.contains("serial: None"), "{none_device}");
        let none_camera = format!("{:?}", classify(&device).expect("camera"));
        assert!(none_camera.contains("serial: None"), "{none_camera}");
    }

    #[test]
    fn filter_and_select_disambiguate_or_fail_closed() {
        let mut first_dev = summary(0x0c34, &[STILL_IMAGE]);
        first_dev.address = DeviceAddress {
            bus: "bus-1".into(),
            address: 1,
        };
        first_dev.serial = Some("SYNTHETIC-A".into());
        first_dev.usb_port = Some("1-1".into());
        let first = classify(&first_dev).expect("first");

        let mut second_dev = summary(0x0c34, &[STILL_IMAGE]);
        second_dev.address = DeviceAddress {
            bus: "bus-2".into(),
            address: 2,
        };
        second_dev.serial = Some("SYNTHETIC-B".into());
        second_dev.usb_port = Some("2-1.3".into());
        let second = classify(&second_dev).expect("second");

        let mut mtp_dev = summary(0x0c03, &[]);
        mtp_dev.address = DeviceAddress {
            bus: "bus-3".into(),
            address: 3,
        };
        mtp_dev.serial = Some("SYNTHETIC-C".into());
        mtp_dev.usb_port = Some("3-1".into());
        let mtp = classify(&mtp_dev).expect("mtp");

        let empty = UsbFilter::default();
        assert!(empty.is_empty());
        assert_eq!(select(&[], &empty), Err(UsbError::NoCamera));
        assert_eq!(select(std::slice::from_ref(&first), &empty), Ok(&first));
        assert_eq!(
            select(std::slice::from_ref(&mtp), &empty),
            Err(UsbError::WrongMode(Mode::Mtp))
        );
        // Duplicate enumeration of the exact same bus address is one distinct camera.
        assert_eq!(select(&[first.clone(), first.clone()], &empty), Ok(&first));
        // Two distinct candidates without a disambiguating selector fail closed.
        let both = [first.clone(), second.clone()];
        assert_eq!(select(&both, &empty), Err(UsbError::Ambiguous));
        assert_eq!(
            select(&[mtp.clone(), first.clone()], &empty),
            Err(UsbError::Ambiguous)
        );
        let msg = UsbError::Ambiguous.to_string();
        assert!(msg.contains("tethercam cameras"), "{msg}");

        // Vendor-only filter matches both Sony cameras -> still ambiguous.
        let by_vendor = UsbFilter {
            vendor_id: Some(SONY_VENDOR_ID),
            ..UsbFilter::default()
        };
        assert!(!by_vendor.is_empty());
        assert_eq!(select(&both, &by_vendor), Err(UsbError::Ambiguous));

        // Disambiguate by usb_port, serial, or product_id.
        let by_port = UsbFilter {
            usb_port: Some("2-1.3".into()),
            ..UsbFilter::default()
        };
        assert_eq!(select(&both, &by_port), Ok(&second));

        let by_serial = UsbFilter {
            serial: Some(Secret::new("SYNTHETIC-A".into())),
            ..UsbFilter::default()
        };
        assert!(!format!("{by_serial:?}").contains("SYNTHETIC-A"));
        assert_eq!(select(&both, &by_serial), Ok(&first));

        let by_product = UsbFilter {
            product_id: Some(0x0c03),
            ..UsbFilter::default()
        };
        assert_eq!(
            select(&[first.clone(), mtp], &by_product),
            Err(UsbError::WrongMode(Mode::Mtp))
        );

        // Non-matching filter returns NoCamera.
        let absent = UsbFilter {
            vendor_id: Some(SONY_VENDOR_ID),
            product_id: Some(0x0c34),
            serial: Some(Secret::new("SYNTHETIC-A".into())),
            usb_port: Some("9-9".into()),
        };
        assert_eq!(select(&both, &absent), Err(UsbError::NoCamera));
    }

    #[test]
    fn serial_filter_matches_exact_and_rejects_missing_or_mismatched() {
        let filter = UsbFilter {
            serial: Some(Secret::new("SYNTHETIC-0001".into())),
            ..UsbFilter::default()
        };

        let mut dev = summary(0x0c34, &[STILL_IMAGE]);
        dev.serial = Some("SYNTHETIC-0001".into());
        assert!(filter.matches(&classify(&dev).expect("exact match")));

        dev.serial = Some("SYNTHETIC-0002".into());
        assert!(!filter.matches(&classify(&dev).expect("same-length mismatch")));

        dev.serial = Some("SYNTHETIC-00010".into());
        assert!(!filter.matches(&classify(&dev).expect("different-length mismatch")));

        dev.serial = None;
        assert!(!filter.matches(&classify(&dev).expect("missing serial")));
    }

    #[test]
    fn recognizes_canon_nikon_and_fujifilm_ptp_cameras_and_ignores_non_ptp() {
        assert_eq!(
            UsbVendor::from_vendor_id(SONY_VENDOR_ID),
            Some(UsbVendor::Sony)
        );
        assert_eq!(
            UsbVendor::from_vendor_id(CANON_VENDOR_ID),
            Some(UsbVendor::Canon)
        );
        assert_eq!(
            UsbVendor::from_vendor_id(NIKON_VENDOR_ID),
            Some(UsbVendor::Nikon)
        );
        assert_eq!(
            UsbVendor::from_vendor_id(FUJIFILM_VENDOR_ID),
            Some(UsbVendor::Fujifilm)
        );
        assert_eq!(UsbVendor::from_vendor_id(0x1234), None);

        assert_eq!(UsbVendor::Sony.as_str(), "sony");
        assert_eq!(UsbVendor::Canon.as_str(), "canon");
        assert_eq!(UsbVendor::Nikon.as_str(), "nikon");
        assert_eq!(UsbVendor::Fujifilm.as_str(), "fujifilm");

        let vendor_cases = [
            (CANON_VENDOR_ID, 0x32d2, UsbVendor::Canon, 10),
            (NIKON_VENDOR_ID, 0x044c, UsbVendor::Nikon, 11),
            (FUJIFILM_VENDOR_ID, 0x02a0, UsbVendor::Fujifilm, 12),
        ];

        let mut cameras = Vec::new();
        for (vid, pid, expected_vendor, addr) in vendor_cases {
            let mut non_ptp = summary(pid, &[(8, 6, 80)]);
            non_ptp.vendor_id = vid;
            assert!(classify(&non_ptp).is_none());

            let mut ptp_dev = summary(pid, &[STILL_IMAGE]);
            ptp_dev.vendor_id = vid;
            ptp_dev.address = DeviceAddress {
                bus: "bus-1".into(),
                address: addr,
            };
            let cam = classify(&ptp_dev).expect("PTP camera");
            assert_eq!(cam.vendor(), Some(expected_vendor));
            assert_eq!(cam.mode, Mode::PcRemote);
            assert_eq!(cam.check_mode(), Ok(()));
            cameras.push(cam);
        }

        let sony_cam = classify(&summary(0x0c34, &[STILL_IMAGE])).expect("sony");
        assert_eq!(sony_cam.vendor(), Some(UsbVendor::Sony));
        cameras.push(sony_cam);

        // Unselected mixed vendors fail closed with Ambiguous; vendor filter selects each body.
        assert_eq!(
            select(&cameras, &UsbFilter::default()),
            Err(UsbError::Ambiguous)
        );
        for (vid, expected_vendor) in [
            (CANON_VENDOR_ID, UsbVendor::Canon),
            (NIKON_VENDOR_ID, UsbVendor::Nikon),
            (FUJIFILM_VENDOR_ID, UsbVendor::Fujifilm),
            (SONY_VENDOR_ID, UsbVendor::Sony),
        ] {
            let filter = UsbFilter {
                vendor_id: Some(vid),
                ..UsbFilter::default()
            };
            let picked = select(&cameras, &filter).expect("selected by vendor");
            assert_eq!(picked.vendor(), Some(expected_vendor));
        }

        // Externally constructed CameraInfo with an unrecognized vendor_id reports None.
        let mut custom = cameras[0].clone();
        custom.vendor_id = 0x1234;
        assert_eq!(custom.vendor(), None);
    }

    #[test]
    fn camera_info_new_defaults_optional_fields() {
        let info = CameraInfo::new(
            DeviceAddress {
                bus: "bus-2".into(),
                address: 7,
            },
            SONY_VENDOR_ID,
            0x0c34,
            Mode::PcRemote,
            BusSpeed::Super,
        );
        assert_eq!(info.address.bus, "bus-2");
        assert_eq!(info.address.address, 7);
        assert_eq!(info.vendor_id, SONY_VENDOR_ID);
        assert_eq!(info.product_id, 0x0c34);
        assert_eq!(info.mode, Mode::PcRemote);
        assert_eq!(info.speed, BusSpeed::Super);
        assert_eq!(info.product, None);
        assert_eq!(info.serial, None);
        assert_eq!(info.usb_port, None);
    }
}
