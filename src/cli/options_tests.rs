//! Argument syntax and arbitrary-byte totality tests.
//!
//! References:
//! - `docs/architecture.md`, CLI and supervisor contract

use super::options::*;
use proptest::prelude::*;
use std::ffi::OsString;

fn parse(args: &[&str]) -> Result<Options, ParseError> {
    Options::parse(args.iter().map(OsString::from))
}

#[test]
fn commands_and_paths_are_explicit() {
    for (name, command) in [
        ("setup", Command::Setup),
        ("probe", Command::Probe),
        ("run", Command::Run),
        ("doctor", Command::Doctor),
        ("--help", Command::Help),
        ("-h", Command::Help),
        ("--version", Command::Version),
        ("-V", Command::Version),
    ] {
        assert_eq!(parse(&[name]).unwrap().command, command);
    }
    assert_eq!(parse(&[]).unwrap().command, Command::Version);
    let options = parse(&[
        "run",
        "--config",
        "/synthetic/config.toml",
        "--simulate",
        "synthetic.jpg",
        "--no-discovery",
    ])
    .unwrap();
    assert_eq!(options.config, Some("/synthetic/config.toml".into()));
    assert_eq!(options.simulate, Some("synthetic.jpg".into()));
    assert!(options.no_discovery);

    let doctor_sim = parse(&["doctor", "--simulate", "synthetic.jpg"]).unwrap();
    assert_eq!(doctor_sim.command, Command::Doctor);
    assert_eq!(doctor_sim.simulate, Some("synthetic.jpg".into()));
}

#[test]
fn no_discovery_is_run_only() {
    assert!(parse(&["run", "--no-discovery"]).unwrap().no_discovery);
    for args in [
        vec!["probe", "--no-discovery"],
        vec!["doctor", "--no-discovery"],
        vec!["doctor", "--report", "--no-discovery"],
        vec!["setup", "--no-discovery"],
        vec!["cameras", "--no-discovery"],
        vec!["service", "status", "--no-discovery"],
        vec!["detect", "verify-model", "m.onnx", "--no-discovery"],
        vec!["--help", "--no-discovery"],
        vec!["--version", "--no-discovery"],
    ] {
        assert_eq!(parse(&args), Err(ParseError::Invalid), "{args:?}");
    }
}

#[test]
fn subcommands_accept_standalone_help_uniformly() {
    for flag in ["-h", "--help"] {
        for prefix in [
            vec![],
            vec!["setup"],
            vec!["probe"],
            vec!["run"],
            vec!["doctor"],
            vec!["cameras"],
            vec!["service"],
            vec!["service", "install"],
            vec!["service", "uninstall"],
            vec!["service", "status"],
            vec!["detect"],
            vec!["detect", "verify-model"],
        ] {
            let mut args = prefix;
            args.push(flag);
            assert_eq!(parse(&args).unwrap().command, Command::Help, "{args:?}");

            let mut trailing = args;
            trailing.push("extra");
            assert_eq!(parse(&trailing), Err(ParseError::Invalid), "{trailing:?}");
        }
    }
    for args in [
        vec!["--version", "extra"],
        vec!["setup", "--config", "a", "--help"],
        vec!["probe", "--simulate", "a.jpg", "--help"],
        vec!["run", "--no-discovery", "--help"],
        vec!["doctor", "--report", "--help"],
        vec!["cameras", "--describe", "--help"],
        vec!["service", "status", "--user", "--help"],
        vec!["service", "install", "--instance", "cam1", "--help"],
        vec!["service", "status", "--help", "--user"],
    ] {
        assert_eq!(parse(&args), Err(ParseError::Invalid), "{args:?}");
    }
}

#[test]
fn rejects_ambiguous_and_duplicate_syntax() {
    for args in [
        vec!["unknown"],
        vec!["run", "unknown"],
        vec!["run", "--config"],
        vec!["run", "--simulate"],
        vec!["run", "--config", ""],
        vec!["run", "--config", "--help"],
        vec!["run", "--config", "a", "--config", "b"],
        vec!["run", "--simulate", "a", "--simulate", "b"],
        vec!["run", "--no-discovery", "--no-discovery"],
        vec!["--help", "--config", "a"],
        vec!["--version", "--simulate", "a"],
        vec!["--version", "--no-discovery"],
        vec!["setup", "--simulate", "a"],
        vec!["setup", "--no-discovery"],
    ] {
        assert!(parse(&args).is_err(), "{args:?}");
    }
    assert!(Options::parse(std::iter::repeat_with(|| OsString::from("run"))).is_err());
}

