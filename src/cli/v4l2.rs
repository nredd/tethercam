//! V4L2 camera listing, native Linux runtime dispatch, and Brio 4K simulation wiring.
//!
//! References:
//! - `docs/architecture.md`, CLI and supervisor contract
//! - `docs/v4l2-webcam.md`

use std::io::Write;
use std::path::Path;
use std::sync::Arc;

use super::native::{format_device_label, format_location_tag};
use super::{Command, Error, Options, diagnostics, simulator};
use crate::config::{Config, V4l2PixelFormat};
use crate::supervisor::{V4l2Source, v4l2_camera_config, v4l2_select_filter};
use crate::transport::v4l2::{
    FormatDesc, SelectFilter, SimV4l2Bus, StreamKind, V4l2Bus, V4l2Device, V4l2DeviceInfo,
    V4l2Error, formats_match_stream,
};

fn location_tag(info: &V4l2DeviceInfo) -> String {
    format_location_tag(info.usb_port.as_deref(), &info.bus_info)
}

fn card_label(info: &V4l2DeviceInfo) -> String {
    format_device_label(Some(info.card.as_str()))
}

fn vid_pid_tag(info: &V4l2DeviceInfo) -> String {
    match (info.vendor_id, info.product_id) {
        (Some(vid), Some(pid)) => format!("{vid:04x}:{pid:04x}"),
        _ => "----:----".into(),
    }
}

const fn probe_error_tag(err: &V4l2Error) -> &'static str {
    match err {
        V4l2Error::PermissionDenied => "permission_denied",
        V4l2Error::Busy => "busy",
        V4l2Error::Disconnected => "disconnected",
        _ => "unreadable",
    }
}

fn format_list(
    capture: &[(V4l2DeviceInfo, Result<Vec<FormatDesc>, V4l2Error>)],
    list_open_err: Option<&V4l2Error>, filter: &SelectFilter,
) -> String {
    let mut buf = String::new();
    let _ = std::fmt::Write::write_fmt(
        &mut buf,
        format_args!("Detected cameras: {}\n", capture.len()),
    );

    let mut matched_count = 0usize;
    let mut probe_failed_matches = 0usize;
    for (index, (info, probe)) in capture.iter().enumerate() {
        let (stream_label, stream_matches) = match probe.as_deref() {
            Ok(fmts) if formats_match_stream(fmts, StreamKind::Rgb) => {
                ("rgb", filter.stream == StreamKind::Rgb)
            }
            Ok(fmts) if formats_match_stream(fmts, StreamKind::Ir) => {
                ("ir", filter.stream == StreamKind::Ir)
            }
            _ => ("unknown", false),
        };
        let meta_matches = filter.matches_metadata(info);
        if probe.is_err() && meta_matches {
            probe_failed_matches = probe_failed_matches.saturating_add(1);
        }
        let selected = meta_matches && stream_matches;
        if selected {
            matched_count = matched_count.saturating_add(1);
        }
        let vid_pid = vid_pid_tag(info);
        let location = location_tag(info);
        let label = card_label(info);
        let suffix = if selected { "  (selected)" } else { "" };
        let _ = std::fmt::Write::write_fmt(
            &mut buf,
            format_args!(
                "{}  v4l2  {vid_pid}  {location}  {label}  stream={stream_label}",
                index.saturating_add(1),
            ),
        );
        if let Err(err) = probe {
            let _ =
                std::fmt::Write::write_fmt(&mut buf, format_args!(" ({})", probe_error_tag(err)));
        }
        let _ = std::fmt::Write::write_fmt(&mut buf, format_args!("{suffix}\n"));
    }
    if let Some(err) = list_open_err {
        let _ = std::fmt::Write::write_fmt(
            &mut buf,
            format_args!(
                "Skipped one or more /dev/video* nodes ({}); check permissions or whether another process holds the device.\n",
                probe_error_tag(err),
            ),
        );
    }
    if !capture.is_empty() && matched_count == 0 && list_open_err.is_none() {
        if probe_failed_matches > 0 {
            buf.push_str(
                "One or more devices matching [camera] metadata could not be opened or queried to inspect stream formats; check /dev/video* permissions or whether another process holds the device.\n",
            );
        } else {
            buf.push_str(
                "Configured [camera] selector matches none of these devices; the service waits for a match and never falls back.\n",
            );
        }
    } else if matched_count > 1 {
        let _ = std::fmt::Write::write_fmt(
            &mut buf,
            format_args!(
                "Configured [camera] selector matches {matched_count} devices; refine `[camera]` (`vendor_id`, `product_id`, `usb_port`, `serial`, or `device_path`) so only one matches.\n"
            ),
        );
    }
    buf.push_str(
        "V4L2 selects via `[camera]` (`vendor_id`, `product_id`, `usb_port`, `serial`, `device_path`, `stream = \"rgb\"|\"ir\"`); serials are never printed here.\n",
    );
    buf
}

