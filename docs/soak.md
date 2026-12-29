# Unattended run and recovery

How to answer "what happened during the last 24 hours" for an installed service, and the checklist
for the cases an unattended run has to survive. The counters themselves are defined in
[`service.md`](service.md#run-counters). Nothing here needs a debugger, a payload capture or a
device identity: counts, durations and the battery trajectory only.

## The 24-hour soak

`tethercam-tools soak` samples a service that is already running. Each iteration:

- reads `GET /tethercam/status` with `curl` (HTTP Digest, credentials from a protected file, never argv)
- plays the primary RTSP stream (`/live/main`, so `streams.h264` must stay enabled) for one segment
  with `ffprobe`, recording packet arrival times

These are the same external clients and protected client inputs as `tethercam-tools verify`
([`verification.md`](verification.md)). It never starts, stops or configures the service and never
opens the camera. Unlike `verify`, it accepts a wildcard listener (it dials the loopback address of
the same family) and a configured host address, because the service it samples is the real one.

```sh
cargo build --release --features repo-tools --bin tethercam-tools
target/release/tethercam-tools soak CONFIG NEW_OUTPUT_DIRECTORY FFPROBE CURL DURATION_SECS SEGMENT_SECS GAP_MS
```

All paths are absolute and the output directory must not exist. `CONFIG` is the service's own config
(macOS: `~/Library/Application Support/tethercam/config.toml`), read for the listener ports and
credentials. Limits: duration 1 s to 7 days, segment 1 s to 1 h, gap threshold 1 ms to 60 s.

For the release run (24 hours, 60-second segments, gaps over 500 ms):

```sh
target/release/tethercam-tools soak \
  "$HOME/Library/Application Support/tethercam/config.toml" \
  "$HOME/tethercam-soak-$(date +%Y%m%d)" \
  /opt/homebrew/bin/ffprobe /usr/bin/curl 86400 60 500
```

Run it detached from the terminal (e.g. `nohup ... &` or a multiplexer). It replaces `report.json`
after every iteration (a synced temporary file renamed over it, then the directory synced), so a run
that dies early still leaves its last complete report, never an empty one. The client inputs it
creates carry credentials; it deletes them when it finishes.

- `SIGINT` and `SIGTERM`: it stops the `ffprobe` or `curl` it is running (that exact child, then
  reaped), drops the interrupted reading, writes the final report and deletes the inputs
- an error: the inputs are deleted on the way out
- a second `SIGINT` or `SIGTERM` while it winds down is ignored, not a forced exit: the handlers stay
  installed so the cleanup above cannot be cut short. The child is already stopped, so this is
  quick; if it is somehow stuck, `SIGKILL` it and clean up by hand as below
- a panic, `SIGKILL`, a crash of the host or a power cut: nothing runs. The release build uses
  `panic = "abort"`, which runs no destructors, so a panic is no safer than the others here. The
  last complete `report.json` is intact, but `NEW_OUTPUT_DIRECTORY/clients` stays with the
  credentials in it and a running `ffprobe` can outlive the tool for up to one segment. Delete the
  directory by hand before sharing anything from the output

The soak is itself the streaming client, so the camera's live view runs during segments (that is
the load an NVR would add). Between segments the client reconnects, which takes a moment. A gap is
silence longer than the threshold (`GAP_MS`) in any of three places:

- between two consecutive packets
- from the last packet to the moment `ffprobe` ended. `ffprobe` gives up on a stream that has gone
  quiet after about 30 s and exits with status 0 and the packets it had, so a freeze mid-segment
  appears here as a long tail gap. Measured with ffmpeg 9.0.2 against a simulator stopped with
  `SIGSTOP`: a 30 s tail gap, no `segments_failed`
- from the start of `ffprobe` to the first packet, only beyond a fixed 5 s startup allowance
  (a healthy start measured about 0.15 s). A connect that takes 5 to 15 s (the `-timeout` of the
  client) is reported as a gap, not as a normal start

The tail includes `ffprobe`'s teardown (about 0.13 s measured) and the head its connect, so choose
`GAP_MS` of at least two frame intervals plus half a second; 500 is a floor for 15 fps, not a
default to lower. Packet times and the end of `ffprobe` are both wall-clock, so a clock step on the
host during a segment can produce one false gap.

`max_gap_ms` is the longest of those that counted. A segment whose `ffprobe` exits non-zero keeps its
packets and gaps and also counts in `segments_failed`; one with no packets at all counts only there.
Time not inside any segment is `elapsed_secs` minus `covered_secs`. A camera that is away shows up as
segments that fail (`segments_failed`) and status samples reading `waiting`.

What CI proves and what it does not: hosted CI has no `ffprobe`, so the real-`ffprobe` tests
(`tests/soak.rs`) return early there. The `-/i` option-file syntax, `-read_intervals`, the real
`pts_time` format and the gap arithmetic on real packets are proven only by local runs (ffmpeg
9.0.2, macOS). CI covers the parsers, the gap arithmetic and the tail, head and partial-output
cases through fixtures, and the status leg through the real simulator with real `curl`.

## Report

`report.json`, counts only, mode `0600`:

```json
{
  "elapsed_secs": 86412,
  "planned_secs": 86400,
  "segment_secs": 60,
  "gap_threshold_ms": 500,
  "status": {
    "samples": 1431,
    "failures": 3,
    "camera_ready_samples": 1400,
    "process_restarts_seen": 1,
    "last_uptime_secs": 41200,
    "encoder": "software",
    "output_width": 1024,
    "output_height": 680,
    "totals": {
      "frames_fetched": 1210000, "frames_served": 1205000, "frames_dropped": 40,
      "reconnects": 2, "session_restarts": 3, "connect_misses": 55,
      "snapshots_served": 0, "snapshots_refused": 0,
      "snapshots_fallback": 0, "samples_processed": 0, "samples_skipped": 0,
      "inference_errors": 0, "events_emitted": 0, "events_dropped": 0,
      "resolution_changes": 0, "event_stills_captured": 0, "event_stills_skipped": 0,
      "event_stills_failed": 0, "queue_drops": 0
    }
  },
  "stream": {
    "segments": 1431, "segments_failed": 6, "packets": 1300000,
    "covered_secs": 85000, "gaps_over_threshold": 4, "max_gap_ms": 2100
  },
  "battery": {
    "points": [
      { "t_secs": 0, "percent": 80, "power": "usb" },
      { "t_secs": 5400, "percent": 79, "power": "usb" }
    ],
    "points_dropped": 0
  }
}
```

- `status.totals` are what the counters did during the soak: the first reading is the baseline, so
  history from before the soak is not included. They are summed across process restarts. A restart
  is a reading whose `run_id` (a random per-process identifier in the status document) differs from
  the previous one (`process_restarts_seen`); the new process's counts are added rather than
  subtracted. The uptime and the wall clock play no part, so a clock step on the host is not
  mistaken for a restart. The 8 core counters are always required; the 11 additional `0.0.2+`
  counters (`snapshots_fallback`, `samples_processed`, `samples_skipped`, `inference_errors`,
  `events_emitted`, `events_dropped`, `resolution_changes`, `event_stills_captured`,
  `event_stills_skipped`, `event_stills_failed`, `queue_drops`) are included whenever the service
  emits them. See [`service.md#run-counters`](service.md#run-counters) for counter definitions.
- `status.encoder`, `status.sub_encoder`, `status.output_width` and `status.output_height` are
  optional stream-format fields from the last sampled reading (omitted when absent). Encoder labels
  are restricted to the known backend names (`software`, `vaapi`, `videotoolbox`), and
  `output_width`/`output_height` are positive integers, carrying no device identity; see
  [`service.md#run-counters`](service.md#run-counters).
- `status.failures` are readings that failed (connection refused, non-200, unparsable): the service
  was down, restarting or unreachable
- `stream.segments_failed`: `ffprobe` exited non-zero or returned no packets
- `battery.points` records each change of `(percent, power)` with seconds since the start, at most 1000
  (`points_dropped` counts the rest). `percent` is null when the camera reports none
- Also read the service's own `run_counters` lines (every five minutes) for the same totals from
  the other side, and `camera_open_failed` reasons for why a camera was away

## Recovery checklist

Run each case once during the soak, with the stream playing, and record the same things for each.
Nothing identifying the camera, host or network goes in the record.

Record for every case:

- the UTC time of the action and the UTC time the status first read `ready` again (seconds to recover)
- the counter deltas from two `/tethercam/status` readings, before and after: `session_restarts`,
  `reconnects`, `connect_misses`, and `run_id` (a different one means the process restarted)
- whether the stream client resumed with no manual step (yes/no), and whether anything had to be
  done by hand (what)
- whether the camera needed a physical power-cycle (yes/no). The answer for the whole run, not per
  case, goes in the final summary

| Case | How | Expect, per the design | Also record |
| --- | --- | --- | --- |
| Camera auto power-off | Set the camera's power-save time to its shortest, leave it idle on USB and wait | Status reads `waiting`, `session_restarts` +1, the service stays up | Whether the camera powers off at all on USB power, and whether waking it is enough or it needs a power-cycle |
| USB unplug and replug | Unplug the cable, wait 10 s, replug | `waiting` with the process still running (same `run_id`), `ready` again after replug, `session_restarts` +1 and `reconnects` +1 | Time unplugged; whether `camera_open_failed` reasons were `disconnected`, `busy` or `mode` meanwhile |
| Host sleep and wake | `pmset sleepnow`, wake after 10 minutes | The service survives (same `run_id`; `uptime_secs` does not advance while asleep); the camera session may need to recover | Whether the session recovered by itself; whether the camera stayed powered during sleep (battery trend across it) |
| Screen lock and unlock | Lock the screen (Ctrl+Cmd+Q), wait 10 minutes, unlock | No effect on a per-user LaunchAgent, which keeps its GUI session | Any `waiting` period or `session_restarts` change. [`service.md`](service.md) notes lock is not yet validated on hardware |
| Process kill and restart, graceful | macOS: `launchctl kill TERM gui/$(id -u)/net.tethercam.agent`. Linux: `systemctl --user kill -s TERM tethercam` | The agent shuts down in order. macOS: `KeepAlive` restarts it after the ten-second throttle. Linux: the unit has `Restart=on-failure`, so a clean stop stays stopped until `systemctl --user start tethercam`; record that manual step. Counters reset | Time from kill to `ready`; the `process_restarts_seen` count |
| Process kill and restart, abrupt | macOS: `launchctl kill KILL gui/$(id -u)/net.tethercam.agent`. Linux: `systemctl --user kill -s KILL tethercam` | Restarts without a manual step (`KeepAlive`, or `Restart=on-failure` after five seconds), but the camera session was never closed | Whether the camera accepted a new session at once or needed a power-cycle, and for how long it refused |

Every failure found becomes its own issue, with only the counts above in it.
