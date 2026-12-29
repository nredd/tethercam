//! Explicit native service installation; no operation runs until requested by the operator.
//!
//! References:
//! - <https://www.freedesktop.org/software/systemd/man/latest/systemd.service.html>
//! - <https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html>
//! - <https://www.freedesktop.org/software/systemd/man/latest/sysusers.d.html>
//! - <https://www.freedesktop.org/software/systemd/man/latest/udev.html>
//! - `launchd.plist(5)`, `launchctl(1)` on macOS

mod dropin;
pub(crate) use dropin::{SystemdDropinReport, VaapiSystemdDropin, inspect_vaapi_systemd_dropin};
#[cfg(unix)]
mod files;
#[cfg(unix)]
mod native;
#[cfg(unix)]
pub use native::Manager;
mod templates;
#[cfg(unix)]
use templates::is_tethercam_unit_entry;
use templates::{MAX_UNIT_DIR_ENTRIES, is_tethercam_service_unit};
pub(crate) use templates::{SYSTEMD_SYSTEM_DIR, SYSTEMD_VENDOR_DIR, validate_instance_name};
#[cfg(unix)]
#[cfg(test)]
mod tests;
#[cfg(not(unix))]
mod unsupported;
#[cfg(not(unix))]
pub use unsupported::Manager;

/// Packaging templates shared between system-service installation and Debian packaging.
#[cfg(all(unix, feature = "test-support"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageTemplates {
    /// Rendered `tethercam.service` unit for `/usr/bin/tethercam`.
    pub systemd_unit: String,
    /// Rendered `tethercam@.service` templated unit for `/usr/bin/tethercam`.
    pub systemd_templated_unit: String,
    /// System user/group definition for `sysusers.d`.
    pub sysusers: String,
    /// Complete udev rules file contents (`GROUP="tethercam"`).
    pub udev_rules_file: String,
}

/// Default udev rules body for system-service and Debian package installations (`GROUP="tethercam"`).
#[cfg(all(unix, feature = "test-support"))]
#[must_use]
pub const fn udev_rules() -> &'static str {
    templates::UDEV_RULES
}

/// Render Debian package support files for `/usr/bin/tethercam` and `/var/lib/tethercam/config.toml`.
#[cfg(all(unix, feature = "test-support"))]
#[must_use]
pub fn package_templates() -> PackageTemplates {
    PackageTemplates {
        systemd_unit: templates::package_systemd(
            "\"/usr/bin/tethercam\"",
            "\"/var/lib/tethercam/config.toml\"",
        ),
        systemd_templated_unit: templates::package_templated_systemd("\"/usr/bin/tethercam\""),
        sysusers: format!(
            "# Installed by tethercam Debian package.\n{}",
            templates::SYSUSERS_BODY
        ),
        udev_rules_file: format!(
            "# Installed by tethercam Debian package.\n{}",
            templates::UDEV_RULES
        ),
    }
}

#[cfg(unix)]
use std::path::{Path, PathBuf};

use thiserror::Error;

/// Requested lifecycle operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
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
#[non_exhaustive]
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
#[non_exhaustive]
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
    shared: bool,
}

#[cfg(unix)]
struct PlanPaths {
    config: PathBuf,
    state_dirs: Vec<PathBuf>,
    unit: PathBuf,
    unit_name: String,
    receipt_name: String,
    logs: Option<PathBuf>,
}

#[cfg(unix)]
fn plan_paths(platform: Platform, user: bool, home: &Path, instance: Option<&str>) -> PlanPaths {
    if platform == Platform::Mac {
        return PlanPaths {
            config: home.join("Library/Application Support/tethercam/config.toml"),
            state_dirs: Vec::new(),
            unit: home.join("Library/LaunchAgents/net.tethercam.agent.plist"),
            unit_name: "net.tethercam.agent".to_owned(),
            receipt_name: "net.tethercam.agent.uninstall".to_owned(),
            logs: Some(home.join("Library/Logs/tethercam")),
        };
    }
    let (unit_name, receipt_name) = match instance {
        None => (
            "tethercam.service".to_owned(),
            "tethercam.uninstall".to_owned(),
        ),
        Some(name) => (
            format!("tethercam@{name}.service"),
            format!("tethercam@{name}.uninstall"),
        ),
    };
    let unit = if user {
        home.join(".config/systemd/user").join(&unit_name)
    } else {
        PathBuf::from(SYSTEMD_SYSTEM_DIR).join(&unit_name)
    };
    let (config, state_dirs) = if user {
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
    PlanPaths {
        config,
        state_dirs,
        unit,
        unit_name,
        receipt_name,
        logs: None,
    }
}

#[cfg(unix)]
fn plan_files(
    user: bool, instance: Option<&str>, unit: &Path, template: String,
) -> (Vec<PlanFile>, Vec<(PathBuf, String)>) {
    let current = template.clone();
    let mut files = vec![PlanFile {
        path: unit.to_path_buf(),
        content: template,
        shared: false,
    }];
    let mut legacy = Vec::new();
    if !user {
        if instance.is_none() {
            legacy.push((unit.to_path_buf(), templates::legacy_systemd(&current)));
        }
        legacy.push((
            "/etc/udev/rules.d/70-tethercam.rules".into(),
            templates::LEGACY_UDEV.into(),
        ));
        legacy.push((
            "/etc/udev/rules.d/70-tethercam.rules".into(),
            templates::LEGACY_UDEV_V4L2.into(),
        ));
        legacy.push((
            "/etc/udev/rules.d/70-tethercam.rules".into(),
            templates::LEGACY_UDEV_SONY_V4L2.into(),
        ));
        files.push(PlanFile {
            path: "/etc/sysusers.d/tethercam.conf".into(),
            content: templates::SYSUSERS.into(),
            shared: true,
        });
        files.push(PlanFile {
            path: "/etc/udev/rules.d/70-tethercam.rules".into(),
            content: templates::UDEV.into(),
            shared: true,
        });
    }
    (files, legacy)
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
    receipt_name: String,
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
        let paths = plan_paths(platform, user, home, instance);
        let template = if let Some(logs) = &paths.logs {
            templates::launchd(binary, &paths.config, logs)?
        } else {
            templates::systemd(binary, &paths.config, user, instance)?
        };
        let uninstall = (
            paths.unit.with_file_name(&paths.receipt_name),
            template.clone(),
        );
        let (files, legacy) = plan_files(user, instance, &paths.unit, template);
        Ok(Self {
            platform,
            user,
            uid,
            config: paths.config,
            state_dirs: paths.state_dirs,
            binary: binary.into(),
            unit: paths.unit,
            unit_name: paths.unit_name,
            receipt_name: paths.receipt_name,
            files,
            legacy,
            uninstall,
            logs: paths.logs,
        })
    }

    fn unit(&self) -> &Path {
        &self.unit
    }

    fn unit_name(&self) -> &str {
        &self.unit_name
    }

    fn receipt_name(&self) -> &str {
        &self.receipt_name
    }
}
