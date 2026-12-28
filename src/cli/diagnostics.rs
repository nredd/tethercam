//! Bounded host diagnostics, sanitized probe reports and foreground shutdown signals.
//!
//! References:
//! - `docs/architecture.md`, session hygiene and security model
//! - `docs/service.md`, systemd VA-API drop-in readiness check
//! - `systemd.unit(5)`, `systemd.syntax(7)`

use std::collections::BTreeMap;
use std::io::Write;
use std::net::TcpListener;
use std::path::Path;

use super::Error;
use super::first_frame::FirstFrameCause;
use crate::config::{CameraBackend, Config, Streams, VideoEncoder};
use crate::media::FramePayload;
use crate::onvif::discovery::{self, EndpointReference, Interface, ServiceAddress};
#[cfg(test)]
use crate::ptp::session::SessionConfig;
#[cfg(test)]
use crate::sony::SonyConfig;
use crate::sony::{Battery, Capabilities};
use crate::supervisor::{
    CameraError, CameraSession, CameraSource, PipelineSettings, ProbeSummary, SessionBody,
    check_first_payload,
};
#[cfg(test)]
use crate::supervisor::{CameraFactory, SonySource};
use crate::transport::v4l2::V4l2Error;
use crate::transport::v4l2::sysfs::{
    MAX_SYSFS_VIDEO_NODES, UsbLinkSpeed, UsbPowerControl, VideoNodeAccess, has_trailing_sep_or_dot,
    probe_explicit_device_access, probe_video_node_access, read_dev_video_numbers,
    read_sysfs_topology_scan, scan_and_probe_dir_nodes,
};

/// Whether this binary was compiled with Linux VA-API hardware encoding support.
pub(super) const VAAPI_BUILD_ENABLED: bool = cfg!(all(feature = "hw-vaapi", target_os = "linux"));

/// Maximum directory entries inspected during a `<dev_root>/dri` scan.
const MAX_DRM_DIR_ENTRIES: usize = 1024;

/// Maximum number of `renderD*` nodes probed during VA-API readiness diagnostics.
const MAX_DRM_RENDER_NODES: usize = 64;

/// Maximum directory entries inspected inside a single systemd drop-in `.d/` directory
/// (non-hidden `*.conf` files parsed).
const MAX_SYSTEMD_DROPIN_FILES: usize = 64;

/// Maximum size in bytes of a single systemd drop-in `.conf` file read during diagnostics.
const MAX_SYSTEMD_DROPIN_BYTES: usize = 65_535;

pub(super) fn level(level: &str) -> tracing::Level {
    match level {
        "error" => tracing::Level::ERROR,
        "warn" => tracing::Level::WARN,
        "debug" => tracing::Level::DEBUG,
        "trace" => tracing::Level::TRACE,
        _ => tracing::Level::INFO,
    }
}

pub(super) fn check_host(cfg: &Config, now: i64) -> Result<(), Error> {
    check_host_listeners(cfg, now).map(drop)
}

/// Validate host clock plausibility for authenticated ONVIF WS-Security requests.
pub(super) fn check_clock(now: i64) -> Result<(), Error> {
    // Reject a reset clock before starting listeners or touching the camera. WSSE relies on
    // meaningful UTC. This is plausibility, not a claim that an NTP server was contacted.
    if !(1_577_836_800..4_102_444_800).contains(&now) {
        return Err(Error::Clock);
    }
    Ok(())
}

/// Bind `(rtsp, onvif)` pre-check sockets for `cfg` without re-checking the host clock.
pub(super) fn bind_host_listeners(cfg: &Config) -> Result<(TcpListener, TcpListener), Error> {
    let rtsp = TcpListener::bind(crate::supervisor::listener_address(
        cfg.rtsp_address,
        cfg.rtsp_port,
    ))
    .map_err(|_| Error::Ports)?;
    let onvif = TcpListener::bind(crate::supervisor::listener_address(
        cfg.onvif_address,
        cfg.onvif_port,
    ))
    .map_err(|_| Error::Ports)?;
    Ok((rtsp, onvif))
}

/// Validate host clock plausibility and bind `(rtsp, onvif)` pre-check sockets, returning them so
/// multi-camera startup and diagnostics hold every slot's probe sockets across pre-check.
pub(super) fn check_host_listeners(
    cfg: &Config, now: i64,
) -> Result<(TcpListener, TcpListener), Error> {
    check_clock(now)?;
    bind_host_listeners(cfg)
}

/// Sanitized host diagnostic record for a single discovered `/dev/videoN` node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct V4l2VideoCheck {
    pub(super) video_number: u32,
    pub(super) access: VideoNodeAccess,
    pub(super) driver: Option<String>,
    pub(super) usb_speed: Option<UsbLinkSpeed>,
    pub(super) power_control: Option<UsbPowerControl>,
}

impl V4l2VideoCheck {
    fn has_usb2_or_slower_warning(&self) -> bool {
        self.usb_speed.is_some_and(UsbLinkSpeed::is_usb2_or_slower)
            && self.driver.as_deref().is_none_or(|d| d == "uvcvideo")
    }

    fn has_autosuspend_warning(&self) -> bool {
        self.power_control
            .is_some_and(UsbPowerControl::is_autosuspend)
    }
}

/// Counts-only aggregate of [`V4l2HostDiagnostics`] suitable for allowlisted `--report` output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct V4l2HostSummary {
    pub(super) video_nodes: usize,
    pub(super) accessible_nodes: usize,
    pub(super) permission_denied_nodes: usize,
    pub(super) busy_nodes: usize,
    pub(super) usb2_or_slower_warnings: usize,
    pub(super) autosuspend_warnings: usize,
    pub(super) truncated: bool,
}

/// Bounded, sanitized V4L2 host diagnostics collected from injected `sys_root` and `dev_root`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct V4l2HostDiagnostics {
    pub(super) nodes: Vec<V4l2VideoCheck>,
    pub(super) truncated: bool,
}

impl V4l2HostDiagnostics {
    pub(super) fn summary(&self) -> V4l2HostSummary {
        let mut summary = V4l2HostSummary {
            video_nodes: self.nodes.len(),
            accessible_nodes: 0,
            permission_denied_nodes: 0,
            busy_nodes: 0,
            usb2_or_slower_warnings: 0,
            autosuspend_warnings: 0,
            truncated: self.truncated,
        };
        for node in &self.nodes {
            match node.access {
                VideoNodeAccess::Accessible => summary.accessible_nodes += 1,
                VideoNodeAccess::PermissionDenied => summary.permission_denied_nodes += 1,
                VideoNodeAccess::Busy => summary.busy_nodes += 1,
                VideoNodeAccess::Missing | VideoNodeAccess::Unavailable => {}
            }
            if node.has_usb2_or_slower_warning() {
                summary.usb2_or_slower_warnings += 1;
            }
            if node.has_autosuspend_warning() {
                summary.autosuspend_warnings += 1;
            }
        }
        summary
    }
}

