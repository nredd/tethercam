//! Pure sysfs V4L2 topology reader (re-exporting multi-device candidate selection).
//!
//! All filesystem reads accept a configurable `sys_root: &Path` (e.g. `/sys` in production, a
//! `tempfile::TempDir` in tests) so the entire sysfs topology parser runs identically on Linux
//! and macOS without touching host hardware.
//!
//! References:
//! - [Linux sysfs `video4linux` class](https://docs.kernel.org/userspace-api/media/v4l/dev-capture.html)
//! - [Linux USB sysfs naming (`<bus>-<port>(.<port>)*`)](https://docs.kernel.org/admin-guide/sysfs-rules.html)

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use super::V4l2Error;
use super::bus::V4l2DeviceInfo;
pub use super::select::{SelectFilter, SelectedDevice, formats_match_stream, select_device};
use crate::secret::{Secret, is_unprintable};

/// Maximum number of bytes read from a single sysfs attribute file.
const MAX_SYSFS_ATTR_BYTES: u64 = 4096;

/// Maximum length in bytes of a sanitized sysfs text attribute (`name`, `serial`, `usb_port`).
const MAX_SYSFS_TEXT_LEN: usize = 256;

/// Maximum length in bytes of a USB topology port name (e.g. `"1-2.3.4"`).
const MAX_USB_PORT_LEN: usize = 64;

/// Maximum parent-directory steps walked above `<node>/device` when searching for USB attributes.
const MAX_USB_ANCESTOR_DEPTH: usize = 4;

/// Parsed topology metadata for one `/sys/class/video4linux/videoN` entry.
///
/// Its manual `Debug` implementation redacts `serial`.
#[derive(Clone)]
pub struct SysfsVideoNode {
    /// Numeric suffix `N` from `videoN`.
    pub video_number: u32,
    /// Optional sanitized card/node name from `name`.
    pub name: Option<String>,
    /// Optional V4L2 per-device node index from `index`.
    pub node_index: Option<u32>,
    /// Optional USB vendor ID (`idVendor`).
    pub vendor_id: Option<u16>,
    /// Optional USB product ID (`idProduct`).
    pub product_id: Option<u16>,
    /// Optional USB serial number (`serial`, redacted in `Debug`).
    pub serial: Option<Secret>,
    /// Optional USB topology port path (e.g. `"2-1"` or `"1-2.3"`).
    pub usb_port: Option<String>,
}

impl SysfsVideoNode {
    /// Populate unset USB topology and node-index fields on `info` from this sysfs entry.
    pub fn enrich(&self, info: &mut V4l2DeviceInfo) {
        if info.vendor_id.is_none() {
            info.vendor_id = self.vendor_id;
        }
        if info.product_id.is_none() {
            info.product_id = self.product_id;
        }
        if info.serial.is_none() {
            info.serial.clone_from(&self.serial);
        }
        if info.usb_port.is_none() {
            info.usb_port.clone_from(&self.usb_port);
        }
        if info.node_index.is_none() {
            info.node_index = self.node_index;
        }
    }
}

impl fmt::Debug for SysfsVideoNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SysfsVideoNode")
            .field("video_number", &self.video_number)
            .field("name", &self.name)
            .field("node_index", &self.node_index)
            .field("vendor_id", &self.vendor_id)
            .field("product_id", &self.product_id)
            .field("serial", &self.serial)
            .field("usb_port", &self.usb_port)
            .finish()
    }
}

/// Parse a `videoN` directory name (e.g. `"video0"` -> `Some(0)`), rejecting non-video entries
/// and leading-zero aliases such as `"video01"`.
fn parse_video_node_name(name: &str) -> Option<u32> {
    let suffix = name.strip_prefix("video")?;
    if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if suffix.len() > 1 && suffix.starts_with('0') {
        return None;
    }
    suffix.parse::<u32>().ok()
}

/// Parse a four-hex-digit sysfs USB ID (`idVendor` or `idProduct`) from raw bytes.
///
/// Total over arbitrary input bytes; trims surrounding ASCII whitespace and trailing NUL bytes.
fn parse_hex_u16_bytes(bytes: &[u8]) -> Option<u16> {
    let text = std::str::from_utf8(bytes).ok()?;
    let trimmed = text.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\0');
    if trimmed.len() != 4 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u16::from_str_radix(trimmed, 16).ok()
}

