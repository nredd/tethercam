//! Multi-device V4L2 capture candidate filtering and stream-kind selection over [`V4l2Bus`].
//!
//! References:
//! - [Linux V4L2 `VIDIOC_QUERYCAP` and `VIDIOC_ENUM_FMT`](https://docs.kernel.org/userspace-api/media/v4l/vidioc-querycap.html)

use std::collections::HashSet;
use std::fmt;
use std::path::PathBuf;

use super::V4l2Error;
use super::bus::{FormatDesc, FourCc, StreamKind, V4l2Bus, V4l2Device, V4l2DeviceInfo};
use crate::secret::{Secret, is_unprintable};

/// Multi-device selection filter for choosing one V4L2 video capture node.
///
/// Every populated field must match (logical AND). Matching zero candidates fails with
/// [`V4l2Error::NoDevice`] and matching more than one candidate fails closed with
/// [`V4l2Error::Ambiguous`].
#[derive(Clone, Default)]
pub struct SelectFilter {
    /// Required USB vendor ID (`idVendor`).
    pub vendor_id: Option<u16>,
    /// Required USB product ID (`idProduct`).
    pub product_id: Option<u16>,
    /// Required exact USB serial number (compared in constant time; redacted in `Debug`).
    pub serial: Option<Secret>,
    /// Required exact USB topology port path (e.g. `"2-1"` or `"1-2.3"`).
    pub usb_port: Option<String>,
    /// Required exact device node path (e.g. `/dev/video0`).
    pub device_path: Option<PathBuf>,
    /// Required video stream kind (`Rgb` or `Ir`).
    pub stream: StreamKind,
}

impl SelectFilter {
    /// Validate that every populated selector field is non-empty and printable.
    ///
    /// # Errors
    ///
    /// Returns [`V4l2Error::InvalidSelector`] if any populated selector is empty or contains
    /// unprintable characters.
    pub fn validate(&self) -> Result<(), V4l2Error> {
        if let Some(serial) = &self.serial {
            let raw = serial.expose();
            if raw.is_empty() || raw.chars().any(is_unprintable) {
                return Err(V4l2Error::InvalidSelector(
                    "serial must be non-empty printable text",
                ));
            }
        }
        if let Some(port) = &self.usb_port
            && (port.is_empty() || port.chars().any(is_unprintable))
        {
            return Err(V4l2Error::InvalidSelector(
                "usb_port must be non-empty printable text",
            ));
        }
        if let Some(path) = &self.device_path
            && path.as_os_str().is_empty()
        {
            return Err(V4l2Error::InvalidSelector("device_path must not be empty"));
        }
        Ok(())
    }

    /// Whether `info` satisfies every configured metadata selector in this filter.
    #[must_use]
    pub fn matches_metadata(&self, info: &V4l2DeviceInfo) -> bool {
        self.vendor_id.is_none_or(|vid| info.vendor_id == Some(vid))
            && self
                .product_id
                .is_none_or(|pid| info.product_id == Some(pid))
            && self.serial.as_ref().is_none_or(|wanted| {
                info.serial
                    .as_ref()
                    .is_some_and(|actual| actual.constant_time_eq(wanted))
            })
            && self
                .usb_port
                .as_deref()
                .is_none_or(|wanted| info.usb_port.as_deref() == Some(wanted))
            && self
                .device_path
                .as_deref()
                .is_none_or(|wanted| info.path.as_path() == wanted)
    }
}

impl fmt::Debug for SelectFilter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SelectFilter")
            .field("vendor_id", &self.vendor_id)
            .field("product_id", &self.product_id)
            .field("serial", &self.serial)
            .field("usb_port", &self.usb_port)
            .field("device_path", &self.device_path)
            .field("stream", &self.stream)
            .finish()
    }
}

const fn match_stream_flags(has_color: bool, has_ir: bool, stream: StreamKind) -> bool {
    match stream {
        StreamKind::Rgb => has_color,
        StreamKind::Ir => has_ir && !has_color,
    }
}

