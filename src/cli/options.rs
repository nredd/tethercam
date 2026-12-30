//! A small total command parser. Unknown argument contents are never echoed to diagnostics.
//!
//! References:
//! - `docs/architecture.md`, security model

use std::ffi::OsString;
use std::path::PathBuf;

use thiserror::Error;

/// Subcommand operation under `tethercam detect`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum DetectAction {
    /// Verify a local `.onnx` model file and print a ready-to-paste `[detect]` snippet.
    VerifyModel {
        /// Local path to the `.onnx` model file.
        path: PathBuf,
        /// Model architecture and input resolution.
        format: crate::config::DetectModelFormat,
    },
}

/// Foreground CLI operation.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Command {
    /// Show the version.
    Version,
    /// Show help.
    Help,
    /// Publish or load owner-only credentials and identity.
    Setup,
    /// Inspect the selected camera without starting listeners.
    Probe,
    /// Serve until interrupted.
    Run,
    /// Check clock, ports, permissions and camera readiness.
    Doctor,
    /// Query the running service's authenticated `/tethercam/status` endpoint.
    Status,
    /// List the cameras the selected backend can see, so one can be selected explicitly.
    Cameras {
        /// Also open each listed `ImageCaptureCore` device read-only to read its `DeviceInfo`
        /// make and model. Opt-in: it can raise a trust prompt on a phone.
        describe: bool,
        /// Optional explicit backend override (`--backend usb|icc|v4l2`). Defaults to the
        /// configured `camera_backend`, or `usb` when no configuration file exists.
        backend: Option<crate::config::CameraBackend>,
    },
    /// Manage a native service without touching a camera.
    Service {
        /// Requested lifecycle operation.
        action: crate::service::Action,
        /// Select Linux's unprivileged user manager; macOS is always per-user.
        user: bool,
        /// Optional per-instance `systemd` unit identifier (`tethercam@<name>.service`).
        instance: Option<String>,
    },
    /// Inspect or verify local object-detection assets without touching a camera.
    Detect {
        /// Requested detection subcommand.
        action: DetectAction,
    },
}

/// Validated CLI syntax. Paths preserve non-UTF-8 OS strings.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Options {
    /// Foreground operation.
    pub command: Command,
    /// Explicit configuration path, otherwise the platform default.
    pub config: Option<PathBuf>,
    /// Explicit synthetic JPEG source instead of any real USB/V4L2 access.
    pub simulate: Option<PathBuf>,
    /// Optional explicit backend override alongside `--simulate` (`--backend usb|icc|v4l2`).
    pub backend: Option<crate::config::CameraBackend>,
    /// Suppress multicast announcements, without disabling authenticated endpoints.
    pub no_discovery: bool,
    /// Emit the privacy-preserving doctor support report.
    pub report: bool,
}

/// Syntax error with no attacker-controlled text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum ParseError {
    /// Unknown subcommand/option, duplicate option or illegal option combination.
    #[error("invalid arguments; use --help")]
    Invalid,
    /// An option requiring a path has none.
    #[error("missing option path; use --help")]
    MissingPath,
}

impl Options {
    /// Parse arguments excluding the executable. Every argument sequence has a typed result.
    ///
    /// # Errors
    /// Rejects unknown/duplicate arguments and missing paths. Only six distinct options
    /// exist, so parsing stops after at most eleven arguments even for an infinite iterator.
    pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Self, ParseError> {
        let mut args = args.into_iter();
        let first = args.next();
        let command = match first.as_deref().map(std::ffi::OsStr::to_str) {
            None | Some(Some("--version" | "-V")) => {
                return if args.next().is_none() {
                    Ok(bare_options(Command::Version))
                } else {
                    Err(ParseError::Invalid)
                };
            }
            Some(Some("--help" | "-h")) => {
                return if args.next().is_none() {
                    Ok(help_options())
                } else {
                    Err(ParseError::Invalid)
                };
            }
            Some(Some("setup")) => Command::Setup,
            Some(Some("probe")) => Command::Probe,
            Some(Some("run")) => Command::Run,
            Some(Some("doctor")) => Command::Doctor,
            Some(Some("status")) => Command::Status,
            Some(Some("cameras")) => Command::Cameras {
                describe: false,
                backend: None,
            },
            Some(Some("service")) => return service(&mut args),
            Some(Some("detect")) => return detect(&mut args),
            _ => return Err(ParseError::Invalid),
        };
        let mut options = bare_options(command);
        let mut saw_option = false;
        while let Some(arg) = args.next() {
            match (arg.to_str(), &mut options.command) {
                (Some("--help" | "-h"), _) if !saw_option && args.next().is_none() => {
                    return Ok(help_options());
                }
                (Some("--config"), _) if options.config.is_none() => {
                    options.config = Some(path(&mut args)?);
                }
                (Some("--simulate"), Command::Probe | Command::Doctor | Command::Run)
                    if options.simulate.is_none() =>
                {
                    options.simulate = Some(path(&mut args)?);
                }
                (Some("--no-discovery"), Command::Run) if !options.no_discovery => {
                    options.no_discovery = true;
                }
                (Some("--report"), Command::Doctor) if !options.report => {
                    options.report = true;
                }
                (Some("--describe"), Command::Cameras { describe, .. }) if !*describe => {
                    *describe = true;
                }
                (Some("--backend"), Command::Cameras { backend, .. }) if backend.is_none() => {
                    *backend = Some(parse_backend(&mut args)?);
                }
                (Some("--backend"), Command::Probe | Command::Doctor | Command::Run)
                    if options.backend.is_none() =>
                {
                    options.backend = Some(parse_backend(&mut args)?);
                }
                _ => return Err(ParseError::Invalid),
            }
            saw_option = true;
        }
        if options.backend.is_some() && options.simulate.is_none() {
            return Err(ParseError::Invalid);
        }
        Ok(options)
    }
}

