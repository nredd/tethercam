//! Synthetic host diagnostics; no physical USB access or daemon installation.
//!
//! References:
//! - `docs/architecture.md`, CLI and supervisor contract

#[cfg(unix)]
#[tokio::test]
async fn signal_registration_failures_are_reported_before_serving() {
    use super::diagnostics::Signals;
    use tokio::signal::unix::{SignalKind, signal};
    assert!(
        Signals::from_signals(
            Err(std::io::Error::other("synthetic")),
            signal(SignalKind::terminate())
        )
        .is_err()
    );
    assert!(
        Signals::from_signals(
            signal(SignalKind::interrupt()),
            Err(std::io::Error::other("synthetic"))
        )
        .is_err()
    );
}

use super::Error;
use super::diagnostics::*;
use crate::config::Config;
use std::mem::discriminant as kind;
use std::net::TcpListener;

#[test]
fn levels_and_clock_fail_closed() {
    let cfg = Config::generate().unwrap();
    assert!(
        local_discovery(
            &cfg,
            Err(std::io::Error::other(
                "synthetic interface enumeration failure"
            ))
        )
        .is_err()
    );
    for (name, level) in [
        ("error", tracing::Level::ERROR),
        ("warn", tracing::Level::WARN),
        ("info", tracing::Level::INFO),
        ("debug", tracing::Level::DEBUG),
        ("trace", tracing::Level::TRACE),
    ] {
        assert_eq!(super::diagnostics::level(name), level);
    }
    let mut cfg = Config::generate().unwrap();
    cfg.rtsp_address = "127.0.0.1".parse().unwrap();
    cfg.onvif_address = cfg.rtsp_address;
    assert_eq!(kind(&check_host(&cfg, 0).unwrap_err()), kind(&Error::Clock));
    assert_eq!(
        kind(&check_host(&cfg, i64::MAX).unwrap_err()),
        kind(&Error::Clock)
    );
    let first = TcpListener::bind("127.0.0.1:0").unwrap();
    let second = TcpListener::bind("127.0.0.1:0").unwrap();
    cfg.rtsp_port = first.local_addr().unwrap().port();
    cfg.onvif_port = second.local_addr().unwrap().port();
    assert_eq!(
        kind(&check_host(&cfg, 1_900_000_000).unwrap_err()),
        kind(&Error::Ports)
    );
    cfg.rtsp_port = 0;
    assert_eq!(
        kind(&check_host(&cfg, 1_900_000_000).unwrap_err()),
        kind(&Error::Ports)
    );
    cfg.onvif_port = 0;
    check_host(&cfg, 1_900_000_000).unwrap();

    // Holding pre-check listeners from one slot blocks a conflicting bind on another slot until
    // those sockets are released.
    let mut slot0 = cfg;
    slot0.rtsp_port = 0;
    slot0.onvif_port = 0;
    let held = check_host_listeners(&slot0, 1_900_000_000).unwrap();
    let mut slot1 = slot0.clone();
    slot1.rtsp_port = held.0.local_addr().unwrap().port();
    assert_eq!(
        kind(&check_host_listeners(&slot1, 1_900_000_000).unwrap_err()),
        kind(&Error::Ports)
    );
    drop(held);
    check_host(&slot1, 1_900_000_000).unwrap();
}

fn interface(name: &str, ip: &str, up: bool) -> if_addrs::Interface {
    let address: std::net::IpAddr = ip.parse().unwrap();
    let addr = match address {
        std::net::IpAddr::V4(ip) => if_addrs::IfAddr::V4(if_addrs::Ifv4Addr {
            ip,
            prefixlen: 24,
            netmask: "255.255.255.0".parse().unwrap(),
            broadcast: None,
        }),
        std::net::IpAddr::V6(ip) => if_addrs::IfAddr::V6(if_addrs::Ifv6Addr {
            ip,
            prefixlen: 64,
            netmask: "ffff:ffff:ffff:ffff::".parse().unwrap(),
            broadcast: None,
        }),
    };
    if_addrs::Interface {
        name: name.into(),
        addr,
        index: Some(1),
        oper_status: if up {
            if_addrs::IfOperStatus::Up
        } else {
            if_addrs::IfOperStatus::Down
        },
        is_p2p: false,
        #[cfg(windows)]
        adapter_name: "synthetic".into(),
    }
}

