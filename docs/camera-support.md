# Per-vendor PTP support matrix and caveats

This document records the exact implementation, simulator coverage, and hardware verification status for every camera protocol module and streaming source in `tethercam`.

> [!IMPORTANT]
> Only the Sony A7 III (`ILCE-7M3`, `Protocol::V200`) has been exercised against physical camera hardware in this repository. All Sony `V300`, Canon EOS, Nikon, Fujifilm X-series, and V4L2/UVC paths are protocol-implemented and verified only against in-memory simulators (`tethercam::transport::sim`) and unit/property tests.

## Protocol & transport verification matrix

| Vendor / Family | Module | Protocol implementation | Simulator coverage | Live hardware verification | `CameraSource` / CLI wiring |
| :--- | :--- | :--- | :--- | :--- | :--- |
| Sony Alpha (`V200`: `ILCE-7M3`) | `tethercam::sony` | `SDIO` handshake (`V200`/`V300` fallback), property table, live view, still capture (`0xD213`/`0xD215`), battery | `transport::sim::sony` (`default()` / `ilce_7m3`) | **Verified** on Linux (`nusb` + `systemd`) and macOS (`ImageCaptureCore` single observation; see `README.md`) | **Wired** via `SonySource` and `tethercam` CLI |
| Sony Alpha / FX (`V300`: `ILCE-7M4` / `A7 IV`, `ZV-E10`, `ILCE-6700` / `A6700`, `ILME-FX30` / `FX30`) | `tethercam::sony` | `V300` dual-list enumerations, `PropertyAccess` (`0`/`1`/`2`), `0xD0DB`/`0xD0DF` silent shooting, USB-PD capability/status (`UsbPowerStatus`), `0xD204`/`0xD205` battery fallback, `parse_v300_live_view_header` | `transport::sim::sony` (`ilce_7m4`, `zv_e10`, `ilce_6700`, `ilme_fx30`) | **Not verified** on physical hardware | **Wired** via `SonySource` for shared live view; V300 `usb_power_status()` / `silent_shooting()` / `parse_v300_live_view_header()` are `SonyCamera` / module APIs not yet surfaced in `CameraSource` |
| Canon EOS (`EOS` vendor `0x04a9`, `0x91xx` operations) | `tethercam::canon` | Session open, `SetRemoteMode` / `SetEventMode`, `GetEvent` parser (`0xC1xx`), `GetViewFinderData` (`0x9153`), properties (`EvfMode`, `EvfOutputDevice`, aperture/shutter/ISO/battery) | `transport::sim::canon` | **Not verified** on physical hardware | **Not wired**; protocol library only |
| Nikon (`0x04b0`, `0x90xx` / `0x92xx` operations) | `tethercam::nikon` | `StartLiveView` (`0x9201`), `EndLiveView` (`0x9202`), `GetLiveViewImage` (`0x9203`, header size heuristic + JPEG SOI scan), `GetEvent` (`0x90C7`), `InitiateCaptureRecInSdram` (`0x90C0`), `GetDevicePropDesc` / `SetDevicePropValue`, USB warm-up quirks | `transport::sim::nikon` | **Not verified** on physical hardware | **Not wired**; protocol library only |
| Fujifilm X-series (`0x04cb`, `0x90xx` / `0xD2xx` operations) | `tethercam::fujifilm` | `GetDeviceInfo`, `GetDevicePropDesc` / `SetDevicePropValue`, live view stream object (`0x80000001` / `0xD212`), JPEG live-view frame extraction, `GetEvent` (`0x902C`), still capture in SDRAM (`0x9021` / `0x9026`) | `transport::sim::fujifilm` | **Not verified** on physical hardware | **Not wired**; protocol library only |
| V4L2 / UVC webcam fallback | `tethercam::v4l2` | Capture source framing for local/UVC video devices | `transport::sim::v4l2` (`V4l2Simulator`) | **Not verified** on physical hardware | **Not wired** into the USB PTP selection flow (`transport::usb::camera` discovers Sony USB VID `0x054c` only) |

## Sony `V200` and `V300` details

### Handshake & USB PID handling

- Every USB-connected Sony camera is matched by Sony vendor ID (`0x054c`) and a PTP `STILL_IMAGE` interface (`(6, 1, 1)`) in `tethercam::transport::usb::camera::classify`. Legacy Sony bodies use PID `0x0c34` (`Mode::PcControl`); newer `V300` bodies (such as `ILCE-7M4`, `ZV-E10`, `ILCE-6700`, `ILME-FX30`) present model-specific PIDs classified as `Mode::Other(pid)` and are accepted into the same PC Remote handshake path.
- `SonyCamera::run` negotiates `Protocol::V300` first (unless overridden by `Quirks`) and falls back to `Protocol::V200` once if the body refuses, stalls, or times out.
- `ILCE-7M4` (`A7 IV`) and `ZV-E10` carry `extra_live_view_wait: 1s` on top of the default `2.5s` warm-up budget (total `3.5s`).

### `V300` property table & access quirks

