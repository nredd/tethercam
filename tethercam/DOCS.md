# tethercam Home Assistant App / Add-on

Runs `tethercam` directly from a distroless multi-arch OCI image (`ghcr.io/nredd/tethercam`, built
with default Cargo features: Sony, Canon, Nikon, Fujifilm, and UVC camera support without
`detect-onnx` or `mqtt-tls`) with USB (`usb: true`), V4L2 (`video: true`), `udev: true`, and
`host_network: true`.

## Before starting

Releases promote each verified image digest to `ghcr.io/nredd/tethercam:<version>` under serialized
release concurrency, with pre-promotion absence checks, post-promotion digest verification, GitHub
Sigstore build provenance attestation, and the pinned digest recorded in `OCI-DIGEST.txt` on the
immutable GitHub Release. GHCR does not enforce registry-level immutable tags, so verify provenance
by digest (comparing against `OCI-DIGEST.txt` from the GitHub Release) rather than trusting a
mutable tag alone:

```sh
gh attestation verify "oci://$(tr -d '\r\n' < OCI-DIGEST.txt)" \
  --repo nredd/tethercam \
  --signer-workflow nredd/tethercam/.github/workflows/release.yml \
  --source-digest <commit-sha>
```

The app mounts its config directory read-only (`addon_config:ro`). `tethercam` has no default
credentials and no shell entrypoint. Install the app but do not start it yet. On a separate trusted
Linux machine, use a matching release binary to generate a new configuration in a private directory.
Keep the printed credentials secret and preserve the config for future restarts:

```sh
umask 077
mkdir -m 700 tethercam-config
tethercam setup --config "$PWD/tethercam-config/tethercam.toml"
```

Use a trusted Home Assistant file-access app with write access to all app configs to transfer the
file securely into `/app_configs/<slug>/tethercam.toml`, where `<slug>` is the installed app's
Supervisor slug. Current official Terminal & SSH and Samba share apps use `all_app_configs:rw`;
older apps using `all_addon_configs:rw` mount the same folder at `/addon_configs` instead. These
paths are *inside the file-access app*, not Docker host bind sources. Ensure the file is private
during transfer, not only afterward. With an authorized terminal app exposing the current mapping,
replace `<slug>` with the installed app's slug and verify and, if necessary, set the file mode:

```sh
chmod 600 /app_configs/<slug>/tethercam.toml
stat -c '%a %U %G' /app_configs/<slug>/tethercam.toml
```

The image runs as root, which must be able to traverse the mapped directory and read the file.
Restrict access to the file-access app and its network transport; anyone with access to this
directory can read the camera credentials. Protect or remove the temporary source copy and any
transfer copies when no longer needed.
Start the app only after provisioning. It fails closed if the config is missing or group/other
readable. This procedure has not yet been validated on a fresh HAOS installation. See Home
Assistant's [app configuration mapping documentation](https://developers.home-assistant.io/blog/2023/11/06/public-addon-config/).

## Camera and network

- For Sony Alpha cameras, use **PC Remote** mode (`USB Power Supply = On`). For Canon, Nikon, and
  Fujifilm bodies, use PTP/tethered control mode; UVC webcams are supported through V4L2.
- Host networking exposes TCP `8080` (ONVIF + `/tethercam/status`), TCP `8554` (RTSP), and UDP
  `3702` (WS-Discovery multicast).
- Add the camera in Home Assistant (**Settings** -> **Devices & services** -> **Add integration**
  -> **ONVIF**) using your host's address (e.g. `192.0.2.10`), port `8080`, and the generated
  credentials.

See [`docs/home-assistant.md`](https://github.com/nredd/tethercam/blob/main/docs/home-assistant.md)
for full details and status sensor setup.
