//! Thin native cargo-llvm-cov invocation. No coverage data is parsed here.
//!
//! References:
//! - <https://github.com/taiki-e/cargo-llvm-cov#command-line-interface>

use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::Error;

/// Escape a filesystem path for LLVM's regular expression filter.
fn escape(path: &Path) -> Result<String, Error> {
    let path = path
        .to_str()
        .ok_or(Error::Invalid("non-UTF-8 coverage source root"))?;
    let mut escaped = String::new();
    for ch in path.chars() {
        if "\\.^$|?*+()[]{}".contains(ch) {
            escaped.push('\\');
        }
        escaped.push(ch);
    }
    Ok(escaped)
}

/// Filtered text report written when the native gate fails.
const TEXT_REPORT: &str = "coverage/uncovered.txt";

/// Enforcement scope for the native `cargo-llvm-cov` gate.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// Linux CI, or local Linux with both VHCI and `TETHERCAM_V4L2=1`: enforce 100% across every
    /// compiled file under `src/` except the owner-approved `src/media/vaapi/native.rs` GPU leaf.
    Strict,
    /// Local non-CI Linux without VHCI and/or `TETHERCAM_V4L2=1`: loudly omit the corresponding
    /// hardware-only Linux leaf adapter(s) in addition to `src/media/vaapi/native.rs`.
    LocalLinux { omit_usb: bool, omit_v4l2: bool },
    /// macOS (local or CI): loudly omit `src/media/vaapi/native.rs` and the two bare hardware leaf
    /// adapters (`nusb_backend.rs` and `icc/native.rs`), while strictly enforcing 100% across every
    /// other macOS-compiled `src/` file (including `icc/native_map.rs`).
    MacOsLeaves,
}

/// Only top-level non-source trees (including the third-party `vendor/` crates), toolchain
/// sources, and the owner-approved hardware-only VA-API leaf adapter are outside the SRC
/// contract.
/// Standard-library sources live under `/rustc/<hash>/` unless the toolchain ships `rust-src`,
/// in which case rustc maps them into the sysroot, so both locations are excluded.
fn ignore(root: &Path, cargo_home: &Path, sysroot: &Path, scope: Scope) -> Result<String, Error> {
    let root = escape(root)?;
    let cargo_home = escape(cargo_home)?;
    let sysroot = escape(sysroot)?;
    let outside = format!(
        "^{root}/(tests|examples|benches|vendor)/|^{root}/src/[^/]+/\\.\\./\\.\\./(tests|examples|benches)/|^/rustc/|^{sysroot}/lib/rustlib/src/|^{cargo_home}/registry/|^{root}/src/media/vaapi/native\\.rs$"
    );
    Ok(match scope {
        Scope::Strict => outside,
        Scope::LocalLinux {
            omit_usb,
            omit_v4l2,
        } => {
            use std::fmt::Write as _;
            let mut filter = outside;
            if omit_usb {
                let _ = write!(filter, "|^{root}/src/transport/usb/nusb_backend\\.rs$");
            }
            if omit_v4l2 {
                let _ = write!(filter, "|^{root}/src/transport/v4l2/native\\.rs$");
            }
            filter
        }
        Scope::MacOsLeaves => format!(
            "{outside}|^{root}/src/transport/usb/nusb_backend\\.rs$|^{root}/src/transport/icc/native\\.rs$"
        ),
    })
}

fn arguments(ignore: &str) -> Vec<OsString> {
    [
        "llvm-cov",
        "report",
        "--no-default-ignore-filename-regex",
        "--failure-mode",
        "any",
        "--fail-uncovered-lines",
        "0",
        "--fail-uncovered-functions",
        "0",
        "--fail-uncovered-regions",
        "0",
        "--fail-under-lines",
        "100",
        "--fail-under-functions",
        "100",
        "--fail-under-regions",
        "100",
        "--show-missing-lines",
        "--json",
        "--output-path",
        "coverage/coverage.json",
        "--ignore-filename-regex",
        ignore,
    ]
    .map(OsString::from)
    .to_vec()
}

/// The same filter as a text report, where `^0` under a line marks an unexecuted region.
fn text_arguments(ignore: &str) -> Vec<OsString> {
    [
        "llvm-cov",
        "report",
        "--no-default-ignore-filename-regex",
        "--text",
        "--output-path",
        TEXT_REPORT,
        "--ignore-filename-regex",
        ignore,
    ]
    .map(OsString::from)
    .to_vec()
}