#[test]
fn report_is_doctor_only_and_not_repeatable() {
    assert!(parse(&["doctor", "--report"]).unwrap().report);
    for args in [
        vec!["doctor", "--report", "--report"],
        vec!["probe", "--report"],
        vec!["run", "--report"],
        vec!["setup", "--report"],
        vec!["cameras", "--report"],
        vec!["service", "status", "--report"],
        vec!["--help", "--report"],
        vec!["--version", "--report"],
    ] {
        assert_eq!(parse(&args), Err(ParseError::Invalid), "{args:?}");
    }
}

#[test]
fn cameras_takes_config_backend_and_describe() {
    use crate::config::CameraBackend;
    let plain = parse(&["cameras", "--config", "/synthetic/config.toml"]).unwrap();
    assert_eq!(
        plain.command,
        Command::Cameras {
            describe: false,
            backend: None,
        }
    );
    assert_eq!(plain.config, Some("/synthetic/config.toml".into()));
    for args in [
        vec!["cameras", "--describe"],
        vec!["cameras", "--describe", "--config", "a"],
        vec!["cameras", "--config", "a", "--describe"],
    ] {
        let options = parse(&args).unwrap();
        assert_eq!(
            options.command,
            Command::Cameras {
                describe: true,
                backend: None,
            }
        );
    }
    for (name, expected) in [
        ("usb", CameraBackend::Usb),
        ("icc", CameraBackend::Icc),
        ("v4l2", CameraBackend::V4l2),
    ] {
        let options = parse(&["cameras", "--backend", name]).unwrap();
        assert_eq!(
            options.command,
            Command::Cameras {
                describe: false,
                backend: Some(expected),
            }
        );
    }
    let combined = parse(&[
        "cameras",
        "--backend",
        "icc",
        "--describe",
        "--config",
        "/synthetic/config.toml",
    ])
    .unwrap();
    assert_eq!(
        combined.command,
        Command::Cameras {
            describe: true,
            backend: Some(CameraBackend::Icc),
        }
    );
    let sim_v4l2 = parse(&["probe", "--simulate", "frame.jpg", "--backend", "v4l2"]).unwrap();
    assert_eq!(sim_v4l2.command, Command::Probe);
    assert_eq!(
        sim_v4l2.simulate,
        Some(std::path::PathBuf::from("frame.jpg"))
    );
    assert_eq!(sim_v4l2.backend, Some(CameraBackend::V4l2));
    let sim_before = parse(&["run", "--backend", "v4l2", "--simulate", "frame.jpg"]).unwrap();
    assert_eq!(sim_before.command, Command::Run);
    assert_eq!(sim_before.backend, Some(CameraBackend::V4l2));
    assert_eq!(
        parse(&[
            "probe",
            "--simulate",
            "a.jpg",
            "--backend",
            "v4l2",
            "--backend",
            "usb"
        ]),
        Err(ParseError::Invalid)
    );
    for args in [
        vec!["cameras", "--describe", "--describe"],
        vec!["cameras", "--backend"],
        vec!["cameras", "--backend", "unknown"],
        vec!["cameras", "--backend", "usb", "--backend", "v4l2"],
        vec!["cameras", "--simulate", "a"],
        vec!["cameras", "--no-discovery"],
        vec!["run", "--describe"],
        vec!["run", "--backend", "usb"],
        vec!["probe", "--describe"],
        vec!["probe", "--backend", "v4l2"],
        vec!["probe", "--simulate", "a.jpg", "--backend", "unknown"],
        vec!["setup", "--describe"],
        vec!["--help", "--describe"],
        vec!["--version", "--describe"],
    ] {
        assert_eq!(parse(&args), Err(ParseError::Invalid), "{args:?}");
    }
}

#[cfg(unix)]
#[test]
fn non_utf8_commands_fail_and_paths_survive() {
    use std::os::unix::ffi::OsStringExt;
    let invalid = OsString::from_vec(vec![0xff]);
    assert_eq!(Options::parse([invalid.clone()]), Err(ParseError::Invalid));
    assert_eq!(
        Options::parse(["run".into(), invalid.clone()]),
        Err(ParseError::Invalid)
    );
    assert_eq!(
        Options::parse(["run".into(), "--config".into(), invalid.clone()])
            .unwrap()
            .config,
        Some(invalid.into())
    );
}