/// Inspect V4L2 video nodes under `sys_root` and `dev_root`, checking read/write access, USB link
/// speed, and runtime autosuspend (`power/control`) where sysfs evidence exists.
pub(super) fn inspect_v4l2_host(
    sys_root: &Path, dev_root: &Path,
) -> Result<V4l2HostDiagnostics, V4l2Error> {
    let (sys_nodes, mut truncated) = read_sysfs_topology_scan(sys_root)?;
    let dev_scan = read_dev_video_numbers(dev_root)?;
    truncated |= dev_scan.truncated;

    let mut by_number: BTreeMap<u32, V4l2VideoCheck> = BTreeMap::new();
    for host in sys_nodes {
        let access = probe_video_node_access(dev_root, host.node.video_number);
        by_number.insert(
            host.node.video_number,
            V4l2VideoCheck {
                video_number: host.node.video_number,
                access,
                driver: host.driver,
                usb_speed: host.usb_speed,
                power_control: host.power_control,
            },
        );
    }
    for video_number in dev_scan.numbers {
        if by_number.contains_key(&video_number) {
            continue;
        }
        if by_number.len() >= MAX_SYSFS_VIDEO_NODES {
            truncated = true;
            if by_number
                .last_key_value()
                .is_some_and(|(&largest, _)| video_number < largest)
            {
                by_number.pop_last();
            } else {
                break;
            }
        }
        by_number.insert(
            video_number,
            V4l2VideoCheck {
                video_number,
                access: probe_video_node_access(dev_root, video_number),
                driver: None,
                usb_speed: None,
                power_control: None,
            },
        );
    }

    Ok(V4l2HostDiagnostics {
        nodes: by_number.into_values().collect(),
        truncated,
    })
}

/// Run bounded V4L2 host diagnostics and write either the allowlisted `--report` summary or
/// sanitized operator diagnostics to `out`.
pub(super) fn write_v4l2_host_diagnostics(
    sys_root: &Path, dev_root: &Path, report: bool, out: &mut dyn Write,
) -> Result<(), Error> {
    let result = inspect_v4l2_host(sys_root, dev_root);
    if report {
        write_v4l2_report(out, &result)
    } else {
        write_v4l2_human(out, &result)
    }
}

pub(super) fn write_v4l2_report(
    out: &mut dyn Write, result: &Result<V4l2HostDiagnostics, V4l2Error>,
) -> Result<(), Error> {
    let Ok(diag) = result else {
        writeln!(out, "v4l2_host_check: error")?;
        return Ok(());
    };
    let summary = diag.summary();
    let status = if summary.truncated { "truncated" } else { "ok" };
    writeln!(
        out,
        "v4l2_host_check: {status}\n\
         v4l2_video_nodes: {}\n\
         v4l2_accessible_nodes: {}\n\
         v4l2_permission_denied_nodes: {}\n\
         v4l2_busy_nodes: {}\n\
         v4l2_usb2_or_slower_warnings: {}\n\
         v4l2_autosuspend_warnings: {}",
        summary.video_nodes,
        summary.accessible_nodes,
        summary.permission_denied_nodes,
        summary.busy_nodes,
        summary.usb2_or_slower_warnings,
        summary.autosuspend_warnings
    )?;
    Ok(())
}

pub(super) fn write_v4l2_human(
    out: &mut dyn Write, result: &Result<V4l2HostDiagnostics, V4l2Error>,
) -> Result<(), Error> {
    let diag = match result {
        Ok(diag) => diag,
        Err(err) => {
            writeln!(out, "V4L2 host check failed: {err}")?;
            return Ok(());
        }
    };
    if diag.nodes.is_empty() {
        writeln!(out, "V4L2 host check: no video devices found.")?;
        if diag.truncated {
            writeln!(
                out,
                "V4L2 warning: host scan reached its entry limit; some video devices may not be listed."
            )?;
        }
        return Ok(());
    }
    let summary = diag.summary();
    writeln!(
        out,
        "V4L2 host check: {} video node(s) ({} accessible, {} permission_denied, {} busy)",
        summary.video_nodes,
        summary.accessible_nodes,
        summary.permission_denied_nodes,
        summary.busy_nodes
    )?;
    for node in &diag.nodes {
        let driver = node.driver.as_deref().unwrap_or("unknown");
        let speed = node.usb_speed.map_or("unknown", UsbLinkSpeed::as_str);
        let power = node
            .power_control
            .map_or("unknown", UsbPowerControl::as_str);
        writeln!(
            out,
            "  /dev/video{}: access={} driver={driver} usb_speed={speed} power_control={power}",
            node.video_number,
            node.access.as_str()
        )?;
    }
    if summary.permission_denied_nodes > 0 {
        writeln!(
            out,
            "V4L2 warning: {} video node(s) denied read/write access; configure udev permissions (`tethercam`/`video` group or `uaccess` ACL).",
            summary.permission_denied_nodes
        )?;
    }
    if summary.busy_nodes > 0 {
        writeln!(
            out,
            "V4L2 warning: {} video node(s) reported busy; stop other camera applications before streaming.",
            summary.busy_nodes
        )?;
    }
    if summary.usb2_or_slower_warnings > 0 {
        writeln!(
            out,
            "V4L2 warning: {} uvcvideo node(s) on USB 2.0 or slower link speed; high-resolution UVC modes (e.g. 4K) may be capped to 1080p.",
            summary.usb2_or_slower_warnings
        )?;
    }
    if summary.autosuspend_warnings > 0 {
        writeln!(
            out,
            "V4L2 warning: {} USB video node(s) have runtime autosuspend enabled (`power/control=auto`); set `power/control` to `on` via udev if capture stalls or disconnects.",
            summary.autosuspend_warnings
        )?;
    }
    if summary.truncated {
        writeln!(
            out,
            "V4L2 warning: host scan reached its entry limit; some video devices may not be listed."
        )?;
    }
    Ok(())
}

