//! Foreground simulator CLI, real OS signals and sanitized failure diagnostics.
//!
//! References:
//! - `docs/architecture.md`, CLI and supervisor contract

#[cfg(test)]
mod suite {
    use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::time::Duration;
    use tethercam::config::{CameraBackend, Config};

    struct ChildGuard(Option<Child>);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if let Some(child) = &mut self.0 {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    fn fixture(path: &std::path::Path) {
        let mut jpeg = Vec::new();
        let mut encoder = Encoder::new(&mut jpeg, 80);
        encoder.set_sampling_factor(SamplingFactor::F_2_2);
        encoder
            .encode(&vec![127; 1024 * 680 * 3], 1024, 680, ColorType::Rgb)
            .unwrap();
        std::fs::write(path, jpeg).unwrap();
    }

    fn write_ephemeral_port_config(cfg: &mut Config, path: &std::path::Path) {
        let rtsp = std::net::TcpListener::bind((cfg.rtsp_address, 0)).unwrap();
        let onvif = std::net::TcpListener::bind((cfg.onvif_address, 0)).unwrap();
        cfg.rtsp_port = rtsp.local_addr().unwrap().port();
        cfg.onvif_port = onvif.local_addr().unwrap().port();
        drop((rtsp, onvif));
        let _ = std::fs::remove_file(path);
        cfg.create(path).unwrap();
    }

    #[cfg(unix)]
    fn spawn_simulator_serving(
        dir: &std::path::Path, signal: &str, backend: CameraBackend, jpeg: &std::path::Path,
    ) -> (ChildGuard, Config) {
        for attempt in 0..8 {
            let mut cfg = Config::generate().unwrap();
            cfg.camera_backend = backend;
            if backend == CameraBackend::V4l2 {
                cfg.camera.pixel_format = tethercam::config::V4l2PixelFormat::Nv12;
                cfg.camera.width = Some(640);
                cfg.camera.height = Some(480);
            }
            cfg.rtsp_address = "127.0.0.1".parse().unwrap();
            cfg.onvif_address = cfg.rtsp_address;
            let path = dir.join(format!("{signal}-{backend:?}-{attempt}.toml"));
            write_ephemeral_port_config(&mut cfg, &path);
            let mut child = ChildGuard(Some(
                Command::new(env!("CARGO_BIN_EXE_tethercam"))
                    .arg("run")
                    .arg("--config")
                    .arg(&path)
                    .arg("--simulate")
                    .arg(jpeg)
                    .arg("--no-discovery")
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap(),
            ));
            let stdout = child.0.as_mut().unwrap().stdout.take().unwrap();
            let (tx, rx) = std::sync::mpsc::sync_channel(1);
            let reader = std::thread::spawn(move || {
                // The waiting line comes first; the serving line follows the first frame.
                let mut reader = BufReader::new(stdout);
                let mut stdout_text = String::new();
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap() > 0 {
                    stdout_text.push_str(&line);
                    if line.contains("Serving") {
                        break;
                    }
                    line.clear();
                }
                let _ = tx.send(stdout_text);
            });
            let stdout_text = rx.recv_timeout(Duration::from_secs(15)).unwrap();
            reader.join().unwrap();
            if stdout_text.contains("Serving authenticated") {
                return (child, cfg);
            }
            let output = child.0.take().unwrap().wait_with_output().unwrap();
            let stderr = String::from_utf8_lossy(&output.stderr);
            let port_conflict = !output.status.success()
                && (stdout_text.contains("configured listener unavailable")
                    || stdout_text.contains("runtime failed")
                    || stderr.contains("configured listener unavailable")
                    || stderr.contains("runtime failed"));
            assert!(
                port_conflict && attempt < 7,
                "simulator child exited before serving: stdout={stdout_text:?} stderr={stderr}"
            );
        }
        panic!("exhausted 8 attempts starting simulator on ephemeral ports")
    }

