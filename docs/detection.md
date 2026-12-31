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
  (`events_dropped`), opt-in MQTT over TLS (`mqtt-tls`: DNS SAN, IP SAN, RSA-2048 over TLS 1.2,
  exclusive custom CA pinning, `webpki-roots` trust store, symlink/FIFO/size/malformed PEM
  rejection, fail-fast startup, and TLS `close_notify` teardown), Home Assistant discovery and
  non-retained `event.mqtt` payloads, opt-in event-triggered full-resolution stills
  (`capture_still_on_event`, attempt-based cooldown, `session_gen` staleness filtering, non-fatal
  Movie-mode `CaptureRefused`, bounded in-memory `GET /tethercam/event-snapshot`, and non-retained
  `<topic_prefix>/events/still`), ONVIF `PullPoint` long-poll notifications and immediate
  shutdown wakeups, opt-in `capture_when_idle`, and `/tethercam/status` counters.
- **Verified on live hardware** (Sony A7 III `ILCE-7M3` / `V200`, `x86_64` Linux VM,
  `--release --features detect-onnx`, `6.7 MB` binary):
  - **Model loading & pure-Rust `rten 0.28`**: official Apache-2.0 `RangiLyu/nanodet` ONNX weights
    (`nanodet-plus-m_320.onnx`, `4.79 MB`, and `nanodet-plus-m_416.onnx`, `4.79 MB`) loaded cleanly
    with constant-time SHA-256 verification (`5.3-10.4 ms` load + hash).
  - **Continuous live streaming + inference**: 15 fps H.264 RTSP alongside 1 fps `nanodet_plus_416`
    inference processed `1,423+` samples with `0` skipped, `0` inference errors, `0` dropped RTSP
    frames across `21,349+` served frames, and `0` dropped events; clean USB hot-unplug/replug
    recovery incremented `session_gen`.
  - **Home Assistant OS `18.2` + Mosquitto `7.1.3` (`event.mqtt`, plain TCP)**: automatic discovery
    (`start` / `update` / `end` / `unavailable`) and live `person` lifecycle events (`start` at
    `78.6%` confidence with normalized bounding box -> `end` with `idle_timeout` at `84.6%` peak)
    delivered within ~`120 ms` of capture.
  - **Home Assistant OS `18.2` native `onvif` integration (`PullPoint`)**: automatic subscription to
    `/onvif/events_subscription/<token>`, `Initialized` + live `Changed`
    `tns1:RuleEngine/CellMotionDetector/Motion` flipping `Cell Motion Detection` (`off` -> `on` ->
    `off`), and a `1.44 s` full `systemctl restart` while holding an active `10 s` `PullMessages`
    long-poll (no `10 s` shutdown hang).
  - **UniFi Protect `7.3.74` native ONVIF `PullPoint` motion**: once adopted with `[events] enabled
    = true` already active, Protect natively subscribed to `/onvif/events_service`
    (`CreatePullPointSubscription` -> `GetEventProperties` -> continuous `PullMessages` loop, all
    `HTTP 200 OK`) and ingested `tns1:RuleEngine/CellMotionDetector/Motion` (`IsMotion=true|false`)
    as native Protect motion timeline events, flipping Protect's motion sensor to `on`. (Protect
    caches ONVIF capabilities at adoption time, so a camera adopted before enabling `[events]` must
    be removed and re-adopted.)
