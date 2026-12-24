//! The receiving end: accepts phones over LAN or future wired transports, mixes their
//! microphones, and distributes incoming camera frames.

use super::discovery::Beacon;
use super::secure::{self, Capabilities, Channel, HEADER, Me, Msg, ReadEvent, VideoMeta};
use super::transport::{AcceptedLink, Acceptor, LanAcceptor, LinkProfile};
use super::{FRAME, Notify, Tuning};
use crate::audio::jitter::Jitter;
use crate::camera::codec::{EncodedFrame, VideoCodec};
pub use crate::camera::feed::Feed;
use crate::store::Store;
use std::io;
use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// More phones than anyone owns, few enough that strangers can't pile up connections.
const MAX_SOURCES: usize = 8;
/// Upper bound for a single video frame (1080p JPEG or H.264 IDR is well under this).
const MAX_VIDEO: usize = 4 << 20;
const PAIRING_TIMEOUT: Duration = Duration::from_secs(90);

/// One connected phone.
pub struct Source {
    pub session: u32,
    pub key: [u8; 32],
    pub name: String,
    pub code: String,
    pub profile: LinkProfile,
    channel: Channel,
    jitter: Mutex<Jitter>,
    /// A second copy for listening in, since that's another device with its own clock.
    ear: Mutex<Jitter>,
    ours: AtomicBool,
    theirs: AtomicBool,
    muted: AtomicBool,
    tuning: Mutex<Option<Tuning>>,
    caps: Mutex<Capabilities>,
    peak: AtomicU32,
}

impl Source {
    /// Both people said yes, now or at some earlier time.
    pub fn live(&self) -> bool {
        self.approved() && self.theirs.load(Relaxed)
    }

    pub fn approved(&self) -> bool {
        self.ours.load(Relaxed)
    }

    pub fn muted(&self) -> bool {
        self.muted.load(Relaxed)
    }

    /// `None` until the phone says so.
    pub fn tuning(&self) -> Option<Tuning> {
        *self.tuning.lock().unwrap()
    }

    /// Shows right away. [`Source::send_tuning`] tells the phone.
    pub fn tune(&self, change: impl FnOnce(&mut Tuning)) {
        if let Some(t) = &mut *self.tuning.lock().unwrap() {
            change(t);
            *t = t.limited();
        }
    }

    /// Can wait on the network.
    pub fn send_tuning(&self) {
        if let Some(t) = self.tuning() {
            let _ = self.channel.send(&Msg::Tuning(t));
        }
    }

    pub fn latency_ms(&self) -> f32 {
        let mic = self.jitter.lock().unwrap().latency_ms();
        if mic > 0.0 { mic } else { self.ear.lock().unwrap().latency_ms() }
    }

    /// Loudest sample since the last call, `0.0..=1.0`.
    pub fn take_peak(&self) -> f32 {
        self.peak.swap(0, Relaxed) as f32 / 32768.0
    }

    fn push_pcm(&self, seq: u32, pcm: &[u8], listening: bool) {
        if pcm.len() != FRAME * 2 {
            return;
        }
        let frame: [i16; FRAME] = std::array::from_fn(|i| i16::from_le_bytes([pcm[i * 2], pcm[i * 2 + 1]]));
        let peak = frame.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
        self.peak.fetch_max(peak as u32, Relaxed);
        self.jitter.lock().unwrap().push(seq, &frame);
        if listening {
            self.ear.lock().unwrap().push(seq, &frame);
        }
    }
}

struct Shared {
    store: Store,
    me: Me,
    sources: Mutex<Vec<Arc<Source>>>,
    feed: Arc<Feed>,
    listening: AtomicBool,
    /// Nothing goes to the microphone for now.
    hushed: AtomicBool,
    stop: AtomicBool,
    notify: Notify,
    /// Active connections + handshakes in flight, capped at [`MAX_SOURCES`].
    busy: Arc<()>,
}

pub struct Host {
    shared: Arc<Shared>,
    port: u16,
    wakers: Mutex<Vec<Box<dyn Fn() + Send + Sync>>>,
    _beacon: Option<Beacon>,
}

