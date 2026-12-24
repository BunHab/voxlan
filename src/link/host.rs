//! The receiving end: accepts phones, mixes their microphones and hands out camera frames.

use super::discovery::{self, Beacon};
use super::secure::{self, Channel, HEADER, Me, Msg};
use super::{FRAME, Lens, Notify, STREAM_PORT, Tuning};
use crate::audio::jitter::Jitter;
use crate::store::Store;
use std::io;
use std::net::{Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

/// More phones than anyone owns, few enough that strangers can't pile up connections.
const MAX_SOURCES: usize = 8;
/// A 1080p JPEG is well under this.
const MAX_JPEG: usize = 4 << 20;
const PAIRING_TIMEOUT: Duration = Duration::from_secs(90);

/// One connected phone.
pub struct Source {
    pub session: u32,
    pub key: [u8; 32],
    pub name: String,
    pub code: String,
    channel: Channel,
    jitter: Mutex<Jitter>,
    /// A second copy for listening in, since that's another device with its own clock.
    ear: Mutex<Jitter>,
    ours: AtomicBool,
    theirs: AtomicBool,
    muted: AtomicBool,
    tuning: Mutex<Option<Tuning>>,
    /// How often the phone was told to change that, and hasn't answered yet.
    told: AtomicU32,
    lens: Mutex<Option<Lens>>,
    wired: AtomicBool,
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

    /// The sound comes over a USB cable.
    pub fn wired(&self) -> bool {
        self.wired.load(Relaxed)
    }

    /// The camera it's filming with, if it is.
    pub fn lens(&self) -> Option<Lens> {
        *self.lens.lock().unwrap()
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
            self.told.fetch_add(1, Relaxed);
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
}

/// The newest camera frame, as the JPEG it arrived as.
#[derive(Default)]
pub struct Feed {
    state: Mutex<FeedState>,
    fresh: Condvar,
}

#[derive(Default)]
struct FeedState {
    /// First phone to turn its camera on keeps the feed until it turns it off.
    owner: Option<u32>,
    count: u64,
    jpeg: Option<Arc<Vec<u8>>>,
}

impl Feed {
    pub fn on(&self) -> bool {
        self.state.lock().unwrap().owner.is_some()
    }

    /// Waits for a frame newer than `seen`.
    pub fn next(&self, seen: u64, limit: Duration) -> Option<(u64, Arc<Vec<u8>>)> {
        let s = self.state.lock().unwrap();
        let (s, _) = self.fresh.wait_timeout_while(s, limit, |s| s.count <= seen || s.jpeg.is_none()).unwrap();
        (s.count > seen).then(|| s.jpeg.clone().map(|j| (s.count, j))).flatten()
    }

    /// How many frames there have been.
    pub fn count(&self) -> u64 {
        self.state.lock().unwrap().count
    }

    /// Returns true when this frame started the feed.
    fn put(&self, from: u32, jpeg: Vec<u8>) -> bool {
        let mut s = self.state.lock().unwrap();
        let started = s.owner.is_none();
        if *s.owner.get_or_insert(from) == from {
            s.count += 1;
            s.jpeg = Some(Arc::new(jpeg));
            self.fresh.notify_all();
        }
        started
    }

    fn end(&self, from: u32) {
        let mut s = self.state.lock().unwrap();
        if s.owner == Some(from) {
            s.owner = None;
            s.jpeg = None;
        }
    }
}

struct Shared {
    store: Store,
    me: Me,
    /// For phones that ask who's there over a cable.
    reply: Vec<u8>,
    sources: Mutex<Vec<Arc<Source>>>,
    feed: Arc<Feed>,
    listening: AtomicBool,
    /// Nothing goes to the microphone for now.
    hushed: AtomicBool,
    stop: AtomicBool,
    notify: Notify,
}

pub struct Host {
    shared: Arc<Shared>,
    port: u16,
    _beacon: Option<Beacon>,
}

impl Host {
    pub fn start(store: Store, name: &str, discoverable: bool, notify: Notify) -> io::Result<Host> {
        let (tcp, udp) = bind()?;
        let port = tcp.local_addr()?.port();
        let s = store.get();
        let me = Me { secret: s.secret, public: s.public, name: name.to_owned() };
        let beacon = discoverable.then(|| Beacon::start(&me.public, name, port));
        let shared = Arc::new(Shared {
            store,
            reply: discovery::reply(&me.public, name, port),
            me,
            sources: Mutex::default(),
            feed: Arc::default(),
            listening: AtomicBool::new(false),
            hushed: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            notify,
        });
        let s = shared.clone();
        std::thread::Builder::new().name("voxlan-accept".into()).spawn(move || accept(&s, &tcp))?;
        let s = shared.clone();
        std::thread::Builder::new().name("voxlan-audio".into()).spawn(move || receive(&s, &udp))?;
        Ok(Host { shared, port, _beacon: beacon })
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
        // Both threads sit in a blocking call; poke them so they notice.
        let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
        if let Ok(u) = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)) {
            let _ = u.send_to(&[], (Ipv4Addr::LOCALHOST, self.port));
        }
    }
}

/// TCP and UDP on the same number, so discovery only has to mention one.
fn bind() -> io::Result<(TcpListener, UdpSocket)> {
    let at = |port| {
        let tcp = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port))?;
        let udp = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, tcp.local_addr()?.port()))?;
        Ok((tcp, udp))
    };
    at(STREAM_PORT).or_else(|_: io::Error| at(0)).or_else(|_| at(0))
}

