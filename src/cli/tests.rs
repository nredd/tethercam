//! Explicit output, config persistence and sanitized diagnostics.
//!
//! References:
//! - `docs/architecture.md`, CLI and supervisor contract

use crate::transport::sim::sony::{LiveViewMode, SonySimConfig, sony_camera};

#[test]
fn path_setup_write_and_runtime_construction_failures_are_typed() {
    let mut out = Vec::new();
    assert!(
        execute_with_path(
            Options::parse(["probe".into()]),
            &mut out,
            Err(config::Error::ConfigDirectory)
        )
        .is_err()
    );
    let dir = tempfile::tempdir().unwrap();
    let mut opts = options(Command::Setup, dir.path());
    opts.no_discovery = false;
    assert!(execute(Ok(opts), &mut out).is_err());
    let path = dir.path().join("config.toml");
    let mut full: &mut [u8] = &mut [];
    assert!(execute(Ok(options(Command::Setup, &path)), &mut full).is_err());
    let cfg = Config::load(&path).unwrap();
    assert!(
        dispatch_runtime(
            &options(Command::Probe, &path),
            &cfg,
            &mut out,
            Err(std::io::Error::other("synthetic reactor failure")),
            crate::transport::usb::bus::fakes::FakeBus::with_camera(0x0c34),
        )
        .is_err()
    );
}

fn test_cfg() -> Config {
    let mut cfg = Config::generate().unwrap();
    cfg.rtsp_address = "127.0.0.1".parse().unwrap();
    cfg.onvif_address = cfg.rtsp_address;
    cfg
}

fn ephemeral_probe_cfg() -> Config {
    let mut cfg = test_cfg();
    cfg.rtsp_port = 0;
    cfg.onvif_port = 0;
    cfg
}

type DoctorRunner<'a> = &'a mut dyn FnMut(Options, &mut Vec<u8>) -> Result<(), Error>;

fn execute_doctor_retrying_ports(
    base: &Config, path: &std::path::Path, options: Options, out: &mut Vec<u8>,
    run: DoctorRunner<'_>,
) -> Result<(), Error> {
    let write_ports = || {
        let mut cfg = base.clone();
        cfg.rtsp_port = crate::test_ports::unique_port();
        cfg.onvif_port = crate::test_ports::unique_port();
        let _ = std::fs::remove_file(path);
        cfg.create(path).unwrap();
    };
    for _ in 0..7 {
        out.clear();
        write_ports();
        match run(options.clone(), out) {
            Err(Error::Ports) => {}
            result => return result,
        }
    }
    out.clear();
    write_ports();
    run(options, out)
}

#[test]
fn doctor_port_retry_is_bounded_and_only_retries_port_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let base = test_cfg();
    let opts = options(Command::Doctor, &path);

    let mut attempts = 0;
    let mut out = Vec::new();
    let ok = execute_doctor_retrying_ports(&base, &path, opts.clone(), &mut out, &mut |_, _| {
        attempts += 1;
        if attempts == 1 {
            Err(Error::Ports)
        } else {
            Ok(())
        }
    });
    assert!(ok.is_ok());
    assert_eq!(attempts, 2);

    let mut attempts = 0;
    let exhausted =
        execute_doctor_retrying_ports(&base, &path, opts.clone(), &mut out, &mut |_, _| {
            attempts += 1;
            Err(Error::Ports)
        });
    assert!(matches!(exhausted, Err(Error::Ports)));
    assert_eq!(attempts, 8);

    let mut attempts = 0;
    let non_port = execute_doctor_retrying_ports(&base, &path, opts, &mut out, &mut |_, _| {
        attempts += 1;
        Err(Error::Simulator)
    });
    assert!(matches!(non_port, Err(Error::Simulator)));
    assert_eq!(attempts, 1);
}

struct FailFinalDiagnostic;
impl Write for FailFinalDiagnostic {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if bytes.starts_with(b"Clock,") {
            Err(std::io::Error::other("synthetic pipe failure"))
        } else {
            Ok(bytes.len())
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn injected_shutdown_drives_normal_commands_and_all_diagnostic_failures() {
    let mut cfg = ephemeral_probe_cfg();
    let mut out = Vec::new();
    let mut opts = options(Command::Probe, std::path::Path::new("synthetic.toml"));
    assert!(
        super::command(
            SonySource::new(Factory::new(Vec::new())),
            &cfg,
            &opts,
            &mut out,
            Err(std::io::Error::other("synthetic signal registration"))
        )
        .await
        .is_err()
    );
    super::command_until(
        SonySource::new(Factory::new(vec![camera()])),
        &cfg,
        &opts,
        &mut out,
        Box::pin(std::future::ready(())),
    )
    .await
    .unwrap();
    opts.command = Command::Doctor;
    super::command_until(
        SonySource::new(Factory::new(vec![camera()])),
        &cfg,
        &opts,
        &mut out,
        Box::pin(std::future::ready(())),
    )
    .await
    .unwrap();
    assert!(
        super::command_until(
            SonySource::new(Factory::new(Vec::new())),
            &cfg,
            &opts,
            &mut out,
            Box::pin(std::future::ready(()))
        )
        .await
        .is_err()
    );
    assert!(
        super::command_until(
            SonySource::new(Factory::new(vec![camera()])),
            &cfg,
            &opts,
            &mut FailFinalDiagnostic,
            Box::pin(std::future::ready(()))
        )
        .await
        .is_err()
    );
    FailFinalDiagnostic.flush().unwrap();
    let occupied = std::net::TcpListener::bind((cfg.rtsp_address, 0)).unwrap();
    cfg.rtsp_port = occupied.local_addr().unwrap().port();
    assert!(
        super::command_until(
            SonySource::new(Factory::new(Vec::new())),
            &cfg,
            &opts,
            &mut out,
            Box::pin(std::future::ready(()))
        )
        .await
        .is_err()
    );
    drop(occupied);
    let absent_dev = tempfile::tempdir().unwrap();
    let mut vaapi_cfg = ephemeral_probe_cfg();
    vaapi_cfg.streams.encoder = config::VideoEncoder::Vaapi;
    let err = super::command_with(
        SonySource::new(Factory::new(Vec::new())),
        &vaapi_cfg,
        &opts,
        &mut out,
        Box::pin(std::future::ready(())),
        if_addrs::get_if_addrs,
        diagnostics::VaapiHostEnv {
            dev_root: &absent_dev.path().join("dev"),
            fs_root: absent_dev.path(),
            systemd_root: absent_dev.path(),
            systemd_vendor_root: absent_dev.path(),
            build_enabled: diagnostics::VAAPI_BUILD_ENABLED,
            allow_regular_files: false,
        },
    )
    .await
    .unwrap_err();
    assert!(matches!(err, Error::VaapiUnavailable), "{err:?}");
}

#[tokio::test]
async fn injected_run_shutdown_startup_failure_and_discovery_diagnostics() {
    let mut cfg = test_cfg();
    let mut out = Vec::new();
    let mut opts = options(Command::Run, std::path::Path::new("synthetic.toml"));
    let occupied = std::net::TcpListener::bind((cfg.rtsp_address, 0)).unwrap();
    cfg.rtsp_port = occupied.local_addr().unwrap().port();
    assert!(
        super::command_until(
            SonySource::new(Factory::new(Vec::new())),
            &cfg,
            &opts,
            &mut out,
            Box::pin(std::future::ready(()))
        )
        .await
        .is_err()
    );
    drop(occupied);
    crate::supervisor::with_ephemeral_listeners(
        crate::supervisor::ephemeral_ports().0,
        super::command_until(
            SonySource::new(Factory::new(vec![camera()])),
            &cfg,
            &opts,
            &mut out,
            Box::pin(std::future::ready(())),
        ),
    )
    .await
    .unwrap();
    assert!(
        crate::supervisor::with_ephemeral_listeners(
            crate::supervisor::ephemeral_ports().0,
            super::command_until(
                SonySource::new(Factory::new(vec![sony_camera(SonySimConfig::default())])),
                &cfg,
                &opts,
                &mut out,
                Box::pin(std::future::pending()),
            ),
        )
        .await
        .is_err()
    );
    opts.no_discovery = false;
    // A host whose interfaces cannot be listed fails the run before any listener is served.
    assert!(
        crate::supervisor::with_ephemeral_listeners(
            crate::supervisor::ephemeral_ports().0,
            super::command_with(
                SonySource::new(Factory::new(Vec::new())),
                &cfg,
                &opts,
                &mut out,
                Box::pin(std::future::ready(())),
                || Err(std::io::Error::other("synthetic interface enumeration")),
                diagnostics::VaapiHostEnv::prod(),
            ),
        )
        .await
        .is_err()
    );
    // An interface that is absent is waited for, not a startup failure.
    cfg.interface = Some("synthetic-absent-interface".into());
    crate::supervisor::with_ephemeral_listeners(
        crate::supervisor::ephemeral_ports().0,
        super::command_until(
            SonySource::new(Factory::new(Vec::new())),
            &cfg,
            &opts,
            &mut out,
            Box::pin(std::future::ready(())),
        ),
    )
    .await
    .unwrap();
    assert!(
        diagnostics::probe(
            Factory::new(vec![sony_camera(SonySimConfig {
                live_view: LiveViewMode::Unsupported,
                ..SonySimConfig::default()
            })]),
            &mut out
        )
        .await
        .is_err()
    );
}

use super::*;
use crate::supervisor::OpenError;
use crate::supervisor::testing::{Factory, camera, jpeg};
use std::mem::discriminant as kind;

fn options(command: Command, path: &std::path::Path) -> Options {
    Options {
        command,
        config: Some(path.to_owned()),
        simulate: None,
        backend: None,
        no_discovery: true,
        report: false,
    }
}

#[test]
fn version_help_argument_and_output_failures() {
    let mut out = Vec::new();
    execute(Options::parse([]), &mut out).unwrap();
    assert_eq!(out, BANNER.as_bytes());
    out.clear();
    execute(Options::parse(["--help".into()]), &mut out).unwrap();
    assert_eq!(out, HELP.as_bytes());
    for line in [
        "tethercam setup [--config PATH]\n",
        "tethercam probe|doctor [--config PATH] [--simulate JPEG [--backend usb|icc|v4l2]]\n",
        "tethercam run [--config PATH] [--simulate JPEG [--backend usb|icc|v4l2]] [--no-discovery]\n",
        "tethercam status [--config PATH]\n",
    ] {
        assert!(HELP.contains(line));
    }
    assert_eq!(finish(Ok(()), &mut out), ExitCode::SUCCESS);
    assert_eq!(
        finish(Err(ParseError::Invalid.into()), &mut out),
        ExitCode::FAILURE
    );
    let mut full: &mut [u8] = &mut [];
    assert!(execute(Options::parse([]), &mut full).is_err());
    assert!(execute(Options::parse(["--help".into()]), &mut full).is_err());
    assert_eq!(
        finish(Err(Error::Probe(FirstFrameCause::Timeout)), &mut full),
        ExitCode::FAILURE
    );
    assert!(execute(Err(ParseError::MissingPath), &mut out).is_err());
}

#[test]
fn setup_persists_identity_and_explicitly_presents_generated_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let mut options = options(Command::Setup, &path);
    options.no_discovery = false;
    let mut out = Vec::new();
    execute(Ok(options.clone()), &mut out).unwrap();
    let cfg = Config::load(&path).unwrap();
    let text = String::from_utf8(out.clone()).unwrap();
    assert!(text.contains(cfg.credentials.username.expose()));
    assert!(text.contains(cfg.credentials.password.expose()));
    out.clear();
    execute(Ok(options), &mut out).unwrap();
    assert_eq!(out, text.as_bytes());
    assert_eq!(
        Config::load(&path).unwrap().endpoint_uuid,
        cfg.endpoint_uuid
    );
    assert!(
        execute(
            Ok(super::tests::options(
                Command::Probe,
                &dir.path().join("missing")
            )),
            &mut out
        )
        .is_err()
    );
    std::fs::write(&path, "password = 'synthetic-do-not-leak'").unwrap();
    let error = execute(Ok(super::tests::options(Command::Probe, &path)), &mut out).unwrap_err();
    assert!(!error.to_string().contains("synthetic-do-not-leak"));
    let explicit = dir.path().join("ipv6.toml");
    let mut cfg = Config::generate().unwrap();
    cfg.onvif_address = "::1".parse().unwrap();
    cfg.create(&explicit).unwrap();
    out.clear();
    execute(
        Ok(super::tests::options(Command::Setup, &explicit)),
        &mut out,
    )
    .unwrap();
    assert!(
        String::from_utf8(out)
            .unwrap()
            .contains("http://[::1]:8080/onvif/device_service")
    );
}

#[test]
fn setup_canonicalizes_ipv4_mapped_onvif_addresses() {
    let dir = tempfile::tempdir().unwrap();
    for (file_name, raw_addr, expected_url) in [
        (
            "mapped-unspecified.toml",
            "::ffff:0.0.0.0",
            "ONVIF: http://<host>:8080/onvif/device_service",
        ),
        (
            "mapped-explicit.toml",
            "::ffff:192.0.2.10",
            "ONVIF: http://192.0.2.10:8080/onvif/device_service",
        ),
    ] {
        let path = dir.path().join(file_name);
        let mut cfg = Config::generate().unwrap();
        cfg.onvif_address = raw_addr.parse().unwrap();
        cfg.onvif_port = 8080;
        cfg.create(&path).unwrap();

        let mut out = Vec::new();
        let opts = Options::parse(["setup".into(), "--config".into(), path.into_os_string()]);
        execute(opts, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(expected_url), "{text}");
        assert!(!text.contains("[::ffff:"), "{text}");
    }
}

#[test]
fn simulator_cli_probe_and_doctor_use_real_driver_transactions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let cfg = test_cfg();
    cfg.create(&path).unwrap();
    let jpeg_path = dir.path().join("synthetic.jpg");
    std::fs::write(&jpeg_path, jpeg(32, 32)).unwrap();
    let mut options = options(Command::Probe, &path);
    options.simulate = Some(jpeg_path.clone());
    let mut out = Vec::new();
    execute(Ok(options.clone()), &mut out).unwrap();
    let text = String::from_utf8(out.clone()).unwrap();
    assert!(text.contains("PC Remote"));
    assert!(text.contains("Battery/power"));
    assert!(!text.contains(cfg.credentials.password.expose()));
    options.command = Command::Doctor;
    execute_doctor_retrying_ports(&cfg, &path, options.clone(), &mut out, &mut |opts, out| {
        execute(Ok(opts), out)
    })
    .unwrap();
    std::fs::write(&jpeg_path, b"not a jpeg").unwrap();
    assert_eq!(
        kind(
            &execute_doctor_retrying_ports(
                &cfg,
                &path,
                options.clone(),
                &mut out,
                &mut |opts, out| { execute(Ok(opts), out) }
            )
            .unwrap_err()
        ),
        kind(&Error::Simulator)
    );
    std::fs::remove_file(jpeg_path).unwrap();
    assert_eq!(
        kind(
            &execute_doctor_retrying_ports(
                &cfg,
                &path,
                options.clone(),
                &mut out,
                &mut |opts, out| { execute(Ok(opts), out) }
            )
            .unwrap_err()
        ),
        kind(&Error::Io(std::io::Error::other("synthetic")))
    );
    let mut non_regular = options.clone();
    non_regular.simulate = Some(dir.path().to_owned());
    assert_eq!(
        kind(
            &execute_doctor_retrying_ports(&cfg, &path, non_regular, &mut out, &mut |opts, out| {
                execute(Ok(opts), out)
            })
            .unwrap_err()
        ),
        kind(&Error::Simulator)
    );
    let oversize_path = dir.path().join("oversize.jpg");
    let oversize_file = std::fs::File::create(&oversize_path).unwrap();
    oversize_file
        .set_len(crate::transport::v4l2::V4L2_MAX_FRAME_BYTES as u64 + 1)
        .unwrap();
    let mut too_large = options;
    too_large.simulate = Some(oversize_path);
    assert_eq!(
        kind(
            &execute_doctor_retrying_ports(&cfg, &path, too_large, &mut out, &mut |opts, out| {
                execute(Ok(opts), out)
            })
            .unwrap_err()
        ),
        kind(&Error::Simulator)
    );
}

