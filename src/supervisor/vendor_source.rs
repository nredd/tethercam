//! Multi-vendor USB PTP [`CameraSource`] and [`CameraSession`] over [`usb::Bus`](crate::transport::usb::Bus).
//!
//! Dispatches all four USB PTP vendors (`Sony`, `Canon`, `Nikon`, `Fujifilm`) through the
//! direct four-variant [`UsbPtpSession`] enum so Sony delegates directly to [`SonySession`]
//! (preserving full SDIO imaging controls and shutter still capture) while Canon EOS, Nikon, and
//! Fujifilm hold owned [`CanonCamera`], [`NikonCamera`], and [`FujifilmCamera`] instances whose
//! teardown and `CloseSession` complete on every exit path.
//!
//! References:
//! - `docs/architecture.md`, CLI and supervisor contract
//! - `docs/camera-support.md`, per-vendor PTP support matrix
//! - `docs/usb.md`, USB setup and classification

use std::future::Future;
use std::time::{Duration, Instant};

use super::actor::{OpenError, jpeg_payload_from_bytes};
use super::sony_source::{SonySession, close_sony_ptp, open_sony_ptp};
use super::source::{
    CameraError, CameraSession, CameraSource, ControlCapabilities, ProbeSummary, SessionBody,
    SourceCapabilities, StillObject, map_capture_refused, map_session_error,
};
use crate::canon::{self, CanonCamera, CanonConfig, CanonError};
use crate::fujifilm::{self, FujifilmCamera, FujifilmConfig, FujifilmError};
use crate::media::FramePayload;
use crate::nikon::{self, NikonCamera, NikonConfig, NikonError};
use crate::onvif::imaging::{ImagingError, ImagingOptions, ImagingSettings, ImagingStatus};
use crate::ptp::codes::FORMAT_EXIF_JPEG;
use crate::ptp::session::{PtpSession, Session, SessionConfig};
use crate::sony::{Battery, Capabilities, PowerSource, SonyConfig};
use crate::transport::usb::bus::open_selected_with_vendor;
use crate::transport::usb::camera::SelectVendorError;
use crate::transport::usb::{Bus, RawDevice, UsbError, UsbFilter, UsbTransport, UsbVendor};

/// Map a [`UsbError`] to a sanitized [`OpenError`] without retaining OS strings or serials.
#[must_use]
pub(crate) const fn sanitize_usb_error(error: &UsbError) -> OpenError {
    match error {
        UsbError::PermissionDenied => OpenError::Permission,
        UsbError::WrongMode(_) => OpenError::Mode,
        UsbError::Busy => OpenError::Busy,
        UsbError::NoCamera | UsbError::Disconnected => OpenError::Disconnected,
        UsbError::Ambiguous => OpenError::Ambiguous,
        UsbError::Descriptor(_) | UsbError::Other(_) => OpenError::Discovery,
    }
}

/// Multi-vendor USB PTP factory supplying an unopened handle, its [`UsbVendor`], whether the
/// opened USB handle verified its vendor ID, and a [`PtpSession`] wrapper.
pub(crate) trait VendorFactory: Send {
    /// Acquired device or transport handle before a session is opened.
    type Camera: Send;
    /// Unopened PTP session constructed over [`Self::Camera`].
    type Session: PtpSession;

    /// Find, select, and open the USB camera interface, or return `Ok(None)` when absent.
    fn connect(
        &mut self,
    ) -> impl Future<Output = Result<Option<UsbPtpCamera<Self::Camera>>, OpenError>> + Send;

    /// Wrap `camera` in an unopened [`PtpSession`] with `cfg` and `clock`.
    fn session(
        &self, camera: Self::Camera, cfg: SessionConfig, clock: fn() -> Instant,
    ) -> Self::Session;

    /// Recover the acquired camera handle after the PTP session finishes closing.
    fn recover(&self, session: Self::Session) -> Self::Camera;

    /// Dispose of a closed or disconnected camera handle.
    fn release(&mut self, camera: Self::Camera);

    /// Wait before the next connection attempt.
    fn pause(&self, delay: Duration) -> impl Future<Output = ()> + Send;

    /// Optional backoff override after a handshake refusal.
    fn refusal_delay(&self) -> Option<Duration> {
        None
    }
}

/// Native multi-vendor USB factory over any [`usb::Bus`](crate::transport::usb::Bus).
pub(crate) struct UsbBusFactory<B> {
    bus: B,
    filter: UsbFilter,
}

impl<B> UsbBusFactory<B> {
    /// Retain `bus` and selection `filter` without enumerating or opening a device.
    #[must_use]
    pub(crate) const fn new(bus: B, filter: UsbFilter) -> Self {
        Self { bus, filter }
    }
}

impl<B: Bus + Send> VendorFactory for UsbBusFactory<B> {
    type Camera = UsbTransport<<B::Device as RawDevice>::Port>;
    type Session = Session<Self::Camera>;

    async fn connect(&mut self) -> Result<Option<UsbPtpCamera<Self::Camera>>, OpenError> {
        match open_selected_with_vendor(&self.bus, &self.filter).await {
            Ok(opened) => Ok(Some(UsbPtpCamera {
                vendor: opened.vendor,
                vid_verified: opened.vid_verified,
                camera: opened.transport,
            })),
            Err(SelectVendorError::Usb(UsbError::NoCamera)) => Ok(None),
            Err(SelectVendorError::Ambiguous { candidates }) => {
                tracing::warn!(event = "usb_ambiguous_cameras", candidates);
                Err(OpenError::Ambiguous)
            }
            Err(SelectVendorError::Usb(error)) => Err(sanitize_usb_error(&error)),
        }
    }

    fn session(
        &self, camera: Self::Camera, mut cfg: SessionConfig, clock: fn() -> Instant,
    ) -> Self::Session {
        cfg.max_packet_size = camera.bulk_max_packet_size();
        Session::new(camera, cfg).with_clock(clock)
    }

    fn recover(&self, session: Self::Session) -> Self::Camera {
        session.into_transport()
    }

    fn release(&mut self, camera: Self::Camera) {
        drop(camera);
    }

    fn pause(&self, delay: Duration) -> impl Future<Output = ()> + Send {
        tokio::time::sleep(delay)
    }
}

/// Acquired multi-vendor USB camera handle paired with its classified [`UsbVendor`].
pub(crate) struct UsbPtpCamera<C> {
    vendor: UsbVendor,
    vid_verified: bool,
    camera: C,
}

#[cfg(test)]
impl<C> UsbPtpCamera<C> {
    /// Classified USB vendor of this camera handle.
    #[must_use]
    pub(crate) const fn vendor(&self) -> UsbVendor {
        self.vendor
    }

    /// Whether the opened USB handle independently confirmed the vendor ID.
    #[must_use]
    pub(crate) const fn vid_verified(&self) -> bool {
        self.vid_verified
    }

    /// Consume the wrapper and return the underlying camera handle.
    #[must_use]
    pub(crate) fn into_inner(self) -> C {
        self.camera
    }
}

/// Multi-vendor USB PTP [`CameraSource`] supporting Sony, Canon EOS, Nikon, and Fujifilm.
pub(crate) struct UsbPtpSource<F: VendorFactory> {
    factory: F,
    sony: SonyConfig,
    canon: CanonConfig,
    nikon: NikonConfig,
    fujifilm: FujifilmConfig,
    session: SessionConfig,
}

impl<B: Bus + Send> UsbPtpSource<UsbBusFactory<B>> {
    /// Construct a multi-vendor USB [`CameraSource`] over `bus` and `filter`.
    #[must_use]
    pub(crate) fn new(bus: B, filter: UsbFilter) -> Self {
        Self::with_factory(UsbBusFactory::new(bus, filter))
    }
}

impl<F: VendorFactory> UsbPtpSource<F> {
    /// Wrap `factory` with default per-vendor and PTP session configurations.
    #[must_use]
    pub(crate) fn with_factory(factory: F) -> Self {
        Self::with_configs(
            factory,
            SonyConfig::default(),
            CanonConfig::default(),
            NikonConfig::default(),
            FujifilmConfig::default(),
            SessionConfig::default(),
        )
    }

    /// Wrap `factory` with explicit per-vendor and PTP session configurations.
    #[must_use]
    pub(crate) const fn with_configs(
        factory: F, sony: SonyConfig, canon: CanonConfig, nikon: NikonConfig,
        fujifilm: FujifilmConfig, session: SessionConfig,
    ) -> Self {
        Self {
            factory,
            sony,
            canon,
            nikon,
            fujifilm,
            session,
        }
    }

    /// Consume the source and return the underlying [`VendorFactory`].
    #[cfg(test)]
    #[must_use]
    pub(crate) fn into_factory(self) -> F {
        self.factory
    }
}

/// Active multi-vendor USB PTP [`CameraSession`] executing inside [`UsbPtpSource::run_session`].
pub(crate) enum UsbPtpSession<S: PtpSession> {
    Sony(SonySession<S>),
    Canon(CanonCamera<S>),
    Nikon {
        cam: NikonCamera<S>,
        capture_timeout: Duration,
    },
    Fujifilm(FujifilmCamera<S>),
}

impl<S: PtpSession> UsbPtpSession<S> {
    fn static_summary(&self, protocol_label: &'static str) -> ProbeSummary {
        ProbeSummary {
            protocol_label,
            capabilities: self.capabilities(),
            battery: self.telemetry(),
            negotiated_format: None,
        }
    }

    async fn close(self) -> (S, Result<(), CameraError>) {
        match self {
            Self::Sony(sony) => close_sony_ptp(sony.into_ptp_session()).await,
            Self::Canon(cam) => {
                let (ptp, res) = cam.close_owned().await;
                (ptp, res.map_err(|err| map_canon_error(&err, false)))
            }
            Self::Nikon {
                cam,
                capture_timeout,
            } => {
                let (ptp, res) = cam.close_owned().await;
                (
                    ptp,
                    res.map_err(|err| map_nikon_error(&err, capture_timeout)),
                )
            }
            Self::Fujifilm(cam) => {
                let (ptp, res) = cam.close_owned().await;
                (ptp, res.map_err(|err| map_fujifilm_error(&err)))
            }
        }
    }
}

