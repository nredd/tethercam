//! Ephemeral hosted-runner `v4l2loopback` prerequisites and exact synthetic-device permissions.
//!
//! Only touches a newly loaded `v4l2loopback` node labeled `tethercam-ci-v4l2` on verified
//! ephemeral GitHub-hosted Linux runners. Never touches physical `/dev/video*` cameras.
//!
//! References:
//! - <https://github.com/umlaeute/v4l2loopback>
//! - <https://docs.github.com/en/actions/reference/variables-reference>

use std::ffi::{OsStr, OsString};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use super::Error;

/// Exact card label assigned to the synthetic CI `v4l2loopback` node.
const CARD_LABEL: &str = "tethercam-ci-v4l2";

fn invalid() -> Error {
    Error::Invalid(
        "V4L2 loopback requires a verified ephemeral GitHub Linux runner and synthetic node",
    )
}

fn authorize(env: &mut dyn FnMut(&str) -> Option<OsString>, linux: bool) -> Result<(), Error> {
    for (name, value) in [
        ("CI", "true"),
        ("GITHUB_ACTIONS", "true"),
        ("RUNNER_ENVIRONMENT", "github-hosted"),
        ("RUNNER_OS", "Linux"),
    ] {
        if env(name).as_deref() != Some(OsStr::new(value)) {
            return Err(invalid());
        }
    }
    if !linux {
        return Err(invalid());
    }
    Ok(())
}

/// Native argv only; discard output on failure rather than echoing privileged diagnostics.
fn command(program: &Path, args: &[OsString]) -> Result<String, Error> {
    let output = Command::new(program)
        .args(args)
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("LC_ALL", "C")
        .output()?;
    if !output.status.success() {
        return Err(Error::Invalid("V4L2 native command failed"));
    }
    String::from_utf8(output.stdout).map_err(|_| Error::Invalid("invalid native command output"))
}

fn argv(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

fn identity(text: &str) -> Result<u32, Error> {
    let text = text.trim_end_matches('\n');
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid());
    }
    text.parse().map_err(|_| invalid())
}

fn validate_release(text: &str) -> Result<&str, Error> {
    let release = text.trim_end_matches('\n');
    if release.is_empty()
        || release.len() > 128
        || !release
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        return Err(invalid());
    }
    Ok(release)
}

fn parse_video_suffix(name: &OsStr) -> Option<u32> {
    let text = name.to_str()?;
    let suffix = text.strip_prefix("video")?;
    if suffix.is_empty() || !suffix.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if suffix.len() > 1 && suffix.starts_with('0') {
        return None;
    }
    suffix.parse().ok()
}

fn entries(path: &Path) -> std::io::Result<Vec<PathBuf>> {
    fs::read_dir(path)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect()
}

#[cfg(unix)]
fn character(path: &Path) -> Result<bool, Error> {
    use std::os::unix::fs::FileTypeExt;
    Ok(fs::symlink_metadata(path)?.file_type().is_char_device())
}

#[cfg(not(unix))]
fn character(_path: &Path) -> Result<bool, Error> {
    Err(invalid())
}

struct Host<'a> {
    root: &'a Path,
    entries: fn(&Path) -> std::io::Result<Vec<PathBuf>>,
    exec: fn(&Path, &[OsString]) -> Result<String, Error>,
    pause: fn(Duration),
    character: fn(&Path) -> Result<bool, Error>,
}

