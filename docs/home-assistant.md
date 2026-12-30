# Home Assistant

Two integration paths plus a read-only status sensor. Addresses are synthetic (`192.0.2.0/24`). Home
Assistant's UI and integrations change between versions, so labels may differ. Start from the
[Linux quickstart](linux-quickstart.md) or [macOS quickstart](macos-quickstart.md).

## Verified

### Home Assistant OS `18.2` with Linux `systemd` host

Home Assistant OS `18.2` (Core `2026.11.1`, Supervisor `2026.11.0`, Frontend `20261028.5`, Raspberry
Pi 5 `aarch64`) against `tethercam` on an `x86_64` Linux VM (`systemd` system service, native PCIe
xHCI + `nusb`, Sony A7 III `ILCE-7M3` `V200`; initial video/REST run on `main` `2fdf93a`, local
detection/events run on a `--release --features detect-onnx` build):

- **Native ONVIF integration (manual setup)**: configured with host `192.0.2.10`, port `8080`, and
  the generated credentials. Confirmed a real `1024x680` JPEG snapshot (`HTTP 200`) and 10+ minutes
  of visibly moving frontend live video running **simultaneously** with UniFi Protect (4 concurrent
  RTSP streams total: 2 Protect + 2 HAOS, `0` dropped frames, ~15.8 MiB RSS and ~6.5-13.4% of 1 CPU
  core on the `tethercam` host)
- **UniFi Protect integration**: automatically imported the camera adopted in Protect `7.3.74`
  (`state=recording`, `1024x680`, `15 fps`, `2 Mbps`) and served a real `1024x680` JPEG snapshot
  (`HTTP 200`)
- **Read-only REST `/tethercam/status` sensor**: verified live in a Home Assistant package file
  using `authentication: digest`, `!secret tethercam_username`, and `!secret tethercam_password`
  (`ha core check` passed; after a Core restart, `sensor.tethercam_status` read back `state="ready"`
  with `battery_percent`, `power: "usb"`, `run_id`, and all run counters populated)
- **WS-Discovery `Probe` golden fixture**: captured the 666-byte `wsdiscovery` ONVIF automatic
  discovery `Probe` sent identically on IPv4 `239.255.255.250:3702` and IPv6 `[ff02::c]:3702`
  (`Dialect::Legacy`, `dp0:NetworkVideoTransmitter`, scope
  `onvif://www.onvif.org/Profile/Streaming`), sanitized its `MessageID`, and added it to the
  WS-Discovery parser, `Engine`, and loopback multicast regression tests
  (`src/onvif/discovery/message.rs`, `src/onvif/discovery/tests.rs`, `tests/discovery_multicast.rs`)
- **Local object detection via MQTT (`event.mqtt`)**: verified live on Home Assistant OS `18.2` +
  Mosquitto `7.1.3` with `--release --features detect-onnx` (`NanoDet-Plus-m` 416 in `rten 0.28`):
  automatic `event.mqtt` discovery (`start`/`update`/`end`/`unavailable`) and live `person` `start`
  (`78.6%` confidence with normalized bounding box) -> `end` (`idle_timeout`, `84.6%` peak)
  delivered within ~`120 ms` of capture
- **Local object detection via native ONVIF `PullPoint`**: verified live on Home Assistant OS `18.2`
  native `onvif` integration: automatic subscription to `/onvif/events_subscription/<token>`,
  `Initialized` + live `Changed` `tns1:RuleEngine/CellMotionDetector/Motion` flipping
  `Cell Motion Detection` (`off` -> `on` -> `off`), and `1.44 s` full `systemctl restart` while
  holding an active `10 s` `PullMessages` long-poll (no `10 s` hang)

### Earlier macOS run

Owner, one run (`tethercam` `main` `e48ae46` on a Mac mini, `icc` backend, A7 III; Home Assistant
and integration versions not recorded):

- Manual ONVIF integration and Protect-imported camera entity each returned a real `1024x680` JPEG
  snapshot (`HTTP 200`); frontend live playback was not checked in that run

### NOT verified

- End-to-end same-subnet multicast ONVIF discovery adoption from Home Assistant (the `wsdiscovery`
  `Probe` payload was captured and regression-tested against `tethercam`'s responder, while live
  integration setup used manual host + port entry)
- Moving frontend playback specifically on the Protect-imported Home Assistant entity (its snapshot
  and `state=recording` were verified; moving frontend playback was verified on the direct ONVIF
  entity and in Protect)
- A per-call ONVIF fault trace from Home Assistant
- Containerized / Home Assistant OS App (Add-on) deployment via `repository.yaml`,
  `tethercam/config.yaml`, and the distroless GHCR image (manifest structure only; not yet
  validated on live HAOS Supervisor hardware)

## Steps

### Direct ONVIF integration

