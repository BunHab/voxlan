//! The encrypted channel: Noise XX, plus a six-digit code to compare on first contact.
//!
//! XX alone encrypts but doesn't say *who* is on the other end. The code does, and to stop a
//! man in the middle from grinding keys until both screens agree, the sender commits to its key
//! and a nonce before it learns the receiver's nonce.

use super::{Battery, Lens, Tuning};
use crate::store::clean_name;
use sha2::{Digest, Sha256};
use snow::{Builder, HandshakeState, StatelessTransportState};
use std::io::{self, Read, Write};
use std::net::TcpStream;
use std::sync::Mutex;
use std::time::Duration;

const PATTERN: &str = "Noise_XX_25519_ChaChaPoly_SHA256";
const PROLOGUE: &[u8] = b"voxlan/2";
/// Datagrams and the TCP stream share one key, so they get separate halves of the nonce space.
const DATAGRAM: u64 = 1 << 63;
const TAG: usize = 16;
/// Largest message body that fits a Noise message along with its type byte.
pub const MAX_BODY: usize = 65_535 - TAG - 1;
/// Session id and sequence number, in the clear, in front of each datagram.
pub const HEADER: usize = 8;
/// Pieces of film count from here, sound from zero. Neither may get to where the other starts, as
/// no number can be used twice.
pub const FILM: u32 = 1 << 31;

fn bad(e: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, e.to_string())
}

pub fn keypair() -> ([u8; 32], [u8; 32]) {
    let k = Builder::new(PATTERN.parse().unwrap()).generate_keypair().expect("system randomness");
    (k.private.try_into().unwrap(), k.public.try_into().unwrap())
}

fn nonce() -> [u8; 16] {
    let mut n = [0; 16];
    getrandom::fill(&mut n).expect("system randomness");
    n
}

fn digest(parts: &[&[u8]]) -> [u8; 32] {
    let mut h = Sha256::new();
    parts.iter().for_each(|p| h.update(p));
    h.finalize().into()
}

pub struct Me {
    pub secret: [u8; 32],
    pub public: [u8; 32],
    pub name: String,
}

pub struct Handshake {
    pub channel: Channel,
    pub key: [u8; 32],
    pub name: String,
    /// Shown on both screens the first time two devices meet.
    pub code: String,
    /// Tags this connection's datagrams.
    pub session: u32,
}

pub struct Channel {
    noise: StatelessTransportState,
    out: Mutex<(TcpStream, u64)>,
}

#[derive(Debug, PartialEq)]
pub enum Msg {
    /// "My side is happy to talk to you."
    Accept,
    Muted(bool),
    /// Part of a JPEG; `true` on the last part.
    Video(bool, Vec<u8>),
    /// Along with which time it was on, so stragglers don't turn it back on.
    VideoOff(u8),
    Ping,
    /// To the phone it's a request, from the phone it's how things are.
    Tuning(Tuning),
    /// A whole JPEG made it across.
    Seen,
    /// Numbered sound, for lines that don't do datagrams.
    Sound(u32, Vec<u8>),
    Lens(Lens),
    /// Whether this computer takes H.264, and sound that comes twice.
    Codecs {
        video: bool,
        twice: bool,
    },
    /// The next picture should stand alone.
    Fresh,
    /// Numbers of the pieces that got lost.
    Again(Vec<u32>),
    /// The computer's clock, pieces lost out of a thousand, and milliseconds they pile up for.
    Report(u32, u16, u16),
    /// That clock again, and the phone's own.
    Echo(u32, u32),
    /// A numbered piece of H.264, for lines that don't do datagrams.
    Film(u32, Vec<u8>),
    Battery(Battery),
}

fn read_frame(s: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0; 2];
    s.read_exact(&mut len)?;
    let mut buf = vec![0; u16::from_be_bytes(len) as usize];
    s.read_exact(&mut buf)?;
    Ok(buf)
}

fn write_frame(s: &mut impl Write, body: &[u8]) -> io::Result<()> {
    let mut buf = Vec::with_capacity(body.len() + 2);
    buf.extend_from_slice(&(body.len() as u16).to_be_bytes());
    buf.extend_from_slice(body);
    s.write_all(&buf)
}

fn say(hs: &mut HandshakeState, s: &mut TcpStream, body: &[u8]) -> io::Result<()> {
    let mut buf = [0; 512];
    let n = hs.write_message(body, &mut buf).map_err(bad)?;
    write_frame(s, &buf[..n])
}