#[test]
fn unnamed_discovery_skips_loopback_and_ipv4_link_local_unless_asked_for() {
    let mut cfg = Config::generate().unwrap();
    let interfaces = vec![
        interface("lo", "127.0.0.1", true),
        interface("ll", "169.254.7.7", true),
        interface("test0", "192.0.2.1", true),
        interface("lo6", "::1", true),
    ];
    let addrs = |cfg: &Config| {
        discovery(cfg, interfaces.clone())
            .unwrap()
            .interfaces()
            .iter()
            .map(|i| i.addr.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(addrs(&cfg), ["192.0.2.1"]);
    cfg.interface = Some("lo".into());
    assert_eq!(addrs(&cfg), ["127.0.0.1"]);
    cfg.interface = Some("ll".into());
    assert_eq!(addrs(&cfg), ["169.254.7.7"]);
    cfg.interface = None;
    cfg.onvif_address = "127.0.0.1".parse().unwrap();
    assert_eq!(addrs(&cfg), ["127.0.0.1"]);
    cfg.onvif_address = "::1".parse().unwrap();
    assert_eq!(addrs(&cfg), ["::1"]);
    cfg.onvif_address = "::".parse().unwrap();
    let mut v6 = interfaces.clone();
    v6.push(interface("v6", "2001:db8::1", true));
    assert_eq!(
        discovery(&cfg, v6)
            .unwrap()
            .interfaces()
            .iter()
            .map(|i| i.addr.to_string())
            .collect::<Vec<_>>(),
        ["2001:db8::1"]
    );
    // Nothing usable yet is not fatal: discovery waits for the watch to find an interface.
    let only_unusable = vec![interface("lo", "127.0.0.1", true)];
    cfg.onvif_address = "0.0.0.0".parse().unwrap();
    let idle = discovery(&cfg, only_unusable).unwrap();
    assert_eq!(idle.interfaces().len(), 0);
}

#[test]
fn point_to_point_tunnels_are_skipped_unless_named() {
    let mut tunnel = interface("utun4", "198.51.100.2", true);
    tunnel.is_p2p = true;
    let all = vec![tunnel, interface("test0", "192.0.2.1", true)];
    let mut cfg = Config::generate().unwrap();
    let served = |cfg: &Config| discovery(cfg, all.clone()).unwrap().interfaces().len();
    assert_eq!(served(&cfg), 1);
    cfg.interface = Some("utun4".into());
    assert_eq!(served(&cfg), 1);
}

static HOST: std::sync::Mutex<Option<Vec<(&str, &str)>>> = std::sync::Mutex::new(None);

fn fake_host() -> std::io::Result<Vec<if_addrs::Interface>> {
    HOST.lock()
        .unwrap()
        .as_ref()
        .map(|list| list.iter().map(|(n, ip)| interface(n, ip, true)).collect())
        .ok_or_else(|| std::io::Error::other("synthetic enumeration failure"))
}

#[test]
fn the_watch_reapplies_the_startup_selection_to_each_enumeration() {
    let cfg = Config::generate().unwrap();
    let watch = interface_watch(&cfg, fake_host);
    *HOST.lock().unwrap() = Some(vec![("lo", "127.0.0.1"), ("test0", "192.0.2.1")]);
    assert_eq!(watch.poll().unwrap().len(), 1, "loopback is still skipped");
    *HOST.lock().unwrap() = None;
    assert!(watch.poll().is_none(), "a failed enumeration keeps the set");
}

#[test]
fn discovery_announces_and_matches_device_scopes() {
    use crate::onvif::discovery::{Engine, SystemEntropy};
    use std::time::Instant;

    let cfg = Config::generate().unwrap();
    let discovery = discovery(&cfg, vec![interface("test0", "192.0.2.1", true)]).unwrap();
    let scopes = [
        "onvif://www.onvif.org/Profile/Streaming",
        "onvif://www.onvif.org/type/video_encoder",
        "onvif://www.onvif.org/name/USB%20camera%20bridge",
        "onvif://www.onvif.org/hardware/tethercam",
    ];
    let model = crate::supervisor::model(&cfg, (640, 480), None).unwrap();
    let ctx = crate::onvif::service::Context {
        model: &model,
        local: "192.0.2.1:8080".parse().unwrap(),
        now: 0,
        snapshot: true,
        events: false,
        ptz: None,
        imaging: None,
        authenticated: true,
        network_interface: None,
    };
    let op = crate::onvif::soap::Element {
        namespace: Some(crate::onvif::soap::NS_DEVICE.into()),
        name: "GetScopes".into(),
        text: String::new(),
        attributes: vec![],
        children: vec![],
    };
    let response = crate::onvif::device::handle(&op, &ctx).unwrap();
    for scope in scopes {
        assert!(response.contains(scope));
    }
    assert_eq!(response.matches("<tt:ScopeItem>").count(), scopes.len());
    let mut engine = Engine::new(discovery, SystemEntropy::default());
    let now = Instant::now();
    for hello in engine.hello(now) {
        let xml = String::from_utf8(hello.payload).unwrap();
        for scope in scopes {
            assert!(xml.contains(scope), "missing {scope} in {xml}");
        }
    }
    for (n, scope) in scopes.iter().enumerate() {
        let probe = format!(
            r#"<e:Envelope xmlns:e="http://www.w3.org/2003/05/soap-envelope" xmlns:w="http://schemas.xmlsoap.org/ws/2004/08/addressing" xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery"><e:Header><w:MessageID>uuid:11111111-2222-3333-4444-{n:012}</w:MessageID><w:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</w:To><w:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</w:Action></e:Header><e:Body><d:Probe><d:Scopes>{scope}</d:Scopes></d:Probe></e:Body></e:Envelope>"#
        );
        let response = engine
            .handle(now, "192.0.2.2:1234".parse().unwrap(), probe.as_bytes())
            .unwrap();
        let xml = String::from_utf8(response.payload).unwrap();
        for expected in scopes {
            assert!(xml.contains(expected));
        }
    }
}

#[test]
fn discovery_uses_only_selected_local_interfaces_and_stored_identity() {
    let mut cfg = Config::generate().unwrap();
    let interfaces = vec![
        interface("test0", "192.0.2.1", true),
        interface("test1", "192.0.2.2", true),
        interface("lo0", "127.0.0.1", true),
        interface("down", "192.0.2.3", false),
        interface("v6", "2001:db8::1", true),
    ];
    let result = discovery(&cfg, interfaces.clone()).unwrap();
    assert_eq!(result.interfaces().len(), 2);
    cfg.interface = Some("test1".into());
    assert_eq!(
        discovery(&cfg, interfaces.clone()).unwrap().interfaces()[0]
            .addr
            .to_string(),
        "192.0.2.2"
    );
    cfg.interface = None;
    cfg.onvif_address = "192.0.2.1".parse().unwrap();
    assert_eq!(
        discovery(&cfg, interfaces.clone())
            .unwrap()
            .interfaces()
            .len(),
        1
    );
    cfg.onvif_address = "2001:db8::1".parse().unwrap();
    assert_eq!(
        discovery(&cfg, interfaces.clone())
            .unwrap()
            .interfaces()
            .len(),
        1
    );
    cfg.interface = Some("absent".into());
    let none = discovery(&cfg, interfaces).unwrap();
    assert_eq!(none.interfaces().len(), 0);
    // More addresses than the responder serves are cut, not refused, so a restart still serves.
    cfg.interface = None;
    cfg.onvif_address = "0.0.0.0".parse().unwrap();
    let crowded = (1..=9)
        .map(|n| interface("test0", &format!("192.0.2.{n}"), true))
        .collect();
    assert_eq!(discovery(&cfg, crowded).unwrap().interfaces().len(), 8);
    // An address that can never be advertised is still refused.
    let unusable = vec![interface("test0", "0.0.0.0", true)];
    assert_eq!(
        kind(&discovery(&cfg, unusable).unwrap_err()),
        kind(&Error::Interface)
    );
}

#[test]
fn v4l2_host_diagnostics_handles_empty_and_error_roots() {
    use crate::transport::v4l2::V4l2Error;

    let temp = tempfile::tempdir().unwrap();
    let sys = temp.path().join("sys");
    let dev = temp.path().join("dev");
    std::fs::create_dir_all(&sys).unwrap();
    std::fs::create_dir_all(&dev).unwrap();

    // Empty host yields 0 nodes and clean human/report output.
    let empty = inspect_v4l2_host(&sys, &dev).unwrap();
    assert_eq!(empty.nodes, Vec::new());
    assert!(!empty.truncated);
    let mut out = Vec::new();
    write_v4l2_host_diagnostics(&sys, &dev, false, &mut out).unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        "V4L2 host check: no video devices found.\n"
    );
    let mut full: &mut [u8] = &mut [];
    assert!(write_v4l2_human(&mut full, &Ok(empty.clone())).is_err());

    // Empty-but-truncated scan warns explicitly rather than reporting a silent clean host.
    let empty_truncated = V4l2HostDiagnostics {
        nodes: Vec::new(),
        truncated: true,
    };
    let mut trunc_out = Vec::new();
    write_v4l2_human(&mut trunc_out, &Ok(empty_truncated.clone())).unwrap();
    let trunc_text = String::from_utf8(trunc_out).unwrap();
    assert!(
        trunc_text.contains("no video devices found."),
        "{trunc_text}"
    );
    assert!(
        trunc_text.contains("host scan reached its entry limit"),
        "{trunc_text}"
    );
    for len in 0..trunc_text.len() {
        let mut buf = vec![0u8; len];
        let mut writer: &mut [u8] = &mut buf;
        assert!(write_v4l2_human(&mut writer, &Ok(empty_truncated.clone())).is_err());
    }
    let mut trunc_rep = Vec::new();
    write_v4l2_report(&mut trunc_rep, &Ok(empty_truncated)).unwrap();
    assert!(
        String::from_utf8(trunc_rep)
            .unwrap()
            .contains("v4l2_host_check: truncated\n")
    );

    let mut rep = Vec::new();
    write_v4l2_host_diagnostics(&sys, &dev, true, &mut rep).unwrap();
    let rep_text = String::from_utf8(rep).unwrap();
    assert!(rep_text.contains("v4l2_host_check: ok\n"), "{rep_text}");
    assert!(rep_text.contains("v4l2_video_nodes: 0\n"), "{rep_text}");
    let mut full: &mut [u8] = &mut [];
    assert!(write_v4l2_report(&mut full, &Ok(empty)).is_err());

    // Fail-closed error handling for both sys_root and dev_root errors.
    let bad_root = temp.path().join("file-root");
    std::fs::write(&bad_root, b"not-a-dir").unwrap();
    let bad_sys = temp.path().join("bad-sys");
    std::fs::create_dir_all(bad_sys.join("class")).unwrap();
    std::fs::write(bad_sys.join("class/video4linux"), b"not-a-dir").unwrap();
    assert!(inspect_v4l2_host(&bad_sys, &dev).is_err());
    assert!(inspect_v4l2_host(&sys, &bad_root).is_err());

    let err_res: Result<V4l2HostDiagnostics, V4l2Error> =
        Err(V4l2Error::Io(std::io::ErrorKind::PermissionDenied));
    let mut err_human = Vec::new();
    write_v4l2_human(&mut err_human, &err_res).unwrap();
    assert!(
        String::from_utf8(err_human)
            .unwrap()
            .contains("V4L2 host check failed:")
    );
    let mut full: &mut [u8] = &mut [];
    assert!(write_v4l2_human(&mut full, &err_res).is_err());

    let mut report_err_out = Vec::new();
    write_v4l2_report(&mut report_err_out, &err_res).unwrap();
    assert_eq!(
        String::from_utf8(report_err_out).unwrap(),
        "v4l2_host_check: error\n"
    );
    let mut full: &mut [u8] = &mut [];
    assert!(write_v4l2_report(&mut full, &err_res).is_err());
}

#[test]
fn v4l2_host_diagnostics_reads_sysfs_and_preserves_privacy() {
    use crate::transport::v4l2::sysfs::{UsbLinkSpeed, UsbPowerControl, VideoNodeAccess};

    let temp = tempfile::tempdir().unwrap();
    let sys = temp.path().join("sys");
    let dev = temp.path().join("dev");
    std::fs::create_dir_all(&sys).unwrap();
    std::fs::create_dir_all(&dev).unwrap();

    // Synthetic sysfs + dev tree: USB 2.0 uvcvideo with autosuspend and a dev-only node.
    let usb2_dev = sys.join("devices/pci0/usb2/2-1");
    let usb2_iface = usb2_dev.join("2-1:1.0");
    let uvc_drv = sys.join("bus/usb/drivers/uvcvideo");
    std::fs::create_dir_all(&usb2_iface).unwrap();
    std::fs::create_dir_all(usb2_dev.join("power")).unwrap();
    std::fs::create_dir_all(&uvc_drv).unwrap();
    std::fs::write(usb2_dev.join("idVendor"), b"046d\n").unwrap();
    std::fs::write(usb2_dev.join("idProduct"), b"085e\n").unwrap();
    std::fs::write(usb2_dev.join("serial"), b"SENSITIVE-SYNTH-SERIAL\n").unwrap();
    std::fs::write(usb2_dev.join("speed"), b"480\n").unwrap();
    std::fs::write(usb2_dev.join("power/control"), b"auto\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&uvc_drv, usb2_iface.join("driver")).unwrap();

    let v0 = sys.join("class/video4linux/video0");
    std::fs::create_dir_all(&v0).unwrap();
    std::fs::write(v0.join("name"), b"Private Camera Name\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&usb2_iface, v0.join("device")).unwrap();
    std::fs::write(dev.join("video0"), b"").unwrap();
    std::fs::write(dev.join("video5"), b"").unwrap();

    let diag = inspect_v4l2_host(&sys, &dev).unwrap();
    assert_eq!(diag.nodes.len(), 2);
    assert_eq!(diag.nodes[0].video_number, 0);
    assert_eq!(diag.nodes[0].access, VideoNodeAccess::Accessible);
    assert_eq!(diag.nodes[0].driver.as_deref(), Some("uvcvideo"));
    assert_eq!(diag.nodes[0].usb_speed, Some(UsbLinkSpeed::High));
    assert_eq!(diag.nodes[0].power_control, Some(UsbPowerControl::Auto));
    assert_eq!(diag.nodes[1].video_number, 5);
    assert_eq!(diag.nodes[1].access, VideoNodeAccess::Accessible);
    assert_eq!(diag.nodes[1].driver, None);

    // Privacy: neither human output nor report leaks serial or device name.
    let mut human = Vec::new();
    write_v4l2_human(&mut human, &Ok(diag.clone())).unwrap();
    let human_text = String::from_utf8(human).unwrap();
    assert!(
        !human_text.contains("SENSITIVE-SYNTH-SERIAL"),
        "{human_text}"
    );
    assert!(!human_text.contains("Private Camera Name"), "{human_text}");
    assert!(human_text.contains("usb_speed=480Mbps"), "{human_text}");
    assert!(human_text.contains("power_control=auto"), "{human_text}");
    assert!(human_text.contains("USB 2.0 or slower"), "{human_text}");
    assert!(human_text.contains("autosuspend enabled"), "{human_text}");

    let mut report = Vec::new();
    write_v4l2_report(&mut report, &Ok(diag)).unwrap();
    let report_text = String::from_utf8(report).unwrap();
    assert!(
        !report_text.contains("SENSITIVE-SYNTH-SERIAL"),
        "{report_text}"
    );
    assert!(
        !report_text.contains("Private Camera Name"),
        "{report_text}"
    );
    assert!(!report_text.contains("/dev/video"), "{report_text}");
    assert!(!report_text.contains("uvcvideo"), "{report_text}");
    assert!(
        report_text.contains("v4l2_video_nodes: 2\n"),
        "{report_text}"
    );
    assert!(
        report_text.contains("v4l2_accessible_nodes: 2\n"),
        "{report_text}"
    );
    assert!(
        report_text.contains("v4l2_usb2_or_slower_warnings: 1\n"),
        "{report_text}"
    );
    assert!(
        report_text.contains("v4l2_autosuspend_warnings: 1\n"),
        "{report_text}"
    );
}

#[test]
fn v4l2_host_diagnostics_formats_all_warnings() {
    use crate::transport::v4l2::sysfs::{UsbLinkSpeed, UsbPowerControl, VideoNodeAccess};

    // Exercise all access variants, non-uvcvideo driver suppression, clean USB 3.0 node,
    // truncation warning, and every writeln! failure boundary in write_v4l2_human.
    let all_warnings = V4l2HostDiagnostics {
        nodes: vec![
            V4l2VideoCheck {
                video_number: 0,
                access: VideoNodeAccess::Accessible,
                driver: Some("uvcvideo".into()),
                usb_speed: Some(UsbLinkSpeed::Super),
                power_control: Some(UsbPowerControl::On),
            },
            V4l2VideoCheck {
                video_number: 1,
                access: VideoNodeAccess::PermissionDenied,
                driver: Some("uvcvideo".into()),
                usb_speed: Some(UsbLinkSpeed::High),
                power_control: Some(UsbPowerControl::Auto),
            },
            V4l2VideoCheck {
                video_number: 2,
                access: VideoNodeAccess::Busy,
                driver: None,
                usb_speed: Some(UsbLinkSpeed::Full),
                power_control: None,
            },
            V4l2VideoCheck {
                video_number: 3,
                access: VideoNodeAccess::Missing,
                driver: Some("vivid".into()),
                usb_speed: Some(UsbLinkSpeed::High),
                power_control: None,
            },
            V4l2VideoCheck {
                video_number: 4,
                access: VideoNodeAccess::Unavailable,
                driver: None,
                usb_speed: None,
                power_control: None,
            },
        ],
        truncated: true,
    };
    let summary = all_warnings.summary();
    assert_eq!(summary.video_nodes, 5);
    assert_eq!(summary.accessible_nodes, 1);
    assert_eq!(summary.permission_denied_nodes, 1);
    assert_eq!(summary.busy_nodes, 1);
    assert_eq!(summary.usb2_or_slower_warnings, 2);
    assert_eq!(summary.autosuspend_warnings, 1);
    assert!(summary.truncated);

    let mut full_human = Vec::new();
    write_v4l2_human(&mut full_human, &Ok(all_warnings.clone())).unwrap();
    let full_text = String::from_utf8(full_human).unwrap();
    assert!(
        full_text.contains("denied read/write access; configure udev permissions (`tethercam`/`video` group or `uaccess` ACL)."),
        "{full_text}"
    );
    assert!(full_text.contains("reported busy"), "{full_text}");
    assert!(full_text.contains("USB 2.0 or slower"), "{full_text}");
    assert!(full_text.contains("autosuspend enabled"), "{full_text}");
    assert!(
        full_text.contains("host scan reached its entry limit"),
        "{full_text}"
    );
    for len in 0..full_text.len() {
        let mut buf = vec![0u8; len];
        let mut writer: &mut [u8] = &mut buf;
        assert!(write_v4l2_human(&mut writer, &Ok(all_warnings.clone())).is_err());
    }

    // Clean USB 3.0 node emits no warnings.
    let clean_only = V4l2HostDiagnostics {
        nodes: vec![V4l2VideoCheck {
            video_number: 0,
            access: VideoNodeAccess::Accessible,
            driver: Some("uvcvideo".into()),
            usb_speed: Some(UsbLinkSpeed::Super),
            power_control: Some(UsbPowerControl::On),
        }],
        truncated: false,
    };
    let mut clean_human = Vec::new();
    write_v4l2_human(&mut clean_human, &Ok(clean_only)).unwrap();
    let clean_text = String::from_utf8(clean_human).unwrap();
    assert!(!clean_text.contains("V4L2 warning:"), "{clean_text}");
}

#[test]
fn v4l2_host_diagnostics_caps_nodes_at_limit() {
    use crate::transport::v4l2::sysfs::MAX_SYSFS_VIDEO_NODES;

    // Boundedness: dev_root extra nodes stop at MAX_SYSFS_VIDEO_NODES and set truncated.
    let temp = tempfile::tempdir().unwrap();
    let capped_sys = temp.path().join("capped-sys");
    let capped_dev = temp.path().join("capped-dev");
    std::fs::create_dir_all(capped_sys.join("class/video4linux")).unwrap();
    std::fs::create_dir_all(&capped_dev).unwrap();
    for i in 0..MAX_SYSFS_VIDEO_NODES {
        std::fs::create_dir_all(capped_sys.join(format!("class/video4linux/video{i}"))).unwrap();
    }
    std::fs::write(
        capped_dev.join(format!("video{MAX_SYSFS_VIDEO_NODES}")),
        b"",
    )
    .unwrap();
    let capped = inspect_v4l2_host(&capped_sys, &capped_dev).unwrap();
    assert_eq!(capped.nodes.len(), MAX_SYSFS_VIDEO_NODES);
    assert!(capped.truncated);

    // Lowest-number priority: /dev/video0 is retained even when sysfs fills slots with higher numbers.
    let high_sys = temp.path().join("high-sys");
    let low_dev = temp.path().join("low-dev");
    std::fs::create_dir_all(high_sys.join("class/video4linux")).unwrap();
    std::fs::create_dir_all(&low_dev).unwrap();
    for i in 100..100 + MAX_SYSFS_VIDEO_NODES {
        std::fs::create_dir_all(high_sys.join(format!("class/video4linux/video{i}"))).unwrap();
    }
    std::fs::write(low_dev.join("video0"), b"").unwrap();
    std::fs::write(low_dev.join("video200"), b"").unwrap();
    let merged = inspect_v4l2_host(&high_sys, &low_dev).unwrap();
    assert_eq!(merged.nodes.len(), MAX_SYSFS_VIDEO_NODES);
    assert!(merged.truncated);
    assert_eq!(merged.nodes[0].video_number, 0);
    assert_eq!(
        merged.nodes.last().map(|node| node.video_number),
        Some(98 + u32::try_from(MAX_SYSFS_VIDEO_NODES).unwrap())
    );
}

#[test]
fn vaapi_host_diagnostics_parses_resolves_and_checks_permissions() {
    use crate::config::{Streams, VideoEncoder};
    use crate::transport::v4l2::sysfs::VideoNodeAccess;

    // Pure device target resolution stays confined to injected roots with no `/dev` literal split.
    let temp = tempfile::tempdir().unwrap();
    let dev = temp.path().join("dev");
    let fs_root = temp.path().join("root");
    let env = VaapiHostEnv {
        dev_root: &dev,
        fs_root: &fs_root,
        systemd_root: &fs_root,
        systemd_vendor_root: &fs_root,
        build_enabled: true,
        allow_regular_files: true,
    };
    let inside = dev.join("dri/renderD129");
    for (device, expected) in [
        (
            std::path::Path::new("/dev/dri/renderD128"),
            Some((dev.as_path(), std::path::Path::new("dri/renderD128"))),
        ),
        (
            inside.as_path(),
            Some((dev.as_path(), std::path::Path::new("dri/renderD129"))),
        ),
        (
            std::path::Path::new("/run/dri/renderD128"),
            Some((
                fs_root.as_path(),
                std::path::Path::new("run/dri/renderD128"),
            )),
        ),
        (std::path::Path::new("relative/node"), None),
        (std::path::Path::new("/dev/dri/renderD128/"), None),
        (std::path::Path::new("/dev/dri/renderD128/."), None),
        (std::path::Path::new("/dev/dri/renderD128/./."), None),
    ] {
        assert_eq!(resolve_vaapi_target(env, device), expected);
    }

    // Pure access precedence selection covers all variants including empty-dir -> Missing.
    for (accesses, dir_access, expected) in [
        (
            &[
                VideoNodeAccess::PermissionDenied,
                VideoNodeAccess::Accessible,
            ][..],
            VideoNodeAccess::Accessible,
            VideoNodeAccess::Accessible,
        ),
        (
            &[VideoNodeAccess::Busy, VideoNodeAccess::PermissionDenied][..],
            VideoNodeAccess::Accessible,
            VideoNodeAccess::PermissionDenied,
        ),
        (
            &[VideoNodeAccess::Unavailable, VideoNodeAccess::Busy][..],
            VideoNodeAccess::Accessible,
            VideoNodeAccess::Busy,
        ),
        (
            &[VideoNodeAccess::Unavailable][..],
            VideoNodeAccess::Accessible,
            VideoNodeAccess::Unavailable,
        ),
        (
            &[][..],
            VideoNodeAccess::Accessible,
            VideoNodeAccess::Missing,
        ),
        (
            &[][..],
            VideoNodeAccess::PermissionDenied,
            VideoNodeAccess::PermissionDenied,
        ),
        (&[][..], VideoNodeAccess::Missing, VideoNodeAccess::Missing),
    ] {
        assert_eq!(select_vaapi_device_access(accesses, dir_access), expected);
    }

    // Software and VideoToolbox skip diagnostics without touching dev_root or writing output.
    for encoder in [VideoEncoder::Software, VideoEncoder::VideoToolbox] {
        let streams = Streams {
            encoder,
            ..Streams::default()
        };
        let mut out = Vec::new();
        write_vaapi_host_diagnostics(&streams, env, false, &mut out).unwrap();
        assert_eq!(out, [] as [u8; 0]);
    }

    // Missing dev_root and missing dri directory report Missing with zero nodes.
    let vaapi_streams = Streams {
        encoder: VideoEncoder::Vaapi,
        ..Streams::default()
    };
    let missing = inspect_vaapi_host(&vaapi_streams, env);
    assert_eq!(missing.device_access, VideoNodeAccess::Missing);
    assert_eq!(missing.render_nodes, 0);
    assert_eq!(missing.accessible_render_nodes, 0);
    assert!(!missing.is_usable());

    std::fs::create_dir_all(&dev).unwrap();
    let no_dri = inspect_vaapi_host(&vaapi_streams, env);
    assert_eq!(no_dri.device_access, VideoNodeAccess::Missing);
}

#[test]
fn vaapi_host_diagnostics_skips_when_h264_disabled() {
    use crate::config::{Streams, SubStreamConfig, VideoEncoder};

    let temp = tempfile::tempdir().unwrap();
    let dev = temp.path().join("absent-dev");
    let fs_root = temp.path().join("absent-root");
    let env = VaapiHostEnv {
        dev_root: &dev,
        fs_root: &fs_root,
        systemd_root: &fs_root,
        systemd_vendor_root: &fs_root,
        build_enabled: true,
        allow_regular_files: true,
    };

    // MJPEG-only configs skip VA-API diagnostics even when `encoder = "vaapi"` and dev_root is absent.
    let mjpeg_only = Streams {
        h264: false,
        mjpeg: true,
        sub: SubStreamConfig {
            enabled: false,
            ..SubStreamConfig::default()
        },
        encoder: VideoEncoder::Vaapi,
        ..Streams::default()
    };
    let mut mjpeg_out = Vec::new();
    write_vaapi_host_diagnostics(&mjpeg_only, env, false, &mut mjpeg_out).unwrap();
    assert_eq!(mjpeg_out, [] as [u8; 0]);

    // Sub-stream-only H.264 still checks VA-API readiness.
    let sub_only = Streams {
        h264: false,
        mjpeg: true,
        sub: SubStreamConfig {
            enabled: true,
            ..SubStreamConfig::default()
        },
        encoder: VideoEncoder::Vaapi,
        ..Streams::default()
    };
    assert!(matches!(
        write_vaapi_host_diagnostics(&sub_only, env, false, &mut Vec::new()),
        Err(Error::VaapiUnavailable)
    ));
}

#[cfg(unix)]
#[test]
fn vaapi_host_diagnostics_checks_unix_nodes_pinning_and_caps() {
    use crate::config::{Streams, VideoEncoder};
    use crate::transport::v4l2::sysfs::VideoNodeAccess;

    let temp = tempfile::tempdir().unwrap();
    let dev = temp.path().join("dev");
    let fs_root = temp.path().join("root");
    std::fs::create_dir_all(&dev).unwrap();
    let env = VaapiHostEnv {
        dev_root: &dev,
        fs_root: &fs_root,
        systemd_root: &fs_root,
        systemd_vendor_root: &fs_root,
        build_enabled: true,
        allow_regular_files: true,
    };
    let vaapi_streams = Streams {
        encoder: VideoEncoder::Vaapi,
        ..Streams::default()
    };

    // Empty and card0-only dri directories fail closed as Missing (never Accessible).
    let empty_dev = temp.path().join("empty-dev");
    std::fs::create_dir_all(empty_dev.join("dri")).unwrap();
    std::fs::write(empty_dev.join("dri/card0"), b"").unwrap();
    std::fs::write(empty_dev.join("dri/card1"), b"").unwrap();
    let empty_env = VaapiHostEnv {
        dev_root: &empty_dev,
        ..env
    };
    let empty_diag = inspect_vaapi_host(&vaapi_streams, empty_env);
    assert_eq!(empty_diag.device_access, VideoNodeAccess::Missing);
    assert!(!empty_diag.is_usable());
    let mut err_out = Vec::new();
    assert!(matches!(
        write_vaapi_host_diagnostics(&vaapi_streams, empty_env, true, &mut err_out),
        Err(Error::VaapiUnavailable)
    ));
    assert!(
        String::from_utf8(err_out)
            .unwrap()
            .contains("vaapi_device: missing\n")
    );
    let trunc_zero = inspect_vaapi_host_bounded(&vaapi_streams, empty_env, 1);
    assert!(trunc_zero.truncated);
    assert_eq!(trunc_zero.device_access, VideoNodeAccess::Missing);

    // Regular file / symlink at <dev_root>/dri fail closed as Unavailable.
    let file_dev = temp.path().join("file-dev");
    std::fs::create_dir_all(&file_dev).unwrap();
    std::fs::write(file_dev.join("dri"), b"not-a-dir").unwrap();
    assert_eq!(
        inspect_vaapi_host(
            &vaapi_streams,
            VaapiHostEnv {
                dev_root: &file_dev,
                ..env
            }
        )
        .device_access,
        VideoNodeAccess::Unavailable
    );

    let real_dri = temp.path().join("real-dri");
    std::fs::create_dir_all(&real_dri).unwrap();
    let sym_dev = temp.path().join("sym-dev");
    std::fs::create_dir_all(&sym_dev).unwrap();
    std::os::unix::fs::symlink(&real_dri, sym_dev.join("dri")).unwrap();
    assert_eq!(
        inspect_vaapi_host(
            &vaapi_streams,
            VaapiHostEnv {
                dev_root: &sym_dev,
                ..env
            }
        )
        .device_access,
        VideoNodeAccess::Unavailable
    );
}

#[cfg(unix)]
#[test]
fn vaapi_host_diagnostics_checks_unix_pinning_symlinks_and_char_dev_rules() {
    use std::os::unix::fs::PermissionsExt;

    use crate::config::{Streams, VideoEncoder};
    use crate::transport::v4l2::sysfs::VideoNodeAccess;

    let temp = tempfile::tempdir().unwrap();
    let dev = temp.path().join("dev");
    let fs_root = temp.path().join("root");
    let env = VaapiHostEnv {
        dev_root: &dev,
        fs_root: &fs_root,
        systemd_root: &fs_root,
        systemd_vendor_root: &fs_root,
        build_enabled: true,
        allow_regular_files: true,
    };
    let vaapi_streams = Streams {
        encoder: VideoEncoder::Vaapi,
        ..Streams::default()
    };

    // Accessible + read-only nodes, explicit pinning, `/dev/dri/by-path/*` symlink, and char-dev rule.
    let dri = dev.join("dri");
    std::fs::create_dir_all(dri.join("by-path")).unwrap();
    std::fs::write(dri.join("card0"), b"").unwrap();
    std::fs::write(dri.join("renderD0128"), b"").unwrap();
    std::fs::write(dri.join("renderD128"), b"").unwrap();
    std::os::unix::fs::symlink("../renderD128", dri.join("by-path/pci-test-render")).unwrap();
    let ro = dri.join("renderD129");
    std::fs::write(&ro, b"").unwrap();
    std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o444)).unwrap();

    let auto_diag = inspect_vaapi_host(&vaapi_streams, env);
    assert_eq!(
        (auto_diag.render_nodes, auto_diag.accessible_render_nodes),
        (2, 1)
    );
    assert_eq!(auto_diag.device_access, VideoNodeAccess::Accessible);
    assert!(auto_diag.is_usable());

    let pinned_by_path = Streams {
        encoder: VideoEncoder::Vaapi,
        vaapi_device: Some("/dev/dri/by-path/pci-test-render".into()),
        ..Streams::default()
    };
    assert_eq!(
        inspect_vaapi_host(&pinned_by_path, env).device_access,
        VideoNodeAccess::Accessible
    );
    let prod_mode = VaapiHostEnv {
        allow_regular_files: false,
        ..env
    };
    assert_eq!(
        inspect_vaapi_host(&pinned_by_path, prod_mode).device_access,
        VideoNodeAccess::Unavailable
    );

    let pinned_ro = Streams {
        encoder: VideoEncoder::Vaapi,
        vaapi_device: Some("/dev/dri/renderD129".into()),
        ..Streams::default()
    };
    let pinned_diag = inspect_vaapi_host(&pinned_ro, env);
    assert_eq!(pinned_diag.device_access, VideoNodeAccess::PermissionDenied);
    assert!(!pinned_diag.is_usable());

    let outside = Streams {
        encoder: VideoEncoder::Vaapi,
        vaapi_device: Some("/etc/shadow".into()),
        ..Streams::default()
    };
    assert_eq!(
        inspect_vaapi_host(&outside, env).device_access,
        VideoNodeAccess::Missing
    );
    let traversal = Streams {
        encoder: VideoEncoder::Vaapi,
        vaapi_device: Some("/dev/dri/../video0".into()),
        ..Streams::default()
    };
    assert_eq!(
        inspect_vaapi_host(&traversal, env).device_access,
        VideoNodeAccess::Unavailable
    );
}

#[cfg(unix)]
#[test]
fn vaapi_host_diagnostics_caps_render_nodes_at_limit() {
    use crate::config::{Streams, VideoEncoder};

    let temp = tempfile::tempdir().unwrap();
    let many_dev = temp.path().join("many-dev");
    let many_dri = many_dev.join("dri");
    std::fs::create_dir_all(&many_dri).unwrap();
    for num in 128..193u32 {
        std::fs::write(many_dri.join(format!("renderD{num}")), b"").unwrap();
    }
    let env = VaapiHostEnv {
        dev_root: &many_dev,
        fs_root: temp.path(),
        systemd_root: temp.path(),
        systemd_vendor_root: temp.path(),
        build_enabled: true,
        allow_regular_files: true,
    };
    let vaapi_streams = Streams {
        encoder: VideoEncoder::Vaapi,
        ..Streams::default()
    };
    assert!(inspect_vaapi_host_bounded(&vaapi_streams, env, 1).truncated);
    let capped = inspect_vaapi_host(&vaapi_streams, env);
    assert_eq!(capped.render_nodes, 64);
    assert_eq!(capped.accessible_render_nodes, 64);
    assert!(capped.truncated);
}

#[test]
fn vaapi_host_diagnostics_formats_guidance_and_enforces_report_allowlist() {
    use crate::config::VideoEncoder;
    use crate::transport::v4l2::sysfs::VideoNodeAccess;

    let ok_diag = VaapiHostDiagnostics {
        build_enabled: true,
        device_access: VideoNodeAccess::Accessible,
        render_nodes: 1,
        accessible_render_nodes: 1,
        truncated: false,
        systemd_dropin: VaapiSystemdDropin::NotApplicable,
        systemd_dropin_truncated: false,
    };

    let mut report = Vec::new();
    write_vaapi_output(VideoEncoder::Vaapi, ok_diag, true, &mut report).unwrap();
    let report_text = String::from_utf8(report).unwrap();
    assert_eq!(
        report_text,
        "vaapi_build: enabled\nvaapi_device: accessible\nvaapi_render_nodes: 1\nvaapi_accessible_render_nodes: 1\nvaapi_systemd_dropin: n_a\n"
    );
    let mut full: &mut [u8] = &mut [];
    assert!(write_vaapi_output(VideoEncoder::Vaapi, ok_diag, true, &mut full).is_err());

    let mut human = Vec::new();
    write_vaapi_output(VideoEncoder::Auto, ok_diag, false, &mut human).unwrap();
    let human_text = String::from_utf8(human).unwrap();
    assert!(
        human_text.contains("1 accessible DRM render node(s) out of 1 (device=accessible)"),
        "{human_text}"
    );
    assert!(!human_text.contains("warning:"), "{human_text}");

    // Exercise every non-accessible status, disabled build, truncation, Auto fallback, Vaapi
    // fail-closed error, and every writeln! failure boundary.
    for (build_enabled, access, truncated, expected_phrase) in [
        (
            false,
            VideoNodeAccess::Accessible,
            false,
            "disabled in this build",
        ),
        (
            true,
            VideoNodeAccess::PermissionDenied,
            false,
            "SupplementaryGroups=render",
        ),
        (
            true,
            VideoNodeAccess::Missing,
            false,
            "DeviceAllow=char-drm rw",
        ),
        (true, VideoNodeAccess::Busy, false, "reported busy"),
        (true, VideoNodeAccess::Unavailable, true, "entry limit"),
    ] {
        let diag = VaapiHostDiagnostics {
            build_enabled,
            device_access: access,
            render_nodes: usize::from(access != VideoNodeAccess::Missing),
            accessible_render_nodes: usize::from(access == VideoNodeAccess::Accessible),
            truncated,
            systemd_dropin: VaapiSystemdDropin::NotApplicable,
            systemd_dropin_truncated: false,
        };
        let mut out = Vec::new();
        write_vaapi_output(VideoEncoder::Auto, diag, false, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(expected_phrase), "{text}");
        assert!(text.contains("fall back to software"), "{text}");
        for len in 0..text.len() {
            let mut buf = vec![0u8; len];
            let mut writer: &mut [u8] = &mut buf;
            assert!(write_vaapi_output(VideoEncoder::Auto, diag, false, &mut writer).is_err());
        }

        let mut rep = Vec::new();
        let err = write_vaapi_output(VideoEncoder::Vaapi, diag, true, &mut rep).unwrap_err();
        assert!(matches!(err, Error::VaapiUnavailable), "{err:?}");
        let rep_text = String::from_utf8(rep).unwrap();
        assert!(rep_text.contains(&format!("vaapi_device: {}\n", access.as_str())));
        assert!(!rep_text.contains("/dev/"));
    }

    // Human `write_vaapi_output` also writes status before failing closed for Vaapi.
    let fail_diag = VaapiHostDiagnostics {
        build_enabled: false,
        device_access: VideoNodeAccess::PermissionDenied,
        render_nodes: 1,
        accessible_render_nodes: 0,
        truncated: false,
        systemd_dropin: VaapiSystemdDropin::Missing,
        systemd_dropin_truncated: false,
    };
    let mut out = Vec::new();
    let err = write_vaapi_output(VideoEncoder::Vaapi, fail_diag, false, &mut out).unwrap_err();
    assert!(matches!(err, Error::VaapiUnavailable));
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("disabled in this build"), "{text}");
    assert!(text.contains("SupplementaryGroups=render"), "{text}");
    assert!(text.contains("systemd unit(s) detected"), "{text}");
    assert!(!text.contains("fall back to software"), "{text}");
}