/// The compiler that instrumented the tests. Region accounting changes between rustc releases.
struct Toolchain {
    release: String,
    sysroot: PathBuf,
}

fn rustc_output(rustc: &OsString, args: [&str; 2]) -> Result<String, Error> {
    let output = Command::new(rustc).args(args).output()?;
    if !output.status.success() {
        return Err(Error::Invalid("cannot query the Rust toolchain"));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|_| Error::Invalid("non-UTF-8 Rust toolchain output"))?;
    let text = text.trim_end();
    if text.is_empty() {
        return Err(Error::Invalid("empty Rust toolchain output"));
    }
    Ok(text.to_owned())
}

fn toolchain(rustc: &OsString) -> Result<Toolchain, Error> {
    let version = rustc_output(rustc, ["--version", "--verbose"])?;
    let release = version.lines().next().unwrap_or_default().to_owned();
    // Not canonicalized: llvm-cov matches the path strings rustc itself recorded.
    let sysroot = PathBuf::from(rustc_output(rustc, ["--print", "sysroot"])?);
    Ok(Toolchain { release, sysroot })
}

#[derive(Clone, Copy)]
struct LocalFixtures {
    vhci: bool,
    v4l2: bool,
}

fn scope(macos: bool, ci_present: bool, fixtures: LocalFixtures) -> Scope {
    if macos {
        Scope::MacOsLeaves
    } else if ci_present || (fixtures.vhci && fixtures.v4l2) {
        Scope::Strict
    } else {
        Scope::LocalLinux {
            omit_usb: !fixtures.vhci,
            omit_v4l2: !fixtures.v4l2,
        }
    }
}

fn cargo_home(
    cargo: Option<OsString>, home: Option<OsString>,
) -> Result<std::path::PathBuf, Error> {
    match (cargo, home) {
        (Some(cargo), _) => Ok(cargo.into()),
        (None, Some(home)) => Ok(Path::new(&home).join(".cargo")),
        (None, None) => Err(Error::Invalid("missing Cargo home")),
    }
}

fn invoke(
    root: &Path, cargo_home: &Path, toolchain: &Toolchain, cargo: &OsString, scope: Scope,
    out: &mut dyn Write,
) -> Result<(), Error> {
    match scope {
        Scope::Strict => {}
        Scope::LocalLinux {
            omit_usb,
            omit_v4l2,
        } => {
            if omit_usb {
                writeln!(
                    out,
                    "LOCAL ONLY: src/transport/usb/nusb_backend.rs threshold is not enforced (no VHCI)"
                )?;
            }
            if omit_v4l2 {
                writeln!(
                    out,
                    "LOCAL ONLY: src/transport/v4l2/native.rs threshold is not enforced (TETHERCAM_V4L2!=1)"
                )?;
            }
        }
        Scope::MacOsLeaves => {
            writeln!(
                out,
                "MACOS LEAVES: src/transport/usb/nusb_backend.rs and src/transport/icc/native.rs are hardware-only leaves (covered on Linux VHCI / owner icc_sample)"
            )?;
        }
    }
    writeln!(
        out,
        "HW ENCODER LEAF: src/media/vaapi/native.rs is a hardware-only GPU leaf (verified via hardware VA-API tests and nredd/kodecs fork gate)"
    )?;
    writeln!(out, "TOOLCHAIN: {}", toolchain.release)?;
    std::fs::create_dir_all(root.join("coverage"))?;
    match std::fs::remove_file(root.join(TEXT_REPORT)) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    let ignore = ignore(root, cargo_home, &toolchain.sysroot, scope)?;
    let status = Command::new(cargo)
        .args(arguments(&ignore))
        .current_dir(root)
        .status()?;
    if !status.success() {
        report_failure(root, cargo, &ignore, out)?;
        return Err(Error::Invalid("native coverage gate failed"));
    }
    Ok(())
}

/// The native summary lists uncovered lines only, so a region-only failure shows no location.
fn report_failure(
    root: &Path, cargo: &OsString, ignore: &str, out: &mut dyn Write,
) -> Result<(), Error> {
    let text = Command::new(cargo)
        .args(text_arguments(ignore))
        .current_dir(root)
        .status();
    if text.is_ok_and(|status| status.success()) {
        writeln!(
            out,
            "Only lines are listed above. Regions and functions: grep -n -B1 '\\^0' {TEXT_REPORT}"
        )?;
    }
    writeln!(
        out,
        "Region accounting differs between rustc releases: compare the TOOLCHAIN line with the CI log; use rustup so `rust-toolchain.toml` selects the same pinned compiler"
    )?;
    Ok(())
}

