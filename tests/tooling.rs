//! Actual utility boundaries and native coverage acceptance. No report validator fixtures.
//!
//! References:
//! - <https://github.com/taiki-e/cargo-llvm-cov#command-line-interface>
#![cfg(feature = "repo-tools")]

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn tool() -> Command {
    Command::new(env!("CARGO_BIN_EXE_tethercam-tools"))
}

#[test]
fn actual_cli_fails_closed_and_preserves_normal_application() {
    for args in [
        vec![],
        vec!["unknown"],
        vec!["release-tag", "invalid"],
        vec!["usbip", "attach"],
        vec!["v4l2", "invalid"],
        vec!["coverage-check", "a", "b"],
        vec!["prepare-clients", "missing", "missing"],
    ] {
        let output = tool()
            .args(args)
            .env_remove("GITHUB_ACTIONS")
            .output()
            .expect("process");
        assert!(!output.status.success());
        assert_ne!(output.stderr, [] as [u8; 0]);
    }
    assert!(
        tool()
            .args(["release-tag", concat!("v", env!("CARGO_PKG_VERSION"))])
            .status()
            .expect("tag")
            .success()
    );
    assert!(
        tool()
            .arg("make-help")
            .output()
            .expect("help")
            .status
            .success()
    );
}

fn debian(mut cmd: Command, arch: &str, binary: &Path, output: &Path) -> Command {
    cmd.args(["deb", arch])
        .arg(binary)
        .arg(output)
        .args(["Example <test@example.invalid>", "libc6 (>= 2.34)"]);
    cmd
}

#[test]
#[cfg(target_os = "linux")]
fn actual_debian_command_dispatches_and_rejects_invalid_arguments() {
    let temp = tempfile::tempdir().expect("fixture");
    let binary = temp.path().join("binary");
    let package = temp.path().join("package.deb");
    fs::write(&binary, b"synthetic binary").expect("binary");

    let result = debian(tool(), "amd64", &binary, &package)
        .output()
        .expect("debian command");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(package.is_file());
    let metadata = Command::new("dpkg-deb")
        .args(["-f"])
        .arg(&package)
        .arg("Architecture")
        .output()
        .expect("package metadata");
    assert!(metadata.status.success());
    assert_eq!(metadata.stdout, b"amd64\n");

    let result = debian(tool(), "invalid", &binary, &package)
        .output()
        .expect("invalid architecture");
    assert_eq!(result.status.code(), Some(1));
    assert_eq!(result.stderr, b"unsupported Debian architecture\n");
    let result = tool()
        .args(["deb", "amd64"])
        .output()
        .expect("missing arguments");
    assert_eq!(result.status.code(), Some(1));
    assert_eq!(result.stderr, b"invalid utility arguments\n");
}

#[test]
#[cfg(target_os = "linux")]
fn release_deb_rejects_wrong_architecture() {
    let temp = tempfile::tempdir().expect("fixture");
    let binary = Path::new(env!("CARGO_BIN_EXE_tethercam"));
    let other = match std::env::consts::ARCH {
        "x86_64" => "arm64",
        "aarch64" => "amd64",
        _ => return,
    };
    let result = tool()
        .args(["release-deb", other])
        .arg(binary)
        .arg(temp.path().join("bad.deb"))
        .output()
        .expect("release-deb");
    assert!(!result.status.success());
    assert_eq!(result.stderr, b"invalid release executable architecture\n");
}

