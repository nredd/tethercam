//! Thin Linux VA-API native encoder leaf backed by `kodecs-vaapi`.
//!
//! This module holds only direct-call delegation to [`kodecs_vaapi::encode::Encoder`] with
//! runtime-loaded `libva-drm.so.2`. All thread isolation, buffer reuse, parameter-set validation,
//! and policy stay in [`super`].
//!
//! References:
//! - [VA-API Specification](https://intel.github.io/libva/)
//! - [`nredd/kodecs`](https://github.com/nredd/kodecs)

use kodecs_vaapi::Color;
use kodecs_vaapi::encode::{Config, Encoder};

use super::{VaapiBackend, VaapiOpenParams};

struct NativeVaapiBackend {
    inner: Encoder,
}

impl VaapiBackend for NativeVaapiBackend {
    fn sps(&self) -> &[u8] {
        self.inner.sps()
    }

    fn pps(&self) -> &[u8] {
        self.inner.pps()
    }

    fn encode_nv12(&mut self, nv12: &[u8], keyframe: bool) -> Result<Vec<u8>, String> {
        self.inner
            .encode_nv12(nv12, keyframe)
            .map_err(|err| format!("{err:#}"))
    }
}

pub(super) fn open_native(params: VaapiOpenParams) -> Result<Box<dyn VaapiBackend>, String> {
    let config = Config {
        width: params.width,
        height: params.height,
        framerate: params.fps,
        bitrate: params.bitrate_bps,
        gop: params.keyframe_interval,
        qp: Some(params.qp),
        device: params.device,
        // `I420Frame` and `i420_to_nv12` always produce limited-range BT.601 samples.
        color: Color::BT601,
        sync_timeout: Some(params.sync_timeout),
    };
    let inner = Encoder::new(config).map_err(|err| format!("{err:#}"))?;
    Ok(Box::new(NativeVaapiBackend { inner }))
}