#[test]
fn vaapi_output_formats_systemd_dropin_status_without_failing() {
    use crate::config::VideoEncoder;
    use crate::transport::v4l2::sysfs::VideoNodeAccess;

    let ok_diag = VaapiHostDiagnostics {
        build_enabled: true,
        device_access: VideoNodeAccess::Accessible,
        render_nodes: 1,
        accessible_render_nodes: 1,
        truncated: false,
        systemd_dropin: VaapiSystemdDropin::Missing,
        systemd_dropin_truncated: true,
    };
    let mut dropin_rep = Vec::new();
    write_vaapi_output(VideoEncoder::Vaapi, ok_diag, true, &mut dropin_rep).unwrap();
    assert!(
        String::from_utf8(dropin_rep)
            .unwrap()
            .ends_with("vaapi_systemd_dropin: missing\n")
    );
    let mut dropin_human = Vec::new();
    write_vaapi_output(VideoEncoder::Vaapi, ok_diag, false, &mut dropin_human).unwrap();
    let dropin_text = String::from_utf8(dropin_human).unwrap();
    assert!(
        dropin_text.contains("systemd directory scan reached its entry limit"),
        "{dropin_text}"
    );
    assert!(
        dropin_text.contains(
            "systemd unit(s) detected without a drop-in containing `SupplementaryGroups=render` and `DeviceAllow=char-drm rw` (see docs/service.md)."
        ),
        "{dropin_text}"
    );
    for len in 0..dropin_text.len() {
        let mut buf = vec![0u8; len];
        let mut writer: &mut [u8] = &mut buf;
        assert!(write_vaapi_output(VideoEncoder::Vaapi, ok_diag, false, &mut writer).is_err());
    }

    let present_diag = VaapiHostDiagnostics {
        systemd_dropin: VaapiSystemdDropin::Present,
        ..ok_diag
    };
    let mut present_rep = Vec::new();
    write_vaapi_output(VideoEncoder::Vaapi, present_diag, true, &mut present_rep).unwrap();
    assert!(
        String::from_utf8(present_rep)
            .unwrap()
            .ends_with("vaapi_systemd_dropin: present\n")
    );
}

