//! Exercise the actual Linux native V4L2 leaf through `v4l2loopback`, never a physical camera.
//!
//! Gated on `TETHERCAM_V4L2=1` (mandatory on hosted Linux CI). Opens ONLY the synthetic
//! `v4l2loopback` node whose card label is `tethercam-ci-v4l2`, never touching real `/dev/video*`
//! cameras.
//!
//! References:
//! - <https://docs.kernel.org/userspace-api/media/v4l/v4l2.html>
//! - <https://github.com/umlaeute/v4l2loopback>

#![cfg(target_os = "linux")]

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use linux_video_core::private::Internal;
use linux_video_core::{
    BufferType, CtrlFlag, CtrlId, CtrlType, Format, FourCc as CoreFourCc, Fract, OutputParm,
    PixFormat, QueryExtCtrl, StreamParm,
};
use tethercam::transport::v4l2::{
    FourCc, FrameInterval, NativeV4l2Bus, SelectFilter, UvcXuRequest, V4l2Bus, V4l2Device,
    V4l2Error, V4l2Stream,
};
use tokio::time::timeout;

/// Exact card label provisioned by `tethercam-tools v4l2 prepare`.
const CI_CARD_LABEL: &str = "tethercam-ci-v4l2";

fn emulation_enabled() -> bool {
    let enabled = std::env::var("TETHERCAM_V4L2").as_deref() == Ok("1");
    assert!(
        enabled || std::env::var_os("CI").is_none(),
        "Linux CI must enable real V4L2 loopback backend execution"
    );
    enabled
}

fn find_ci_loopback(sysfs: &Path, dev: &Path) -> PathBuf {
    let entries = std::fs::read_dir(sysfs).expect("list V4L2 sysfs nodes");
    let mut matches = entries.filter_map(Result::ok).filter(|entry| {
        std::fs::read_to_string(entry.path().join("name"))
            .is_ok_and(|name| name.trim() == CI_CARD_LABEL)
    });
    let entry = matches.next().expect("missing synthetic v4l2loopback node");
    assert!(
        matches.next().is_none(),
        "ambiguous synthetic loopback label"
    );
    let name = entry.file_name();
    let name = name.to_str().expect("UTF-8 video node");
    assert!(
        name.strip_prefix("video")
            .is_some_and(|suffix| !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit())),
        "invalid synthetic video node"
    );
    dev.join(name)
}

#[test]
fn synthetic_lookup_uses_sysfs_label() {
    let temp = tempfile::tempdir().expect("tempdir");
    let sysfs = temp.path().join("sysfs");
    let dev = temp.path().join("dev");
    for (node, label) in [("video2", "other camera"), ("video3", CI_CARD_LABEL)] {
        let path = sysfs.join(node);
        std::fs::create_dir_all(&path).expect("create sysfs node");
        std::fs::write(path.join("name"), label).expect("write sysfs label");
    }
    assert_eq!(find_ci_loopback(&sysfs, &dev), dev.join("video3"));
    assert!(!dev.exists());
}

/// Assert capture discovery through the real driver without opening any physical device.
fn assert_loopback_discovery(root: &Path, path: &Path) {
    let sys = root.join("capture-sys");
    let node = sys.join("class/video4linux/video0");
    let dev = root.join("capture-dev");
    std::fs::create_dir_all(&node).expect("create synthetic topology");
    std::fs::write(node.join("name"), CI_CARD_LABEL).expect("write synthetic name");
    std::fs::create_dir(&dev).expect("create isolated device root");
    let alias = dev.join("video0");
    std::os::unix::fs::symlink(path, &alias).expect("link only the synthetic device");
    let missing = dev.join("video99");
    let bus = NativeV4l2Bus::with_roots(sys, dev);
    let devices = bus
        .list_devices()
        .expect("discover loopback capture device");
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].path, alias);
    assert!(devices[0].is_video_capture());
    let (filtered, open_err) = bus
        .list_matching_devices(&SelectFilter {
            device_path: Some(missing),
            ..SelectFilter::default()
        })
        .expect("non-matching filter");
    assert!(filtered.is_empty());
    assert_eq!(open_err, None);
}