impl Host<'_> {
    fn call(&self, program: &str, args: &[&str]) -> Result<String, Error> {
        (self.exec)(Path::new(program), &argv(args))
    }

    fn find_synthetic_node(&self) -> Result<Option<PathBuf>, Error> {
        let v4l_dir = self.root.join("sys/class/video4linux");
        if !v4l_dir.is_dir() {
            return Ok(None);
        }
        let mut nodes = (self.entries)(&v4l_dir)?;
        nodes.sort();
        for entry in nodes {
            let Some(number) = entry.file_name().and_then(parse_video_suffix) else {
                continue;
            };
            let Ok(label) = fs::read_to_string(entry.join("name")) else {
                continue;
            };
            if label.trim() != CARD_LABEL {
                continue;
            }
            let dev_node = self.root.join(format!("dev/video{number}"));
            if (self.character)(&dev_node)? {
                return Ok(Some(dev_node));
            }
        }
        Ok(None)
    }

    fn prepare(&self) -> Result<(), Error> {
        let uname = self.call("/usr/bin/uname", &["-r"])?;
        let release = validate_release(&uname)?;
        let extra = format!("linux-modules-extra-{release}");
        let headers = format!("linux-headers-{release}");
        self.call(
            "/usr/bin/sudo",
            &["--", "/usr/bin/apt-get", "update", "-qq"],
        )?;
        self.call(
            "/usr/bin/sudo",
            &[
                "--",
                "/usr/bin/apt-get",
                "install",
                "-y",
                &extra,
                &headers,
                "v4l2loopback-dkms",
            ],
        )?;
        self.call(
            "/usr/bin/sudo",
            &[
                "--",
                "/usr/sbin/modprobe",
                "v4l2loopback",
                "exclusive_caps=0",
                "card_label=tethercam-ci-v4l2",
            ],
        )?;
        for _ in 0..50 {
            if let Some(node) = self.find_synthetic_node()? {
                let uid = identity(&self.call("/usr/bin/id", &["-u"])?)?;
                let gid = identity(&self.call("/usr/bin/id", &["-g"])?)?;
                let args = vec![
                    OsString::from("--"),
                    OsString::from("/usr/bin/chown"),
                    OsString::from(format!("{uid}:{gid}")),
                    node.into_os_string(),
                ];
                (self.exec)(Path::new("/usr/bin/sudo"), &args)?;
                return Ok(());
            }
            (self.pause)(Duration::from_millis(100));
        }
        Err(Error::Invalid(
            "synthetic v4l2loopback device did not enumerate",
        ))
    }

    fn detach(&self) -> Result<(), Error> {
        if self.root.join("sys/module/v4l2loopback").is_dir() {
            self.call(
                "/usr/bin/sudo",
                &["--", "/usr/sbin/modprobe", "-r", "v4l2loopback"],
            )?;
        }
        Ok(())
    }

    fn action(&self, action: &OsStr) -> Result<(), Error> {
        match action.to_str() {
            Some("prepare") => self.prepare(),
            Some("detach") => self.detach(),
            _ => Err(Error::Usage),
        }
    }
}

fn execute(action: &OsStr, permission: Result<(), Error>, host: &Host<'_>) -> Result<(), Error> {
    permission?;
    if identity(&host.call("/usr/bin/id", &["-u"])?)? == 0 {
        return Err(invalid());
    }
    host.action(action)
}