#[test]
fn service_dispatch_is_explicit_and_never_loads_runtime_config() {
    let temp = tempfile::tempdir().unwrap();
    let opts = || Options::parse(["service", "status", "--user"].map(std::ffi::OsString::from));
    let mut out = Vec::new();
    let mut factory = |user: bool, instance: Option<&str>| {
        assert!(user);
        assert_eq!(instance, None);
        Ok(crate::service::Manager::test_status(
            temp.path().into(),
            false,
        ))
    };
    super::execute_with_service(
        opts(),
        &mut out,
        Err(config::Error::ConfigDirectory),
        &mut factory,
    )
    .unwrap();
    assert_eq!(out, b"Service: absent\n");

    let inst_opts = Options::parse(
        ["service", "status", "--user", "--instance", "cam-1"].map(std::ffi::OsString::from),
    );
    let mut inst_out = Vec::new();
    super::execute_with_service(
        inst_opts,
        &mut inst_out,
        Err(config::Error::ConfigDirectory),
        &mut |user, instance| {
            assert!(user);
            assert_eq!(instance, Some("cam-1"));
            Ok(crate::service::Manager::test_status(
                temp.path().into(),
                false,
            ))
        },
    )
    .unwrap();
    assert_eq!(inst_out, b"Service: absent\n");

    assert!(
        super::execute_with_service(
            opts(),
            &mut out,
            Err(config::Error::ConfigDirectory),
            &mut |_, _| Ok(crate::service::Manager::test_status(
                temp.path().into(),
                true
            ))
        )
        .is_err()
    );
    let mut full: &mut [u8] = &mut [];
    assert!(
        super::execute_with_service(
            opts(),
            &mut full,
            Err(config::Error::ConfigDirectory),
            &mut factory
        )
        .is_err()
    );
    let err = super::execute_with_service(
        opts(),
        &mut out,
        Err(config::Error::ConfigDirectory),
        &mut |_, _| Err(crate::service::Error::Manager),
    )
    .unwrap_err();
    assert_eq!(
        kind(&err),
        kind(&Error::Service(crate::service::Error::Manager))
    );
}

#[tokio::test]
async fn command_dispatch_and_sanitized_probe_failures() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unused.toml");
    let cfg = Config::generate().unwrap();
    let mut out = Vec::new();
    for command in [
        Command::Setup,
        Command::Version,
        Command::Help,
        Command::Status,
        Command::Service {
            action: crate::service::Action::Status,
            user: true,
            instance: Some("cam-1".into()),
        },
        Command::Detect {
            action: DetectAction::VerifyModel {
                path: "model.onnx".into(),
                format: config::DetectModelFormat::NanoDetPlus320,
            },
        },
    ] {
        super::command(
            SonySource::new(Factory::new(Vec::new())),
            &cfg,
            &options(command, &path),
            &mut out,
            diagnostics::Signals::install(),
        )
        .await
        .unwrap();
    }
    assert_eq!(
        kind(
            &diagnostics::probe(Factory::new(Vec::new()), &mut out)
                .await
                .unwrap_err()
        ),
        kind(&Error::NoCamera)
    );
    for failure in [
        OpenError::Permission,
        OpenError::Mode,
        OpenError::Busy,
        OpenError::Disconnected,
        OpenError::Discovery,
        OpenError::Worker,
        OpenError::Ambiguous,
    ] {
        let mut factory = Factory::new(Vec::new());
        factory.steps.push_back(Err(failure));
        let error = diagnostics::probe(factory, &mut out).await.unwrap_err();
        assert_eq!(error.to_string(), failure.to_string());
    }
    assert_eq!(
        kind(
            &diagnostics::probe(
                Factory::new(vec![crate::transport::sim::SimCamera::new()]),
                &mut out
            )
            .await
            .unwrap_err()
        ),
        kind(&Error::Probe(FirstFrameCause::Timeout))
    );
    let mut full: &mut [u8] = &mut [];
    assert_eq!(
        kind(
            &diagnostics::probe(Factory::new(vec![camera()]), &mut full)
                .await
                .unwrap_err()
        ),
        kind(&Error::Io(std::io::Error::other("synthetic")))
    );
    let simulator = simulator::Simulator::new(jpeg(32, 32)).unwrap();
    crate::supervisor::CameraFactory::pause(&simulator, std::time::Duration::from_millis(1)).await;
}

#[cfg(feature = "macos-icc")]
#[test]
fn settled_icc_report_writes_original_error_and_flush_failure() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("icc.toml");
    let mut cfg = test_cfg();
    cfg.camera_backend = config::CameraBackend::Icc;
    cfg.create(&path).unwrap();
    let mut opts = options(Command::Doctor, &path);
    opts.report = true;
    let mut out = Vec::new();
    let result = super::execute_using(
        Ok(opts),
        &mut out,
        Ok(path),
        &mut crate::service::Manager::new_instance,
        &|_, _, _, out| {
            writeln!(out, "Error: no_camera")
                .and(Err(std::io::Error::other("synthetic flush")))
                .map_err(Error::Io)
        },
        &super::dispatch_nusb,
        &super::v4l2::dispatch_native,
    );
    assert!(matches!(result, Err(Error::Report("io"))));
    assert!(out.ends_with(b"backend: icc\nError: no_camera\nError: io\n"));
    let mut full: &mut [u8] = &mut [];
    assert!(matches!(
        super::finish_report(&mut full, &Err(Error::NoCamera)),
        Err(Error::Report("io"))
    ));
    let mut invalid = options(Command::Setup, std::path::Path::new("synthetic.toml"));
    invalid.report = true;
    assert!(matches!(
        super::execute_using(
            Ok(invalid),
            &mut out,
            config::default_path(),
            &mut crate::service::Manager::new_instance,
            &super::icc::launch,
            &super::dispatch_nusb,
            &super::v4l2::dispatch_native,
        ),
        Err(Error::Arguments(_))
    ));
}

#[test]
fn finish_does_not_duplicate_a_report_failure() {
    let dir = tempfile::tempdir().unwrap();
    let opts = options(Command::Doctor, &dir.path().join("missing.toml"));
    let mut out = Vec::new();
    let mut report = opts;
    report.report = true;
    let failed = super::execute_using(
        Ok(report),
        &mut out,
        config::default_path(),
        &mut crate::service::Manager::new_instance,
        &super::icc::launch,
        &super::dispatch_nusb,
        &super::v4l2::dispatch_native,
    );
    assert!(matches!(failed, Err(Error::Report("configuration"))));
    let path = dir.path().join("config.toml");
    test_cfg().create(&path).unwrap();
    let mut opts = options(Command::Doctor, &path);
    opts.report = true;
    let header_len = String::from_utf8_lossy(&out).find("Error:").unwrap();
    let mut header = vec![0; header_len];
    for mut sink in [&mut [][..], header.as_mut_slice()] {
        let result = super::execute_using(
            Ok(opts.clone()),
            &mut sink,
            config::default_path(),
            &mut crate::service::Manager::new_instance,
            &super::icc::launch,
            &super::dispatch_nusb,
            &super::v4l2::dispatch_native,
        );
        assert!(matches!(result, Err(Error::Report("io"))));
    }
    assert!(out.ends_with(b"Error: configuration\n"));
    out.clear();
    assert_eq!(
        finish(Err(Error::Report("configuration")), &mut out),
        ExitCode::FAILURE
    );
    assert_eq!(out, [] as [u8; 0]);
}

#[tokio::test]
async fn report_camera_failure_and_output_paths_are_bounded() {
    let cfg = ephemeral_probe_cfg();
    let mut out = Vec::new();
    let mut opts = options(Command::Doctor, std::path::Path::new("synthetic.toml"));
    opts.report = true;
    let private_camera = sony_camera(SonySimConfig {
        model: "synthetic-private-model".into(),
        live_view_jpeg: jpeg(32, 32),
        ..SonySimConfig::default()
    });
    super::command_until(
        SonySource::new(Factory::new(vec![private_camera])),
        &cfg,
        &opts,
        &mut out,
        Box::pin(std::future::ready(())),
    )
    .await
    .unwrap();
    assert!(!String::from_utf8_lossy(&out).contains("synthetic-private-model"));
    out.clear();
    diagnostics::doctor_report(Factory::new(vec![camera()]), &cfg.streams, &mut out)
        .await
        .unwrap();
    for length in 0..out.len() {
        let mut sink = vec![0; length];
        let mut writer = sink.as_mut_slice();
        assert!(
            diagnostics::doctor_report(Factory::new(vec![camera()]), &cfg.streams, &mut writer)
                .await
                .is_err()
        );
    }
    let bad = sony_camera(SonySimConfig {
        advertise_sdio: false,
        ..SonySimConfig::default()
    });
    assert!(
        diagnostics::doctor_report(Factory::new(vec![bad]), &cfg.streams, &mut out)
            .await
            .is_err()
    );
    out.clear();
    let invalid = sony_camera(SonySimConfig::default());
    assert!(
        diagnostics::doctor_report(Factory::new(vec![invalid]), &cfg.streams, &mut out)
            .await
            .is_err()
    );
    let malformed = String::from_utf8(std::mem::take(&mut out)).unwrap();
    assert!(malformed.contains("protocol: V"), "{malformed}");
    assert!(malformed.contains("power:"), "{malformed}");
    assert!(!malformed.contains("frame:"), "{malformed}");
    let odd = sony_camera(SonySimConfig {
        live_view_jpeg: jpeg(33, 33),
        ..SonySimConfig::default()
    });
    assert!(
        diagnostics::doctor_report(Factory::new(vec![odd]), &cfg.streams, &mut out)
            .await
            .is_err()
    );
    let partial = String::from_utf8(std::mem::take(&mut out)).unwrap();
    assert!(partial.contains("frame: 33 x 33\n"), "{partial}");
    assert!(partial.contains("capability_live_view: true"), "{partial}");
    assert!(
        diagnostics::doctor_report(Factory::new(Vec::new()), &cfg.streams, &mut out)
            .await
            .is_err()
    );
}

#[test]
fn report_power_is_coarse_and_never_displays_the_indicator() {
    use crate::sony::{Battery, PowerSource};
    assert_eq!(diagnostics::report_power(None), "unknown");
    let mut out = Vec::new();
    diagnostics::report_battery(&mut out, None).unwrap();
    assert_eq!(out, b"battery_percent: unknown\npower: unknown\n");
    let mut full: &mut [u8] = &mut [];
    assert!(diagnostics::report_battery(&mut full, None).is_err());
    for (source, expected) in [
        (PowerSource::Battery, "battery"),
        (PowerSource::Usb, "usb"),
        (PowerSource::NoBattery, "no_battery"),
        (PowerSource::Unknown, "unknown"),
    ] {
        assert_eq!(
            diagnostics::report_power(Some(Battery {
                percent: None,
                indicator: Some(255),
                source
            })),
            expected
        );
    }
}

#[test]
fn report_error_categories_do_not_interpolate_sources() {
    for (cause, expected) in [
        (FirstFrameCause::NotRemote, "not_remote"),
        (FirstFrameCause::Refused, "handshake_refused"),
        (
            FirstFrameCause::LiveViewUnavailable,
            "live_view_unavailable",
        ),
        (FirstFrameCause::NotReady, "live_view_not_ready"),
        (FirstFrameCause::NoFrame, "no_frame"),
        (FirstFrameCause::Timeout, "camera_timeout"),
        (FirstFrameCause::Disconnected, "camera_disconnected"),
        (FirstFrameCause::Transport, "transport"),
        (FirstFrameCause::Busy, "camera_busy"),
        (FirstFrameCause::Permission, "camera_permission"),
        (FirstFrameCause::Rejected, "camera_rejected"),
        (FirstFrameCause::Protocol, "protocol"),
        (FirstFrameCause::Decode, "frame_decode"),
        (FirstFrameCause::Encoder, "encoder"),
        (FirstFrameCause::CloseFailed, "camera_close"),
        (FirstFrameCause::Framing, "framing"),
        (FirstFrameCause::Unclassified, "camera_unclassified"),
    ] {
        assert_eq!(super::report_error(&Error::FirstFrame(cause)), expected);
    }
    #[cfg(feature = "macos-icc")]
    for (cause, expected) in [
        (FirstFrameCause::NativeDeadline, "camera_timeout"),
        (
            FirstFrameCause::Native(crate::transport::icc::IccError::NativeFailure),
            "backend",
        ),
        (FirstFrameCause::Quarantined, "backend"),
        (FirstFrameCause::CleanupFailed, "camera_close"),
    ] {
        assert_eq!(super::report_error(&Error::FirstFrame(cause)), expected);
    }
    for (error, category) in [
        (Error::Clock, "clock"),
        (Error::Ports, "ports"),
        (Error::NoCamera, "no_camera"),
        (Error::Open(OpenError::Busy), "camera_open"),
        (Error::FirstFrame(FirstFrameCause::Decode), "frame_decode"),
        (Error::IccUnavailable, "backend"),
        (Error::IccFailed, "backend"),
        (Error::Quarantined, "backend"),
        (Error::V4l2UnsupportedOnPlatform, "backend"),
        (Error::MultiCameraUnsupported, "configuration"),
        (Error::VaapiUnavailable, "encoder"),
        (
            Error::Runtime(crate::supervisor::RunError::Pipeline(
                crate::supervisor::PipelineError::Encode(crate::media::EncodeError::Backend(
                    "SECRET-ENC".into(),
                )),
            )),
            "encoder",
        ),
        (
            Error::Runtime(crate::supervisor::RunError::DetectionUnavailable),
            "detect",
        ),
        (
            Error::Runtime(crate::supervisor::RunError::DetectionModel),
            "detect",
        ),
        (
            Error::Runtime(crate::supervisor::RunError::MqttTlsUnavailable),
            "mqtt_tls",
        ),
        (
            Error::Runtime(crate::supervisor::RunError::MqttTls),
            "mqtt_tls",
        ),
        (Error::Runtime(crate::supervisor::RunError::Worker), "other"),
        (Error::Io(std::io::Error::other("synthetic-private")), "io"),
        (Error::OnnxUnavailable, "other"),
        (Error::Simulator, "other"),
        (Error::Status(StatusError::Connect), "other"),
    ] {
        assert_eq!(super::report_error(&error), category);
    }
    assert!(
        Error::Status(StatusError::Connect)
            .to_string()
            .starts_with("status query failed: ")
    );
    assert!(
        Error::OnnxUnavailable
            .to_string()
            .contains("--features detect-onnx")
    );
}

