//! The macOS-only delegation to the `image-capture` crate.
//!
//! All native interop, and every `unsafe` block, lives in that crate. This file only delegates
//! its owned, safe API onto [`Boundary`] and [`Lease`], using the pure, unit-tested mappings in
//! `native_map`. The delegations themselves need a real `Client`, which exists only inside
//! `native::run` on the main thread with a camera present, so they are exercised by the gated
//! `icc_sample` example and not by hosted tests.
//!
//! References:
//! - <https://github.com/nredd/image-capture/blob/main/docs/native-contract.md>

use std::time::Duration;

use image_capture::client::{Client, DeviceId, Session};
use image_capture::native;

use super::native_map::{identifiers, map_error, native_timeout, next_event, reply};
use super::{Boundary, IccDeviceId, IccError, IccHandle, IccReply, IccTimeout, Lease, run_with};

/// A native session lease.
pub struct NativeLease<'a>(Session<'a>);

impl Lease for NativeLease<'_> {
    fn transact(
        &mut self, operation: u16, params: &[u32], outgoing: Vec<u8>, wait: IccTimeout,
    ) -> Result<IccReply, IccError> {
        let result = self
            .0
            .transact(operation, params, outgoing, native_timeout(wait));
        result.map(reply).map_err(map_error)
    }

    fn close(self, wait: IccTimeout) -> Result<(), IccError> {
        self.0.close(native_timeout(wait)).map_err(map_error)
    }

    fn poll_event(&mut self) -> Result<Option<Vec<u8>>, IccError> {
        next_event(self.0.events())
    }
}

impl Boundary for Client {
    type Lease<'a> = NativeLease<'a>;

    fn discover(
        &mut self, window: Duration, wait: IccTimeout,
    ) -> Result<Vec<IccDeviceId>, IccError> {
        let found = Client::discover(self, window, native_timeout(wait)).map_err(map_error)?;
        identifiers(&found)
    }

    fn open(&mut self, id: &IccDeviceId, wait: IccTimeout) -> Result<NativeLease<'_>, IccError> {
        let id = DeviceId::new(id.as_str().to_owned()).map_err(map_error)?;
        Client::open(self, id, native_timeout(wait))
            .map(NativeLease)
            .map_err(map_error)
    }

    fn poll_event(&mut self) -> Result<Option<Vec<u8>>, IccError> {
        next_event(self.events())
    }
}

/// Run `user` against the real boundary.
///
/// This is the main-thread entry: it must be called on the process main thread, it drives the
/// default run loop and blocks until `user` returns and native cleanup settles, possibly
/// forever if the framework never calls back. Only one native runtime is ever permitted per
/// process, including after failure. `user` receives the [`IccHandle`] on a joined Rust worker
/// and typically builds its own async runtime there.
///
/// # Errors
///
/// [`IccError::Runtime`] when called off the main thread or a second time, when the worker
/// could not start, or when `user` panicked. Failures inside `user` are its own `T`.
pub fn run<F, T>(user: F) -> Result<T, IccError>
where
    F: FnOnce(IccHandle) -> T + Send + 'static,
    T: Send + 'static,
{
    native::run(move |client| run_with(client, user))
        .map_err(map_error)
        .and_then(|result| result)
}
