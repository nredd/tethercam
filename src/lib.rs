//! `tethercam` turns a USB-tethered Sony, Canon, Nikon, Fujifilm, or UVC camera into an
//! ONVIF/RTSP network camera.
//!
//! Supported cameras are driven over USB using vendor PTP extensions or Linux V4L2/UVC. Their
//! live view is re-served as authenticated RTSP behind an ONVIF endpoint, so NVRs such as UniFi
//! Protect and hubs such as Home Assistant can adopt them like any other IP camera.
//!
//! The crate is one library plus the default application binary. Off-by-default `test-support`
//! exposes reusable verification infrastructure; `repo-tools` adds a developer utility without
//! changing normal startup or `cargo run` selection. Runtime layers are modules, bottom to top:
//!
//! - [`ptp`]: transport-independent PTP wire format
//! - [`transport`]: USB, Linux V4L2, and simulated transports
//! - [`sony`]: Sony SDIO vendor extension
//! - [`canon`]: Canon EOS vendor PTP extension
//! - [`fujifilm`]: Fujifilm X-series vendor PTP extension
//! - [`nikon`]: Nikon vendor PTP extension
//! - [`media`]: frame pacing, JPEG decode, H.264 encode
//! - [`detect`]: local object detection core (types, preprocessing, NMS, lifecycle, fake detector,
//!   pure-Rust MQTT 3.1.1 HA event client, and optional `detect-onnx` `rten` detector)
//! - [`rtp`] and [`rtsp`]: packetizers and the RTSP server
//! - [`onvif`]: discovery, Device and Media services
//! - [`config`], [`supervisor`], [`service`]: configuration, camera lifecycle, installation
//! - [`cli`]: the binary's entry point logic
//!
//! See `docs/architecture.md` in the repository for the full layer plan.
//!
//! References:
//! - [PTP, ISO 15740](https://www.iso.org/standard/63602.html)
//! - [USB Still Image Capture Device class](https://www.usb.org/document-library/still-image-capture-device-definition-10-and-errata-16-mar-2007)

mod bounded_file;
pub mod canon;
pub mod cli;
pub mod config;
pub mod detect;
pub mod fujifilm;
pub mod media;
pub mod nikon;
pub mod onvif;
pub mod ptp;
pub mod rtp;
pub mod rtsp;
mod secret;
pub mod service;
pub mod sony;
pub mod supervisor;
#[cfg(test)]
mod test_ports;
#[cfg(feature = "test-support")]
pub mod test_support;
pub mod transport;