/// Parse an unsigned 32-bit decimal integer (such as sysfs `index`) from raw bytes.
///
/// Total over arbitrary input bytes.
fn parse_u32_bytes(bytes: &[u8]) -> Option<u32> {
    let text = std::str::from_utf8(bytes).ok()?;
    let trimmed = text.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\0');
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    trimmed.parse::<u32>().ok()
}

/// Sanitize a sysfs text payload (`name`, `card`) into bounded printable UTF-8.
///
/// Strips control/unprintable characters, collapses to bounded length, and returns `None` when
/// no printable characters remain. Total over arbitrary input bytes.
fn sanitize_sysfs_text(bytes: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\0');
    let mut cleaned = String::new();
    for ch in trimmed.chars() {
        if !is_unprintable(ch) {
            if cleaned.len() + ch.len_utf8() > MAX_SYSFS_TEXT_LEN {
                break;
            }
            cleaned.push(ch);
        }
    }
    let final_trimmed = cleaned.trim();
    if final_trimmed.is_empty() {
        None
    } else {
        Some(final_trimmed.to_owned())
    }
}

/// Parse a USB serial attribute from raw sysfs bytes into a redacted [`Secret`].
///
/// Trims surrounding ASCII whitespace and NUL bytes, rejects any remaining unprintable characters
/// or oversized strings, and returns `None` when empty or invalid. Total over arbitrary input.
fn parse_serial_bytes(bytes: &[u8]) -> Option<Secret> {
    let text = std::str::from_utf8(bytes).ok()?;
    let trimmed = text.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\0');
    if trimmed.is_empty()
        || trimmed.len() > MAX_SYSFS_TEXT_LEN
        || trimmed.chars().any(is_unprintable)
    {
        return None;
    }
    Some(Secret::new(trimmed.to_owned()))
}

