//! The sending end: finds a receiver, connects to it on its own, and keeps the line up.

use super::discovery::{self, Found, look, short_id};
use super::film::{Cutter, PIECE, Throttle, WIRE_PIECE, clock};
use super::secure::{self, Channel, FILM, Me, Msg};
use super::{Battery, CABLE_PORT, FRAME, Lens, Notify, Tuning};
use crate::audio::denoise::Denoiser;
use crate::audio::level::Leveler;
use crate::audio::output::soften;
use crate::camera::{ASKED, HEIGHTS, RATES, Shot};
use crate::store::Store;
use std::collections::{HashSet, VecDeque};
use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering::Relaxed};
use std::sync::mpsc::{SyncSender, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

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
    Address(SocketAddr),
}

struct Line {
    session: u32,
    channel: Channel,
    udp: UdpSocket,
    /// A cable has no datagrams, so there the sound goes this way.
    wire: Option<SyncSender<(u32, [u8; FRAME * 2])>>,
    pending: Mutex<Pending>,
    /// The computer takes every frame of sound a second time along with the next one.
    twice: AtomicBool,
    ours: AtomicBool,
    theirs: AtomicBool,
    film: Mutex<Film>,
    filmed: Condvar,
    cutter: Mutex<Cutter>,
    /// The computer takes H.264.
    video: AtomicBool,
}

/// Sound on its way out.
struct Pending {
    /// Number of the next frame.
    seq: u32,
    /// Samples waiting for a full one.
    pcm: Vec<i16>,
    /// The last one that went out.
    before: [u8; FRAME * 2],
    packet: Vec<u8>,
}

/// Camera frames on their way out. The network would happily queue up a second of them, so what
/// counts is how many the computer hasn't seen.
#[derive(Default)]
struct Film {
    /// Which time the camera is on.
    take: u8,
    /// H.264, with whether each stands alone and when it was filmed. None of these can be left
    /// out, so when they pile up they all go, and it starts over from one that stands alone.
    reel: VecDeque<(bool, u32, Vec<u8>)>,
    torn: bool,
    /// A JPEG. Replaced by a newer one if it's still here by then.
    next: Option<Vec<u8>>,
    unseen: u32,
    /// How many of those there can be at the rate they come in.
    most: u32,
    /// Older computers don't say what they've seen.
    says: bool,
    /// That was the last of it. Goes the same way, so no frame can come after.
    off: bool,
    over: bool,
}

/// Frames may be under way for this long, which keeps them coming over a slow Wi-Fi without
/// letting them pile up.
const UNDER_WAY_MS: u32 = 50;
/// More pictures than this in line means the line can't keep up.
const MOST_IN_LINE: usize = 6;

impl Line {
    fn live(&self) -> bool {
        self.ours.load(Relaxed) && self.theirs.load(Relaxed)
    }

    fn film(&self, change: impl FnOnce(&mut Film)) {
        change(&mut self.film.lock().unwrap());
        self.filmed.notify_all();
    }

    /// Sends frames until the line is closed.
    fn roll(&self) {
        loop {
            let film = self.film.lock().unwrap();
            let mut film =
                self.filmed.wait_while(film, |f| !f.over && !f.off && f.reel.is_empty() && (f.next.is_none() || f.says && f.unseen >= f.most)).unwrap();
            if film.over {
                return;
            }
            let sent = if std::mem::take(&mut film.off) {
                let take = film.take;
                drop(film);
                self.channel.send(&Msg::VideoOff(take))
            } else if let Some((key, at, data)) = film.reel.pop_front() {
                let take = film.take;
                drop(film);
                self.send_film(take, key, at, &data)
            } else {
                let jpeg = film.next.take().unwrap_or_default();
                film.unseen += 1;
                drop(film);
                self.channel.send_jpeg(&jpeg)
            };
            if sent.is_err() {
                return;
            }
        }
    }

    fn send_film(&self, take: u8, key: bool, at: u32, data: &[u8]) -> io::Result<()> {
        let mut cutter = self.cutter.lock().unwrap();
        if self.wire.is_some() {
            return cutter.cut(take, key, at, data, WIRE_PIECE, |n, piece| {
                // Nothing gets lost here, so there's no need to keep any.
                self.channel.send(&Msg::Film(n, piece.to_vec())).map(|_| vec![])
            });
        }
        cutter.cut(take, key, at, data, PIECE, |n, piece| {
            if n >= FILM {
                return Err(io::Error::other("out of numbers"));
            }
            let mut sealed = vec![];
            self.channel.seal(self.session, FILM | n, piece, &mut sealed)?;
            // If there's no room for it right now, the computer will ask again.
            let _ = self.udp.send(&sealed);
            Ok(sealed)
        })
    }
}

