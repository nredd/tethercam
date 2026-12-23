//! Thread-isolated VA-API hardware H.264 encoder backend.
//!
//! Wraps the `!Send` Linux `libva` encoder inside a dedicated `"tethercam-vaapi"` OS worker thread
//! so [`VaapiH264Encoder`] is `Send`, satisfies the crate's [`Encoder`] contract, and guarantees
//! the native context is always created and dropped on its owning thread.
//!
//! Reusable `NV12` input scratch storage moves to the worker and back on every frame (both on
//! success and on backend error) to avoid reallocating the input buffer once warm; the backend
//! returns a freshly allocated Annex B `Vec<u8>` per frame.
//!
//! Hardware profile and lifecycle contract:
//! - The underlying `kodecs-vaapi` encoder always opens `VAProfileH264Main` with CABAC and H.264
//!   level `>= 4.0` regardless of the requested [`EncoderConfig::profile`]; [`Encoder::config`]
//!   therefore reports [`Profile::Main`].
//! - Bitrate must satisfy `bitrate_bps * 3 >= fps` so the 3-frame HRD buffer is non-zero.
//! - Any [`EncodeError::Backend`] returned by [`Encoder::encode`] poisons the native VA-API
//!   session; callers must drop and recreate the encoder rather than retrying on the same instance.
//!
//! References:
//! - [VA-API Specification](https://intel.github.io/libva/)
//! - [RTP payload for H.264, RFC 6184](https://www.rfc-editor.org/rfc/rfc6184)
//! - [`nredd/kodecs`](https://github.com/nredd/kodecs) (`kodecs-vaapi` runtime-loaded `libva` fork)

#[cfg(all(feature = "hw-vaapi", target_os = "linux"))]
mod native;

use std::fmt;
use std::num::NonZeroU32;
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use super::annexb::{NAL_PPS, NAL_SPS, contains_idr, nal_unit_type};
use super::convert::i420_to_nv12;
use super::encoder::{EncodeError, EncodedFrame, Encoder, EncoderConfig, Profile};
use super::frame::I420Frame;

/// Upper bound when polling `vaQuerySurfaceStatus` before calling `vaSyncSurface`.
pub(crate) const VAAPI_SYNC_TIMEOUT: Duration = Duration::from_secs(5);

/// Inclusive H.264 quantizer range passed to the VA-API rate controller.
///
/// The wider floor (`1..=51` instead of `24..=51`) lets the hardware encoder use finer
/// quantization on static scenes without clipping quality.
pub(crate) const VAAPI_QP_RANGE: RangeInclusive<u8> = 1..=51;

/// Validated parameters used to open a VA-API encoder backend on its worker thread.
pub(crate) struct VaapiOpenParams {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) fps: u32,
    pub(crate) bitrate_bps: u32,
    pub(crate) keyframe_interval: NonZeroU32,
    pub(crate) qp: RangeInclusive<u8>,
    pub(crate) device: Option<PathBuf>,
    pub(crate) sync_timeout: Duration,
}

/// Narrow backend seam implemented by the thin native VA-API leaf and unit-test fakes.
pub(crate) trait VaapiBackend {
    /// Bare H.264 SPS NAL unit (no Annex B start code).
    fn sps(&self) -> &[u8];
    /// Bare H.264 PPS NAL unit (no Annex B start code).
    fn pps(&self) -> &[u8];
    /// Encode one tightly-packed NV12 frame into an Annex B access unit.
    fn encode_nv12(&mut self, nv12: &[u8], keyframe: bool) -> Result<Vec<u8>, String>;
}

type BackendFactory =
    Box<dyn FnOnce(VaapiOpenParams) -> Result<Box<dyn VaapiBackend>, String> + Send>;
type InitReply = Result<(Vec<u8>, Vec<u8>), String>;
type EncodeReply = Result<(Vec<u8>, Vec<u8>), (String, Vec<u8>)>;

enum WorkerCommand {
    Encode {
        nv12: Vec<u8>,
        keyframe: bool,
        reply: SyncSender<EncodeReply>,
    },
}

/// Hardware VA-API H.264 encoder isolated on a dedicated OS thread.
///
/// Constructed with [`Encoder::configure`] (auto-selecting the first H.264-capable render node)
/// or [`Self::configure_with_device`] (targeting an explicit DRM render node path). Dropping the
/// encoder closes the command channel and joins the worker thread so the `!Send` VA-API context
/// is released on its owning thread.
pub struct VaapiH264Encoder {
    config: EncoderConfig,
    sps: Vec<u8>,
    pps: Vec<u8>,
    nv12_scratch: Vec<u8>,
    force_keyframe: bool,
    tx: Option<SyncSender<WorkerCommand>>,
    worker: Option<JoinHandle<()>>,
}

