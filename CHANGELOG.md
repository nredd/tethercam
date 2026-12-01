# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project follows
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

- Add opt-in MQTT over TLS (`mqtts://`) with exclusive custom CA pinning behind the off-by-default `mqtt-tls` Cargo feature (`tokio-rustls` + `rustls` with `ring` + `tls12` + `webpki-roots`; `tethercam::detect::mqtt_tls`, `MqttTlsConnector`, `MqttTlsConfig`, `MqttTlsError`; shared bounded `O_NOFOLLOW | O_NONBLOCK` regular-file reader in `src/detect/file.rs`; backward-compatible `[mqtt]` `tls`, `ca_cert_path`, and `server_name` config fields with fail-closed validation rejecting TLS-only fields when `tls = false`; fail-fast `RunError::MqttTls` / `RunError::MqttTlsUnavailable` before USB or listeners; TLS `close_notify` flush on graceful MQTT disconnect; written `ring` native-dependency justification in `docs/architecture.md`, license allowances in `deny.toml`, ARM cross-GCC + cross-libc setup in `.github/workflows/cross.yml` and `.github/workflows/release.yml`, and TLS recipes in `docs/detection.md` / `docs/home-assistant.md`) (#163)
- Fall back to the live-view JPEG snapshot path when opt-in full-resolution still capture (`streams.full_resolution_snapshot = true`) fails non-fatally (`SonyError::CaptureUnsupported`, `SonyError::CaptureTimeout`, or RAW-only / non-JPEG `snapshot_image` rejection, such as Movie mode, autofocus miss, RAW-only capture, or bodies without `StillCapture`), logging `snapshot_still_fallback` and incrementing the new relaxed-atomic `snapshots_fallback` counter on `CounterSnapshot`, `/tethercam/status`, and `run_counters` / `run_counters_final` logs while keeping fatal press/release and transport errors session-ending and refusing fallback during shutdown (#165)
- Fix Home Assistant `event.mqtt` discovery payload `"name"` in `tethercam::detect::mqtt::build_ha_discovery_payload` to emit only the class title (`"Person"` / `"Vehicle"`) while keeping `"device.name"` unchanged, avoiding duplicated `"tethercam tethercam Person"` entity names in Home Assistant, and record live hardware verification and `NanoDet-Plus` `rten` benchmarks for Home Assistant OS `18.2` (`event.mqtt` + ONVIF `PullPoint`) and UniFi Protect `7.3.74` (native ONVIF `PullPoint` motion timeline events when adopted with `[events] enabled = true`, with re-adoption guidance) in `docs/detection.md`, `docs/home-assistant.md`, `docs/unifi-protect.md`, and `README.md` (#113)
- Add the sanitized Home Assistant OS `18.2` (`Core 2026.11.1`, `wsdiscovery`) WS-Discovery `Probe` golden fixture (`PROBE_HOME_ASSISTANT`, 666 bytes, `Dialect::Legacy`, `dp0:NetworkVideoTransmitter`, scope `onvif://www.onvif.org/Profile/Streaming`) with parser, `Engine` scope-matching, and loopback multicast round-trip regression tests (`src/onvif/discovery/message.rs`, `src/onvif/discovery/tests.rs`, `tests/discovery_multicast.rs`) (#33)
- Wire local object detection, MQTT 3.1.1, and ONVIF `PullPoint` events into configuration and the supervisor runtime (`[detect]`, `[mqtt]`, and `[events]` in `config.toml`, all disabled by default and backward-compatible with older configs; redacted `mqtt.password`; `Supervisor` latest-frame sampling with `session_gen`/`frame_seq` and opt-in `capture_when_idle`; 1-in-flight `spawn_blocking` `DetectionWorker` with `LifecycleTracker`, non-blocking MQTT + ONVIF fan-out, disconnect `Unavailable` + stale-generation rejection, and shutdown `End { Shutdown }` + MQTT `"offline"`/`DISCONNECT` + `EventBroker::shutdown()` before HTTP join; `samples_processed`, `samples_skipped`, `inference_errors`, `events_emitted`, and `events_dropped` counters on `/tethercam/status` and `run_counters` logs; `docs/detection.md`). Also polish ONVIF Events (`VideoSourceConfigurationToken = "video_source_config_0"`, empty/`xsi:nil="true"` termination time fallback to default TTL) (refs #113)

- Add the opt-in, authenticated ONVIF Events / PullPoint service (`tethercam::onvif::events`, enabled via `OnvifService::with_events`, disabled by default): total `parse_xs_duration`, `EventBroker` with `publish_motion` / `publish_detection_event` / `set_camera_unavailable` / shutdown-safe `Condvar` long-poll wakeups, 128-bit `getrandom` subscription tokens with constant-time lookup and `Debug` redaction (`tests/debug_guard.rs`), bounded limits (8 subscriptions, 64 events/subscription, 4 concurrent long-polls), `GetServiceCapabilities`, `GetEventProperties`, `CreatePullPointSubscription`, `PullMessages`, `Renew`, `Unsubscribe`, `SetSynchronizationPoint`, and `GetCapabilities`/`GetServices` wiring (refs #113)
- Add a `coverage-macos` CI job on `xcode-27` (`make coverage` + `make coverage-report` + artifact upload) and split pure `ImageCaptureCore` mappings, conversions, event draining, and unit tests into `src/transport/icc/native_map.rs` so macOS strictly enforces 100% line/function/region coverage across every macOS-compiled `src/` file while loudly omitting only the two bare hardware leaf adapters (`src/transport/usb/nusb_backend.rs` and `src/transport/icc/native.rs`); Linux CI (`coverage`) remains zero-exclusion, and `.github/rulesets/main.json` plus `tests/repository_policy.rs` now require all 17 checks (#126)
- Deduplicate WS-Discovery UDP sockets in `UdpTransport` per multicast interface (IPv4 address or IPv6 interface index) across bind and rebind, marking all entries sharing a failed key unusable without repeating the OS call, and round-trip the sanitized UniFi Protect `7.3.74` `Probe` over real loopback multicast in `tests/discovery_multicast.rs` (refs #33)
- Bump MSRV (`rust-version` and CI `msrv` job) from Rust `1.90` to `1.94` to support pure-Rust `rten` ONNX inference, add the off-by-default `detect-onnx` feature (`tethercam::detect::onnx`: bounded no-follow model loading, constant-time `SHA-256` verification, bounded `rten` thread pool, and total `NanoDet-Plus` 320/416 and `YOLOX-Nano` 416 decoders), and add the zero-dependency pure-Rust MQTT 3.1.1 client for Home Assistant `event.mqtt` (`tethercam::detect::mqtt`: mandatory redacted credentials, retained availability/LWT and HA discovery, non-retained detection events, bounded non-blocking queue with drop counters, keepalive, and exponential-backoff reconnect). Also remove unused `EndReason::CameraDisconnected` and reject subnormal `std_bgr` values that would overflow `inv_std_bgr` in `LetterboxSpec::new` (refs #113)
- Document the strict ISO 15740 PTP string decoding policy in `tethercam::ptp` (`Reader::string` keeps requiring valid UTF-16LE and a trailing NUL terminator, verified spec-clean on the Sony A7 III `ILCE-7M3` / `V200`, compared against `libgphoto2`'s `ptp_unpack_string`, with a backwards-compatible path to relax decoding if a future body requires it) (#17)
- Add the runtime-independent local object detection core (`tethercam::detect`): validated domain types (`ObjectClass`, `NormalizedBox`, `Detection`, `RgbFrame`, `DetectionEvent`), reusable `zune-jpeg` decode and BGR letterbox tensor preprocessing (`Preprocessor`, `LetterboxSpec`, `LetterboxTransform`), deterministic class-wise `nms`, monotonic-clock `LifecycleTracker` with dual-threshold hysteresis and session-generation isolation, `FakeDetector`, and `detect` Criterion benchmarks (refs #113)

- Resolve ONVIF `GetNetworkInterfaces` per request on Linux to the serving interface's real unicast L2 MAC from `/sys/class/net/<name>/address` (matched by the HTTP connection's local IP against `if_addrs`, falling back to the `endpoint_uuid`-derived MAC when unavailable or on non-Linux platforms), addressing UniFi Protect same-subnet duplicate discovery rows while preserving `endpoint_uuid`-derived `EndpointReference` and `SerialNumber` (refs #112)

- Document verified Linux `systemd` service, UniFi Protect `7.3.74` (cross-VLAN Advanced Adoption), and Home Assistant OS `18.2` live video and `/tethercam/status` REST sensor setup, and update the `README.md` compatibility table (refs #13)
- Publish a smoke-tested x86_64 Linux binary tarball and verified checksums alongside the source archive (#144)
- Add a Linux quickstart and an unverified Home Assistant REST status sensor recipe (#145)
- Add a Linux quickstart with A7 III USB power limitations and an unverified Home Assistant REST status sensor recipe (#145, refs #14)

- Report sanitized session failure causes from `probe` instead of a generic camera error; `doctor` also identifies busy responses and native session failures more precisely, with retry and cleanup guidance for ICC deadlines (#137)
- Document the WS-Discovery arrival-interface limitation and configuration for overlapping subnets (Refs #33)
- Document the 1.0 compatibility boundary and make the internal USB mapping module private (#139)
- Add `doctor --report` for an allowlisted public support summary (#140)

- Create new configuration directories with owner-only permissions on Unix, allowing user service installation under `umask 0002` (#131)
- Wire the ignored Sony live-view hardware soak to USB, skipping when hardware is not selected or no usable camera is attached (#132)

- Document `plugdev` membership for headless Linux USB access (#133)
- Recover one-shot `icc` commands (`cameras`, `probe`, `doctor`) from an intermittent empty discovery (#127, refs #106, #77): when a discovery returns no devices at all they discover again up to two more times, a second apart (about 8 s at most when the framework answers each 2 s window on time; a call that does not answer ends the loop with its error), and use the first non-empty snapshot with the unchanged exact selection. An absent selected camera is never retried or replaced by another device, an error is never retried and nothing is submitted while native work may be pending. If every attempt is empty they say so with counts only and that the cause is not established; `cameras` notes a later success. The service keeps its single discovery per supervisor attempt. Why a snapshot is empty is unknown and no hardware result is claimed
- Refuse a live-view snapshot whose JPEG size differs from the size the streams were described with, before the snapshot reply, instead of serving it just ahead of the pipeline ending the run, and document the measured A7 III live-view sizes (1024x680 in photo 3:2, 1024x576 in photo 16:9 and movie mode, Focus Magnifier greyed out in PC Remote) and the decision to keep clean exit and service restart on mid-stream size changes (#103)
- Add the Protect duplicate-rows evidence runbook (`docs/protect-duplicate-evidence.md`) and synthetic tests for stable endpoint identity (refs #112, #33). Docs and tests only; no cause established.
- Make `doctor` fetch the first live-view frame and apply the check `run` makes of it under the configured `streams` (RFC 2435 framing when `mjpeg` is on, decode, H.264 encoder configuration when `h264` is on), so a ready `doctor` means `run` accepts the frame. When no frame arrives or `run` would reject it, it names the likely cause: not in PC Remote, handshake refused, live view unavailable or never ready, ready but no frame, timeout, disconnect, USB transfer failure, malformed or out-of-sequence USB data (cause unestablished), busy, restricted access, rejected command, undecodable data, a frame `run` rejects, or an encoder that refuses the frame size or settings. A good frame followed by a failed session close is reported as that (`frame received and valid, but closing the camera session failed`), never as a missing frame and never as ready. Messages are fixed categories with no camera responses or identifiers and point to no log. Causes are inferred from driver errors; no camera setting is claimed beyond the documented PC Remote mode (part of #86).
- Reject partial media decodes when FFmpeg reports an error.
- Prepare and clean up hosted USB/IP prerequisites for the release gate.
- Bound hung nextest tests: `.config/nextest.toml` terminates a nextest-run test after 120 s (2x its 60 s slow period), 2.4x the slowest real test. Doctests and plain `cargo test` are not covered and keep the CI job timeouts. Test the coverage gate's region-only failure and its hint output errors, and document its report, unsupported toolchain layouts and generic-function coverage (#96, #102).

Next release: `0.0.2`.

### Fixed

- Protect Sony still capture from late stills, premature AF shutter release, and stranded `RAW+JPEG` objects (#119): `capture_still` now waits up to `capture_timeout` while `0xD215` (`OBJECT_IN_MEMORY`) reports `1..0x8000` (capture/write in progress) before pressing the shutter and drains up to four queued stale objects (`>= 0x8000`) plus pending events; holds the shutter down while `0xD213` (`FOCUS_INDICATION`) reads `1` up to 5 s (capped by `capture_timeout`) while always releasing full then half press on every exit path; and drains up to four trailing objects queued by the same shot (such as the `.ARW` following `.JPG` in `RAW+JPEG`) so camera memory returns to `0xD215 == 0`
- Answer a WS-Discovery retry after the first reply never left (#91): a failed send, a reply refused for a full queue, or a queued reply discarded on an interface change no longer leaves the request's `MessageID` and raw datagram marked as answered. Only that request's own recordings are forgotten (each carries a unique token, so a retry recorded again after eviction is never removed by an older failure), so requests already answered stay suppressed and the rate limits still bound retries. Test the startup bind-mask wiring through `bind_discovery`; also forget replies discarded by `Responder::run` and `shutdown`
- Keep WS-Discovery correct across network interface changes (#116): the responder re-enumerates interfaces every 5 s, rebuilds its sockets and subnets when the set changes, sends `Hello` on interfaces that appear, stops advertising addresses that vanish, and no longer fails the run when no interface is up yet (it waits; interfaces that exist but cannot bind still fail startup). Point-to-point (VPN tunnel) interfaces are skipped by default. A pinned `rtsp_address`/`onvif_address` keeps its semantics: unreachable while that address is gone. Established client connections cannot migrate; clients reconnect or rediscover
- Advertise the fixed profile, name and hardware scopes in WS-Discovery and match filtered probes consistently with `GetScopes`

- Make one-shot `icc` commands (`cameras`, `probe`, `doctor`) always exit: when the command's output is written but native cleanup has not settled after 60 s (a step hit its deadline and the framework never completed it) they print a counts-only notice and exit with the new status 69 through the quarantine exit path, instead of printing their answer and hanging. A settled command still exits cleanly with status 0. The service keeps its 300 s busy limit
- De-duplicate discovery in every `icc` selector: one device the framework reports twice is one device, so exact selection of it (previously "several cameras") works, and `cameras` shows one line flagged `(reported N times)`. Two different devices are still several
- Show an identifier that `camera_id` validation would refuse as `(identifier not selectable)` in `cameras` instead of printing it raw, and never open it, so a control character or separator cannot forge list lines
- Replace Unicode format characters (bidirectional overrides, zero-width) and line and paragraph separators, as well as control characters, in the make and model `cameras --describe` prints, and reject them in `camera_id`. The explicit list covers Unicode 17.0. Identifier stability across replug is not addressed here
- Recover the `icc` backend from a native command that never completes: an unbroken 300 s run of busy discovery answers after a retired session now ends the run through the quarantine path (orderly shutdown, exit status 75, LaunchAgent restart) instead of retrying forever. A failed confirming close during the open-time restriction drain is a cleanup failure that quarantines the session. A worker failure after the application started is reported as such, not as `icc` being unavailable. A refused Sony handshake (a non-Sony sole candidate, or a body outside PC Remote mode) is retried every 60 s instead of every 5 s, through the new `CameraFactory::refusal_delay`
- Pin one Rust toolchain in `rust-toolchain.toml` for CI, the release workflow and local gates, enforce it in `tests/repository_policy.rs`, keep the `msrv` job on `rust-version` with `RUSTUP_TOOLCHAIN`, drop `rust-toolchain.toml` from the published crate, stop the coverage failure hint claiming CI floats on `stable`, and run the `deny` job as `make deny` on that toolchain instead of the Docker action
- Make runtime and actor log-capture tests deterministic when the lib tests share one process (tracing callsite interest was cached as disabled by a concurrent thread)
- Make `make coverage` independent of where the toolchain keeps `rust-src`, print the rustc release, and on failure write a filtered text report (`coverage/uncovered.txt`) that locates uncovered regions
- Identify diagnostic property `0xD203` as still-image size, not live-view resolution, in API and verification documentation
- Reject nonregular profiling inputs without blocking, cap aggregate bytes during reads and bound parser records/lines/columns
- Preserve typed diagnostic-example error sources and property-test arbitrary USB/IP management/import inputs
- Make the one-shot `icc` unsettled-cleanup notice honest: after a failed command it says `The command did not succeed.` and no longer claims a complete result. Where panics unwind (debug and test builds) a worker panic is also reported as an `icc` failure; the release build uses `panic = "abort"` and ends the process at the panic. Log the distinct camera count in `icc_ambiguous_cameras`, matching `cameras`
- Document that `tethercam-tools soak` removes its client inputs on an error but not on a panic in the `panic = "abort"` release build, and that a second `SIGINT`/`SIGTERM` is ignored while it winds down

### Added

- Document the macOS quickstart and camera checklist (`docs/macos-quickstart.md`), UniFi Protect adoption and Home Assistant setup (`docs/unifi-protect.md`, `docs/home-assistant.md`) with the measured a7 III evidence and its limits, add the README compatibility table, replace the stale macOS replug advice in `docs/usb.md`, and reconcile the bitrate figure with the 2 Mbps default. No endurance pass; duplicate Protect rows (#112) remain open
- Add counts-only run counters (`uptime_secs`, `frames_fetched`, `frames_served`, `frames_dropped`, `reconnects`, `session_restarts`, `connect_misses`, `snapshots_served`, `snapshots_refused`, then a random per-process `run_id`) appended to the authenticated `GET /tethercam/status` document after the unchanged camera members, plus a `run_counters` log line every five minutes and a `run_counters_final` line at shutdown. The counters are relaxed atomics, never locks on the frame path, and carry no device identity, address or payload
- Add `tethercam-tools soak`, a sampler for an installed service that reads the status endpoint and plays the primary RTSP stream in segments with the same `curl` and `ffprobe` clients as `verify`, and writes a counts-only `report.json` (frames, gaps over a threshold including head and tail silence, reconnects, restarts detected by `run_id`, totals relative to the first reading, battery trajectory), replaced atomically, with signal-safe cleanup of its credential-bearing inputs. Document the 24-hour run and its recovery checklist in `docs/soak.md`, and the service log bound in `docs/service.md`
- Add `tethercam cameras [--describe]` and the `camera_id` key to list and exactly select an `ImageCaptureCore` camera. The listing prints an index and the identifier (the only place one is printed, never logged); `--describe` opens each device read-only for its `GetDeviceInfo` make and model (opt-in, can raise a trust prompt on a phone, never prints serials, only the selected device when `camera_id` is set). With `camera_id` set other devices are never opened and an absent one waits; unset, several attached devices are refused with an error naming the command. `camera_id` is rejected with `usb`. `run`, `probe`, `doctor` and the `icc_sample` example share the selection. On `usb` the command prints the `probe` counts and a `camera_serial` note. Identifier stability across replug is not established
- Add `camera_backend = "usb" | "icc"` (default `usb`, serde-defaulted, never an automatic fallback). With a `macos-icc` build, `icc` runs `probe`, `doctor` and `run` over `ImageCaptureCore`: the main thread owns the native run loop and the whole application runs joined beside it, discovery must return exactly one camera, a quarantined native runtime shuts the application down in order and exits with status 75 for the LaunchAgent to restart, and anywhere unsupported the commands fail before any camera access. `camera_serial` is rejected with `icc`. `--simulate` bypasses it. Not validated on a live camera
- Add `icc_sample --live-view`, a gated hardware probe over the production stack (Sony handshake, decoded live-view frames, confirmed close and reopen, counts and dimensions only)
- Add the experimental, off-by-default, macOS-only `macos-icc` feature: `transport::icc::IccSession` runs Sony over `ImageCaptureCore` via the pinned `image-capture` `=0.1.0` crate with single-flight native work, typed deadline/quarantine/event failure categories and a gated read-only `icc_sample` example. Runtime selection is `camera_backend = "icc"` (above); there is no production support claim
- Protected-source, OIDC-only crates.io publishing with verified Cargo archives, staged immutable GitHub releases, release-tag integrity policy, and explicit owner bootstrap/recovery instructions
- Off-by-default, importable `test-support` API with a generic USB/IP engine, Sony/SICDD and synthetic non-Sony personalities, fault/resource/deadline/re-import/cancellation verification and hosted native integration
- Rust developer utilities for explicitly scoped VHCI provisioning, protected client inputs, bounded media-client termination with joined camera shutdown, source diagnostics/cadence and aggregate-only profiling; preserve default application install/run behavior
- Typed public verification errors distinguish protocol/identity validation from I/O, model, deadline and task failures

### Changed

- Start RTSP and ONVIF HTTP without a camera: RTSP `DESCRIBE`/`SETUP` and the ONVIF Device and Media services answer `503` until the first live-view frame defines the stream size, then publish profiles and SDP from it; WS-Discovery announces once ready. No resolution is declared or guessed
- Add the Digest-authenticated `GET /tethercam/status` (`waiting`/`ready`, plus `stopped` during shutdown; battery percentage and power source, no device identity) and `camera_ready`/`runtime_listening` log events
- Check every live-view frame's JPEG header size against the described streams, even with no subscriber; a changed size now fails the run instead of waiting for the first `PLAY`
- Give live-view snapshots a 10 s reply budget; only opt-in full-resolution stills keep 360 s
- Print `Listening ... waiting for a camera.` first; `Serving authenticated RTSP and ONVIF` now follows the first frame
- `RtspServer::fanout` returns `Option`, and `RtspServer::bind_pending` with `StreamPublisher` and `OnvifService::pending` with `ModelPublisher` allow late stream and model publication
- Keep the access-restriction state across the `ImageCaptureCore` open-time event drain: a restriction that still holds fails `open` with the permission category (lease closed with confirmation) instead of a later generic native failure
- Over `ImageCaptureCore`, treat a native failure of the 3.00 `SDIOGetExtDeviceInfo` request as a refusal (close with confirmation, reopen, replay, ask for 2.00) and a caller deadline as not one; the Sony fallback now closes a no-longer-open session before reopening it, a no-op for raw USB
- Write the CLI's output through an unlocked stdout so the `icc` worker can print while the main thread runs the native run loop
- Serve the newest live-view JPEG as the ONVIF snapshot instead of firing the shutter for every request, fetching one frame when the last is over 2 s old and failing at once with no camera
- Add opt-in `streams.full_resolution_snapshot` (default off) for full-resolution stills; a still that fails without leaving the shutter pressed (no image, unsupported) no longer ends the camera session
- Keep WS-Discovery running when one interface cannot bind or join: skip it with a warning and fail only when none is usable; skip loopback and IPv4 link-local addresses when neither `interface` nor a specific `onvif_address` is set, and keep a skipped interface from claiming its subnet in the responder
- Mark `SessionError` `#[non_exhaustive]` so feature-gated variants such as the `macos-icc` `Icc` variant never break downstream exhaustive matches; match it with a wildcard arm
- Generalize Sony execution over `PtpSession`; external `CameraFactory` implementations now supply and recover an associated session, and explicit `SonyCamera` type annotations use the session type instead of the transport type
- Delegate SRC coverage enforcement/reporting to native `cargo-llvm-cov` zero-uncovered and fail-under-100 checks, including all source tests and optional verification/tooling code

### Removed

- Shell coverage validator/fixtures and USB/IP setup helper; maintained verification logic is Rust

## [0.0.1] - 2026-11-12

### Fixed

- Bind privileged service config ownership changes to validated no-follow file handles, and retain owned uninstall receipts across unlink, sync and native-reload failures

- Reject unrepresentable USB reset deadlines before port I/O instead of panicking

- Reject unusable Digest credential syntax during config validation, before opening a camera
- Join ONVIF HTTP connection threads on shutdown instead of leaving detached workers behind
- Exercise pacer slot-accounting invariants deterministically even with one property-test case
- Consume a completed Sony capture property refresh even when it finishes after the wait deadline
- Keep RTSP benchmark subscribers alive across bursts so repeated Criterion iterations cannot lose a packet to a stale pump and hang
- Keep Sony sessions open when wait budgets expire, classify protocol fallback errors, and allow longer still-image downloads
- Redact ONVIF response bodies and WS-Security replay caches from debug output
- Redact RTSP response bodies in debug output
- WS-Discovery sockets bound to an ephemeral port no longer set `SO_REUSEPORT`, which let Linux give two sockets the same port (cross-talk between parallel tests)
- Do not advertise IPv6 link-local addresses in WS-Discovery `XAddrs`

### Removed

- Coverage transition list and helpers; the coverage gate now enforces all of `src/`
- `Session::scoped`; callers explicitly open and close sessions
### Changed

- Document the WS-Discovery `XAddrs` limitation on overlapping subnets and test a synthetic multicast Probe round-trip on loopback
- Disable implicit coverage filename exclusions and enforce exact per-file coverage for all executable source modules, including separately named tests

- Bound ONVIF SOAP conversion, redact request debug output, and return typed RTSP errors

### Added

- Explicit `service install|uninstall|status` for protected per-user launchd agents and Linux system/user systemd units, with persisted identity, dedicated system account, Sony USB udev access, native state diagnostics and unlimited graceful stop time

- Loopback-only, pure-Rust USB/IP Sony simulator for real `nusb` Linux backend tests on hosted x64 and arm64 runners, with targeted synthetic-device permissions, stateful cancellation and an export-lifetime memory admission budget

- Foreground `setup`, `probe`, `doctor` and `run` commands with generated config/identity reuse, sanitized tracing, explicit operator output, and an opt-in JPEG simulator
- End-to-end on-demand Sony actor, bounded paced H.264/JPEG pipelines, shared-port RTSP mounts, matching ONVIF profiles/full-resolution snapshots, reconnect/backoff and joined signal/error cleanup, with real authenticated simulator network tests and a persistent-client pipeline benchmark
- Deterministic coverage of RTSP connection failures, completing RTSP's coverage transition
- Deterministic scripted RTSP media source for tests and examples
- Reproducible default-branch ruleset payload and workflow inventory tests, with native all-targets/all-features CI checks and staged administrator activation docs
- Deterministic ONVIF HTTP socket, listener and thread setup failure tests; enforce full coverage of `src/onvif/http.rs`
- Deterministic WS-Discovery socket setup and receive failure tests, completing discovery coverage
- Reject fully covered stale entries in `coverage-pending.txt` during `make coverage`
- Deterministic coverage of the media pipeline, removing its files from `coverage-pending.txt`

- Deterministic configuration failure tests and full coverage for `src/config.rs`
- Configurable outgoing and simulated PTP container payload limits, checked before encoding
- Sony SDIO extension driver (`tethercam::sony`): connect handshake with protocol-generation negotiation (2.00 and 3.00), property table with change tracking, property writes and shutter controls, live-view frames with the Sony header stripped, still capture and download, battery and power source, protocol fallback from 3.00 to 2.00 (including after a stalled request), deadline-based waits with a short event-poll timeout, capability detection and a per-model quirks registry. `transport::sim::sony` teaches the simulated camera the extension for both generations, `transport::sim::Responder` lets any extension keep state. Adds the `sony_live_view` benchmark and an `#[ignore]`d hardware soak test
- USB transport on `nusb` (`tethercam::transport::usb`): Sony still-image interface selection from descriptor bytes, connection-mode detection (PC Remote / MTP / Mass Storage) with a "set USB Connection to PC Remote" error, bulk and interrupt transfers with timeouts and cancellation, clear-halt, class Device Reset and Get Device Status, hot-plug watching, udev rule and setup notes in `docs/usb.md`, and an `#[ignore]`d hardware test
- Coverage gate: `make coverage` (part of `make all`) and a `Coverage` workflow require 100% line, function and region coverage of `src/` via `cargo-llvm-cov`; `coverage-pending.txt` lists the files exempt during the transition and may only shrink
- `tethercam::cli::run`, the testable core of the binary, with an integration test that runs the built binary
- PTP data types, `DeviceInfo` / `ObjectInfo` / `DevicePropDesc` datasets and operation, response, event and property code tables (`tethercam::ptp`)
- RTP layer (`tethercam::rtp`): RFC 3550 header codec, H.264 (RFC 6184) and JPEG (RFC 2435) packetizers writing into a reusable `PacketPool`, `sprop-parameter-sets` extraction, 90 kHz timestamp helpers, property tests and benchmarks
- TOML configuration with generated credentials and persisted ONVIF identity

- ONVIF Device and Media services (`tethercam::onvif`): SOAP 1.2 parser, WS-Security `UsernameToken` digest with replay cache, HTTP Digest, bounded HTTP/1.1 server, snapshot endpoint, golden tests and benchmark
- WS-Discovery responder for ONVIF (`tethercam::onvif::discovery`): `Hello`/`Bye`, `Probe`/`Resolve` matching in both the ONVIF-era (2005/04) and WS-Discovery 1.1 dialects, with per-source and global rate limits (reflected traffic bounded) and de-duplication
- RTSP 1.0 server (`tethercam::rtsp`): `OPTIONS`/`DESCRIBE`/`SETUP`/`PLAY`/`TEARDOWN`/`GET_PARAMETER`, TCP-interleaved and UDP unicast RTP, RTCP sender reports, Digest authentication (`SHA-256`, `MD5`) on every request, `MediaSource` trait with drop-on-full fan-out and on-demand start/stop, RFC 2069 `qop`-less `MD5` accepted for live555-style clients
- Media pipeline (`tethercam::media`): constant-frame-rate `Pacer` with an injectable clock, `zune-jpeg` based `JpegDecoder` to I420, `Encoder` trait with a pure-Rust software H.264 backend, Annex B helpers, `media` benchmark; evaluation in `docs/encoder-evaluation.md`
- PTP generic container codec (`tethercam::ptp`) with property tests and benchmarks
- `Transport` trait, scriptable simulated camera (`transport::sim`) and PTP session engine (`ptp::session`) with stall and wedge recovery
- Project scaffold: gate (`make all`), CI workflows, crates.io release workflow
