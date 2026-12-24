//! The encrypted channel: Noise XX, plus a six-digit code to compare on first contact.
//!
//! XX alone encrypts but doesn't say *who* is on the other end. The code does, and to stop a
//! man in the middle from grinding keys until both screens agree, the sender commits to its key
//! and a nonce before it learns the receiver's nonce.

use super::Tuning;
use super::transport::{ByteStream, TransportKind};
use crate::camera::codec::{CODEC_MJPEG, EncodedFrame, VideoCodec};
use crate::store::clean_name;
use sha2::{Digest, Sha256};
use snow::{Builder, HandshakeState, StatelessTransportState};
use std::io::{self, BufReader, Read, Write};
use std::sync::Mutex;
use std::time::Duration;

const PATTERN: &str = "Noise_XX_25519_ChaChaPoly_SHA256";
const PROLOGUE: &[u8] = b"voxlan/2";
/// Datagrams and the byte stream share one key, so they get separate halves of the nonce space.
const DATAGRAM: u64 = 1 << 63;
const TAG: usize = 16;
/// Largest message body that fits a Noise message along with its type byte.
pub const MAX_BODY: usize = 65_535 - TAG - 1;
/// Session id and sequence number, in the clear, in front of each datagram.
pub const HEADER: usize = 8;

/// Protocol capability feature flags exchanged in [`Msg::Caps`].
pub const FEATURE_VIDEO_V2: u8 = 1 << 0;
pub const FEATURE_AUDIO_STREAM: u8 = 1 << 1;
pub const FEATURE_WIRED: u8 = 1 << 2;

const VIDEO_V2_HEADER: usize = 18;
const VIDEO_FLAG_LAST: u8 = 1 << 0;
const VIDEO_FLAG_KEYFRAME: u8 = 1 << 1;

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

/// Capabilities advertised by a peer once connected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capabilities {
    /// Bitmask of supported codecs ([`crate::camera::codec::CODEC_MJPEG`], [`crate::camera::codec::CODEC_H264`]).
    pub codecs: u8,
    /// Bitmask of protocol features (`FEATURE_*`).
    pub features: u8,
}

impl Default for Capabilities {
    fn default() -> Capabilities {
        Capabilities { codecs: CODEC_MJPEG, features: 0 }
    }
}

impl Capabilities {
    pub fn local(codecs: u8, kind: TransportKind) -> Capabilities {
        let mut features = FEATURE_VIDEO_V2 | FEATURE_AUDIO_STREAM;
        if kind == TransportKind::Wired {
            features |= FEATURE_WIRED;
        }
        Capabilities { codecs: codecs | CODEC_MJPEG, features }
    }

    pub fn supports_codec(self, codec: VideoCodec) -> bool {
        match codec {
            VideoCodec::Mjpeg => self.codecs & CODEC_MJPEG != 0,
            VideoCodec::H264 => self.codecs & crate::camera::codec::CODEC_H264 != 0,
        }
    }

    pub fn supports_video_v2(self) -> bool {
        self.features & FEATURE_VIDEO_V2 != 0
    }
}

/// Metadata carried at the start of a v2 video frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoMeta {
    pub codec: VideoCodec,
    pub keyframe: bool,
    pub seq: u32,
    pub pts_us: u64,
    pub width: u16,
    pub height: u16,
}

struct Out {
    stream: Box<dyn ByteStream>,
    nonce: u64,
    plain: Vec<u8>,
    wire: Vec<u8>,
}

pub struct Channel {
    noise: StatelessTransportState,
    out: Mutex<Out>,
}

