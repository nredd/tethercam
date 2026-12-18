# Per-vendor PTP support matrix and caveats

This document records the exact implementation, simulator coverage, and hardware verification status for every camera protocol module and transport source in `tethercam`.

> [!IMPORTANT]
> Only the Sony A7 III (`ILCE-7M3`, `Protocol::V200`) has been exercised against physical camera hardware in this repository. All Sony `V300`, Canon EOS, Nikon, Fujifilm X-series, and V4L2/UVC paths are protocol-implemented and verified only against in-memory simulators, loopback drivers (`v4l2loopback`), and unit/property tests.

## Protocol & transport verification matrix

| Vendor / Family | Module | Protocol implementation | Simulator coverage | Live hardware verification | `CameraSource` / CLI wiring |
| :--- | :--- | :--- | :--- | :--- | :--- |
| Sony Alpha (`V200`: `ILCE-7M3`) | `tethercam::sony` | `SDIO` handshake (`V200`/`V300` fallback), property table, live view, still capture (`0xD213`/`0xD215`), battery | `transport::sim::sony` (`SonySimConfig::default()`) | **Verified** on Linux (`nusb` + `systemd`) and macOS (`ImageCaptureCore` single observation; see `README.md`) | **Wired** via `SonySource` and `tethercam` CLI |
| Sony Alpha / FX (`V300`: `ILCE-7M4` / `A7 IV`, `ZV-E10`, `ILCE-6700` / `A6700`, `ILME-FX30` / `FX30`) | `tethercam::sony` | `V300` dual-list enumerations, `PropertyAccess` (`0`/`1`/`2`), `0xD0DB`/`0xD0DF` silent shooting, USB-PD capability/status (`UsbPowerStatus`), `0xD204`/`0xD205` battery fallback, `parse_v300_live_view_header` | `transport::sim::sony` (`ilce_7m4`, `zv_e10`, `ilce_6700`, `ilme_fx30`) | **Not verified** on physical hardware | **Wired** via `SonySource` for shared live view; `V300` `usb_power_status()` / `silent_shooting()` / `parse_v300_live_view_header()` are `SonyCamera` / module APIs not yet surfaced in `CameraSource` |
| Canon EOS (`EOS` vendor `0x04A9`, `0x91xx` operations) | `tethercam::canon` | Session open, `SetRemoteMode` / `SetEventMode`, `GetEventData` (`0x9116`) parser, `GetViewFinderData` (`0x9153`), still capture (`RemoteReleaseOn`/`Off` `0x9128`/`0x9129` or `RemoteRelease` `0x910F` + `GetObject` `0x1009` + `TransferComplete`/`CancelTransfer`), properties `0xD111` (`BATTERY_LEVEL`), `0xD1B0` (`EVF_OUTPUT_DEVICE`), `0xD1B1` (`EVF_MODE`) | `tethercam::canon::sim::SimCanonSession` (`src/canon/sim.rs`) | **Not verified** on physical hardware | **Wired** via `UsbPtpSource` (`src/supervisor/vendor_source.rs`) and `tethercam` CLI (`usb` backend, `0x04A9` + `(6,1,1)`) |
| Nikon (`0x04B0`, `0x90xx` / `0x92xx` operations) | `tethercam::nikon` | `StartLiveView` (`0x9201`), `EndLiveView` (`0x9202`), `GetLiveViewImg` (`0x9203`, bounded `SOI` scan up to 4 KiB), `GetEvent` (`0x90C7`), `InitiateCaptureRecInSdram` (`0x90C0`), `GetDevicePropValue` (`0x1015`) for live-view prohibition and battery | `tethercam::nikon::sim::SimNikonSession` (`src/nikon/sim.rs`) | **Not verified** on physical hardware | **Wired** via `UsbPtpSource` (`src/supervisor/vendor_source.rs`) and `tethercam` CLI (`usb` backend, `0x04B0` + `(6,1,1)`) |
| Fujifilm X-series (`0x04CB`) | `tethercam::fujifilm` | `GetDeviceInfo`, `GetDevicePropDesc` (`0x1014`) / `GetDevicePropValue` (`0x1015`) / `SetDevicePropValue` (`0x1016`), `0xD215` (`USB_MODE`), `0xD21C` (`TETHER_MODE`), `0xD212` (`CAPTURE_STATE`), `0x5001` (`BATTERY_LEVEL`), live view via `GetThumb` (`0x100A`) / `GetObject` (`0x1009`) on `0x80000001`, `InitiateCapture` (`0x100E`), standard PTP events (`0x4002`/`0x4006`/`0x4009`/`0x400D`) | `tethercam::fujifilm::sim::SimFujifilmSession` (`src/fujifilm/sim.rs`) | **Not verified** on physical hardware | **Wired** via `UsbPtpSource` (`src/supervisor/vendor_source.rs`) and `tethercam` CLI (`usb` backend, `0x04CB` + `(6,1,1)`) |
| V4L2 / UVC webcam fallback | `tethercam::transport::v4l2` | Native Linux `uvcvideo` `mmap` leaf (`NativeV4l2Bus` / `NativeV4l2Device` / `NativeV4l2Stream`), `V4l2Bus` / `V4l2Device` / `V4l2Stream` traits, sysfs topology reader, mode/FPS negotiation, framing (`V4l2Camera`) | `tethercam::transport::v4l2::SimV4l2Bus` + `v4l2loopback` Linux CI (`tests/v4l2_emulated.rs`) | **Not verified** on physical hardware (e.g. Logitech Brio 4K) | **Wired** via `V4l2Source` and `tethercam` CLI (`cameras`, `probe`, `doctor`, `run`, plus cross-platform `--simulate JPEG`) |