fn hear(hs: &mut HandshakeState, s: &mut TcpStream) -> io::Result<Vec<u8>> {
    let msg = read_frame(s)?;
    let mut buf = vec![0; msg.len()];
    let n = hs.read_message(&msg, &mut buf).map_err(bad)?;
    buf.truncate(n);
    Ok(buf)
}

/// Nonce first, then the sender's display name.
fn split_hello(body: &[u8]) -> io::Result<(&[u8], String)> {
    let (n, name) = body.split_at_checked(16).ok_or_else(|| bad("short hello"))?;
    Ok((n, clean_name(&String::from_utf8_lossy(name))))
}

pub fn handshake(mut stream: TcpStream, me: &Me, sender: bool) -> io::Result<Handshake> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let b = Builder::new(PATTERN.parse().unwrap());
    let b = b.local_private_key(&me.secret).map_err(bad)?.prologue(PROLOGUE).map_err(bad)?;
    let mine = nonce();
    let hello = [&mine[..], me.name.as_bytes()].concat();

    let (hs, name, sender_nonce, host_nonce) = if sender {
        let mut hs = b.build_initiator().map_err(bad)?;
        say(&mut hs, &mut stream, &digest(&[&mine, &me.public]))?;
        let theirs = hear(&mut hs, &mut stream)?;
        let (n, name) = split_hello(&theirs)?;
        say(&mut hs, &mut stream, &hello)?;
        (hs, name, mine.to_vec(), n.to_vec())
    } else {
        let mut hs = b.build_responder().map_err(bad)?;
        let promised = hear(&mut hs, &mut stream)?;
        say(&mut hs, &mut stream, &hello)?;
        let theirs = hear(&mut hs, &mut stream)?;
        let (n, name) = split_hello(&theirs)?;
        if promised != digest(&[n, hs.get_remote_static().unwrap_or_default()]) {
            return Err(bad("the other device changed its mind about its key"));
        }
        (hs, name, n.to_vec(), mine.to_vec())
    };

    let hash = digest(&[hs.get_handshake_hash(), &sender_nonce, &host_nonce]);
    let word = |i: usize| u32::from_be_bytes(hash[i..i + 4].try_into().unwrap());
    let code = word(0) % 1_000_000;
    let key = hs.get_remote_static().and_then(|k| k.try_into().ok()).ok_or_else(|| bad("no key"))?;
    let noise = hs.into_stateless_transport_mode().map_err(bad)?;
    Ok(Handshake {
        channel: Channel { noise, out: Mutex::new((stream, 0)) },
        key,
        name,
        code: format!("{:03} {:03}", code / 1000, code % 1000),
        session: word(4),
    })
}