fn environment(
    root: std::io::Result<std::path::PathBuf>, home: Result<std::path::PathBuf, Error>,
    toolchain: Result<Toolchain, Error>, cargo: &OsString, scope: Scope, out: &mut dyn Write,
) -> Result<(), Error> {
    let root = root?.canonicalize()?;
    let home = home?.canonicalize()?;
    invoke(&root, &home, &toolchain?, cargo, scope, out)
}

pub(super) fn check(out: &mut dyn Write) -> Result<(), Error> {
    writeln!(
        out,
        "SRC: native line/function/region coverage; source tests included"
    )?;
    let scope = scope(
        cfg!(target_os = "macos"),
        std::env::var_os("CI").is_some(),
        LocalFixtures {
            vhci: Path::new("/sys/devices/platform/vhci_hcd.0").is_dir(),
            v4l2: std::env::var_os("TETHERCAM_V4L2").as_deref() == Some(std::ffi::OsStr::new("1")),
        },
    );
    environment(
        std::env::current_dir(),
        cargo_home(std::env::var_os("CARGO_HOME"), std::env::var_os("HOME")),
        toolchain(&std::env::var_os("RUSTC").unwrap_or(OsString::from("rustc"))),
        &std::env::var_os("CARGO").unwrap_or(OsString::from("cargo")),
        scope,
        out,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_toolchain() -> Toolchain {
        Toolchain {
            release: "rustc 0.0.0 (synthetic)".into(),
            sysroot: "/synthetic/sysroot".into(),
        }
    }

    /// Accepts this many complete lines, fails the next write once, then accepts everything.
    /// Failing once keeps a swallowed hint error from being masked by the following hint.
    #[cfg(unix)]
    struct FailAfterLines(usize, bool);
    #[cfg(unix)]
    impl Write for FailAfterLines {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if self.0 == 0 && !self.1 {
                self.1 = true;
                return Err(std::io::Error::other("synthetic output failure"));
            }
            self.0 = self.0.saturating_sub(usize::from(bytes.contains(&b'\n')));
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// The injected `Write` failure, as opposed to any other `Err`.
    #[cfg(unix)]
    fn is_output_failure(error: &Error) -> bool {
        matches!(error, Error::Io(io) if io.to_string() == "synthetic output failure"
            || io.to_string() == "injected")
    }

    #[cfg(unix)]
    fn script(dir: &Path, name: &str, body: &str) -> OsString {
        crate::tests::install_script(dir, name, body).into()
    }

    #[test]
    fn filters_are_root_anchored_and_never_exclude_source_test_names() {
        for scope in [
            Scope::Strict,
            Scope::LocalLinux {
                omit_usb: true,
                omit_v4l2: true,
            },
            Scope::LocalLinux {
                omit_usb: true,
                omit_v4l2: false,
            },
            Scope::LocalLinux {
                omit_usb: false,
                omit_v4l2: true,
            },
            Scope::MacOsLeaves,
        ] {
            let filter = ignore(
                Path::new("/synthetic/repo.with[chars]"),
                Path::new("/synthetic/cargo"),
                Path::new("/synthetic/sys.root"),
                scope,
            )
            .expect("filter");
            assert!(filter.starts_with(
                "^/synthetic/repo\\.with\\[chars\\]/(tests|examples|benches|vendor)/"
            ));
            assert!(filter.contains("|^/rustc/|^/synthetic/sys\\.root/lib/rustlib/src/|"));
            let expect_usb = matches!(
                scope,
                Scope::MacOsLeaves | Scope::LocalLinux { omit_usb: true, .. }
            );
            let expect_v4l2 = matches!(
                scope,
                Scope::LocalLinux {
                    omit_v4l2: true,
                    ..
                }
            );
            assert_eq!(
                filter.contains("src/transport/usb/nusb_backend\\.rs$"),
                expect_usb
            );
            assert_eq!(
                filter.contains("src/transport/v4l2/native\\.rs$"),
                expect_v4l2
            );
            assert_eq!(
                filter.contains("src/transport/icc/native\\.rs$"),
                scope == Scope::MacOsLeaves
            );
            assert!(filter.contains("src/media/vaapi/native\\.rs$"));
            assert!(!filter.contains("src/media/vaapi\\.rs$"));
            assert!(!filter.contains("src/media/select\\.rs$"));
            assert!(!filter.contains("native_map"));
            assert!(!filter.contains("tests\\.rs"));
            let args = arguments(&filter);
            let args: Vec<_> = args.iter().map(|s| s.to_str().expect("utf8")).collect();
            assert!(args.contains(&"--no-default-ignore-filename-regex"));
            for flag in [
                "--fail-uncovered-lines",
                "--fail-uncovered-functions",
                "--fail-uncovered-regions",
            ] {
                let position = args.iter().position(|s| *s == flag).expect("flag");
                assert_eq!(args.get(position + 1), Some(&"0"));
            }
            assert_eq!(args.last(), Some(&filter.as_str()));
            let text = text_arguments(&filter);
            assert!(text.contains(&OsString::from("--text")));
            assert_eq!(text.last(), Some(&OsString::from(&filter)));
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let bad = Path::new(std::ffi::OsStr::from_bytes(&[255]));
            let good = Path::new("/synthetic");
            assert!(ignore(bad, good, good, Scope::Strict).is_err());
            assert!(ignore(good, bad, good, Scope::Strict).is_err());
            assert!(ignore(good, good, bad, Scope::Strict).is_err());
        }
    }

    #[test]
    fn scope_selection_is_exact() {
        for (macos, ci, vhci, v4l2, expected) in [
            (
                false,
                false,
                false,
                false,
                Scope::LocalLinux {
                    omit_usb: true,
                    omit_v4l2: true,
                },
            ),
            (
                false,
                false,
                true,
                false,
                Scope::LocalLinux {
                    omit_usb: false,
                    omit_v4l2: true,
                },
            ),
            (
                false,
                false,
                false,
                true,
                Scope::LocalLinux {
                    omit_usb: true,
                    omit_v4l2: false,
                },
            ),
            (false, false, true, true, Scope::Strict),
            (false, true, false, false, Scope::Strict),
            (false, true, true, false, Scope::Strict),
            (false, true, false, true, Scope::Strict),
            (false, true, true, true, Scope::Strict),
            (true, false, false, false, Scope::MacOsLeaves),
            (true, true, true, true, Scope::MacOsLeaves),
        ] {
            assert!(scope(macos, ci, LocalFixtures { vhci, v4l2 }) == expected);
        }
        assert_eq!(
            cargo_home(Some("/cargo".into()), None).expect("cargo"),
            Path::new("/cargo")
        );
        assert_eq!(
            cargo_home(None, Some("/home".into())).expect("home"),
            Path::new("/home/.cargo")
        );
        assert!(cargo_home(None, None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn toolchain_reports_release_and_sysroot_or_fails() {
        let temp = tempfile::tempdir().expect("temp");
        let sysroot = temp.path().canonicalize().expect("canonical");
        let rustc = script(
            temp.path(),
            "rustc",
            &format!(
                "case \"$1\" in --print) echo '{}';; *) echo 'rustc 1.2.3 (synthetic)'; echo 'host: x';; esac",
                sysroot.display()
            ),
        );
        let found = toolchain(&rustc).expect("toolchain");
        assert_eq!(found.release, "rustc 1.2.3 (synthetic)");
        assert_eq!(found.sysroot, sysroot);
        // Symlinked sysroots are reported as rustc spells them.
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&sysroot, &link).expect("symlink");
        let linked = script(
            temp.path(),
            "linked",
            &format!(
                "case \"$1\" in --print) echo '{}';; *) echo 'rustc 1.2.3';; esac",
                link.display()
            ),
        );
        assert_eq!(toolchain(&linked).expect("linked").sysroot, link);
        let invalid = script(temp.path(), "invalid", "printf '\\377'");
        assert!(toolchain(&invalid).is_err());
        let no_sysroot = script(
            temp.path(),
            "no-sysroot",
            "case \"$1\" in --print) exit 1;; *) echo 'rustc 1.2.3';; esac",
        );
        assert!(toolchain(&no_sysroot).is_err());
        assert!(toolchain(&"/usr/bin/false".into()).is_err());
        assert!(toolchain(&"/missing-fixture".into()).is_err());
        // Silent output is not a toolchain.
        assert!(toolchain(&"/usr/bin/true".into()).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn scope_banners_announce_omitted_leaves_and_propagate_write_errors() {
        let temp = tempfile::tempdir().expect("temp");
        let home = Path::new("/synthetic/cargo");
        let tc = fake_toolchain();
        let cargo = OsString::from("/usr/bin/true");
        let mut output = Vec::new();
        invoke(
            temp.path(),
            home,
            &tc,
            &cargo,
            Scope::LocalLinux {
                omit_usb: true,
                omit_v4l2: true,
            },
            &mut output,
        )
        .expect("local result");
        let text = String::from_utf8(output).expect("text");
        assert!(text.contains("LOCAL ONLY"));
        assert!(text.contains("src/transport/usb/nusb_backend.rs"));
        assert!(text.contains("src/transport/v4l2/native.rs"));
        assert!(text.contains("HW ENCODER LEAF: src/media/vaapi/native.rs"));
        assert!(text.contains("TOOLCHAIN: rustc 0.0.0 (synthetic)"));
        for single in [
            Scope::LocalLinux {
                omit_usb: true,
                omit_v4l2: false,
            },
            Scope::LocalLinux {
                omit_usb: false,
                omit_v4l2: true,
            },
        ] {
            let mut single_out = Vec::new();
            invoke(temp.path(), home, &tc, &cargo, single, &mut single_out).expect("single");
            assert!(
                String::from_utf8(single_out)
                    .expect("utf8")
                    .contains("LOCAL ONLY")
            );
        }
        let mut output = Vec::new();
        invoke(
            temp.path(),
            home,
            &tc,
            &cargo,
            Scope::MacOsLeaves,
            &mut output,
        )
        .expect("macos leaves result");
        let text = String::from_utf8(output).expect("text");
        assert!(text.contains("MACOS LEAVES"));
        assert!(text.contains("src/transport/usb/nusb_backend.rs"));
        assert!(text.contains("src/transport/icc/native.rs"));
        assert!(text.contains("HW ENCODER LEAF: src/media/vaapi/native.rs"));
        assert!(text.contains("TOOLCHAIN: rustc 0.0.0 (synthetic)"));
        let mut output = Vec::new();
        invoke(temp.path(), home, &tc, &cargo, Scope::Strict, &mut output).expect("strict result");
        let text = String::from_utf8(output).expect("text");
        assert!(!text.contains("LOCAL ONLY"));
        assert!(!text.contains("MACOS LEAVES"));
        assert!(text.contains("HW ENCODER LEAF: src/media/vaapi/native.rs"));
        assert!(text.contains("TOOLCHAIN: rustc 0.0.0 (synthetic)"));
        for scope in [
            Scope::Strict,
            Scope::LocalLinux {
                omit_usb: true,
                omit_v4l2: true,
            },
            Scope::LocalLinux {
                omit_usb: false,
                omit_v4l2: true,
            },
            Scope::MacOsLeaves,
        ] {
            assert!(
                invoke(
                    temp.path(),
                    home,
                    &tc,
                    &cargo,
                    scope,
                    &mut crate::tests::Broken
                )
                .is_err()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn native_commands_control_the_result_and_failures_name_regions_and_toolchain() {
        use std::os::unix::ffi::OsStrExt;
        let temp = tempfile::tempdir().expect("temp");
        let home = Path::new("/synthetic/cargo");
        let tc = fake_toolchain();
        // The gate fails and the text report succeeds: both hints, in order.
        let text_ok = script(
            temp.path(),
            "cargo-text-ok",
            "case \"$*\" in *--fail-under-lines*) exit 1;; *) exit 0;; esac",
        );
        let mut output = Vec::new();
        assert!(invoke(temp.path(), home, &tc, &text_ok, Scope::Strict, &mut output).is_err());
        let text = String::from_utf8(output).expect("text");
        assert!(text.contains("grep -n -B1 '\\^0' coverage/uncovered.txt"));
        assert!(text.contains("`rust-toolchain.toml`"));
        // Both native commands fail: only the toolchain hint is printed.
        let mut output = Vec::new();
        let false_cargo = OsString::from("/usr/bin/false");
        assert!(
            invoke(
                temp.path(),
                home,
                &tc,
                &false_cargo,
                Scope::Strict,
                &mut output
            )
            .is_err()
        );
        let text = String::from_utf8(output).expect("text");
        assert!(!text.contains("grep"));
        assert!(text.contains("`rust-toolchain.toml`"));
        // Operator output failures surface from each line, not the gate's own failure:
        // `accepted = 1` fails `TOOLCHAIN:` after `HW ENCODER LEAF:`; `2` and `3` fail the hints
        // when the text report succeeds; `2` fails the toolchain hint when both commands fail.
        for (cargo, accepted) in [
            (&text_ok, 1),
            (&text_ok, 2),
            (&text_ok, 3),
            (&false_cargo, 2),
        ] {
            let error = invoke(
                temp.path(),
                home,
                &tc,
                cargo,
                Scope::Strict,
                &mut FailAfterLines(accepted, false),
            )
            .expect_err("hint write must fail");
            assert!(is_output_failure(&error), "{accepted}: {error:?}");
        }
        // Control: with room for every line the failure is the gate's own.
        let error = invoke(
            temp.path(),
            home,
            &tc,
            &text_ok,
            Scope::Strict,
            &mut FailAfterLines(4, false),
        )
        .expect_err("gate fails");
        assert!(matches!(
            error,
            Error::Invalid("native coverage gate failed")
        ));
        FailAfterLines(0, false).flush().expect("flush");
        let ignore = "x";
        for cargo in [&text_ok, &false_cargo] {
            let error = report_failure(temp.path(), cargo, ignore, &mut crate::tests::Broken)
                .expect_err("hint write must fail");
            assert!(is_output_failure(&error), "{error:?}");
        }
        assert!(
            invoke(
                temp.path(),
                home,
                &tc,
                &"/missing-fixture".into(),
                Scope::Strict,
                &mut Vec::new()
            )
            .is_err()
        );
        assert!(
            invoke(
                temp.path(),
                Path::new(std::ffi::OsStr::from_bytes(&[255])),
                &tc,
                &"/usr/bin/true".into(),
                Scope::Strict,
                &mut Vec::new()
            )
            .is_err()
        );
    }

    #[test]
    fn filesystem_and_environment_failures_fail_before_native_reporting() {
        let temp = tempfile::tempdir().expect("temp");
        let cargo = OsString::from("/usr/bin/true");
        let error = || Error::Invalid("injected");
        let run = |root, home, toolchain| {
            environment(
                root,
                home,
                toolchain,
                &cargo,
                Scope::Strict,
                &mut Vec::new(),
            )
        };
        assert!(
            run(
                Err(std::io::Error::other("cwd")),
                Err(error()),
                Ok(fake_toolchain())
            )
            .is_err()
        );
        assert!(
            run(
                Ok(temp.path().join("missing")),
                Err(error()),
                Ok(fake_toolchain())
            )
            .is_err()
        );
        assert!(run(Ok(temp.path().into()), Err(error()), Ok(fake_toolchain())).is_err());
        assert!(
            run(
                Ok(temp.path().into()),
                Ok(temp.path().join("missing")),
                Ok(fake_toolchain())
            )
            .is_err()
        );
        assert!(run(Ok(temp.path().into()), Ok(temp.path().into()), Err(error())).is_err());
        run(
            Ok(temp.path().into()),
            Ok(temp.path().into()),
            Ok(fake_toolchain()),
        )
        .expect("native");
        std::fs::remove_dir(temp.path().join("coverage")).expect("remove directory");
        std::fs::write(temp.path().join("coverage"), b"not a directory").expect("file");
        assert!(
            invoke(
                temp.path(),
                temp.path(),
                &fake_toolchain(),
                &cargo,
                Scope::Strict,
                &mut Vec::new()
            )
            .is_err()
        );
        std::fs::remove_file(temp.path().join("coverage")).expect("remove file");
        // A stale report is replaced; one that cannot be removed fails before native work.
        std::fs::create_dir_all(temp.path().join(TEXT_REPORT)).expect("report directory");
        std::fs::write(temp.path().join(TEXT_REPORT).join("keep"), b"x").expect("occupied");
        assert!(
            invoke(
                temp.path(),
                temp.path(),
                &fake_toolchain(),
                &cargo,
                Scope::Strict,
                &mut Vec::new()
            )
            .is_err()
        );
        std::fs::remove_dir_all(temp.path().join(TEXT_REPORT)).expect("clear");
        std::fs::write(temp.path().join(TEXT_REPORT), b"stale").expect("stale");
        invoke(
            temp.path(),
            temp.path(),
            &fake_toolchain(),
            &cargo,
            Scope::Strict,
            &mut Vec::new(),
        )
        .expect("stale report removed");
        assert!(!temp.path().join(TEXT_REPORT).exists());
    }
}
