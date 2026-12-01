//! Host network interface lookup for ONVIF `GetNetworkInterfaces`.
//!
//! References:
//! - [ONVIF Core Specification, Device management](https://www.onvif.org/specs/core/ONVIF-Core-Specification.pdf)
//! - [Linux sysfs network class ABI](https://www.kernel.org/doc/Documentation/ABI/testing/sysfs-class-net)

use std::net::IpAddr;

use super::model::NetworkInterface;
use super::service::NetworkInterfaceSource;

/// Resolve `GetNetworkInterfaces` from the host network interface matching the connection's
/// local IP address, falling back to the model's persisted description when unavailable.
#[derive(Debug, Clone, Copy, Default)]
pub struct HostNetworkInterfaces;

impl NetworkInterfaceSource for HostNetworkInterfaces {
    fn network_interface(&self, local_ip: IpAddr) -> Option<NetworkInterface> {
        resolve_host(local_ip)
    }
}

#[cfg(target_os = "linux")]
fn resolve_host(local_ip: IpAddr) -> Option<NetworkInterface> {
    linux::resolve_host(local_ip)
}

#[cfg(not(target_os = "linux"))]
fn resolve_host(_local_ip: IpAddr) -> Option<NetworkInterface> {
    None
}

/// Validate a [`NetworkInterface`] supplied by a [`NetworkInterfaceSource`], normalizing its
/// hardware address to lowercase and rejecting empty names or non-unicast/all-zero MACs.
pub(crate) fn validated_network_interface(iface: NetworkInterface) -> Option<NetworkInterface> {
    if iface.name.trim().is_empty() {
        return None;
    }
    let hw_address = parse_unicast_mac(iface.hw_address.as_bytes())?;
    Some(NetworkInterface {
        name: iface.name,
        hw_address,
    })
}

/// Parse and normalize a six-octet colon-separated unicast MAC address. Total over arbitrary bytes.
pub(crate) fn parse_unicast_mac(raw: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(raw).ok()?.trim();
    let mut octets = [0_u8; 6];
    let mut parts = text.split(':');
    for slot in &mut octets {
        *slot = parse_octet(parts.next()?)?;
    }
    if parts.next().is_some() {
        return None;
    }
    // Reject all-zero, broadcast (`ff:ff:ff:ff:ff:ff`), and multicast addresses (I/G bit set).
    if octets == [0; 6] || octets[0] & 0x01 != 0 {
        return None;
    }
    Some(format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        octets[0], octets[1], octets[2], octets[3], octets[4], octets[5]
    ))
}

fn parse_octet(part: &str) -> Option<u8> {
    let [hi, lo] = part.as_bytes() else {
        return None;
    };
    Some((hex_nibble(*hi)? << 4) | hex_nibble(*lo)?)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(any(target_os = "linux", test))]
mod linux {
    use std::fs::File;
    use std::io::Read;
    use std::net::IpAddr;
    use std::path::Path;

    use super::parse_unicast_mac;
    use crate::onvif::model::NetworkInterface;

    /// Bound sysfs reads: a valid MAC plus newline is 18 bytes.
    const MAX_SYSFS_ADDRESS_BYTES: u16 = 64;

    #[cfg(target_os = "linux")]
    const SYSFS_NET_ROOT: &str = "/sys/class/net";

    #[cfg(target_os = "linux")]
    pub(super) fn resolve_host(local_ip: IpAddr) -> Option<NetworkInterface> {
        resolve_with(local_ip, if_addrs::get_if_addrs, Path::new(SYSFS_NET_ROOT))
    }

    pub(super) fn resolve_with(
        local_ip: IpAddr, list: fn() -> std::io::Result<Vec<if_addrs::Interface>>,
        sysfs_root: &Path,
    ) -> Option<NetworkInterface> {
        let interfaces = list().ok()?;
        resolve_from(local_ip, &interfaces, sysfs_root)
    }

    pub(super) fn resolve_from(
        local_ip: IpAddr, interfaces: &[if_addrs::Interface], sysfs_root: &Path,
    ) -> Option<NetworkInterface> {
        let target_ip = local_ip.to_canonical();
        if target_ip.is_loopback() || target_ip.is_unspecified() || target_ip.is_multicast() {
            return None;
        }
        interfaces.iter().find_map(|iface| {
            if iface.is_loopback() || iface.is_p2p() || iface.ip().to_canonical() != target_ip {
                return None;
            }
            let hw_address = read_sysfs_mac(sysfs_root, &iface.name)?;
            Some(NetworkInterface {
                name: iface.name.clone(),
                hw_address,
            })
        })
    }