impl Host {
    pub fn start(store: Store, name: &str, discoverable: bool, notify: Notify) -> io::Result<Host> {
        let (lan, udp) = LanAcceptor::bind()?;
        let port = lan.port();
        let s = store.get();
        let me = Me { secret: s.secret, public: s.public, name: name.to_owned() };
        let beacon = discoverable.then(|| Beacon::start(&me.public, name, port));
        let shared = Arc::new(Shared {
            store,
            me,
            sources: Mutex::default(),
            feed: Arc::default(),
            listening: AtomicBool::new(false),
            hushed: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            notify,
            busy: Arc::new(()),
        });
        let s = shared.clone();
        std::thread::Builder::new().name("voxlan-audio".into()).spawn(move || receive(&s, &udp))?;
        let host = Host { shared, port, wakers: Mutex::default(), _beacon: beacon };
        host.add_acceptor(lan)?;
        Ok(host)
    }

    /// Registers an additional transport acceptor (for example a future USB/wired acceptor) so
    /// connections arriving over that transport share the same pairing, audio, and video pipeline.
    pub fn add_acceptor<A: Acceptor + Sync>(&self, acceptor: A) -> io::Result<()> {
        let acceptor = Arc::new(acceptor);
        let wake_ref = acceptor.clone();
        self.wakers.lock().unwrap().push(Box::new(move || wake_ref.wake()));
        let shared = self.shared.clone();
        let name = format!("voxlan-accept-{:?}", acceptor.kind()).to_lowercase();
        std::thread::Builder::new().name(name).spawn(move || accept_loop(&shared, &*acceptor))?;
        Ok(())
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    pub fn sources(&self) -> Vec<Arc<Source>> {
        self.shared.sources.lock().unwrap().clone()
    }

    pub fn feed(&self) -> Arc<Feed> {
        self.shared.feed.clone()
    }

    pub fn approve(&self, session: u32) {
        if let Some(s) = self.sources().iter().find(|s| s.session == session) {
            self.shared.store.trust(s.key, &s.name);
            s.ours.store(true, Relaxed);
            let _ = s.channel.send(&Msg::Accept);
            (self.shared.notify)();
        }
    }

    pub fn drop_source(&self, session: u32) {
        if let Some(s) = self.sources().iter().find(|s| s.session == session) {
            s.channel.close();
        }
    }

    /// Something the audio output can pull from without holding on to the host.
    pub fn mixer(&self) -> impl Fn(&mut [f32]) + Send + Sync + 'static {
        let (shared, all) = (self.shared.clone(), self.pull(|s| &s.jitter));
        move |out| {
            // Pulled either way, so it's still up to date afterwards.
            all(out);
            if shared.hushed.load(Relaxed) {
                out.fill(0.0);
            }
        }
    }

    /// The same sound again, while [`Host::listen`] is on.
    pub fn ear(&self) -> impl Fn(&mut [f32]) + Send + Sync + 'static {
        self.pull(|s| &s.ear)
    }

    pub fn hush(&self, on: bool) {
        self.shared.hushed.store(on, Relaxed);
    }

    pub fn listen(&self, on: bool) {
        if self.shared.listening.swap(on, Relaxed) != on {
            for s in self.sources() {
                let mut fresh = Jitter::default();
                fresh.muted = s.muted();
                *s.ear.lock().unwrap() = fresh;
            }
        }
    }

    fn pull(&self, buffer: fn(&Source) -> &Mutex<Jitter>) -> impl Fn(&mut [f32]) + Send + Sync + 'static {
        let shared = self.shared.clone();
        move |out| {
            for s in shared.sources.lock().unwrap().iter().filter(|s| s.live()) {
                buffer(s).lock().unwrap().mix(out);
            }
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.shared.stop.store(true, Relaxed);
        for s in self.sources() {
            s.channel.close();
        }
        // Wake all acceptors and the UDP audio thread so they exit promptly.
        for w in self.wakers.lock().unwrap().iter() {
            w();
        }
        if let Ok(u) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)) {
            let _ = u.send_to(&[], (Ipv4Addr::LOCALHOST, self.port));
        }
    }
}

