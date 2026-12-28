//! Opt-in physical Linux V4L2 / UVC camera smoke test (for example Logitech Brio 4K RGB + IR).
//!
//! Always `#[ignore]` so automated test runs never touch real `/dev/video*` hardware. Run
//! explicitly by the hardware owner when a camera is attached:
//!
//! ```sh
//! cargo test --test v4l2_hardware -- --ignored --nocapture
//! ```
//!
//! References:
//! - `docs/v4l2-webcam.md`
//! - <https://docs.kernel.org/userspace-api/media/v4l/v4l2.html>

#![cfg(target_os = "linux")]

use std::time::Duration;

use tethercam::supervisor::{CameraSession, CameraSource, SessionBody, V4l2Source};
use tethercam::transport::v4l2::{
    BRIO_4K_PRODUCT_ID, BrioFov, FourCc, IrEmitterMode, LOGITECH_VENDOR_ID, NativeV4l2Bus,
    SelectFilter, StreamKind, UvcXuRequest, V4l2Bus, V4l2Camera, V4l2CameraConfig, V4l2Device,
    V4l2HardwarePresets, formats_match_stream,
};
use tokio::time::timeout;

struct CaptureThreeFrames;
impl<S: CameraSession> SessionBody<S, usize> for CaptureThreeFrames {
    async fn run(self, session: &mut S) -> Result<usize, tethercam::supervisor::CameraError> {
        let summary = session.probe_summary();
        assert_eq!(summary.protocol_label, "V4L2 UVC");
        assert!(summary.capabilities.live_view);
        assert!(!summary.capabilities.still_capture);
        for _ in 0..3 {
            let payload = session.next_frame().await?;
            assert!(payload.width() > 0 && payload.height() > 0);
        }
        Ok(3)
    }
}

/// Serialize physical V4L2 hardware tests so concurrent runs never contend on one camera.
static HARDWARE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
#[ignore = "requires a physical Linux V4L2/UVC camera attached to the host"]
async fn physical_v4l2_camera_rgb_and_optional_ir_smoke() {
    let _guard = HARDWARE_LOCK.lock().await;
    let bus = NativeV4l2Bus::default();
    let devices = bus.list_devices().expect("enumerate V4L2 devices");
    let capture: Vec<_> = devices
        .into_iter()
        .filter(tethercam::transport::v4l2::V4l2DeviceInfo::is_video_capture)
        .collect();
    assert_ne!(
        capture.len(),
        0,
        "no V4L2 video capture device attached (check /dev/video* permissions)"
    );

    let mut cfg = V4l2CameraConfig::default();
    let mut rgb_source = V4l2Source::new(bus.clone(), cfg.clone());
    let cam = rgb_source
        .connect()
        .await
        .expect("open RGB V4L2 camera")
        .expect("RGB V4L2 camera present");
    let (cam, res) = timeout(
        Duration::from_secs(15),
        rgb_source.run_session(cam, std::time::Instant::now, CaptureThreeFrames),
    )
    .await
    .expect("RGB capture deadline");
    rgb_source.release(cam).await;
    assert_eq!(res.expect("RGB frames"), 3);

    // If an IR capture node (such as Logitech Brio 4K 340x340 GREY) is present, verify it too.
    let has_ir = capture.iter().any(|info| {
        bus.open(&info.path)
            .and_then(|dev| dev.query_formats())
            .is_ok_and(|fmts| formats_match_stream(&fmts, StreamKind::Ir))
    });
    if has_ir {
        cfg.filter.stream = StreamKind::Ir;
        let mut ir_source = V4l2Source::new(bus, cfg);
        let cam = ir_source
            .connect()
            .await
            .expect("open IR V4L2 camera")
            .expect("IR V4L2 camera present");
        let (cam, res) = timeout(
            Duration::from_secs(15),
            ir_source.run_session(cam, std::time::Instant::now, CaptureThreeFrames),
        )
        .await
        .expect("IR capture deadline");
        ir_source.release(cam).await;
        assert_eq!(res.expect("IR frames"), 3);
    }
}