impl<S: PtpSession> CameraSession for UsbPtpSession<S> {
    fn capabilities(&self) -> SourceCapabilities {
        match self {
            Self::Sony(sony) => sony.capabilities(),
            Self::Canon(cam) => SourceCapabilities {
                live_view: true,
                still_capture: cam.supports_capture(),
                telemetry: cam
                    .device_info()
                    .device_properties_supported
                    .contains(&canon::prop::BATTERY_LEVEL)
                    || cam.battery_level().is_some(),
            },
            Self::Nikon { cam, .. } => SourceCapabilities {
                live_view: true,
                still_capture: cam.supports_capture(),
                telemetry: cam
                    .device_info()
                    .device_properties_supported
                    .contains(&nikon::prop::BATTERY_LEVEL)
                    || cam.battery_level().is_some(),
            },
            Self::Fujifilm(cam) => SourceCapabilities {
                live_view: true,
                still_capture: cam.supports_capture(),
                telemetry: cam
                    .device_info()
                    .device_properties_supported
                    .contains(&fujifilm::prop::BATTERY_LEVEL)
                    || cam.battery_level().is_some(),
            },
        }
    }

    fn telemetry(&self) -> Option<Battery> {
        match self {
            Self::Sony(sony) => sony.telemetry(),
            Self::Canon(cam) => canon_battery(cam.battery_level()),
            Self::Nikon { cam, .. } => nikon_battery(cam.battery_level()),
            Self::Fujifilm(cam) => fujifilm_battery(cam.battery_level()),
        }
    }

    async fn wait_ready(&mut self) -> Result<(), CameraError> {
        match self {
            Self::Sony(sony) => sony.wait_ready().await,
            Self::Canon(_) | Self::Nikon { .. } | Self::Fujifilm(_) => Ok(()),
        }
    }

    async fn next_frame(&mut self) -> Result<FramePayload, CameraError> {
        match self {
            Self::Sony(sony) => sony.next_frame().await,
            Self::Canon(cam) => cam
                .next_live_view_arc()
                .await
                .map(jpeg_payload_from_bytes)
                .map_err(|err| map_canon_error(&err, false)),
            Self::Nikon {
                cam,
                capture_timeout,
            } => cam
                .next_live_view_arc()
                .await
                .map(jpeg_payload_from_bytes)
                .map_err(|err| map_nikon_error(&err, *capture_timeout)),
            Self::Fujifilm(cam) => cam
                .next_live_view_arc()
                .await
                .map(jpeg_payload_from_bytes)
                .map_err(|err| map_fujifilm_error(&err)),
        }
    }

    async fn capture_still(&mut self) -> Result<StillObject, CameraError> {
        match self {
            Self::Sony(sony) => sony.capture_still().await,
            Self::Canon(cam) => cam
                .capture_still()
                .await
                .map(|still| StillObject {
                    object_format: still.object_format,
                    data: still.data,
                })
                .map_err(|err| map_canon_error(&err, true)),
            Self::Nikon {
                cam,
                capture_timeout,
            } => cam
                .capture_still_with_format()
                .await
                .map(|(still, object_format)| StillObject {
                    object_format: object_format.unwrap_or_else(|| {
                        if still.data.starts_with(&[0xff, 0xd8]) {
                            FORMAT_EXIF_JPEG
                        } else {
                            0
                        }
                    }),
                    data: still.data,
                })
                .map_err(|err| map_nikon_error(&err, *capture_timeout)),
            Self::Fujifilm(cam) => cam
                .capture_still()
                .await
                .map(|still| StillObject {
                    object_format: still.info.object_format,
                    data: still.data,
                })
                .map_err(|err| map_fujifilm_error(&err)),
        }
    }

    async fn poll_events(&mut self) -> Result<bool, CameraError> {
        match self {
            Self::Sony(sony) => sony.poll_events().await,
            Self::Canon(cam) => cam
                .drain_telemetry_events()
                .await
                .map(|batch| canon_has_reprobe_property_change(&batch.events))
                .map_err(|err| map_canon_error(&err, false)),
            Self::Nikon {
                cam,
                capture_timeout,
            } => cam
                .poll_telemetry()
                .await
                .map(|batch| nikon_has_reprobe_property_change(&batch.events))
                .map_err(|err| map_nikon_error(&err, *capture_timeout)),
            Self::Fujifilm(cam) => cam
                .pump_events()
                .await
                .map(|events| fujifilm_has_reprobe_property_change(&events))
                .map_err(|err| map_fujifilm_error(&err)),
        }
    }

    fn probe_summary(&self) -> ProbeSummary {
        match self {
            Self::Sony(sony) => sony.probe_summary(),
            Self::Canon(_) => self.static_summary("Canon EOS"),
            Self::Nikon { .. } => self.static_summary("Nikon PTP"),
            Self::Fujifilm(_) => self.static_summary("Fujifilm PTP"),
        }
    }

    fn sony_capabilities(&self) -> Option<Capabilities> {
        match self {
            Self::Sony(sony) => sony.sony_capabilities(),
            Self::Canon(_) | Self::Nikon { .. } | Self::Fujifilm(_) => None,
        }
    }

    fn control_capabilities(&self) -> ControlCapabilities {
        match self {
            Self::Sony(sony) => sony.control_capabilities(),
            Self::Canon(_) | Self::Nikon { .. } | Self::Fujifilm(_) => {
                ControlCapabilities::default()
            }
        }
    }

    async fn imaging_options(
        &mut self,
    ) -> Result<Result<ImagingOptions, ImagingError>, CameraError> {
        match self {
            Self::Sony(sony) => sony.imaging_options().await,
            Self::Canon(_) | Self::Nikon { .. } | Self::Fujifilm(_) => {
                Ok(Err(ImagingError::UnsupportedSetting {
                    field: "ImagingOptions",
                }))
            }
        }
    }

    async fn imaging_settings(
        &mut self,
    ) -> Result<Result<ImagingSettings, ImagingError>, CameraError> {
        match self {
            Self::Sony(sony) => sony.imaging_settings().await,
            Self::Canon(_) | Self::Nikon { .. } | Self::Fujifilm(_) => {
                Ok(Err(ImagingError::UnsupportedSetting {
                    field: "ImagingSettings",
                }))
            }
        }
    }

    async fn set_imaging_settings(
        &mut self, settings: &ImagingSettings, force_persistence: bool,
    ) -> Result<Result<(), ImagingError>, CameraError> {
        match self {
            Self::Sony(sony) => sony.set_imaging_settings(settings, force_persistence).await,
            Self::Canon(_) | Self::Nikon { .. } | Self::Fujifilm(_) => {
                Ok(Err(ImagingError::UnsupportedSetting {
                    field: "ImagingSettings",
                }))
            }
        }
    }

    async fn imaging_status(&mut self) -> Result<Result<ImagingStatus, ImagingError>, CameraError> {
        match self {
            Self::Sony(sony) => sony.imaging_status().await,
            Self::Canon(_) | Self::Nikon { .. } | Self::Fujifilm(_) => {
                Ok(Err(ImagingError::UnsupportedSetting { field: "Status" }))
            }
        }
    }
}

impl<F: VendorFactory> CameraSource for UsbPtpSource<F> {
    type Camera = UsbPtpCamera<F::Camera>;
    type Session = UsbPtpSession<F::Session>;

    async fn connect(&mut self) -> Result<Option<Self::Camera>, OpenError> {
        self.factory.connect().await
    }

    async fn run_session<R: Send, B: SessionBody<Self::Session, R>>(
        &mut self, camera: Self::Camera, clock: fn() -> Instant, body: B,
    ) -> (Self::Camera, Result<R, CameraError>) {
        let vendor = camera.vendor;
        let vid_verified = camera.vid_verified;
        let ptp = self
            .factory
            .session(camera.camera, self.session.clone(), clock);
        let opened = match vendor {
            UsbVendor::Sony => open_sony_ptp(ptp, self.sony.clone())
                .await
                .map(UsbPtpSession::Sony),
            UsbVendor::Canon => {
                let mut canon = self.canon.clone();
                canon.allow_mtp_alias = vid_verified;
                CanonCamera::connect_owned(ptp, canon)
                    .await
                    .map(UsbPtpSession::Canon)
                    .map_err(|(ptp, err)| (ptp, map_canon_error(&err, false)))
            }
            UsbVendor::Nikon => {
                let mut nikon = self.nikon.clone();
                nikon.allow_mtp_alias = vid_verified;
                let capture_timeout = nikon.capture_timeout;
                NikonCamera::connect_owned(ptp, nikon)
                    .await
                    .map(|cam| UsbPtpSession::Nikon {
                        cam,
                        capture_timeout,
                    })
                    .map_err(|(ptp, err)| (ptp, map_nikon_error(&err, capture_timeout)))
            }
            UsbVendor::Fujifilm => {
                let mut fujifilm = self.fujifilm.clone();
                fujifilm.allow_mtp_alias = vid_verified;
                FujifilmCamera::connect_owned(ptp, fujifilm)
                    .await
                    .map(UsbPtpSession::Fujifilm)
                    .map_err(|(ptp, err)| (ptp, map_fujifilm_error(&err)))
            }
        };
        let (ptp, outcome) = match opened {
            Ok(mut session) => {
                let result = body.run(&mut session).await;
                let (ptp, closed) = session.close().await;
                let outcome = match result {
                    Ok(value) => closed.map(|()| value),
                    Err(err) => Err(err),
                };
                (ptp, outcome)
            }
            Err((ptp, err)) => (ptp, Err(err)),
        };
        (
            UsbPtpCamera {
                vendor,
                vid_verified,
                camera: self.factory.recover(ptp),
            },
            outcome,
        )
    }

    fn release(&mut self, camera: Self::Camera) -> impl Future<Output = ()> + Send {
        self.factory.release(camera.camera);
        std::future::ready(())
    }

    fn pause(&self, delay: Duration) -> impl Future<Output = ()> + Send {
        self.factory.pause(delay)
    }

    fn refusal_delay(&self) -> Option<Duration> {
        self.factory.refusal_delay()
    }
}

fn canon_has_reprobe_property_change(events: &[canon::CanonEvent]) -> bool {
    events.iter().any(|event| {
        matches!(
            event,
            canon::CanonEvent::PropertyChanged { code, .. } if *code != canon::prop::BATTERY_LEVEL
        )
    })
}

fn nikon_has_reprobe_property_change(events: &[nikon::NikonEvent]) -> bool {
    events.iter().any(|event| {
        matches!(
            event,
            nikon::NikonEvent::PropertyChanged { code } if *code != nikon::prop::BATTERY_LEVEL
        )
    })
}

fn fujifilm_has_reprobe_property_change(events: &[fujifilm::FujifilmEvent]) -> bool {
    events.iter().any(|event| {
        matches!(
            event,
            fujifilm::FujifilmEvent::DevicePropChanged { code }
                if *code != fujifilm::prop::BATTERY_LEVEL
        )
    })
}