/// Readiness status for systemd drop-ins granting DRM render-node access under VA-API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum VaapiSystemdDropin {
    /// Every discovered `tethercam.service` and `tethercam@*.service` unit across
    /// `/etc/systemd/system` and `/usr/lib/systemd/system` ends with both `render` supplementary
    /// group and `char-drm` `rw` access after merging basename-ordered drop-ins (with instance
    /// and `/etc` drop-ins masking matching basenames) and without read errors or truncation.
    Present,
    /// At least one unit lacks effective `render` or `char-drm` `rw` access, or scanning,
    /// metadata, parsing, or bounded reads failed or truncated.
    Missing,
    /// No `tethercam.service` or `tethercam@*.service` unit exists across either systemd
    /// directory and no scan error or truncation occurred.
    NotApplicable,
}

impl VaapiSystemdDropin {
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::Missing => "missing",
            Self::NotApplicable => "n_a",
        }
    }
}

/// Result of inspecting systemd unit directories for VA-API DRM drop-ins.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SystemdDropinReport {
    pub(super) status: VaapiSystemdDropin,
    pub(super) truncated: bool,
}

/// Injected host filesystem and build environment for VA-API / DRM readiness checks.
#[derive(Clone, Copy)]
pub(super) struct VaapiHostEnv<'a> {
    pub(super) dev_root: &'a Path,
    pub(super) fs_root: &'a Path,
    pub(super) systemd_root: &'a Path,
    pub(super) systemd_vendor_root: &'a Path,
    pub(super) build_enabled: bool,
    pub(super) allow_regular_files: bool,
}

impl VaapiHostEnv<'static> {
    pub(super) fn prod() -> Self {
        Self {
            dev_root: Path::new("/dev"),
            fs_root: Path::new("/"),
            systemd_root: Path::new(crate::service::SYSTEMD_SYSTEM_DIR),
            systemd_vendor_root: Path::new(crate::service::SYSTEMD_VENDOR_DIR),
            build_enabled: VAAPI_BUILD_ENABLED,
            allow_regular_files: false,
        }
    }
}

/// Bounded, sanitized VA-API / DRM render-node readiness result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct VaapiHostDiagnostics {
    pub(super) build_enabled: bool,
    pub(super) device_access: VideoNodeAccess,
    pub(super) render_nodes: usize,
    pub(super) accessible_render_nodes: usize,
    pub(super) truncated: bool,
    pub(super) systemd_dropin: VaapiSystemdDropin,
    pub(super) systemd_dropin_truncated: bool,
}

impl VaapiHostDiagnostics {
    pub(super) const fn is_usable(self) -> bool {
        self.build_enabled && matches!(self.device_access, VideoNodeAccess::Accessible)
    }
}

/// Map an absolute configured `streams.vaapi_device` path onto a `(base, relative)` probe pair
/// inside the injected [`VaapiHostEnv`], without any literal `/dev` production/test split.
pub(super) fn resolve_vaapi_target<'a>(
    env: VaapiHostEnv<'a>, device: &'a Path,
) -> Option<(&'a Path, &'a Path)> {
    // Reject trailing separators and `<sep>.` before `Path::strip_prefix`, which normalizes via
    // `components()`.
    if has_trailing_sep_or_dot(device) {
        return None;
    }
    if let Ok(rel) = device.strip_prefix("/dev") {
        return Some((env.dev_root, rel));
    }
    if let Ok(rel) = device.strip_prefix(env.dev_root) {
        return Some((env.dev_root, rel));
    }
    if let Ok(rel) = device.strip_prefix("/") {
        return Some((env.fs_root, rel));
    }
    None
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct ScanFlags {
    pub(super) had_err: bool,
    pub(super) truncated: bool,
}

impl ScanFlags {
    fn merge(&mut self, other: Self) {
        self.had_err |= other.had_err;
        self.truncated |= other.truncated;
    }
}

pub(super) fn collect_bounded_entries<I, T, E>(
    entries: I, max: usize, mut accept: impl FnMut(T),
) -> ScanFlags
where
    I: IntoIterator<Item = Result<T, E>>,
{
    let mut flags = ScanFlags::default();
    for (idx, entry) in entries.into_iter().enumerate() {
        if idx >= max {
            flags.truncated = true;
            break;
        }
        match entry {
            Ok(item) => accept(item),
            Err(_) => flags.had_err = true,
        }
    }
    flags
}

fn is_concrete_instance_unit(unit: &std::ffi::OsStr) -> bool {
    let b = unit.as_encoded_bytes();
    b.starts_with(b"tethercam@")
        && b.ends_with(b".service")
        && b.len() > b"tethercam@.service".len()
}

fn unit_dropin_dir(systemd_root: &Path, unit: &std::ffi::OsStr) -> std::path::PathBuf {
    let mut name = unit.to_os_string();
    name.push(".d");
    systemd_root.join(name)
}

fn is_char_drm_rw_allow(value: &str) -> bool {
    let mut parts = value.split_whitespace();
    let (Some(specifier), Some(mode), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    specifier == "char-drm"
        && mode.bytes().all(|b| matches!(b, b'r' | b'w' | b'm'))
        && mode.contains('r')
        && mode.contains('w')
}

fn apply_dropin_file(path: &Path, has_render: &mut bool, has_device_allow: &mut bool) -> bool {
    let Ok(bytes) = crate::bounded_file::read_regular_file(path, MAX_SYSTEMD_DROPIN_BYTES) else {
        return false;
    };
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return false;
    };
    let mut in_service = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.ends_with('\\') {
            return false;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_service = trimmed == "[Service]";
            continue;
        }
        if !in_service {
            continue;
        }
        let Some((key, value)) = trimmed.split_once('=') else {
            return false;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "SupplementaryGroups" => {
                if value.is_empty() {
                    *has_render = false;
                } else if value.split_whitespace().any(|group| group == "render") {
                    *has_render = true;
                }
            }
            "DeviceAllow" => {
                if value.is_empty() {
                    *has_device_allow = false;
                } else if is_char_drm_rw_allow(value) {
                    *has_device_allow = true;
                }
            }
            _ => {}
        }
    }
    true
}

pub(super) fn collect_dropin_conf_paths(
    dir: &Path, max_files: usize,
    by_name: &mut std::collections::BTreeMap<std::ffi::OsString, std::path::PathBuf>,
) -> ScanFlags {
    match std::fs::symlink_metadata(dir) {
        Ok(meta) if meta.is_dir() => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return ScanFlags::default();
        }
        Ok(_) | Err(_) => {
            return ScanFlags {
                had_err: true,
                truncated: false,
            };
        }
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return ScanFlags {
            had_err: true,
            truncated: false,
        };
    };
    collect_bounded_entries(entries, max_files, |entry| {
        let name = entry.file_name();
        if name.as_encoded_bytes().starts_with(b".")
            || Path::new(&name).extension().is_none_or(|ext| ext != "conf")
        {
            return;
        }
        by_name.insert(name, entry.path());
    })
}

