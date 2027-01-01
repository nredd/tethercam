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
use crate::service::VaapiSystemdDropin;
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
fn selector_canonicalizes_ipv4_mapped_onvif_addresses() {
    let host = vec![
        interface("lo", "127.0.0.1", true),
        interface("eth0", "192.0.2.10", true),
        interface("eth1", "192.0.2.20", true),
        interface("eth0", "2001:db8::1", true),
    ];

    let mut cfg = Config::generate().unwrap();
    cfg.interface = None;
    cfg.onvif_address = "::ffff:0.0.0.0".parse().unwrap();
    let wildcard: Vec<_> = discovery(&cfg, host.clone())
        .unwrap()
        .interfaces()
        .iter()
        .map(|iface| iface.addr.to_string())
        .collect();
    assert_eq!(wildcard, ["192.0.2.10", "192.0.2.20"]);

    cfg.onvif_address = "::ffff:192.0.2.10".parse().unwrap();
    let explicit: Vec<_> = discovery(&cfg, host)
        .unwrap()
        .interfaces()
        .iter()
        .map(|iface| iface.addr.to_string())
        .collect();
    assert_eq!(explicit, ["192.0.2.10"]);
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
        xsi_nil: false,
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

    assert_eq!(
        VaapiHostEnv::prod().systemd_root,
        std::path::Path::new(crate::service::SYSTEMD_SYSTEM_DIR)
    );
    assert_eq!(
        VaapiHostEnv::prod().systemd_vendor_root,
        std::path::Path::new(crate::service::SYSTEMD_VENDOR_DIR)
    );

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
            "systemd unit(s) detected without a drop-in containing `SupplementaryGroups=render` (or `video`) and `DeviceAllow=char-drm rw`; also consider `Environment=MESA_SHADER_CACHE_DISABLE=1` (or `CacheDirectory=` + `Environment=XDG_CACHE_HOME=`) to avoid Mesa shader-cache warnings (see docs/service.md)."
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

fn multi_doctor_host<'a>(
    root: &'a std::path::Path, sys: &'a std::path::Path, dev: &'a std::path::Path,
    build_enabled: bool,
) -> MultiDoctorHost<'a> {
    MultiDoctorHost {
        now: 1_900_000_000,
        sys_root: sys,
        vaapi_env: VaapiHostEnv {
            dev_root: dev,
            fs_root: root,
            systemd_root: root,
            systemd_vendor_root: root,
            build_enabled,
            allow_regular_files: true,
        },
        v4l2_supported: true,
    }
}

struct FreshMultiDoctor {
    temp: tempfile::TempDir,
    sys: std::path::PathBuf,
    dev: std::path::PathBuf,
    cfg_path: std::path::PathBuf,
    cfg: crate::config::ValidatedProcessConfig,
    text: String,
}

fn run_fresh_multi_doctor(report: bool, build_enabled: bool) -> FreshMultiDoctor {
    let mut captured = None;
    retry_on_port_conflict(&mut || {
        let (temp, sys, dev, cfg_path) = multi_doctor_fixture();
        let cfg = crate::config::ValidatedProcessConfig::load(&cfg_path).unwrap();
        let host = multi_doctor_host(temp.path(), &sys, &dev, build_enabled);
        let opts = doctor_opts(&cfg_path, report, None);
        let mut out = Vec::new();
        let result = doctor_multi_slots_at(cfg.slots(), cfg.log_level(), &opts, host, &mut out);
        captured = Some((temp, sys, dev, cfg_path, cfg, out));
        result
    })
    .unwrap();
    let (temp, sys, dev, cfg_path, cfg, out) = captured.unwrap();
    FreshMultiDoctor {
        temp,
        sys,
        dev,
        cfg_path,
        cfg,
        text: String::from_utf8(out).unwrap(),
    }
}