#[test]
fn format_config_error_reports_safe_categories_without_leaking_values() {
    for (cfg_err, expected, forbidden) in [
        (
            config::Error::Validation {
                key: "rtsp_port",
                value: "SECRET-RAW-VALUE".into(),
            },
            "configuration rejected: invalid value for `rtsp_port`",
            "SECRET-RAW-VALUE",
        ),
        (
            config::Error::Permissions,
            "configuration rejected: file permissions must be owner-only (0600)",
            "",
        ),
        (
            config::Error::ConfigDirectory,
            "configuration rejected: configuration directory could not be prepared",
            "",
        ),
        (
            config::Error::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "SECRET-MISSING-PATH",
            )),
            "configuration file not found; run `tethercam setup` or check `--config`",
            "SECRET-MISSING-PATH",
        ),
        (
            config::Error::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "SECRET-DENIED-PATH",
            )),
            "configuration file cannot be opened: permission denied",
            "SECRET-DENIED-PATH",
        ),
        (
            config::Error::Io(std::io::Error::other("SECRET-IO-PATH")),
            "configuration rejected: I/O error reading configuration file",
            "SECRET-IO-PATH",
        ),
        (
            config::Error::Parse("SECRET-TOML-SPAN".into()),
            "configuration rejected: invalid TOML syntax or unknown/missing field",
            "SECRET-TOML-SPAN",
        ),
        (
            config::Error::Random,
            "configuration rejected: system random source unavailable",
            "",
        ),
        (
            config::Error::Serialize,
            "configuration rejected: failed to serialize configuration",
            "",
        ),
    ] {
        let error = Error::Config(cfg_err);
        let text = error.to_string();
        assert_eq!(text, expected);
        if !forbidden.is_empty() {
            assert!(!text.contains(forbidden), "{text}");
        }
        assert_eq!(super::report_error(&error), "configuration");
    }
}

#[test]
fn status_command_dispatches_through_execute_and_finish() {
    use std::net::{IpAddr, Ipv4Addr, TcpListener};

    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("status.toml");
    let mut cfg = test_cfg();
    let server = status::start_status_server(
        cfg.credentials.username.expose(),
        cfg.credentials.password.expose(),
        r#"{"state":"ready","battery_percent":84}"#,
    );
    cfg.onvif_address = IpAddr::V4(Ipv4Addr::LOCALHOST);
    cfg.onvif_port = server.local_addr().port();
    cfg.create(&cfg_path).unwrap();

    let mut out = Vec::new();
    execute(
        Options::parse([
            "status".into(),
            "--config".into(),
            cfg_path.as_os_str().to_os_string(),
        ]),
        &mut out,
    )
    .unwrap();
    let text = String::from_utf8(out).unwrap();
    assert_eq!(text, "{\"state\":\"ready\",\"battery_percent\":84}\n");
    assert!(!text.contains(cfg.credentials.password.expose()));
    drop(server);

    // Missing config reports the dedicated not-found message without leaking the path.
    let missing_path = dir.path().join("SECRET-MISSING-STATUS.toml");
    let missing_opts = options(Command::Status, &missing_path);
    let missing_err = execute(Ok(missing_opts), &mut Vec::new()).unwrap_err();
    assert_eq!(
        missing_err.to_string(),
        "configuration file not found; run `tethercam setup` or check `--config`"
    );
    assert!(!missing_err.to_string().contains("SECRET-MISSING-STATUS"));

    // Unreachable listener prints sanitized `status query failed:` diagnostic and exits FAILURE.
    let unused = TcpListener::bind("127.0.0.1:0").unwrap();
    let dead_port = unused.local_addr().unwrap().port();
    drop(unused);
    let dead_path = dir.path().join("dead_status.toml");
    let mut dead_cfg = test_cfg();
    dead_cfg.onvif_address = IpAddr::V4(Ipv4Addr::LOCALHOST);
    dead_cfg.onvif_port = dead_port;
    dead_cfg.create(&dead_path).unwrap();
    let mut err_out = Vec::new();
    let result = execute(Ok(options(Command::Status, &dead_path)), &mut Vec::new());
    let code = finish(result, &mut err_out);
    assert_eq!(code, ExitCode::FAILURE);
    assert_eq!(
        String::from_utf8(err_out).unwrap(),
        "Error: status query failed: could not connect to ONVIF status listener; check that the service is running\n"
    );
}

fn assert_runtime_error_cases(
    cases: impl IntoIterator<Item = (crate::supervisor::RunError, &'static str)>,
) {
    for (run_err, expected) in cases {
        let text = Error::Runtime(run_err).to_string();
        assert!(text.starts_with("runtime failed: "), "{text}");
        assert_eq!(text, expected);
        assert!(!text.contains("SECRET-"), "{text}");
    }
}

#[test]
fn format_runtime_error_covers_core_variants_without_leaking_sources() {
    use crate::supervisor::{PipelineError, RunError, SupervisorError};

    assert_runtime_error_cases([
        (
            RunError::Config(config::Error::Permissions),
            "runtime failed: invalid configuration; check syntax, values and owner-only permissions",
        ),
        (
            RunError::Supervisor(SupervisorError::FrameInterval),
            "runtime failed: invalid supervisor timing; check `streams.frame_rate`",
        ),
        (
            RunError::Pipeline(PipelineError::Worker),
            "runtime failed: media pipeline or encoder failed; check `streams` settings and encoder availability",
        ),
        (
            RunError::Rtsp(crate::rtsp::ServerError::Bind(std::io::Error::other(
                "SECRET-RTSP",
            ))),
            "runtime failed: RTSP listener unavailable; check `rtsp_address`, `rtsp_port` and permissions",
        ),
        (
            RunError::Http(crate::onvif::http::ServerError::Bind(
                std::io::Error::other("SECRET-HTTP"),
            )),
            "runtime failed: ONVIF listener unavailable; check `onvif_address`, `onvif_port` and permissions",
        ),
        (
            RunError::Model(crate::onvif::model::ModelError::ProfileCount),
            "runtime failed: invalid advertised ONVIF device model; check `device_name` and `streams` settings",
        ),
        (
            RunError::Auth(crate::rtsp::digest::DigestError::InvalidCredentials(
                "SECRET-DIGEST",
            )),
            "runtime failed: RTSP authentication initialization failed; check configured credentials",
        ),
        (
            RunError::OnvifAuth(crate::onvif::auth::AuthError::Invalid),
            "runtime failed: ONVIF credentials rejected; check `[credentials]`",
        ),
        (
            RunError::OnvifSetup(crate::onvif::service::SetupError::Auth(
                crate::onvif::auth::AuthError::Entropy,
            )),
            "runtime failed: ONVIF authentication initialization failed; check system entropy and retry",
        ),
        (
            RunError::CameraStopped,
            "runtime failed: camera actor stopped before startup; check camera connection and logs",
        ),
    ]);
}

#[test]
fn format_runtime_error_covers_worker_detection_and_mqtt_variants() {
    use crate::supervisor::RunError;

    assert_runtime_error_cases([
        (
            RunError::Worker,
            "runtime failed: background runtime worker failed; check logs and restart",
        ),
        (
            RunError::Discovery,
            "runtime failed: WS-Discovery unavailable; check network interfaces or pass `--no-discovery`",
        ),
        (
            RunError::Output(std::io::Error::other("SECRET-OUTPUT")),
            "runtime failed: cannot write operator output",
        ),
        (
            RunError::DetectionUnavailable,
            "runtime failed: object detection requires building with `--features detect-onnx`",
        ),
        (
            RunError::DetectionModel,
            "runtime failed: failed to load object detection model; verify `detect.model_path`, `detect.model_sha256` and `detect.model_format`",
        ),
        (
            RunError::Mqtt(crate::detect::MqttError::InvalidConfig("SECRET-MQTT")),
            "runtime failed: invalid MQTT configuration; check `[mqtt]` settings",
        ),
        (
            RunError::MqttTlsUnavailable,
            "runtime failed: MQTT TLS requires building with `--features mqtt-tls`",
        ),
        (
            RunError::MqttTls,
            "runtime failed: failed to initialize MQTT TLS; check `mqtt.ca_cert_path`, `mqtt.server_name` and broker settings",
        ),
        (
            RunError::Lifecycle(crate::detect::LifecycleError::ZeroMinHits),
            "runtime failed: invalid detection lifecycle configuration; check `[detect]` thresholds and timers",
        ),
    ]);
}

#[tokio::test]
async fn single_camera_doctor_runs_detect_and_mqtt_tls_preflights() {
    use crate::supervisor::RunError;

    let temp = tempfile::tempdir().unwrap();
    let mut cfg = ephemeral_probe_cfg();
    cfg.detect.enabled = true;
    cfg.detect.model_path = Some(temp.path().join("secret-missing.onnx"));
    cfg.detect.model_sha256 = Some("0".repeat(64));

    let opts = options(Command::Doctor, std::path::Path::new("synthetic.toml"));
    let mut out = Vec::new();
    let err = super::command_until(
        SonySource::new(Factory::new(Vec::new())),
        &cfg,
        &opts,
        &mut out,
        Box::pin(std::future::ready(())),
    )
    .await
    .unwrap_err();
    #[cfg(feature = "detect-onnx")]
    assert!(matches!(err, Error::Runtime(RunError::DetectionModel)));
    #[cfg(not(feature = "detect-onnx"))]
    assert!(matches!(
        err,
        Error::Runtime(RunError::DetectionUnavailable)
    ));
    let text = String::from_utf8(out).unwrap();
    assert!(!text.contains("secret-missing"), "{text}");

    #[cfg(all(feature = "detect-onnx", feature = "mqtt-tls"))]
    {
        let (bytes, sha) = crate::detect::onnx::synthetic_nanodet_model();
        let model_path = temp.path().join("nanodet.onnx");
        std::fs::write(&model_path, &bytes).unwrap();
        cfg.detect.model_path = Some(model_path);
        cfg.detect.model_sha256 = Some(sha);
        cfg.mqtt.enabled = true;
        cfg.mqtt.tls = true;
        cfg.mqtt.broker_host = "192.0.2.20".into();
        cfg.mqtt.broker_port = 8883;
        cfg.mqtt.ca_cert_path = None;

        let mut ok_out = Vec::new();
        super::command_until(
            SonySource::new(Factory::new(vec![camera()])),
            &cfg,
            &opts,
            &mut ok_out,
            Box::pin(std::future::ready(())),
        )
        .await
        .unwrap();
        let ok_text = String::from_utf8(ok_out).unwrap();
        assert!(
            ok_text.contains("Detection check: ONNX model verified and loaded."),
            "{ok_text}"
        );
        assert!(
            ok_text.contains("MQTT TLS check: TLS configuration and trust store ready."),
            "{ok_text}"
        );

        let mut rep_opts = opts;
        rep_opts.report = true;
        let mut rep_out = Vec::new();
        super::command_until(
            SonySource::new(Factory::new(vec![camera()])),
            &cfg,
            &rep_opts,
            &mut rep_out,
            Box::pin(std::future::ready(())),
        )
        .await
        .unwrap();
        let rep_text = String::from_utf8(rep_out).unwrap();
        assert!(rep_text.contains("detect_preflight: ok\n"), "{rep_text}");
        assert!(rep_text.contains("mqtt_tls_preflight: ok\n"), "{rep_text}");
    }
}

#[tokio::test]
async fn single_camera_doctor_rejects_videotoolbox_before_opening_camera() {
    use crate::supervisor::{PipelineError, RunError};

    let mut cfg = ephemeral_probe_cfg();
    cfg.streams.encoder = config::VideoEncoder::VideoToolbox;

    let mut human_opts = options(Command::Doctor, std::path::Path::new("synthetic.toml"));
    let mut human_out = Vec::new();
    let human_err = super::command_until(
        SonySource::new(Factory::new(Vec::new())),
        &cfg,
        &human_opts,
        &mut human_out,
        Box::pin(std::future::ready(())),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        human_err,
        Error::Runtime(RunError::Pipeline(PipelineError::Encode(_)))
    ));
    assert!(
        String::from_utf8(human_out)
            .unwrap()
            .contains("VideoToolbox check: unavailable")
    );

    human_opts.report = true;
    let mut rep_out = Vec::new();
    let rep_err = super::command_until(
        SonySource::new(Factory::new(Vec::new())),
        &cfg,
        &human_opts,
        &mut rep_out,
        Box::pin(std::future::ready(())),
    )
    .await
    .unwrap_err();
    assert!(matches!(
        rep_err,
        Error::Runtime(RunError::Pipeline(PipelineError::Encode(_)))
    ));
    assert_eq!(super::report_error(&rep_err), "encoder");
    assert_eq!(
        String::from_utf8(rep_out).unwrap(),
        "videotoolbox_build: unavailable\n"
    );
}

#[tokio::test]
async fn single_camera_doctor_accumulates_vaapi_and_runtime_preflights() {
    let temp = tempfile::tempdir().unwrap();
    let mut cfg = ephemeral_probe_cfg();
    cfg.streams.encoder = config::VideoEncoder::Vaapi;
    cfg.detect.enabled = true;
    cfg.detect.model_path = Some(temp.path().join("secret-missing-model.onnx"));
    cfg.detect.model_sha256 = Some("0".repeat(64));
    cfg.mqtt.enabled = true;
    cfg.mqtt.tls = true;
    cfg.mqtt.broker_host = "192.0.2.20".into();
    cfg.mqtt.broker_port = 8883;
    cfg.mqtt.ca_cert_path = Some(temp.path().join("secret-missing-ca.pem"));

    let mut opts = options(Command::Doctor, std::path::Path::new("synthetic.toml"));
    opts.report = true;
    let absent_dev = temp.path().join("dev");
    let vaapi_env = diagnostics::VaapiHostEnv {
        dev_root: &absent_dev,
        fs_root: temp.path(),
        systemd_root: temp.path(),
        systemd_vendor_root: temp.path(),
        build_enabled: false,
        allow_regular_files: false,
    };

    let mut out = Vec::new();
    let err = super::command_with(
        SonySource::new(Factory::new(Vec::new())),
        &cfg,
        &opts,
        &mut out,
        Box::pin(std::future::ready(())),
        if_addrs::get_if_addrs,
        vaapi_env,
    )
    .await
    .unwrap_err();
    assert!(matches!(err, Error::VaapiUnavailable), "{err:?}");
    let rep_text = String::from_utf8(out).unwrap();
    assert!(rep_text.contains("vaapi_build: disabled\n"), "{rep_text}");
    assert!(rep_text.contains("vaapi_device: missing\n"), "{rep_text}");
    #[cfg(feature = "detect-onnx")]
    assert!(rep_text.contains("detect_preflight: error\n"), "{rep_text}");
    #[cfg(not(feature = "detect-onnx"))]
    assert!(
        rep_text.contains("detect_preflight: unavailable\n"),
        "{rep_text}"
    );
    #[cfg(feature = "mqtt-tls")]
    assert!(
        rep_text.contains("mqtt_tls_preflight: error\n"),
        "{rep_text}"
    );
    #[cfg(not(feature = "mqtt-tls"))]
    assert!(
        rep_text.contains("mqtt_tls_preflight: unavailable\n"),
        "{rep_text}"
    );
    assert!(!rep_text.contains("secret-missing"), "{rep_text}");

    // Write failures during VA-API or runtime preflight propagate immediately as `Error::Io`.
    let detect_offset = rep_text.find("detect_preflight:").unwrap();
    for len in [0, detect_offset] {
        let mut buf = vec![0u8; len];
        let mut writer: &mut [u8] = &mut buf;
        let io_err = super::command_with(
            SonySource::new(Factory::new(Vec::new())),
            &cfg,
            &opts,
            &mut writer,
            Box::pin(std::future::ready(())),
            if_addrs::get_if_addrs,
            vaapi_env,
        )
        .await
        .unwrap_err();
        assert!(matches!(io_err, Error::Io(_)), "len={len}: {io_err:?}");
    }
}