## Sony `V200` and `V300` details

### Handshake & USB PID handling

- Sony USB devices are matched in `tethercam::transport::usb::camera::classify` by Sony vendor ID (`0x054c`) plus either a known Sony mode PID (`0x0c34` `Mode::PcRemote`, `0x0c03` `Mode::Mtp`, `0x0c02` `Mode::MassStorage`) or an unrecognized PID (`Mode::Other(pid)`) that exposes a USB `STILL_IMAGE` interface (`(6, 1, 1)`). Newer `V300` bodies (such as `ILCE-7M4`, `ZV-E10`, `ILCE-6700`, `ILME-FX30`) present model-specific PIDs classified as `Mode::Other(pid)` and are accepted into the same PC Remote handshake path.
- `SonyCamera::run` negotiates `Protocol::V300` first (unless overridden by `Quirks`) and falls back to `Protocol::V200` once if the body refuses, stalls, or times out.
- `ILCE-7M4` (`A7 IV`) and `ZV-E10` carry `extra_live_view_wait: 1s` on top of the default `2.5s` warm-up budget (total `3.5s`).

### `V300` property table & access quirks

- **Dual enumeration form:** `V300` `SDIOGetAllExtDevicePropInfo` streams report two enumeration lists (`settable` values followed by `reported` values). A `V300` body can expose a populated `reported` list alongside an empty `settable` list when a control is read-only or contextually locked.
- **Tri-state `enabled` byte (`PropertyAccess`):** Besides `0` (`Disabled`) and `1` (`ReadWrite`, when `get_set == 1`), `V300` firmware emits `2` (`DisplayOnly`) even when `get_set == 1`. `PropertyTable::host_priority_value` skips `DisplayOnly`, `Disabled`, and `settable`-excluded `PRIORITY_MODE` (`0xD25A`) entries, and `SonyCamera::set_property` rejects non-writable properties with `SonyError::NotWritable` before issuing `SDIOSetExtDevicePropValue` (`0x9205`).
- **Total live-view header parser:** `parse_v300_live_view_header` validates the 16-byte Sony live-view payload header (JPEG offset/size and trailing focus-frame block bounds when `focus_size > 0`) without panicking on arbitrary bytes.

### USB-PD power delivery (`UsbPowerStatus`)

