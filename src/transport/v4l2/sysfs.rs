//! Pure sysfs V4L2 topology and `/dev/video*` access reader (re-exporting multi-device candidate
//! selection).
//!
//! All filesystem reads accept configurable `sys_root: &Path` and `dev_root: &Path` roots (e.g.
//! `/sys` and `/dev` in production, `tempfile::TempDir` in tests) so the entire sysfs topology and
//! node-access diagnostic layer runs identically on Linux and macOS without touching host hardware.
//!
//! References:
//! - [Linux sysfs `video4linux` class](https://docs.kernel.org/userspace-api/media/v4l/dev-capture.html)
//! - [Linux USB sysfs naming (`<bus>-<port>(.<port>)*`)](https://docs.kernel.org/admin-guide/sysfs-rules.html)
//! - [Linux USB runtime power management (`power/control`)](https://docs.kernel.org/driver-api/usb/power-management.html)
//! - [POSIX `openat(2)`](https://pubs.opengroup.org/onlinepubs/9799919799/functions/openat.html)

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
#[cfg(unix)]
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use super::V4l2Error;
use super::bus::V4l2DeviceInfo;
pub use super::select::{SelectFilter, SelectedDevice, formats_match_stream, select_device};
#[cfg(any(target_os = "linux", test))]
use super::xu::{
    MAX_USB_DESCRIPTOR_BYTES, UsbInterfaceScope, UvcExtensionUnit, parse_usb_extension_units_for,
};
use crate::secret::{Secret, is_unprintable};

/// Maximum number of bytes read from a single sysfs attribute file.
const MAX_SYSFS_ATTR_BYTES: u64 = 4096;

/// Maximum length in bytes of a sanitized sysfs text attribute (`name`, `serial`, `usb_port`).
const MAX_SYSFS_TEXT_LEN: usize = 256;

/// Maximum length in bytes of a USB topology port name (e.g. `"1-2.3.4"`).
const MAX_USB_PORT_LEN: usize = 64;

/// Maximum length in bytes of a sanitized kernel driver name (e.g. `"uvcvideo"`).
const MAX_DRIVER_NAME_LEN: usize = 64;

/// Maximum number of `videoN` nodes returned by topology and device-root scans.
pub(crate) const MAX_SYSFS_VIDEO_NODES: usize = 64;

/// Maximum directory entries inspected during a `/sys/class/video4linux` `read_dir` scan.
const MAX_SYSFS_DIR_ENTRIES: usize = 1024;

/// Maximum directory entries inspected during a `/dev` `read_dir` scan.
const MAX_DEV_DIR_ENTRIES: usize = 16_384;

/// Maximum parent-directory steps walked above `<node>/device` when searching for USB attributes.
const MAX_USB_ANCESTOR_DEPTH: usize = 4;

/// Negotiated USB link speed reported by Linux sysfs (`<usb_device>/speed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UsbLinkSpeed {
    /// USB 1.0 Low Speed (`1.5` Mbps).
    Low,
    /// USB 1.1 Full Speed (`12` Mbps).
    Full,
    /// USB 2.0 High Speed (`480` Mbps).
    High,
    /// USB 3.0 `SuperSpeed` (`5000` Mbps).
    Super,
    /// USB 3.1+ `SuperSpeed+` (`10000` Mbps or higher).
    SuperPlus,
}

impl UsbLinkSpeed {
    /// Whether this link speed is USB 2.0 High Speed or slower.
    #[must_use]
    pub(crate) const fn is_usb2_or_slower(self) -> bool {
        matches!(self, Self::Low | Self::Full | Self::High)
    }

    /// Fixed sanitized display token for diagnostics.
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Low => "1.5Mbps",
            Self::Full => "12Mbps",
            Self::High => "480Mbps",
            Self::Super => "5000Mbps",
            Self::SuperPlus => "10000Mbps+",
        }
    }
}

/// USB runtime power-management control mode from Linux sysfs (`<usb_device>/power/control`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UsbPowerControl {
    /// Runtime autosuspend is enabled (`"auto"`).
    Auto,
    /// Runtime autosuspend is disabled (`"on"`).
    On,
}

impl UsbPowerControl {
    /// Whether runtime USB autosuspend is enabled.
    #[must_use]
    pub(crate) const fn is_autosuspend(self) -> bool {
        matches!(self, Self::Auto)
    }

    /// Fixed sanitized display token for diagnostics.
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::On => "on",
        }
    }
}

/// Result of probing read/write access to a `/dev/videoN` device node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum VideoNodeAccess {
    /// The node opened read/write (`O_RDWR | O_NOFOLLOW | O_NONBLOCK`) as a character or regular
    /// file.
    Accessible,
    /// Access was denied (`EACCES` / `EPERM`).
    PermissionDenied,
    /// The node is currently held exclusively (`EBUSY`).
    Busy,
    /// The node does not exist under the device root (`ENOENT`).
    Missing,
    /// The node is not a regular/character device (e.g. symlink, directory, or FIFO) or another
    /// I/O error occurred.
    Unavailable,
}

impl VideoNodeAccess {
    /// Fixed sanitized display token for diagnostics.
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Accessible => "accessible",
            Self::PermissionDenied => "permission_denied",
            Self::Busy => "busy",
            Self::Missing => "missing",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Bounded scan result for `videoN` entries in a sysfs or device directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VideoScan {
    /// Sorted unique `videoN` numbers within [`MAX_SYSFS_VIDEO_NODES`].
    pub(crate) numbers: Vec<u32>,
    /// Whether the directory entry limit or [`MAX_SYSFS_VIDEO_NODES`] cap truncated the scan.
    pub(crate) truncated: bool,
}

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

/// Crate-internal sysfs node metadata pairing [`SysfsVideoNode`] with host diagnostic attributes.
#[derive(Debug)]
pub(crate) struct SysfsHostNode {
    /// Public V4L2 topology attributes for this `videoN` node.
    pub(crate) node: SysfsVideoNode,
    /// Optional sanitized kernel driver name from `device/driver` (e.g. `"uvcvideo"`).
    pub(crate) driver: Option<String>,
    /// Optional negotiated USB link speed (`speed`).
    pub(crate) usb_speed: Option<UsbLinkSpeed>,
    /// Optional USB runtime power-management control (`power/control`).
    pub(crate) power_control: Option<UsbPowerControl>,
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

/// Parse a `<prefix>N` directory name (e.g. `"video0"` or `"renderD128"`), rejecting mismatched
/// prefixes, empty/non-digit suffixes, overflow, and leading-zero aliases such as `"video01"`.
fn parse_prefixed_node_name(prefix: &str, name: &str) -> Option<u32> {
    let suffix = name.strip_prefix(prefix)?;
    if suffix.is_empty()
        || !suffix.bytes().all(|b| b.is_ascii_digit())
        || (suffix.len() > 1 && suffix.starts_with('0'))
    {
        return None;
    }
    suffix.parse::<u32>().ok()
}

/// Parse a `videoN` directory name (e.g. `"video0"` -> `Some(0)`), rejecting non-video entries
/// and leading-zero aliases such as `"video01"`.
fn parse_video_node_name(name: &str) -> Option<u32> {
    parse_prefixed_node_name("video", name)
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

/// Parse a Linux sysfs USB interface directory basename (`<dev>:<config>.<interface>`, e.g.
/// `"1-2:1.0"` -> `Some(UsbInterfaceScope { config: 1, interface: 0 })`).
///
/// Rejects empty device prefixes, missing separators, non-digit fields, and `u8` overflow.
/// Total over arbitrary strings.
#[cfg(any(target_os = "linux", test))]
fn parse_usb_interface_scope(name: &str) -> Option<UsbInterfaceScope> {
    let (prefix, suffix) = name.split_once(':')?;
    if prefix.is_empty() {
        return None;
    }
    let (cfg_str, iface_str) = suffix.split_once('.')?;
    if cfg_str.is_empty()
        || iface_str.is_empty()
        || !cfg_str.bytes().all(|b| b.is_ascii_digit())
        || !iface_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some(UsbInterfaceScope {
        config: cfg_str.parse::<u8>().ok()?,
        interface: iface_str.parse::<u8>().ok()?,
    })
}

/// Parse a Linux sysfs USB link speed (`<usb_device>/speed`) from raw bytes.
///
/// Total over arbitrary input bytes; trims surrounding ASCII whitespace and trailing NUL bytes.
fn parse_usb_speed_bytes(bytes: &[u8]) -> Option<UsbLinkSpeed> {
    let text = std::str::from_utf8(bytes).ok()?;
    let trimmed = text.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\0');
    match trimmed {
        "1.5" => Some(UsbLinkSpeed::Low),
        "12" => Some(UsbLinkSpeed::Full),
        "480" => Some(UsbLinkSpeed::High),
        "5000" => Some(UsbLinkSpeed::Super),
        "10000" | "20000" => Some(UsbLinkSpeed::SuperPlus),
        _ => None,
    }
}

/// Parse a Linux sysfs USB runtime power-management mode (`<usb_device>/power/control`) from raw
/// bytes.
///
/// Total over arbitrary input bytes; trims surrounding ASCII whitespace and trailing NUL bytes.
fn parse_usb_power_control_bytes(bytes: &[u8]) -> Option<UsbPowerControl> {
    let text = std::str::from_utf8(bytes).ok()?;
    let trimmed = text.trim_matches(|c: char| c.is_ascii_whitespace() || c == '\0');
    match trimmed {
        "auto" => Some(UsbPowerControl::Auto),
        "on" => Some(UsbPowerControl::On),
        _ => None,
    }
}

/// Parse a kernel driver basename (e.g. `"uvcvideo"`, `"vivid"`) from a sysfs `device/driver`
/// symlink target. Total over arbitrary strings.
fn parse_driver_name(name: &str) -> Option<String> {
    if name.is_empty()
        || name.len() > MAX_DRIVER_NAME_LEN
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return None;
    }
    Some(name.to_owned())
}

/// Canonicalized sysfs root with an open directory descriptor on Unix for race-free component
/// traversal.
struct ConfinedRoot {
    canonical: PathBuf,
    #[cfg(unix)]
    fd: OwnedFd,
}

impl ConfinedRoot {
    /// Canonicalize `sys_root` and, on Unix, open it once as a directory descriptor
    /// (`O_RDONLY | O_DIRECTORY | O_CLOEXEC`).
    fn open(sys_root: &Path) -> io::Result<Self> {
        let canonical = fs::canonicalize(sys_root)?;
        #[cfg(unix)]
        let fd = {
            use rustix::fs::{Mode, OFlags, open};

            open(
                &canonical,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(io::Error::from)?
        };
        Ok(Self {
            canonical,
            #[cfg(unix)]
            fd,
        })
    }
}

/// Return whether `fd` refers to a regular file via `fstat(2)`.
#[cfg(unix)]
fn is_regular_file_fd(fd: &OwnedFd) -> bool {
    use rustix::fs::{FileType, fstat};

    fstat(fd).is_ok_and(|stat| FileType::from_raw_mode(stat.st_mode) == FileType::RegularFile)
}

/// Walk `rel` component-by-component from `root_fd` via `openat(2)` with `O_NOFOLLOW` on every
/// intermediate directory and the final entry, rejecting empty paths or non-`Normal` components.
#[cfg(unix)]
fn try_open_confined_fd(root_fd: &OwnedFd, rel: &Path, leaf_is_dir: bool) -> io::Result<OwnedFd> {
    use std::path::Component;

    use rustix::fs::{Mode, OFlags, openat};

    let mut names = Vec::new();
    for component in rel.components() {
        let Component::Normal(name) = component else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "confined path contains non-normal component",
            ));
        };
        names.push(name);
    }
    let Some((leaf, parents)) = names.split_last() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "confined path is empty",
        ));
    };

    let dir_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;

    let mut current: Option<OwnedFd> = None;
    for parent in parents {
        let dir = current.as_ref().unwrap_or(root_fd);
        current = Some(openat(dir, *parent, dir_flags, Mode::empty()).map_err(io::Error::from)?);
    }

    let parent_fd = current.as_ref().unwrap_or(root_fd);
    let flags = if leaf_is_dir { dir_flags } else { file_flags };
    let fd = openat(parent_fd, *leaf, flags, Mode::empty()).map_err(io::Error::from)?;
    if !leaf_is_dir && !is_regular_file_fd(&fd) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "confined leaf is not a regular file",
        ));
    }
    Ok(fd)
}