#[test]
#[cfg(target_os = "linux")]
fn debian_archive_contains_real_executable_and_caller_metadata() {
    let temp = tempfile::tempdir().expect("fixture");
    let binary = std::path::Path::new(env!("CARGO_BIN_EXE_tethercam"));
    let archive = temp.path().join("actual.deb");
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => return,
    };
    let result = debian(tool(), arch, binary, &archive)
        .output()
        .expect("package command");
    assert!(result.status.success());
    let metadata = Command::new("dpkg-deb")
        .arg("-f")
        .arg(&archive)
        .args(["Maintainer", "Depends"])
        .output()
        .expect("metadata");
    assert!(metadata.status.success());
    assert_eq!(
        metadata.stdout,
        b"Maintainer: Example <test@example.invalid>\nDepends: libc6 (>= 2.34)\n"
    );
    let extracted = temp.path().join("extracted");
    assert!(
        Command::new("dpkg-deb")
            .arg("-x")
            .arg(&archive)
            .arg(&extracted)
            .status()
            .expect("extract")
            .success()
    );
    let payload = fs::read(extracted.join("usr/bin/tethercam")).expect("payload");
    assert_eq!(fs::read(binary).expect("binary"), payload);
    let templates = tethercam::service::package_templates();
    assert_eq!(
        fs::read_to_string(extracted.join("usr/lib/systemd/system/tethercam.service"))
            .expect("systemd unit"),
        templates.systemd_unit
    );
    let templated_unit =
        fs::read_to_string(extracted.join("usr/lib/systemd/system/tethercam@.service"))
            .expect("templated unit");
    assert_eq!(templated_unit, templates.systemd_templated_unit);
    let native_unit = temp.path().join("tethercam@.service");
    fs::write(
        &native_unit,
        templated_unit.replace("\"/usr/bin/tethercam\"", "\"/usr/bin/true\""),
    )
    .expect("write native unit");
    let result = Command::new("systemd-analyze")
        .args(["verify", "--man=no"])
        .arg(native_unit)
        .output()
        .expect("validate packaged unit");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(
        fs::read_to_string(extracted.join("usr/lib/sysusers.d/tethercam.conf")).expect("sysusers"),
        templates.sysusers
    );
    let rules = fs::read_to_string(extracted.join("usr/lib/udev/rules.d/70-tethercam.rules"))
        .expect("udev rules");
    assert_eq!(rules, templates.udev_rules_file);
    for required in [
        "ATTR{idVendor}==\"054c\"",
        "SUBSYSTEM==\"video4linux\"",
        "DRIVERS==\"uvcvideo\"",
        "GROUP=\"tethercam\"",
        "TAG+=\"uaccess\"",
        "ENV{DEVTYPE}==\"usb_device\", ATTR{idVendor}==\"046d\", ATTR{idProduct}==\"085e\"",
        "ENV{DEVTYPE}==\"usb_device\", ATTR{idVendor}==\"046d\", ATTR{idProduct}==\"086b\"",
        "ATTR{power/control}=\"on\"",
    ] {
        assert!(rules.contains(required), "{required}");
    }
    assert_eq!(payload.get(..6), Some(&b"\x7fELF\x02\x01"[..]));
    let machine = payload.get(18..20).unwrap();
    assert_eq!(machine, if arch == "amd64" { &[62, 0] } else { &[183, 0] });
    let field = Command::new("dpkg-deb")
        .arg("-f")
        .arg(&archive)
        .arg("Architecture")
        .output()
        .unwrap();
    assert!(field.status.success());
    assert_eq!(field.stdout, format!("{arch}\n").as_bytes());
}

#[test]
#[cfg(target_os = "linux")]
fn debian_assembly_is_reproducible_for_fixed_source_date_epoch() {
    use std::time::{Duration, UNIX_EPOCH};

    let temp = tempfile::tempdir().expect("fixture");
    let binary = temp.path().join("tethercam");
    fs::copy(env!("CARGO_BIN_EXE_tethercam"), &binary).expect("copy executable");
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => return,
    };
    let first = temp.path().join("first.deb");
    let second = temp.path().join("second.deb");
    for (seconds, archive) in [(10, &first), (20, &second)] {
        fs::File::options()
            .write(true)
            .open(&binary)
            .expect("open fixture")
            .set_times(fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(seconds)))
            .expect("set fixture mtime");
        let result = debian(tool(), arch, &binary, archive)
            .env("SOURCE_DATE_EPOCH", "1")
            .output()
            .expect("package command");
        assert!(result.status.success());
    }
    assert_eq!(fs::read(first).unwrap(), fs::read(second).unwrap());
}

