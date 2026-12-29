//! The soak sampler against the real simulator service, with the real `curl` and, when
//! installed, the real `ffprobe`. No camera, USB or daemon is involved.
//!
//! References:
//! - `docs/service.md`, run counters and soak
#![cfg(feature = "repo-tools")]
#![cfg(unix)]

use jpeg_encoder::{ColorType, Encoder, SamplingFactor};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;
use tethercam::config::Config;
use tethercam::supervisor::{STATUS_CORE_COUNTERS, STATUS_OPTIONAL_COUNTERS};

struct Service {
    child: Option<Child>,
    config: PathBuf,
}

impl Drop for Service {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Start `tethercam run --simulate` on loopback and return once it serves video. The listener
/// ports are reserved by binding and releasing them, which can race another process, so a start
/// that exits early is retried with fresh ports. The wait for "Serving" is bounded.
fn service(dir: &Path) -> Service {
    let mut jpeg = Vec::new();
    let mut encoder = Encoder::new(&mut jpeg, 80);
    encoder.set_sampling_factor(SamplingFactor::F_2_2);
    encoder
        .encode(&vec![127; 320 * 240 * 3], 320, 240, ColorType::Rgb)
        .unwrap();
    let image = dir.join("synthetic.jpg");
    std::fs::write(&image, jpeg).unwrap();
    for attempt in 0..5 {
        let mut cfg = Config::generate().unwrap();
        cfg.rtsp_address = "127.0.0.1".parse().unwrap();
        cfg.onvif_address = cfg.rtsp_address;
        let rtsp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let http = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        cfg.rtsp_port = rtsp.local_addr().unwrap().port();
        cfg.onvif_port = http.local_addr().unwrap().port();
        let config = dir.join(format!("service-{attempt}.toml"));
        cfg.create(&config).unwrap();
        drop((rtsp, http));
        let mut child = Command::new(env!("CARGO_BIN_EXE_tethercam"))
            .args(["run", "--no-discovery", "--config"])
            .arg(&config)
            .arg("--simulate")
            .arg(&image)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let service = Service {
            child: Some(child),
            config,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            while !line.contains("Serving") {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
            }
            let _ = tx.send(line.contains("Serving"));
        });
        // Dropping `service` on a failed attempt kills the child.
        if rx.recv_timeout(Duration::from_secs(30)).unwrap_or(false) {
            return service;
        }
    }
    panic!("the simulator service did not start after five attempts");
}

