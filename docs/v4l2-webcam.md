# Linux V4L2 / UVC webcams, HDMI capture dongles, and native-UVC cameras

`tethercam` supports Linux `Video4Linux2` (`V4L2`, `uvcvideo` `mmap` streaming) alongside Sony USB
PTP (`camera_backend = "usb"`). `tethercam`'s own `v4l2::native` leaf is `#![forbid(unsafe_code)]`,
wrapping the pure-Rust zero-`bindgen` `tethercam-linux-video-core` crate (aliased as
`linux-video-core`, which encapsulates internal
`unsafe` for `ioctl` and `mmap`). This enables:

- **USB UVC webcams**: Logitech Brio 4K (`046d:085e`, RGB and 850 nm Windows Hello IR), C920 /
  C922 / C930e / StreamCam, Anker, Razer, Insta360 Link.
- **USB-HDMI capture dongles**: MacroSilicon `MS2109` / `MS2130`, Elgato Cam Link 4K (converting
  any clean-HDMI camera or video feed into an authenticated ONVIF + RTSP camera).
- **Native-UVC mirrorless bodies**: Sony A7 IV / ZV-E10 / A6700 / FX30, Fujifilm X-S10 / X-T5,
  Canon EOS R50 / R8 / R6 II over USB-C in UVC streaming mode.

