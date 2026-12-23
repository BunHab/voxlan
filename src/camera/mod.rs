//! This device's camera, as a stream of JPEGs.
//!
//! Every frame stands alone, so there is nothing to resync after a hiccup, OBS can read it as
//! is, and the phone's own hardware does the squeezing.

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple;
pub mod web;

use crate::audio::capture::OnError;
use std::any::Any;
use std::sync::Arc;

/// May block while the network catches up. Frames that arrive meanwhile are dropped.
pub type OnJpeg = Arc<dyn Fn(&[u8]) + Send + Sync>;

pub const SUPPORTED: bool = cfg!(any(target_os = "macos", target_os = "ios", target_os = "android"));
/// Phones have one on each side.
pub const HAS_TWO: bool = cfg!(any(target_os = "ios", target_os = "android"));

/// Films until dropped.
pub struct Camera {
    _backend: Box<dyn Any + Send>,
    pub front: bool,
}

impl Camera {
    pub fn start(front: bool, push: OnJpeg, fail: OnError) -> Result<Camera, String> {
        backend(front, push, fail).map(|b| Camera { _backend: b, front })
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn backend(front: bool, push: OnJpeg, fail: OnError) -> Result<Box<dyn Any + Send>, String> {
    apple::start(front, push, fail)
}

#[cfg(target_os = "android")]
fn backend(front: bool, push: OnJpeg, fail: OnError) -> Result<Box<dyn Any + Send>, String> {
    crate::android::start_camera(front, push, fail)?;
    struct Stop;
    impl Drop for Stop {
        fn drop(&mut self) {
            crate::android::stop_camera();
        }
    }
    Ok(Box::new(Stop))
}

#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
fn backend(_: bool, _: OnJpeg, _: OnError) -> Result<Box<dyn Any + Send>, String> {
    Err("Sending this computer's camera isn't supported yet.".into())
}
