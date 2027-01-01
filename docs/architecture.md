# Architecture

`tethercam` makes a USB-tethered Sony Alpha camera look like an ordinary ONVIF network camera.
One normal application process, Rust only. Optional verification APIs/tools do not change default application startup.

```text
 Sony Alpha body                      tethercam                         consumers
┌───────────────┐  USB-C   ┌──────────────────────────────┐  LAN   ┌──────────────────┐
│ PC Remote mode│◄────────►│ transport ─ ptp ─ sony       │        │ UniFi Protect    │
│ live view JPEG│  power,  │              │               │◄──────►│  (ONVIF adopt)   │
│ stills        │  data,   │            media             │  ONVIF │ Home Assistant   │
│ properties    │  control │         ┌────┴────┐          │  RTSP  │  (ONVIF / RTSP)  │
└───────────────┘          │        rtsp      onvif       │        │ any RTSP client  │
                           │ config · supervisor · service│        └──────────────────┘
                           └──────────────────────────────┘
```

## Requirements

- **Single cable.** One USB-C cable carries power, data and control. No HDMI capture, no
  second cable, no Wi-Fi on the camera
- **Rust only.** No C in the repo. Native dependencies are avoided; any exception is
  feature-gated, off by default and justified here
- **General.** Any Sony body that speaks the SDIO PTP extension in PC Remote mode, detected by
  capability, not by a hardcoded model list. Model quirks live in one registry
- **Embedded-ready.** Runs on a small Linux SoC board (`aarch64`, `armv7`) as well as macOS.
  Bounded memory, no per-frame allocation on hot paths where avoidable, no GUI
- **Secure by default.** Nothing on the network is unauthenticated. Credentials are generated
  on first run, never shipped as defaults
- **For regular people.** `cargo install tethercam`, one setup command, adopt in Protect

## 1.0 compatibility boundary

Starting with 1.0.0, incompatible changes to the documented CLI commands and options, TOML
configuration schema and defaults, ONVIF mounts, profile tokens and persisted endpoint identity,
`/tethercam/status` JSON fields, and the default-feature public Rust exports require a major
version. Compatible additions remain possible under SemVer; clients should tolerate additional
JSON fields. Generated credentials and endpoint UUIDs remain persisted, not fixed defaults.

The intentional Rust API consists of the public items reachable from `canon`, `cli`, `config`, `detect`,
`fujifilm`, `media`, `nikon`, `onvif`, `ptp`, `rtp`, `rtsp`, `service`, `sony`, `supervisor`, and `transport` with
default features. Private implementation modules are not part of that contract. The off-by-default
`macos-icc`, `detect-onnx`, `mqtt-tls`, `hw-vaapi`, `test-support`, and `repo-tools` features and their APIs,
tools and behavior are experimental and may change incompatibly without a major release. Enabling
them does not remove the compatibility guarantee for the default-feature API. The ICC-facing configuration syntax
`camera_backend = "icc"` and `camera_id`, the `CameraBackend::Icc` variant, and the
`tethercam cameras --describe` option are exceptions even though they appear in default builds:
their syntax, types and behavior are experimental and may change incompatibly before ICC is
promoted to a stable feature. Likewise, the default-feature encoder selection items
(`config::VideoEncoder`, `Streams::{encoder, vaapi_device}`, `media::{EncoderPreference,
ConfiguredEncoder, configure_encoder, VaapiH264Encoder, i420_to_nv12}`) are experimental and may
change incompatibly before hardware encoding is promoted to a stable feature. All other
default-feature guarantees remain in force.

All 109 default-feature `#[non_exhaustive]` public enums -- every public enum in `supervisor` (6),
`cli` (6, including `cli::StatusError`), `config` (10, excluding strict closed `ShutterStreamConsent`), `service` (3), `canon`
(4), `nikon` (4), `ptp::session` (1), and `media` (9, excluding strict closed `ColorRange`), plus
extensible error/event/metadata enums in `sony` (`SonyError`, `LiveViewError`, `SonyEvent`,
`Capability`, `Protocol`), `fujifilm` (`FujifilmError`, `LiveViewError`, `PropParseError`,
`EventParseError`, `FujifilmEvent`, `LiveViewMethod`), `detect` (`ObjectClass` with
`ObjectClass::ALL: &[Self]`, `MqttError`, `Qos`, `ServerPacket`, `LifecycleError`, `DetectError`, `PreprocessError`,
`TypeError`, `EndReason`, `EventKind`), `transport` (`TransportError`), `transport::usb`
(`UsbError`, `DescriptorError`, `PortError`, `UsbVendor`, `Mode`, `BusSpeed`, `CameraEvent`),
`transport::v4l2` (`V4l2Error`, `StreamKind`, `PixelFormatPreference`, `IdlePolicy`,
`IrEmitterMode`, `V4l2ControlKind`), `onvif::discovery::{ConfigError, DispatcherError, Error,
Dropped}`, `onvif::model::{VideoCodec, H264Profile}`, `onvif::service::EventSnapshot`,
`onvif::ptz::{PtzError, PtzRequest}`, `onvif::imaging::{ImagingError, ImagingRequest}`,
`rtp::{ConfigError, audio::PcmuError, h264::ParameterSetError}`, wrapped `PipelineError`/`RunError`
child errors (`rtp::h264::H264Error`, `rtp::jpeg::JpegError`, `rtsp::{ServerError, DigestError}`,
`onvif::{http::ServerError, model::ModelError, auth::AuthError, service::SetupError}`), and the 9
default-feature wire/parser error enums (`ptp::{CodecError, ContainerError}`, `rtp::HeaderError`,
`rtsp::rtcp::RtpParseError`, `rtsp::ParseError`, `onvif::http::HttpError`, `onvif::soap::SoapError`,
`onvif::discovery::{ParseError, SyntaxError}`) -- plus 4 off-by-default `mqtt-tls`/`detect-onnx`
public enums (`detect::mqtt_tls::MqttTlsError`, `detect::onnx::{OnnxError, ModelFormat}`,
`cli::ModelVerifyError`) and extensible crate-produced `#[non_exhaustive]` config, snapshot, stats,
options, event-batch, metadata, and control-descriptor structs (including `onvif::discovery::{Stats,
Outgoing}`, `onvif::imaging::{ImagingSettings, ImagingOptions, ImagingStatus}`,
`onvif::ptz::{PtzCapabilities, PtzStatus}`, `onvif::soap::Element` with public
`Element::is_xsi_nil`, `detect::{MqttStats, MqttConfig, MqttEvent, MqttEventStill, LifecycleConfig, LifecycleStats,
DetectionEvent}` (with `MqttEventStill::new`), feature-gated `detect::onnx::{OnnxConfig,
DecodeOptions}` and `detect::mqtt_tls::MqttTlsConfig`, `media::{EncodedFrame, PacerStats, Paced}` (with non-`const` `EncodedFrame::new`), `rtsp::rtcp::RtpHeader`, `sony::{Battery, UsbPowerStatus, LiveViewHeader, Quirks,
SilentShooting}`, `transport::usb::CameraInfo`, and `transport::v4l2::V4l2DeviceInfo`, with
non-`const` constructors `V4l2DeviceInfo::new` and `sony::Battery::new` for external trait
implementers) carry `#[non_exhaustive]` so additive post-`1.0.0` variants and fields (such as
`VideoEncoder::V4l2M2m` or new counters) stay SemVer-compatible. `rtsp::sdp::SdpError` keeps its
inner field private (opaque `Display`/`Error`), and `onvif::model::example_model` is gated behind
`test-support` (with `required-features = ["test-support"]` on ONVIF integration tests and
`benches/onvif_auth.rs`). `tests/public_api.rs` guards all 113 `#[non_exhaustive]` enums (109
default-feature plus 4 feature-gated `mqtt-tls`/`detect-onnx`; explicit arms catch variant removal;
`#[deny(unreachable_patterns)]` on `_ =>` catches accidental `#[non_exhaustive]` removal,
mirroring `#[cfg(feature = "...")]` variant gates on `cli::Error`, `cli::FirstFrameCause`, and
`ptp::session::SessionError`) and enforces `detect::ObjectClass::ALL: &[Self]` via an invariant
slice check. Lower-level non-error wire/protocol/hardware enums outside that set (alongside
experimental `macos-icc` and `test-support` error enums) and strict closed types
(`ShutterStreamConsent`, `ColorRange`, `Endpoint`, `Quantization`, `BrioFov`, `UvcXuRequest`)
remain exhaustive;
caller-constructed structs (`EncoderConfig`, `SourceCapabilities`, `ProbeSummary`, `StillObject`,
`UvcExtensionUnit`, `ServerConfig`, `SessionConfig`, `SonyConfig`, `V4l2CameraConfig`,
`StreamConfig`) remain constructible as literals; `transport::sim` and `transport::v4l2::sim`
remain public in default builds for hardware-free verification.

## Layers

Bottom to top. Each is a module under `src/` and depends only on layers above it in this list (a
private `secret` utility module holds the redacting, zeroizing `Secret` wrapper,
unprintable-character filter, RFC 9110 token validator (`is_valid_token`), header-value control
filters (`is_clean_header_char`, `is_clean_header_value`), hexadecimal helpers (`hex_lower`,
`hex_nibble`), HTTP Digest parsing helpers (`KnownDigestKey`, `strip_digest_scheme`,
`parse_digest_params`), and length-padded constant-time comparator `secret::ct_eq` shared
by `config`, `detect` (including `detect::onnx::parse_sha256_hex` reusing `hex_nibble`),
`onvif::auth` (re-exported as `onvif::auth::ct_eq`), `onvif::http`, `rtsp`,
and `cli::status`, with `Secret` re-exported as `config::Secret`; crate-root `find_byte` in
`src/lib.rs` provides a safe 8-byte SWAR byte scan shared by `nikon::live_view`, `media::annexb`,
`media::jpeg::structure`, and `rtp::jpeg`, crate-root `MAX_CONFIGURED_DURATION`
(`Duration::from_hours(8760)`) bounds configured durations against `Instant` overflow across
`detect::mqtt`, `rtsp::server`, and `onvif::http`, and crate-root `spawn_blocking_in_span` propagates both
the caller's current `tracing::Span` and thread-local `tracing::Dispatch` across all production
blocking workers (`supervisor::{pipeline,runtime,detect}`, `cli`, `transport::v4l2::{camera,native}`)
without inverting bottom-to-top layer order).