/// Parse a Linux sysfs USB device port directory name (`<bus>-<port>(.<port>)*`, e.g. `"2-1"` or
/// `"1-2.3.4"`).
///
/// Rejects interface names (`"2-1:1.0"`), root hubs (`"usb2"`), empty segments, and invalid
/// characters. Total over arbitrary strings.
fn parse_usb_port_name(name: &str) -> Option<String> {
    if name.is_empty() || name.len() > MAX_USB_PORT_LEN {
        return None;
    }
    let (bus, ports) = name.split_once('-')?;
    if bus.is_empty() || !bus.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if ports.is_empty() {
        return None;
    }
    for segment in ports.split('.') {
        if segment.is_empty() || !segment.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    Some(name.to_owned())
}

/// Read at most [`MAX_SYSFS_ATTR_BYTES`] bytes from a regular sysfs attribute file.
fn read_bounded_file(path: &Path) -> Option<Vec<u8>> {
    let file = File::open(path).ok()?;
    let mut buf = Vec::new();
    file.take(MAX_SYSFS_ATTR_BYTES).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// Walk upward from `<node_dir>/device` within `canonical_root` (up to [`MAX_USB_ANCESTOR_DEPTH`]
/// levels) to locate the enclosing USB device directory carrying `idVendor` and `idProduct`.
fn find_usb_device_dir(canonical_root: &Path, node_dir: &Path) -> Option<PathBuf> {
    let resolved = fs::canonicalize(node_dir.join("device")).ok()?;
    if !resolved.starts_with(canonical_root) {
        return None;
    }
    let mut current = resolved.as_path();
    for _ in 0..=MAX_USB_ANCESTOR_DEPTH {
        if current.join("idVendor").is_file() && current.join("idProduct").is_file() {
            return Some(current.to_path_buf());
        }
        let parent = current
            .parent()
            .filter(|p| p.starts_with(canonical_root) && *p != canonical_root)?;
        current = parent;
    }
    None
}

/// Read a single `<sys_root>/class/video4linux/<node_name>` entry.
///
/// Returns `None` if `node_name` is not a valid `videoN` name or the directory does not exist.
#[must_use]
pub fn read_sysfs_node(sys_root: &Path, node_name: &str) -> Option<SysfsVideoNode> {
    let video_number = parse_video_node_name(node_name)?;
    let canonical_root = fs::canonicalize(sys_root).ok()?;
    let node_dir = sys_root.join("class").join("video4linux").join(node_name);
    if !node_dir.is_dir() {
        return None;
    }

    let name = read_bounded_file(&node_dir.join("name")).and_then(|b| sanitize_sysfs_text(&b));
    let node_index = read_bounded_file(&node_dir.join("index")).and_then(|b| parse_u32_bytes(&b));

    let (vendor_id, product_id, serial, usb_port) = if let Some(usb_dir) =
        find_usb_device_dir(&canonical_root, &node_dir)
    {
        let vid =
            read_bounded_file(&usb_dir.join("idVendor")).and_then(|b| parse_hex_u16_bytes(&b));
        let pid =
            read_bounded_file(&usb_dir.join("idProduct")).and_then(|b| parse_hex_u16_bytes(&b));
        let ser = read_bounded_file(&usb_dir.join("serial")).and_then(|b| parse_serial_bytes(&b));
        let port = usb_dir
            .file_name()
            .and_then(|os| os.to_str())
            .and_then(parse_usb_port_name);
        (vid, pid, ser, port)
    } else {
        (None, None, None, None)
    };

    Some(SysfsVideoNode {
        video_number,
        name,
        node_index,
        vendor_id,
        product_id,
        serial,
        usb_port,
    })
}

/// Enumerate and parse all `videoN` entries under `<sys_root>/class/video4linux`, sorted by
/// `video_number`.
///
/// Returns an empty vector if `<sys_root>/class/video4linux` does not exist.
///
/// # Errors
///
/// Returns [`V4l2Error`] if reading `<sys_root>/class/video4linux` fails for a reason other than
/// `NotFound`.
pub fn read_sysfs_topology(sys_root: &Path) -> Result<Vec<SysfsVideoNode>, V4l2Error> {
    let v4l_dir = sys_root.join("class").join("video4linux");
    let entries = match fs::read_dir(&v4l_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(V4l2Error::from_io(&err)),
    };

    let mut nodes: Vec<SysfsVideoNode> = entries
        .flatten()
        .filter_map(|entry| {
            entry
                .file_name()
                .to_str()
                .and_then(|name| read_sysfs_node(sys_root, name))
        })
        .collect();
    nodes.sort_by_key(|node| node.video_number);
    Ok(nodes)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;
    use tempfile::TempDir;

    use super::*;
    use crate::transport::v4l2::bus::{V4L2_CAP_STREAMING, V4L2_CAP_VIDEO_CAPTURE};

    fn write_file(path: &Path, contents: &[u8]) {
        fs::create_dir_all(path.parent().expect("fixture parent")).expect("create parent dirs");
        fs::write(path, contents).expect("write fixture file");
    }

    #[test]
    fn pure_parsers_handle_valid_and_invalid_inputs() {
        assert_eq!(parse_video_node_name("video0"), Some(0));
        assert_eq!(parse_video_node_name("video12"), Some(12));
        assert_eq!(parse_video_node_name("video"), None);
        assert_eq!(parse_video_node_name("video01"), None);
        assert_eq!(parse_video_node_name("video-1"), None);
        assert_eq!(parse_video_node_name("vbi0"), None);
        assert_eq!(parse_video_node_name("video99999999999999999"), None);

        assert_eq!(parse_hex_u16_bytes(b"046d\n"), Some(0x046d));
        assert_eq!(parse_hex_u16_bytes(b"085E\0\n"), Some(0x085e));
        assert_eq!(parse_hex_u16_bytes(b"046"), None);
        assert_eq!(parse_hex_u16_bytes(b"046g"), None);
        assert_eq!(parse_hex_u16_bytes(&[0xff, 0xfe]), None);

        assert_eq!(parse_u32_bytes(b"0\n"), Some(0));
        assert_eq!(parse_u32_bytes(b" 42 \0"), Some(42));
        assert_eq!(parse_u32_bytes(b""), None);
        assert_eq!(parse_u32_bytes(b"-1"), None);
        assert_eq!(parse_u32_bytes(b"99999999999999999"), None);
        assert_eq!(parse_u32_bytes(&[0xff]), None);

        assert_eq!(
            sanitize_sysfs_text(b" Logitech BRIO \n\0"),
            Some("Logitech BRIO".into())
        );
        assert_eq!(
            sanitize_sysfs_text("Bad\u{202E}Name\x1b".as_bytes()),
            Some("BadName".into())
        );
        assert_eq!(sanitize_sysfs_text(b"\x00\x01\n"), None);
        let huge = vec![b'A'; MAX_SYSFS_TEXT_LEN + 32];
        assert_eq!(
            sanitize_sysfs_text(&huge).expect("truncated").len(),
            MAX_SYSFS_TEXT_LEN
        );

        let serial = parse_serial_bytes(b"BRIO-SYNTH-0001\n").expect("serial");
        assert_eq!(serial.expose(), "BRIO-SYNTH-0001");
        assert!(parse_serial_bytes(b"   \n").is_none());
        assert!(parse_serial_bytes(&[0xff]).is_none());
        assert!(parse_serial_bytes("BAD\u{202E}SER".as_bytes()).is_none());
        assert!(parse_serial_bytes(&vec![b'X'; MAX_SYSFS_TEXT_LEN + 1]).is_none());

        assert_eq!(parse_usb_port_name("2-1"), Some("2-1".into()));
        assert_eq!(parse_usb_port_name("1-2.3.4"), Some("1-2.3.4".into()));
        assert_eq!(parse_usb_port_name(""), None);
        assert_eq!(parse_usb_port_name("usb2"), None);
        assert_eq!(parse_usb_port_name("2-1:1.0"), None);
        assert_eq!(parse_usb_port_name("-1"), None);
        assert_eq!(parse_usb_port_name("2-"), None);
        assert_eq!(parse_usb_port_name("2-1..2"), None);
        assert_eq!(parse_usb_port_name("a-1"), None);
        assert_eq!(parse_usb_port_name(&"1-".repeat(40)), None);
    }

    #[test]
    fn read_sysfs_topology_parses_usb_and_non_usb_nodes_and_enriches() {
        let temp = TempDir::new().expect("tempdir");
        let sys = temp.path();

        // Missing video4linux dir returns empty cleanly.
        assert!(read_sysfs_topology(sys).expect("missing ok").is_empty());

        // USB Brio 4K device directory at devices/usb2/2-1/2-1:1.0.
        let usb_dev = sys.join("devices/pci0/usb2/2-1");
        let usb_iface = usb_dev.join("2-1:1.0");
        write_file(&usb_dev.join("idVendor"), b"046d\n");
        write_file(&usb_dev.join("idProduct"), b"085e\n");
        write_file(&usb_dev.join("serial"), b"BRIO-SYNTH-0001\n");
        fs::create_dir_all(&usb_iface).expect("usb iface dir");

        let v4l = sys.join("class/video4linux");
        let v0 = v4l.join("video0");
        write_file(&v0.join("name"), b"Logitech BRIO\n");
        write_file(&v0.join("index"), b"0\n");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&usb_iface, v0.join("device")).expect("symlink v0");

        // Non-USB virtual node (e.g. vivid) with no idVendor/idProduct.
        let v2 = v4l.join("video2");
        write_file(&v2.join("name"), b"vivid-000-vid-cap0\n");
        write_file(&v2.join("index"), b"0\n");
        let virt_dev = sys.join("devices/platform/vivid.0");
        fs::create_dir_all(&virt_dev).expect("virt dev");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&virt_dev, v2.join("device")).expect("symlink v2");

        // Symlink escaping sys_root must be ignored safely.
        let outside = TempDir::new().expect("outside");
        write_file(&outside.path().join("idVendor"), b"dead\n");
        write_file(&outside.path().join("idProduct"), b"beef\n");
        let v3 = v4l.join("video3");
        write_file(&v3.join("name"), b"EscapeAttempt\n");
        write_file(&v3.join("index"), b"0\n");
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), v3.join("device")).expect("symlink escape");

        // Deeply nested directory beyond MAX_USB_ANCESTOR_DEPTH stops safely.
        let deep = sys.join("devices/a/b/c/d/e/f");
        fs::create_dir_all(&deep).expect("deep");
        let v4 = v4l.join("video4");
        write_file(&v4.join("name"), b"DeepNode\n");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&deep, v4.join("device")).expect("symlink deep");

        // Ignored non-video entry.
        fs::create_dir_all(v4l.join("vbi0")).expect("vbi0");

        let nodes = read_sysfs_topology(sys).expect("topology");
        assert_eq!(nodes.len(), 4);
        assert_eq!(nodes[0].video_number, 0);
        assert_eq!(nodes[0].name.as_deref(), Some("Logitech BRIO"));
        assert_eq!(nodes[0].node_index, Some(0));
        assert_eq!(nodes[0].vendor_id, Some(0x046d));
        assert_eq!(nodes[0].product_id, Some(0x085e));
        assert_eq!(
            nodes[0].serial.as_ref().map(Secret::expose),
            Some("BRIO-SYNTH-0001")
        );
        assert_eq!(nodes[0].usb_port.as_deref(), Some("2-1"));

        let dbg = format!("{:?}", nodes[0]);
        assert!(dbg.contains("[REDACTED]"), "{dbg}");
        assert!(!dbg.contains("BRIO-SYNTH-0001"), "{dbg}");

        // Non-USB, escaped, and deeply-nested nodes have no USB IDs.
        assert_eq!(nodes[1].video_number, 2);
        assert_eq!(nodes[1].vendor_id, None);
        assert_eq!(nodes[2].video_number, 3);
        assert_eq!(nodes[2].vendor_id, None);
        assert_eq!(nodes[3].video_number, 4);
        assert_eq!(nodes[3].vendor_id, None);

        // Missing or non-dir node, missing sys_root, node without `device`, and directory attribute.
        assert!(read_sysfs_node(sys, "video99").is_none());
        assert!(read_sysfs_node(sys, "badname").is_none());
        assert!(read_sysfs_node(&sys.join("missing-root"), "video0").is_none());
        let v5 = v4l.join("video5");
        fs::create_dir_all(v5.join("name")).expect("dir-shaped name attribute");
        let n5 = read_sysfs_node(sys, "video5").expect("node without device link");
        assert_eq!(n5.name, None);
        assert_eq!(n5.vendor_id, None);
    }

    #[test]
    fn sysfs_node_enrich_populates_unset_fields_without_clobbering() {
        let node = SysfsVideoNode {
            video_number: 0,
            name: Some("Logitech BRIO".into()),
            node_index: Some(0),
            vendor_id: Some(0x046d),
            product_id: Some(0x085e),
            serial: Some(Secret::new("BRIO-SYNTH-0001".into())),
            usb_port: Some("2-1".into()),
        };
        let mut info = V4l2DeviceInfo {
            path: PathBuf::from("/dev/video0"),
            driver: "uvcvideo".into(),
            card: "Logitech BRIO".into(),
            bus_info: "usb-0000:00:14.0-1".into(),
            device_caps: V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING,
            vendor_id: None,
            product_id: None,
            serial: None,
            usb_port: None,
            node_index: None,
        };
        node.enrich(&mut info);
        assert_eq!(info.vendor_id, Some(0x046d));
        assert_eq!(info.product_id, Some(0x085e));
        assert_eq!(
            info.serial.as_ref().map(Secret::expose),
            Some("BRIO-SYNTH-0001")
        );
        assert_eq!(info.usb_port.as_deref(), Some("2-1"));
        assert_eq!(info.node_index, Some(0));

        // Second enrich preserves existing populated fields.
        let other = SysfsVideoNode {
            video_number: 0,
            name: None,
            node_index: Some(9),
            vendor_id: Some(0x1111),
            product_id: Some(0x2222),
            serial: Some(Secret::new("OTHER".into())),
            usb_port: Some("9-9".into()),
        };
        other.enrich(&mut info);
        assert_eq!(info.vendor_id, Some(0x046d));
        assert_eq!(info.product_id, Some(0x085e));
        assert_eq!(
            info.serial.as_ref().map(Secret::expose),
            Some("BRIO-SYNTH-0001")
        );
        assert_eq!(info.usb_port.as_deref(), Some("2-1"));
        assert_eq!(info.node_index, Some(0));
    }

    #[test]
    fn read_sysfs_topology_propagates_non_not_found_errors() {
        let temp = TempDir::new().expect("tempdir");
        let v4l_file = temp.path().join("class/video4linux");
        write_file(&v4l_file, b"not-a-directory");
        let err = read_sysfs_topology(temp.path()).expect_err("file instead of dir");
        assert!(matches!(err, V4l2Error::Io(_)));
    }

    proptest! {
        #[test]
        fn sysfs_parsers_never_panic_on_arbitrary_bytes(bytes in prop::collection::vec(any::<u8>(), 0..512)) {
            let _ = parse_hex_u16_bytes(&bytes);
            let _ = parse_u32_bytes(&bytes);
            if let Some(cleaned) = sanitize_sysfs_text(&bytes) {
                prop_assert!(cleaned.len() <= MAX_SYSFS_TEXT_LEN);
                prop_assert!(!cleaned.chars().any(is_unprintable));
            }
            if let Some(serial) = parse_serial_bytes(&bytes) {
                prop_assert!(!serial.expose().is_empty());
                prop_assert!(serial.expose().len() <= MAX_SYSFS_TEXT_LEN);
                prop_assert!(!serial.expose().chars().any(is_unprintable));
            }
            if let Ok(s) = std::str::from_utf8(&bytes) {
                let _ = parse_video_node_name(s);
                let _ = parse_usb_port_name(s);
            }
        }
    }
}