fn canon_battery(raw: Option<u16>) -> Option<Battery> {
    let percent = match raw? {
        canon::battery::LOW => 10,
        canon::battery::QUARTER => 25,
        canon::battery::HALF => 50,
        canon::battery::THREE_QUARTERS => 75,
        canon::battery::FULL => 100,
        _ => return None,
    };
    Some(Battery {
        percent: Some(percent),
        indicator: None,
        source: PowerSource::Battery,
    })
}

fn nikon_battery(raw: Option<u8>) -> Option<Battery> {
    raw.map(|pct| Battery {
        percent: Some(pct.min(100)),
        indicator: None,
        source: PowerSource::Battery,
    })
}

fn fujifilm_battery(raw: Option<u32>) -> Option<Battery> {
    raw.and_then(|value| u8::try_from(value).ok())
        .map(|pct| Battery {
            percent: Some(pct.min(100)),
            indicator: None,
            source: PowerSource::Battery,
        })
}

fn map_canon_error(err: &CanonError, for_still: bool) -> CameraError {
    match err {
        CanonError::Session(session) => map_session_error(session),
        CanonError::Unsupported if for_still => CameraError::StillUnsupported,
        CanonError::CaptureRefused { operation, code } => map_capture_refused(operation, *code),
        CanonError::CaptureTimeout { timeout } => CameraError::StillTimeout { waited: *timeout },
        CanonError::InvalidStill { reason } => CameraError::StillInvalid(reason),
        CanonError::LiveViewNotReady => CameraError::Timeout,
        CanonError::Codec(_)
        | CanonError::Unsupported
        | CanonError::IdentityUnverified
        | CanonError::EventDrainMalformed(_)
        | CanonError::EventDrainExhausted { .. }
        | CanonError::InvalidFrame(_) => CameraError::Protocol("Canon EOS protocol error"),
    }
}

fn map_nikon_error(err: &NikonError, capture_timeout: Duration) -> CameraError {
    match err {
        NikonError::Session(session) => map_session_error(session),
        NikonError::CaptureUnsupported => CameraError::StillUnsupported,
        NikonError::CaptureRefused { operation, code } => map_capture_refused(operation, *code),
        NikonError::CaptureTimeout => CameraError::StillTimeout {
            waited: capture_timeout,
        },
        NikonError::InvalidStill { reason } => CameraError::StillInvalid(reason),
        NikonError::LiveViewNotReady => CameraError::Timeout,
        NikonError::Codec(_)
        | NikonError::Unsupported
        | NikonError::IdentityUnverified
        | NikonError::LiveViewProhibited { .. }
        | NikonError::InvalidFrame(_)
        | NikonError::EventStreamMalformed(_) => CameraError::Protocol("Nikon PTP protocol error"),
    }
}

