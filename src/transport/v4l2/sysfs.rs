//! Pure sysfs V4L2 topology reader and multi-device candidate matcher.
//!
//! All filesystem reads accept a configurable `sys_root: &Path` (e.g. `/sys` in production, a
//! `tempfile::TempDir` in tests) so the entire sysfs topology parser and selector run identically
//! on Linux and macOS without touching host hardware.
//!
//! References:
//! - [Linux sysfs `video4linux` class](https://docs.kernel.org/userspace-api/media/v4l/dev-capture.html)
//! - [Linux USB sysfs naming (`<bus>-<port>(.<port>)*`)](https://docs.kernel.org/admin-guide/sysfs-rules.html)

use std::collections::HashSet;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use super::V4l2Error;
use super::bus::{FormatDesc, StreamKind, V4l2Bus, V4l2Device, V4l2DeviceInfo};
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
#[must_use]
pub fn parse_video_node_name(name: &str) -> Option<u32> {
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
#[must_use]
pub fn parse_hex_u16_bytes(bytes: &[u8]) -> Option<u16> {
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
#[must_use]
pub fn parse_u32_bytes(bytes: &[u8]) -> Option<u32> {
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
#[must_use]
pub fn sanitize_sysfs_text(bytes: &[u8]) -> Option<String> {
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
#[must_use]
pub fn parse_serial_bytes(bytes: &[u8]) -> Option<Secret> {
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
#[must_use]
pub fn parse_usb_port_name(name: &str) -> Option<String> {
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

    let mut nodes = Vec::new();
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        if let Some(name) = file_name.to_str()
            && let Some(node) = read_sysfs_node(sys_root, name)
        {
            nodes.push(node);
        }
    }
    nodes.sort_by_key(|node| node.video_number);
    Ok(nodes)
}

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
    let devices = bus.list_devices()?;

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
    use proptest::prelude::*;
    use tempfile::TempDir;

    use super::*;
    use crate::transport::v4l2::bus::{
        FourCc, V4L2_CAP_META_CAPTURE, V4L2_CAP_STREAMING, V4L2_CAP_VIDEO_CAPTURE,
    };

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

        // Physical key fallbacks.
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