1. Confirm `tethercam` is `ready` (`GET /tethercam/status`) and reachable from Home Assistant on TCP
   `onvif_port` (default `8080`) and TCP `rtsp_port` (default `8554`)
2. In Home Assistant, open **Settings** -> **Devices & services** -> **Add integration** -> **ONVIF**
3. Choose manual configuration (required if Home Assistant is on another VLAN, because multicast
   discovery does not cross VLANs)
4. Enter host (e.g. `192.0.2.10`), port (`8080`), and the generated username and password from
   `setup` (or the installed service config)
5. Check the camera entity's snapshot and live stream in the frontend

### Via UniFi Protect integration

1. Adopt `tethercam` in UniFi Protect first ([`unifi-protect.md`](unifi-protect.md))
2. Configure Home Assistant's UniFi Protect integration against your UniFi console. The adopted
   camera is imported automatically; verify its recording state and snapshot

## Read-only REST status sensor

Verified on Home Assistant OS `18.2` / Core `2026.11.1`. It requires a build with
`/tethercam/status`; the published 0.0.1 release does not include it. Add this block to
`configuration.yaml` or a package file, substitute the `tethercam` host address, and store the
generated credentials as `tethercam_username` and `tethercam_password` in Home Assistant's
`secrets.yaml`. Protect both files. Run `ha core check` before applying: adding `rest:` for the
first time requires a Home Assistant Core restart (subsequent edits to an existing `rest:` block
can use REST reload). The example address is synthetic. HTTP Digest authenticates but does not
encrypt traffic; use a trusted network.

```yaml
rest:
  - resource: http://192.0.2.10:8080/tethercam/status
    authentication: digest
    username: !secret tethercam_username
    password: !secret tethercam_password
    scan_interval: 30
    sensor:
      - name: Tethercam status
        value_template: "{{ value_json.camera | default('unknown', true) }}"
        json_attributes:
          - battery_percent
          - power
          - uptime_secs
          - frames_fetched
          - frames_served
          - frames_dropped
          - reconnects
          - session_restarts
          - connect_misses
          - snapshots_served
          - snapshots_refused
          - snapshots_fallback
          - samples_processed
          - samples_skipped
          - inference_errors
          - events_emitted
          - events_dropped
          - resolution_changes
          - event_stills_captured
          - event_stills_skipped
          - event_stills_failed
          - queue_drops
          - event_still
          - capture_mode
          - still_stream_fallback
          - encoder
          - sub_encoder
          - output_width
          - output_height
          - run_id
```

