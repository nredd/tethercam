//! Canon EOS PTP vendor extension: handshake, event-stream parser, and live view.
//!
//! [`CanonCamera::run`] opens a PTP session on any [`PtpSession`](crate::ptp::session::PtpSession),
//! verifies the Canon EOS vendor operations (`0x9114`, `0x9115`, `0x9116`, `0x9110`, `0x9153`),
//! and follows `libgphoto2`'s preamble: remote mode, event mode, drain the initial property
//! dump, set `EVFMode` (`0xD1B1 = 1`) only if reported and not already `1` (tolerating
//! `DeviceBusy`), and set PC EVF output (`0xD1B0 = 2`) only if reported with no bit set besides
//! TFT. After the caller's closure it best-effort undoes that (EVF output off, drain events,
//! `SetRemoteMode(0)`, `SetRemoteMode(1)`, `SetEventMode(0)`) and closes the session on every
//! return path, though not if the returned future is dropped mid-run. `KeepDeviceOn`
//! (`0x911D`) is deferred.
//!
//! What this module provides:
//! - Vendor codes: [`codes`] (`VENDOR_ID = 0x04A9`, [`op`], [`prop`], [`battery`],
//!   [`evf_output`], [`event`], [`response`])
//! - Event-stream parser: [`parse_events`] decodes length-prefixed little-endian `GetEventData`
//!   (`0x9116`) record streams totally without panicking into an [`EventBatch`] of
//!   [`CanonEvent`]s plus any framing error
//! - Live view: [`decode_live_view_frame`] (segmented `GetViewFinderData` response),
//!   [`validate_live_view_jpeg`] and [`CanonCamera::next_live_view_frame`] retry
//!   boundedly on `0xA102` (`EVF_NOT_READY`) and `0x2019` (`DEVICE_BUSY`) and validate `SOI`,
//!   `EOI`, and [`MAX_LIVE_VIEW_BYTES`]
//! - Simulator (under `test` or `test-support`): `sim::SimCanonSession`
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - `libgphoto2` `camlibs/ptp2/ptp.h`, `ptp.c`, `ptp-pack.c`, `library.c` (Canon EOS sections)
//! - `docs/architecture.md`

mod camera;
pub mod codes;
mod error;
mod events;
mod live_view;
#[cfg(any(test, feature = "test-support"))]
pub mod sim;

pub use camera::{CanonCamera, CanonConfig};
pub use codes::{VENDOR_ID, battery, event, evf_output, op, prop, response};
pub use error::{CanonError, EventStreamError, LiveViewError};
pub use events::{CanonEvent, EventBatch, MAX_EVENT_RECORD_BYTES, MAX_EVENT_RECORDS, parse_events};
pub use live_view::{MAX_LIVE_VIEW_BYTES, decode_live_view_frame, validate_live_view_jpeg};

#[cfg(test)]
mod tests;
