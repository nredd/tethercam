# Linux quickstart and camera checklist

From a Sony body to a foreground stream on Linux. Addresses in examples are synthetic
(`192.0.2.0/24`); replace them with your host's address.

## What was measured, and what was not

One Sony A7 III (`ILCE-7M3`), native Linux xHCI and the pure-Rust `nusb` backend:

- `probe` and `doctor` succeeded
- `usb_hardware`: 20 open / `GetDeviceInfo` / close cycles
- `sony_hardware`: 30-second live-view soak at about 20.6 fps
- Foreground `tethercam run` served authenticated `/tethercam/status`, a 1024x680 JPEG at
  `/onvif/snapshot/main`, and 1024x680 H.264 Constrained Baseline at 15 fps on `/live/main`
- `SIGTERM` shut down gracefully and a subsequent `probe` succeeded
- Live-view sizes across modes (`V200`): photo 3:2 (`P` mode) sent 1024x680, photo 16:9 (`P`
  mode) and movie mode sent 1024x576, and on-body Focus Magnifier was greyed out in PC Remote
  mode. Both mid-stream mode flips tested during active H.264 RTSP streaming (movie 1024x576 to
  photo 3:2 1024x680 after 11m 22s / 9,216 frames / 0 drops, and photo 16:9 1024x576 to photo
  3:2 1024x680 after 16m 17s / 13,495 frames / 0 drops) caught `FrameMismatch` immediately,
  closed the PTP session cleanly with exit status 1, and left the camera ready for an immediate
  post-exit `doctor --report` at 1024x680

In a separate run on an `x86_64` Linux VM with native PCIe xHCI + `nusb` (`main` `2fdf93a`, Sony
A7 III `ILCE-7M3` `V200`):

- `systemd` system service (`sudo /usr/local/bin/tethercam service install`): idempotent reinstall,
  `service status`, `tethercam` sysusers account, service-managed `70-tethercam.rules` (granting
  `0660 root:tethercam` on Sony USB device nodes), `/var/lib/tethercam/config.toml` (`0600
  tethercam:tethercam`), wildcard TCP `8080`/`8554` and UDP `3702`, `waiting` -> `ready` startup,
  graceful `SIGTERM` stop with `run_counters_final`, and ~44 ms restart recovery to `runtime_ready`
- UniFi Protect `7.3.74` (UniFi OS `6.0.19`, cross-VLAN Advanced Adoption): live moving view,
  seekable recorded timeline playback, automatic reconnect after service restart, and USB replug
  recovery with 0 duplicate rows (details in [`unifi-protect.md`](unifi-protect.md))
- Home Assistant OS `18.2` (Core `2026.11.1`): manual ONVIF snapshot and concurrent moving frontend
  live video alongside Protect, Protect-imported snapshot, and verified `/tethercam/status` REST
  sensor (details in [`home-assistant.md`](home-assistant.md))

NOT yet verified on Linux:

- Final production-binary re-adoption verification of same-subnet multicast UniFi Protect discovery
  on Linux ([#112](https://github.com/nredd/tethercam/issues/112),
  [#33](https://github.com/nredd/tethercam/issues/33)); root cause was diagnosed on Protect
  `7.3.74` / UniFi OS `6.0.19` and Linux `GetNetworkInterfaces` now reports the serving NIC's real
  unicast MAC when available, while the earlier full run used cross-VLAN Advanced Adoption
- A 24-hour unattended `systemd` endurance soak ([#85](https://github.com/nredd/tethercam/issues/85))
  or sustained bus-power endurance
- Real-time H.264 throughput on an ARM SBC / Raspberry Pi; other bodies and hosts

The steps below are guidance, not a claim that every configuration or service operation was
measured in that run.

## Camera checklist

1. Set USB Connection to **PC Remote** and USB Power Supply to **On**
2. Connect a data-capable USB cable directly to the host. Only one program can hold the camera
3. Choose the shooting mode and aspect ratio: on the A7 III, photo 3:2 sends
   1024x680 live view while photo 16:9 and movie mode send 1024x576. Switching between valid sizes
   mid-run reconfigures the encoder, RTSP SDP, and ONVIF profiles in place and closes active RTSP
   sessions cleanly so players reconnect without exiting `tethercam` or dropping the USB session,
   MQTT, or ONVIF `PullPoint` subscriptions (invalid dimensions still fail closed; see
   [`architecture.md`](architecture.md#waiting-for-the-camera)). If opt-in
   `streams.full_resolution_snapshot = true` is enabled, use JPEG (or RAW+JPEG) in a photo mode
   for full-resolution stills; when still capture fails non-fatally (e.g. Movie mode, autofocus
   miss, RAW-only, or a body without remote still capture), `/onvif/snapshot/main` falls back to
   the live-view JPEG (logged as `snapshot_still_fallback` and counted in `snapshots_fallback` on
   `/tethercam/status`) instead of returning HTTP `503`
4. Other settings, including sleep and auto power-off, have not been established; investigate them
   if the camera disappears

## Power

On the Linux USB4 test host, the A7 III battery fell from 97% to 80% over about two hours,
even while status reported `power: usb`. This is one observation, not an endurance test.
`USB Power Supply = On` lets USB supplement the battery and reduce drain; it does not guarantee
battery-neutral operation.
Sony's [A7 III guide](https://helpguide.sony.net/ilc/1720/v1/en/contents/TP0001653088.html)
says the battery does not charge while the camera is on and can supplement external USB power.
The A7 III does not support USB-PD; it is not listed among Sony's
[USB-PD-compatible cameras](https://www.sony.com/electronics/support/articles/00301779).

For unattended 24/7 A7 III use, consider a compatible NP-FZ100 DC coupler (dummy battery)
with a suitable continuous power supply, and test the complete setup; this has not been
verified here. Newer PD-capable bodies include the A7 IV, A7C II, ZV-E10 II, FX30 and A6700.
Check the camera-facing connection, cable and power source against Sony's requirements: host
USB-PD support alone does not establish that the camera receives sufficient power while tethered.

## Steps

1. Install from source (or `cargo install`) as described in the [README](../README.md#install)
2. Provision USB access for the foreground user: follow [`usb.md`](usb.md#linux) for the
   `70-tethercam.rules` rule, `tethercam` group membership on headless hosts, login renewal and
   replug. Do not overwrite the system-service-managed rule; see [`service.md`](service.md)
3. Run `tethercam setup --config ./camera.toml`. It creates or loads the protected configuration
   and prints credentials; keep the output private
4. Run `tethercam cameras --config ./camera.toml`, then `tethercam probe --config ./camera.toml`
   and `tethercam doctor --config ./camera.toml`. Stop any other camera application first
5. For a foreground check, set `rtsp_address` and `onvif_address` to loopback in the config,
   then run `tethercam run --config ./camera.toml`. Check live state with
   `tethercam status --config ./camera.toml`, or use HTTP Digest credentials to read
   `/tethercam/status` on port 8080 and `/onvif/snapshot/main`; use a player's authentication
   prompt for `/live/main` on RTSP port 8554. Do not put credentials in URLs. `waiting` means
   the first frame is not ready; check the log for `camera_open_failed` or `camera_disconnected`.
   An absent camera need not log an open error. Stop with SIGTERM or Ctrl-C and wait for cleanup
   before running `probe` or `doctor` again
6. To serve other hosts, set the listener addresses to the intended network address or the
   generated wildcard defaults and restart. Restrict network access with a firewall. Discovery
   does not cross VLANs; add by address where needed. On a multi-homed host with overlapping
   subnets, discovery infers the reply address from the sender's subnet (without `IP_PKTINFO`)
   and can advertise the wrong `XAddrs`; set `interface` to the intended OS interface or add
   directly by IP (see [`README.md`](../README.md#commands))
7. Install a system or user service as below, then consult [UniFi Protect](unifi-protect.md)
   and [Home Assistant](home-assistant.md)

## Service

See [`service.md`](service.md) before installing: installation starts the service and can open
the camera. Stop the foreground process first. The system service uses
`/var/lib/tethercam/config.toml`; the user service uses `~/.config/tethercam/config.toml`.
Neither uses `./camera.toml`. Prepare the fixed path or move an existing protected config there
while stopped to preserve credentials and identity. For system migration, follow the ownership
requirements in [`service.md`](service.md). Carry over or reapply the intended listener addresses
before installing: a fresh service config uses wildcard defaults.

- System: install a durable binary under `/usr` or `/opt`; substitute its actual absolute path
  for `/usr/local/bin/tethercam` in the commands below. If you copied `docs/70-tethercam.rules`
  into `/etc/udev/rules.d/70-tethercam.rules` in step 2, remove any conflicting manual file and
  reload udev before running `service install`. Never remove or overwrite a rule already managed by
  the system service. Then run `sudo /usr/local/bin/tethercam service install`.
  The installer manages its account and rule. Replug after installation. Status:
  `sudo /usr/local/bin/tethercam service status`
- User: after provisioning USB access, run `tethercam service install --user` and
  `tethercam service status --user`. A user bus is required; logout normally stops it unless an
  administrator enables lingering

See [`service.md`](service.md) for credential retrieval, uninstall and shutdown details.
Stopping waits for camera cleanup and may take indefinitely if a process wedges.