fn soak(
    dir: &Path, ffprobe: &Path, service: &Service, seconds: &str, segment: &str,
) -> serde_json::Value {
    let output = dir.join("soak");
    let result = Command::new(env!("CARGO_BIN_EXE_tethercam-tools"))
        .arg("soak")
        .arg(&service.config)
        .arg(&output)
        .arg(ffprobe)
        .args(["/usr/bin/curl", seconds, segment, "500"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let text = std::fs::read_to_string(output.join("report.json")).unwrap();
    // Nothing that identifies the service or lets a reader into it.
    let cfg = Config::load(&service.config).unwrap();
    assert!(!text.contains(cfg.credentials.password.expose()));
    assert!(!text.contains(cfg.credentials.username.expose()));
    assert!(!text.contains(&cfg.endpoint_uuid.to_string()));
    assert!(!output.join("clients").exists());
    serde_json::from_str(&text).unwrap()
}

fn assert_all_status_counters(report: &serde_json::Value) {
    let totals = report["status"]["totals"].as_object().unwrap();
    assert_eq!(
        totals.len(),
        STATUS_CORE_COUNTERS.len() + STATUS_OPTIONAL_COUNTERS.len(),
        "{report}"
    );
    for key in STATUS_CORE_COUNTERS.iter().chain(&STATUS_OPTIONAL_COUNTERS) {
        assert!(
            totals.get(*key).is_some_and(serde_json::Value::is_u64),
            "missing or non-u64 counter {key}: {report}"
        );
    }
}

#[test]
fn status_sampling_reads_the_counters_of_a_running_simulator() {
    let dir = tempfile::tempdir().unwrap();
    let service = service(dir.path());
    let fixture = dir.path().join("ffprobe-fixture");
    assert!(
        Command::new("rustc")
            .args(["--edition=2024", "-D", "warnings"])
            .arg(
                Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/verification_client.rs")
            )
            .arg("-o")
            .arg(&fixture)
            .status()
            .unwrap()
            .success()
    );
    let report = soak(dir.path(), &fixture, &service, "3", "1");
    let status = &report["status"];
    assert!(status["samples"].as_u64().unwrap() >= 2, "{report}");
    assert_eq!(status["failures"], 0, "{report}");
    assert_eq!(
        status["camera_ready_samples"], status["samples"],
        "{report}"
    );
    assert_eq!(status["process_restarts_seen"], 0, "{report}");
    assert_all_status_counters(&report);
    // Nobody streams, so nothing was fetched after the baseline reading.
    assert_eq!(status["totals"]["frames_fetched"], 0, "{report}");
    assert_eq!(status["totals"]["session_restarts"], 0, "{report}");
    assert_eq!(status["totals"]["queue_drops"], 0, "{report}");
    assert_eq!(status["totals"]["resolution_changes"], 0, "{report}");
    assert_eq!(status["encoder"], "software", "{report}");
    assert_eq!(status["output_width"], 320, "{report}");
    assert_eq!(status["output_height"], 240, "{report}");
    assert_eq!(report["battery"]["points_dropped"], 0, "{report}");
}

/// Needs a real `ffprobe`, which hosted runners do not all have: without one this returns early
/// and the streaming counts are proven only by the fixture-backed tests.
#[test]
fn a_real_ffprobe_segment_counts_the_streamed_frames() {
    let Some(ffprobe) = [
        "/usr/bin/ffprobe",
        "/opt/homebrew/bin/ffprobe",
        "/usr/local/bin/ffprobe",
    ]
    .map(Path::new)
    .into_iter()
    .find(|path| path.is_file()) else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let service = service(dir.path());
    let report = soak(dir.path(), ffprobe, &service, "8", "3");
    let stream = &report["stream"];
    assert!(stream["segments"].as_u64().unwrap() >= 2, "{report}");
    assert_eq!(stream["segments_failed"], 0, "{report}");
    assert!(stream["packets"].as_u64().unwrap() > 10, "{report}");
    let status = &report["status"];
    assert_all_status_counters(&report);
    let totals = &status["totals"];
    assert!(totals["frames_fetched"].as_u64().unwrap() > 10, "{report}");
    assert!(totals["frames_served"].as_u64().unwrap() > 10, "{report}");
    assert_eq!(totals["queue_drops"], 0, "{report}");
    assert_eq!(totals["resolution_changes"], 0, "{report}");
    assert_eq!(status["encoder"], "software", "{report}");
    assert_eq!(status["output_width"], 320, "{report}");
    assert_eq!(status["output_height"], 240, "{report}");
}

/// Stall the service mid-segment, as a frozen camera pipeline would, and check the sampler sees a
/// long outage even though `ffprobe` itself exits cleanly with the packets it had. Local proof
/// only, like the test above: it needs `ffprobe` and takes about a minute.
#[test]
fn a_stalled_stream_is_reported_as_a_long_gap_by_real_ffprobe() {
    let Some(ffprobe) = [
        "/usr/bin/ffprobe",
        "/opt/homebrew/bin/ffprobe",
        "/usr/local/bin/ffprobe",
    ]
    .map(Path::new)
    .into_iter()
    .find(|path| path.is_file()) else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let service = service(dir.path());
    let pid = service.child.as_ref().unwrap().id().to_string();
    let signal = |name: &str| {
        assert!(
            Command::new("/bin/kill")
                .args([name, &pid])
                .status()
                .unwrap()
                .success()
        );
    };
    let stall = std::thread::spawn({
        let pid = pid.clone();
        move || {
            std::thread::sleep(Duration::from_secs(5));
            let _ = Command::new("/bin/kill").args(["-STOP", &pid]).status();
            std::thread::sleep(Duration::from_secs(45));
            let _ = Command::new("/bin/kill").args(["-CONT", &pid]).status();
        }
    });
    let report = soak(dir.path(), ffprobe, &service, "20", "14");
    stall.join().unwrap();
    signal("-CONT");
    let stream = &report["stream"];
    assert!(stream["max_gap_ms"].as_u64().unwrap() >= 20_000, "{report}");
    assert!(
        stream["gaps_over_threshold"].as_u64().unwrap() >= 1,
        "{report}"
    );
    assert!(stream["packets"].as_u64().unwrap() > 10, "{report}");
}