- **Dual enumeration form:** `V300` `SDIOGetAllExtDevicePropInfo` streams report two enumeration lists (`settable` values followed by `reported` values). A `V300` body can expose a populated `reported` list alongside an empty `settable` list when a control is read-only or contextually locked.
- **Tri-state `enabled` byte (`PropertyAccess`):** Besides `0` (`Disabled`) and `1` (`ReadWrite`), `V300` firmware emits `2` (`DisplayOnly`) even when `get_set == 1`. `PropertyTable::host_priority_value` skips `DisplayOnly` `PRIORITY_MODE` (`0xD20C`) entries, and `SonyCamera::set_property` rejects non-writable properties with `SonyError::PropertyNotWritable` before issuing `SDIOSetExtDevicePropInfo`.
- **Total live-view header parser:** `parse_v300_live_view_header` validates the 16-byte Sony live-view payload header (JPEG offset/size and optional trailing focus-frame block bounds when `focus_frame_size > 0`) without panicking on arbitrary bytes.

### USB-PD power delivery (`UsbPowerStatus`)

- **Model capability:** `ILCE-7M4` / `A7 IV`, `ILCE-6700` / `A6700`, and `ILME-FX30` / `FX30` set `Quirks::usb_pd_capable = true`; `ILCE-7M3` (`V200`) and the first-generation `ZV-E10` set `usb_pd_capable = false`.
- **Detected properties:** `SonyCamera::usb_power_status()` inspects `Quirks::usb_pd_capable` alongside `POWER_SOURCE` (`0xD03A`), `USB_POWER_SUPPLY` (`0xD150`, including whether `enabled == 1`), `CAMERA_POWER_STATUS` (`0xE0AF`), `BATTERY_LEVEL` (`0xD20E`), and `BATTERY_REMAINING` (`0xD218`) (falling back to `TOTAL_BATTERY_LEVEL_INDICATOR` `0xD205` / `TOTAL_BATTERY_REMAINING` `0xD204` when `0xD20E` / `0xD218` are disabled).
- **Important caveats:**
  - On Sony USB PTP (`0xD20E`), battery level indicator codes `0x0B..=0x10` report USB bus power for both standard 5 V USB and USB-PD (`0x10` = bus-power only, no battery). `UsbPowerStatus::is_usb_pd_active()` therefore reports `usb_pd_capable && usb_power_active` rather than claiming electrical wattage negotiation from PTP alone.
  - Because `0xD150` (`USB_POWER_SUPPLY`) enum integer assignments are not yet verified against a physical `V300` trace, `UsbPowerStatus` exposes the raw `Option<u8>` value and `usb_power_supply_access` (`Option<PropertyAccess>`) for safe inspection instead of issuing unverified writes.

### Silent shooting (`SilentShooting` / `set_silent_shooting`)

- **Detected properties:**
  - `SILENT_MODE` (`0xD0DB`, `UInt8`: `1` = Off, `2` = On)
  - `SHUTTER_TYPE` (`0xD0DF`, `UInt8`: `1` = Auto, `2` = Mechanical, `3` = Electronic)
- **Safe reporting & control:** `SonyCamera::silent_shooting()` reports both raw values, current enabled/electronic status, and whether either property is currently writable (`PropertyAccess::ReadWrite`). `SonyCamera::set_silent_shooting(enabled)` prefers `SILENT_MODE` when writable (`1`/`2`), falls back to `SHUTTER_TYPE` (`3` Electronic / `1` Auto) when `SILENT_MODE` is absent or not writable, checks `SonyForm::allows_set` (returning `SonyError::ValueNotAllowed` if the body's `settable` form omits the target value), and returns `SonyError::PropertyNotWritable` or `SonyError::MissingProperty` when control is unavailable.
- **Caveat:** `SonySource` (`src/supervisor/sony_source.rs`) does not automatically toggle silent shooting during stream startup; it remains an explicit `SonyCamera` control pending live `V300` confirmation.

## Remaining `CameraSource` wiring & protocol caveats

1. **Multi-vendor `CameraSource` wiring is deferred:** `src/supervisor/source.rs`, `src/supervisor/actor.rs`, and `src/supervisor/sony_source.rs` only connect `SonySource`. `tethercam::canon`, `tethercam::nikon`, and `tethercam::fujifilm` are standalone protocol libraries not yet selectable from CLI/config or `CameraSource`.
2. **USB transport discovery is Sony-only:** `src/transport/usb/camera.rs` filters USB devices to Sony vendor ID `0x054c`. Adding Canon (`0x04a9`), Nikon (`0x04b0`), or Fujifilm (`0x04cb`) hardware discovery requires per-vendor classification rules and mode guards.
3. **Canon EOS gaps:** Still capture (shutter trigger + image transfer) and model-specific preparation paths (such as `KeepDeviceOn` polling) are not implemented yet in `tethercam::canon`.
4. **Live hardware verification required:** Every model listed as **Not verified** above relies on protocol references and synthetic simulator models in `src/transport/sim/`. Physical hardware runs (capture traces, event timing, property `enabled` semantics, and USB-PD enum verification) remain open before claiming hardware support in `README.md`.
