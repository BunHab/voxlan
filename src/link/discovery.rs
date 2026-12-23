//! How a phone finds the computer without anyone typing an address.
//!
//! Senders shout a probe on every interface and receivers answer it directly. Receivers also
//! announce themselves over mDNS for the sake of iOS, which only does Bonjour.

use super::{PROBE_PORT, STREAM_PORT};
use crate::store::clean_name;
use socket2::{Domain, Protocol, Socket, Type};
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const PROBE: &[u8] = b"voxlan?1";
const REPLY: &[u8] = b"voxlan!1";

#[derive(Clone, Debug, PartialEq)]
pub struct Found {
    /// First bytes of the receiver's public key. A hint, not proof.
    pub id: [u8; 8],
    pub name: String,
    /// Every address it might be reachable at, best first.
    pub addrs: Vec<SocketAddr>,
}

pub fn short_id(key: &[u8; 32]) -> [u8; 8] {
    key[..8].try_into().unwrap()
}

/// Keeps a receiver discoverable until dropped.
pub struct Beacon {
    stop: Arc<AtomicBool>,
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    mdns: Option<mdns_sd::ServiceDaemon>,
}

impl Beacon {
    pub fn start(key: &[u8; 32], name: &str, port: u16) -> Beacon {
        let stop = Arc::new(AtomicBool::new(false));
        let reply = [REPLY, &port.to_be_bytes(), &short_id(key), name.as_bytes()].concat();
        match probe_socket() {
            Ok(s) => {
                let stop = stop.clone();
                std::thread::spawn(move || answer_probes(&s, &reply, &stop));
            }
            Err(e) => eprintln!("voxlan: can't answer probes: {e}"),
        }
        Beacon {
            stop,
            #[cfg(not(any(target_os = "ios", target_os = "android")))]
            mdns: announce(key, name, port).inspect_err(|e| eprintln!("voxlan: mdns: {e}")).ok(),
        }
    }
}

impl Drop for Beacon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        if let Some(m) = &self.mdns {
            let _ = m.shutdown();
        }
    }
}

fn probe_socket() -> io::Result<UdpSocket> {
    let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    // Lets two copies share the port on one machine.
    s.set_reuse_address(true)?;
    #[cfg(unix)]
    s.set_reuse_port(true)?;
    s.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, PROBE_PORT)).into())?;
    s.set_read_timeout(Some(Duration::from_millis(500)))?;
    Ok(s.into())
}

fn answer_probes(s: &UdpSocket, reply: &[u8], stop: &AtomicBool) {
    let mut buf = [0; 64];
    while !stop.load(Ordering::Relaxed) {
        if let Ok((n, from)) = s.recv_from(&mut buf)
            && &buf[..n] == PROBE
        {
            let _ = s.send_to(reply, from);
        }
    }
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn announce(key: &[u8; 32], name: &str, port: u16) -> mdns_sd::Result<mdns_sd::ServiceDaemon> {
    let id = format!("{:016x}", u64::from_be_bytes(short_id(key)));
    let daemon = mdns_sd::ServiceDaemon::new()?;
    let info = mdns_sd::ServiceInfo::new("_voxlan._udp.local.", name, &format!("voxlan-{id}.local."), "", port, &[("id", id.as_str())][..])?.enable_addr_auto();
    daemon.register(info)?;
    Ok(daemon)
}

/// Where a broadcast has to go to reach every network this device is on.
fn broadcasts() -> Vec<Ipv4Addr> {
    let mut to = vec![Ipv4Addr::BROADCAST, Ipv4Addr::LOCALHOST];
    for i in if_addrs::get_if_addrs().unwrap_or_default() {
        if let if_addrs::IfAddr::V4(v4) = i.addr
            && let Some(b) = v4.broadcast
            && !to.contains(&b)
        {
            to.push(b);
        }
    }
    to
}

#[cfg_attr(target_os = "ios", allow(dead_code))] // iPhones look over Bonjour instead.
fn probe(limit: Duration) -> io::Result<Vec<Found>> {
    let s = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    s.set_broadcast(true)?;
    for b in broadcasts() {
        let _ = s.send_to(PROBE, (b, PROBE_PORT));
    }
    let mut found: Vec<Found> = vec![];
    let end = Instant::now() + limit;
    let mut buf = [0; 256];
    while let Some(left) = end.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()) {
        s.set_read_timeout(Some(left))?;
        let Ok((n, from)) = s.recv_from(&mut buf) else { break };
        let Some((id, name, port)) = parse_reply(&buf[..n]) else { continue };
        let addr = SocketAddr::new(from.ip(), port);
        match found.iter_mut().find(|f| f.id == id) {
            Some(f) if !f.addrs.contains(&addr) => f.addrs.push(addr),
            Some(_) => {}
            None => found.push(Found { id, name, addrs: vec![addr] }),
        }
    }
    Ok(found)
}

