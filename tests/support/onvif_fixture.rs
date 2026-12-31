//! Shared synthetic ONVIF `DeviceModel` fixture for default-feature tests and benches.

use tethercam::onvif::model::{
    DeviceDescription, DeviceModel, H264Profile, ModelError, NetworkInterface, StreamProfile,
    VideoCodec,
};

/// Build the synthetic ONVIF `DeviceModel` matching the golden test fixtures.
///
/// # Errors
///
/// Returns [`ModelError`] only if the synthetic constants violate [`DeviceModel::new`].
pub(crate) fn example_model() -> Result<DeviceModel, ModelError> {
    let profile = |token: &str, codec, width, height, path: &str| StreamProfile {
        name: token.to_owned(),
        token: token.to_owned(),
        codec,
        width,
        height,
        frame_rate: 15,
        bitrate_kbps: 2048,
        rtsp_path: path.to_owned(),
    };
    let device = DeviceDescription {
        manufacturer: "Example Maker".to_owned(),
        model: "EX-1".to_owned(),
        firmware_version: "1.0.0".to_owned(),
        serial_number: "SN0000".to_owned(),
        hardware_id: "HW-1".to_owned(),
        hostname: "example-cam".to_owned(),
        interface: NetworkInterface {
            name: "eth0".to_owned(),
            hw_address: "02:00:00:00:00:01".to_owned(),
        },
    };
    let profiles = vec![
        profile(
            "main",
            VideoCodec::H264(H264Profile::Main),
            1024,
            680,
            "/live/main",
        ),
        profile("mjpeg", VideoCodec::Jpeg, 1024, 680, "/live/mjpeg"),
    ];
    DeviceModel::new(device, profiles, 8554)
}