fn scan_systemd_units(
    dir: &Path, max_entries: usize, units: &mut std::collections::BTreeSet<std::ffi::OsString>,
) -> ScanFlags {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return ScanFlags::default(),
        Err(_) => {
            return ScanFlags {
                had_err: true,
                truncated: false,
            };
        }
    };
    collect_bounded_entries(entries, max_entries, |entry| {
        let name = entry.file_name();
        if crate::service::is_tethercam_service_unit(&name) {
            units.insert(name);
        }
    })
}

fn unit_grants_vaapi(
    systemd_root: &Path, systemd_vendor_root: &Path, unit: &std::ffi::OsStr, max_files: usize,
) -> (bool, bool) {
    let mut by_name = std::collections::BTreeMap::new();
    let mut flags = ScanFlags::default();
    if is_concrete_instance_unit(unit) {
        flags.merge(collect_dropin_conf_paths(
            &systemd_vendor_root.join("tethercam@.service.d"),
            max_files,
            &mut by_name,
        ));
        flags.merge(collect_dropin_conf_paths(
            &systemd_root.join("tethercam@.service.d"),
            max_files,
            &mut by_name,
        ));
    }
    flags.merge(collect_dropin_conf_paths(
        &unit_dropin_dir(systemd_vendor_root, unit),
        max_files,
        &mut by_name,
    ));
    flags.merge(collect_dropin_conf_paths(
        &unit_dropin_dir(systemd_root, unit),
        max_files,
        &mut by_name,
    ));
    let mut has_render = false;
    let mut has_device_allow = false;
    let mut read_ok = true;
    for path in by_name.into_values() {
        if !apply_dropin_file(&path, &mut has_render, &mut has_device_allow) {
            read_ok = false;
        }
    }
    (
        !flags.had_err && read_ok && has_render && has_device_allow,
        flags.truncated,
    )
}

/// Inspect `systemd_root` and `systemd_vendor_root` with explicit bounds for unit drop-ins
/// granting `[Service]` `DeviceAllow=char-drm rw` and `SupplementaryGroups=render`.
pub(super) fn inspect_vaapi_systemd_dropin_bounded(
    systemd_root: &Path, systemd_vendor_root: &Path, max_unit_entries: usize,
    max_dropin_files: usize,
) -> SystemdDropinReport {
    let mut units = std::collections::BTreeSet::new();
    let mut scan_flags = scan_systemd_units(systemd_root, max_unit_entries, &mut units);
    scan_flags.merge(scan_systemd_units(
        systemd_vendor_root,
        max_unit_entries,
        &mut units,
    ));
    let mut truncated = scan_flags.truncated;
    if scan_flags.had_err {
        return SystemdDropinReport {
            status: VaapiSystemdDropin::Missing,
            truncated,
        };
    }
    if units.is_empty() {
        return SystemdDropinReport {
            status: if truncated {
                VaapiSystemdDropin::Missing
            } else {
                VaapiSystemdDropin::NotApplicable
            },
            truncated,
        };
    }
    let mut all_present = true;
    for unit in &units {
        let (granted, unit_trunc) =
            unit_grants_vaapi(systemd_root, systemd_vendor_root, unit, max_dropin_files);
        truncated |= unit_trunc;
        all_present &= granted;
    }
    SystemdDropinReport {
        status: if all_present && !truncated {
            VaapiSystemdDropin::Present
        } else {
            VaapiSystemdDropin::Missing
        },
        truncated,
    }
}

/// Inspect `systemd_root` and `systemd_vendor_root` for `tethercam` drop-ins granting VA-API
/// DRM access.
pub(super) fn inspect_vaapi_systemd_dropin(
    systemd_root: &Path, systemd_vendor_root: &Path,
) -> SystemdDropinReport {
    inspect_vaapi_systemd_dropin_bounded(
        systemd_root,
        systemd_vendor_root,
        crate::service::MAX_UNIT_DIR_ENTRIES,
        MAX_SYSTEMD_DROPIN_FILES,
    )
}

/// Inspect VA-API build availability and DRM render-node read/write access under `env`.
#[cfg(test)]
pub(super) fn inspect_vaapi_host(streams: &Streams, env: VaapiHostEnv<'_>) -> VaapiHostDiagnostics {
    inspect_vaapi_host_bounded(streams, env, MAX_DRM_DIR_ENTRIES)
}

pub(super) fn select_vaapi_device_access(
    accesses: &[VideoNodeAccess], dir_access: VideoNodeAccess,
) -> VideoNodeAccess {
    if accesses.contains(&VideoNodeAccess::Accessible) {
        VideoNodeAccess::Accessible
    } else if accesses.contains(&VideoNodeAccess::PermissionDenied) {
        VideoNodeAccess::PermissionDenied
    } else if accesses.contains(&VideoNodeAccess::Busy) {
        VideoNodeAccess::Busy
    } else if !accesses.is_empty() {
        VideoNodeAccess::Unavailable
    } else if matches!(dir_access, VideoNodeAccess::Accessible) {
        // An empty or render-node-free `/dev/dri` has no usable VA-API render node.
        VideoNodeAccess::Missing
    } else {
        dir_access
    }
}

#[cfg(test)]
pub(super) fn inspect_vaapi_host_bounded(
    streams: &Streams, env: VaapiHostEnv<'_>, max_entries: usize,
) -> VaapiHostDiagnostics {
    let dropin = inspect_vaapi_systemd_dropin(env.systemd_root, env.systemd_vendor_root);
    inspect_vaapi_host_with_dropin(streams, env, max_entries, dropin)
}

fn inspect_vaapi_host_with_dropin(
    streams: &Streams, env: VaapiHostEnv<'_>, max_entries: usize, dropin: SystemdDropinReport,
) -> VaapiHostDiagnostics {
    let scan = scan_and_probe_dir_nodes(
        env.dev_root,
        "dri",
        "renderD",
        max_entries,
        MAX_DRM_RENDER_NODES,
        env.allow_regular_files,
    );
    let render_nodes = scan.accesses.len();
    let accessible_render_nodes = scan
        .accesses
        .iter()
        .filter(|access| **access == VideoNodeAccess::Accessible)
        .count();
    let device_access = if let Some(explicit) = streams.vaapi_device.as_deref() {
        resolve_vaapi_target(env, explicit).map_or(VideoNodeAccess::Unavailable, |(base, rel)| {
            probe_explicit_device_access(base, rel, env.allow_regular_files)
        })
    } else {
        select_vaapi_device_access(&scan.accesses, scan.dir_access)
    };
    VaapiHostDiagnostics {
        build_enabled: env.build_enabled,
        device_access,
        render_nodes,
        accessible_render_nodes,
        truncated: scan.truncated,
        systemd_dropin: dropin.status,
        systemd_dropin_truncated: dropin.truncated,
    }
}