#[test]
fn multi_camera_doctor_formats_human_and_report_without_leaks() {
    let human = run_fresh_multi_doctor(false, false);
    let human_text = &human.text;
    assert!(human_text.contains("Multi-camera doctor: 2 slot(s) (1 usb, 1 v4l2)"));
    assert!(human_text.contains("Slot secret-room-cam (backend=usb, encoder=auto):"));
    assert!(human_text.contains("Slot secret-desk-cam (backend=v4l2, encoder=software):"));
    assert!(!human_text.contains("Slot 1 "));
    assert!(!human_text.contains("Slot 2 "));
    assert!(human_text.contains("V4L2 host check: 1 video node(s)"));
    assert!(human_text.contains("VA-API check: disabled in this build"));
    assert!(human_text.contains("Multi-camera host readiness checks passed"));
    for secret in [
        "PRIVATE-NAME-1",
        "NEVER-LEAK-SERIAL",
        "priv-user-1",
        "priv-pass-secret-1",
    ] {
        assert!(
            !human_text.contains(secret),
            "{secret} leaked in {human_text}"
        );
    }
    let human_opts = doctor_opts(&human.cfg_path, false, None);
    let host_disabled = multi_doctor_host(human.temp.path(), &human.sys, &human.dev, false);
    assert_doctor_write_boundaries(&human.cfg, &human_opts, host_disabled, human_text.len());

    let rep = run_fresh_multi_doctor(true, true);
    let rep_text = &rep.text;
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
        "priv-user-",
        "priv-pass-secret-",
        "/dev/",
        "127.0.0.1",
    ] {
        assert!(!rep_text.contains(secret), "{secret} leaked in {rep_text}");
    }
    let rep_opts = doctor_opts(&rep.cfg_path, true, None);
    let host_enabled = multi_doctor_host(rep.temp.path(), &rep.sys, &rep.dev, true);
    assert_doctor_write_boundaries(&rep.cfg, &rep_opts, host_enabled, rep_text.len());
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
    assert!(vaapi_text.contains("slot: 1\n"));
    assert!(vaapi_text.contains("vaapi_build: disabled\n"));
    assert!(vaapi_text.contains("slot: 2\n"));
    assert!(!vaapi_text.contains("usb-vaapi"));
    assert!(!vaapi_text.contains("v4l2-ok"));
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

#[cfg(feature = "mqtt-tls")]
fn synthetic_ca_pem() -> String {
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut params = rcgen::CertificateParams::default();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    params.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
    ];
    params.self_signed(&key).unwrap().pem()
}

type RunErrorFactory = fn() -> crate::supervisor::RunError;

fn assert_preflight_descriptor_states(
    desc: &PreflightDescriptor, mk_unavail: RunErrorFactory, mk_failed: RunErrorFactory,
    expected_human: [&str; 3],
) {
    assert_eq!(classify_preflight(&Ok(()), desc), PreflightStatus::Ok);
    assert_eq!(
        classify_preflight(&Err(mk_unavail()), desc),
        PreflightStatus::FeatureUnavailable
    );
    assert_eq!(
        classify_preflight(&Err(mk_failed()), desc),
        PreflightStatus::Failed
    );

    let report_key = desc.report_key;
    let cases: [(Option<RunErrorFactory>, &str); 3] = [
        (None, "ok"),
        (Some(mk_unavail), "unavailable"),
        (Some(mk_failed), "error"),
    ];
    for ((mk_err, suffix), human_needle) in cases.into_iter().zip(expected_human) {
        let make_result = || mk_err.map_or(Ok(()), |f| Err(f()));
        let expected_err = mk_err.map(|f| Error::Runtime(f()).to_string());

        let mut rep = Vec::new();
        assert_eq!(
            write_preflight_output(desc, make_result(), true, &mut rep)
                .as_ref()
                .err()
                .map(ToString::to_string),
            expected_err
        );
        assert_eq!(
            String::from_utf8(rep).unwrap(),
            format!("{report_key}: {suffix}\n")
        );

        let mut human = Vec::new();
        assert_eq!(
            write_preflight_output(desc, make_result(), false, &mut human)
                .as_ref()
                .err()
                .map(ToString::to_string),
            expected_err
        );
        assert!(String::from_utf8(human).unwrap().contains(human_needle));

        let mut full: &mut [u8] = &mut [];
        assert!(matches!(
            write_preflight_output(desc, make_result(), true, &mut full),
            Err(Error::Io(_))
        ));
        assert!(matches!(
            write_preflight_output(desc, make_result(), false, &mut full),
            Err(Error::Io(_))
        ));
    }
}