#[test]
fn vaapi_systemd_dropin_matches_units_vendor_and_split_files() {
    assert_eq!(
        VaapiHostEnv::prod().systemd_root,
        std::path::Path::new(crate::service::SYSTEMD_SYSTEM_DIR)
    );
    assert_eq!(
        VaapiHostEnv::prod().systemd_vendor_root,
        std::path::Path::new(crate::service::SYSTEMD_VENDOR_DIR)
    );
    assert_eq!(VaapiSystemdDropin::Present.as_str(), "present");
    assert_eq!(VaapiSystemdDropin::Missing.as_str(), "missing");
    assert_eq!(VaapiSystemdDropin::NotApplicable.as_str(), "n_a");

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("systemd");
    let vendor = temp.path().join("vendor");
    let absent_rep = inspect_vaapi_systemd_dropin(&root, &vendor);
    assert_eq!(
        absent_rep,
        SystemdDropinReport {
            status: VaapiSystemdDropin::NotApplicable,
            truncated: false,
        }
    );

    // Even a matching drop-in directory is `NotApplicable` without a unit file.
    let default_dropin = root.join("tethercam.service.d");
    std::fs::create_dir_all(&default_dropin).unwrap();
    std::fs::write(
        default_dropin.join("vaapi.conf"),
        "[Service]\nEnvironment=MESA_SHADER_CACHE_DISABLE=1\nSupplementaryGroups=render\nDeviceAllow=char-drm rw\n",
    )
    .unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::NotApplicable
    );

    // A vendor-only unit triggers inspection against `systemd_root` drop-ins.
    std::fs::create_dir_all(&vendor).unwrap();
    std::fs::write(vendor.join("tethercam.service"), "[Service]\n").unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Present
    );

    // Directives split across two `.conf` files in the same drop-in dir satisfy `Present`.
    std::fs::remove_file(default_dropin.join("vaapi.conf")).unwrap();
    std::fs::write(
        default_dropin.join("10-group.conf"),
        "[Service]\nSupplementaryGroups=video render\n",
    )
    .unwrap();
    std::fs::write(
        default_dropin.join("20-drm.conf"),
        "[Service]\nDeviceAllow=char-drm rwm\n",
    )
    .unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Present
    );
}

