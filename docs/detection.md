# Local object detection and Home Assistant events

`tethercam` includes an opt-in, fully local object detection pipeline (`person` and `vehicle`) that
publishes Home Assistant `event.mqtt` entities and/or standard ONVIF `PullPoint` motion
notifications without cloud uploads, telemetry, image persistence, or additional AI hardware.

All three configuration sections (`[detect]`, `[mqtt]`, and `[events]`) are **disabled by default**
(`enabled = false`), so existing `config.toml` files and fresh installs preserve the existing
demand-driven RTSP/ONVIF behavior unchanged.

## Verification status

- **Verified (synthetic / CI)**: end-to-end simulated Sony camera, pure-Rust `rten` ONNX model
  loading and SHA-256 verification, 1-in-flight `spawn_blocking` worker with backpressure skipping
  (`samples_skipped`), fault isolation (`inference_errors`), bounded non-blocking MQTT 3.1.1 queue
  (`events_dropped`), Home Assistant discovery and non-retained `event.mqtt` payloads, ONVIF
  `PullPoint` long-poll notifications and immediate shutdown wakeups, opt-in `capture_when_idle`,
  and `/tethercam/status` counters.
- **Not yet verified on live hardware**: real-world model accuracy and latency on a physical Sony
  body and ARM SBC (`aarch64`/`armv7`), live Home Assistant OS MQTT / ONVIF PullPoint ingestion,
  and UniFi Protect third-party ONVIF motion ingestion.

## Building with `detect-onnx`

Local ONNX inference sits behind the off-by-default `detect-onnx` Cargo feature so default builds
stay lean. It uses the pure-Rust [`rten`](https://docs.rs/rten/) CPU runtime (`MIT OR Apache-2.0`,
no C/C++ build scripts, `unsafe_code` remains forbidden in `tethercam`, MSRV Rust 1.94):

```sh
cargo install --path . --features detect-onnx
```

If `[detect] enabled = true` is configured on a binary built without `--features detect-onnx`,
`tethercam run` fails fast at startup with a typed error before opening USB or binding listeners.

## Supported models and licensing

Models are **never downloaded automatically**. The operator explicitly supplies a local `.onnx`
file and pins its lowercase 64-character `SHA-256` digest in `config.toml`. At startup `tethercam`
opens the path with no-follow regular-file checks (rejecting symlinks, directories, and FIFOs),
caps the read to 64 MiB, and verifies the `SHA-256` digest in constant time before parsing.

Supported Apache-2.0 model architectures (`COCO-80` label map: class `0` -> `person`; classes
`1, 2, 3, 5, 6, 7` -> `vehicle`):

| `model_format` | Architecture | Input size | License |
| --- | --- | --- | --- |
| `nanodet_plus_320` | `NanoDet-Plus-m` (DFL `reg_max = 7`) | `320x320` | Apache-2.0 |
| `nanodet_plus_416` | `NanoDet-Plus-m` (DFL `reg_max = 7`) | `416x416` | Apache-2.0 |
| `yolox_nano_416` | `YOLOX-Nano` | `416x416` | Apache-2.0 |

Ultralytics YOLO models are intentionally not targeted because their weights and tooling are
licensed under `AGPL-3.0`, which conflicts with `tethercam`'s permissive `MIT OR Apache-2.0`
licensing boundary.

Compute the pinned digest of an operator-installed model before adding it to `config.toml`:

```sh
sha256sum /var/lib/tethercam/nanodet-plus-m_320.onnx
```

## Configuration reference

Add any of `[detect]`, `[mqtt]`, or `[events]` to your owner-only `config.toml` (`0600`). Omitted
keys fall back to their defaults; unknown keys are rejected. All addresses below use synthetic
TEST-NET-1 (`192.0.2.0/24`) placeholders.

```toml
[detect]
enabled = true
capture_when_idle = false
sample_interval_ms = 1000
model_format = "nanodet_plus_320"
model_path = "/var/lib/tethercam/nanodet-plus-m_320.onnx"
model_sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
num_threads = 2
enter_confidence = 0.55
hold_confidence = 0.40
min_consecutive_hits = 2
idle_timeout_ms = 5000
update_interval_ms = 5000
nms_iou_threshold = 0.45
max_detections = 16
classes = ["person", "vehicle"]

[mqtt]
enabled = true
broker_host = "192.0.2.20"
broker_port = 1883
username = "tethercam-mqtt"
password = "replace-with-strong-broker-password"
topic_prefix = "tethercam"
keep_alive_secs = 30
qos = 1

[events]
enabled = true
```