#[test]
fn setup_rejects_multi_camera_and_accepts_single_slot_without_rewriting() {
    let dir = tempfile::tempdir().unwrap();
    let (single_path, multi_path) = write_single_and_multi_slot_configs(dir.path());
    let multi_before = std::fs::read_to_string(&multi_path).unwrap();
    let err = execute(Ok(options(Command::Setup, &multi_path)), &mut Vec::new()).unwrap_err();
    assert!(matches!(err, Error::MultiCameraUnsupported), "{err:?}");
    assert_eq!(std::fs::read_to_string(&multi_path).unwrap(), multi_before);

    let single_before = std::fs::read_to_string(&single_path).unwrap();
    let mut out = Vec::new();
    execute(Ok(options(Command::Setup, &single_path)), &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("user-sole-sony"), "{text}");
    assert!(text.contains("pass-sole-sony-secret"), "{text}");
    assert_eq!(
        std::fs::read_to_string(&single_path).unwrap(),
        single_before
    );

    let invalid_path = dir.path().join("invalid.toml");
    write_protected_toml(
        &invalid_path,
        &single_before.replace("rtsp_port = ", "unused = 1\nrtsp_port = "),
    );
    let err = execute(Ok(options(Command::Setup, &invalid_path)), &mut Vec::new()).unwrap_err();
    assert!(matches!(err, Error::Config(_)), "{err:?}");
    assert!(!err.to_string().contains("pass-sole-sony-secret"));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let ro_dir = dir.path().join("readonly");
        std::fs::create_dir(&ro_dir).unwrap();
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let err = execute(
            Ok(options(Command::Setup, &ro_dir.join("config.toml"))),
            &mut Vec::new(),
        )
        .unwrap_err();
        std::fs::set_permissions(&ro_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(err, Error::Config(_)), "{err:?}");
    }
}

#[test]
fn simulation_bypasses_the_icc_backend_and_never_acquires_native_cameras() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let mut cfg = test_cfg();
    cfg.camera_backend = config::CameraBackend::Icc;
    cfg.create(&path).unwrap();
    let jpeg_path = dir.path().join("synthetic.jpg");
    std::fs::write(&jpeg_path, jpeg(32, 32)).unwrap();
    let mut options = options(Command::Probe, &path);
    options.simulate = Some(jpeg_path);
    let mut out = Vec::new();
    // Runs on every platform, including where `icc` is unavailable: nothing native is touched.
    execute(Ok(options), &mut out).unwrap();
    assert!(String::from_utf8(out).unwrap().contains("PC Remote"));
}

#[test]
fn icc_is_rejected_before_any_camera_access_where_it_cannot_run() {
    // Off macOS the native entry point is a stub. On macOS the real one needs the main thread and
    // refuses on a test thread before it touches anything native. The guard keeps that true.
    assert_ne!(std::thread::current().name(), Some("main"));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let mut cfg = test_cfg();
    cfg.camera_backend = config::CameraBackend::Icc;
    cfg.create(&path).unwrap();
    for command in [Command::Probe, Command::Doctor, Command::Run] {
        let mut out = Vec::new();
        let error = execute(Ok(options(command, &path)), &mut out).unwrap_err();
        assert!(matches!(error, Error::IccUnavailable), "{error:?}");
        // No USB enumeration happened and nothing was printed: no `Detected cameras` line.
        assert_eq!(String::from_utf8(out).unwrap(), "");
    }
}

#[tokio::test]
async fn doctor_and_probe_name_the_sanitized_cause() {
    use crate::cli::first_frame::FirstFrameCause;
    use crate::transport::sim::sony::{SonySimConfig, sony_camera};
    let cfg = ephemeral_probe_cfg();
    let body = || {
        sony_camera(SonySimConfig {
            advertise_sdio: false,
            ..SonySimConfig::default()
        })
    };
    let mut out = Vec::new();
    let error = super::command_until(
        SonySource::new(Factory::new(vec![body()])),
        &cfg,
        &options(Command::Doctor, std::path::Path::new("synthetic.toml")),
        &mut out,
        Box::pin(std::future::ready(())),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(error, Error::FirstFrame(FirstFrameCause::NotRemote)),
        "{error:?}"
    );
    assert!(error.to_string().contains("PC Remote"), "{error}");
    let error = diagnostics::probe(Factory::new(vec![body()]), &mut out)
        .await
        .unwrap_err();
    assert!(
        matches!(error, Error::Probe(FirstFrameCause::NotRemote)),
        "{error:?}"
    );
    assert!(error.to_string().contains("PC Remote"));
    assert!(!error.to_string().contains("no first frame"));
}

struct ReadyOutput<'a>(Vec<u8>, &'a tokio::sync::Notify);

impl Write for ReadyOutput<'_> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if String::from_utf8_lossy(&self.0).contains("Serving authenticated") {
            self.1.notify_one();
        }
        Ok(())
    }
}

struct MultiReadyOutput {
    buf: Vec<u8>,
    remaining: usize,
    ready: Option<tokio::sync::oneshot::Sender<()>>,
}

impl MultiReadyOutput {
    fn new(expected_serving: usize) -> (Self, tokio::sync::oneshot::Receiver<()>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        (
            Self {
                buf: Vec::new(),
                remaining: expected_serving,
                ready: Some(tx),
            },
            rx,
        )
    }
}