/// Run pre-camera VA-API / DRM render-node diagnostics when H.264 encoding (main or sub-stream)
/// is enabled and `streams.encoder` is `vaapi` or `auto`, skipping for MJPEG-only configs and
/// `software` / `videotoolbox`.
///
/// Emits only allowlisted enums and counts in `--report` mode (never raw device paths). Fails
/// closed with [`Error::VaapiUnavailable`] when `streams.encoder` is `vaapi` and unusable.
pub(super) fn write_vaapi_host_diagnostics(
    streams: &Streams, env: VaapiHostEnv<'_>, report: bool, out: &mut dyn Write,
) -> Result<(), Error> {
    write_vaapi_host_diagnostics_cached(streams, env, report, &mut None, out)
}

fn write_vaapi_host_diagnostics_cached(
    streams: &Streams, env: VaapiHostEnv<'_>, report: bool,
    cached_dropin: &mut Option<SystemdDropinReport>, out: &mut dyn Write,
) -> Result<(), Error> {
    if (!streams.h264 && !streams.sub.enabled)
        || !matches!(streams.encoder, VideoEncoder::Vaapi | VideoEncoder::Auto)
    {
        return Ok(());
    }
    let dropin = *cached_dropin.get_or_insert_with(|| {
        inspect_vaapi_systemd_dropin(env.systemd_root, env.systemd_vendor_root)
    });
    let diag = inspect_vaapi_host_with_dropin(streams, env, MAX_DRM_DIR_ENTRIES, dropin);
    write_vaapi_output(streams.encoder, diag, report, out)
}

pub(super) fn write_vaapi_output(
    encoder: VideoEncoder, diag: VaapiHostDiagnostics, report: bool, out: &mut dyn Write,
) -> Result<(), Error> {
    if report {
        writeln!(
            out,
            "vaapi_build: {}\nvaapi_device: {}\nvaapi_render_nodes: {}\nvaapi_accessible_render_nodes: {}\nvaapi_systemd_dropin: {}",
            if diag.build_enabled {
                "enabled"
            } else {
                "disabled"
            },
            diag.device_access.as_str(),
            diag.render_nodes,
            diag.accessible_render_nodes,
            diag.systemd_dropin.as_str(),
        )?;
    } else {
        if !diag.build_enabled {
            writeln!(
                out,
                "VA-API check: disabled in this build (compile on Linux with --features hw-vaapi to enable hardware H.264 encoding)."
            )?;
        }
        writeln!(
            out,
            "VA-API check: {} accessible DRM render node(s) out of {} (device={})",
            diag.accessible_render_nodes,
            diag.render_nodes,
            diag.device_access.as_str()
        )?;
        match diag.device_access {
            VideoNodeAccess::Accessible => {}
            VideoNodeAccess::PermissionDenied => {
                writeln!(
                    out,
                    "VA-API warning: DRM render node denied read/write access; add the service user to the `render` (or `video`) group, and under systemd add a drop-in with `SupplementaryGroups=render` and `DeviceAllow=char-drm rw` (see docs/service.md)."
                )?;
            }
            VideoNodeAccess::Missing => {
                writeln!(
                    out,
                    "VA-API warning: no accessible DRM render node found; check GPU driver setup or configured `streams.vaapi_device`, and under systemd add `SupplementaryGroups=render` and `DeviceAllow=char-drm rw` (see docs/service.md)."
                )?;
            }
            VideoNodeAccess::Busy => {
                writeln!(
                    out,
                    "VA-API warning: DRM render node reported busy; stop conflicting encoders or retry."
                )?;
            }
            VideoNodeAccess::Unavailable => {
                writeln!(
                    out,
                    "VA-API warning: DRM render node is unavailable or not a character device; check GPU driver setup, configured `streams.vaapi_device`, and systemd `SupplementaryGroups=render` / `DeviceAllow=char-drm rw` drop-in (see docs/service.md)."
                )?;
            }
        }
        if diag.truncated {
            writeln!(
                out,
                "VA-API warning: DRM directory scan reached its entry limit; some render nodes may not be listed."
            )?;
        }
        if diag.systemd_dropin_truncated {
            writeln!(
                out,
                "VA-API warning: systemd directory scan reached its entry limit; drop-in readiness may be incomplete."
            )?;
        }
        if diag.systemd_dropin == VaapiSystemdDropin::Missing {
            writeln!(
                out,
                "VA-API warning: systemd unit(s) detected without a drop-in containing `SupplementaryGroups=render` and `DeviceAllow=char-drm rw` (see docs/service.md)."
            )?;
        }
        if !diag.is_usable() && encoder == VideoEncoder::Auto {
            writeln!(
                out,
                "VA-API warning: `streams.encoder = \"auto\"` will fall back to software H.264 encoding."
            )?;
        }
    }
    if !diag.is_usable() && encoder == VideoEncoder::Vaapi {
        return Err(Error::VaapiUnavailable);
    }
    Ok(())
}

/// Host environment passed to multi-camera `doctor` diagnostics.
#[derive(Clone, Copy)]
pub(super) struct MultiDoctorHost<'a> {
    pub(super) now: i64,
    pub(super) sys_root: &'a Path,
    pub(super) vaapi_env: VaapiHostEnv<'a>,
    pub(super) v4l2_supported: bool,
}

fn preflight_multi_simulator(sim_path: &Path, configs: &[Config]) -> Result<(), Error> {
    let jpeg = super::simulator::read_jpeg(sim_path)?;
    let dimensions = super::simulator::decode_jpeg(&jpeg)?;
    let jpeg_arc: std::sync::Arc<[u8]> = std::sync::Arc::from(jpeg);
    for cfg in configs {
        if cfg.camera_backend == CameraBackend::V4l2 {
            super::v4l2::simulate_source_from_jpeg(&jpeg_arc, dimensions, cfg)?;
        }
    }
    Ok(())
}