#[test]
fn vaapi_systemd_dropin_merges_template_and_instance_override() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("systemd");
    let vendor = temp.path().join("vendor");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(root.join("tethercam@cam-1.service"), "[Service]\n").unwrap();
    let tpl_dropin = root.join("tethercam@.service.d");
    let inst_dropin = root.join("tethercam@cam-1.service.d");
    std::fs::create_dir_all(&tpl_dropin).unwrap();
    std::fs::create_dir_all(&inst_dropin).unwrap();
    std::fs::write(
        tpl_dropin.join("10-group.conf"),
        "[Service]\nSupplementaryGroups=render\n",
    )
    .unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Missing
    );
    std::fs::write(
        inst_dropin.join("05-drm.conf"),
        "[Service]\nDeviceAllow=char-drm rw\n",
    )
    .unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Present
    );
    // Interleaved basenames apply lexicographically across template and instance drop-in dirs.
    std::fs::remove_file(tpl_dropin.join("10-group.conf")).unwrap();
    std::fs::remove_file(inst_dropin.join("05-drm.conf")).unwrap();
    std::fs::write(
        inst_dropin.join("10-vaapi.conf"),
        "[Service]\nSupplementaryGroups=render\nDeviceAllow=char-drm rw\n",
    )
    .unwrap();
    std::fs::write(
        tpl_dropin.join("99-reset.conf"),
        "[Service]\nSupplementaryGroups=\n",
    )
    .unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Missing
    );

    // Same basename in the instance drop-in dir masks the template drop-in file.
    std::fs::remove_file(tpl_dropin.join("99-reset.conf")).unwrap();
    std::fs::write(
        tpl_dropin.join("10-vaapi.conf"),
        "[Service]\nSupplementaryGroups=video\nDeviceAllow=char-drm rw\n",
    )
    .unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Present
    );
}

