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

/// Longest accepted timeout, backoff, interval, TTL, or deadline duration (one year), bounding
/// configured durations against `Instant` overflow across layers.
pub(crate) const MAX_CONFIGURED_DURATION: std::time::Duration =
    std::time::Duration::from_hours(8760);

/// Find the offset of the first `needle` byte in `bytes` using safe 8-byte SWAR scanning.
#[inline]
pub(crate) fn find_byte(bytes: &[u8], needle: u8) -> Option<usize> {
    const LO: u64 = 0x0101_0101_0101_0101;
    const HI: u64 = 0x8080_8080_8080_8080;
    let splat = u64::from_le_bytes([needle; 8]);
    let (chunks, rem) = bytes.as_chunks::<8>();
    for (idx, chunk) in chunks.iter().enumerate() {
        let x = u64::from_le_bytes(*chunk) ^ splat;
        let mask = x.wrapping_sub(LO) & !x & HI;
        if mask != 0 {
            let lane = usize::try_from(mask.trailing_zeros() >> 3).unwrap_or(0);
            return Some(idx * 8 + lane);
        }
    }
    let base = chunks.len() * 8;
    rem.iter().position(|&b| b == needle).map(|off| base + off)
}

/// Offload blocking `work` onto Tokio's blocking pool while preserving both the caller's current
/// [`tracing::Span`] and thread-local [`tracing::Dispatch`].
pub(crate) fn spawn_blocking_in_span<F, R>(work: F) -> tokio::task::JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let span = tracing::Span::current();
    let dispatch = tracing::dispatcher::get_default(Clone::clone);
    tokio::task::spawn_blocking(move || {
        tracing::dispatcher::with_default(&dispatch, || span.in_scope(work))
    })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::{find_byte, spawn_blocking_in_span};

    #[test]
    fn find_byte_matches_all_positions_and_edge_cases() {
        for (needle, fills) in [
            (0x00_u8, [0x01_u8, 0x7F, 0x80, 0xFE, 0xFF]),
            (0xFF_u8, [0x00_u8, 0x01, 0x7F, 0x80, 0xFE]),
        ] {
            assert_eq!(find_byte(&[], needle), None);

            let other_bytes: Vec<u8> = (0x00_u8..=0xFF).filter(|&b| b != needle).collect();
            assert_eq!(other_bytes.len(), 255);
            assert_eq!(find_byte(&other_bytes, needle), None);

            for fill in fills {
                assert_eq!(find_byte(&[fill; 16], needle), None);
                for pos in 0..8 {
                    let mut buf = [fill; 8];
                    buf[pos] = needle;
                    assert_eq!(find_byte(&buf, needle), Some(pos));
                }
            }

            let fill = fills[0];
            let two_hits = [fill, needle, fill, needle, fill, fill, fill, fill];
            assert_eq!(find_byte(&two_hits, needle), Some(1));

            for pos in 8..24 {
                let mut buf = [fill; 25];
                buf[pos] = needle;
                buf[24] = needle;
                assert_eq!(find_byte(&buf, needle), Some(pos));
            }

            for tail_len in 1..=7 {
                let short_miss = vec![fill; tail_len];
                assert_eq!(find_byte(&short_miss, needle), None);

                for pos in 0..tail_len {
                    let mut short = vec![fill; tail_len];
                    short[pos] = needle;
                    assert_eq!(find_byte(&short, needle), Some(pos));

                    let mut with_prefix = vec![fill; 16 + tail_len];
                    with_prefix[16 + pos] = needle;
                    assert_eq!(find_byte(&with_prefix, needle), Some(16 + pos));
                }
            }
        }
    }

    #[test]
    fn spawn_blocking_in_span_propagates_dispatcher_and_current_span() {
        let logs = crate::supervisor::testing::LogCapture::new();
        let dispatch = logs.dispatch();
        let caller_thread = std::thread::current().id();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let worker_thread = tracing::dispatcher::with_default(&dispatch, || {
            let span = tracing::error_span!("camera", slot = "root-test");
            span.in_scope(|| {
                rt.block_on(async {
                    spawn_blocking_in_span(|| {
                        tracing::warn!(event = "root_blocking_probe");
                        std::thread::current().id()
                    })
                    .await
                    .unwrap()
                })
            })
        });
        assert_ne!(worker_thread, caller_thread);
        let log_text = logs.text();
        assert!(
            log_text.lines().any(|line| {
                line.contains(r#"camera{slot="root-test"}"#)
                    && line.contains(r#"event="root_blocking_probe""#)
            }),
            "{log_text}"
        );
    }

    proptest! {
        #[test]
        fn find_byte_matches_linear_position(
            data in proptest::collection::vec(any::<u8>(), 0..256),
            needle in any::<u8>(),
        ) {
            prop_assert_eq!(find_byte(&data, needle), data.iter().position(|&b| b == needle));
        }
    }
}
