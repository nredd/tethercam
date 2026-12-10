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
use std::process::Command;

use super::Error;

/// Filesystem and process operations used by package assembly.
#[cfg(target_os = "linux")]
struct Operations {
    tempdir: fn() -> io::Result<tempfile::TempDir>,
    mkdir: fn(&Path) -> io::Result<()>,
    write: fn(&Path, &[u8]) -> io::Result<()>,
    copy: fn(&Path, &Path) -> io::Result<u64>,
    chmod: fn(&Path) -> io::Result<()>,
    execute: fn(&Path, &Path) -> io::Result<bool>,
}

#[cfg(target_os = "linux")]
impl Operations {
    fn native() -> Self {
        use std::os::unix::fs::PermissionsExt;

        Self {
            tempdir: tempfile::tempdir,
            mkdir: |path| fs::create_dir_all(path),
            write: |path, bytes| fs::write(path, bytes),
            copy: |from, to| fs::copy(from, to),
            chmod: |path| fs::set_permissions(path, fs::Permissions::from_mode(0o755)),
            execute: |stage, output| {
                Command::new("dpkg-deb")
                    .args(["--build", "--root-owner-group"])
                    .arg(stage)
                    .arg(output)
                    .status()
                    .map(|status| status.success())
            },
        }
    }
}

/// Build a package from an explicitly supplied binary, without installing it.
#[cfg(target_os = "linux")]
pub(super) fn build(arch: &OsStr, binary: &Path, output: &Path) -> Result<(), Error> {
    build_with(arch, binary, output, &Operations::native())
}

#[cfg(target_os = "linux")]
fn build_with(arch: &OsStr, binary: &Path, output: &Path, ops: &Operations) -> Result<(), Error> {
    let arch = match arch.to_str() {
        Some("amd64") => "amd64",
        Some("arm64") => "arm64",
        _ => return Err(Error::Invalid("unsupported Debian architecture")),
    };
    let stage = (ops.tempdir)()?;
    let control = stage.path().join("DEBIAN");
    let bin = stage.path().join("usr/bin");
    (ops.mkdir)(&control)?;
    (ops.mkdir)(&bin)?;
    let metadata = format!(
        "Package: tethercam\nVersion: {}\nArchitecture: {arch}\nMaintainer: tethercam contributors\nSection: video\nPriority: optional\nDescription: USB camera to network camera bridge\n",
        env!("CARGO_PKG_VERSION")
    );
    (ops.write)(&control.join("control"), metadata.as_bytes())?;
    let staged_binary = bin.join("tethercam");
    (ops.copy)(binary, &staged_binary)?;
    (ops.chmod)(&staged_binary)?;
    if !(ops.execute)(stage.path(), output)? {
        return Err(Error::Invalid("dpkg-deb failed"));
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub(super) fn build(_arch: &OsStr, _binary: &Path, _output: &Path) -> Result<(), Error> {
    Err(Error::Invalid("Debian packaging requires Linux"))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::fs;
    use std::process::Command;

    use super::{Operations, build, build_with};

    #[test]
    fn every_operation_failure_is_returned() {
        let tmp = tempfile::tempdir().unwrap();
        let binary = tmp.path().join("binary");
        fs::write(&binary, b"binary").unwrap();
        for failure in 0..7 {
            let mut ops = Operations::native();
            match failure {
                0 => ops.tempdir = || Err(std::io::ErrorKind::Other.into()),
                1 => ops.mkdir = |_| Err(std::io::ErrorKind::Other.into()),
                2 => {
                    ops.mkdir = |path| {
                        if path.ends_with("usr/bin") {
                            Err(std::io::ErrorKind::Other.into())
                        } else {
                            fs::create_dir_all(path)
                        }
                    }
                }
                3 => ops.write = |_, _| Err(std::io::ErrorKind::Other.into()),
                4 => ops.copy = |_, _| Err(std::io::ErrorKind::Other.into()),
                5 => ops.chmod = |_| Err(std::io::ErrorKind::Other.into()),
                _ => ops.execute = |_, _| Err(std::io::ErrorKind::Other.into()),
            }
            assert!(
                build_with("amd64".as_ref(), &binary, &tmp.path().join("out.deb"), &ops).is_err()
            );
        }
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
                .args(["Package", "Version", "Architecture"])
                .output()
                .unwrap();
            assert!(field.status.success());
            let metadata = String::from_utf8(field.stdout).unwrap();
            assert!(metadata.contains("Package: tethercam"));
            assert!(metadata.contains(&format!("Architecture: {arch}")));
            assert!(metadata.contains(env!("CARGO_PKG_VERSION")));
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