impl Channel {
    pub fn reader(&self) -> io::Result<Reader<'_>> {
        Ok(Reader { noise: &self.noise, stream: self.out.lock().unwrap().0.try_clone()?, nonce: 0 })
    }

    pub fn close(&self) {
        let _ = self.out.lock().unwrap().0.shutdown(std::net::Shutdown::Both);
    }

    pub fn send(&self, msg: &Msg) -> io::Result<()> {
        let (kind, body): (u8, &[u8]) = match msg {
            Msg::Accept => (0, &[]),
            Msg::Muted(m) => (1, &[*m as u8]),
            Msg::Video(false, b) => (2, b),
            Msg::Video(true, b) => (3, b),
            Msg::VideoOff(take) => (4, &[*take]),
            Msg::Ping => (5, &[]),
            Msg::Tuning(t) => {
                let flags = t.mirror as u8 | (t.torch as u8) << 1 | (t.level as u8) << 2;
                (6, &[t.boost_db as u8, t.denoise, t.size, t.rate, t.zoom, t.brightness as u8, t.focus, t.white, t.effect, flags])
            }
            Msg::Seen => (7, &[]),
            Msg::Sound(seq, pcm) => (8, &[&seq.to_be_bytes(), &pcm[..]].concat()),
            Msg::Lens(l) => {
                let flags = l.brightness as u8 | (l.focus as u8) << 1 | (l.white as u8) << 2 | (l.torch as u8) << 3;
                (9, &[l.rate, l.zoom.0, l.zoom.1, flags])
            }
            Msg::Codecs { video, twice } => (10, &[*video as u8, *twice as u8]),
            Msg::Fresh => (11, &[]),
            Msg::Again(pieces) => (12, &pieces.iter().flat_map(|n| n.to_be_bytes()).collect::<Vec<_>>()),
            Msg::Report(clock, lost, late) => (13, &[&clock.to_be_bytes()[..], &lost.to_be_bytes(), &late.to_be_bytes()].concat()),
            Msg::Echo(theirs, ours) => (14, &[theirs.to_be_bytes(), ours.to_be_bytes()].concat()),
            Msg::Battery(b) => (16, &[b.percent, b.charging as u8]),
            Msg::Film(n, piece) => (15, &[&n.to_be_bytes(), &piece[..]].concat()),
        };
        self.send_raw(kind, body)
    }

    /// Sends one JPEG in as many parts as it needs.
    pub fn send_jpeg(&self, jpeg: &[u8]) -> io::Result<()> {
        let mut parts = jpeg.chunks(MAX_BODY).peekable();
        while let Some(p) = parts.next() {
            self.send_raw(if parts.peek().is_none() { 3 } else { 2 }, p)?;
        }
        Ok(())
    }

    fn send_raw(&self, kind: u8, body: &[u8]) -> io::Result<()> {
        let plain = [&[kind], body].concat();
        let mut sealed = vec![0; plain.len() + TAG];
        let mut out = self.out.lock().unwrap();
        let n = self.noise.write_message(out.1, &plain, &mut sealed).map_err(bad)?;
        out.1 += 1;
        write_frame(&mut out.0, &sealed[..n])
    }

    /// Seals `body` behind an 8-byte header into `out`, ready to send as one datagram.
    pub fn seal(&self, session: u32, seq: u32, body: &[u8], out: &mut Vec<u8>) -> io::Result<()> {
        out.clear();
        out.extend_from_slice(&session.to_be_bytes());
        out.extend_from_slice(&seq.to_be_bytes());
        out.resize(HEADER + body.len() + TAG, 0);
        self.noise.write_message(DATAGRAM | seq as u64, body, &mut out[HEADER..]).map_err(bad)?;
        Ok(())
    }

    pub fn open(&self, seq: u32, sealed: &[u8], out: &mut [u8]) -> Option<usize> {
        self.noise.read_message(DATAGRAM | seq as u64, sealed, out).ok()
    }
}

/// Session id and sequence number of a datagram.
pub fn header(datagram: &[u8]) -> Option<(u32, u32, &[u8])> {
    let (h, body) = datagram.split_at_checked(HEADER)?;
    Some((u32::from_be_bytes(h[..4].try_into().ok()?), u32::from_be_bytes(h[4..].try_into().ok()?), body))
}

pub struct Reader<'a> {
    noise: &'a StatelessTransportState,
    stream: TcpStream,
    nonce: u64,
}