### `[detect]` keys

| Key | Default | Bounds / notes |
| --- | --- | --- |
| `enabled` | `false` | Enables local live-view sampling and detection worker |
| `capture_when_idle` | `false` | Opt-in live-view polling at `sample_interval_ms` even with zero RTSP clients |
| `sample_interval_ms` | `1000` | `500..=10_000` ms (`1 fps` default) |
| `model_format` | `"nanodet_plus_320"` | `"nanodet_plus_320"`, `"nanodet_plus_416"`, or `"yolox_nano_416"` |
| `model_path` | unset | Required non-empty path to local `.onnx` file when `detect.enabled = true` |
| `model_sha256` | unset | Required 64 lowercase hex digits when `detect.enabled = true` |
| `num_threads` | `2` | `1..=64` threads in the detector's bounded `rten` pool |
| `enter_confidence` | `0.55` | Finite `(0.0, 1.0]`; threshold to accumulate hits and start an event |
| `hold_confidence` | `0.40` | Finite `(0.0, enter_confidence]`; lower hysteresis threshold to hold an active event |
| `min_consecutive_hits` | `2` | `>= 1` consecutive qualifying samples required before emitting `start` |
| `idle_timeout_ms` | `5000` | `500..=300_000` ms without a qualifying detection before emitting `end` (`idle_timeout`) |
| `update_interval_ms` | `5000` | `500..=300_000` ms between periodic `update` events while active |
| `nms_iou_threshold` | `0.45` | Finite `0.0..=1.0`; class-wise NMS suppression threshold |
| `max_detections` | `16` | `1..=256` detections retained per frame after NMS |
| `classes` | `["person", "vehicle"]` | Non-empty list of `"person"` and/or `"vehicle"` |

### `[mqtt]` keys

Requires `detect.enabled = true`.

| Key | Default | Bounds / notes |
| --- | --- | --- |
| `enabled` | `false` | Enables MQTT 3.1.1 publishing to `broker_host:broker_port` |
| `broker_host` | `""` | Required non-empty IP address or hostname when `mqtt.enabled = true` |
| `broker_port` | `1883` | `1..=65535` |
| `username` | `""` | Required non-empty MQTT username (never echoed in validation errors) |
| `password` | `""` | Required non-empty MQTT password (`Secret`, redacted in `Debug` and parse/validation errors) |
| `topic_prefix` | `"tethercam"` | Valid MQTT publish topic prefix (`<= 256` bytes, no wildcards, no leading/trailing/empty segments) |
| `keep_alive_secs` | `30` | `5..=3_600` seconds |
| `qos` | `0` | `0` (at most once) or `1` (at least once with `PUBACK`) |

### `[events]` keys

| Key | Default | Bounds / notes |
| --- | --- | --- |
| `enabled` | `false` | Advertises and serves authenticated `/onvif/events_service` and `/onvif/events_subscription/*` |

## Runtime isolation and `capture_when_idle` guidance

- **Zero impact on RTSP and PTP**: live-view JPEGs are shared into a single latest-frame `watch`
  slot (`Arc<[u8]>`, no JPEG byte copy). At most one `spawn_blocking` inference runs at a time,
  reusing one JPEG decoder, one `RgbFrame`, and one `Detector`. If inference runs slower than
  `sample_interval_ms`, newer frames overwrite the single slot and increment `samples_skipped`
  without blocking PTP I/O, H.264 encoding, or RTSP delivery.
- **Idle USB/battery/CPU cost**: with `capture_when_idle = false` (default), detection only
  processes frames fetched while an RTSP client is playing (or on snapshot refreshes), leaving the
  camera idle otherwise. Setting `capture_when_idle = true` polls live view once per
  `sample_interval_ms` even with zero RTSP clients using the same serialized live-view transaction
  (never overlapping PTP commands and never firing the mechanical shutter or writing to the card).
  This keeps the camera body awake and draws continuous USB power and host CPU; confirm your host
  USB port supplies enough power ([`docs/linux-quickstart.md`](linux-quickstart.md),
  [`docs/usb.md`](usb.md)).
