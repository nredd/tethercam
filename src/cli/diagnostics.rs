//! Bounded host diagnostics, sanitized probe reports and foreground shutdown signals.
//!
//! References:
//! - `docs/architecture.md`, session hygiene and security model
//! - `docs/service.md`, systemd VA-API drop-in readiness check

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
use crate::service::{SystemdDropinReport, VaapiSystemdDropin, inspect_vaapi_systemd_dropin};
#[cfg(test)]
use crate::sony::SonyConfig;
use crate::sony::{Battery, Capabilities, Capability};
use crate::supervisor::{
    CameraError, CameraSession, CameraSource, PipelineError, PipelineSettings, ProbeSummary,
    RunError, SessionBody, check_first_payload,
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

const fn streams_use_h264(streams: &Streams) -> bool {
    streams.h264 || streams.sub.enabled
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
    if !streams_use_h264(streams)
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

/// Outcome of preflighting a feature-gated or platform-gated runtime subsystem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PreflightStatus {
    /// Required cargo feature is compiled in and runtime assets/settings validated cleanly.
    Ok,
    /// Binary was built without the required cargo feature.
    FeatureUnavailable,
    /// Runtime asset loading or configuration validation failed.
    Failed,
}

impl PreflightStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::FeatureUnavailable => "unavailable",
            Self::Failed => "error",
        }
    }
}

/// Static formatting and classification descriptor for one runtime preflight check.
pub(super) struct PreflightDescriptor {
    pub(super) report_key: &'static str,
    pub(super) ok_line: &'static str,
    pub(super) unavailable_line: &'static str,
    pub(super) failed_line: &'static str,
    pub(super) is_unavailable: fn(&RunError) -> bool,
}

pub(super) const DETECT_PREFLIGHT: PreflightDescriptor = PreflightDescriptor {
    report_key: "detect_preflight",
    ok_line: "Detection check: ONNX model verified and loaded.",
    unavailable_line: "Detection check: unavailable in this build (compile with `--features detect-onnx` to enable `[detect]`).",
    failed_line: "Detection check: failed to verify or load the configured ONNX model (check `detect.model_path`, `detect.model_sha256`, and `detect.model_format`).",
    is_unavailable: |err| matches!(err, RunError::DetectionUnavailable),
};

pub(super) const MQTT_TLS_PREFLIGHT: PreflightDescriptor = PreflightDescriptor {
    report_key: "mqtt_tls_preflight",
    ok_line: "MQTT TLS check: TLS configuration and trust store ready.",
    unavailable_line: "MQTT TLS check: unavailable in this build (compile with `--features mqtt-tls` to enable `mqtt.tls`).",
    failed_line: "MQTT TLS check: failed to initialize TLS or load `mqtt.ca_cert_path` (check `[mqtt]` TLS settings).",
    is_unavailable: |err| matches!(err, RunError::MqttTlsUnavailable),
};

pub(super) const VIDEOTOOLBOX_PREFLIGHT: PreflightDescriptor = PreflightDescriptor {
    report_key: "videotoolbox_build",
    ok_line: "VideoToolbox check: hardware H.264 encoder available.",
    unavailable_line: "VideoToolbox check: unavailable in this build (set `streams.encoder = \"software\"` or `\"auto\"`).",
    failed_line: "VideoToolbox check: failed to initialize hardware H.264 encoder (set `streams.encoder = \"software\"` or `\"auto\"`).",
    is_unavailable: |err| matches!(err, RunError::Pipeline(PipelineError::Encode(_))),
};

pub(super) fn classify_preflight(
    result: &Result<(), RunError>, desc: &PreflightDescriptor,
) -> PreflightStatus {
    match result {
        Ok(()) => PreflightStatus::Ok,
        Err(err) if (desc.is_unavailable)(err) => PreflightStatus::FeatureUnavailable,
        Err(_) => PreflightStatus::Failed,
    }
}