#[test]
fn service_syntax_is_bounded_and_separate_from_runtime_options() {
    use crate::service::Action;
    for (name, action) in [
        ("install", Action::Install),
        ("uninstall", Action::Uninstall),
        ("status", Action::Status),
    ] {
        for user in [false, true] {
            let mut args = vec!["service", name];
            if user {
                args.push("--user");
            }
            assert_eq!(
                parse(&args).unwrap().command,
                Command::Service {
                    action,
                    user,
                    instance: None,
                }
            );
            let mut with_instance_after = args.clone();
            with_instance_after.extend(["--instance", "cam-1"]);
            assert_eq!(
                parse(&with_instance_after).unwrap().command,
                Command::Service {
                    action,
                    user,
                    instance: Some("cam-1".into()),
                }
            );
        }
        assert_eq!(
            parse(&["service", name, "--instance", "cam_2", "--user"])
                .unwrap()
                .command,
            Command::Service {
                action,
                user: true,
                instance: Some("cam_2".into()),
            }
        );
    }
    for flag in ["-h", "--help"] {
        assert_eq!(parse(&["service", flag]).unwrap().command, Command::Help);
    }
    let long = "a".repeat(65);
    for args in [
        vec!["service"],
        vec!["service", "bad"],
        vec!["service", "--help", "extra"],
        vec!["service", "install", "--user", "--user"],
        vec!["service", "install", "--instance"],
        vec!["service", "install", "--instance", ""],
        vec!["service", "install", "--instance", "-cam"],
        vec!["service", "install", "--instance", "--user"],
        vec!["service", "install", "--instance", "CAM"],
        vec!["service", "install", "--instance", "cam.1"],
        vec!["service", "install", "--instance", "cam/1"],
        vec!["service", "install", "--instance", "cam%1"],
        vec!["service", "install", "--instance", "cam@1"],
        vec!["service", "install", "--instance", "cam 1"],
        vec!["service", "install", "--instance", &long],
        vec!["service", "install", "--instance", "a", "--instance", "b"],
        vec!["service", "install", "--config", "/synthetic/config"],
        vec!["service", "status", "--simulate", "/synthetic.jpg"],
    ] {
        assert_eq!(parse(&args), Err(ParseError::Invalid), "{args:?}");
    }
    assert!(
        Options::parse(
            ["service", "status"]
                .into_iter()
                .map(OsString::from)
                .chain(std::iter::repeat_with(|| OsString::from("--user")))
        )
        .is_err()
    );
    assert!(
        Options::parse(
            ["service", "status"]
                .into_iter()
                .map(OsString::from)
                .chain(std::iter::repeat_with(|| OsString::from("--instance")))
        )
        .is_err()
    );
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        assert!(Options::parse(["service".into(), OsString::from_vec(vec![0xff])]).is_err());
        assert_eq!(
            Options::parse([
                "service".into(),
                "status".into(),
                "--instance".into(),
                OsString::from_vec(vec![0xff]),
            ]),
            Err(ParseError::Invalid)
        );
    }
}