fn parse_backend(
    args: &mut dyn Iterator<Item = OsString>,
) -> Result<crate::config::CameraBackend, ParseError> {
    match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
        Some("usb") => Ok(crate::config::CameraBackend::Usb),
        Some("icc") => Ok(crate::config::CameraBackend::Icc),
        Some("v4l2") => Ok(crate::config::CameraBackend::V4l2),
        _ => Err(ParseError::Invalid),
    }
}

fn bare_options(command: Command) -> Options {
    Options {
        command,
        config: None,
        simulate: None,
        backend: None,
        no_discovery: false,
        report: false,
    }
}

fn help_options() -> Options {
    bare_options(Command::Help)
}

fn service(args: &mut dyn Iterator<Item = OsString>) -> Result<Options, ParseError> {
    use crate::service::Action;
    let first = args.next().ok_or(ParseError::Invalid)?;
    let action = match first.to_str() {
        Some("install") => Action::Install,
        Some("uninstall") => Action::Uninstall,
        Some("status") => Action::Status,
        Some("--help" | "-h") if args.next().is_none() => return Ok(help_options()),
        _ => return Err(ParseError::Invalid),
    };
    let mut user = false;
    let mut instance: Option<String> = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h") if !user && instance.is_none() && args.next().is_none() => {
                return Ok(help_options());
            }
            Some("--user") if !user => {
                user = true;
            }
            Some("--instance") if instance.is_none() => {
                let value = args.next().ok_or(ParseError::Invalid)?;
                let text = value.to_str().ok_or(ParseError::Invalid)?;
                if text.is_empty() || text.starts_with('-') {
                    return Err(ParseError::Invalid);
                }
                crate::service::validate_instance_name(text).map_err(|_| ParseError::Invalid)?;
                instance = Some(text.to_owned());
            }
            _ => return Err(ParseError::Invalid),
        }
    }
    Ok(bare_options(Command::Service {
        action,
        user,
        instance,
    }))
}

fn detect(args: &mut dyn Iterator<Item = OsString>) -> Result<Options, ParseError> {
    let first = args.next().ok_or(ParseError::Invalid)?;
    match first.to_str() {
        Some("--help" | "-h") if args.next().is_none() => return Ok(help_options()),
        Some("verify-model") => {}
        _ => return Err(ParseError::Invalid),
    }
    let mut model_path: Option<PathBuf> = None;
    let mut format: Option<crate::config::DetectModelFormat> = None;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h")
                if model_path.is_none() && format.is_none() && args.next().is_none() =>
            {
                return Ok(help_options());
            }
            Some("--format") if format.is_none() => {
                format = Some(parse_model_format(args)?);
            }
            _ if arg.as_encoded_bytes().starts_with(b"-") => return Err(ParseError::Invalid),
            _ if model_path.is_none() => {
                if arg.is_empty() {
                    return Err(ParseError::MissingPath);
                }
                model_path = Some(PathBuf::from(arg));
            }
            _ => return Err(ParseError::Invalid),
        }
    }
    let path = model_path.ok_or(ParseError::MissingPath)?;
    Ok(Options {
        command: Command::Detect {
            action: DetectAction::VerifyModel {
                path,
                format: format.unwrap_or_default(),
            },
        },
        config: None,
        simulate: None,
        backend: None,
        no_discovery: false,
        report: false,
    })
}

fn parse_model_format(
    args: &mut dyn Iterator<Item = OsString>,
) -> Result<crate::config::DetectModelFormat, ParseError> {
    use crate::config::DetectModelFormat;
    match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
        Some("nanodet_plus_320") => Ok(DetectModelFormat::NanoDetPlus320),
        Some("nanodet_plus_416") => Ok(DetectModelFormat::NanoDetPlus416),
        Some("yolox_nano_416") => Ok(DetectModelFormat::YoloxNano416),
        _ => Err(ParseError::Invalid),
    }
}

fn path(args: &mut dyn Iterator<Item = OsString>) -> Result<PathBuf, ParseError> {
    let path = args.next().ok_or(ParseError::MissingPath)?;
    if path.is_empty() || path.to_string_lossy().starts_with('-') {
        return Err(ParseError::MissingPath);
    }
    Ok(PathBuf::from(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Options, ParseError> {
        Options::parse(args.iter().map(OsString::from))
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
}