const BRIO_4K_ALT_PRODUCT_ID: u16 = 0x086b;
const V4L2_CID_BACKLIGHT_COMPENSATION: u32 = 0x0098_091c;
const LOGITECH_BRIO_VIDEO_PIPE_GUID: [u8; 16] = [
    0x15, 0x02, 0xe4, 0x49, 0x34, 0xf4, 0xfe, 0x47, 0xb1, 0x58, 0x0e, 0x88, 0x50, 0x23, 0xe5, 0x1b,
];
const BRIO_FOV_SELECTOR: u8 = 0x05;
const MS_CAMERA_CONTROL_XU_GUID: [u8; 16] = [
    0xdc, 0x95, 0x3f, 0x0f, 0x32, 0x26, 0x4e, 0x4c, 0x92, 0xc9, 0xa0, 0x47, 0x82, 0xf4, 0x3b, 0xc8,
];
const MSXU_FACE_AUTH_SELECTOR: u8 = 0x06;

struct RestoreBrioState {
    bus: NativeV4l2Bus,
    rgb_path: std::path::PathBuf,
    fov_unit_id: u8,
    original_fov: u8,
    original_backlight: i32,
    original_face_auth: Option<(std::path::PathBuf, u8, Vec<u8>)>,
}

impl Drop for RestoreBrioState {
    fn drop(&mut self) {
        if let Ok(mut dev) = self.bus.open(&self.rgb_path) {
            let mut fov = [self.original_fov];
            let _ = dev.query_xu(
                self.fov_unit_id,
                BRIO_FOV_SELECTOR,
                UvcXuRequest::SetCur,
                &mut fov,
            );
            let _ = dev.set_control(V4L2_CID_BACKLIGHT_COMPENSATION, self.original_backlight);
        }
        if let Some((path, unit_id, mut payload)) = self.original_face_auth.take()
            && let Ok(mut dev) = self.bus.open(&path)
        {
            let _ = dev.query_xu(
                unit_id,
                MSXU_FACE_AUTH_SELECTOR,
                UvcXuRequest::SetCur,
                &mut payload,
            );
        }
    }
}

async fn verify_brio_fov_and_hdr(bus: &NativeV4l2Bus, rgb_path: &std::path::Path, fov_unit_id: u8) {
    for fov in [BrioFov::Wide90, BrioFov::Medium78, BrioFov::Narrow65] {
        let mut cam = V4l2Camera::open(
            bus.clone(),
            V4l2CameraConfig {
                filter: SelectFilter {
                    device_path: Some(rgb_path.to_path_buf()),
                    stream: StreamKind::Rgb,
                    ..SelectFilter::default()
                },
                presets: V4l2HardwarePresets {
                    fov: Some(fov),
                    hdr: None,
                    ir_emitter: None,
                },
                ..V4l2CameraConfig::default()
            },
        )
        .expect("open RGB with FOV preset");
        let frame = timeout(Duration::from_secs(10), cam.next_frame())
            .await
            .expect("FOV frame deadline")
            .expect("FOV frame");
        assert!(frame.width > 0 && frame.height > 0);
        cam.close().expect("close RGB after FOV preset");

        let mut verify_dev = bus.open(rgb_path).expect("open RGB for FOV verify");
        let mut actual_fov = [0_u8; 1];
        verify_dev
            .query_xu(
                fov_unit_id,
                BRIO_FOV_SELECTOR,
                UvcXuRequest::GetCur,
                &mut actual_fov,
            )
            .expect("verify FOV GetCur");
        assert_eq!(actual_fov[0], fov.wire_byte());
    }

    for hdr in [false, true] {
        let mut cam = V4l2Camera::open(
            bus.clone(),
            V4l2CameraConfig {
                filter: SelectFilter {
                    device_path: Some(rgb_path.to_path_buf()),
                    stream: StreamKind::Rgb,
                    ..SelectFilter::default()
                },
                presets: V4l2HardwarePresets {
                    fov: None,
                    hdr: Some(hdr),
                    ir_emitter: None,
                },
                ..V4l2CameraConfig::default()
            },
        )
        .expect("open RGB with HDR preset");
        let value = cam
            .get_control(V4L2_CID_BACKLIGHT_COMPENSATION)
            .expect("read BACKLIGHT_COMPENSATION");
        assert_eq!(value, i32::from(hdr));
        cam.close().expect("close RGB after HDR preset");
    }
}