#[test]
fn vaapi_systemd_dropin_vendor_masking_dotfiles_and_parse_errors() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("systemd");
    let vendor = temp.path().join("vendor");
    let root_dropin = root.join("tethercam.service.d");
    let vendor_dropin = vendor.join("tethercam.service.d");
    std::fs::create_dir_all(&root_dropin).unwrap();
    std::fs::create_dir_all(&vendor_dropin).unwrap();
    std::fs::write(vendor.join("tethercam.service"), "[Service]\n").unwrap();

    // Hidden dotfile drop-in is skipped even when it grants both directives.
    std::fs::write(
        root_dropin.join(".vaapi.conf"),
        "[Service]\nSupplementaryGroups=render\nDeviceAllow=char-drm rw\n",
    )
    .unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Missing
    );
    std::fs::remove_file(root_dropin.join(".vaapi.conf")).unwrap();

    // `/etc` basename masks vendor basename; later vendor basename still interleaves after it.
    std::fs::write(
        vendor_dropin.join("10-vaapi.conf"),
        "[Service]\nSupplementaryGroups=video\nDeviceAllow=char-drm r\n",
    )
    .unwrap();
    std::fs::write(
        root_dropin.join("10-vaapi.conf"),
        "[Service]\nSupplementaryGroups=render\nDeviceAllow=char-drm rw\n",
    )
    .unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Present
    );
    std::fs::write(
        vendor_dropin.join("99-reset.conf"),
        "[Service]\nSupplementaryGroups=\n",
    )
    .unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Missing
    );
    std::fs::remove_file(vendor_dropin.join("99-reset.conf")).unwrap();

    // Trailing backslash line continuation and standalone malformed lines fail closed.
    let bad = root_dropin.join("99-bad.conf");
    std::fs::write(&bad, "[Service]\nDescription=note \\\n").unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Missing
    );
    std::fs::write(
        &bad,
        "[Service]\nDescription=note \\\nSupplementaryGroups=render\n",
    )
    .unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Missing
    );
    std::fs::write(&bad, "[Service]\nmalformed_line\n").unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Missing
    );
}

#[test]
fn vaapi_systemd_dropin_enforces_sections_modes_and_resets() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("systemd");
    let vendor = temp.path().join("vendor");
    let dropin = root.join("tethercam.service.d");
    std::fs::create_dir_all(&dropin).unwrap();
    std::fs::write(root.join("tethercam.service"), "[Service]\n").unwrap();

    // Unrelated `tethercam@brio.service.d` never satisfies `tethercam.service`.
    let brio_dropin = root.join("tethercam@brio.service.d");
    std::fs::create_dir_all(&brio_dropin).unwrap();
    std::fs::write(
        brio_dropin.join("vaapi.conf"),
        "[Service]\nEnvironment=MESA_SHADER_CACHE_DISABLE=1\nSupplementaryGroups=render\nDeviceAllow=char-drm rw\n",
    )
    .unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Missing
    );

    // Section-less, `[Unit]`, `[service]`, and invalid `DeviceAllow=` specs are rejected.
    std::fs::write(
        dropin.join("10-bad.conf"),
        "\n# comment\n; comment\nSupplementaryGroups=render\nDeviceAllow=char-drm rw\n\
         [Unit]\nSupplementaryGroups=render\nDeviceAllow=char-drm rw\n\
         [service]\nSupplementaryGroups=render\nDeviceAllow=char-drm rw\n\
         [Service]\nSupplementaryGroups=video renderer\n\
         DeviceAllow=char-drm r\nDeviceAllow=char-drm w\nDeviceAllow=char-drm\n\
         DeviceAllow=char-drm2 rw\nDeviceAllow=char-drm rwx\nDeviceAllow=char-drm rw extra\n",
    )
    .unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Missing
    );

    // Same-file empty resets flip previously enabled directives back to `false`.
    std::fs::write(
        dropin.join("20-same-file-reset.conf"),
        "[Service]\nSupplementaryGroups=render\nDeviceAllow=char-drm rw\nDeviceAllow=\n",
    )
    .unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Missing
    );

    // Valid grant followed by `99-reset.conf` in filename-sorted order yields `Missing`.
    std::fs::write(
        dropin.join("20-same-file-reset.conf"),
        "[Service]\nEnvironment=MESA_SHADER_CACHE_DISABLE=1\nSupplementaryGroups=render\nDeviceAllow=char-drm rw\n",
    )
    .unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Present
    );
    std::fs::write(
        dropin.join("99-reset.conf"),
        "[Service]\nSupplementaryGroups =\n",
    )
    .unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Missing
    );
    std::fs::write(dropin.join("99-reset.conf"), "[Service]\nDeviceAllow =\n").unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Missing
    );
    std::fs::write(
        dropin.join("99-reset.conf"),
        "[Service]\nSupplementaryGroups = render\nDeviceAllow = char-drm rw\n",
    )
    .unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Present
    );
}

#[test]
fn vaapi_systemd_dropin_fails_closed_on_later_bad_files_and_truncation() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("systemd");
    let vendor = temp.path().join("vendor");
    let dropin = root.join("tethercam.service.d");
    std::fs::create_dir_all(&dropin).unwrap();
    std::fs::write(root.join("tethercam.service"), "[Service]\n").unwrap();
    std::fs::write(
        dropin.join("10-vaapi.conf"),
        "[Service]\nEnvironment=MESA_SHADER_CACHE_DISABLE=1\nSupplementaryGroups=render\nDeviceAllow=char-drm rw\n",
    )
    .unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Present
    );

    // Later invalid UTF-8 and oversized `.conf` files flip an earlier valid grant to `Missing`.
    let later = dropin.join("99-override.conf");
    std::fs::write(&later, [0xff, 0xfe]).unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Missing
    );
    std::fs::write(&later, vec![b'a'; 65_536]).unwrap();
    assert_eq!(
        inspect_vaapi_systemd_dropin(&root, &vendor).status,
        VaapiSystemdDropin::Missing
    );
    // Truncated drop-in scan fails closed even when the first file granted access.
    std::fs::write(&later, "[Service]\n").unwrap();
    let trunc_dropin = inspect_vaapi_systemd_dropin_bounded(&root, &vendor, 1024, 1);
    assert!(trunc_dropin.truncated);
    assert_eq!(trunc_dropin.status, VaapiSystemdDropin::Missing);
    std::fs::remove_file(&later).unwrap();

    // Non-empty truncated unit scan fails closed even if the scanned unit had a valid grant.
    std::fs::write(root.join("tethercam@cam-2.service"), "[Service]\n").unwrap();
    let trunc_unit = inspect_vaapi_systemd_dropin_bounded(&root, &vendor, 1, 64);
    assert!(trunc_unit.truncated);
    assert_eq!(trunc_unit.status, VaapiSystemdDropin::Missing);
    std::fs::remove_file(root.join("tethercam@cam-2.service")).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        // Later unreadable `.conf` file fails closed to `Missing`.
        std::fs::write(&later, "[Service]\n").unwrap();
        std::fs::set_permissions(&later, std::fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = inspect_vaapi_systemd_dropin(&root, &vendor).status;
        std::fs::set_permissions(&later, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(unreadable, VaapiSystemdDropin::Missing);
        std::fs::remove_file(&later).unwrap();

        // Later symlink `.conf` file fails closed to `Missing`.
        let other = temp.path().join("other.conf");
        std::fs::write(&other, "[Service]\n").unwrap();
        std::os::unix::fs::symlink(&other, &later).unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Missing
        );
        std::fs::remove_file(&later).unwrap();

        // Symlinked instance drop-in dir fails closed despite valid `tethercam@.service.d`.
        let tpl_dropin = root.join("tethercam@.service.d");
        std::fs::create_dir_all(&tpl_dropin).unwrap();
        std::fs::write(
            tpl_dropin.join("10-vaapi.conf"),
            "[Service]\nSupplementaryGroups=render\nDeviceAllow=char-drm rw\n",
        )
        .unwrap();
        std::fs::write(root.join("tethercam@cam-3.service"), "[Service]\n").unwrap();
        std::os::unix::fs::symlink(&dropin, root.join("tethercam@cam-3.service.d")).unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Missing
        );
    }
}

#[test]
fn vaapi_systemd_dropin_collect_bounded_and_metadata_errors() {
    let mut accepted = Vec::new();
    let flags = collect_bounded_entries([Ok::<_, ()>(1), Err(()), Ok(2), Ok(3)], 3, |item| {
        accepted.push(item);
    });
    assert_eq!(accepted, vec![1, 2]);
    assert_eq!(
        flags,
        ScanFlags {
            had_err: true,
            truncated: true,
        }
    );

    let temp = tempfile::tempdir().unwrap();
    let file = temp.path().join("not-a-dir");
    std::fs::write(&file, b"x").unwrap();
    let mut by_name = std::collections::BTreeMap::new();
    let meta_flags = collect_dropin_conf_paths(&file.join("dropin.d"), 64, &mut by_name);
    assert_eq!(by_name.len(), 0);
    assert_eq!(
        meta_flags,
        ScanFlags {
            had_err: true,
            truncated: false,
        }
    );
}