#[derive(Debug, PartialEq)]
pub enum Msg {
    /// "My side is happy to talk to you."
    Accept,
    Muted(bool),
    /// Part of a legacy JPEG; `true` on the last part.
    Video(bool, Vec<u8>),
    VideoOff,
    Ping,
    /// To the phone it's a request, from the phone it's how things are.
    Tuning(Tuning),
    /// A whole legacy JPEG made it across.
    Seen,
    /// Peer capabilities for codec and feature negotiation.
    Caps(Capabilities),
    /// First (and often only) chunk of a v2 codec-tagged video frame.
    VideoStart {
        meta: VideoMeta,
        last: bool,
        part: Vec<u8>,
    },
    /// Continuation chunk of a v2 video frame.
    VideoCont {
        last: bool,
        part: Vec<u8>,
    },
    /// Acknowledges v2 video frame `seq` so the sender can pace and adapt bitrate.
    VideoAck(u32),
    /// Asks the sender's encoder for an immediate IDR keyframe.
    RequestKeyFrame,
    /// Reliable stream-carried audio packet for stream-only wired transports without UDP.
    Audio {
        seq: u32,
        pcm: Vec<u8>,
    },
}

fn read_frame(s: &mut (impl Read + ?Sized), out: &mut Vec<u8>) -> io::Result<()> {
    let mut len = [0; 2];
    s.read_exact(&mut len)?;
    let n = u16::from_be_bytes(len) as usize;
    out.resize(n, 0);
    s.read_exact(out)
}

fn write_frame(s: &mut (impl Write + ?Sized), body: &[u8]) -> io::Result<()> {
    let mut buf = Vec::with_capacity(body.len() + 2);
    buf.extend_from_slice(&(body.len() as u16).to_be_bytes());
    buf.extend_from_slice(body);
    s.write_all(&buf)
}

fn say(hs: &mut HandshakeState, s: &mut dyn ByteStream, body: &[u8]) -> io::Result<()> {
    let mut buf = [0; 512];
    let n = hs.write_message(body, &mut buf).map_err(bad)?;
    write_frame(s, &buf[..n])
}

fn hear(hs: &mut HandshakeState, s: &mut dyn ByteStream) -> io::Result<Vec<u8>> {
    let mut msg = vec![];
    read_frame(s, &mut msg)?;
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

pub fn handshake(stream: impl ByteStream, me: &Me, sender: bool) -> io::Result<Handshake> {
    handshake_boxed(Box::new(stream), me, sender)
}

pub fn handshake_boxed(mut stream: Box<dyn ByteStream>, me: &Me, sender: bool) -> io::Result<Handshake> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let b = Builder::new(PATTERN.parse().unwrap());
    let b = b.local_private_key(&me.secret).map_err(bad)?.prologue(PROLOGUE).map_err(bad)?;
    let mine = nonce();
    let hello = [&mine[..], me.name.as_bytes()].concat();

    let (hs, name, sender_nonce, host_nonce) = if sender {
        let mut hs = b.build_initiator().map_err(bad)?;
        say(&mut hs, &mut *stream, &digest(&[&mine, &me.public]))?;
        let theirs = hear(&mut hs, &mut *stream)?;
        let (n, name) = split_hello(&theirs)?;
        say(&mut hs, &mut *stream, &hello)?;
        (hs, name, mine.to_vec(), n.to_vec())
    } else {
        let mut hs = b.build_responder().map_err(bad)?;
        let promised = hear(&mut hs, &mut *stream)?;
        say(&mut hs, &mut *stream, &hello)?;
        let theirs = hear(&mut hs, &mut *stream)?;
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
        channel: Channel { noise, out: Mutex::new(Out { stream, nonce: 0, plain: Vec::new(), wire: Vec::new() }) },
        key,
        name,
        code: format!("{:03} {:03}", code / 1000, code % 1000),
        session: word(4),
    })
}

