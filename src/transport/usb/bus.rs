//! Enumerating and opening cameras over any [`Bus`].
//!
//! References:
//! - USB Still Image Capture Device Definition 1.0, section 5
//! - nusb 0.2 API: <https://docs.rs/nusb/0.2>

use super::UsbError;
use super::camera::{
    CameraInfo, DeviceAddress, DeviceSummary, SelectVendorError, UsbFilter, UsbVendor, classify,
    classify_with_vendor, pick, select_with_vendor,
};
use super::descriptors::{Endpoints, select};
use super::hotplug::{EventSource, Watcher};
use super::port::{Port, UsbTransport};

/// A USB bus: enumeration, opening and hot-plug. `nusb` implements it; tests fake it.
pub trait Bus: Sync {
    /// An opened, not yet claimed device.
    type Device: RawDevice;
    /// Raw hot-plug events.
    type Events: EventSource;

    /// Every device currently on the bus.
    ///
    /// # Errors
    ///
    /// Returns a [`UsbError`] if enumeration fails.
    fn devices(&self) -> Result<Vec<DeviceSummary>, UsbError>;

    /// Every device currently on the bus, resolved asynchronously when supported by the backend.
    ///
    /// Defaults to [`Self::devices`].
    fn devices_async(&self) -> impl Future<Output = Result<Vec<DeviceSummary>, UsbError>> + Send {
        std::future::ready(self.devices())
    }

    /// Open the device at `address`.
    fn open(
        &self, address: &DeviceAddress,
    ) -> impl Future<Output = Result<Self::Device, UsbError>> + Send;

    /// Start watching for hot-plug events.
    ///
    /// # Errors
    ///
    /// Returns a [`UsbError`] if the platform cannot watch.
    fn watch(&self) -> Result<Self::Events, UsbError>;
}

/// An opened device whose interface has not been claimed yet.
pub trait RawDevice: Send {
    /// The claimed-interface handle.
    type Port: Port;

    /// USB vendor ID of the opened device handle, when verifiable without re-enumerating.
    fn vendor_id(&self) -> Option<u16> {
        None
    }

    /// Raw bytes of the active configuration descriptor.
    ///
    /// # Errors
    ///
    /// Returns a [`UsbError`] if the device has no active configuration.
    fn configuration(&self) -> Result<Vec<u8>, UsbError>;

    /// Claim the interface and open its endpoints.
    fn claim(
        self, endpoints: &Endpoints,
    ) -> impl Future<Output = Result<Self::Port, UsbError>> + Send;
}

/// List every supported USB PTP camera on the bus, whatever its USB connection mode.
///
/// # Errors
///
/// Returns a [`UsbError`] if enumeration fails.
pub fn list_cameras<B: Bus>(bus: &B) -> Result<Vec<CameraInfo>, UsbError> {
    Ok(bus.devices()?.iter().filter_map(classify).collect())
}

struct CheckedTransport<P: Port> {
    vid_verified: bool,
    transport: UsbTransport<P>,
}

/// A selected and opened USB camera transport alongside its classified vendor and whether the
/// opened device handle confirmed the USB vendor ID.
pub(crate) struct OpenedCamera<P: Port> {
    pub(crate) vendor: UsbVendor,
    pub(crate) vid_verified: bool,
    pub(crate) transport: UsbTransport<P>,
}

async fn open_with_vid_check<B: Bus>(
    bus: &B, camera: &CameraInfo,
) -> Result<CheckedTransport<<B::Device as RawDevice>::Port>, UsbError> {
    camera.check_mode()?;
    let device = bus.open(&camera.address).await?;
    let opened_vid = device.vendor_id();
    if let Some(vid) = opened_vid
        && vid != camera.vendor_id
    {
        return Err(UsbError::Disconnected);
    }
    let vid_verified = opened_vid.is_some();
    let endpoints = select(&device.configuration()?)?;
    Ok(CheckedTransport {
        vid_verified,
        transport: UsbTransport::new(device.claim(&endpoints).await?),
    })
}

