//! Thin Linux-only native V4L2 leaf over `linux-video-core` (`mmap` + `O_NONBLOCK` + safe `poll`).
//!
//! Every function here is a direct delegation to `linux-video-core` and `rustix` over the pure,
//! unit-tested mappings in `native_map`. Hosted Linux CI exercises this adapter through
//! `v4l2loopback` in `tests/v4l2_emulated.rs`.
//!
//! References:
//! - [Linux V4L2 Userspace API](https://docs.kernel.org/userspace-api/media/v4l/v4l2.html)
//! - [`linux-video-core` crate](https://docs.rs/linux-video-core/0.1.1)

use std::fs::File;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use linux_video_core::private::Internal;
use linux_video_core::{
    BufferFlag, BufferType, Capability, ContentType, Control, FmtDesc, FrmIvalEnum, FrmSizeEnum,
    In, Mmap, QueryExtCtrl, QueueData, UvcXuControlQuery,
};
use rustix::event::{EventfdFlags, PollFd, PollFlags, Timespec};
use rustix::fs::{Mode, OFlags};

use super::V4l2Error;
use super::bus::{
    FormatDesc, FourCc, FrameInterval, FrameSizeDesc, NegotiatedFormat, V4l2Buffer, V4l2Bus,
    V4l2Device, V4l2DeviceInfo, V4l2Stream,
};
use super::controls::V4l2ControlDesc;
use super::native_map::{self, IntoV4l2Error, PollOutcome};
use super::select::SelectFilter;
use super::sysfs::{read_sysfs_extension_units, read_sysfs_topology};
use super::xu::{UvcExtensionUnit, UvcXuRequest};

/// Maximum time to wait for a single dequeued frame before reporting `TimedOut`.
const FRAME_DEADLINE: Duration = Duration::from_secs(2);

/// Bounded `poll(2)` slice (25 ms) so `spawn_blocking` yields promptly to cancellation/shutdown
/// without ever blocking the Tokio async executor.
const POLL_SLICE: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 25_000_000,
};

/// System Linux V4L2 bus combining sysfs topology with `VIDIOC_QUERYCAP`.
#[derive(Debug, Clone)]
pub struct NativeV4l2Bus {
    sys_root: PathBuf,
    dev_root: PathBuf,
}

impl Default for NativeV4l2Bus {
    fn default() -> Self {
        Self::new()
    }
}

impl NativeV4l2Bus {
    /// Construct a bus scanning `/sys` and opening `/dev/videoN` nodes.
    #[must_use]
    pub fn new() -> Self {
        Self::with_roots(PathBuf::from("/sys"), PathBuf::from("/dev"))
    }

    /// Construct a bus with custom sysfs and device roots (used by tests).
    #[must_use]
    pub const fn with_roots(sys_root: PathBuf, dev_root: PathBuf) -> Self {
        Self { sys_root, dev_root }
    }
}