fn map_fujifilm_error(err: &FujifilmError) -> CameraError {
    match err {
        FujifilmError::Session(session) => map_session_error(session),
        FujifilmError::CaptureUnsupported => CameraError::StillUnsupported,
        FujifilmError::CaptureRefused { operation, code } => map_capture_refused(operation, *code),
        FujifilmError::CaptureTimeout { timeout } => CameraError::StillTimeout { waited: *timeout },
        FujifilmError::LiveViewNotReady => CameraError::Timeout,
        FujifilmError::Codec(_)
        | FujifilmError::PropParse(_)
        | FujifilmError::Unsupported
        | FujifilmError::IdentityUnverified
        | FujifilmError::InvalidFrame(_) => CameraError::Protocol("Fujifilm PTP protocol error"),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::canon::sim::{SimCanonConfig, SimCanonSession};
    use crate::fujifilm::sim::{SimFujifilmConfig, SimFujifilmSession};
    use crate::nikon::sim::{SimNikonConfig, SimNikonSession};
    use crate::ptp::CodecError;
    use crate::ptp::session::{Event, Outcome, SessionError, code as session_code};
    use crate::supervisor::actor::Supervisor;
    use crate::supervisor::testing::jpeg;
    use crate::transport::TransportError;
    use crate::transport::sim::sony::{SonySimConfig, sony_camera};
    use crate::transport::sim::{Fault, SimCamera};
    use crate::transport::usb::bus::fakes::FakeBus;

    trait SimControl: PtpSession {
        fn attach_clock(self, cfg: SessionConfig, clock: fn() -> Instant) -> Self;
    }

    impl SimControl for Session<SimCamera> {
        fn attach_clock(self, cfg: SessionConfig, clock: fn() -> Instant) -> Self {
            Self::new(self.into_transport(), cfg).with_clock(clock)
        }
    }

    impl SimControl for SimCanonSession {
        fn attach_clock(self, _cfg: SessionConfig, clock: fn() -> Instant) -> Self {
            self.with_clock(clock)
        }
    }

    impl SimControl for SimNikonSession {
        fn attach_clock(self, _cfg: SessionConfig, clock: fn() -> Instant) -> Self {
            self.with_clock(clock)
        }
    }

    impl SimControl for SimFujifilmSession {
        fn attach_clock(self, _cfg: SessionConfig, clock: fn() -> Instant) -> Self {
            self.with_clock(clock)
        }
    }

    enum AnySimSession {
        Sony(Session<SimCamera>),
        Canon(SimCanonSession),
        Nikon(SimNikonSession),
        Fujifilm(SimFujifilmSession),
    }

    impl PtpSession for AnySimSession {
        fn now(&self) -> Instant {
            match self {
                Self::Sony(s) => s.now(),
                Self::Canon(s) => s.now(),
                Self::Nikon(s) => s.now(),
                Self::Fujifilm(s) => s.now(),
            }
        }

        fn is_open(&self) -> bool {
            match self {
                Self::Sony(s) => s.is_open(),
                Self::Canon(s) => s.is_open(),
                Self::Nikon(s) => s.is_open(),
                Self::Fujifilm(s) => s.is_open(),
            }
        }

        async fn open(&mut self) -> Result<(), SessionError> {
            match self {
                Self::Sony(s) => s.open().await,
                Self::Canon(s) => s.open().await,
                Self::Nikon(s) => s.open().await,
                Self::Fujifilm(s) => s.open().await,
            }
        }

        async fn close(&mut self) -> Result<(), SessionError> {
            match self {
                Self::Sony(s) => s.close().await,
                Self::Canon(s) => s.close().await,
                Self::Nikon(s) => s.close().await,
                Self::Fujifilm(s) => s.close().await,
            }
        }

        async fn transaction(
            &mut self, operation: u16, params: &[u32], data_out: Option<&[u8]>,
        ) -> Result<Outcome, SessionError> {
            match self {
                Self::Sony(s) => s.transaction(operation, params, data_out).await,
                Self::Canon(s) => s.transaction(operation, params, data_out).await,
                Self::Nikon(s) => s.transaction(operation, params, data_out).await,
                Self::Fujifilm(s) => s.transaction(operation, params, data_out).await,
            }
        }

        async fn receive_bounded(
            &mut self, operation: u16, params: &[u32], max_bytes: usize,
        ) -> Result<Outcome, SessionError> {
            match self {
                Self::Sony(s) => s.receive_bounded(operation, params, max_bytes).await,
                Self::Canon(s) => s.receive_bounded(operation, params, max_bytes).await,
                Self::Nikon(s) => s.receive_bounded(operation, params, max_bytes).await,
                Self::Fujifilm(s) => s.receive_bounded(operation, params, max_bytes).await,
            }
        }

        async fn transaction_within(
            &mut self, limit: Duration, operation: u16, params: &[u32], data_out: Option<&[u8]>,
        ) -> Result<Outcome, SessionError> {
            match self {
                Self::Sony(s) => {
                    s.transaction_within(limit, operation, params, data_out)
                        .await
                }
                Self::Canon(s) => {
                    s.transaction_within(limit, operation, params, data_out)
                        .await
                }
                Self::Nikon(s) => {
                    s.transaction_within(limit, operation, params, data_out)
                        .await
                }
                Self::Fujifilm(s) => {
                    s.transaction_within(limit, operation, params, data_out)
                        .await
                }
            }
        }

        async fn get_device_info(&mut self) -> Result<Vec<u8>, SessionError> {
            match self {
                Self::Sony(s) => s.get_device_info().await,
                Self::Canon(s) => s.get_device_info().await,
                Self::Nikon(s) => s.get_device_info().await,
                Self::Fujifilm(s) => s.get_device_info().await,
            }
        }

        async fn poll_event(&mut self) -> Result<Option<Event>, SessionError> {
            match self {
                Self::Sony(s) => s.poll_event().await,
                Self::Canon(s) => s.poll_event().await,
                Self::Nikon(s) => s.poll_event().await,
                Self::Fujifilm(s) => s.poll_event().await,
            }
        }

        async fn poll_event_within(
            &mut self, timeout: Duration,
        ) -> Result<Option<Event>, SessionError> {
            match self {
                Self::Sony(s) => s.poll_event_within(timeout).await,
                Self::Canon(s) => s.poll_event_within(timeout).await,
                Self::Nikon(s) => s.poll_event_within(timeout).await,
                Self::Fujifilm(s) => s.poll_event_within(timeout).await,
            }
        }
    }

    impl SimControl for AnySimSession {
        fn attach_clock(self, cfg: SessionConfig, clock: fn() -> Instant) -> Self {
            match self {
                Self::Sony(s) => Self::Sony(s.attach_clock(cfg, clock)),
                Self::Canon(s) => Self::Canon(s.attach_clock(cfg, clock)),
                Self::Nikon(s) => Self::Nikon(s.attach_clock(cfg, clock)),
                Self::Fujifilm(s) => Self::Fujifilm(s.attach_clock(cfg, clock)),
            }
        }
    }

    struct TestHandle<S>(Option<S>);

    type TestStep<S> = Result<Option<UsbPtpCamera<TestHandle<S>>>, OpenError>;

    struct TestVendorFactory<S> {
        steps: VecDeque<TestStep<S>>,
        released: Arc<Mutex<Vec<S>>>,
    }

    impl<S> TestVendorFactory<S> {
        fn new(items: Vec<(UsbVendor, S)>) -> Self {
            Self::with_verified(
                items
                    .into_iter()
                    .map(|(vendor, sim)| (vendor, false, sim))
                    .collect(),
            )
        }

        fn with_verified(items: Vec<(UsbVendor, bool, S)>) -> Self {
            Self {
                steps: items
                    .into_iter()
                    .map(|(vendor, vid_verified, sim)| {
                        Ok(Some(UsbPtpCamera {
                            vendor,
                            vid_verified,
                            camera: TestHandle(Some(sim)),
                        }))
                    })
                    .collect(),
                released: Arc::default(),
            }
        }
    }

    impl<S: SimControl> VendorFactory for TestVendorFactory<S> {
        type Camera = TestHandle<S>;
        type Session = S;

        fn connect(
            &mut self,
        ) -> impl Future<Output = Result<Option<UsbPtpCamera<Self::Camera>>, OpenError>> + Send
        {
            std::future::ready(self.steps.pop_front().unwrap_or(Ok(None)))
        }

        fn session(
            &self, mut camera: Self::Camera, cfg: SessionConfig, clock: fn() -> Instant,
        ) -> Self::Session {
            camera.0.take().unwrap().attach_clock(cfg, clock)
        }

        fn recover(&self, session: Self::Session) -> Self::Camera {
            TestHandle(Some(session))
        }

        fn release(&mut self, mut camera: Self::Camera) {
            self.released.lock().unwrap().extend(camera.0.take());
        }

        fn pause(&self, delay: Duration) -> impl Future<Output = ()> + Send {
            tokio::time::sleep(delay)
        }

        fn refusal_delay(&self) -> Option<Duration> {
            Some(Duration::from_millis(25))
        }
    }

    fn fast_source<S: SimControl>(
        items: Vec<(UsbVendor, S)>,
    ) -> UsbPtpSource<TestVendorFactory<S>> {
        UsbPtpSource::with_configs(
            TestVendorFactory::new(items),
            SonyConfig {
                poll_interval: Duration::ZERO,
                live_view_ready_timeout: Duration::from_millis(50),
                live_view_timeout: Duration::from_millis(50),
                ..SonyConfig::default()
            },
            CanonConfig::new(Duration::ZERO, Duration::from_millis(50))
                .with_capture_timeout(Duration::from_millis(50)),
            NikonConfig::new(
                Duration::ZERO,
                Duration::from_millis(50),
                Duration::from_millis(50),
            ),
            FujifilmConfig::new(
                Duration::ZERO,
                Duration::from_millis(50),
                Duration::from_millis(50),
            ),
            SessionConfig::default(),
        )
    }

    struct ExerciseBody {
        fail_after: bool,
    }

    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, (ProbeSummary, FramePayload, StillObject)>
        for ExerciseBody
    {
        async fn run(
            self, session: &mut UsbPtpSession<S>,
        ) -> Result<(ProbeSummary, FramePayload, StillObject), CameraError> {
            let _ = session.capabilities();
            let _ = session.control_capabilities();
            let _ = session.sony_capabilities();
            let _ = session.telemetry();
            let _ = session.imaging_options().await.unwrap();
            let _ = session.imaging_settings().await.unwrap();
            let _ = session
                .set_imaging_settings(&ImagingSettings::default(), false)
                .await
                .unwrap();
            let _ = session.imaging_status().await.unwrap();
            session.wait_ready().await.unwrap();
            let _ = session.telemetry();
            let frame = session.next_frame().await.unwrap();
            let still = session.capture_still().await.unwrap();
            assert!(!session.poll_events().await.unwrap());
            if self.fail_after {
                return Err(CameraError::StillUnsupported);
            }
            Ok((session.probe_summary(), frame, still))
        }
    }

    fn verify_all_vendor_teardown(released: &[AnySimSession]) {
        for session in released {
            match session {
                AnySimSession::Sony(s) => assert!(!s.is_open()),
                AnySimSession::Canon(s) => {
                    assert!(!s.is_open());
                    assert_eq!(s.close_count(), 1);
                    assert_eq!(s.evf_output(), canon::evf_output::OFF);
                    assert_eq!(s.event_mode(), 0);
                }
                AnySimSession::Nikon(s) => {
                    assert!(!s.is_open());
                    assert_eq!(s.close_count(), 1);
                    assert!(!s.live_view_active());
                    assert_eq!(s.camera_mode(), 0);
                }
                AnySimSession::Fujifilm(s) => {
                    assert!(!s.is_open());
                    assert_eq!(s.close_count(), 1);
                    assert_eq!(s.usb_mode(), Some(fujifilm::usb_mode::CAMERA));
                    assert_eq!(s.tether_mode(), Some(fujifilm::tether_mode::OFF));
                }
            }
        }
    }

    #[tokio::test]
    async fn usb_ptp_source_runs_all_four_vendors_with_live_view_telemetry_still_and_teardown() {
        let lv = jpeg(32, 32);
        let still = jpeg(64, 48);
        let mut bad_canon = SimCanonConfig::default();
        bad_canon.device_info.vendor_extension_id = 1;
        let mut source = fast_source(vec![
            (
                UsbVendor::Sony,
                AnySimSession::Sony(Session::new(
                    sony_camera(SonySimConfig {
                        max_version: 300,
                        warmup_reads: 0,
                        live_view_jpeg: lv.clone(),
                        still: still.clone(),
                        ..SonySimConfig::default()
                    }),
                    SessionConfig::default(),
                )),
            ),
            (
                UsbVendor::Canon,
                AnySimSession::Canon(SimCanonSession::new(SimCanonConfig {
                    live_view_jpeg: lv.clone(),
                    still_bytes: still.clone(),
                    battery_level: Some(canon::battery::THREE_QUARTERS),
                    ..SimCanonConfig::default()
                })),
            ),
            (
                UsbVendor::Nikon,
                AnySimSession::Nikon(SimNikonSession::new(SimNikonConfig {
                    live_view_jpeg: lv.clone(),
                    still_bytes: still.clone(),
                    battery_level: Some(88),
                    ..SimNikonConfig::default()
                })),
            ),
            (
                UsbVendor::Fujifilm,
                AnySimSession::Fujifilm(SimFujifilmSession::new(SimFujifilmConfig {
                    live_view_jpeg: lv,
                    still_image: still.clone(),
                    battery_level: Some((crate::ptp::DataType::UInt8, 65)),
                    ..SimFujifilmConfig::default()
                })),
            ),
            (
                UsbVendor::Canon,
                AnySimSession::Canon(SimCanonSession::new(bad_canon)),
            ),
            (
                UsbVendor::Canon,
                AnySimSession::Canon(SimCanonSession::new(SimCanonConfig::default())),
            ),
        ]);
        assert_eq!(source.refusal_delay(), Some(Duration::from_millis(25)));
        let released = Arc::clone(&source.factory.released);

        for (expected_label, expected_battery) in [
            ("V300", Some(80)),
            ("Canon EOS", Some(75)),
            ("Nikon PTP", Some(88)),
            ("Fujifilm PTP", Some(65)),
        ] {
            let cam = source.connect().await.unwrap().unwrap();
            let (cam, res) = source
                .run_session(cam, Instant::now, ExerciseBody { fail_after: false })
                .await;
            let (summary, frame, captured) = res.unwrap();
            assert_eq!(summary.protocol_label, expected_label);
            assert!(summary.capabilities.live_view);
            assert!(summary.capabilities.still_capture);
            assert_eq!(summary.battery.and_then(|b| b.percent), expected_battery);
            assert!(matches!(frame, FramePayload::Jpeg { .. }));
            assert_eq!(captured.data, still);
            assert_eq!(captured.object_format, 0x3801);
            source.release(cam).await;
        }

        let err_handshake = source.connect().await.unwrap().unwrap();
        let (err_handshake, h_res) = source
            .run_session(
                err_handshake,
                Instant::now,
                ExerciseBody { fail_after: false },
            )
            .await;
        assert!(matches!(h_res, Err(CameraError::Protocol(_))));
        source.release(err_handshake).await;

        let err_body = source.connect().await.unwrap().unwrap();
        let (err_body, b_res) = source
            .run_session(err_body, Instant::now, ExerciseBody { fail_after: true })
            .await;
        assert!(matches!(b_res, Err(CameraError::StillUnsupported)));
        source.release(err_body).await;

        let released_guard = released.lock().unwrap();
        assert_eq!(released_guard.len(), 6);
        verify_all_vendor_teardown(&released_guard);
    }

    #[tokio::test]
    async fn any_sim_session_delegates_every_ptp_method() {
        let mut sessions = [
            AnySimSession::Sony(Session::new(
                sony_camera(SonySimConfig::default()),
                SessionConfig::default(),
            )),
            AnySimSession::Canon(SimCanonSession::new(SimCanonConfig::default())),
            AnySimSession::Nikon(SimNikonSession::new(SimNikonConfig::default())),
            AnySimSession::Fujifilm(SimFujifilmSession::new(SimFujifilmConfig::default())),
        ];
        for session in &mut sessions {
            let _ = session.now();
            assert!(!session.is_open());
            session.open().await.unwrap();
            assert!(session.is_open());
            assert_ne!(session.get_device_info().await.unwrap(), [] as [u8; 0]);
            let _ = session.transaction(0x1001, &[], None).await;
            let _ = session.receive_bounded(0x1001, &[], 1024).await;
            let _ = session
                .transaction_within(Duration::from_millis(10), 0x1001, &[], None)
                .await;
            assert!(session.poll_event().await.unwrap().is_none());
            assert!(
                session
                    .poll_event_within(Duration::ZERO)
                    .await
                    .unwrap()
                    .is_none()
            );
            session.close().await.unwrap();
        }
    }

    async fn check_supervisor_snapshot<S: SimControl + 'static>(
        vendor: UsbVendor, sim: S, expected_lv: &[u8],
    ) {
        let source = fast_source(vec![(vendor, sim)]);
        let (supervisor, control) =
            Supervisor::from_source(source, Duration::from_millis(20)).unwrap();
        let task = tokio::spawn(supervisor.run());

        while !matches!(
            control.status(),
            crate::supervisor::CameraStatus::Ready { .. }
        ) {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        let snap = {
            let ctrl = control.clone();
            tokio::task::spawn_blocking(move || {
                use crate::onvif::service::SnapshotSource;
                ctrl.snapshot("main")
            })
            .await
            .unwrap()
            .unwrap()
        };
        assert_eq!(snap, expected_lv);

        control.shutdown();
        let source = task.await.unwrap();
        source.pause(Duration::ZERO).await;
    }

    #[tokio::test]
    async fn supervisor_serves_snapshots_and_telemetry_for_canon_nikon_and_fujifilm() {
        let lv = jpeg(16, 16);
        let still = jpeg(32, 24);
        check_supervisor_snapshot(
            UsbVendor::Canon,
            SimCanonSession::new(SimCanonConfig {
                live_view_jpeg: lv.clone(),
                still_bytes: still.clone(),
                ..SimCanonConfig::default()
            }),
            &lv,
        )
        .await;
        check_supervisor_snapshot(
            UsbVendor::Nikon,
            SimNikonSession::new(SimNikonConfig {
                live_view_jpeg: lv.clone(),
                still_bytes: still.clone(),
                battery_level: Some(90),
                ..SimNikonConfig::default()
            }),
            &lv,
        )
        .await;
        check_supervisor_snapshot(
            UsbVendor::Fujifilm,
            SimFujifilmSession::new(SimFujifilmConfig {
                live_view_jpeg: lv.clone(),
                still_image: still,
                battery_level: Some((crate::ptp::DataType::UInt8, 77)),
                ..SimFujifilmConfig::default()
            }),
            &lv,
        )
        .await;
    }

    struct ErrBody;
    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, ()> for ErrBody {
        async fn run(self, session: &mut UsbPtpSession<S>) -> Result<(), CameraError> {
            let _ = session.next_frame().await.unwrap();
            Err(CameraError::StillUnsupported)
        }
    }

    struct CloseErrorBody;
    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, ()> for CloseErrorBody {
        async fn run(self, session: &mut UsbPtpSession<S>) -> Result<(), CameraError> {
            let _ = session.next_frame().await.unwrap();
            Ok(())
        }
    }

    struct WaitReadyOnly;
    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, ()> for WaitReadyOnly {
        async fn run(self, session: &mut UsbPtpSession<S>) -> Result<(), CameraError> {
            session.wait_ready().await
        }
    }

    struct CaptureUnsupportedBody;
    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, ()> for CaptureUnsupportedBody {
        async fn run(self, session: &mut UsbPtpSession<S>) -> Result<(), CameraError> {
            assert!(!session.capabilities().still_capture);
            assert!(!session.capabilities().telemetry);
            assert_eq!(
                session.capture_still().await.unwrap_err().to_string(),
                CameraError::StillUnsupported.to_string()
            );
            Ok(())
        }
    }

    struct NextFrameErrBody;
    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, ()> for NextFrameErrBody {
        async fn run(self, session: &mut UsbPtpSession<S>) -> Result<(), CameraError> {
            session.next_frame().await.map(|_| ())
        }
    }

    struct CaptureStillErrBody;
    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, ()> for CaptureStillErrBody {
        async fn run(self, session: &mut UsbPtpSession<S>) -> Result<(), CameraError> {
            session.capture_still().await.map(|_| ())
        }
    }

    struct PollEventsErrBody;
    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, ()> for PollEventsErrBody {
        async fn run(self, session: &mut UsbPtpSession<S>) -> Result<(), CameraError> {
            session.poll_events().await.map(|_| ())
        }
    }

    struct NextFrameThenPollErrBody;
    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, ()> for NextFrameThenPollErrBody {
        async fn run(self, session: &mut UsbPtpSession<S>) -> Result<(), CameraError> {
            let _ = session.next_frame().await.unwrap();
            session.poll_events().await.map(|_| ())
        }
    }

    struct CapabilitiesFalseBody;
    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, ()> for CapabilitiesFalseBody {
        fn run(
            self, session: &mut UsbPtpSession<S>,
        ) -> impl Future<Output = Result<(), CameraError>> + Send {
            assert!(!session.capabilities().telemetry);
            std::future::ready(Ok(()))
        }
    }

    struct NikonRawStillBody;
    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, StillObject> for NikonRawStillBody {
        async fn run(self, session: &mut UsbPtpSession<S>) -> Result<StillObject, CameraError> {
            session.capture_still().await
        }
    }

    async fn check_handshake_failure<S: SimControl>(vendor: UsbVendor, sim: S) {
        let mut source = fast_source(vec![(vendor, sim)]);
        let cam = source.connect().await.unwrap().unwrap();
        let (cam, res) = source.run_session(cam, Instant::now, ErrBody).await;
        assert!(matches!(res, Err(CameraError::Protocol(_))));
        source.release(cam).await;
    }

    #[tokio::test]
    async fn vendor_source_propagates_handshake_and_body_close_precedence() {
        // 1. Handshake failure (wrong namespace) aborts before body and closes cleanly.
        let mut bad_canon = SimCanonConfig::default();
        bad_canon.device_info.vendor_extension_id = 1;
        check_handshake_failure(UsbVendor::Canon, SimCanonSession::new(bad_canon)).await;

        let mut bad_nikon = SimNikonConfig::default();
        bad_nikon.device_info.vendor_extension_id = 1;
        check_handshake_failure(UsbVendor::Nikon, SimNikonSession::new(bad_nikon)).await;

        let mut bad_fuji = SimFujifilmConfig::default();
        bad_fuji.device_info.vendor_extension_id = 1;
        check_handshake_failure(UsbVendor::Fujifilm, SimFujifilmSession::new(bad_fuji)).await;

        // 2. Body error wins over close error; Ok body surfaces close error for Canon/Nikon/Fuji.
        let canon_close_fail = SimCanonConfig {
            close_failure: Some(SessionError::Transport(TransportError::Timeout)),
            ..SimCanonConfig::default()
        };
        let mut source = fast_source(vec![
            (
                UsbVendor::Canon,
                SimCanonSession::new(canon_close_fail.clone()),
            ),
            (UsbVendor::Canon, SimCanonSession::new(canon_close_fail)),
        ]);
        let cam1 = source.connect().await.unwrap().unwrap();
        let (cam1, res1) = source.run_session(cam1, Instant::now, ErrBody).await;
        assert!(matches!(res1, Err(CameraError::StillUnsupported)));
        source.release(cam1).await;
        let cam2 = source.connect().await.unwrap().unwrap();
        let (cam2, res2) = source.run_session(cam2, Instant::now, CloseErrorBody).await;
        assert!(matches!(res2, Err(CameraError::Timeout)));
        source.release(cam2).await;

        let nikon_close_fail = SimNikonConfig {
            close_failure: Some(SessionError::Transport(TransportError::Timeout)),
            ..SimNikonConfig::default()
        };
        let mut src_n = fast_source(vec![(
            UsbVendor::Nikon,
            SimNikonSession::new(nikon_close_fail),
        )]);
        let ncam = src_n.connect().await.unwrap().unwrap();
        let (ncam, nres) = src_n.run_session(ncam, Instant::now, CloseErrorBody).await;
        assert!(matches!(nres, Err(CameraError::Timeout)));
        src_n.release(ncam).await;

        let fuji_close_fail = SimFujifilmConfig {
            close_failure: Some(SessionError::Transport(TransportError::Timeout)),
            ..SimFujifilmConfig::default()
        };
        let mut src_f = fast_source(vec![(
            UsbVendor::Fujifilm,
            SimFujifilmSession::new(fuji_close_fail),
        )]);
        let fcam = src_f.connect().await.unwrap().unwrap();
        let (fcam, fres) = src_f.run_session(fcam, Instant::now, CloseErrorBody).await;
        assert!(matches!(fres, Err(CameraError::Timeout)));
        src_f.release(fcam).await;
    }

    #[tokio::test]
    async fn vendor_source_propagates_sony_open_handshake_wait_and_close_errors() {
        // Sony open failure, handshake failure, wait_ready failure, and close failure.
        let mut open_fail = sony_camera(SonySimConfig::default());
        open_fail.inject(crate::transport::Endpoint::BulkOut, 0, Fault::Disconnect);
        let bad_sony = sony_camera(SonySimConfig {
            advertise_sdio: false,
            ..SonySimConfig::default()
        });
        let baseline = sony_camera(SonySimConfig {
            warmup_reads: 0,
            ..SonySimConfig::default()
        });
        let mut baseline_src = fast_source(vec![(
            UsbVendor::Sony,
            Session::new(baseline, SessionConfig::default()),
        )]);
        let bcam = baseline_src.connect().await.unwrap().unwrap();
        let (bcam, bres) = baseline_src
            .run_session(bcam, Instant::now, WaitReadyOnly)
            .await;
        bres.unwrap();
        let close_out_idx = bcam
            .into_inner()
            .0
            .unwrap()
            .into_transport()
            .bulk_out_transfers()
            .len()
            .saturating_sub(1);

        let mut close_fail_sony = sony_camera(SonySimConfig {
            warmup_reads: 0,
            ..SonySimConfig::default()
        });
        close_fail_sony.inject(
            crate::transport::Endpoint::BulkOut,
            close_out_idx,
            Fault::Disconnect,
        );
        let wait_fail_sony = sony_camera(SonySimConfig {
            warmup_reads: 100,
            ..SonySimConfig::default()
        });

        let mut source = fast_source(vec![
            (
                UsbVendor::Sony,
                Session::new(open_fail, SessionConfig::default()),
            ),
            (
                UsbVendor::Sony,
                Session::new(bad_sony, SessionConfig::default()),
            ),
            (
                UsbVendor::Sony,
                Session::new(wait_fail_sony, SessionConfig::default()),
            ),
            (
                UsbVendor::Sony,
                Session::new(close_fail_sony, SessionConfig::default()),
            ),
        ]);
        for _ in 0..4 {
            let cam = source.connect().await.unwrap().unwrap();
            let (cam, res) = source.run_session(cam, Instant::now, WaitReadyOnly).await;
            assert!(res.is_err());
            source.release(cam).await;
        }
    }

    async fn run_expect_err<S: SimControl, B: SessionBody<UsbPtpSession<S>, ()>>(
        vendor: UsbVendor, sim: S, body: B,
    ) -> CameraError {
        let mut source = fast_source(vec![(vendor, sim)]);
        let cam = source.connect().await.unwrap().unwrap();
        let (cam, res) = source.run_session(cam, Instant::now, body).await;
        source.release(cam).await;
        res.unwrap_err()
    }

    #[tokio::test]
    async fn vendor_source_handles_missing_capture_and_battery_capabilities() {
        // 1. Canon without capture ops or battery property reports still_capture=false, telemetry=false.
        let mut no_cap_canon = SimCanonConfig {
            battery_level: None,
            ..SimCanonConfig::default()
        };
        no_cap_canon
            .device_info
            .operations_supported
            .retain(|c| c.0 != canon::op::GET_OBJECT);
        no_cap_canon
            .device_info
            .device_properties_supported
            .retain(|p| *p != canon::prop::BATTERY_LEVEL);
        let mut source = fast_source(vec![(
            UsbVendor::Canon,
            AnySimSession::Canon(SimCanonSession::new(no_cap_canon)),
        )]);
        let cam = source.connect().await.unwrap().unwrap();
        let (cam, res) = source
            .run_session(cam, Instant::now, CaptureUnsupportedBody)
            .await;
        res.unwrap();
        source.release(cam).await;

        // 2. Nikon and Fujifilm without BATTERY_LEVEL exercise the `|| battery.is_some()` false arm.
        let mut no_batt_nikon = SimNikonConfig {
            battery_level: None,
            ..SimNikonConfig::default()
        };
        no_batt_nikon
            .device_info
            .device_properties_supported
            .retain(|p| *p != nikon::prop::BATTERY_LEVEL);
        let mut src_n = fast_source(vec![(
            UsbVendor::Nikon,
            AnySimSession::Nikon(SimNikonSession::new(no_batt_nikon)),
        )]);
        let cam = src_n.connect().await.unwrap().unwrap();
        let (cam, res) = src_n
            .run_session(cam, Instant::now, CapabilitiesFalseBody)
            .await;
        res.unwrap();
        src_n.release(cam).await;

        let mut no_batt_fuji = SimFujifilmConfig {
            battery_level: None,
            ..SimFujifilmConfig::default()
        };
        no_batt_fuji
            .device_info
            .device_properties_supported
            .retain(|p| *p != fujifilm::prop::BATTERY_LEVEL);
        let mut src_f = fast_source(vec![(
            UsbVendor::Fujifilm,
            AnySimSession::Fujifilm(SimFujifilmSession::new(no_batt_fuji)),
        )]);
        let cam = src_f.connect().await.unwrap().unwrap();
        let (cam, res) = src_f
            .run_session(cam, Instant::now, CapabilitiesFalseBody)
            .await;
        res.unwrap();
        src_f.release(cam).await;

        // 3. Nikon non-JPEG SDRAM payload tags object_format=0 rather than forging 0x3801.
        let mut raw_src = fast_source(vec![(
            UsbVendor::Nikon,
            AnySimSession::Nikon(SimNikonSession::new(SimNikonConfig {
                still_bytes: b"RAW-NEF-BYTES".to_vec(),
                ..SimNikonConfig::default()
            })),
        )]);
        let raw_cam = raw_src.connect().await.unwrap().unwrap();
        let (raw_cam, raw_res) = raw_src
            .run_session(raw_cam, Instant::now, NikonRawStillBody)
            .await;
        assert_eq!(raw_res.unwrap().object_format, 0);
        raw_src.release(raw_cam).await;
    }

    #[tokio::test]
    async fn vendor_source_propagates_canon_command_errors() {
        assert!(matches!(
            run_expect_err(
                UsbVendor::Canon,
                AnySimSession::Canon(SimCanonSession::new(SimCanonConfig {
                    live_view_raw: Some(vec![1, 2, 3]),
                    ..SimCanonConfig::default()
                })),
                NextFrameErrBody,
            )
            .await,
            CameraError::Protocol(_)
        ));
        assert!(matches!(
            run_expect_err(
                UsbVendor::Canon,
                AnySimSession::Canon(SimCanonSession::new(SimCanonConfig {
                    fail_operation: Some((
                        canon::op::GET_OBJECT,
                        SessionError::Transport(TransportError::Timeout),
                    )),
                    ..SimCanonConfig::default()
                })),
                CaptureStillErrBody,
            )
            .await,
            CameraError::Timeout
        ));
        assert!(matches!(
            run_expect_err(
                UsbVendor::Canon,
                AnySimSession::Canon(SimCanonSession::new(SimCanonConfig {
                    fail_nth: Some((
                        canon::op::GET_EVENT_DATA,
                        3,
                        SessionError::Transport(TransportError::Timeout),
                    )),
                    ..SimCanonConfig::default()
                })),
                PollEventsErrBody,
            )
            .await,
            CameraError::Timeout
        ));
    }

    #[tokio::test]
    async fn vendor_source_propagates_nikon_command_errors() {
        assert!(matches!(
            run_expect_err(
                UsbVendor::Nikon,
                AnySimSession::Nikon(SimNikonSession::new(SimNikonConfig {
                    fail_operation: Some((
                        nikon::op::GET_LIVE_VIEW_IMG,
                        SessionError::Transport(TransportError::Timeout),
                    )),
                    ..SimNikonConfig::default()
                })),
                NextFrameErrBody,
            )
            .await,
            CameraError::Timeout
        ));
        assert!(matches!(
            run_expect_err(
                UsbVendor::Nikon,
                AnySimSession::Nikon(SimNikonSession::new(SimNikonConfig {
                    fail_operation: Some((
                        nikon::op::INITIATE_CAPTURE_REC_IN_SDRAM,
                        SessionError::Transport(TransportError::Timeout),
                    )),
                    ..SimNikonConfig::default()
                })),
                CaptureStillErrBody,
            )
            .await,
            CameraError::Timeout
        ));
        assert!(matches!(
            run_expect_err(
                UsbVendor::Nikon,
                AnySimSession::Nikon(SimNikonSession::new(SimNikonConfig {
                    fail_nth: Some((nikon::op::GET_DEVICE_PROP_VALUE, 3, SessionError::NotOpen)),
                    ..SimNikonConfig::default()
                })),
                PollEventsErrBody,
            )
            .await,
            CameraError::Protocol(_)
        ));
        assert!(matches!(
            run_expect_err(
                UsbVendor::Nikon,
                AnySimSession::Nikon(SimNikonSession::new(SimNikonConfig {
                    fail_operation: Some((
                        nikon::op::GET_EVENT,
                        SessionError::Transport(TransportError::Disconnected),
                    )),
                    ..SimNikonConfig::default()
                })),
                PollEventsErrBody,
            )
            .await,
            CameraError::Disconnected
        ));
    }

    #[tokio::test]
    async fn vendor_source_propagates_fujifilm_command_errors() {
        assert!(matches!(
            run_expect_err(
                UsbVendor::Fujifilm,
                AnySimSession::Fujifilm(SimFujifilmSession::new(SimFujifilmConfig {
                    fail_operation: Some((
                        fujifilm::op::GET_THUMB,
                        SessionError::Transport(TransportError::Timeout),
                    )),
                    ..SimFujifilmConfig::default()
                })),
                NextFrameErrBody,
            )
            .await,
            CameraError::Timeout
        ));
        assert!(matches!(
            run_expect_err(
                UsbVendor::Fujifilm,
                AnySimSession::Fujifilm(SimFujifilmSession::new(SimFujifilmConfig {
                    fail_operation: Some((
                        fujifilm::op::INITIATE_CAPTURE,
                        SessionError::Transport(TransportError::Timeout),
                    )),
                    ..SimFujifilmConfig::default()
                })),
                CaptureStillErrBody,
            )
            .await,
            CameraError::Timeout
        ));
        let mut fuji_poll_fail = SimFujifilmSession::new(SimFujifilmConfig {
            fail_nth: Some((
                fujifilm::op::GET_DEVICE_PROP_VALUE,
                3,
                SessionError::NotOpen,
            )),
            ..SimFujifilmConfig::default()
        });
        fuji_poll_fail.push_event(Event {
            code: crate::ptp::EventCode::DEVICE_PROP_CHANGED.code(),
            transaction_id: 1,
            params: vec![u32::from(fujifilm::prop::BATTERY_LEVEL.0)],
        });
        fuji_poll_fail.hold_events_until_live_view();
        assert!(matches!(
            run_expect_err(
                UsbVendor::Fujifilm,
                AnySimSession::Fujifilm(fuji_poll_fail),
                NextFrameThenPollErrBody
            )
            .await,
            CameraError::Protocol(_)
        ));
    }

    #[tokio::test]
    async fn usb_bus_factory_covers_connect_session_recover_refusal_delay_and_into_factory() {
        let bus = FakeBus::with_camera(0x0c34);
        let mut usb_src = UsbPtpSource::new(bus, UsbFilter::default());
        assert_eq!(usb_src.refusal_delay(), None);
        let cam = usb_src.connect().await.unwrap().unwrap();
        assert_eq!(cam.vendor(), UsbVendor::Sony);
        assert!(!cam.vid_verified());
        let inner = cam.into_inner();
        let ptp = usb_src
            .factory
            .session(inner, SessionConfig::default(), Instant::now);
        assert_eq!(usb_src.factory.recover(ptp).bulk_max_packet_size(), 512);

        let mut verified_bus = FakeBus::with_camera(0x0c34);
        verified_bus.opened_vendor_id = Some(crate::transport::usb::camera::SONY_VENDOR_ID);
        let mut verified_src = UsbPtpSource::new(verified_bus, UsbFilter::default());
        let verified_cam = verified_src.connect().await.unwrap().unwrap();
        assert!(verified_cam.vid_verified());
        verified_src.release(verified_cam).await;

        let mut empty_bus = FakeBus::with_camera(0x0c34);
        empty_bus.devices = Ok(Vec::new());
        let mut empty_src = UsbPtpSource::new(empty_bus, UsbFilter::default());
        assert!(empty_src.connect().await.unwrap().is_none());
        let _ = empty_src.into_factory();

        let mut err_bus = FakeBus::with_camera(0x0c34);
        err_bus.open_error = Some(UsbError::Busy);
        let mut err_src = UsbPtpSource::new(err_bus, UsbFilter::default());
        assert_eq!(err_src.connect().await.err(), Some(OpenError::Busy));
    }

    #[test]
    fn battery_mappers_cover_every_vendor_value() {
        assert_eq!(canon_battery(None), None);
        assert_eq!(
            canon_battery(Some(canon::battery::LOW)).unwrap().percent,
            Some(10)
        );
        assert_eq!(
            canon_battery(Some(canon::battery::QUARTER))
                .unwrap()
                .percent,
            Some(25)
        );
        assert_eq!(
            canon_battery(Some(canon::battery::HALF)).unwrap().percent,
            Some(50)
        );
        assert_eq!(
            canon_battery(Some(canon::battery::THREE_QUARTERS))
                .unwrap()
                .percent,
            Some(75)
        );
        assert_eq!(
            canon_battery(Some(canon::battery::FULL)).unwrap().percent,
            Some(100)
        );
        assert_eq!(canon_battery(Some(99)), None);

        assert_eq!(nikon_battery(None), None);
        assert_eq!(nikon_battery(Some(120)).unwrap().percent, Some(100));

        assert_eq!(fujifilm_battery(None), None);
        assert_eq!(fujifilm_battery(Some(300)), None);
        assert_eq!(fujifilm_battery(Some(42)).unwrap().percent, Some(42));
    }

    #[test]
    fn canon_error_mapper_covers_variants() {
        for fatal in [
            session_code::SESSION_NOT_OPEN,
            session_code::INVALID_TRANSACTION_ID,
        ] {
            assert!(matches!(
                map_canon_error(
                    &CanonError::CaptureRefused {
                        operation: "release",
                        code: fatal,
                    },
                    true,
                ),
                CameraError::Protocol("fatal session response")
            ));
        }

        assert!(matches!(
            map_canon_error(&CanonError::Unsupported, true),
            CameraError::StillUnsupported
        ));
        assert!(matches!(
            map_canon_error(
                &CanonError::CaptureRefused {
                    operation: "release",
                    code: 0x2019,
                },
                true,
            ),
            CameraError::StillRefused { .. }
        ));
        assert!(matches!(
            map_canon_error(
                &CanonError::CaptureTimeout {
                    timeout: Duration::from_secs(1),
                },
                true,
            ),
            CameraError::StillTimeout { .. }
        ));
        let canon_invalid = map_canon_error(
            &CanonError::InvalidStill {
                reason: "empty still payload",
            },
            true,
        );
        assert!(matches!(
            canon_invalid,
            CameraError::StillInvalid("empty still payload")
        ));
        assert!(canon_invalid.is_non_fatal_still());
        assert_eq!(canon_invalid.reason(), "still_invalid");
        assert!(matches!(
            map_canon_error(&CanonError::LiveViewNotReady, false),
            CameraError::Timeout
        ));
        assert!(matches!(
            map_canon_error(
                &CanonError::Codec(CodecError::Truncated {
                    needed: 2,
                    available: 1,
                }),
                false,
            ),
            CameraError::Protocol(_)
        ));
    }

    #[test]
    fn nikon_error_mapper_covers_variants() {
        for fatal in [
            session_code::SESSION_NOT_OPEN,
            session_code::INVALID_TRANSACTION_ID,
        ] {
            assert!(matches!(
                map_nikon_error(
                    &NikonError::CaptureRefused {
                        operation: "capture",
                        code: fatal,
                    },
                    Duration::from_secs(1),
                ),
                CameraError::Protocol("fatal session response")
            ));
        }

        assert!(matches!(
            map_nikon_error(&NikonError::CaptureUnsupported, Duration::from_secs(1)),
            CameraError::StillUnsupported
        ));
        assert!(matches!(
            map_nikon_error(
                &NikonError::CaptureRefused {
                    operation: "capture",
                    code: 0xA002,
                },
                Duration::from_secs(1),
            ),
            CameraError::StillRefused { .. }
        ));
        assert!(matches!(
            map_nikon_error(&NikonError::CaptureTimeout, Duration::from_secs(3)),
            CameraError::StillTimeout { waited } if waited == Duration::from_secs(3)
        ));
        let nikon_invalid = map_nikon_error(
            &NikonError::InvalidStill {
                reason: "empty still payload",
            },
            Duration::from_secs(3),
        );
        assert!(matches!(
            nikon_invalid,
            CameraError::StillInvalid("empty still payload")
        ));
        assert!(nikon_invalid.is_non_fatal_still());
        assert_eq!(nikon_invalid.reason(), "still_invalid");
        assert!(matches!(
            map_nikon_error(&NikonError::LiveViewNotReady, Duration::from_secs(1)),
            CameraError::Timeout
        ));
        assert!(matches!(
            map_nikon_error(&NikonError::Unsupported, Duration::from_secs(1)),
            CameraError::Protocol(_)
        ));
    }

    #[test]
    fn vendor_error_mappers_cover_fujifilm_variants() {
        for fatal in [
            session_code::SESSION_NOT_OPEN,
            session_code::INVALID_TRANSACTION_ID,
        ] {
            assert!(matches!(
                map_fujifilm_error(&FujifilmError::CaptureRefused {
                    operation: "initiate_capture",
                    code: fatal,
                }),
                CameraError::Protocol("fatal session response")
            ));
        }

        assert!(matches!(
            map_fujifilm_error(&FujifilmError::CaptureUnsupported),
            CameraError::StillUnsupported
        ));
        assert!(matches!(
            map_fujifilm_error(&FujifilmError::CaptureRefused {
                operation: "capture",
                code: 0x200C,
            }),
            CameraError::StillRefused { .. }
        ));
        assert!(matches!(
            map_fujifilm_error(&FujifilmError::CaptureTimeout {
                timeout: Duration::from_secs(2),
            }),
            CameraError::StillTimeout { waited } if waited == Duration::from_secs(2)
        ));
        assert!(matches!(
            map_fujifilm_error(&FujifilmError::LiveViewNotReady),
            CameraError::Timeout
        ));
        assert!(matches!(
            map_fujifilm_error(&FujifilmError::Unsupported),
            CameraError::Protocol(_)
        ));
    }

    #[tokio::test]
    async fn ambiguous_vendor_connect_enumerates_once_and_logs_count() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::transport::usb::camera::{DeviceAddress, DeviceSummary, STILL_IMAGE};

        struct CountingBus {
            inner: FakeBus,
            calls: AtomicUsize,
        }

        impl Bus for CountingBus {
            type Device = <FakeBus as Bus>::Device;
            type Events = <FakeBus as Bus>::Events;

            fn devices(&self) -> Result<Vec<DeviceSummary>, UsbError> {
                self.calls.fetch_add(1, Ordering::SeqCst);
                self.inner.devices()
            }

            fn open(
                &self, address: &DeviceAddress,
            ) -> impl Future<Output = Result<Self::Device, UsbError>> + Send {
                self.inner.open(address)
            }

            fn watch(&self) -> Result<Self::Events, UsbError> {
                self.inner.watch()
            }
        }

        let mut first = crate::transport::usb::camera::fixtures::summary(0x0c34, &[STILL_IMAGE]);
        first.address = DeviceAddress {
            bus: "bus-1".into(),
            address: 1,
        };
        let mut second = crate::transport::usb::camera::fixtures::summary(0x0c34, &[STILL_IMAGE]);
        second.address = DeviceAddress {
            bus: "bus-2".into(),
            address: 2,
        };
        let mut inner = FakeBus::with_camera(0x0c34);
        inner.devices = Ok(vec![first, second]);
        let calls = AtomicUsize::new(0);
        let mut factory = UsbBusFactory::new(CountingBus { inner, calls }, UsbFilter::default());
        assert_eq!(factory.connect().await.err(), Some(OpenError::Ambiguous));
        assert_eq!(factory.bus.calls.load(Ordering::SeqCst), 1);
        assert!(
            factory
                .bus
                .open(&DeviceAddress {
                    bus: "bus-1".into(),
                    address: 1,
                })
                .await
                .is_ok()
        );
        assert!(factory.bus.watch().is_ok());
    }

    #[tokio::test]
    async fn nikon_source_uses_object_info_format_and_falls_back_when_absent() {
        let mut reported = SimNikonConfig {
            object_format: Some(0xB101),
            still_bytes: vec![0x11, 0x22, 0x33],
            ..SimNikonConfig::default()
        };
        let mut src = fast_source(vec![(
            UsbVendor::Nikon,
            AnySimSession::Nikon(SimNikonSession::new(reported.clone())),
        )]);
        let cam = src.connect().await.unwrap().unwrap();
        let (cam, res) = src.run_session(cam, Instant::now, NikonRawStillBody).await;
        assert_eq!(res.unwrap().object_format, 0xB101);
        src.release(cam).await;

        reported
            .device_info
            .operations_supported
            .retain(|c| c.0 != crate::nikon::op::GET_OBJECT_INFO);
        reported.still_bytes = vec![0xff, 0xd8, 0xff, 0xd9];
        let mut src = fast_source(vec![(
            UsbVendor::Nikon,
            AnySimSession::Nikon(SimNikonSession::new(reported.clone())),
        )]);
        let cam = src.connect().await.unwrap().unwrap();
        let (cam, res) = src.run_session(cam, Instant::now, NikonRawStillBody).await;
        assert_eq!(res.unwrap().object_format, 0x3801);
        src.release(cam).await;

        reported.still_bytes = vec![0x00, 0x01, 0x02];
        let mut src = fast_source(vec![(
            UsbVendor::Nikon,
            AnySimSession::Nikon(SimNikonSession::new(reported)),
        )]);
        let cam = src.connect().await.unwrap().unwrap();
        let (cam, res) = src.run_session(cam, Instant::now, NikonRawStillBody).await;
        assert_eq!(res.unwrap().object_format, 0);
        src.release(cam).await;
    }

    struct PollReprobeBody {
        prime_live_view: bool,
    }

    impl<S: PtpSession> SessionBody<UsbPtpSession<S>, (bool, bool)> for PollReprobeBody {
        async fn run(self, session: &mut UsbPtpSession<S>) -> Result<(bool, bool), CameraError> {
            if self.prime_live_view {
                let _ = session.next_frame().await.unwrap();
            }
            let first = session.poll_events().await.unwrap();
            let second = session.poll_events().await.unwrap();
            Ok((first, second))
        }
    }

    #[tokio::test]
    async fn vendor_source_poll_events_signals_reprobe_on_non_battery_property_changes() {
        let mut canon_battery_only = SimCanonSession::new(SimCanonConfig::default());
        canon_battery_only
            .push_property_changed(canon::prop::BATTERY_LEVEL, u32::from(canon::battery::HALF));
        canon_battery_only.push_request_object_transfer(0xDEAD_0010, 0x3801, 64, "UNSOL.JPG");
        canon_battery_only.hold_events_until_live_view();

        let mut canon_mode_change = SimCanonSession::new(SimCanonConfig::default());
        canon_mode_change.push_property_changed(crate::ptp::DevicePropCode(0xD105), 3);
        canon_mode_change.hold_events_until_live_view();

        let mut nikon_battery_only = SimNikonSession::new(SimNikonConfig::default());
        nikon_battery_only.push_event(nikon::event::CAPTURE_COMPLETE, 1);
        nikon_battery_only.push_event(
            nikon::event::DEVICE_PROP_CHANGED,
            u32::from(nikon::prop::BATTERY_LEVEL.0),
        );

        let mut nikon_mode_change = SimNikonSession::new(SimNikonConfig::default());
        nikon_mode_change.push_event(
            nikon::event::DEVICE_PROP_CHANGED,
            u32::from(nikon::prop::APPLICATION_MODE.0),
        );

        let lv = jpeg(16, 16);
        let mut fuji_battery_only = SimFujifilmSession::new(SimFujifilmConfig {
            live_view_jpeg: lv.clone(),
            ..SimFujifilmConfig::default()
        });
        fuji_battery_only.push_event(Event {
            code: fujifilm::event::CAPTURE_COMPLETE,
            transaction_id: 1,
            params: Vec::new(),
        });
        fuji_battery_only.push_event(Event {
            code: fujifilm::event::DEVICE_PROP_CHANGED,
            transaction_id: 2,
            params: vec![u32::from(fujifilm::prop::BATTERY_LEVEL.0)],
        });
        fuji_battery_only.hold_events_until_live_view();

        let mut fuji_mode_change = SimFujifilmSession::new(SimFujifilmConfig {
            live_view_jpeg: lv,
            ..SimFujifilmConfig::default()
        });
        fuji_mode_change.push_event(Event {
            code: fujifilm::event::DEVICE_PROP_CHANGED,
            transaction_id: 3,
            params: vec![u32::from(fujifilm::prop::CAPTURE_STATE.0)],
        });
        fuji_mode_change.hold_events_until_live_view();

        let mut source = fast_source(vec![
            (UsbVendor::Canon, AnySimSession::Canon(canon_battery_only)),
            (UsbVendor::Canon, AnySimSession::Canon(canon_mode_change)),
            (UsbVendor::Nikon, AnySimSession::Nikon(nikon_battery_only)),
            (UsbVendor::Nikon, AnySimSession::Nikon(nikon_mode_change)),
            (
                UsbVendor::Fujifilm,
                AnySimSession::Fujifilm(fuji_battery_only),
            ),
            (
                UsbVendor::Fujifilm,
                AnySimSession::Fujifilm(fuji_mode_change),
            ),
        ]);

        for (prime_live_view, expected) in [
            (false, (false, false)),
            (false, (true, false)),
            (false, (false, false)),
            (false, (true, false)),
            (true, (false, false)),
            (true, (true, false)),
        ] {
            let cam = source.connect().await.unwrap().unwrap();
            let (cam, res) = source
                .run_session(cam, Instant::now, PollReprobeBody { prime_live_view })
                .await;
            assert_eq!(res.unwrap(), expected);
            source.release(cam).await;
        }
    }

    #[tokio::test]
    async fn usb_ptp_source_enables_mtp_alias_only_when_vid_verified() {
        let mut mtp_canon = SimCanonConfig::default();
        mtp_canon.device_info.vendor_extension_id = 0x0000_0006;
        let mut mtp_nikon = SimNikonConfig::default();
        mtp_nikon.device_info.vendor_extension_id = 0x0000_0006;
        let mut mtp_fuji = SimFujifilmConfig::default();
        mtp_fuji.device_info.vendor_extension_id = u32::MAX;

        let mut source = UsbPtpSource::with_configs(
            TestVendorFactory::with_verified(vec![
                (
                    UsbVendor::Canon,
                    true,
                    AnySimSession::Canon(SimCanonSession::new(mtp_canon.clone())),
                ),
                (
                    UsbVendor::Nikon,
                    true,
                    AnySimSession::Nikon(SimNikonSession::new(mtp_nikon.clone())),
                ),
                (
                    UsbVendor::Fujifilm,
                    true,
                    AnySimSession::Fujifilm(SimFujifilmSession::new(mtp_fuji.clone())),
                ),
                (
                    UsbVendor::Canon,
                    false,
                    AnySimSession::Canon(SimCanonSession::new(mtp_canon)),
                ),
                (
                    UsbVendor::Nikon,
                    false,
                    AnySimSession::Nikon(SimNikonSession::new(mtp_nikon)),
                ),
                (
                    UsbVendor::Fujifilm,
                    false,
                    AnySimSession::Fujifilm(SimFujifilmSession::new(mtp_fuji)),
                ),
            ]),
            SonyConfig::default(),
            CanonConfig::new(Duration::ZERO, Duration::from_millis(50))
                .with_capture_timeout(Duration::from_millis(50)),
            NikonConfig::new(
                Duration::ZERO,
                Duration::from_millis(50),
                Duration::from_millis(50),
            ),
            FujifilmConfig::new(
                Duration::ZERO,
                Duration::from_millis(50),
                Duration::from_millis(50),
            ),
            SessionConfig::default(),
        );

        for expect_ok in [true, true, true, false, false, false] {
            let cam = source.connect().await.unwrap().unwrap();
            assert_eq!(cam.vid_verified(), expect_ok);
            let (cam, res) = source.run_session(cam, Instant::now, WaitReadyOnly).await;
            if expect_ok {
                res.unwrap();
            } else {
                assert!(matches!(res, Err(CameraError::Protocol(_))));
            }
            source.release(cam).await;
        }
    }

    #[tokio::test]
    async fn nikon_poll_events_retries_transient_device_busy_and_maps_exhaustion_to_busy() {
        use std::cell::Cell;
        use std::sync::OnceLock;

        thread_local! {
            static TICKS_MS: Cell<u64> = const { Cell::new(0) };
        }

        fn stepping_clock() -> Instant {
            static BASE: OnceLock<Instant> = OnceLock::new();
            TICKS_MS.with(|ticks| {
                let value = ticks.get();
                ticks.set(value + 10);
                *BASE.get_or_init(Instant::now) + Duration::from_millis(value)
            })
        }

        let busy = || SessionError::Response {
            code: nikon::response::DEVICE_BUSY,
            params: Vec::new(),
        };

        let mut batt_busy = SimNikonSession::new(SimNikonConfig {
            fail_nth: Some((nikon::op::GET_DEVICE_PROP_VALUE, 3, busy())),
            ..SimNikonConfig::default()
        });
        batt_busy.push_event(
            nikon::event::DEVICE_PROP_CHANGED,
            u32::from(nikon::prop::APPLICATION_MODE.0),
        );

        let mut event_busy = SimNikonSession::new(SimNikonConfig {
            fail_nth: Some((nikon::op::GET_EVENT, 1, busy())),
            ..SimNikonConfig::default()
        });
        event_busy.push_event(
            nikon::event::DEVICE_PROP_CHANGED,
            u32::from(nikon::prop::APPLICATION_MODE.0),
        );

        let mut source = fast_source(vec![
            (UsbVendor::Nikon, AnySimSession::Nikon(batt_busy)),
            (UsbVendor::Nikon, AnySimSession::Nikon(event_busy)),
        ]);
        for _ in 0..2 {
            let cam = source.connect().await.unwrap().unwrap();
            let (cam, res) = source
                .run_session(
                    cam,
                    Instant::now,
                    PollReprobeBody {
                        prime_live_view: false,
                    },
                )
                .await;
            assert_eq!(res.unwrap(), (true, false));
            source.release(cam).await;
        }

        TICKS_MS.with(|ticks| ticks.set(0));
        let permanent_busy = SimNikonSession::new(SimNikonConfig {
            fail_operation: Some((nikon::op::GET_EVENT, busy())),
            ..SimNikonConfig::default()
        });
        let mut busy_src = fast_source(vec![(
            UsbVendor::Nikon,
            AnySimSession::Nikon(permanent_busy),
        )]);
        let cam = busy_src.connect().await.unwrap().unwrap();
        let (cam, res) = busy_src
            .run_session(cam, stepping_clock, PollEventsErrBody)
            .await;
        busy_src.release(cam).await;
        assert!(matches!(res, Err(CameraError::Busy)));
    }

    async fn check_empty_still_preserves_session<S: SimControl + 'static>(
        vendor: UsbVendor, direct: S, supervised: S, expected_lv: &[u8],
    ) {
        use crate::detect::ObjectClass;
        use crate::onvif::service::SnapshotSource;
        use crate::supervisor::CameraStatus;
        use crate::supervisor::event_still::EventStillTrigger;

        let mut direct_src = fast_source(vec![(vendor, direct)]);
        let cam = direct_src.connect().await.unwrap().unwrap();
        let (cam, res) = direct_src
            .run_session(cam, Instant::now, CaptureStillErrBody)
            .await;
        let err = res.unwrap_err();
        assert!(matches!(
            err,
            CameraError::StillInvalid("empty still payload")
        ));
        assert!(err.is_non_fatal_still());
        assert_eq!(err.reason(), "still_invalid");
        direct_src.release(cam).await;

        let source = fast_source(vec![(vendor, supervised)]);
        let released = Arc::clone(&source.factory.released);
        let (event_tx, event_rx) = tokio::sync::mpsc::channel(1);
        let (supervisor, control) =
            Supervisor::from_source(source, Duration::from_millis(20)).unwrap();
        let supervisor = supervisor.with_still_snapshots(true).with_event_still(
            event_rx,
            Duration::from_secs(1),
            None,
        );
        let task = tokio::spawn(supervisor.run());

        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(control.status(), CameraStatus::Ready { .. }) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();

        let snap = {
            let ctrl = control.clone();
            tokio::task::spawn_blocking(move || ctrl.snapshot("main"))
                .await
                .unwrap()
                .unwrap()
        };
        assert_eq!(snap, expected_lv);
        assert_eq!(control.counters().snapshots_fallback, 1);
        assert_eq!(control.counters().session_restarts, 0);
        assert!(matches!(control.status(), CameraStatus::Ready { .. }));

        event_tx
            .send(EventStillTrigger {
                event_id: "empty-still".into(),
                class: ObjectClass::Person,
                confidence: 0.9,
                session_gen: 1,
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while control.counters().event_stills_failed < 1 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(control.counters().event_stills_failed, 1);
        assert_eq!(control.counters().event_stills_captured, 0);
        assert_eq!(control.counters().session_restarts, 0);
        assert!(matches!(control.status(), CameraStatus::Ready { .. }));

        control.shutdown();
        let _ = task.await.unwrap();
        drop(event_tx);
        assert_eq!(released.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn empty_canon_and_nikon_stills_map_to_still_invalid_and_preserve_session() {
        let lv = jpeg(16, 16);
        let canon_cfg = SimCanonConfig {
            live_view_jpeg: lv.clone(),
            still_bytes: Vec::new(),
            ..SimCanonConfig::default()
        };
        check_empty_still_preserves_session(
            UsbVendor::Canon,
            SimCanonSession::new(canon_cfg.clone()),
            SimCanonSession::new(canon_cfg),
            &lv,
        )
        .await;

        let nikon_cfg = SimNikonConfig {
            live_view_jpeg: lv.clone(),
            still_bytes: Vec::new(),
            ..SimNikonConfig::default()
        };
        check_empty_still_preserves_session(
            UsbVendor::Nikon,
            SimNikonSession::new(nikon_cfg.clone()),
            SimNikonSession::new(nikon_cfg),
            &lv,
        )
        .await;
    }
}