impl fmt::Debug for VaapiH264Encoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VaapiH264Encoder")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

impl Drop for VaapiH264Encoder {
    fn drop(&mut self) {
        drop(self.tx.take());
        let _ = self.worker.take().map(JoinHandle::join);
    }
}

impl VaapiH264Encoder {
    /// Configure a VA-API encoder on an optional explicit DRM render node path (for example
    /// `/dev/dri/renderD128`). When `device` is `None`, the backend probes available render nodes.
    ///
    /// # Errors
    /// Returns any validation error from [`EncoderConfig::level_idc`], or [`EncodeError::Backend`]
    /// when `hw-vaapi` is not enabled on Linux or opening the hardware session fails.
    pub fn configure_with_device(
        config: EncoderConfig, device: Option<PathBuf>,
    ) -> Result<Self, EncodeError> {
        Self::configure_with_factory(config, device, Box::new(open_native_backend))
    }

    pub(crate) fn configure_with_factory(
        config: EncoderConfig, device: Option<PathBuf>, factory: BackendFactory,
    ) -> Result<Self, EncodeError> {
        let _level = config.level_idc()?;
        let params = VaapiOpenParams {
            width: config.width,
            height: config.height,
            fps: config.fps,
            bitrate_bps: config.bitrate_bps,
            // `level_idc()` already rejected `keyframe_interval == 0`.
            keyframe_interval: NonZeroU32::new(config.keyframe_interval).unwrap_or(NonZeroU32::MIN),
            qp: VAAPI_QP_RANGE,
            device,
            sync_timeout: VAAPI_SYNC_TIMEOUT,
        };
        let (init_tx, init_rx) = mpsc::sync_channel(1);
        let (tx, rx) = mpsc::sync_channel(1);
        map_spawn(
            thread::Builder::new()
                .name("tethercam-vaapi".into())
                .spawn(move || worker_loop(params, factory, &init_tx, &rx)),
        )
        .and_then(|worker| finish_configure(config, tx, worker, &init_rx))
    }
}

impl Encoder for VaapiH264Encoder {
    fn configure(config: EncoderConfig) -> Result<Self, EncodeError> {
        Self::configure_with_device(config, None)
    }

    fn config(&self) -> &EncoderConfig {
        &self.config
    }

    fn sps(&self) -> &[u8] {
        &self.sps
    }

    fn pps(&self) -> &[u8] {
        &self.pps
    }

    fn force_keyframe(&mut self) {
        self.force_keyframe = true;
    }

    fn encode(
        &mut self, frame: &I420Frame, out: &mut Vec<u8>,
    ) -> Result<EncodedFrame, EncodeError> {
        out.clear();
        if (frame.width(), frame.height()) != (self.config.width, self.config.height) {
            return Err(EncodeError::FrameMismatch {
                width: self.config.width,
                height: self.config.height,
                actual_width: frame.width(),
                actual_height: frame.height(),
            });
        }
        i420_to_nv12(frame, &mut self.nv12_scratch);
        let nv12 = std::mem::take(&mut self.nv12_scratch);
        let keyframe = self.force_keyframe;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let command = WorkerCommand::Encode {
            nv12,
            keyframe,
            reply: reply_tx,
        };
        let reply = self
            .tx
            .as_ref()
            .ok_or_else(worker_exited)
            .and_then(|tx| tx.send(command).map_err(|_| worker_exited()))
            .and_then(|()| reply_rx.recv().map_err(|_| worker_exited()))?;
        match reply {
            Ok((access_unit, nv12)) => {
                self.nv12_scratch = nv12;
                validate_access_unit(&access_unit)?;
                self.force_keyframe = false;
                out.extend_from_slice(&access_unit);
                Ok(EncodedFrame {
                    keyframe: contains_idr(out),
                })
            }
            Err((err, nv12)) => {
                self.nv12_scratch = nv12;
                Err(EncodeError::Backend(err))
            }
        }
    }
}

