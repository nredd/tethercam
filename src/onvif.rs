//! ONVIF endpoint: Device and Media services, WS-Security and a small HTTP server.
//!
//! WS-Discovery is the separate [`discovery`] submodule.
//!
//! The layers, bottom to top:
//!
//! - [`time`]: injectable [`time::Clock`], `xs:dateTime` parsing and formatting
//! - [`soap`]: bounded, namespace-aware SOAP 1.2 envelope parser and response builders. DTDs
//!   (and therefore entity declarations) are rejected outright
//! - [`auth`]: WS-Security `UsernameToken` digest with a nonce replay cache and a bounded
//!   clock-skew window, HTTP Digest as the alternative, constant-time comparison
//! - [`model`]: the device and stream description the caller passes in. Nothing
//!   camera-specific is hardcoded in this module tree
//! - [`device`], [`media`], optional [`events`], [`ptz`], and [`imaging`]: the service handlers
//!   and protocol parsers/builders
//! - [`service`]: [`service::OnvifService`], the transport-independent request router
//! - [`http`]: bounded HTTP/1.1 request parser and a threaded loopback-testable server
//!
//! # Calls implemented
//!
//! Device service (`/onvif/device_service`):
//! - `GetSystemDateAndTime` (pre-auth)
//! - `GetCapabilities` (pre-auth), `GetServices` (pre-auth)
//! - `GetServiceCapabilities`
//! - `GetDeviceInformation`, `GetScopes`, `GetNetworkInterfaces`, `GetHostname`
//!
//! Media service (`/onvif/media_service`):
//! - `GetServiceCapabilities`
//! - `GetProfiles`, `GetProfile`
//! - `GetVideoSources`
//! - `GetVideoSourceConfigurations`, `GetVideoSourceConfiguration`
//! - `GetVideoEncoderConfigurations`, `GetVideoEncoderConfiguration`
//! - `GetStreamUri`, `GetSnapshotUri`
//! - `GetAudioSources`, `GetAudioEncoderConfigurations`, `GetMetadataConfigurations`: always
//!   empty, the device has no audio or metadata
//!
//! Optional Events / `PullPoint` service (`/onvif/events_service` and
//! `/onvif/events_subscription/<token>`, disabled by default and enabled via
//! [`service::OnvifService::with_events`]):
//! - `GetServiceCapabilities`, `GetEventProperties`, `CreatePullPointSubscription`,
//!   `SetSynchronizationPoint`
//! - `PullMessages`, `Renew`, `Unsubscribe`, `SetSynchronizationPoint` (per subscription)
//!
//! Optional PTZ service (`/onvif/ptz_service`, `http://www.onvif.org/ver20/ptz/wsdl`,
//! disabled by default and enabled via [`service::OnvifService::with_ptz`] when supported):
//! - `GetServiceCapabilities`, `GetConfigurations`, `GetConfiguration`,
//!   `GetConfigurationOptions`, `GetNodes`, `GetNode`, `GetStatus`
//! - `AbsoluteMove`, `RelativeMove`, `ContinuousMove`, `Stop`
//! - `GetPresets`, `SetPreset`, `GotoPreset`, `RemovePreset`
//!
//! Optional Imaging service (`/onvif/imaging_service`,
//! `http://www.onvif.org/ver20/imaging/wsdl`, disabled by default and enabled via
//! [`service::OnvifService::with_imaging`] when supported):
//! - `GetServiceCapabilities`, `GetImagingSettings`, `SetImagingSettings`, `GetOptions`,
//!   `GetStatus`
//!
//! Snapshot endpoint: `GET /onvif/snapshot/{profile token}`, HTTP Digest only, served from a
//! caller-supplied [`service::SnapshotSource`].
//!
//! # Where the call list comes from
//!
//! The Home Assistant ONVIF integration (`homeassistant/components/onvif/device.py`, built on
//! `python-onvif-zeep`) makes these calls during setup: `GetServices` with a `GetCapabilities`
//! fallback, `GetSystemDateAndTime`, `GetDeviceInformation`, `GetNetworkInterfaces` (the
//! hardware address becomes the unique id), the Media `GetServiceCapabilities`, `GetProfiles`
//! and `GetStreamUri`. UniFi Protect is closed source. Its documented behavior (the
//! [help article](https://help.ui.com/hc/en-us/articles/26301104828439-Third-Party-Cameras-in-UniFi-Protect))
//! is: authentication `Digest & ws-username token`, a correct device clock (so
//! `GetSystemDateAndTime` is pre-auth and accurate), discovery of the highest and lowest quality
//! streams (so `GetProfiles` / `GetVideoEncoderConfigurations` must carry resolution and bitrate
//! per profile; supply two profiles of different quality) and optional PTZ and audio (not
//! advertised). Its call list is not published, so beyond that it is taken from the ONVIF
//! Profile S / T mandatory media calls plus the common adoption probes (`GetScopes`,
//! `GetHostname`, `GetVideoSources`, `GetVideoSourceConfigurations`,
//! `GetVideoEncoderConfigurations`, `GetSnapshotUri`). PTZ, Imaging, and Events services are
//! opt-in (enabled via [`service::OnvifService::with_ptz`],
//! [`service::OnvifService::with_imaging`], and [`service::OnvifService::with_events`]), so
//! well-behaved clients only call them when advertised in `GetCapabilities`/`GetServices`.
//!
//! # Security
//!
//! Everything except the three pre-auth calls requires WS-Security or HTTP Digest. Plaintext
//! `PasswordText` is refused. Authentication failures are indistinguishable on the wire (the
//! variant is only visible to in-process callers and tests). Credentials never appear in
//! `Debug` output, responses or stream URIs.
//!
//! References:
//! - [ONVIF Core Specification](https://www.onvif.org/specs/core/ONVIF-Core-Specification.pdf)
//! - [ONVIF Media Service Specification](https://www.onvif.org/specs/srv/media/ONVIF-Media-Service-Spec.pdf)
//! - [ONVIF PTZ Service Specification](https://www.onvif.org/specs/srv/ptz/ONVIF-PTZ-Service-Spec.pdf)
//! - [ONVIF Imaging Service Specification](https://www.onvif.org/specs/srv/img/ONVIF-Imaging-Service-Spec.pdf)
//! - [WS-Security UsernameToken Profile 1.1](https://docs.oasis-open.org/wss/v1.1/wss-v1.1-spec-os-UsernameTokenProfile.pdf)
//! - [SOAP 1.2 Part 1](https://www.w3.org/TR/soap12-part1/)
//! - [HTTP Digest, RFC 7616 / RFC 2617](https://www.rfc-editor.org/rfc/rfc7616)