/// Walk `rel` component-by-component from `root_fd` via `try_open_confined_fd`, returning `None`
/// on any validation, symlink, missing-entry, or file-type failure.
#[cfg(unix)]
fn open_confined_fd(root_fd: &OwnedFd, rel: &Path, leaf_is_dir: bool) -> Option<OwnedFd> {
    try_open_confined_fd(root_fd, rel, leaf_is_dir).ok()
}

/// Canonicalize `path` and return its relative path strictly inside `canonical_root`, returning
/// `Ok(None)` if `path` does not exist or resolves outside/at `canonical_root`, and propagating
/// non-`NotFound` canonicalization I/O errors.
fn try_canonicalize_confined_rel(
    canonical_root: &Path, path: &Path,
) -> io::Result<Option<PathBuf>> {
    let resolved = match fs::canonicalize(path) {
        Ok(resolved) => resolved,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    Ok(resolved
        .strip_prefix(canonical_root)
        .ok()
        .filter(|rel| !rel.as_os_str().is_empty())
        .map(Path::to_path_buf))
}

/// Canonicalize `path` and return its relative path strictly inside `canonical_root` (rejecting
/// paths outside `canonical_root` and `canonical_root` itself).
fn canonicalize_confined_rel(canonical_root: &Path, path: &Path) -> Option<PathBuf> {
    try_canonicalize_confined_rel(canonical_root, path)
        .ok()
        .flatten()
}

/// Open a regular file without following symlinks on non-Unix hosts.
#[cfg(not(unix))]
fn open_regular_nonblock_portable(path: &Path) -> Option<File> {
    fs::symlink_metadata(path)
        .ok()
        .filter(fs::Metadata::is_file)?;
    File::open(path).ok()
}

/// Read at most [`MAX_SYSFS_ATTR_BYTES`] bytes from a regular sysfs attribute file confined
/// within `root` without following intermediate or leaf symlinks on open or blocking on FIFOs.
fn read_confined_file(root: &ConfinedRoot, path: &Path) -> Option<Vec<u8>> {
    let rel = canonicalize_confined_rel(&root.canonical, path)?;
    #[cfg(unix)]
    let file = open_confined_fd(&root.fd, &rel, false).map(File::from);
    #[cfg(not(unix))]
    let file = open_regular_nonblock_portable(&root.canonical.join(&rel));
    let mut buf = Vec::new();
    file.and_then(|f| f.take(MAX_SYSFS_ATTR_BYTES).read_to_end(&mut buf).ok())?;
    Some(buf)
}

/// Resolve `path` to an existing directory descriptor strictly inside `root` without following
/// intermediate or final symlinks on open.
#[cfg(unix)]
fn resolve_confined_dir(root: &ConfinedRoot, path: &Path) -> Option<(PathBuf, OwnedFd)> {
    let rel = canonicalize_confined_rel(&root.canonical, path)?;
    let fd = open_confined_fd(&root.fd, &rel, true)?;
    Some((rel, fd))
}

/// Resolve `path` to an existing directory relative path strictly inside `root`.
fn resolve_confined_rel(root: &ConfinedRoot, path: &Path) -> Option<PathBuf> {
    #[cfg(unix)]
    {
        resolve_confined_dir(root, path).map(|(rel, _fd)| rel)
    }
    #[cfg(not(unix))]
    {
        let rel = canonicalize_confined_rel(&root.canonical, path)?;
        root.canonical.join(&rel).is_dir().then_some(rel)
    }
}

/// Resolve `<node_dir>/device/driver` strictly within `root` and parse its driver basename.
fn read_driver_name(root: &ConfinedRoot, node_dir: &Path) -> Option<String> {
    let driver_rel = resolve_confined_rel(root, &node_dir.join("device").join("driver"))?;
    driver_rel
        .file_name()
        .and_then(|os| os.to_str())
        .and_then(parse_driver_name)
}

/// Verify that `name` directly inside `dir_fd` is a non-symlink regular file without blocking on
/// FIFOs.
#[cfg(unix)]
fn has_regular_file_at(dir_fd: &OwnedFd, name: &str) -> bool {
    use rustix::fs::{Mode, OFlags, openat};

    openat(
        dir_fd,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .is_ok_and(|fd| is_regular_file_fd(&fd))
}

/// Check whether `rel` under `root` is a confined directory carrying non-symlink regular
/// `idVendor` and `idProduct` attribute files.
fn is_confined_usb_device_dir(root: &ConfinedRoot, rel: &Path) -> bool {
    #[cfg(unix)]
    {
        open_confined_fd(&root.fd, rel, true).is_some_and(|dir_fd| {
            has_regular_file_at(&dir_fd, "idVendor") && has_regular_file_at(&dir_fd, "idProduct")
        })
    }
    #[cfg(not(unix))]
    {
        let dir = root.canonical.join(rel);
        fs::symlink_metadata(dir.join("idVendor")).is_ok_and(|m| m.is_file())
            && fs::symlink_metadata(dir.join("idProduct")).is_ok_and(|m| m.is_file())
    }
}

/// Walk upward from an already-canonicalized confined `device_rel` within `root` (up to
/// [`MAX_USB_ANCESTOR_DEPTH`] levels) to locate the enclosing USB device directory carrying
/// regular `idVendor` and `idProduct` files.
fn find_usb_device_from_rel(root: &ConfinedRoot, device_rel: &Path) -> Option<PathBuf> {
    let mut current_rel = device_rel.to_path_buf();
    for _ in 0..=MAX_USB_ANCESTOR_DEPTH {
        if is_confined_usb_device_dir(root, &current_rel) {
            return Some(current_rel);
        }
        let parent = current_rel.parent().filter(|p| !p.as_os_str().is_empty())?;
        current_rel = parent.to_path_buf();
    }
    None
}

/// Walk upward from `<node_dir>/device` within `root` (up to [`MAX_USB_ANCESTOR_DEPTH`] levels) to
/// locate the enclosing USB device directory carrying regular `idVendor` and `idProduct` files.
fn find_usb_device_dir(root: &ConfinedRoot, node_dir: &Path) -> Option<PathBuf> {
    let device_rel = canonicalize_confined_rel(&root.canonical, &node_dir.join("device"))?;
    find_usb_device_from_rel(root, &device_rel)
}

/// Read one `video<video_number>` sysfs entry relative to an already-opened [`ConfinedRoot`].
fn read_sysfs_node_in(root: &ConfinedRoot, video_number: u32) -> Option<SysfsHostNode> {
    let node_name = format!("video{video_number}");
    let node_rel = resolve_confined_rel(
        root,
        &root
            .canonical
            .join("class")
            .join("video4linux")
            .join(&node_name),
    )?;
    let node_dir = root.canonical.join(&node_rel);

    let name =
        read_confined_file(root, &node_dir.join("name")).and_then(|b| sanitize_sysfs_text(&b));
    let node_index =
        read_confined_file(root, &node_dir.join("index")).and_then(|b| parse_u32_bytes(&b));
    let driver = read_driver_name(root, &node_dir);

    let (vendor_id, product_id, serial, usb_port, usb_speed, power_control) =
        if let Some(usb_rel) = find_usb_device_dir(root, &node_dir) {
            let usb_dir = root.canonical.join(&usb_rel);
            let vid = read_confined_file(root, &usb_dir.join("idVendor"))
                .and_then(|b| parse_hex_u16_bytes(&b));
            let pid = read_confined_file(root, &usb_dir.join("idProduct"))
                .and_then(|b| parse_hex_u16_bytes(&b));
            let ser = read_confined_file(root, &usb_dir.join("serial"))
                .and_then(|b| parse_serial_bytes(&b));
            let port = usb_rel
                .file_name()
                .and_then(|os| os.to_str())
                .and_then(parse_usb_port_name);
            let speed = read_confined_file(root, &usb_dir.join("speed"))
                .and_then(|b| parse_usb_speed_bytes(&b));
            let power = read_confined_file(root, &usb_dir.join("power").join("control"))
                .and_then(|b| parse_usb_power_control_bytes(&b));
            (vid, pid, ser, port, speed, power)
        } else {
            (None, None, None, None, None, None)
        };

    Some(SysfsHostNode {
        node: SysfsVideoNode {
            video_number,
            name,
            node_index,
            vendor_id,
            product_id,
            serial,
            usb_port,
        },
        driver,
        usb_speed,
        power_control,
    })
}

/// Read a single `<sys_root>/class/video4linux/<node_name>` entry.
///
/// Returns `None` if `node_name` is not a valid `videoN` name or the directory does not exist.
#[must_use]
pub fn read_sysfs_node(sys_root: &Path, node_name: &str) -> Option<SysfsVideoNode> {
    let video_number = parse_video_node_name(node_name)?;
    let root = ConfinedRoot::open(sys_root).ok()?;
    read_sysfs_node_in(&root, video_number).map(|host| host.node)
}

/// Bounded accumulator for unique sorted `<prefix>N` node numbers within `max_entries` and
/// `max_nodes`.
struct VideoScanBuilder<'a> {
    prefix: &'a str,
    numbers: BTreeSet<u32>,
    inspected: usize,
    truncated: bool,
    max_entries: usize,
    max_nodes: usize,
}

impl<'a> VideoScanBuilder<'a> {
    fn new(max_entries: usize) -> Self {
        Self::with_prefix("video", max_entries, MAX_SYSFS_VIDEO_NODES)
    }

    fn with_prefix(prefix: &'a str, max_entries: usize, max_nodes: usize) -> Self {
        Self {
            prefix,
            numbers: BTreeSet::new(),
            inspected: 0,
            truncated: false,
            max_entries,
            max_nodes,
        }
    }

    fn record(&mut self, name: Option<&str>) -> bool {
        if self.inspected >= self.max_entries {
            self.truncated = true;
            return false;
        }
        self.inspected += 1;
        if let Some(num) = name.and_then(|n| parse_prefixed_node_name(self.prefix, n)) {
            self.numbers.insert(num);
            if self.numbers.len() > self.max_nodes {
                self.numbers.pop_last();
                self.truncated = true;
            }
        }
        true
    }

    fn finish(self) -> VideoScan {
        VideoScan {
            numbers: self.numbers.into_iter().collect(),
            truncated: self.truncated,
        }
    }
}

/// Enumerate `<prefix>N` entries directly from an already-opened directory descriptor, bounded
/// by `max_entries` and `max_nodes`.
#[cfg(unix)]
fn scan_prefixed_numbers_from_fd(
    dir_fd: &OwnedFd, prefix: &str, max_entries: usize, max_nodes: usize,
) -> Result<VideoScan, rustix::io::Errno> {
    use rustix::fs::Dir;

    let dir = Dir::read_from(dir_fd)?;
    let mut builder = VideoScanBuilder::with_prefix(prefix, max_entries, max_nodes);
    for entry in dir.flatten() {
        let name = entry.file_name().to_str().ok();
        if matches!(name, Some("." | "..")) {
            continue;
        }
        if !builder.record(name) {
            break;
        }
    }
    Ok(builder.finish())
}

/// Enumerate `videoN` entries directly from an already-opened directory descriptor, bounded by
/// `max_entries` and [`MAX_SYSFS_VIDEO_NODES`].
#[cfg(unix)]
fn scan_video_numbers_from_fd(
    dir_fd: &OwnedFd, max_entries: usize,
) -> Result<VideoScan, V4l2Error> {
    scan_prefixed_numbers_from_fd(dir_fd, "video", max_entries, MAX_SYSFS_VIDEO_NODES)
        .map_err(|err| V4l2Error::from_io(&io::Error::from(err)))
}

/// Open `rel` under `root_fd` with no-follow component checks and scan its `videoN` entries.
#[cfg(unix)]
fn scan_confined_video_numbers(
    root_fd: &OwnedFd, rel: &Path, max_entries: usize,
) -> Result<VideoScan, V4l2Error> {
    let v4l_fd =
        try_open_confined_fd(root_fd, rel, true).map_err(|err| V4l2Error::from_io(&err))?;
    scan_video_numbers_from_fd(&v4l_fd, max_entries)
}

/// Scan `dir` for `videoN` entries, bounded by `max_entries` and [`MAX_SYSFS_VIDEO_NODES`],
/// keeping the smallest unique numbers in `O(MAX_SYSFS_VIDEO_NODES)` memory and recording whether
/// either cap truncated the scan.
fn scan_video_numbers(dir: &Path, max_entries: usize) -> Result<VideoScan, V4l2Error> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(VideoScan {
                numbers: Vec::new(),
                truncated: false,
            });
        }
        Err(err) => return Err(V4l2Error::from_io(&err)),
    };

    let mut builder = VideoScanBuilder::new(max_entries);
    for entry in entries.flatten() {
        if !builder.record(entry.file_name().to_str()) {
            break;
        }
    }
    Ok(builder.finish())
}

