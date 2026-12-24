//! The sending end: finds a receiver, connects over a modular transport (LAN today, wired in the
//! future), and keeps audio and paced video flowing.

use super::discovery::{Found, look, short_id};
use super::secure::{self, Capabilities, Channel, Me, Msg};
use super::transport::{Connector, DatagramSender, Endpoint, LanConnector, LinkProfile, TransportKind};
use super::{FRAME, Notify, Tuning};
use crate::audio::denoise::Denoiser;
use crate::audio::output::soften;
use crate::camera::codec::{CODEC_H264, EncodedFrame, VideoCodec};
use crate::camera::pipeline::{EncoderFeedback, NextVideo, VideoPacer};
use crate::camera::{CameraControl, ENCODE_CODECS, HEIGHTS, RATES};
use crate::store::Store;
use std::collections::HashSet;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    Searching,
    Connecting {
        name: String,
    },
    /// Compare codes. `ours` once this side has said yes.
    Pairing {
        name: String,
        code: String,
        ours: bool,
    },
    Live {
        name: String,
    },
    /// Disconnected on purpose; stays that way until a receiver is picked.
    Idle,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    pub phase: Phase,
    pub nearby: Vec<Found>,
    pub error: Option<String>,
}

enum Target {
    Found(Found),
    Endpoint { name: String, endpoint: Endpoint },
}

struct Line {
    session: u32,
    channel: Channel,
    /// Optional UDP datagram socket; when `None` (e.g. stream-only wired link), audio rides `channel`.
    datagrams: Option<Box<dyn DatagramSender>>,
    profile: LinkProfile,
    /// Next sequence number and samples waiting for a full frame.
    pending: Mutex<(u32, Vec<i16>, Vec<u8>)>,
    ours: AtomicBool,
    theirs: AtomicBool,
    peer_caps: Mutex<Capabilities>,
    pacer: Mutex<VideoPacer>,
    filmed: Condvar,
}

impl Line {
    fn live(&self) -> bool {
        self.ours.load(Relaxed) && self.theirs.load(Relaxed)
    }

    fn pacer<R>(&self, change: impl FnOnce(&mut VideoPacer) -> R) -> R {
        let out = change(&mut self.pacer.lock().unwrap());
        self.filmed.notify_all();
        out
    }

    fn preferred_codec(&self) -> VideoCodec {
        let caps = *self.peer_caps.lock().unwrap();
        if (ENCODE_CODECS & CODEC_H264 != 0) && caps.supports_codec(VideoCodec::H264) { VideoCodec::H264 } else { VideoCodec::Mjpeg }
    }

    /// Sends paced video frames until the line is closed.
    fn roll(&self) {
        loop {
            let pacer = self.pacer.lock().unwrap();
            let mut pacer = self.filmed.wait_while(pacer, |p| !p.ready()).unwrap();
            if pacer.is_over() {
                return;
            }
            let Some(next) = pacer.pop() else { continue };
            drop(pacer);

            let sent = match next {
                NextVideo::Off => self.channel.send(&Msg::VideoOff),
                NextVideo::Frame { seq, frame } => {
                    let v2 = self.peer_caps.lock().unwrap().supports_video_v2() || frame.codec == VideoCodec::H264;
                    if v2 { self.channel.send_video(seq, &frame) } else { self.channel.send_jpeg(&frame.data) }
                }
            };
            if sent.is_err() {
                return;
            }
        }
    }
}

struct Shared {
    store: Store,
    me: Me,
    connector: Arc<dyn Connector>,
    status: Mutex<Status>,
    line: Mutex<Option<Arc<Line>>>,
    /// What the user asked for, picked up by the worker.
    wanted: Mutex<Option<Target>>,
    wake: Condvar,
    muted: AtomicBool,
    camera: AtomicBool,
    camera_control: Mutex<Option<Arc<dyn CameraControl>>>,
    /// The store's tuning, where the capture thread can get at it. The boost is a factor, as bits.
    boost: AtomicU32,
    denoise: AtomicU8,
    /// Only there while it's wanted. With room for what comes out of it.
    denoiser: Mutex<Option<(Denoiser, Vec<f32>)>>,
    peak: AtomicU32,
    stop: AtomicBool,
    notify: Notify,
}

