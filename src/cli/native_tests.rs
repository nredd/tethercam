//! Native factory wiring through the existing fake bus, never real enumeration or USB I/O.
//!
//! References:
//! - `docs/architecture.md`, CLI and supervisor contract

use std::time::Duration;

use super::*;
use crate::cli::{Command, Options, dispatch_runtime};
use crate::config::{Config, Secret};
use crate::ptp::session::SessionConfig;
use crate::supervisor::testing::{LogCapture, jpeg};
use crate::supervisor::{OpenError, UsbBusFactory, VendorFactory, sanitize_usb_error};
use crate::transport::usb::bus::fakes::FakeBus;
use crate::transport::usb::camera::{
    CANON_VENDOR_ID, DeviceAddress, FUJIFILM_VENDOR_ID, NIKON_VENDOR_ID, STILL_IMAGE,
    fixtures::summary,
};
use crate::transport::usb::{BusSpeed, DescriptorError, Mode, UsbError, UsbVendor};

fn serial_filter(serial: &str) -> UsbFilter {
    UsbFilter {
        serial: Some(Secret::new(serial.into())),
        ..UsbFilter::default()
    }
}

#[test]
fn sanitizes_every_native_error_without_retaining_untrusted_text() {
    for (error, expected) in [
        (UsbError::PermissionDenied, OpenError::Permission),
        (UsbError::WrongMode(Mode::MassStorage), OpenError::Mode),
        (UsbError::Busy, OpenError::Busy),
        (UsbError::NoCamera, OpenError::Disconnected),
        (UsbError::Disconnected, OpenError::Disconnected),
        (UsbError::Ambiguous, OpenError::Ambiguous),
        (
            UsbError::Descriptor(DescriptorError::Malformed),
            OpenError::Discovery,
        ),
        (
            UsbError::Other("synthetic-do-not-log-serial-or-path".into()),
            OpenError::Discovery,
        ),
    ] {
        assert_eq!(sanitize_usb_error(&error), expected);
    }
}

#[tokio::test]
async fn concrete_fake_bus_covers_selection_opening_and_real_packet_geometry() {
    let mut bus = FakeBus::with_camera(0x0c34);
    bus.devices = Ok(Vec::new());
    assert!(
        UsbBusFactory::new(bus, UsbFilter::default())
            .connect()
            .await
            .unwrap()
            .is_none()
    );
    let mut bus = FakeBus::with_camera(0x0c34);
    bus.devices = Err(UsbError::PermissionDenied);
    assert_eq!(
        UsbBusFactory::new(bus, UsbFilter::default())
            .connect()
            .await
            .err(),
        Some(OpenError::Permission)
    );
    assert_eq!(
        UsbBusFactory::new(FakeBus::with_camera(0x0c03), UsbFilter::default())
            .connect()
            .await
            .err(),
        Some(OpenError::Mode)
    );
    assert!(
        UsbBusFactory::new(
            FakeBus::with_camera(0x0c34),
            serial_filter("synthetic-absent")
        )
        .connect()
        .await
        .unwrap()
        .is_none()
    );
    let mut bus = FakeBus::with_camera(0x0c34);
    bus.open_error = Some(UsbError::Busy);
    assert_eq!(
        UsbBusFactory::new(bus, UsbFilter::default())
            .connect()
            .await
            .err(),
        Some(OpenError::Busy)
    );
    let mut factory = UsbBusFactory::new(FakeBus::with_camera(0x0c34), serial_filter("SERIAL0000"));
    let opened = factory.connect().await.unwrap().unwrap();
    assert_eq!(opened.vendor(), UsbVendor::Sony);
    assert!(!opened.vid_verified());
    let camera = opened.into_inner();
    assert_eq!(camera.bulk_max_packet_size(), 512);
    let session = factory.session(camera, SessionConfig::default(), std::time::Instant::now);
    let camera = factory.recover(session);
    factory.release(camera); // no session was opened by the factory
    factory.pause(Duration::ZERO).await;
    let mut bus = FakeBus::with_camera(0x0c34);
    *bus.config.as_mut().unwrap().get_mut(14).unwrap() = 4; // 1024-byte USB 3 bulk endpoint
    let mut factory = UsbBusFactory::new(bus, UsbFilter::default());
    let opened = factory.connect().await.unwrap().unwrap();
    assert_eq!(opened.vendor(), UsbVendor::Sony);
    let camera = opened.into_inner();
    assert_eq!(camera.bulk_max_packet_size(), 1024);
    factory.release(camera);

    // Disambiguating by usb_port via config selects the exact device.
    let mut first = summary(0x0c34, &[STILL_IMAGE]);
    first.address = DeviceAddress {
        bus: "bus-1".into(),
        address: 1,
    };
    first.serial = Some("SYNTHETIC-SER-A".into());
    first.usb_port = Some("1-1".into());
    let mut second = summary(0x0c34, &[STILL_IMAGE]);
    second.address = DeviceAddress {
        bus: "bus-2".into(),
        address: 2,
    };
    second.serial = Some("SYNTHETIC-SER-B".into());
    second.usb_port = Some("2-1".into());
    let mut cfg = Config::generate().unwrap();
    cfg.camera.vendor_id = Some("054c".into());
    cfg.camera.product_id = Some("0c34".into());
    cfg.camera.usb_port = Some("2-1".into());
    cfg.camera.serial = Some(Secret::new("SYNTHETIC-SER-B".into()));
    let filter = filter_from_config(&cfg);
    let mut multi_bus = FakeBus::with_camera(0x0c34);
    multi_bus.devices = Ok(vec![first, second]);
    let mut factory = UsbBusFactory::new(multi_bus, filter);
    let opened = factory.connect().await.unwrap().unwrap();
    assert_eq!(opened.vendor(), UsbVendor::Sony);
    factory.release(opened.into_inner());
}