struct Shared {
    store: Store,
    me: Me,
    status: Mutex<Status>,
    line: Mutex<Option<Arc<Line>>>,
    /// What the user asked for, picked up by the worker.
    wanted: Mutex<Option<Target>>,
    wake: Condvar,
    muted: AtomicBool,
    camera: AtomicBool,
    /// Counts how often it's been on.
    take: AtomicU8,
    /// The computer we talked to last takes H.264.
    video: AtomicBool,
    throttle: Mutex<Throttle>,
    lens: Mutex<Option<Lens>>,
    battery: Mutex<Option<Battery>>,
    /// The store's tuning, where the capture thread can get at it. The boost is a factor, as bits.
    boost: AtomicU32,
    denoise: AtomicU8,
    /// Only there while it's wanted. With room for what comes out of it.
    denoiser: Mutex<Option<(Denoiser, Vec<f32>)>>,
    level: AtomicBool,
    leveler: Mutex<Option<(Leveler, Vec<f32>)>>,
    peak: AtomicU32,
    stop: AtomicBool,
    notify: Notify,
}

pub struct Sender(Arc<Shared>);

impl Sender {
    /// `discover` off leaves it to [`Sender::connect`].
    pub fn start(store: Store, name: &str, discover: bool, notify: Notify) -> Sender {
        let s = store.get();
        let phase = if discover { Phase::Searching } else { Phase::Idle };
        let shared = Arc::new(Shared {
            store,
            me: Me { secret: s.secret, public: s.public, name: name.to_owned() },
            status: Mutex::new(Status { phase, nearby: vec![], error: None }),
            line: Mutex::default(),
            wanted: Mutex::default(),
            wake: Condvar::new(),
            muted: AtomicBool::new(false),
            camera: AtomicBool::new(false),
            take: AtomicU8::new(0),
            video: AtomicBool::new(false),
            throttle: Mutex::default(),
            lens: Mutex::default(),
            battery: Mutex::default(),
            boost: AtomicU32::default(),
            denoise: AtomicU8::default(),
            denoiser: Mutex::default(),
            level: AtomicBool::default(),
            leveler: Mutex::default(),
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
        self.want(Target::Address(addr));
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

    pub fn muted(&self) -> bool {
        self.0.muted.load(Relaxed)
    }

    /// Takes effect right away. [`Sender::send_muted`] tells the computer.
    pub fn set_muted(&self, muted: bool) {
        self.0.muted.store(muted, Relaxed);
    }

    /// Can wait on the network.
    pub fn send_muted(&self) {
        self.0.tell(&Msg::Muted(self.muted()));
    }

    /// Takes effect right away. [`Sender::send_tuning`] tells the computer.
    pub fn tune(&self, change: impl FnOnce(&mut Tuning)) {
        self.0.tune(change);
    }

    /// Can wait on the network.
    pub fn send_tuning(&self) {
        self.0.tell(&Msg::Tuning(self.0.store.get().tuning));
    }

    pub fn camera_off(&self) {
        self.0.camera.store(false, Relaxed);
        *self.0.lens.lock().unwrap() = None;
        if let Some(line) = self.0.live_line() {
            line.film(|f| {
                f.reel.clear();
                (f.next, f.off) = (None, true);
            });
        }
    }

    /// Can wait on the network.
    pub fn set_lens(&self, lens: Lens) {
        *self.0.lens.lock().unwrap() = Some(lens);
        self.0.tell(&Msg::Lens(lens));
    }

    /// Can wait on the network.
    pub fn set_battery(&self, battery: Battery) {
        *self.0.battery.lock().unwrap() = Some(battery);
        self.0.tell(&Msg::Battery(battery));
    }

    pub fn camera_on(&self) {
        self.0.take.fetch_add(1, Relaxed);
        self.0.camera.store(true, Relaxed);
    }

    /// Whether to film in H.264.
    pub fn takes_video(&self) -> bool {
        self.0.video.load(Relaxed)
    }

    /// Mono, 48 kHz, any length. Called straight from the capture thread.
    pub fn push_audio(&self, samples: &[f32]) {
        let Some(line) = self.0.live_line() else { return };
        if self.0.muted.load(Relaxed) {
            line.pending.lock().unwrap().pcm.clear();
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
        // After the noise is gone, so it only hears the voice.
        let mut leveler = self.0.leveler.lock().unwrap();
        let samples = if self.0.level.load(Relaxed) {
            let (l, even) = leveler.get_or_insert_default();
            even.clear();
            l.run(samples, even);
            &even[..]
        } else {
            *leveler = None;
            samples
        };
        let mut p = line.pending.lock().unwrap();
        let Pending { seq, pcm, before, packet } = &mut *p;
        let twice = line.twice.load(Relaxed);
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
                if let Some(wire) = &line.wire {
                    let _ = wire.try_send((*seq, bytes));
                } else {
                    let both = [bytes, *before];
                    let body = if twice && *seq > 0 { both.as_flattened() } else { &both[0] };
                    if line.channel.seal(line.session, *seq, body, packet).is_ok() {
                        let _ = line.udp.send(packet);
                    }
                    *before = bytes;
                }
                *seq += 1;
                pcm.clear();
                if *seq == FILM {
                    // After months. A new call has new numbers.
                    line.channel.close();
                }
            }
        }
        self.0.peak.fetch_max(peak as u32, Relaxed);
    }

    pub fn push_shot(&self, shot: Shot) {
        let Some(line) = self.0.live_line().filter(|_| self.0.camera.load(Relaxed)) else { return };
        let take = self.0.take.load(Relaxed);
        match shot {
            // Sent as soon as the computer has seen the ones before it.
            Shot::Jpeg(jpeg) => {
                let rate = RATES[self.0.store.get().tuning.rate as usize];
                line.film(|f| (f.take, f.next, f.most) = (take, Some(jpeg), (rate * UNDER_WAY_MS / 1000).max(2)));
            }
            Shot::Video { key, age_us, data } => line.film(|f| {
                f.take = take;
                if f.reel.len() >= MOST_IN_LINE {
                    f.reel.clear();
                    f.torn = true;
                    ASKED.refresh();
                }
                if f.torn && !key {
                    return;
                }
                f.torn = false;
                f.reel.push_back((key, clock().wrapping_sub(age_us), data));
            }),
        }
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

    fn tune(&self, change: impl FnOnce(&mut Tuning)) {
        let before = self.store.get().tuning;
        let mut t = before;
        change(&mut t);
        t = t.limited();
        self.boost.store(10f32.powf(t.boost_db as f32 / 20.0).to_bits(), Relaxed);
        self.denoise.store(t.denoise, Relaxed);
        self.level.store(t.level, Relaxed);
        ASKED.set_bits(self.throttle.lock().unwrap().aim(HEIGHTS[t.size as usize], RATES[t.rate as usize]));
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

    fn run(self: &Arc<Self>, discover: bool) {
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
                Target::Address(_) => None,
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
    fn call(self: &Arc<Self>, target: Target, was_live: &mut bool) -> io::Result<()> {
        let (name, addrs) = match target {
            Target::Found(f) => (f.name, f.addrs),
            Target::Address(a) => (a.ip().to_string(), vec![a]),
        };
        self.set(|s| {
            s.phase = Phase::Connecting { name };
            s.error = None;
        });
        let stream = dial(&addrs)?;
        let peer = stream.peer_addr()?;
        let control = stream.try_clone()?;
        let hs = secure::handshake(stream, &self.me, true)?;
        let known = self.store.trusts(&hs.key);
        let any: std::net::IpAddr = if peer.is_ipv4() { Ipv4Addr::UNSPECIFIED.into() } else { Ipv6Addr::UNSPECIFIED.into() };
        let udp = UdpSocket::bind((any, 0))?;
        udp.connect(peer)?;
        // Marks it as a call, which good routers and Wi-Fi chips let through first.
        let _ = socket2::SockRef::from(&udp).set_tos_v4(0xB8);
        // A picture that stands alone is a hundred datagrams at once.
        let _ = socket2::SockRef::from(&udp).set_send_buffer_size(1 << 20);
        let wired = peer.ip().is_loopback() && peer.port() == CABLE_PORT;
        // Not much more than what the computer would hold back anyway.
        let (wire, sound) = wired.then(|| sync_channel(16)).unzip();
        let line = Arc::new(Line {
            session: hs.session,
            channel: hs.channel,
            udp,
            wire,
            pending: Mutex::new(Pending { seq: 0, pcm: Vec::with_capacity(FRAME), before: [0; FRAME * 2], packet: vec![] }),
            twice: AtomicBool::new(false),
            ours: AtomicBool::new(known),
            theirs: AtomicBool::new(false),
            film: Mutex::default(),
            filmed: Condvar::new(),
            cutter: Mutex::default(),
            video: AtomicBool::new(false),
        });
        {
            let mut slot = self.line.lock().unwrap();
            // Asked to stop or go elsewhere while we were dialling.
            if self.stop.load(Relaxed) || self.wanted.lock().unwrap().is_some() || self.status.lock().unwrap().phase == Phase::Idle {
                return Ok(());
            }
            *slot = Some(line.clone());
        }
        if known {
            line.channel.send(&Msg::Accept)?;
        } else {
            let (name, code) = (hs.name.clone(), hs.code);
            self.set(|s| s.phase = Phase::Pairing { name, code, ours: false });
        }
        control.set_read_timeout(Some(Duration::from_secs(6)))?;

        if let Some(sound) = sound {
            let line = Arc::downgrade(&line);
            std::thread::spawn(move || {
                // Over once the line is gone, since that has the other end.
                while let Ok((seq, pcm)) = sound.recv() {
                    let Some(line) = line.upgrade() else { return };
                    if line.channel.send(&Msg::Sound(seq, pcm.to_vec())).is_err() {
                        return;
                    }
                }
            });
        }

        let (pinger, me, id) = (line.clone(), self.clone(), short_id(&hs.key));
        std::thread::spawn(move || {
            while pinger.channel.send(&Msg::Ping).is_ok() {
                // Plugged in meanwhile. A cable beats any Wi-Fi.
                if cfg!(target_os = "android")
                    && !wired
                    && pinger.live()
                    && let Some(c) = discovery::cable().filter(|c| c.id == id)
                {
                    *me.wanted.lock().unwrap() = Some(Target::Found(c));
                    return pinger.channel.close();
                }
                std::thread::sleep(Duration::from_secs(2));
            }
        });

        let camera = line.clone();
        std::thread::spawn(move || camera.roll());

        let result = self.listen(&line, &hs.key, &hs.name, known, was_live);
        line.film(|f| f.over = true);
        line.channel.close();
        result
    }

    fn listen(&self, line: &Line, key: &[u8; 32], name: &str, known: bool, was_live: &mut bool) -> io::Result<()> {
        let mut reader = line.channel.reader()?;
        let mut saved = known;
        loop {
            match reader.read()? {
                Msg::Accept => line.theirs.store(true, Relaxed),
                Msg::Tuning(t) if line.live() => {
                    self.tune(|now| *now = t);
                    // In case both ends changed it at once, this one has the last word.
                    line.channel.send(&Msg::Tuning(self.store.get().tuning))?;
                    (self.notify)();
                }
                Msg::Muted(m) if line.live() => {
                    self.muted.store(m, Relaxed);
                    line.channel.send(&Msg::Muted(m))?;
                    (self.notify)();
                }
                Msg::Seen => line.film(|f| {
                    f.unseen = f.unseen.saturating_sub(1);
                    f.says = true;
                }),
                // Comes before it accepts us.
                Msg::Codecs { video, twice } => {
                    line.video.store(video, Relaxed);
                    line.twice.store(twice, Relaxed);
                }
                Msg::Fresh => ASKED.refresh(),
                Msg::Again(pieces) => {
                    let cutter = line.cutter.lock().unwrap();
                    for sealed in pieces.iter().filter_map(|n| cutter.again(*n)).filter(|s| !s.is_empty()) {
                        let _ = line.udp.send(sealed);
                    }
                }
                Msg::Report(theirs, lost, late) if line.live() => {
                    line.channel.send(&Msg::Echo(theirs, clock()))?;
                    ASKED.set_bits(self.throttle.lock().unwrap().report(lost, late));
                }
                _ => {}
            }
            if !saved && line.ours.load(Relaxed) {
                saved = true;
                self.store.trust(*key, name);
            }
            if line.live() && !*was_live {
                *was_live = true;
                self.video.store(line.video.load(Relaxed), Relaxed);
                line.channel.send(&Msg::Muted(self.muted.load(Relaxed)))?;
                line.channel.send(&Msg::Tuning(self.store.get().tuning))?;
                let lens = *self.lens.lock().unwrap();
                if let Some(l) = lens {
                    line.channel.send(&Msg::Lens(l))?;
                }
                let battery = *self.battery.lock().unwrap();
                if let Some(b) = battery {
                    line.channel.send(&Msg::Battery(b))?;
                }
                self.set(|s| {
                    if s.phase != Phase::Idle {
                        s.phase = Phase::Live { name: name.to_owned() };
                    }
                });
            }
        }
    }
}

fn dial(addrs: &[SocketAddr]) -> io::Result<TcpStream> {
    let start = Instant::now();
    let mut last = io::Error::new(io::ErrorKind::NotFound, "no address");
    for a in addrs {
        match TcpStream::connect_timeout(a, Duration::from_millis(1500)) {
            Ok(s) => {
                // A deep send queue would only make the camera lag.
                let _ = socket2::SockRef::from(&s).set_send_buffer_size(256 * 1024);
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

fn explain(e: &io::Error, during: &Phase) -> String {
    match (e.kind(), during) {
        (_, Phase::Pairing { name, .. }) => format!("{name} didn't confirm the code."),
        (io::ErrorKind::InvalidData, _) => "That device speaks a different version of voxlan.".into(),
        _ => "Couldn't connect. Are both devices on the same network, and is a firewall in the way?".into(),
    }
}
