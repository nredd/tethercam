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