#[test]
fn preflight_classifiers_and_outputs_cover_all_states() {
    use crate::supervisor::RunError;

    assert_preflight_descriptor_states(
        &DETECT_PREFLIGHT,
        || RunError::DetectionUnavailable,
        || RunError::DetectionModel,
        [
            "ONNX model verified and loaded.",
            "--features detect-onnx",
            "detect.model_path",
        ],
    );
    assert_preflight_descriptor_states(
        &MQTT_TLS_PREFLIGHT,
        || RunError::MqttTlsUnavailable,
        || RunError::MqttTls,
        [
            "TLS configuration and trust store ready.",
            "--features mqtt-tls",
            "mqtt.ca_cert_path",
        ],
    );
    assert_preflight_descriptor_states(
        &VIDEOTOOLBOX_PREFLIGHT,
        || RunError::preflight_videotoolbox().unwrap_err(),
        || RunError::Worker,
        [
            "hardware H.264 encoder available.",
            "VideoToolbox check: unavailable",
            "failed to initialize hardware H.264 encoder",
        ],
    );

    // Verify original `RunError` is preserved verbatim (including distinct `Failed` variants).
    let mut out = Vec::new();
    let err = write_preflight_output(&DETECT_PREFLIGHT, Err(RunError::Worker), true, &mut out)
        .unwrap_err();
    assert!(matches!(err, Error::Runtime(RunError::Worker)));
    assert_eq!(String::from_utf8(out).unwrap(), "detect_preflight: error\n");
}

#[test]
fn runtime_preflights_skip_disabled_and_propagate_io_errors() {
    use crate::config::VideoEncoder;
    use crate::supervisor::RunError;

    // Disabled detection and plain (non-TLS) MQTT are no-ops.
    let mut cfg = Config::generate().unwrap();
    let mut out = Vec::new();
    write_runtime_preflights(&cfg, false, &mut out).unwrap();
    assert_eq!(out, [] as [u8; 0]);

    cfg.mqtt.enabled = true;
    cfg.mqtt.tls = false;
    write_runtime_preflights(&cfg, true, &mut out).unwrap();
    assert_eq!(out, [] as [u8; 0]);

    // Enabled detect with missing model and enabled MQTT TLS with missing CA fail closed and
    // emit both preflight lines while returning the first error.
    let temp = tempfile::tempdir().unwrap();
    cfg.detect.enabled = true;
    cfg.detect.model_path = Some(temp.path().join("secret-missing-model.onnx"));
    cfg.detect.model_sha256 = Some("0".repeat(64));
    cfg.mqtt.tls = true;
    cfg.mqtt.broker_host = "192.0.2.20".into();
    cfg.mqtt.broker_port = 8883;
    cfg.mqtt.ca_cert_path = Some(temp.path().join("secret-missing-ca.pem"));

    let mut rep = Vec::new();
    let err = write_runtime_preflights(&cfg, true, &mut rep).unwrap_err();
    let rep_text = String::from_utf8(rep).unwrap();
    assert!(!rep_text.contains("secret-missing"), "{rep_text}");
    assert!(rep_text.contains("detect_preflight: "), "{rep_text}");
    assert!(rep_text.contains("mqtt_tls_preflight: "), "{rep_text}");
    #[cfg(feature = "detect-onnx")]
    assert!(matches!(err, Error::Runtime(RunError::DetectionModel)));
    #[cfg(not(feature = "detect-onnx"))]
    assert!(matches!(
        err,
        Error::Runtime(RunError::DetectionUnavailable)
    ));

    // Write failures propagate immediately as Error::Io on VideoToolbox, detect, and MQTT TLS.
    let mut full: &mut [u8] = &mut [];
    let mut vt_only = Config::generate().unwrap();
    vt_only.streams.encoder = VideoEncoder::VideoToolbox;
    assert!(matches!(
        write_runtime_preflights(&vt_only, true, &mut full),
        Err(Error::Io(_))
    ));
    assert!(matches!(
        write_runtime_preflights(&cfg, true, &mut full),
        Err(Error::Io(_))
    ));
    let mut mqtt_only = Config::generate().unwrap();
    mqtt_only.mqtt.enabled = true;
    mqtt_only.mqtt.tls = true;
    mqtt_only.mqtt.broker_host = "192.0.2.20".into();
    mqtt_only.mqtt.broker_port = 8883;
    assert!(matches!(
        write_runtime_preflights(&mqtt_only, true, &mut full),
        Err(Error::Io(_))
    ));
}

