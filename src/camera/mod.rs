//! This device's camera, as a stream of JPEGs.
//!
//! Every frame stands alone, so there is nothing to resync after a hiccup and OBS can read it
//! as is.

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple;
pub mod web;
#[cfg(windows)]
#[path = "windows_webcam.rs"]
pub mod webcam;
#[cfg(target_os = "linux")]
#[path = "linux_webcam.rs"]
pub mod webcam;
#[cfg(any(windows, target_os = "linux", test))]
pub mod yuv;

use crate::audio::capture::OnError;
use crate::link::{Lens, Tuning};
use std::sync::{Arc, Mutex};

pub type OnJpeg = Arc<dyn Fn(Vec<u8>) + Send + Sync>;

/// How tall the picture can be. Smaller ones are quicker to squeeze and to send.
pub const HEIGHTS: [u32; 5] = [240, 360, 540, 720, 1080];
/// How many a second it can be asked for.
pub const RATES: [u32; 3] = [30, 60, 120];

/// What to take for white, and roughly how warm that light is in kelvins.
pub const WHITES: [(&str, u32); 5] = [("Auto", 0), ("Daylight", 5200), ("Cloudy", 6500), ("Light bulb", 2900), ("Fluorescent", 4200)];
/// How much of the red, green and blue that came in goes into each of the three that go out.
pub const EFFECTS: [(&str, [[f32; 3]; 3]); 5] = [
    ("None", [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]]),
    ("Black and white", [[0.299, 0.587, 0.114]; 3]),
    ("Warm", [[1.08, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 0.82]]),
    ("Cool", [[0.86, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.1]]),
    ("Vivid", [[1.28, -0.235, -0.046], [-0.12, 1.165, -0.046], [-0.12, -0.235, 1.354]]),
];

/// What the camera that's running can do, once it has said so.
pub static LENS: Mutex<Option<Lens>> = Mutex::new(None);

/// What can change while it's filming. Same units as in [`Tuning`].
#[derive(Clone, Copy, PartialEq)]
pub struct Look {
    pub zoom: u8,
    pub brightness: i8,
    pub focus: u8,
    pub white: u8,
    pub effect: u8,
    pub mirror: bool,
    pub torch: bool,
}

impl From<Tuning> for Look {
    fn from(t: Tuning) -> Look {
        Look { zoom: t.zoom, brightness: t.brightness, focus: t.focus, white: t.white, effect: t.effect, mirror: t.mirror, torch: t.torch }
    }
}

/// A running camera, which stops when it's dropped.
trait Backend: Send {
    fn look(&self, look: Look);
}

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
    backend: Box<dyn Backend>,
    look: Look,
    /// See [`Camera::start`].
    pub settings: (bool, u8, u8),
}

impl Camera {
    /// Which side, `true` being the one facing you, and which of [`HEIGHTS`] and [`RATES`].
    pub fn start(settings: (bool, u8, u8), look: Look, push: OnJpeg, fail: OnError) -> Result<Camera, String> {
        let (front, size, rate) = settings;
        let height = HEIGHTS[size as usize];
        let format = Format { height, quality: if height < 720 { 60 } else { 65 }, rate: RATES[rate as usize] };
        *LENS.lock().unwrap() = None;
        backend(front, format, look, push, fail).map(|backend| Camera { backend, look, settings })
    }

    pub fn look(&mut self, look: Look) {
        if self.look != look {
            self.look = look;
            self.backend.look(look);
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn backend(front: bool, format: Format, look: Look, push: OnJpeg, fail: OnError) -> Result<Box<dyn Backend>, String> {
    apple::start(front, format, look, push, fail)
}

#[cfg(target_os = "android")]
fn backend(front: bool, format: Format, look: Look, push: OnJpeg, fail: OnError) -> Result<Box<dyn Backend>, String> {
    crate::android::look(look);
    crate::android::start_camera(front, format, push, fail)?;
    struct Stop;
    impl Backend for Stop {
        fn look(&self, look: Look) {
            crate::android::look(look);
        }
    }
    impl Drop for Stop {
        fn drop(&mut self) {
            crate::android::stop_camera();
        }
    }
    Ok(Box::new(Stop))
}

#[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "android")))]
fn backend(_: bool, _: Format, _: Look, _: OnJpeg, _: OnError) -> Result<Box<dyn Backend>, String> {
    Err("Sending this computer's camera isn't supported yet.".into())
}
