//! Everything that crosses the network.
//!
//! A sender finds a receiver, they shake hands over TCP, and from then on microphone audio goes
//! over UDP (late audio is worthless) while state and camera frames share the TCP connection.

#[cfg(any(target_os = "ios", all(test, target_os = "macos")))]
mod bonjour;
pub mod discovery;
pub mod host;
pub mod secure;
pub mod sender;

use crate::audio::denoise::STRONGEST;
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

/// How the phone treats its microphone. Either end can change it, and the phone remembers.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tuning {
    pub boost_db: i8,
    /// How hard to take out noise, from 0 (not at all) to [`STRONGEST`].
    pub denoise: u8,
}

impl Tuning {
    /// Within reason, whatever the other end says.
    pub fn limited(self) -> Tuning {
        Tuning { boost_db: self.boost_db.clamp(-12, 36), denoise: self.denoise.min(STRONGEST) }
    }
}

/// Called from network threads whenever something the UI shows has changed.
pub type Notify = std::sync::Arc<dyn Fn() + Send + Sync>;
