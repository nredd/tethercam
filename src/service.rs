//! Explicit native service installation; no operation runs until requested by the operator.
//!
//! References:
//! - <https://www.freedesktop.org/software/systemd/man/latest/systemd.service.html>
//! - <https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html>
//! - <https://www.freedesktop.org/software/systemd/man/latest/sysusers.d.html>
//! - <https://www.freedesktop.org/software/systemd/man/latest/udev.html>
//! - `launchd.plist(5)`, `launchctl(1)` on macOS

#[cfg(unix)]
mod files;
#[cfg(unix)]
mod native;
#[cfg(unix)]
pub use native::Manager;
mod templates;
pub use templates::validate_instance_name;
#[cfg(unix)]
#[cfg(test)]
mod tests;
#[cfg(not(unix))]
mod unsupported;
#[cfg(not(unix))]
pub use unsupported::Manager;

#[cfg(unix)]
use std::path::{Path, PathBuf};

use thiserror::Error;

/// Requested lifecycle operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Publish files, load and enable the service.
    Install,
    /// Stop, unload and remove only matching generated files; retain credentials.
    Uninstall,
    /// Inspect installation and manager state without changing anything.
    Status,
}

/// Service management failures. External command output is deliberately never displayed.
#[derive(Debug, Error)]
pub enum Error {
    /// An OS operation failed.
    #[error("service filesystem/process I/O failed")]
    Io(#[from] std::io::Error),
    /// Path, identity or manager reply cannot be represented safely.
    #[error("unsupported service path, identity or manager reply")]
    Invalid,
    /// A file is unrelated, a symlink, has unsafe permissions or unexpected ownership.
    #[error("service path conflicts with an existing or insecure file; refusing to change it")]
    Conflict,
    /// The eventual service identity cannot traverse or execute the installed program.
    #[error(
        "service executable access rejected; user services need owner access, system services need other read/execute and ancestor traversal permissions"
    )]
    ExecutableAccess,
    /// Native manager rejected an operation or was inaccessible.
    #[error(
        "native service manager rejected the operation; check scope, privileges and manager availability"
    )]
    Manager,
    /// Installation failed while preparing protected persisted credentials.
    #[error("service configuration rejected; check owner-only permissions and syntax")]
    Config(#[from] crate::config::Error),
    /// Unsupported operating system or service mode.
    #[error("services require macOS or Linux; named instances require Linux systemd")]
    Unsupported,
}

/// Observed installation and native manager state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// No owned unit/agent file or registered service exists.
    Absent,
    /// Files exist but the manager has not loaded the service.
    Unloaded,
    /// Registered but not running.
    Inactive,
    /// systemd reports active or launchd reports a running PID.
    Active,
    /// systemd reports a failed unit or a stopped launchd process exited unsuccessfully.
    Failed,
}

impl std::fmt::Display for Status {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(match self {
            Self::Absent => "absent",
            Self::Unloaded => "installed, not loaded",
            Self::Inactive => "inactive",
            Self::Active => "active",
            Self::Failed => "failed",
        })
    }
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Platform {
    Mac,
    Linux,
}

#[cfg(unix)]
struct PlanFile {
    path: PathBuf,
    content: String,
    remove_on_uninstall: bool,
}

#[cfg(unix)]
struct Plan {
    platform: Platform,
    user: bool,
    uid: u32,
    config: PathBuf,
    state_dirs: Vec<PathBuf>,
    binary: PathBuf,
    unit: PathBuf,
    unit_name: String,
    files: Vec<PlanFile>,
    /// Previously shipped bytes still accepted (and migrated) at the same paths.
    legacy: Vec<(PathBuf, String)>,
    uninstall: (PathBuf, String),
    logs: Option<PathBuf>,
}

#[cfg(unix)]
impl Plan {
    fn new(
        platform: Platform, user: bool, uid: u32, home: &Path, binary: &Path,
        instance: Option<&str>,
    ) -> Result<Self, Error> {
        let user = user || platform == Platform::Mac;
        if platform == Platform::Mac && instance.is_some() {
            return Err(Error::Unsupported);
        }
        let instance = instance.map(validate_instance_name).transpose()?;
        if !user && uid != 0 {
            return Err(Error::Manager);
        }
        // ProtectHome deliberately hides home directories from the system account. Require
        // a durable, administrator-installed binary rather than a build in someone's home.
        if !(user || binary.starts_with("/usr") || binary.starts_with("/opt")) {
            return Err(Error::Invalid);
        }
        let (config, state_dirs) = if platform == Platform::Mac {
            (
                home.join("Library/Application Support/tethercam/config.toml"),
                Vec::new(),
            )
        } else if user {
            let config = match instance {
                None => home.join(".config/tethercam/config.toml"),
                Some(name) => home.join(format!(".config/tethercam/{name}/config.toml")),
            };
            (config, Vec::new())
        } else {
            match instance {
                None => (
                    PathBuf::from("/var/lib/tethercam/config.toml"),
                    vec![PathBuf::from("/var/lib/tethercam")],
                ),
                Some(name) => (
                    PathBuf::from(format!("/var/lib/tethercam/{name}/config.toml")),
                    vec![
                        PathBuf::from(format!("/var/lib/tethercam/{name}")),
                        PathBuf::from("/var/lib/tethercam"),
                    ],
                ),
            }
        };
        let logs = (platform == Platform::Mac).then(|| home.join("Library/Logs/tethercam"));
        let unit_name = if platform == Platform::Mac {
            "net.tethercam.agent".to_owned()
        } else {
            match instance {
                None => "tethercam.service".to_owned(),
                Some(name) => format!("tethercam@{name}.service"),
            }
        };
        let unit = if platform == Platform::Mac {
            home.join("Library/LaunchAgents/net.tethercam.agent.plist")
        } else if user {
            home.join(".config/systemd/user").join(&unit_name)
        } else {
            PathBuf::from("/etc/systemd/system").join(&unit_name)
        };
        let template = if let Some(logs) = &logs {
            templates::launchd(binary, &config, logs)?
        } else {
            templates::systemd(binary, &config, user, instance)?
        };
        let uninstall = (unit.with_extension("uninstall"), template.clone());
        let current = template.clone();
        let shared = !user && instance.is_none();
        let mut files = vec![PlanFile {
            path: unit.clone(),
            content: template,
            remove_on_uninstall: true,
        }];
        let mut legacy = Vec::new();
        if !user {
            if instance.is_none() {
                legacy.push((unit.clone(), templates::legacy_systemd(&current)));
            }
            legacy.push((
                "/etc/udev/rules.d/70-tethercam.rules".into(),
                templates::LEGACY_UDEV.into(),
            ));
            files.push(PlanFile {
                path: "/etc/sysusers.d/tethercam.conf".into(),
                content: templates::SYSUSERS.into(),
                remove_on_uninstall: shared,
            });
            files.push(PlanFile {
                path: "/etc/udev/rules.d/70-tethercam.rules".into(),
                content: templates::UDEV.into(),
                remove_on_uninstall: shared,
            });
        }
        Ok(Self {
            platform,
            user,
            uid,
            config,
            state_dirs,
            binary: binary.into(),
            unit,
            unit_name,
            files,
            legacy,
            uninstall,
            logs,
        })
    }

    fn unit(&self) -> &Path {
        &self.unit
    }

    fn unit_name(&self) -> &str {
        &self.unit_name
    }
}