#[test]
fn ambiguous_usb_candidates_fail_closed_and_log_count_only() {
    let mut first = summary(0x0c34, &[STILL_IMAGE]);
    first.address = DeviceAddress {
        bus: "bus-1".into(),
        address: 1,
    };
    first.serial = Some("SYNTHETIC-SER-A".into());
    first.usb_port = Some("1-1".into());
    let mut second = summary(0x0c34, &[STILL_IMAGE]);
    second.address = DeviceAddress {
        bus: "bus-2".into(),
        address: 2,
    };
    second.serial = Some("SYNTHETIC-SER-B".into());
    second.usb_port = Some("2-1".into());
    let mut multi_bus = FakeBus::with_camera(0x0c34);
    multi_bus.devices = Ok(vec![first, second]);
    let logs = LogCapture::new();
    let dispatch = logs.dispatch();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let outcome = tracing::dispatcher::with_default(&dispatch, || {
        let mut factory = UsbBusFactory::new(multi_bus, UsbFilter::default());
        runtime.block_on(factory.connect())
    });
    assert_eq!(outcome.err(), Some(OpenError::Ambiguous));
    let log_text = logs.text();
    assert!(
        log_text.contains(r#"event="usb_ambiguous_cameras" candidates=2"#),
        "{log_text}"
    );
    assert!(!log_text.contains("SYNTHETIC-SER"), "{log_text}");
}

struct RowFailure;
impl Write for RowFailure {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.starts_with(b"Camera ") {
            Err(std::io::Error::other("synthetic row write failure"))
        } else {
            Ok(bytes.len())
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn reports_modes_not_identifiers_and_propagates_each_output_failure() {
    let mut bus = FakeBus::with_camera(0x0c34);
    bus.devices = Ok(vec![summary(0x0c03, &[]), summary(0x0c34, &[STILL_IMAGE])]);
    let mut bytes = Vec::new();
    report(&bus, &mut bytes).unwrap();
    let text = String::from_utf8(bytes).unwrap();
    assert!(text.contains("Detected cameras: 2"));
    assert!(text.contains("MTP"));
    assert!(text.contains("PC Remote"));
    assert!(!text.contains("SERIAL0000"));
    assert!(!text.contains("bus-1"));
    let mut full: &mut [u8] = &mut [];
    assert!(report(&bus, &mut full).is_err());
    assert!(report(&bus, &mut RowFailure).is_err());
    RowFailure.flush().unwrap();
    bus.devices = Err(UsbError::Other("synthetic-private-error".into()));
    assert!(report(&bus, &mut Vec::new()).is_err());
}

fn dispatch(
    options: &Options, cfg: &Config, out: &mut dyn Write, bus: FakeBus,
) -> Result<(), Error> {
    dispatch_runtime(
        options,
        cfg,
        out,
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build(),
        bus,
    )
}

#[test]
fn dispatcher_uses_the_injected_bus_and_simulation_never_enumerates_it() {
    let cfg = Config::generate().unwrap();
    let mut options = Options {
        command: Command::Help,
        config: None,
        simulate: None,
        backend: None,
        no_discovery: true,
        report: false,
    };
    let mut out = Vec::new();
    dispatch(&options, &cfg, &mut out, FakeBus::with_camera(0x0c34)).unwrap();
    options.command = Command::Probe;
    let mut bus = FakeBus::with_camera(0x0c34);
    bus.open_error = Some(UsbError::PermissionDenied);
    assert!(dispatch(&options, &cfg, &mut out, bus).is_err());
    let mut bus = FakeBus::with_camera(0x0c34);
    bus.devices = Err(UsbError::Busy);
    assert!(dispatch(&options, &cfg, &mut out, bus).is_err());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("synthetic.jpg");
    std::fs::write(&path, jpeg(32, 32)).unwrap();
    options.simulate = Some(path.clone());
    let mut bus = FakeBus::with_camera(0x0c34);
    bus.devices = Err(UsbError::Other(
        "simulation must never enumerate this bus".into(),
    ));
    dispatch(&options, &cfg, &mut out, bus).unwrap();
    std::fs::write(&path, b"invalid JPEG").unwrap();
    assert!(dispatch(&options, &cfg, &mut out, FakeBus::with_camera(0x0c34)).is_err());
    std::fs::remove_file(&path).unwrap();
    assert!(dispatch(&options, &cfg, &mut out, FakeBus::with_camera(0x0c34)).is_err());
}

fn assert_every_prefix_fails(bus: &FakeBus, filter: &UsbFilter) -> String {
    let mut full = Vec::new();
    list(bus, filter, &mut full).unwrap();
    for len in 0..full.len() {
        let mut sink = vec![0_u8; len];
        let mut writer = sink.as_mut_slice();
        assert!(list(bus, filter, &mut writer).is_err(), "len={len}");
    }
    String::from_utf8(full).unwrap()
}

#[test]
fn the_usb_listing_sanitizes_zero_one_and_multiple_devices() {
    // 0 devices (empty bus and non-Sony device filtered out).
    let mut non_sony = summary(0x0c34, &[STILL_IMAGE]);
    non_sony.vendor_id = 0x1234;
    let mut bus = FakeBus::with_camera(0x0c34);
    bus.devices = Ok(vec![non_sony]);
    let zero = assert_every_prefix_fails(&bus, &UsbFilter::default());
    assert!(zero.contains("Detected cameras: 0"), "{zero}");
    assert!(zero.contains("`camera_serial`"), "{zero}");
    assert!(!zero.contains("SERIAL0000"), "{zero}");

    // 1 device with unprintable product/port sanitized, and missing port/bus fallbacks.
    let mut sanitized_dev = summary(0x0c34, &[STILL_IMAGE]);
    sanitized_dev.usb_port = Some("2-1\x1b[31m\u{202E}".into());
    sanitized_dev.product = Some("ILCE\n\t7M3\u{200B}".into());
    bus.devices = Ok(vec![sanitized_dev]);
    let one = assert_every_prefix_fails(&bus, &UsbFilter::default());
    assert!(one.contains("Detected cameras: 1"), "{one}");
    assert!(one.contains("1  usb  054c:0c34  port=2-1?[31m?"), "{one}");
    assert!(one.contains("ILCE??7M3?"), "{one}");
    assert!(one.contains("mode=PC Remote"), "{one}");
    assert!(!one.contains("SERIAL0000"), "{one}");
    assert!(!one.contains('\x1b'), "{one}");

    let mut fallback_bus = summary(0x0c34, &[STILL_IMAGE]);
    fallback_bus.usb_port = None;
    fallback_bus.product = None;
    let mut unknown_loc = summary(0x0c03, &[]);
    unknown_loc.address = DeviceAddress {
        bus: "   ".into(),
        address: 9,
    };
    unknown_loc.usb_port = None;
    unknown_loc.product = Some("   ".into());
    bus.devices = Ok(vec![fallback_bus, unknown_loc]);
    let multi = assert_every_prefix_fails(&bus, &UsbFilter::default());
    assert!(multi.contains("Detected cameras: 2"), "{multi}");
    assert!(
        multi.contains("bus=bus-1  unknown  mode=PC Remote"),
        "{multi}"
    );
    assert!(multi.contains("port=unknown  unknown  mode=MTP"), "{multi}");
    assert!(multi.contains("Multiple cameras detected"), "{multi}");
    assert!(!multi.contains("SERIAL0000"), "{multi}");
}

#[test]
fn the_usb_listing_marks_filtered_matches_and_dispatches() {
    let mut first = summary(0x0c34, &[STILL_IMAGE]);
    first.address = DeviceAddress {
        bus: "bus-1".into(),
        address: 1,
    };
    first.usb_port = Some("1-1".into());
    first.serial = Some("SYNTHETIC-SER-1".into());
    let mut second = summary(0x0c03, &[]);
    second.address = DeviceAddress {
        bus: "bus-2".into(),
        address: 2,
    };
    second.usb_port = Some("2-1".into());
    second.serial = Some("SYNTHETIC-SER-2".into());
    let mut bus = FakeBus::with_camera(0x0c34);
    bus.devices = Ok(vec![first, second]);

    let exact_port = UsbFilter {
        usb_port: Some("1-1".into()),
        ..UsbFilter::default()
    };
    let filtered_one = assert_every_prefix_fails(&bus, &exact_port);
    assert!(
        filtered_one.contains(
            "1  usb  054c:0c34  port=1-1  ILCE-0000  mode=PC Remote  vendor=sony  (selected)"
        ),
        "{filtered_one}"
    );
    assert!(
        !filtered_one.contains("mode=MTP  vendor=sony  (selected)"),
        "{filtered_one}"
    );
    assert!(!filtered_one.contains("SYNTHETIC-SER"), "{filtered_one}");

    // Duplicate enumeration of the exact same bus address is one distinct match, not ambiguous.
    let mut dup_bus = FakeBus::with_camera(0x0c34);
    let mut dup_first = summary(0x0c34, &[STILL_IMAGE]);
    dup_first.address = DeviceAddress {
        bus: "bus-1".into(),
        address: 1,
    };
    dup_first.usb_port = Some("1-1".into());
    dup_bus.devices = Ok(vec![dup_first.clone(), dup_first]);
    let dup_text = assert_every_prefix_fails(&dup_bus, &exact_port);
    assert!(!dup_text.contains("matches 2 devices"), "{dup_text}");

    let broad_vid = UsbFilter {
        vendor_id: Some(0x054c),
        ..UsbFilter::default()
    };
    let filtered_many = assert_every_prefix_fails(&bus, &broad_vid);
    assert!(
        filtered_many.contains("matches 2 devices"),
        "{filtered_many}"
    );

    let absent = UsbFilter {
        usb_port: Some("9-9".into()),
        ..UsbFilter::default()
    };
    let no_match_text = assert_every_prefix_fails(&bus, &absent);
    assert!(
        no_match_text.contains("matches none of these devices"),
        "{no_match_text}"
    );

    bus.devices = Err(UsbError::Busy);
    assert!(list(&bus, &UsbFilter::default(), &mut Vec::new()).is_err());

    let options = Options {
        command: Command::Cameras {
            describe: true,
            backend: None,
        },
        config: None,
        simulate: None,
        backend: None,
        no_discovery: false,
        report: false,
    };
    let mut out = Vec::new();
    let bus = FakeBus::with_camera(0x0c34);
    dispatch(&options, &Config::generate().unwrap(), &mut out, bus).unwrap();
    assert!(
        String::from_utf8(out)
            .unwrap()
            .contains("Detected cameras: 1")
    );
}

#[tokio::test]
async fn native_lists_reports_connects_and_dispatches_canon_nikon_and_fujifilm() {
    let mut canon = summary(0x32d2, &[STILL_IMAGE]);
    canon.vendor_id = CANON_VENDOR_ID;
    canon.address = DeviceAddress {
        bus: "bus-1".into(),
        address: 2,
    };
    canon.product = Some("EOS R5".into());
    canon.usb_port = Some("1-2".into());

    let mut nikon = summary(0x044c, &[STILL_IMAGE]);
    nikon.vendor_id = NIKON_VENDOR_ID;
    nikon.address = DeviceAddress {
        bus: "bus-1".into(),
        address: 3,
    };
    nikon.product = Some("Z8".into());
    nikon.usb_port = Some("1-3".into());

    let mut fuji = summary(0x02a0, &[STILL_IMAGE]);
    fuji.vendor_id = FUJIFILM_VENDOR_ID;
    fuji.address = DeviceAddress {
        bus: "bus-1".into(),
        address: 4,
    };
    fuji.product = Some("X-T5".into());
    fuji.usb_port = Some("1-4".into());

    let mut bus = FakeBus::with_camera(0x0c34);
    bus.devices = Ok(vec![canon.clone(), nikon.clone(), fuji.clone()]);

    let listed = assert_every_prefix_fails(&bus, &UsbFilter::default());
    assert!(
        listed.contains("04a9:32d2  port=1-2  EOS R5  mode=PC Remote  vendor=canon"),
        "{listed}"
    );
    assert!(
        listed.contains("04b0:044c  port=1-3  Z8  mode=PC Remote  vendor=nikon"),
        "{listed}"
    );
    assert!(
        listed.contains("04cb:02a0  port=1-4  X-T5  mode=PC Remote  vendor=fujifilm"),
        "{listed}"
    );

    let mut rep = Vec::new();
    report(&bus, &mut rep).unwrap();
    let rep_text = String::from_utf8(rep).unwrap();
    assert!(
        rep_text.contains("Camera 1: canon USB mode PC Remote"),
        "{rep_text}"
    );
    assert!(
        rep_text.contains("Camera 2: nikon USB mode PC Remote"),
        "{rep_text}"
    );
    assert!(
        rep_text.contains("Camera 3: fujifilm USB mode PC Remote"),
        "{rep_text}"
    );

    for (vid, expected_vendor) in [
        (CANON_VENDOR_ID, UsbVendor::Canon),
        (NIKON_VENDOR_ID, UsbVendor::Nikon),
        (FUJIFILM_VENDOR_ID, UsbVendor::Fujifilm),
    ] {
        let mut bus = FakeBus::with_camera(0x0c34);
        bus.devices = Ok(vec![canon.clone(), nikon.clone(), fuji.clone()]);
        let filter = UsbFilter {
            vendor_id: Some(vid),
            ..UsbFilter::default()
        };
        let mut factory = UsbBusFactory::new(bus, filter);
        let opened = factory.connect().await.unwrap().unwrap();
        assert_eq!(opened.vendor(), expected_vendor);
        factory.release(opened.into_inner());
    }

    let unknown = CameraInfo {
        address: DeviceAddress {
            bus: "bus-1".into(),
            address: 9,
        },
        vendor_id: 0x1234,
        product_id: 0x5678,
        mode: Mode::PcRemote,
        product: None,
        serial: None,
        usb_port: None,
        speed: BusSpeed::High,
    };
    assert_eq!(vendor_label(&unknown), "unknown");
}

#[test]
fn cli_cameras_dispatch_lists_all_recognized_usb_vendors() {
    let mut canon = summary(0x32d2, &[STILL_IMAGE]);
    canon.vendor_id = CANON_VENDOR_ID;
    let mut nikon = summary(0x044c, &[STILL_IMAGE]);
    nikon.vendor_id = NIKON_VENDOR_ID;
    nikon.address.address = 8;
    let mut fuji = summary(0x02a0, &[STILL_IMAGE]);
    fuji.vendor_id = FUJIFILM_VENDOR_ID;
    fuji.address.address = 9;
    let mut bus = FakeBus::with_camera(0x0c34);
    bus.devices = Ok(vec![canon, nikon, fuji]);

    let options = Options {
        command: Command::Cameras {
            describe: false,
            backend: None,
        },
        config: None,
        simulate: None,
        backend: None,
        no_discovery: false,
        report: false,
    };
    let mut out = Vec::new();
    dispatch(&options, &Config::generate().unwrap(), &mut out, bus).unwrap();
    let cli_out = String::from_utf8(out).unwrap();
    assert!(cli_out.contains("Detected cameras: 3"), "{cli_out}");
    assert!(cli_out.contains("vendor=canon"), "{cli_out}");
    assert!(cli_out.contains("vendor=nikon"), "{cli_out}");
    assert!(cli_out.contains("vendor=fujifilm"), "{cli_out}");
}