fn accept_loop(shared: &Arc<Shared>, acceptor: &dyn Acceptor) {
    while !shared.stop.load(Relaxed) {
        let Ok(link) = acceptor.accept() else {
            if shared.stop.load(Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        if shared.stop.load(Relaxed) {
            return;
        }
        if Arc::strong_count(&shared.busy) > MAX_SOURCES {
            continue;
        }
        let shared = shared.clone();
        let busy = shared.busy.clone();
        std::thread::spawn(move || {
            let _busy = busy;
            if let Err(e) = serve(&shared, link) {
                eprintln!("voxlan: a device left: {e}");
            }
        });
    }
}

fn serve(shared: &Shared, link: AcceptedLink) -> io::Result<()> {
    let profile = link.profile;
    let hs = secure::handshake_boxed(link.stream, &shared.me, false)?;
    let known = shared.store.trusts(&hs.key);
    let source = Arc::new(Source {
        session: hs.session,
        key: hs.key,
        name: hs.name,
        code: hs.code,
        profile,
        channel: hs.channel,
        jitter: Mutex::default(),
        ear: Mutex::default(),
        ours: AtomicBool::new(known),
        theirs: AtomicBool::new(false),
        muted: AtomicBool::new(false),
        tuning: Mutex::default(),
        caps: Mutex::default(),
        peak: AtomicU32::new(0),
    });
    {
        let mut all = shared.sources.lock().unwrap();
        // A phone that changed networks (or switched between Wi-Fi and wired) comes back before
        // its old connection times out.
        for old in all.iter().filter(|s| s.key == source.key) {
            old.channel.close();
        }
        all.push(source.clone());
    }
    (shared.notify)();
    let result = listen(shared, &source, known);
    shared.sources.lock().unwrap().retain(|s| !Arc::ptr_eq(s, &source));
    shared.feed.end(source.session);
    source.channel.close();
    (shared.notify)();
    result
}

fn listen(shared: &Shared, source: &Arc<Source>, known: bool) -> io::Result<()> {
    // The sender pings every two seconds, so six of silence means it's gone.
    source.channel.set_read_timeout(Some(Duration::from_secs(6)))?;
    // Advertise decode codecs & v2 video capabilities immediately.
    let _ = source.channel.send(&Msg::Caps(Capabilities::local(crate::camera::DECODE_CODECS, source.profile.kind)));
    if known {
        source.channel.send(&Msg::Accept)?;
    }
    let started = std::time::Instant::now();
    let mut reader = source.channel.reader()?;
    let mut frame_buf = Vec::with_capacity(64 * 1024);
    let mut active_meta: Option<VideoMeta> = None;

    let req_source = Arc::downgrade(source);
    let on_keyframe: crate::camera::feed::OnKeyFrameRequest = Arc::new(move || {
        if let Some(s) = req_source.upgrade() {
            let _ = s.channel.send(&Msg::RequestKeyFrame);
        }
    });

    loop {
        let live = source.live();
        match reader.read_into(&mut frame_buf, MAX_VIDEO, live)? {
            ReadEvent::LegacyVideo(last) if live => {
                active_meta = None;
                if !last {
                    continue;
                }
                let next_cap = frame_buf.len().max(64 * 1024);
                let bytes = std::mem::replace(&mut frame_buf, Vec::with_capacity(next_cap));
                source.channel.send(&Msg::Seen)?;
                if !shared.feed.put_frame(source.session, EncodedFrame::mjpeg(bytes), None) {
                    continue;
                }
            }
            ReadEvent::VideoStart(meta, last) if live => {
                active_meta = Some(meta);
                if !last {
                    continue;
                }
                let next_cap = frame_buf.len().max(32 * 1024);
                let bytes = std::mem::replace(&mut frame_buf, Vec::with_capacity(next_cap));
                active_meta = None;
                source.channel.send(&Msg::VideoAck(meta.seq))?;
                let frame = EncodedFrame {
                    codec: meta.codec,
                    keyframe: meta.keyframe,
                    pts_us: meta.pts_us,
                    width: meta.width,
                    height: meta.height,
                    data: Arc::new(bytes),
                };
                let cb = (meta.codec == VideoCodec::H264).then(|| on_keyframe.clone());
                if !shared.feed.put_frame(source.session, frame, cb) {
                    continue;
                }
            }
            ReadEvent::VideoCont(last) if live => {
                if !last {
                    continue;
                }
                let Some(meta) = active_meta.take() else {
                    frame_buf.clear();
                    continue;
                };
                let next_cap = frame_buf.len().max(32 * 1024);
                let bytes = std::mem::replace(&mut frame_buf, Vec::with_capacity(next_cap));
                source.channel.send(&Msg::VideoAck(meta.seq))?;
                let frame = EncodedFrame {
                    codec: meta.codec,
                    keyframe: meta.keyframe,
                    pts_us: meta.pts_us,
                    width: meta.width,
                    height: meta.height,
                    data: Arc::new(bytes),
                };
                let cb = (meta.codec == VideoCodec::H264).then(|| on_keyframe.clone());
                if !shared.feed.put_frame(source.session, frame, cb) {
                    continue;
                }
            }
            ReadEvent::LegacyVideo(_) | ReadEvent::VideoStart(..) | ReadEvent::VideoCont(_) => continue,
            ReadEvent::Msg(msg) => match msg {
                Msg::Accept => source.theirs.store(true, Relaxed),
                Msg::Muted(m) => {
                    source.muted.store(m, Relaxed);
                    source.jitter.lock().unwrap().muted = m;
                    source.ear.lock().unwrap().muted = m;
                }
                Msg::Tuning(t) => *source.tuning.lock().unwrap() = Some(t),
                Msg::Caps(c) => {
                    *source.caps.lock().unwrap() = c;
                    continue;
                }
                Msg::Audio { seq, pcm } if live => {
                    source.push_pcm(seq, &pcm, shared.listening.load(Relaxed));
                    continue;
                }
                Msg::Audio { .. } => continue,
                Msg::VideoOff => {
                    frame_buf.clear();
                    active_meta = None;
                    shared.feed.end(source.session);
                }
                Msg::Seen | Msg::VideoAck(_) | Msg::RequestKeyFrame | Msg::Video(..) | Msg::VideoStart { .. } | Msg::VideoCont { .. } => continue,
                Msg::Ping => {
                    source.channel.send(&Msg::Ping)?;
                    if !source.live() && started.elapsed() > PAIRING_TIMEOUT {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "nobody confirmed the code"));
                    }
                    continue;
                }
            },
        }
        (shared.notify)();
    }
}

