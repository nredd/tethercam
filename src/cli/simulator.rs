//! Explicit opt-in simulated Sony factory, never enumerating USB.
//!
//! References:
//! - `docs/architecture.md`, testing

use std::path::Path;
use std::time::Duration;

use super::Error;
use crate::bounded_file::{FileReadError, read_regular_file};
use crate::media::{I420Frame, JpegDecoder};
use crate::supervisor::{CameraFactory, OpenError};
use crate::transport::sim::{
    SimCamera,
    sony::{SonySimConfig, sony_camera},
};
use crate::transport::v4l2::V4L2_MAX_FRAME_BYTES;

/// Read a local simulator JPEG as a bounded, non-symlink regular file up to 16 MiB.
pub(super) fn read_jpeg(path: &Path) -> Result<Vec<u8>, Error> {
    read_regular_file(path, V4L2_MAX_FRAME_BYTES).map_err(|err| match err {
        FileReadError::Io(err) => Error::Io(err),
        FileReadError::NonRegularFile | FileReadError::TooLarge { .. } => Error::Simulator,
    })
}

/// Decode a simulator JPEG fixture and return its `(width, height)` dimensions.
pub(super) fn decode_jpeg(jpeg: &[u8]) -> Result<(u32, u32), Error> {
    let mut frame = I420Frame::default();
    JpegDecoder::new()
        .decode_into(jpeg, &mut frame)
        .map_err(|_| Error::Simulator)?;
    Ok((frame.width(), frame.height()))
}

pub(super) struct Simulator(SonySimConfig);

impl Simulator {
    pub(super) fn new(jpeg: Vec<u8>) -> Result<Self, Error> {
        decode_jpeg(&jpeg)?;
        Ok(Self(SonySimConfig {
            live_view_jpeg: jpeg.clone(),
            still: jpeg,
            ..SonySimConfig::default()
        }))
    }
}

impl CameraFactory for Simulator {
    type Camera = SimCamera;
    type Session = crate::ptp::session::Session<Self::Camera>;

    fn session(
        &self, camera: Self::Camera, mut cfg: crate::ptp::session::SessionConfig,
        clock: fn() -> std::time::Instant,
    ) -> Self::Session {
        let _ = &mut cfg;
        Self::Session::new(camera, cfg).with_clock(clock)
    }
    fn recover(&self, session: Self::Session) -> Self::Camera {
        session.into_transport()
    }

    fn connect(&mut self) -> impl Future<Output = Result<Option<SimCamera>, OpenError>> + Send {
        std::future::ready(Ok(Some(sony_camera(self.0.clone()))))
    }

    fn release(&mut self, camera: SimCamera) {
        drop(camera);
    }

    fn pause(&self, delay: Duration) -> impl Future<Output = ()> + Send {
        tokio::time::sleep(delay)
    }
}
