//! Transport abstractions separating how bytes move from what voxlan says over them.
//!
//! Today connections travel over LAN (TCP + UDP datagrams). Keeping stream, datagram, and link
//! characteristics behind these traits lets a wired transport (USB via ADB, usbmuxd, or direct
//! Ethernet) plug straight into [`super::host::Host`] and [`super::sender::Sender`] without
//! touching encryption, pairing, audio mixing, or video codecs.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::time::{Duration, Instant};

use super::STREAM_PORT;

/// What kind of physical path carries a connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportKind {
    /// Wi-Fi or local network: shared medium, variable RTT, jitter.
    Lan,
    /// Direct cable (USB / ADB / usbmuxd / Thunderbolt): sub-millisecond RTT, high sustained
    /// throughput, and often stream-only (no separate UDP socket).
    Wired,
}

/// Tuning knobs derived from the underlying transport so video pacing, bitrate, and buffers adapt
/// automatically between Wi-Fi and future wired links.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LinkProfile {
    pub kind: TransportKind,
    /// Preferred OS send buffer size in bytes (shallow on Wi-Fi to avoid bufferbloat).
    pub send_buffer: usize,
    /// Target maximum in-flight window in milliseconds for video pacing.
    pub target_inflight_ms: u32,
    /// Minimum and maximum frames allowed in flight simultaneously.
    pub min_inflight: u32,
    pub max_inflight: u32,
    /// Multiplier applied to nominal video bitrate (1.0 on Wi-Fi, higher on wired).
    pub bitrate_scale: f32,
    /// Whether an unreliable low-latency datagram path (UDP) is available alongside the stream.
    /// When `false`, audio transparently rides the encrypted stream instead.
    pub has_datagrams: bool,
}

impl LinkProfile {
    pub const fn for_kind(kind: TransportKind) -> LinkProfile {
        match kind {
            TransportKind::Lan => LinkProfile {
                kind,
                send_buffer: 512 * 1024,
                target_inflight_ms: 80,
                min_inflight: 2,
                max_inflight: 12,
                bitrate_scale: 1.0,
                has_datagrams: true,
            },
            TransportKind::Wired => LinkProfile {
                kind,
                send_buffer: 2 * 1024 * 1024,
                target_inflight_ms: 20,
                min_inflight: 2,
                max_inflight: 16,
                bitrate_scale: 2.0,
                has_datagrams: false,
            },
        }
    }

    /// Maximum frames permitted in flight at the given frame rate.
    pub fn inflight_limit(&self, fps: u32) -> u32 {
        let by_time = (fps.saturating_mul(self.target_inflight_ms) / 1000).max(self.min_inflight);
        by_time.clamp(self.min_inflight, self.max_inflight)
    }
}

/// A full-duplex reliable byte stream carrying the Noise handshake, control messages, video
/// frames, and (on stream-only wired transports) audio frames.
pub trait ByteStream: Read + Write + Send + 'static {
    /// Splits off a second handle to the same underlying stream so one thread can read while
    /// another writes without blocking each other.
    fn try_clone_stream(&self) -> io::Result<Box<dyn ByteStream>>;
    fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()>;
    fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()>;
    fn shutdown_both(&self) -> io::Result<()>;
}

impl ByteStream for TcpStream {
    fn try_clone_stream(&self) -> io::Result<Box<dyn ByteStream>> {
        Ok(Box::new(self.try_clone()?))
    }

    fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        TcpStream::set_read_timeout(self, dur)
    }

    fn set_write_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        TcpStream::set_write_timeout(self, dur)
    }

    fn shutdown_both(&self) -> io::Result<()> {
        self.shutdown(std::net::Shutdown::Both)
    }
}

/// Optional unreliable datagram channel for low-latency audio over packet networks.
pub trait DatagramSender: Send + Sync + 'static {
    fn send_datagram(&self, packet: &[u8]) -> io::Result<usize>;
}

impl DatagramSender for UdpSocket {
    fn send_datagram(&self, packet: &[u8]) -> io::Result<usize> {
        self.send(packet)
    }
}

/// An established outgoing connection before the Noise handshake runs.
pub struct ConnectedLink {
    pub stream: Box<dyn ByteStream>,
    pub datagrams: Option<Box<dyn DatagramSender>>,
    pub profile: LinkProfile,
}