/// Open `camera` as a PTP transport.
///
/// # Errors
///
/// [`UsbError::WrongMode`] for a camera in MTP or Mass Storage mode, [`UsbError::Disconnected`]
/// if the opened handle reports a different USB vendor ID than `camera`, [`UsbError::Descriptor`]
/// when it has no usable still-image interface, and any error from the bus.
pub async fn open<B: Bus>(
    bus: &B, camera: &CameraInfo,
) -> Result<UsbTransport<<B::Device as RawDevice>::Port>, UsbError> {
    open_with_vid_check(bus, camera)
        .await
        .map(|checked| checked.transport)
}

/// Open the first usable camera on the bus.
///
/// # Errors
///
/// [`UsbError::NoCamera`] when none is attached, the mode error of the first camera when none
/// is usable, and any error from [`open`].
pub async fn open_first<B: Bus>(
    bus: &B,
) -> Result<UsbTransport<<B::Device as RawDevice>::Port>, UsbError> {
    let cameras: Vec<CameraInfo> = bus
        .devices_async()
        .await?
        .iter()
        .filter_map(classify)
        .collect();
    open(bus, pick(&cameras)?).await
}

async fn list_cameras_with_vendor<B: Bus>(
    bus: &B,
) -> Result<Vec<(UsbVendor, CameraInfo)>, UsbError> {
    Ok(bus
        .devices_async()
        .await?
        .iter()
        .filter_map(classify_with_vendor)
        .collect())
}

/// Open the sole distinct camera matching `filter`, returning its classified [`UsbVendor`],
/// whether the opened device handle confirmed the USB vendor ID, and the opened PTP transport.
///
/// # Errors
///
/// [`SelectVendorError::Ambiguous`] with the candidate count from the single enumeration when
/// more than one distinct candidate matches, or [`SelectVendorError::Usb`] wrapping
/// [`UsbError::NoCamera`], [`UsbError::WrongMode`], or any error from [`open`].
pub(crate) async fn open_selected_with_vendor<B: Bus>(
    bus: &B, filter: &UsbFilter,
) -> Result<OpenedCamera<<B::Device as RawDevice>::Port>, SelectVendorError> {
    let cameras = list_cameras_with_vendor(bus)
        .await
        .map_err(SelectVendorError::Usb)?;
    let (vendor, camera) = select_with_vendor(&cameras, filter)?;
    let checked = open_with_vid_check(bus, camera)
        .await
        .map_err(SelectVendorError::Usb)?;
    Ok(OpenedCamera {
        vendor: *vendor,
        vid_verified: checked.vid_verified,
        transport: checked.transport,
    })
}

/// Open the sole distinct camera matching `filter`.
///
/// # Errors
///
/// [`UsbError::NoCamera`] when no candidate matches, [`UsbError::Ambiguous`] when more than one
/// distinct candidate matches, [`UsbError::WrongMode`] when the sole match is unusable, and any
/// error from [`open`].
pub async fn open_selected<B: Bus>(
    bus: &B, filter: &UsbFilter,
) -> Result<UsbTransport<<B::Device as RawDevice>::Port>, UsbError> {
    open_selected_with_vendor(bus, filter)
        .await
        .map(|opened| opened.transport)
        .map_err(SelectVendorError::into_usb_error)
}

/// Watch for cameras being plugged in and removed.
///
/// # Errors
///
/// Returns a [`UsbError`] if the platform cannot watch.
pub fn watch<B: Bus>(bus: &B) -> Result<Watcher<B::Events>, UsbError> {
    Ok(Watcher::new(bus.watch()?))
}

#[cfg(test)]
pub(crate) mod fakes {
    use std::collections::VecDeque;

    use super::super::camera::STILL_IMAGE;
    use super::super::camera::fixtures::summary;
    use super::super::hotplug::RawEvent;
    use super::super::port::fakes::FakePort;
    use super::*;