pub mod auth;
pub mod device;
pub mod discovery;
pub mod events;
mod host;
pub mod http;
pub mod imaging;
pub mod media;
pub mod model;
pub mod ptz;
pub mod service;
pub mod soap;
pub mod time;
pub(crate) mod xml;

#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use rustix::event::Timespec;

/// Upper bound on a single `poll(2)` timeout (24 h) so large [`Duration`] values stay within
/// every Unix `poll(2)` implementation's representable range (including macOS `c_int` ms).
#[cfg(unix)]
const MAX_POLL_DURATION: Duration = Duration::from_hours(24);

/// Convert `duration` into a [`Timespec`] for `poll(2)`, clamping to [`MAX_POLL_DURATION`].
#[cfg(unix)]
pub(crate) fn duration_to_timespec(duration: Duration) -> Timespec {
    let clamped = duration.min(MAX_POLL_DURATION);
    Timespec {
        tv_sec: clamped.as_secs().cast_signed(),
        tv_nsec: clamped.subsec_nanos().cast_signed().into(),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn duration_to_timespec_preserves_sub_limit_and_clamps_overflow() {
        let normal = duration_to_timespec(Duration::new(12, 345_678_901));
        assert_eq!(normal.tv_sec, 12);
        assert_eq!(normal.tv_nsec, 345_678_901);
        for over in [
            Duration::from_secs(86_401),
            Duration::from_hours(35 * 24),
            Duration::MAX,
        ] {
            let clamped = duration_to_timespec(over);
            assert_eq!(clamped.tv_sec, 86_400);
            assert_eq!(clamped.tv_nsec, 0);
        }
    }
}