impl Write for MultiReadyOutput {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.buf.extend_from_slice(bytes);
        if bytes.starts_with(b"Serving") {
            self.remaining = self.remaining.saturating_sub(1);
            if self.remaining == 0
                && let Some(tx) = self.ready.take()
            {
                let _ = tx.send(());
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn synthetic_uuid(byte: u8) -> uuid::Uuid {
    uuid::Uuid::from_bytes([
        0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x48, byte, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd, 0xee,
        byte,
    ])
}

fn write_protected_toml(path: &std::path::Path, content: &str) {
    std::fs::write(path, content).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn slot_toml_block(
    id: &str, uuid_byte: u8, backend: config::CameraBackend, selector_toml: &str, extra_top: &str,
    extra_tables: &str,
) -> String {
    let rtsp_port = crate::test_ports::unique_port();
    let onvif_port = crate::test_ports::unique_port();
    let uuid = synthetic_uuid(uuid_byte);
    format!(
        "[[cameras]]\n\
         id = \"{id}\"\n\
         camera_backend = \"{}\"\n\
         rtsp_address = \"127.0.0.1\"\n\
         rtsp_port = {rtsp_port}\n\
         onvif_address = \"127.0.0.1\"\n\
         onvif_port = {onvif_port}\n\
         device_name = \"cam-{id}\"\n\
         endpoint_uuid = \"{uuid}\"\n\
         {extra_top}\
         [cameras.credentials]\n\
         username = \"user-{id}\"\n\
         password = \"pass-{id}-secret\"\n\
         [cameras.camera]\n\
         {selector_toml}\
         {extra_tables}",
        backend.as_str(),
    )
}

#[test]
fn multi_camera_doctor_probe_and_cameras_dispatch_rules() {
    let dir = tempfile::tempdir().unwrap();
    let (single_path, multi_path) = write_single_and_multi_slot_configs(dir.path());
    let sim_jpeg = dir.path().join("sim.jpg");
    std::fs::write(&sim_jpeg, jpeg(32, 32)).unwrap();

    let mut bad_doc_backend = options(Command::Doctor, &multi_path);
    bad_doc_backend.simulate = Some(sim_jpeg.clone());
    bad_doc_backend.backend = Some(config::CameraBackend::Usb);
    assert!(matches!(
        execute(Ok(bad_doc_backend), &mut Vec::new()),
        Err(Error::Arguments(ParseError::Invalid))
    ));

    let mut sim_multi_doc = options(Command::Doctor, &multi_path);
    sim_multi_doc.simulate = Some(sim_jpeg);
    let mut doc_out = Vec::new();
    execute(Ok(sim_multi_doc.clone()), &mut doc_out).unwrap();
    assert!(
        String::from_utf8(doc_out)
            .unwrap()
            .contains("Multi-camera doctor: 2 slot(s)")
    );
    sim_multi_doc.report = true;
    let mut rep_doc_out = Vec::new();
    execute(Ok(sim_multi_doc), &mut rep_doc_out).unwrap();
    let rep_doc_text = String::from_utf8(rep_doc_out).unwrap();
    assert!(rep_doc_text.contains("tethercam: "));
    assert!(rep_doc_text.contains("slots: 2\n"));
    assert!(rep_doc_text.contains("listeners: ok\n"));

    let mut single_doc = options(Command::Doctor, &single_path);
    single_doc.simulate = Some(dir.path().join("missing.jpg"));
    assert!(matches!(
        execute(Ok(single_doc), &mut Vec::new()),
        Err(Error::Io(_))
    ));
    assert!(matches!(
        execute(Ok(options(Command::Probe, &multi_path)), &mut Vec::new()),
        Err(Error::MultiCameraUnsupported)
    ));
}

fn cameras_opts(
    backend: Option<config::CameraBackend>, path: &std::path::Path, explicit: bool,
) -> Options {
    Options {
        command: Command::Cameras {
            describe: false,
            backend,
        },
        config: explicit.then(|| path.to_owned()),
        simulate: None,
        backend: None,
        no_discovery: true,
        report: false,
    }
}

fn write_usb_and_v4l2_only_configs(
    dir: &std::path::Path,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let usb_only_path = dir.join("usb_only.toml");
    write_protected_toml(
        &usb_only_path,
        &format!(
            "log_level = \"debug\"\n{}{}",
            slot_toml_block(
                "usb-a",
                31,
                config::CameraBackend::Usb,
                "usb_port = \"1-1\"\nserial = \"SECRET-SERIAL-A\"\n",
                "",
                "",
            ),
            slot_toml_block(
                "usb-b",
                32,
                config::CameraBackend::Usb,
                "usb_port = \"1-2\"\nserial = \"SECRET-SERIAL-B\"\n",
                "",
                "",
            ),
        ),
    );
    let v4l2_only_path = dir.join("v4l2_only.toml");
    write_protected_toml(
        &v4l2_only_path,
        &format!(
            "{}{}",
            slot_toml_block(
                "v4l2-a",
                33,
                config::CameraBackend::V4l2,
                "device_path = \"/dev/video0\"\n",
                "",
                "",
            ),
            slot_toml_block(
                "v4l2-b",
                34,
                config::CameraBackend::V4l2,
                "device_path = \"/dev/video2\"\n",
                "",
                "",
            ),
        ),
    );
    (usb_only_path, v4l2_only_path)
}

#[test]
fn cameras_lists_configured_backends_for_multi_camera_configs() {
    let dir = tempfile::tempdir().unwrap();
    let (_, multi_path) = write_single_and_multi_slot_configs(dir.path());
    let (usb_only_path, v4l2_only_path) = write_usb_and_v4l2_only_configs(dir.path());
    let spy_call = |opts: Options, default_path: std::path::PathBuf| {
        let calls = std::cell::RefCell::new(Vec::<(&'static str, String)>::new());
        let usb_spy = |_: &Options, cfg: &Config, _: &mut dyn Write| {
            assert!(native::filter_from_config(cfg).is_empty());
            calls.borrow_mut().push(("usb", cfg.log_level.clone()));
            Ok(())
        };
        let v4l2_spy = |_: &Options, cfg: &Config, _: &mut dyn Write| {
            let filter = crate::supervisor::v4l2_select_filter(cfg);
            assert!(filter.vendor_id.is_none());
            assert!(filter.product_id.is_none());
            assert!(filter.serial.is_none());
            assert!(filter.usb_port.is_none());
            assert!(filter.device_path.is_none());
            assert_eq!(filter.stream, crate::transport::v4l2::StreamKind::Rgb);
            calls.borrow_mut().push(("v4l2", cfg.log_level.clone()));
            Ok(())
        };
        execute_using(
            Ok(opts),
            &mut Vec::new(),
            Ok(default_path),
            &mut crate::service::Manager::new_instance,
            &super::icc::launch,
            &usb_spy,
            &v4l2_spy,
        )
        .unwrap();
        calls.into_inner()
    };

    assert_eq!(
        spy_call(cameras_opts(None, &multi_path, true), multi_path.clone()),
        vec![("usb", "info".into()), ("v4l2", "info".into())]
    );
    assert_eq!(
        spy_call(cameras_opts(None, &multi_path, false), multi_path.clone()),
        vec![("usb", "info".into()), ("v4l2", "info".into())]
    );
    assert_eq!(
        spy_call(cameras_opts(None, &usb_only_path, true), usb_only_path),
        vec![("usb", "debug".into())]
    );
    assert_eq!(
        spy_call(cameras_opts(None, &v4l2_only_path, true), v4l2_only_path),
        vec![("v4l2", "info".into())]
    );
    let multi_debug_path = dir.path().join("multi_debug.toml");
    write_protected_toml(
        &multi_debug_path,
        &format!(
            "log_level = \"debug\"\n{}",
            std::fs::read_to_string(&multi_path).unwrap()
        ),
    );
    assert_eq!(
        spy_call(
            cameras_opts(Some(config::CameraBackend::V4l2), &multi_debug_path, true),
            multi_debug_path,
        ),
        vec![("v4l2", "debug".into())]
    );
    assert_eq!(
        spy_call(
            cameras_opts(Some(config::CameraBackend::Usb), &multi_path, true),
            multi_path,
        ),
        vec![("usb", "info".into())]
    );
}

#[test]
fn cameras_multi_camera_emits_usb_and_v4l2_without_serials() {
    use crate::transport::usb::bus::fakes::FakeBus;
    use crate::transport::v4l2::SimV4l2Bus;

    let dir = tempfile::tempdir().unwrap();
    let (_, multi_path) = write_single_and_multi_slot_configs(dir.path());

    // An error from USB stops before V4L2 listing runs.
    let v4l2_called = std::cell::Cell::new(false);
    let v4l2_cb = |_: &Options, _: &Config, _: &mut dyn Write| {
        v4l2_called.set(true);
        Ok(())
    };
    let err = execute_using(
        Ok(cameras_opts(None, &multi_path, true)),
        &mut Vec::new(),
        Ok(multi_path.clone()),
        &mut crate::service::Manager::new_instance,
        &super::icc::launch,
        &|_, _, _| Err(Error::NoCamera),
        &v4l2_cb,
    )
    .unwrap_err();
    assert!(matches!(err, Error::NoCamera));
    assert!(!v4l2_called.get());
    execute_using(
        Ok(cameras_opts(None, &multi_path, true)),
        &mut Vec::new(),
        Ok(multi_path.clone()),
        &mut crate::service::Manager::new_instance,
        &super::icc::launch,
        &|_, _, _| Ok(()),
        &v4l2_cb,
    )
    .unwrap();
    assert!(v4l2_called.get());

    // End-to-end listing with injected USB and V4L2 buses outputs both backends and no serials.
    let empty_sys = dir.path().join("sys");
    let empty_dev = dir.path().join("dev");
    std::fs::create_dir_all(&empty_sys).unwrap();
    std::fs::create_dir_all(&empty_dev).unwrap();
    let mut out = Vec::new();
    execute_using(
        Ok(cameras_opts(None, &multi_path, true)),
        &mut out,
        Ok(multi_path),
        &mut crate::service::Manager::new_instance,
        &super::icc::launch,
        &|options, cfg, out| {
            super::dispatch_runtime(
                options,
                cfg,
                out,
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build(),
                FakeBus::with_camera(0x0c34),
            )
        },
        &|options, cfg, out| {
            super::v4l2::dispatch_runtime_with_roots(
                options,
                cfg,
                out,
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build(),
                SimV4l2Bus::brio_4k_usb2(),
                &empty_sys,
                &empty_dev,
            )
        },
    )
    .unwrap();
    let text = String::from_utf8(out).unwrap();
    let usb_pos = text.find("054c:0c34").expect("usb listing");
    let v4l2_pos = text.find("046d:085e").expect("v4l2 listing");
    assert!(usb_pos < v4l2_pos, "{text}");
    assert!(!text.contains("BRIO-SYNTH-0001"), "{text}");
}

fn write_single_and_multi_slot_configs(
    dir: &std::path::Path,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let single_toml = slot_toml_block(
        "sole-sony",
        5,
        config::CameraBackend::Usb,
        "usb_port = \"1-3\"\n",
        "",
        "",
    );
    let single_path = dir.join("single_slot.toml");
    write_protected_toml(&single_path, &single_toml);
    let multi_path = dir.join("multi_doc.toml");
    let multi_toml = format!(
        "{}{}",
        slot_toml_block(
            "sony-doc",
            6,
            config::CameraBackend::Usb,
            "usb_port = \"1-4\"\n",
            "",
            "",
        ),
        slot_toml_block(
            "brio-doc",
            7,
            config::CameraBackend::V4l2,
            "device_path = \"/dev/video0\"\n",
            "",
            "",
        ),
    );
    write_protected_toml(&multi_path, &multi_toml);
    (single_path, multi_path)
}

#[test]
fn single_slot_and_cameras_backend_override_dispatch_cleanly() {
    let dir = tempfile::tempdir().unwrap();
    let (single_path, multi_path) = write_single_and_multi_slot_configs(dir.path());
    let override_seen = std::cell::Cell::new(false);
    let v4l2_spy = |_: &Options, cfg: &Config, _: &mut dyn Write| {
        assert_eq!(cfg.camera_backend, config::CameraBackend::V4l2);
        override_seen.set(true);
        Ok(())
    };
    let seen_usb = std::cell::Cell::new(0usize);
    let usb_spy = |_: &Options, cfg: &Config, _: &mut dyn Write| {
        assert_eq!(cfg.camera_backend, config::CameraBackend::Usb);
        seen_usb.set(seen_usb.get() + 1);
        Ok(())
    };
    let cameras = |backend| Command::Cameras {
        describe: false,
        backend,
    };

    execute_using(
        Ok(options(
            cameras(Some(config::CameraBackend::V4l2)),
            &multi_path,
        )),
        &mut Vec::new(),
        Ok(multi_path),
        &mut crate::service::Manager::new_instance,
        &super::icc::launch,
        &super::dispatch_nusb,
        &v4l2_spy,
    )
    .unwrap();
    assert!(override_seen.get());

    let mut default_missing_cam = options(cameras(None), &single_path);
    default_missing_cam.config = None;
    for (opts, default_path) in [
        (default_missing_cam, dir.path().join("absent.toml")),
        (options(cameras(None), &single_path), single_path.clone()),
        (options(Command::Probe, &single_path), single_path),
    ] {
        execute_using(
            Ok(opts),
            &mut Vec::new(),
            Ok(default_path),
            &mut crate::service::Manager::new_instance,
            &super::icc::launch,
            &usb_spy,
            &super::v4l2::dispatch_native,
        )
        .unwrap();
    }
    assert_eq!(seen_usb.get(), 3);
}

#[test]
fn cameras_override_drops_single_slot_selectors_and_keeps_log_level() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("single-usb.toml");
    let mut cfg = test_cfg();
    cfg.camera_backend = config::CameraBackend::Usb;
    cfg.log_level = "debug".into();
    cfg.camera.usb_port = Some("1-1".into());
    cfg.create(&path).unwrap();

    let cameras = |backend| Command::Cameras {
        describe: false,
        backend,
    };
    let v4l2_seen = std::cell::Cell::new(false);
    let v4l2_spy = |_: &Options, cfg: &Config, _: &mut dyn Write| {
        assert_eq!(cfg.camera_backend, config::CameraBackend::V4l2);
        assert_eq!(cfg.log_level, "debug");
        assert_eq!(cfg.camera.usb_port, None);
        assert_eq!(cfg.camera.vendor_id, None);
        assert_eq!(cfg.camera.product_id, None);
        assert!(cfg.camera.serial.is_none());
        assert!(cfg.camera_serial.is_none());
        assert!(cfg.camera_id.is_none());
        v4l2_seen.set(true);
        Ok(())
    };
    let usb_seen = std::cell::Cell::new(false);
    let usb_spy = |_: &Options, cfg: &Config, _: &mut dyn Write| {
        assert_eq!(cfg.camera_backend, config::CameraBackend::Usb);
        assert_eq!(cfg.log_level, "debug");
        assert_eq!(cfg.camera.usb_port.as_deref(), Some("1-1"));
        usb_seen.set(true);
        Ok(())
    };

    execute_using(
        Ok(options(cameras(Some(config::CameraBackend::V4l2)), &path)),
        &mut Vec::new(),
        Ok(path.clone()),
        &mut crate::service::Manager::new_instance,
        &super::icc::launch,
        &usb_spy,
        &v4l2_spy,
    )
    .unwrap();
    execute_using(
        Ok(options(cameras(Some(config::CameraBackend::Usb)), &path)),
        &mut Vec::new(),
        Ok(path),
        &mut crate::service::Manager::new_instance,
        &super::icc::launch,
        &usb_spy,
        &v4l2_spy,
    )
    .unwrap();
    assert!(v4l2_seen.get());
    assert!(usb_seen.get());
}

#[test]
fn multi_camera_run_rejects_backend_override_and_checks_host_before_opening_listeners() {
    let dir = tempfile::tempdir().unwrap();
    let cfg_path = dir.path().join("multi.toml");
    let jpeg_path = dir.path().join("synthetic.jpg");
    std::fs::write(&jpeg_path, jpeg(64, 48)).unwrap();

    // 1. Multi-camera `run` rejects explicit `--backend` even alongside `--simulate`.
    let toml = format!(
        "{}{}",
        slot_toml_block(
            "sony-1",
            1,
            config::CameraBackend::Usb,
            "usb_port = \"1-1\"\n",
            "",
            ""
        ),
        slot_toml_block(
            "brio-1",
            2,
            config::CameraBackend::V4l2,
            "device_path = \"/dev/video0\"\n",
            "",
            "",
        ),
    );
    write_protected_toml(&cfg_path, &toml);
    let mut bad_backend = options(Command::Run, &cfg_path);
    bad_backend.simulate = Some(jpeg_path.clone());
    bad_backend.backend = Some(config::CameraBackend::Usb);
    let mut out = Vec::new();
    let err = execute(Ok(bad_backend), &mut out).unwrap_err();
    assert!(
        matches!(err, Error::Arguments(ParseError::Invalid)),
        "{err:?}"
    );
    assert_eq!(out, [] as [u8; 0]);

    // 2. Host-check failure on any slot's port fails via `execute` -> `dispatch_multi_native`
    //    before opening any camera or listener.
    let occupied = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let busy_port = occupied.local_addr().unwrap().port();
    let busy_onvif = crate::test_ports::unique_port();
    let busy_toml = format!(
        "{}[[cameras]]\nid = \"brio-busy\"\ncamera_backend = \"v4l2\"\nrtsp_address = \"127.0.0.1\"\nrtsp_port = {busy_port}\nonvif_address = \"127.0.0.1\"\nonvif_port = {busy_onvif}\ndevice_name = \"cam-busy\"\nendpoint_uuid = \"{}\"\n[cameras.credentials]\nusername = \"user-busy\"\npassword = \"pass-busy-secret\"\n[cameras.camera]\ndevice_path = \"/dev/video2\"\n",
        slot_toml_block(
            "sony-ok",
            3,
            config::CameraBackend::Usb,
            "usb_port = \"1-2\"\n",
            "",
            ""
        ),
        synthetic_uuid(4),
    );
    write_protected_toml(&cfg_path, &busy_toml);
    let mut busy_opts = options(Command::Run, &cfg_path);
    busy_opts.simulate = Some(jpeg_path.clone());
    let mut out = Vec::new();
    let err = execute(Ok(busy_opts), &mut out).unwrap_err();
    assert!(matches!(err, Error::Ports), "{err:?}");
    assert_eq!(out, [] as [u8; 0]);
    drop(occupied);

    // 3. Non-Linux without `--simulate` fails closed with `V4l2UnsupportedOnPlatform` through
    //    the real `execute` path when any slot uses `camera_backend = "v4l2"`.
    #[cfg(not(target_os = "linux"))]
    {
        let mut out = Vec::new();
        let err = execute(Ok(options(Command::Run, &cfg_path)), &mut out).unwrap_err();
        assert!(matches!(err, Error::V4l2UnsupportedOnPlatform), "{err:?}");
        assert_eq!(out, [] as [u8; 0]);
    }
}

#[test]
fn multi_camera_run_preserves_single_slot_and_propagates_runtime_and_signal_errors() {
    let dir = tempfile::tempdir().unwrap();

    // Single-slot `[[cameras]]` preserves the exact single-camera path (including `--backend`
    // override and `execute_single_config`).
    let single_toml = slot_toml_block(
        "sole-sony",
        5,
        config::CameraBackend::Usb,
        "usb_port = \"1-3\"\n",
        "",
        "",
    );
    let single_path = dir.path().join("single_slot.toml");
    write_protected_toml(&single_path, &single_toml);
    let bad_jpeg = dir.path().join("bad.jpg");
    std::fs::write(&bad_jpeg, b"not jpeg").unwrap();
    let mut single_opts = options(Command::Run, &single_path);
    single_opts.simulate = Some(bad_jpeg.clone());
    single_opts.backend = Some(config::CameraBackend::V4l2);
    let err = execute(Ok(single_opts), &mut Vec::new()).unwrap_err();
    assert!(matches!(err, Error::Simulator), "{err:?}");

    // `Command::Run` propagates config load errors and `dispatch_multi_runtime` propagates Tokio
    // runtime and signal installation errors cleanly.
    let err = execute(
        Ok(options(Command::Run, &dir.path().join("missing.toml"))),
        &mut Vec::new(),
    )
    .unwrap_err();
    assert!(matches!(err, Error::Config(_)), "{err:?}");

    let multi_path = dir.path().join("multi.toml");
    let multi_toml = format!(
        "{}{}",
        slot_toml_block(
            "sony-1",
            1,
            config::CameraBackend::Usb,
            "usb_port = \"1-1\"\n",
            "",
            ""
        ),
        slot_toml_block(
            "brio-1",
            2,
            config::CameraBackend::V4l2,
            "device_path = \"/dev/video0\"\n",
            "",
            ""
        ),
    );
    write_protected_toml(&multi_path, &multi_toml);
    let process_cfg = config::ValidatedProcessConfig::load(&multi_path).unwrap();
    let mut native_usb = super::NativeUsbSlot;
    let err = super::dispatch_multi_runtime(
        &options(Command::Run, &multi_path),
        &process_cfg,
        &mut Vec::new(),
        Err(std::io::Error::other("synthetic multi runtime failure")),
        diagnostics::Signals::install,
        super::MultiRuntimeDeps {
            prepare_usb: &mut native_usb,
            prepare_v4l2: None,
            interfaces: if_addrs::get_if_addrs,
        },
    )
    .unwrap_err();
    assert!(matches!(err, Error::Io(_)), "{err:?}");

    let err = super::dispatch_multi_runtime(
        &options(Command::Run, &multi_path),
        &process_cfg,
        &mut Vec::new(),
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build(),
        || {
            Err(std::io::Error::other(
                "synthetic signal installation failure",
            ))
        },
        super::MultiRuntimeDeps {
            prepare_usb: &mut native_usb,
            prepare_v4l2: None,
            interfaces: if_addrs::get_if_addrs,
        },
    )
    .unwrap_err();
    assert!(matches!(err, Error::Io(_)), "{err:?}");
}

#[test]
fn native_slot_helpers_construct_prepared_slots_without_hardware() {
    use super::PrepareLiveSlot as _;

    let dir = tempfile::tempdir().unwrap();
    let mut usb_cfg = Config::load_or_create(&dir.path().join("usb.toml")).unwrap();
    usb_cfg.camera_backend = config::CameraBackend::Usb;
    let mut native_usb = super::NativeUsbSlot;
    let _ = native_usb.prepare("usb-0", &usb_cfg);

    #[cfg(target_os = "linux")]
    {
        let mut v4l2_cfg = Config::load_or_create(&dir.path().join("v4l2.toml")).unwrap();
        v4l2_cfg.camera_backend = config::CameraBackend::V4l2;
        let mut native_v4l2 = super::NativeV4l2Slot;
        let _ = native_v4l2.prepare("v4l2-0", &v4l2_cfg);
    }
}

struct FakeUsbSlot;

impl<'w> super::PrepareLiveSlot<'w> for FakeUsbSlot {
    fn prepare<'c>(
        &mut self, id: &'c str, cfg: &'c Config,
    ) -> crate::supervisor::PreparedSlot<'c, 'w>
    where
        'w: 'c,
    {
        let mut bus = crate::transport::usb::bus::fakes::FakeBus::with_camera(0x0c34);
        bus.devices = Ok(Vec::new());
        let filter = native::filter_from_config(cfg);
        let source = UsbPtpSource::new(bus, filter);
        crate::supervisor::PreparedSlot::new(id, source, cfg, None)
    }
}

struct SimV4l2Slot(crate::transport::v4l2::SimV4l2Bus);

impl<'w> super::PrepareLiveSlot<'w> for SimV4l2Slot {
    fn prepare<'c>(
        &mut self, id: &'c str, cfg: &'c Config,
    ) -> crate::supervisor::PreparedSlot<'c, 'w>
    where
        'w: 'c,
    {
        let source = crate::supervisor::V4l2Source::from_config(self.0.clone(), cfg);
        crate::supervisor::PreparedSlot::new(id, source, cfg, None)
    }
}

type VerifyMultiFn = fn(Vec<Config>) -> std::pin::Pin<Box<dyn Future<Output = ()>>>;

async fn run_multi_and_verify(
    process_cfg: &config::ValidatedProcessConfig, opts: &Options, expected_ready: usize,
    deps: super::MultiRuntimeDeps<'_, '_, 'static>, verify: VerifyMultiFn,
) -> (Result<(), Error>, String) {
    let runtime_cfgs: Vec<Config> = process_cfg
        .slots()
        .iter()
        .map(|s| s.to_runtime_config(process_cfg.log_level()))
        .collect();
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let (mut out, ready_rx) = MultiReadyOutput::new(expected_ready);
    let server = Box::pin(super::run_multi_slots(
        process_cfg.slots(),
        process_cfg.log_level(),
        opts,
        &mut out,
        Box::pin(async {
            let _ = shutdown_rx.await;
        }),
        deps,
    ));
    let res = Box::pin(tokio::time::timeout(
        std::time::Duration::from_secs(20),
        async {
            tokio::pin!(server);
            tokio::select! {
                res = &mut server => res,
                () = async {
                    ready_rx.await.unwrap();
                    verify(runtime_cfgs).await;
                    shutdown_tx.send(()).unwrap();
                } => server.await,
            }
        },
    ))
    .await
    .unwrap();
    (res, String::from_utf8(out.buf).unwrap())
}

fn verify_two_slots(cfgs: Vec<Config>) -> std::pin::Pin<Box<dyn Future<Output = ()>>> {
    Box::pin(async move {
        let (run_0, run_1) = tokio::join!(
            crate::supervisor::verify_distinct_slot(&cfgs[0], 64, 48),
            crate::supervisor::verify_distinct_slot(&cfgs[1], 64, 48),
        );
        assert_ne!(run_0, run_1);
    })
}

#[tokio::test]
async fn multi_camera_run_simulate_serves_two_heterogeneous_slots_and_discovery_wiring() {
    let dir = tempfile::tempdir().unwrap();
    let jpeg_path = dir.path().join("synthetic.jpg");
    std::fs::write(&jpeg_path, jpeg(64, 48)).unwrap();

    // 2-camera heterogeneous (`Usb` + `V4l2`) with `--no-discovery`.
    let two_path = dir.path().join("two.toml");
    let two_toml = format!(
        "{}{}",
        slot_toml_block(
            "sony-a7",
            10,
            config::CameraBackend::Usb,
            "usb_port = \"1-1\"\n",
            "",
            "",
        ),
        slot_toml_block(
            "brio-rgb",
            11,
            config::CameraBackend::V4l2,
            "device_path = \"/dev/video0\"\npixel_format = \"mjpeg\"\n",
            "",
            "",
        ),
    );
    write_protected_toml(&two_path, &two_toml);
    let two_cfg = config::ValidatedProcessConfig::load(&two_path).unwrap();
    let mut two_opts = options(Command::Run, &two_path);
    two_opts.simulate = Some(jpeg_path.clone());

    let mut native_usb = super::NativeUsbSlot;
    let (res, out_text) = run_multi_and_verify(
        &two_cfg,
        &two_opts,
        2,
        super::MultiRuntimeDeps {
            prepare_usb: &mut native_usb,
            prepare_v4l2: None,
            interfaces: if_addrs::get_if_addrs,
        },
        verify_two_slots,
    )
    .await;
    res.unwrap();
    assert_eq!(
        out_text
            .matches("Serving authenticated RTSP and ONVIF")
            .count(),
        2,
        "{out_text}"
    );

    // Discovery-enabled (`no_discovery = false`) constructs per-slot `watched_discovery` cleanly
    // without touching physical multicast interfaces when scoped to an absent interface name.
    let disc_path = dir.path().join("disc_ok.toml");
    let disc_toml = format!(
        "{}{}",
        slot_toml_block(
            "disc-usb",
            15,
            config::CameraBackend::Usb,
            "usb_port = \"1-1\"\n",
            "interface = \"synthetic-absent-interface\"\n",
            "",
        ),
        slot_toml_block(
            "disc-v4l2",
            16,
            config::CameraBackend::V4l2,
            "device_path = \"/dev/video0\"\n",
            "interface = \"synthetic-absent-interface\"\n",
            "",
        ),
    );
    write_protected_toml(&disc_path, &disc_toml);
    let disc_cfg = config::ValidatedProcessConfig::load(&disc_path).unwrap();
    let mut disc_opts = options(Command::Run, &disc_path);
    disc_opts.simulate = Some(jpeg_path);
    disc_opts.no_discovery = false;
    Box::pin(tokio::time::timeout(
        std::time::Duration::from_secs(10),
        super::run_multi_slots(
            disc_cfg.slots(),
            disc_cfg.log_level(),
            &disc_opts,
            &mut Vec::new(),
            Box::pin(std::future::ready(())),
            super::MultiRuntimeDeps {
                prepare_usb: &mut native_usb,
                prepare_v4l2: None,
                interfaces: if_addrs::get_if_addrs,
            },
        ),
    ))
    .await
    .unwrap()
    .unwrap();
}

fn verify_three_slots(cfgs: Vec<Config>) -> std::pin::Pin<Box<dyn Future<Output = ()>>> {
    Box::pin(async move {
        let (r0, r1, r2) = tokio::join!(
            crate::supervisor::verify_distinct_slot(&cfgs[0], 64, 48),
            crate::supervisor::verify_distinct_slot(&cfgs[1], 64, 48),
            crate::supervisor::verify_distinct_slot_dims(&cfgs[2], 336, 336, 340, 340),
        );
        assert_ne!(r0, r1);
        assert_ne!(r1, r2);
        assert_ne!(r0, r2);
    })
}

#[tokio::test]
async fn multi_camera_run_simulate_serves_three_heterogeneous_slots_concurrently() {
    let dir = tempfile::tempdir().unwrap();
    let jpeg_path = dir.path().join("synthetic.jpg");
    std::fs::write(&jpeg_path, jpeg(64, 48)).unwrap();

    // 3-camera heterogeneous (`Usb` + `V4l2` RGB + `V4l2` IR) with `--no-discovery`.
    let three_path = dir.path().join("three.toml");
    let three_toml = format!(
        "{}{}{}",
        slot_toml_block(
            "sony-main",
            12,
            config::CameraBackend::Usb,
            "usb_port = \"1-1\"\n",
            "",
            "",
        ),
        slot_toml_block(
            "brio-rgb",
            13,
            config::CameraBackend::V4l2,
            "device_path = \"/dev/video0\"\nstream = \"rgb\"\npixel_format = \"mjpeg\"\n",
            "",
            "",
        ),
        slot_toml_block(
            "brio-ir",
            14,
            config::CameraBackend::V4l2,
            "device_path = \"/dev/video2\"\nstream = \"ir\"\n",
            "",
            "",
        ),
    );
    write_protected_toml(&three_path, &three_toml);
    let three_cfg = config::ValidatedProcessConfig::load(&three_path).unwrap();
    let mut three_opts = options(Command::Run, &three_path);
    three_opts.simulate = Some(jpeg_path);

    let mut native_usb = super::NativeUsbSlot;
    let (res, out_text) = run_multi_and_verify(
        &three_cfg,
        &three_opts,
        3,
        super::MultiRuntimeDeps {
            prepare_usb: &mut native_usb,
            prepare_v4l2: None,
            interfaces: if_addrs::get_if_addrs,
        },
        verify_three_slots,
    )
    .await;
    res.unwrap();
    assert_eq!(
        out_text
            .matches("Serving authenticated RTSP and ONVIF")
            .count(),
        3
    );
}

fn verify_fail_isolation_slots(cfgs: Vec<Config>) -> std::pin::Pin<Box<dyn Future<Output = ()>>> {
    Box::pin(async move {
        let (r1, r2) = tokio::join!(
            crate::supervisor::verify_distinct_slot(&cfgs[1], 64, 48),
            crate::supervisor::verify_distinct_slot(&cfgs[2], 64, 48),
        );
        assert_ne!(r1, r2);
    })
}

#[tokio::test]
async fn multi_camera_run_isolates_slot_failure() {
    let dir = tempfile::tempdir().unwrap();
    let jpeg_path = dir.path().join("synthetic.jpg");
    std::fs::write(&jpeg_path, jpeg(64, 48)).unwrap();

    // Slot 0 fails startup (`detect` missing model) while healthy `Usb` + `V4l2` peers keep
    // serving until clean shutdown, returning slot 0's `RunError`.
    let fail_path = dir.path().join("fail_isolation.toml");
    let sha = "0".repeat(64);
    let missing_model = dir.path().join("missing.onnx");
    let detect_table = format!(
        "[cameras.detect]\nenabled = true\nmodel_path = \"{}\"\nmodel_sha256 = \"{sha}\"\n",
        missing_model.display()
    );
    let fail_toml = format!(
        "{}{}{}",
        slot_toml_block(
            "bad-detect",
            20,
            config::CameraBackend::Usb,
            "usb_port = \"1-1\"\n",
            "",
            &detect_table,
        ),
        slot_toml_block(
            "healthy-usb",
            21,
            config::CameraBackend::Usb,
            "usb_port = \"1-2\"\n",
            "",
            "",
        ),
        slot_toml_block(
            "healthy-v4l2",
            22,
            config::CameraBackend::V4l2,
            "device_path = \"/dev/video0\"\npixel_format = \"mjpeg\"\n",
            "",
            "",
        ),
    );
    write_protected_toml(&fail_path, &fail_toml);
    let fail_cfg = config::ValidatedProcessConfig::load(&fail_path).unwrap();
    let mut sim_opts = options(Command::Run, &fail_path);
    sim_opts.simulate = Some(jpeg_path);

    let mut native_usb = super::NativeUsbSlot;
    let (res, _) = run_multi_and_verify(
        &fail_cfg,
        &sim_opts,
        2,
        super::MultiRuntimeDeps {
            prepare_usb: &mut native_usb,
            prepare_v4l2: None,
            interfaces: if_addrs::get_if_addrs,
        },
        verify_fail_isolation_slots,
    )
    .await;
    assert!(matches!(res, Err(Error::Runtime(_))), "{res:?}");
}

fn verify_second_slot_64x48(cfgs: Vec<Config>) -> std::pin::Pin<Box<dyn Future<Output = ()>>> {
    Box::pin(async move {
        crate::supervisor::verify_distinct_slot(&cfgs[1], 64, 48).await;
    })
}

#[tokio::test]
async fn multi_camera_run_covers_live_usb_and_v4l2_wiring() {
    use crate::transport::v4l2::SimV4l2Bus;

    let dir = tempfile::tempdir().unwrap();
    let live_path = dir.path().join("live.toml");
    let live_toml = format!(
        "{}{}",
        slot_toml_block(
            "live-usb",
            23,
            config::CameraBackend::Usb,
            "usb_port = \"1-1\"\n",
            "",
            "",
        ),
        slot_toml_block(
            "live-v4l2",
            24,
            config::CameraBackend::V4l2,
            "usb_port = \"1-2\"\npixel_format = \"mjpeg\"\n",
            "",
            "",
        ),
    );
    write_protected_toml(&live_path, &live_toml);
    let live_cfg = config::ValidatedProcessConfig::load(&live_path).unwrap();
    let live_opts = options(Command::Run, &live_path);

    let v4l2_bus = SimV4l2Bus::brio_4k_usb2();
    v4l2_bus.set_mjpeg_payload(&std::sync::Arc::from(jpeg(64, 48)), (64, 48));
    let mut fake_usb = FakeUsbSlot;
    let mut sim_v4l2 = SimV4l2Slot(v4l2_bus);
    let (res, _) = run_multi_and_verify(
        &live_cfg,
        &live_opts,
        1,
        super::MultiRuntimeDeps {
            prepare_usb: &mut fake_usb,
            prepare_v4l2: Some(&mut sim_v4l2),
            interfaces: if_addrs::get_if_addrs,
        },
        verify_second_slot_64x48,
    )
    .await;
    res.unwrap();
}

async fn run_multi_expect_err(
    cfg: &config::ValidatedProcessConfig, opts: &Options,
    prepare_v4l2: Option<&mut dyn super::PrepareLiveSlot<'static>>,
    interfaces: fn() -> std::io::Result<Vec<if_addrs::Interface>>,
) -> Error {
    let mut native_usb = super::NativeUsbSlot;
    super::run_multi_slots(
        cfg.slots(),
        cfg.log_level(),
        opts,
        &mut Vec::new(),
        Box::pin(std::future::ready(())),
        super::MultiRuntimeDeps {
            prepare_usb: &mut native_usb,
            prepare_v4l2,
            interfaces,
        },
    )
    .await
    .unwrap_err()
}

#[tokio::test]
async fn multi_camera_run_rejects_bad_platform_discovery_icc_and_simulator_inputs() {
    use crate::transport::v4l2::SimV4l2Bus;

    let dir = tempfile::tempdir().unwrap();
    let live_path = dir.path().join("live.toml");
    let live_toml = format!(
        "{}{}",
        slot_toml_block(
            "live-usb",
            23,
            config::CameraBackend::Usb,
            "usb_port = \"1-1\"\n",
            "",
            "",
        ),
        slot_toml_block(
            "live-v4l2",
            24,
            config::CameraBackend::V4l2,
            "usb_port = \"1-2\"\npixel_format = \"mjpeg\"\n",
            "",
            "",
        ),
    );
    write_protected_toml(&live_path, &live_toml);
    let live_cfg = config::ValidatedProcessConfig::load(&live_path).unwrap();
    let live_opts = options(Command::Run, &live_path);

    let mut native_usb = super::NativeUsbSlot;
    let (err_res, _) = run_multi_and_verify(
        &live_cfg,
        &live_opts,
        1,
        super::MultiRuntimeDeps {
            prepare_usb: &mut native_usb,
            prepare_v4l2: None,
            interfaces: if_addrs::get_if_addrs,
        },
        verify_second_slot_64x48,
    )
    .await;
    assert!(
        matches!(err_res, Err(Error::V4l2UnsupportedOnPlatform)),
        "{err_res:?}"
    );

    let mut disc_opts = live_opts.clone();
    disc_opts.no_discovery = false;
    let mut sim_v4l2 = SimV4l2Slot(SimV4l2Bus::new());
    let err = run_multi_expect_err(&live_cfg, &disc_opts, Some(&mut sim_v4l2), || {
        Err(std::io::Error::other("synthetic interface failure"))
    })
    .await;
    assert!(matches!(err, Error::Io(_)), "{err:?}");

    let icc_path = dir.path().join("icc_slot.toml");
    let icc_toml = slot_toml_block("icc-1", 25, config::CameraBackend::Icc, "", "", "");
    write_protected_toml(&icc_path, &icc_toml);
    let icc_cfg = config::ValidatedProcessConfig::load(&icc_path).unwrap();
    let err = run_multi_expect_err(
        &icc_cfg,
        &options(Command::Run, &icc_path),
        None,
        if_addrs::get_if_addrs,
    )
    .await;
    assert!(matches!(err, Error::IccUnavailable), "{err:?}");

    let bad_jpeg = dir.path().join("bad_multi.jpg");
    std::fs::write(&bad_jpeg, b"not jpeg").unwrap();
    let mut bad_sim = options(Command::Run, &live_path);
    bad_sim.simulate = Some(bad_jpeg.clone());
    let err = run_multi_expect_err(&live_cfg, &bad_sim, None, if_addrs::get_if_addrs).await;
    assert!(matches!(err, Error::Simulator), "{err:?}");

    bad_sim.simulate = Some(dir.path().join("missing_multi.jpg"));
    let err = run_multi_expect_err(&live_cfg, &bad_sim, None, if_addrs::get_if_addrs).await;
    assert!(matches!(err, Error::Io(_)), "{err:?}");

    let v4l2_only_path = dir.path().join("v4l2_bad.toml");
    let v4l2_only_toml = format!(
        "{}{}",
        slot_toml_block(
            "v4l2-a",
            26,
            config::CameraBackend::V4l2,
            "device_path = \"/dev/video0\"\n",
            "",
            "",
        ),
        slot_toml_block(
            "v4l2-b",
            27,
            config::CameraBackend::V4l2,
            "device_path = \"/dev/video2\"\n",
            "",
            "",
        ),
    );
    write_protected_toml(&v4l2_only_path, &v4l2_only_toml);
    let v4l2_only_cfg = config::ValidatedProcessConfig::load(&v4l2_only_path).unwrap();
    let mut bad_v4l2_sim = options(Command::Run, &v4l2_only_path);
    bad_v4l2_sim.simulate = Some(bad_jpeg);
    let err =
        run_multi_expect_err(&v4l2_only_cfg, &bad_v4l2_sim, None, if_addrs::get_if_addrs).await;
    assert!(matches!(err, Error::Simulator), "{err:?}");
}

struct FailRecv;
impl crate::onvif::discovery::Transport for FailRecv {
    fn recv(
        &mut self, _buf: &mut [u8], _timeout: std::time::Duration,
    ) -> Result<Option<crate::onvif::discovery::Datagram>, crate::onvif::discovery::Error> {
        Err(crate::onvif::discovery::Error::Io(std::io::Error::other(
            "synthetic discovery recv failure",
        )))
    }
    fn send(
        &mut self, _interface: usize, _dest: std::net::SocketAddr, _payload: &[u8],
    ) -> Result<(), crate::onvif::discovery::Error> {
        Ok(())
    }
}

struct ZeroEntropy;
impl crate::onvif::discovery::Entropy for ZeroEntropy {
    fn next_u64(&mut self) -> u64 {
        0
    }
}

struct SysNow;
impl crate::onvif::discovery::Clock for SysNow {
    fn now(&self) -> std::time::Instant {
        std::time::Instant::now()
    }
}

fn failing_dispatcher(
    uuid: &str,
) -> (
    crate::onvif::discovery::Dispatcher<FailRecv, ZeroEntropy, SysNow>,
    Vec<crate::onvif::discovery::EndpointHandle>,
) {
    use crate::onvif::discovery::{
        Config as DiscConfig, Dispatcher, DispatcherConfig, EndpointReference, Interface,
        ServiceAddress,
    };
    let d_cfg = DispatcherConfig::new(vec![
        DiscConfig::new(
            EndpointReference::parse(uuid).unwrap(),
            vec![],
            vec![Interface {
                addr: std::net::Ipv4Addr::LOCALHOST.into(),
                prefix_len: 8,
                index: 0,
            }],
            ServiceAddress {
                port: 8080,
                path: "/onvif/device_service".into(),
            },
        )
        .unwrap(),
    ])
    .unwrap();
    Dispatcher::new(d_cfg, ZeroEntropy, FailRecv, SysNow)
}

#[tokio::test]
async fn shared_discovery_helper_covers_fatal_error_and_config_rejections() {
    use crate::onvif::discovery::{Entropy, Error as DiscError, Transport};

    let (dispatcher, mut handles) =
        failing_dispatcher("urn:uuid:00000000-0000-4000-8000-000000000099");
    let cfg_slot = test_cfg();
    let source = SonySource::new(super::simulator::Simulator::new(jpeg(64, 48)).unwrap());
    let slot = crate::supervisor::PreparedSlot::new("cam-0", source, &cfg_slot, None)
        .with_discovery_handle(handles.pop().unwrap())
        .with_ephemeral_listeners(crate::supervisor::ephemeral_ports().0);
    let err = super::run_with_shared_discovery(
        vec![slot],
        Box::pin(std::future::pending()),
        &mut Vec::new(),
        Some(dispatcher),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, Error::Runtime(crate::supervisor::RunError::Discovery)),
        "{err:?}"
    );

    // Duplicate endpoint UUIDs rejected by `prepare_shared_discovery` before binding UDP.
    let mut cfg_a = test_cfg();
    let mut cfg_b = test_cfg();
    cfg_b.endpoint_uuid = cfg_a.endpoint_uuid;
    cfg_a.interface = Some("synthetic-absent-interface".into());
    cfg_b.interface = Some("synthetic-absent-interface".into());
    let mut opts = options(Command::Run, std::path::Path::new("unused.toml"));
    opts.no_discovery = false;
    FailRecv
        .send(0, "127.0.0.1:9".parse().unwrap(), b"")
        .unwrap();
    assert_eq!(ZeroEntropy.next_u64(), 0);
    let panicked = tokio::task::spawn_blocking(|| -> Result<(), DiscError> {
        panic!("synthetic dispatcher panic")
    })
    .await;
    assert!(matches!(
        super::finish_dispatcher_join(panicked),
        Err(Error::Runtime(crate::supervisor::RunError::Worker))
    ));
    let mut cfg_bind = test_cfg();
    cfg_bind.interface = Some("synthetic-absent-interface".into());
    assert!(matches!(
        super::prepare_shared_discovery_with(&[cfg_bind], &opts, if_addrs::get_if_addrs, |_| Err(
            DiscError::Io(std::io::Error::other("synthetic bind failure"))
        ),),
        Err(Error::Runtime(crate::supervisor::RunError::Discovery))
    ));
    assert!(matches!(
        super::map_dispatcher_error(&crate::onvif::discovery::DispatcherError::Config(
            crate::onvif::discovery::ConfigError::TooManyInterfaces,
        )),
        Error::Interface
    ));
    let logs = crate::supervisor::testing::LogCapture::new();
    let dup_res = tracing::dispatcher::with_default(&logs.dispatch(), || {
        super::prepare_shared_discovery(&[cfg_a.clone(), cfg_b], &opts, if_addrs::get_if_addrs)
    });
    assert!(matches!(
        dup_res,
        Err(Error::Runtime(crate::supervisor::RunError::Discovery))
    ));
    let log_text = logs.text();
    assert!(log_text.contains("discovery_config_rejected"), "{log_text}");
    assert!(log_text.contains("duplicate_endpoint"), "{log_text}");
    assert!(
        !log_text.contains(&cfg_a.endpoint_uuid.to_string()),
        "{log_text}"
    );
}

#[test]
fn map_dispatcher_error_logs_static_categories_only() {
    use crate::onvif::discovery::{ConfigError, DispatcherError};
    for (err, expected) in [
        (DispatcherError::NoEndpoints, "no_endpoints"),
        (DispatcherError::TooManyEndpoints, "too_many_endpoints"),
        (
            DispatcherError::Config(ConfigError::DescriptionTooLarge(1500)),
            "description_too_large",
        ),
        (
            DispatcherError::Config(ConfigError::InvalidScope("synthetic-invalid-scope".into())),
            "invalid_config",
        ),
    ] {
        let logs = crate::supervisor::testing::LogCapture::new();
        let mapped = tracing::dispatcher::with_default(&logs.dispatch(), || {
            super::map_dispatcher_error(&err)
        });
        assert!(matches!(
            mapped,
            Error::Runtime(crate::supervisor::RunError::Discovery)
        ));
        let text = logs.text();
        assert!(text.contains(expected), "{text}");
        assert!(!text.contains("synthetic-invalid-scope"), "{text}");
    }
}

#[tokio::test]
async fn shared_discovery_failure_is_not_masked_by_slot_failure() {
    // When both a slot and the shared dispatcher fail, log `discovery_failed` and return
    // `RunError::Discovery` rather than letting the slot error mask the process-wide failure.
    let (dispatcher_both, mut handles_both) =
        failing_dispatcher("urn:uuid:00000000-0000-4000-8000-00000000009a");
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let mut cfg_fail_slot = test_cfg();
    cfg_fail_slot.rtsp_address = "127.0.0.1".parse().unwrap();
    cfg_fail_slot.rtsp_port = occupied.local_addr().unwrap().port();
    let fail_slot_source = SonySource::new(super::simulator::Simulator::new(jpeg(64, 48)).unwrap());
    let fail_slot =
        crate::supervisor::PreparedSlot::new("cam-fail", fail_slot_source, &cfg_fail_slot, None)
            .with_discovery_handle(handles_both.pop().unwrap());
    let logs = crate::supervisor::testing::LogCapture::new();
    let mut out_both = Vec::new();
    let err_both = tracing::Instrument::instrument(
        super::run_with_shared_discovery(
            vec![fail_slot],
            Box::pin(std::future::pending()),
            &mut out_both,
            Some(dispatcher_both),
        ),
        tracing::info_span!("both_fail"),
    );
    let err_both = tracing::instrument::WithSubscriber::with_subscriber(err_both, logs.dispatch())
        .await
        .unwrap_err();
    assert!(
        matches!(
            err_both,
            Error::Runtime(crate::supervisor::RunError::Discovery)
        ),
        "{err_both:?}"
    );
    let log_text = logs.text();
    assert!(log_text.contains("discovery_failed"), "{log_text}");
    assert!(log_text.contains("slot_failed"), "{log_text}");
    drop(occupied);
}

#[tokio::test]
async fn multi_camera_run_rejects_non_regular_and_oversized_simulator_jpegs() {
    let dir = tempfile::tempdir().unwrap();
    let live_path = dir.path().join("live.toml");
    let live_toml = format!(
        "{}{}",
        slot_toml_block(
            "live-usb",
            23,
            config::CameraBackend::Usb,
            "usb_port = \"1-1\"\n",
            "",
            "",
        ),
        slot_toml_block(
            "live-v4l2",
            24,
            config::CameraBackend::V4l2,
            "usb_port = \"1-2\"\npixel_format = \"mjpeg\"\n",
            "",
            "",
        ),
    );
    write_protected_toml(&live_path, &live_toml);
    let live_cfg = config::ValidatedProcessConfig::load(&live_path).unwrap();

    let mut bad_sim = options(Command::Run, &live_path);
    bad_sim.simulate = Some(dir.path().to_owned());
    let err = run_multi_expect_err(&live_cfg, &bad_sim, None, if_addrs::get_if_addrs).await;
    assert!(matches!(err, Error::Simulator), "{err:?}");

    let oversize_multi = dir.path().join("oversize_multi.jpg");
    std::fs::File::create(&oversize_multi)
        .unwrap()
        .set_len(crate::transport::v4l2::V4L2_MAX_FRAME_BYTES as u64 + 1)
        .unwrap();
    bad_sim.simulate = Some(oversize_multi);
    let err = run_multi_expect_err(&live_cfg, &bad_sim, None, if_addrs::get_if_addrs).await;
    assert!(matches!(err, Error::Simulator), "{err:?}");
}

#[tokio::test]
async fn v4l2_simulated_run_reaches_runtime_and_shuts_down() {
    let dir = tempfile::tempdir().unwrap();
    let jpeg_path = dir.path().join("synthetic.jpg");
    std::fs::write(&jpeg_path, jpeg(32, 32)).unwrap();
    let mut cfg = test_cfg();
    cfg.camera_backend = config::CameraBackend::V4l2;
    cfg.camera.pixel_format = config::V4l2PixelFormat::Nv12;
    cfg.camera.width = Some(640);
    cfg.camera.height = Some(480);
    let mut opts = options(Command::Run, &dir.path().join("synthetic.toml"));
    opts.simulate = Some(jpeg_path.clone());
    let source = super::v4l2::simulate_source(&jpeg_path, &cfg).unwrap();
    let ready = tokio::sync::Notify::new();
    let mut out = ReadyOutput(Vec::new(), &ready);
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        crate::supervisor::with_ephemeral_listeners(
            crate::supervisor::ephemeral_ports().0,
            command_until(source, &cfg, &opts, &mut out, Box::pin(ready.notified())),
        ),
    )
    .await
    .unwrap()
    .unwrap();
    let text = String::from_utf8(out.0).unwrap();
    assert!(text.contains("Listening for RTSP and ONVIF"), "{text}");
    assert!(
        text.contains("Serving authenticated RTSP and ONVIF"),
        "{text}"
    );
}

#[test]
fn v4l2_dispatches_cameras_probe_doctor_and_simulation_without_hardware() {
    use crate::transport::v4l2::SimV4l2Bus;

    let dir = tempfile::tempdir().unwrap();
    let v4l2_path = dir.path().join("v4l2.toml");
    let mut cfg = test_cfg();
    cfg.camera_backend = config::CameraBackend::V4l2;
    cfg.create(&v4l2_path).unwrap();

    let jpeg_bytes = jpeg(32, 32);
    let empty_sys = dir.path().join("empty-sys");
    let empty_dev = dir.path().join("empty-dev");
    std::fs::create_dir_all(&empty_sys).unwrap();
    std::fs::create_dir_all(&empty_dev).unwrap();

    // Non-Linux fails closed with V4l2UnsupportedOnPlatform when not simulating.
    #[cfg(not(target_os = "linux"))]
    {
        for command in [
            Command::Probe,
            Command::Doctor,
            Command::Run,
            Command::Cameras {
                describe: false,
                backend: None,
            },
        ] {
            let mut out = Vec::new();
            let error = execute(Ok(options(command, &v4l2_path)), &mut out).unwrap_err();
            assert!(
                matches!(error, Error::V4l2UnsupportedOnPlatform),
                "{error:?}"
            );
            assert_eq!(String::from_utf8(out).unwrap(), "");
        }
    }

    // Injected simulated V4L2 bus exercises `cameras`, `probe`, `doctor`, and `doctor --report`
    // without touching `/sys` or `/dev/video*` on any platform.
    let sim_v4l2 = |opts: Options| {
        let bus = SimV4l2Bus::brio_4k_usb2();
        bus.set_mjpeg_payload(&std::sync::Arc::from(jpeg_bytes.clone()), (32, 32));
        let mut out = Vec::new();
        let res =
            execute_doctor_retrying_ports(&cfg, &v4l2_path, opts, &mut out, &mut |opts, out| {
                super::execute_using(
                    Ok(opts),
                    out,
                    Ok(v4l2_path.clone()),
                    &mut crate::service::Manager::new_instance,
                    &super::icc::launch,
                    &super::dispatch_nusb,
                    &|options, cfg, out| {
                        super::v4l2::dispatch_runtime_with_roots(
                            options,
                            cfg,
                            out,
                            tokio::runtime::Builder::new_current_thread()
                                .enable_all()
                                .build(),
                            bus.clone(),
                            &empty_sys,
                            &empty_dev,
                        )
                    },
                )
            });
        (res, String::from_utf8(out).unwrap())
    };

    let (res, text) = sim_v4l2(options(
        Command::Cameras {
            describe: false,
            backend: Some(config::CameraBackend::V4l2),
        },
        &v4l2_path,
    ));
    res.unwrap();
    assert!(text.contains("046d:085e"), "{text}");
    assert!(!text.contains("BRIO-SYNTH-0001"), "{text}");

    let (res, text) = sim_v4l2(options(Command::Probe, &v4l2_path));
    res.unwrap();
    assert!(text.contains("Camera: V4L2 UVC"), "{text}");

    let mut report_opts = options(Command::Doctor, &v4l2_path);
    report_opts.report = true;
    let (res, report_text) = sim_v4l2(report_opts);
    res.unwrap();
    assert!(report_text.contains("backend: v4l2\n"), "{report_text}");
    assert!(
        report_text.contains("v4l2_host_check: ok\n"),
        "{report_text}"
    );
    assert!(
        report_text.contains("protocol: V4L2 UVC\n"),
        "{report_text}"
    );
    assert!(
        report_text.contains("capability_live_view: true\n"),
        "{report_text}"
    );
}

#[test]
fn v4l2_simulation_runs_against_brio_4k_with_config_or_backend_override() {
    let dir = tempfile::tempdir().unwrap();
    let v4l2_path = dir.path().join("v4l2.toml");
    let mut cfg = test_cfg();
    cfg.camera_backend = config::CameraBackend::V4l2;
    cfg.create(&v4l2_path).unwrap();
    let jpeg_path = dir.path().join("synthetic.jpg");
    std::fs::write(&jpeg_path, jpeg(32, 32)).unwrap();

    // `camera_backend = "v4l2"` + `--simulate JPEG` runs against the portable Brio 4K simulator.
    let mut sim_opts = options(Command::Probe, &v4l2_path);
    sim_opts.simulate = Some(jpeg_path.clone());
    let mut sim_out = Vec::new();
    execute(Ok(sim_opts), &mut sim_out).unwrap();
    assert!(
        String::from_utf8(sim_out)
            .unwrap()
            .contains("Camera: V4L2 UVC")
    );

    // `--simulate JPEG --backend v4l2` overrides a `usb` config to run the Brio 4K simulator.
    let usb_path = dir.path().join("usb.toml");
    let usb_cfg = test_cfg();
    usb_cfg.create(&usb_path).unwrap();
    let mut override_opts = options(Command::Doctor, &usb_path);
    override_opts.simulate = Some(jpeg_path.clone());
    override_opts.backend = Some(config::CameraBackend::V4l2);
    let mut override_out = Vec::new();
    execute_doctor_retrying_ports(
        &usb_cfg,
        &usb_path,
        override_opts.clone(),
        &mut override_out,
        &mut |opts, out| execute(Ok(opts), out),
    )
    .unwrap();
    assert!(
        String::from_utf8(override_out)
            .unwrap()
            .contains("Camera: V4L2 UVC")
    );

    std::fs::write(&jpeg_path, b"not jpeg").unwrap();
    assert!(matches!(
        execute(Ok(override_opts.clone()), &mut Vec::new()),
        Err(Error::Simulator)
    ));
    std::fs::remove_file(jpeg_path).unwrap();
    assert!(matches!(
        execute(Ok(override_opts), &mut Vec::new()),
        Err(Error::Io(_))
    ));
}

fn create_synthetic_brio_sys_dev(
    dir: &std::path::Path,
) -> (std::path::PathBuf, std::path::PathBuf) {
    let sys = dir.join("sys");
    let dev = dir.join("dev");
    let usb_dev = sys.join("devices/pci0/usb2/2-1");
    let usb_iface = usb_dev.join("2-1:1.0");
    let uvc_drv = sys.join("bus/usb/drivers/uvcvideo");
    std::fs::create_dir_all(&usb_iface).unwrap();
    std::fs::create_dir_all(usb_dev.join("power")).unwrap();
    std::fs::create_dir_all(&uvc_drv).unwrap();
    std::fs::create_dir_all(sys.join("class/video4linux/video0")).unwrap();
    std::fs::create_dir_all(&dev).unwrap();
    std::fs::write(usb_dev.join("idVendor"), b"046d\n").unwrap();
    std::fs::write(usb_dev.join("idProduct"), b"085e\n").unwrap();
    std::fs::write(usb_dev.join("speed"), b"480\n").unwrap();
    std::fs::write(usb_dev.join("power/control"), b"auto\n").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&uvc_drv, usb_iface.join("driver")).unwrap();
        std::os::unix::fs::symlink(&usb_iface, sys.join("class/video4linux/video0/device"))
            .unwrap();
    }
    std::fs::write(dev.join("video0"), b"").unwrap();
    (sys, dev)
}

