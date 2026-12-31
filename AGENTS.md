# tethercam -- repo rules

These override generic procedure. Read `docs/architecture.md` before touching a layer.

Gate:
- `make all` must be green before any push: `fmt-check`, `lint`, `check`, `test`, `doc`, `bench-check`, `deny`, `coverage`
- CI runs the same targets as separate workflows. A red workflow is never merged past

Hard rules:
- Rust only. No C, C++ or other-language sources in this repo, no `build.rs` that compiles them. A dependency that vendors or links native code needs a written justification in `docs/architecture.md` and a `deny.toml` entry, and must sit behind a cargo feature that is off by default
- `unsafe_code` is forbidden crate-wide. Do not lift it
- No lint waivers: no `#[allow(...)]` / `#[expect(...)]` to get past clippy, no widening `clippy.toml` or `deny.toml` to make a check pass. Fix the code. If a lint is genuinely wrong for the whole crate, change the config in its own commit and say why
- No `unwrap` / `expect` / `panic!` / slice indexing outside tests. Every fallible path returns a typed `thiserror` error
- No `println!` / `eprintln!`. Logging goes through the logging facade; CLI output goes through an explicit `Write`
- Every parser of bytes from the camera or the network is total: it returns an error on any input and never panics. Each one gets a `proptest` "never panics on arbitrary bytes" test
- Every line, function and region under `src/` is covered by the test suite (100%, `cargo llvm-cov nextest`; `#[cfg(test)]` code counts too). `make coverage` is part of the gate and a required check. No `#[coverage(off)]` and no `--ignore-filename-regex` for convenience. The owner-approved hardware-only VA-API leaf adapter `src/media/vaapi/native.rs` is loudly omitted (`HW ENCODER LEAF:`) across all targets and CI scopes (exercised by `tests/vaapi_hardware.rs` and the `nredd/kodecs` fork gate); `src/media/vaapi.rs` and `src/media/select.rs` remain strictly enforced at 100%. Hosted Linux CI (`coverage`) otherwise enforces 100% across every file under `src/`, executing `src/transport/usb/nusb_backend.rs` through USB/IP and VHCI and `src/transport/v4l2/native.rs` through `v4l2loopback` (`TETHERCAM_V4L2=1`). On local non-CI Linux without VHCI and/or `TETHERCAM_V4L2=1`, only `src/transport/usb/nusb_backend.rs` (when VHCI is absent) and `src/transport/v4l2/native.rs` (when `TETHERCAM_V4L2 != 1`) are additionally loudly not enforced; no other file is eligible. On macOS (both local and the required `coverage-macos` CI job on `xcode-27`, temporarily suspended along with the other 3 `xcode-27` legs during GitHub's hosted macOS runner outage -- `Refs #138.`, restore before `1.0.0`), the owner-approved leaf-adapter scope loudly omits only `src/media/vaapi/native.rs` and the two bare hardware-only leaf files (`src/transport/usb/nusb_backend.rs`, already 100% covered on Linux CI via VHCI, and thin delegation-only `src/transport/icc/native.rs`, exercised by hardware-owner `icc_sample` runs; `docs/verification.md`) while strictly enforcing 100% line/function/region coverage across every other macOS-compiled `src/` file, including `src/transport/icc/native_map.rs`. All leaf files must remain thin direct-call delegations; shared decisions and mappings stay in fully covered modules (`usb/map.rs`, `icc/native_map.rs`, `v4l2/native_map.rs`, `media/vaapi.rs`, etc.). Unreachable code is deleted or restructured so the state cannot be expressed, never waived. Hardware-bound logic sits behind the transport trait so the simulated camera covers it. Reports must disable llvm-cov's implicit filename exclusions with `--no-default-ignore-filename-regex`: separately named test modules and nested test directories under the actual source root count, not just inline tests. Native cargo-llvm-cov zero-uncovered line/function/region checks and fail-under-100 guards enforce the scoped source data. Clean profiles before collection. No test filename exclusions and no bespoke coverage JSON/schema/inventory validator. Empty native aggregates and malformed profiles fail; only actual external sources are out of scope.
- Everything runs without a physical camera. Hardware access sits behind a transport trait with an in-memory simulated camera; hosted Linux CI exercises the real `nusb` backend against a loopback-only, test-only USB/IP export through VHCI
- Must build for `aarch64-unknown-linux-gnu` and `armv7-unknown-linux-gnueabihf` (`make cross`). No macOS-only code outside `cfg`-gated modules with a portable fallback
- Per-frame paths get a `criterion` benchmark in `benches/`
- Security is not optional: no unauthenticated network surface, no default or hardcoded credentials, secrets never logged, constant-time credential comparison
- `tests/debug_guard.rs` checks raw `username`, `password`, `ha1`, `ha1_sha256`, `ha1_md5`, `secret`, `camera_id`, `camera_serial`, `serial`, `serial_number`, `authorization`, `response`, `headers`, `nonce`, `nonces`, `nonce_counts`, `cnonce`, `www_authenticate`, `subscription_token`, `seen` (on `WsseVerifier`), `filename` (on `CanonEventObjectAdded`, `CanonEventRequestObjectTransfer`, `ObjectInfo`), `value` (on `CanonEventPropertyChanged`), `properties` (on `PropertyTable`), `session` (on `SonyDriver`), `data` (on `CapturedImage`, `CapturedStill`, `Outcome`, `JpegFrame`, `IccReply`), `payload` (on `Container`), `transport`, `buffer`, and `leftover` (on `Session`), `y`, `u`, and `v` (on `I420Frame`), `scratch` (on `UsbTransport`, `JpegDecoder`), and request and response `body` fields; extend this list when adding another sensitive field name
- This repository is PUBLIC. Never commit real IP addresses, hostnames, serial numbers, MAC addresses, credentials or anything identifying a private network. Use `192.0.2.0/24` (TEST-NET-1) and obviously synthetic values in docs, tests and fixtures

Layout:
- One package: library `tethercam` plus default application binary `tethercam`. Off-by-default `test-support` exposes reusable verification APIs, not camera runtime; `repo-tools` enables the developer-only `tethercam-tools` binary; `macos-icc` enables the experimental macOS ImageCaptureCore session (pinned `image-capture` crate, no local unsafe). Keep `default-run = "tethercam"`. Layers and maintained helper logic are Rust modules under `src/`
- Unit tests live beside the code in `#[cfg(test)] mod tests`. Tests through the public API live in `tests/`
- `examples/` holds runnable usage examples; `benches/` holds `criterion` benchmarks

Docs and changelog:
- A behavior change updates `README.md` or `docs/` in the same PR
- Every user-visible change adds a line under `## [Unreleased]` in `CHANGELOG.md`
- Public items are documented (`missing_docs` is denied). Module docs carry a `References:` list for the spec they implement

Style:
- Commits: capitalized imperative subject, no trailing period, no `feat:` / `fix:` prefix. PR titles leave room for ` (#N)` within 72 chars
- `TODO(redd):` / `NOTE(redd):` are the only marker forms