pub struct Sender(Arc<Shared>);

impl Sender {
    /// `discover` off leaves it to [`Sender::connect`].
    pub fn start(store: Store, name: &str, discover: bool, notify: Notify) -> Sender {
        Sender::start_with_connector(store, name, discover, Arc::new(LanConnector), notify)
    }

    /// Starts a sender using a custom transport [`Connector`] (for tests or future wired links).
    pub fn start_with_connector(store: Store, name: &str, discover: bool, connector: Arc<dyn Connector>, notify: Notify) -> Sender {
        let s = store.get();
        let phase = if discover { Phase::Searching } else { Phase::Idle };
        let shared = Arc::new(Shared {
            store,
            me: Me { secret: s.secret, public: s.public, name: name.to_owned() },
            connector,
            status: Mutex::new(Status { phase, nearby: vec![], error: None }),
            line: Mutex::default(),
            wanted: Mutex::default(),
            wake: Condvar::new(),
            muted: AtomicBool::new(false),
            camera: AtomicBool::new(false),
            camera_control: Mutex::default(),
            boost: AtomicU32::default(),
            denoise: AtomicU8::default(),
            denoiser: Mutex::default(),
            peak: AtomicU32::new(0),
            stop: AtomicBool::new(false),
            notify,
        });
        shared.tune(|_| {});
        let s = shared.clone();
        std::thread::Builder::new().name("voxlan-link".into()).spawn(move || s.run(discover)).expect("thread");
        Sender(shared)
    }

    pub fn status(&self) -> Status {
        self.0.status.lock().unwrap().clone()
    }

    pub fn pick(&self, id: [u8; 8]) {
        let found = self.0.status.lock().unwrap().nearby.iter().find(|f| f.id == id).cloned();
        if let Some(f) = found {
            self.want(Target::Found(f));
        }
    }

    pub fn connect(&self, addr: SocketAddr) {
        self.connect_endpoint(addr.ip().to_string(), Endpoint::Lan(vec![addr]));
    }

    pub fn connect_endpoint(&self, name: String, endpoint: Endpoint) {
        self.want(Target::Endpoint { name, endpoint });
    }

    fn want(&self, t: Target) {
        *self.0.wanted.lock().unwrap() = Some(t);
        self.0.hang_up();
        self.0.wake.notify_all();
    }

    /// The codes match.
    pub fn approve(&self) {
        let Some(line) = self.0.line.lock().unwrap().clone() else { return };
        self.0.set(|s| {
            if let Phase::Pairing { ours, .. } = &mut s.phase {
                *ours = true;
            }
        });
        // The worker owns the name and key, and checks this after every message.
        line.ours.store(true, Relaxed);
        let _ = line.channel.send(&Msg::Accept);
        let _ = line.channel.send(&Msg::Ping);
    }

    pub fn disconnect(&self) {
        self.0.set(|s| s.phase = Phase::Idle);
        self.0.hang_up();
    }

    /// Back to finding a receiver on its own after [`Sender::disconnect`].
    pub fn resume(&self) {
        self.0.set(|s| s.phase = Phase::Searching);
        self.0.wake.notify_all();
    }

    pub fn set_muted(&self, muted: bool) {
        self.0.muted.store(muted, Relaxed);
        self.0.tell(&Msg::Muted(muted));
    }

    /// Takes effect right away. [`Sender::send_tuning`] tells the computer.
    pub fn tune(&self, change: impl FnOnce(&mut Tuning)) {
        self.0.tune(change);
    }

    /// Can wait on the network.
    pub fn send_tuning(&self) {
        self.0.tell(&Msg::Tuning(self.0.store.get().tuning));
    }

    /// Negotiated video codec for the current connection (`H264` if both ends support it,
    /// otherwise `Mjpeg`).
    pub fn preferred_codec(&self) -> VideoCodec {
        self.0.live_line().map_or(VideoCodec::Mjpeg, |l| l.preferred_codec())
    }