/// Enumerate and parse `videoN` entries under `<sys_root>/class/video4linux`, returning the sorted
/// host nodes together with whether directory or node caps truncated the scan.
pub(crate) fn read_sysfs_topology_scan(
    sys_root: &Path,
) -> Result<(Vec<SysfsHostNode>, bool), V4l2Error> {
    let root = match ConfinedRoot::open(sys_root) {
        Ok(root) => root,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), false)),
        Err(err) => return Err(V4l2Error::from_io(&err)),
    };
    let v4l_dir = root.canonical.join("class").join("video4linux");
    let Some(rel_v4l) = try_canonicalize_confined_rel(&root.canonical, &v4l_dir)
        .map_err(|err| V4l2Error::from_io(&err))?
    else {
        return Ok((Vec::new(), false));
    };
    #[cfg(unix)]
    let scan = scan_confined_video_numbers(&root.fd, &rel_v4l, MAX_SYSFS_DIR_ENTRIES)?;
    #[cfg(not(unix))]
    let scan = scan_video_numbers(&root.canonical.join(&rel_v4l), MAX_SYSFS_DIR_ENTRIES)?;

    let nodes = scan
        .numbers
        .into_iter()
        .filter_map(|num| read_sysfs_node_in(&root, num))
        .collect();
    Ok((nodes, scan.truncated))
}

/// Read and parse UVC extension unit descriptors from the enclosing USB device's `descriptors`
/// sysfs attribute for `dev_path` (e.g. `/dev/video0`).
///
/// Reuses [`find_usb_device_from_rel`] so `descriptors` is pinned to the same USB device directory
/// as `idVendor`/`idProduct`, opens `<usb_rel>/descriptors` directly with `O_NOFOLLOW` on Unix so
/// intra-`sys_root` leaf symlinks are never followed, and scopes parsing to the device's
/// `(bConfigurationValue, bInterfaceNumber)` / Interface Association Descriptor. Fails closed by
/// returning an empty `Vec` when no USB ancestor exists (quietly), when the interface scope or
/// configuration descriptor is missing (warning on missing interface scope or malformed/oversized
/// blobs), or when `descriptors` is missing, symlinked, or a FIFO.
#[cfg(any(target_os = "linux", test))]
#[must_use = "extension units should be inspected or passed to hardware preset application"]
pub(crate) fn read_sysfs_extension_units(
    sys_root: &Path, dev_path: &Path,
) -> Vec<UvcExtensionUnit> {
    let Some(video_number) = dev_path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(parse_video_node_name)
    else {
        return Vec::new();
    };
    let Ok(root) = ConfinedRoot::open(sys_root) else {
        return Vec::new();
    };
    let node_name = format!("video{video_number}");
    let Some(node_rel) = resolve_confined_rel(
        &root,
        &root
            .canonical
            .join("class")
            .join("video4linux")
            .join(&node_name),
    ) else {
        return Vec::new();
    };
    let node_dir = root.canonical.join(&node_rel);
    let Some(device_rel) = canonicalize_confined_rel(&root.canonical, &node_dir.join("device"))
    else {
        return Vec::new();
    };
    let Some(usb_rel) = find_usb_device_from_rel(&root, &device_rel) else {
        return Vec::new();
    };
    let Some(scope) = device_rel
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(parse_usb_interface_scope)
    else {
        tracing::warn!(event = "v4l2_usb_interface_scope_missing");
        return Vec::new();
    };
    let desc_rel = usb_rel.join("descriptors");
    #[cfg(unix)]
    let file = open_confined_fd(&root.fd, &desc_rel, false).map(File::from);
    #[cfg(not(unix))]
    let file = open_regular_nonblock_portable(&root.canonical.join(&desc_rel));
    let max_bytes = u64::try_from(MAX_USB_DESCRIPTOR_BYTES + 1).unwrap_or(u64::MAX);
    let mut bytes = Vec::new();
    if file
        .and_then(|f| f.take(max_bytes).read_to_end(&mut bytes).ok())
        .is_none()
    {
        return Vec::new();
    }
    if bytes.len() > MAX_USB_DESCRIPTOR_BYTES {
        tracing::warn!(
            event = "v4l2_usb_descriptors_oversized",
            bytes = bytes.len(),
            max = MAX_USB_DESCRIPTOR_BYTES
        );
        return Vec::new();
    }
    match parse_usb_extension_units_for(&bytes, scope) {
        Ok(units) => units,
        Err(err) => {
            tracing::warn!(event = "v4l2_usb_descriptors_invalid", error = %err);
            Vec::new()
        }
    }
}

/// Enumerate and parse `videoN` entries under `<sys_root>/class/video4linux`, sorted by
/// `video_number`.
///
/// Returns an empty vector if `<sys_root>/class/video4linux` does not exist.
///
/// # Errors
///
/// Returns [`V4l2Error`] if reading `<sys_root>/class/video4linux` fails for a reason other than
/// `NotFound`.
pub fn read_sysfs_topology(sys_root: &Path) -> Result<Vec<SysfsVideoNode>, V4l2Error> {
    read_sysfs_topology_scan(sys_root)
        .map(|(nodes, _)| nodes.into_iter().map(|host| host.node).collect())
}

/// Enumerate sorted `videoN` node numbers directly under `dev_root` (e.g. `/dev`), bounded by
/// [`MAX_DEV_DIR_ENTRIES`] and [`MAX_SYSFS_VIDEO_NODES`].
///
/// Returns an empty scan if `dev_root` does not exist.
pub(crate) fn read_dev_video_numbers(dev_root: &Path) -> Result<VideoScan, V4l2Error> {
    scan_video_numbers(dev_root, MAX_DEV_DIR_ENTRIES)
}

#[cfg(unix)]
fn map_access_errno(err: rustix::io::Errno) -> VideoNodeAccess {
    match err {
        rustix::io::Errno::ACCESS | rustix::io::Errno::PERM => VideoNodeAccess::PermissionDenied,
        rustix::io::Errno::BUSY => VideoNodeAccess::Busy,
        rustix::io::Errno::NOENT => VideoNodeAccess::Missing,
        _ => VideoNodeAccess::Unavailable,
    }
}