fn snapshot_face_auth(
    bus: &NativeV4l2Bus, path: &std::path::Path, unit_id: u8,
) -> Option<(Vec<u8>, bool)> {
    let mut dev = bus.open(path).ok()?;
    let mut len_buf = [0_u8; 2];
    dev.query_xu(
        unit_id,
        MSXU_FACE_AUTH_SELECTOR,
        UvcXuRequest::GetLen,
        &mut len_buf,
    )
    .ok()?;
    let len = usize::from(u16::from_le_bytes(len_buf));
    if !(9..=64).contains(&len) {
        return None;
    }
    let mut info = [0_u8; 1];
    dev.query_xu(
        unit_id,
        MSXU_FACE_AUTH_SELECTOR,
        UvcXuRequest::GetInfo,
        &mut info,
    )
    .ok()?;
    if (info[0] & 0x03) != 0x03 {
        return None;
    }
    let mut cur = vec![0_u8; len];
    dev.query_xu(
        unit_id,
        MSXU_FACE_AUTH_SELECTOR,
        UvcXuRequest::GetCur,
        &mut cur,
    )
    .ok()?;
    let mut max = vec![0_u8; len];
    let has_d0 = dev
        .query_xu(
            unit_id,
            MSXU_FACE_AUTH_SELECTOR,
            UvcXuRequest::GetMax,
            &mut max,
        )
        .is_ok()
        && max.first().is_some_and(|&count| {
            let count = usize::from(count);
            count > 0
                && count * 8 < len
                && max[1..]
                    .as_chunks::<8>()
                    .0
                    .iter()
                    .take(count)
                    .all(|entry| (entry[1] & 0x01) != 0)
        });
    Some((cur, has_d0))
}

async fn verify_brio_ir_emitter(
    bus: &NativeV4l2Bus, ir_path: &std::path::Path, face_auth_unit_id: Option<u8>,
    d0_supported: bool,
) {
    let before_off = face_auth_unit_id
        .and_then(|uid| snapshot_face_auth(bus, ir_path, uid))
        .map(|(cur, _)| cur);
    for mode in [IrEmitterMode::Auto, IrEmitterMode::On, IrEmitterMode::Off] {
        let mut ir_cam = V4l2Camera::open(
            bus.clone(),
            V4l2CameraConfig {
                filter: SelectFilter {
                    device_path: Some(ir_path.to_path_buf()),
                    stream: StreamKind::Ir,
                    ..SelectFilter::default()
                },
                presets: V4l2HardwarePresets {
                    fov: None,
                    hdr: None,
                    ir_emitter: Some(mode),
                },
                ..V4l2CameraConfig::default()
            },
        )
        .expect("open IR with emitter preset");
        if matches!(mode, IrEmitterMode::Auto | IrEmitterMode::On) {
            let frame = timeout(Duration::from_secs(10), ir_cam.next_frame())
                .await
                .expect("IR frame deadline")
                .expect("IR frame");
            assert_eq!(frame.fourcc, FourCc::GREY);
            assert!(frame.width > 0 && frame.height > 0);
        }
        ir_cam.close().expect("close IR after emitter preset");
        if mode == IrEmitterMode::Off
            && !d0_supported
            && let (Some(uid), Some(expected)) = (face_auth_unit_id, &before_off)
            && let Some((after_off, _)) = snapshot_face_auth(bus, ir_path, uid)
        {
            assert_eq!(&after_off, expected, "Off must not write unsupported D0");
        }
    }
}