fn finish_configure(
    config: EncoderConfig, tx: SyncSender<WorkerCommand>, worker: JoinHandle<()>,
    init_rx: &Receiver<InitReply>,
) -> Result<VaapiH264Encoder, EncodeError> {
    let init = init_rx
        .recv()
        .map_err(|_| worker_exited())
        .and_then(|res| res.map_err(EncodeError::Backend));
    match init {
        Ok((sps, pps)) => {
            if let Err(err) = validate_parameter_set(&sps, NAL_SPS, "SPS")
                .and_then(|()| validate_parameter_set(&pps, NAL_PPS, "PPS"))
            {
                drop(tx);
                let _ = worker.join();
                return Err(err);
            }
            Ok(VaapiH264Encoder {
                // `kodecs-vaapi` always encodes H.264 Main (CABAC, level >= 4.0).
                config: EncoderConfig {
                    profile: Profile::Main,
                    ..config
                },
                sps,
                pps,
                nv12_scratch: Vec::new(),
                force_keyframe: false,
                tx: Some(tx),
                worker: Some(worker),
            })
        }
        Err(err) => {
            drop(tx);
            let _ = worker.join();
            Err(err)
        }
    }
}

fn worker_loop(
    params: VaapiOpenParams, factory: BackendFactory, init_tx: &SyncSender<InitReply>,
    rx: &Receiver<WorkerCommand>,
) {
    let mut backend = match factory(params) {
        Ok(backend) => backend,
        Err(err) => {
            let _ = init_tx.send(Err(err));
            return;
        }
    };
    let sps = backend.sps().to_vec();
    let pps = backend.pps().to_vec();
    let _ = init_tx.send(Ok((sps, pps)));
    while let Ok(command) = rx.recv() {
        let WorkerCommand::Encode {
            nv12,
            keyframe,
            reply,
        } = command;
        let response = match backend.encode_nv12(&nv12, keyframe) {
            Ok(access_unit) => Ok((access_unit, nv12)),
            Err(err) => Err((err, nv12)),
        };
        let _ = reply.send(response);
    }
}

fn validate_parameter_set(nal: &[u8], expected: u8, name: &str) -> Result<(), EncodeError> {
    if nal_unit_type(nal) == Some(expected) {
        Ok(())
    } else {
        Err(EncodeError::Backend(format!(
            "VA-API backend returned invalid {name} NAL unit"
        )))
    }
}

fn validate_access_unit(access_unit: &[u8]) -> Result<(), EncodeError> {
    if access_unit.is_empty() {
        Err(EncodeError::Backend(
            "VA-API backend produced no access unit".into(),
        ))
    } else {
        Ok(())
    }
}

fn map_spawn(result: std::io::Result<JoinHandle<()>>) -> Result<JoinHandle<()>, EncodeError> {
    result.map_err(|err| EncodeError::Backend(format!("failed to spawn VA-API worker: {err}")))
}

fn worker_exited() -> EncodeError {
    EncodeError::Backend("VA-API encoder worker exited unexpectedly".into())
}

#[cfg(all(feature = "hw-vaapi", target_os = "linux"))]
fn open_native_backend(params: VaapiOpenParams) -> Result<Box<dyn VaapiBackend>, String> {
    native::open_native(params)
}

