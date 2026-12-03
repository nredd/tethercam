//! Canon EOS PTP vendor extension: handshake, event-stream parser, live view, and still capture.
//!
//! [`CanonCamera::run`] opens a PTP session on any [`PtpSession`](crate::ptp::session::PtpSession),
//! verifies the Canon EOS vendor operations (`0x9114`, `0x9115`, `0x9116`, `0x9110`, `0x9153`),
//! enables remote mode, event mode, EVF mode (`0xD1B3 = 1`), and PC EVF output (`0xD1B0 = 2`),
//! runs the caller's closure, and always disables EVF output (`0xD1B0 = 0`) and closes the
//! session on every exit path.
//!
//! What this module provides:
//! - Vendor codes: [`codes`] (`VENDOR_ID = 0x04A9`, [`op`], [`prop`], [`evf_output`],
//!   [`release`], [`event`], [`response`])
//! - Event-stream parser: [`parse_events`] decodes length-prefixed little-endian `GetEventData`
//!   (`0x9116`) record streams totally without panicking into [`CanonEvent`]
//! - Live view: [`validate_live_view_jpeg`] and [`CanonCamera::next_live_view_frame`] retry
//!   boundedly on `0xA102` (`EVF_NOT_READY`) and `0x2019` (`DEVICE_BUSY`) and validate `SOI`,
//!   `EOI`, and [`MAX_LIVE_VIEW_BYTES`]
//! - Still capture: [`CanonCamera::capture_still`] triggers `RemoteReleaseOn` (`0x9128`),
//!   always runs `RemoteReleaseOff` (`0x9129`) on cleanup (mapping clean-release refusals to
//!   [`CanonError::CaptureRefused`] and release failures to fatal [`CanonError::Session`]),
//!   polls `GetEventData` for `ObjectAdded`, and downloads via `GetObject`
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

pub use camera::{CanonCamera, CanonCapabilities, CanonConfig, CapturedImage};
pub use codes::{VENDOR_ID, event, evf_output, op, prop, release, response};
pub use error::{CanonError, EventStreamError, LiveViewError};
pub use events::{CanonEvent, MAX_EVENT_RECORD_BYTES, MAX_EVENT_RECORDS, parse_events};
pub use live_view::{MAX_LIVE_VIEW_BYTES, validate_live_view_jpeg};

#[cfg(test)]
mod tests;