#[tokio::test]
#[ignore = "requires a physical Logitech Brio 4K attached to the host"]
async fn physical_brio_4k_xu_presets_and_ir_smoke() {
    let _guard = HARDWARE_LOCK.lock().await;
    let bus = NativeV4l2Bus::default();
    let capture: Vec<_> = bus
        .list_devices()
        .expect("enumerate V4L2 devices")
        .into_iter()
        .filter(|info| {
            info.is_video_capture()
                && info.vendor_id == Some(LOGITECH_VENDOR_ID)
                && matches!(
                    info.product_id,
                    Some(BRIO_4K_PRODUCT_ID | BRIO_4K_ALT_PRODUCT_ID)
                )
        })
        .collect();
    assert!(
        !capture.is_empty(),
        "no Logitech Brio 4K capture node found"
    );

    let rgb_info = capture
        .iter()
        .find(|info| {
            bus.open(&info.path)
                .and_then(|dev| dev.query_formats())
                .is_ok_and(|fmts| formats_match_stream(&fmts, StreamKind::Rgb))
        })
        .expect("Brio 4K RGB capture node");
    let units = bus
        .extension_units(&rgb_info.path)
        .expect("read Brio 4K extension units");
    let fov_unit = units
        .iter()
        .find(|u| u.guid == LOGITECH_BRIO_VIDEO_PIPE_GUID && u.supports_selector(BRIO_FOV_SELECTOR))
        .expect("Brio 4K FOV extension unit");
    let fov_unit_id = fov_unit.unit_id;
    let msxu_unit = units
        .iter()
        .find(|u| {
            u.guid == MS_CAMERA_CONTROL_XU_GUID && u.supports_selector(MSXU_FACE_AUTH_SELECTOR)
        })
        .expect("Brio 4K MSXU Face Auth extension unit");
    let msxu_unit_id = msxu_unit.unit_id;

    let mut probe_dev = bus
        .open(&rgb_info.path)
        .expect("open RGB node for snapshot");
    let original_backlight = probe_dev
        .get_control(V4L2_CID_BACKLIGHT_COMPENSATION)
        .expect("read initial BACKLIGHT_COMPENSATION");
    let mut initial_fov = [0_u8; 1];
    probe_dev
        .query_xu(
            fov_unit_id,
            BRIO_FOV_SELECTOR,
            UvcXuRequest::GetCur,
            &mut initial_fov,
        )
        .expect("read initial FOV");
    drop(probe_dev);

    let ir_info = capture.iter().find(|info| {
        bus.open(&info.path)
            .and_then(|dev| dev.query_formats())
            .is_ok_and(|fmts| formats_match_stream(&fmts, StreamKind::Ir))
    });
    let ir_snap = ir_info.and_then(|info| {
        snapshot_face_auth(&bus, &info.path, msxu_unit_id)
            .map(|(cur, has_d0)| (info.path.clone(), cur, has_d0))
    });
    let d0_supported = ir_snap.as_ref().is_some_and(|(_, _, has_d0)| *has_d0);

    let _restore = RestoreBrioState {
        bus: bus.clone(),
        rgb_path: rgb_info.path.clone(),
        fov_unit_id,
        original_fov: initial_fov[0],
        original_backlight,
        original_face_auth: ir_snap.map(|(path, cur, _)| (path, msxu_unit_id, cur)),
    };

    verify_brio_fov_and_hdr(&bus, &rgb_info.path, fov_unit_id).await;
    if let Some(ir_info) = ir_info {
        verify_brio_ir_emitter(&bus, &ir_info.path, Some(msxu_unit_id), d0_supported).await;
    }
}