#[test]
fn vaapi_systemd_dropin_handles_symlinks_errors_and_truncation() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("systemd");
    let vendor = temp.path().join("vendor");
    let dropin = root.join("tethercam.service.d");
    let other_dropin = root.join("other.service.d");
    std::fs::create_dir_all(&dropin).unwrap();
    std::fs::create_dir_all(&other_dropin).unwrap();
    std::fs::write(root.join("tethercam.service"), "[Service]\n").unwrap();
    std::fs::write(
        dropin.join("notes.txt"),
        "[Service]\nDeviceAllow=char-drm rw\n",
    )
    .unwrap();
    std::fs::write(dropin.join("binary.conf"), [0xff, 0xfe]).unwrap();
    std::fs::write(
        other_dropin.join("vaapi.conf"),
        "[Service]\nEnvironment=MESA_SHADER_CACHE_DISABLE=1\nSupplementaryGroups=render\nDeviceAllow=char-drm rw\n",
    )
    .unwrap();

    // Unit scan truncation reports `Missing` + `truncated: true` even when no unit matched first.
    let trunc_empty = inspect_vaapi_systemd_dropin_bounded(&root, &vendor, 0, 64);
    assert!(trunc_empty.truncated);
    assert_eq!(trunc_empty.status, VaapiSystemdDropin::Missing);
    let trunc_files = inspect_vaapi_systemd_dropin_bounded(&root, &vendor, 1024, 1);
    assert!(trunc_files.truncated);
    assert_eq!(trunc_files.status, VaapiSystemdDropin::Missing);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        // Symlink drop-in directory and symlink `.conf` file are ignored (never followed).
        std::fs::write(root.join("tethercam@sym.service"), "[Service]\n").unwrap();
        std::os::unix::fs::symlink(&other_dropin, root.join("tethercam@sym.service.d")).unwrap();
        std::os::unix::fs::symlink(other_dropin.join("vaapi.conf"), dropin.join("link.conf"))
            .unwrap();
        assert_eq!(
            inspect_vaapi_systemd_dropin(&root, &vendor).status,
            VaapiSystemdDropin::Missing
        );
        std::fs::remove_file(root.join("tethercam@sym.service.d")).unwrap();
        std::fs::remove_file(dropin.join("link.conf")).unwrap();

        // Unreadable template or unit drop-in directory fails closed to `Missing`.
        let tpl_dropin = root.join("tethercam@.service.d");
        std::fs::create_dir_all(&tpl_dropin).unwrap();
        std::fs::set_permissions(&tpl_dropin, std::fs::Permissions::from_mode(0o000)).unwrap();
        let tpl_err = inspect_vaapi_systemd_dropin(&root, &vendor);
        std::fs::set_permissions(&tpl_dropin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(tpl_err.status, VaapiSystemdDropin::Missing);

        std::fs::set_permissions(&dropin, std::fs::Permissions::from_mode(0o000)).unwrap();
        let dropin_err = inspect_vaapi_systemd_dropin(&root, &vendor);
        std::fs::set_permissions(&dropin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(dropin_err.status, VaapiSystemdDropin::Missing);

        // Unreadable `systemd_root` (`0o000`) returns `Missing`, never `NotApplicable`.
        let locked = temp.path().join("locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        let locked_rep = inspect_vaapi_systemd_dropin(&locked, &vendor);
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(locked_rep.status, VaapiSystemdDropin::Missing);
    }
}

fn multi_doctor_fixture() -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let temp = tempfile::tempdir().unwrap();
    let sys = temp.path().join("sys");
    let dev = temp.path().join("dev");
    std::fs::create_dir_all(sys.join("class/video4linux/video0")).unwrap();
    std::fs::create_dir_all(dev.join("dri")).unwrap();
    std::fs::write(dev.join("video0"), b"").unwrap();
    std::fs::write(dev.join("dri/renderD128"), b"").unwrap();
    let cfg_path = temp.path().join("multi.toml");
    let multi_toml = format!(
        "{}{}",
        doctor_slot_toml(
            "secret-room-cam",
            1,
            "usb",
            "usb_port = \"1-1\"\nserial = \"NEVER-LEAK-SERIAL\"",
            "auto"
        ),
        doctor_slot_toml(
            "secret-desk-cam",
            2,
            "v4l2",
            "device_path = \"/dev/video0\"",
            "software"
        ),
    );
    write_doctor_toml(&cfg_path, &multi_toml);
    (temp, sys, dev, cfg_path)
}

fn doctor_slot_toml(id: &str, idx: u16, backend: &str, selector: &str, encoder: &str) -> String {
    let rtsp = crate::test_ports::unique_port();
    let onvif = crate::test_ports::unique_port();
    format!(
        "[[cameras]]\n\
         id = \"{id}\"\n\
         camera_backend = \"{backend}\"\n\
         rtsp_address = \"127.0.0.1\"\n\
         rtsp_port = {rtsp}\n\
         onvif_address = \"127.0.0.1\"\n\
         onvif_port = {onvif}\n\
         device_name = \"PRIVATE-NAME-{idx}\"\n\
         endpoint_uuid = \"01020304-0506-4708-890a-00000000{idx:04}\"\n\
         [cameras.credentials]\n\
         username = \"priv-user-{idx}\"\n\
         password = \"priv-pass-secret-{idx}\"\n\
         [cameras.streams]\n\
         encoder = \"{encoder}\"\n\
         [cameras.camera]\n\
         {selector}\n"
    )
}