fn run_v4l2_with_roots(
    cfg: &Config, config_path: &std::path::Path, sys: &std::path::Path, dev: &std::path::Path,
    bus: &crate::transport::v4l2::SimV4l2Bus, opts: Options, out: &mut Vec<u8>,
) -> Result<(), Error> {
    execute_doctor_retrying_ports(cfg, config_path, opts, out, &mut |opts, out| {
        super::execute_using(
            Ok(opts),
            out,
            Ok(config_path.to_path_buf()),
            &mut crate::service::Manager::new_instance,
            &super::icc::launch,
            &super::dispatch_nusb,
            &|o, c, w| {
                super::v4l2::dispatch_runtime_with_roots(
                    o,
                    c,
                    w,
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build(),
                    bus.clone(),
                    sys,
                    dev,
                )
            },
        )
    })
}

#[test]
fn v4l2_doctor_human_runs_host_diagnostics_and_camera_checks() {
    use crate::transport::v4l2::SimV4l2Bus;

    let dir = tempfile::tempdir().unwrap();
    let v4l2_path = dir.path().join("v4l2.toml");
    let mut cfg = test_cfg();
    cfg.camera_backend = config::CameraBackend::V4l2;
    cfg.camera.pixel_format = config::V4l2PixelFormat::Yuyv;
    cfg.create(&v4l2_path).unwrap();
    // Synthetic injected sys_root and dev_root: never touches host `/sys` or `/dev`.
    let (sys, dev) = create_synthetic_brio_sys_dev(dir.path());

    let sim_bus = SimV4l2Bus::brio_4k_usb2();
    let mut doc_out = Vec::new();
    let doc_opts = options(Command::Doctor, &v4l2_path);
    run_v4l2_with_roots(
        &cfg,
        &v4l2_path,
        &sys,
        &dev,
        &sim_bus,
        doc_opts.clone(),
        &mut doc_out,
    )
    .unwrap();
    let doc_text = String::from_utf8(doc_out).unwrap();
    assert!(
        doc_text.contains("V4L2 host check: 1 video node(s) (1 accessible"),
        "{doc_text}"
    );
    assert!(doc_text.contains("usb_speed=480Mbps"), "{doc_text}");
    assert!(doc_text.contains("power_control=auto"), "{doc_text}");
    assert!(doc_text.contains("Camera: V4L2 UVC"), "{doc_text}");

    // Sink write failure propagates `Error::Io`.
    let mut full: &mut [u8] = &mut [];
    assert!(matches!(
        super::v4l2::dispatch_runtime_with_roots(
            &doc_opts,
            &cfg,
            &mut full,
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build(),
            sim_bus,
            &sys,
            &dev,
        ),
        Err(Error::Io(_))
    ));
}

