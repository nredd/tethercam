//! Nikon vendor PTP extension: handshake, live view, event stream, and SDRAM still capture.
//!
//! [`NikonCamera::run`] scopes a connected camera to a [`PtpSession`](crate::ptp::session::PtpSession).
//! The handshake, `LiveViewProhibit` (`0xD1A4`) check, `EndLiveView` (`0x9202`) teardown,
//! SDRAM still capture (`0x90C0` / `0x1009` / `0x90C3`), and cancellation caveat are specified
//! in `docs/architecture.md`, "Nikon PTP driver contract".
//!
//! What this module provides:
//! - Vendor codes: [`codes`] (`VENDOR_ID = 0x04B0`, [`op`], [`prop`], [`recording_media`],
//!   [`event`], [`response`], [`SDRAM_OBJECT_HANDLE`])
//! - Event-stream parser: [`parse_events`] decodes little-endian Nikon `GetEvent` (`0x90C7`)
//!   buffers (`count: u16` followed by `(code: u16, param: u32)` records) totally without
//!   panicking into an [`EventBatch`] of [`NikonEvent`]s plus any framing error
//! - Live view: [`decode_live_view_frame`] (header `SOI` offset scan + JPEG `SOI`/`EOI`
//!   validation), [`validate_live_view_jpeg`], and [`NikonCamera::next_live_view_frame`] retry
//!   boundedly on `0x2019` (`DEVICE_BUSY`) and `0xA00B` (`NOT_LIVE_VIEW`) while enforcing
//!   [`MAX_LIVE_VIEW_BYTES`] and `PtpSession::receive_bounded`
//! - Still capture: [`NikonCamera::capture_still`] triggers `InitiateCaptureRecInSdram`
//!   (`0x90C0`), awaits `ObjectAddedInSDRAM` (`0xC101`) / `DeviceReady` (`0x90C8`), downloads
//!   boundedly via `GetObject` (`0x1009`) up to [`MAX_STILL_BYTES`], and frees SDRAM via
//!   `DelImageSDRAM` (`0x90C3`) or `DeleteObject` (`0x100B`)
//! - Simulator (under `test` or `test-support`): `sim::SimNikonSession`
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/ptp.h`, `ptp.c`, `ptp-pack.c`, `library.c` (Nikon sections)
//! - `docs/architecture.md`

mod camera;
pub mod codes;
mod error;
mod events;
mod live_view;
#[cfg(any(test, feature = "test-support"))]
pub mod sim;
#[cfg(test)]
mod tests;

pub use camera::{CapturedStill, MAX_STILL_BYTES, NikonCamera, NikonConfig};
pub use codes::{SDRAM_OBJECT_HANDLE, VENDOR_ID, event, op, prop, recording_media, response};
pub use error::{EventStreamError, LiveViewError, NikonError};
pub use events::{EventBatch, MAX_EVENT_RECORDS, NikonEvent, parse_events};
pub use live_view::{
    MAX_LIVE_VIEW_BYTES, MAX_LIVE_VIEW_HEADER_BYTES, decode_live_view_frame,
    validate_live_view_jpeg,
};