    #[test]
    #[cfg(unix)]
    fn simulator_run_closes_listeners_on_interrupt_and_terminate() {
        let dir = tempfile::tempdir().unwrap();
        let jpeg = dir.path().join("synthetic.jpg");
        fixture(&jpeg);
        for (signal, backend) in [
            ("-INT", CameraBackend::Usb),
            ("-TERM", CameraBackend::Usb),
            ("-TERM", CameraBackend::V4l2),
        ] {
            let (mut child, cfg) = spawn_simulator_serving(dir.path(), signal, backend, &jpeg);
            let pid = child.0.as_ref().unwrap().id();
            assert!(
                Command::new("/bin/kill")
                    .arg(signal)
                    .arg(pid.to_string())
                    .status()
                    .unwrap()
                    .success()
            );
            let deadline = std::time::Instant::now() + Duration::from_secs(15);
            while child.0.as_mut().unwrap().try_wait().unwrap().is_none() {
                assert!(std::time::Instant::now() < deadline, "shutdown timed out");
                std::thread::sleep(Duration::from_millis(10));
            }
            let child = child.0.take().unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let logs = String::from_utf8(output.stderr).unwrap();
            assert!(logs.contains("runtime_ready"));
            if backend == CameraBackend::V4l2 {
                assert!(
                    logs.lines().any(|line| line.contains("runtime_ready")
                        && line.contains("width=640 height=480")),
                    "{logs}"
                );
            }
            assert!(logs.contains("runtime_stopped"));
            assert!(!logs.contains(cfg.credentials.password.expose()));
            assert!(!logs.contains(cfg.credentials.username.expose()));
            assert!(!logs.contains(&cfg.endpoint_uuid.to_string()));
            assert!(std::net::TcpListener::bind((cfg.rtsp_address, cfg.rtsp_port)).is_ok());
            assert!(std::net::TcpListener::bind((cfg.onvif_address, cfg.onvif_port)).is_ok());
        }
    }

    #[test]
    fn incompatible_v4l2_simulator_exits_before_listening() {
        let dir = tempfile::tempdir().unwrap();
        let jpeg = dir.path().join("fixture.jpg");
        fixture(&jpeg);
        let mut cfg = Config::generate().unwrap();
        cfg.camera_backend = CameraBackend::V4l2;
        cfg.camera.stream = tethercam::config::V4l2StreamKind::Ir;
        cfg.camera.pixel_format = tethercam::config::V4l2PixelFormat::Nv12;
        let path = dir.path().join("config.toml");
        cfg.create(&path).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_tethercam"))
            .args(["run", "--config"])
            .arg(path)
            .arg("--simulate")
            .arg(jpeg)
            .arg("--no-discovery")
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(!String::from_utf8_lossy(&output.stdout).contains("Listening"));
    }

    fn assert_report_schema(text: &str) {
        let fields: Vec<_> = text
            .lines()
            .map(|line| line.split_once(": ").unwrap().0)
            .collect();
        assert_eq!(
            fields,
            [
                "tethercam",
                "os",
                "arch",
                "backend",
                "protocol",
                "capability_live_view",
                "capability_still_capture",
                "capability_set_property",
                "capability_battery",
                "capability_priority_mode",
                "frame",
                "battery_percent",
                "power"
            ]
        );
        for line in text.lines() {
            let (key, value) = line.split_once(": ").unwrap();
            match key {
                "tethercam" => assert_eq!(value, env!("CARGO_PKG_VERSION")),
                "os" => assert_eq!(value, std::env::consts::OS),
                "arch" => assert_eq!(value, std::env::consts::ARCH),
                "backend" => assert_eq!(value, "usb"),
                "protocol" => assert!(matches!(value, "V200" | "V300")),
                "frame" => assert_eq!(value, "32 x 32"),
                "power" => assert!(matches!(
                    value,
                    "usb" | "battery" | "no_battery" | "unknown"
                )),
                "battery_percent" => {
                    assert!(value == "unknown" || value.parse::<u8>().is_ok_and(|n| n <= 100));
                }
                _ => assert!(matches!(value, "true" | "false")),
            }
        }
    }