#[test]
#[cfg(target_os = "linux")]
fn debian_wrappers_are_private_and_child_output_is_not_reported() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = tempfile::tempdir().expect("fixture");
    let packager = fixture.path().join("dpkg-deb");
    assert!(
        Command::new("rustc")
            .args(["--edition=2024", "-Dwarnings"])
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/debian_packager.rs"))
            .arg("-o")
            .arg(&packager)
            .status()
            .expect("compile packager fixture")
            .success()
    );
    let modes = fixture.path().join("modes");
    for (name, mode, mask) in [
        ("trusted", 0o700, "000"),
        ("sticky", 0o1777, "000"),
        ("restricted", 0o700, "777"),
    ] {
        let parent = fixture.path().join(name);
        fs::create_dir(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(mode)).unwrap();
        let archive = parent.join("out.deb");
        let mut shell = Command::new("sh");
        shell.args([
            "-c",
            &format!("umask {mask}; exec \"$@\""),
            "sh",
            env!("CARGO_BIN_EXE_tethercam-tools"),
        ]);
        let result = debian(shell, "amd64", &packager, &archive)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", fixture.path().display()),
            )
            .env("TMPDIR", &parent)
            .env("LLVM_PROFILE_FILE", "/dev/null")
            .env("MODES", &modes)
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1));
        assert_eq!(result.stderr, b"dpkg-deb failed: exit status: 37\n");
        assert_eq!(result.stdout, [] as [u8; 0]);
        assert_eq!(fs::read(&modes).unwrap(), b"700\n700\n");
        assert_eq!(fs::read_dir(parent).unwrap().count(), 0);
    }
}

#[test]
#[cfg(target_os = "linux")]
fn debian_extreme_umask_restores_modes_and_cleans_wrappers() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let staging = temp.path().join("staging");
    fs::create_dir(&staging).unwrap();
    let binary = temp.path().join("binary");
    fs::write(&binary, b"binary").unwrap();
    let archive = temp.path().join("archive.deb");
    for mask in ["000", "777"] {
        let mut shell = Command::new("sh");
        shell.args([
            "-c",
            &format!("umask {mask}; exec \"$@\""),
            "sh",
            env!("CARGO_BIN_EXE_tethercam-tools"),
        ]);
        let result = debian(shell, "amd64", &binary, &archive)
            .env("TMPDIR", &staging)
            .env("LLVM_PROFILE_FILE", "/dev/null")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(fs::read_dir(&staging).unwrap().count(), 0);
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 3);
        let result = Command::new("dpkg-deb")
            .arg("-f")
            .arg(&archive)
            .arg("Package")
            .output()
            .unwrap();
        assert!(result.status.success());
        assert_eq!(result.stdout, b"tethercam\n");
        assert_eq!(
            archive.metadata().unwrap().permissions().mode() & 0o7777,
            0o600
        );
        fs::remove_file(&archive).unwrap();
    }
}

#[test]
#[cfg(target_os = "linux")]
fn debian_rejects_fifo_without_a_writer() {
    let fixture = tempfile::tempdir().unwrap();
    let fifo = fixture.path().join("pipe");
    let alias = fixture.path().join("alias");
    let archive = fixture.path().join("out.deb");
    rustix::fs::mkfifoat(rustix::fs::CWD, &fifo, rustix::fs::Mode::RUSR).unwrap();
    std::os::unix::fs::symlink(&fifo, &alias).unwrap();
    let device = Path::new("/dev/null");
    let device_alias = fixture.path().join("device-alias");
    std::os::unix::fs::symlink(device, &device_alias).unwrap();
    for input in [&fifo, &alias, device, &device_alias] {
        let mut bounded = Command::new("timeout");
        bounded.args(["3", env!("CARGO_BIN_EXE_tethercam-tools")]);
        let result = debian(bounded, "amd64", input, &archive).output().unwrap();
        assert_eq!(result.status.code(), Some(1));
        assert_eq!(result.stderr, b"utility I/O failed\n");
        assert!(!archive.exists());
    }
}