- **Model capability:** `ILCE-7M4` / `A7 IV`, `ILCE-6700` / `A6700`, and `ILME-FX30` / `FX30` set `Quirks::usb_pd_capable = true`; `ILCE-7M3` (`V200`) and the first-generation `ZV-E10` set `usb_pd_capable = false`.
- **Detected properties:** `SonyCamera::usb_power_status()` inspects `Quirks::usb_pd_capable` alongside `POWER_SOURCE` (`0xD03A`), `USB_POWER_SUPPLY` (`0xD150`, including `PropertyAccess` via `usb_power_supply_access`), `CAMERA_POWER_STATUS` (`0xE0AF`), `BATTERY_LEVEL_INDICATOR` (`0xD20E`), and `BATTERY_REMAINING` (`0xD218`) (falling back to `TOTAL_BATTERY_LEVEL_INDICATOR` `0xD205` / `TOTAL_BATTERY_REMAINING` `0xD204` when `0xD20E` / `0xD218` are disabled, absent, or `-1`).
- **Important caveats:**
  - On Sony USB PTP (`0xD20E`), battery level indicator codes `0x0B..=0x10` report USB bus power for both standard 5 V USB and USB-PD (`0x10` = bus-power only, no battery). `UsbPowerStatus::is_usb_pd_active()` therefore reports `usb_pd_capable && usb_power_active` rather than claiming electrical wattage negotiation from PTP alone.
  - Because `0xD150` (`USB_POWER_SUPPLY`) enum integer assignments are not yet verified against a physical `V300` trace, `UsbPowerStatus` exposes the raw `Option<u8>` value and `usb_power_supply_access` (`Option<PropertyAccess>`) for safe inspection instead of issuing unverified writes.

### Silent shooting (`SilentShooting` / `set_silent_shooting`)

- **Detected properties:**
  - `SILENT_MODE` (`0xD0DB`, `UInt8`: `1` = Off, `2` = On)
  - `SHUTTER_TYPE` (`0xD0DF`, `UInt8`: `1` = Auto, `2` = Mechanical, `3` = Electronic)
- **Safe reporting & control:** `SonyCamera::silent_shooting()` reports both raw values, current enabled/electronic status, and whether either property is currently writable (`get_set == 1 && enabled == 1`), returning `None` if neither property is exposed or if cached silent-shooting state was invalidated after a failed `set_silent_shooting` until a subsequent refresh succeeds. `SonyCamera::set_silent_shooting(enable)` refreshes the table and plans writes to exposed properties among `SILENT_MODE` (`2` On / `1` Off) and `SHUTTER_TYPE` (`3` Electronic / `2` Mechanical) that differ from the target, refusing the plan if any differing property is not writable or disallows its target via `SonyForm::allows_set` (excluding disabled properties and non-conflicting `SHUTTER_TYPE` `Auto`, returning `SonyError::ValueNotAllowed` if the body's `settable` form omits the target value, `SonyError::NotWritable`, or `SonyError::UnknownProperty`). Writes are sequential, not atomic: an error can leave an earlier write applied. A write failure or failed refresh invalidates cached silent-shooting state (`silent_shooting()` returns `None` while `PropertyTable` stays intact) until a subsequent refresh succeeds; a later `set_silent_shooting` refreshes before planning. A completed sequence returns `SonyError::SilentStateUnconfirmed` unless the refreshed state confirms the request.
- **Caveat:** `SonySource` (`src/supervisor/sony_source.rs`) does not automatically toggle silent shooting during stream startup; it remains an explicit `SonyCamera` control pending live `V300` confirmation.

## Remaining protocol & verification caveats

1. **Canon EOS gaps:** `KeepDeviceOn` (`0x911D`) keepalive polling, model-specific Canon preparation paths, and `ImageCaptureCore` (`icc` backend) multi-vendor routing remain open; `UsbPtpSource` currently wires Canon, Nikon, and Fujifilm on the native `usb` (`nusb`) backend.
2. **USB VID / MTP alias handling:** `transport::usb::camera::classify` recognizes Sony (`0x054c`), Canon (`0x04a9`), Nikon (`0x04b0`), and Fujifilm (`0x04cb`) devices exposing a `STILL_IMAGE` `(6, 1, 1)` interface (or known Sony PIDs), while the `canon`, `nikon`, and `fujifilm` protocol modules still require their vendor PTP extension namespace (`0x0000000B`, `0x0000000A`, `0x0000000E`) and reject Microsoft/MTP aliases with `IdentityUnverified`.
3. **Live hardware verification required:** Every model listed as **Not verified** above relies on protocol references and synthetic simulator models. Physical hardware runs (capture traces, event timing, property `enabled` semantics, and USB-PD enum verification) remain open before claiming hardware support in `README.md`.
