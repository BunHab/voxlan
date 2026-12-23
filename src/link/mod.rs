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

/// 10 ms at 48 kHz. As 16-bit PCM it fits one datagram, so there is no codec to run.
pub const FRAME: usize = 480;
pub const RATE: u32 = 48_000;

/// Receivers answer probes here.
pub const PROBE_PORT: u16 = 47_800;
/// Preferred port for streams. Falls back to any free one, which discovery then reports.
pub const STREAM_PORT: u16 = 47_801;

/// Called from network threads whenever something the UI shows has changed.
pub type Notify = std::sync::Arc<dyn Fn() + Send + Sync>;