    pub(super) fn safe_interface_name(name: &str) -> bool {
        !name.is_empty()
            && name != "."
            && name != ".."
            && !name.bytes().any(|b| {
                matches!(b, b'/' | b'\\') || b.is_ascii_control() || b.is_ascii_whitespace()
            })
    }

    pub(super) fn read_sysfs_mac(sysfs_root: &Path, name: &str) -> Option<String> {
        if !safe_interface_name(name) {
            return None;
        }
        let path = sysfs_root.join(name).join("address");
        let file = File::open(path).ok()?;
        let mut bytes = Vec::new();
        file.take(u64::from(MAX_SYSFS_ADDRESS_BYTES) + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() > usize::from(MAX_SYSFS_ADDRESS_BYTES) {
            return None;
        }
        parse_unicast_mac(&bytes)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::net::IpAddr;
    use std::path::Path;

    use proptest::prelude::*;

    use super::*;

    fn iface(name: &str, ip: &str, is_p2p: bool) -> if_addrs::Interface {
        let addr = match ip.parse::<IpAddr>().unwrap() {
            IpAddr::V4(ip) => if_addrs::IfAddr::V4(if_addrs::Ifv4Addr {
                ip,
                prefixlen: 24,
                netmask: "255.255.255.0".parse().unwrap(),
                broadcast: None,
            }),
            IpAddr::V6(ip) => if_addrs::IfAddr::V6(if_addrs::Ifv6Addr {
                ip,
                prefixlen: 64,
                netmask: "ffff:ffff:ffff:ffff::".parse().unwrap(),
                broadcast: None,
            }),
        };
        if_addrs::Interface {
            name: name.to_owned(),
            addr,
            index: Some(2),
            oper_status: if_addrs::IfOperStatus::Up,
            is_p2p,
            #[cfg(windows)]
            adapter_name: "synthetic".to_owned(),
        }
    }

    fn write_sysfs_mac(root: &Path, name: &str, contents: &[u8]) {
        let dir = root.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("address"), contents).unwrap();
    }

    #[test]
    fn parses_valid_unicast_macs_and_rejects_invalid_ones() {
        assert_eq!(
            parse_unicast_mac(b" 12:34:56:78:9A:BC\n").as_deref(),
            Some("12:34:56:78:9a:bc")
        );
        // Locally administered unicast MACs (such as KVM `52:54:00:*`) remain accepted.
        assert_eq!(
            parse_unicast_mac(b"52:54:00:12:34:56").as_deref(),
            Some("52:54:00:12:34:56")
        );
        assert_eq!(
            parse_unicast_mac(b"02:00:00:00:00:01").as_deref(),
            Some("02:00:00:00:00:01")
        );

        for invalid in [
            b"".as_slice(),
            b"\xff\xfe",
            b"00:00:00:00:00:00",
            b"ff:ff:ff:ff:ff:ff",
            b"01:00:5e:00:00:01",
            b"13:34:56:78:9a:bc",
            b"12:34:56:78:9a",
            b"12:34:56:78:9a:bc:de",
            b"1:34:56:78:9a:bc",
            b"123:34:56:78:9a:bc",
            b"zz:34:56:78:9a:bc",
            b"0z:34:56:78:9a:bc",
            b"+1:34:56:78:9a:bc",
            b"12-34-56-78-9a-bc",
        ] {
            assert_eq!(
                parse_unicast_mac(invalid),
                None,
                "unexpectedly accepted {invalid:?}"
            );
        }
    }

    proptest! {
        #[test]
        fn parse_unicast_mac_never_panics_on_arbitrary_bytes(bytes in any::<Vec<u8>>()) {
            let _ = parse_unicast_mac(&bytes);
        }

        #[test]
        fn parse_unicast_mac_roundtrips_arbitrary_octets(octets in any::<[u8; 6]>()) {
            let formatted = format!(
                "{:02X}:{:02x}:{:02X}:{:02x}:{:02X}:{:02x}",
                octets[0], octets[1], octets[2], octets[3], octets[4], octets[5]
            );
            let expected = (octets != [0; 6] && (octets[0] & 0x01) == 0)
                .then(|| formatted.to_ascii_lowercase());
            prop_assert_eq!(parse_unicast_mac(formatted.as_bytes()), expected);
        }
    }

    #[test]
    fn validates_and_normalizes_resolved_interface() {
        assert_eq!(
            validated_network_interface(NetworkInterface {
                name: "eth0".into(),
                hw_address: "12:34:56:78:9A:BC".into(),
            }),
            Some(NetworkInterface {
                name: "eth0".into(),
                hw_address: "12:34:56:78:9a:bc".into(),
            })
        );
        assert_eq!(
            validated_network_interface(NetworkInterface {
                name: "   ".into(),
                hw_address: "12:34:56:78:9a:bc".into(),
            }),
            None
        );
        assert_eq!(
            validated_network_interface(NetworkInterface {
                name: "eth0".into(),
                hw_address: "00:00:00:00:00:00".into(),
            }),
            None
        );
    }

    #[test]
    fn interface_name_validation_blocks_path_traversal_and_control_bytes() {
        assert!(linux::safe_interface_name("eth0"));
        assert!(linux::safe_interface_name("enp3s0.10"));
        for bad in [
            "", ".", "..", "eth/0", "eth\\0", "eth\0", "eth\x01", "eth 0", "../eth0",
        ] {
            assert!(!linux::safe_interface_name(bad), "accepted {bad:?}");
        }
    }

    #[test]
    fn sysfs_reader_enforces_bounds_and_handles_missing_or_directory_entries() {
        let dir = tempfile::tempdir().unwrap();
        write_sysfs_mac(dir.path(), "eth0", b"12:34:56:78:9A:BC\n");
        assert_eq!(
            linux::read_sysfs_mac(dir.path(), "eth0").as_deref(),
            Some("12:34:56:78:9a:bc")
        );
        assert_eq!(linux::read_sysfs_mac(dir.path(), "../eth0"), None);
        assert_eq!(linux::read_sysfs_mac(dir.path(), "missing"), None);

        let dir_address = dir.path().join("dir_addr/address");
        fs::create_dir_all(&dir_address).unwrap();
        assert_eq!(linux::read_sysfs_mac(dir.path(), "dir_addr"), None);

        write_sysfs_mac(dir.path(), "too_long", &"a".repeat(80).into_bytes());
        assert_eq!(linux::read_sysfs_mac(dir.path(), "too_long"), None);
    }

    #[test]
    fn resolves_matching_interface_for_local_ip_and_falls_back_otherwise() {
        let dir = tempfile::tempdir().unwrap();
        write_sysfs_mac(dir.path(), "lo", b"00:00:00:00:00:00\n");
        write_sysfs_mac(dir.path(), "tun0", b"02:11:22:33:44:55\n");
        write_sysfs_mac(dir.path(), "eth0", b"12:34:56:78:9A:BC\n");
        write_sysfs_mac(dir.path(), "eth1", b"02:AA:BB:CC:DD:EE\n");
        write_sysfs_mac(dir.path(), "bad0", b"00:00:00:00:00:00\n");

        let list = vec![
            iface("lo", "127.0.0.1", false),
            iface("tun0", "192.0.2.10", true),
            iface("bad0", "192.0.2.10", false),
            iface("eth0", "192.0.2.10", false),
            iface("eth1", "2001:db8::10", false),
        ];

        assert_eq!(
            linux::resolve_from("192.0.2.10".parse().unwrap(), &list, dir.path()),
            Some(NetworkInterface {
                name: "eth0".into(),
                hw_address: "12:34:56:78:9a:bc".into(),
            })
        );
        // IPv4-mapped IPv6 local addresses canonicalize to IPv4.
        assert_eq!(
            linux::resolve_from("::ffff:192.0.2.10".parse().unwrap(), &list, dir.path()),
            Some(NetworkInterface {
                name: "eth0".into(),
                hw_address: "12:34:56:78:9a:bc".into(),
            })
        );
        assert_eq!(
            linux::resolve_from("2001:db8::10".parse().unwrap(), &list, dir.path()),
            Some(NetworkInterface {
                name: "eth1".into(),
                hw_address: "02:aa:bb:cc:dd:ee".into(),
            })
        );
        assert_eq!(
            linux::resolve_from("203.0.113.9".parse().unwrap(), &list, dir.path()),
            None
        );

        for non_unicast in [
            "127.0.0.1",
            "::1",
            "::ffff:127.0.0.1",
            "0.0.0.0",
            "224.0.0.1",
        ] {
            assert_eq!(
                linux::resolve_from(non_unicast.parse().unwrap(), &list, dir.path()),
                None,
                "{non_unicast}"
            );
        }
    }

    #[test]
    fn resolve_with_handles_enumeration_errors_and_host_loopback() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            linux::resolve_with(
                "192.0.2.10".parse().unwrap(),
                || Err(std::io::Error::other("synthetic if_addrs failure")),
                dir.path(),
            ),
            None
        );
        assert_eq!(
            linux::resolve_with("192.0.2.10".parse().unwrap(), || Ok(Vec::new()), dir.path(),),
            None
        );
        assert_eq!(
            HostNetworkInterfaces.network_interface("127.0.0.1".parse().unwrap()),
            None
        );
    }
}