pub(super) fn write_preflight_output(
    desc: &PreflightDescriptor, result: Result<(), RunError>, report: bool, out: &mut dyn Write,
) -> Result<(), Error> {
    let status = classify_preflight(&result, desc);
    if report {
        writeln!(out, "{}: {}", desc.report_key, status.as_str())?;
    } else {
        let line = match status {
            PreflightStatus::Ok => desc.ok_line,
            PreflightStatus::FeatureUnavailable => desc.unavailable_line,
            PreflightStatus::Failed => desc.failed_line,
        };
        writeln!(out, "{line}")?;
    }
    result.map_err(Error::Runtime)
}

/// Fail closed when `streams.encoder = "videotoolbox"` is configured with H.264 main or
/// sub-stream enabled, matching single-camera runtime encoder selection.
pub(super) fn write_videotoolbox_preflight(
    streams: &Streams, report: bool, out: &mut dyn Write,
) -> Result<(), Error> {
    if !streams_use_h264(streams) || streams.encoder != VideoEncoder::VideoToolbox {
        return Ok(());
    }
    write_preflight_output(
        &VIDEOTOOLBOX_PREFLIGHT,
        RunError::preflight_videotoolbox(),
        report,
        out,
    )
}

pub(super) fn record_preflight_error(
    result: Result<(), Error>, first_err: &mut Option<Error>,
) -> Result<(), Error> {
    match result {
        Ok(()) => Ok(()),
        Err(err @ Error::Io(_)) => Err(err),
        Err(err) => {
            first_err.get_or_insert(err);
            Ok(())
        }
    }
}

/// Run bounded VideoToolbox encoder, `[detect]` ONNX model, and `[mqtt]` TLS preflights when
/// applicable, emitting allowlisted `--report` keys or sanitized human lines and failing closed
/// on the first error.
pub(super) fn write_runtime_preflights(
    cfg: &Config, report: bool, out: &mut dyn Write,
) -> Result<(), Error> {
    let mut first_err: Option<Error> = None;
    record_preflight_error(
        write_videotoolbox_preflight(&cfg.streams, report, out),
        &mut first_err,
    )?;
    if cfg.detect.enabled {
        record_preflight_error(
            write_preflight_output(
                &DETECT_PREFLIGHT,
                RunError::preflight_detection(&cfg.detect),
                report,
                out,
            ),
            &mut first_err,
        )?;
    }
    if cfg.mqtt.enabled && cfg.mqtt.tls {
        record_preflight_error(
            write_preflight_output(
                &MQTT_TLS_PREFLIGHT,
                RunError::preflight_mqtt_tls(&cfg.mqtt),
                report,
                out,
            ),
            &mut first_err,
        )?;
    }
    first_err.map_or(Ok(()), Err)
}

/// Host environment passed to multi-camera `doctor` diagnostics.
#[derive(Clone, Copy)]
pub(super) struct MultiDoctorHost<'a> {
    pub(super) now: i64,
    pub(super) sys_root: &'a Path,
    pub(super) vaapi_env: VaapiHostEnv<'a>,
    pub(super) v4l2_supported: bool,
}

#[derive(Default)]
struct MultiDoctorState {
    cached_v4l2: Option<Result<V4l2HostDiagnostics, V4l2Error>>,
    cached_dropin: Option<SystemdDropinReport>,
    first_err: Option<Error>,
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
/// V4L2/VA-API/encoder/detection/MQTT-TLS readiness without opening physical cameras
/// simultaneously.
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