#[test]
#[cfg(target_os = "linux")]
fn debian_archive_modes_and_existing_destinations_are_safe() {
    use std::os::unix::fs::{PermissionsExt, symlink};

    let temp = tempfile::tempdir().expect("fixture");
    let binary = temp.path().join("binary");
    fs::write(&binary, b"synthetic binary").expect("binary");
    let archive = temp.path().join("archive.deb");
    let mut shell = Command::new("sh");
    shell
        .arg("-c")
        .arg("umask 077; exec \"$@\"")
        .arg("sh")
        .arg(env!("CARGO_BIN_EXE_tethercam-tools"));
    let result = debian(shell, "amd64", &binary, &archive)
        .output()
        .expect("package command");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(result.stdout, [] as [u8; 0]);
    assert_eq!(result.stderr, [] as [u8; 0]);
    assert_eq!(
        archive.metadata().unwrap().permissions().mode() & 0o7777,
        0o600
    );
    let listing = Command::new("dpkg-deb")
        .arg("-c")
        .arg(&archive)
        .output()
        .expect("list");
    assert!(listing.status.success());
    let listing = String::from_utf8(listing.stdout).expect("listing");
    for path in [
        "./",
        "./usr/",
        "./usr/bin/",
        "./usr/lib/",
        "./usr/lib/systemd/",
        "./usr/lib/systemd/system/",
        "./usr/lib/sysusers.d/",
        "./usr/lib/udev/",
        "./usr/lib/udev/rules.d/",
    ] {
        assert!(
            listing
                .lines()
                .any(|line| line.starts_with("drwxr-xr-x") && line.ends_with(path)),
            "{listing}"
        );
    }
    assert!(
        listing
            .lines()
            .any(|line| line.starts_with("-rwxr-xr-x root/root")
                && line.ends_with(" ./usr/bin/tethercam")),
        "{listing}"
    );
    for file in [
        " ./usr/lib/systemd/system/tethercam.service",
        " ./usr/lib/systemd/system/tethercam@.service",
        " ./usr/lib/sysusers.d/tethercam.conf",
        " ./usr/lib/udev/rules.d/70-tethercam.rules",
    ] {
        assert!(
            listing
                .lines()
                .any(|line| line.starts_with("-rw-r--r-- root/root") && line.ends_with(file)),
            "{listing}"
        );
    }
    let alias = temp.path().join("alias");
    fs::hard_link(&binary, &alias).expect("hard link");
    let link = temp.path().join("link");
    symlink(&binary, &link).expect("symbolic link");
    let dangling = temp.path().join("dangling");
    symlink(temp.path().join("absent"), &dangling).expect("dangling link");
    let original = fs::read(&archive).expect("archive");
    for destination in [&binary, &alias, &link, &dangling, temp.path(), &archive] {
        let result = debian(tool(), "amd64", &binary, destination)
            .output()
            .expect("package command");
        assert!(!result.status.success());
        assert_eq!(result.stdout, [] as [u8; 0]);
        assert_eq!(fs::read(&binary).expect("binary"), b"synthetic binary");
        assert_eq!(fs::read(&archive).expect("archive"), original);
    }
    assert!(!temp.path().join("absent").exists());
}

#[test]
#[cfg(not(target_os = "linux"))]
fn actual_debian_command_rejects_unsupported_host() {
    let temp = tempfile::tempdir().expect("fixture");
    let binary = temp.path().join("binary");
    let package = temp.path().join("package.deb");
    let result = debian(tool(), "amd64", &binary, &package)
        .output()
        .expect("debian command");
    assert_eq!(result.status.code(), Some(1));
    assert_eq!(result.stdout, [] as [u8; 0]);
    assert_eq!(result.stderr, b"Debian packaging requires Linux\n");
    assert!(!package.exists());
}

fn isolated(program: &std::ffi::OsStr) -> Command {
    let mut cmd = Command::new(program);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().contains("CARGO_LLVM_COV")
            || matches!(
                name.to_str(),
                Some("RUSTC_WRAPPER" | "RUSTC_WORKSPACE_WRAPPER")
            )
        {
            cmd.env_remove(name);
        }
    }
    cmd
}

fn native(root: &Path, args: &[&str]) -> std::io::Result<Output> {
    isolated(std::ffi::OsStr::new(env!("CARGO")))
        .args(args)
        .current_dir(root)
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env_remove("CARGO_ENCODED_RUSTFLAGS")
        .env_remove("RUSTFLAGS")
        .env_remove("LLVM_PROFILE_FILE")
        .env_remove("CARGO_LLVM_COV")
        .output()
}

fn gate(root: &Path) -> std::io::Result<Output> {
    isolated(std::ffi::OsStr::new(env!("CARGO_BIN_EXE_tethercam-tools")))
        .arg("coverage-gate")
        .current_dir(root)
        .env("CI", "true")
        .env("CARGO_TARGET_DIR", root.join("target"))
        .env_remove("CARGO_LLVM_COV")
        .output()
}