/// List sanitized V4L2 video capture candidates for `tethercam cameras --backend v4l2`.
///
/// Excludes `META_CAPTURE`-only companion nodes and prints index, backend, `VID:PID`, sanitized
/// USB topology port/bus, sanitized card label, stream kind (`rgb`/`ir`/`unknown`), and selection
/// status. Raw USB serials are never printed or logged.
pub(super) fn list<B: V4l2Bus>(
    bus: &B, filter: &SelectFilter, out: &mut dyn Write,
) -> Result<(), Error> {
    let (devices, list_open_err) = bus
        .list_matching_devices(&SelectFilter::default())
        .map_err(|err| crate::supervisor::map_open_error(&err))?;
    let capture: Vec<_> = devices
        .into_iter()
        .filter(V4l2DeviceInfo::is_video_capture)
        .map(|info| {
            let probe = bus.open(&info.path).and_then(|dev| dev.query_formats());
            (info, probe)
        })
        .collect();
    let buf = format_list(&capture, list_open_err.as_ref(), filter);
    out.write_all(buf.as_bytes())?;
    Ok(())
}

/// Build and preflight a simulated Logitech Brio 4K V4L2 source from already-decoded JPEG bytes
/// and dimensions, selecting USB 3.0 when `NV12` is explicitly configured and USB 2.0 otherwise.
pub(super) fn simulate_source_from_jpeg(
    jpeg: &Arc<[u8]>, dimensions: (u32, u32), cfg: &Config,
) -> Result<V4l2Source<SimV4l2Bus>, Error> {
    let bus = if cfg.camera.pixel_format == V4l2PixelFormat::Nv12 {
        SimV4l2Bus::brio_4k_usb3()
    } else {
        SimV4l2Bus::brio_4k_usb2()
    };
    bus.set_mjpeg_payload(jpeg, dimensions);
    // Ignore physical device selectors (`vendor_id`, `product_id`, `serial`, `usb_port`,
    // `device_path`) under `--simulate` so any operator config works against the Brio 4K
    // simulator while preserving stream (`rgb`/`ir`), format, resolution, and idle policy.
    let mut cam_cfg = v4l2_camera_config(cfg);
    cam_cfg.filter = SelectFilter {
        stream: cam_cfg.filter.stream,
        ..SelectFilter::default()
    };
    let source = V4l2Source::new(bus, cam_cfg);
    source.preflight().map_err(|_| Error::Simulator)?;
    Ok(source)
}

/// Build and preflight a simulated Logitech Brio 4K V4L2 source carrying `path` as its JPEG
/// fixture, selecting USB 3.0 when `NV12` is explicitly configured and USB 2.0 otherwise.
pub(super) fn simulate_source(path: &Path, cfg: &Config) -> Result<V4l2Source<SimV4l2Bus>, Error> {
    let jpeg = simulator::read_jpeg(path)?;
    let dimensions = simulator::decode_jpeg(&jpeg)?;
    simulate_source_from_jpeg(&Arc::from(jpeg), dimensions, cfg)
}