fn accept(shared: &Arc<Shared>, tcp: &TcpListener) {
    // Handshakes in flight count too.
    let busy = Arc::new(());
    for stream in tcp.incoming() {
        if shared.stop.load(Relaxed) {
            return;
        }
        let Ok(stream) = stream else {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        };
        if Arc::strong_count(&busy) > MAX_SOURCES {
            continue;
        }
        let (shared, busy) = (shared.clone(), busy.clone());
        std::thread::spawn(move || {
            let _busy = busy;
            if discovery::answer_probe(&stream, &shared.reply).unwrap_or(true) {
                return;
            }
            if let Err(e) = serve(&shared, stream) {
                eprintln!("voxlan: a device left: {e}");
            }
        });
    }
}

fn serve(shared: &Shared, stream: TcpStream) -> io::Result<()> {
    let control = stream.try_clone()?;
    let hs = secure::handshake(stream, &shared.me, false)?;
    let known = shared.store.trusts(&hs.key);
    let source = Arc::new(Source {
        session: hs.session,
        key: hs.key,
        name: hs.name,
        code: hs.code,
        channel: hs.channel,
        jitter: Mutex::default(),
        ear: Mutex::default(),
        ours: AtomicBool::new(known),
        theirs: AtomicBool::new(false),
        muted: AtomicBool::new(false),
        tuning: Mutex::default(),
        told: AtomicU32::new(0),
        lens: Mutex::default(),
        wired: AtomicBool::new(false),
        peak: AtomicU32::new(0),
    });
    {
        let mut all = shared.sources.lock().unwrap();
        // A phone that changed networks comes back before its old connection times out.
        for old in all.iter().filter(|s| s.key == source.key) {
            old.channel.close();
        }
        all.push(source.clone());
    }
    (shared.notify)();
    let result = listen(shared, &source, &control, known);
    shared.sources.lock().unwrap().retain(|s| !Arc::ptr_eq(s, &source));
    shared.feed.end(source.session);
    source.channel.close();
    (shared.notify)();
    result
}

fn listen(shared: &Shared, source: &Source, control: &TcpStream, known: bool) -> io::Result<()> {
    // The sender pings every two seconds, so six of silence means it's gone.
    control.set_read_timeout(Some(Duration::from_secs(6)))?;
    if known {
        source.channel.send(&Msg::Accept)?;
    }
    let started = std::time::Instant::now();
    let mut reader = source.channel.reader()?;
    let mut jpeg = vec![];
    loop {
        match reader.read()? {
            Msg::Accept => source.theirs.store(true, Relaxed),
            Msg::Muted(m) => {
                source.muted.store(m, Relaxed);
                source.jitter.lock().unwrap().muted = m;
                source.ear.lock().unwrap().muted = m;
            }
            Msg::Tuning(t) => {
                // The phone repeats what it was told. While there's more on the way, that's old news.
                let left = source.told.load(Relaxed).saturating_sub(1);
                source.told.store(left, Relaxed);
                if left > 0 {
                    continue;
                }
                *source.tuning.lock().unwrap() = Some(t);
            }
            Msg::Lens(l) => *source.lens.lock().unwrap() = Some(l),
            Msg::Sound(seq, pcm) => {
                if !source.wired.swap(true, Relaxed) {
                    hurry();
                }
                if source.live() {
                    heard(shared, source, seq, &pcm);
                }
                continue;
            }
            Msg::Video(last, part) if source.live() => {
                if jpeg.len() + part.len() > MAX_JPEG {
                    return Err(io::Error::other("camera frame too large"));
                }
                jpeg.extend(part);
                if !last {
                    continue;
                }
                source.channel.send(&Msg::Seen)?;
                if !shared.feed.put(source.session, std::mem::take(&mut jpeg)) {
                    continue;
                }
            }
            Msg::Video(..) => continue,
            Msg::VideoOff => {
                jpeg.clear();
                *source.lens.lock().unwrap() = None;
                shared.feed.end(source.session);
            }
            Msg::Seen => continue,
            Msg::Ping => {
                source.channel.send(&Msg::Ping)?;
                if !source.live() && started.elapsed() > PAIRING_TIMEOUT {
                    return Err(io::Error::new(io::ErrorKind::TimedOut, "nobody confirmed the code"));
                }
                continue;
            }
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
        if let Some(n) = source.channel.open(seq, sealed, &mut pcm) {
            heard(shared, &source, seq, &pcm[..n]);
        }
    }
}

fn heard(shared: &Shared, source: &Source, seq: u32, pcm: &[u8]) {
    if pcm.len() != FRAME * 2 {
        return;
    }
    let frame: [i16; FRAME] = std::array::from_fn(|i| i16::from_le_bytes([pcm[i * 2], pcm[i * 2 + 1]]));
    let peak = frame.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
    source.peak.fetch_max(peak as u32, Relaxed);
    source.jitter.lock().unwrap().push(seq, &frame);
    if shared.listening.load(Relaxed) {
        source.ear.lock().unwrap().push(seq, &frame);
    }
}

const _: () = assert!(HEADER + FRAME * 2 + 16 < 1472, "audio must fit one unfragmented datagram");