/// Whether a node's advertised pixel format `FourCC` codes satisfy the requested [`StreamKind`].
///
/// - [`StreamKind::Rgb`]: node advertises at least one color format (`MJPG`, `YUYV`, or `NV12`).
/// - [`StreamKind::Ir`]: node advertises at least one monochrome IR format (`GREY` or `Y16 `) and
///   no color format.
#[must_use]
pub(crate) fn pixel_formats_match_stream(fourccs: &[FourCc], stream: StreamKind) -> bool {
    let has_color = fourccs.iter().copied().any(FourCc::is_color_format);
    let has_ir = fourccs.iter().copied().any(FourCc::is_ir_format);
    match_stream_flags(has_color, has_ir, stream)
}

/// Whether a node's advertised pixel formats satisfy the requested [`StreamKind`].
///
/// - [`StreamKind::Rgb`]: node advertises at least one color format (`MJPG`, `YUYV`, or `NV12`).
/// - [`StreamKind::Ir`]: node advertises at least one monochrome IR format (`GREY` or `Y16 `) and
///   no color format.
#[must_use]
pub fn formats_match_stream(formats: &[FormatDesc], stream: StreamKind) -> bool {
    let has_color = formats.iter().any(|f| f.fourcc.is_color_format());
    let has_ir = formats.iter().any(|f| f.fourcc.is_ir_format());
    match_stream_flags(has_color, has_ir, stream)
}

/// Physical device identity key used to count distinct physical cameras when reporting ambiguity.
fn physical_device_key(info: &V4l2DeviceInfo) -> String {
    if let Some(port) = &info.usb_port {
        return format!("usb:{port}");
    }
    if !info.bus_info.is_empty() {
        return format!("bus:{}", info.bus_info);
    }
    format!("path:{}", info.path.display())
}

/// The sole selected V4L2 capture node along with its probed formats.
#[derive(Debug, Clone)]
pub struct SelectedDevice {
    /// Sanitized device metadata for the selected capture node.
    pub info: V4l2DeviceInfo,
    /// Formats queried from the selected capture node.
    pub formats: Vec<FormatDesc>,
}

enum MatchState<T, D> {
    None,
    One(Box<(V4l2DeviceInfo, T, D)>),
    Many(Vec<V4l2DeviceInfo>),
}

fn select_core<B: V4l2Bus, T, F>(
    bus: &B, filter: &SelectFilter, probe: F,
) -> Result<(V4l2DeviceInfo, T, B::Device), V4l2Error>
where
    F: Fn(&B::Device) -> Result<Option<T>, V4l2Error>,
{
    filter.validate()?;
    let (devices, list_open_err) = bus.list_matching_devices(filter)?;

    let mut seen_paths = HashSet::new();
    let mut matched = MatchState::None;
    let mut first_probe_err: Option<V4l2Error> = None;

    for info in devices {
        if !info.is_video_capture() || !filter.matches_metadata(&info) {
            continue;
        }
        if !seen_paths.insert(info.path.clone()) {
            continue;
        }
        let (dev, payload) = match bus
            .open(&info.path)
            .and_then(|dev| probe(&dev).map(|probed| (dev, probed)))
        {
            Ok((dev, Some(payload))) => (dev, payload),
            Ok((_dev, None)) => continue,
            Err(err) => {
                if first_probe_err.is_none() {
                    first_probe_err = Some(err);
                }
                continue;
            }
        };
        matched = match matched {
            MatchState::None => MatchState::One(Box::new((info, payload, dev))),
            MatchState::One(sole) => MatchState::Many(Vec::from([sole.0, info])),
            MatchState::Many(mut infos) => {
                infos.push(info);
                MatchState::Many(infos)
            }
        };
    }

    match matched {
        MatchState::None => Err(first_probe_err
            .or(list_open_err)
            .unwrap_or(V4l2Error::NoDevice)),
        MatchState::One(sole) => Ok(*sole),
        MatchState::Many(infos) => {
            let distinct_physical: HashSet<String> =
                infos.iter().map(physical_device_key).collect();
            let count = if distinct_physical.len() > 1 {
                distinct_physical.len()
            } else {
                infos.len()
            };
            Err(V4l2Error::Ambiguous { count })
        }
    }
}

/// Select the sole V4L2 capture node matching `filter` and return both its probed formats and the
/// already-opened device handle so callers avoid reopening the same node.
pub(crate) fn select_device_and_open<B: V4l2Bus>(
    bus: &B, filter: &SelectFilter,
) -> Result<(SelectedDevice, B::Device), V4l2Error> {
    let (info, formats, dev) = select_core(bus, filter, |dev| {
        dev.query_formats()
            .map(|formats| formats_match_stream(&formats, filter.stream).then_some(formats))
    })?;
    Ok((SelectedDevice { info, formats }, dev))
}