/// Dispatch a V4L2 command, routing `--simulate JPEG` to the cross-platform Logitech Brio 4K
/// simulator without touching `bus`, `sys_root`, or `dev_root`, or running live commands against
/// `bus` with bounded host V4L2 diagnostics for `doctor`.
#[cfg(test)]
pub(super) fn dispatch_runtime_with_roots<B: V4l2Bus + Clone + 'static>(
    options: &Options, cfg: &Config, out: &mut dyn Write,
    runtime: std::io::Result<tokio::runtime::Runtime>, bus: B, sys_root: &Path, dev_root: &Path,
) -> Result<(), Error>
where
    B::Device: 'static,
    <B::Device as V4l2Device>::Stream: 'static,
{
    let vaapi_env = diagnostics::VaapiHostEnv {
        dev_root,
        fs_root: dev_root,
        systemd_root: dev_root,
        systemd_vendor_root: dev_root,
        build_enabled: diagnostics::VAAPI_BUILD_ENABLED,
        allow_regular_files: false,
    };
    dispatch_runtime_with_vaapi(options, cfg, out, runtime, bus, sys_root, vaapi_env)
}

async fn finish_v4l2_command<S: crate::supervisor::CameraSource>(
    source: S, cfg: &Config, options: &Options, out: &mut dyn Write,
    signals: std::io::Result<diagnostics::Signals>, vaapi_env: diagnostics::VaapiHostEnv<'_>,
) -> Result<(), Error> {
    let signals = signals?;
    super::command_with(
        source,
        cfg,
        options,
        out,
        Box::pin(signals.wait()),
        if_addrs::get_if_addrs,
        vaapi_env,
    )
    .await
}

fn dispatch_runtime_with_vaapi<B: V4l2Bus + Clone + 'static>(
    options: &Options, cfg: &Config, out: &mut dyn Write,
    runtime: std::io::Result<tokio::runtime::Runtime>, bus: B, sys_root: &Path,
    vaapi_env: diagnostics::VaapiHostEnv<'_>,
) -> Result<(), Error>
where
    B::Device: 'static,
    <B::Device as V4l2Device>::Stream: 'static,
{
    runtime?.block_on(async {
        if let Some(path) = &options.simulate {
            let source = simulate_source(path, cfg)?;
            finish_v4l2_command(
                source,
                cfg,
                options,
                out,
                diagnostics::Signals::install(),
                vaapi_env,
            )
            .await
        } else {
            if let Command::Cameras { .. } = options.command {
                let filter = v4l2_select_filter(cfg);
                return list(&bus, &filter, out);
            }
            if options.command == Command::Doctor {
                diagnostics::write_v4l2_host_diagnostics(
                    sys_root,
                    vaapi_env.dev_root,
                    options.report,
                    out,
                )?;
            }
            let source = V4l2Source::from_config(bus, cfg);
            finish_v4l2_command(
                source,
                cfg,
                options,
                out,
                diagnostics::Signals::install(),
                vaapi_env,
            )
            .await
        }
    })
}

/// Dispatch a V4L2 command using the host `/sys`, `/dev`, and `/` roots for `doctor` diagnostics.
pub(super) fn dispatch_runtime<B: V4l2Bus + Clone + 'static>(
    options: &Options, cfg: &Config, out: &mut dyn Write,
    runtime: std::io::Result<tokio::runtime::Runtime>, bus: B,
) -> Result<(), Error>
where
    B::Device: 'static,
    <B::Device as V4l2Device>::Stream: 'static,
{
    dispatch_runtime_with_vaapi(
        options,
        cfg,
        out,
        runtime,
        bus,
        Path::new("/sys"),
        diagnostics::VaapiHostEnv::prod(),
    )
}

/// Dispatch the production V4L2 backend on Linux (using `SimV4l2Bus` when `--simulate` is set,
/// and `NativeV4l2Bus` otherwise).
#[cfg(target_os = "linux")]
pub(super) fn dispatch_native(
    options: &Options, cfg: &Config, out: &mut dyn Write,
) -> Result<(), Error> {
    dispatch_runtime(
        options,
        cfg,
        out,
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build(),
        crate::transport::v4l2::NativeV4l2Bus::default(),
    )
}

