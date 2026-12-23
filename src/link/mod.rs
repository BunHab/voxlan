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

pub const RATE: u32 = 48_000;
/// Sound waits this long to fill a packet, so it's short.
pub const FRAME_MS: u64 = 5;
/// As 16-bit PCM it fits one datagram, so there is no codec to run.
pub const FRAME: usize = RATE as usize / 1000 * FRAME_MS as usize;

/// Receivers answer probes here.
pub const PROBE_PORT: u16 = 47_800;
/// Preferred port for streams. Falls back to any free one, which discovery then reports.
pub const STREAM_PORT: u16 = 47_801;

/// Called from network threads whenever something the UI shows has changed.
pub type Notify = std::sync::Arc<dyn Fn() + Send + Sync>;
