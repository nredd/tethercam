//! Offline Debian binary package assembly.
//!
//! References:
//! - <https://www.debian.org/doc/debian-policy/ch-controlfields.html>
//! - <https://manpages.debian.org/dpkg-deb>

use std::ffi::OsStr;
#[cfg(target_os = "linux")]
use std::fs;
#[cfg(target_os = "linux")]
use std::io;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::process::{Command, ExitStatus, Stdio};

use super::Error;

/// Filesystem and process operations used by package assembly.
#[cfg(target_os = "linux")]
struct Operations {
    wrapper_mode: fn(&Path) -> io::Result<()>,
    mkdir: fn(&Path) -> io::Result<()>,
    write: fn(&Path, &[u8]) -> io::Result<()>,
    copy: fn(&Path, &Path) -> io::Result<u64>,
    chmod: fn(&Path) -> io::Result<()>,
    control_mode: fn(&Path) -> io::Result<()>,
    archive_mode: fn(&Path) -> io::Result<()>,
    output_dir: fn(&Path) -> io::Result<tempfile::TempDir>,
    publish: fn(&Path, &Path) -> io::Result<()>,
    execute: fn(&Path, &Path) -> io::Result<ExitStatus>,
}

/// Request private permissions at creation, independently of the caller's umask.
#[cfg(target_os = "linux")]
pub(super) fn private_wrapper() -> tempfile::Builder<'static, 'static> {
    use std::os::unix::fs::PermissionsExt;

    let mut builder = tempfile::Builder::new();
    builder.permissions(fs::Permissions::from_mode(0o700));
    builder
}

/// Pin without opening a device, validate, then reopen that object via procfs.
#[cfg(target_os = "linux")]
pub(super) fn copy_binary(from: &Path, to: &Path) -> io::Result<u64> {
    use rustix::fs::{Mode, OFlags, open};

    let pinned = fs::File::from(open(from, OFlags::PATH | OFlags::CLOEXEC, Mode::empty())?);
    copy_pinned(&pinned, to, fs::File::metadata, Path::new("/proc/self/fd"))
}

#[cfg(target_os = "linux")]
fn copy_pinned(
    pinned: &fs::File, to: &Path, metadata: fn(&fs::File) -> io::Result<fs::Metadata>,
    fd_dir: &Path,
) -> io::Result<u64> {
    use std::os::fd::AsRawFd;

    if !metadata(pinned)?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut input = fs::File::open(fd_dir.join(pinned.as_raw_fd().to_string()))?;
    io::copy(&mut input, &mut fs::File::create_new(to)?)
}

#[cfg(target_os = "linux")]
impl Operations {
    fn native() -> Self {
        use std::os::unix::fs::PermissionsExt;

        Self {
            wrapper_mode: |path| fs::set_permissions(path, fs::Permissions::from_mode(0o700)),
            mkdir: |path| fs::create_dir_all(path),
            write: |path, bytes| fs::write(path, bytes),
            copy: copy_binary,
            chmod: |path| fs::set_permissions(path, fs::Permissions::from_mode(0o755)),
            control_mode: |path| fs::set_permissions(path, fs::Permissions::from_mode(0o644)),
            archive_mode: |path| fs::set_permissions(path, fs::Permissions::from_mode(0o600)),
            output_dir: |path| private_wrapper().tempdir_in(path),
            publish: |from, to| fs::hard_link(from, to),
            execute: |stage, output| {
                Command::new("dpkg-deb")
                    .args(["--build", "--root-owner-group"])
                    .arg(stage)
                    .arg(output)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
            },
        }
    }
}

/// Build a package from an explicitly supplied binary, without installing it.
#[cfg(target_os = "linux")]
pub(super) fn build(
    arch: &OsStr, binary: &Path, output: &Path, maintainer: &OsStr, depends: &OsStr,
) -> Result<(), Error> {
    build_with(
        arch,
        binary,
        output,
        maintainer,
        depends,
        &std::env::temp_dir(),
        &Operations::native(),
    )
}