/// Select the sole V4L2 capture node matching `filter` using lightweight pixel-format enumeration
/// (`query_pixel_formats`) and return both its metadata and the already-opened device handle.
pub(crate) fn select_info_and_open<B: V4l2Bus>(
    bus: &B, filter: &SelectFilter,
) -> Result<(V4l2DeviceInfo, B::Device), V4l2Error> {
    let (info, (), dev) = select_core(bus, filter, |dev| {
        dev.query_pixel_formats()
            .map(|fourccs| pixel_formats_match_stream(&fourccs, filter.stream).then_some(()))
    })?;
    Ok((info, dev))
}

/// Select the sole V4L2 capture node matching `filter`.
///
/// Non-capture nodes (such as `V4L2_CAP_META_CAPTURE`-only nodes) and devices excluded by
/// metadata selectors are never opened.
///
/// # Errors
///
/// - [`V4l2Error::InvalidSelector`] if `filter` is invalid
/// - [`V4l2Error::NoDevice`] if no capture node matches
/// - [`V4l2Error::Ambiguous`] if more than one capture node / physical device matches
/// - The first probe or listing open error (e.g. [`V4l2Error::PermissionDenied`] or
///   [`V4l2Error::Busy`]) when metadata-matching capture nodes could not be opened and zero
///   candidates matched
pub fn select_device<B: V4l2Bus>(
    bus: &B, filter: &SelectFilter,
) -> Result<SelectedDevice, V4l2Error> {
    select_device_and_open(bus, filter).map(|(selected, _)| selected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::v4l2::bus::{V4L2_CAP_META_CAPTURE, V4l2Stream};

    #[test]
    fn select_filter_validation_and_debug() {
        let empty = SelectFilter::default();
        assert_eq!(empty.validate(), Ok(()));

        let bad_serial = SelectFilter {
            serial: Some(Secret::new(String::new())),
            ..SelectFilter::default()
        };
        assert!(matches!(
            bad_serial.validate(),
            Err(V4l2Error::InvalidSelector(_))
        ));

        let bad_serial_ctrl = SelectFilter {
            serial: Some(Secret::new("ABC\n".into())),
            ..SelectFilter::default()
        };
        assert!(matches!(
            bad_serial_ctrl.validate(),
            Err(V4l2Error::InvalidSelector(_))
        ));

        let bad_port = SelectFilter {
            usb_port: Some(String::new()),
            ..SelectFilter::default()
        };
        assert!(matches!(
            bad_port.validate(),
            Err(V4l2Error::InvalidSelector(_))
        ));

        let bad_port_ctrl = SelectFilter {
            usb_port: Some("2-1\x1b".into()),
            ..SelectFilter::default()
        };
        assert!(matches!(
            bad_port_ctrl.validate(),
            Err(V4l2Error::InvalidSelector(_))
        ));

        let bad_path = SelectFilter {
            device_path: Some(PathBuf::new()),
            ..SelectFilter::default()
        };
        assert!(matches!(
            bad_path.validate(),
            Err(V4l2Error::InvalidSelector(_))
        ));

        let valid = SelectFilter {
            vendor_id: Some(0x046d),
            product_id: Some(0x085e),
            serial: Some(Secret::new("BRIO-SYNTH-SECRET".into())),
            usb_port: Some("2-1".into()),
            device_path: Some(PathBuf::from("/dev/video0")),
            stream: StreamKind::Rgb,
        };
        assert_eq!(valid.validate(), Ok(()));
        let dbg = format!("{valid:?}");
        assert!(dbg.contains("[REDACTED]"), "{dbg}");
        assert!(!dbg.contains("BRIO-SYNTH-SECRET"), "{dbg}");
    }

    #[test]
    fn formats_matching_and_physical_device_key() {
        let rgb_only = [FormatDesc {
            fourcc: FourCc::MJPG,
            description: "Motion-JPEG".into(),
            sizes: Vec::new(),
        }];
        let ir_only = [FormatDesc {
            fourcc: FourCc::GREY,
            description: "8-bit Greyscale".into(),
            sizes: Vec::new(),
        }];
        let mixed = [
            FormatDesc {
                fourcc: FourCc::MJPG,
                description: "Motion-JPEG".into(),
                sizes: Vec::new(),
            },
            FormatDesc {
                fourcc: FourCc::GREY,
                description: "8-bit Greyscale".into(),
                sizes: Vec::new(),
            },
        ];

        assert!(formats_match_stream(&rgb_only, StreamKind::Rgb));
        assert!(!formats_match_stream(&rgb_only, StreamKind::Ir));
        assert!(!formats_match_stream(&ir_only, StreamKind::Rgb));
        assert!(formats_match_stream(&ir_only, StreamKind::Ir));
        assert!(formats_match_stream(&mixed, StreamKind::Rgb));
        assert!(!formats_match_stream(&mixed, StreamKind::Ir));

        assert!(pixel_formats_match_stream(&[FourCc::MJPG], StreamKind::Rgb));
        assert!(!pixel_formats_match_stream(&[FourCc::MJPG], StreamKind::Ir));
        assert!(!pixel_formats_match_stream(
            &[FourCc::GREY],
            StreamKind::Rgb
        ));
        assert!(pixel_formats_match_stream(&[FourCc::GREY], StreamKind::Ir));
        assert!(pixel_formats_match_stream(
            &[FourCc::MJPG, FourCc::GREY],
            StreamKind::Rgb
        ));
        assert!(!pixel_formats_match_stream(
            &[FourCc::MJPG, FourCc::GREY],
            StreamKind::Ir
        ));

        let mut info = V4l2DeviceInfo {
            path: PathBuf::from("/dev/video0"),
            driver: "uvcvideo".into(),
            card: "Cam".into(),
            bus_info: "usb-0000:00:14.0-1".into(),
            device_caps: V4L2_CAP_META_CAPTURE,
            vendor_id: None,
            product_id: None,
            serial: None,
            usb_port: Some("2-1".into()),
            node_index: None,
        };
        assert_eq!(physical_device_key(&info), "usb:2-1");
        info.usb_port = None;
        assert_eq!(physical_device_key(&info), "bus:usb-0000:00:14.0-1");
        info.bus_info.clear();
        assert_eq!(physical_device_key(&info), "path:/dev/video0");
    }

    struct SiblingStream;
    impl V4l2Stream for SiblingStream {
        fn next_frame(
            &mut self,
        ) -> impl Future<Output = Result<crate::transport::v4l2::bus::V4l2Buffer, V4l2Error>> + Send
        {
            std::future::ready(Err(V4l2Error::Disconnected))
        }

        fn drain_one(&mut self) -> impl Future<Output = Result<(), V4l2Error>> + Send {
            std::future::ready(Err(V4l2Error::Disconnected))
        }

        fn stop(self) -> Result<(), V4l2Error> {
            Ok(())
        }
    }

    struct SiblingIrDevice;
    impl V4l2Device for SiblingIrDevice {
        type Stream = SiblingStream;

        fn query_formats(&self) -> Result<Vec<FormatDesc>, V4l2Error> {
            Ok(vec![FormatDesc {
                fourcc: FourCc::GREY,
                description: "8-bit Greyscale".into(),
                sizes: Vec::new(),
            }])
        }

        fn set_format(
            &mut self, _fourcc: FourCc, _width: u32, _height: u32,
        ) -> Result<crate::transport::v4l2::bus::NegotiatedFormat, V4l2Error> {
            Err(V4l2Error::Unsupported)
        }

        fn set_frame_interval(
            &mut self, _interval: crate::transport::v4l2::bus::FrameInterval,
        ) -> Result<crate::transport::v4l2::bus::FrameInterval, V4l2Error> {
            Err(V4l2Error::Unsupported)
        }

        fn start_stream(self, _buffer_count: u32) -> Result<Self::Stream, V4l2Error> {
            Ok(SiblingStream)
        }
    }

    struct SiblingBus {
        ir_node: V4l2DeviceInfo,
        open_err: V4l2Error,
    }

    impl V4l2Bus for SiblingBus {
        type Device = SiblingIrDevice;

        fn list_devices(&self) -> Result<Vec<V4l2DeviceInfo>, V4l2Error> {
            Ok(vec![self.ir_node.clone()])
        }

        fn list_matching_devices(
            &self, _filter: &SelectFilter,
        ) -> Result<(Vec<V4l2DeviceInfo>, Option<V4l2Error>), V4l2Error> {
            Ok((vec![self.ir_node.clone()], Some(self.open_err.clone())))
        }

        fn open(&self, _path: &std::path::Path) -> Result<Self::Device, V4l2Error> {
            Ok(SiblingIrDevice)
        }
    }

    #[tokio::test]
    async fn select_device_preserves_listing_open_error_only_when_no_candidate_matches() {
        use std::path::Path;

        use crate::transport::v4l2::bus::{
            FrameInterval, V4L2_CAP_STREAMING, V4L2_CAP_VIDEO_CAPTURE,
        };

        let ir_node = V4l2DeviceInfo {
            path: PathBuf::from("/dev/video2"),
            driver: "uvcvideo".into(),
            card: "Logitech BRIO".into(),
            bus_info: "usb-0000:00:14.0-2".into(),
            device_caps: V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING,
            vendor_id: Some(0x046d),
            product_id: Some(0x085e),
            serial: None,
            usb_port: Some("1-2".into()),
            node_index: Some(2),
        };
        for err in [V4l2Error::PermissionDenied, V4l2Error::Busy] {
            let bus = SiblingBus {
                ir_node: ir_node.clone(),
                open_err: err.clone(),
            };
            assert_eq!(
                select_device(&bus, &SelectFilter::default()).err(),
                Some(err)
            );
            let ir_filter = SelectFilter {
                stream: StreamKind::Ir,
                ..SelectFilter::default()
            };
            assert_eq!(
                select_device(&bus, &ir_filter)
                    .expect("IR sibling remains selectable")
                    .info
                    .path,
                PathBuf::from("/dev/video2")
            );
            assert_eq!(bus.list_devices().expect("list").len(), 1);
            let mut dev = bus.open(Path::new("/dev/video2")).expect("open");
            assert_eq!(
                dev.set_format(FourCc::GREY, 340, 340),
                Err(V4l2Error::Unsupported)
            );
            assert_eq!(
                dev.set_frame_interval(FrameInterval {
                    numerator: 1,
                    denominator: 30,
                }),
                Err(V4l2Error::Unsupported)
            );
            let mut stream = dev.start_stream(1).expect("start");
            assert_eq!(stream.next_frame().await, Err(V4l2Error::Disconnected));
            assert_eq!(stream.drain_one().await, Err(V4l2Error::Disconnected));
            assert_eq!(stream.stop(), Ok(()));
        }
    }

    struct ProbeDevice {
        fourcc: FourCc,
        open_handles: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        query_formats_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        query_pixel_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        formats_err: Option<V4l2Error>,
        pixel_err: Option<V4l2Error>,
    }

    impl Drop for ProbeDevice {
        fn drop(&mut self) {
            self.open_handles
                .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    impl V4l2Device for ProbeDevice {
        type Stream = SiblingStream;

        fn query_formats(&self) -> Result<Vec<FormatDesc>, V4l2Error> {
            self.query_formats_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(err) = &self.formats_err {
                return Err(err.clone());
            }
            Ok(vec![FormatDesc {
                fourcc: self.fourcc,
                description: "Probe".into(),
                sizes: Vec::new(),
            }])
        }

        fn query_pixel_formats(&self) -> Result<Vec<FourCc>, V4l2Error> {
            self.query_pixel_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if let Some(err) = &self.pixel_err {
                return Err(err.clone());
            }
            Ok(vec![self.fourcc])
        }

        fn set_format(
            &mut self, _fourcc: FourCc, _width: u32, _height: u32,
        ) -> Result<crate::transport::v4l2::bus::NegotiatedFormat, V4l2Error> {
            Err(V4l2Error::Unsupported)
        }

        fn set_frame_interval(
            &mut self, _interval: crate::transport::v4l2::bus::FrameInterval,
        ) -> Result<crate::transport::v4l2::bus::FrameInterval, V4l2Error> {
            Err(V4l2Error::Unsupported)
        }

        fn start_stream(self, _buffer_count: u32) -> Result<Self::Stream, V4l2Error> {
            Ok(SiblingStream)
        }
    }

    struct ProbeBus {
        nodes: Vec<(V4l2DeviceInfo, FourCc)>,
        open_handles: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        peak_open: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        query_formats_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        query_pixel_calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        list_err: Option<V4l2Error>,
        formats_err: Option<V4l2Error>,
        pixel_err: Option<V4l2Error>,
    }

    impl ProbeBus {
        fn new(nodes: Vec<(V4l2DeviceInfo, FourCc)>) -> Self {
            Self {
                nodes,
                open_handles: std::sync::Arc::default(),
                peak_open: std::sync::Arc::default(),
                query_formats_calls: std::sync::Arc::default(),
                query_pixel_calls: std::sync::Arc::default(),
                list_err: None,
                formats_err: None,
                pixel_err: None,
            }
        }
    }

    impl V4l2Bus for ProbeBus {
        type Device = ProbeDevice;

        fn list_devices(&self) -> Result<Vec<V4l2DeviceInfo>, V4l2Error> {
            if let Some(err) = &self.list_err {
                return Err(err.clone());
            }
            Ok(self.nodes.iter().map(|(info, _)| info.clone()).collect())
        }

        fn open(&self, path: &std::path::Path) -> Result<Self::Device, V4l2Error> {
            use std::sync::atomic::Ordering;

            let fourcc = self
                .nodes
                .iter()
                .find(|(info, _)| info.path == path)
                .map_or(FourCc::MJPG, |(_, fourcc)| *fourcc);
            let now = self.open_handles.fetch_add(1, Ordering::SeqCst) + 1;
            self.peak_open.fetch_max(now, Ordering::SeqCst);
            Ok(ProbeDevice {
                fourcc,
                open_handles: std::sync::Arc::clone(&self.open_handles),
                query_formats_calls: std::sync::Arc::clone(&self.query_formats_calls),
                query_pixel_calls: std::sync::Arc::clone(&self.query_pixel_calls),
                formats_err: self.formats_err.clone(),
                pixel_err: self.pixel_err.clone(),
            })
        }
    }

    fn probe_node(path: &str, port: &str, caps: u32) -> V4l2DeviceInfo {
        V4l2DeviceInfo {
            path: PathBuf::from(path),
            driver: "uvcvideo".into(),
            card: "ProbeCam".into(),
            bus_info: format!("usb-{port}"),
            device_caps: caps,
            vendor_id: Some(0x046d),
            product_id: Some(0x085e),
            serial: None,
            usb_port: Some(port.into()),
            node_index: None,
        }
    }

    #[test]
    fn select_and_open_reuses_matched_handle_and_respects_probe_kind() {
        use std::sync::atomic::Ordering;

        use crate::transport::v4l2::bus::{
            FrameInterval, V4L2_CAP_STREAMING, V4L2_CAP_VIDEO_CAPTURE,
        };

        let cap = V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING;
        let rgb = probe_node("/dev/video0", "1-1", cap);
        let meta = probe_node(
            "/dev/video1",
            "1-1",
            V4L2_CAP_META_CAPTURE | V4L2_CAP_STREAMING,
        );
        let ir = probe_node("/dev/video2", "1-1", cap);
        let bus = ProbeBus::new(vec![
            (rgb.clone(), FourCc::MJPG),
            (rgb, FourCc::MJPG),
            (meta, FourCc::MJPG),
            (ir, FourCc::GREY),
        ]);

        let (selected, mut dev) =
            select_device_and_open(&bus, &SelectFilter::default()).expect("select_device_and_open");
        assert_eq!(selected.info.path, PathBuf::from("/dev/video0"));
        assert_eq!(bus.open_handles.load(Ordering::SeqCst), 1);
        assert_eq!(bus.query_formats_calls.load(Ordering::SeqCst), 2);
        assert_eq!(bus.query_pixel_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            dev.set_format(FourCc::MJPG, 640, 480),
            Err(V4l2Error::Unsupported)
        );
        assert_eq!(
            dev.set_frame_interval(FrameInterval {
                numerator: 1,
                denominator: 30,
            }),
            Err(V4l2Error::Unsupported)
        );
        let _stream = dev.start_stream(1).expect("start");
        assert_eq!(bus.open_handles.load(Ordering::SeqCst), 0);

        let (info, dev) =
            select_info_and_open(&bus, &SelectFilter::default()).expect("select_info_and_open");
        assert_eq!(info.path, PathBuf::from("/dev/video0"));
        assert_eq!(bus.open_handles.load(Ordering::SeqCst), 1);
        assert_eq!(bus.query_formats_calls.load(Ordering::SeqCst), 2);
        assert_eq!(bus.query_pixel_calls.load(Ordering::SeqCst), 2);
        drop(dev);
        assert_eq!(bus.open_handles.load(Ordering::SeqCst), 0);

        let ir_filter = SelectFilter {
            stream: StreamKind::Ir,
            ..SelectFilter::default()
        };
        let (ir_info, ir_dev) = select_info_and_open(&bus, &ir_filter).expect("select IR info");
        assert_eq!(ir_info.path, PathBuf::from("/dev/video2"));
        drop(ir_dev);
        assert_eq!(bus.open_handles.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn select_and_open_drops_handles_on_ambiguity_and_probe_errors() {
        use std::sync::atomic::Ordering;

        use crate::transport::v4l2::bus::{V4L2_CAP_STREAMING, V4L2_CAP_VIDEO_CAPTURE};

        let cap = V4L2_CAP_VIDEO_CAPTURE | V4L2_CAP_STREAMING;
        let ir_filter = SelectFilter {
            stream: StreamKind::Ir,
            ..SelectFilter::default()
        };

        // Three distinct matching nodes: first retained handle drops as soon as second matches,
        // so peak open descriptors stays bounded at 2 and returns to 0 on Ambiguous.
        let ambig_bus = ProbeBus::new(vec![
            (probe_node("/dev/video0", "1-1", cap), FourCc::MJPG),
            (probe_node("/dev/video4", "1-2", cap), FourCc::MJPG),
            (probe_node("/dev/video8", "1-3", cap), FourCc::MJPG),
        ]);
        assert_eq!(
            select_device_and_open(&ambig_bus, &SelectFilter::default()).err(),
            Some(V4l2Error::Ambiguous { count: 3 })
        );
        assert_eq!(
            select_info_and_open(&ambig_bus, &SelectFilter::default()).err(),
            Some(V4l2Error::Ambiguous { count: 3 })
        );
        assert_eq!(ambig_bus.open_handles.load(Ordering::SeqCst), 0);
        assert_eq!(ambig_bus.peak_open.load(Ordering::SeqCst), 2);

        let invalid = SelectFilter {
            usb_port: Some(String::new()),
            ..SelectFilter::default()
        };
        assert_eq!(
            select_info_and_open(&ambig_bus, &invalid).err(),
            Some(V4l2Error::InvalidSelector(
                "usb_port must be non-empty printable text",
            ))
        );

        // Same physical device ambiguity also drops handles cleanly.
        let same_phys = ProbeBus::new(vec![
            (probe_node("/dev/video0", "1-1", cap), FourCc::MJPG),
            (probe_node("/dev/video4", "1-1", cap), FourCc::MJPG),
        ]);
        assert_eq!(
            select_info_and_open(&same_phys, &SelectFilter::default()).err(),
            Some(V4l2Error::Ambiguous { count: 2 })
        );
        assert_eq!(same_phys.open_handles.load(Ordering::SeqCst), 0);

        // Zero matching candidates returns NoDevice; probe errors surface and drop handles.
        assert_eq!(
            select_info_and_open(&same_phys, &ir_filter).err(),
            Some(V4l2Error::NoDevice)
        );
        let mut err_bus = ProbeBus::new(vec![
            (probe_node("/dev/video0", "1-1", cap), FourCc::MJPG),
            (probe_node("/dev/video2", "1-1", cap), FourCc::GREY),
        ]);
        err_bus.formats_err = Some(V4l2Error::Disconnected);
        err_bus.pixel_err = Some(V4l2Error::Busy);
        assert_eq!(
            select_device_and_open(&err_bus, &SelectFilter::default()).err(),
            Some(V4l2Error::Disconnected)
        );
        assert_eq!(
            select_info_and_open(&err_bus, &SelectFilter::default()).err(),
            Some(V4l2Error::Busy)
        );
        err_bus.list_err = Some(V4l2Error::PermissionDenied);
        assert_eq!(
            select_info_and_open(&err_bus, &SelectFilter::default()).err(),
            Some(V4l2Error::PermissionDenied)
        );
        assert_eq!(err_bus.open_handles.load(Ordering::SeqCst), 0);
    }
}