fn open_v4l2(path: &Path) -> Result<File, V4l2Error> {
    rustix::fs::open(
        path,
        OFlags::RDWR | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map(File::from)
    .map_err(IntoV4l2Error::into_v4l2)
}

impl V4l2Bus for NativeV4l2Bus {
    type Device = NativeV4l2Device;

    fn list_devices(&self) -> Result<Vec<V4l2DeviceInfo>, V4l2Error> {
        self.list_matching_devices(&SelectFilter::default())
            .map(|(devices, _)| devices)
    }

    fn list_matching_devices(
        &self, filter: &SelectFilter,
    ) -> Result<(Vec<V4l2DeviceInfo>, Option<V4l2Error>), V4l2Error> {
        read_sysfs_topology(&self.sys_root).and_then(|nodes| {
            let mut devices = Vec::with_capacity(nodes.len());
            let mut open_err = None;
            for node in nodes {
                let path = native_map::node_dev_path(&self.dev_root, node.video_number);
                if !native_map::sysfs_matches_filter(&node, &path, filter) {
                    continue;
                }
                match open_v4l2(&path) {
                    Ok(file) => {
                        if let Ok(caps) = Internal::<Capability>::query(file.as_raw_fd()) {
                            devices.push(native_map::device_info(
                                path,
                                caps.driver(),
                                caps.card(),
                                caps.bus(),
                                caps.device_capabilities().bits(),
                                &node,
                            ));
                        }
                    }
                    Err(err) => native_map::record_list_error(&mut open_err, err),
                }
            }
            native_map::finish_list_with_error(devices, open_err)
        })
    }

    fn open(&self, path: &Path) -> Result<Self::Device, V4l2Error> {
        open_v4l2(path).map(|file| NativeV4l2Device {
            file,
            size_image: 0,
        })
    }

    fn extension_units(&self, path: &Path) -> Result<Vec<UvcExtensionUnit>, V4l2Error> {
        Ok(read_sysfs_extension_units(&self.sys_root, path))
    }
}

/// An opened Linux V4L2 capture device backed by `linux-video-core`.
pub struct NativeV4l2Device {
    file: File,
    size_image: u32,
}

impl V4l2Device for NativeV4l2Device {
    type Stream = NativeV4l2Stream;

    fn query_formats(&self) -> Result<Vec<FormatDesc>, V4l2Error> {
        let fd = self.file.as_raw_fd();
        let mut formats = Vec::new();
        let mut fmt_idx = 0_u32;
        while let Some(desc) = Internal::<FmtDesc>::query(fd, fmt_idx, BufferType::VideoCapture)
            .map_err(IntoV4l2Error::into_v4l2)?
        {
            fmt_idx = fmt_idx.saturating_add(1);
            let pf = desc.pixel_format();
            let mut sizes = Vec::new();
            let mut size_idx = 0_u32;
            while let Some(sz) = Internal::<FrmSizeEnum>::query(fd, size_idx, pf)
                .ok()
                .flatten()
            {
                size_idx = size_idx.saturating_add(1);
                for (width, height) in native_map::parse_frame_size(&sz.to_string()) {
                    let mut intervals = Vec::new();
                    let mut iv_idx = 0_u32;
                    while let Some(iv) =
                        Internal::<FrmIvalEnum>::query(fd, iv_idx, pf, width, height)
                            .ok()
                            .flatten()
                    {
                        iv_idx = iv_idx.saturating_add(1);
                        intervals.extend(native_map::parse_frame_interval(&iv.to_string()));
                    }
                    sizes.push(FrameSizeDesc {
                        width,
                        height,
                        intervals,
                    });
                }
            }
            formats.push(FormatDesc {
                fourcc: native_map::from_core_fourcc(pf),
                description: native_map::sanitize_cap_text(desc.description()),
                sizes,
            });
        }
        Ok(formats)
    }

    fn query_pixel_formats(&self) -> Result<Vec<FourCc>, V4l2Error> {
        let fd = self.file.as_raw_fd();
        let mut fourccs = Vec::new();
        let mut fmt_idx = 0_u32;
        while let Some(desc) = Internal::<FmtDesc>::query(fd, fmt_idx, BufferType::VideoCapture)
            .map_err(IntoV4l2Error::into_v4l2)?
        {
            fmt_idx = fmt_idx.saturating_add(1);
            fourccs.push(native_map::from_core_fourcc(desc.pixel_format()));
        }
        Ok(fourccs)
    }

    fn set_format(
        &mut self, fourcc: FourCc, width: u32, height: u32,
    ) -> Result<NegotiatedFormat, V4l2Error> {
        let fd = self.file.as_raw_fd();
        native_map::build_capture_format(fourcc, width, height).and_then(|mut fmt| {
            Internal::from(&mut fmt)
                .set(fd)
                .map_err(IntoV4l2Error::into_v4l2)
                .and_then(|()| native_map::extract_negotiated_format(&fmt))
                .inspect(|format| self.size_image = format.size_image)
        })
    }

    fn set_frame_interval(&mut self, interval: FrameInterval) -> Result<FrameInterval, V4l2Error> {
        let fd = self.file.as_raw_fd();
        native_map::build_capture_parm(interval).and_then(|mut parm| {
            Internal::from(&mut parm)
                .set(fd)
                .map_err(IntoV4l2Error::into_v4l2)
                .map(|()| native_map::extract_applied_interval(&parm, interval))
        })
    }

    fn start_stream(self, buffer_count: u32) -> Result<Self::Stream, V4l2Error> {
        let count = buffer_count.max(1);
        rustix::event::eventfd(0, EventfdFlags::NONBLOCK | EventfdFlags::CLOEXEC)
            .map_err(IntoV4l2Error::into_v4l2)
            .and_then(|wake| {
                Internal::<QueueData<In, Mmap>>::new(
                    self.file.as_raw_fd(),
                    ContentType::Video,
                    count,
                )
                .map_err(IntoV4l2Error::into_v4l2)
                .map(|queue| NativeV4l2Stream {
                    inner: Arc::new(Mutex::new(Some(InnerStream {
                        file: self.file,
                        lengths: native_map::BufferLengths::new(queue.len()),
                        queue,
                        size_image: self.size_image,
                    }))),
                    wake: Arc::new(wake),
                    started: Instant::now(),
                })
            })
    }

    fn query_control(&self, id: u32) -> Result<Option<V4l2ControlDesc>, V4l2Error> {
        query_control_fd(self.file.as_raw_fd(), id)
    }

    fn get_control(&self, id: u32) -> Result<i32, V4l2Error> {
        get_control_fd(self.file.as_raw_fd(), id)
    }

    fn set_control(&mut self, id: u32, value: i32) -> Result<(), V4l2Error> {
        set_control_fd(self.file.as_raw_fd(), id, value)
    }

    fn query_xu(
        &mut self, unit: u8, selector: u8, request: UvcXuRequest, data: &mut [u8],
    ) -> Result<(), V4l2Error> {
        native_map::validate_xu_query(unit, selector, request, data).and_then(|raw_req| {
            Internal::<UvcXuControlQuery>::query(
                self.file.as_raw_fd(),
                unit,
                selector,
                raw_req,
                data,
            )
            .map_err(native_map::map_xu_io_err)
        })
    }
}

fn query_control_fd(fd: RawFd, id: u32) -> Result<Option<V4l2ControlDesc>, V4l2Error> {
    match Internal::<QueryExtCtrl>::query(fd, id) {
        Ok(ctrl) => Ok(native_map::map_query_ctrl_fields(
            ctrl.id(),
            ctrl.type_(),
            ctrl.min(),
            ctrl.max(),
            ctrl.step(),
            ctrl.default(),
            ctrl.flags(),
        )),
        Err(err) => native_map::map_query_ctrl_err(err),
    }
}

fn lookup_control_fd(fd: RawFd, id: u32) -> Result<V4l2ControlDesc, V4l2Error> {
    query_control_fd(fd, id).and_then(native_map::require_control_desc)
}

fn get_control_fd(fd: RawFd, id: u32) -> Result<i32, V4l2Error> {
    lookup_control_fd(fd, id)
        .and_then(|_| Internal::<Control>::get(fd, id).map_err(native_map::map_ctrl_io_err))
}

fn set_control_fd(fd: RawFd, id: u32, value: i32) -> Result<(), V4l2Error> {
    lookup_control_fd(fd, id).and_then(|desc| {
        native_map::require_writable_control(&desc).and_then(|()| {
            Internal::<Control>::set(fd, id, desc.clamp_value(value))
                .map(drop)
                .map_err(native_map::map_ctrl_io_err)
        })
    })
}

struct InnerStream {
    file: File,
    queue: Internal<QueueData<In, Mmap>>,
    lengths: native_map::BufferLengths,
    size_image: u32,
}

impl InnerStream {
    fn close(&mut self) -> Result<(), V4l2Error> {
        self.queue
            .del(self.file.as_raw_fd())
            .map_err(IntoV4l2Error::into_v4l2)
    }
}

fn signal_wake(wake: &OwnedFd) {
    let _ = rustix::io::write(wake, &1_u64.to_ne_bytes());
}

struct WakeOnDrop<'a>(Option<(&'a OwnedFd, &'a AtomicBool)>);

impl Drop for WakeOnDrop<'_> {
    fn drop(&mut self) {
        if let Some((fd, cancelled)) = self.0 {
            cancelled.store(true, Ordering::Release);
            signal_wake(fd);
        }
    }
}