    let mut state = MultiDoctorState::default();
    for (index, (slot, cfg)) in slots.iter().zip(&configs).enumerate() {
        write_multi_slot_checks(
            index.saturating_add(1),
            slot.id().as_str(),
            cfg,
            options,
            host,
            &mut state,
            out,
        )?;
    }
    drop(held_listeners);
    if let Some(err) = state.first_err {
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

fn write_multi_slot_checks(
    slot_num: usize, slot_id: &str, cfg: &Config, options: &super::Options,
    host: MultiDoctorHost<'_>, state: &mut MultiDoctorState, out: &mut dyn Write,
) -> Result<(), Error> {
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
            "Slot {slot_id} (backend={}, encoder={}):",
            cfg.camera_backend.as_str(),
            cfg.streams.encoder.as_str()
        )?;
    }
    if cfg.camera_backend == CameraBackend::V4l2 {
        write_multi_slot_v4l2_check(
            options,
            host,
            &mut state.cached_v4l2,
            &mut state.first_err,
            out,
        )?;
    }
    record_preflight_error(
        write_vaapi_host_diagnostics_cached(
            &cfg.streams,
            host.vaapi_env,
            options.report,
            &mut state.cached_dropin,
            out,
        ),
        &mut state.first_err,
    )?;
    record_preflight_error(
        write_runtime_preflights(cfg, options.report, out),
        &mut state.first_err,
    )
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

/// Sony capability fields emitted by `report_observations` and `format_sony_capabilities`.
const SONY_CAPABILITY_FIELDS: [(&str, Capability); 5] = [
    ("live_view", Capability::LiveView),
    ("still_capture", Capability::StillCapture),
    ("set_property", Capability::SetProperty),
    ("battery", Capability::Battery),
    ("priority_mode", Capability::PriorityMode),
];

/// Print the observations available even if the subsequent check or session close failed.
fn report_observations(
    out: &mut dyn Write, observed: &Observed, frame: Option<&FramePayload>,
) -> Result<(), Error> {
    let summary = &observed.summary;
    writeln!(out, "protocol: {}", summary.protocol_label)?;
    if let Some(capabilities) = &observed.sony_capabilities {
        for (name, capability) in SONY_CAPABILITY_FIELDS {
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

pub(super) fn format_battery_power(battery: Option<Battery>) -> String {
    let power = report_power(battery);
    match battery.and_then(|reading| reading.percent) {
        Some(percent) => format!("{percent}% ({power})"),
        None => power.to_owned(),
    }
}

pub(super) fn format_sony_capabilities(capabilities: &Capabilities) -> String {
    SONY_CAPABILITY_FIELDS
        .map(|(name, capability)| format!("{name}={}", capabilities.supports(capability)))
        .join(" ")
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
    let battery = format_battery_power(summary.battery);
    if let Some(capabilities) = &observed.sony_capabilities {
        writeln!(
            out,
            "Camera: PC Remote; protocol {}\nCapabilities: {}\nBattery/power: {battery}",
            summary.protocol_label,
            format_sony_capabilities(capabilities),
        )?;
    } else {
        writeln!(out, "Camera: {}", summary.protocol_label)?;
        if let Some(format) = &summary.negotiated_format {
            writeln!(out, "Format: {format}")?;
        }
        writeln!(
            out,
            "Capabilities: live_view={} still_capture={} telemetry={}\nBattery/power: {battery}",
            summary.capabilities.live_view,
            summary.capabilities.still_capture,
            summary.capabilities.telemetry,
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
            address: cfg.onvif_address.to_canonical(),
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

#[cfg(test)]
mod tests {
    use super::{Config, Selector};

    fn test_host_interface(name: &str, ip: &str) -> if_addrs::Interface {
        let addr = match ip.parse::<std::net::IpAddr>().unwrap() {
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
            oper_status: if_addrs::IfOperStatus::Up,
            is_p2p: false,
            #[cfg(windows)]
            adapter_name: "synthetic".into(),
        }
    }

    #[test]
    fn selector_canonicalizes_ipv4_mapped_onvif_addresses() {
        let host = vec![
            test_host_interface("lo", "127.0.0.1"),
            test_host_interface("eth0", "192.0.2.10"),
            test_host_interface("eth1", "192.0.2.20"),
            test_host_interface("eth0", "2001:db8::1"),
        ];

        let mut cfg = Config::generate().unwrap();
        cfg.interface = None;
        cfg.onvif_address = "::ffff:0.0.0.0".parse().unwrap();
        let wildcard: Vec<_> = Selector::new(&cfg)
            .select(host.clone())
            .into_iter()
            .map(|iface| iface.addr.to_string())
            .collect();
        assert_eq!(wildcard, ["192.0.2.10", "192.0.2.20"]);

        cfg.onvif_address = "::ffff:192.0.2.10".parse().unwrap();
        let explicit: Vec<_> = Selector::new(&cfg)
            .select(host)
            .into_iter()
            .map(|iface| iface.addr.to_string())
            .collect();
        assert_eq!(explicit, ["192.0.2.10"]);
    }
}