- **Disconnect and shutdown semantics**: monotonic timestamps govern all hysteresis, update, and
  idle-timeout decisions so NTP steps cannot skew presence state. Camera disconnect clears the
  sample slot, emits `unavailable` (and clears ONVIF `IsMotion` to `false`) rather than fabricating
  a clean object-left `end`, and rejects any stale in-flight inference from the disconnected
  `session_gen`. Graceful shutdown joins any in-flight inference, emits `end` (`end_reason =
  "shutdown"`), publishes retained MQTT `"offline"` + `DISCONNECT`, and calls
  `EventBroker::shutdown()` before joining HTTP threads so active `PullMessages` long-polls wake
  immediately.

## MQTT security posture

The built-in MQTT 3.1.1 client uses **plain TCP** with mandatory username/password authentication
and zero external dependencies. Because plain TCP does not encrypt credentials or payloads on the
wire, connect only to a broker on a trusted private LAN/VLAN, loopback, or an encrypted tunnel
(such as WireGuard, Tailscale, or an SSH local port forward). Keep `config.toml` at mode `0600`.

- **Availability and discovery**: `<topic_prefix>/availability` (`"online"` / `"offline"` + LWT)
  and Home Assistant discovery configs (`homeassistant/event/<device_id>_<class>/config`) are
  published with `retain = true`.
- **No stale event replay**: every detection event on `<topic_prefix>/events/<class>` hardcodes
  `retain = false` by construction so Home Assistant never replays old detections on restart.
- **At-least-once / dedupe**: delivery is bounded and non-blocking (not globally exactly-once).
  Each event carries a per-run `run_id`, per-presence `event_id`, `session_gen`, `captured_utc_ms`,
  and `captured_mono_ms` so automations can deduplicate across retries and restarts.

## Home Assistant setup

### Option A: MQTT `event.mqtt` entities (person and vehicle)

1. Ensure Home Assistant's **MQTT** integration is connected to your broker with discovery enabled
   (default discovery prefix `homeassistant`).
2. Configure `[detect]` and `[mqtt]` in `config.toml` and restart `tethercam`.
3. `tethercam` publishes retained discovery documents for each configured class (`person` and/or
   `vehicle`), creating `event.<device_name>_person` and `event.<device_name>_vehicle` entities
   with `event_types`: `start`, `update`, `end`, and `unavailable`.
4. Trigger automations on `event_type == "start"` (or `"end"` / `"unavailable"`), using `event_id`
   and `run_id` if you want idempotency across reconnects.

### Option B: ONVIF `PullPoint` motion events

1. Set `[events] enabled = true` (with `[detect] enabled = true` to drive motion transitions) and
   restart `tethercam`.
2. `tethercam` advertises `/onvif/events_service` in `GetCapabilities` and `GetServices`, requires
   WS-Security or HTTP Digest authentication (answering `503` while waiting for the first live-view
   frame), and emits `tns1:RuleEngine/CellMotionDetector/Motion` (`IsMotion = true` on `start` /
   `update`, `IsMotion = false` on `end` / `unavailable` / camera disconnect).
3. In Home Assistant's ONVIF integration (see [`docs/home-assistant.md`](home-assistant.md)), reload
   or re-add the camera so it discovers the Events service and subscribes via `PullPoint`.

## UniFi Protect compatibility note

Do **not** expect `tethercam` object classes (`person`, `vehicle`) to appear as UniFi Protect
native smart detections. Protect's documented smart detections require compatible Protect cameras
or UniFi AI hardware; `tethercam` never spoofs vendor analytics or private APIs. Standard ONVIF
`CellMotionDetector/Motion` ingestion on third-party cameras in Protect is version-dependent and
remains **untested** until live owner verification.

## Observability and privacy

Five relaxed-atomic counters are exposed on authenticated `GET /tethercam/status` and logged every
five minutes (`run_counters`) and at shutdown (`run_counters_final`):

- `samples_processed`: sampled live-view frames that completed decode and inference for an active
  camera session
- `samples_skipped`: sample intervals missed because the single in-flight inference was still busy
- `inference_errors`: sampled frames whose JPEG decode, detector call, or worker failed
- `events_emitted`: lifecycle events emitted (`start`, `update`, `end`, `unavailable`)
- `events_dropped`: events dropped because the bounded outbound MQTT queue was full or closed

Default logs emit only static event names and numeric counters — never camera images, bounding
boxes, class labels, broker credentials, or ONVIF subscription tokens.