/// Validate host clock, listener availability across all slots concurrently, and per-slot host
/// V4L2/VA-API readiness without opening physical cameras simultaneously.
pub(super) fn doctor_multi_slots_at(
    slots: &[crate::config::CameraSlot], log_level: &str, options: &super::Options,
    host: MultiDoctorHost<'_>, out: &mut dyn Write,
) -> Result<(), Error> {
    let configs: Vec<Config> = slots
        .iter()
        .map(|slot| slot.to_runtime_config(log_level))
        .collect();
    check_clock(host.now)?;
    // Hold every slot's bound probe sockets across the full pre-check so live port conflicts
    // between slots fail closed before backend checks or readiness output.
    let mut held_listeners = Vec::with_capacity(configs.len());
    for cfg in &configs {
        held_listeners.push(bind_host_listeners(cfg)?);
    }
    let mut usb_slots = 0usize;
    let mut v4l2_slots = 0usize;
    for cfg in &configs {
        match cfg.camera_backend {
            CameraBackend::Usb => usb_slots += 1,
            CameraBackend::V4l2 => v4l2_slots += 1,
            CameraBackend::Icc => return Err(Error::IccUnavailable),
        }
    }
    if let Some(sim_path) = options.simulate.as_deref() {
        preflight_multi_simulator(sim_path, &configs)?;
    }
    if options.report {
        writeln!(
            out,
            "slots: {}\nbackend_usb: {usb_slots}\nbackend_v4l2: {v4l2_slots}\nclock: ok\nlisteners: ok",
            configs.len()
        )?;
    } else {
        writeln!(
            out,
            "Multi-camera doctor: {} slot(s) ({usb_slots} usb, {v4l2_slots} v4l2)\nClock and listener ports are available for all {} slot(s).\nPhysical cameras are not opened concurrently in multi-camera doctor.",
            configs.len(),
            configs.len()
        )?;
    }

    let mut cached_v4l2: Option<Result<V4l2HostDiagnostics, V4l2Error>> = None;
    let mut cached_dropin: Option<SystemdDropinReport> = None;
    let mut first_err: Option<Error> = None;
    for (index, cfg) in configs.iter().enumerate() {
        let slot_num = index.saturating_add(1);
        if options.report {
            writeln!(
                out,
                "slot: {slot_num}\nslot_backend: {}\nslot_encoder: {}",
                cfg.camera_backend.as_str(),
                cfg.streams.encoder.as_str()
            )?;
        } else {
            writeln!(
                out,
                "Slot {slot_num} (backend={}, encoder={}):",
                cfg.camera_backend.as_str(),
                cfg.streams.encoder.as_str()
            )?;
        }
        if cfg.camera_backend == CameraBackend::V4l2 {
            write_multi_slot_v4l2_check(options, host, &mut cached_v4l2, &mut first_err, out)?;
        }
        if let Err(err) = write_vaapi_host_diagnostics_cached(
            &cfg.streams,
            host.vaapi_env,
            options.report,
            &mut cached_dropin,
            out,
        ) {
            match err {
                Error::VaapiUnavailable => {
                    first_err.get_or_insert(err);
                }
                other => return Err(other),
            }
        }
    }
    drop(held_listeners);
    if let Some(err) = first_err {
        return Err(err);
    }
    if !options.report {
        writeln!(
            out,
            "Multi-camera host readiness checks passed (cameras were not opened)."
        )?;
    }
    Ok(())
}

fn write_multi_slot_v4l2_check(
    options: &super::Options, host: MultiDoctorHost<'_>,
    cached_v4l2: &mut Option<Result<V4l2HostDiagnostics, V4l2Error>>,
    first_err: &mut Option<Error>, out: &mut dyn Write,
) -> Result<(), Error> {
    if options.simulate.is_some() {
        if !options.report {
            writeln!(out, "V4L2 host check: skipped (--simulate).")?;
        }
    } else if !host.v4l2_supported {
        if options.report {
            writeln!(out, "v4l2_host_check: unsupported")?;
        } else {
            writeln!(out, "V4L2 host check: unsupported on this platform.")?;
        }
        first_err.get_or_insert(Error::V4l2UnsupportedOnPlatform);
    } else {
        let result = cached_v4l2
            .get_or_insert_with(|| inspect_v4l2_host(host.sys_root, host.vaapi_env.dev_root));
        if options.report {
            write_v4l2_report(out, result)?;
        } else {
            write_v4l2_human(out, result)?;
        }
    }
    Ok(())
}

/// Inspect any [`CameraSource`] and print its sanitized probe summary.
pub(super) async fn probe_source<S: CameraSource>(
    source: S, out: &mut dyn Write,
) -> Result<(), Error> {
    let observed = inspect_probe(source)
        .await?
        .map_err(|failure| Error::Probe(FirstFrameCause::of_camera(&failure.error, false)))?;
    report(out, &observed)
}

#[cfg(test)]
pub(super) async fn probe<F: CameraFactory>(factory: F, out: &mut dyn Write) -> Result<(), Error> {
    probe_source(SonySource::new(factory), out).await
}

/// `probe_source` plus the step `run` waits on: fetch the first live-view frame and apply `run`'s
/// own check of it under `streams`. A failure names its likely cause ([`FirstFrameCause`]).
pub(super) async fn doctor_source<S: CameraSource>(
    source: S, streams: &Streams, out: &mut dyn Write,
) -> Result<(), Error> {
    let (observed, frame) = inspect_frame(source)
        .await?
        .map_err(|failure| Error::FirstFrame(failure.cause(streams)))?;
    // The very check `run` makes of its first frame, so ready here means `run` accepts it.
    check_first_payload(&frame, &PipelineSettings::from_streams(streams))
        .map_err(|error| Error::FirstFrame(FirstFrameCause::of_pipeline(&error)))?;
    report(out, &observed)
}

#[cfg(test)]
pub(super) async fn doctor_camera<F: CameraFactory>(
    factory: F, config: SonyConfig, streams: &Streams, out: &mut dyn Write,
) -> Result<(), Error> {
    doctor_source(
        SonySource::with_configs(factory, config, SessionConfig::default()),
        streams,
        out,
    )
    .await
}

/// Produce the allowlisted camera portion of a public support report for any [`CameraSource`].
pub(super) async fn doctor_report_source<S: CameraSource>(
    source: S, streams: &Streams, out: &mut dyn Write,
) -> Result<(), Error> {
    write_camera_report(inspect_frame(source).await?, streams, out)
}