    /// Configuration descriptor with one complete still-image interface.
    pub(crate) const CONFIG: &[u8] = &[
        9, 4, 2, 0, 3, 6, 1, 1, 0, 7, 5, 0x81, 2, 0, 2, 0, 7, 5, 2, 2, 0, 2, 0, 7, 5, 0x83, 3, 64,
        0, 1,
    ];

    /// A scripted bus.
    pub(crate) struct FakeBus {
        pub(crate) devices: Result<Vec<DeviceSummary>, UsbError>,
        pub(crate) open_error: Option<UsbError>,
        pub(crate) opened_vendor_id: Option<u16>,
        pub(crate) config: Result<Vec<u8>, UsbError>,
        pub(crate) claim_error: Option<UsbError>,
        pub(crate) events: Result<Vec<RawEvent<u8>>, UsbError>,
    }

    impl FakeBus {
        pub(crate) fn with_camera(product_id: u16) -> Self {
            Self {
                devices: Ok(vec![summary(product_id, &[STILL_IMAGE])]),
                open_error: None,
                opened_vendor_id: None,
                config: Ok(CONFIG.to_vec()),
                claim_error: None,
                events: Ok(Vec::new()),
            }
        }
    }

    pub(crate) struct FakeDevice {
        vendor_id: Option<u16>,
        config: Result<Vec<u8>, UsbError>,
        claim_error: Option<UsbError>,
    }

    pub(crate) struct FakeEvents(VecDeque<RawEvent<u8>>);

    impl EventSource for FakeEvents {
        type Id = u8;

        fn next_event(&mut self) -> impl Future<Output = Option<RawEvent<u8>>> + Send {
            std::future::ready(self.0.pop_front())
        }
    }

    impl RawDevice for FakeDevice {
        type Port = FakePort;

        fn vendor_id(&self) -> Option<u16> {
            self.vendor_id
        }

        fn configuration(&self) -> Result<Vec<u8>, UsbError> {
            self.config.clone()
        }

        fn claim(
            self, endpoints: &Endpoints,
        ) -> impl Future<Output = Result<FakePort, UsbError>> + Send {
            std::future::ready(match self.claim_error {
                Some(error) => Err(error),
                None => Ok(FakePort::new(endpoints.max_packet_size.into())),
            })
        }
    }

    impl Bus for FakeBus {
        type Device = FakeDevice;
        type Events = FakeEvents;

        fn devices(&self) -> Result<Vec<DeviceSummary>, UsbError> {
            self.devices.clone()
        }

        fn open(
            &self, _address: &DeviceAddress,
        ) -> impl Future<Output = Result<FakeDevice, UsbError>> + Send {
            std::future::ready(match &self.open_error {
                Some(error) => Err(error.clone()),
                None => Ok(FakeDevice {
                    vendor_id: self.opened_vendor_id,
                    config: self.config.clone(),
                    claim_error: self.claim_error.clone(),
                }),
            })
        }