    fn report_cfg() -> Config {
        let mut cfg = Config::generate().unwrap();
        cfg.rtsp_address = "127.0.0.1".parse().unwrap();
        cfg.onvif_address = cfg.rtsp_address;
        cfg.camera_serial = Some(tethercam::config::Secret::new(
            "synthetic-private-serial".into(),
        ));
        cfg.interface = Some("synthetic-private-host".into());
        cfg
    }

    fn report_retrying_ports(
        cfg: &mut Config, path: &std::path::Path, jpeg_path: &std::path::Path,
    ) -> std::process::Output {
        for _ in 0..7 {
            write_ephemeral_port_config(cfg, path);
            let output = Command::new(env!("CARGO_BIN_EXE_tethercam"))
                .args(["doctor", "--report", "--config"])
                .arg(path)
                .arg("--simulate")
                .arg(jpeg_path)
                .output()
                .unwrap();
            if !(output.status.code() == Some(1) && output.stdout.ends_with(b"Error: ports\n")) {
                return output;
            }
        }
        write_ephemeral_port_config(cfg, path);
        Command::new(env!("CARGO_BIN_EXE_tethercam"))
            .args(["doctor", "--report", "--config"])
            .arg(path)
            .arg("--simulate")
            .arg(jpeg_path)
            .output()
            .unwrap()
    }

    #[test]
    fn doctor_report_is_allowlisted_on_success_and_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("synthetic-private-config.toml");
        let mut cfg = report_cfg();
        let jpeg_path = dir.path().join("synthetic-private-frame.jpg");
        let mut jpeg = Vec::new();
        let mut encoder = Encoder::new(&mut jpeg, 80);
        encoder.set_sampling_factor(SamplingFactor::F_2_2);
        encoder
            .encode(&[127; 32 * 32 * 3], 32, 32, ColorType::Rgb)
            .unwrap();
        std::fs::write(&jpeg_path, jpeg).unwrap();
        let output = report_retrying_ports(&mut cfg, &path, &jpeg_path);
        assert!(output.status.success());
        assert_eq!(output.stderr, [] as [u8; 0]);
        let text = String::from_utf8(output.stdout).unwrap();
        assert_report_schema(&text);
        for value in [
            "synthetic-private",
            cfg.credentials.username.expose(),
            cfg.credentials.password.expose(),
            &cfg.endpoint_uuid.to_string(),
            "127.0.0.1",
            "indicator",
        ] {
            assert!(!text.contains(value), "sensitive data in report");
        }
        std::fs::remove_file(jpeg_path.as_path()).unwrap();
        let failed = report_retrying_ports(&mut cfg, &path, &jpeg_path);
        assert_eq!(failed.status.code(), Some(1));
        assert_eq!(failed.stderr, [] as [u8; 0]);
        assert!(failed.stdout.ends_with(b"Error: io\n"));
        let failed = Command::new(env!("CARGO_BIN_EXE_tethercam"))
            .args(["doctor", "--report", "--config"])
            .arg(dir.path().join("synthetic-private-missing"))
            .arg("--simulate")
            .arg(&jpeg_path)
            .output()
            .unwrap();
        assert_eq!(failed.status.code(), Some(1));
        let partial = String::from_utf8(failed.stdout).unwrap();
        assert!(partial.ends_with("Error: configuration\n"), "{partial}");
        assert_eq!(partial.matches("Error:").count(), 1, "{partial}");
        assert!(!partial.contains("synthetic-private"));
    }

    #[test]
    fn invalid_report_never_dispatches_setup() {
        use tethercam::cli::{Command, Options, execute};
        let mut opts = Options::parse(["doctor".into(), "--report".into()]).unwrap();
        opts.command = Command::Setup;
        let mut out = Vec::new();
        assert!(matches!(
            execute(Ok(opts), &mut out),
            Err(tethercam::cli::Error::Arguments(_))
        ));
        assert_eq!(out, [] as [u8; 0]);
    }