| Module | Responsibility |
|---|---|
| `ptp` | PTP wire format: containers, data types, datasets, operation / response / event codes (`ptp::codes` defines shared `FORMAT_EXIF_JPEG` `0x3801` and ISO 15740 constants reused by `ptp::session::code`, `canon::codes`, `fujifilm::codes`, `sony::codes`, simulators, and `supervisor`), and the `PtpSession` transaction contract with non-generic `RetryBudget` and closure-free `transaction_retrying_busy`. The raw `Session<T>` implements it over `Transport` (`run_transaction` preserves `next_transaction` and session health on pre-I/O `ContainerError::TooManyParams` alongside `DeadlineExceeded`); callers explicitly close sessions, with clear-halt then reset recovery |
| `transport` | `Transport` trait (bulk out, bulk in, interrupt in, stall recovery; generic, not object-safe, so no boxed future per transfer). `usb` implementation on [`nusb`](https://docs.rs/nusb) (pure Rust, no libusb; `UsbTransport` is generic over a small `Port` trait so timeouts, packet alignment, stall and reset recovery are tested against a fake, reuses an internal scratch buffer for unaligned receives, rejects oversized transfers identically on aligned and unaligned `receive` paths, redacts raw payload bytes in `Debug` (reporting `scratch_cap`), and only `usb::nusb_backend` touches `nusb` (where `cancel_all` recycles cancelled transfer buffers into each endpoint slot); `Bus::devices_async` resolves enumeration asynchronously on `NusbBus` for `open_first`/`open_selected`/`open_selected_with_vendor` while `list_cameras` remains synchronous for CLI listing; `RawDevice::vendor_id` exposes the opened handle's cached USB vendor ID (`NusbDevice` reads `device_descriptor().vendor_id()` without re-enumerating), and `open`/`open_selected`/`open_selected_with_vendor` fail closed with `UsbError::Disconnected` before `configuration()` or `claim()` if a verified VID mismatches the selected `CameraInfo` (address-reuse TOCTOU guard), returning `OpenedCamera { vendor, vid_verified, transport }` from `open_selected_with_vendor`; setup in [`usb.md`](usb.md)). `v4l2`: portable `unsafe`-free V4L2 transport core (`V4l2Bus: Send + Sync`, `V4l2Device: Send`, `V4l2Stream: Send`, `FourCc`, `V4l2Error` including `Worker`, `V4l2ControlDesc`, `V4l2ControlKind`, `V4l2ControlTable`, `device_caps` `VIDEO_CAPTURE | STREAMING` filtering excluding `META_CAPTURE` companion nodes, bounded sysfs topology reader, fail-closed `UsbInterfaceScope`/`u16`-bounded `IadRange` UVC XU descriptor scoping in `parse_usb_extension_units_for` and `read_sysfs_extension_units` (warning `v4l2_usb_interface_scope_missing` and returning empty when `:cfg.iface` is absent), and multi-device `select_device` failing closed with `Ambiguous` (using `V4l2Bus::list_matching_devices`, returning `(Vec<V4l2DeviceInfo>, Option<V4l2Error>)` so sibling `PermissionDenied`/`Busy` open errors surface instead of `NoDevice` when zero candidates match; `select_core` tracks a 3-state `MatchState` without cloning `V4l2DeviceInfo` and backs `select_device_and_open` and `select_info_and_open` over defaulted `V4l2Device::query_pixel_formats` / `pixel_formats_match_stream`), FPS-aware RGB/IR mode negotiator with `16 MiB` frame cap, `V4l2Camera` lifecycle with `Stop`/`KeepWarm` idle policies, single-open handle reuse in `V4l2Camera::open` and `open_verified_selected`, open-time control probing, identity-verified idle control routing, clean `ENODEV`/`POLLERR`/`POLLHUP` descriptor release, and cancel-safe `StreamState`-tracked crate-internal `spawn_blocking` offload (`B: V4l2Bus + Clone + 'static`, `open_async`, `stop_streaming_async`, `close_async`, `enter_idle_async`, `ControlBatch` / unboxed `batch_controls_async` (using `PendingControlTarget` without `ControlOp` closure boxing) executing multi-control operations over the active stream or one transient identity-verified device open, plus off-thread reopen and `Disconnected` teardown in `next_frame`/`drain_idle_frame` via `finish_blocking` mapping `JoinError` to `V4l2Error::Worker` / `OpenError::Worker` and keeping sync calls fail-closed with `V4l2Error::Busy` while an async transition is in flight), and `SimV4l2Bus` modeling Logitech Brio 4K USB 2.0/3.0 RGB + `340x340 GREY` IR with standard UVC controls), plus the Linux-only native leaf (`v4l2::native` + `v4l2::native_map`: `NativeV4l2Bus`, `NativeV4l2Device` with direct `VIDIOC_ENUM_FMT` `query_pixel_formats`, `NativeV4l2Stream` over pure-Rust, zero-`bindgen`, zero-C [`tethercam-linux-video-core`](https://docs.rs/tethercam-linux-video-core/0.1.1) (aliased as `linux-video-core`, `MIT` license, `thread-safe` feature) with `VIDIOC_QUERY_EXT_CTRL` + `VIDIOC_G_CTRL`/`VIDIOC_S_CTRL` control probing/access and a single-spawn `NativeV4l2Stream::dequeue_frame` loop over `rustix::event::poll` + `O_NONBLOCK` (`dequeue_blocking`, `native_map::loop_step`, `finish_blocking`, `with_active_slot` returning `V4l2Error::Disconnected` when the stream slot is `None`, and reusing `V4L2_MAX_FRAME_BYTES`), cross-compiling cleanly on `x86_64`, `aarch64`, and `armv7`; setup in [`v4l2-webcam.md`](v4l2-webcam.md)). `sim`: an in-memory simulated camera used by every test, extensible with a stateful `Responder` (`sim::sony` is a simulated Sony body of either protocol generation) |
| `sony` | Sony SDIO extension: connect handshake, extended device info, property table, set-property and control operations, live-view fetch, still capture and download, capability detection, model quirks |
| `canon` | Canon EOS PTP extension: scoped `CanonCamera::run` handshake (`SetRemoteMode`, `SetEventMode`, `SetDevicePropValueEx` EVF setup, `libgphoto2`-style teardown) with close-session hygiene, total `GetEventData` (`0x9116`) record-stream parser (`parse_events`), bounded `GetViewFinderData` (`0x9153`) live-view retry, segment decoding (`decode_live_view_frame`) and JPEG `SOI`/`EOI` validation, shutter still capture (`RemoteReleaseOn`/`Off` `0x9128`/`0x9129` or `RemoteRelease` `0x910F` + `RequestObjectTransfer`/`ObjectAdded` + bounded `GetObject` `0x1009` + `TransferComplete`/`CancelTransfer`), plus `SimCanonSession` under `test-support` |
| `fujifilm` | Fujifilm X-series PTP extension: scoped `FujifilmCamera::run` PC Tether handshake (`0xD215` / `0xD21C` / `0xD212`, `0x5001` battery) and state-restoring teardown, total `DeviceInfo`/`DevicePropDesc`/`ObjectInfo`/scalar/event-container parsers, bounded `GetThumb`/`GetObject` (`0x80000001`) live-view stream with JPEG `SOI`/`EOI` validation, `InitiateCapture` (`0x100E`) + SDRAM `ObjectAdded`/`GetObjectInfo`/`GetObject` still transfer, plus `SimFujifilmSession` under `test-support` |
| `nikon` | Nikon PTP extension: scoped `NikonCamera::run` handshake (`ChangeCameraMode` `0x90C2`, `LiveViewProhibit` `0xD1A4`, `StartLiveView` `0x9201`, `DeviceReady` `0x90C8`) with guaranteed `EndLiveView` (`0x9202`) / `ChangeCameraMode(0)` / `CloseSession` teardown, total `GetEvent` (`0x90C7`) record parser (`parse_events`), bounded `GetLiveViewImg` (`0x9203`) live-view retry and header/JPEG extraction (`decode_live_view_frame`), bounded SDRAM still capture (`InitiateCaptureRecInSdram` `0x90C0`, `GetObject` `0x1009`, `DelImageSDRAM` `0x90C3`), plus `SimNikonSession` under `test-support` |
| `media` | Live-view frame source, validated `FramePayload` (`Jpeg`, `Yuyv`, `Nv12`, `Grey8`, `Y16`) and `ColorRange` (`Full`/`Limited`), pure-Rust raw-pixel-to-I420 converters (`yuyv_to_i420`, `nv12_to_i420`, `grey8_to_i420`, `y16_to_i420`, `i420_to_nv12`, `frame_to_i420`, with hoisted `ColorRange` loops in `media::convert` and division-free `u16` `limited_luma`/`limited_chroma` in `media::jpeg`), constant-frame-rate pacing, header-only zero-alloc JPEG SOF dimension parsing (`parse_jpeg_dimensions` via `JpegDecoder::dimensions`, reusing shared `media::jpeg::structure` marker scanning `expect_soi`/`next_marker`/`read_segment`/`split_entropy_data` -- unified with `rtp::jpeg` -- and rejecting `DHP` `0xDE`, non-4-byte `DRI` `0xDD` segments, and illegal `0xFF 0xFF 0x00` scan escapes) and JPEG decode (single two-row pass `pack_i420` in `media::jpeg`), `media::annexb` (`contains_idr` short-circuits on the first IDR NAL, with `proptest`), pure-Rust fixed-point bilinear `I420Frame` downscaler (`scale_i420`, aspect-preserving, aligned down to multiples of `8`, pass-through when already fitting and aligned, using 4-byte `HorizCoord` (omitting `hi`, `8 KiB` stack `[HorizCoord; 2048]` LUT with heap fallback for `out_w > 2048`, sharing `HorizCoord`/`fill_x_lut` with `detect::preprocess` while 6-byte `SampleCoord` remains for vertical sampling in `detect::preprocess`), single-check `row.get(lo..lo + 2)` slice-pair loads (falling back to the `else` arm on right-edge clamps and `src_width == 1` with `w_hi == 0`) with exact `i32` delta bilinear math in `scale_plane`, division-free Q12 full-range JPEG maps (`full_luma`/`full_chroma`), and pre-resized `push_luma_row`) and baseline `4:2:0` RFC 2435 JPEG re-encoder (`encode_i420_jpeg`), `Encoder` trait with `MAX_BITRATE_BPS` (`240_000_000`), `vaapi_hrd_bitrate_ok`, `VAAPI_HRD_ERROR`, `EncodeError::reason` static `snake_case` tags (logged by `encoder_fallback`), `#[non_exhaustive]` `EncodedFrame` (non-`const` `EncodedFrame::new`), pure-Rust software (`SoftwareH264Encoder`, macroblock-aligned `output_scratch_len`, deriving SPS/PPS from `inner.config()`) and opt-in thread-isolated Linux VA-API hardware (`VaapiH264Encoder`, feature `hw-vaapi`) H.264 backends, decoupled runtime selection seam (`EncoderPreference`, `ConfiguredEncoder`, `configure_encoder`), and `media::audio` pure-Rust ITU-T G.711 u-law (`PCMU`) codec (`encode_ulaw_sample`, `decode_ulaw_sample`, `encode_ulaw_into`, `decode_ulaw_into`) plus exact rational area-averaging `PcmResampler` (`8`/`16`/`24`/`32`/`44.1`/`48` kHz mono/stereo to `8` kHz mono, using a closed `Ratio` enum, `FRAC_44100_MONO_DIVISOR` / `FRAC_44100_STEREO_DIVISOR` const-generic `DIVISOR` 44.1 kHz loops without a redundant `divisor` field, and shared `step_accumulator`). Contract: the `Pacer` is a pull-style state machine over an injected `Clock` (no sleeping, no threads); `JpegDecoder` and the raw pixel converters yield limited-range BT.601 I420; `Encoder::encode` writes exactly one Annex B access unit per frame, each IDR prefixed with SPS and PPS; `sps()` / `pps()` are bare NAL units for SDP `profile-level-id` and `sprop-parameter-sets`. Default dependencies (`zune-jpeg`, `jpeg-encoder`, `rusty_h264-encoder`) are pure Rust; `jpeg-encoder` (`default-features = false`, licensed `(MIT OR Apache-2.0) AND IJG` -- this software is based in part on the work of the Independent JPEG Group via `jpeg-encoder`) enforces `#![forbid(unsafe_code)]`; the H.264 encoder's SIMD kernels use `unsafe` inside the dependency only, and its global-allocator feature is off |
| `detect` | Local object detection core and event publishing (issue #113): validated domain types (`ObjectClass`, `NormalizedBox`, `Detection`, `RgbFrame`, `DetectionEvent`), reusable JPEG and raw-pixel (`FramePayload`) to RGB decode (`decode_jpeg_into`, `decode_frame_into` with direct BT.601 YUV/monochrome conversion and zero JPEG round-trip) and letterbox tensor packing (`Preprocessor` sharing `media::scale::{HorizCoord, fill_x_lut}` with cached `x_lut_key`, hoisted `ColorRange` raw-to-RGB loops, `LetterboxSpec`, `LetterboxTransform`, filling only border pad strips in `letterbox_into` via `fill_vertical_pad`/`fill_horizontal_pad` over `split_three_mut`, and using 2-pixel pair loads, separable `i32` delta math, branchless `u16::from_le_bytes`, and a `const` `FP_SHIFT` bounds assertion `5..=11` in `sample_bgr_normalized`), deterministic class-wise `nms`, clock-independent event lifecycle tracker (`LifecycleTracker`), scripted `FakeDetector`, zero-dependency pure-Rust MQTT 3.1.1 client for Home Assistant `event.mqtt` (`detect::mqtt`), opt-in MQTT over TLS (`detect::mqtt_tls`, feature `mqtt-tls`, custom CA pinning and `webpki-roots`), and an off-by-default pure-Rust CPU ONNX detector (`detect::onnx`, feature `detect-onnx`, backed by `rten` with no native build scripts, sharing `detect::MAX_ONNX_THREADS` / `onnx::MAX_NUM_THREADS` = `64` with a module-scope `const _: () = assert!(MAX_NUM_THREADS == 64);` and `secret::hex_nibble`). Wired into `supervisor` via a single latest-frame `watch` slot, opt-in `detect.capture_when_idle`, and a 1-in-flight `spawn_blocking_in_span` worker fanning out to MQTT and ONVIF `PullPoint` (`docs/detection.md`) |
| `rtp` | RTP packetizers: H.264 (RFC 6184, with `rtp::h264::AnnexB` reusing `media::annexb::NalUnits` for Annex B start-code scanning, `rtp::h264::ParameterSets` reusing `media::annexb::{NAL_SPS, NAL_PPS, nal_unit_type, sps_profile_level_id}` to enforce H.264 `forbidden_zero_bit == 0` so `0x87`/`0x88` headers are rejected, and `base64` for `sprop-parameter-sets`; `nikon::live_view`, `media::annexb::NalUnits`, `media::jpeg::structure`, and `rtp::jpeg` share safe 8-byte SWAR crate-root `find_byte` scanning), JPEG (RFC 2435, sharing `media::jpeg::structure::{expect_soi, next_marker, read_segment, split_entropy_data}` with `media::jpeg`, enforcing a positive pre-`SOS` marker allowlist in `rtp::jpeg::parse_parts` matching `check_trailer`, exact DRI/SOS/SOF0 segment lengths, rejecting illegal `0xFF 0xFF 0x00` scan escapes, stray `RSTn` without non-zero `DRI`, duplicate `SOF0` component IDs, misclassified EOF markers, and trailing bytes as `JpegError::Malformed`), and `rtp::audio` G.711 `PCMU` (`PcmuPacketizer`, RFC 3550 + RFC 3551 payload type `0`, 8 kHz clock rate, configurable `80..=1400`-byte packets defaulting to `160` bytes / 20 ms with talkspurt marker bit and zero-alloc carryover framing). Frames in, packets out into a caller-owned reusable `PacketPool` (no per-packet allocation once warm; `PacketPool::iter` implements `ExactSizeIterator`; `Stream::next_rtp_header`, `PacketPool::push_packet`, and stack-coalesced JPEG/H.264 FU-A headers with single-packet early return and `frag0_prefix` reuse for continuation headers in `rtp::jpeg`). No I/O: `rtsp` sends what the pool holds |
| `rtsp` | RTSP 1.0 server: `OPTIONS` / `DESCRIBE` / `SETUP` (`rtsp::setup::parse_transport` trims SP/HTAB (`[' ', '\t']`), requires non-empty ASCII digits for numeric params, strips balanced quotes on `mode`, and trims `(key, value)` around `=` with allocation-free `eq_ignore_ascii_case`, rejecting spaced `mode = RECORD` and `multicast = 1` with `461`; `Connection::setup` iterates multiple `Transport:` headers) / `PLAY` / `TEARDOWN`, TCP-interleaved and UDP transport (preserving IPv6 link-local `scope_id`/`flowinfo` via `canonical_socket_addr`, `with_port`, `peer_matches`, `bind_udp_pair_with`, and `recv_udp_rtcp`), Digest authentication (shared `secret::{hex_lower, parse_digest_nc}`, borrowed `&str` keys, TAB scheme separator, `KnownDigestKey` bitmask), `rtsp::connection::session_id` trimming SP/HTAB (`[' ', '\t']`), digits-only `Request::cseq` with conflicting-duplicate rejection, `content_length` dropping redundant `.trim()`, `parse_status_line` rejecting control characters in reason phrases via `secret::is_clean_header_value`, and inbound header control-byte rejection except `'\t'` (`is_clean_header_value` in `Headers::push`, `find_byte`-based `find_crlf_crlf`, single `Instant::now()` in `Connection::send_rtp`) |
| `onvif` | WS-Discovery responder (skipping link-local IPv6 announcements via `should_skip_announcement`, uppercasing RFC 3986 percent-escapes in `normalize_segment`, XML 1.0 `S` whitespace `is_xml_ws` for `skip_ws`/`take_name`/`trim_end_matches` and strict `strip_prefix('x')` plus ASCII digit/hexdigit numeric character references in `onvif::discovery::xml`, manual redacting `Debug` on `Dedup`/`SourceLimiter`/`Admission`/`MultiEngine`/`Engine`), Device, Media, and opt-in Events / PullPoint, PTZ (`/onvif/ptz_service`, `onvif::ptz`, `ver20/ptz/wsdl`: `PtzController`, `FakePtzController`, bounded 16-preset store, strict finite `-1..=1`/`0..=1` coordinate validation, `parse_ptz_request`/`handle_ptz_request`), and Imaging (`/onvif/imaging_service`, `onvif::imaging`, `ver20/imaging/wsdl`: `ImagingController`, `FakeImagingController`, exposure/focus/white-balance/brightness/contrast/power-line settings and options validation, `parse_imaging_request`/`handle_imaging_request`) services, SOAP 1.2 (`VersionMismatch` -> HTTP `500`), WS-Security `UsernameToken` digest, HTTP Digest (`is_safe_quoted_char`, `qop` option trimming narrowed to `' '` to match `is_safe_quoted_char`, `is_valid_realm`/`sanitize_realm`, entropy fetched in `with_entropy` before hashing in `from_validated_realm`, `KnownDigestKey::parse` / `strip_digest_scheme`, `format_response_head` control-char stripping via `is_clean_header_char`, C1/SP/HTAB hardening on headers and `Connection` tokens while preserving `'\t'` via `is_clean_header_value`, shared `is_retryable_io` in `DeadlineIo`), and snapshot endpoint |
| `config` | TOML configuration, credential generation and storage, and per-camera logical slot and conflict validation (`src/config/slots.rs`: `ValidatedProcessConfig`, `MAX_CAMERA_SLOTS = 64`, `[[cameras]]` listener overlap, pairwise physical-claim disjointness, and MQTT target validation while preserving single-camera `Config::load` compatibility) |
| `supervisor` | Camera hot-plug, reconnect with backoff, session hygiene, battery and power telemetry, on-demand start and stop of the capture pipeline, idle still-stream direct snapshots (`SnapshotPolicy::RefreshIdleLiveViewDirect`, `validate_direct_snapshot`, non-generic `record_sample_only`, enforcing `STILL_MAX_PIXELS` before recording/publishing), `CameraError::StillInvalid(&'static str)` mapping Canon/Nikon `InvalidStill` to non-fatal still fallback rather than fatal reconnect `CameraError::Protocol`, and `CameraControl` / `ControlCapabilities` runtime dispatch (shared `control.rs` exposure/fixed-point helpers `MAX_EXPOSURE_TIME_TICKS`, `round_f32_to_u32_bounded`, and `ticks_to_exposure_us`; `sony_control` PTP imaging mapping over `PropertyTable` and `set_property`; and `v4l2_control` + `V4l2Session` ONVIF PTZ/Imaging dispatch batching multi-control reads/writes through `ControlBatch` / `V4l2Camera::batch_controls_async` over standard UVC V4L2 controls, with `read_optional_from_batch` routing through `classify_control_error`) |
| `service` | Explicit, idempotent native lifecycle for per-user `launchd` agents and Linux system/user `systemd` units, secure generated files (`Calls::native().read` in `src/service/files.rs` opens via `bounded_file::open_regular_nofollow`, bounds reads to `CONTROL_BYTES + 1`, and preserves `FileReadError::Io` `io::ErrorKind` while mapping non-regular files to `io::Error::other`) and persisted configuration; see [`service.md`](service.md) |

The `ptp` payload layer (`src/ptp/`) sits above the container codec:

- `Reader` / `Writer`: bounds-checked little-endian primitives, strict ISO 15740 PTP strings (count-prefixed valid UTF-16LE, NUL-terminated, at most 254 code units; verified spec-clean on the Sony A7 III, `ILCE-7M3`, `V200`, across `GetDeviceInfo`, `SDIOGetAllExtDevicePropInfo`, and `GetObjectInfo` during live-view and `RAW+JPEG` still-capture runs, with a backwards-compatible path to relax decoding later if another body requires it) and `u32`-counted arrays
- `DataType` / `Value`: every standard datatype code (scalars to 128 bits, arrays, strings), decoded and encoded by code
- `DeviceInfo`, `ObjectInfo`, `DevicePropDesc`: dataset decode and encode. Decoders are total (typed `CodecError`, never a panic) and ignore trailing padding
- `OperationCode`, `ResponseCode`, `EventCode`, `DevicePropCode`: `u16` newtypes with named constants. Vendor codes pass through; `Display` names standard codes and prints the rest as hex

### Session API

`PtpSession` exposes typed transactions, borrowed outgoing data, event polling, open/close state
and the session's monotonic clock, with `Send` futures. `Session<T>` retains its concrete API;
`Session::is_open` requires `!dirty && !in_flight`, `Session::open` resets dirty/in-flight handles
via `clear_halts_then_reset` before `open_with_recovery`, `Session::close` checks
`!open && !dirty && !in_flight` so closed sessions with lingering `dirty`/`in_flight` handles
trigger reset recovery, and `run_transaction` checks `!self.is_open()`.
Crate-internal `ptp::session::RetryBudget` (non-generic, exposing `RetryBudget::limit` and
skipping trailing zero sleeps via `pause_if_remaining`) and closure-free
`ptp::session::transaction_retrying_busy` (always executing
at least one attempt, re-checking remaining budget after sleeping to avoid trailing zero-sleep or
post-deadline retries, and preserving real `DEVICE_BUSY` response parameters) are shared across
`canon`, `fujifilm`, `nikon`, and `sony` (with `sony` using `RetryBudget` for wait loops).
`SonyCamera` is generic over a session rather than its transport, and `CameraFactory` constructs
its associated session with the supplied clock and recovers the acquired handle after cleanup.
Raw USB factories retain the endpoint's actual packet size for framing. This changes external
factory implementations and explicit `SonyCamera` type annotations; replace the former transport
parameter with `Session<TransportType>` for the raw implementation. No backend selection or
fallback is introduced.

### Experimental cooperative macOS acquisition

The off-by-default `macos-icc` feature adds `transport::icc`, an `IccSession` implementing `PtpSession`
over `ImageCaptureCore` (ICC), specified in [Cooperative macOS camera acquisition](macos-camera.md).
ICC owns the USB pipes, so it is a session, not a `Transport`: it cannot emulate pipes or recovery, and
it never forwards raw `OpenSession`/`CloseSession`. Caller deadlines do not cancel native work: one
retained native operation completes before close, and confirmed closure is required before reuse.
Quarantine bounds admission, but joined shutdown may remain unresolved indefinitely. The Sony layer is
shared, with one feature-gated refusal rule for ICC native failures (below). `camera_backend = "icc"` selects it ([#77](https://github.com/nredd/tethercam/issues/77)): the
main thread runs `transport::icc::run` and the whole async application runs as its joined worker, with
`cli::icc::IccFactory` as the `CameraFactory`. It selects by `camera_id` (exact, others never opened, absent
waits) or, unset, the sole discovered camera; `tethercam cameras` (`cli::cameras`) is the one place an
identifier is printed. A quarantine is terminal for the process, which exits non-zero
for the service manager to restart; the default stays raw USB and there is never an automatic fallback.

Native dependency justification (required for any dependency that links native code): the feature depends
on the registry crate `image-capture` `=0.1.0`, target-gated to macOS. It wraps Apple's `ImageCaptureCore`
through the `objc2` family, so all `unsafe` lives there and this repository stays `unsafe`-free. It links
only Apple system frameworks, vendors and compiles no C, and requires Rust 1.99 where enabled. The only
`deny.toml` entry is a ban on every newer version of it, because an unreviewed bump would change reviewed
unsafe code. Its licenses are already allowed. Validation is an AI-assisted independent source review (not
a certification) and one short real-camera sample; there is no production support claim. Linux USB,
simulator behavior, cross builds and the existing security and CI contracts are unchanged.

### Sony driver contract

- `SonyCamera::run(session, config, body)` is the only way to get a connected camera: it opens the session, runs the handshake, calls `body` and closes the session on every exit path (the body's error wins over a close error). A camera therefore cannot outlive its session, and a failure anywhere leaves the body un-wedged
- `SonyError` uses a manual sanitized `Debug`, formats `SonyError::Session` via `SessionError::static_category()`, and returns `Error::source() == None` (matching `CanonError`, `FujifilmError`, and `NikonError`). Callers can still match `SonyError::Session` for typed handling but must not log the inner error directly
- Handshake: `GetDeviceInfo` (must list `SDIOGetExtDeviceInfo`, else `SdioUnsupported`, usually a body outside PC Remote mode), `SDIOConnect` phases 1 and 2, `SDIOGetExtDeviceInfo` (retried while empty or busy), `SDIOConnect` phase 3, the first property table, then priority mode when the camera lists it as writable (`PropertyAccess::ReadWrite`)
- The driver requests the newest protocol generation (a model quirk may name another start) and uses whatever the camera answers. A refused 3.00 request (non-OK response, stall or timeout) falls back to 2.00 once: after a response the same session carries on, after a stall the session layer has reset the device, so the driver reopens the session and replays phases 1 and 2 first, leaving the camera un-wedged. Over `ImageCaptureCore` a native failure of the request counts the same way (the session is closed with confirmation, then reopened); a caller deadline does not, because native work is still outstanding. Refusing both is `SonyError::ProtocolRefused`, naming both attempts. The negotiated generation is: `Protocol::V200` (pre-2020 bodies, the measured a7 III) or `Protocol::V300` (modeled for `ILCE-7M4`, `ZV-E10`, `ILCE-6700`, `ILME-FX30`). The generations differ in the property table (`V300` enumerations carry separate `settable` and `reported` lists and tri-state `enabled` bytes including `DisplayOnly`; `V200` mixes controls into the stream) and in the `SDIOGetAllExtDevicePropInfo` parameters
- Capabilities (`Capabilities`) come from the advertised operations, the extended property and control lists and the property table (including `SilentShooting` and `UsbPowerSupply` on `V300`). The per-model exceptions live in `Quirks` (such as `extra_live_view_wait` and `usb_pd_capable`); nothing else keys on a model name
- Properties: `PropertyTable` from a full `SDIOGetAllExtDevicePropInfo` read, refreshed when a property-changed event arrives (`pump_events`; `pump_events_inner` returns changed `DevicePropCode`s and `pump_events_and_refresh`, used by `src/supervisor/sony_source.rs`, avoids duplicate `SDIOGetAllExtDevicePropInfo` reads during 5 s telemetry). Writes go through `set_property` (checked against the table: known, currently `ReadWrite`, right datatype; form-level `allows_set` validation is performed by higher-level controls such as `set_silent_shooting` and `host_priority_value`) and `control`; higher-level `V300` helpers expose `usb_power_status()` (`UsbPowerStatus`) and `silent_shooting()` / `set_silent_shooting()` (`SilentShooting`, checked against `allows_set`); silent writes refresh before planning and between writes, can partially apply because the camera operations are not atomic, and invalidate cached silent-shooting state on write or refresh failure while keeping `PropertyTable` intact (`silent_shooting()` returns `None` if neither property is exposed or if cached silent-shooting state was invalidated after a failed `set_silent_shooting` until a subsequent refresh succeeds)
- Waits (extended-info retries, live-view readiness, per-frame retries, capture completion) are elapsed-time deadlines (`Option<RetryBudget>` in `pump_events_inner`, `refresh_if_needed`, `sync_properties`, and `check_image_within`) on the session's injectable clock, covering time spent in transactions and event reads. The un-clamped remaining budget gates the start of each transaction and event poll (`remaining.is_zero()` is checked before clamping to `SonyConfig::event_poll_timeout`, so `event_poll_timeout == Duration::ZERO` still calls `poll_event_within(Duration::ZERO)` while budget remains) and caps retry pauses (`press_and_hold` checks `budget.pause_if_remaining` once per iteration). An in-flight transaction uses the normal session timeout and may finish after the wait budget, avoiding a reset of a healthy camera. A completed event-triggered property refresh is consumed before the budget gates another operation. Event polls use their own short timeout (`SonyConfig::event_poll_timeout`, via `Session::poll_event_within`), because an idle interrupt pipe holds a poll for the whole timeout on real hardware
- Live view: `wait_live_view_ready` polls the status property; `fetch_live_view_frame` / `next_live_view_frame` retries the `0xFFFFC002` fetch while the camera answers `InvalidObjectHandle` or `AccessDenied`, enforcing an `8 MiB` response cap via `PtpSession::receive_bounded` (falling back to `transaction` only on `SessionError::BoundedReceiveUnsupported`, such as `IccSession` and default-impl `PtpSession`s) before `extract_jpeg` (which also enforces the `8 MiB` cap with `LiveViewError::TooLarge { len, limit }`) strips the Sony header (offset and size of the JPEG, then the JPEG) in place; `parse_v300_live_view_header` also exposes total 16-byte `V300` header inspection including trailing focus-frame bounds
- Stills: `capture_still` stabilizes camera memory (`0xD215`) before pressing: while `0xD215` is in `1..0x8000` (capture or write still in progress from an earlier timed-out shot), it waits up to `capture_timeout` for it to finish or return to `0` (returning `CaptureTimeout` without pressing if it stays busy), and while `0xD215 >= 0x8000`, it drains up to four queued stale objects at `0xFFFFC001` along with pending events so a late still cannot land inside the next capture's window. It then half-presses, full-presses, looks for the image, and while focus indication (`0xD213`) reads `1` (focusing) keeps the shutter held up to 5 s (capped by `capture_timeout`) until `0xD213` leaves `1`, an image appears, or the hold budget expires. Both buttons are released (`FULL_PRESS=1` then `HALF_PRESS=1`) on every exit path. If no image has appeared yet, it waits up to the remaining `capture_timeout` for either `ObjectAdded` or `0xD215 >= 0x8000`, downloads handle `0xFFFFC001`, and drains up to four trailing queued objects from the same shot (such as the `.ARW` following `.JPG` in `RAW+JPEG`) plus their events so `0xD215` returns to `0`. Captured, stale and trailing object downloads use `SonyConfig::download_timeout` (default five minutes), independent of the capture wait budget
- Right after connecting, property values read as zero for a few seconds and live view is not ready. Battery readings (with fallback to `TOTAL_BATTERY_LEVEL_INDICATOR` / `TOTAL_BATTERY_REMAINING` when legacy properties are disabled on `V300`) and stale-image detection are only meaningful after `wait_live_view_ready`
- The simulated body (`transport::sim::sony`) models the handshake order, both table layouts (including `V300` `DisplayOnly` and dual enumerations), `ILCE-7M4`/`ZV-E10`/`ILCE-6700`/`ILME-FX30` presets, the warm-up, denied live-view fetches, shutter/autofocus (`0xD213`), busy/multi-object memory (`0xD215`) behavior, silent-mode/USB-power properties, focus-frame blocks, and injectable defects. It is an independent implementation of the protocol, not a mirror of the driver

### Canon EOS driver contract

- `CanonCamera::run(session, config, body)` is the only public way to construct a connected `CanonCamera<S>` (alongside crate-internal `connect_owned` / `close_owned`). It opens the `PtpSession`, verifies the Canon PTP vendor extension (`0x0000000B`) and the required EOS operations (`0x9114`, `0x9115`, `0x9116`, `0x9110`, `0x9153`), then uses the generic EOS sequence from `libgphoto2`'s `camera_prepare_canon_eos_capture` and live-view preamble (`camlibs/ptp2/config.c`, `library.c`): `SetRemoteMode(1)`, `SetEventMode(1)`, drain the initial `GetEventData` property dump (repeat until empty, as `ptp_check_eos_events`; malformed framing or 32 consecutive nonempty passes abort setup before `body`. The same bounds apply to teardown, which continues best effort), retry (pause, drain) up to nine times if `EVFOutputDevice` (`0xD1B0`) has not been reported, set `EVFMode` (`0xD1B1`, `u16`) to `1` only if it was reported and is not already `1` (a `DeviceBusy` `0x2019` answer is tolerated, as in movie mode), and set `EVFOutputDevice` (`u32`) to PC (`2`) only if it was reported with `(cur & !1) == 0`. `0xD1B3` is `EVFSharpness`, not the mode. The driver never turns `EVFMode` off
- By default (`CanonConfig::allow_mtp_alias == false`), generic sessions only admit the Canon PTP namespace (`0x0000000B`) and return `IdentityUnverified` for Microsoft (`0x00000006`) or MTP (`0xFFFFFFFF`) aliases before any EOS commands, because `PtpSession` exposes no transport-observed identity and manufacturer strings / opcode overlap are not independent evidence. Callers that independently verified the Canon USB VID (`0x04A9`) -- including `UsbPtpSource` when the opened USB handle confirms `vid_verified` -- opt in via `CanonConfig::allow_mtp_alias = true`, admitting those aliases only when all required EOS operations are advertised (otherwise `CanonError::Unsupported`). Live hardware verification remains open (see `docs/camera-support.md`)
- `CanonError` formats session failures as static categories in `Display` and `Debug` and does not expose the nested session error through `Error::source`. Callers can still match `CanonError::Session` for typed handling but must not log the inner error directly
- After `body`, teardown mirrors `camera_unprepare_canon_eos_capture` best effort, each step attempted while the session is open and the first error returned: `EVFOutputDevice = 0` (only if the PC output set was attempted), drain events, `SetRemoteMode(0)` (reset camera state), `SetRemoteMode(1)` (re-enable the camera display), `SetEventMode(0)`; `CloseSession` always runs after. Body errors win over teardown and close errors. If a body handles a transport failure that closed the session, `run` reports `SessionError::NotOpen` rather than claiming teardown succeeded. `TerminateViewfinder` (`0x9152`) is not sent because the driver enables live view through `EVFOutputDevice`, never `InitiateViewfinder` (`0x9151`). Teardown runs on every return path of `run`, but not if the returned future is dropped mid-run (no async `Drop`): the camera is then left in remote mode until power-cycled or the next session resets it. Events drained during the handshake and teardown are consumed, not returned
- `KeepDeviceOn` (`0x911D`) keepalive: when `0x911D` is advertised in `DeviceInfo`, `CanonCamera` sends `KeepDeviceOn` roughly every 10 s (`KEEP_DEVICE_ON_INTERVAL`) over the session's injectable clock during live-view fetching (`next_live_view_frame` / `next_live_view_arc`) and event polling (`pump_events` / `drain_telemetry_events`) using normal `Session::transaction` timeouts, tolerating `DeviceBusy` (`0x2019`) and `OperationNotSupported` (`0x2005`) while advancing the keepalive interval and propagating fatal/transport session errors
- `parse_events` decodes `GetEventData` (`0x9116`) little-endian length-prefixed record streams totally without panicking, into an `EventBatch { events, error }`. The stream ends at end-of-buffer or at the 8-byte terminator `08 00 00 00 00 00 00 00` (`size == 8 && event_code == 0`, `ptp_unpack_EOS_events`); later bytes are ignored. A `size < 8`, a record over `64 KiB`, a truncated header or record, and more than `1024` records are `EventStreamError`s that stop decoding but keep the events decoded before them, because the queue is destructively read. `CanonEvent` is `#[non_exhaustive]`: `ObjectAdded` (`0xC181`/`0xC1A7`, with `storage_id`, `size`, `filename`), `RequestObjectTransfer` (`0xC186`), `PropertyChanged` (`0xC189`, needs only the 4-byte property code and carries the raw value bytes, whose width depends on the property), and `Unknown`. Event `Debug` redacts filenames and property values while leaving the fields accessible to callers. A known code whose payload is too short for its `libgphoto2` field offsets decodes as `Unknown` and parsing continues. `pump_events` returns the `EventBatch` and updates tracked battery (`0xD111`, a `u16` enumeration, not a percentage: `0` low, `1` 50%, `2` 100%, `4` 75%, `5` 25%), EVF output (`0xD1B0`, `u32`), and EVF mode (`0xD1B1`, `u16`) state, each read at its own width. A short EVF value invalidates that property's previous report; setup cannot write it until a newer decodable report arrives
- `next_live_view_frame` calls `GetViewFinderData` (`0x9153`, parameters `0x00200000, 0, 0` as in `libgphoto2`), retrying boundedly on `0xA102` (`EVF_NOT_READY`) and `0x2019` (`DEVICE_BUSY`) over the session's injectable clock, and decodes the segmented response via `decode_live_view_frame`: `GetViewFinderData` returns a sequence of little-endian `(u32 length including the 8-byte header, u32 type, payload)` segments, not a bare JPEG. Types `1` and `11` carry the JPEG preview; other types (e.g. `9`, `17` histogram) are skipped. The decoder limits the already-buffered response to `8 MiB`, including headers, padding and metadata, before scanning. The fetch also requires `PtpSession::receive_bounded`: raw `Session` checks the container header before assembling its payload, enforcing the smaller of 8 MiB and `max_data_len`. A second data phase is rejected at the header; a response may carry at most five PTP parameter words. Backends without bounded receive refuse the fetch without submitting it. Standalone JPEG validation also caps padded input at 8 MiB and returns a compact frame. The first JPEG segment is checked for `SOI`/`EOI` and the `4 MiB` `MAX_LIVE_VIEW_BYTES` cap after trimming trailing NUL padding; truncated headers, lengths under 8 or past the buffer, and a payload with no JPEG segment are typed `LiveViewError`s, never panics
- `CanonCamera::capture_still` checks `GetObject` (`0x1009`) plus either `RemoteReleaseOn`/`RemoteReleaseOff` (`0x9128`/`0x9129`) or legacy `RemoteRelease` (`0x910F`), returning `CanonError::Unsupported` if absent, and returns `CanonError::CaptureTimeout` immediately when `capture_timeout` is zero before draining events or firing the shutter. Before pressing the shutter, it drains queued `GetEventData` (`0x9116`) batches via `drain_events` up to `MAX_DRAIN_PASSES` (`32`, returning `EventDrainMalformed` on malformed framing or `EventDrainExhausted` if nonempty batches persist), checking `budget.remaining(session.now()).is_zero()` before each pass, retrying transient `DEVICE_BUSY` (`0x2019`) within `capture_timeout`, and mapping exhaustion to `CanonError::CaptureTimeout`, and sends best-effort `CancelTransfer` (`0x9118`, gated on `has_op`) for any stale `RequestObjectTransfer` (`0xC186`) handle; `drain_telemetry_events` delegates to `ptp::session::transaction_retrying_busy` and reuses `apply_event_batch` (returning `CanonError::LiveViewNotReady` on zero timeout without sending `GetEventData`, closing post-sleep `GetEventData` overrun, preserving real `DEVICE_BUSY` response params, and calling `maybe_keep_device_on` once before polling), then returns the drained `EventBatch` after sending best-effort `CancelTransfer` for unsolicited `RequestObjectTransfer` records during telemetry polling. (Canon EOS PTP still events carry no per-shot sequence/correlation token, so draining prior events mitigates stale queue items without hardware-level shot ID correlation.) When `RemoteReleaseOn`/`Off` are supported, it triggers `ON(HALF_PRESS)` then `ON(FULL_PRESS)` (`release_button`) and always attempts best-effort `OFF` on awaited exits only for stages that succeeded while the session remains open; allowlisted non-fatal shutter refusals (`DeviceBusy`, `EVFNotReady`, `GeneralError`, `AccessDenied`, `StoreFull`, `StoreReadOnly`, `StoreNotAvailable`, `CaptureAlreadyTerminated`) map to `CanonError::CaptureRefused`, whereas `RemoteReleaseOff` errors (including after a shutter refusal when releasing fails), fatal PTP session responses (`0x2003` `SessionNotOpen`, `0x2004` `InvalidTransactionID`), and unrecognized response codes return `CanonError::Session` (`RemoteRelease` shares the same 8-code refusal allowlist). Starting the `CanonConfig::capture_timeout` (default 15 s) deadline after shutter release, `wait_for_capture_target` polls `GetEventData` (`0x9116`) (retrying transient `DEVICE_BUSY` `0x2019` within `capture_timeout`) updating tracked `EosState` until selecting a target: preferring JPEG (`0x3801`) `RequestObjectTransfer`, else first `RequestObjectTransfer`, else JPEG (`0x3801`) `ObjectAdded` (`0xC181`/`0xC1A7`) with size within `MAX_STILL_BYTES` (if a batch returns malformed framing, any decoded `RequestObjectTransfer` handles in that batch are cancelled best effort before returning `CanonError::EventDrainMalformed`). Unselected `RequestObjectTransfer` handles from the selected batch are likewise cancelled best effort after the `target` download completes or fails. In each of these paths (stale, unsolicited, malformed-batch, and unselected), duplicate `RequestObjectTransfer` handles within a batch are deduplicated in first-seen order before issuing `CancelTransfer`. It downloads via `PtpSession::receive_bounded` up to `MAX_STILL_BYTES` (`32 MiB`), sends `has_op`-gated `TransferComplete` (`0x9117`) on success (or best-effort `has_op`-gated `CancelTransfer` `0x9118` if `GetObject` fails after `RequestObjectTransfer`), rejects empty payloads with `CanonError::InvalidStill`, and returns `CapturedStill { handle, object_format, data }`. Live hardware validation remains open (see `docs/camera-support.md`). Camera, `CapturedStill`, and simulator `Debug` omit nested sessions and raw payloads
- `canon::sim::SimCanonSession` (under `test` / `test-support`) provides a deterministic in-memory `PtpSession` modeling warm-up retries, event draining, `ObjectAddedEx`/`ObjectAddedEx64`/`RequestObjectTransfer` event queuing, shutter still capture (`RemoteReleaseOn`/`Off`/`RemoteRelease`, `GetObject`, `TransferComplete`, `CancelTransfer`), a delayed initial property dump, `08 00 00 00 00 00 00 00`-terminated event streams, injected operation failures (transport faults model session loss regardless of selector), and teardown hygiene without hardware

### Fujifilm PTP driver contract

- `FujifilmCamera::run(session, config, body)` is the only public way to construct a connected `FujifilmCamera<S>` (alongside crate-internal `connect_owned` / `close_owned`). It opens the `PtpSession`, verifies the Fujifilm PTP vendor extension (`PTP_VENDOR_FUJI = 0x0000000E`; Fujifilm USB VID `0x04CB` is defined as `fujifilm::VENDOR_ID`) and required standard PTP operations (`GetDevicePropDesc` `0x1014`, `GetDevicePropValue` `0x1015`, `SetDevicePropValue` `0x1016`, `GetObjectInfo` `0x1008`, `GetObject` `0x1009`, plus `GetThumb` `0x100A` when `LiveViewMethod::GetThumb` is explicitly requested), following `libgphoto2` `camlibs/ptp2/ptp.h`, `library.c`, and `config.c`. By default (`FujifilmConfig::allow_mtp_alias == false`), Microsoft (`0x00000006`) and MTP (`0xFFFFFFFF`) aliases fail closed with `FujifilmError::IdentityUnverified` before any property or capture commands. When a caller opts in after USB VID verification (`FujifilmConfig::allow_mtp_alias = true`, set to `vid_verified` by `UsbPtpSource`), those aliases are admitted only when required operations and at least one Fujifilm tether property (`0xD215` `USB_MODE`, `0xD21C` `TETHER_MODE`, or `0xD212` `CAPTURE_STATE`) are advertised, so MTP playback-only bodies fail fast with `FujifilmError::Unsupported`
- During connect, `connect_fujifilm` shares one `started` budget across handshake steps (`ensure_prop_mode`, `CAPTURE_STATE`, `BATTERY_LEVEL`, and `drain_queued_events`) within `live_view_timeout`. Advertised Fujifilm X-series tether properties (`0xD215` `USB_MODE`, `0xD21C` `TETHER_MODE`, `0xD212` `CAPTURE_STATE`, and `0x5001` `BATTERY_LEVEL`) are queried via `GetDevicePropDesc`/`GetDevicePropValue` with bounded `DeviceBusy` (`0x2019`) retries through `ptp::session::transaction_retrying_busy` and `RetryBudget` (explicit `is_zero()` guards in `ensure_prop_mode` and `read_prop_u32` return `FujifilmError::LiveViewNotReady` without fabricating `DEVICE_BUSY`; real `DEVICE_BUSY` response params are preserved; and `pause_if_remaining` skips trailing zero sleeps when remaining budget hits zero). `USB_MODE` (`0xD215`) is switched to `1` (`PC_TETHER`) and `TETHER_MODE` (`0xD21C`) to `1` (`PC_LIVE_VIEW`) only when not already set, recording each prior scalar wire payload so `teardown` (sharing one `RetryBudget` with unguarded attempt-once calls to `transaction_retrying_busy`, so restores are attempted once even with zero or expired `live_view_timeout`) restores camera state best effort before `CloseSession` (body errors win over teardown and close errors; if `body` lost the session, teardown commands are skipped and `SessionError::NotOpen` is reported). Handshake finishes by draining up to `MAX_EVENT_DRAIN` (`32`) stale queued interrupt events via `drain_queued_events` bounded by `event_poll_timeout` and `live_view_timeout` (stopping cleanly without `CaptureTimeout` on budget exhaustion). `pump_events` likewise polls up to `MAX_EVENT_DRAIN` (`32`) interrupt events within `live_view_timeout` using `event_poll_timeout.min(rem)` (never hardcoded `Duration::ZERO`), checks remaining budget before refreshing a changed tracked property, and breaks cleanly (preserving drained events) if `poll_event_within` exhausts the budget or property refresh exhausts `DeviceBusy` retries
- `FujifilmError` formats nested `SessionError` values as static categories in `Display` and `Debug` with `Error::source()` returning `None`, and `CapturedStill` / `FujifilmCamera` / `SimFujifilmSession` omit raw session handles, filenames, and image payloads from `Debug`
- `next_live_view_frame` and `fetch_live_view_frame` read virtual preview object handle `0x80000001` (`libgphoto2` `preview_object`) via `PtpSession::receive_bounded` capped at `8 MiB`, using `GetThumb` (`0x100A`) or `GetObject` (`0x1009`) (`LiveViewMethod::Auto` prefers `GetThumb` when advertised and switches permanently to `GetObject` if `GetThumb` answers `OperationNotSupported` `0x2005`), retrying boundedly on `DeviceBusy` (`0x2019`), `NoThumbnailPresent` (`0x2010`), and `InvalidObjectHandle` (`0x2009`), and validating JPEG `SOI`/`EOI`, trailing NUL trimming, and the `4 MiB` `MAX_LIVE_VIEW_BYTES` limit (`decode_live_view_frame` / `validate_live_view_jpeg`)
- `capture_still` verifies `InitiateCapture` (`0x100E`) support, waits up to `capture_timeout` if `0xD212` reports busy (`1..0x8000`), drains up to `MAX_EVENT_DRAIN` (`32`) stale queued interrupt events via `drain_queued_events` bounded by `event_poll_timeout` and the remaining `capture_timeout` budget (returning `CaptureTimeout` on exhaustion), triggers `InitiateCapture(0, 0)` with bounded `DeviceBusy` (`0x2019`) retries (mapping allowlisted refusal codes `GeneralError` `0x2002`, `AccessDenied` `0x200F`, `StoreFull` `0x200C`, `StoreReadOnly` `0x200E`, `StoreNotAvailable` `0x2013`, and `CaptureAlreadyTerminated` `0x2018` to `FujifilmError::CaptureRefused`, while fatal `0x2003`/`0x2004` and unrecognized response codes return `FujifilmError::Session`), awaits `ObjectAdded` (`0x4002`) or `RequestObjectTransfer` (`0x4009`) via `poll_event_within` in `wait_for_captured_handle` (returning `CaptureTimeout` when `poll_event_within` exhausts the budget before refreshing a changed tracked property, and subtracting poll elapsed time from `poll_interval` retry sleeps), and downloads `GetObjectInfo` (`0x1008`, `64 KiB` cap) and `GetObject` (`0x1009`, `max_still_bytes` cap) through `PtpSession::receive_bounded`
- Total byte parsers (`parse_device_info`, `parse_device_prop_desc`, `parse_object_info`, `parse_prop_scalar`, `parse_events`, `decode_live_view_frame`, `validate_live_view_jpeg`) never panic or index out of bounds and carry `proptest` arbitrary-byte tests. `fujifilm::sim::SimFujifilmSession` (under `test` / `test-support`) models handshake, warm-up, `GetThumb`/`GetObject` fallback, `InitiateCapture` SDRAM events, and teardown hygiene without hardware (Refs #178)

### Nikon PTP driver contract

- `NikonCamera::run(session, config, body)` is the only public way to construct a connected `NikonCamera<S>` (alongside crate-internal `connect_owned` / `close_owned`). It opens the `PtpSession`, verifies the Nikon PTP vendor extension (`0x0000000A`) and the required live-view/event operations (`0x90C7` `GetEvent`, `0x9201` `StartLiveView`, `0x9202` `EndLiveView`, `0x9203` `GetLiveViewImg`), then executes the `libgphoto2`-aligned startup sequence under one shared `started` budget in `connect_nikon` (returning `NikonError::LiveViewNotReady` on zero `live_view_timeout` before marking `reached.camera_mode` or sending `ChangeCameraMode`, `StartLiveView`, or `EndLiveView`, and consolidating `change_camera_mode` and `start_live_view` onto `send_retrying_busy`): if `ChangeCameraMode` (`0x90C2`) is advertised, set host mode (`1`) retrying `DeviceBusy` (`0x2019`) within `live_view_timeout` (`ChangeCameraModeFailed` `0xA003` or `InvalidStatus` `0xA004` maps to `NikonError::LiveViewProhibited`); if `LiveViewProhibit` (`0xD1A4`) and `GetDevicePropValue` (`0x1015`) are advertised, read `0xD1A4` (`u32`, retrying `DeviceBusy` within `live_view_timeout` via `read_live_view_prohibit`) and fail fast with `NikonError::LiveViewProhibited { condition }` if non-zero; read `BatteryLevel` (`0x5001`, `u8` percentage, retrying `DeviceBusy` within `live_view_timeout` via `read_battery_level`) when advertised; invoke `StartLiveView` (`0x9201`, retrying `DeviceBusy` within `live_view_timeout`); and poll `DeviceReady` (`0x90C8`) if advertised. Crate-internal `NikonCamera::poll_telemetry` (wired in `src/supervisor/vendor_source.rs`) refreshes battery level and drains `GetEvent` under one `live_view_timeout` budget via Nikon's thin `send_retrying_busy` wrapper delegating to `ptp::session::transaction_retrying_busy` (making at least one attempt on positive `live_view_timeout`, returning `NikonError::LiveViewNotReady` when `live_view_timeout` is zero so an unsent transaction never fabricates `DEVICE_BUSY`, preserving `BusyTimeout::{LiveViewNotReady, PreserveBusy}` mapping, and dropping trailing zero sleeps), while public `NikonCamera::pump_events` stays single-shot
- By default (`NikonConfig::allow_mtp_alias == false`), generic sessions only admit `PTP_VENDOR_NIKON` (`0x0000000A`) and fail closed with `NikonError::IdentityUnverified` for Microsoft (`0x00000006`) or MTP (`0xFFFFFFFF`) aliases before any Nikon commands because `PtpSession` carries no transport USB VID (`0x04B0`). Callers that independently verified the Nikon USB VID (`UsbPtpSource` when `vid_verified` is true) opt in via `NikonConfig::allow_mtp_alias = true`, admitting those aliases only when all required Nikon operations are advertised (otherwise `NikonError::Unsupported`). Live hardware validation remains open (see `docs/camera-support.md`)
- `NikonError` formats session failures as static categories in `Display` and `Debug` without exposing nested session errors through `Error::source`. `NikonCamera`, `CapturedStill`, `SimNikonConfig`, and `SimNikonSession` `Debug` omit nested sessions and raw image/event payloads
- After `body` (whether `Ok` or `Err`), teardown sends best-effort `EndLiveView` (`0x9202`) if `StartLiveView` succeeded, `ChangeCameraMode(0)` (`0x90C2`) if host mode was attempted, and `CloseSession` unconditionally. Body errors win over teardown and close errors; after an `Ok` body, the first teardown or close error wins. If a transport error handled inside `body` closed the session, `run` reports `SessionError::NotOpen` rather than claiming teardown succeeded. Because Rust has no async `Drop`, dropping the `run` future mid-flight skips teardown
- `parse_events` decodes `GetEvent` (`0x90C7`) buffers (`count: u16` LE followed by `count` 6-byte `(code: u16, param: u32)` records) totally without panicking into `EventBatch { events, error }`. Empty buffers and zero counts decode empty; a 1-byte buffer yields `TruncatedCount`, a truncated record yields `TruncatedRecord`, and more than `MAX_EVENT_RECORDS` (`1024`) yields `TooManyRecords` while preserving all earlier decoded events. `NikonEvent` covers `ObjectAdded` (`0x4002`), `ObjectAddedInSdram` (`0xC101`), `CaptureCompleteRecInSdram` (`0xC102`), `CaptureComplete` (`0x400D`), `PropertyChanged` (`0x4006`), `AdvancedTransfer` (`0xC103`), and `Unknown`
- `next_live_view_frame` calls `GetLiveViewImg` (`0x9203`) via `PtpSession::receive_bounded` (capped at `8 MiB`), retrying boundedly on `DeviceBusy` (`0x2019`) and `NotLiveView` (`0xA00B`) over the session's injectable clock, and extracts the JPEG via `decode_live_view_frame`. `decode_live_view_frame` scans for the JPEG `SOI` marker (`0xFF 0xD8`) past Nikon's variable-length live-view header (capped at `MAX_LIVE_VIEW_HEADER_BYTES = 4096`), trims trailing NUL padding, and validates `EOI` (`0xFF 0xD9`) and `MAX_LIVE_VIEW_BYTES` (`4 MiB`). `validate_live_view_jpeg` validates bare JPEGs with optional trailing NUL padding up to `8 MiB`
- `capture_still` verifies `InitiateCaptureRecInSdram` (`0x90C0`) and `GetObject` (`0x1009`), drains up to `MAX_EVENT_DRAIN` (`32`) stale non-empty `GetEvent` (`0x90C7`) batches via `pump_events` within `capture_timeout` (retrying `DeviceBusy` `0x2019` without shortening the live transaction timeout and returning `CaptureTimeout` if the budget expires before draining completes), sends `0x90C0` (`0xFFFF_FFFF`) with bounded `DeviceBusy` retry (mapping `OutOfFocus` `0xA002`, `InvalidStatus` `0xA004`, `AccessDenied` `0x200F`, and `GeneralError` `0x2002` to `NikonError::CaptureRefused`), polls `DeviceReady` (`0x90C8`) and `GetEvent` (`0x90C7`) in `wait_for_sdram_handle` within `capture_timeout` (retrying transient `DeviceBusy` from `GetEvent` within the remaining budget) for `ObjectAddedInSdram` / `ObjectAdded` / `CaptureCompleteRecInSdram` (falling back to `SDRAM_OBJECT_HANDLE = 0xFFFF_0001`), downloads via `PtpSession::receive_bounded` up to `MAX_STILL_BYTES` (`32 MiB`), frees SDRAM with `DelImageSDRAM` (`0x90C3`, or `DeleteObject` `0x100B` fallback), and rejects empty still payloads. Crate-internal `capture_still_with_format` / `object_format` additionally query `GetObjectInfo` (`0x1008`, `64 KiB` cap via `ObjectInfo::decode`) before `GetObject` (`0x1009`) and before freeing SDRAM when advertised, returning `Ok(None)` when `0x1008` is absent or answers `OperationNotSupported`/`InvalidObjectHandle` so `UsbPtpSource` falls back to `0x3801` for `FF D8`-prefixed bytes or `0` otherwise
- `nikon::sim::SimNikonSession` (under `test` / `test-support`) provides a deterministic in-memory `PtpSession` modeling `ChangeCameraMode`, `LiveViewProhibit`, `StartLiveView`/`EndLiveView`, `DeviceReady`, `GetLiveViewImg` header + JPEG payloads, `GetEvent` record queues, delayed SDRAM still capture + `GetObject` + `DelImageSDRAM`, injected operation/parameter/nth failures, and session-losing transport faults without hardware

### Object detection core contract

`detect` (`src/detect/`) provides the local object detection layer for issue #113. With default
features it adds zero new external crate dependencies (including the pure-Rust MQTT 3.1.1 client);
enabling the off-by-default `detect-onnx` feature adds the pure-Rust `rten` ONNX runtime:

- `types`: validated `ObjectClass` (`Person`, `Vehicle`, with `COCO-80` class mapping),
  `NormalizedBox` (finite `[0.0, 1.0]` with `min < max`, area and IoU), `Detection`, bounded
  reusable `RgbFrame` (whose `Debug` reports dimensions and byte count only, never pixels), and
  `DetectionEvent` / `EventKind` / `EndReason` / `SampledFrameMeta`
- `preprocess`: reusable `Preprocessor` decoding JPEG bytes through `zune-jpeg` with structural
  EOI pre-validation and pixel/byte caps into `RgbFrame`, fixed-point bilinear letterbox packing
  into reusable CHW or HWC BGR `f32` tensors (`LetterboxSpec` presets for `NanoDet-Plus` BGR
  normalization and `YOLOX` unnormalized BGR with fill `114.0`, with `sample_bgr_normalized`
  using 2-pixel pair loads, separable `i32` delta math, branchless `u16::from_le_bytes`, and a
  `const` `FP_SHIFT` bounds assertion `5..=11`), `LetterboxTransform` box
  un-letterboxing, and deterministic class-wise `nms`
- `lifecycle`: pure, clock-independent `LifecycleTracker` keyed by `SampledFrameMeta`. All
  hysteresis (`enter_confidence`, `hold_confidence`, `min_consecutive_hits`), periodic
  `update_interval` and `idle_timeout` checks use monotonic `captured_mono` (`Instant`) so
  wall-clock NTP jumps cannot skew state, while emitted events stamp `started_utc_ms` and
  `event_utc_ms`. Duplicate `frame_seq` values within a session are ignored, stale results from
  older or disconnected `session_gen` generations are rejected, `on_camera_disconnected` emits
  `EventKind::Unavailable` rather than a fabricated clean object-left `End`, and `on_shutdown`
  emits `EventKind::End { reason: EndReason::Shutdown }`
- `fake`: `FakeDetector` implementing `Detector` with deterministic scripted detections and
  error injection so downstream tests and benchmarks run with zero ML weights
- `onnx` (off-by-default cargo feature `detect-onnx`): pure-Rust CPU ONNX detector (`OnnxDetector`)
  backed by [`rten`](https://docs.rs/rten/) (`default-features = false`, `onnx_format` only; pure
  Rust with no `cc`/`protoc` build scripts and `MIT OR Apache-2.0` licensing, raising MSRV to
  Rust 1.94). Loads explicitly installed local `.onnx` models via no-follow bounded reads
  (default 64 MiB cap) and constant-time `SHA-256` verification before parsing, executes on a
  bounded per-detector `rten::ThreadPool` (default 1 thread, `1..=64` via shared
  `detect::MAX_ONNX_THREADS` / `onnx::MAX_NUM_THREADS`, with module-scope
  `const _: () = assert!(MAX_NUM_THREADS == 64);`), and provides total pure-Rust
  post-processing decoders for `NanoDet-Plus` (320 / 416, DFL `reg_max = 7`) and `YOLOX-Nano`
  (416, raw grid offsets and pre-decoded modes)
- `mqtt`: zero-dependency pure-Rust MQTT 3.1.1 client (`MqttClient`, `MqttSink`, `TcpConnector`)
  and Home Assistant `event.mqtt` serializer (`MqttConfig::new` defaults `device_model` to
  `"USB camera bridge"`). Enforces non-empty redacted credentials (`Secret`), publishes retained
  availability (`online`/`offline` + LWT) and HA discovery documents, enforces `retain = false` by
  construction on all detection event publishes, uses a bounded non-blocking TTL queue
  (`MqttConfig::validate()` caps `queue_capacity` at `MAX_QUEUE_CAPACITY = 4096` and caps
  `io_timeout`, `backoff_initial`, `backoff_max`, and `event_ttl` at
  `crate::MAX_CONFIGURED_DURATION = Duration::from_hours(8760)`; `MqttConfig::event_ttl`, default `DEFAULT_EVENT_TTL` = `30 s`, rejecting zero and pruning
  expired messages on enqueue, disconnect, and dequeue) where `MqttStats::events_dropped` counts
  queue-full/closed drops, TTL expiries, post-dequeue broker `send_event` publish failures, and
  oversized outbound event payloads (`> MAX_PUBLISH_PAYLOAD_BYTES`, `SendEventOutcome::Oversized`,
  dropped without disconnecting the session while inbound `MqttError::PacketTooLarge` still
  disconnects) (while `/tethercam/status` `events_dropped` in `supervisor::counters` counts
  outbound MQTT queue drops for detection events and event-still notifications), rejects overlong MQTT
  variable-byte-integer (VBI) encodings, validates fixed server-packet flags and remaining lengths
  before slicing payloads (`decode_server_packet`), frames publish packets in a single allocation
  (`pack_publish_frame`), cancels stalled handshake/publish/ping I/O promptly on shutdown, bounds
  the entire offline-publish / `DISCONNECT` / flush / `stream.shutdown()` (TLS `close_notify`)
  graceful-disconnect sequence under one shared `io_timeout`, and reconnects with bounded
  exponential backoff
- `mqtt_tls` (off-by-default cargo feature `mqtt-tls`, issue #163): TLS-over-TCP connector
  (`MqttTlsConnector`, `MqttTlsConfig`, `MqttTlsError`) implementing `MqttConnector` via
  `tokio-rustls` + `rustls` (`ring` + `tls12`) + `rustls-pki-types` + `webpki-roots`. Supports
  TLS 1.2 and TLS 1.3 safe defaults only, never exposes any certificate-verification bypass,
  exclusively trusts operator-pinned PEM CA bundles (`ca_cert_path`, loaded via the shared
  bounded `O_NOFOLLOW | O_NONBLOCK` regular-file reader in `bounded_file`, max `1 MiB`) without
  mixing `webpki-roots`, and falls back to `webpki-roots` when `ca_cert_path` is unset. Client
  certificate authentication (mTLS) is deferred to a follow-up issue

Native dependency justification for `mqtt-tls` (`ring`, required for any dependency that compiles
or links native code): `mqtt-tls` is off by default, so default builds (`cargo build --release` /
`cargo install tethercam`) remain 100% pure Rust with zero TLS or C dependencies. `tethercam`,
`rustls`, and `rustls-webpki` all enforce `#![forbid(unsafe_code)]` at the network parser
boundary. `ring` (`0.17.14`) compiles C and assembly via its `build.rs` and is chosen because as
of 2026 no audited, production-grade pure-Rust `rustls::crypto::CryptoProvider` supports `x86_64`
+ `aarch64` + `armv7` with TLS 1.2/1.3 and RSA/ECDSA (`rustls-rustcrypto` is alpha, unaudited,
and marked `"DO NOT USE IN PRODUCTION"` with `RUSTSEC-2023-0071` on `rsa < 0.10`; `rustls-pure`
is TLS 1.3 only and drops RSA, breaking Let's Encrypt `ISRG Root X1` and RSA Mosquitto CAs;
`rustls-graviola` fails to compile on `armv7-unknown-linux-gnueabihf`, excludes Raspberry Pi 4,
and uses `unsafe` inline assembly; `rustls-scytale` targets unreleased `rustls 0.24-dev` with
zero audits; `embedded-tls` is TLS 1.3 only and unaudited; a bespoke in-repo provider would add
~600-1,000 LOC of unaudited TLS cryptography glue inside `tethercam`). `ring` + `rustls` +
`rustls-webpki` are Cure53-audited with zero open `RUSTSEC` advisories and support TLS 1.2 +
TLS 1.3 with RSA, ECDSA, and Ed25519 across Linux, macOS, and ARM. `deny.toml` allows `"ISC"`
(`ring`, `untrusted`, `rustls-webpki`), `"BSD-3-Clause"` (`subtle` via `rustls`), and
`"CDLA-Permissive-2.0"` (`webpki-roots`). Cross-checks (`make cross`, `.github/workflows/cross.yml`,
and `.github/workflows/release.yml`) install `gcc-aarch64-linux-gnu`, `libc6-dev-arm64-cross`,
`gcc-arm-linux-gnueabihf`, and `libc6-dev-armhf-cross` so `ring`'s `build.rs` cross-compiles
cleanly for `aarch64-unknown-linux-gnu` and `armv7-unknown-linux-gnueabihf`.

### Optional hardware H.264 encoding (`hw-vaapi`)

The off-by-default `hw-vaapi` feature enables Linux VA-API hardware H.264 encoding in
`media::vaapi` (`VaapiH264Encoder`).
`media::select` (`EncoderPreference`, `ConfiguredEncoder`, `configure_encoder`) provides the
runtime backend selection seam decoupled from `config` so `media` stays strictly below `config`
in layer order; `[streams] encoder = "software" | "auto" | "vaapi" | "videotoolbox"` and optional
absolute `streams.vaapi_device` (valid only with `"vaapi"` or `"auto"`) map into
`PipelineSettings` inside `supervisor::pipeline`. `VideoEncoder::VideoToolbox` /
`EncoderPreference::VideoToolbox` reserves the seam for a future `hw-videotoolbox` backend and
currently fails closed. `kodecs-vaapi` always encodes H.264 Main (`VAProfileH264Main`, CABAC,
level `>= 4.0`) regardless of requested `EncoderConfig::profile`, so `VaapiH264Encoder::config()`
reports `Profile::Main` and `supervisor::runtime::model_for_port` advertises `H264Profile::Main`
in ONVIF profiles when VA-API is active (`H264Profile::Baseline` for software). `encoder = "auto"`
falls back to software only at open time (never mid-stream). `kodecs-vaapi` requires
`bitrate_bps * 3 >= fps` (non-zero 3-frame HRD buffer), and any `EncodeError::Backend` poisons the
native session so callers must drop and recreate the encoder. For hardened systemd unit access,
see [Hardware VA-API encoding under systemd](service.md#hardware-va-api-encoding-under-systemd).

Native dependency justification for `hw-vaapi` (`tethercam-kodecs-vaapi`, aliased as
`kodecs-vaapi`; required for any dependency that loads native code): `hw-vaapi` is off by default,
so default builds remain pure Rust with zero native VA-API dependency. The feature consumes the
published crates.io fork releases `tethercam-kodecs-vaapi = "=0.6.1"` and transitive
`tethercam-kodecs-h264 = "=0.5.3"`, built from `nredd/kodecs` commit
`384ea9688107bc3348aa766ac58440c25cd13570` (crates.io package rename over audited hardening commit
`f04010432778e9b65470ec688002fea15ca1cb89`; no `[patch.crates-io]` or `vendor/` submodule
required). `tethercam-kodecs-vaapi` loads `libva-drm.so.2` at runtime via `dlopen` (`libloading`),
vendors and compiles zero C sources in this repository, and contains all `unsafe` inside the
dependency (`tethercam` keeps `#![forbid(unsafe_code)]`). `deny.toml` bans
`tethercam-kodecs-vaapi:>0.6.1` so any bump requires renewed audit; its `BSD-3-Clause` license is
already allowed.

Because `kodecs_vaapi::encode::Encoder` holds `Rc<Context>` and is intentionally `!Send`,
`VaapiH264Encoder` spawns a dedicated `"tethercam-vaapi"` OS worker thread, constructs and drops
the backend exclusively on that thread, validates bare SPS/PPS NAL units (`NAL_SPS`/`NAL_PPS`)
before returning, uses a persistent reply channel (`(reply_tx, reply_rx)` created once per encoder
instead of per frame, bundled with `tx` in `Option<WorkerChannel>`), moves a single reusable `NV12`
input scratch buffer (`i420_to_nv12`) to the worker and returns it only on `Ok` (`EncodeReply::Err`
drops `nv12`), moves the backend's freshly allocated Annex B `Vec<u8>` directly into `out`
(`*out = access_unit`) without an extra copy, and calls `poison()` on any `EncodeError::Backend`
(send, recv, validation, or backend failure) to drop both channel endpoints (`WorkerChannel`) and
free `nv12_scratch` so subsequent `encode` calls fast-fail before `i420_to_nv12` and the worker
exits without waiting for `Drop`. `VaapiOpenParams` carries `qp: 1..=51` and `sync_timeout: 5s`; the thin native leaf
`src/media/vaapi/native.rs` passes them through alongside `color: Color::BT601` (matching
limited-range BT.601 `I420Frame`). `Pipeline::prepare_async`, `Pipeline::reconfigure_decoded`, and `Pipeline::drop_processor_async` (run on every exit of `run_with_worker` and on early `serve_live` error paths) offload encoder construction and teardown onto `spawn_blocking_in_span` so thread-backed encoders (such as VA-API) never block or join worker threads on the Tokio executor and drivers that disallow concurrent encode sessions can resize cleanly.
`src/media/vaapi/native.rs` is the owner-approved hardware-only GPU leaf omitted across all
coverage scopes (`HW ENCODER LEAF:`), while `src/media/vaapi.rs` and `src/media/select.rs` remain
strictly enforced at 100.00% line/function/region coverage.

Runtime integration (`src/supervisor/detect.rs`, `src/supervisor/actor.rs`, `src/supervisor/runtime.rs`)
keeps `[detect]`, `[mqtt]`, and `[events]` disabled by default (`enabled = false`):
- `prepare_detection` (`src/supervisor/runtime.rs`) is async and offloads blocking `build_detector`
  (`src/supervisor/detect.rs`) ONNX model loading onto `spawn_blocking_in_span`; `build_detector`
  also runs `OnnxDetector::verify_shapes()` so both `tethercam run` and `tethercam doctor` catch
  `detect.model_format` shape mismatches during startup/preflight.
- `Supervisor` publishes `SampledFrame` (`FramePayload` + monotonic/UTC metadata, `session_gen`,
  `frame_seq`) into an optional `watch` slot with zero overhead when disabled, clears it to `None`
  on disconnect, and supports opt-in `detect.capture_when_idle` through the same serialized
  live-view fetch path.
- `DetectionWorker` runs at most one `spawn_blocking` inference at a time, reusing one
  `Preprocessor`, `RgbFrame`, and `Box<dyn Detector>`, decoding any `FramePayload` directly via
  `Preprocessor::decode_frame_into` (zero JPEG round-trip for raw `Yuyv`/`Nv12`/`Grey8`/`Y16`
  frames). Duplicate `frame_seq` values are skipped,
  sample intervals missed while busy increment `samples_skipped`, decode/detector errors increment
  `inference_errors` without affecting capture or RTSP, disconnect (and direct `session_gen`
  jumps observed in `DetectionWorker::inspect_sample`) emits `Unavailable` +
  `EventBroker::set_camera_unavailable()` immediately without waiting for idle timeout and
  invalidates stale `session_gen` results, fatal
  `detect_task` errors trigger `control.shutdown()` in `supervisor::runtime::serve_started` so
  runtime teardown proceeds cleanly, `RunSession::run` releases event-still MQTT handles via a
  single exit guard when `*self.state.stop.borrow()` is true (while `Supervisor::run` retains its
  guard before `source.release(camera)`), and shutdown
  joins in-flight inference, emits `End { Shutdown }`, flushes MQTT `"offline"` + `DISCONNECT`, and
  calls `EventBroker::shutdown()` before joining ONVIF HTTP threads. Opt-in
  `detect.capture_still_on_event` (gated by `detect.still_cooldown_secs`, default `60`, range
  `10..=86_400`) sends `EventKind::Start`-only triggers over a capacity-1 channel to `Supervisor`,
  enforces attempt-based cooldown on both sides with stale `session_gen` skipping, validates
  captured JPEGs (`0x3801`, SOI, structural bounds, `<= 32 MiB`, header-only `<= 100 MP`), retains
  only the latest image in memory (`EventStillStore`, served via authenticated
  `GET /tethercam/event-snapshot` and reported under `/tethercam/status` `"event_still"`), and
  publishes a non-retained metadata notification to `<topic_prefix>/events/still`. See
  [`detection.md`](detection.md).

### Native service contract

- `service::Manager` resolves platform/identity without installing anything. Its explicit
  `manage` operation owns only fixed standard paths; exact matching, ownership, permission,
  symlink and hardlink checks prevent replacing unrelated files. Privileged config and directory
  ownership changes use validated no-follow descriptor-relative opens and same-handle `fchown`,
  so an unprivileged service account cannot redirect root's chown through a replacement entry.
  A protected exact-template uninstall receipt survives unlink/sync/reload failures and authorizes
  only retry cleanup of the owned installation, never arbitrary cached manager jobs. Configuration uses the same
  protected `Config::load_or_create` identity/credential store as foreground setup and is retained
  on uninstall. Native argv contains only executable/config paths and fixed manager arguments,
  never secrets; external command output is not echoed and inherited environment is filtered
- Generated templates escape XML and systemd independently, including `%`, `$`, quotes and
  backslashes. Linux system scope requires root, a durable binary under `/usr` or `/opt`,
  `systemd-sysusers`, vendor-scoped USB udev access (Sony `054c`, plus Still Image Capture
  `060101` cameras from Canon `04a9`, Nikon `04b0`, and Fujifilm `04cb`), UVC `video4linux`
  `/dev/video*` access, and Logitech Brio (`046d:085e`/`046d:086b`) USB autosuspend disable. User
  scope never
  escalates or emits
  privileged namespace/device hardening that would guarantee startup failure
- On Linux, `Manager::new_instance` also supports per-instance `systemd` units
  (`tethercam@<name>.service`, concrete admin unit files in `/etc/systemd/system/` or
  `~/.config/systemd/user/`) with isolated per-instance config/state directories
  (`/var/lib/tethercam/<name>/config.toml` with `ReadWritePaths` for system installs) and
  `.uninstall` receipts (`macOS` rejects named instances with `Error::Unsupported`). These concrete
  units shadow the `.deb` package's vendor template `/usr/lib/systemd/system/tethercam@.service`
  (`/etc/tethercam/%i.toml`). Shared system `/etc/sysusers.d/tethercam.conf` and
  `/etc/udev/rules.d/70-tethercam.rules` files are removed on uninstall only when uninstalling an
  installed or resuming system unit that is the last remaining `tethercam` system unit or uninstall
  receipt
- Stop uses unlimited native timeouts (`TimeoutStopSec=infinity`, launchd `ExitTimeOut=0`),
  preserving the actor's joined five-minute still-download/session hygiene. A truly wedged
  process can delay uninstall/host shutdown; force-killing remains an explicit operator choice
- The process runner and concrete syscall table are narrow test seams. Tests execute real
  temp-root file lifecycles and generated-template native validators, never host daemon,
  account, udev or physical-camera lifecycle operations. Details and limitations: [`service.md`](service.md)
- Bounded systemd VA-API drop-in inspection (`VaapiSystemdDropin`, `SystemdDropinReport`,
  `inspect_vaapi_systemd_dropin`) lives in portable `service::dropin` and is consumed by
  `cli::diagnostics`

Unix modules share `rustix` under `cfg(unix)` with only `event`, `fs`, and `std` features for
safe `poll(2)` (ONVIF HTTP accept, WS-Discovery UDP receive, and V4L2 capture), descriptor-relative
`openat` with `NOFOLLOW`/`DIRECTORY`, and `fchown`. Standard Rust exposes path-based chown but not
these safe descriptor-relative or multi-fd poll operations. `rustix` is a permissively licensed
Rust syscall wrapper, already present transitively via `tempfile`; it vendors no C/C++ and requires
no native build. No local unsafe code, platform-number constants, or new license exception is needed.

### RTSP server contract

- `rtsp::MediaSource` hands the server ready RTP packets as bytes plus a `TrackInfo` (codec, clock
  rate, `fmtp`) for SDP. The server pulls only while a client is playing. `rtsp::source::ScriptedSource`
  supplies a finite or repeating packet list, optionally gated, or a channel-fed stream for tests and examples
- `on_first_subscriber` / `on_last_unsubscribe` fire on the first `PLAY` and the last leaver, so
  the supervisor can start and stop the capture pipeline. `Fanout` stores subscribers in a `Vec`
  (zero-clone single-subscriber delivery and batched drop-counter updates), selects on `control`,
  performs generation-checked EOF teardown so `on_last_unsubscribe()` runs promptly without racing
  a replacement stream, and uses `tokio::task::coop::consume_budget()` instead of per-packet
  `yield_now()` in its pump loop so always-ready sources yield cooperatively without extra requeue
  overhead
- `RtspServer::bind_mounts` puts distinct, non-nested stream paths on one configured listener
  (`rtsp::server::valid_path` rejects `?` and `#` query/fragment delimiters in mount paths).
  Authentication, connection/session caps, deadlines and UDP policy are shared across mounts;
  a session stays bound to the mount selected by its `SETUP`, with `rtsp::connection::uri_path`
  splitting `?`/`#` query and fragment suffixes before path lookup. `Session` response headers
  clamp `timeout` to `>= 1` second (`Connection::session_header`), while `ServerConfig::session_timeout` still enforces the exact configured `Duration` for server-side inactivity expiry (sub-second values are intended for tests). The primary mount's fan-out
  remains available through `fanout()`
- Each client has a bounded queue; a full queue drops packets for that client only; `Connection::drive()`
  reuses pinned `tokio::time::Sleep` timers across iterations for idle/session deadlines and RTCP
  report cadence
- Sessions are bound to the control connection that created them and die with it. `Connection::new`
  canonicalizes `peer` and `local` once (and `recv_udp_rtcp` canonicalizes peer source addresses)
  so dual-stack IPv4-mapped IPv6 UDP/RTCP sessions match cleanly. `ServerConfig::udp_ports`
  is validated up front (`validate_limits`) to require `start > 0` and at least one even/odd port
  pair. `SETUP` acquires
  the session permit before binding per-client UDP RTP/RTCP sockets (returning `503` when
  saturated without consuming ephemeral UDP ports), and UDP media goes only to that connection's
  peer address
- Digest nonces are server-issued, expire, and carry an `nc` high-water mark; a repeated `nc` is a
  replay. At nonce-table capacity, `Authenticator` evicts unauthenticated nonces before
  authenticated ones (oldest first within each tier). RTSP connections close after 16 consecutive
  unauthenticated `401` challenges (`MAX_UNAUTHENTICATED_CHALLENGES`, resetting to 0 on valid
  auth) as well as when `max_auth_failures` is reached
- RFC 2069 clients (`qop`-less `MD5`, e.g. live555-based) are accepted. Their nonce is valid only on
  the control connection that received it and until it expires; a correct digest on another
  connection or an expired nonce gets `401` with `stale=true`. Replay is therefore bounded to
  someone who already owns that TCP connection. `SHA-256` always requires `qop`
- Source hooks and polls run on one task per fan-out: a stop finishes cancelling the pump before
  the stop hook runs or a new start begins, so hooks lag the subscription slightly and never overlap

### CLI and supervisor contract

- `cli::Options::parse` is total over OS strings, rejects unknown/duplicate options, preserves
  non-UTF-8 foreground paths, and consumes at most eleven arguments. Multi-camera human
  `tethercam doctor` displays each slot's configured `slot.id()`, while `doctor --report` keeps
  1-based positional `slot: N` redaction and emits only
  allowlisted environment and camera categories; failures are fixed categories, not error sources.
  It retains available camera and frame fields when the first frame fails stream validation.
  It writes and flushes failures through the report's sink. The ICC executable shares one sink
  with its worker and cleanup watcher, preserving terminal exit statuses even if the sink fails.
  Library callers with borrowed writers receive buffered ICC worker output on normal return.
  The bounded `service`
  syntax accepts only `install|uninstall|status [--user] [--instance NAME]` and dispatches before runtime config,
  signals or USB access; service paths reject unsupported bytes/control characters and invalid instance names.
  `setup`, `probe`, `doctor`, `cameras [--backend usb|icc|v4l2] [--describe]` and `run`
  use explicit `Write` outputs. `tethercam cameras` defaults to the configured `camera_backend`
  (or `usb` when no default config file exists yet); when `--backend` overrides a single-slot
  config's backend, `dispatch_cameras` deduplicates unconfigured handling through
  `unconfigured_with_log` and a unified 4-arm match (dropping single-slot `[camera]` selectors
  and listing the requested backend unconfigured); on `usb`, `tethercam cameras` prints sanitized index, backend,
  `VID:PID`, USB topology port/bus info, product label, mode, `vendor=<name>`, and `(selected)` match without printing
  or logging raw USB serials, and `tethercam probe` prints each candidate's vendor name and mode (`Camera N: <vendor> USB mode <mode>`). `camera_backend = "v4l2"` and `[camera]` (`vendor_id`, `product_id`,
  redacted `serial`, `usb_port`, and V4L2-only `device_path`, `stream`, `width`/`height`,
  `pixel_format`, `idle_streaming`) plus optional `streams.max_width`/`max_height` (`320..=2040`
  even with `mjpeg = true`, `320..=4096` even when H.264-only) are validated fail-closed;
  conflicting legacy `camera_serial` and `[camera].serial` are rejected. On Linux,
  `camera_backend = "v4l2"` runs live over `NativeV4l2Bus` and `V4l2Source<B>` (`probe`, `doctor`,
  `doctor --report`, `run`, and sanitized `cameras --backend v4l2` (enumerating via
  `V4l2Bus::list_matching_devices`, appending sanitized `permission_denied`/`busy`/`disconnected`/`unreadable`
  probe-failure tags on unreadable nodes, and printing a skipped `/dev/video*` node note when
  enumeration skips inaccessible nodes); for live `doctor`, running
  bounded host `/sys` + `/dev` V4L2 checks for `/dev/video*` read/write access, `uvcvideo`
  USB 2.0/slower link speed, and USB `power/control=auto` autosuspend where sysfs evidence exists,
  emitting sanitized operator diagnostics or counts-only `--report` allowlisted fields); on
  non-Linux platforms, `camera_backend = "v4l2"` without `--simulate` fails closed with
  `cli::Error::V4l2UnsupportedOnPlatform`, while `--simulate JPEG --backend v4l2` (or
  `camera_backend = "v4l2"` + `--simulate JPEG`) runs end-to-end against `SimV4l2Bus`
  (`brio_4k_usb2()` by default, `brio_4k_usb3()` for explicit `NV12`) on any platform
  (`docs/v4l2-webcam.md`). Simulation ignores physical selectors while retaining stream, format,
  dimensions and idle policy; it does not open live V4L2 devices. Keep-warm simulation paces idle
  drains at the negotiated frame interval (or 100 ms when unavailable).
  Setup loads or atomically creates the existing config-layer
  credentials and UUID; it does not create a second identity or credential store
- The executable bridges the existing `log` facade into `tracing`. A scoped subscriber takes
  its maximum level from validated configuration. Lifecycle events are static and USB-open
  categories are the payload-free `OpenError` enum; no untrusted transport error, config Debug,
  URL, request body, credential or device serial is logged
- `Supervisor<S: CameraSource>` owns the only runtime camera session through the monomorphized,
  zero-box-per-frame `CameraSource` / `CameraSession` seam (`src/supervisor/source.rs`,
  `SourceCapabilities`, `StillObject`, `CameraError` (including `CameraError::StillInvalid(&'static str)`
  for non-fatal Canon/Nikon `InvalidStill` fallback in `src/supervisor/vendor_source.rs` and
  classified as `FirstFrameCause::Unclassified` in `src/cli/first_frame.rs`), `ProbeSummary`, `SessionBody`). `SonySource<F>`
  and `SonySession<T>` adapt any Sony `CameraFactory` (`IccFactory`, `Simulator`, or test factories)
  while preserving `Supervisor<SonySource<F>>::new` and `supervisor::serve` compatibility alongside
  general `Supervisor::from_source` and `supervisor::serve_source`. For native USB (`camera_backend = "usb"`),
  crate-internal `UsbPtpSource<F>` / `UsbPtpSession<S>` over `UsbBusFactory<NusbBus>` supports all four classified
  USB PTP vendors (`UsbVendor`: Sony, Canon, Nikon, Fujifilm): the direct four-variant `UsbPtpSession`
  enum delegates Sony to `SonySession` (`open_sony_ptp` / `close_sony_ptp` with full SDIO imaging controls and shutter still capture), while Canon, Nikon, and Fujifilm hold owned `CanonCamera`, `NikonCamera`, and `FujifilmCamera` instances constructed via `connect_owned` and torn down via `close_owned` so vendor teardown and `CloseSession` complete on every return path before `recover` and `release`. Their `poll_events` implementations also return `Ok(true)` on non-battery property changes (colocated in `src/supervisor/vendor_source.rs`, matching Sony) so `still_stream_fallback` reprobes full-resolution still capture from live-view fallback. `CameraFactory` / `VendorFactory` opens a transport, never a PTP session; `SonySource::run_session` and `UsbPtpSource::run_session`
  enforce exact open/handshake/close hygiene (body errors win over close errors) and recover handles
  (`IccHandle` quarantine state) before `release`. CLI diagnostics (`probe`, `doctor`, `doctor --report`)
  operate over `CameraSource`/`ProbeSummary` while preserving exact Sony output schemas. Native USB
  selection uses `usb::camera::select` with `UsbFilter` (`vendor_id`, `product_id`, redacted `serial`
  via `Config::effective_camera_serial` compared in constant time with `constant_time_eq`, `usb_port`), de-duplicating by bus address and failing closed
  with `OpenError::Ambiguous` (logging only the distinct candidate count) when more than one distinct
  camera matches. Factory-built unopened sessions preserve caller timeouts/limits while using
  the endpoint's actual 512/1024-byte geometry, including for `probe`. The first live-view frame
  determines actual dimensions and is the only source of them (see "Waiting for the camera"); ongoing capture is demanded by the first `PLAY` across any stream (`main`, `mjpeg`, or opt-in `sub`) and stops after all streams'
  last subscriber leaves. Each source updates only its own demand
  epoch through a typed slot selector; unsubscribing one source does not clear the others' demand.
  Missing/unplugged cameras poll with exponential `100 ms` to `5 s` backoff (`RETRY_MAX_DELAY`),
  while consecutive pre-ready session failures on an attached camera use a separate exponential
  `100 ms` to `60 s` backoff (`PRE_READY_MAX_DELAY`) in `ReconnectBackoff`; `pre_ready_delay` resets
  only on reaching live view (`was_ready`) or `Ok(None) | Err(OpenError::Disconnected)` (not
  `OpenError::Busy` or other open errors). Handshake refusals without `source.refusal_delay()`
  floor at `retry_delay.max(pre_ready_delay.min(5 s))`. `camera_disconnected` logs granular static
  `sony_session_*` reasons via `CameraError::reason` / `sony_session_reason` (see
  [Run counters](service.md#run-counters)), with `SessionError::classify` / `static_category`
  unifying `canon`/`nikon`/`fujifilm`, `supervisor::source` (sharing `map_session_error` with
  `supervisor::vendor_source`), and `cli::first_frame`.
  Live-view and still-stream fallback frame ticks in `src/supervisor/actor.rs` are anchored to
  `tick_start + frame_interval` (preserving post-capture `still_interval_ms` cadence for active
  still captures), and `sleep_until(telemetry)` is prioritized above `sleep_until(next_frame)` in
  the actor's `biased;` select so slow frame fetches cannot halve FPS or starve 5 s telemetry.
  Battery/power telemetry is refreshed while idle too
- Every handshake, frame fetch, capture, download and close is awaited to completion. Only
  idle waits (`park_idle`) and backoff timers enter cancellation `select!` branches. `CameraSource::run_session`
  always owns session cleanup, and `CameraSource::release` is async so backends such as `V4l2Source`
  offload blocking teardown (including stop-after-connect) onto Tokio's blocking pool without
  stalling sibling cameras inside the multi-camera coordinator. Shutdown never aborts a camera task, shortens a live transaction
  to a caller wait budget, or drops a shutter operation; the driver's normal transaction and
  five-minute still-download timeouts remain intact
- Camera-to-media delivery is one latest-frame `watch` slot. A `Pacer` driven by a monotonic,
  injectable clock supplies constant-rate output. Initial pipeline setup (`Pipeline::prepare_async`),
  per-frame decode/encode/RTP packetization, reconfigure (`Pipeline::maybe_reconfigure` /
  `reconfigure_decoded`), and final processor/encoder teardown (`Pipeline::drop_processor_async`,
  invoked on every exit of `run_with_worker` and on early `serve_live` error paths) run on
  `spawn_blocking_in_span` in at most one joined blocking-pool job, so CPU work and thread-backed
  encoder drops cannot stall PTP I/O, block the Tokio executor, or create an unbounded work queue. Each stream has a 512-packet queue and existing per-client queues still drop on
  full. New subscription generations discard stale packets. Unplug clears the retained image,
  forces the next H.264 IDR, and preserves the RTP timeline across the new pacer epoch.
  Per-run SSRCs, initial sequence numbers and timestamp origin use system entropy, with no
  fallback to predictable identifiers; reconnect keeps that identity and timeline
- ONVIF profiles advertise actual dimensions, configured frame rate/bitrate, H.264 Baseline
  `/live/main`, JPEG `/live/mjpeg`, and/or opt-in downscaled H.264 Baseline `/live/sub` (`[streams.sub]`, `SubStreamConfig`, disabled by default) on that one RTSP port. Valid mid-stream resolution and
  `FramePayload` transitions reconfigure both main and sub encoders, RTSP SDP/tracks, snapshot size check, and
  ONVIF `DeviceModel` in place while closing active RTSP sessions cleanly so clients reconnect at
  the new SDP; invalid dimensions still fail closed and end the run. Enabled JPEG is validated
  against RFC 2435 from the first frame, before any profile is advertised or stream served:
  compliant unscaled JPEGs pass through zero-copy; decodable non-RFC-2435 layouts with valid RFC
  2435 dimensions (`<= 2040`, `% 8 == 0`, such as 3-DQT/DRI webcam MJPEG) fall back to lazy cached
  baseline `4:2:0` re-encoding (`encode_i420_jpeg`); raw payloads (`Yuyv`, `Nv12`, `Grey8`, `Y16`)
  auto-align down to multiples of `8` within `2040x2040` when `mjpeg = true` (retaining native
  dimensions when `mjpeg = false`); and explicit `PipelineSettings::output_max_dims` (wired from
  `streams.still_stream_max_width`/`still_stream_max_height` in `CaptureMode::Still` and from
  optional `streams.max_width`/`max_height` in `CaptureMode::LiveView`) downscales via
  `scale_i420` (capped to `<= 2040` when `mjpeg = true`). Transient malformed live-view frames
  (`JpegError::Malformed` and transient `rtp::jpeg::JpegError` framing/truncation errors) are
  skipped up to 8 consecutive frames (`frame_decode_skipped`, counting `frames_dropped`, holding
  the last good frame via `Pacer::replace_latest` or clearing pacers before the first good frame),
  resetting only on a new distinct good frame, camera disconnect or session-generation change, or
  reconfigure, and failing closed on the 9th consecutive error. Pixel-cap, dimension,
  unsupported-format, encoder, packetizer (`ScanTooLarge`), and unscaled oversized or unaligned
  JPEG errors (`> 2040`, `% 8 != 0`) still fail closed on the first bad frame and end the run. Persisted `endpoint_uuid` drives WS-Discovery `EndpointReference`, `GetDeviceInformation` `SerialNumber`, and the fallback locally administered MAC. On Linux, `GetNetworkInterfaces` resolves the serving interface's real unicast L2 MAC from `/sys/class/net/<name>/address` by matching the accepted HTTP connection's local IP against `if_addrs`, falling back to the `endpoint_uuid`-derived MAC when unavailable (loopback, point-to-point, missing or non-unicast address), so controllers that match same-subnet WS-Discovery senders by L2 ARP MAC (UniFi Protect) do not create duplicate unadopted rows. Non-Linux platforms (including macOS) still use the fallback MAC until a platform lookup is added
- Authenticated snapshot requests use a four-entry bounded actor channel and execute between
  complete live-view transactions. Default: the reply is the newest live-view frame from the
  `frames` slot, with no shutter and no card write. Streaming keeps the slot at most one frame
  interval old. The actor remembers when it last fetched a frame; if that is over 2 s ago (nobody
  streaming, so live view is demand-driven and idle) it fetches one live-view frame first, so a
  snapshot request is its own demand for exactly one frame. A failed fetch is a live-view
  failure like any other: the request is refused and the session reconnects. The slot is empty
  exactly while no session is serving, so `Control::snapshot` fails immediately then, and the
  actor refuses requests queued when a session ends, and again at the start of each connect
  attempt (a request that raced the slot clearing), instead of serving them after a reconnect.
  Opt-in `streams.full_resolution_snapshot` (default off) instead captures/downloads a
  full-resolution still and validates the PTP JPEG object format/SOI before serving it. When a
  still fails without leaving the shutter pressed (capture unsupported such as a body without
  `StillCapture` or Movie mode, a non-fatal `SonyError::CaptureRefused` PTP device-refusal/busy
  response `0x200F`/`0x2019`/`0x2002` during `settle_memory` or `press_and_hold` where
  `release_shutter` succeeded cleanly, pre-capture memory settle timed out, no image within the wait
  budget such as an AF miss or Movie mode ignoring the shutter, or a RAW-only / malformed object
  after a clean capture), the actor logs `snapshot_still_fallback`, increments
  `snapshots_fallback`, and falls back to the live-view snapshot path (reusing a fresh live-view
  frame or refreshing live view if stale, subject to the same live-view size check and refusal
  rules) while keeping the session up (unless shutdown has already been requested, in which case
  the request is refused without starting a new live-view fetch). The same non-fatal refusal set
  keeps the session alive on opt-in event-triggered still capture (`event_stills_failed`). The
  driver only attempts both
  releases, so any other still error (a failed press or release, a transport or download error)
  ends the session as before, and the close cleans up without falling back. A snapshot caller's reply budget (10 s for live-view snapshots, 360 s only for opt-in stills,
  which can download for minutes) never cancels the actor's in-flight work. Shutdown drains queued replies as unavailable
- The foreground CLI `run` command loads `ValidatedProcessConfig` (`src/config/slots.rs`) and
  drives one or more logical slots (`MAX_CAMERA_SLOTS = 64`) through the locally polled process
  coordinator (`src/supervisor/coordinator.rs`: `PreparedSlot`, `coordinate_slots`,
  `SlotOutcome`, `SlotFailure`). Single-camera configurations (legacy top-level keys or a sole
  `[[cameras]]` slot) keep the exact single-camera path untouched (including `--backend` and
  `icc`). Multi-camera `[[cameras]]` configurations enforce non-empty `1..=64` slots, no mixing
  with top-level legacy keys, unique slot IDs and `endpoint_uuid`s, non-overlapping RTSP/ONVIF
  listener endpoints, no `icc` backend when `slots.len() > 1`, pairwise physical-claim
  disjointness for same-backend slots (`device_path` normalized lexically for `v4l2`, `usb_port`,
  constant-time `serial`, `vendor_id`, or `product_id`, with `stream` not treated as a physical
  disambiguator and cross-backend `usb` + `v4l2` slots allowed), and unique enabled MQTT
  `(broker_host, broker_port, topic_prefix)` targets (comparing `broker_host` ASCII
  case-insensitively after stripping trailing DNS root dots and canonicalizing IP literals, while
  keeping `topic_prefix` case-sensitive). Listener overlap checks
  canonicalize IPv4-mapped IPv6 (`::ffff:a.b.c.d`) to IPv4 and treat dual-stack IPv6 wildcard
  `::` as overlapping any IPv4 address (including `0.0.0.0`). Multi-camera `run` rejects
  `--backend`, runs `check_host_listeners` across all slots while holding every slot's bound
  `(rtsp, onvif)` `TcpListener` open across the loop before opening any camera, and hands those
  exact pre-bound sockets directly into `RtspServer::bind_pending_listener` and
  `HttpServer::start_listener` via `PreparedSlot::with_listeners` / `serve_source_attached`
  (preserving the public `serve_source` signature and eliminating the drop-and-rebind TOCTOU
  window; single-camera `run` reuses the same pre-bound handoff). Unless `--no-discovery` is
  passed, multi-camera `run` validates all slot endpoints up front via
  `discovery::DispatcherConfig::new` (unique `urn:uuid:` references, `<= 64` endpoints,
  worst-case `MAX_REPLY` size checks including `Config::idle` via a maximum-length IPv6 literal,
  and `<= 8` combined interfaces; scopes and service paths are validated earlier when each
  `discovery::Config` is constructed) and runs a single shared `discovery::Dispatcher` on one UDP
  `3702` socket set (`UdpTransport`). Each slot receives a single-owner, lock-free
  `discovery::EndpointHandle` that stays dormant until its first frame is published, emits
  `Hello` on activation, and emits `Bye` solely for that endpoint while releasing its watch and
  exclusive interfaces on stop or slot failure without disrupting siblings; if the shared
  dispatcher itself fails fatally, the coordinator shuts down all slots cleanly, logs
  `discovery_failed`, and returns the dispatcher error (prioritizing it over per-slot failures
  already logged via `slot_failed`). To prevent `N`-camera reflection amplification, the
  dispatcher's single shared `GlobalLimiter` is charged once per validated datagram before
  parsing (covering the first emitted reply and bounding CPU work on malformed/non-matching
  packets) and once per additional reply emitted for the same `Probe`, keeping worst-case
  reflected traffic across all `N` cameras and all sources bounded by
  `limits.global_per_second * MAX_REPLY` sustained (`14000` bytes/s default) and
  `limits.global_burst * MAX_REPLY` burst (`28000` bytes default), with a round-robin cursor
  preventing starvation when `N` exceeds available tokens and single-reply-only rollback
  metadata so a partial send failure cannot reset `dedup`. Tradeoff: when
  `N >= global_per_second`, a single on-link source sending one probe per second can consume the
  full global rate while total reflection remains bounded by `global_per_second * MAX_REPLY`. Multi-camera `run` fails closed on
  non-Linux when any slot uses `v4l2` without `--simulate`, supports both live (`UsbPtpSource<UsbBusFactory<NusbBus>>` +
  `NativeV4l2Bus` on Linux) and `--simulate JPEG` (`SonySource<Simulator>` +
  `V4l2Source<SimV4l2Bus>`), isolates slot failures without interrupting healthy peers, and
  awaits joined cleanup on shutdown. Live physical dual-camera Sony+UVC and UniFi
  Protect / Home Assistant multi-camera enrollment remain pending hardware verification (issue
  #197).
- `supervisor::serve` joins actor, media and network cleanup even after startup or media errors.
  A shutdown future requests a stop; callers must keep polling `serve` until completion rather
  than aborting/dropping it. SIGINT/SIGTERM registrations are installed before any CLI PTP
  session is opened. Enabled discovery sends `Bye`; RTSP closes all sessions; HTTP joins connection
  threads off the executor so a pending snapshot cannot deadlock the actor's shutdown

New glue dependencies are pure Rust: `tracing` with `std`, `tracing-subscriber` with formatting,
registry and facade bridging (no environment-filter language), `tracing-log` for the existing
`log` producers, and `if-addrs` without default features for local interface addresses/prefixes.
The Tokio `signal` feature supplies portable OS signal handling. These wrap platform APIs but
vendor no native codec, compile no C/C++, and add no external runtime executable.

`--simulate JPEG` (both USB and V4L2) requires a regular, non-symlink file of at most 16 MiB (`cli::simulator::read_jpeg` over `bounded_file::read_regular_file`). Each simulated device retains the JPEG selected at open through negotiation and stream shutdown. Explicit NV12 selects the simulated USB 3 preset. Simulation uses the selected V4L2 simulator or the Sony `SimCamera`, with the same actor,
pacer, encoders, packetizers and network servers and no USB enumeration. `--no-discovery` omits only multicast discovery. The fixture
example writes a synthetic image, while the steady-state `pipeline` benchmark keeps both real
RTSP clients subscribed outside its measured loop. Network integration tests authenticate ONVIF
profile/URI calls and snapshots, reassemble H.264 FU-A and JPEG scan data from actual RTP, unplug
and reconnect the simulator, and reopen the cleanly closed camera without a reset. Fault tests
cover malformed media after a valid startup frame, bounded queues, native worker failures,
clock/permission/port diagnostics and shutdown during Sony waits and shutter release.

## Waiting for the camera

Owner decision (issue #83): no stream resolution is advertised until a real live-view frame has
established it. A configured, declared or guessed resolution is rejected, and so is a remembered
one: without a frame there is no proof it is the same body in the same mode. The first frame is
also the only way to validate the JPEG layout for RFC 2435 and to build the H.264 SPS that goes
into the SDP, so those cannot be produced earlier either.

Options considered:

- Start listeners with a declared or remembered resolution: rejected by the owner. A wrong guess
  puts a wrong SPS and wrong ONVIF dimensions in front of Protect, which caches them, and would
  need a mismatch path that tears the service down anyway
- Keep everything fail-closed until the first frame, exposing state only in logs: rejected, a
  service with no camera has no listener for a client to ask, and the user gets no explanation
- Bind everything now, advertise nothing media-shaped, answer "not ready" on every media surface
  and publish format and profiles from the first frame: chosen. Smallest change, no guess

Binding RTSP and ONVIF HTTP at startup also fails a busy port or bad address immediately rather
than whenever a camera appears, and holds the ports while it is absent.

Client-visible behavior:

| Surface | Waiting (no frame yet) | Ready |
|---|---|---|
| RTSP `OPTIONS` | `200`, after Digest | `200` |
| RTSP `DESCRIBE` / `SETUP` | `503` with `Retry-After: 5`, after Digest auth. No SDP, no stream | SDP built from the first frame, streams as before |
| ONVIF Device, Media, and opt-in Events, PTZ, and Imaging services (every operation, including `GetProfiles`, `GetStreamUri`, `GetSnapshotUri`, `GetCapabilities`, Events/PullPoint, PTZ, and Imaging) | HTTP `503`, body `camera not ready`, before authentication | Normal |
| ONVIF snapshot endpoint | `401` challenge, then `503` once authenticated | Newest live-view JPEG |
| WS-Discovery | Sockets bound at startup (no usable interface yet waits, see below), but no `Hello`, no `ProbeMatch`: not announced | Announced; `Hello` goes out when the first frame arrives |
| `GET /tethercam/status` on the ONVIF port | Digest-authenticated JSON: `{"camera":"waiting"}` as before, with the run counters appended | `{"camera":"ready","battery_percent":87,"power":"usb"}` as before, with the run counters appended (battery fields only when the camera reports them) |

Why `503` before authentication on the ONVIF services: Home Assistant's ONVIF integration retries
transport errors and `503` with backoff but stops and prompts the user on authentication
failures, and WS-Security clients cannot answer a Digest challenge. The cost is that anyone on the
LAN can see the bridge has no camera; the status endpoint, with battery and power, is
authenticated. RTSP keeps authentication first because Digest is mandatory there. A `503` with
`Retry-After` is RTSP 1.0's and HTTP's "up, not yet"; an empty profile list or a fake SDP would
be a wrong answer instead. Discovery is withheld because an adopted-but-unserviceable device is
worse than a late one: Protect would list a camera it cannot pull a stream from. Same-subnet
multicast discovery with Protect (`7.3.74` / UniFi OS `6.0.19`) was diagnosed to a mismatch
between the L2 ARP MAC of WS-Discovery traffic and the `endpoint_uuid`-derived `HwAddress`
previously returned by `GetNetworkInterfaces`; Linux now reports the serving interface's real
unicast MAC when available, while final production-binary re-adoption verification remains tracked
in issues #112 and #33.

Transitions:

- The status reads `ready` when the camera session reaches live view, a moment before the
  runtime has published the streams and model from that frame; RTSP and ONVIF answer `503`
  (retry) for that gap. `stopped` appears only during shutdown
- Waiting to ready: the first frame builds the pipeline, publishes the RTSP streams and the ONVIF
  model, writes the `Serving authenticated RTSP and ONVIF` line, then starts discovery. The discovery
  socket is bound at startup but not read until then, so a probe sent while waiting sits in the
  socket buffer and is answered when the responder starts. That ordering (discovery only after the
  publish) is by construction in `serve_live` and is not asserted by a network test
- Ready to waiting (unplug, camera power-cycle): listeners stay up and the published format is
  kept. The frame slot is cleared, so snapshots fail at once (`503`), the status reads
  `waiting`, streams carry no stale frames and RTSP clients keep their connection. ONVIF
  Device and Media keep answering with the profiles and dimensions already described, and RTSP
  `DESCRIBE` keeps returning the current SDP until a new frame with different dimensions arrives.
  Discovery keeps announcing and sends no `Bye`: the device is still the same device, only without
  video
- Waiting to ready again, and mid-stream resolution changes (issue #166, superseding #103): every
  frame that reaches the pipeline has its JPEG header size checked, whether or not anyone is
  streaming. If the dimensions match the active format, streaming continues untouched. If the
  dimensions differ, `Pipeline::maybe_reconfigure` first offloads `decode_and_validate_frame` onto
  `spawn_blocking_in_span` (even dimensions for H.264, `<= 2040` and `% 8 == 0` when `mjpeg = true`,
  filtering transient malformed frames through `FrameHealth` without dropping active encoders):
  invalid dimensions still fail closed with `Err(PipelineError)` so the run exits cleanly without
  serving unusable media. On a valid dimension change, `Pipeline::reconfigure_decoded` reconfigures
  in place without exiting the process, closing the USB PTP session, disconnecting MQTT, expiring
  ONVIF `PullPoint` subscriptions, or emitting WS-Discovery `Bye`/`Hello` churn: it drops active
  encoders (including VA-API worker thread joins) and opens replacement encoders
  (`open_validated_encoders`) on `spawn_blocking_in_span`, drains queued `RuntimeSource` packets, clears the pacer and encoder epochs, updates `RuntimeSource`'s
  `TrackInfo` (fresh RFC 6184 lowercase `profile-level-id` from SPS bytes `1..=3` when >= 4 bytes
  alongside `packetization-mode=1` and `sprop-parameter-sets`, via `rtp::h264::ParameterSets`),
  `Control::format`, and `OnvifService`'s
  `DeviceModel`, resets active RTSP fan-outs and increments the RTSP `format_gen` watch channel
  so connections negotiated on the superseded format close cleanly and reconnect via `DESCRIBE` ->
  `SETUP` -> `PLAY` at the new resolution, increments `resolution_changes`, logs
  `stream_resolution_changed`, and immediately encodes the triggering frame as the first keyframe
  (SPS+PPS+IDR) of the new generation. Measured on a real Sony A7 III (`ILCE-7M3`, `V200`, native
  Linux `nusb`): live-view JPEGs are 1024x680 in photo 3:2 (`P` mode) and 1024x576 in photo 16:9
  (`P` mode) and movie mode, while on-body Focus Magnifier is greyed out in PC Remote mode. A
  frame without a readable header is left to processing, which reports it
- Live-view snapshots keep the same size check before the reply: the camera actor compares the
  newest frame's JPEG header size with the currently published `Control::format`, refusing a
  mismatched frame (`503`, `snapshot_size_mismatch` event) during the brief window before the
  pipeline publishes the new format so no snapshot is served under stale profile dimensions; once
  the pipeline updates `Control::format` and `DeviceModel`, snapshots succeed at the new size.
  Opt-in full-resolution stills are a different image by design and are not compared when a still
  succeeds; a live-view fallback after a non-fatal still failure uses the same live-view path and
  size check

Logs carry static events: `waiting_camera` and `runtime_listening` at startup, `camera_ready` on
every session that reaches live view, `camera_disconnected` (with sanitized static `reason` from
`CameraError::reason`), `runtime_ready` for the first frame (including `encoder`, naming the active
H.264 backend on main or sub, or `"none"` when no H.264 encoder is active), `runtime_failed` (with
sanitized static `reason` from `RunError::reason`), and `slot_failed` (with `category` and
sanitized static `reason` from `RunError::reason`, also carried in `SlotOutcome`'s `Debug` and
`SlotOutcome::reason`). `PipelineError::reason`, `RunError::reason`, and `CameraError::reason`
return static `snake_case` tags and never interpolate nested transport, protocol, configuration,
or I/O text. The foreground command prints `Listening for RTSP and ONVIF; waiting for a camera.`
first (preceded by a `WARNING:` notice and `still_stream_shutter_warning` event when opt-in
`streams.capture_mode = "still"` is active).

## Network interface changes

Unattended availability across NIC loss and a new NIC needs no restart or config edit, within these limits:

- The TCP listeners are not touched. With the default wildcard `rtsp_address`/`onvif_address` they accept on any interface, and `GetStreamUri`, `GetSnapshotUri` and the RTSP URLs/SDP (`o=` and `c=` lines) are built from the accepted connection's local address (canonicalizing IPv4-mapped IPv6 addresses via `IpAddr::to_canonical` in `OnvifService::soap` and `rtsp::sdp::TrackInfo::to_sdp` so dual-stack listeners emit clean IPv4 URLs and `IN IP4` SDP lines), so every client gets an address it reached. A pinned address is bound literally (deliberate: LAN safety) and is unreachable while it is gone
- WS-Discovery follows the host. `discovery::Config::with_watch` attaches a `Watch`; `Responder::run` (and multi-endpoint `Dispatcher::run`, polling each endpoint's watch and rebinding the shared interface union once) polls it every `WATCH_INTERVAL` (5 s) with the same selection as startup (`cli::diagnostics::Selector`, whose `Selector::new` canonicalizes `cfg.onvif_address.to_canonical()` alongside `cli::Command::Setup`'s printed ONVIF URL so IPv4-mapped IPv6 addresses resolve cleanly: up, not loopback, IPv4 link-local or point-to-point unless named, matching `interface` and `onvif_address`). On a change it asks `Transport::rebind` for sockets that serve exactly the new set, re-applies the mask and link-local rule and sends `Hello` only for interfaces that were not served before. `MessageID` history, rate limits and the `AppSequence` instance carry over. A failed enumeration keeps the current set. Past 8 interfaces the ones already served stay and the rest are cut in the order given (deterministic, logged, narrow with `interface`); an absent interface is never kept to make room. Anything else that cannot be served (no socket can be built, an invalid interface) advertises nothing, never a vanished address, until a later poll succeeds. An interface that cannot bind or join is skipped and claims no subnet; it is retried with a doubling delay (5 s up to 5 min) so logs and sockets are not churned. A rebind keeps the descriptors of interfaces that were already bound. `Config::serving` (and `DispatcherConfig::serving`) makes the engine's interface list and the transport's sockets the same list after masking (startup and refresh share it); when `DispatcherConfig::serving` masks out a startup interface from the combined union, `Dispatcher::new` marks it unbound so `poll_watch` retries it after the watch interval with the same doubling backoff. `DispatcherConfig::new` rejects more than 8 combined interfaces at startup, while runtime watch updates cap the union at 8. Queued replies and `Hello`s are renumbered to their interface's new index; those whose interface or `XAddrs` went away are dropped together with the answered-probe memory of just those requests, so the client's retransmit is answered while everything already answered stays suppressed. Startup applies the same cut. Single-endpoint `onvif::discovery::Engine` delegates onto `MultiEngine` (matching `Responder` -> `Dispatcher`, with `MultiEngine::handle_tagged` returning non-empty `(TaggedReply, Vec<TaggedReply>)`)
- Discovery sockets bind the wildcard address and do not identify the actual arrival interface. `UdpTransport` shares one UDP socket per distinct multicast interface (IPv4 address or IPv6 interface index) instead of opening duplicate sockets when multiple entries share the same IPv6 index (such as link-local plus global) or IPv4 address, and reuses healthy sockets by that key across rebinds while keeping each usable interface index mapped to its socket. To avoid `unsafe` for `IP_PKTINFO`, the responder infers the arrival interface from the sender's subnet: the most-specific matching prefix wins, with ties going to the first served entry. A scoped IPv6 sender only matches its scope's interface. On a multi-homed host with overlapping subnets, a reply can advertise the wrong `XAddrs`; select the intended `interface` to restrict discovery. For IPv6 link-local clients, keep `onvif_address = "::"` and provide a non-link-local IPv6 address on that interface to advertise. Pinning a specific IPv6 `onvif_address` prevents discovery from link-local IPv6 clients: it excludes the link-local entry, or leaves no advertisable entry if the pinned address is link-local. A specific `onvif_address` also pins the ONVIF TCP listener
- No interface at start is not an error: `discovery::Config::idle` serves nothing until the watch finds one. Nothing is sent when an interface vanishes (it cannot be): no `Bye`, the address simply stops being advertised
- Endpoint identity (`EndpointReference`, `SerialNumber`) and credentials still derive from the persisted `endpoint_uuid` and config and do not depend on the NIC. On Linux, `GetNetworkInterfaces` reports the serving interface's real unicast L2 MAC (resolved per request from the connection's local IP, falling back to the `endpoint_uuid`-derived MAC when unavailable); non-Linux platforms (including macOS) still use the fallback MAC
- Limit: a flap shorter than one poll (same interface, same address) is invisible, so a multicast group membership the OS dropped is not rejoined until that interface is absent for at least one poll or its address, prefix length or index changes, or the service restarts; unicast probes and TCP are unaffected
- Not possible: an established RTSP or HTTP connection cannot migrate to a new server address, and a client that stored the old address keeps using it until it rediscovers or re-reads `GetStreamUri`. A `Hello` reaches only clients that listen for one

## Streams

The camera produces two things over USB:

- **Live view**: JPEG frames, roughly 1024x680 at about 15 fps on an a7 III. This is the
  only motion video available over USB on bodies without a UVC streaming mode
- **Stills**: full sensor resolution, on demand. Used for ONVIF snapshots only when
  `streams.full_resolution_snapshot` is enabled, for detection events when
  `detect.capture_still_on_event` is enabled, or for opt-in low-FPS full-resolution still streaming
  (`streams.capture_mode = "still"`, issue #168)

They map to:

- **Main RTSP stream**: live view re-encoded as H.264, constant frame rate (default), or opt-in
  downscaled full-resolution stills (`streams.capture_mode = "still"`, requiring dual opt-in
  `streams.allow_shutter_stream = true`, `still_interval_ms` in `2_000..=3_600_000`, and even
  `still_stream_max_width` `320..=1920` / `still_stream_max_height` `240..=1080`, downscaled via
  `media::scale_i420` to multiples of `8`, e.g. `6000x4000 -> 1616x1080`). In `Still` mode,
  `Processor` raises `JpegDecoder`'s pixel cap to `100 MP`, caches the decoded + downscaled
  `I420Frame` (and cached RFC 2435 baseline `4:2:0` JPEG when `mjpeg = true` or detection samples)
  keyed by incoming `Arc<[u8]>` pointer identity so duplicate pacer ticks at `streams.frame_rate`
  skip full-res decode/downscale, and `Supervisor` enforces a strict zero-idle-shutter rule (never
  calling `capture_still()` while `demand_active == false`; `detect.capture_when_idle = true` polls
  `next_live_view_frame()`, and redundant `detect.capture_still_on_event` actuations are skipped
  cleanly). Next stills are scheduled `still_interval_ms` after the previous `capture_still()`
  completes. When `!camera.supports(Capability::StillCapture)` or `capture_still()` fails
  non-fatally (`CaptureUnsupported`, `CaptureRefused`, `CaptureTimeout`, or non-JPEG/RAW-only
  payload), `Supervisor` logs `still_stream_fallback_live_view`, exposes
  `"capture_mode":"still","still_stream_fallback":true` on `/tethercam/status`, falls back cleanly
  to `next_live_view_frame()` using `#166` in-place resolution reconfiguration (`1616x1080 <->
  1024x680`) without exiting the process, and re-probes still capture only on reconnect or relevant
  camera property change with exponential backoff (`5 s`..`60 s`). Because Sony PTP cannot portably
  verify Silent Shooting across bodies (notably A7 III / `V200`), startup emits both a structured
  `still_stream_shutter_warning` log and a CLI notice reminding the operator to enable Silent
  Shooting on the camera body. `Control` tracks both `source_dims` (checked with a `100 MP` header
  cap on `/onvif/snapshot/main`) and `output_dims` (advertised by RTSP SDP and ONVIF profiles)
- **MJPEG RTSP stream**: RFC 2435 compliant unscaled JPEGs passed through untouched (zero
  transcode cost for Sony live view), or lazy cached baseline `4:2:0` RFC 2435 JPEGs encoded once
  per fresh frame `Arc` via pure-Rust `jpeg-encoder` (`encode_i420_jpeg`) only when an MJPEG
  subscriber is active (`jpeg_epoch != 0`) for downscaled stills (`output_max_dims`), raw pixel
  frames (`Yuyv`, `Nv12`, `Grey8`, `Y16`, auto-aligned down to multiples of `8` within `2040x2040`),
  or decodable non-RFC-2435 JPEG layouts with valid RFC 2435 dimensions (such as 3-DQT/DRI webcam
  MJPEG); when only H.264/sub needs cross-stream `FrameHealth` checks on unscaled JPEG input,
  `DecodeCache::validate_rfc2435_jpeg` validates passthrough zero-copy separately from
  `ensure_rfc2435_jpeg`
- **Sub H.264 RTSP stream (opt-in `[streams.sub]`)**: disabled by default (`enabled = false`,
  `max_width = 640`, `max_height = 480`, `bitrate = 500_000`, `frame_rate = 15`). When enabled,
  exposes `/live/sub` and ONVIF profile `sub` (`video_encoder_sub`) using `media::scale_i420`
  (preserving aspect ratio and aligning down to multiples of `8`) and a second `SoftwareH264Encoder`
  paced on its own `Pacer` at `streams.sub.frame_rate`. Strictly demand-gated (`sub_epoch != 0`):
  zero `scale_i420` or H.264 encode CPU is spent when `/live/sub` has no active subscribers, shared
  `DecodeCache` avoids decoding twice when both `main` and `sub` are active, shares
  `decode_and_scale` to bypass `decode_buf` on unscaled or already-fitting raw frames and swap
  `decode_buf`/`frame` on already-fitting JPEGs, preserves `cached_jpeg` in `ensure_i420` when
  `Arc::ptr_eq` matches (keeping atomic `need_i420` validation in `Processor::process`), and uses
  an `Arc::ptr_eq` scale cache to skip redundant scaling across duplicate pacer ticks. `#166` live mid-stream resolution
  changes update both main and sub encoders, RTSP `TrackInfo` SDPs, and ONVIF `DeviceModel` profiles
  in place
- **ONVIF snapshot**: the newest frame from the `frames` slot by default, so polling NVRs never
  fire the shutter: the async camera actor validates `source_dims` and hands off the `FramePayload`
  handle via `Arc` clone without copying pixels or encoding on the Tokio executor; on the caller's
  blocking HTTP thread (`Control::request_snapshot`), `FramePayload::Jpeg` bytes are returned
  without transcoding while raw pixel payloads (`Yuyv`, `Nv12`, `Grey8`, `Y16`) are converted via
  `frame_to_i420` and encoded as a baseline JPEG (`encode_i420_jpeg`). Optionally
  (`streams.full_resolution_snapshot`) a full-resolution still, falling back to the live-view
  snapshot path (logged as `snapshot_still_fallback` and counted in `snapshots_fallback`) when a
  still fails non-fatally (e.g. Movie mode, AF miss, RAW-only, or unsupported capture). The camera
  allows one PTP session, so a still briefly pauses live view; the supervisor serializes the two

## Security model

- RTSP: Digest authentication on every request, including from loopback (`rtsp::digest` rejects empty `qop=""` instead of falling back to RFC 2069 legacy mode, and `DigestParams::parse` rejects invalid RFC 9110 parameter keys and trailing bytes after quoted values). `write_or_stop` and the inner `Connection::drive()` stop check unblock stalled or idle RTSP connections on shutdown. Response debug output reports body length without body bytes
- ONVIF: An allocation-free XML preflight limits nesting, elements, 64 attributes per element,
  32 namespace declarations, 256-byte names and namespace URIs, and 4096-byte attribute values
  before namespace resolution. DTDs, entity declarations, CDATA and processing
  instructions other than the XML declaration are rejected. SOAP conversion also limits copied
  strings to four times the input size before allocating the owned tree. Request debug output redacts
  credentials and bodies; response debug output reports only body length, and WS-Security replay
  cache contents are redacted. WS-Security `UsernameToken` uses password digest (plaintext refused),
  nonce replay cache and a bounded clock-skew window. HTTP Digest is the alternative (enforcing
  RFC 7616 parity: duplicate `algorithm=` rejection, case-insensitive `qop="auth"`, `1..=128`-byte
  `cnonce` bounds, and RFC 9110 token-key / post-quote syntax checks in `parse_authorization` via
  `secret::parse_digest_params`, shared with `rtsp::digest::DigestParams::parse`; inside
  `onvif::auth::digest`, `DigestAuth::client_response` (via `parse_digest_challenge`) and
  `DigestAuth::is_stale_challenge` share strict RFC 9110/7616 challenge parsing through
  `for_each_challenge_param` over `take_challenge_param` and `secret::is_valid_token`, and
  `client_response` rejects `nc == 0` or `"`, `\`, and ASCII control bytes in `username`,
  `target`, or `cnonce`). `DigestAuth` enforces 72-byte lowercase ASCII hex nonces
  (`parse_verified_nonce`) and serializes replay tracking and backward-clock pruning under
  `DigestAuth::nonce_counts` (`NonceCache`, advancing a monotonic `min_valid_counter` watermark
  and purging entries below it so evicted nonces remain `AuthError::Stale` if wall time catches
  up). `onvif::http::read_request_phased` inspects all `Connection` headers
  with `close` taking precedence over `keep-alive`, and `onvif::discovery::message` reuses
  `onvif::soap::escape`. `onvif::device` derives `IPVersion6` from the
  canonicalized local address, unions multiple `<Category>` elements in `capabilities` while
  validating every trailing element before answering, and treats `xsi:nil` on `GetCapabilities`
  `<Category>` and `GetServices` `<IncludeCapability>` as omitted, and `onvif::media` shares
  `media::DEFAULT_KEYFRAME_INTERVAL_SECS = 2` (`GovLength = 2 * fps`) with `supervisor::pipeline`
  and treats `xsi:nil="true"` and empty optional `GetStreamUri` elements (`StreamSetup`, `Stream`,
  `Transport`, `Protocol`) as omitted, allowlisting `<Stream>` as `None | Some("RTP-Unicast")`
  and rejecting `RTP-Multicast` or unknown values with `ter:InvalidStreamSetup`.
  Only `GetSystemDateAndTime`, `GetCapabilities` and `GetServices` are pre-auth. On Unix,
  `onvif::http` drives its accept loop through a `250 ms` `rustix::event::poll` seam
  (`poll_accept_next`) with blocking stream normalization (`set_stream_blocking`), while shutdown
  self-connect wakes preserve IPv6 `flowinfo` and `scope_id` (`wake_addr`). Over-capacity HTTP
  connections receive a single non-blocking best-effort `503 Service Unavailable` write in
  `accept_connections` instead of blocking the accept thread for `write_timeout`, failed `accept()`
  calls back off by `ACCEPT_ERROR_BACKOFF` (`50 ms`) with a post-sleep `stop` check so persistent
  errors (such as `EMFILE`) cannot busy-spin or stall shutdown, `read_line` and
  `DeadlineIo::{read,write}` retry `io::ErrorKind::Interrupted` (`EINTR`), and `DeadlineIo`
  slices reads and writes on `STOP_POLL = 250ms` for bounded shutdown while preserving absolute
  timeouts
- ONVIF Events / PullPoint (`onvif::events`, opt-in via `OnvifService::with_events`, disabled by
  default): when disabled, Events is omitted from `GetCapabilities`/`GetServices` and requests to
  `/onvif/events_service` or `/onvif/events_subscription/*` answer `404`. When enabled, every
  service and subscription operation requires WS-Security or HTTP Digest authentication (zero
  pre-auth event disclosure) and answers `503 camera not ready` while waiting for the first frame.
  Subscription tokens are 128-bit `getrandom` hex values looked up in constant time and redacted
  from `Debug` output (guarded by `tests/debug_guard.rs`). `EventBroker` tracks `manual_motion`
  separately from overlapping active detection classes (`BTreeSet<ObjectClass>`) in `BrokerState`
  with derived `is_motion_active()` so clearing one class does not drop motion while manual motion
  or another class remains active, bounds live subscriptions
  to 8 (evicting expired entries first, faulting `ter:MaxPullPoints` when full), queued events to
  64 per subscription (dropping the oldest and counting drops on overflow), subscription TTLs to
  10..=300 s (default 60 s), `PullMessages` timeouts to 0..=10 s (treating `xsi:nil="true"` and
  empty optional `Timeout` / `MessageLimit` elements as omitted defaults), and simultaneous blocking
  `PullMessages` long-polls to 4 (excess polls return an immediate empty response so concurrent
  event clients cannot starve `Device`, `Media`, or `Snapshot` traffic). `EventBroker::shutdown`
  immediately wakes blocked `Condvar` waits so `HttpServer::shutdown` joins connection threads
  without waiting for a long-poll timeout
- ONVIF PTZ and Imaging (`onvif::ptz`, `onvif::imaging`, opt-in via `OnvifService::with_ptz` and `OnvifService::with_imaging`): disabled by default when no controller is attached or `is_supported()` returns `false`, omitting both from `GetCapabilities`/`GetServices`/`GetProfiles` and returning `404` on `/onvif/ptz_service` and `/onvif/imaging_service`. When attached, both services answer `503 camera not ready` while pending until the first frame publishes session capabilities (resolving them to enabled or `404` when unsupported by the connected camera), and enforce WS-Security or HTTP Digest authentication on every operation, support PTZ `GetConfigurationOptions` (reading `<tptz:ConfigurationToken>`, sharing `supported_spaces_xml` with `GetNode`, and always emitting mandatory `onvif.xsd` `<tt:PTZTimeout>` (`minOccurs="1"`, advisory `PT1S..=PT60S`), while `ptz_configuration_xml` gates optional `<tt:DefaultPTZTimeout>` (`minOccurs="0"`, `PT10S`) on `supports_continuous_move` (`moves.continuous && (axes.pan_tilt || axes.zoom)`)) and `RemovePreset` (required `PtzController::remove_preset`, defaulted `CameraSession::ptz_remove_preset`, `CameraControl::require_preset_caps`, `V4l2PresetStore::remove_preset`, and `remove_v4l2_preset`), reject `xsi:nil` via `onvif::xml::non_nil_child` on required Media tokens (`GetVideoSourceConfiguration`, `GetVideoEncoderConfiguration`, `profile_arg`), Imaging (`require_source_token`, `ImagingSettings`), and PTZ (`require_token`, `<Translation>`, `<Velocity>`, `<Position>`), reuse `onvif::xml::non_nil_child` to treat `xsi:nil="true"` as omitted on optional `GetStreamUri` (`StreamSetup`, `Transport`), `ImagingSettings` sub-containers (`Exposure`/`Focus`/`WhiteBalance`/`Extension`), and PTZ child elements (`PanTilt`, `Zoom`, `Speed`, and `SetPreset` `PresetName`/`PresetToken`), check `!axes.has_any_axis()` via `PtzAxes::has_any_axis` (rejecting moves with `PtzError::Unsupported` in `CameraControl` and `FakePtzController`, and returning `None` from `v4l2_control::ptz_capabilities`) (and `dispatch_absolute_move` skips `controller.status()` when `moves.absolute` or the omitted axis is unsupported), treat `xsi:nil="true"`
  and empty optional SOAP elements as omitted (`PanTilt`/`Zoom` `xsi:nil` in PTZ; `SetPreset`
  `xsi:nil` and empty `<PresetName/>`/`<PresetToken/>` while still rejecting non-nil
  whitespace-only strings; Imaging optional fields and `Exposure`/`Focus`/`WhiteBalance`/
  `Extension` sub-containers), validate/clamp all numeric inputs and tokens before dispatching through `Supervisor`'s bounded capacity-8 control queue (`CameraControl`), translate Sony PTP imaging properties (`0x5005`, `0x500A`, `0x500D`, `0x500E`, `0x5014`, `0xD213`) strictly within declared `SonyForm` bounds without touching Sony V300 driver internals (skipping `EXPOSURE_TIME` writes in `SetImagingSettings` under `ExposureMode::Auto` after validating writability and range, and sharing `control.rs` exposure/fixed-point helpers with `v4l2_control`), and translate the 11 standard V4L2/UVC controls (`BRIGHTNESS`, `CONTRAST`, `AUTO_WHITE_BALANCE`, `POWER_LINE_FREQUENCY`, `EXPOSURE_AUTO`, `EXPOSURE_ABSOLUTE`, `FOCUS_AUTO`, `FOCUS_ABSOLUTE`, `PAN_ABSOLUTE`, `TILT_ABSOLUTE`, `ZOOM_ABSOLUTE`) with `V4l2ControlDesc::clamp_value` bounds/step alignment and batched `ControlBatch` / `V4l2Camera::batch_controls_async` routing (reusing the active stream or a single transient identity-verified device open under `IdlePolicy::Stop`)
  The last control capabilities remain advertised during a disconnect; calls (including `GetOptions`) then fail closed reporting `camera unavailable` until a new session is ready. Queued controls are bound to their originating session and are rejected rather than applied to a replacement camera. Sony and V4L2 exposure choices are restricted to values supported by both the camera and ONVIF exposure limits. After a write attempt, imaging reads, options (`GetOptions`), and writes fail closed (`camera imaging state unavailable`) on Sony if the property refresh fails, until a later telemetry refresh succeeds. Fatal session/transport failures during a control operation (including Sony PTP `0x2003` `SESSION_NOT_OPEN` and `0x2004` `INVALID_TRANSACTION_ID`, mapped identically for still-capture refusals across Sony, Canon, Nikon, and Fujifilm via `supervisor::source::map_capture_refused` to `CameraError::Protocol("fatal session response")`, and V4L2 disconnects, transport I/O errors, or idle `open_verified` failures) immediately end the session and trigger reconnect (answering `camera unavailable` to the caller), while recoverable property/control refusals (Sony PTP property refusals and V4L2 `PermissionDenied`/`Busy`/`InvalidInput`/`Other` refusals, such as inactive manual controls while in auto mode -- including streaming V4L2 PTZ read refusals mapped through `classify_control_error` / generic `map_ptz_control_err<T>` in `src/supervisor/v4l2_source.rs` to non-fatal `PtzError::Controller`) leave the session up.
- Discovery reveals only what ONVIF requires: at most one unicast reply per accepted probe (each at most 1400 bytes), on-link sources only, `MessageID` de-duplicated (the raw datagram and its `MessageID` are forgotten again when the reply never leaves: a failed send, a full queue or a discarded queued reply, so the client's identical retry is answered, and only the entries that reply recorded go, never a newer one recorded again after eviction; the rate limits still bound those retries), a per-source token bucket and one global bucket (burst 20, 10 per second) charged before parsing, so reflected traffic is bounded by `refill * reply cap` (14000 bytes per second by default) regardless of the number of sources. `onvif::discovery::xml` shares namespace scopes across child elements via `Rc<[(String, String)]>`, and `onvif::discovery::net::UdpTransport::recv_with` waits on bound sockets with `#[cfg(unix)]` `rustix::event::poll` instead of fixed-interval sleeps. IPv6 link-local subnets are served only when the same interface has a non-link-local IPv6 address to advertise; otherwise they are omitted and a warning is emitted through the `log` facade (applications must configure a logger to display it). A per-interface bind or multicast-join failure is likewise a warning; the responder's interface set is rebuilt from the sockets that actually bound (`UdpTransport::usable`, `Config::with_usable_interfaces`) so a skipped interface never claims a subnet, and discovery starts idle when no interface is usable yet
- The status endpoint (`GET /tethercam/status`, ONVIF port) requires HTTP Digest like the snapshot endpoint and returns only camera state, battery percentage, power source, run counters (totals since the process started, including `queue_drops` derived alongside `frames_dropped` from disjoint `non_queue_drops` and `queue_drops` atomics in `Counters::snapshot()`; see [`service.md`](service.md#run-counters)), optional event-still/capture-mode/stream-format fields (including `encoder`, active H.264 backend name on main or sub when main H.264 is disabled, optional `sub_encoder`, omitted when `None`, and `output_width`/`output_height`), and `run_id`: no serial, address, name or credentials. `Control::status_json()` writes these members into one preallocated buffer, while `CameraStatus::to_json()` emits only camera state, battery percentage, and power source and `CounterSnapshot::json_members()` emits only the run counters and `run_id` (neither includes `event_still`, `capture_mode`/`still_stream_fallback`, or stream-format fields). `tethercam status [--config PATH]` (`cli::Command::Status`, `cli::StatusError`) queries `/tethercam/status` over bounded HTTP/1.1 Digest (`3s` connect, `5s` monotonic exchange deadline, `8 KiB` headers, `64 KiB` body, total `cli::status::exchange_http` read cap `MAX_HEAD_BYTES + HEAD_DELIMITER.len() + MAX_BODY_BYTES` with `cli::status::HEAD_DELIMITER = b"\r\n\r\n"`, RFC 8259 whitespace trimming `[' ', '\t', '\r', '\n']` in `validate_status_body`, depth-`16` RFC 8259 JSON object validation, with a single-shot retry using a fresh `cnonce` when a `401` `WWW-Authenticate` challenge carries `stale=true`) using configured credentials without printing them (verbatim JSON for single-camera configs, `{"slots":{"<id>":...}}` for multi-camera `[[cameras]]`)
- Credentials: random, generated at first run, stored in a config file created with owner-only
  permissions. Compared in constant time. Never logged. Camera metadata, property tables, session
  transports, transfer/scratch buffers, and captured/decoded media payloads follow the same
  non-disclosure rule: `ptp::{ObjectInfo, Container, DevicePropDesc, codec::{Reader, Writer},
  session::{Outcome, Session}}`, `sony::{CapturedImage, PropertyTable, SonyProperty, SonyDriver,
  SonyCamera}`, `media::{JpegFrame, I420Frame, JpegDecoder, annexb::NalUnits}`,
  `rtp::{PacketPool, jpeg::{JpegInfo, ParsedJpeg}, audio::PcmuPacketizer}` (guarding `ParsedJpeg`'s `bytes`, `scan`, and `tables`), `rtsp::{Packet, message::Incoming}`,
  `onvif::{discovery::{Outgoing, Responder, Dispatcher}, model::NetworkInterface}` (dropping
  `T`/`E`/`C: Debug` bounds on `Responder` and `Dispatcher`, and redacting `hw_address`),
  `transport::icc::boundary::IccReply`, and vendor `CapturedStill` types implement
  manual redacted `Debug` (dropping unnecessary `T: Debug`/`S: Debug` bounds), enforced alongside
  tuple structs `Secret` and `IccDeviceId`, credential, `secret`, `cnonce`,
  `ha1`/`ha1_sha256`/`ha1_md5`, `nonce`/`nonces`/`nonce_counts`, `subscription_token`,
  `WsseVerifier::seen`, `onvif::soap::Element::attributes`, `ConnectPacket::will_payload`,
  `SoftwareH264Encoder::scratch`, `VaapiH264Encoder::nv12_scratch`, `DecodeCache::jpeg_scratch`,
  `OnnxDetector::tensor_buf`, header-map, request/response `body`, and `UsbTransport::scratch`
  fields by `tests/debug_guard.rs`
- The `config` layer loads an explicit path or resolves the platform default. `read_protected_config`
  opens regular non-symlink files via `bounded_file::open_regular_nofollow` (checking file type
  before permissions), bounds reads to `1 MiB` (`MAX_CONFIG_BYTES`), and zeroizes partial buffers on
  error. `validate_camera_bundle` unconditionally enforces `device_name` length (`<= 256` bytes,
  `MAX_DEVICE_NAME_LEN`) and `is_unprintable` checks on `device_name` and `interface` before
  `!trim().is_empty()`, so unprintable or overlong whitespace-only values fail without echoing raw
  bytes. On first run it
  generates credentials and an endpoint UUID, then atomically publishes a new owner-only file;
  competing first runs load the winning file instead of replacing its identity. Publication syncs
  the file and containing directory, and syncs parents of newly created directories, which are
  owner-only on Unix. Listener
  validation rejects overlapping addresses and ports within the same IP family. On Unix, loading
  rejects files accessible to group or others. Unsupported permission models fail closed
- No remote configuration surface. The config file and the CLI are the only way to change
  behavior
- Parsers of untrusted bytes (USB and network) are total and fuzz-tested with `proptest`

## Power

The camera charges and runs from USB when its "USB Power Supply" setting is on. Whether the
host port supplies enough to hold the battery level during continuous live view depends on the
host. The supervisor reads the battery level property and reports it; `docs/` records measured
endurance per host as it is gathered.

## What the prototype established

Measured on an a7 III (ILCE-7M3, firmware 4.04) with off-the-shelf tools before this crate
existed:

- PC Remote mode is required. In MTP or Mass Storage mode the camera rejects remote operations
- Live view over PTP: 1024x680 JPEG, about 46 KB per frame, 14.5 fps
- The camera stalls its bulk pipe and stays wedged until power-cycled when a session is
  abandoned without `CloseSession`. Session hygiene and stall recovery are therefore part of
  the driver contract, and the simulated camera models the wedge
- The camera may enumerate at USB 2 speed depending on port and cable. Live view fits easily;
  full-resolution stills benefit from USB 3
- The body uses the older Sony protocol generation (pre-2020 bodies). The driver negotiates the
  generation instead of assuming the newest

Not yet established, tracked as issues:

- Which codecs UniFi Protect accepts from third-party cameras beyond H.264 Constrained Baseline at 1024x680 (verified on Protect 7.3.74; other codecs and resolutions remain unestablished)
- Whether a pure-Rust H.264 encoder reaches 15 fps at 1024x680 on an SoC board. Measured on a desktop core: yes, 137 fps Baseline (41 fps without the SIMD kernels), see `docs/encoder-evaluation.md`. Still unmeasured on `aarch64` / `armv7` hardware
- Battery endurance on bus power during continuous live view

## Testing

- Every layer is tested without physical hardware against the simulated camera. Hosted Linux
  test and coverage jobs also exercise the real `nusb` backend through VHCI and a test-only
  pure-Rust USB/IP export (`src/test_support/`, with scenarios in `tests/usbip/`, bound only to loopback). Sony/SICDD and independent vendor-class echo personalities share one generic protocol engine. No libusb or native
  dependency is used. USB/IP network headers are big endian; USB setup/descriptors are little
  endian. URBs, pending memory and timeouts are bounded; interrupted transfers support unlink.
  An export-wide, non-refundable admission budget also bounds simulator histories and queued
  replies. Class cancellation uses `SimCamera::cancel_transaction` to discard the matching
  bulk transaction, preserve its session and resume at the next transaction id.
  Explicit Rust utility setup/cleanup changes permissions only on exact synthetic VHCI identities;
  Cargo and tests remain unprivileged. Local native integration requires preconfigured delegated
  controls/node access and never provisions the host. Across all targets and CI scopes, the
  owner-approved hardware-only VA-API GPU leaf `src/media/vaapi/native.rs` is loudly omitted
  (`HW ENCODER LEAF:`, exercised by `tests/vaapi_hardware.rs` and the `nredd/kodecs` fork gate),
  while `src/media/vaapi.rs` and `src/media/select.rs` stay strictly enforced at 100%. Hosted
  Linux CI (`coverage`) enforces 100% across every other compiled `src/` file (exercising
  `src/transport/usb/nusb_backend.rs` through VHCI/USB/IP and `src/transport/v4l2/native.rs`
  through `v4l2loopback` with `TETHERCAM_V4L2=1`); local non-CI Linux additionally loudly omits
  (`LOCAL ONLY:`) `src/transport/usb/nusb_backend.rs` when VHCI is absent and
  `src/transport/v4l2/native.rs` when `TETHERCAM_V4L2 != 1`. macOS (`coverage-macos` on
  `xcode-27` and local macOS runs) loudly omits `src/media/vaapi/native.rs` and the two bare
  hardware leaf adapters (`src/transport/usb/nusb_backend.rs` and `src/transport/icc/native.rs`)
  while strictly enforcing 100% on every other macOS-compiled `src/` file including
  `src/transport/icc/native_map.rs`.
  `make coverage` cleans profiles, disables implicit filename exclusions and delegates zero-
  uncovered line/function/region enforcement and empty-aggregate guards to cargo-llvm-cov alone.
  Named and nested actual source tests count; actual external source aliases do not. Native
  fixture-crate acceptance exercises uncovered source/support/nested tests, empty/stale inputs
  and malformed profile merging. No bespoke report validator or `grcov` remains.
  Unfiltered JSON, LCOV and HTML remain available through `make coverage-report`.
  The public off-by-default `test-support` feature includes reusable engine/personality/diagnostic
  APIs; `repo-tools` adds a thin developer binary for native setup, client inputs, subprocess
  verification and aggregate profiling (`tooling::profile` validates `regular_metadata` on the
  opened `h264` handle alongside the other aggregate inputs). The protocol state machine is shared through a private
  boxed model-I/O boundary, with typed model access retained for explicit fixture mutation.
  Persistent frame state survives select cancellation, and shutdown joins every owned
  connection without a detached reader. Runtime application layers do not depend on this
  verification layer. See [`verification.md`](verification.md) for bounds, feature/package roles,
  privilege boundaries, helper interfaces and resource-accounting scope.
- ONVIF HTTP tests inject timeout-setting, listener-inspection, accept and thread-spawn
  failures through the same non-generic helpers used by the real sockets and threads. Loopback
  tests exercise request deadlines, pipelining, connection caps and wildcard shutdown; IPv4
  must succeed, while IPv6 may skip only an explicitly unavailable address family
- WS-Discovery UDP tests check fixed-port sharing, ephemeral-port exclusivity and socket deduplication per multicast interface (IPv4 address or IPv6 interface index), exercise socket setup failures without privileged host changes, and round-trip a synthetic `Probe` along with the sanitized UniFi Protect 7.3.74 and Home Assistant OS 18.2 `Probe` golden fixtures over real loopback multicast (Windows-only ONVIF Device Manager is outside this Linux/macOS testbed). A concrete receive syscall seam covers fatal errors without invalidating descriptors
- RTSP connection tests use real loopback sockets for reset, EOF and stalled-write failures;
  narrow entropy and UDP allocation seams cover OS failures without relying on ephemeral-port order
- RTSP status conversion folds exactly three validated ASCII digits into `u16`; all values
  `000` through `999` remain accepted. An exhaustive regression covers this finite domain,
  with and without a reason phrase, without retaining an impossible integer-parse error path
- Supervisor lifecycle regressions attach scoped tracing subscribers to synchronous snapshot
  checks and each poll of actor/runtime futures. They assert rejected-snapshot, sanitized
  open-failure, disconnect, orderly-stop and runtime-failure events without exposing payloads,
  underlying error text or credentials. The flush-failure regression also verifies joined camera
  session cleanup and listener release on the error path.
  Testing with logging enabled exercises event-field construction as well as the disabled
  logging paths, whose coverage regions differ between LLVM platforms
- Discovery scope matching deterministically rejects non-ASCII requested and offered URIs;
  this invalid-input branch must not depend on arbitrary-byte property-test generation
- Property tests for every parser; golden-byte tests for every encoder against captures
- `criterion` benchmarks for per-frame paths, compiled and smoke-run in CI
- Hardware-in-the-loop tests are `#[ignore]`d and run by hand with a camera attached. The Sony live-view soak additionally requires `TETHERCAM_HARDWARE` to be set; it skips when unset or when no usable USB camera is attached

## References

- [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
- [Linux USB/IP wire protocol](https://docs.kernel.org/usb/usbip_protocol.html)
- [USB 2.0 specification](https://www.usb.org/document-library/usb-20-specification)
- [USB Still Image Capture Device class](https://www.usb.org/document-library/still-image-capture-device-definition-10-and-errata-16-mar-2007)
- [RTSP 1.0, RFC 2326](https://www.rfc-editor.org/rfc/rfc2326)
- [RTP payload for H.264, RFC 6184](https://www.rfc-editor.org/rfc/rfc6184)
- [RTP payload for JPEG, RFC 2435](https://www.rfc-editor.org/rfc/rfc2435)
- [ONVIF Core Specification](https://www.onvif.org/profiles/specifications/)
- [ONVIF PTZ Service Specification](https://www.onvif.org/specs/srv/ptz/ONVIF-PTZ-Service-Spec.pdf)
- [ONVIF Imaging Service Specification](https://www.onvif.org/specs/srv/img/ONVIF-Imaging-Service-Spec.pdf)
- [WS-Discovery](https://docs.oasis-open.org/ws-dd/discovery/1.1/os/wsdd-discovery-1.1-spec-os.html)
- [Third-Party Cameras in UniFi Protect](https://help.ui.com/hc/en-us/articles/26301104828439-Third-Party-Cameras-in-UniFi-Protect)

## V4L2 native dequeue hardening and residual risk

Registry `linux-video-core` 0.1.1 (safe API, internal `unsafe` for `mmap`) builds each frame slice from the kernel-reported `bytes_used` over the pointer it mapped, and it replaces its stored buffer descriptor on every `VIDIOC_DQBUF`. It does not retain the length it mapped. `v4l2::negotiate::validate_negotiated_format` rejects zero `size_image` up front, `native_map::finish_poll` maps `Errno::INTR` to `PollOutcome::Pending`, `v4l2::native::poll_and_dequeue` samples the capture timestamp on dequeue completion, and `NativeV4l2Stream::dequeue_frame` runs `poll_and_dequeue` inside a single `spawn_blocking_in_span` loop (`dequeue_blocking`, `native_map::loop_step`, `finish_blocking`) rather than spawning a task per poll cycle. `native_map::BufferLengths` (called from `native_map::process_dequeued` via `v4l2::native::poll_and_dequeue`) therefore checks every dequeue: index in range, `bytes_used <= min(driver_length, mapped_capacity, size_image, 16 MiB)`, and `driver_length` equal to the one seen the first time that index was dequeued, else `V4l2Error::InvalidFrame`. `native_map::process_dequeued` also tolerates up to `MAX_CONSECUTIVE_ERROR_BUFFERS` (`8`) consecutive `V4L2_BUF_FLAG_ERROR` buffers by dropping them (returning `PollOutcome::Pending` and logging at `debug`), resets the streak on any clean frame, and fails closed with `V4l2Error::InvalidFrame` on the 9th consecutive error buffer.

Builds consume the published `tethercam-linux-video-core = "0.1.1"` fork crate on crates.io (aliased as `linux-video-core`), built from public `nredd/linux-video-rs` commit `3f4df281a4040d403087ce29cc26230d6c259d07` (tag `tethercam-linux-video-core-v0.1.1`, crates.io package rename over `c0415d9a063cd8e518b777d6c6b5c1b0f0fa6175` on `nredd/tethercam-uvc-xu` over [upstream PR 13](https://github.com/katyo/linux-video-rs/pull/13) at `d7e826ffed609b8cf8aa444f00cb17bae9027396`). Against upstream `linux-video-core` `0.1.1`, `core/src/impls/buffer.rs` retains the mapped length for slice access, requeue and release, rejects invalid indices, referenced buffers and zero-length maps, and zero-initializes `UserPtr`; `core/src/impls/control.rs` adds `Internal<Control>::{get, set}` (`VIDIOC_G_CTRL` / `VIDIOC_S_CTRL` over the exact 8-byte UAPI `Control` layout, avoiding `ExtControl`'s `#[repr(C, align(4))]` padding mismatch); and `core/src/impls/uvc.rs` adds `UvcXuControlQuery` (`#[repr(C)]` matching `<linux/uvcvideo.h>`), `MAX_UVC_XU_DATA_LEN` (`64`), and `Internal<UvcXuControlQuery>::query` (`UVCIOC_CTRL_QUERY`, validating `1..=64` byte payloads). The upstream MIT notice ships with the published crate.

### UVC Extension Unit (XU) security boundary

`tethercam` keeps `#![forbid(unsafe_code)]` across the entire crate; `UVCIOC_CTRL_QUERY` stays isolated inside `tethercam-linux-video-core`, and `v4l2::native` delegates directly after `native_map::validate_xu_query` checks non-zero `unit`/`selector` and `1..=64` payload length. USB `descriptors` blobs are read from sysfs through confined, `O_NOFOLLOW | O_NONBLOCK` regular-file opens capped at `65_536` bytes and parsed by the total, `proptest`-fuzzed TLV parser `v4l2::xu::parse_usb_extension_units_for` (capped at `64` extension units, scoped by `UsbInterfaceScope` and `u16`-bounded `IadRange`). No raw arbitrary XU ioctl API is exposed to configuration or network protocols: `v4l2::xu::apply_hardware_presets` only issues allowlisted Brio 4K FOV (`0x05`), HDR (`BACKLIGHT_COMPENSATION` / `MSXU_CONTROL_VIDEO_HDR` `0x0d`), and IR emitter (`MSXU_CONTROL_IR_TORCH` `0x0a` / `MSXU_CONTROL_FACE_AUTHENTICATION` `0x06`) requests after checking `GET_LEN`, `GET_INFO`, `GET_MAX`, and `GET_DEF`, propagating only `V4l2Error::Disconnected`.

This is a Rust dependency with internal `unsafe` for ioctl and memory mapping, not C or a native build script. Tethercam's unsafe prohibition and owned-source coverage remain unchanged; they do not audit the dependency or establish totality for arbitrary driver input. For example, the dependency's `StreamParm` formatter unwraps the parameter type selected by its descriptor. PR 13 does not fix mutable output descriptors, the non-atomic reference-count check before requeue, lost tracking after a claim error, or duplicate returns of an unqueued buffer. Simulator and loopback results are not physical-camera acceptance.

The former `[patch.crates-io]` entries and `vendor/` submodules (`vendor/linux-video-rs` and
`vendor/kodecs`) have been replaced by published crates.io releases:
`tethercam-linux-video-core = "0.1.1"`, `tethercam-kodecs-h264 = "=0.5.3"`, and
`tethercam-kodecs-vaapi = "=0.6.1"`. No root `[patch.crates-io]` table or git submodule checkout
is required for source builds or `cargo package --locked` / `cargo publish --locked`.

`native_map::BufferLengths` stays as defence in depth (index in range, first-seen `driver_length` pinned, `bytes_used <= min(driver_length, mapped_capacity, size_image, 16 MiB)`), so we do not depend on the dependency clamp alone.

Residual risk:

- The first `VIDIOC_DQBUF` `driver_length` for each buffer is trusted by `BufferLengths`; the pinned crate additionally clamps access to `mapped_capacity` (the length it actually `mmap`'d)
- A driver that lies about `bytes_used` within the mapped length is not detected (only the frame validators downstream notice garbage)