/// Dispatch V4L2 on non-Linux platforms: allow `--simulate` via the portable Brio 4K simulator,
/// and fail closed with [`Error::V4l2UnsupportedOnPlatform`] for live hardware access.
#[cfg(not(target_os = "linux"))]
pub(super) fn dispatch_native(
    options: &Options, cfg: &Config, out: &mut dyn Write,
) -> Result<(), Error> {
    if options.simulate.is_some() {
        return dispatch_runtime(
            options,
            cfg,
            out,
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build(),
            SimV4l2Bus::new(),
        );
    }
    Err(Error::V4l2UnsupportedOnPlatform)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::config::{CameraBackend, V4l2StreamKind};
    use crate::secret::Secret;
    use crate::transport::v4l2::{
        FourCc, SimNodeConfig, V4L2_CAP_STREAMING, V4L2_CAP_VIDEO_CAPTURE, V4L2_MAX_FRAME_BYTES,
    };

    fn test_jpeg() -> Vec<u8> {
        let frame = crate::media::I420Frame::new(32, 32).expect("frame");
        let mut out = Vec::new();
        crate::media::encode_i420_jpeg(&frame, 80, &mut out).expect("jpeg");
        out
    }

    struct BrokenPipe;

    impl Write for BrokenPipe {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "closed",
            ))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn base_options(command: Command) -> Options {
        Options {
            command,
            config: None,
            simulate: None,
            backend: None,
            no_discovery: true,
            report: false,
        }
    }

    #[test]
    fn list_filters_meta_nodes_redacts_serials_and_reports_selection_states() {
        let bus = SimV4l2Bus::brio_4k_usb2();
        let mut out = Vec::new();
        let filter = SelectFilter::default();
        list(&bus, &filter, &mut out).expect("list");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("Detected cameras: 2\n"), "{text}");
        assert!(
            text.contains("1  v4l2  046d:085e  port=1-2  Logitech BRIO  stream=rgb  (selected)"),
            "{text}"
        );
        assert!(
            text.contains("2  v4l2  046d:085e  port=1-2  Logitech BRIO  stream=ir\n"),
            "{text}"
        );
        assert!(!text.contains("BRIO-SYNTH-0001"), "{text}");

        bus.add_brio_4k_usb2(4, "1-3", "BRIO-SYNTH-0009");
        let mut out = Vec::new();
        list(&bus, &filter, &mut out).expect("list multi");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("matches 2 devices"), "{text}");
        assert!(!text.contains("BRIO-SYNTH-0009"), "{text}");

        let mut out = Vec::new();
        let unmatched = SelectFilter {
            vendor_id: Some(0x9999),
            ..SelectFilter::default()
        };
        list(&bus, &unmatched, &mut out).expect("list unmatched");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("matches none of these devices"), "{text}");

        let edge_bus = SimV4l2Bus::new();
        edge_bus.add_node(SimNodeConfig {
            info: V4l2DeviceInfo {
                path: PathBuf::from("/dev/video10"),
                driver: "virtual".into(),
                card: String::new(),
                bus_info: "platform:ci-0".into(),
                device_caps: V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING,
                vendor_id: None,
                product_id: None,
                serial: Some(Secret::new("NEVER-PRINT-ME".into())),
                usb_port: None,
                node_index: Some(0),
            },
            formats: vec![FormatDesc {
                fourcc: FourCc::new(*b"H264"),
                description: "H264".into(),
                sizes: Vec::new(),
            }],
            interval_unsupported: false,
        });
        edge_bus.add_node(SimNodeConfig {
            info: V4l2DeviceInfo {
                path: PathBuf::from("/dev/video11"),
                driver: "virtual".into(),
                card: "Cam\x1b[31m".into(),
                bus_info: String::new(),
                device_caps: V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING,
                vendor_id: None,
                product_id: None,
                serial: None,
                usb_port: None,
                node_index: Some(0),
            },
            formats: Vec::new(),
            interval_unsupported: false,
        });
        let mut out = Vec::new();
        list(&edge_bus, &filter, &mut out).expect("edge list");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("----:----  bus=platform:ci-0  unknown  stream=unknown"));
        assert!(text.contains("----:----  port=unknown  Cam?[31m  stream=unknown"));
        assert!(!text.contains("NEVER-PRINT-ME"));

        edge_bus.set_list_error(Some(V4l2Error::PermissionDenied));
        let mut out = Vec::new();
        assert!(matches!(
            list(&edge_bus, &filter, &mut out),
            Err(Error::Open(crate::supervisor::OpenError::Permission))
        ));

        // Write failure propagates cleanly.
        let mut sink = BrokenPipe;
        sink.flush().expect("flush");
        assert!(matches!(list(&bus, &filter, &mut sink), Err(Error::Io(_))));
    }

    #[test]
    fn list_reports_probe_errors_and_permission_hint() {
        let bus = SimV4l2Bus::brio_4k_usb2();
        bus.add_brio_4k_usb2(4, "1-3", "BRIO-SYNTH-0002");
        bus.set_open_error(Path::new("/dev/video0"), Some(V4l2Error::PermissionDenied));
        bus.set_open_error(Path::new("/dev/video2"), Some(V4l2Error::Busy));
        bus.set_open_error(Path::new("/dev/video4"), Some(V4l2Error::Disconnected));
        bus.set_open_error(
            Path::new("/dev/video6"),
            Some(V4l2Error::Io(std::io::ErrorKind::Other)),
        );

        let mut out = Vec::new();
        list(&bus, &SelectFilter::default(), &mut out).expect("list probe errors");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("Detected cameras: 4\n"), "{text}");
        assert!(
            text.contains("stream=unknown (permission_denied)\n"),
            "{text}"
        );
        assert!(text.contains("stream=unknown (busy)\n"), "{text}");
        assert!(text.contains("stream=unknown (disconnected)\n"), "{text}");
        assert!(text.contains("stream=unknown (unreadable)\n"), "{text}");
        assert!(text.contains("permissions"), "{text}");
        assert!(text.contains("/dev/video*"), "{text}");
        assert!(!text.contains("matches none of these devices"), "{text}");
        assert!(!text.contains("BRIO-SYNTH-0001"), "{text}");
        assert!(!text.contains("BRIO-SYNTH-0002"), "{text}");

        // When metadata does not match any failed node, keep the selector-mismatch hint.
        let mut out = Vec::new();
        let unmatched = SelectFilter {
            vendor_id: Some(0x9999),
            ..SelectFilter::default()
        };
        list(&bus, &unmatched, &mut out).expect("list unmatched probe errors");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("matches none of these devices"), "{text}");
        assert!(!text.contains("/dev/video*"), "{text}");
        assert!(!text.contains("BRIO-SYNTH-0001"), "{text}");
        assert!(!text.contains("BRIO-SYNTH-0002"), "{text}");
    }

    struct PartialOpenBus {
        inner: SimV4l2Bus,
        list_open_err: Option<V4l2Error>,
    }

    impl V4l2Bus for PartialOpenBus {
        type Device = crate::transport::v4l2::SimV4l2Device;

        fn list_devices(&self) -> Result<Vec<V4l2DeviceInfo>, V4l2Error> {
            self.inner.list_devices()
        }

        fn list_matching_devices(
            &self, _filter: &SelectFilter,
        ) -> Result<(Vec<V4l2DeviceInfo>, Option<V4l2Error>), V4l2Error> {
            self.list_devices()
                .map(|devices| (devices, self.list_open_err.clone()))
        }

        fn open(&self, path: &Path) -> Result<Self::Device, V4l2Error> {
            self.inner.open(path)
        }
    }

    #[test]
    fn list_reports_skipped_nodes_when_enumeration_returns_partial_open_error() {
        let inner = SimV4l2Bus::new();
        inner.add_node(SimNodeConfig {
            info: V4l2DeviceInfo {
                path: PathBuf::from("/dev/video0"),
                driver: "uvcvideo".into(),
                card: "Logitech BRIO".into(),
                bus_info: "usb-0000:00:14.0-2".into(),
                device_caps: V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING,
                vendor_id: Some(0x046d),
                product_id: Some(0x085e),
                serial: Some(Secret::new("BRIO-SYNTH-PARTIAL".into())),
                usb_port: Some("1-2".into()),
                node_index: Some(0),
            },
            formats: vec![FormatDesc {
                fourcc: FourCc::MJPG,
                description: "Motion-JPEG".into(),
                sizes: Vec::new(),
            }],
            interval_unsupported: false,
        });

        let ir_filter = SelectFilter {
            stream: StreamKind::Ir,
            ..SelectFilter::default()
        };
        for (err, expected_tag) in [
            (V4l2Error::PermissionDenied, "permission_denied"),
            (V4l2Error::Busy, "busy"),
        ] {
            let bus = PartialOpenBus {
                inner: inner.clone(),
                list_open_err: Some(err),
            };
            let mut out = Vec::new();
            list(&bus, &ir_filter, &mut out).expect("list partial open error");
            let text = String::from_utf8(out).expect("utf8");
            let expected = format!("Skipped one or more /dev/video* nodes ({expected_tag});");
            assert!(text.contains("Detected cameras: 1\n"), "{text}");
            assert!(text.contains("stream=rgb\n"), "{text}");
            assert!(text.contains(&expected), "{text}");
            assert!(!text.contains("matches none of these devices"), "{text}");
            assert!(!text.contains("BRIO-SYNTH-PARTIAL"), "{text}");
        }
    }

    #[test]
    fn dispatch_and_simulate_cover_cameras_probe_and_doctor() {
        let dir = tempfile::tempdir().expect("tempdir");
        let jpeg_path = dir.path().join("sim.jpg");
        std::fs::write(&jpeg_path, test_jpeg()).expect("write jpeg");

        let mut cfg = Config::unconfigured(CameraBackend::V4l2);
        cfg.rtsp_address = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        cfg.onvif_address = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        cfg.rtsp_port = 0;
        cfg.onvif_port = 0;

        // `cameras` and `probe` over injected `SimV4l2Bus` (non-simulate branch).
        let bus = SimV4l2Bus::brio_4k_usb2();
        bus.set_mjpeg_payload(&Arc::from(test_jpeg()), (32, 32));
        let mut out = Vec::new();
        dispatch_runtime(
            &base_options(Command::Cameras {
                describe: false,
                backend: Some(CameraBackend::V4l2),
            }),
            &cfg,
            &mut out,
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build(),
            bus.clone(),
        )
        .expect("cameras");
        assert!(String::from_utf8(out).expect("utf8").contains("v4l2"));

        let mut out = Vec::new();
        dispatch_runtime(
            &base_options(Command::Probe),
            &cfg,
            &mut out,
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build(),
            bus,
        )
        .expect("probe");
        assert!(
            String::from_utf8(out)
                .expect("utf8")
                .contains("Camera: V4L2 UVC")
        );

        // `probe` and `doctor` via `--simulate` through both `dispatch_runtime` and
        // `dispatch_native` (never touches `/dev`).
        let mut sim_probe_opts = base_options(Command::Probe);
        sim_probe_opts.simulate = Some(jpeg_path.clone());
        let mut sim_out = Vec::new();
        dispatch_runtime(
            &sim_probe_opts,
            &cfg,
            &mut sim_out,
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build(),
            SimV4l2Bus::new(),
        )
        .expect("sim dispatch_runtime");
        assert!(
            String::from_utf8(sim_out)
                .expect("utf8")
                .contains("Camera: V4L2 UVC")
        );

        for cmd in [Command::Probe, Command::Doctor] {
            let mut opts = base_options(cmd);
            opts.simulate = Some(jpeg_path.clone());
            let mut out = Vec::new();
            dispatch_native(&opts, &cfg, &mut out).expect("sim rgb");
            let text = String::from_utf8(out).expect("utf8");
            assert!(text.contains("Camera: V4L2 UVC"), "{text}");
            assert!(text.contains("Format: "), "{text}");
        }

        // `doctor` via `--simulate` on Brio 4K IR (`340x340 GREY`, auto-aligned for MJPEG)
        // succeeds even when physical `[camera]` selectors are configured.
        cfg.camera.stream = V4l2StreamKind::Ir;
        cfg.camera.vendor_id = Some("054c".into());
        cfg.camera.usb_port = Some("9-9".into());
        let mut opts = base_options(Command::Doctor);
        opts.simulate = Some(jpeg_path);
        let mut out = Vec::new();
        dispatch_native(&opts, &cfg, &mut out).expect("sim ir");
        let text = String::from_utf8(out).expect("utf8");
        assert!(text.contains("340x340 GREY"), "{text}");
    }

    #[test]
    fn simulate_source_validates_nv12_and_regular_file_bounds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let jpeg_path = dir.path().join("sim.jpg");
        std::fs::write(&jpeg_path, test_jpeg()).expect("write jpeg");

        // Explicit `Nv12` simulation selects USB 3.0 preset and incompatible `Ir + Nv12` fails
        // preflight cleanly with `Error::Simulator`.
        let mut bad = Config::unconfigured(CameraBackend::V4l2);
        bad.camera.stream = V4l2StreamKind::Ir;
        bad.camera.pixel_format = V4l2PixelFormat::Nv12;
        assert!(matches!(
            simulate_source(&jpeg_path, &bad),
            Err(Error::Simulator)
        ));
        let mut nv12_cfg = Config::unconfigured(CameraBackend::V4l2);
        nv12_cfg.camera.pixel_format = V4l2PixelFormat::Nv12;
        assert!(simulate_source(&jpeg_path, &nv12_cfg).is_ok());

        // Non-regular and oversized inputs fail closed in `simulator::read_jpeg`.
        assert!(matches!(
            simulator::read_jpeg(dir.path()),
            Err(Error::Simulator)
        ));
        let oversize = dir.path().join("oversize.jpg");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&oversize)
            .expect("create oversize");
        file.set_len(V4L2_MAX_FRAME_BYTES as u64)
            .expect("set_len cap");
        assert_eq!(
            simulator::read_jpeg(&oversize).expect("at cap").len(),
            V4L2_MAX_FRAME_BYTES
        );
        file.set_len(V4L2_MAX_FRAME_BYTES as u64 + 1)
            .expect("set_len over");
        assert!(matches!(
            simulator::read_jpeg(&oversize),
            Err(Error::Simulator)
        ));
    }

    #[test]
    fn dispatch_simulate_and_runtime_errors_fail_closed() {
        let dir = tempfile::tempdir().expect("tempdir");
        let bad_jpeg = dir.path().join("bad.jpg");
        std::fs::write(&bad_jpeg, b"not a jpeg").expect("write bad");
        let cfg = Config::unconfigured(CameraBackend::V4l2);

        let mut bad_opts = base_options(Command::Probe);
        bad_opts.simulate = Some(bad_jpeg);
        assert!(matches!(
            dispatch_runtime(
                &bad_opts,
                &cfg,
                &mut Vec::new(),
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build(),
                SimV4l2Bus::new(),
            ),
            Err(Error::Simulator)
        ));
        bad_opts.simulate = Some(dir.path().join("missing.jpg"));
        assert!(matches!(
            dispatch_runtime(
                &bad_opts,
                &cfg,
                &mut Vec::new(),
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build(),
                SimV4l2Bus::new(),
            ),
            Err(Error::Io(_))
        ));
        assert!(matches!(
            dispatch_runtime(
                &bad_opts,
                &cfg,
                &mut Vec::new(),
                Err(std::io::Error::other("runtime failed")),
                SimV4l2Bus::new(),
            ),
            Err(Error::Io(_))
        ));

        // `--simulate` doctor with required VA-API honors the injected empty `dev_root` instead
        // of probing host `/dev/dri`.
        let valid_jpeg = dir.path().join("sim.jpg");
        std::fs::write(&valid_jpeg, test_jpeg()).expect("write jpeg");
        let empty_dev = dir.path().join("empty-dev");
        std::fs::create_dir_all(&empty_dev).expect("empty dev");
        let mut vaapi_cfg = Config::unconfigured(CameraBackend::V4l2);
        vaapi_cfg.rtsp_address = std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
        vaapi_cfg.onvif_address = vaapi_cfg.rtsp_address;
        vaapi_cfg.rtsp_port = 0;
        vaapi_cfg.onvif_port = 0;
        vaapi_cfg.streams.encoder = crate::config::VideoEncoder::Vaapi;
        let mut sim_doc = base_options(Command::Doctor);
        sim_doc.simulate = Some(valid_jpeg);
        assert!(matches!(
            dispatch_runtime_with_roots(
                &sim_doc,
                &vaapi_cfg,
                &mut Vec::new(),
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build(),
                SimV4l2Bus::new(),
                dir.path(),
                &empty_dev,
            ),
            Err(Error::VaapiUnavailable)
        ));
        assert!(matches!(
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("rt")
                .block_on(finish_v4l2_command(
                    V4l2Source::from_config(SimV4l2Bus::new(), &vaapi_cfg),
                    &vaapi_cfg,
                    &sim_doc,
                    &mut Vec::new(),
                    Err(std::io::Error::other("synthetic signal failure")),
                    diagnostics::VaapiHostEnv::prod(),
                )),
            Err(Error::Io(_))
        ));
    }
}