    #[test]
    fn borrowed_run_dispatches_into_its_writer() {
        const CHILD: &str = "TETHERCAM_TEST_BORROWED_RUN";
        if std::env::var_os(CHILD).is_some() {
            assert_eq!(std::env::args().nth(1).as_deref(), Some("--exact"));
            let mut out = Vec::new();
            assert_eq!(
                tethercam::cli::run(&mut out),
                std::process::ExitCode::FAILURE
            );
            assert!(out.starts_with(b"Error:"));
            return;
        }
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "suite::borrowed_run_dispatches_into_its_writer"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn unavailable_icc_report_is_finalized_on_stdout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("synthetic-private.toml");
        let mut cfg = Config::generate().unwrap();
        cfg.camera_backend = tethercam::config::CameraBackend::Icc;
        cfg.create(&path).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_tethercam"))
            .args(["doctor", "--report", "--config"])
            .arg(&path)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(output.stderr, [] as [u8; 0]);
        let report = String::from_utf8(output.stdout).unwrap();
        assert!(report.starts_with("tethercam: "), "{report}");
        assert!(
            report.ends_with("backend: icc\nError: backend\n"),
            "{report}"
        );
        assert!(!report.contains("synthetic-private"));
    }

    #[test]
    fn malformed_inputs_produce_redacted_nonzero_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let cfg = Config::generate().unwrap();
        cfg.create(&path).unwrap();
        for args in [
            vec!["unknown"],
            vec!["probe", "--simulate"],
            vec![
                "doctor",
                "--config",
                path.to_str().unwrap(),
                "--simulate",
                "/synthetic/missing.jpg",
            ],
        ] {
            let output = Command::new(env!("CARGO_BIN_EXE_tethercam"))
                .args(args)
                .output()
                .unwrap();
            assert!(!output.status.success());
            assert!(
                String::from_utf8(output.stdout)
                    .unwrap()
                    .starts_with("Error:")
            );
            assert_eq!(output.stderr, [] as [u8; 0]);
        }
    }

    #[cfg(feature = "detect-onnx")]
    fn synthetic_nanodet_320_onnx() -> Vec<u8> {
        fn varint(out: &mut Vec<u8>, mut v: u64) {
            loop {
                let b = u8::try_from(v & 0x7F).unwrap();
                v >>= 7;
                if v == 0 {
                    out.push(b);
                    break;
                }
                out.push(b | 0x80);
            }
        }
        fn bytes_field(out: &mut Vec<u8>, field: u64, data: &[u8]) {
            varint(out, (field << 3) | 2);
            varint(out, u64::try_from(data.len()).unwrap());
            out.extend_from_slice(data);
        }
        fn int64_field(out: &mut Vec<u8>, field: u64, v: i64) {
            varint(out, field << 3);
            varint(out, v.cast_unsigned());
        }
        fn tensor(name: &str, elem_type: i64, dims: &[i64], raw: &[u8]) -> Vec<u8> {
            let mut msg = Vec::new();
            for &d in dims {
                int64_field(&mut msg, 1, d);
            }
            int64_field(&mut msg, 2, elem_type);
            bytes_field(&mut msg, 8, name.as_bytes());
            bytes_field(&mut msg, 9, raw);
            msg
        }
        fn value_info(name: &str, dims: &[i64]) -> Vec<u8> {
            let mut shape = Vec::new();
            for &d in dims {
                let mut dim = Vec::new();
                int64_field(&mut dim, 1, d);
                bytes_field(&mut shape, 1, &dim);
            }
            let mut tensor_type = Vec::new();
            int64_field(&mut tensor_type, 1, 1);
            bytes_field(&mut tensor_type, 2, &shape);
            let mut ty = Vec::new();
            bytes_field(&mut ty, 1, &tensor_type);
            let mut msg = Vec::new();
            bytes_field(&mut msg, 1, name.as_bytes());
            bytes_field(&mut msg, 2, &ty);
            msg
        }
        let row_bytes = [0_u8; 112 * 4];
        let row_init = tensor("row", 1, &[1, 1, 112], &row_bytes);
        let pads: Vec<u8> = [0_i64, 0, 0, 0, 2124, 0]
            .into_iter()
            .flat_map(i64::to_le_bytes)
            .collect();
        let pads_init = tensor("pads", 7, &[6], &pads);
        let mut node = Vec::new();
        bytes_field(&mut node, 1, b"row");
        bytes_field(&mut node, 1, b"pads");
        bytes_field(&mut node, 2, b"output");
        bytes_field(&mut node, 4, b"Pad");
        let mut graph = Vec::new();
        bytes_field(&mut graph, 1, &node);
        bytes_field(&mut graph, 5, &row_init);
        bytes_field(&mut graph, 5, &pads_init);
        bytes_field(&mut graph, 11, &value_info("images", &[1, 3, 320, 320]));
        bytes_field(&mut graph, 12, &value_info("output", &[1, 2125, 112]));
        let mut opset = Vec::new();
        int64_field(&mut opset, 2, 13);
        let mut model = Vec::new();
        int64_field(&mut model, 1, 7);
        bytes_field(&mut model, 7, &graph);
        bytes_field(&mut model, 8, &opset);
        model
    }

    #[cfg(feature = "detect-onnx")]
    #[test]
    fn detect_verify_model_dry_loads_and_prints_detect_snippet() {
        let dir = tempfile::tempdir().unwrap();
        let model_path = dir.path().join("nanodet.onnx");
        std::fs::write(&model_path, synthetic_nanodet_320_onnx()).unwrap();

        let help = Command::new(env!("CARGO_BIN_EXE_tethercam"))
            .args(["detect", "verify-model", "--help"])
            .output()
            .unwrap();
        assert!(help.status.success());
        assert!(
            String::from_utf8(help.stdout)
                .unwrap()
                .contains("detect verify-model")
        );
        assert_eq!(help.stderr, [] as [u8; 0]);

        let output = Command::new(env!("CARGO_BIN_EXE_tethercam"))
            .args(["detect", "verify-model"])
            .arg(&model_path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert_eq!(output.stderr, [] as [u8; 0]);
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            stdout.contains("Model format: nanodet_plus_320 (320x320)\n"),
            "{stdout}"
        );
        assert!(stdout.contains("SHA-256: "), "{stdout}");
        assert!(stdout.contains("ONNX dry-load: ok\n"), "{stdout}");
        assert!(
            stdout.contains("[detect]\nenabled = true\nmodel_format = \"nanodet_plus_320\"\n"),
            "{stdout}"
        );
        assert!(stdout.contains("model_path = "), "{stdout}");
        assert!(stdout.contains("model_sha256 = \""), "{stdout}");

        let wrong_fmt = Command::new(env!("CARGO_BIN_EXE_tethercam"))
            .args(["detect", "verify-model"])
            .arg(&model_path)
            .args(["--format", "yolox_nano_416"])
            .output()
            .unwrap();
        assert!(!wrong_fmt.status.success());
        assert_eq!(wrong_fmt.stderr, [] as [u8; 0]);
        let err_out = String::from_utf8(wrong_fmt.stdout).unwrap();
        assert!(err_out.starts_with("Error: "), "{err_out}");
        assert!(err_out.contains("--format"), "{err_out}");
    }

    #[cfg(not(feature = "detect-onnx"))]
    #[test]
    fn detect_verify_model_requires_detect_onnx_feature_on_default_build() {
        let help = Command::new(env!("CARGO_BIN_EXE_tethercam"))
            .args(["detect", "--help"])
            .output()
            .unwrap();
        assert!(help.status.success());
        assert!(
            String::from_utf8(help.stdout)
                .unwrap()
                .contains("detect verify-model")
        );
        assert_eq!(help.stderr, [] as [u8; 0]);

        let output = Command::new(env!("CARGO_BIN_EXE_tethercam"))
            .args(["detect", "verify-model", "/synthetic/model.onnx"])
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert_eq!(output.stderr, [] as [u8; 0]);
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.starts_with("Error: "), "{stdout}");
        assert!(stdout.contains("--features detect-onnx"), "{stdout}");
    }
}