impl Channel {
    pub fn reader(&self) -> io::Result<Reader<'_>> {
        let stream = self.out.lock().unwrap().stream.try_clone_stream()?;
        Ok(Reader { noise: &self.noise, stream: BufReader::with_capacity(128 * 1024, stream), nonce: 0, sealed: Vec::new(), plain: Vec::new() })
    }

    pub fn set_read_timeout(&self, dur: Option<Duration>) -> io::Result<()> {
        self.out.lock().unwrap().stream.set_read_timeout(dur)
    }

    pub fn close(&self) {
        let _ = self.out.lock().unwrap().stream.shutdown_both();
    }

    pub fn send(&self, msg: &Msg) -> io::Result<()> {
        match msg {
            Msg::Accept => self.send_parts(0, &[]),
            Msg::Muted(m) => self.send_parts(1, &[&[*m as u8]]),
            Msg::Video(false, b) => self.send_parts(2, &[b]),
            Msg::Video(true, b) => self.send_parts(3, &[b]),
            Msg::VideoOff => self.send_parts(4, &[]),
            Msg::Ping => self.send_parts(5, &[]),
            Msg::Tuning(t) => self.send_parts(6, &[&[t.boost_db as u8, t.denoise, t.size, t.rate]]),
            Msg::Seen => self.send_parts(7, &[]),
            Msg::Caps(c) => self.send_parts(8, &[&[c.codecs, c.features]]),
            Msg::VideoStart { meta, last, part } => {
                let hdr = encode_video_header(*meta, *last);
                self.send_parts(9, &[&hdr, part])
            }
            Msg::VideoCont { last, part } => self.send_parts(10, &[&[u8::from(*last)], part]),
            Msg::VideoAck(seq) => self.send_parts(11, &[&seq.to_be_bytes()]),
            Msg::RequestKeyFrame => self.send_parts(12, &[]),
            Msg::Audio { seq, pcm } => self.send_parts(13, &[&seq.to_be_bytes(), pcm]),
        }
    }

    /// Sends one legacy JPEG in as many parts as it needs.
    pub fn send_jpeg(&self, jpeg: &[u8]) -> io::Result<()> {
        let mut parts = jpeg.chunks(MAX_BODY).peekable();
        while let Some(p) = parts.next() {
            self.send_parts(if parts.peek().is_none() { 3 } else { 2 }, &[p])?;
        }
        Ok(())
    }

    /// Sends one v2 codec-tagged video frame with zero per-chunk heap allocations.
    pub fn send_video(&self, seq: u32, frame: &EncodedFrame) -> io::Result<()> {
        let meta = VideoMeta { codec: frame.codec, keyframe: frame.keyframe, seq, pts_us: frame.pts_us, width: frame.width, height: frame.height };
        let first_max = MAX_BODY - VIDEO_V2_HEADER;
        let data = frame.data.as_slice();
        let (first, mut rest) = if data.len() <= first_max { (data, &[][..]) } else { data.split_at(first_max) };
        let hdr = encode_video_header(meta, rest.is_empty());
        self.send_parts(9, &[&hdr, first])?;
        let cont_max = MAX_BODY - 1;
        while !rest.is_empty() {
            let take = rest.len().min(cont_max);
            let (part, next) = rest.split_at(take);
            rest = next;
            self.send_parts(10, &[&[u8::from(rest.is_empty())], part])?;
        }
        Ok(())
    }

    /// Sends one audio frame over the encrypted stream (used when the transport has no UDP path).
    pub fn send_audio_stream(&self, seq: u32, pcm: &[u8]) -> io::Result<()> {
        self.send_parts(13, &[&seq.to_be_bytes(), pcm])
    }

    /// Encrypts `kind || parts...` using reusable buffers and writes length + ciphertext in one
    /// call.
    fn send_parts(&self, kind: u8, parts: &[&[u8]]) -> io::Result<()> {
        let mut out = self.out.lock().unwrap();
        let Out { stream, nonce, plain, wire } = &mut *out;
        let body_len: usize = parts.iter().map(|p| p.len()).sum();
        debug_assert!(body_len <= MAX_BODY);
        plain.clear();
        plain.reserve(1 + body_len);
        plain.push(kind);
        for p in parts {
            plain.extend_from_slice(p);
        }
        let need = 2 + plain.len() + TAG;
        wire.resize(need, 0);
        let n = self.noise.write_message(*nonce, plain, &mut wire[2..]).map_err(bad)?;
        *nonce += 1;
        wire[0..2].copy_from_slice(&(n as u16).to_be_bytes());
        stream.write_all(&wire[..2 + n])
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

fn encode_video_header(meta: VideoMeta, last: bool) -> [u8; VIDEO_V2_HEADER] {
    let mut hdr = [0u8; VIDEO_V2_HEADER];
    let mut flags = 0u8;
    if last {
        flags |= VIDEO_FLAG_LAST;
    }
    if meta.keyframe {
        flags |= VIDEO_FLAG_KEYFRAME;
    }
    hdr[0] = meta.codec as u8;
    hdr[1] = flags;
    hdr[2..6].copy_from_slice(&meta.seq.to_be_bytes());
    hdr[6..14].copy_from_slice(&meta.pts_us.to_be_bytes());
    hdr[14..16].copy_from_slice(&meta.width.to_be_bytes());
    hdr[16..18].copy_from_slice(&meta.height.to_be_bytes());
    hdr
}

fn decode_video_header(body: &[u8]) -> Option<(VideoMeta, bool, &[u8])> {
    if body.len() < VIDEO_V2_HEADER {
        return None;
    }
    let codec = VideoCodec::from_u8(body[0])?;
    let flags = body[1];
    let last = flags & VIDEO_FLAG_LAST != 0;
    let keyframe = flags & VIDEO_FLAG_KEYFRAME != 0;
    let seq = u32::from_be_bytes(body[2..6].try_into().ok()?);
    let pts_us = u64::from_be_bytes(body[6..14].try_into().ok()?);
    let width = u16::from_be_bytes(body[14..16].try_into().ok()?);
    let height = u16::from_be_bytes(body[16..18].try_into().ok()?);
    Some((VideoMeta { codec, keyframe, seq, pts_us, width, height }, last, &body[VIDEO_V2_HEADER..]))
}

/// Session id and sequence number of a datagram.
pub fn header(datagram: &[u8]) -> Option<(u32, u32, &[u8])> {
    let (h, body) = datagram.split_at_checked(HEADER)?;
    Some((u32::from_be_bytes(h[..4].try_into().ok()?), u32::from_be_bytes(h[4..].try_into().ok()?), body))
}

/// Event produced by [`Reader::read_into`], appending video payload directly into a caller-owned
/// buffer to avoid per-chunk allocations on the receive hot path.
pub enum ReadEvent {
    Msg(Msg),
    /// Appended legacy JPEG chunk to the caller's video buffer (`true` when frame is complete).
    LegacyVideo(bool),
    /// Started a v2 video frame and appended its first chunk to the caller's video buffer.
    VideoStart(VideoMeta, bool),
    /// Appended a continuation chunk of the current v2 video frame.
    VideoCont(bool),
}

pub struct Reader<'a> {
    noise: &'a StatelessTransportState,
    stream: BufReader<Box<dyn ByteStream>>,
    nonce: u64,
    sealed: Vec<u8>,
    plain: Vec<u8>,
}