- **Observed unsupported / unverified boundaries**:
  - **UniFi Protect native smart-detection UI badges**: Protect natively records `tethercam`'s
    ONVIF `PullPoint` events as **Motion** timeline events (AI-filtered by `tethercam`'s local
    `person`/`vehicle` detector); Protect's native "Person / Vehicle Smart Detection" badges remain
    Ubiquiti-camera / AI Port only. Use Home Assistant `event.mqtt` for per-class `person`/`vehicle`
    labels, confidence scores, and normalized bounding boxes.
  - **MQTT over TLS (`8883`) on live hardware**: synthetic/CI-tested across DNS SAN, IP SAN,
    RSA-2048 over TLS 1.2, exclusive CA pinning, and `close_notify`; live Home Assistant OS TLS
    Mosquitto (`8883`) verification remains pending.
  - **`yolox_nano_416`**: official `yolox_nano.onnx` passed zero-tensor shape verification
    (`tethercam detect verify-model`, see
    [Supported models and licensing](#supported-models-and-licensing)); real-image decoding
    (including the `yolox_outputs_decoded = false` convention), Peak RSS, and live camera latency
    remain unverified/unmeasured.
  - **ARM SBC (`aarch64` / `armv7`) latency**: cross-compiled in CI (`make cross`), not yet timed on
    physical ARM hardware.

### Measured live benchmarks (`x86_64` Linux VM, `rten 0.28`)

Per-frame decode + letterbox + inference latency measured on an `810x1080` JPEG and peak process RSS
measured during live 15 fps H.264 RTSP + 1 fps detection:

| `model_format` | Weights size | `1` thread | `2` threads | `4` threads | Peak RSS | Notes |
| --- | --- | --- | --- | --- | --- | --- |
| `nanodet_plus_320` | `4.79 MB` | `29.88 ms` | `17.64 ms` | `11.49 ms` | `36.6 MiB` | `5.3-10.4 ms` load + SHA-256 |
| `nanodet_plus_416` | `4.79 MB` | `45.96 ms` | `26.93 ms` | `16.58 ms` | `40.1 MiB` | ~`2.7%` of 1 core at `1 fps` / `2` threads; `0` drops over `21,349+` RTSP frames |
| `yolox_nano_416` | `3.66 MB` | unmeasured | unmeasured | unmeasured | unmeasured | Shape-verified via `verify-model`; see [Supported models](#supported-models-and-licensing); real-image decoding, Peak RSS, and latency unmeasured |

## Building with `detect-onnx` and `mqtt-tls`

Local ONNX inference sits behind the off-by-default `detect-onnx` Cargo feature, and MQTT over TLS
(`mqtts://`) sits behind the off-by-default `mqtt-tls` Cargo feature, so default builds stay lean
and 100% pure Rust with zero C or TLS dependencies. ONNX uses the pure-Rust
[`rten`](https://docs.rs/rten/) CPU runtime (`MIT OR Apache-2.0`, no C/C++ build scripts,
`unsafe_code` remains forbidden in `tethercam`, MSRV Rust 1.94); `mqtt-tls` uses `tokio-rustls` +
`rustls` (`ring` + `tls12`) + `webpki-roots` (see [`docs/architecture.md`](architecture.md) for
the native-dependency justification):

```sh
# Local detection with plain-TCP MQTT or ONVIF PullPoint only:
cargo install --path . --features detect-onnx

# Local detection with MQTT over TLS (`mqtts://`):
cargo install --path . --features detect-onnx,mqtt-tls
```

If `[detect] enabled = true` is configured on a binary built without `--features detect-onnx`, or
`[mqtt] tls = true` is configured on a binary built without `--features mqtt-tls`, `tethercam run`
fails fast at startup with a typed error before opening USB or binding listeners.

## Supported models and licensing

Models are **never downloaded automatically**. The operator explicitly supplies a local `.onnx`
file and pins its lowercase 64-character `SHA-256` digest in `config.toml`. At startup `tethercam`
opens the path with no-follow regular-file checks (rejecting symlinks, directories, and FIFOs),
caps the read to 64 MiB, and verifies the `SHA-256` digest in constant time before parsing.

Supported Apache-2.0 model architectures (`COCO-80` label map: class `0` -> `person`; classes
`1, 2, 3, 5, 6, 7` -> `vehicle`):

| `model_format` | Architecture | Input size | License | Upstream release | Asset | Size (bytes) | Verified SHA-256 |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `nanodet_plus_320` | `NanoDet-Plus-m` (DFL `reg_max = 7`) | `320x320` | Apache-2.0 | [`RangiLyu/nanodet` `v1.0.0-alpha-1`](https://github.com/RangiLyu/nanodet/releases/tag/v1.0.0-alpha-1) | `nanodet-plus-m_320.onnx` | `4,793,615` | `4f12723cce3d48e47ca92cb925ba74d97a965c069208edca660bbb9f7ce2c610` |
| `nanodet_plus_416` | `NanoDet-Plus-m` (DFL `reg_max = 7`) | `416x416` | Apache-2.0 | [`RangiLyu/nanodet` `v1.0.0-alpha-1`](https://github.com/RangiLyu/nanodet/releases/tag/v1.0.0-alpha-1) | `nanodet-plus-m_416.onnx` | `4,793,616` | `59d2f166088889c902f523bf08079391993491324f0d84847e3c4016a8f7cc3d` |
| `yolox_nano_416` | `YOLOX-Nano` | `416x416` | Apache-2.0 | [`Megvii-BaseDetection/YOLOX` `0.1.1rc0`](https://github.com/Megvii-BaseDetection/YOLOX/releases/tag/0.1.1rc0) | `yolox_nano.onnx` | `3,659,407` | `c789161ed43c8269fcd4e67c67eeeb4e80c622da2eb296a20bc6007bd18a0b7d` |

The digests above were verified by running `tethercam detect verify-model` (`ONNX dry-load: ok`)
against the official upstream release assets listed. Always re-verify downloaded weights locally
with `tethercam detect verify-model` before pinning `model_sha256` in `config.toml`.

Ultralytics YOLO models are intentionally not targeted because their weights and tooling are
licensed under `AGPL-3.0`, which conflicts with `tethercam`'s permissive `MIT OR Apache-2.0`
licensing boundary.

### Verifying and pinning a local ONNX model (`tethercam detect verify-model`)

After downloading official Apache-2.0 ONNX weights from upstream releases (and checking any
upstream checksums published alongside the release; never trust unverified third-party mirrors),
verify the local file with `tethercam detect verify-model`:

```sh
tethercam detect verify-model /var/lib/tethercam/nanodet-plus-m_320.onnx
tethercam detect verify-model /var/lib/tethercam/nanodet-plus-m_416.onnx --format nanodet_plus_416
tethercam detect verify-model /var/lib/tethercam/yolox_nano.onnx --format yolox_nano_416
```

`--format` defaults to `nanodet_plus_320` (`nanodet_plus_320`, `nanodet_plus_416`, or
`yolox_nano_416`). `verify-model` never opens a camera, binds a network listener, or reads
`config.toml`. It:

1. Opens the path with no-follow regular-file checks (`O_NOFOLLOW`, rejecting symlinks,
   directories, and FIFOs) and caps the read at `64 MiB`.
2. Computes the lowercase 64-character `SHA-256` digest.
3. Dry-loads the ONNX model in `rten` and runs one zero-tensor pass to confirm single-input
   `[1, 3, H, W]` execution and the expected `[1, cells, channels]` output shape for `--format`.
4. Prints the verified format, `SHA-256` digest, and a ready-to-paste `[detect]` snippet for
   `config.toml` (`0123...` below is an example placeholder):

```text
Model format: nanodet_plus_320 (320x320)
SHA-256: 0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef
ONNX dry-load: ok

[detect]
enabled = true
model_format = "nanodet_plus_320"
model_path = "/var/lib/tethercam/nanodet-plus-m_320.onnx"
model_sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
```

> **Feature requirement:** `verify-model` requires a binary built with `--features detect-onnx`.
> On default builds without `detect-onnx`, it fails closed (`Error: ONNX model verification
> requires building with --features detect-onnx`) instead of marking an unverified file as valid.
> You can still compute the raw digest externally with `sha256sum`:
>
> ```sh
> sha256sum /var/lib/tethercam/nanodet-plus-m_320.onnx
> ```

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
capture_still_on_event = false
still_cooldown_secs = 60

[mqtt]
enabled = true
broker_host = "192.0.2.20"
broker_port = 8883
tls = true
ca_cert_path = "/etc/tethercam/ca.pem"
server_name = "broker.example.test"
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
| `capture_still_on_event` | `false` | Opt-in full-resolution still capture on tracked detection `start` events (requires `detect.enabled = true`; automatically skipped when `streams.capture_mode = "still"` is active to avoid redundant shutter actuations) |
| `still_cooldown_secs` | `60` | `10..=86_400` s minimum cooldown between event-still capture attempts when `capture_still_on_event = true` |

### `[mqtt]` keys

Requires `detect.enabled = true`.

| Key | Default | Bounds / notes |
| --- | --- | --- |
| `enabled` | `false` | Enables MQTT 3.1.1 publishing to `broker_host:broker_port` |
| `broker_host` | `""` | Required valid DNS hostname or IP literal when `mqtt.enabled = true` (rejects schemes, embedded ports, bracketed IPv6, whitespace, and control characters) |
| `broker_port` | `1883` | `1..=65535` (set `8883` for standard `mqtts://` brokers) |
| `tls` | `false` | Enables TLS 1.2/1.3 (`mqtts://`). Requires building with `--features mqtt-tls` |
| `ca_cert_path` | unset | Optional PEM CA bundle (regular non-symlink file, max `1 MiB`) pinned **exclusively** instead of `webpki-roots`. Rejected when `tls = false` |
| `server_name` | unset | Optional DNS name or IP literal overriding `broker_host` for TLS SNI and SAN verification. Rejected when `tls = false` |
| `username` | `""` | Required non-empty MQTT username (`Secret`, redacted in `Debug` and parse/validation errors) |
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
  [`docs/usb.md`](usb.md)). When `streams.capture_mode = "still"` is enabled, idle CV sampling
  (`capture_when_idle = true`) still polls `next_live_view_frame()` rather than clicking the
  shutter, active still-stream frames are downscaled (`<= 1920x1080`) and re-encoded once per
  fresh still before sampling, and redundant `detect.capture_still_on_event` actuations are skipped
  cleanly (`event_still_skipped_still_stream_mode`). On V4L2 cameras, `capture_when_idle = true`
  (with `detect.enabled = true`) automatically promotes idle streaming to `keep_warm` (see
  [`docs/v4l2-webcam.md`](v4l2-webcam.md#idle-streaming)).
- **Disconnect and shutdown semantics**: monotonic timestamps govern all hysteresis, update, and
  idle-timeout decisions so NTP steps cannot skew presence state. Camera disconnect clears the
  sample slot, emits `unavailable` (and clears ONVIF `IsMotion` to `false`) rather than fabricating
  a clean object-left `end`, and rejects any stale in-flight inference from the disconnected
  `session_gen`. Graceful shutdown joins any in-flight inference, emits `end` (`end_reason =
  "shutdown"`), publishes retained MQTT `"offline"` + `DISCONNECT`, and calls
  `EventBroker::shutdown()` before joining HTTP threads so active `PullMessages` long-polls wake
  immediately.

## MQTT security posture

- **Plain TCP (`tls = false`, default)**: zero external dependencies with mandatory
  username/password authentication. Because plain TCP does not encrypt credentials or payloads on
  the wire, use `tls = false` only on loopback, a trusted private LAN/VLAN, or an encrypted tunnel
  (such as WireGuard, Tailscale, or an SSH local port forward).
- **Opt-in TLS (`tls = true`, `--features mqtt-tls`)**: negotiates TLS 1.2 or TLS 1.3 safe
  defaults via `rustls` (`ring`), sends TLS `close_notify` on clean shutdown, and never exposes a
  certificate-verification bypass. Setting `ca_cert_path` or `server_name` while `tls = false` is
  rejected so a configuration typo cannot silently fall back to cleartext.
  - **Public / Let's Encrypt CA** (uses bundled Mozilla `webpki-roots`; no OS cert store required):
    ```toml
    [mqtt]
    enabled = true
    broker_host = "broker.example.test"
    broker_port = 8883
    tls = true
    username = "tethercam-mqtt"
    password = "replace-with-strong-broker-password"
    ```
  - **Private / internal CA** (for example HAOS Mosquitto or a self-signed CA; `ca_cert_path` is
    pinned **exclusively** and never merged with `webpki-roots`; use `server_name` when connecting
    by IP to a certificate carrying a DNS SAN):
    ```toml
    [mqtt]
    enabled = true
    broker_host = "192.0.2.20"
    broker_port = 8883
    tls = true
    ca_cert_path = "/etc/tethercam/ca.pem"
    server_name = "broker.example.test"
    username = "tethercam-mqtt"
    password = "replace-with-strong-broker-password"
    ```
  - **Linux `systemd` placement (`ProtectSystem=strict`)**: place custom CA bundles under
    `/etc/tethercam/` (for example `/etc/tethercam/ca.pem`) or `/var/lib/tethercam/` as a regular,
    non-symlink PEM file readable by the `tethercam` service account (for example mode `0644`
    root-owned or `0640` `root:tethercam`). Symlinks, directories, FIFOs, and files over `1 MiB`
    are rejected at startup before opening USB or binding listeners. Keep `config.toml` at mode
    `0600`.
- **Availability and discovery**: `<topic_prefix>/availability` (`"online"` / `"offline"` + LWT)
  and Home Assistant discovery configs (`homeassistant/event/<device_id>_<class>/config`) are
  published with `retain = true`.
- **No stale event replay**: every detection event on `<topic_prefix>/events/<class>` and
  event-still notification on `<topic_prefix>/events/still` hardcodes `retain = false` by
  construction, and queued messages expire after `MqttConfig::event_ttl` (`DEFAULT_EVENT_TTL =
  30 s`), incrementing `MqttStats::events_dropped` instead of replaying stale detections after a
  broker outage or Home Assistant restart. When all `MqttSink` handles drop, `MqttClient::run` exits
  pending `connect()` calls and reconnect backoff immediately if the queue is empty, or strictly
  past the last queued event's `event_ttl` expiry.
- **At-least-once / dedupe**: delivery is bounded and non-blocking (not globally exactly-once).
  Each event carries a per-run `run_id`, per-presence `event_id`, `session_gen`, `captured_utc_ms`,
  and `captured_mono_ms` so automations can deduplicate across retries and restarts.

## Event-triggered full-resolution still capture

Setting `detect.capture_still_on_event = true` (off by default, requires `detect.enabled = true`)
triggers a single full-resolution `camera.capture_still()` strictly on a tracked detection
`EventKind::Start` (`update`, `end`, and `unavailable` never trigger the shutter). This delivers
full-sensor detail (for example `6000x4000` on a Sony A7 III) for Home Assistant notifications or
archival inspection with minimal shutter wear.

- **Body configuration recommendation**: set the camera body to **JPEG-only** (rather than
  `RAW+JPEG`) in a photo mode so each event still downloads a single JPEG instead of also draining
  a trailing `.ARW`, keeping the live-view pause as short as possible (~`1.5-2.5 s`). During the
  capture, `Pipeline`'s pacer duplicates the last live-view frame smoothly so RTSP clients stay
  connected without dropping.
- **Double-gated, attempt-based cooldown**: `still_cooldown_secs` (default `60`, hard floor `10`
  up to `86_400`) is enforced on the monotonic clock in both `DetectionWorker` and `Supervisor`
  starting on **attempt** (not only on success). Stale triggers from a prior `session_gen` across
  reconnects and triggers arriving while the capacity-1 channel is full are dropped as
  `event_stills_skipped`.
- **Non-fatal refusals and validation**: Movie-mode or busy PTP refusals (`0x200F`, `0x2019`,
  `0x2002`) where shutter release succeeds cleanly (`SonyError::CaptureRefused`), capture timeouts,
  unsupported bodies, and invalid stills (non-`0x3801`, missing SOI, truncated structure, over
  `32 MiB`, or header-only pixel count over `100 MP` — no 24 MP pixel decode is performed) count
  toward `event_stills_failed` and keep the USB session and RTSP streams running. Fatal transport
  errors or failed shutter releases still end and clean up the session so a wedged shutter is never
  masked.
- **Bounded in-memory store (`GET /tethercam/event-snapshot`)**: only the latest validated JPEG
  and its metadata are held in memory with zero disk writes. The endpoint requires HTTP Digest
  authentication (checked before inspecting capture state) and answers:
  - `404 Not Found` when `capture_still_on_event = false`
  - `405 Method Not Allowed` for non-`GET`
  - `401 Unauthorized` on missing or invalid Digest credentials
  - `503 Service Unavailable` with `Retry-After: 3` while a capture is `in_flight`
  - `404 Not Found` when no event still has been captured yet
  - `200 OK` (`Content-Type: image/jpeg`) when ready
- **MQTT notification (`<topic_prefix>/events/still`)**: existing `<topic_prefix>/events/<class>`
  payloads are unchanged. Once a still capture succeeds and is resident in memory (with
  `in_flight` already cleared, avoiding a `503` race), `tethercam` publishes a non-retained JSON
  payload to `<topic_prefix>/events/still` containing `event_id`, `class`, `confidence`,
  `captured_utc_ms`, `width`, `height`, `bytes`, and `snapshot_path: "/tethercam/event-snapshot"`.
- **Status metadata (`GET /tethercam/status`)**: when `capture_still_on_event = true`,
  `/tethercam/status` appends an `"event_still"` JSON object (`in_flight`, plus `event_id`,
  `class`, `confidence`, `captured_utc_ms`, `width`, `height`, `bytes` once populated).

## Home Assistant setup

### Option A: MQTT `event.mqtt` entities (person and vehicle)

1. Ensure Home Assistant's **MQTT** integration is connected to your broker with discovery enabled
   (default discovery prefix `homeassistant`).
2. Configure `[detect]` and `[mqtt]` in `config.toml` and restart `tethercam`.
3. `tethercam` publishes retained discovery documents for each configured class (`person` and/or
   `vehicle`), setting `"name"` to `"Person"` / `"Vehicle"` and `"device.name"` to the configured
   device name (default `"tethercam"`). Home Assistant prefixes `device.name` automatically,
   creating `"tethercam Person"` (`event.tethercam_person`) and `"tethercam Vehicle"`
   (`event.tethercam_vehicle`) entities with `event_types`: `start`, `update`, `end`, and
   `unavailable`.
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

Verified live on UniFi Protect `7.3.74`: when `[events] enabled = true` is active at adoption time,
Protect natively subscribes to `/onvif/events_service` (`CreatePullPointSubscription` ->
`GetEventProperties` -> continuous `PullMessages` loop) and ingests `tethercam`'s
`tns1:RuleEngine/CellMotionDetector/Motion` (`IsMotion=true|false`) notifications as native Protect
**Motion** timeline events, flipping Protect's motion sensor to `on`. Because those transitions are
driven by `tethercam`'s local `person`/`vehicle` detector, Protect receives AI-filtered motion clips
without extra hardware.

- **Re-adoption required if enabled later**: UniFi Protect caches ONVIF capabilities at adoption
  time. If the camera was adopted before `[events] enabled = true` was configured, **remove and
  re-adopt** it in Protect so Protect starts polling `/onvif/events_service`.
- **Smart-detection UI badges**: do **not** expect `tethercam` object classes (`person`, `vehicle`)
  to appear as native UniFi Protect "Person / Vehicle Smart Detection" badges. Protect's documented
  smart-detection badges require compatible Ubiquiti cameras or AI Port hardware, and `tethercam`
  never spoofs vendor analytics or private APIs. Use Home Assistant `event.mqtt` for per-class
  `person`/`vehicle` labels, confidence scores, and normalized bounding boxes.

## Observability and privacy

Eight relaxed-atomic detection and event-still counters are exposed on authenticated
`GET /tethercam/status` and logged every five minutes (`run_counters`) and at shutdown
(`run_counters_final`):

- `samples_processed`: sampled live-view frames that completed decode and inference for an active
  camera session
- `samples_skipped`: sample intervals missed because the single in-flight inference was still busy
- `inference_errors`: sampled frames whose JPEG decode, detector call, or worker failed
- `events_emitted`: lifecycle events emitted (`start`, `update`, `end`, `unavailable`)
- `events_dropped`: MQTT enqueue refusals when the bounded outbound queue is full or closed
  (`event_ttl` (`30 s`) expirations during broker outages and post-dequeue broker publish failures
  are tracked separately on `MqttStats::events_dropped` via `MqttClient::stats()` /
  `MqttSink::stats()`)
- `event_stills_captured`: event-triggered full-resolution stills captured, validated, and stored
  in memory
- `event_stills_skipped`: event-triggered still requests skipped due to cooldown, stale
  `session_gen`, or full/closed capacity-1 trigger channel
- `event_stills_failed`: event-triggered still attempts that failed capture or JPEG validation

Default logs emit only static event names and numeric counters — never camera images, bounding
boxes, class labels, broker credentials, or ONVIF subscription tokens.