#[cfg(not(all(feature = "hw-vaapi", target_os = "linux")))]
fn open_native_backend(params: VaapiOpenParams) -> Result<Box<dyn VaapiBackend>, String> {
    let _ = (
        params.width,
        params.height,
        params.fps,
        params.bitrate_bps,
        params.keyframe_interval,
        params.qp,
        params.device,
        params.sync_timeout,
    );
    Err("VA-API hardware encoder requires a Linux build with the `hw-vaapi` feature".into())
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    fn test_config() -> EncoderConfig {
        EncoderConfig {
            width: 16,
            height: 16,
            fps: 15,
            bitrate_bps: 200_000,
            keyframe_interval: 30,
            profile: super::super::encoder::Profile::Baseline,
        }
    }

    fn idr_au() -> Vec<u8> {
        vec![
            0, 0, 0, 1, 0x67, 0x4D, 0x40, 0x1F, // SPS
            0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0x80, // PPS
            0, 0, 0, 1, 0x65, 0x88, 0x84, 0x01, // IDR
        ]
    }

    fn p_au() -> Vec<u8> {
        vec![0, 0, 0, 1, 0x41, 0x9A, 0x01, 0x02]
    }

    struct FakeVaapiBackend {
        sps: Vec<u8>,
        pps: Vec<u8>,
        /// Holds a `!Send` marker to prove the backend never crosses thread boundaries.
        _not_send: Rc<()>,
        mode: FakeMode,
        dropped: Option<Arc<AtomicBool>>,
        frames_seen: u32,
        last_keyframe: bool,
        last_nv12_len: usize,
    }

    #[derive(Clone, Copy)]
    enum FakeMode {
        Normal,
        FailEncode,
        EmptyOutput,
        PanicEncode,
    }

    impl FakeVaapiBackend {
        fn normal(dropped: Option<Arc<AtomicBool>>) -> Self {
            Self {
                sps: vec![0x67, 0x4D, 0x40, 0x1F],
                pps: vec![0x68, 0xEE, 0x3C, 0x80],
                _not_send: Rc::new(()),
                mode: FakeMode::Normal,
                dropped,
                frames_seen: 0,
                last_keyframe: false,
                last_nv12_len: 0,
            }
        }
    }

    impl Drop for FakeVaapiBackend {
        fn drop(&mut self) {
            if let Some(flag) = &self.dropped {
                flag.store(true, Ordering::SeqCst);
            }
        }
    }

    impl VaapiBackend for FakeVaapiBackend {
        fn sps(&self) -> &[u8] {
            &self.sps
        }

        fn pps(&self) -> &[u8] {
            &self.pps
        }

        fn encode_nv12(&mut self, nv12: &[u8], keyframe: bool) -> Result<Vec<u8>, String> {
            self.last_nv12_len = nv12.len();
            self.last_keyframe = keyframe;
            self.frames_seen += 1;
            match self.mode {
                FakeMode::Normal => {
                    if keyframe || self.frames_seen == 1 {
                        Ok(idr_au())
                    } else {
                        Ok(p_au())
                    }
                }
                FakeMode::FailEncode => Err("synthetic encode failure".into()),
                FakeMode::EmptyOutput => Ok(Vec::new()),
                FakeMode::PanicEncode => panic!("synthetic worker panic"),
            }
        }
    }

    #[test]
    fn vaapi_encoder_is_send_and_redacts_scratch_in_debug() {
        fn assert_send<T: Send>() {}
        assert_send::<VaapiH264Encoder>();

        let config = test_config();
        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_flag = Arc::clone(&dropped);
        let encoder = VaapiH264Encoder::configure_with_factory(
            config,
            Some(PathBuf::from("/dev/dri/renderD128")),
            Box::new(move |params| {
                assert_eq!(params.width, 16);
                assert_eq!(params.height, 16);
                assert_eq!(params.fps, 15);
                assert_eq!(params.bitrate_bps, 200_000);
                assert_eq!(params.keyframe_interval.get(), 30);
                assert_eq!(params.qp, VAAPI_QP_RANGE);
                assert_eq!(params.device, Some(PathBuf::from("/dev/dri/renderD128")));
                assert_eq!(params.sync_timeout, VAAPI_SYNC_TIMEOUT);
                Ok(Box::new(FakeVaapiBackend::normal(Some(dropped_flag))))
            }),
        )
        .unwrap();
        assert_eq!(
            encoder.config(),
            &EncoderConfig {
                profile: Profile::Main,
                ..config
            }
        );
        assert_eq!(encoder.sps(), &[0x67, 0x4D, 0x40, 0x1F]);
        assert_eq!(encoder.pps(), &[0x68, 0xEE, 0x3C, 0x80]);
        let dbg = format!("{encoder:?}");
        assert!(dbg.contains("VaapiH264Encoder"));
        assert!(!dbg.contains("nv12_scratch"));
        drop(encoder);
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[test]
    fn encodes_idr_p_frame_force_keyframe_and_reuses_nv12_scratch() {
        let mut encoder = VaapiH264Encoder::configure_with_factory(
            test_config(),
            None,
            Box::new(|_| Ok(Box::new(FakeVaapiBackend::normal(None)))),
        )
        .unwrap();
        let frame = I420Frame::new(16, 16).unwrap();
        let mut out = Vec::new();

        let first = encoder.encode(&frame, &mut out).unwrap();
        assert!(first.keyframe);
        assert_eq!(out, idr_au());
        let scratch_ptr = encoder.nv12_scratch.as_ptr();

        let second = encoder.encode(&frame, &mut out).unwrap();
        assert!(!second.keyframe);
        assert_eq!(out, p_au());
        assert_eq!(encoder.nv12_scratch.as_ptr(), scratch_ptr);

        encoder.force_keyframe();
        let third = encoder.encode(&frame, &mut out).unwrap();
        assert!(third.keyframe);
        assert_eq!(out, idr_au());

        let wrong = I420Frame::new(32, 16).unwrap();
        let err = encoder.encode(&wrong, &mut out).unwrap_err();
        assert_eq!(
            err,
            EncodeError::FrameMismatch {
                width: 16,
                height: 16,
                actual_width: 32,
                actual_height: 16,
            }
        );
        assert_eq!(out, [] as [u8; 0]);
    }

    #[test]
    fn rejects_invalid_config_factory_error_and_bad_parameter_sets() {
        let mut bad_cfg = test_config();
        bad_cfg.width = 15;
        assert!(matches!(
            VaapiH264Encoder::configure_with_factory(bad_cfg, None, Box::new(open_native_backend),),
            Err(EncodeError::InvalidDimensions { .. })
        ));

        let factory_err = VaapiH264Encoder::configure_with_factory(
            test_config(),
            None,
            Box::new(|_| Err("open failed".into())),
        )
        .unwrap_err();
        assert_eq!(factory_err, EncodeError::Backend("open failed".into()));

        for (sps, pps, label) in [
            (vec![], vec![0x68, 1], "SPS"),
            (vec![0x68, 1], vec![0x68, 1], "SPS"),
            (vec![0x67, 1], vec![], "PPS"),
            (vec![0x67, 1], vec![0x67, 1], "PPS"),
        ] {
            let err = VaapiH264Encoder::configure_with_factory(
                test_config(),
                None,
                Box::new(move |_| {
                    let mut backend = FakeVaapiBackend::normal(None);
                    backend.sps = sps;
                    backend.pps = pps;
                    Ok(Box::new(backend))
                }),
            )
            .unwrap_err();
            assert_eq!(
                err,
                EncodeError::Backend(format!("VA-API backend returned invalid {label} NAL unit"))
            );
        }

        // Covers `map_spawn` error formatting helper cleanly.
        assert_eq!(
            map_spawn(Err(std::io::Error::other("no threads"))).unwrap_err(),
            EncodeError::Backend("failed to spawn VA-API worker: no threads".into())
        );

        // Exercises the real `open_native_backend` entry point (fails cleanly on GPU-less hosts
        // and non-Linux/default-feature builds).
        let _ = VaapiH264Encoder::configure(test_config());
        assert!(
            VaapiH264Encoder::configure_with_device(
                test_config(),
                Some(PathBuf::from("/dev/null"))
            )
            .is_err()
        );
    }

    #[test]
    fn handles_encode_error_empty_au_and_worker_exit() {
        let frame = I420Frame::new(16, 16).unwrap();
        let mut out = vec![0xAA];

        let mut failing = VaapiH264Encoder::configure_with_factory(
            test_config(),
            None,
            Box::new(|_| {
                let mut backend = FakeVaapiBackend::normal(None);
                backend.mode = FakeMode::FailEncode;
                Ok(Box::new(backend))
            }),
        )
        .unwrap();
        let err = failing.encode(&frame, &mut out).unwrap_err();
        assert_eq!(err, EncodeError::Backend("synthetic encode failure".into()));
        assert_eq!(out, [] as [u8; 0]);
        // Scratch buffer is returned even on backend error, and pending keyframe stays set.
        assert_eq!(failing.nv12_scratch.len(), 16 * 16 * 3 / 2);

        failing.force_keyframe();
        assert!(failing.encode(&frame, &mut out).is_err());
        assert!(failing.force_keyframe);

        let mut empty = VaapiH264Encoder::configure_with_factory(
            test_config(),
            None,
            Box::new(|_| {
                let mut backend = FakeVaapiBackend::normal(None);
                backend.mode = FakeMode::EmptyOutput;
                Ok(Box::new(backend))
            }),
        )
        .unwrap();
        empty.force_keyframe();
        assert_eq!(
            empty.encode(&frame, &mut out).unwrap_err(),
            EncodeError::Backend("VA-API backend produced no access unit".into())
        );
        assert!(empty.force_keyframe);

        let mut panicking = VaapiH264Encoder::configure_with_factory(
            test_config(),
            None,
            Box::new(|_| {
                let mut backend = FakeVaapiBackend::normal(None);
                backend.mode = FakeMode::PanicEncode;
                Ok(Box::new(backend))
            }),
        )
        .unwrap();
        // First call fails on recv because the worker panicked before replying.
        assert_eq!(
            panicking.encode(&frame, &mut out).unwrap_err(),
            worker_exited()
        );
        // Wait briefly for the worker thread to finish tearing down its channel endpoint.
        let _ = panicking.worker.take().map(JoinHandle::join);
        // Second call fails on send because the worker channel is closed.
        assert_eq!(
            panicking.encode(&frame, &mut out).unwrap_err(),
            worker_exited()
        );
        // Explicitly cleared sender also reports worker exited.
        panicking.tx = None;
        assert_eq!(
            panicking.encode(&frame, &mut out).unwrap_err(),
            worker_exited()
        );
    }

    #[test]
    fn worker_panic_during_init_reports_worker_exited() {
        let err = VaapiH264Encoder::configure_with_factory(
            test_config(),
            None,
            Box::new(|_| panic!("synthetic init panic")),
        )
        .unwrap_err();
        assert_eq!(err, worker_exited());
    }
}