impl Reader<'_> {
    fn read_decrypted(&mut self) -> io::Result<(u8, usize)> {
        read_frame(&mut self.stream, &mut self.sealed)?;
        self.plain.resize(self.sealed.len(), 0);
        let n = self.noise.read_message(self.nonce, &self.sealed, &mut self.plain).map_err(bad)?;
        self.nonce += 1;
        if n == 0 {
            return Err(bad("empty message"));
        }
        Ok((self.plain[0], n))
    }

    pub fn read(&mut self) -> io::Result<Msg> {
        let (kind, n) = self.read_decrypted()?;
        let body = &self.plain[1..n];
        Ok(match kind {
            2 => Msg::Video(false, body.to_vec()),
            3 => Msg::Video(true, body.to_vec()),
            9 => match decode_video_header(body) {
                Some((meta, last, part)) => Msg::VideoStart { meta, last, part: part.to_vec() },
                None => Msg::Ping,
            },
            10 if !body.is_empty() => Msg::VideoCont { last: body[0] & VIDEO_FLAG_LAST != 0, part: body[1..].to_vec() },
            _ => decode_control(kind, body),
        })
    }

    /// Reads the next message, writing video chunk bytes directly into `video_buf` up to
    /// `max_video` bytes with zero intermediate allocations.
    pub fn read_into(&mut self, video_buf: &mut Vec<u8>, max_video: usize, accept_video: bool) -> io::Result<ReadEvent> {
        let (kind, n) = self.read_decrypted()?;
        let body = &self.plain[1..n];
        match kind {
            2 | 3 => {
                if accept_video {
                    if video_buf.len() + body.len() > max_video {
                        return Err(io::Error::other("camera frame too large"));
                    }
                    video_buf.extend_from_slice(body);
                }
                Ok(ReadEvent::LegacyVideo(kind == 3))
            }
            9 => match decode_video_header(body) {
                Some((meta, last, part)) => {
                    if accept_video {
                        video_buf.clear();
                        if part.len() > max_video {
                            return Err(io::Error::other("camera frame too large"));
                        }
                        video_buf.extend_from_slice(part);
                    }
                    Ok(ReadEvent::VideoStart(meta, last))
                }
                None => Ok(ReadEvent::Msg(Msg::Ping)),
            },
            10 if !body.is_empty() => {
                let last = body[0] & VIDEO_FLAG_LAST != 0;
                let part = &body[1..];
                if accept_video {
                    if video_buf.len() + part.len() > max_video {
                        return Err(io::Error::other("camera frame too large"));
                    }
                    video_buf.extend_from_slice(part);
                }
                Ok(ReadEvent::VideoCont(last))
            }
            _ => Ok(ReadEvent::Msg(decode_control(kind, body))),
        }
    }
}