/// Result of scanning and probing `<prefix>N` device nodes inside a subdirectory under `root`.
pub(crate) struct DirNodeScan {
    pub(crate) accesses: Vec<VideoNodeAccess>,
    pub(crate) dir_access: VideoNodeAccess,
    pub(crate) truncated: bool,
}

/// Return whether `path` ends with a path separator or `<sep>.` (which `Path::components()`
/// and `Path::strip_prefix()` normalize away).
pub(crate) fn has_trailing_sep_or_dot(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    matches!(bytes, [.., last] if std::path::is_separator(char::from(*last)))
        || matches!(bytes, [.., sep, b'.'] if std::path::is_separator(char::from(*sep)))
}

fn is_normal_rel_path(rel: &Path) -> bool {
    use std::path::Component;

    // Reject trailing separators and `<sep>.` (`Path::components()` otherwise strips them,
    // masking `ENOTDIR` or invalid trailing-dot device paths).
    if has_trailing_sep_or_dot(rel) {
        return false;
    }
    let mut non_empty = false;
    for component in rel.components() {
        if !matches!(component, Component::Normal(_)) {
            return false;
        }
        non_empty = true;
    }
    non_empty
}

#[cfg(unix)]
fn is_accessible_node(meta: &fs::Metadata, allow_regular_files: bool) -> bool {
    use std::os::unix::fs::FileTypeExt;

    meta.file_type().is_char_device() || (allow_regular_files && meta.is_file())
}

#[cfg(unix)]
fn probe_node_in_fd(
    parent_fd: &OwnedFd, leaf: &std::ffi::OsStr, allow_regular_files: bool,
) -> VideoNodeAccess {
    use rustix::fs::{Mode, OFlags, openat};

    match openat(
        parent_fd,
        leaf,
        OFlags::RDWR | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => {
            let file: File = fd.into();
            match file.metadata() {
                Ok(meta) if is_accessible_node(&meta, allow_regular_files) => {
                    VideoNodeAccess::Accessible
                }
                _ => VideoNodeAccess::Unavailable,
            }
        }
        Err(err) => map_access_errno(err),
    }
}

/// Probe read/write accessibility of an explicit operator-configured device path (`rel` inside
/// `base`), rejecting empty paths and non-`Normal` components while following symlinks (such as
/// `/dev/dri/by-path/*`) to match native runtime `open()` semantics.
#[cfg(unix)]
pub(crate) fn probe_explicit_device_access(
    base: &Path, rel: &Path, allow_regular_files: bool,
) -> VideoNodeAccess {
    use rustix::fs::{Mode, OFlags, open};

    if !is_normal_rel_path(rel) {
        return VideoNodeAccess::Unavailable;
    }
    let target = base.join(rel);
    match open(
        &target,
        OFlags::RDWR | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::empty(),
    ) {
        Ok(fd) => {
            let file: File = fd.into();
            match file.metadata() {
                Ok(meta) if is_accessible_node(&meta, allow_regular_files) => {
                    VideoNodeAccess::Accessible
                }
                _ => VideoNodeAccess::Unavailable,
            }
        }
        Err(err) => map_access_errno(err),
    }
}

#[cfg(unix)]
fn finish_dir_node_scan(
    sub_fd: &OwnedFd, prefix: &str, scan_result: Result<VideoScan, rustix::io::Errno>,
    allow_regular_files: bool,
) -> DirNodeScan {
    let scan = match scan_result {
        Ok(scan) => scan,
        Err(err) => {
            return DirNodeScan {
                accesses: Vec::new(),
                dir_access: map_access_errno(err),
                truncated: false,
            };
        }
    };
    let accesses = scan
        .numbers
        .into_iter()
        .map(|num| {
            let name = format!("{prefix}{num}");
            probe_node_in_fd(sub_fd, std::ffi::OsStr::new(&name), allow_regular_files)
        })
        .collect();
    DirNodeScan {
        accesses,
        dir_access: VideoNodeAccess::Accessible,
        truncated: scan.truncated,
    }
}

/// Scan `<root>/<subdir>` for `<prefix>N` entries without following symlinks and probe each node
/// directly through the opened subdirectory descriptor.
#[cfg(unix)]
pub(crate) fn scan_and_probe_dir_nodes(
    root: &Path, subdir: &str, prefix: &str, max_entries: usize, max_nodes: usize,
    allow_regular_files: bool,
) -> DirNodeScan {
    use rustix::fs::{Mode, OFlags, open, openat};

    let root_fd = match open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(err) => {
            return DirNodeScan {
                accesses: Vec::new(),
                dir_access: map_access_errno(err),
                truncated: false,
            };
        }
    };
    let sub_fd = match openat(
        &root_fd,
        subdir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(err) => {
            return DirNodeScan {
                accesses: Vec::new(),
                dir_access: map_access_errno(err),
                truncated: false,
            };
        }
    };
    let scan_result = scan_prefixed_numbers_from_fd(&sub_fd, prefix, max_entries, max_nodes);
    finish_dir_node_scan(&sub_fd, prefix, scan_result, allow_regular_files)
}

#[cfg(unix)]
fn probe_video_node_in(dev_root: &Path, node_name: &str) -> VideoNodeAccess {
    use rustix::fs::{Mode, OFlags, open};

    let dev_fd = match open(
        dev_root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(err) => return map_access_errno(err),
    };
    probe_node_in_fd(&dev_fd, std::ffi::OsStr::new(node_name), true)
}

#[cfg(not(unix))]
fn probe_open_path(path: &Path, allow_regular_files: bool) -> VideoNodeAccess {
    if !allow_regular_files {
        return VideoNodeAccess::Unavailable;
    }
    match fs::OpenOptions::new().read(true).write(true).open(path) {
        Ok(_) => VideoNodeAccess::Accessible,
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            VideoNodeAccess::PermissionDenied
        }
        Err(err) if err.kind() == io::ErrorKind::ResourceBusy => VideoNodeAccess::Busy,
        Err(_) => VideoNodeAccess::Unavailable,
    }
}

#[cfg(not(unix))]
fn map_io_access_error(err: &io::Error) -> VideoNodeAccess {
    match err.kind() {
        io::ErrorKind::NotFound => VideoNodeAccess::Missing,
        io::ErrorKind::PermissionDenied => VideoNodeAccess::PermissionDenied,
        _ => VideoNodeAccess::Unavailable,
    }
}

/// Probe read/write accessibility of an explicit operator-configured device path (`rel` inside
/// `base`), rejecting empty paths and non-`Normal` components while following symlinks.
#[cfg(not(unix))]
pub(crate) fn probe_explicit_device_access(
    base: &Path, rel: &Path, allow_regular_files: bool,
) -> VideoNodeAccess {
    if !is_normal_rel_path(rel) {
        return VideoNodeAccess::Unavailable;
    }
    let path = base.join(rel);
    match fs::metadata(&path) {
        Ok(meta) if meta.is_file() => probe_open_path(&path, allow_regular_files),
        Ok(_) => VideoNodeAccess::Unavailable,
        Err(err) => map_io_access_error(&err),
    }
}

/// Scan `<root>/<subdir>` for `<prefix>N` entries without following symlinks and probe each node.
#[cfg(not(unix))]
pub(crate) fn scan_and_probe_dir_nodes(
    root: &Path, subdir: &str, prefix: &str, max_entries: usize, max_nodes: usize,
    allow_regular_files: bool,
) -> DirNodeScan {
    let subdir_path = root.join(subdir);
    match fs::symlink_metadata(&subdir_path) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {}
        Ok(_) => {
            return DirNodeScan {
                accesses: Vec::new(),
                dir_access: VideoNodeAccess::Unavailable,
                truncated: false,
            };
        }
        Err(err) => {
            return DirNodeScan {
                accesses: Vec::new(),
                dir_access: map_io_access_error(&err),
                truncated: false,
            };
        }
    }
    let entries = match fs::read_dir(&subdir_path) {
        Ok(entries) => entries,
        Err(err) => {
            return DirNodeScan {
                accesses: Vec::new(),
                dir_access: map_io_access_error(&err),
                truncated: false,
            };
        }
    };
    let mut builder = VideoScanBuilder::with_prefix(prefix, max_entries, max_nodes);
    for entry in entries.flatten() {
        if !builder.record(entry.file_name().to_str()) {
            break;
        }
    }
    let scan = builder.finish();
    let accesses = scan
        .numbers
        .into_iter()
        .map(|num| {
            let path = subdir_path.join(format!("{prefix}{num}"));
            match fs::symlink_metadata(&path) {
                Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
                    probe_open_path(&path, allow_regular_files)
                }
                Ok(_) => VideoNodeAccess::Unavailable,
                Err(err) => map_io_access_error(&err),
            }
        })
        .collect();
    DirNodeScan {
        accesses,
        dir_access: VideoNodeAccess::Accessible,
        truncated: scan.truncated,
    }
}

#[cfg(not(unix))]
fn probe_video_node_in(dev_root: &Path, node_name: &str) -> VideoNodeAccess {
    let path = dev_root.join(node_name);
    match fs::symlink_metadata(&path) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
            probe_open_path(&path, true)
        }
        Ok(_) => VideoNodeAccess::Unavailable,
        Err(err) => map_io_access_error(&err),
    }
}

