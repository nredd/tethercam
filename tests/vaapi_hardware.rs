//! Hardware integration tests for the opt-in `hw-vaapi` H.264 encoder backend.
//!
//! Run manually on a Linux host with a VA-API render node:
//! `cargo test --features hw-vaapi --test vaapi_hardware -- --ignored`
//!
//! References:
//! - [VA-API Specification](https://intel.github.io/libva/)
//! - [RTP payload for H.264, RFC 6184](https://www.rfc-editor.org/rfc/rfc6184)
//! - [`nredd/kodecs`](https://github.com/nredd/kodecs)

#![cfg(all(feature = "hw-vaapi", target_os = "linux"))]

use std::io::Write;
use std::process::{Command, Stdio};

use tethercam::media::annexb::{NAL_PPS, NAL_SPS, nal_unit_type, nal_units};
use tethercam::media::{
    Encoder, EncoderConfig, EncoderPreference, I420Frame, Profile, VaapiH264Encoder,
    configure_encoder,
};

fn test_frame(width: u32, height: u32, seed: u8) -> I420Frame {
    let mut frame = I420Frame::new(width, height).expect("valid frame");
    let (y, u, v) = frame.planes_mut();
    for (idx, px) in y.iter_mut().enumerate() {
        let shift = u8::try_from(idx % 64).unwrap_or(0);
        *px = 16_u8.saturating_add(seed.wrapping_add(shift) % 210);
    }
    u.fill(112_u8.saturating_add(seed % 20));
    v.fill(144_u8.saturating_sub(seed % 20));
    frame
}

fn config_for(width: u32, height: u32) -> EncoderConfig {
    EncoderConfig {
        width,
        height,
        fps: 15,
        bitrate_bps: 3_000_000,
        keyframe_interval: 30,
        // Match production `pipeline::validate_first`: VA-API always emits H.264 Main.
        profile: Profile::Baseline,
    }
}

fn assert_idr_parameter_sets_match(encoder: &impl Encoder, au: &[u8]) {
    let sps = nal_units(au).find(|nal| nal_unit_type(nal) == Some(NAL_SPS));
    let pps = nal_units(au).find(|nal| nal_unit_type(nal) == Some(NAL_PPS));
    assert_eq!(sps, Some(encoder.sps()), "IDR SPS must match encoder.sps()");
    assert_eq!(pps, Some(encoder.pps()), "IDR PPS must match encoder.pps()");
}

fn maybe_verify_with_ffmpeg(stream: &[u8]) {
    let Ok(mut child) = Command::new("ffmpeg")
        .args([
            "-v", "error", "-xerror", "-f", "h264", "-i", "pipe:0", "-f", "null", "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
    else {
        return;
    };
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(stream).expect("write h264 to ffmpeg");
    }
    let output = child.wait_with_output().expect("wait for ffmpeg");
    assert!(
        output.status.success(),
        "ffmpeg rejected VA-API H.264 stream: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[ignore = "requires a Linux VA-API render node"]
fn vaapi_encodes_1024x680_and_1080p_with_matching_sps_pps() {
    for (width, height) in [(1024, 680), (1920, 1080)] {
        let mut encoder =
            VaapiH264Encoder::configure(config_for(width, height)).expect("open VA-API encoder");
        assert_eq!(encoder.config().profile, Profile::Main);
        assert_eq!(nal_unit_type(encoder.sps()), Some(NAL_SPS));
        assert_eq!(nal_unit_type(encoder.pps()), Some(NAL_PPS));

        let mut au = Vec::new();
        let mut bitstream = Vec::new();
        let mut idrs = 0_u32;

        for idx in 0..30_u8 {
            if idx == 15 {
                encoder.force_keyframe();
            }
            let frame = test_frame(width, height, idx);
            let info = encoder.encode(&frame, &mut au).expect("encode frame");
            assert_ne!(au, [] as [u8; 0]);
            if idx == 0 || idx == 15 {
                assert!(info.keyframe, "frame {idx} must be IDR");
            }
            if info.keyframe {
                idrs += 1;
                assert_idr_parameter_sets_match(&encoder, &au);
            }
            bitstream.extend_from_slice(&au);
        }

        assert!(idrs >= 2, "expected at least 2 IDRs, got {idrs}");
        maybe_verify_with_ffmpeg(&bitstream);
    }
}

#[test]
#[ignore = "requires a Linux VA-API render node"]
fn configure_encoder_auto_and_explicit_vaapi() {
    for preference in [EncoderPreference::Auto, EncoderPreference::Vaapi] {
        let mut encoder =
            configure_encoder(config_for(1280, 720), preference, None).expect("configure VA-API");
        assert_eq!(encoder.backend_name(), "vaapi");
        assert_eq!(encoder.config().profile, Profile::Main);
        let mut au = Vec::new();
        let info = encoder
            .encode(&test_frame(1280, 720, 1), &mut au)
            .expect("encode frame");
        assert!(info.keyframe);
        assert_idr_parameter_sets_match(&encoder, &au);
    }
}

#[test]
#[ignore = "requires a Linux VA-API render node"]
fn vaapi_live_resolution_reconfigure() {
    let mut au = Vec::new();

    let mut enc_720 = configure_encoder(config_for(1280, 720), EncoderPreference::Vaapi, None)
        .expect("open 720p VA-API encoder");
    assert_eq!(enc_720.backend_name(), "vaapi");
    assert_eq!(enc_720.config().profile, Profile::Main);
    let first = enc_720
        .encode(&test_frame(1280, 720, 0), &mut au)
        .expect("encode 720p");
    assert!(first.keyframe);
    assert_idr_parameter_sets_match(&enc_720, &au);
    drop(enc_720);

    let mut enc_1080 = configure_encoder(config_for(1920, 1080), EncoderPreference::Vaapi, None)
        .expect("open 1080p VA-API encoder");
    assert_eq!(enc_1080.backend_name(), "vaapi");
    assert_eq!(enc_1080.config().profile, Profile::Main);
    let second = enc_1080
        .encode(&test_frame(1920, 1080, 2), &mut au)
        .expect("encode 1080p");
    assert!(second.keyframe);
    assert_idr_parameter_sets_match(&enc_1080, &au);
}