#[cfg(test)]
pub(super) async fn doctor_report<F: CameraFactory>(
    factory: F, streams: &Streams, out: &mut dyn Write,
) -> Result<(), Error> {
    doctor_report_source(SonySource::new(factory), streams, out).await
}

fn write_camera_report(
    inspected: Result<(Observed, FramePayload), Failure>, streams: &Streams, out: &mut dyn Write,
) -> Result<(), Error> {
    match inspected {
        Ok((observed, frame)) => {
            report_observations(out, &observed, Some(&frame))?;
            check_first_payload(&frame, &PipelineSettings::from_streams(streams))
                .map_err(|error| Error::FirstFrame(FirstFrameCause::of_pipeline(&error)))
        }
        Err(failure) => {
            if let Some(observed) = &failure.observed {
                return report_observations(out, observed, failure.frame.as_ref())
                    .and(Err(Error::FirstFrame(failure.cause(streams))));
            }
            Err(Error::FirstFrame(failure.cause(streams)))
        }
    }
}

fn frame_dimensions(frame: Option<&FramePayload>) -> Option<(u32, u32)> {
    match frame? {
        FramePayload::Jpeg { bytes, .. } => crate::media::JpegDecoder::dimensions(bytes).ok(),
        raw => Some(raw.dimensions()),
    }
}

/// Print the observations available even if the subsequent check or session close failed.
fn report_observations(
    out: &mut dyn Write, observed: &Observed, frame: Option<&FramePayload>,
) -> Result<(), Error> {
    let summary = &observed.summary;
    writeln!(out, "protocol: {}", summary.protocol_label)?;
    if let Some(capabilities) = &observed.sony_capabilities {
        use crate::sony::Capability;
        for (name, capability) in [
            ("live_view", Capability::LiveView),
            ("still_capture", Capability::StillCapture),
            ("set_property", Capability::SetProperty),
            ("battery", Capability::Battery),
            ("priority_mode", Capability::PriorityMode),
        ] {
            writeln!(
                out,
                "capability_{name}: {}",
                capabilities.supports(capability)
            )?;
        }
    } else {
        for (name, supported) in [
            ("live_view", summary.capabilities.live_view),
            ("still_capture", summary.capabilities.still_capture),
            ("telemetry", summary.capabilities.telemetry),
        ] {
            writeln!(out, "capability_{name}: {supported}")?;
        }
    }
    if let Some((width, height)) = frame_dimensions(frame) {
        writeln!(out, "frame: {width} x {height}")?;
    }
    report_battery(out, summary.battery)
}

pub(super) fn report_battery(out: &mut dyn Write, battery: Option<Battery>) -> Result<(), Error> {
    let percent = battery.and_then(|reading| reading.percent);
    let power = report_power(battery);
    if let Some(percent) = percent {
        writeln!(out, "battery_percent: {percent}")?;
    } else {
        writeln!(out, "battery_percent: unknown")?;
    }
    writeln!(out, "power: {power}")?;
    Ok(())
}

pub(super) fn report_power(battery: Option<Battery>) -> &'static str {
    battery.map_or("unknown", |reading| match reading.source {
        crate::sony::PowerSource::Battery => "battery",
        crate::sony::PowerSource::Usb => "usb",
        crate::sony::PowerSource::NoBattery => "no_battery",
        crate::sony::PowerSource::Unknown => "unknown",
    })
}

#[derive(Clone)]
struct Observed {
    summary: ProbeSummary,
    sony_capabilities: Option<Capabilities>,
}

/// A failed walk of the session: the driver error, whether it came while waiting for the first
/// frame (as opposed to for live view to become ready), and the frame if one was fetched. The
/// driver's error wins over a close error, so an error with a frame in hand is the close.
struct Failure {
    error: CameraError,
    waiting_for_frame: bool,
    frame: Option<FramePayload>,
    observed: Option<Observed>,
}

impl Failure {
    fn cause(&self, streams: &Streams) -> FirstFrameCause {
        match &self.frame {
            None => FirstFrameCause::of_camera(&self.error, self.waiting_for_frame),
            // A frame run would reject is the more actionable finding. Otherwise only the
            // close failed: never ready, and never blamed on the missing frame.
            Some(frame) => check_first_payload(frame, &PipelineSettings::from_streams(streams))
                .map_or_else(
                    |error| FirstFrameCause::of_pipeline(&error),
                    |()| FirstFrameCause::CloseFailed,
                ),
        }
    }
}

struct ProbeBody<'a> {
    observed: &'a mut Option<Observed>,
}

impl<S: CameraSession> SessionBody<S, Observed> for ProbeBody<'_> {
    async fn run(self, session: &mut S) -> Result<Observed, CameraError> {
        *self.observed = Some(Observed {
            summary: session.probe_summary(),
            sony_capabilities: session.sony_capabilities(),
        });
        session.wait_ready().await?;
        let current = Observed {
            summary: session.probe_summary(),
            sony_capabilities: session.sony_capabilities(),
        };
        *self.observed = Some(current.clone());
        Ok(current)
    }
}

struct FrameBody<'a> {
    waiting_for_frame: &'a mut bool,
    frame: &'a mut Option<FramePayload>,
    observed: &'a mut Option<Observed>,
}

impl<S: CameraSession> SessionBody<S, (Observed, FramePayload)> for FrameBody<'_> {
    async fn run(self, session: &mut S) -> Result<(Observed, FramePayload), CameraError> {
        let current = ProbeBody {
            observed: self.observed,
        }
        .run(session)
        .await?;
        *self.waiting_for_frame = true;
        let payload = session.next_frame().await?;
        *self.frame = Some(payload.clone());
        Ok((current, payload))
    }
}

/// Open the camera and walk the session through readiness (`probe`).
async fn inspect_probe<S: CameraSource>(mut source: S) -> Result<Result<Observed, Failure>, Error> {
    let camera = source.connect().await?.ok_or(Error::NoCamera)?;
    let mut observed = None;
    let (camera, report) = source
        .run_session(
            camera,
            std::time::Instant::now,
            ProbeBody {
                observed: &mut observed,
            },
        )
        .await;
    source.release(camera).await;
    Ok(report.map_err(|error| Failure {
        error,
        waiting_for_frame: false,
        frame: None,
        observed,
    }))
}

