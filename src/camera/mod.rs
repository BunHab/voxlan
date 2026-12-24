//! This device's camera, as a stream of JPEGs.
//!
//! Every frame stands alone, so there is nothing to resync after a hiccup and OBS can read it
//! as is.

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple;
pub mod turn;
pub mod web;

use crate::audio::capture::OnError;
use std::any::Any;
use std::sync::Arc;

pub type OnJpeg = Arc<dyn Fn(Vec<u8>) + Send + Sync>;

/// How tall the picture is and how hard to squeeze it, 100 being hardly. Smaller ones are quicker
/// to squeeze and to send.
pub const QUALITIES: [(u32, u32); 3] = [(360, 55), (540, 60), (720, 65)];

pub const SUPPORTED: bool = cfg!(any(target_os = "macos", target_os = "ios", target_os = "android"));
/// Phones have one on each side.
pub const HAS_TWO: bool = cfg!(any(target_os = "ios", target_os = "android"));

/// Films until dropped.
pub struct Camera {
    _backend: Box<dyn Any + Send>,
    /// See [`Camera::start`].
    pub settings: (bool, u8),
}

impl Camera {
    /// Which side, `true` being the one facing you, and which of [`QUALITIES`].
    pub fn start(settings: (bool, u8), push: OnJpeg, fail: OnError) -> Result<Camera, String> {
        let (front, quality) = settings;
        backend(front, QUALITIES[quality as usize], push, fail).map(|b| Camera { _backend: b, settings })
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn backend(front: bool, quality: (u32, u32), push: OnJpeg, fail: OnError) -> Result<Box<dyn Any + Send>, String> {
    apple::start(front, quality, push, fail)
}

#[cfg(target_os = "android")]
fn backend(front: bool, quality: (u32, u32), push: OnJpeg, fail: OnError) -> Result<Box<dyn Any + Send>, String> {
    crate::android::start_camera(front, quality, push, fail)?;
    struct Stop;
    impl Drop for Stop {
        fn drop(&mut self) {
            crate::android::stop_camera();
        }
    }
    Ok(Box::new(Stop))
}

#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
fn backend(_: bool, _: (u32, u32), _: OnJpeg, _: OnError) -> Result<Box<dyn Any + Send>, String> {
    Err("Sending this computer's camera isn't supported yet.".into())
}