    /// Transport profile of the active link (`Lan` or `Wired`).
    pub fn link_profile(&self) -> LinkProfile {
        self.0.live_line().map_or(LinkProfile::for_kind(TransportKind::Lan), |l| l.profile)
    }

    /// Registers a handle to the active camera encoder so keyframe requests and congestion
    /// bitrate adjustments apply immediately.
    pub fn set_camera_control(&self, ctrl: Option<Arc<dyn CameraControl>>) {
        *self.0.camera_control.lock().unwrap() = ctrl;
    }

    pub fn camera_off(&self) {
        self.0.camera.store(false, Relaxed);
        if let Some(line) = self.0.live_line() {
            line.pacer(|p| p.set_off());
        }
    }

    pub fn camera_on(&self) {
        self.0.camera.store(true, Relaxed);
    }

    /// Mono, 48 kHz, any length. Called straight from the capture thread.
    pub fn push_audio(&self, samples: &[f32]) {
        let Some(line) = self.0.live_line() else { return };
        if self.0.muted.load(Relaxed) {
            line.pending.lock().unwrap().1.clear();
            return;
        }
        let mut denoiser = self.0.denoiser.lock().unwrap();
        let samples = match self.0.denoise.load(Relaxed) {
            0 => {
                *denoiser = None;
                samples
            }
            strength => {
                let (d, clean) = denoiser.get_or_insert_default();
                clean.clear();
                d.run(samples, strength, clean);
                clean
            }
        };
        let mut p = line.pending.lock().unwrap();
        let (seq, pcm, packet) = &mut *p;
        let boost = f32::from_bits(self.0.boost.load(Relaxed));
        let mut peak = 0;
        for s in samples {
            let v = (soften(s * boost) * 32767.0) as i16;
            peak = peak.max(v.unsigned_abs());
            pcm.push(v);
            if pcm.len() == FRAME {
                let mut bytes = [0; FRAME * 2];
                for (b, v) in bytes.as_chunks_mut::<2>().0.iter_mut().zip(&*pcm) {
                    *b = v.to_le_bytes();
                }
                if let Some(udp) = &line.datagrams {
                    if line.channel.seal(line.session, *seq, &bytes, packet).is_ok() {
                        let _ = udp.send_datagram(packet);
                    }
                } else {
                    let _ = line.channel.send_audio_stream(*seq, &bytes);
                }
                *seq += 1;
                pcm.clear();
            }
        }
        self.0.peak.fetch_max(peak as u32, Relaxed);
    }

    /// Queues an encoded camera frame (H.264 or MJPEG) for paced delivery.
    pub fn push_video(&self, frame: EncodedFrame) {
        if self.0.camera.load(Relaxed)
            && let Some(line) = self.0.live_line()
        {
            let t = self.0.store.get().tuning;
            let height = HEIGHTS[t.size as usize];
            let rate = RATES[t.rate as usize];
            let fb = line.pacer(|p| {
                p.configure(height, rate);
                p.push(frame)
            });
            self.0.apply_feedback(fb);
        }
    }

    /// Convenience helper for sending a single JPEG frame.
    pub fn push_jpeg(&self, jpeg: Vec<u8>) {
        self.push_video(EncodedFrame::mjpeg(jpeg));
    }

    pub fn take_peak(&self) -> f32 {
        self.0.peak.swap(0, Relaxed) as f32 / 32768.0
    }
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.0.stop.store(true, Relaxed);
        self.0.hang_up();
        self.0.wake.notify_all();
    }
}

impl Shared {
    fn set(&self, f: impl FnOnce(&mut Status)) {
        let mut s = self.status.lock().unwrap();
        let before = s.clone();
        f(&mut s);
        let changed = *s != before;
        drop(s);
        if changed {
            (self.notify)();
        }
    }