/// Open the camera, wait until ready, and fetch the first live-view frame (`doctor`).
async fn inspect_frame<S: CameraSource>(
    mut source: S,
) -> Result<Result<(Observed, FramePayload), Failure>, Error> {
    let camera = source.connect().await?.ok_or(Error::NoCamera)?;
    let mut waiting_for_frame = false;
    let mut frame = None;
    let mut observed = None;
    let (camera, report) = source
        .run_session(
            camera,
            std::time::Instant::now,
            FrameBody {
                waiting_for_frame: &mut waiting_for_frame,
                frame: &mut frame,
                observed: &mut observed,
            },
        )
        .await;
    source.release(camera).await;
    Ok(report.map_err(|error| Failure {
        error,
        waiting_for_frame,
        frame,
        observed,
    }))
}

fn report(out: &mut dyn Write, observed: &Observed) -> Result<(), Error> {
    let summary = &observed.summary;
    if let Some(capabilities) = &observed.sony_capabilities {
        writeln!(
            out,
            "Camera: PC Remote; protocol {}\nCapabilities: {capabilities:?}\nBattery/power: {:?}",
            summary.protocol_label, summary.battery
        )?;
    } else {
        writeln!(out, "Camera: {}", summary.protocol_label)?;
        if let Some(format) = &summary.negotiated_format {
            writeln!(out, "Format: {format}")?;
        }
        writeln!(
            out,
            "Capabilities: live_view={} still_capture={} telemetry={}\nBattery/power: {:?}",
            summary.capabilities.live_view,
            summary.capabilities.still_capture,
            summary.capabilities.telemetry,
            summary.battery
        )?;
    }
    Ok(())
}

pub(super) fn local_discovery(
    cfg: &Config, interfaces: std::io::Result<Vec<if_addrs::Interface>>,
) -> Result<discovery::Config, Error> {
    discovery(cfg, interfaces?)
}

/// Startup discovery that keeps following the host's interfaces while running.
pub(super) fn watched_discovery(
    cfg: &Config, list: fn() -> std::io::Result<Vec<if_addrs::Interface>>,
) -> Result<discovery::Config, Error> {
    local_discovery(cfg, list()).map(|d| d.with_watch(interface_watch(cfg, list)))
}

/// Which host interfaces discovery serves, decided from the configuration alone so the startup
/// snapshot and every later refresh agree.
#[derive(Clone, Debug)]
struct Selector {
    interface: Option<String>,
    address: std::net::IpAddr,
}

impl Selector {
    fn new(cfg: &Config) -> Self {
        Self {
            interface: cfg.interface.clone(),
            address: cfg.onvif_address,
        }
    }

    /// Loopback, IPv4 link-local and point-to-point (VPN tunnel) addresses never receive probes
    /// from a LAN client, and a tunnel must not learn the camera exists. IPv6 link-local entries
    /// are kept: `discovery::Config` retains them only for subnet matching next to a routable
    /// address on the same interface.
    fn unusable_by_default(i: &if_addrs::Interface) -> bool {
        i.is_p2p()
            || i.ip().is_loopback()
            || matches!(i.ip(), std::net::IpAddr::V4(a) if a.is_link_local())
    }

    fn select(&self, interfaces: Vec<if_addrs::Interface>) -> Vec<Interface> {
        // Naming an interface or a specific address is an explicit choice and is honored as given.
        let skip_unusable = self.interface.is_none() && self.address.is_unspecified();
        interfaces
            .into_iter()
            .filter(|i| {
                i.is_oper_up()
                    && !(skip_unusable && Self::unusable_by_default(i))
                    && self.interface.as_ref().is_none_or(|name| name == &i.name)
                    && (self.address.is_unspecified() || self.address == i.ip())
                    && self.address.is_ipv4() == i.ip().is_ipv4()
            })
            .map(|i| {
                let prefix_len = match &i.addr {
                    if_addrs::IfAddr::V4(a) => a.prefixlen,
                    if_addrs::IfAddr::V6(a) => a.prefixlen,
                };
                Interface {
                    addr: i.ip(),
                    prefix_len,
                    index: i.index.unwrap_or(0),
                }
            })
            .collect()
    }
}

/// Follow the host's interfaces while running: re-enumerate through `list` every
/// [`discovery::WATCH_INTERVAL`] and apply the same selection as startup. A failed enumeration
/// keeps the current set.
pub(super) fn interface_watch(
    cfg: &Config, list: fn() -> std::io::Result<Vec<if_addrs::Interface>>,
) -> discovery::Watch {
    interface_watch_every(cfg, discovery::WATCH_INTERVAL, list)
}

fn interface_watch_every(
    cfg: &Config, every: std::time::Duration,
    list: fn() -> std::io::Result<Vec<if_addrs::Interface>>,
) -> discovery::Watch {
    let selector = Selector::new(cfg);
    discovery::Watch::new(every, move || list().ok().map(|l| selector.select(l)))
}

/// Startup discovery configuration. With no usable interface yet (a service starting before the
/// network is up) it serves nothing until the [`interface_watch`] finds one, rather than failing.
pub(super) fn discovery(
    cfg: &Config, interfaces: Vec<if_addrs::Interface>,
) -> Result<discovery::Config, Error> {
    let interfaces = Selector::new(cfg).select(interfaces);
    discovery::Config::idle(
        EndpointReference::from_uuid(cfg.endpoint_uuid),
        crate::supervisor::device_description(cfg).scopes(),
        ServiceAddress {
            port: cfg.onvif_port,
            path: "/onvif/device_service".into(),
        },
    )
    .and_then(|c| c.with_interfaces_capped(interfaces, &[]))
    .map_err(|_| Error::Interface)
}

/// OS signal registrations are established before the runtime starts. A failure is diagnostic,
/// never a silent fallback that leaves SIGTERM unable to close a camera session.
#[cfg(unix)]
pub(super) struct Signals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl Signals {
    pub(super) fn install() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Self::from_signals(
            signal(SignalKind::interrupt()),
            signal(SignalKind::terminate()),
        )
    }

    pub(super) fn from_signals(
        interrupt: std::io::Result<tokio::signal::unix::Signal>,
        terminate: std::io::Result<tokio::signal::unix::Signal>,
    ) -> std::io::Result<Self> {
        Ok(Self {
            interrupt: interrupt?,
            terminate: terminate?,
        })
    }

    pub(super) async fn wait(mut self) {
        tokio::select! { _ = self.interrupt.recv() => {}, _ = self.terminate.recv() => {} }
    }
}

#[cfg(not(unix))]
pub(super) struct Signals;
#[cfg(not(unix))]
impl Signals {
    pub(super) fn install() -> std::io::Result<Self> {
        Ok(Self)
    }
    pub(super) async fn wait(self) {
        let _ = tokio::signal::ctrl_c().await;
    }
}