#[test]
fn runtime_preflights_validate_enabled_detect_and_mqtt_tls() {
    use crate::supervisor::RunError;

    #[cfg(any(feature = "detect-onnx", feature = "mqtt-tls"))]
    let temp = tempfile::tempdir().unwrap();

    #[cfg(feature = "detect-onnx")]
    {
        let (bytes, sha) = crate::detect::onnx::synthetic_nanodet_model();
        let model_path = temp.path().join("nanodet.onnx");
        std::fs::write(&model_path, &bytes).unwrap();
        let mut ok_detect = Config::generate().unwrap();
        ok_detect.detect.enabled = true;
        ok_detect.detect.model_path = Some(model_path);
        ok_detect.detect.model_sha256 = Some(sha);
        let mut ok_out = Vec::new();
        write_runtime_preflights(&ok_detect, false, &mut ok_out).unwrap();
        assert!(
            String::from_utf8(ok_out)
                .unwrap()
                .contains("ONNX model verified and loaded.")
        );
    }

    #[cfg(feature = "mqtt-tls")]
    {
        let ca_path = temp.path().join("ca.pem");
        std::fs::write(&ca_path, synthetic_ca_pem()).unwrap();
        let mut ok_tls = Config::generate().unwrap();
        ok_tls.mqtt.enabled = true;
        ok_tls.mqtt.tls = true;
        ok_tls.mqtt.broker_host = "192.0.2.20".into();
        ok_tls.mqtt.broker_port = 8883;
        ok_tls.mqtt.ca_cert_path = Some(ca_path);
        let mut tls_out = Vec::new();
        write_runtime_preflights(&ok_tls, true, &mut tls_out).unwrap();
        assert_eq!(
            String::from_utf8(tls_out).unwrap(),
            "mqtt_tls_preflight: ok\n"
        );

        ok_tls.mqtt.ca_cert_path = Some(temp.path().join("absent-ca.pem"));
        let mut bad_tls_out = Vec::new();
        let err = write_runtime_preflights(&ok_tls, false, &mut bad_tls_out).unwrap_err();
        assert!(matches!(err, Error::Runtime(RunError::MqttTls)));
        assert!(
            String::from_utf8(bad_tls_out)
                .unwrap()
                .contains("failed to initialize TLS")
        );
    }
    #[cfg(not(feature = "mqtt-tls"))]
    {
        let mut no_tls = Config::generate().unwrap();
        no_tls.mqtt.enabled = true;
        no_tls.mqtt.tls = true;
        no_tls.mqtt.broker_host = "192.0.2.20".into();
        no_tls.mqtt.broker_port = 8883;
        let err = write_runtime_preflights(&no_tls, true, &mut Vec::new()).unwrap_err();
        assert!(matches!(err, Error::Runtime(RunError::MqttTlsUnavailable)));
    }
}

#[test]
fn videotoolbox_preflight_fails_closed_when_h264_enabled() {
    use crate::config::{Streams, SubStreamConfig, VideoEncoder};
    use crate::supervisor::{PipelineError, RunError};

    // Skips software and MJPEG-only configs.
    let mjpeg_only = Streams {
        h264: false,
        mjpeg: true,
        sub: SubStreamConfig {
            enabled: false,
            ..SubStreamConfig::default()
        },
        encoder: VideoEncoder::VideoToolbox,
        ..Streams::default()
    };
    let mut out = Vec::new();
    write_videotoolbox_preflight(&mjpeg_only, false, &mut out).unwrap();
    write_videotoolbox_preflight(&Streams::default(), true, &mut out).unwrap();
    assert_eq!(out, [] as [u8; 0]);

    // Main H.264 and sub-stream-only H.264 both fail closed for VideoToolbox.
    for streams in [
        Streams {
            encoder: VideoEncoder::VideoToolbox,
            ..Streams::default()
        },
        Streams {
            h264: false,
            mjpeg: true,
            sub: SubStreamConfig {
                enabled: true,
                ..SubStreamConfig::default()
            },
            encoder: VideoEncoder::VideoToolbox,
            ..Streams::default()
        },
    ] {
        let mut human = Vec::new();
        let err = write_videotoolbox_preflight(&streams, false, &mut human).unwrap_err();
        assert!(matches!(
            err,
            Error::Runtime(RunError::Pipeline(PipelineError::Encode(_)))
        ));
        assert!(
            String::from_utf8(human)
                .unwrap()
                .contains("VideoToolbox check: unavailable")
        );

        let mut rep = Vec::new();
        let err = write_videotoolbox_preflight(&streams, true, &mut rep).unwrap_err();
        assert!(matches!(
            err,
            Error::Runtime(RunError::Pipeline(PipelineError::Encode(_)))
        ));
        assert_eq!(
            String::from_utf8(rep).unwrap(),
            "videotoolbox_build: unavailable\n"
        );

        let mut full: &mut [u8] = &mut [];
        assert!(matches!(
            write_videotoolbox_preflight(&streams, false, &mut full),
            Err(Error::Io(_))
        ));
        assert!(matches!(
            write_videotoolbox_preflight(&streams, true, &mut full),
            Err(Error::Io(_))
        ));
    }
}