    fn apply_feedback(&self, fb: EncoderFeedback) {
        if !fb.request_keyframe && fb.set_bitrate_bps.is_none() {
            return;
        }
        let ctrl = self.camera_control.lock().unwrap().clone();
        if let Some(c) = ctrl {
            if let Some(bps) = fb.set_bitrate_bps {
                c.set_bitrate(bps);
            }
            if fb.request_keyframe {
                c.request_keyframe();
            }
        }
    }

    fn tune(&self, change: impl FnOnce(&mut Tuning)) {
        let before = self.store.get().tuning;
        let mut t = before;
        change(&mut t);
        t = t.limited();
        self.boost.store(10f32.powf(t.boost_db as f32 / 20.0).to_bits(), Relaxed);
        self.denoise.store(t.denoise, Relaxed);
        if t != before {
            self.store.update(|s| s.tuning = t);
        }
    }

    fn live_line(&self) -> Option<Arc<Line>> {
        self.line.lock().unwrap().clone().filter(|l| l.live())
    }

    fn tell(&self, m: &Msg) {
        if let Some(l) = self.live_line() {
            let _ = l.channel.send(m);
        }
    }

    fn hang_up(&self) {
        if let Some(l) = &*self.line.lock().unwrap() {
            l.channel.close();
        }
    }

    fn run(&self, discover: bool) {
        // Receivers that turned us down, so we don't keep ringing their bell.
        let mut refused: HashSet<[u8; 8]> = HashSet::new();
        let mut quiet_rounds = 0;
        while !self.stop.load(Relaxed) {
            let picked = self.wanted.lock().unwrap().take();
            let asked = picked.is_some();
            let target = picked.or_else(|| {
                let idle = self.status.lock().unwrap().phase == Phase::Idle;
                if !discover || idle {
                    return None;
                }
                self.set(|s| s.phase = Phase::Searching);
                let nearby = look(short_id(&self.me.public));
                self.set(|s| s.nearby = nearby.clone());
                self.choose(nearby, &refused).map(Target::Found)
            });
            let Some(target) = target else {
                // Look often at first, then settle down to spare the battery.
                quiet_rounds += 1;
                let nap = if quiet_rounds < 15 { 1 } else { 5 };
                self.nap(Duration::from_secs(nap));
                continue;
            };
            quiet_rounds = 0;
            let id = match &target {
                Target::Found(f) => Some(f.id),
                Target::Endpoint { .. } => None,
            };
            if asked && let Some(id) = &id {
                refused.remove(id);
            }
            let mut was_live = false;
            let result = self.call(target, &mut was_live);
            *self.line.lock().unwrap() = None;
            if let Err(e) = result
                && !was_live
            {
                refused.extend(id);
                self.set(|s| {
                    // Hanging up on purpose isn't an error, and picking someone else isn't either.
                    if s.phase != Phase::Idle && self.wanted.lock().unwrap().is_none() {
                        s.error = Some(explain(&e, &s.phase));
                    }
                });
            }
            self.set(|s| {
                if s.phase != Phase::Idle {
                    s.phase = if discover { Phase::Searching } else { Phase::Idle };
                }
            });
        }
    }

    /// Someone we know first; otherwise the only one around, to offer pairing.
    fn choose(&self, nearby: Vec<Found>, refused: &HashSet<[u8; 8]>) -> Option<Found> {
        let trusted = self.store.get().trusted;
        let known = |f: &Found| trusted.iter().rev().any(|t| short_id(&t.key) == f.id);
        if let Some(f) = nearby.iter().find(|f| known(f)) {
            return Some(f.clone());
        }
        match &nearby[..] {
            [only] if !refused.contains(&only.id) => Some(only.clone()),
            _ => None,
        }
    }

    fn nap(&self, d: Duration) {
        let w = self.wanted.lock().unwrap();
        let _ = self.wake.wait_timeout_while(w, d, |w| w.is_none() && !self.stop.load(Relaxed));
    }