#[test]
fn v4l2_doctor_report_emits_host_counts_and_camera_summary() {
    use crate::transport::v4l2::SimV4l2Bus;

    let dir = tempfile::tempdir().unwrap();
    let v4l2_path = dir.path().join("v4l2.toml");
    let mut cfg = test_cfg();
    cfg.camera_backend = config::CameraBackend::V4l2;
    cfg.camera.pixel_format = config::V4l2PixelFormat::Yuyv;
    cfg.create(&v4l2_path).unwrap();
    let (sys, dev) = create_synthetic_brio_sys_dev(dir.path());

    let sim_bus = SimV4l2Bus::brio_4k_usb2();
    let mut report_opts = options(Command::Doctor, &v4l2_path);
    report_opts.report = true;
    let mut report_out = Vec::new();
    run_v4l2_with_roots(
        &cfg,
        &v4l2_path,
        &sys,
        &dev,
        &sim_bus,
        report_opts.clone(),
        &mut report_out,
    )
    .unwrap();
    let report_text = String::from_utf8(report_out).unwrap();
    assert!(report_text.contains("backend: v4l2\n"), "{report_text}");
    assert!(
        report_text.contains("v4l2_host_check: ok\n"),
        "{report_text}"
    );
    assert!(
        report_text.contains("v4l2_video_nodes: 1\n"),
        "{report_text}"
    );
    assert!(
        report_text.contains("v4l2_accessible_nodes: 1\n"),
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
    assert!(
        report_text.contains("protocol: V4L2 UVC\n"),
        "{report_text}"
    );
    assert!(report_text.contains("frame: 640 x 480\n"), "{report_text}");

    // When no camera is present, `doctor --report` retains host counts and finishes with `no_camera`.
    let mut missing_out = Vec::new();
    assert!(matches!(
        run_v4l2_with_roots(
            &cfg,
            &v4l2_path,
            &sys,
            &dev,
            &SimV4l2Bus::new(),
            report_opts,
            &mut missing_out,
        ),
        Err(Error::Report("no_camera"))
    ));
    let missing_text = String::from_utf8(missing_out).unwrap();
    assert!(
        missing_text.contains("v4l2_video_nodes: 1\n"),
        "{missing_text}"
    );
    assert!(
        missing_text.ends_with("Error: no_camera\n"),
        "{missing_text}"
    );
}

#[test]
fn cameras_supports_backend_override_and_missing_default_config() {
    use crate::transport::usb::bus::fakes::FakeBus;

    let dir = tempfile::tempdir().unwrap();
    let v4l2_path = dir.path().join("v4l2.toml");
    let mut cfg = test_cfg();
    cfg.camera_backend = config::CameraBackend::V4l2;
    cfg.create(&v4l2_path).unwrap();
    let missing_default = dir.path().join("does-not-exist.toml");

    let run_cameras = |backend, config_path, default_path| {
        let mut out = Vec::new();
        let res = super::execute_using(
            Ok(Options {
                command: Command::Cameras {
                    describe: false,
                    backend,
                },
                config: config_path,
                simulate: None,
                backend: None,
                no_discovery: false,
                report: false,
            }),
            &mut out,
            Ok(default_path),
            &mut crate::service::Manager::new_instance,
            &super::icc::launch,
            &|options, cfg, out| {
                super::dispatch_runtime(
                    options,
                    cfg,
                    out,
                    tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build(),
                    FakeBus::with_camera(0x0c34),
                )
            },
            &super::v4l2::dispatch_native,
        );
        (res, String::from_utf8(out).unwrap())
    };

    let (res, text) = run_cameras(None, None, missing_default.clone());
    res.unwrap();
    assert!(text.contains("054c:0c34"), "{text}");

    let (res, text) = run_cameras(
        Some(config::CameraBackend::Usb),
        Some(v4l2_path.clone()),
        missing_default.clone(),
    );
    res.unwrap();
    assert!(text.contains("Detected cameras: 1"), "{text}");

    let (res, text) = run_cameras(Some(config::CameraBackend::Usb), None, v4l2_path);
    res.unwrap();
    assert!(text.contains("Detected cameras: 1"), "{text}");

    let (res, _) = run_cameras(
        Some(config::CameraBackend::Usb),
        Some(missing_default.clone()),
        missing_default,
    );
    assert!(matches!(res, Err(Error::Config(_))), "{res:?}");

    let bad_default = dir.path().join("bad.toml");
    test_cfg().create(&bad_default).unwrap();
    std::fs::write(&bad_default, "not = [valid toml").unwrap();
    let (res, _) = run_cameras(None, None, bad_default);
    assert!(matches!(res, Err(Error::Config(_))), "{res:?}");
}

#[tokio::test]
async fn diagnostics_support_non_sony_camera_sources_with_raw_frames() {
    use crate::supervisor::testing::{FakeCamera, FakeSource, grey8_payload, yuyv_payload};

    let streams = config::Streams {
        frame_rate: 15,
        bitrate: 200_000,
        h264: true,
        mjpeg: true,
        ..config::Streams::default()
    };

    // probe_source with negotiated_format = Some(...)
    let mut out = Vec::new();
    diagnostics::probe_source(
        FakeSource::new(vec![FakeCamera::new(vec![yuyv_payload(64, 48)])]),
        &mut out,
    )
    .await
    .unwrap();
    let probe_text = String::from_utf8(out).unwrap();
    assert!(probe_text.contains("Camera: V4L2\n"), "{probe_text}");
    assert!(
        probe_text.contains("Format: 64x48 YUYV @ 30fps\n"),
        "{probe_text}"
    );
    assert!(
        probe_text.contains("Capabilities: live_view=true still_capture=false telemetry=false"),
        "{probe_text}"
    );

    // doctor_source with negotiated_format = None and raw Grey8 340x340 (auto-aligned to 336x336)
    let mut cam_no_fmt = FakeCamera::new(vec![grey8_payload(340, 340)]);
    cam_no_fmt.negotiated_format = None;
    let mut out = Vec::new();
    diagnostics::doctor_source(FakeSource::new(vec![cam_no_fmt]), &streams, &mut out)
        .await
        .unwrap();
    let doctor_text = String::from_utf8(out).unwrap();
    assert!(doctor_text.contains("Camera: V4L2\n"), "{doctor_text}");
    assert!(!doctor_text.contains("Format:"), "{doctor_text}");

    // Exercise every write failure position on non-Sony report() output.
    for len in 0..probe_text.len() {
        let mut sink = vec![0; len];
        let mut writer = sink.as_mut_slice();
        assert!(
            diagnostics::probe_source(
                FakeSource::new(vec![FakeCamera::new(vec![yuyv_payload(64, 48)])]),
                &mut writer,
            )
            .await
            .is_err()
        );
    }
}

#[tokio::test]
async fn doctor_report_supports_non_sony_raw_frames_and_close_failures() {
    use crate::supervisor::CameraError;
    use crate::supervisor::testing::{FakeCamera, FakeSource, grey8_payload, yuyv_payload};

    let streams = config::Streams {
        frame_rate: 15,
        bitrate: 200_000,
        h264: true,
        mjpeg: true,
        ..config::Streams::default()
    };

    // doctor_report_source emits allowlisted non-Sony schema with raw frame dimensions.
    let mut report_out = Vec::new();
    diagnostics::doctor_report_source(
        FakeSource::new(vec![FakeCamera::new(vec![grey8_payload(340, 340)])]),
        &streams,
        &mut report_out,
    )
    .await
    .unwrap();
    let report_text = String::from_utf8(report_out).unwrap();
    assert!(report_text.contains("protocol: V4L2\n"), "{report_text}");
    assert!(
        report_text.contains("capability_live_view: true\n"),
        "{report_text}"
    );
    assert!(
        report_text.contains("capability_still_capture: false\n"),
        "{report_text}"
    );
    assert!(
        report_text.contains("capability_telemetry: false\n"),
        "{report_text}"
    );
    assert!(report_text.contains("frame: 340 x 340\n"), "{report_text}");

    // Exercise write failure on non-Sony doctor_report_source.
    for len in 0..report_text.len() {
        let mut sink = vec![0; len];
        let mut writer = sink.as_mut_slice();
        assert!(
            diagnostics::doctor_report_source(
                FakeSource::new(vec![FakeCamera::new(vec![grey8_payload(340, 340)])]),
                &streams,
                &mut writer,
            )
            .await
            .is_err()
        );
    }

    // Non-Sony close failure after a valid raw frame reports CloseFailed (and preserves frame).
    let mut close_fail = FakeCamera::new(vec![yuyv_payload(64, 48)]);
    close_fail.close_error = Some(CameraError::Transport("close_failed"));
    let mut err_out = Vec::new();
    let err = diagnostics::doctor_report_source(
        FakeSource::new(vec![close_fail]),
        &streams,
        &mut err_out,
    )
    .await
    .unwrap_err();
    assert!(matches!(
        err,
        Error::FirstFrame(FirstFrameCause::CloseFailed)
    ));
    let err_text = String::from_utf8(err_out).unwrap();
    assert!(err_text.contains("frame: 64 x 48\n"), "{err_text}");

    // Failure after handshake (before any frame) reports observations without a `frame:` line,
    // and probing a V300 Sony body reports `protocol V300`.
    let no_lv = sony_camera(SonySimConfig {
        live_view: LiveViewMode::Unsupported,
        ..SonySimConfig::default()
    });
    let mut no_lv_out = Vec::new();
    let err = diagnostics::doctor_report(Factory::new(vec![no_lv]), &streams, &mut no_lv_out)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        Error::FirstFrame(FirstFrameCause::LiveViewUnavailable)
    ));
    let no_lv_text = String::from_utf8(no_lv_out).unwrap();
    assert!(no_lv_text.contains("protocol: V"), "{no_lv_text}");
    assert!(!no_lv_text.contains("frame:"), "{no_lv_text}");

    let v300 = sony_camera(SonySimConfig {
        max_version: 300,
        warmup_reads: 0,
        live_view_jpeg: jpeg(32, 32),
        ..SonySimConfig::default()
    });
    let mut v300_out = Vec::new();
    diagnostics::probe(Factory::new(vec![v300]), &mut v300_out)
        .await
        .unwrap();
    assert!(
        String::from_utf8(v300_out)
            .unwrap()
            .contains("Camera: PC Remote; protocol V300")
    );
}