#[cfg(target_os = "linux")]
fn build_with(
    arch: &OsStr, binary: &Path, output: &Path, maintainer: &OsStr, depends: &OsStr,
    stage_parent: &Path, ops: &Operations,
) -> Result<(), Error> {
    let arch = match arch.to_str() {
        Some("amd64") => "amd64",
        Some("arm64") => "arm64",
        _ => return Err(Error::Invalid("unsupported Debian architecture")),
    };
    let maintainer = maintainer
        .to_str()
        .filter(|s| valid_maintainer(s))
        .ok_or(Error::Invalid("invalid Debian maintainer"))?;
    let depends = depends
        .to_str()
        .filter(|s| valid_depends(s))
        .ok_or(Error::Invalid("invalid Debian dependencies"))?;
    let stage = (ops.output_dir)(stage_parent)?;
    (ops.wrapper_mode)(stage.path())?;
    let root = stage.path().join("root");
    let control = root.join("DEBIAN");
    let usr = root.join("usr");
    let bin = usr.join("bin");
    let lib = usr.join("lib");
    let systemd = lib.join("systemd");
    let systemd_system = systemd.join("system");
    let sysusers_d = lib.join("sysusers.d");
    let udev = lib.join("udev");
    let rules_d = udev.join("rules.d");
    for path in [
        &root,
        &control,
        &usr,
        &bin,
        &lib,
        &systemd,
        &systemd_system,
        &sysusers_d,
        &udev,
        &rules_d,
    ] {
        (ops.mkdir)(path)?;
        (ops.chmod)(path)?;
    }
    let metadata = format!(
        "Package: tethercam\nVersion: {}\nArchitecture: {arch}\nMaintainer: {maintainer}\nDepends: {depends}\nSection: video\nPriority: optional\nDescription: {}\n",
        env!("CARGO_PKG_VERSION"),
        env!("CARGO_PKG_DESCRIPTION")
    );
    let control_file = control.join("control");
    (ops.write)(&control_file, metadata.as_bytes())?;
    (ops.control_mode)(&control_file)?;
    let templates = tethercam::service::package_templates();
    let support_files = [
        (
            systemd_system.join("tethercam.service"),
            templates.systemd_unit,
        ),
        (
            systemd_system.join("tethercam@.service"),
            templates.systemd_templated_unit,
        ),
        (sysusers_d.join("tethercam.conf"), templates.sysusers),
        (
            rules_d.join("70-tethercam.rules"),
            templates.udev_rules_file,
        ),
    ];
    for (path, content) in &support_files {
        (ops.write)(path, content.as_bytes())?;
        (ops.control_mode)(path)?;
    }
    let staged_binary = bin.join("tethercam");
    (ops.copy)(binary, &staged_binary)?;
    (ops.chmod)(&staged_binary)?;
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let archive_dir = (ops.output_dir)(parent)?;
    (ops.wrapper_mode)(archive_dir.path())?;
    let archive = archive_dir.path().join("package.deb");
    let status = (ops.execute)(&root, &archive).map_err(Error::PackagerSpawn)?;
    if !status.success() {
        return Err(Error::PackagerStatus(status));
    }
    (ops.archive_mode)(&archive)?;
    (ops.publish)(&archive, output)?;
    Ok(())
}

#[cfg(target_os = "linux")]
fn valid_maintainer(value: &str) -> bool {
    let Some((name, address)) = value.split_once(" <") else {
        return false;
    };
    let Some(address) = address.strip_suffix('>') else {
        return false;
    };
    let Some((local, domain)) = address.split_once('@') else {
        return false;
    };
    !name.trim().is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b' ' || b == b'-')
        && local.split('.').all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_+-".contains(&b))
        })
        && domain.len() <= 253
        && domain.split('.').all(|part| {
            (1..=63).contains(&part.len())
                && part
                    .bytes()
                    .next()
                    .is_some_and(|b| b.is_ascii_alphanumeric())
                && part
                    .bytes()
                    .last()
                    .is_some_and(|b| b.is_ascii_alphanumeric())
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

#[cfg(target_os = "linux")]
fn valid_depends(value: &str) -> bool {
    value.split(", ").all(|item| {
        let Some((name, version)) = item.split_once(" (>= ") else {
            return false;
        };
        let Some(version) = version.strip_suffix(')') else {
            return false;
        };
        name.len() >= 2
            && name
                .bytes()
                .next()
                .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"+.-".contains(&b))
            && version.bytes().next().is_some_and(|b| b.is_ascii_digit())
            && version
                .bytes()
                .last()
                .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'~')
            && version
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".+~-".contains(&b))
    })
}

#[cfg(not(target_os = "linux"))]
pub(super) fn build(
    _arch: &OsStr, _binary: &Path, _output: &Path, _maintainer: &OsStr, _depends: &OsStr,
) -> Result<(), Error> {
    Err(Error::Invalid("Debian packaging requires Linux"))
}

#[cfg(all(test, not(target_os = "linux")))]
mod non_linux_tests {
    use std::path::Path;