/// Active non-blocking `mmap` V4L2 capture stream driven via bounded `poll(2)` on the blocking
/// pool.
pub struct NativeV4l2Stream {
    inner: Arc<Mutex<Option<InnerStream>>>,
    wake: Arc<OwnedFd>,
    started: Instant,
}

fn poll_and_dequeue(
    slot: &Mutex<Option<InnerStream>>, wake: &OwnedFd, cancelled: &AtomicBool, copy: bool,
    started: Instant,
) -> Result<PollOutcome, V4l2Error> {
    let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
    native_map::with_active_slot(guard.as_mut(), cancelled.load(Ordering::Acquire), |inner| {
        match inner.queue.next(inner.file.as_raw_fd()) {
            Ok(buf_ref) => {
                let view = buf_ref.lock();
                native_map::process_dequeued(
                    &mut inner.lengths,
                    native_map::DequeuedMeta {
                        index: view.index(),
                        is_error: view.flags().contains(BufferFlag::Error),
                        bytes_used: usize::try_from(view.bytes_used()).unwrap_or(usize::MAX),
                        driver_length: usize::try_from(view.length()).unwrap_or(usize::MAX),
                        mapped_capacity: view.capacity(),
                        size_image: inner.size_image as usize,
                        sequence: view.sequence(),
                        timestamp_us: native_map::elapsed_us(started.elapsed()),
                        copy,
                    },
                    view.as_ref(),
                )
            }
            Err(err) => native_map::check_would_block(err).and_then(|()| {
                let mut fds = [
                    PollFd::new(&inner.file, PollFlags::IN),
                    PollFd::new(wake, PollFlags::IN),
                ];
                let res = rustix::event::poll(&mut fds, Some(&POLL_SLICE));
                let [v4l_pfd, _wake_pfd] = fds;
                let mut scratch = [0_u8; 8];
                let _ = rustix::io::read(wake, &mut scratch);
                native_map::finish_poll(res, v4l_pfd.revents().bits())
            }),
        }
    })
}

