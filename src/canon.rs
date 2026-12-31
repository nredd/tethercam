//! Canon EOS PTP vendor extension: handshake, event-stream parser, and live view.
//!
//! [`CanonCamera::run`] scopes a connected camera to a PTP session. The handshake, cleanup,
//! cancellation caveat and `KeepDeviceOn` (`0x911D`) keepalive are specified in
//! `docs/architecture.md`, "Canon EOS driver contract".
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

pub use camera::{CanonCamera, CanonConfig, CapturedStill, MAX_STILL_BYTES};
pub use codes::{VENDOR_ID, battery, event, evf_output, op, prop, release_button, response};
pub use error::{CanonError, EventStreamError, LiveViewError};
pub use events::{CanonEvent, EventBatch, MAX_EVENT_RECORD_BYTES, MAX_EVENT_RECORDS, parse_events};
pub use live_view::{MAX_LIVE_VIEW_BYTES, decode_live_view_frame, validate_live_view_jpeg};

#[cfg(test)]
mod tests;