fn open_loopback_writer(path: &Path, width: u32, height: u32) -> File {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .expect("open loopback output");
    let fd = file.as_raw_fd();

    let mut fmt = Format::from(BufferType::VideoOutput);
    let pix = fmt.try_mut::<PixFormat>().expect("output pix format");
    pix.set_width(width);
    pix.set_height(height);
    pix.set_pixel_format(CoreFourCc::Yuyv);
    Internal::from(&mut fmt)
        .set(fd)
        .expect("configure loopback output format");

    let mut parm = StreamParm::from(BufferType::VideoOutput);
    let mut fract = Fract::default();
    fract.set_numerator(1);
    fract.set_denominator(30);
    parm.try_mut::<OutputParm>()
        .expect("output parm")
        .set_time_per_frame(fract);
    let _ = Internal::from(&mut parm).set(fd);
    file
}

fn find_writable_scalar_control(fd: std::os::fd::RawFd) -> u32 {
    let mut prev_id = 0_u32;
    while let Some(ctrl) =
        Internal::<QueryExtCtrl>::query_next_fallback(fd, prev_id).expect("query_next_fallback")
    {
        prev_id = ctrl.id();
        let flags = ctrl.flags();
        let blocked = flags.contains(CtrlFlag::ReadOnly)
            || flags.contains(CtrlFlag::Disabled)
            || flags.contains(CtrlFlag::Inactive)
            || flags.contains(CtrlFlag::WriteOnly)
            || flags.contains(CtrlFlag::HasPayload);
        if !blocked
            && matches!(ctrl.type_(), CtrlType::Integer | CtrlType::Boolean)
            && ctrl.max() > ctrl.min()
        {
            return ctrl.id();
        }
    }
    panic!("expected at least one writable scalar control on v4l2loopback");
}