/// An accepted incoming connection on the host before the Noise handshake runs.
pub struct AcceptedLink {
    pub stream: Box<dyn ByteStream>,
    pub profile: LinkProfile,
}

/// Where a sender can connect. Future wired transports add variants here (e.g. USB serial/device).
#[derive(Clone, Debug, PartialEq)]
pub enum Endpoint {
    Lan(Vec<SocketAddr>),
}

/// Initiates outgoing connections for a specific transport.
pub trait Connector: Send + Sync + 'static {
    fn connect(&self, endpoint: &Endpoint) -> io::Result<ConnectedLink>;
}

/// Accepts incoming connections on the host for a specific transport.
pub trait Acceptor: Send + 'static {
    fn accept(&self) -> io::Result<AcceptedLink>;
    fn kind(&self) -> TransportKind;
    /// Wakes a blocked [`Acceptor::accept`] call during shutdown.
    fn wake(&self);
}

/// Standard LAN connector using TCP for control/video and DSCP-tagged UDP for audio.
pub struct LanConnector;

impl Connector for LanConnector {
    fn connect(&self, endpoint: &Endpoint) -> io::Result<ConnectedLink> {
        let Endpoint::Lan(addrs) = endpoint;
        let profile = LinkProfile::for_kind(TransportKind::Lan);
        let stream = dial_tcp(addrs, profile.send_buffer)?;
        let peer = stream.peer_addr()?;
        let any: std::net::IpAddr = if peer.is_ipv4() { Ipv4Addr::UNSPECIFIED.into() } else { Ipv6Addr::UNSPECIFIED.into() };
        let udp = UdpSocket::bind((any, 0))?;
        udp.connect(peer)?;
        // Marks audio as voice traffic (EF), which good routers and Wi-Fi chips prioritize.
        let _ = socket2::SockRef::from(&udp).set_tos_v4(0xB8);
        Ok(ConnectedLink { stream: Box::new(stream), datagrams: Some(Box::new(udp)), profile })
    }
}

/// Standard LAN acceptor binding TCP and UDP on the same port.
pub struct LanAcceptor {
    tcp: TcpListener,
    port: u16,
}

impl LanAcceptor {
    pub fn bind() -> io::Result<(LanAcceptor, UdpSocket)> {
        let at = |port| {
            let tcp = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))?;
            let udp = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, tcp.local_addr()?.port()))?;
            Ok((tcp, udp))
        };
        let (tcp, udp) = at(STREAM_PORT).or_else(|_: io::Error| at(0)).or_else(|_| at(0))?;
        let port = tcp.local_addr()?.port();
        Ok((LanAcceptor { tcp, port }, udp))
    }

    pub fn port(&self) -> u16 {
        self.port
    }
}

impl Acceptor for LanAcceptor {
    fn accept(&self) -> io::Result<AcceptedLink> {
        let (stream, _) = self.tcp.accept()?;
        configure_tcp(&stream, LinkProfile::for_kind(TransportKind::Lan).send_buffer);
        Ok(AcceptedLink { stream: Box::new(stream), profile: LinkProfile::for_kind(TransportKind::Lan) })
    }

    fn kind(&self) -> TransportKind {
        TransportKind::Lan
    }

    fn wake(&self) {
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
    }
}

fn dial_tcp(addrs: &[SocketAddr], send_buffer: usize) -> io::Result<TcpStream> {
    let start = Instant::now();
    let mut last = io::Error::new(io::ErrorKind::NotFound, "no address");
    for a in addrs {
        match TcpStream::connect_timeout(a, Duration::from_millis(1500)) {
            Ok(s) => {
                configure_tcp(&s, send_buffer);
                return Ok(s);
            }
            Err(e) => last = e,
        }
        if start.elapsed() > Duration::from_secs(6) {
            break;
        }
    }
    Err(last)
}

fn configure_tcp(s: &TcpStream, send_buffer: usize) {
    let _ = s.set_nodelay(true);
    let sock = socket2::SockRef::from(s);
    // Keep the send queue bounded so video never accumulates multi-second lag, while giving the
    // receiver enough room to absorb bursts at 60–120 fps.
    let _ = sock.set_send_buffer_size(send_buffer);
    let _ = sock.set_recv_buffer_size(1024 * 1024);
}