The sensor state is `waiting`, `ready` or `stopped`. Battery fields can be absent, including
while waiting; `power` can be `battery`, `usb`, `no_battery` or `unknown`. When using an
attribute in a template, guard missing or null values, for example
`{% set battery = state_attr('sensor.tethercam_status', 'battery_percent') %}`;
check `has_value('sensor.tethercam_status')` and `battery is not none` before using it, so a
valid zero remains zero. A failed request can
leave the entity unavailable; do not treat a missing reading as zero. Counters reset on process
restart; `run_id` identifies the run. Lower-FPS `[streams.sub]` decimation also increments
`frames_dropped`; see [`service.md#run-counters`](service.md#run-counters) for counter definitions.

## Local object detection events (MQTT and ONVIF PullPoint)

Opt-in local `person` and `vehicle` detection (`--features detect-onnx`, plus `--features mqtt-tls`
when connecting to a TLS-enabled broker on port `8883` with Let's Encrypt or custom CA pinning;
`[detect]`, `[mqtt]`, and `[events]` are all disabled by default) publishes Home Assistant
`event.mqtt` discovery entities (`"tethercam Person"` / `"tethercam Vehicle"` with per-class labels,
confidence, and normalized bounding boxes) and/or ONVIF `PullPoint` motion notifications
(`tns1:RuleEngine/CellMotionDetector/Motion`). Plain-TCP MQTT (`1883`) and ONVIF `PullPoint` are
verified live on Home Assistant OS `18.2` (with Mosquitto `7.1.3` and the native `onvif`
integration); the same ONVIF `PullPoint` motion feed is also verified live with UniFi Protect
`7.3.74` once adopted with `[events] enabled = true` active. Live Home Assistant OS TLS Mosquitto
(`8883`) verification remains pending (synthetic/CI-tested). See [`detection.md`](detection.md) for
measured latency and RSS benchmarks, model pinning, `[detect]`/`[mqtt]`/`[events]` settings, TLS
and custom CA recipes (including `systemd` `ProtectSystem=strict` CA file placement), plain-TCP
MQTT security posture, and `capture_when_idle` guidance.

- **Event-triggered full-resolution stills**: when `detect.capture_still_on_event = true` is
  configured (with the camera body set to **JPEG-only** rather than `RAW+JPEG` for the shortest
  live-view pause), `tethercam` triggers one full-resolution still per detection `start` (subject
  to `still_cooldown_secs`, default `60`, floor `10`), serves the latest JPEG on
  Digest-authenticated `GET /tethercam/event-snapshot` (`503` + `Retry-After: 3` while in flight,
  `404` when empty or disabled), and publishes a non-retained JSON notification on
  `<topic_prefix>/events/still` once the JPEG is resident in memory so Home Assistant automations
  can fetch it without a `503` race. See
  [`detection.md`](detection.md#event-triggered-full-resolution-still-capture) for details.
- **Opt-in low-FPS full-resolution still stream**: setting `streams.capture_mode = "still"` with
  dual opt-in `streams.allow_shutter_stream = true` (`still_interval_ms >= 2000`, default `5000`;
  `still_stream_max_width` / `still_stream_max_height`, default `1920x1080`) sources RTSP from
  downscaled full-resolution stills (`1616x1080` for 3:2 bodies) while serving the cached
  full-resolution JPEG on `/onvif/snapshot/main` and never clicking the shutter while idle (even
  with `detect.capture_when_idle = true`). Enable **Silent Shooting** on the camera body because
  Sony PTP cannot verify electronic shutter state across bodies such as Sony A7 III (`V200`).
  `/tethercam/status` adds `capture_mode` (`"still"`) and `still_stream_fallback` (`true` when
  automatically falling back to live view in Movie mode or on bodies without `StillCapture`).
  Redundant `detect.capture_still_on_event` actuations are skipped cleanly in this mode.

## Home Assistant OS App / Add-on and OCI Container (unverified)

The repository includes a Home Assistant App / Add-on repository manifest (`repository.yaml`,
`tethercam/config.yaml`, `tethercam/DOCS.md`) backed by the prebuilt multi-arch
(`linux/amd64`, `linux/arm64`) distroless OCI image `ghcr.io/nredd/tethercam` (`Dockerfile`).
Prebuilt OCI images compile with default Cargo features (Sony, Canon, Nikon, Fujifilm, and UVC
camera support; optional `detect-onnx` and `mqtt-tls` features are not enabled in default images).
For the unverified HAOS app, see the [app setup instructions](../tethercam/DOCS.md), including
secure configuration provisioning before first start. In Home Assistant, open **Settings** ->
**Apps** (or **Add-ons**) -> **Add-on Store** -> **Repositories** and add
`https://github.com/nredd/tethercam`.

For standalone Docker hosts, generate a private config first (either with `tethercam setup` on the
host, or via a one-off containerized `setup` with a writable `/config` mount; `run`, `probe`, and
`doctor` work with `:ro`) and pass `--config /config/tethercam.toml` explicitly for manual
`docker run` subcommands (`setup`, `probe`, `doctor`). Add `--device /dev/videoN` (or the
appropriate V4L2 node) when using `camera_backend = "v4l2"`:

```sh
docker run -d --name tethercam --restart unless-stopped \
  --net=host --device /dev/bus/usb \
  -v /path/to/tethercam-config:/config:ro \
  ghcr.io/nredd/tethercam:<version>
```

Verify the promoted OCI image digest against `OCI-DIGEST.txt` attached to the corresponding
immutable GitHub Release and verify its provenance attestation by digest before running:

```sh
gh attestation verify "oci://$(tr -d '\r\n' < OCI-DIGEST.txt)" \
  --repo nredd/tethercam \
  --signer-workflow nredd/tethercam/.github/workflows/release.yml \
  --source-digest <commit-sha>
```

## Troubleshooting

Unless noted as observed (such as the first-time `rest:` Core restart), these are design
expectations rather than failure modes reproduced in the measured runs:

- **Cannot connect**: check subnet/VLAN routing, the `tethercam` host firewall (allow TCP `8080` for
  ONVIF/status and TCP `8554` for RTSP), `onvif_address`/`rtsp_address`, and whether the service is
  `ready` (ONVIF and RTSP `DESCRIBE`/`SETUP` answer `503` until the first live-view frame)
- **Authentication fails**: verify credentials against the active config file (`/var/lib/tethercam/config.toml`,
  `~/.config/tethercam/config.toml`, `~/Library/Application Support/tethercam/config.toml`, or your
  foreground config), and check clock skew between Home Assistant and the `tethercam` host (WS-Security
  rejects skewed timestamps)
- **Camera not in PC Remote**: the service reports `waiting` and ONVIF answers `503`
  ([`architecture.md`](architecture.md#waiting-for-the-camera)); switch USB Connection to **PC Remote**
  first
- **REST status sensor missing after edit**: adding `rest:` for the first time requires a full Home
  Assistant Core restart; check `ha core check` and confirm `tethercam_username` / `tethercam_password`
  exist in `secrets.yaml`
- **Duplicate cameras**: see the known Protect issue in [`unifi-protect.md`](unifi-protect.md)
