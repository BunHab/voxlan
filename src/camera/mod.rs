//! This device's camera pipeline: capture, hardware encoding, pacing, fan-out feed, and local
//! web streaming for OBS.

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple;
pub mod codec;
pub mod decode;
pub mod feed;
pub mod pipeline;
pub mod web;

use crate::audio::capture::OnError;
use crate::link::transport::LinkProfile;
use codec::{CODEC_H264, CODEC_MJPEG, EncodedFrame, VideoCodec, target_bitrate_bps};
use std::sync::Arc;
use std::sync::atomic::AtomicU32;

pub type OnFrame = Arc<dyn Fn(EncodedFrame) + Send + Sync>;

/// How tall the picture can be. Smaller ones are quicker to squeeze and to send.
pub const HEIGHTS: [u32; 5] = [240, 360, 540, 720, 1080];
/// How many a second it can be asked for.
pub const RATES: [u32; 3] = [30, 60, 120];

/// How many a second the camera really does, or zero if it hasn't said.
pub static RATE_NOW: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Format {
    pub height: u32,
    /// Out of 100 for MJPEG fallback.
    pub quality: u32,
    pub rate: u32,
    pub codec: VideoCodec,
    /// Initial target bitrate in bits per second (used for H.264).
    pub bitrate_bps: u32,
}

/// Video codecs this device can **encode** when acting as a sender.
pub const ENCODE_CODECS: u8 = if cfg!(any(target_os = "macos", target_os = "ios", target_os = "android")) { CODEC_MJPEG | CODEC_H264 } else { CODEC_MJPEG };

/// Video codecs this device can **decode** when acting as a receiver.
pub const DECODE_CODECS: u8 = if cfg!(any(target_os = "macos", windows)) { CODEC_MJPEG | CODEC_H264 } else { CODEC_MJPEG };

pub const SUPPORTED: bool = cfg!(any(target_os = "macos", target_os = "ios", target_os = "android"));
/// Phones have one on each side.
pub const HAS_TWO: bool = cfg!(any(target_os = "ios", target_os = "android"));

/// Thread-safe handle allowing network threads to request keyframes or adapt bitrate live
/// without holding any camera capture locks.
pub trait CameraControl: Send + Sync {
    fn request_keyframe(&self) {}
    fn set_bitrate(&self, _bps: u32) {}
}

/// Control handle implemented by each platform camera backend so the video pacer can request
/// keyframes or adapt encoder bitrate live without restarting capture.
pub trait CameraBackend: Send {
    fn control(&self) -> Arc<dyn CameraControl>;
}

/// Complete camera settings key used by [`crate::engine`] to detect when capture must restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CameraSettings {
    pub front: bool,
    pub size: u8,
    pub rate: u8,
    pub codec: VideoCodec,
}

/// Films until dropped.
pub struct Camera {
    backend: Box<dyn CameraBackend>,
    pub settings: CameraSettings,
}

impl Camera {
    /// Starts capturing with the requested camera side, resolution index, rate index, codec, and
    /// transport profile.
    pub fn start(settings: CameraSettings, profile: LinkProfile, push: OnFrame, fail: OnError) -> Result<Camera, String> {
        let height = HEIGHTS[settings.size as usize];
        let rate = RATES[settings.rate as usize];
        let format =
            Format { height, quality: if height < 720 { 65 } else { 70 }, rate, codec: settings.codec, bitrate_bps: target_bitrate_bps(height, rate, profile) };
        RATE_NOW.store(0, std::sync::atomic::Ordering::Relaxed);
        backend(settings.front, format, push, fail).map(|backend| Camera { backend, settings })
    }

    /// Returns a thread-safe handle for live keyframe requests and bitrate updates.
    pub fn control(&self) -> Arc<dyn CameraControl> {
        self.backend.control()
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn backend(front: bool, format: Format, push: OnFrame, fail: OnError) -> Result<Box<dyn CameraBackend>, String> {
    apple::start(front, format, push, fail)
}

#[cfg(target_os = "android")]
fn backend(front: bool, format: Format, push: OnFrame, fail: OnError) -> Result<Box<dyn CameraBackend>, String> {
    crate::android::start_camera(front, format, push, fail)?;
    struct AndroidControl;
    impl CameraControl for AndroidControl {
        fn request_keyframe(&self) {
            crate::android::request_keyframe();
        }
        fn set_bitrate(&self, bps: u32) {
            crate::android::set_camera_bitrate(bps);
        }
    }
    struct AndroidCamera;
    impl CameraBackend for AndroidCamera {
        fn control(&self) -> Arc<dyn CameraControl> {
            Arc::new(AndroidControl)
        }
    }
    impl Drop for AndroidCamera {
        fn drop(&mut self) {
            crate::android::stop_camera();
        }
    }
    Ok(Box::new(AndroidCamera))
}

#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
fn backend(_: bool, _: Format, _: OnFrame, _: OnError) -> Result<Box<dyn CameraBackend>, String> {
    Err("Sending this computer's camera isn't supported yet.".into())
}
