//! This device's camera, as a stream of JPEGs.
//!
//! Every frame stands alone, so there is nothing to resync after a hiccup and OBS can read it
//! as is.

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple;
pub mod web;

use crate::audio::capture::OnError;
use std::any::Any;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;

pub type OnJpeg = Arc<dyn Fn(Vec<u8>) + Send + Sync>;

/// How tall the picture can be. Smaller ones are quicker to squeeze and to send.
pub const HEIGHTS: [u32; 5] = [240, 360, 540, 720, 1080];
/// How many a second it can be asked for.
pub const RATES: [u32; 3] = [30, 60, 120];

/// How many a second the camera really does, or zero if it hasn't said.
pub static RATE_NOW: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy)]
pub struct Format {
    pub height: u32,
    /// Out of 100, which would hardly be squeezed at all.
    pub quality: u32,
    pub rate: u32,
}

pub const SUPPORTED: bool = cfg!(any(target_os = "macos", target_os = "ios", target_os = "android"));
/// Phones have one on each side.
pub const HAS_TWO: bool = cfg!(any(target_os = "ios", target_os = "android"));

/// Films until dropped.
pub struct Camera {
    _backend: Box<dyn Any + Send>,
    /// See [`Camera::start`].
    pub settings: (bool, u8, u8),
}

impl Camera {
    /// Which side, `true` being the one facing you, and which of [`HEIGHTS`] and [`RATES`].
    pub fn start(settings: (bool, u8, u8), push: OnJpeg, fail: OnError) -> Result<Camera, String> {
        let (front, size, rate) = settings;
        let height = HEIGHTS[size as usize];
        let format = Format { height, quality: if height < 720 { 60 } else { 65 }, rate: RATES[rate as usize] };
        RATE_NOW.store(0, std::sync::atomic::Ordering::Relaxed);
        backend(front, format, push, fail).map(|b| Camera { _backend: b, settings })
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn backend(front: bool, format: Format, push: OnJpeg, fail: OnError) -> Result<Box<dyn Any + Send>, String> {
    apple::start(front, format, push, fail)
}

#[cfg(target_os = "android")]
fn backend(front: bool, format: Format, push: OnJpeg, fail: OnError) -> Result<Box<dyn Any + Send>, String> {
    crate::android::start_camera(front, format, push, fail)?;
    struct Stop;
    impl Drop for Stop {
        fn drop(&mut self) {
            crate::android::stop_camera();
        }
    }
    Ok(Box::new(Stop))
}

#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
fn backend(_: bool, _: Format, _: OnJpeg, _: OnError) -> Result<Box<dyn Any + Send>, String> {
    Err("Sending this computer's camera isn't supported yet.".into())
}