    /// One whole connection, from dialling to hanging up.
    fn call(&self, target: Target, was_live: &mut bool) -> io::Result<()> {
        let (name, endpoint) = match target {
            Target::Found(f) => (f.name, Endpoint::Lan(f.addrs)),
            Target::Endpoint { name, endpoint } => (name, endpoint),
        };
        self.set(|s| {
            s.phase = Phase::Connecting { name };
            s.error = None;
        });
        let link = self.connector.connect(&endpoint)?;
        let profile = link.profile;
        let hs = secure::handshake_boxed(link.stream, &self.me, true)?;
        let known = self.store.trusts(&hs.key);
        let line = Arc::new(Line {
            session: hs.session,
            channel: hs.channel,
            datagrams: link.datagrams,
            profile,
            pending: Mutex::new((0, Vec::with_capacity(FRAME), vec![])),
            ours: AtomicBool::new(known),
            theirs: AtomicBool::new(false),
            peer_caps: Mutex::default(),
            pacer: Mutex::new(VideoPacer::new(profile)),
            filmed: Condvar::new(),
        });
        {
            let mut slot = self.line.lock().unwrap();
            // Asked to stop or go elsewhere while we were dialling.
            if self.stop.load(Relaxed) || self.wanted.lock().unwrap().is_some() || self.status.lock().unwrap().phase == Phase::Idle {
                return Ok(());
            }
            *slot = Some(line.clone());
        }
        let _ = line.channel.send(&Msg::Caps(Capabilities::local(ENCODE_CODECS, profile.kind)));
        if known {
            line.channel.send(&Msg::Accept)?;
        } else {
            let (name, code) = (hs.name.clone(), hs.code);
            self.set(|s| s.phase = Phase::Pairing { name, code, ours: false });
        }
        line.channel.set_read_timeout(Some(Duration::from_secs(6)))?;

        let pinger = line.clone();
        std::thread::spawn(move || {
            while pinger.channel.send(&Msg::Ping).is_ok() {
                std::thread::sleep(Duration::from_secs(2));
            }
        });

        let camera = line.clone();
        std::thread::spawn(move || camera.roll());

        let result = self.listen(&line, &hs.key, &hs.name, known, was_live);
        line.pacer(|p| p.set_over());
        line.channel.close();
        result
    }

    fn listen(&self, line: &Line, key: &[u8; 32], name: &str, known: bool, was_live: &mut bool) -> io::Result<()> {
        let mut reader = line.channel.reader()?;
        let mut saved = known;
        loop {
            match reader.read()? {
                Msg::Accept => line.theirs.store(true, Relaxed),
                Msg::Caps(c) => {
                    *line.peer_caps.lock().unwrap() = c;
                    (self.notify)();
                }
                Msg::Tuning(t) if line.live() => {
                    self.tune(|now| *now = t);
                    // In case both ends changed it at once, this one has the last word.
                    line.channel.send(&Msg::Tuning(self.store.get().tuning))?;
                    (self.notify)();
                }
                Msg::Seen => {
                    let fb = line.pacer(|p| p.on_ack(None));
                    self.apply_feedback(fb);
                }
                Msg::VideoAck(seq) => {
                    let fb = line.pacer(|p| p.on_ack(Some(seq)));
                    self.apply_feedback(fb);
                }
                Msg::RequestKeyFrame => {
                    self.apply_feedback(EncoderFeedback { request_keyframe: true, set_bitrate_bps: None });
                }
                _ => {}
            }
            if !saved && line.ours.load(Relaxed) {
                saved = true;
                self.store.trust(*key, name);
            }
            if line.live() && !*was_live {
                *was_live = true;
                line.channel.send(&Msg::Muted(self.muted.load(Relaxed)))?;
                line.channel.send(&Msg::Tuning(self.store.get().tuning))?;
                self.set(|s| {
                    if s.phase != Phase::Idle {
                        s.phase = Phase::Live { name: name.to_owned() };
                    }
                });
            }
        }
    }
}

fn explain(e: &io::Error, during: &Phase) -> String {
    match (e.kind(), during) {
        (_, Phase::Pairing { name, .. }) => format!("{name} didn't confirm the code."),
        (io::ErrorKind::InvalidData, _) => "That device speaks a different version of voxlan.".into(),
        _ => "Couldn't connect. Are both devices on the same network, and is a firewall in the way?".into(),
    }
}