impl Reader<'_> {
    pub fn read(&mut self) -> io::Result<Msg> {
        let sealed = read_frame(&mut self.stream)?;
        let mut plain = vec![0; sealed.len()];
        let n = self.noise.read_message(self.nonce, &sealed, &mut plain).map_err(bad)?;
        self.nonce += 1;
        plain.truncate(n);
        if plain.is_empty() {
            return Err(bad("empty message"));
        }
        let mut body = plain.split_off(1);
        let word = |i: usize| u32::from_be_bytes([body[i], body[i + 1], body[i + 2], body[i + 3]]);
        Ok(match plain[0] {
            0 => Msg::Accept,
            1 => Msg::Muted(body.first() == Some(&1)),
            2 => Msg::Video(false, body),
            3 => Msg::Video(true, body),
            4 => Msg::VideoOff(body.first().copied().unwrap_or(0)),
            6 if body.len() >= 2 => {
                let usual = Tuning::default();
                let at = |i: usize, or: u8| body.get(i).copied().unwrap_or(or);
                let t = Tuning {
                    boost_db: body[0] as i8,
                    denoise: body[1],
                    size: at(2, usual.size),
                    rate: at(3, usual.rate),
                    zoom: at(4, usual.zoom),
                    brightness: at(5, 0) as i8,
                    focus: at(6, 0),
                    white: at(7, 0),
                    effect: at(8, 0),
                    mirror: at(9, 0) & 1 != 0,
                    torch: at(9, 0) & 2 != 0,
                    level: at(9, 0) & 4 != 0,
                };
                Msg::Tuning(t.limited())
            }
            7 => Msg::Seen,
            8 if body.len() > 4 => Msg::Sound(word(0), body.split_off(4)),
            9 if body.len() >= 4 => {
                let can = |bit: u8| body[3] >> bit & 1 != 0;
                Msg::Lens(Lens { rate: body[0], zoom: (body[1], body[2]), brightness: can(0), focus: can(1), white: can(2), torch: can(3) })
            }
            10 => Msg::Codecs { video: body.first() == Some(&1), twice: body.get(1) == Some(&1) },
            11 => Msg::Fresh,
            12 => Msg::Again(body.as_chunks().0.iter().map(|n| u32::from_be_bytes(*n)).collect()),
            13 if body.len() >= 8 => Msg::Report(word(0), u16::from_be_bytes([body[4], body[5]]), u16::from_be_bytes([body[6], body[7]])),
            14 if body.len() >= 8 => Msg::Echo(word(0), word(4)),
            15 if body.len() > 4 => Msg::Film(word(0), body.split_off(4)),
            16 if body.len() >= 2 => Msg::Battery(Battery { percent: body[0].min(100), charging: body[1] != 0 }),
            // Unknown kinds come from newer versions. Harmless.
            _ => Msg::Ping,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn me(name: &str) -> Me {
        let (secret, public) = keypair();
        Me { secret, public, name: name.into() }
    }

    fn pair() -> (Handshake, Handshake) {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let t = std::thread::spawn(move || handshake(TcpStream::connect(addr).unwrap(), &me("phone"), true).unwrap());
        let host = handshake(l.accept().unwrap().0, &me("desk"), false).unwrap();
        (t.join().unwrap(), host)
    }

    #[test]
    fn both_sides_see_the_same_code_and_each_others_names() {
        let (phone, desk) = pair();
        assert_eq!(phone.code, desk.code);
        assert_eq!(phone.session, desk.session);
        assert_eq!((phone.name.as_str(), desk.name.as_str()), ("desk", "phone"));
        let (again, _) = pair();
        assert_ne!(phone.session, again.session);
    }

    #[test]
    fn settings_arrive_as_they_were_sent() {
        let (phone, desk) = pair();
        let t = Tuning {
            boost_db: -3,
            denoise: 2,
            level: true,
            size: 1,
            rate: 2,
            zoom: 27,
            brightness: -4,
            focus: 5,
            white: 3,
            effect: 1,
            mirror: true,
            torch: true,
        };
        let l = Lens { rate: 60, zoom: (7, 70), brightness: true, focus: false, white: true, torch: true };
        let all = || {
            let film = [
                Msg::Codecs { video: true, twice: false },
                Msg::Codecs { video: false, twice: true },
                Msg::Fresh,
                Msg::Again(vec![7, 1 << 30]),
                Msg::Report(1 << 31, 40, 700),
                Msg::Echo(5, 6),
                Msg::Battery(Battery { percent: 42, charging: true }),
                Msg::Film(3, vec![4, 5]),
            ];
            [Msg::Tuning(t), Msg::Lens(l), Msg::Sound(9, vec![1, 2, 3]), Msg::VideoOff(4)].into_iter().chain(film)
        };
        for m in all() {
            phone.channel.send(&m).unwrap();
        }
        let mut r = desk.channel.reader().unwrap();
        for m in all() {
            assert_eq!(r.read().unwrap(), m);
        }
    }

    #[test]
    fn a_jpeg_bigger_than_one_message_arrives_whole() {
        let (phone, desk) = pair();
        let jpeg: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        let want = jpeg.clone();
        let t = std::thread::spawn(move || phone.channel.send_jpeg(&jpeg).unwrap());
        let mut r = desk.channel.reader().unwrap();
        let mut got = vec![];
        loop {
            match r.read().unwrap() {
                Msg::Video(last, part) => {
                    got.extend(part);
                    if last {
                        break;
                    }
                }
                m => panic!("{m:?}"),
            }
        }
        t.join().unwrap();
        assert_eq!(got, want);
    }

    #[test]
    fn tampered_datagrams_are_refused() {
        let (phone, desk) = pair();
        let mut d = vec![];
        phone.channel.seal(phone.session, 7, b"hello", &mut d).unwrap();
        let (_, seq, body) = header(&d).unwrap();
        let mut out = [0; 64];
        assert_eq!(desk.channel.open(seq, body, &mut out), Some(5));
        assert_eq!(desk.channel.open(seq + 1, body, &mut out), None);
        let mut evil = body.to_vec();
        evil[0] ^= 1;
        assert_eq!(desk.channel.open(seq, &evil, &mut out), None);
    }

    #[test]
    fn a_sender_cannot_swap_its_key_after_committing() {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let mut liar = me("phone");
            liar.public = [9; 32];
            let _ = handshake(TcpStream::connect(addr).unwrap(), &liar, true);
        });
        assert!(handshake(l.accept().unwrap().0, &me("desk"), false).is_err());
        t.join().unwrap();
    }
}
