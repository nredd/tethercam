# tethercam Home Assistant App / Add-on

Runs `tethercam` directly from a distroless multi-arch OCI image (`ghcr.io/nredd/tethercam`, built
with default Cargo features: Sony PTP USB core without `detect-onnx` or `mqtt-tls`) with USB
(`usb: true`), V4L2 (`video: true`), `udev: true`, and `host_network: true`.

## Before starting

`tethercam` has no default credentials and no shell entrypoint. Create `/config/tethercam.toml`
with mode `0600` inside the add-on config directory (`/addon_configs/<hash>_tethercam/tethercam.toml`
on the HAOS host, where `<hash>` is the repository prefix assigned by Supervisor) before starting:

```sh
docker run --rm -v /addon_configs/<hash>_tethercam:/config ghcr.io/nredd/tethercam:<version> setup --config /config/tethercam.toml
```

Always pass `--config /config/tethercam.toml` for manual `docker run` subcommands (`setup`,
`probe`, `doctor`). Save the printed ONVIF/RTSP username and password securely; `tethercam run`
never prints credentials to logs and fails closed if `tethercam.toml` is missing or readable by
group/other.

## Camera and network

- Put a Sony Alpha camera in **PC Remote** mode (`USB Power Supply = On`).
- Live V4L2 capture is not enabled yet; current releases serve Sony PTP USB cameras natively.
- Host networking exposes TCP `8080` (ONVIF + `/tethercam/status`), TCP `8554` (RTSP), and UDP
  `3702` (WS-Discovery multicast).
- Add the camera in Home Assistant (**Settings** -> **Devices & services** -> **Add integration**
  -> **ONVIF**) using your host's address (e.g. `192.0.2.10`), port `8080`, and the generated
  credentials.

See [`docs/home-assistant.md`](https://github.com/nredd/tethercam/blob/main/docs/home-assistant.md)
for full details and status sensor setup.