/// An executed line whose `else` branch never runs: line and function coverage stay complete.
const REGION_ONLY: &str = "pub fn used() -> u32 { if std::hint::black_box(true) { 1 } else { 2 } }\n#[cfg(test)] mod tests;\n";

/// One `data[0].totals` entry of the unfiltered JSON the failed gate left behind.
fn totals(root: &Path, kind: &str) -> serde_json::Value {
    let json = fs::read_to_string(root.join("coverage/coverage.json")).expect("json report");
    let report: serde_json::Value = serde_json::from_str(&json).expect("report json");
    report["data"][0]["totals"][kind].clone()
}

#[test]
fn native_gate_rejects_uncovered_nested_tests_support_empty_and_stale_profiles() {
    let temp = tempfile::tempdir().expect("fixture");
    let root = temp.path();
    fs::create_dir_all(root.join("src/tests")).expect("directories");
    fs::write(
        root.join("Cargo.toml"),
        "[package]\nname='coverage-acceptance'\nversion='0.0.0'\nedition='2024'\n",
    )
    .expect("manifest");
    let source = "pub fn used() -> u32 { 1 }\n#[cfg(test)] mod tests;\n";
    fs::write(root.join("src/lib.rs"), source).expect("source");
    fs::write(
        root.join("src/tests/mod.rs"),
        "#[test] fn exercised() { assert_eq!(crate::used(), 1); }\n",
    )
    .expect("tests");
    let collect = || {
        let output = native(root, &["llvm-cov", "clean", "--workspace"]).expect("native clean");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let output = native(root, &["llvm-cov", "--no-report"]).expect("collect");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    collect();
    let output = gate(root).expect("gate process");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    for (path, content, region_only) in [
        ("src/lib.rs", format!("{source}pub fn uncovered() -> u32 {{ 42 }}\n"), false),
        ("src/tests/mod.rs", "#[test] fn exercised() { assert_eq!(crate::used(), 1); }\nfn uncovered_test_helper() -> u32 { 42 }\n".into(), false),
        ("src/test_support.rs", "pub fn uncovered_support() -> u32 { 42 }\n".into(), false),
        // The #88 case: the line runs, only the `else` region on it never does.
        ("src/lib.rs", REGION_ONLY.into(), true),
    ] {
        fs::write(root.join("src/lib.rs"), if path == "src/test_support.rs" { format!("{source}pub mod test_support;\n") } else { source.into() }).expect("reset");
        fs::write(root.join("src/tests/mod.rs"), "#[test] fn exercised() { assert_eq!(crate::used(), 1); }\n").expect("reset tests");
        fs::write(root.join(path), content).expect("mutation");
        collect();
        let output = gate(root).expect("gate process");
        assert!(!output.status.success(), "accepted uncovered {path}");
        // Failures name the toolchain and leave a text report where `^0` marks unexecuted regions.
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("TOOLCHAIN: rustc "), "{stdout}");
        assert!(stdout.contains("coverage/uncovered.txt"), "{stdout}");
        let report = fs::read_to_string(root.join("coverage/uncovered.txt")).expect("text report");
        if region_only {
            // Every line executed: only the region counters can have failed the gate.
            let lines = totals(root, "lines");
            assert_eq!(lines["count"], lines["covered"], "not region-only: {lines}");
            let regions = totals(root, "regions");
            assert!(regions["covered"].as_u64() < regions["count"].as_u64(), "{regions}");
            assert!(report.contains("^0"), "{report}");
        } else {
            assert!(report.contains("|      0|"), "{report}");
        }
    }
    // Cleaning removes old green profiles. An empty collection cannot reuse their success.
    assert!(
        native(root, &["llvm-cov", "clean", "--workspace"])
            .expect("clean")
            .status
            .success()
    );
    assert!(!gate(root).expect("gate process").status.success());
    // A malformed raw profile must fail native merge, even alongside otherwise valid inputs.
    collect();
    let raw = root.join("target/llvm-cov-target");
    fs::write(raw.join("malformed.profraw"), b"not a raw profile").expect("malformed profile");
    assert!(!gate(root).expect("gate process").status.success());
    fs::write(root.join("src/lib.rs"), "// No executable source\n").expect("empty aggregate");
    collect();
    assert!(!gate(root).expect("empty native gate").status.success());
}