pub(super) fn run(action: &OsStr) -> Result<(), Error> {
    execute(
        action,
        authorize(&mut |key| std::env::var_os(key), cfg!(target_os = "linux")),
        &Host {
            root: Path::new("/"),
            entries,
            exec: command,
            pause: std::thread::sleep,
            character,
        },
    )
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    #[derive(Default)]
    struct Calls {
        argv: Vec<(PathBuf, Vec<OsString>)>,
        fail_at: usize,
        sleeps: usize,
        character: bool,
        character_error: bool,
        uid: String,
        gid: String,
        uname: String,
    }
    thread_local! { static CALLS: RefCell<Calls> = RefCell::default(); }

    fn reset() {
        CALLS.with(|c| {
            *c.borrow_mut() = Calls {
                fail_at: usize::MAX,
                character: true,
                uid: "1001\n".into(),
                gid: "1002\n".into(),
                uname: "6.8.0-1020-azure\n".into(),
                ..Calls::default()
            };
        });
    }

    fn fake_exec(program: &Path, args: &[OsString]) -> Result<String, Error> {
        CALLS.with(|c| {
            let mut c = c.borrow_mut();
            c.argv.push((program.to_path_buf(), args.to_vec()));
            if c.argv.len() == c.fail_at {
                return Err(invalid());
            }
            if program == Path::new("/usr/bin/id") {
                return Ok(if args == argv(&["-u"]) {
                    c.uid.clone()
                } else {
                    c.gid.clone()
                });
            }
            if program == Path::new("/usr/bin/uname") {
                return Ok(c.uname.clone());
            }
            Ok(String::new())
        })
    }

    fn fake_pause(_duration: Duration) {
        CALLS.with(|c| c.borrow_mut().sleeps += 1);
    }

    fn fake_character(_path: &Path) -> Result<bool, Error> {
        CALLS.with(|c| {
            let c = c.borrow();
            if c.character_error {
                Err(invalid())
            } else {
                Ok(c.character)
            }
        })
    }

    fn host(root: &Path) -> Host<'_> {
        Host {
            root,
            entries,
            exec: fake_exec,
            pause: fake_pause,
            character: fake_character,
        }
    }

    fn put(root: &Path, rel: &str, contents: &str) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(path, contents).expect("write");
    }

    #[test]
    fn authorization_and_parsers_are_fail_closed() {
        let mut full = |key: &str| {
            Some(OsString::from(match key {
                "RUNNER_ENVIRONMENT" => "github-hosted",
                "RUNNER_OS" => "Linux",
                _ => "true",
            }))
        };
        assert!(authorize(&mut full, true).is_ok());
        assert!(authorize(&mut full, false).is_err());
        for missing in ["CI", "GITHUB_ACTIONS", "RUNNER_ENVIRONMENT", "RUNNER_OS"] {
            let mut env = |key: &str| {
                if key == missing { None } else { full(key) }
            };
            assert!(authorize(&mut env, true).is_err());
        }

        assert_eq!(identity("1001\n").expect("uid"), 1001);
        assert!(identity("").is_err());
        assert!(identity("abc").is_err());
        assert!(identity("999999999999999").is_err());

        assert_eq!(
            validate_release("6.8.0-1020-azure\n").expect("rel"),
            "6.8.0-1020-azure"
        );
        assert!(validate_release("").is_err());
        assert!(validate_release("../bad").is_err());
        assert!(validate_release(&"a".repeat(129)).is_err());

        assert_eq!(parse_video_suffix(OsStr::new("video0")), Some(0));
        assert_eq!(parse_video_suffix(OsStr::new("video12")), Some(12));
        assert_eq!(parse_video_suffix(OsStr::new("video")), None);
        assert_eq!(parse_video_suffix(OsStr::new("video01")), None);
        assert_eq!(parse_video_suffix(OsStr::new("video999999999999")), None);
        assert_eq!(parse_video_suffix(OsStr::new("radio0")), None);

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            assert_eq!(parse_video_suffix(OsStr::from_bytes(&[0xff])), None);
            assert!(character(Path::new("/dev/null")).expect("char"));
            assert!(character(Path::new("/definitely-missing-v4l2-node")).is_err());
            let temp = tempfile::tempdir().expect("temp");
            assert_eq!(entries(temp.path()).expect("entries"), [] as [PathBuf; 0]);
            assert!(entries(&temp.path().join("missing")).is_err());
            assert!(command(Path::new("/usr/bin/true"), &[]).is_ok());
            assert!(command(Path::new("/usr/bin/false"), &[]).is_err());
            assert!(command(Path::new("/definitely-missing-cmd"), &[]).is_err());
            let bad_utf8 = crate::tests::install_script(temp.path(), "bad", "printf '\\377'");
            assert!(command(&bad_utf8, &[]).is_err());
        }
    }

    #[test]
    fn prepare_and_detach_provision_only_the_synthetic_loopback_node() {
        reset();
        let temp = tempfile::tempdir().expect("temp");
        // Ignore real-looking camera node, non-video node, and unreadable node; pick only synthetic.
        put(
            temp.path(),
            "sys/class/video4linux/video0/name",
            "Real Cam\n",
        );
        put(temp.path(), "sys/class/video4linux/radio0/name", "Radio\n");
        fs::create_dir_all(temp.path().join("sys/class/video4linux/video1")).expect("mkdir");
        put(
            temp.path(),
            "sys/class/video4linux/video2/name",
            "tethercam-ci-v4l2\n",
        );

        let h = host(temp.path());
        execute(OsStr::new("prepare"), Ok(()), &h).expect("prepare");
        CALLS.with(|c| {
            let calls = &c.borrow().argv;
            assert!(calls.iter().any(|(p, a)| {
                p == Path::new("/usr/bin/sudo")
                    && a == &argv(&[
                        "--",
                        "/usr/bin/apt-get",
                        "install",
                        "-y",
                        "linux-modules-extra-6.8.0-1020-azure",
                        "linux-headers-6.8.0-1020-azure",
                        "v4l2loopback-dkms",
                    ])
            }));
            assert!(calls.iter().any(|(p, a)| {
                p == Path::new("/usr/bin/sudo")
                    && a == &argv(&[
                        "--",
                        "/usr/sbin/modprobe",
                        "v4l2loopback",
                        "exclusive_caps=0",
                        "card_label=tethercam-ci-v4l2",
                    ])
            }));
            let expected_node = temp.path().join("dev/video2");
            assert!(calls.iter().any(|(p, a)| {
                p == Path::new("/usr/bin/sudo")
                    && a.len() == 4
                    && a[1] == OsStr::new("/usr/bin/chown")
                    && a[2] == OsStr::new("1001:1002")
                    && a[3] == expected_node.as_os_str()
            }));
        });

        // Detach is a no-op when module is not loaded.
        reset();
        execute(OsStr::new("detach"), Ok(()), &h).expect("detach noop");
        CALLS.with(|c| {
            assert_eq!(c.borrow().argv.len(), 1); // only `id -u`
        });

        // Detach unloads `v4l2loopback` when loaded.
        reset();
        fs::create_dir_all(temp.path().join("sys/module/v4l2loopback")).expect("mkdir");
        execute(OsStr::new("detach"), Ok(()), &h).expect("detach");
        CALLS.with(|c| {
            assert!(c.borrow().argv.iter().any(|(p, a)| {
                p == Path::new("/usr/bin/sudo")
                    && a == &argv(&["--", "/usr/sbin/modprobe", "-r", "v4l2loopback"])
            }));
        });
    }

    #[test]
    fn failure_paths_and_non_ci_run_fail_closed() {
        let temp = tempfile::tempdir().expect("temp");
        let h = host(temp.path());

        // Permission failure and unknown action.
        reset();
        assert!(execute(OsStr::new("prepare"), Err(invalid()), &h).is_err());
        assert!(matches!(
            execute(OsStr::new("bogus"), Ok(()), &h),
            Err(Error::Usage)
        ));

        // Root caller and invalid id/uname outputs rejected.
        reset();
        CALLS.with(|c| c.borrow_mut().uid = "0\n".into());
        assert!(execute(OsStr::new("detach"), Ok(()), &h).is_err());

        reset();
        CALLS.with(|c| c.borrow_mut().uid = "not-a-uid\n".into());
        assert!(execute(OsStr::new("detach"), Ok(()), &h).is_err());

        reset();
        CALLS.with(|c| c.borrow_mut().uname = "../bad-release\n".into());
        assert!(execute(OsStr::new("prepare"), Ok(()), &h).is_err());

        // Missing sysfs video4linux dir exhausts retries cleanly.
        reset();
        assert!(execute(OsStr::new("prepare"), Ok(()), &h).is_err());
        CALLS.with(|c| assert_eq!(c.borrow().sleeps, 50));

        // Non-character device is skipped; character check error propagates.
        put(
            temp.path(),
            "sys/class/video4linux/video0/name",
            "tethercam-ci-v4l2\n",
        );
        reset();
        CALLS.with(|c| c.borrow_mut().character = false);
        assert!(execute(OsStr::new("prepare"), Ok(()), &h).is_err());

        reset();
        CALLS.with(|c| c.borrow_mut().character_error = true);
        assert!(execute(OsStr::new("prepare"), Ok(()), &h).is_err());

        // Invalid uid/gid during chown inside prepare propagates.
        reset();
        CALLS.with(|c| c.borrow_mut().gid = "not-a-gid\n".into());
        assert!(execute(OsStr::new("prepare"), Ok(()), &h).is_err());

        // Invalid second uid call inside prepare (first succeeds, second returns garbage).
        reset();
        let bad_uid_host = Host {
            root: temp.path(),
            entries,
            exec: |program, args| {
                let res = fake_exec(program, args).expect("fake_exec");
                if program == Path::new("/usr/bin/id") && args == argv(&["-u"]) {
                    let count = CALLS.with(|c| {
                        c.borrow()
                            .argv
                            .iter()
                            .filter(|(p, a)| p == Path::new("/usr/bin/id") && a == &argv(&["-u"]))
                            .count()
                    });
                    if count >= 2 {
                        return Ok("bad-uid\n".into());
                    }
                }
                Ok(res)
            },
            pause: fake_pause,
            character: fake_character,
        };
        assert!(execute(OsStr::new("prepare"), Ok(()), &bad_uid_host).is_err());

        // Detach modprobe failure propagates when module is loaded.
        reset();
        fs::create_dir_all(temp.path().join("sys/module/v4l2loopback")).expect("mkdir");
        CALLS.with(|c| c.borrow_mut().fail_at = 2);
        assert!(execute(OsStr::new("detach"), Ok(()), &h).is_err());

        // Every native command failure propagates.
        for fail_at in 1..=8 {
            reset();
            CALLS.with(|c| c.borrow_mut().fail_at = fail_at);
            assert!(
                execute(OsStr::new("prepare"), Ok(()), &h).is_err(),
                "fail_at={fail_at}"
            );
        }

        // Real `run` rejects local non-CI environment.
        assert!(run(OsStr::new("detach")).is_err());

        // Entries error inside find_synthetic_node propagates.
        let bad_host = Host {
            root: temp.path(),
            entries: |_| Err(std::io::Error::other("read_dir failed")),
            exec: fake_exec,
            pause: fake_pause,
            character: fake_character,
        };
        assert!(bad_host.find_synthetic_node().is_err());
    }
}
