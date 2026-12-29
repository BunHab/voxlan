//! This device's camera, and pictures from the phone's.
//!
//! They travel as H.264, which every phone has a chip for. Where one end can't, it's JPEGs.

#[cfg(any(target_os = "macos", target_os = "ios"))]
mod apple;
#[cfg(any(target_os = "macos", target_os = "ios"))]
#[path = "h264_apple.rs"]
pub mod decode;
#[cfg(windows)]
#[path = "decode_windows.rs"]
pub mod decode;
#[cfg(target_os = "linux")]
#[path = "decode_linux.rs"]
pub mod decode;
#[cfg(target_os = "android")]
#[path = "decode_none.rs"]
pub mod decode;
#[cfg(any(windows, target_os = "linux"))]
mod nv12;
pub mod web;
#[cfg(windows)]
#[path = "windows_webcam.rs"]
pub mod webcam;
#[cfg(target_os = "linux")]
#[path = "linux_webcam.rs"]
pub mod webcam;
#[cfg(not(any(target_os = "macos", target_os = "ios")))]
pub mod yuv;

use crate::audio::capture::OnError;
use crate::link::{Lens, Tuning};
use rune::NativeSurface;
use rune::native_surface::{ByteFrame, Format as Layout};
use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

/// One picture on its way out.
pub enum Shot {
    Jpeg(Vec<u8>),
    /// H.264 with start codes. `key` if it stands alone.
    Video {
        key: bool,
        age_us: u32,
        data: Vec<u8>,
    },
}

pub type OnShot = Arc<dyn Fn(Shot) + Send + Sync>;

/// One picture that came in.
pub enum Picture {
    Jpeg(Vec<u8>),
    Video(decode::Decoded),
}

impl Picture {
    pub fn show(&self, on: &NativeSurface, id: u64) {
        let jpeg = match self {
            Picture::Jpeg(j) => j,
            Picture::Video(d) => return d.show(on, id),
        };
        let limits = rune_jpeg::DecodeLimits { max_width: 4096, max_height: 4096, ..Default::default() };
        if let Ok(d) = rune_jpeg::decode_rgba8(jpeg, limits) {
            let (width, height) = (d.info.width, d.info.height);
            let _ = on.push_bytes(ByteFrame { width, height, format: Layout::Rgbx, color: Default::default(), planes: [d.pixels, vec![]] }, id);
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    pub fn size(&self) -> Option<(u32, u32)> {
        match self {
            Picture::Jpeg(j) => rune_jpeg::decode_info(j, Default::default()).ok().map(|i| (i.width, i.height)),
            Picture::Video(d) => Some(d.planes().size()),
        }
    }

    /// What browsers and OBS take.
    pub fn jpeg(&self) -> Option<Cow<'_, [u8]>> {
        match self {
            Picture::Jpeg(j) => Some(j.into()),
            Picture::Video(d) => d.jpeg().map(Cow::Owned),
        }
    }
}

/// What the computer would like from the encoder.
pub struct Asked {
    bits: AtomicU32,
    fresh: AtomicBool,
}

pub static ASKED: Asked = Asked { bits: AtomicU32::new(4_000_000), fresh: AtomicBool::new(false) };

impl Asked {
    pub fn set_bits(&self, bits: u32) {
        self.bits.store(bits, Relaxed);
    }

    /// The next picture should stand alone.
    pub fn refresh(&self) {
        self.fresh.store(true, Relaxed);
    }

    /// Bits a second, and whether the next picture should stand alone.
    pub fn take(&self) -> (u32, bool) {
        (self.bits.load(Relaxed), self.fresh.swap(false, Relaxed))
    }
}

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
    /// For JPEGs. Out of 100, which would hardly be squeezed at all.
    pub quality: u32,
    pub rate: u32,
    /// Send H.264 if this device can.
    pub video: bool,
}

pub const SUPPORTED: bool = cfg!(any(target_os = "macos", target_os = "ios", target_os = "android"));
/// Phones have one on each side.
pub const HAS_TWO: bool = cfg!(any(target_os = "ios", target_os = "android"));

/// Which side, `true` being the one facing you, which of [`HEIGHTS`] and [`RATES`], and whether
/// the computer takes H.264.
pub type Settings = (bool, u8, u8, bool);

/// Films until dropped.
pub struct Camera {
    backend: Box<dyn Backend>,
    look: Look,
    pub settings: Settings,
}

impl Camera {
    pub fn start(settings: Settings, look: Look, push: OnShot, fail: OnError) -> Result<Camera, String> {
        let (front, size, rate, video) = settings;
        let height = HEIGHTS[size as usize];
        let format = Format { height, quality: if height < 720 { 60 } else { 65 }, rate: RATES[rate as usize], video };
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
fn backend(front: bool, format: Format, look: Look, push: OnShot, fail: OnError) -> Result<Box<dyn Backend>, String> {
    apple::start(front, format, look, push, fail)
}

#[cfg(target_os = "android")]
fn backend(front: bool, format: Format, look: Look, push: OnShot, fail: OnError) -> Result<Box<dyn Backend>, String> {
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
fn backend(_: bool, _: Format, _: Look, _: OnShot, _: OnError) -> Result<Box<dyn Backend>, String> {
    Err("Sending this computer's camera isn't supported yet.".into())
}