#[test]
#[cfg(unix)]
fn aggregate_fifos_and_directories_fail_promptly_on_every_input_path() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let temp = tempfile::tempdir().expect("synthetic inputs");
    let files =
        ["frames", "packets", "metrics", "source", "media"].map(|name| temp.path().join(name));
    let contents = [
        format!("#tb 0: 1/1\n0,0,0,1,1,{}\n", "a".repeat(64)).into_bytes(),
        br#"{"packets":[{"pts_time":"0"},{"pts_time":"1"}]}"#.to_vec(),
        b"real 1\nuser 0\nsys 0\n1 maximum resident set size\n".to_vec(),
        b"fetch_s\n1\n".to_vec(),
        vec![0],
    ];
    for (path, bytes) in files.iter().zip(&contents) {
        fs::write(path, bytes).expect("synthetic file");
    }
    for path in files.iter().take(4) {
        for fifo in [true, false] {
            fs::remove_file(path).expect("replace input");
            if fifo {
                assert!(
                    Command::new("/usr/bin/mkfifo")
                        .arg(path)
                        .status()
                        .expect("owned synthetic FIFO")
                        .success()
                );
            } else {
                fs::create_dir(path).expect("nonregular input");
            }
            let mut child = tool()
                .arg("profile-summary")
                .args(&files)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .expect("utility");
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut expired = false;
            while child.try_wait().expect("poll").is_none() {
                if Instant::now() >= deadline {
                    expired = true;
                    child.kill().expect("stop exact blocked utility");
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let output = child.wait_with_output().expect("join owned utility");
            assert!(!expired, "aggregate input blocked on open/read");
            assert_eq!(output.status.code(), Some(1));
            assert_eq!(output.stdout, [] as [u8; 0]);
            assert_eq!(output.stderr, b"invalid or empty profiling measurements\n");
            if fifo {
                fs::remove_file(path).expect("remove FIFO");
            } else {
                fs::remove_dir(path).expect("remove directory");
            }
            let original = files
                .iter()
                .position(|file| file == path)
                .expect("input index");
            fs::write(path, contents.get(original).expect("original input")).expect("restore");
        }
    }
}

#[test]
fn actual_verifier_uses_pipe_owned_server_and_never_opens_a_camera() {
    let temp = tempfile::tempdir().expect("temp");
    let program = temp.path().join("verification-fixture");
    assert!(
        Command::new("rustc")
            .args(["--edition=2024", "-D", "warnings"])
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/verification_client.rs")
            )
            .arg("-o")
            .arg(&program)
            .status()
            .expect("fixture compiler")
            .success()
    );
    let cfg_path = temp.path().join("cfg.toml");
    let mut cfg = tethercam::config::Config::generate().expect("cfg");
    cfg.rtsp_address = "127.0.0.1".parse().expect("ip");
    cfg.onvif_address = "127.0.0.1".parse().expect("ip");
    cfg.create(&cfg_path).expect("protected config");
    let output = temp.path().join("verification");
    let result = tool()
        .arg("verify")
        .arg("snapshot")
        .arg(&program)
        .arg(&cfg_path)
        .arg(&output)
        .args([&program, &program, &program])
        .arg("-")
        .output()
        .expect("actual CLI");
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let metrics = fs::read_to_string(output.join("profile-server.metrics"))
        .expect("native resource accounting");
    assert!(metrics.contains("real"));
    assert!(output.join("still.jpg.inspection.json").is_file());
    let result = tool()
        .args(["usbip-local", "attach"])
        .env("CI", "true")
        .output()
        .expect("guard");
    assert!(!result.status.success());
}

#[test]
fn actual_cli_broken_output_fails_before_native_gate_or_filesystem_mutation() {
    for cmd in ["coverage-gate", "make-help"] {
        let (reader, writer) = std::io::pipe().expect("pipe");
        drop(reader);
        let result = tool()
            .arg(cmd)
            .stdout(writer)
            .output()
            .expect("closed output CLI");
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("utility I/O failed"));
    }
}
