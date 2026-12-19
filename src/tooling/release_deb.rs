//! Release Debian package assembly and payload verification.
//!
//! References:
//! - <https://manpages.debian.org/dpkg-deb>
//! - <https://sourceware.org/binutils/docs/binutils/readelf.html>

use std::ffi::OsStr;
#[cfg(target_os = "linux")]
use std::fs;
use std::path::Path;
#[cfg(any(test, target_os = "linux"))]
use std::process::Command;

use super::Error;
#[cfg(target_os = "linux")]
use super::deb;

/// Select the highest numeric GLIBC symbol version and reject unsupported images.
#[cfg(any(test, target_os = "linux"))]
fn glibc_floor(symbols: &str) -> Result<String, Error> {
    let mut highest: Option<Vec<u32>> = None;
    for suffix in symbols.split("GLIBC_").skip(1) {
        if !suffix.starts_with(|ch: char| ch.is_ascii_digit()) {
            continue;
        }
        let version: String = suffix
            .chars()
            .take_while(|ch| ch.is_ascii_digit() || *ch == '.')
            .collect();
        let parts: Option<Vec<u32>> = version.split('.').map(|part| part.parse().ok()).collect();
        let parts = parts.ok_or(Error::Invalid("invalid GLIBC symbol version"))?;
        if !(2..=3).contains(&parts.len()) {
            return Err(Error::Invalid("invalid GLIBC symbol version"));
        }
        if highest.as_ref().is_none_or(|prior| parts > *prior) {
            highest = Some(parts);
        }
    }
    let version = highest.ok_or(Error::Invalid("no GLIBC symbol versions"))?;
    if version.as_slice() > [2, 41, 0].as_slice() {
        return Err(Error::Invalid("GLIBC version exceeds image compatibility"));
    }
    Ok(version
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join("."))
}

/// Run a tool without trusting or displaying its diagnostics.
#[cfg(any(test, target_os = "linux"))]
fn output(program: &str, args: &[&OsStr]) -> Result<Vec<u8>, Error> {
    let result = Command::new(program).args(args).output()?;
    if !result.status.success() {
        return Err(Error::Invalid("release verification command failed"));
    }
    Ok(result.stdout)
}

/// Read dynamic symbols from the private executable snapshot.
#[cfg(target_os = "linux")]
fn symbols(binary: &Path) -> Result<Vec<u8>, Error> {
    output(
        "readelf",
        &[
            OsStr::new("--dyn-syms"),
            OsStr::new("-W"),
            binary.as_os_str(),
        ],
    )
}

/// Read up to the first 20 bytes needed to validate the ELF header without loading the whole binary.
#[cfg(target_os = "linux")]
fn read_elf_header(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::Read;

    let mut buf = Vec::with_capacity(20);
    fs::File::open(path)?.take(20).read_to_end(&mut buf)?;
    Ok(buf)
}

/// Build and inspect a release package, rejecting an incompatible executable or payload.
#[cfg(target_os = "linux")]
pub(super) fn build(arch: &OsStr, binary: &Path, archive: &Path) -> Result<(), Error> {
    build_with(arch, binary, archive, &mut symbols, verify)
}

#[cfg(target_os = "linux")]
struct BuildOps {
    read: fn(&Path) -> std::io::Result<Vec<u8>>,
    package: fn(&OsStr, &Path, &Path, &OsStr, &OsStr) -> Result<(), Error>,
}

#[cfg(target_os = "linux")]
fn build_with(
    arch: &OsStr, binary: &Path, archive: &Path,
    inspect: &mut dyn FnMut(&Path) -> Result<Vec<u8>, Error>,
    verify_package: fn(&OsStr, &Path, &Path) -> Result<(), Error>,
) -> Result<(), Error> {
    build_with_ops(
        arch,
        binary,
        archive,
        inspect,
        verify_package,
        &BuildOps {
            read: read_elf_header,
            package: deb::build,
        },
    )
}

