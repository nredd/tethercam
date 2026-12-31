# tethercam

Turn a USB-tethered Sony, Canon, Nikon, Fujifilm, or UVC camera into an ONVIF/RTSP network
camera for UniFi Protect and Home Assistant, over a single USB cable.

> **Status: development.** The CLI, camera actor, codecs, authenticated RTSP and ONVIF run
> together against simulated cameras. On `x86_64` Linux (`nusb` + `systemd`), a Sony A7 III has been
> run end to end with UniFi Protect `7.3.74` (cross-VLAN Advanced Adoption, live view, seekable
> recorded timeline, restart and USB replug recovery, plus native ONVIF `PullPoint` motion timeline
> events driven by local ONNX detection when adopted with `[events] enabled = true`) and Home
> Assistant OS `18.2` (concurrent live frontend video, snapshots, `/tethercam/status` REST sensor,
> plus opt-in local ONNX `NanoDet-Plus` detection via `event.mqtt` and ONVIF `PullPoint`
> `Cell Motion Detection`); an earlier single macOS `icc` run also adopted into Protect and served
> Home Assistant snapshots. Still unverified: a 24-hour endurance soak
> ([#85](https://github.com/nredd/tethercam/issues/85),
> [#14](https://github.com/nredd/tethercam/issues/14)), ARM SBC / Raspberry Pi host throughput and
> detection latency, real-image `yolox_nano_416` decoding and latency (official weights shape-verified via `verify-model`; see [`docs/detection.md`](docs/detection.md#supported-models-and-licensing)), and final production-binary verification of
> same-subnet Protect multicast discovery ([#112](https://github.com/nredd/tethercam/issues/112)).
> See the [Linux quickstart](docs/linux-quickstart.md), [macOS quickstart](docs/macos-quickstart.md),
> [`docs/detection.md`](docs/detection.md), and [`docs/architecture.md`](docs/architecture.md).

## Pipeline

- Drive the camera over USB (PTP with Sony's remote-control extension). One cable for power,
  data and control
- Serve the camera's live view as an authenticated RTSP stream
- Present an ONVIF endpoint so UniFi Protect can discover and adopt it like any third-party
  camera, and Home Assistant can add it through its ONVIF integration
- Serve the newest live-view JPEG as the ONVIF snapshot; full-resolution stills are opt-in
- Optional local CPU object detection (`--features detect-onnx`, plus `--features mqtt-tls` for
  MQTT over TLS with custom CA pinning; `[detect]`, `[mqtt]`, `[events]` all disabled by default)
  publishing Home Assistant `event.mqtt` and/or ONVIF `PullPoint` motion events without cloud
  services; see [`docs/detection.md`](docs/detection.md)
- Run in the foreground on macOS and Linux, with graceful interrupt/terminate cleanup

Install a per-user macOS launchd agent or a Linux system/user systemd service with
`tethercam service install` (`--user` for Linux's user manager). Installation starts the service.
See [`docs/service.md`](docs/service.md) for privileges, standard paths, USB permissions, status,
uninstall and graceful stop policy. Start with the [macOS quickstart](docs/macos-quickstart.md) or [Linux quickstart](docs/linux-quickstart.md), then [UniFi Protect](docs/unifi-protect.md) and [Home Assistant](docs/home-assistant.md).

## Supported hardware

- **Sony Alpha USB PTP (`camera_backend = "usb"`, default):** Developed against the Sony A7 III
  (`ILCE-7M3`). The goal is every Sony body that supports "PC Remote" over USB; see
  [the per-vendor PTP support matrix and caveats](docs/camera-support.md) for protocol-implemented
  vs live-hardware-verified status across Sony (`V200`/`V300`), Canon EOS, Nikon, and Fujifilm.
- **Linux V4L2 / UVC webcams, USB-HDMI capture dongles, and native-UVC cameras
  (`camera_backend = "v4l2"`):** Pure-Rust, zero-`bindgen` `uvcvideo` `mmap` capture supporting
  USB webcams (including Logitech Brio 4K `046d:085e` RGB and 850 nm IR), HDMI capture dongles
  (`MS2109`/`MS2130`/Cam Link 4K), and native-UVC mirrorless bodies; see
  [`docs/v4l2-webcam.md`](docs/v4l2-webcam.md).

### Compatibility

Verified hardware and integrations (exact limits in the [Linux quickstart](docs/linux-quickstart.md),
[macOS quickstart](docs/macos-quickstart.md), [UniFi Protect](docs/unifi-protect.md) and
[Home Assistant](docs/home-assistant.md)):

| Camera body | Host & backend | UniFi Protect | Home Assistant |
| --- | --- | --- | --- |
| Sony A7 III (`ILCE-7M3`, `V200`) | `x86_64` Linux VM, native PCIe xHCI + `nusb`, `systemd` system service (`main` `2fdf93a`; live detection with `--features detect-onnx`) | `7.3.74` / UniFi OS `6.0.19` (UDM Pro, cross-VLAN Advanced Adoption): live view, seekable recorded timeline, 54m 58s run, restart & USB replug recovery, 0 duplicate rows, native ONVIF `PullPoint` motion events/timeline when adopted with `[events] enabled = true` (re-adopt if enabled later; native smart-detection badges remain Ubiquiti/AI Port only) | Home Assistant OS `18.2` / Core `2026.11.1` (Pi 5 `aarch64` client): manual ONVIF snapshot + 10+ min moving frontend live video concurrently with Protect (4 RTSP streams, 0 drops), Protect-imported snapshot, `/tethercam/status` REST sensor, live `NanoDet-Plus` `event.mqtt` discovery/events (Mosquitto `7.1.3`) + native ONVIF `PullPoint` `Cell Motion Detection` |
| Sony A7 III (`ILCE-7M3`) | Mac mini, USB-C, experimental `icc` (`main` `e48ae46`, single observation) | Adopted (version unrecorded); online/recording reported, moving view confirmed (recorded playback not checked). Same-subnet duplicate rows open ([#112](https://github.com/nredd/tethercam/issues/112)) | Version unrecorded; ONVIF and Protect-imported snapshots (`HTTP 200`, `1024x680` JPEG). Frontend playback not verified |

Not yet verified: 24-hour unattended Linux `systemd` endurance soak ([#85](https://github.com/nredd/tethercam/issues/85)),
final production-binary re-adoption verification of same-subnet multicast Protect discovery on Linux ([#112](https://github.com/nredd/tethercam/issues/112),
[#33](https://github.com/nredd/tethercam/issues/33)), live physical dual-camera Sony + UVC multi-camera runs and Protect / Home Assistant multi-camera enrollment ([#197](https://github.com/nredd/tethercam/issues/197); `[[cameras]]` shares UDP `3702` through one discovery dispatcher, and `--no-discovery` remains available to suppress announcements), real-time H.264 throughput and detection latency on an ARM SBC /
Raspberry Pi host, real-image `yolox_nano_416` decoding and latency, per-call ONVIF fault traces, and other Sony camera bodies.

Live-view resolution is set by the camera, not by this software. On the a7 III it is
1024x680 at about 15 fps. Full resolution is available as on-demand stills
(`streams.full_resolution_snapshot`), on detection events (`detect.capture_still_on_event`), or as
an opt-in low-FPS downscaled still stream (`streams.capture_mode = "still"` with
`streams.allow_shutter_stream = true`).

## Install

Requires a Rust toolchain, 1.94 or newer ([rustup.rs](https://rustup.rs)). That is the MSRV for
users; development gates use the exact toolchain pinned in `rust-toolchain.toml`.

```sh
cargo install tethercam
```

On macOS, build with `--features macos-icc` for the experimental `icc` backend (Rust 1.99 or
newer; see below and the [quickstart](docs/macos-quickstart.md)).

From source:

```sh
git clone https://github.com/nredd/tethercam
cd tethercam
cargo install --path .
```

## Camera setup

On the camera:

1. Menu → Setup → USB Connection → **PC Remote**
2. Menu → Setup → USB Power Supply → **On**
3. Connect it with a USB-C cable rated for data (USB 3 recommended), directly to the host

Other menu settings (mode dial, save destination, auto power-off, focus) are unverified. On a Mac,
follow the [quickstart and camera checklist](docs/macos-quickstart.md).

## Commands

```sh
tethercam setup --config ./camera.toml
tethercam probe --config ./camera.toml
tethercam doctor --config ./camera.toml
tethercam run --config ./camera.toml
tethercam status --config ./camera.toml
```

`setup` creates an owner-only configuration with random credentials and a persistent endpoint
identity, or loads the existing file without replacing it. It explicitly prints credentials to
the operator, so keep its output private. Without `--config`, the platform configuration directory
is used. `probe` lists candidate USB modes and reports the selected body's remote-control capabilities
and battery/USB power. Session failures are reported as sanitized causes without camera responses or identifiers. Under raw USB, `[camera]` selectors (`vendor_id`, `product_id`, redacted `serial`, `usb_port`) or legacy top-level `camera_serial` select an exact camera (setting both `camera_serial` and `[camera].serial` is rejected); when multiple distinct cameras match without a disambiguating selector, selection fails closed and points to `tethercam cameras`. `camera_backend = "icc"` (default `"usb"`, no fallback) selects the
experimental macOS `ImageCaptureCore` backend instead, see below; optional `streams.max_width`/`max_height` output dimension bounds (paired, even, `320..=2040` when `mjpeg = true` and `320..=4096` when H.264-only) downscale live-view frames via `scale_i420` (while `streams.capture_mode = "still"` keeps precedence for `still_stream_max_width`/`still_stream_max_height`), and `camera_backend = "v4l2"` plus its V4L2-only `[camera]` capture options (`device_path`, `stream = "rgb" | "ir"`, `width`/`height`, `pixel_format`, `idle_streaming`, `fov_degrees`, `hdr`, `ir_emitter`) select the Linux V4L2/UVC backend (`docs/v4l2-webcam.md`; `--simulate JPEG --backend v4l2` also runs cross-platform against the built-in Logitech Brio 4K simulator, ignoring physical selectors while retaining stream, format, requested mode and idle policy, and validating a regular, non-symlink JPEG of at most 16 MiB). `tethercam cameras [--config PATH] [--backend usb|icc|v4l2] [--describe]`
lists sanitized candidates for the selected backend (defaulting to the configured `camera_backend`, or `usb` when no config file exists yet) with index, backend, `VID:PID`, sanitized USB port/bus topology, product label, mode, and selection state without ever printing or logging raw USB serials (`camera_id` for `icc`; `[camera]` or `camera_serial` for USB). `doctor` checks file permissions and values, listener addresses/ports, a plausible UTC clock and camera readiness, including the first live-view frame `run` waits on, checked as `run` checks it. On multi-camera `[[cameras]]` configurations, `doctor` and `doctor --report` reject `--backend`, validate the clock once, hold every slot's RTSP/ONVIF probe sockets concurrently to catch cross-slot port conflicts, and run per-slot host diagnostics (V4L2, VA-API, VideoToolbox, `[detect]` ONNX, and `[mqtt]` TLS preflights) without opening physical cameras simultaneously; `probe` rejects multi-camera `[[cameras]]` configs with a clear error, while `cameras` without `--backend` lists each configured backend (`usb` and/or `v4l2`, without serials) using `Config::unconfigured` and passing `--backend` lists that backend explicitly without config selectors. When `[streams] encoder` is `"vaapi"` or `"auto"` (skipped for `"software"` and `"videotoolbox"`), `doctor` checks the `hw-vaapi` build flag and read/write access to configured `streams.vaapi_device` or `/dev/dri/renderD*` before touching the camera, failing closed for `"vaapi"` and warning of software fallback for `"auto"` with systemd `SupplementaryGroups=render` / `DeviceAllow=char-drm rw` guidance (`docs/service.md`). Before camera access, single- and multi-camera `doctor` also preflights `streams.encoder = "videotoolbox"` (failing closed when H.264 main or sub-stream is enabled), enabled `[detect]` ONNX model verification/loading, and enabled `[mqtt]` TLS initialization. On Linux with `camera_backend = "v4l2"` and no `--simulate`, `doctor` also runs bounded host V4L2 checks (`/dev/video*` read/write permissions, `uvcvideo` USB 2.0 or slower link-speed warnings, and USB `power/control=auto` autosuspend warnings where sysfs evidence exists) alongside the V4L2 camera probe; on non-Linux hosts without `--simulate`, `camera_backend = "v4l2"` fails closed before camera access. When
that frame never arrives it names the likely cause, without camera responses or identifiers. `doctor --report` instead emits an allowlisted support summary: version, OS/architecture, configured backend (or slot count, backend counts, and per-slot backend/encoder enums for `[[cameras]]`), counts-only V4L2 host check summary when live `backend` is `v4l2`, allowlisted VA-API build/device/render-node/drop-in fields (`vaapi_build`, `vaapi_device`, `vaapi_render_nodes`, `vaapi_accessible_render_nodes`, `vaapi_systemd_dropin`) when H.264 is enabled and `encoder` is `"vaapi"` or `"auto"`, additive preflight fields (`videotoolbox_build`, `detect_preflight`, `mqtt_tls_preflight`) when those features are configured, protocol and capability flags, frame dimensions, coarse battery/power and fixed failure category. It omits configuration paths, slot IDs, credentials, identifiers, addresses, raw camera strings and frame bytes; it is intended for public bug reports. If ICC cleanup remains unsettled or is quarantined after a failed check, the report includes both its failure category and `backend_cleanup` or `backend`; a report output flush failure is an `io` error. It does not prove that
NTP is synchronized. `tethercam status [--config PATH]` queries the running service's authenticated
`/tethercam/status` endpoint using the configured credentials without printing them, outputting
verbatim JSON for single-camera configs and `{"slots":{"<id>":...}}` for multi-camera `[[cameras]]`
configs (`tethercam status` queries the live runtime HTTP status endpoint, distinct from
`tethercam service status`, which checks systemd/launchd manager state). These foreground commands never install a daemon or
background themselves; only the explicit `service` command performs native service operations.

Both streams (and the optional low-resolution `[streams.sub]` H.264 sub-stream, disabled by
default) share the configured RTSP port. Enabled MJPEG is checked for RFC 2435 compatibility
before any listener starts; disable `streams.mjpeg` if a body's JPEG layout is unsupported.
H.264 encoding defaults to pure-Rust software (`[streams] encoder = "software"`, Baseline). On
Linux builds compiled with `--features hw-vaapi` (requires runtime `libva-drm.so.2` and a DRM
render node), set `[streams] encoder = "auto"` (prefer VA-API with logged open-time fallback to
software; no mid-stream fallback) or `"vaapi"` (fail closed when unavailable), and optionally pin
an absolute render node path with `streams.vaapi_device = "/dev/dri/renderD128"` (for hardened
systemd units, see
[Hardware VA-API encoding under systemd](docs/service.md#hardware-va-api-encoding-under-systemd)).
VA-API always encodes H.264 Main (CABAC, level `>= 4.0`). `encoder = "videotoolbox"` is a reserved
seam that currently fails closed.

Streams:

- `rtsp://192.0.2.10:8554/live/main`: constant-rate H.264 (Baseline with software, Main with VA-API)
- `rtsp://192.0.2.10:8554/live/mjpeg`: original JPEG, RFC 2435
- `rtsp://192.0.2.10:8554/live/sub`: optional low-resolution H.264 sub-stream (Baseline with software, Main with VA-API; `[streams.sub]`, `enabled = false` by default, `max_width = 640`, `max_height = 480`, `bitrate = 500000`, `frame_rate = 15`; demand-gated so zero CPU is spent scaling/encoding when no client subscribes)

Use the generated credentials in the client's authentication settings, not in a logged URL.
ONVIF advertises only enabled profiles and the corresponding stream and snapshot URIs. A snapshot
is the newest live-view JPEG: no shutter release, no card write, no pause in streaming. While
streaming it is at most one frame old. With nobody streaming, a frame older than 2 s is replaced
by one live-view fetch first, so a snapshot is never staler than that. With no camera connected
it fails at once (HTTP 503) rather than waiting. Clients such as UniFi Protect and Home
Assistant poll snapshots on their own schedule, which is why the shutter is not used by default.

Set `streams.full_resolution_snapshot = true` to serve full sensor resolution stills instead
(use JPEG or RAW+JPEG capture mode in a photo mode). Every snapshot then releases the shutter,
writes to the card and pauses live-view transactions for the download. A still that fails without
leaving the shutter pressed (Movie mode, busy refusal `0x200F`/`0x2019`/`0x2002`, focus miss, lens
cap, RAW-only, or a body without remote still capture) logs `snapshot_still_fallback`, increments
`snapshots_fallback`, and falls back to the live-view JPEG while leaving the camera session and
streams up; any other still failure ends the session and reconnects. Configs without the key keep
the default. With local detection enabled (`[detect] enabled = true`), you can also enable
`detect.capture_still_on_event = true` (with `still_cooldown_secs`, default `60`, minimum `10`) to
capture one full-resolution still strictly on each detection `start` event, served in memory at
Digest-authenticated `GET /tethercam/event-snapshot` and announced on MQTT
`<topic_prefix>/events/still` (set the body to **JPEG-only** rather than `RAW+JPEG` for the
shortest live-view pause; see [`docs/detection.md`](docs/detection.md)). Valid live-view resolution
changes (such as switching a Sony A7 III between Stills 3:2 `1024x680` and Movie/16:9 `1024x576`)
reconfigure the encoder, RTSP SDP, and ONVIF profiles in place and close active RTSP sessions
cleanly so players reconnect at the new format without exiting the process or dropping the USB
session, MQTT, or ONVIF `PullPoint` subscriptions; invalid dimensions still fail closed.

For time-lapse or high-detail workflows on electronic-shutter mirrorless bodies, opt-in
`streams.capture_mode = "still"` (requiring dual opt-in `streams.allow_shutter_stream = true`,
`streams.still_interval_ms` in `2_000..=3_600_000`, default `5000`, and even
`streams.still_stream_max_width` `320..=1920` / `streams.still_stream_max_height` `240..=1080`,
default `1920x1080`) sources the RTSP stream from full-resolution camera stills downscaled in pure
Rust to 8-pixel-aligned dimensions (e.g. `6000x4000 -> 1616x1080`), paced at `streams.frame_rate`
using an `Arc`-keyed decode cache while serving the cached full-resolution still on
`/onvif/snapshot/main`. Because Sony PTP cannot portably verify Silent Shooting across bodies (such
as Sony A7 III / `V200`), enable **Silent Shooting** on the camera body to avoid mechanical shutter
wear; startup logs a loud warning and CLI notice. When zero RTSP clients are playing, `tethercam`
never fires the shutter (even if `detect.capture_when_idle = true`, which polls live view instead),
redundant `detect.capture_still_on_event` actuations are skipped cleanly, and switching the camera
to Movie mode (or using a body without `StillCapture`) automatically falls back to live view in
place (`"still_stream_fallback":true` on `/tethercam/status`) without exiting the process.

The service starts with no camera. RTSP and ONVIF HTTP listen immediately; until the first
live-view frame arrives, RTSP `DESCRIBE`/`SETUP` and every ONVIF Device/Media call answer `503`
(`Retry-After` on RTSP) and WS-Discovery stays silent, because the stream size comes from that
frame and is never guessed. The actor reconnects with capped backoff after unplug, and listeners
stay up meanwhile. Continuous capture and encoding begin
only after the first authenticated `PLAY`, and stop after the last subscriber leaves. `SIGINT` or
`SIGTERM` waits for in-flight camera work, releases shutter buttons, closes the PTP session, sends
WS-Discovery `Bye` when enabled, and joins network/CPU workers. With full-resolution snapshots
enabled, a long still download can delay shutdown; force-killing the process skips this hygiene.
A snapshot reply can time out independently (10 s for live view, 360 s for stills) without
interrupting the camera operation.

Read the camera state with `tethercam status --config ./camera.toml` (the built-in credential-safe
option), or with the generated credentials via `curl --digest -K client.conf
http://192.0.2.10:8080/tethercam/status` (credentials in a `-K` file, not the command line):

```json
{"camera":"waiting","uptime_secs":12,"frames_fetched":0,"frames_served":0,"frames_dropped":0,"reconnects":0,"session_restarts":0,"connect_misses":2,"snapshots_served":0,"snapshots_refused":0,"snapshots_fallback":0,"samples_processed":0,"samples_skipped":0,"inference_errors":0,"events_emitted":0,"events_dropped":0,"resolution_changes":0,"event_stills_captured":0,"event_stills_skipped":0,"event_stills_failed":0,"queue_drops":0,"run_id":"4be1077a2c93d5f0"}
{"camera":"ready","battery_percent":87,"power":"usb","uptime_secs":3700,"frames_fetched":51210,"frames_served":50877,"frames_dropped":3,"reconnects":1,"session_restarts":1,"connect_misses":2,"snapshots_served":12,"snapshots_refused":0,"snapshots_fallback":0,"samples_processed":0,"samples_skipped":0,"inference_errors":0,"events_emitted":0,"events_dropped":0,"resolution_changes":0,"event_stills_captured":0,"event_stills_skipped":0,"event_stills_failed":0,"queue_drops":0,"encoder":"software","output_width":1024,"output_height":680,"run_id":"9f3c2a71b0d4e856"}
```

The camera members come first and are unchanged; the counters are appended after them
([`docs/service.md`](docs/service.md#run-counters) defines each one). `tethercam-tools soak` samples
this endpoint and an RTSP client for a long run ([`docs/soak.md`](docs/soak.md)).

`waiting` covers a camera that is off, asleep, not in PC Remote mode or unplugged; the log's
`camera_open_failed` reason says which. (`stopped` appears only while shutting down.) A camera that
returns with another valid live-view size reconfigures streams and ONVIF profiles in place; invalid
dimensions fail closed rather than being served under mismatched metadata.

For an isolated hardware-free run:

```sh
cargo run --example simulator_fixture -- synthetic.jpg
cargo run -- setup --config ./camera.toml
# Set rtsp_address and onvif_address in camera.toml to "127.0.0.1".
cargo run -- doctor --config ./camera.toml --simulate ./synthetic.jpg
cargo run -- run --config ./camera.toml --simulate ./synthetic.jpg --no-discovery
```

WS-Discovery advertises the same fixed profile, type, name and hardware scopes as `GetScopes`;
clients can filter probes by any of those scopes. Discovery listens on every up interface of the
`onvif_address` family. With `interface` unset and `onvif_address` unspecified, loopback, IPv4
link-local and point-to-point (VPN tunnel) addresses are skipped. An interface
that cannot bind or join the multicast group is skipped with a logged warning. Set `interface` to
an exact OS name to serve discovery on that one interface only, loopback and link-local included,
e.g. `interface = "en0"` on macOS or `interface = "eth0"` on Linux. A specific `onvif_address`
likewise selects its own interface. `interface` scopes discovery only; the RTSP and ONVIF TCP
listeners bind `rtsp_address` and `onvif_address`.

Interface changes are followed while running. The set is re-read every 5 seconds with the same
selection as at startup. An interface that appears gets its own `Hello`, one that vanishes stops
being advertised, and a host with no usable interface at start waits for one instead of failing.
An interface that cannot bind or join the multicast group is retried with a doubling delay (5 seconds up to 5 minutes). The responder serves at most 8 interfaces: past that the ones already served stay and the rest are cut, so set `interface` to the ones that matter. If interfaces exist at start but none can bind or join the multicast group, `run` still fails and the service manager restarts it. No restart or config edit is needed otherwise. New connections fail over with the default wildcard addresses
(`0.0.0.0`): connections are accepted on any interface and the stream and snapshot URLs in ONVIF
replies use the address the client connected to. A pinned `rtsp_address` or `onvif_address` is
deliberately literal: the listener is bound to that address, so it is unreachable while the
address is gone and works again when it returns, and discovery serves only that address.

What this does not do: an interface that drops and returns with the same address between two 5-second polls is not noticed, so a multicast group membership the OS dropped is not rejoined until that interface is absent for at least one poll or its address, prefix length or index changes, or the service restarts (unicast probes and the TCP listeners are unaffected). An established RTSP or HTTP connection cannot move to a new address, so
clients reconnect. A client that stored the old address (for example a recorder adopted by IP)
keeps using it until it rediscovers or re-reads `GetStreamUri`. `Hello` helps only clients that
listen for it.

WS-Discovery infers the arrival interface from the sender's subnet instead of using `IP_PKTINFO`,
which would require `unsafe`. It chooses the most specific matching prefix; equal prefixes select
the first served interface. A scoped IPv6 sender matches only its scope's interface. On a
multi-homed host with overlapping subnets, a reply's advertised `XAddrs` can point to the wrong
interface. Set `interface` to the intended interface to restrict discovery. For IPv6 link-local
clients, keep `onvif_address = "::"` and ensure that interface also has a non-link-local IPv6
address to advertise. Pinning any specific IPv6 `onvif_address` prevents discovery from link-local
IPv6 clients: the link-local entry is excluded, or has no advertisable address if pinned itself.
A specific `onvif_address` also binds the ONVIF TCP listener.

`--simulate JPEG` never enumerates USB. The example generates a synthetic 1024x680 JPEG, refuses
to overwrite an existing file, and starts no listener. In this CLI simulator the same input JPEG
is used for live view and stills; integration tests inject a larger independent still.
`--no-discovery` suppresses multicast announcements without disabling authentication. Logs use `log_level` from the config
and contain static lifecycle events and sanitized error categories, never credentials, URLs,
request/response bodies or device serials.

### Multi-camera configuration (`[[cameras]]`)

`tethercam run` (foreground or installed via `tethercam service install`), `tethercam status`, and host-only `tethercam doctor` / `doctor --report` accept up to `64` logical camera slots (`MAX_CAMERA_SLOTS = 64`) in one process
via `[[cameras]]` tables (do not mix `[[cameras]]` with top-level single-camera keys; `Config::load`
keeps single-camera compatibility, while `run`, `status`, `doctor`, `probe`, `cameras`, and `service install` load
`ValidatedProcessConfig`; `probe` rejects multi-slot files explicitly, while `cameras` without
`--backend` lists each configured backend (`usb` and/or `v4l2`, without serials) and passing
`--backend` lists that backend explicitly). Every
slot requires unique `id` and `endpoint_uuid`, non-overlapping RTSP/ONVIF listener endpoints, unique
enabled MQTT `(broker_host, broker_port, topic_prefix)` targets, and disjoint physical camera
selectors on the same backend (`device_path` for `v4l2`, `usb_port`, `serial`, `vendor_id`, or
`product_id`; cross-backend `usb` + `v4l2` slots are allowed; `icc` is rejected with multiple
slots). See [`docs/architecture.md`](docs/architecture.md) and [`docs/service.md`](docs/service.md).

```toml
log_level = "info"

[[cameras]]
id = "sony-a7"
camera_backend = "usb"
rtsp_address = "192.0.2.10"
rtsp_port = 8554
onvif_address = "192.0.2.10"
onvif_port = 8080
device_name = "Sony Alpha"
endpoint_uuid = "01020304-0506-4708-890a-0b0c0d0e0f10"
[cameras.credentials]
username = "operator-sony"
password = "replace-with-generated-password"
[cameras.camera]
usb_port = "1-1"

[[cameras]]
id = "brio-desk"
camera_backend = "v4l2"
rtsp_address = "192.0.2.10"
rtsp_port = 8556
onvif_address = "192.0.2.10"
onvif_port = 8082
device_name = "Desk Webcam"
endpoint_uuid = "11121314-1516-4718-891a-1b1c1d1e1f20"
[cameras.credentials]
username = "operator-brio"
password = "replace-with-generated-password"
[cameras.camera]
device_path = "/dev/video0"
```

## Development

```sh
make help       # list targets
make all        # the full gate: format check, clippy, tests, docs, benchmarks, dependency audit, coverage
make coverage   # 100% line, function and region coverage of src/ (cargo-llvm-cov)
```

Tools: `cargo-nextest`, `cargo-deny` and `cargo-llvm-cov` 0.9.1 or newer (with the
`llvm-tools-preview` rustup component). The compiler is pinned by `rust-toolchain.toml`, which CI,
the release workflow and rustup (it installs the pin, its components and cross targets on first
use) all honor, so local and CI results compare. Put rustup's `cargo` first on `PATH`; a
non-rustup Rust install (Homebrew, distro) ignores the file and is unsupported for the gates. See
`docs/verification.md` for bumping the pin.
`make coverage` cleans profiles and uses cargo-llvm-cov's native zero-uncovered line/function/
region checks plus fail-under-100 guards, with implicit filename exclusions disabled. Actual
`src/` includes named/nested source tests, developer tools and optional test-support implementation.
There is no bespoke JSON/schema/inventory validator. Native empty aggregates and malformed
profiles fail; external tests/examples/benchmarks/dependencies are outside SRC.
`make coverage-report` writes unfiltered JSON, LCOV and HTML under `coverage/`.

Hosted Linux test/coverage jobs explicitly provision VHCI through the Rust utility, import
loopback-only Sony and independent non-Sony USB/IP fixtures, and drive actual `nusb` handles.
Cargo/tests never run as root; only exact synthetic VHCI identities authorize node permissions
or detach. Local native testing requires explicitly preconfigured delegated access, never silent
`sudo` or host mutation. Hosted Linux `coverage` enforces 100% across every compiled `src/` file except the owner-approved
hardware-only VA-API GPU leaf `src/media/vaapi/native.rs` (loudly printed as `HW ENCODER LEAF:`
across all targets and CI scopes; `src/media/vaapi.rs` and `src/media/select.rs` stay at 100%),
driving `src/transport/usb/nusb_backend.rs` via USB/IP + VHCI and `src/transport/v4l2/native.rs`
via `v4l2loopback`; on local non-CI Linux without VHCI and/or `TETHERCAM_V4L2=1`, only
`src/transport/usb/nusb_backend.rs` (when VHCI is absent) and `src/transport/v4l2/native.rs` (when
`TETHERCAM_V4L2 != 1`) are additionally loudly omitted (`LOCAL ONLY:`). On macOS (`coverage-macos`
on `xcode-27` and local macOS runs), the gate loudly omits only `src/media/vaapi/native.rs` and the
two bare hardware leaf adapters (`src/transport/usb/nusb_backend.rs` and thin delegation-only
`src/transport/icc/native.rs`) while strictly enforcing 100% across every other macOS-compiled
`src/` file, including `src/transport/icc/native_map.rs`.

The off-by-default `test-support` feature exposes reusable `DeviceModel`/`Server` APIs and
diagnostics, separate from normal camera runtime. The optional `repo-tools` feature builds
`tethercam-tools` for native provisioning, protected client inputs, subprocess verification,
offline profiling summaries and release-tag validation. Default install/run behavior is unchanged.
The experimental `macos-icc` feature (off by default, macOS and Rust 1.99 only) adds an `ImageCaptureCore`
PTP session so Apple's camera helpers can keep running. It depends on the pinned `image-capture` crate,
adds no local `unsafe` and carries no production support claim. Build with `--features macos-icc` and set
`camera_backend = "icc"` in the configuration to run on it; `probe`, `doctor` and `run` otherwise fail
before any camera access. It selects `camera_id`, else the sole camera ICC discovers. One single-camera owner run (Sony A7 III on a
Mac mini) exercised listing, live view, RTSP, Protect adoption, Home Assistant snapshots, LaunchAgent
restart, and a 6 h 27 min partial soak; endurance, replug/reboot/power-cycle recovery, identifier
stability, and screen lock remain unvalidated. `tethercam cameras` lists the cameras with their identifiers (printed only there);
`--describe` opens each read-only for its make and model, which can raise a trust prompt on a phone. See [`docs/macos-camera.md`](docs/macos-camera.md) for configuration, threading, the quarantine
policy, limits and validation status.
See [`docs/verification.md`](docs/verification.md) for API, privilege, coverage, profiling and
extracted-package verification contracts, and [`docs/usb.md`](docs/usb.md) for normal camera setup.

`make bench-check` smoke-runs each case once; `make bench` records full Criterion measurements.
The RTSP fan-out benchmark keeps subscribers alive across bursts, measuring steady-state packet
delivery rather than subscription churn. Its shared workload also runs for 100 consecutive bursts
at each client count in the test suite, catching stalls that a one-iteration smoke run misses.
The `pipeline` benchmark keeps both authenticated RTSP clients playing while measuring the real
1024x680 simulator -> codec -> packetizer -> bounded queue -> TCP path; setup and subscription
churn are outside its measured loop. It is paced at 120 fps per stream, not an uncapped codec
throughput measurement.

Repository rules are in [`AGENTS.md`](AGENTS.md); releases are described in
[`docs/releasing.md`](docs/releasing.md). The checked-in branch ruleset, required CI inventory and
staged `gh` activation/read-back commands are in [`docs/branch-ruleset.md`](docs/branch-ruleset.md).

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or
[MIT license](LICENSE-MIT) at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion
in this crate by you, as defined in the Apache-2.0 license, shall be dual licensed as above,
without any additional terms or conditions.

This project is not affiliated with Sony or Ubiquiti.
