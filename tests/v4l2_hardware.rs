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
    NativeV4l2Bus, StreamKind, V4l2Bus, V4l2CameraConfig, V4l2Device, formats_match_stream,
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

#[tokio::test]
#[ignore = "requires a physical Linux V4L2/UVC camera attached to the host"]
async fn physical_v4l2_camera_rgb_and_optional_ir_smoke() {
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
    rgb_source.release(cam);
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
        ir_source.release(cam);
        assert_eq!(res.expect("IR frames"), 3);
    }
}