fn dequeue_blocking(
    slot: &Mutex<Option<InnerStream>>, wake: &OwnedFd, cancelled: &AtomicBool, copy: bool,
    started: Instant, deadline: Instant,
) -> Result<Option<V4l2Buffer>, V4l2Error> {
    loop {
        let outcome = poll_and_dequeue(slot, wake, cancelled, copy, started);
        if let Some(done) = native_map::loop_step(
            outcome,
            Instant::now(),
            deadline,
            cancelled.load(Ordering::Acquire),
        ) {
            return done;
        }
    }
}

impl NativeV4l2Stream {
    async fn dequeue_frame(&mut self, copy: bool) -> Result<Option<V4l2Buffer>, V4l2Error> {
        let deadline = Instant::now() + FRAME_DEADLINE;
        let slot = Arc::clone(&self.inner);
        let wake = Arc::clone(&self.wake);
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_task = Arc::clone(&cancelled);
        let started = self.started;
        let mut guard = WakeOnDrop(Some((&self.wake, &cancelled)));
        let joined = crate::spawn_blocking_in_span(move || {
            dequeue_blocking(&slot, &wake, &cancelled_task, copy, started, deadline)
        })
        .await;
        guard.0 = None;
        super::finish_blocking(joined)
    }

    fn shutdown(&self) -> Result<(), V4l2Error> {
        signal_wake(&self.wake);
        let taken = self
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        taken.map_or(Ok(()), |mut inner| inner.close())
    }
}

impl Drop for NativeV4l2Stream {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

impl V4l2Stream for NativeV4l2Stream {
    async fn next_frame(&mut self) -> Result<V4l2Buffer, V4l2Error> {
        self.dequeue_frame(true)
            .await
            .and_then(native_map::expect_buffer)
    }

    async fn drain_one(&mut self) -> Result<(), V4l2Error> {
        self.dequeue_frame(false).await.map(drop)
    }

    fn get_control(&self, id: u32) -> Result<i32, V4l2Error> {
        signal_wake(&self.wake);
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        native_map::with_stream_slot(guard.as_mut(), |inner| {
            get_control_fd(inner.file.as_raw_fd(), id)
        })
    }

    fn set_control(&mut self, id: u32, value: i32) -> Result<(), V4l2Error> {
        signal_wake(&self.wake);
        let mut guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        native_map::with_stream_slot(guard.as_mut(), |inner| {
            set_control_fd(inner.file.as_raw_fd(), id, value)
        })
    }

    fn stop(self) -> Result<(), V4l2Error> {
        self.shutdown()
    }
}