#[test]
fn multi_camera_doctor_runs_videotoolbox_detect_and_mqtt_tls_preflights() {
    use crate::config::ValidatedProcessConfig;
    use crate::supervisor::{PipelineError, RunError};

    let (temp, sys, dev, _) = multi_doctor_fixture();
    let host = multi_doctor_host(temp.path(), &sys, &dev, true);

    let vt_path = temp.path().join("vt_multi.toml");
    let missing_model = temp.path().join("secret-slot-model.onnx");
    let missing_ca = temp.path().join("secret-slot-ca.pem");
    let sha = "0".repeat(64);

    for report in [false, true] {
        let mut captured = None;
        let err = retry_on_port_conflict(&mut || {
            let vt_toml = format!(
                "{}{}\n[cameras.detect]\nenabled = true\nmodel_path = {}\nmodel_sha256 = \"{sha}\"\n[cameras.mqtt]\nenabled = true\nbroker_host = \"192.0.2.20\"\nbroker_port = 8883\ntls = true\nca_cert_path = {}\nusername = \"priv-mqtt-user\"\npassword = \"priv-mqtt-pass\"\n",
                doctor_slot_toml("usb-vt", 8, "usb", "usb_port = \"1-8\"", "videotoolbox"),
                doctor_slot_toml("usb-det", 9, "usb", "usb_port = \"1-9\"", "software"),
                toml::Value::String(missing_model.display().to_string()),
                toml::Value::String(missing_ca.display().to_string()),
            );
            write_doctor_toml(&vt_path, &vt_toml);
            let vt_cfg = ValidatedProcessConfig::load(&vt_path).unwrap();
            let opts = doctor_opts(&vt_path, report, None);
            let mut buf = Vec::new();
            let result =
                doctor_multi_slots_at(vt_cfg.slots(), vt_cfg.log_level(), &opts, host, &mut buf);
            captured = Some((vt_cfg, opts, buf));
            result
        })
        .unwrap_err();
        let (vt_cfg, opts, buf) = captured.unwrap();
        assert!(matches!(
            err,
            Error::Runtime(RunError::Pipeline(PipelineError::Encode(_)))
        ));
        let text = String::from_utf8(buf).unwrap();
        assert!(!text.contains("secret-slot-"), "{text}");
        assert!(!text.contains("priv-mqtt-"), "{text}");
        assert_doctor_write_boundaries(&vt_cfg, &opts, host, text.len());
    }

    #[cfg(all(feature = "detect-onnx", feature = "mqtt-tls"))]
    {
        let (bytes, valid_sha) = crate::detect::onnx::synthetic_nanodet_model();
        let model_path = temp.path().join("valid-slot-model.onnx");
        std::fs::write(&model_path, &bytes).unwrap();
        let ca_path = temp.path().join("valid-slot-ca.pem");
        std::fs::write(&ca_path, synthetic_ca_pem()).unwrap();
        let ok_path = temp.path().join("ok_detect_multi.toml");
        let mut captured = None;
        retry_on_port_conflict(&mut || {
            let ok_toml = format!(
                "{}\n[cameras.detect]\nenabled = true\nmodel_path = {}\nmodel_sha256 = \"{valid_sha}\"\n[cameras.mqtt]\nenabled = true\nbroker_host = \"192.0.2.20\"\nbroker_port = 8883\ntls = true\nca_cert_path = {}\nusername = \"priv-mqtt-user\"\npassword = \"priv-mqtt-pass\"\n{}",
                doctor_slot_toml("usb-ok-det", 10, "usb", "usb_port = \"1-10\"", "software"),
                toml::Value::String(model_path.display().to_string()),
                toml::Value::String(ca_path.display().to_string()),
                doctor_slot_toml("usb-ok-2", 11, "usb", "usb_port = \"1-11\"", "software"),
            );
            write_doctor_toml(&ok_path, &ok_toml);
            let ok_cfg = ValidatedProcessConfig::load(&ok_path).unwrap();
            let opts = doctor_opts(&ok_path, true, None);
            let mut rep = Vec::new();
            let result =
                doctor_multi_slots_at(ok_cfg.slots(), ok_cfg.log_level(), &opts, host, &mut rep);
            captured = Some(rep);
            result
        })
        .unwrap();
        let rep_text = String::from_utf8(captured.unwrap()).unwrap();
        assert!(rep_text.contains("detect_preflight: ok\n"), "{rep_text}");
        assert!(rep_text.contains("mqtt_tls_preflight: ok\n"), "{rep_text}");
        assert!(!rep_text.contains("valid-slot-"), "{rep_text}");
    }
}