        fn watch(&self) -> Result<FakeEvents, UsbError> {
            self.events.clone().map(|events| FakeEvents(events.into()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::camera::{Mode, STILL_IMAGE, classify, fixtures::summary};
    use super::super::descriptors::DescriptorError;
    use super::super::hotplug::{CameraEvent, RawEvent};
    use super::fakes::FakeBus;
    use super::*;

    #[test]
    fn lists_only_supported_cameras() {
        let mut bus = FakeBus::with_camera(0x0c34);
        let mut other = summary(0x0c34, &[]);
        other.vendor_id = 1;
        bus.devices = Ok(vec![other, summary(0x0c03, &[])]);
        let cameras = list_cameras(&bus).expect("list");
        assert_eq!(cameras.len(), 1);
        assert_eq!(cameras[0].mode, Mode::Mtp);
    }

    #[test]
    fn list_propagates_enumeration_errors() {
        let mut bus = FakeBus::with_camera(0x0c34);
        bus.devices = Err(UsbError::PermissionDenied);
        assert_eq!(list_cameras(&bus), Err(UsbError::PermissionDenied));
    }

    #[tokio::test]
    async fn opens_the_first_usable_camera() {
        let bus = FakeBus::with_camera(0x0c34);
        assert_eq!(bus.devices_async().await.expect("devices_async").len(), 1);
        let transport = open_first(&bus).await.expect("open");
        assert_eq!(transport.bulk_max_packet_size(), 512);
    }

    #[tokio::test]
    async fn open_first_reports_no_camera_and_wrong_mode() {
        let mut bus = FakeBus::with_camera(0x0c34);
        bus.devices = Ok(vec![]);
        assert_eq!(open_first(&bus).await.err(), Some(UsbError::NoCamera));
        bus.devices = Ok(vec![summary(0x0c03, &[])]);
        let error = open_first(&bus).await.expect_err("wrong mode");
        assert_eq!(error, UsbError::WrongMode(Mode::Mtp));
        bus.devices = Err(UsbError::Busy);
        assert_eq!(open_first(&bus).await.err(), Some(UsbError::Busy));
    }

    #[tokio::test]
    async fn open_selected_disambiguates_and_fails_closed_on_multiple_cameras() {
        let mut first = summary(0x0c34, &[STILL_IMAGE]);
        first.address = DeviceAddress {
            bus: "bus-1".into(),
            address: 1,
        };
        first.usb_port = Some("1-1".into());
        let mut second = summary(0x0c34, &[STILL_IMAGE]);
        second.address = DeviceAddress {
            bus: "bus-2".into(),
            address: 2,
        };
        second.usb_port = Some("2-1".into());
        let mut bus = FakeBus::with_camera(0x0c34);
        bus.devices = Ok(vec![first, second]);

        assert_eq!(
            open_selected(&bus, &UsbFilter::default()).await.err(),
            Some(UsbError::Ambiguous)
        );
        let filter = UsbFilter {
            usb_port: Some("2-1".into()),
            ..UsbFilter::default()
        };
        let transport = open_selected(&bus, &filter).await.expect("selected");
        assert_eq!(transport.bulk_max_packet_size(), 512);

        let mut canon = summary(0x32d2, &[STILL_IMAGE]);
        canon.vendor_id = super::super::camera::CANON_VENDOR_ID;
        canon.usb_port = Some("3-1".into());
        let mut canon_bus = FakeBus::with_camera(0x32d2);
        canon_bus.devices = Ok(vec![canon]);
        let opened = open_selected_with_vendor(&canon_bus, &UsbFilter::default())
            .await
            .expect("canon");
        assert_eq!(opened.vendor, UsbVendor::Canon);
        assert!(!opened.vid_verified);
        assert_eq!(opened.transport.bulk_max_packet_size(), 512);

        bus.devices = Err(UsbError::PermissionDenied);
        assert_eq!(
            open_selected(&bus, &filter).await.err(),
            Some(UsbError::PermissionDenied)
        );
    }

    #[tokio::test]
    async fn open_surfaces_each_failure_stage() {
        let mut bus = FakeBus::with_camera(0x0c34);
        let camera = list_cameras(&bus).expect("list").remove(0);
        let mut mtp = camera.clone();
        mtp.mode = Mode::Mtp;
        assert_eq!(
            open(&bus, &mtp).await.err(),
            Some(UsbError::WrongMode(Mode::Mtp))
        );

        bus.open_error = Some(UsbError::Busy);
        assert_eq!(open(&bus, &camera).await.err(), Some(UsbError::Busy));
        bus.open_error = None;

        bus.config = Err(UsbError::Disconnected);
        assert_eq!(
            open(&bus, &camera).await.err(),
            Some(UsbError::Disconnected)
        );

        bus.config = Ok(vec![]);
        assert_eq!(
            open(&bus, &camera).await.err(),
            Some(UsbError::Descriptor(DescriptorError::NoInterface))
        );
        bus.config = Ok(super::fakes::CONFIG.to_vec());

        bus.claim_error = Some(UsbError::PermissionDenied);
        assert_eq!(
            open(&bus, &camera).await.err(),
            Some(UsbError::PermissionDenied)
        );
    }

    #[tokio::test]
    async fn watches_cameras() {
        let mut bus = FakeBus::with_camera(0x0c34);
        bus.events = Ok(vec![RawEvent::Connected(1, summary(0x0c34, &[]))]);
        let mut watcher = watch(&bus).expect("watch");
        let arrived = classify(&summary(0x0c34, &[])).expect("camera");
        assert_eq!(watcher.next().await, Some(CameraEvent::Arrived(arrived)));
        assert_eq!(watcher.next().await, None);

        bus.events = Err(UsbError::Other("no hotplug".into()));
        assert_eq!(
            watch(&bus).err(),
            Some(UsbError::Other("no hotplug".into()))
        );
    }

    #[tokio::test]
    async fn open_verifies_opened_vendor_id_before_claim() {
        use super::fakes::{FakeDevice, FakeEvents};

        struct DefaultVidDevice(FakeDevice);

        impl RawDevice for DefaultVidDevice {
            type Port = <FakeDevice as RawDevice>::Port;

            fn configuration(&self) -> Result<Vec<u8>, UsbError> {
                self.0.configuration()
            }

            fn claim(
                self, endpoints: &Endpoints,
            ) -> impl Future<Output = Result<Self::Port, UsbError>> + Send {
                self.0.claim(endpoints)
            }
        }

        struct DefaultVidBus(FakeBus);

        impl Bus for DefaultVidBus {
            type Device = DefaultVidDevice;
            type Events = FakeEvents;

            fn devices(&self) -> Result<Vec<DeviceSummary>, UsbError> {
                self.0.devices()
            }

            async fn open(&self, address: &DeviceAddress) -> Result<DefaultVidDevice, UsbError> {
                self.0.open(address).await.map(DefaultVidDevice)
            }

            fn watch(&self) -> Result<FakeEvents, UsbError> {
                self.0.watch()
            }
        }

        // Default `RawDevice::vendor_id()` returns `None` (`vid_verified == false`).
        let default_bus = DefaultVidBus(FakeBus::with_camera(0x0c34));
        assert!(default_bus.watch().is_ok());
        let opened_default = open_selected_with_vendor(&default_bus, &UsbFilter::default())
            .await
            .expect("default vid");
        assert_eq!(opened_default.vendor, UsbVendor::Sony);
        assert!(!opened_default.vid_verified);

        // Matching opened vendor ID sets `vid_verified == true`.
        let mut canon = summary(0x32d2, &[STILL_IMAGE]);
        canon.vendor_id = super::super::camera::CANON_VENDOR_ID;
        let mut matching_bus = FakeBus::with_camera(0x32d2);
        matching_bus.devices = Ok(vec![canon.clone()]);
        matching_bus.opened_vendor_id = Some(super::super::camera::CANON_VENDOR_ID);
        let opened_match = open_selected_with_vendor(&matching_bus, &UsbFilter::default())
            .await
            .expect("matching vid");
        assert_eq!(opened_match.vendor, UsbVendor::Canon);
        assert!(opened_match.vid_verified);
        assert_eq!(opened_match.transport.bulk_max_packet_size(), 512);

        // Mismatched opened vendor ID fails closed with `Disconnected` before `configuration`
        // or `claim` runs.
        let mut mismatched_bus = FakeBus::with_camera(0x32d2);
        mismatched_bus.devices = Ok(vec![canon]);
        mismatched_bus.opened_vendor_id = Some(super::super::camera::NIKON_VENDOR_ID);
        mismatched_bus.config = Err(UsbError::PermissionDenied);
        mismatched_bus.claim_error = Some(UsbError::Busy);
        assert_eq!(
            open_selected_with_vendor(&mismatched_bus, &UsbFilter::default())
                .await
                .err(),
            Some(SelectVendorError::Usb(UsbError::Disconnected))
        );
        let camera = list_cameras(&mismatched_bus).expect("list").remove(0);
        assert_eq!(
            open(&mismatched_bus, &camera).await.err(),
            Some(UsbError::Disconnected)
        );
    }
}