/// A game running at the same time shouldn't hold the sound up.
fn hurry() {
    #[cfg(windows)]
    {
        unsafe extern "system" {
            fn GetCurrentThread() -> isize;
            fn SetThreadPriority(thread: isize, priority: i32) -> i32;
        }
        const TIME_CRITICAL: i32 = 15;
        // SAFETY: plain calls into kernel32 about this very thread.
        unsafe { SetThreadPriority(GetCurrentThread(), TIME_CRITICAL) };
    }
    #[cfg(target_os = "macos")]
    // SAFETY: only affects this thread.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
    }
}

fn receive(shared: &Shared, udp: &UdpSocket) {
    hurry();
    let mut buf = [0; 2048];
    let mut pcm = [0; 2048];
    while !shared.stop.load(Relaxed) {
        let Ok((n, _)) = udp.recv_from(&mut buf) else { continue };
        let Some((session, seq, sealed)) = secure::header(&buf[..n]) else { continue };
        let source = shared.sources.lock().unwrap().iter().find(|s| s.session == session && s.live()).cloned();
        let Some(source) = source else { continue };
        if source.channel.open(seq, sealed, &mut pcm) != Some(FRAME * 2) {
            continue;
        }
        source.push_pcm(seq, &pcm[..FRAME * 2], shared.listening.load(Relaxed));
    }
}

const _: () = assert!(HEADER + FRAME * 2 + 16 < 1472, "audio must fit one unfragmented datagram");