#[test]
fn format_battery_power_covers_all_power_sources_and_missing_percent() {
    use crate::sony::{Battery, PowerSource};

    assert_eq!(format_battery_power(None), "unknown");
    for (reading, expected) in [
        (
            Battery {
                percent: Some(87),
                indicator: Some(0x0E),
                source: PowerSource::Usb,
            },
            "87% (usb)",
        ),
        (
            Battery {
                percent: Some(64),
                indicator: Some(0x05),
                source: PowerSource::Battery,
            },
            "64% (battery)",
        ),
        (
            Battery {
                percent: Some(0),
                indicator: Some(0xFF),
                source: PowerSource::NoBattery,
            },
            "0% (no_battery)",
        ),
        (
            Battery {
                percent: Some(50),
                indicator: None,
                source: PowerSource::Unknown,
            },
            "50% (unknown)",
        ),
        (
            Battery {
                percent: None,
                indicator: Some(0x10),
                source: PowerSource::Usb,
            },
            "usb",
        ),
        (
            Battery {
                percent: None,
                indicator: Some(0x05),
                source: PowerSource::Battery,
            },
            "battery",
        ),
        (
            Battery {
                percent: None,
                indicator: Some(0xFF),
                source: PowerSource::NoBattery,
            },
            "no_battery",
        ),
        (
            Battery {
                percent: None,
                indicator: Some(0x00),
                source: PowerSource::Unknown,
            },
            "unknown",
        ),
    ] {
        assert_eq!(format_battery_power(Some(reading)), expected);
    }
}

#[tokio::test]
async fn probe_and_sony_capability_formatter_emit_readable_operator_output() {
    use crate::ptp::DeviceInfo;
    use crate::sony::{Capabilities, ExtDeviceInfo, PropertyTable, Protocol};
    use crate::supervisor::testing::Factory;
    use crate::transport::sim::sony::{Priority, Shutter, SonySimConfig, sony_camera};

    let empty_caps = Capabilities::detect(
        Protocol::V200,
        &DeviceInfo::default(),
        &ExtDeviceInfo {
            version: 200,
            properties: Vec::new(),
            controls: Vec::new(),
        },
        &PropertyTable::new(),
    );
    assert_eq!(
        format_sony_capabilities(&empty_caps),
        "live_view=false still_capture=false set_property=false battery=false priority_mode=false"
    );

    let full_cam = sony_camera(SonySimConfig {
        warmup_reads: 0,
        battery_indicator: 0x0E,
        battery_remaining: 87,
        ..SonySimConfig::default()
    });
    let mut full_out = Vec::new();
    probe(Factory::new(vec![full_cam]), &mut full_out)
        .await
        .unwrap();
    let full_text = String::from_utf8(full_out).unwrap();
    assert_eq!(
        full_text,
        "Camera: PC Remote; protocol V200\n\
         Capabilities: live_view=true still_capture=true set_property=true battery=true priority_mode=true\n\
         Battery/power: 87% (usb)\n"
    );

    let partial_cam = sony_camera(SonySimConfig {
        warmup_reads: 0,
        shutter: Shutter::NoControls,
        priority: Priority::Absent,
        battery_indicator: 0x05,
        battery_remaining: 42,
        ..SonySimConfig::default()
    });
    let mut partial_out = Vec::new();
    probe(Factory::new(vec![partial_cam]), &mut partial_out)
        .await
        .unwrap();
    let partial_text = String::from_utf8(partial_out).unwrap();
    assert_eq!(
        partial_text,
        "Camera: PC Remote; protocol V200\n\
         Capabilities: live_view=true still_capture=false set_property=true battery=true priority_mode=false\n\
         Battery/power: 42% (battery)\n"
    );
}
