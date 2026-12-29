//! Everything that crosses the network.
//!
//! A sender finds a receiver, they shake hands over TCP, and from then on microphone audio goes
//! over UDP (late audio is worthless), and so does the camera, see [`film`]. The rest, and JPEGs
//! for computers that need them, share the TCP connection.

#[cfg(any(target_os = "ios", all(test, target_os = "macos")))]
mod bonjour;
pub mod discovery;
pub mod film;
pub mod host;
pub mod secure;
pub mod sender;
#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub mod usb;

use crate::audio::denoise::STRONGEST;
use crate::camera::{EFFECTS, HEIGHTS, RATES, WHITES};
use serde::{Deserialize, Serialize};

pub const RATE: u32 = 48_000;
/// Sound waits this long to fill a packet, so it's short.
pub const FRAME_MS: u64 = 5;
/// As 16-bit PCM it fits one datagram, so there is no codec to run.
pub const FRAME: usize = RATE as usize / 1000 * FRAME_MS as usize;

/// Receivers answer probes here.
pub const PROBE_PORT: u16 = 47_800;
/// Preferred port for streams. Falls back to any free one, which discovery then reports.
pub const STREAM_PORT: u16 = 47_801;
/// Where a phone on a USB cable finds the computer, on its own loopback. See [`usb`].
pub const CABLE_PORT: u16 = 47_803;

/// How full the phone is.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Battery {
    pub percent: u8,
    pub charging: bool,
}

impl Battery {
    /// Someone should plug it in.
    pub fn low(self) -> bool {
        self.percent <= 15 && !self.charging
    }
}

/// How the phone treats its microphone and camera. Either end can change it, and the phone remembers.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tuning {
    pub boost_db: i8,
    /// How hard to take out noise, from 0 (not at all) to [`STRONGEST`].
    pub denoise: u8,
    /// Keep the voice about as loud however far away it is. The boost comes on top.
    pub level: bool,
    /// Which of [`HEIGHTS`] to film in.
    pub size: u8,
    /// Which of [`RATES`] to film at.
    pub rate: u8,
    /// In tenths, so 10 is the main lens as it is.
    pub zoom: u8,
    /// In thirds of a stop.
    pub brightness: i8,
    /// Zero is automatic, then from as near as it goes (1) to [`FARTHEST`].
    pub focus: u8,
    /// Which of [`WHITES`].
    pub white: u8,
    /// Which of [`EFFECTS`].
    pub effect: u8,
    pub mirror: bool,
    pub torch: bool,
}

pub const FARTHEST: u8 = 11;

/// What the camera that's filming can do.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Lens {
    /// The most pictures a second, up to what was asked for.
    pub rate: u8,
    /// How far out and in it goes, in tenths.
    pub zoom: (u8, u8),
    pub brightness: bool,
    pub focus: bool,
    pub white: bool,
    pub torch: bool,
}

impl Default for Tuning {
    fn default() -> Tuning {
        Tuning { boost_db: 0, denoise: 0, level: false, size: 3, rate: 1, zoom: 10, brightness: 0, focus: 0, white: 0, effect: 0, mirror: false, torch: false }
    }
}

impl Tuning {
    /// Within reason, whatever the other end says.
    pub fn limited(self) -> Tuning {
        Tuning {
            boost_db: self.boost_db.clamp(-12, 36),
            denoise: self.denoise.min(STRONGEST),
            size: self.size.min(HEIGHTS.len() as u8 - 1),
            rate: self.rate.min(RATES.len() as u8 - 1),
            zoom: self.zoom.clamp(1, 100),
            brightness: self.brightness.clamp(-6, 6),
            focus: self.focus.min(FARTHEST),
            white: self.white.min(WHITES.len() as u8 - 1),
            effect: self.effect.min(EFFECTS.len() as u8 - 1),
            ..self
        }
    }
}

/// How looking for phones on a USB cable is going.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Cable {
    #[default]
    Off,
    /// Fetching adb, since this computer didn't have it.
    Fetching,
    /// No phone that lets us in, as far as adb can tell.
    Waiting,
    /// There's one, but it wants to be asked first.
    Locked,
    Ready,
    Trouble(String),
}

/// Called from network threads whenever something the UI shows has changed.
pub type Notify = std::sync::Arc<dyn Fn() + Send + Sync>;
