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
            &execute_doctor_retrying_ports(&cfg, &path, options, &mut out, &mut |opts, out| {
                execute(Ok(opts), out)
            })
            .unwrap_err()
        ),
        kind(&Error::Io(std::io::Error::other("synthetic")))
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
        (Error::Io(std::io::Error::other("synthetic-private")), "io"),
        (Error::OnnxUnavailable, "other"),
        (Error::Simulator, "other"),
    ] {
        assert_eq!(super::report_error(&error), category);
    }
    assert!(
        Error::OnnxUnavailable
            .to_string()
            .contains("--features detect-onnx")
    );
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
