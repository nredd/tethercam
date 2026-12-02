# UniFi Protect

Third-party camera adoption, as observed. Per the vendor, third-party camera support is
ONVIF-based (not traced here); the vendor's article is
[here](https://help.ui.com/hc/en-us/articles/26301104828439-Third-Party-Cameras-in-UniFi-Protect).
Addresses are synthetic (`192.0.2.0/24`). Start from the [Linux quickstart](linux-quickstart.md) or
[macOS quickstart](macos-quickstart.md): the service must be `ready` and listening on the LAN first.

## Verified

Two owner runs on a Sony A7 III (`ILCE-7M3`). Protect's UI changes between versions, so labels may
differ on yours.

### Linux `systemd` (`nusb`, Protect `7.3.74`, cross-VLAN)

`x86_64` Linux VM with native PCIe xHCI + `nusb`, `systemd` system service
(`/usr/local/bin/tethercam service install`), Sony A7 III (`ILCE-7M3`, `V200`), UniFi Protect
`7.3.74` on UniFi OS `6.0.19` (UDM Pro, separate VLAN; initial adoption/streaming run on `main`
`2fdf93a`, ONVIF `PullPoint` motion verification on a subsequent `--release --features detect-onnx`
build):

- Adopted via **Advanced Adoption** by IP and ONVIF port (`192.0.2.10:8080`) in the Protect Web UI
  (**UniFi Devices** -> **`?`** -> **Try Advanced Adoption**; hidden in the mobile app)
- Accepted and recorded H.264 Constrained Baseline at `1024x680`, 15 fps, 2 Mbps, no VUI, no audio
  (Protect opened 2 simultaneous RTSP sessions)
- Confirmed both live moving view and seekable recorded timeline scrubbing/playback
- Ran continuously for 54m 58s (`18,087` frames served, `13 MiB` peak RSS), automatically
  reconnected within ~4 s after `systemctl restart tethercam`, and kept both RTSP sessions up across
  a 4.95 s USB unplug/replug (`reconnects=1`, `session_restarts=1`, `frames_dropped=0`)
- Maintained 1 adopted row with 0 duplicate unadopted rows across startup, restart, and USB replug
  (because Protect was on another VLAN, multicast `Probe`s arrived off-subnet and were dropped
  silently as off-link by design)
- **ONVIF Events / native Protect motion (`PullPoint`)**: verified live on Protect `7.3.74` once
  adopted with `[events] enabled = true` active. Protect natively subscribed to
  `/onvif/events_service` (`CreatePullPointSubscription` -> `GetEventProperties` -> continuous
  `PullMessages` loop, all `HTTP 200 OK`) and ingested `tns1:RuleEngine/CellMotionDetector/Motion`
  (`IsMotion=true|false`) as native Protect **Motion** timeline events, flipping Protect's motion
  sensor to `on` (driven by `tethercam`'s local `person`/`vehicle` `NanoDet-Plus` detector). Protect
  caches ONVIF capabilities at adoption time, so a camera adopted before `[events] enabled = true`
  was configured must be **removed and re-adopted** before Protect polls `/onvif/events_service`.
  Native Protect "Person / Vehicle Smart Detection" UI badges remain Ubiquiti-camera / AI Port only;
  use Home Assistant `event.mqtt` for per-class labels, confidence, and bounding boxes (see
  [`detection.md`](detection.md))

### macOS (`icc`, single earlier run)

Owner, one run, `tethercam` `main` `e48ae46` on a Mac mini, A7 III (`ILCE-7M3`). Protect and
firmware versions were not recorded:

- In Protect's Devices view, the camera appeared as a third-party camera with a Click to Adopt
  action; entering the generated `tethercam` username and password adopted it
- Came up online and recording (state reported by Protect and the Home Assistant entity; recorded
  playback and retention were not checked), with moving live playback confirmed

### NOT verified

- Final production-binary re-adoption and multi-cycle same-subnet multicast discovery verification on
  Protect `7.3.74` over Linux from `main` (root cause diagnosed and Linux fix implemented; tracked in
  [#112](https://github.com/nredd/tethercam/issues/112) and
  [#33](https://github.com/nredd/tethercam/issues/33))
- A per-call ONVIF fault trace was not recorded. Which optional ONVIF operations Protect calls or
  faults on, how it picks HQ and LQ, and which codecs it accepts beyond H.264 Constrained Baseline
  at `1024x680` are not established here
- 24-hour unattended Linux `systemd` endurance soak ([#85](https://github.com/nredd/tethercam/issues/85)),
  ARM SBC / Raspberry Pi host throughput, and other Sony camera bodies

## Steps

### Cross-VLAN or manual adoption (Advanced Adoption)

Verified on UniFi Protect `7.3.74` / UniFi OS `6.0.19`:

1. Confirm `tethercam` is `ready` (`GET /tethercam/status`) and listening on a LAN-reachable address
   (or wildcard `0.0.0.0`). Allow TCP `onvif_port` (default `8080`) and TCP `rtsp_port` (default
   `8554`) from the Protect console through your host firewall
2. Open the UniFi Protect **Web UI** (Advanced Adoption is hidden in the mobile app)
3. Go to **UniFi Devices** -> click **`?`** -> **Try Advanced Adoption**
4. Enter the host IP and ONVIF port (`192.0.2.10:8080`) and the generated `tethercam` username and
   password from `setup` (or the installed service config). Never put credentials in a URL
5. Wait for the camera to come online, then check live moving view and recorded timeline playback

### Same-subnet discovery

Observed on the earlier macOS run (unverified on Linux / Protect `7.3.74`; see Known issue below):

1. Ensure `tethercam` is `ready` (`GET /tethercam/status`), bound to a LAN address, and on the same
   subnet/VLAN as Protect with UDP `3702` allowed
2. In Protect, open **UniFi Devices** and find the camera under adoptable third-party cameras; click
   **Adopt**
3. Enter the generated camera credentials from `setup`. Never put them in a URL
4. Wait for online, then check live view and recorded playback

## Known issue: duplicate rows

Under same-subnet multicast discovery, Protect previously showed an unadopted `Click to Adopt`
duplicate row alongside the adopted camera ([#112](https://github.com/nredd/tethercam/issues/112),
[#33](https://github.com/nredd/tethercam/issues/33)). Same-subnet passive UDP `3702` captures and
live hardware testing on Protect `7.3.74` (UniFi OS `6.0.19`, Linux `systemd`, Sony A7 III)
established the root cause:

- WS-Discovery `EndpointReference`, `XAddrs`, and `Scopes` were identical across all `Hello`,
  `Bye`, and `ProbeMatches` packets, with 1:1 `Probe` -> `ProbeMatches` replies and no extra
  advertisers, yet Protect still spawned an unadopted duplicate row on the same IP
- Inspecting the adopted device in Protect showed it stored `tethercam`'s synthetic
  `endpoint_uuid`-derived `HwAddress` from `GetNetworkInterfaces`, and adding a `MAC` scope to
  WS-Discovery `Scopes` / `GetScopes` did not eliminate the duplicate across repeated probe cycles —
  proving Protect identifies same-subnet WS-Discovery senders by L2 ARP MAC
- Returning the serving interface's real L2 MAC in `GetNetworkInterfaces` `HwAddress` resolved the
  duplicate across re-adoption, `systemctl restart tethercam`, and repeated 60-second Protect probe
  cycles (producing 1 stable adopted row and 0 duplicate rows in the experiment)

On Linux, `GetNetworkInterfaces` now resolves the serving interface's real unicast L2 MAC from
`/sys/class/net/<name>/address` using the accepted ONVIF HTTP connection's local IP address, falling
back to the `endpoint_uuid`-derived MAC when unavailable (loopback, point-to-point, missing or
non-unicast address). Non-Linux platforms (including macOS) still return the fallback MAC until a
platform lookup is added. Final production-binary re-adoption verification from `main` remains open
under `#112`. Because replacing the config still generates a new `endpoint_uuid`, do not delete the
config to fix an existing adopted row; after upgrading on Linux, remove and re-adopt the camera if it
previously stored the synthetic MAC. To gather evidence safely, follow the
[duplicate rows evidence runbook](protect-duplicate-evidence.md).

## Troubleshooting

Unless noted as observed above, these are design expectations rather than failure modes reproduced
in the measured runs:

- **Not discovered / cross-VLAN**: multicast WS-Discovery does not cross VLANs, and off-subnet
  probes (observed in the cross-VLAN run) are dropped silently as off-link by design. Use **Try
  Advanced Adoption** in the Protect Web UI with `host:onvif_port` (e.g. `192.0.2.10:8080`). On the
  same subnet, check multicast filtering, `onvif_address`, firewall rules (UDP `3702`, TCP `8080`,
  TCP `8554`), and verify `/tethercam/status` is `ready` (the camera is silent until ready)
- **Wrong discovery address on a multi-homed host with overlapping subnets**: discovery infers the
  arrival interface from the sender's subnet (without `IP_PKTINFO`) and can advertise the wrong
  `XAddrs`. Set `interface` to the intended OS interface, avoid overlapping subnets across
  discovered interfaces, or adopt directly by IP via **Try Advanced Adoption**. For IPv6
  link-local clients, keep `onvif_address = "::"` and ensure the interface also has a
  non-link-local IPv6 address to advertise. Pinning a specific IPv6 `onvif_address` prevents
  discovery from link-local IPv6 clients and also pins the ONVIF TCP listener; see the
  [discovery configuration](../README.md#commands)
- **Credentials rejected**: re-read the active config file privately (`/var/lib/tethercam/config.toml`
  for the Linux system service, `~/.config/tethercam/config.toml` for the Linux user service,
  `~/Library/Application Support/tethercam/config.toml` for macOS launchd, or `./camera.toml` for
  foreground runs). An installed service uses its own fixed config, not `./camera.toml`
- **Clock skew**: WS-Security `UsernameToken` rejects skewed timestamps. Keep NTP synchronized on
  both the `tethercam` host and the UniFi console; run `tethercam doctor` to check clock plausibility
- **Camera not in PC Remote**: `/tethercam/status` reports `waiting`, ONVIF answers HTTP `503`, and
  WS-Discovery advertises nothing until the first live-view frame arrives. Set USB Connection to
  **PC Remote** on the camera
- **Offline after a stretch**: on Linux `systemd`, Protect reconnected within ~4 s after a service
  restart and stayed up across a 4.95 s USB replug; for host interface drops, see the
  [network link loss](macos-quickstart.md#network-link-loss) note and
  [interface-change behavior](../README.md#commands)
- **Live mode-dial / aspect-ratio resolution changes**: when the camera switches live-view
  dimensions mid-stream (for example Sony A7 III Stills 3:2 `1024x680` <-> Movie/16:9 `1024x576`),
  `tethercam` reconfigures its H.264 encoder, RTSP SDP (`sprop-parameter-sets`), and ONVIF
  `GetProfiles` in place and cleanly closes active RTSP sessions so Protect's RTSP player
  reconnects at the new resolution while the USB PTP session, MQTT connection, and ONVIF
  `PullPoint` motion subscriptions stay uninterrupted (and no WS-Discovery `Bye`/`Hello` churn is
  emitted). Because UniFi Protect caches ONVIF `GetProfiles` resolution at adoption time, Protect's
  device-detail UI may continue displaying the originally adopted dimensions until re-adoption even
  though its RTSP stream reconnects and plays cleanly at the new resolution
- **Opt-in low-FPS full-resolution still stream (`streams.capture_mode = "still"`)**: Protect
  maintains continuous RTSP sessions once adopted, so enabling `capture_mode = "still"`
  (`allow_shutter_stream = true`, `still_interval_ms >= 2000`) will continuously actuate the camera
  while Protect is connected. Always enable **Silent Shooting** (electronic shutter) on the camera
  body because Sony PTP cannot verify electronic shutter state on bodies like Sony A7 III (`V200`).
  RTSP stays paced at `streams.frame_rate` (duplicating the cached downscaled frame between still
  captures) so Protect does not time out on low capture intervals; switching the body to Movie mode
  automatically falls back to live view (`1616x1080 <-> 1024x680`/`1024x576` in place) without
  exiting `tethercam` or dropping ONVIF `PullPoint` subscriptions