#[cfg(target_os = "linux")]
fn build_with_ops(
    arch: &OsStr, binary: &Path, archive: &Path,
    inspect: &mut dyn FnMut(&Path) -> Result<Vec<u8>, Error>,
    verify_package: fn(&OsStr, &Path, &Path) -> Result<(), Error>, ops: &BuildOps,
) -> Result<(), Error> {
    let machine: &[u8] = match arch.to_str() {
        Some("amd64") => &[62, 0],
        Some("arm64") => &[183, 0],
        _ => return Err(Error::Invalid("unsupported Debian architecture")),
    };
    let parent = archive
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let staging = deb::private_wrapper().tempdir_in(parent)?;
    let snapshot = staging.path().join("tethercam");
    deb::copy_binary(binary, &snapshot)?;
    let elf = (ops.read)(&snapshot)?;
    if elf.get(..6) != Some(&b"\x7fELF\x02\x01"[..]) || elf.get(18..20) != Some(machine) {
        return Err(Error::Invalid("invalid release executable architecture"));
    }
    let symbols = inspect(&snapshot)?;
    let symbols =
        std::str::from_utf8(&symbols).map_err(|_| Error::Invalid("invalid readelf output"))?;
    let floor = glibc_floor(symbols)?;
    let depends = format!("libc6 (>= {floor}), libgcc-s1 (>= 4.2)");
    let candidate = staging.path().join("candidate.deb");
    (ops.package)(
        arch,
        &snapshot,
        &candidate,
        OsStr::new("nredd <nredd@users.noreply.github.com>"),
        OsStr::new(&depends),
    )?;
    verify_package(arch, &snapshot, &candidate)?;
    fs::hard_link(candidate, archive)?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub(super) fn build(_arch: &OsStr, _binary: &Path, _archive: &Path) -> Result<(), Error> {
    Err(Error::Invalid("Debian packaging requires Linux"))
}

#[cfg(target_os = "linux")]
struct VerifyOps {
    output: fn(&str, &[&OsStr]) -> Result<Vec<u8>, Error>,
    tempdir: fn() -> std::io::Result<tempfile::TempDir>,
    read: fn(&Path) -> std::io::Result<Vec<u8>>,
}

#[cfg(target_os = "linux")]
fn verify(arch: &OsStr, binary: &Path, archive: &Path) -> Result<(), Error> {
    verify_with(
        arch,
        binary,
        archive,
        &VerifyOps {
            output,
            tempdir: tempfile::tempdir,
            read: |path| fs::read(path),
        },
    )
}

#[cfg(target_os = "linux")]
fn verify_with(arch: &OsStr, binary: &Path, archive: &Path, ops: &VerifyOps) -> Result<(), Error> {
    let actual_arch = (ops.output)(
        "dpkg-deb",
        &[
            OsStr::new("-f"),
            archive.as_os_str(),
            OsStr::new("Architecture"),
        ],
    )?;
    if actual_arch != format!("{}\n", arch.to_string_lossy()).as_bytes() {
        return Err(Error::Invalid("package architecture mismatch"));
    }
    let directory = (ops.tempdir)()?;
    (ops.output)(
        "dpkg-deb",
        &[
            OsStr::new("-x"),
            archive.as_os_str(),
            directory.path().as_os_str(),
        ],
    )?;
    let templates = tethercam::service::package_templates();
    for (path, expected) in [
        ("usr/bin/tethercam", (ops.read)(binary)?),
        (
            "usr/lib/systemd/system/tethercam.service",
            templates.systemd_unit.into_bytes(),
        ),
        (
            "usr/lib/systemd/system/tethercam@.service",
            templates.systemd_templated_unit.into_bytes(),
        ),
        (
            "usr/lib/sysusers.d/tethercam.conf",
            templates.sysusers.into_bytes(),
        ),
        (
            "usr/lib/udev/rules.d/70-tethercam.rules",
            templates.udev_rules_file.into_bytes(),
        ),
    ] {
        if (ops.read)(&directory.path().join(path))? != expected {
            return Err(Error::Invalid("package payload mismatch"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::ffi::OsStr;
    #[cfg(unix)]
    use std::fs;

    use super::glibc_floor;
    #[cfg(target_os = "linux")]
    use super::verify;
    #[cfg(unix)]
    use super::{build, output};

    #[cfg(target_os = "linux")]
    fn elf_fixture(machine: [u8; 2]) -> [u8; 20] {
        let mut elf = [0u8; 20];
        elf[..6].copy_from_slice(b"\x7fELF\x02\x01");
        elf[18..20].copy_from_slice(&machine);
        elf
    }

    #[test]
    fn versions_are_numeric_and_bounded() {
        assert_eq!(
            glibc_floor("x GLIBC_2.9 y GLIBC_2.41 z GLIBC_2.10").unwrap(),
            "2.41"
        );
        assert_eq!(glibc_floor("GLIBC_PRIVATE GLIBC_2.41.0").unwrap(), "2.41.0");
        for invalid in [
            "none",
            "GLIBC_2",
            "GLIBC_2.x",
            "GLIBC_2.41.1",
            "GLIBC_2.99999999999999999999999999999",
        ] {
            assert!(glibc_floor(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn snapshot_is_inspected_packaged_and_verified_before_publication() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("binary");
        let archive = temp.path().join("package.deb");
        let elf = elf_fixture([62, 0]);
        fs::write(&source, elf).unwrap();
        let mut inspect = |snapshot: &std::path::Path| {
            assert_eq!(fs::read(snapshot).unwrap(), elf);
            fs::write(&source, b"replaced input").unwrap();
            Ok(b"symbol@GLIBC_2.34".to_vec())
        };
        super::build_with(OsStr::new("amd64"), &source, &archive, &mut inspect, verify).unwrap();
        assert!(archive.is_file());
        let extract = temp.path().join("extracted");
        assert!(
            std::process::Command::new("dpkg-deb")
                .args(["-x"])
                .arg(&archive)
                .arg(&extract)
                .status()
                .unwrap()
                .success()
        );
        assert_eq!(fs::read(extract.join("usr/bin/tethercam")).unwrap(), elf);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn invalid_inspection_and_invalid_destinations_fail_without_publication() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("binary");
        let archive = temp.path().join("package.deb");
        let elf = elf_fixture([183, 0]);
        fs::write(&source, elf).unwrap();
        for bytes in [vec![0xff], b"no versions".to_vec(), b"GLIBC_2.42".to_vec()] {
            let mut inspect = |_: &std::path::Path| Ok(bytes.clone());
            assert!(
                super::build_with(OsStr::new("arm64"), &source, &archive, &mut inspect, verify)
                    .is_err()
            );
            assert!(!archive.exists());
        }
        let mut failed_inspection = |_: &std::path::Path| Err(super::Error::Invalid("injected"));
        assert!(
            super::build_with(
                OsStr::new("arm64"),
                &source,
                &archive,
                &mut failed_inspection,
                verify
            )
            .is_err()
        );
        assert!(
            super::build_with(
                OsStr::new("arm64"),
                &source,
                &temp.path().join("missing/out.deb"),
                &mut failed_inspection,
                verify
            )
            .is_err()
        );
        assert!(
            super::build_with(
                OsStr::new("arm64"),
                temp.path(),
                &archive,
                &mut failed_inspection,
                verify
            )
            .is_err()
        );
        assert!(!archive.exists());
        assert_ne!(
            super::symbols(std::path::Path::new("/usr/bin/true")).unwrap(),
            [] as [u8; 0]
        );
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn snapshot_read_and_package_failures_do_not_publish() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("binary");
        let archive = temp.path().join("package.deb");
        let elf = elf_fixture([62, 0]);
        fs::write(&source, elf).unwrap();
        let mut inspect = |_: &std::path::Path| Ok(b"GLIBC_2.34".to_vec());
        let mut ops = super::BuildOps {
            read: |_| Err(std::io::Error::other("injected snapshot read")),
            package: super::deb::build,
        };
        assert!(
            super::build_with_ops(
                OsStr::new("amd64"),
                &source,
                &archive,
                &mut inspect,
                verify,
                &ops
            )
            .is_err()
        );
        assert!(!archive.exists());
        ops.read = |path| fs::read(path);
        ops.package = |_, _, _, _, _| Err(super::Error::Invalid("injected package error"));
        assert!(
            super::build_with_ops(
                OsStr::new("amd64"),
                &source,
                &archive,
                &mut inspect,
                verify,
                &ops
            )
            .is_err()
        );
        assert!(!archive.exists());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn verifier_propagates_temp_extraction_and_payload_io_failures() {
        let temp = tempfile::tempdir().unwrap();
        let binary = temp.path().join("binary");
        let archive = temp.path().join("archive");
        fs::write(&binary, b"fixture").unwrap();
        let mut ops = super::VerifyOps {
            output: |_, _| Ok(b"amd64\n".to_vec()),
            tempdir: || Err(std::io::Error::other("injected tempdir")),
            read: |path| fs::read(path),
        };
        assert!(super::verify_with(OsStr::new("amd64"), &binary, &archive, &ops).is_err());
        ops.tempdir = tempfile::tempdir;
        ops.output = |_, args| {
            if args.first() == Some(&OsStr::new("-f")) {
                Ok(b"amd64\n".to_vec())
            } else {
                Err(super::Error::Invalid("injected extraction failure"))
            }
        };
        assert!(super::verify_with(OsStr::new("amd64"), &binary, &archive, &ops).is_err());
        ops.output = |_, _| Ok(b"amd64\n".to_vec());
        assert!(
            super::verify_with(
                OsStr::new("amd64"),
                &temp.path().join("missing"),
                &archive,
                &ops
            )
            .is_err()
        );
        assert!(super::verify_with(OsStr::new("amd64"), &binary, &archive, &ops).is_err());
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn failed_verification_never_publishes_and_retry_preserves_existing_output() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("binary");
        let archive = temp.path().join("package.deb");
        let elf = elf_fixture([62, 0]);
        fs::write(&source, elf).unwrap();
        let mut inspect = |_: &std::path::Path| Ok(b"symbol@GLIBC_2.34".to_vec());
        let reject = |_: &OsStr, _: &std::path::Path, _: &std::path::Path| {
            Err(super::Error::Invalid("injected verification failure"))
        };
        assert!(
            super::build_with(OsStr::new("amd64"), &source, &archive, &mut inspect, reject)
                .is_err()
        );
        assert!(!archive.exists());
        super::build_with(OsStr::new("amd64"), &source, &archive, &mut inspect, verify).unwrap();
        let original = fs::read(&archive).unwrap();
        assert!(
            super::build_with(OsStr::new("amd64"), &source, &archive, &mut inspect, verify)
                .is_err()
        );
        assert_eq!(fs::read(archive).unwrap(), original);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn verifies_real_package_and_rejects_changed_input_or_architecture() {
        let temp = tempfile::tempdir().unwrap();
        let binary = temp.path().join("binary");
        let archive = temp.path().join("package.deb");
        fs::write(&binary, b"fixture").unwrap();
        super::deb::build(
            OsStr::new("amd64"),
            &binary,
            &archive,
            OsStr::new("Example <test@example.invalid>"),
            OsStr::new("libc6 (>= 2.34)"),
        )
        .unwrap();
        verify(OsStr::new("amd64"), &binary, &archive).unwrap();
        assert!(verify(OsStr::new("arm64"), &binary, &archive).is_err());
        fs::write(&binary, b"different").unwrap();
        assert!(verify(OsStr::new("amd64"), &binary, &archive).is_err());
    }

    #[test]
    #[cfg(unix)]
    fn command_and_executable_failures_are_closed() {
        assert!(output("/missing/tethercam-test-command", &[]).is_err());
        assert!(output("/usr/bin/false", &[]).is_err());
        assert!(output("/usr/bin/true", &[]).is_ok());
        let temp = tempfile::tempdir().unwrap();
        let binary = temp.path().join("binary");
        let archive = temp.path().join("package.deb");
        fs::write(&binary, b"not an executable").unwrap();
        assert!(build(OsStr::new("invalid"), &binary, &archive).is_err());
        assert!(build(OsStr::new("amd64"), &binary, &archive).is_err());
        assert!(build(OsStr::new("amd64"), &temp.path().join("missing"), &archive).is_err());
        #[cfg(target_os = "linux")]
        {
            assert!(verify(OsStr::new("amd64"), &binary, &archive).is_err());
            assert!(super::read_elf_header(&temp.path().join("missing")).is_err());
            assert!(super::read_elf_header(temp.path()).is_err());
        }
    }
}