    #[test]
    fn non_linux_host_is_rejected() {
        let path = Path::new("unused");
        assert!(
            super::build(
                "amd64".as_ref(),
                path,
                path,
                "Example <test@example.invalid>".as_ref(),
                "libc6 (>= 2.34)".as_ref(),
            )
            .is_err()
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::fs;
    use std::process::Command;

    use super::Operations;
    use std::ffi::OsStr;
    use std::path::Path;

    fn build(arch: &OsStr, binary: &Path, output: &Path) -> Result<(), super::Error> {
        super::build(
            arch,
            binary,
            output,
            "Example <test@example.invalid>".as_ref(),
            "libc6 (>= 2.34)".as_ref(),
        )
    }

    fn build_with(
        arch: &OsStr, binary: &Path, output: &Path, stage_parent: &Path, ops: &Operations,
    ) -> Result<(), super::Error> {
        super::build_with(
            arch,
            binary,
            output,
            "Example <test@example.invalid>".as_ref(),
            "libc6 (>= 2.34)".as_ref(),
            stage_parent,
            ops,
        )
    }

    #[test]
    fn metadata_validation_rejects_injection_and_missing_values() {
        for value in [
            "",
            "name",
            "Name <bad>",
            "Name <x@y>\nInjected: yes",
            "  <x@y>",
            "Name <.@.>",
            "Name <x@-y>",
            "Name <x@y->",
            "Name <x@a!b>",
            "Name <x!@y>",
        ] {
            assert!(!super::valid_maintainer(value));
        }
        for value in [
            "",
            "libc6",
            "libc6 (>= )",
            "libc6 (>= 2)\nInjected: yes",
            "Libc6 (>= 2)",
            "libc6 (>= 1:)",
            "libc6 (>= 1-)",
        ] {
            assert!(!super::valid_depends(value));
        }
        for (lengths, valid) in [
            ([63, 63, 63, 61], true),
            ([63, 63, 63, 62], false),
            ([64, 1, 1, 1], false),
        ] {
            let domain = lengths.map(|n| "a".repeat(n)).join(".");
            assert_eq!(
                super::valid_maintainer(&format!("Name <x@{domain}>")),
                valid
            );
        }
        assert!(!super::valid_maintainer("Bad! <test@example.invalid>"));
        assert!(super::valid_maintainer(
            "Example Name-Surname <test@example.invalid>"
        ));
        assert!(super::valid_depends("libc6 (>= 2.34), libgcc-s1 (>= 4.0)"));
        let path = Path::new("unused");
        assert!(
            super::build(
                "amd64".as_ref(),
                path,
                path,
                "bad".as_ref(),
                "libc6 (>= 2)".as_ref()
            )
            .is_err()
        );
        assert!(
            super::build(
                "amd64".as_ref(),
                path,
                path,
                "Example <x@y>".as_ref(),
                "bad".as_ref()
            )
            .is_err()
        );
    }

    #[test]
    fn copy_refuses_special_inputs_and_existing_staged_files() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("binary");
        assert_eq!(
            super::copy_binary(tmp.path(), &path).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert!(!path.exists());
        fs::write(&path, b"original").unwrap();
        assert_eq!(
            super::copy_binary(&path, &path).unwrap_err().kind(),
            std::io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(path).unwrap(), b"original");
    }

    #[test]
    fn pinned_input_survives_path_replacement() {
        use rustix::fs::{Mode, OFlags, open};
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("input");
        let output = tmp.path().join("output");
        fs::write(&path, b"original").unwrap();
        let pinned =
            fs::File::from(open(&path, OFlags::PATH | OFlags::CLOEXEC, Mode::empty()).unwrap());
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("/dev/null", &path).unwrap();
        super::copy_pinned(
            &pinned,
            &output,
            fs::File::metadata,
            Path::new("/proc/self/fd"),
        )
        .unwrap();
        assert_eq!(fs::read(output).unwrap(), b"original");
    }

    #[test]
    fn descriptor_errors_leave_no_payload() {
        use std::io::ErrorKind;
        let tmp = tempfile::tempdir().unwrap();
        let input = tempfile::tempfile().unwrap();
        let output = tmp.path().join("payload");
        let missing = tmp.path().join("no-procfs");
        let metadata_error = super::copy_pinned(
            &input,
            &output,
            |_| Err(ErrorKind::PermissionDenied.into()),
            &missing,
        );
        assert_eq!(
            metadata_error.unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        assert!(!output.exists());
        let reopen_error = super::copy_pinned(&input, &output, fs::File::metadata, &missing);
        assert_eq!(reopen_error.unwrap_err().kind(), ErrorKind::NotFound);
        assert!(!output.exists());
    }

    type FaultCase = (&'static str, fn(&mut Operations));

    macro_rules! assert_fault_cases {
        ($cases:expr) => {{
            let tmp = tempfile::tempdir().unwrap();
            let binary = tmp.path().join("binary");
            fs::write(&binary, b"binary").unwrap();
            let stage_parent = tmp.path().join("staging");
            fs::create_dir(&stage_parent).unwrap();
            let cases: &[FaultCase] = $cases;
            for (name, inject) in cases {
                let mut ops = Operations::native();
                inject(&mut ops);
                assert!(
                    build_with(
                        "amd64".as_ref(),
                        &binary,
                        &tmp.path().join("out.deb"),
                        &stage_parent,
                        &ops
                    )
                    .is_err(),
                    "{name}"
                );
                assert!(!tmp.path().join("out.deb").exists());
                assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2, "{name}");
                assert_eq!(fs::read_dir(&stage_parent).unwrap().count(), 0, "{name}");
            }
        }};
    }

    #[test]
    fn every_operation_failure_is_returned() {
        assert_fault_cases!(&[
            ("stage creation", |ops| {
                ops.output_dir = |_| Err(std::io::ErrorKind::Other.into());
            }),
            ("stage permissions", |ops| {
                ops.wrapper_mode = |_| Err(std::io::ErrorKind::Other.into());
            }),
            ("payload root", |ops| {
                ops.mkdir = |_| Err(std::io::ErrorKind::Other.into());
            }),
            ("bin directory", |ops| {
                ops.mkdir = |path| {
                    if path.ends_with("usr/bin") {
                        Err(std::io::ErrorKind::Other.into())
                    } else {
                        fs::create_dir_all(path)
                    }
                }
            }),
            ("control write", |ops| {
                ops.write = |_, _| Err(std::io::ErrorKind::Other.into());
            }),
            ("payload copy", |ops| {
                ops.copy = |_, _| Err(std::io::ErrorKind::Other.into());
            }),
            ("directory permissions", |ops| {
                ops.chmod = |_| Err(std::io::ErrorKind::Other.into());
            }),
            ("archive wrapper creation", |ops| {
                ops.output_dir = |parent| {
                    if parent.ends_with("staging") {
                        (Operations::native().output_dir)(parent)
                    } else {
                        Err(std::io::ErrorKind::Other.into())
                    }
                }
            }),
            ("archive wrapper permissions", |ops| {
                ops.wrapper_mode = |path| {
                    if path.parent().unwrap().ends_with("staging") {
                        (Operations::native().wrapper_mode)(path)
                    } else {
                        Err(std::io::ErrorKind::Other.into())
                    }
                }
            }),
            ("publication", |ops| {
                ops.publish = |_, _| Err(std::io::ErrorKind::Other.into());
            }),
            ("packager spawn", |ops| {
                ops.execute = |_, _| Err(std::io::ErrorKind::Other.into());
            }),
            ("binary permissions", |ops| {
                ops.chmod = |path| {
                    if path.ends_with("tethercam") {
                        Err(std::io::ErrorKind::Other.into())
                    } else {
                        (Operations::native().chmod)(path)
                    }
                };
            }),
            ("packager exit", |ops| {
                ops.execute = |_, output| {
                    fs::write(output, b"partial").unwrap();
                    Ok(std::os::unix::process::ExitStatusExt::from_raw(1 << 8))
                }
            }),
            ("control permissions", |ops| {
                ops.control_mode = |_| Err(std::io::ErrorKind::Other.into());
            }),
            ("archive permissions", |ops| {
                ops.archive_mode = |_| Err(std::io::ErrorKind::Other.into());
            }),
        ]);
    }

    #[test]
    fn support_file_operation_failures_are_returned() {
        assert_fault_cases!(&[
            ("systemd directory", |ops| {
                ops.mkdir = |path| {
                    if path.ends_with("usr/lib/systemd/system") {
                        Err(std::io::ErrorKind::Other.into())
                    } else {
                        fs::create_dir_all(path)
                    }
                };
            }),
            ("sysusers directory", |ops| {
                ops.mkdir = |path| {
                    if path.ends_with("usr/lib/sysusers.d") {
                        Err(std::io::ErrorKind::Other.into())
                    } else {
                        fs::create_dir_all(path)
                    }
                };
            }),
            ("udev rules directory", |ops| {
                ops.mkdir = |path| {
                    if path.ends_with("usr/lib/udev/rules.d") {
                        Err(std::io::ErrorKind::Other.into())
                    } else {
                        fs::create_dir_all(path)
                    }
                };
            }),
            ("systemd unit write", |ops| {
                ops.write = |path, bytes| {
                    if path.ends_with("tethercam.service") {
                        Err(std::io::ErrorKind::Other.into())
                    } else {
                        fs::write(path, bytes)
                    }
                };
            }),
            ("templated unit write", |ops| {
                ops.write = |path, bytes| {
                    if path.ends_with("tethercam@.service") {
                        Err(std::io::ErrorKind::Other.into())
                    } else {
                        fs::write(path, bytes)
                    }
                };
            }),
            ("sysusers write", |ops| {
                ops.write = |path, bytes| {
                    if path.ends_with("tethercam.conf") {
                        Err(std::io::ErrorKind::Other.into())
                    } else {
                        fs::write(path, bytes)
                    }
                };
            }),
            ("udev rules write", |ops| {
                ops.write = |path, bytes| {
                    if path.ends_with("70-tethercam.rules") {
                        Err(std::io::ErrorKind::Other.into())
                    } else {
                        fs::write(path, bytes)
                    }
                };
            }),
            ("udev rules permissions", |ops| {
                ops.control_mode = |path| {
                    if path.ends_with("70-tethercam.rules") {
                        Err(std::io::ErrorKind::Other.into())
                    } else {
                        (Operations::native().control_mode)(path)
                    }
                };
            }),
        ]);
    }

    #[test]
    fn builds_both_architectures_and_rejects_bad_inputs() {
        let tmp = tempfile::tempdir().unwrap();
        let binary = tmp.path().join("binary");
        fs::write(&binary, b"synthetic binary").unwrap();
        for arch in ["amd64", "arm64"] {
            let output = tmp.path().join(format!("{arch}.deb"));
            build(arch.as_ref(), &binary, &output).unwrap();
            let field = Command::new("dpkg-deb")
                .args(["-f"])
                .arg(&output)
                .args([
                    "Package",
                    "Version",
                    "Architecture",
                    "Maintainer",
                    "Depends",
                    "Description",
                ])
                .output()
                .unwrap();
            assert!(field.status.success());
            let metadata = String::from_utf8(field.stdout).unwrap();
            assert!(metadata.contains("Package: tethercam"));
            assert!(metadata.contains(&format!("Architecture: {arch}")));
            assert!(metadata.contains(env!("CARGO_PKG_VERSION")));
            assert!(metadata.contains("Maintainer: Example <test@example.invalid>"));
            assert!(metadata.contains("Depends: libc6 (>= 2.34)"));
            assert!(metadata.contains(&format!("Description: {}", env!("CARGO_PKG_DESCRIPTION"))));
            let extracted = tmp.path().join(format!("extract-{arch}"));
            assert!(
                Command::new("dpkg-deb")
                    .arg("-x")
                    .arg(&output)
                    .arg(&extracted)
                    .status()
                    .unwrap()
                    .success()
            );
            assert_eq!(
                fs::read(extracted.join("usr/bin/tethercam")).unwrap(),
                b"synthetic binary"
            );
            let templates = tethercam::service::package_templates();
            assert_eq!(
                fs::read_to_string(extracted.join("usr/lib/systemd/system/tethercam.service"))
                    .unwrap(),
                templates.systemd_unit
            );
            assert_eq!(
                fs::read_to_string(extracted.join("usr/lib/systemd/system/tethercam@.service"))
                    .unwrap(),
                templates.systemd_templated_unit
            );
            assert_eq!(
                fs::read_to_string(extracted.join("usr/lib/sysusers.d/tethercam.conf")).unwrap(),
                templates.sysusers
            );
            assert_eq!(
                fs::read_to_string(extracted.join("usr/lib/udev/rules.d/70-tethercam.rules"))
                    .unwrap(),
                templates.udev_rules_file
            );
        }
        assert!(build("i386".as_ref(), &binary, &tmp.path().join("bad.deb")).is_err());
        assert!(
            build(
                "amd64".as_ref(),
                &tmp.path().join("missing"),
                &tmp.path().join("bad.deb")
            )
            .is_err()
        );
        assert!(
            build(
                "amd64".as_ref(),
                &binary,
                &tmp.path().join("missing/out.deb")
            )
            .is_err()
        );
    }
}