fn write_doctor_toml(path: &std::path::Path, contents: &str) {
    std::fs::write(path, contents).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn retry_on_port_conflict(f: &mut dyn FnMut() -> Result<(), Error>) -> Result<(), Error> {
    for _ in 0..7 {
        match f() {
            Err(Error::Ports) => {}
            result => return result,
        }
    }
    f()
}

fn doctor_opts(
    cfg_path: &std::path::Path, report: bool, simulate: Option<std::path::PathBuf>,
) -> super::Options {
    super::Options {
        command: super::Command::Doctor,
        config: Some(cfg_path.to_owned()),
        simulate,
        backend: None,
        no_discovery: true,
        report,
    }
}

fn assert_doctor_write_boundaries(
    cfg: &crate::config::ValidatedProcessConfig, opts: &super::Options, host: MultiDoctorHost<'_>,
    len: usize,
) {
    for n in 0..len {
        let mut buf = vec![0u8; n];
        let mut writer: &mut [u8] = &mut buf;
        assert!(
            doctor_multi_slots_at(cfg.slots(), cfg.log_level(), opts, host, &mut writer).is_err()
        );
    }
}

#[test]
fn multi_camera_doctor_formats_human_and_report_without_leaks() {
    use crate::config::ValidatedProcessConfig;

    let (temp, sys, dev, cfg_path) = multi_doctor_fixture();
    let cfg = ValidatedProcessConfig::load(&cfg_path).unwrap();
    let host_disabled = MultiDoctorHost {
        now: 1_900_000_000,
        sys_root: &sys,
        vaapi_env: VaapiHostEnv {
            dev_root: &dev,
            fs_root: temp.path(),
            systemd_root: temp.path(),
            systemd_vendor_root: temp.path(),
            build_enabled: false,
            allow_regular_files: true,
        },
        v4l2_supported: true,
    };

    let mut human = Vec::new();
    let human_opts = doctor_opts(&cfg_path, false, None);
    doctor_multi_slots_at(
        cfg.slots(),
        cfg.log_level(),
        &human_opts,
        host_disabled,
        &mut human,
    )
    .unwrap();
    let human_text = String::from_utf8(human).unwrap();
    assert!(human_text.contains("Multi-camera doctor: 2 slot(s) (1 usb, 1 v4l2)"));
    assert!(human_text.contains("V4L2 host check: 1 video node(s)"));
    assert!(human_text.contains("VA-API check: disabled in this build"));
    assert!(human_text.contains("Multi-camera host readiness checks passed"));
    for secret in [
        "secret-room-cam",
        "secret-desk-cam",
        "PRIVATE-NAME-1",
        "NEVER-LEAK-SERIAL",
        "priv-pass-secret-1",
    ] {
        assert!(
            !human_text.contains(secret),
            "{secret} leaked in {human_text}"
        );
    }
    assert_doctor_write_boundaries(&cfg, &human_opts, host_disabled, human_text.len());

    let host_enabled = MultiDoctorHost {
        vaapi_env: VaapiHostEnv {
            build_enabled: true,
            ..host_disabled.vaapi_env
        },
        ..host_disabled
    };
    let mut rep = Vec::new();
    let rep_opts = doctor_opts(&cfg_path, true, None);
    doctor_multi_slots_at(
        cfg.slots(),
        cfg.log_level(),
        &rep_opts,
        host_enabled,
        &mut rep,
    )
    .unwrap();
    let rep_text = String::from_utf8(rep).unwrap();
    assert!(
        rep_text.contains("slots: 2\nbackend_usb: 1\nbackend_v4l2: 1\nclock: ok\nlisteners: ok\n")
    );
    assert!(rep_text.contains("slot: 1\nslot_backend: usb\nslot_encoder: auto\n"));
    assert!(rep_text.contains("vaapi_build: enabled\nvaapi_device: accessible\nvaapi_render_nodes: 1\nvaapi_accessible_render_nodes: 1\nvaapi_systemd_dropin: n_a\n"));
    assert!(
        rep_text
            .contains("slot: 2\nslot_backend: v4l2\nslot_encoder: software\nv4l2_host_check: ok\n")
    );
    for secret in [
        "secret-room-cam",
        "secret-desk-cam",
        "PRIVATE-NAME-",
        "NEVER-LEAK-SERIAL",
        "priv-pass-secret-",
        "/dev/",
        "127.0.0.1",
    ] {
        assert!(!rep_text.contains(secret), "{secret} leaked in {rep_text}");
    }
    assert_doctor_write_boundaries(&cfg, &rep_opts, host_enabled, rep_text.len());
}

#[test]
fn multi_camera_doctor_handles_clock_ports_simulate_and_platform_errors() {
    use crate::config::ValidatedProcessConfig;

    let mut seen = 0;
    assert!(
        retry_on_port_conflict(&mut || {
            seen += 1;
            if seen == 1 { Err(Error::Ports) } else { Ok(()) }
        })
        .is_ok()
    );
    assert!(matches!(
        retry_on_port_conflict(&mut || Err(Error::Ports)),
        Err(Error::Ports)
    ));

    let (temp, sys, dev, cfg_path) = multi_doctor_fixture();
    let sim_jpeg = temp.path().join("synthetic.jpg");
    std::fs::write(&sim_jpeg, crate::supervisor::testing::jpeg(32, 32)).unwrap();
    let cfg = ValidatedProcessConfig::load(&cfg_path).unwrap();
    let base_host = MultiDoctorHost {
        now: 1_900_000_000,
        sys_root: &sys,
        vaapi_env: VaapiHostEnv {
            dev_root: &dev,
            fs_root: temp.path(),
            systemd_root: temp.path(),
            systemd_vendor_root: temp.path(),
            build_enabled: true,
            allow_regular_files: true,
        },
        v4l2_supported: false,
    };
    let err = doctor_multi_slots_at(
        cfg.slots(),
        cfg.log_level(),
        &doctor_opts(&cfg_path, false, None),
        MultiDoctorHost {
            now: 0,
            ..base_host
        },
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(matches!(err, Error::Clock));

    let busy_port = cfg.slots()[1].to_runtime_config("info").rtsp_port;
    let occupied = TcpListener::bind(("127.0.0.1", busy_port)).unwrap();
    let err = doctor_multi_slots_at(
        cfg.slots(),
        cfg.log_level(),
        &doctor_opts(&cfg_path, false, None),
        base_host,
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(matches!(err, Error::Ports));
    drop(occupied);

    let err = doctor_multi_slots_at(
        cfg.slots(),
        cfg.log_level(),
        &doctor_opts(&cfg_path, false, Some(temp.path().join("missing.jpg"))),
        base_host,
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(matches!(err, Error::Io(_)));

    for (name, bytes) in [
        ("empty.jpg", b"".as_slice()),
        ("corrupt.jpg", b"not a jpeg".as_slice()),
    ] {
        let bad = temp.path().join(name);
        std::fs::write(&bad, bytes).unwrap();
        let err = doctor_multi_slots_at(
            cfg.slots(),
            cfg.log_level(),
            &doctor_opts(&cfg_path, false, Some(bad)),
            base_host,
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(matches!(err, Error::Simulator), "{name}: {err:?}");
    }
}

fn run_fresh_sim_doctor(
    sim_jpeg: &std::path::Path, report: bool, base_host: MultiDoctorHost<'_>,
) -> (
    tempfile::TempDir,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
    crate::config::ValidatedProcessConfig,
    String,
) {
    let mut captured = None;
    retry_on_port_conflict(&mut || {
        let (fix_tmp, fix_sys, fix_dev, fix_cfg_path) = multi_doctor_fixture();
        let fix_cfg = crate::config::ValidatedProcessConfig::load(&fix_cfg_path).unwrap();
        let fix_host = MultiDoctorHost {
            sys_root: &fix_sys,
            vaapi_env: VaapiHostEnv {
                dev_root: &fix_dev,
                fs_root: fix_tmp.path(),
                ..base_host.vaapi_env
            },
            ..base_host
        };
        let mut out = Vec::new();
        let opts = doctor_opts(&fix_cfg_path, report, Some(sim_jpeg.to_owned()));
        doctor_multi_slots_at(
            fix_cfg.slots(),
            fix_cfg.log_level(),
            &opts,
            fix_host,
            &mut out,
        )
        .map(|()| {
            let text = String::from_utf8(out).unwrap();
            captured = Some((fix_tmp, fix_sys, fix_dev, fix_cfg_path, fix_cfg, text));
        })
    })
    .unwrap();
    captured.unwrap()
}

#[test]
fn multi_camera_doctor_simulate_and_platform_guards() {
    use crate::config::ValidatedProcessConfig;

    let (temp, sys, dev, cfg_path) = multi_doctor_fixture();
    let sim_jpeg = temp.path().join("synthetic.jpg");
    std::fs::write(&sim_jpeg, crate::supervisor::testing::jpeg(32, 32)).unwrap();
    let cfg = ValidatedProcessConfig::load(&cfg_path).unwrap();
    let base_host = MultiDoctorHost {
        now: 1_900_000_000,
        sys_root: &sys,
        vaapi_env: VaapiHostEnv {
            dev_root: &dev,
            fs_root: temp.path(),
            systemd_root: temp.path(),
            systemd_vendor_root: temp.path(),
            build_enabled: true,
            allow_regular_files: true,
        },
        v4l2_supported: false,
    };

    let (sim_tmp, sim_sys, sim_dev, sim_cfg_path, sim_cfg, sim_text) =
        run_fresh_sim_doctor(&sim_jpeg, false, base_host);
    let sim_host = MultiDoctorHost {
        sys_root: &sim_sys,
        vaapi_env: VaapiHostEnv {
            dev_root: &sim_dev,
            fs_root: sim_tmp.path(),
            ..base_host.vaapi_env
        },
        ..base_host
    };
    assert!(sim_text.contains("skipped (--simulate)"));
    assert_doctor_write_boundaries(
        &sim_cfg,
        &doctor_opts(&sim_cfg_path, false, Some(sim_jpeg.clone())),
        sim_host,
        sim_text.len(),
    );

    let (_, _, _, _, _, sim_rep) = run_fresh_sim_doctor(&sim_jpeg, true, base_host);
    assert!(!sim_rep.contains("v4l2_host_check:"));

    // Multi-camera `--simulate` runs V4L2 simulator preflight and rejects incompatible `ir` + `nv12`.
    let bad_v4l2_path = temp.path().join("bad_v4l2_sim.toml");
    let bad_v4l2_toml = format!(
        "{}{}",
        doctor_slot_toml("usb-ok", 6, "usb", "usb_port = \"1-6\"", "software"),
        doctor_slot_toml(
            "v4l2-bad-ir-nv12",
            7,
            "v4l2",
            "device_path = \"/dev/video0\"\nstream = \"ir\"\npixel_format = \"nv12\"",
            "software"
        ),
    );
    write_doctor_toml(&bad_v4l2_path, &bad_v4l2_toml);
    let bad_v4l2_cfg = ValidatedProcessConfig::load(&bad_v4l2_path).unwrap();
    let err = doctor_multi_slots_at(
        bad_v4l2_cfg.slots(),
        bad_v4l2_cfg.log_level(),
        &doctor_opts(&bad_v4l2_path, false, Some(sim_jpeg.clone())),
        base_host,
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(matches!(err, Error::Simulator), "{err:?}");

    let mut unsup_out = Vec::new();
    let unsup_opts = doctor_opts(&cfg_path, false, None);
    let err = doctor_multi_slots_at(
        cfg.slots(),
        cfg.log_level(),
        &unsup_opts,
        base_host,
        &mut unsup_out,
    )
    .unwrap_err();
    assert!(matches!(err, Error::V4l2UnsupportedOnPlatform));
    let unsup_text = String::from_utf8(unsup_out).unwrap();
    assert!(unsup_text.contains("unsupported on this platform"));
    assert!(!unsup_text.contains("checks passed"));
    assert_doctor_write_boundaries(&cfg, &unsup_opts, base_host, unsup_text.len());
    let unsup_rep_opts = doctor_opts(&cfg_path, true, None);
    let mut unsup_rep = Vec::new();
    let err = doctor_multi_slots_at(
        cfg.slots(),
        cfg.log_level(),
        &unsup_rep_opts,
        base_host,
        &mut unsup_rep,
    )
    .unwrap_err();
    assert!(matches!(err, Error::V4l2UnsupportedOnPlatform));
    let unsup_rep_text = String::from_utf8(unsup_rep).unwrap();
    assert!(
        unsup_rep_text.contains("v4l2_host_check: unsupported\n"),
        "{unsup_rep_text}"
    );
    assert_doctor_write_boundaries(&cfg, &unsup_rep_opts, base_host, unsup_rep_text.len());
}

#[test]
fn multi_camera_doctor_reports_vaapi_and_icc_failures_cleanly() {
    use crate::config::{CameraBackend, ValidatedProcessConfig};

    let (temp, sys, dev, cfg_path) = multi_doctor_fixture();
    let vaapi_cfg_path = temp.path().join("vaapi_multi.toml");
    let vaapi_toml = format!(
        "{}{}",
        doctor_slot_toml("usb-vaapi", 3, "usb", "usb_port = \"1-3\"", "vaapi"),
        doctor_slot_toml(
            "v4l2-ok",
            4,
            "v4l2",
            "device_path = \"/dev/video0\"",
            "software"
        ),
    );
    write_doctor_toml(&vaapi_cfg_path, &vaapi_toml);
    let vaapi_cfg = ValidatedProcessConfig::load(&vaapi_cfg_path).unwrap();
    let host = MultiDoctorHost {
        now: 1_900_000_000,
        sys_root: &sys,
        vaapi_env: VaapiHostEnv {
            dev_root: &dev,
            fs_root: temp.path(),
            systemd_root: temp.path(),
            systemd_vendor_root: temp.path(),
            build_enabled: false,
            allow_regular_files: true,
        },
        v4l2_supported: true,
    };

    let mut vaapi_out = Vec::new();
    let err = doctor_multi_slots_at(
        vaapi_cfg.slots(),
        vaapi_cfg.log_level(),
        &doctor_opts(&vaapi_cfg_path, true, None),
        host,
        &mut vaapi_out,
    )
    .unwrap_err();
    assert!(matches!(err, Error::VaapiUnavailable));
    let vaapi_text = String::from_utf8(vaapi_out).unwrap();
    assert!(vaapi_text.contains("vaapi_build: disabled\n"));
    assert!(vaapi_text.contains("slot: 2\n"));
    assert_doctor_write_boundaries(
        &vaapi_cfg,
        &doctor_opts(&vaapi_cfg_path, true, None),
        host,
        1,
    );

    // Mixed ICC + V4L2 binds all slots' listeners before rejecting ICC, so a later slot's
    // occupied port fails with Error::Ports instead of Error::IccUnavailable.
    let icc_path = temp.path().join("icc.toml");
    write_doctor_toml(
        &icc_path,
        &doctor_slot_toml("icc-only", 5, "icc", "", "software"),
    );
    let icc_cfg = ValidatedProcessConfig::load(&icc_path).unwrap();
    assert_eq!(icc_cfg.slots()[0].camera_backend(), CameraBackend::Icc);
    let err = doctor_multi_slots_at(
        icc_cfg.slots(),
        icc_cfg.log_level(),
        &doctor_opts(&cfg_path, false, None),
        host,
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(matches!(err, Error::IccUnavailable));
    let mut mixed = icc_cfg.slots().to_vec();
    mixed.push(vaapi_cfg.slots()[1].clone());
    let busy_port = mixed[1].to_runtime_config("info").rtsp_port;
    let occupied = TcpListener::bind(("127.0.0.1", busy_port)).unwrap();
    let err = doctor_multi_slots_at(
        &mixed,
        icc_cfg.log_level(),
        &doctor_opts(&cfg_path, false, None),
        host,
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(matches!(err, Error::Ports));
    drop(occupied);
}