fn decode_control(kind: u8, body: &[u8]) -> Msg {
    match kind {
        0 => Msg::Accept,
        1 => Msg::Muted(body.first() == Some(&1)),
        4 => Msg::VideoOff,
        6 if body.len() >= 2 => {
            let usual = Tuning::default();
            let at = |i: usize, or: u8| body.get(i).copied().unwrap_or(or);
            Msg::Tuning(Tuning { boost_db: body[0] as i8, denoise: body[1], size: at(2, usual.size), rate: at(3, usual.rate) }.limited())
        }
        7 => Msg::Seen,
        8 if body.len() >= 2 => Msg::Caps(Capabilities { codecs: body[0], features: body[1] }),
        11 if body.len() >= 4 => Msg::VideoAck(u32::from_be_bytes(body[..4].try_into().unwrap())),
        12 => Msg::RequestKeyFrame,
        13 if body.len() >= 4 => Msg::Audio { seq: u32::from_be_bytes(body[..4].try_into().unwrap()), pcm: body[4..].to_vec() },
        // Unknown kinds come from newer versions. Harmless.
        _ => Msg::Ping,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{TcpListener, TcpStream};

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
    fn v2_video_frame_and_capabilities_roundtrip() {
        let (phone, desk) = pair();
        let payload: Vec<u8> = (0..180_000u32).map(|i| (i.wrapping_mul(31)) as u8).collect();
        let frame = EncodedFrame::h264(payload.clone(), true, 123_456, 1920, 1080);
        let caps = Capabilities::local(crate::camera::codec::CODEC_H264, TransportKind::Wired);
        let t = std::thread::spawn(move || {
            phone.channel.send(&Msg::Caps(caps)).unwrap();
            phone.channel.send_video(42, &frame).unwrap();
            phone.channel.send(&Msg::RequestKeyFrame).unwrap();
            phone.channel.send(&Msg::VideoAck(42)).unwrap();
        });
        let mut r = desk.channel.reader().unwrap();
        assert_eq!(r.read().unwrap(), Msg::Caps(caps));
        let mut got = vec![];
        let mut meta = None;
        loop {
            match r.read_into(&mut got, 4 << 20, true).unwrap() {
                ReadEvent::VideoStart(m, last) => {
                    meta = Some(m);
                    if last {
                        break;
                    }
                }
                ReadEvent::VideoCont(last) => {
                    if last {
                        break;
                    }
                }
                _ => panic!("unexpected"),
            }
        }
        let meta = meta.unwrap();
        assert_eq!(meta.codec, VideoCodec::H264);
        assert!(meta.keyframe);
        assert_eq!((meta.seq, meta.pts_us, meta.width, meta.height), (42, 123_456, 1920, 1080));
        assert_eq!(got, payload);
        assert_eq!(r.read().unwrap(), Msg::RequestKeyFrame);
        assert_eq!(r.read().unwrap(), Msg::VideoAck(42));
        t.join().unwrap();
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