#[test]
fn detect_verify_model_accepts_valid_flags_and_paths() {
    use crate::config::DetectModelFormat;
    for flag in ["-h", "--help"] {
        assert_eq!(parse(&["detect", flag]).unwrap().command, Command::Help);
        assert_eq!(
            parse(&["detect", "verify-model", flag]).unwrap().command,
            Command::Help
        );
    }

    let default_fmt = parse(&["detect", "verify-model", "/synthetic/model.onnx"]).unwrap();
    assert_eq!(
        default_fmt.command,
        Command::Detect {
            action: DetectAction::VerifyModel {
                path: "/synthetic/model.onnx".into(),
                format: DetectModelFormat::NanoDetPlus320,
            },
        }
    );

    for (name, expected) in [
        ("nanodet_plus_320", DetectModelFormat::NanoDetPlus320),
        ("nanodet_plus_416", DetectModelFormat::NanoDetPlus416),
        ("yolox_nano_416", DetectModelFormat::YoloxNano416),
    ] {
        for args in [
            vec!["detect", "verify-model", "m.onnx", "--format", name],
            vec!["detect", "verify-model", "--format", name, "m.onnx"],
        ] {
            assert_eq!(
                parse(&args).unwrap().command,
                Command::Detect {
                    action: DetectAction::VerifyModel {
                        path: "m.onnx".into(),
                        format: expected,
                    },
                }
            );
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let bad_utf8 = OsString::from_vec(vec![0xff]);
        assert_eq!(
            Options::parse(["detect".into(), "verify-model".into(), bad_utf8.clone()])
                .unwrap()
                .command,
            Command::Detect {
                action: DetectAction::VerifyModel {
                    path: std::path::PathBuf::from(bad_utf8),
                    format: DetectModelFormat::NanoDetPlus320,
                },
            }
        );
    }
}

#[test]
fn detect_verify_model_rejects_invalid_and_ambiguous_syntax() {
    for args in [
        vec!["detect", "verify-model"],
        vec!["detect", "verify-model", "--format", "nanodet_plus_416"],
        vec!["detect", "verify-model", ""],
    ] {
        assert_eq!(parse(&args), Err(ParseError::MissingPath), "{args:?}");
    }

    for args in [
        vec!["detect"],
        vec!["detect", "bad"],
        vec!["detect", "--help", "extra"],
        vec!["detect", "verify-model", "--help", "extra"],
        vec!["detect", "verify-model", "m.onnx", "--help"],
        vec![
            "detect",
            "verify-model",
            "--format",
            "nanodet_plus_320",
            "--help",
        ],
        vec!["detect", "verify-model", "a.onnx", "b.onnx"],
        vec!["detect", "verify-model", "m.onnx", "--format"],
        vec!["detect", "verify-model", "m.onnx", "--format", "unknown"],
        vec![
            "detect",
            "verify-model",
            "m.onnx",
            "--format",
            "nanodet_plus_320",
            "--format",
            "yolox_nano_416",
        ],
        vec!["detect", "verify-model", "m.onnx", "--config", "c.toml"],
        vec!["detect", "verify-model", "--unknown", "m.onnx"],
        vec!["detect", "verify-model", "m.onnx", "--report"],
    ] {
        assert_eq!(parse(&args), Err(ParseError::Invalid), "{args:?}");
    }

    assert!(
        Options::parse(
            ["detect", "verify-model"]
                .into_iter()
                .map(OsString::from)
                .chain(std::iter::repeat_with(|| OsString::from("m.onnx")))
        )
        .is_err()
    );
    assert!(
        Options::parse(
            ["detect", "verify-model"]
                .into_iter()
                .map(OsString::from)
                .chain(std::iter::repeat_with(|| OsString::from("--format")))
        )
        .is_err()
    );

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        assert_eq!(
            Options::parse(["detect".into(), OsString::from_vec(vec![0xff])]),
            Err(ParseError::Invalid)
        );
        assert_eq!(
            Options::parse([
                "detect".into(),
                "verify-model".into(),
                OsString::from_vec(vec![b'-', 0xff]),
            ]),
            Err(ParseError::Invalid)
        );
    }
}

#[test]
fn status_accepts_config_and_standalone_help_and_rejects_other_flags() {
    let bare = parse(&["status"]).unwrap();
    assert_eq!(bare.command, Command::Status);
    assert_eq!(bare.config, None);

    let with_cfg = parse(&["status", "--config", "/synthetic/config.toml"]).unwrap();
    assert_eq!(with_cfg.command, Command::Status);
    assert_eq!(with_cfg.config, Some("/synthetic/config.toml".into()));

    for flag in ["-h", "--help"] {
        assert_eq!(parse(&["status", flag]).unwrap().command, Command::Help);
    }

    assert_eq!(parse(&["status", "--config"]), Err(ParseError::MissingPath));
    for args in [
        vec!["status", "--report"],
        vec!["status", "--no-discovery"],
        vec!["status", "--simulate", "synthetic.jpg"],
        vec!["status", "--describe"],
        vec!["status", "--backend", "usb"],
        vec!["status", "--config", "a.toml", "--config", "b.toml"],
        vec!["status", "--config", "a.toml", "--help"],
        vec!["status", "--help", "extra"],
    ] {
        assert_eq!(parse(&args), Err(ParseError::Invalid), "{args:?}");
    }
}

proptest! {
    #[test]
    fn arbitrary_arguments_never_panic(args in proptest::collection::vec(".*", 0..32)) {
        let _ = Options::parse(args.into_iter().map(OsString::from));
    }
}