fn exercise_native_controls(
    cap_dev: &mut tethercam::transport::v4l2::NativeV4l2Device, writer_fd: std::os::fd::RawFd,
) -> (u32, i32, i32) {
    let real_id = find_writable_scalar_control(writer_fd);
    let desc = cap_dev
        .query_control(real_id)
        .expect("query real control")
        .expect("real control present");
    assert!(desc.max > desc.min);

    let zoom_id = CtrlId::ZoomAbsolute as u32;
    assert_eq!(
        cap_dev
            .query_control(zoom_id)
            .expect("query unsupported control"),
        None
    );
    assert_eq!(cap_dev.get_control(zoom_id), Err(V4l2Error::Unsupported));
    assert_eq!(cap_dev.set_control(zoom_id, 0), Err(V4l2Error::Unsupported));

    let current = cap_dev.get_control(real_id).expect("device get_control");
    let toggled = if current == desc.min {
        desc.min.saturating_add(desc.step.max(1)).min(desc.max)
    } else {
        desc.min
    };
    assert_ne!(toggled, current);
    cap_dev
        .set_control(real_id, toggled)
        .expect("device set_control");
    assert_eq!(cap_dev.get_control(real_id), Ok(toggled));
    (real_id, current, toggled)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn emulated_v4l2() {
    if !emulation_enabled() {
        return;
    }

    timeout(Duration::from_secs(30), async {
        // 1. Exercise `with_roots` with both a missing `/dev/video99` and a non-V4L2 `/dev/video98`,
        //    plus `query_formats` error handling on a non-V4L2 regular file.
        let temp = tempfile::tempdir().expect("tempdir");
        for num in [98_u32, 99] {
            let dir = temp
                .path()
                .join(format!("sys/class/video4linux/video{num}"));
            std::fs::create_dir_all(&dir).expect("mkdir ghost");
            std::fs::write(dir.join("name"), "ghost\n").expect("write ghost name");
        }
        let dev_dir = temp.path().join("dev");
        std::fs::create_dir_all(&dev_dir).expect("mkdir dev");
        let reg_file = dev_dir.join("video98");
        std::fs::write(&reg_file, b"").expect("write dummy dev");
        let ghost_bus = NativeV4l2Bus::with_roots(temp.path().join("sys"), dev_dir);
        assert_eq!(ghost_bus.list_devices().expect("ghost list").len(), 0);
        let reg_dev = ghost_bus.open(&reg_file).expect("open regular file");
        assert!(reg_dev.query_formats().is_err());
        assert!(reg_dev.query_pixel_formats().is_err());

        // 2. Exercise `open` error on a missing path.
        let bus = NativeV4l2Bus::default();
        assert!(bus.open(Path::new("/dev/tethercam-missing-v4l2")).is_err());

        // 3. Locate ONLY the synthetic CI loopback device.
        let path = find_ci_loopback(Path::new("/sys/class/video4linux"), Path::new("/dev"));

        // 4. Open a `VIDEO_OUTPUT` producer on the synthetic loopback node and write one seed
        //    frame so `v4l2loopback` enters `ready_for_capture` at `320x240 YUYV` @ 30 fps.
        let width = 320u32;
        let height = 240u32;
        let frame_bytes = vec![0x80u8; (width * height * 2) as usize];
        let mut writer = open_loopback_writer(&path, width, height);
        writer.write_all(&frame_bytes).expect("seed frame");
        assert_loopback_discovery(temp.path(), &path);

        // 5. Query formats on the active loopback device (`Discrete` sizes and intervals),
        //    configure `set_format`, configure frame interval, and exercise controls.
        let mut cap_dev = bus.open(&path).expect("open capture loopback");
        let active_formats = cap_dev.query_formats().expect("query active formats");
        let pixel_formats = cap_dev.query_pixel_formats().expect("query pixel formats");
        let expected_pixel_formats: Vec<FourCc> = active_formats.iter().map(|f| f.fourcc).collect();
        assert_eq!(pixel_formats, expected_pixel_formats);
        let yuyv = active_formats
            .iter()
            .find(|f| f.fourcc == FourCc::YUYV)
            .expect("YUYV format");
        let first_size = yuyv.sizes.first().expect("YUYV frame size");
        assert_ne!(first_size.intervals, [] as [FrameInterval; 0]);
        let negotiated = cap_dev
            .set_format(FourCc::YUYV, width, height)
            .expect("set capture format");
        assert_eq!(negotiated.fourcc, FourCc::YUYV);
        assert_eq!(negotiated.width, width);
        assert_eq!(negotiated.height, height);
        let applied = cap_dev
            .set_frame_interval(FrameInterval::new(1, 30).expect("1/30"))
            .expect("set frame interval");
        assert!(applied.is_valid());
        let (real_id, current, toggled) =
            exercise_native_controls(&mut cap_dev, writer.as_raw_fd());
        assert_eq!(bus.extension_units(&path), Ok(Vec::new()));
        assert!(matches!(
            cap_dev.query_xu(0, 0, UvcXuRequest::GetLen, &mut []),
            Err(V4l2Error::InvalidSelector(_))
        ));
        assert_eq!(
            cap_dev.query_xu(10, 5, UvcXuRequest::GetLen, &mut [0; 2]),
            Err(V4l2Error::Unsupported)
        );

        // 6. Start non-blocking `mmap` streaming. Wait > 25 ms before writing so `poll_and_dequeue`
        //    exercises both `Err(WouldBlock)` + `poll(2)` -> `Pending` and `Ok(buf)` -> `Ready`.
        let mut stream = cap_dev.start_stream(2).expect("start_stream");
        assert_eq!(stream.get_control(real_id), Ok(toggled));
        stream
            .set_control(real_id, current)
            .expect("stream set_control");
        assert_eq!(stream.get_control(real_id), Ok(current));
        let feed_frame = frame_bytes.clone();
        let producer = tokio::task::spawn_blocking(move || {
            std::thread::sleep(Duration::from_millis(60));
            writer.write_all(&feed_frame).expect("write frame 1");
            std::thread::sleep(Duration::from_millis(40));
            writer.write_all(&feed_frame).expect("write frame 2");
            writer
        });

        let first = stream.next_frame().await.expect("next_frame");
        assert_eq!(first.bytes.len(), frame_bytes.len());
        stream.drain_one().await.expect("drain_one");
        let writer = producer.await.expect("join producer");
        let mut timed_out = false;
        for _ in 0..3 {
            if let Ok(res) =
                tokio::time::timeout(Duration::from_millis(30), stream.drain_one()).await
            {
                res.expect("drain leftover frame");
            } else {
                timed_out = true;
                break;
            }
        }
        assert!(
            timed_out,
            "idle stream should time out and trigger WakeOnDrop"
        );
        stream.stop().expect("stop stream");
        drop(writer);
    })
    .await
    .expect("native V4L2 loopback suite deadline");
}

#[test]
fn hosted_native_v4l2_adapter_cannot_be_disabled() -> Result<(), Box<dyn std::error::Error>> {
    let result = Command::new(std::env::current_exe()?)
        .args(["--exact", "emulated_v4l2", "--nocapture"])
        .env("CI", "true")
        .env("TETHERCAM_V4L2", "0")
        .output()?;
    assert!(!result.status.success());
    assert!(
        String::from_utf8_lossy(&result.stderr)
            .contains("Linux CI must enable real V4L2 loopback backend execution")
    );
    Ok(())
}