/// Probe read/write accessibility of `<dev_root>/video<video_number>` without following symlinks.
#[must_use]
pub(crate) fn probe_video_node_access(dev_root: &Path, video_number: u32) -> VideoNodeAccess {
    probe_video_node_in(dev_root, &format!("video{video_number}"))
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
    fn usb_speed_power_driver_and_access_parsers() {
        assert_eq!(parse_usb_speed_bytes(b"1.5\n"), Some(UsbLinkSpeed::Low));
        assert_eq!(parse_usb_speed_bytes(b"12\0"), Some(UsbLinkSpeed::Full));
        assert_eq!(parse_usb_speed_bytes(b" 480 \n"), Some(UsbLinkSpeed::High));
        assert_eq!(parse_usb_speed_bytes(b"5000\n"), Some(UsbLinkSpeed::Super));
        assert_eq!(
            parse_usb_speed_bytes(b"10000\n"),
            Some(UsbLinkSpeed::SuperPlus)
        );
        assert_eq!(
            parse_usb_speed_bytes(b"20000\n"),
            Some(UsbLinkSpeed::SuperPlus)
        );
        assert_eq!(parse_usb_speed_bytes(b"unknown\n"), None);
        assert_eq!(parse_usb_speed_bytes(&[0xff]), None);

        assert!(UsbLinkSpeed::Low.is_usb2_or_slower());
        assert!(UsbLinkSpeed::Full.is_usb2_or_slower());
        assert!(UsbLinkSpeed::High.is_usb2_or_slower());
        assert!(!UsbLinkSpeed::Super.is_usb2_or_slower());
        assert!(!UsbLinkSpeed::SuperPlus.is_usb2_or_slower());
        assert_eq!(UsbLinkSpeed::Low.as_str(), "1.5Mbps");
        assert_eq!(UsbLinkSpeed::Full.as_str(), "12Mbps");
        assert_eq!(UsbLinkSpeed::High.as_str(), "480Mbps");
        assert_eq!(UsbLinkSpeed::Super.as_str(), "5000Mbps");
        assert_eq!(UsbLinkSpeed::SuperPlus.as_str(), "10000Mbps+");

        assert_eq!(
            parse_usb_power_control_bytes(b"auto\n"),
            Some(UsbPowerControl::Auto)
        );
        assert_eq!(
            parse_usb_power_control_bytes(b" on \0"),
            Some(UsbPowerControl::On)
        );
        assert_eq!(parse_usb_power_control_bytes(b"off\n"), None);
        assert_eq!(parse_usb_power_control_bytes(&[0xff]), None);
        assert!(UsbPowerControl::Auto.is_autosuspend());
        assert!(!UsbPowerControl::On.is_autosuspend());
        assert_eq!(UsbPowerControl::Auto.as_str(), "auto");
        assert_eq!(UsbPowerControl::On.as_str(), "on");

        assert_eq!(parse_driver_name("uvcvideo"), Some("uvcvideo".into()));
        assert_eq!(parse_driver_name("vivid_0-1"), Some("vivid_0-1".into()));
        assert_eq!(parse_driver_name(""), None);
        assert_eq!(parse_driver_name("uvc/video"), None);
        assert_eq!(parse_driver_name("uvc video"), None);
        assert_eq!(
            parse_driver_name(&"a".repeat(MAX_DRIVER_NAME_LEN + 1)),
            None
        );

        assert_eq!(VideoNodeAccess::Accessible.as_str(), "accessible");
        assert_eq!(
            VideoNodeAccess::PermissionDenied.as_str(),
            "permission_denied"
        );
        assert_eq!(VideoNodeAccess::Busy.as_str(), "busy");
        assert_eq!(VideoNodeAccess::Missing.as_str(), "missing");
        assert_eq!(VideoNodeAccess::Unavailable.as_str(), "unavailable");
    }

    #[test]
    fn read_sysfs_topology_parses_usb_and_non_usb_nodes() {
        let temp = TempDir::new().expect("tempdir");
        let sys = temp.path();

        // Missing video4linux dir returns empty cleanly.
        assert!(read_sysfs_topology(sys).expect("missing ok").is_empty());

        // USB Brio 4K device directory at devices/usb2/2-1/2-1:1.0.
        let usb_dev = sys.join("devices/pci0/usb2/2-1");
        let usb_iface = usb_dev.join("2-1:1.0");
        let uvc_driver = sys.join("bus/usb/drivers/uvcvideo");
        write_file(&usb_dev.join("idVendor"), b"046d\n");
        write_file(&usb_dev.join("idProduct"), b"085e\n");
        write_file(&usb_dev.join("serial"), b"BRIO-SYNTH-0001\n");
        fs::create_dir_all(&usb_iface).expect("usb iface dir");
        fs::create_dir_all(&uvc_driver).expect("uvc driver dir");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&uvc_driver, usb_iface.join("driver")).expect("symlink driver");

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
        assert_eq!(nodes.len(), 3);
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

        assert_eq!(nodes[1].video_number, 2);
        assert_eq!(nodes[1].vendor_id, None);
        assert_eq!(nodes[2].video_number, 4);
        assert_eq!(nodes[2].vendor_id, None);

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
    fn read_sysfs_topology_scan_collects_host_attrs_and_ignores_escapes() {
        let temp = TempDir::new().expect("tempdir");
        let sys = temp.path();
        let v4l = sys.join("class/video4linux");

        let usb_dev = sys.join("devices/pci0/usb2/2-1");
        let usb_iface = usb_dev.join("2-1:1.0");
        let uvc_driver = sys.join("bus/usb/drivers/uvcvideo");
        write_file(&usb_dev.join("idVendor"), b"046d\n");
        write_file(&usb_dev.join("idProduct"), b"085e\n");
        write_file(&usb_dev.join("serial"), b"BRIO-SYNTH-0001\n");
        write_file(&usb_dev.join("speed"), b"480\n");
        write_file(&usb_dev.join("power/control"), b"auto\n");
        fs::create_dir_all(&usb_iface).expect("usb iface dir");
        fs::create_dir_all(&uvc_driver).expect("uvc driver dir");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&uvc_driver, usb_iface.join("driver")).expect("symlink driver");

        let v0 = v4l.join("video0");
        write_file(&v0.join("name"), b"Logitech BRIO\n");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&usb_iface, v0.join("device")).expect("symlink v0");

        // Symlink escaping sys_root must be ignored safely (device, driver, and power/control).
        let outside = TempDir::new().expect("outside");
        write_file(&outside.path().join("idVendor"), b"dead\n");
        write_file(&outside.path().join("idProduct"), b"beef\n");
        write_file(&outside.path().join("control"), b"auto\n");
        let v3 = v4l.join("video3");
        write_file(&v3.join("name"), b"EscapeAttempt\n");
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), v3.join("device")).expect("symlink escape");

        // Escaped driver and attribute symlinks inside an otherwise valid USB node are ignored.
        let usb_dev_esc = sys.join("devices/pci0/usb2/2-2");
        let usb_iface_esc = usb_dev_esc.join("2-2:1.0");
        write_file(&usb_dev_esc.join("idVendor"), b"046d\n");
        write_file(&usb_dev_esc.join("idProduct"), b"085e\n");
        fs::create_dir_all(usb_dev_esc.join("power")).expect("power dir");
        fs::create_dir_all(&usb_iface_esc).expect("usb iface esc");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outside.path(), usb_iface_esc.join("driver"))
                .expect("escaped driver symlink");
            std::os::unix::fs::symlink(
                outside.path().join("control"),
                usb_dev_esc.join("power/control"),
            )
            .expect("escaped power/control symlink");
        }
        let v6 = v4l.join("video6");
        write_file(&v6.join("name"), b"EscapedAttrs\n");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&usb_iface_esc, v6.join("device")).expect("symlink v6");

        let (host_nodes, host_truncated) = read_sysfs_topology_scan(sys).expect("host scan");
        assert!(!host_truncated);
        assert_eq!(host_nodes.len(), 3);
        assert_eq!(host_nodes[0].node.video_number, 0);
        assert_eq!(host_nodes[0].driver.as_deref(), Some("uvcvideo"));
        assert_eq!(host_nodes[0].usb_speed, Some(UsbLinkSpeed::High));
        assert_eq!(host_nodes[0].power_control, Some(UsbPowerControl::Auto));
        let host_dbg = format!("{:?}", host_nodes[0]);
        assert!(host_dbg.contains("[REDACTED]"), "{host_dbg}");
        assert!(!host_dbg.contains("BRIO-SYNTH-0001"), "{host_dbg}");

        assert_eq!(host_nodes[1].node.video_number, 3);
        assert_eq!(host_nodes[1].node.vendor_id, None);
        assert_eq!(host_nodes[2].node.video_number, 6);
        assert_eq!(host_nodes[2].driver, None);
        assert_eq!(host_nodes[2].power_control, None);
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
    fn read_dev_video_numbers_handles_missing_errors_and_caps() {
        let temp = TempDir::new().expect("tempdir");
        let missing = temp.path().join("missing-dev");
        assert_eq!(
            read_dev_video_numbers(&missing).expect("missing ok"),
            VideoScan {
                numbers: Vec::new(),
                truncated: false,
            }
        );

        let not_a_dir = temp.path().join("not-a-dir");
        fs::write(&not_a_dir, b"x").expect("write file");
        assert!(matches!(
            read_dev_video_numbers(&not_a_dir),
            Err(V4l2Error::Io(_))
        ));

        let dev = temp.path().join("dev");
        fs::create_dir_all(&dev).expect("dev dir");
        fs::write(dev.join("video2"), b"").expect("video2");
        fs::write(dev.join("video0"), b"").expect("video0");
        fs::write(dev.join("video01"), b"").expect("video01 ignored");
        fs::write(dev.join("null"), b"").expect("non-video ignored");
        assert_eq!(
            read_dev_video_numbers(&dev).expect("dev nums"),
            VideoScan {
                numbers: vec![0, 2],
                truncated: false,
            }
        );
        // Entry limit truncation is surfaced explicitly.
        assert!(
            scan_video_numbers(&dev, 2)
                .expect("entry cap scan")
                .truncated
        );
        // Node count cap truncation is surfaced explicitly.
        let many = temp.path().join("many-dev");
        fs::create_dir_all(&many).expect("many dir");
        for i in 0..=MAX_SYSFS_VIDEO_NODES {
            fs::write(many.join(format!("video{i}")), b"").expect("video node");
        }
        let capped = read_dev_video_numbers(&many).expect("capped dev nums");
        assert_eq!(capped.numbers.len(), MAX_SYSFS_VIDEO_NODES);
        assert!(capped.truncated);
    }

    #[test]
    fn probe_video_node_access_covers_all_outcomes() {
        let temp = TempDir::new().expect("tempdir");
        let dev = temp.path().join("dev");
        fs::create_dir_all(&dev).expect("dev dir");
        fs::write(dev.join("video0"), b"").expect("video0");

        // Accessible regular file and missing node.
        assert_eq!(
            probe_video_node_access(&dev, 0),
            VideoNodeAccess::Accessible
        );
        assert_eq!(probe_video_node_access(&dev, 99), VideoNodeAccess::Missing);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            // Character device (`/dev/null`) is accessible.
            assert_eq!(
                probe_video_node_in(Path::new("/dev"), "null"),
                VideoNodeAccess::Accessible
            );

            // Missing and non-directory dev_root fail closed via map_access_errno.
            assert_eq!(
                probe_video_node_access(&temp.path().join("missing-dev"), 0),
                VideoNodeAccess::Missing
            );
            assert_eq!(
                probe_video_node_access(&dev.join("video0"), 0),
                VideoNodeAccess::Unavailable
            );

            // Read-only file fails O_RDWR with PermissionDenied.
            let ro = dev.join("video3");
            fs::write(&ro, b"").expect("video3");
            fs::set_permissions(&ro, fs::Permissions::from_mode(0o444)).expect("chmod 444");
            assert_eq!(
                probe_video_node_access(&dev, 3),
                VideoNodeAccess::PermissionDenied
            );

            // Symlink fails closed with O_NOFOLLOW -> Unavailable.
            std::os::unix::fs::symlink(dev.join("video0"), dev.join("video4"))
                .expect("symlink video4");
            assert_eq!(
                probe_video_node_access(&dev, 4),
                VideoNodeAccess::Unavailable
            );

            // Directory fails closed -> Unavailable.
            fs::create_dir_all(dev.join("video5")).expect("dir video5");
            assert_eq!(
                probe_video_node_access(&dev, 5),
                VideoNodeAccess::Unavailable
            );

            // FIFO fails closed -> Unavailable (neither char device nor regular file).
            let fifo = dev.join("video6");
            assert!(
                std::process::Command::new("/usr/bin/mkfifo")
                    .arg(&fifo)
                    .status()
                    .expect("mkfifo")
                    .success()
            );
            assert_eq!(
                probe_video_node_access(&dev, 6),
                VideoNodeAccess::Unavailable
            );

            // Exercise every errno arm directly.
            assert_eq!(
                map_access_errno(rustix::io::Errno::ACCESS),
                VideoNodeAccess::PermissionDenied
            );
            assert_eq!(
                map_access_errno(rustix::io::Errno::PERM),
                VideoNodeAccess::PermissionDenied
            );
            assert_eq!(
                map_access_errno(rustix::io::Errno::BUSY),
                VideoNodeAccess::Busy
            );
            assert_eq!(
                map_access_errno(rustix::io::Errno::NOENT),
                VideoNodeAccess::Missing
            );
            assert_eq!(
                map_access_errno(rustix::io::Errno::LOOP),
                VideoNodeAccess::Unavailable
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn explicit_device_and_dir_node_scan_handle_symlinks_and_char_device_rules() {
        use std::os::unix::fs::PermissionsExt;

        let temp = TempDir::new().expect("tempdir");
        let dev = temp.path().join("dev");
        let dri = dev.join("dri");
        let by_path = dri.join("by-path");
        fs::create_dir_all(&by_path).expect("by-path dir");
        fs::write(dri.join("renderD128"), b"").expect("renderD128");
        std::os::unix::fs::symlink("../renderD128", by_path.join("pci-test-render"))
            .expect("by-path symlink");

        // Regular files fail when allow_regular_files is false (prod), while /dev/null succeeds.
        assert_eq!(
            probe_explicit_device_access(&dev, Path::new("dri/renderD128"), false),
            VideoNodeAccess::Unavailable
        );
        assert_eq!(
            probe_explicit_device_access(Path::new("/dev"), Path::new("null"), false),
            VideoNodeAccess::Accessible
        );
        assert_eq!(
            probe_explicit_device_access(Path::new("/dev"), Path::new("null/"), false),
            VideoNodeAccess::Unavailable
        );
        assert_eq!(
            probe_explicit_device_access(Path::new("/dev"), Path::new("null/."), false),
            VideoNodeAccess::Unavailable
        );
        assert_eq!(
            probe_explicit_device_access(&dev, Path::new("dri/renderD128/"), true),
            VideoNodeAccess::Unavailable
        );
        assert_eq!(
            probe_explicit_device_access(&dev, Path::new("dri/renderD128/./."), true),
            VideoNodeAccess::Unavailable
        );
        assert_eq!(
            probe_explicit_device_access(&dev, Path::new(""), true),
            VideoNodeAccess::Unavailable
        );
        // Explicit device probing follows relative symlinks like `/dev/dri/by-path/*`.
        assert_eq!(
            probe_explicit_device_access(&dev, Path::new("dri/by-path/pci-test-render"), true),
            VideoNodeAccess::Accessible
        );
        assert_eq!(
            probe_explicit_device_access(&dev, Path::new("dri/../video0"), true),
            VideoNodeAccess::Unavailable
        );
        assert_eq!(
            probe_explicit_device_access(&dev, Path::new("dri/missing"), true),
            VideoNodeAccess::Missing
        );
        let ro = dri.join("renderD129");
        fs::write(&ro, b"").expect("renderD129");
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o444)).expect("chmod 444");
        assert_eq!(
            probe_explicit_device_access(&dev, Path::new("dri/renderD129"), true),
            VideoNodeAccess::PermissionDenied
        );

        let scan = scan_and_probe_dir_nodes(&dev, "dri", "renderD", 64, 64, true);
        assert_eq!(
            scan.accesses,
            vec![
                VideoNodeAccess::Accessible,
                VideoNodeAccess::PermissionDenied
            ]
        );
        assert_eq!(scan.dir_access, VideoNodeAccess::Accessible);
        let file_fd: OwnedFd = File::open(dri.join("renderD128"))
            .expect("open file")
            .into();
        let failed =
            finish_dir_node_scan(&file_fd, "renderD", Err(rustix::io::Errno::ACCESS), true);
        assert_eq!(failed.dir_access, VideoNodeAccess::PermissionDenied);
        assert_eq!(
            scan_and_probe_dir_nodes(&dev.join("missing"), "dri", "renderD", 64, 64, true)
                .dir_access,
            VideoNodeAccess::Missing
        );
        assert_eq!(
            scan_and_probe_dir_nodes(&dri, "missing", "renderD", 64, 64, true).dir_access,
            VideoNodeAccess::Missing
        );
        assert_eq!(parse_prefixed_node_name("renderD", "renderD128"), Some(128));
        assert_eq!(parse_prefixed_node_name("renderD", "card0"), None);
    }

    #[test]
    fn sysfs_confinement_rejects_fifo_and_escaped_symlinks() {
        let temp = TempDir::new().expect("tempdir");
        let sys = temp.path().join("sys");
        let outside = TempDir::new().expect("outside");
        fs::create_dir_all(sys.join("class/video4linux")).expect("v4l dir");
        fs::create_dir_all(outside.path().join("video9")).expect("outside video9");

        // Missing sys_root returns empty; non-NotFound errors on sys_root or class propagate.
        assert_eq!(
            read_sysfs_topology(&temp.path().join("missing-sys"))
                .expect("missing sys")
                .len(),
            0
        );
        let blocker = temp.path().join("blocker");
        fs::write(&blocker, b"x").expect("blocker");
        assert!(matches!(
            read_sysfs_topology(&blocker.join("child")),
            Err(V4l2Error::Io(_))
        ));
        let bad_class = temp.path().join("bad-class-sys");
        fs::create_dir_all(&bad_class).expect("bad_class");
        fs::write(bad_class.join("class"), b"x").expect("class file");
        assert!(matches!(
            read_sysfs_topology(&bad_class),
            Err(V4l2Error::Io(_))
        ));

        // Escaped class/video4linux symlink refuses to enumerate external directory.
        let esc_sys = temp.path().join("esc-sys");
        fs::create_dir_all(esc_sys.join("class")).expect("esc class");
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), esc_sys.join("class/video4linux"))
            .expect("escaped v4l symlink");
        #[cfg(unix)]
        assert_eq!(
            read_sysfs_topology(&esc_sys)
                .expect("escaped v4l ignored")
                .len(),
            0
        );

        // Escaped node_dir symlink is ignored (no phantom node).
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            outside.path().join("video9"),
            sys.join("class/video4linux/video7"),
        )
        .expect("escaped node symlink");
        #[cfg(unix)]
        assert!(read_sysfs_node(&sys, "video7").is_none());

        // Driver symlink pointing to sys_root itself must not return sys_root's basename.
        let v8 = sys.join("class/video4linux/video8");
        let dev8 = sys.join("devices/dev8");
        fs::create_dir_all(&v8).expect("v8");
        fs::create_dir_all(&dev8).expect("dev8");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&dev8, v8.join("device")).expect("v8 device");
            std::os::unix::fs::symlink(&sys, dev8.join("driver")).expect("driver->sys_root");
            let root = ConfinedRoot::open(&sys).expect("open confined sys root");
            let n8 = read_sysfs_node_in(&root, 8).expect("v8 node");
            assert_eq!(n8.driver, None);

            // FIFO at attribute path must not hang and must return None.
            let fifo = v8.join("name");
            assert!(
                std::process::Command::new("/usr/bin/mkfifo")
                    .arg(&fifo)
                    .status()
                    .expect("mkfifo")
                    .success()
            );
            let n8_fifo = read_sysfs_node(&sys, "video8").expect("v8 with fifo");
            assert_eq!(n8_fifo.name, None);

            // open_confined_fd rejects leaf symlinks directly via O_NOFOLLOW.
            let target = sys.join("target.txt");
            let link = sys.join("link.txt");
            fs::write(&target, b"ok").expect("target");
            std::os::unix::fs::symlink(&target, &link).expect("link");
            assert!(open_confined_fd(&root.fd, Path::new("link.txt"), false).is_none());

            // Symlink class/video4linux pointing at sys_root itself is ignored.
            let self_sys = temp.path().join("self-sys");
            fs::create_dir_all(self_sys.join("class")).expect("self class");
            std::os::unix::fs::symlink(&self_sys, self_sys.join("class/video4linux"))
                .expect("self v4l symlink");
            assert!(
                read_sysfs_topology(&self_sys)
                    .expect("self v4l ignored")
                    .is_empty()
            );
        }

        // Dense /dev with >1024 non-video entries still discovers video0 without truncation.
        let dense_dev = temp.path().join("dense-dev");
        fs::create_dir_all(&dense_dev).expect("dense_dev");
        for i in 0..1100 {
            fs::write(dense_dev.join(format!("tty{i}")), b"").expect("tty");
        }
        fs::write(dense_dev.join("video0"), b"").expect("video0");
        let scan = read_dev_video_numbers(&dense_dev).expect("dense scan");
        assert_eq!(scan.numbers, vec![0]);
        assert!(!scan.truncated);
    }

    #[cfg(unix)]
    #[test]
    fn open_confined_fd_rejects_non_normal_paths_and_intermediate_symlinks() {
        let temp = TempDir::new().expect("tempdir");
        let sys = temp.path().join("sys");
        let outside = temp.path().join("outside");
        write_file(&sys.join("real/sub/attr"), b"ok\n");
        write_file(&outside.join("secret"), b"nope\n");
        fs::create_dir_all(sys.join("dir_as_file")).expect("dir_as_file");

        let fifo = sys.join("fifo_leaf");
        assert!(
            std::process::Command::new("/usr/bin/mkfifo")
                .arg(&fifo)
                .status()
                .expect("mkfifo")
                .success()
        );

        std::os::unix::fs::symlink(&outside, sys.join("link_dir")).expect("link_dir");
        std::os::unix::fs::symlink(sys.join("real"), sys.join("internal_link_dir"))
            .expect("internal_link_dir");
        std::os::unix::fs::symlink(sys.join("real/sub/attr"), sys.join("link_leaf"))
            .expect("link_leaf");

        let root = ConfinedRoot::open(&sys).expect("open root");

        // Reject empty and non-normal components.
        assert!(open_confined_fd(&root.fd, Path::new(""), false).is_none());
        assert!(open_confined_fd(&root.fd, Path::new("."), true).is_none());
        assert!(open_confined_fd(&root.fd, Path::new(".."), true).is_none());
        assert!(open_confined_fd(&root.fd, Path::new("real/../real/sub/attr"), false).is_none());
        assert!(open_confined_fd(&root.fd, Path::new("/abs/path"), false).is_none());

        // Reject intermediate symlinks (both escaping and internal) even without canonicalize.
        assert!(open_confined_fd(&root.fd, Path::new("link_dir/secret"), false).is_none());
        assert!(
            open_confined_fd(&root.fd, Path::new("internal_link_dir/sub/attr"), false).is_none()
        );
        assert!(open_confined_fd(&root.fd, Path::new("internal_link_dir/sub"), true).is_none());

        // Reject leaf symlinks, directories opened as files, files opened as dirs, and FIFOs.
        assert!(open_confined_fd(&root.fd, Path::new("link_leaf"), false).is_none());
        assert!(open_confined_fd(&root.fd, Path::new("link_leaf"), true).is_none());
        assert!(open_confined_fd(&root.fd, Path::new("real/sub/attr"), true).is_none());
        assert!(open_confined_fd(&root.fd, Path::new("dir_as_file"), false).is_none());
        assert!(open_confined_fd(&root.fd, Path::new("fifo_leaf"), false).is_none());
        assert!(open_confined_fd(&root.fd, Path::new("missing"), false).is_none());

        // Valid regular file and directory open cleanly.
        assert!(open_confined_fd(&root.fd, Path::new("real/sub/attr"), false).is_some());
        let (rel, _dir_fd) =
            resolve_confined_dir(&root, &sys.join("real/sub")).expect("resolve confined dir");
        assert_eq!(rel, Path::new("real/sub"));

        // Non-directory sys_root fails closed cleanly.
        let file_root = sys.join("real/sub/attr");
        assert!(read_sysfs_node(&file_root, "video0").is_none());
        assert!(matches!(
            read_sysfs_topology(&file_root),
            Err(V4l2Error::Io(_))
        ));

        // Regular file at class/video4linux/videoN or device/driver is ignored cleanly.
        write_file(&sys.join("class/video4linux/video10"), b"not-a-dir");
        assert!(read_sysfs_node(&sys, "video10").is_none());

        let v11 = sys.join("class/video4linux/video11");
        let dev11 = sys.join("devices/dev11");
        fs::create_dir_all(&v11).expect("v11");
        write_file(&dev11.join("driver"), b"not-a-dir");
        std::os::unix::fs::symlink(&dev11, v11.join("device")).expect("v11 device");
        let n11 = read_sysfs_node_in(&root, 11).expect("v11 node");
        assert_eq!(n11.driver, None);
    }

    #[cfg(unix)]
    #[test]
    fn find_usb_device_dir_rejects_symlinked_and_fifo_ids() {
        let temp = TempDir::new().expect("tempdir");
        let sys = temp.path().join("sys");
        let outside = temp.path().join("outside");
        write_file(&outside.join("idVendor"), b"046d\n");
        write_file(&outside.join("idProduct"), b"085e\n");
        write_file(&sys.join("real_vendor"), b"046d\n");
        write_file(&sys.join("real_product"), b"085e\n");

        // Case 0: idVendor is an escaping symlink, idProduct is regular.
        let u0 = sys.join("devices/usb0/1-1");
        let u0_if = u0.join("1-1:1.0");
        fs::create_dir_all(&u0_if).expect("u0_if");
        write_file(&u0.join("idProduct"), b"085e\n");
        std::os::unix::fs::symlink(outside.join("idVendor"), u0.join("idVendor")).expect("sym v0");
        let v0 = sys.join("class/video4linux/video0");
        fs::create_dir_all(&v0).expect("v0");
        std::os::unix::fs::symlink(&u0_if, v0.join("device")).expect("dev v0");

        // Case 1: idVendor is an internal symlink, idProduct is regular.
        let u1 = sys.join("devices/usb1/1-2");
        let u1_if = u1.join("1-2:1.0");
        fs::create_dir_all(&u1_if).expect("u1_if");
        write_file(&u1.join("idProduct"), b"085e\n");
        std::os::unix::fs::symlink(sys.join("real_vendor"), u1.join("idVendor")).expect("sym v1");
        let v1 = sys.join("class/video4linux/video1");
        fs::create_dir_all(&v1).expect("v1");
        std::os::unix::fs::symlink(&u1_if, v1.join("device")).expect("dev v1");

        // Case 2: idVendor is regular, idProduct is an internal symlink.
        let u2 = sys.join("devices/usb2/1-3");
        let u2_if = u2.join("1-3:1.0");
        fs::create_dir_all(&u2_if).expect("u2_if");
        write_file(&u2.join("idVendor"), b"046d\n");
        std::os::unix::fs::symlink(sys.join("real_product"), u2.join("idProduct")).expect("sym p2");
        let v2 = sys.join("class/video4linux/video2");
        fs::create_dir_all(&v2).expect("v2");
        std::os::unix::fs::symlink(&u2_if, v2.join("device")).expect("dev v2");

        // Case 3: idVendor is regular, idProduct is a FIFO.
        let u3 = sys.join("devices/usb3/1-4");
        let u3_if = u3.join("1-4:1.0");
        fs::create_dir_all(&u3_if).expect("u3_if");
        write_file(&u3.join("idVendor"), b"046d\n");
        assert!(
            std::process::Command::new("/usr/bin/mkfifo")
                .arg(u3.join("idProduct"))
                .status()
                .expect("mkfifo idProduct")
                .success()
        );
        let v3 = sys.join("class/video4linux/video3");
        fs::create_dir_all(&v3).expect("v3");
        std::os::unix::fs::symlink(&u3_if, v3.join("device")).expect("dev v3");

        // Case 4: idVendor is a FIFO, idProduct is regular.
        let u4 = sys.join("devices/usb4/1-5");
        let u4_if = u4.join("1-5:1.0");
        fs::create_dir_all(&u4_if).expect("u4_if");
        write_file(&u4.join("idProduct"), b"085e\n");
        assert!(
            std::process::Command::new("/usr/bin/mkfifo")
                .arg(u4.join("idVendor"))
                .status()
                .expect("mkfifo idVendor")
                .success()
        );
        let v4 = sys.join("class/video4linux/video4");
        fs::create_dir_all(&v4).expect("v4");
        std::os::unix::fs::symlink(&u4_if, v4.join("device")).expect("dev v4");

        for name in ["video0", "video1", "video2", "video3", "video4"] {
            let node = read_sysfs_node(&sys, name).expect("node exists");
            assert_eq!(node.vendor_id, None, "{name}");
            assert_eq!(node.product_id, None, "{name}");
        }

        // Direct check on is_confined_usb_device_dir with an intermediate symlink dir.
        let real_usb = sys.join("devices/real_usb");
        write_file(&real_usb.join("idVendor"), b"046d\n");
        write_file(&real_usb.join("idProduct"), b"085e\n");
        std::os::unix::fs::symlink(&real_usb, sys.join("devices/sym_usb")).expect("sym_usb");
        let root = ConfinedRoot::open(&sys).expect("open root");
        assert!(is_confined_usb_device_dir(
            &root,
            Path::new("devices/real_usb")
        ));
        assert!(!is_confined_usb_device_dir(
            &root,
            Path::new("devices/sym_usb")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn read_sysfs_topology_scan_enumerates_confined_dirfd_with_symlinks_and_caps() {
        let temp = TempDir::new().expect("tempdir");
        let sys = temp.path().join("sys");
        let v4l = sys.join("class/video4linux");
        let dev0 = sys.join("devices/platform/cam0/video4linux/video0");
        write_file(&dev0.join("name"), b"ConfinedCam\n");
        fs::create_dir_all(&v4l).expect("v4l");
        fs::create_dir_all(v4l.join("vbi0")).expect("non-video ignored");
        std::os::unix::fs::symlink(&dev0, v4l.join("video0")).expect("internal video0 symlink");
        write_file(&v4l.join("video1/name"), b"DirectCam\n");
        write_file(&v4l.join("video2/name"), b"ThirdCam\n");

        let (nodes, truncated) = read_sysfs_topology_scan(&sys).expect("topology scan");
        assert!(!truncated);
        assert_eq!(nodes.len(), 3);
        assert_eq!(nodes[0].node.video_number, 0);
        assert_eq!(nodes[0].node.name.as_deref(), Some("ConfinedCam"));
        assert_eq!(nodes[1].node.video_number, 1);
        assert_eq!(nodes[2].node.video_number, 2);

        // Dirfd entry-cap truncation and non-dir fd error path.
        let root = ConfinedRoot::open(&sys).expect("open root");
        let v4l_fd = open_confined_fd(&root.fd, Path::new("class/video4linux"), true)
            .expect("open v4l dirfd");
        let capped = scan_video_numbers_from_fd(&v4l_fd, 2).expect("fd cap scan");
        assert!(capped.truncated);

        let file_fd = open_confined_fd(&root.fd, Path::new("class/video4linux/video1/name"), false)
            .expect("open attr file fd");
        assert!(matches!(
            scan_video_numbers_from_fd(&file_fd, 10),
            Err(V4l2Error::Io(_))
        ));

        // Confined scan rejects intermediate symlinks directly.
        std::os::unix::fs::symlink(sys.join("class"), sys.join("class_link")).expect("class_link");
        assert!(matches!(
            scan_confined_video_numbers(&root.fd, Path::new("class_link/video4linux"), 10),
            Err(V4l2Error::Io(_))
        ));
    }

    #[test]
    fn read_sysfs_extension_units_handles_valid_missing_malformed_and_oversized() {
        let temp = TempDir::new().expect("tempdir");
        let sys = temp.path().join("sys");
        let usb_dir = sys.join("devices/pci0000/usb1/1-2");
        let iface_dir = usb_dir.join("1-2:1.0");
        let v4l_dir = sys.join("class/video4linux/video0");
        fs::create_dir_all(&iface_dir).expect("mkdir iface");
        fs::create_dir_all(&v4l_dir).expect("mkdir v4l");
        write_file(&usb_dir.join("idVendor"), b"046d\n");
        write_file(&usb_dir.join("idProduct"), b"085e\n");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&iface_dir, v4l_dir.join("device")).expect("device link");

        // Invalid basename and missing sys_root / node / device link.
        assert_eq!(
            read_sysfs_extension_units(&sys, Path::new("/dev/notavideo")),
            Vec::new()
        );
        assert_eq!(
            read_sysfs_extension_units(&temp.path().join("missing"), Path::new("/dev/video0")),
            Vec::new()
        );
        assert_eq!(
            read_sysfs_extension_units(&sys, Path::new("/dev/video9")),
            Vec::new()
        );
        // Missing descriptors file returns empty.
        assert_eq!(
            read_sysfs_extension_units(&sys, Path::new("/dev/video0")),
            Vec::new()
        );
        // No device symlink on video1 returns empty.
        fs::create_dir_all(sys.join("class/video4linux/video1")).expect("mkdir v1");
        assert_eq!(
            read_sysfs_extension_units(&sys, Path::new("/dev/video1")),
            Vec::new()
        );
        // Valid Brio-like XU descriptor in ancestor USB directory (config 1, VideoControl 0).
        let mut xu = vec![
            9_u8, 0x02, 0, 0, 1, 1, 0, 0x80, 50, 9, 0x04, 0, 0, 1, 0x0e, 0x01, 0, 0, 26, 0x24,
            0x06, 10,
        ];
        xu.extend_from_slice(&super::super::xu::LOGITECH_BRIO_VIDEO_PIPE_GUID);
        xu.extend_from_slice(&[8, 1, 1, 1, 0x10, 0]);
        write_file(&usb_dir.join("descriptors"), &xu);
        let units = read_sysfs_extension_units(&sys, Path::new("/dev/video0"));
        assert_eq!(units.len(), 1);
        assert_eq!(units[0].unit_id, 10);
        assert!(units[0].supports_selector(super::super::xu::BRIO_FOV_SELECTOR));
        let dispatch = tracing::Dispatch::new(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_writer(std::io::sink)
                .finish(),
        );
        tracing::dispatcher::with_default(&dispatch, || {
            // Malformed descriptors warn and return empty.
            write_file(&usb_dir.join("descriptors"), &[10, 0x24, 0x06]);
            assert_eq!(
                read_sysfs_extension_units(&sys, Path::new("/dev/video0")),
                Vec::new()
            );
            // Oversized descriptors warn and return empty.
            write_file(
                &usb_dir.join("descriptors"),
                &vec![0_u8; MAX_USB_DESCRIPTOR_BYTES + 1],
            );
            assert_eq!(
                read_sysfs_extension_units(&sys, Path::new("/dev/video0")),
                Vec::new()
            );
        });
        // Symlinked (outside or intra-sys_root) and FIFO descriptors are rejected without climbing
        // to a parent directory's `descriptors`.
        #[cfg(unix)]
        {
            let parent_desc = sys.join("devices/pci0000/usb1/descriptors");
            write_file(&parent_desc, &xu);
            let target = temp.path().join("outside-desc");
            write_file(&target, &xu);
            fs::remove_file(usb_dir.join("descriptors")).expect("rm desc");
            std::os::unix::fs::symlink(&target, usb_dir.join("descriptors")).expect("sym desc");
            assert_eq!(
                read_sysfs_extension_units(&sys, Path::new("/dev/video0")),
                Vec::new()
            );
            fs::remove_file(usb_dir.join("descriptors")).expect("rm sym");
            std::os::unix::fs::symlink(&parent_desc, usb_dir.join("descriptors"))
                .expect("intra-sys sym desc");
            assert_eq!(
                read_sysfs_extension_units(&sys, Path::new("/dev/video0")),
                Vec::new()
            );
            fs::remove_file(usb_dir.join("descriptors")).expect("rm intra sym");
            assert!(
                std::process::Command::new("/usr/bin/mkfifo")
                    .arg(usb_dir.join("descriptors"))
                    .status()
                    .expect("mkfifo desc")
                    .success()
            );
            assert_eq!(
                read_sysfs_extension_units(&sys, Path::new("/dev/video0")),
                Vec::new()
            );
        }
    }

    #[test]
    fn read_sysfs_extension_units_scopes_to_usb_interface_and_iad() {
        assert_eq!(
            parse_usb_interface_scope("1-2:1.0"),
            Some(UsbInterfaceScope {
                config: 1,
                interface: 0,
            })
        );
        assert_eq!(
            parse_usb_interface_scope("1-2.3:2.10"),
            Some(UsbInterfaceScope {
                config: 2,
                interface: 10,
            })
        );
        assert_eq!(parse_usb_interface_scope(":1.0"), None);
        assert_eq!(parse_usb_interface_scope("1-2"), None);
        assert_eq!(parse_usb_interface_scope("1-2:1"), None);
        assert_eq!(parse_usb_interface_scope("1-2:.0"), None);
        assert_eq!(parse_usb_interface_scope("1-2:1."), None);
        assert_eq!(parse_usb_interface_scope("1-2:a.0"), None);
        assert_eq!(parse_usb_interface_scope("1-2:1.a"), None);
        assert_eq!(parse_usb_interface_scope("1-2:256.0"), None);
        assert_eq!(parse_usb_interface_scope("1-2:1.256"), None);

        let temp = TempDir::new().expect("tempdir");
        let sys = temp.path().join("sys");
        let usb_dir = sys.join("devices/pci0000/usb1/1-2");
        let rgb_iface = usb_dir.join("1-2:1.0");
        let ir_iface = usb_dir.join("1-2:1.2");
        let non_usb = sys.join("devices/platform/vivid.0");
        for dir in [&rgb_iface, &ir_iface, &non_usb] {
            fs::create_dir_all(dir).expect("mkdir");
        }
        write_file(&usb_dir.join("idVendor"), b"046d\n");
        write_file(&usb_dir.join("idProduct"), b"085e\n");

        let mut blob = vec![9_u8, 0x02, 0, 0, 4, 1, 0, 0x80, 50];
        blob.extend_from_slice(&[8, 0x0B, 0, 2, 0x0e, 0x03, 0, 0]);
        blob.extend_from_slice(&[9, 0x04, 0, 0, 1, 0x0e, 0x01, 0, 0, 26, 0x24, 0x06, 10]);
        blob.extend_from_slice(&super::super::xu::LOGITECH_BRIO_VIDEO_PIPE_GUID);
        blob.extend_from_slice(&[8, 1, 1, 1, 0x10, 0, 9, 0x04, 1, 0, 1, 0x0e, 0x02, 0, 0]);
        blob.extend_from_slice(&[8, 0x0B, 2, 2, 0x0e, 0x03, 0, 0]);
        blob.extend_from_slice(&[9, 0x04, 2, 0, 1, 0x0e, 0x01, 0, 0, 27, 0x24, 0x06, 12]);
        blob.extend_from_slice(&super::super::xu::MS_CAMERA_CONTROL_XU_GUID);
        blob.extend_from_slice(&[16, 1, 1, 2, 0x20, 0, 0, 9, 0x04, 3, 0, 1, 0x0e, 0x02, 0, 0]);
        write_file(&usb_dir.join("descriptors"), &blob);

        #[cfg(unix)]
        {
            for (name, target) in [
                ("video0", &rgb_iface),
                ("video2", &ir_iface),
                ("video4", &non_usb),
                ("video5", &usb_dir),
            ] {
                let node = sys.join("class/video4linux").join(name);
                fs::create_dir_all(&node).expect("mkdir node");
                std::os::unix::fs::symlink(target, node.join("device")).expect("symlink device");
            }
            let ids = |dev: &str| -> Vec<u8> {
                read_sysfs_extension_units(&sys, Path::new(dev))
                    .into_iter()
                    .map(|u| u.unit_id)
                    .collect()
            };
            assert_eq!(ids("/dev/video0"), vec![10]);
            assert_eq!(ids("/dev/video2"), vec![12]);
            assert_eq!(ids("/dev/video4"), Vec::<u8>::new());
            let capture = crate::supervisor::testing::LogCapture::new();
            tracing::dispatcher::with_default(&capture.dispatch(), || {
                assert_eq!(ids("/dev/video5"), Vec::<u8>::new());
            });
            let text = capture.text();
            assert!(text.contains("v4l2_usb_interface_scope_missing"), "{text}");
        }
    }

    proptest! {
        #[test]
        fn sysfs_parsers_never_panic_on_arbitrary_bytes(
            bytes in prop::collection::vec(any::<u8>(), 0..512),
            s in any::<String>(),
        ) {
            let _ = parse_hex_u16_bytes(&bytes);
            let _ = parse_u32_bytes(&bytes);
            let _ = parse_usb_speed_bytes(&bytes);
            let _ = parse_usb_power_control_bytes(&bytes);
            let _ = sanitize_sysfs_text(&bytes);
            let _ = parse_serial_bytes(&bytes);
            let _ = parse_video_node_name(&s);
            let _ = parse_usb_port_name(&s);
            let _ = parse_usb_interface_scope(&s);
            let _ = parse_driver_name(&s);
        }

        #[test]
        fn sysfs_valid_driver_and_serial_invariants(
            driver_input in "[A-Za-z0-9_-]{1,64}",
            serial_input in "[A-Za-z0-9_-]{1,64}",
            text_input in "[!-~][ -~]{0,255}",
        ) {
            let driver = parse_driver_name(&driver_input).expect("valid driver");
            prop_assert!(!driver.is_empty());
            prop_assert!(driver.len() <= MAX_DRIVER_NAME_LEN);

            let serial = parse_serial_bytes(serial_input.as_bytes()).expect("valid serial");
            prop_assert!(!serial.expose().is_empty());
            prop_assert!(serial.expose().len() <= MAX_SYSFS_TEXT_LEN);
            prop_assert!(!serial.expose().chars().any(is_unprintable));

            let cleaned = sanitize_sysfs_text(text_input.as_bytes()).expect("valid sysfs text");
            prop_assert!(cleaned.len() <= MAX_SYSFS_TEXT_LEN);
            prop_assert!(!cleaned.chars().any(is_unprintable));
        }
    }
}