V4L2 audio interfaces (such as Logitech Brio's dual built-in `snd-usb-audio` microphones) are
never opened by `tethercam`.

## Quick start (Linux)

1. List visible V4L2 capture nodes (metadata-only companion nodes like `/dev/video1` and
   `/dev/video3` are automatically filtered out; raw USB serials are never printed):

   ```sh
   tethercam cameras --backend v4l2
   ```

   If a listed capture node cannot be opened or queried for stream formats, it is shown as
   `stream=unknown (<tag>)` with a sanitized cause (`permission_denied`, `busy`, `disconnected`, or
   `unreadable`); if enumeration skips inaccessible `/dev/video*` nodes, a trailing note reports
   the same tag and prompts you to check `/dev/video*` permissions or whether another process holds
   the device.

2. Create a configuration if you do not have one yet (`tethercam setup`), then set
   `camera_backend = "v4l2"` and optional `[camera]` selectors in `config.toml`:

   ```toml
   camera_backend = "v4l2"

   [camera]
   vendor_id = "046d"
   product_id = "085e"
   usb_port = "1-2"
   # Optional: match by exact USB serial (redacted in logs/Debug, never printed):
   # serial = "BRIO-SYNTH-0001"
   # Optional: pin an explicit node path (prefer vendor_id/product_id/usb_port across replugs):
   # device_path = "/dev/video0"
   stream = "rgb"          # "rgb" (default) or "ir" (850 nm monochrome IR)
   pixel_format = "auto"   # "auto" (default), "mjpeg", "yuyv", "nv12", or "grey"
   # Optional requested capture dimensions (even, 160..=8192):
   width = 1280
   height = 720
   idle_streaming = "stop" # "stop" (default, STREAMOFF + close fd) or "keep_warm"
   # Optional Logitech Brio 4K / UVC XU hardware presets (applied on open and idle resume):
   # fov_degrees = 78      # 65, 78, or 90 (Logitech Brio 4K 046d:085e / 046d:086b only)
   # hdr = true            # BACKLIGHT_COMPENSATION on Brio 4K, else MSXU_CONTROL_VIDEO_HDR
   # ir_emitter = "auto"   # "auto", "on", or "off" (MSXU_IR_TORCH / MSXU_FACE_AUTHENTICATION)

   [streams]
   frame_rate = 15
   bitrate = 2000000
   h264 = true
   mjpeg = true
   # Optional downscale ceiling (320..=2040 even with mjpeg = true; 320..=4096 when mjpeg = false):
   # max_width = 1920
   # max_height = 1080
   ```

3. Verify the camera and first frame before running:

   ```sh
   tethercam probe --config /path/to/config.toml
   tethercam doctor --config /path/to/config.toml
   tethercam run --config /path/to/config.toml
   ```

### Idle streaming

By default `camera.idle_streaming = "stop"` issues `STREAMOFF`, unmaps buffers, and closes the
`/dev/videoN` descriptor while no RTSP clients are playing; `camera.idle_streaming = "keep_warm"`
keeps the stream active and drains stale buffers between viewers. When `detect.enabled = true` and
`detect.capture_when_idle = true` are both set, V4L2 automatically promotes idle behavior to
`keep_warm` so idle detection drains stale buffers without thrashing `STREAMON`/`STREAMOFF` and
closing/reopening the device on every sample tick.

## Logitech Brio 4K (`046d:085e`) notes

- **Four `/dev/video*` nodes:** Brio exposes RGB capture (`/dev/video0`), RGB `V4L2_CAP_META_CAPTURE`
  metadata (`/dev/video1`), 850 nm IR capture (`/dev/video2`, `340x340@30 GREY`), and IR metadata
  (`/dev/video3`). `tethercam` filters strictly by `v4l2_capability.device_caps`
  (`VIDEO_CAPTURE | STREAMING`) so metadata nodes are never opened.
- **USB 2.0 vs USB 3.0 modes:** Over USB 2.0, Brio caps uncompressed `YUYV` to `10 fps` at
  `1280x720` and `5 fps` at `1920x1080`, while `MJPG` sustains `30/60 fps`. With
  `pixel_format = "auto"`, the negotiator accounts for `streams.frame_rate` and selects `MJPG`
  on USB 2.0 rather than falling into a 5 fps `YUYV` mode. Over USB 3.0 (`SuperSpeed`), `NV12`
  up to `1920x1080@30` and `MJPG` up to `3840x2160@30` are available.
- **RFC 2435 MJPEG compatibility:** Brio `MJPG` frames carry 3 `DQT` tables, `DRI` restart markers,
  and 4:2:2 subsampling (and `1920x1080`, `3840x2160`, and `340x340` IR violate RFC 2435
  passthrough rules). For JPEGs with RFC 2435-compatible dimensions, `tethercam` automatically
  re-encodes unsupported layouts as baseline 4:2:0 JPEGs. With `mjpeg = true`, unaligned or
  oversized JPEGs require explicit `streams.max_width` and `streams.max_height` bounds; for example,
  use `1920` and `1080` for 1080p or 4K input. Raw payloads automatically align (`340x340` IR ->
  `336x336` when `mjpeg = true`; native `340x340` when `mjpeg = false`).
- **IR night-vision stream (`stream = "ir"`):** Set `stream = "ir"` under `[camera]` to capture the
  `340x340 GREY` 850 nm infrared sensor. If running both RGB and IR from the same Brio 4K on one
  host, run two `tethercam` instances with distinct config files, ports, and `endpoint_uuid`s
  (one `stream = "rgb"`, one `stream = "ir"`).
- **USB autosuspend:** Kernel USB autosuspend (`power/control = auto`) can stall Logitech Brio 4K
  when resuming from `idle_streaming = "stop"`. `tethercam service install` installs a udev rule
  disabling USB autosuspend for `046d:085e` and `046d:086b`.
- **Clean disconnect and hot-replug:** On `ENODEV`, `POLLERR`, or `POLLHUP`, `tethercam`
  immediately executes `STREAMOFF`, unmaps buffers, and closes the file descriptor so replugging
  the camera does not drift `/dev/videoN` indices.
- **Transient error buffer tolerance:** During startup or isochronous glitches, up to
  `MAX_CONSECUTIVE_ERROR_BUFFERS` (`8`) consecutive dequeued buffers flagged with
  `V4L2_BUF_FLAG_ERROR` are dropped (logging at `debug`) and retried; any clean frame resets the
  counter, and a 9th consecutive error buffer fails closed with `V4l2Error::InvalidFrame`.
- **Hardware presets (`fov_degrees`, `hdr`, `ir_emitter`):** All three keys under `[camera]` are
  valid only with `camera_backend = "v4l2"` and are applied on open and on resume after
  `idle_streaming = "stop"` through allowlisted controls (never exposing raw `UVCIOC_CTRL_QUERY`
  over config, CLI, or network interfaces):
  - `fov_degrees`: `65`, `78`, or `90` (wire bytes `0x02`, `0x01`, `0x00` on Logitech Brio
    video-pipe XU GUID `49e40215-f434-47fe-b158-0e885023e51b` selector `0x05`). Ignored with a
    warning on non-Brio devices (`046d:085e` / `046d:086b` only).
  - `hdr`: `true` or `false`. Uses standard `V4L2_CID_BACKLIGHT_COMPENSATION` (`0x0098091c`) on
    Brio 4K when writable over `0..=1`, else falls back to `MS_CAMERA_CONTROL_XU`
    (`0f3f95dc-2632-4c4e-92c9-a04782f43bc8`) `MSXU_CONTROL_VIDEO_HDR` (`0x0d`). Ignored with a
    warning when unsupported.
  - `ir_emitter`: `"auto"`, `"on"`, or `"off"`. Prefers `MSXU_CONTROL_IR_TORCH` (`0x0a`), falling
    back to `MSXU_CONTROL_FACE_AUTHENTICATION` (`0x06`). Only sends `SET_CUR` for modes advertised
    in `GET_MAX`; on live Logitech Brio 4K firmware reporting `D1` only in `GET_MAX` (no `D0`),
    `ir_emitter = "off"` logs a warning and leaves the emitter unchanged instead of issuing an
    unsupported write.
  - Any non-disconnect preset failure logs a warning (never serials or secrets) and lets capture
    start normally; `V4l2Error::Disconnected` propagates so hot-unplug handling triggers.

## UVC ONVIF PTZ and Imaging controls

When a V4L2/UVC capture node exposes standard Linux V4L2 controls (`VIDIOC_QUERY_EXT_CTRL`,
`VIDIOC_G_CTRL`, and `VIDIOC_S_CTRL`), `tethercam` automatically wires the 11 supported ONVIF
controls into `/onvif/ptz_service` (`PTZService`) and `/onvif/imaging_service` (`ImagingService`),
retaining `CtrlFlag::Inactive` controls so auto-to-manual transitions can discover them:

- **ONVIF PTZ:** Probes `V4L2_CID_PAN_ABSOLUTE` (`0x009a0908`), `V4L2_CID_TILT_ABSOLUTE`
  (`0x009a0909`), and `V4L2_CID_ZOOM_ABSOLUTE` (`0x009a090d`). `PtzAxes::pan_tilt` requires both
  `PAN_ABSOLUTE` and `TILT_ABSOLUTE` to be writable with `min < max` (paired pan/tilt axis
  availability); `PtzAxes::zoom` requires writable `ZOOM_ABSOLUTE` with `min < max`. Writable axes
  enable ONVIF `GetConfigurationOptions`, `AbsoluteMove`, `RelativeMove`, `GetStatus`, and up to
  `16` session-scoped presets (`GetPresets`, `SetPreset`, `GotoPreset`, `RemovePreset`), linearly
  scaling normalized ONVIF pan/tilt (`-1.0..=1.0`) and zoom (`0.0..=1.0`) coordinates with
  step-aligned `i64` clamping.
- **ONVIF Imaging:** Probes `V4L2_CID_BRIGHTNESS` (`0x00980900`), `V4L2_CID_CONTRAST`
  (`0x00980901`), `V4L2_CID_EXPOSURE_AUTO` (`0x009a0901`, `3` Aperture Priority = `AUTO`, with
  `0` `V4L2_EXPOSURE_AUTO` fallback when `3` is absent, and `1` Manual = `MANUAL`),
  `V4L2_CID_EXPOSURE_ABSOLUTE` (`0x009a0902`, `100 us` ticks clamped into `100.0..=10_000_000.0`
  us), `V4L2_CID_FOCUS_AUTO` (`0x009a090c`), `V4L2_CID_FOCUS_ABSOLUTE` (`0x009a090a`),
  `V4L2_CID_AUTO_WHITE_BALANCE` (`0x0098090c`), and `V4L2_CID_POWER_LINE_FREQUENCY` (`0x00980918`,
  `0` Disabled, `1` 50 Hz, `2` 60 Hz). All settings are validated against advertised
  `ImagingOptions` before any control write is issued; auto-mode switches precede manual value
  writes (omitting `EXPOSURE_ABSOLUTE` / `FOCUS_ABSOLUTE` when switching to `Auto` in the same
  request) so `uvcvideo` accepts combined transitions. Non-fatal driver refusals
  (`PermissionDenied`/`EACCES`, `Busy`, `InvalidInput`/`Other`, such as inactive manual writes while
  auto mode is active) map to ONVIF `Controller` faults without terminating the camera session.
  (`V4L2_CID_SATURATION`, `V4L2_CID_SHARPNESS`, and `V4L2_CID_WHITE_BALANCE_TEMPERATURE` are
  deferred until `onvif::imaging` exposes them.)
- **`idle_streaming = "stop"` compatibility:** Control reads and writes route through the active
  stream when streaming, or re-verify device identity (`serial`, `usb_port`, `vendor_id`,
  `product_id`, `bus_info`) and open a transient `/dev/videoN` descriptor when stopped so ONVIF PTZ
  and imaging updates still work without waking the video stream or touching a hot-swapped device.

## Permissions, `systemd`, and `udev`

`sudo /usr/local/bin/tethercam service install` automatically configures:

- `DeviceAllow=char-video4linux rw` alongside `DeviceAllow=char-usb_device rw` in
  `/etc/systemd/system/tethercam.service` (keeping `DevicePolicy=closed` and `ProtectSystem=strict`).
- `/etc/udev/rules.d/70-tethercam.rules` granting `GROUP="tethercam", MODE="0660", TAG+="uaccess"` on
  `SUBSYSTEM=="video4linux", KERNEL=="video[0-9]*", DRIVERS=="uvcvideo"` (overriding the distro
  default `GROUP="video"` on matched `uvcvideo` nodes) and setting `ATTR{power/control}="on"` for
  Logitech Brio 4K devices (`046d:085e` and `046d:086b`).

Reconnect the camera (or run `sudo udevadm trigger --subsystem-match=video4linux --subsystem-match=usb`)
after installing the rules. For foreground runs without the system service, ensure your user is in
the `tethercam` group (or `video` when the `tethercam` udev rule is not installed).

## Cross-platform simulation without hardware

On Linux or macOS, pass `--simulate JPEG --backend v4l2` (or set `camera_backend = "v4l2"` with
`--simulate JPEG`) to exercise the full `V4l2Source`, mode negotiator, H.264/MJPEG pipeline, and
ONVIF/RTSP servers against the in-memory Logitech Brio 4K USB 2.0 simulator (`RGB` or `IR`):

```sh
tethercam probe --config /path/to/config.toml --simulate frame.jpg --backend v4l2
tethercam doctor --config /path/to/config.toml --simulate frame.jpg --backend v4l2
tethercam run --config /path/to/config.toml --simulate frame.jpg --backend v4l2 --no-discovery
```

Without `--simulate`, `camera_backend = "v4l2"` is supported on Linux only and fails closed on
macOS.