fn parse_reply(b: &[u8]) -> Option<([u8; 8], String, u16)> {
    let b = b.strip_prefix(REPLY)?;
    let (port, b) = b.split_at_checked(2)?;
    let (id, name) = b.split_at_checked(8)?;
    Some((id.try_into().ok()?, clean_name(&String::from_utf8_lossy(name)), u16::from_be_bytes(port.try_into().ok()?)))
}

/// Looks around once. Blocks for about a second.
pub fn look(own: [u8; 8]) -> Vec<Found> {
    #[cfg(target_os = "ios")]
    let mut found = super::bonjour::browse(Duration::from_millis(1200));
    #[cfg(not(target_os = "ios"))]
    let mut found = probe(Duration::from_millis(700)).unwrap_or_default();
    found.retain(|f| f.id != own);
    for f in &mut found {
        f.addrs.sort_by_key(rank);
    }
    found
}

/// Real LAN addresses before tunnels, containers and link-local leftovers.
fn rank(a: &SocketAddr) -> u8 {
    match a.ip() {
        IpAddr::V4(ip) if ip.is_loopback() => 0,
        IpAddr::V4(ip) if ip.is_link_local() => 3,
        IpAddr::V4(ip) if ip.is_private() => 1,
        IpAddr::V4(_) => 2,
        IpAddr::V6(_) => 4,
    }
}

/// `192.168.1.20` or `192.168.1.20:47801`, for networks that block broadcasts.
pub fn parse_address(s: &str) -> Option<SocketAddr> {
    let s = s.trim();
    s.parse().ok().or_else(|| s.parse::<IpAddr>().ok().map(|ip| SocketAddr::new(ip, STREAM_PORT)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_beacon_answers_probes() {
        let key = crate::link::secure::keypair().1;
        let _b = Beacon::start(&key, "desk", 5555);
        let found = (0..5).find_map(|_| look([0; 8]).into_iter().find(|f| f.id == short_id(&key))).expect("found");
        assert_eq!(found.name, "desk");
        assert!(found.addrs.iter().all(|a| a.port() == 5555));
        assert!(look(short_id(&key)).iter().all(|f| f.id != short_id(&key)), "never finds itself");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn bonjour_sees_the_mdns_announcement() {
        let key = crate::link::secure::keypair().1;
        let _b = Beacon::start(&key, "desk over bonjour", 5556);
        let found = (0..5).find_map(|_| crate::link::bonjour::browse(Duration::from_secs(1)).into_iter().find(|f| f.id == short_id(&key))).expect("found");
        assert_eq!(found.name, "desk over bonjour");
        assert!(found.addrs.iter().any(|a| a.port() == 5556));
    }

    #[test]
    fn addresses_get_the_default_port() {
        assert_eq!(parse_address(" 10.0.0.2 ").unwrap().port(), STREAM_PORT);
        assert_eq!(parse_address("10.0.0.2:99").unwrap().port(), 99);
        assert!(parse_address("my-pc").is_none());
    }
}
