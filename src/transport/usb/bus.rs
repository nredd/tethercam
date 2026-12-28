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

/// Open `camera` as a PTP transport.
///
/// # Errors
///
/// [`UsbError::WrongMode`] for a camera in MTP or Mass Storage mode, [`UsbError::Descriptor`]
/// when it has no usable still-image interface, and any error from the bus.
pub async fn open<B: Bus>(
    bus: &B, camera: &CameraInfo,
) -> Result<UsbTransport<<B::Device as RawDevice>::Port>, UsbError> {
    camera.check_mode()?;
    let device = bus.open(&camera.address).await?;
    let endpoints = select(&device.configuration()?)?;
    Ok(UsbTransport::new(device.claim(&endpoints).await?))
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

/// Open the sole distinct camera matching `filter`, returning both its classified [`UsbVendor`]
/// and opened PTP transport.
///
/// # Errors
///
/// [`SelectVendorError::Ambiguous`] with the candidate count from the single enumeration when
/// more than one distinct candidate matches, or [`SelectVendorError::Usb`] wrapping
/// [`UsbError::NoCamera`], [`UsbError::WrongMode`], or any error from [`open`].
pub(crate) async fn open_selected_with_vendor<B: Bus>(
    bus: &B, filter: &UsbFilter,
) -> Result<(UsbVendor, UsbTransport<<B::Device as RawDevice>::Port>), SelectVendorError> {
    let cameras = list_cameras_with_vendor(bus)
        .await
        .map_err(SelectVendorError::Usb)?;
    let (vendor, camera) = select_with_vendor(&cameras, filter)?;
    let transport = open(bus, camera).await.map_err(SelectVendorError::Usb)?;
    Ok((*vendor, transport))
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
        .map(|(_, transport)| transport)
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
        pub(crate) config: Result<Vec<u8>, UsbError>,
        pub(crate) claim_error: Option<UsbError>,
        pub(crate) events: Result<Vec<RawEvent<u8>>, UsbError>,
    }

    impl FakeBus {
        pub(crate) fn with_camera(product_id: u16) -> Self {
            Self {
                devices: Ok(vec![summary(product_id, &[STILL_IMAGE])]),
                open_error: None,
                config: Ok(CONFIG.to_vec()),
                claim_error: None,
                events: Ok(Vec::new()),
            }
        }
    }

    pub(crate) struct FakeDevice {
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
        let error = open_first(&bus).await.err().expect("wrong mode");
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
        let (vendor, canon_transport) =
            open_selected_with_vendor(&canon_bus, &UsbFilter::default())
                .await
                .expect("canon");
        assert_eq!(vendor, UsbVendor::Canon);
        assert_eq!(canon_transport.bulk_max_packet_size(), 512);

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
}
