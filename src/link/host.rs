//! The receiving end: accepts phones, mixes their microphones and hands out camera frames.

use super::discovery::{self, Beacon};
use super::film::{Gather, Pace, clock};
use super::secure::{self, Channel, FILM, HEADER, Me, Msg};
use super::{Battery, FRAME, Lens, Notify, STREAM_PORT, Tuning};
use crate::audio::jitter::Jitter;
use crate::camera::{Picture, decode::Decoder};
use crate::store::Store;
use std::collections::VecDeque;
use std::io;
use std::net::{Ipv4Addr, TcpListener, TcpStream, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

/// More phones than anyone owns, few enough that strangers can't pile up connections.
const MAX_SOURCES: usize = 8;
/// A 1080p JPEG is well under this.
const MAX_JPEG: usize = 4 << 20;
const PAIRING_TIMEOUT: Duration = Duration::from_secs(90);
/// How often the phone hears how its pictures are getting through.
const REPORT: Duration = Duration::from_millis(500);

/// What the thread that puts pictures together gets to hear.
enum Reel {
    Piece(u32, Vec<u8>),
    End(u8),
}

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
    battery: Mutex<Option<Battery>>,
    wired: AtomicBool,
    peak: AtomicU32,
    /// Only there once it has filmed.
    reel: Mutex<Option<SyncSender<Reel>>>,
    /// How far the phone's clock is ahead, and how long the answer took that says so.
    ahead: Mutex<Option<(u32, u32)>>,
    delay: AtomicU32,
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

    fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Relaxed);
        self.jitter.lock().unwrap().muted = muted;
        self.ear.lock().unwrap().muted = muted;
    }

    /// The sound comes over a USB cable.
    pub fn wired(&self) -> bool {
        self.wired.load(Relaxed)
    }

    /// The camera it's filming with, if it is.
    pub fn lens(&self) -> Option<Lens> {
        *self.lens.lock().unwrap()
    }

    /// Older phones don't say.
    pub fn battery(&self) -> Option<Battery> {
        *self.battery.lock().unwrap()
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

    /// From the phone's lens to being ready for the screen, in milliseconds. Zero if there's no telling.
    pub fn camera_delay(&self) -> u32 {
        self.delay.load(Relaxed)
    }

    /// Loudest sample since the last call, `0.0..=1.0`.
    pub fn take_peak(&self) -> f32 {
        self.peak.swap(0, Relaxed) as f32 / 32768.0
    }
}

/// The newest camera frame.
#[derive(Default)]
pub struct Feed {
    state: Mutex<FeedState>,
    fresh: Condvar,
}

/// A picture the way the phone sent it, for programs that can unpack it themselves.
pub enum Strip {
    /// H.264. `key` if it stands alone.
    Film {
        key: bool,
        data: Vec<u8>,
    },
    Jpeg(Vec<u8>),
}

struct Tap {
    to: SyncSender<Arc<Strip>>,
    /// It got one that stands alone, and all since.
    going: bool,
}

#[derive(Default)]
struct FeedState {
    /// First phone to turn its camera on keeps the feed until it turns it off.
    owner: Option<u32>,
    count: u64,
    picture: Option<Arc<Picture>>,
    /// When someone last looked.
    looked: Option<Instant>,
    taps: Vec<Tap>,
}

impl Feed {
    pub fn on(&self) -> bool {
        self.state.lock().unwrap().owner.is_some()
    }

    /// Waits for a frame newer than `seen`.
    pub fn next(&self, seen: u64, limit: Duration) -> Option<(u64, Arc<Picture>)> {
        let mut s = self.state.lock().unwrap();
        s.looked = Some(Instant::now());
        let (mut s, _) = self.fresh.wait_timeout_while(s, limit, |s| s.count <= seen || s.picture.is_none()).unwrap();
        s.looked = Some(Instant::now());
        (s.count > seen).then(|| s.picture.clone().map(|p| (s.count, p))).flatten()
    }

    /// Unpacking pictures is work, so only while someone looks.
    fn watched(&self) -> bool {
        self.state.lock().unwrap().looked.is_some_and(|t| t.elapsed() < Duration::from_millis(1500))
    }

    /// Every picture from here on, starting with one that stands alone.
    pub fn tap(&self) -> Receiver<Arc<Strip>> {
        let (to, from) = sync_channel(30);
        self.state.lock().unwrap().taps.push(Tap { to, going: false });
        from
    }

    fn tapped(&self) -> bool {
        !self.state.lock().unwrap().taps.is_empty()
    }

    /// Returns false if someone still needs one that stands alone.
    fn pass(&self, from: u32, strip: Strip) -> bool {
        let (strip, mut s) = (Arc::new(strip), self.state.lock().unwrap());
        if s.owner != Some(from) {
            return true;
        }
        s.taps.retain_mut(|t| {
            if !t.going && matches!(*strip, Strip::Film { key: false, .. }) {
                return true;
            }
            let sent = t.to.try_send(strip.clone());
            // One that fell behind has to start over.
            t.going = sent.is_ok();
            !matches!(sent, Err(TrySendError::Disconnected(_)))
        });
        s.taps.iter().all(|t| t.going)
    }

    /// How many frames there have been.
    pub fn count(&self) -> u64 {
        self.state.lock().unwrap().count
    }

    /// Returns true if it wasn't on before.
    fn start(&self, from: u32) -> bool {
        let mut s = self.state.lock().unwrap();
        let started = s.owner.is_none();
        s.owner.get_or_insert(from);
        started
    }

    fn put(&self, from: u32, picture: Picture) {
        let mut s = self.state.lock().unwrap();
        if s.owner == Some(from) {
            s.count += 1;
            s.picture = Some(Arc::new(picture));
            self.fresh.notify_all();
        }
    }

    fn end(&self, from: u32) {
        let mut s = self.state.lock().unwrap();
        if s.owner == Some(from) {
            s.owner = None;
            s.picture = None;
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

    /// Tells every phone to be quiet, or to go on if they all are.
    pub fn toggle_mute(&self) {
        let phones: Vec<_> = self.sources().into_iter().filter(|s| s.live()).collect();
        let mute = !phones.iter().all(|s| s.muted());
        for s in phones {
            // Right away. Older ones don't listen either.
            s.set_muted(mute);
            let _ = s.channel.send(&Msg::Muted(mute));
        }
        (self.shared.notify)();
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
        // Pictures come as a hundred datagrams at once.
        let _ = socket2::SockRef::from(&udp).set_recv_buffer_size(2 << 20);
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

fn serve(shared: &Arc<Shared>, stream: TcpStream) -> io::Result<()> {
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
        battery: Mutex::default(),
        wired: AtomicBool::new(false),
        peak: AtomicU32::new(0),
        reel: Mutex::default(),
        ahead: Mutex::default(),
        delay: AtomicU32::new(0),
    });
    // Finding out can take a moment. Once it's on the list the user may accept it, which has to come second.
    source.channel.send(&Msg::Codecs { video: decodes(), twice: true })?;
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
    *source.reel.lock().unwrap() = None;
    shared.feed.end(source.session);
    source.channel.close();
    (shared.notify)();
    result
}

fn listen(shared: &Arc<Shared>, source: &Arc<Source>, control: &TcpStream, known: bool) -> io::Result<()> {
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
            Msg::Muted(m) => source.set_muted(m),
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
            Msg::Battery(b) => *source.battery.lock().unwrap() = Some(b),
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
                let started = shared.feed.start(source.session);
                if shared.feed.tapped() {
                    shared.feed.pass(source.session, Strip::Jpeg(jpeg.clone()));
                }
                shared.feed.put(source.session, Picture::Jpeg(std::mem::take(&mut jpeg)));
                if !started {
                    continue;
                }
            }
            Msg::Video(..) => continue,
            Msg::Film(n, piece) => {
                if source.live() {
                    filmed(shared, source, Reel::Piece(n, piece));
                }
                continue;
            }
            Msg::VideoOff(take) => {
                jpeg.clear();
                if source.reel.lock().unwrap().is_some() {
                    filmed(shared, source, Reel::End(take));
                }
                *source.lens.lock().unwrap() = None;
                shared.feed.end(source.session);
            }
            Msg::Echo(ours, theirs) => {
                let trip = clock().wrapping_sub(ours);
                let mut ahead = source.ahead.lock().unwrap();
                // The quickest says it best. Clocks drift, so it doesn't count forever.
                if ahead.is_none_or(|(_, best)| trip <= best + best / 50 + 50) {
                    *ahead = Some((theirs.wrapping_sub(ours.wrapping_add(trip / 2)), trip));
                } else if let Some((_, best)) = &mut *ahead {
                    *best += *best / 50 + 50;
                }
                continue;
            }
            Msg::Seen | Msg::Codecs { .. } | Msg::Fresh | Msg::Again(_) | Msg::Report(..) => continue,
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

fn receive(shared: &Arc<Shared>, udp: &UdpSocket) {
    hurry();
    let mut buf = [0; 2048];
    // Or a piece of film.
    let mut pcm = [0; 2048];
    while !shared.stop.load(Relaxed) {
        let Ok((n, _)) = udp.recv_from(&mut buf) else { continue };
        let Some((session, seq, sealed)) = secure::header(&buf[..n]) else { continue };
        let source = shared.sources.lock().unwrap().iter().find(|s| s.session == session && s.live()).cloned();
        let Some(source) = source else { continue };
        let Some(n) = source.channel.open(seq, sealed, &mut pcm) else { continue };
        if seq >= FILM {
            filmed(shared, &source, Reel::Piece(seq - FILM, pcm[..n].to_vec()));
        } else {
            heard(shared, &source, seq, &pcm[..n]);
        }
    }
}

/// Whether this computer can show H.264. Finding out takes a moment, but only once.
fn decodes() -> bool {
    static CAN: OnceLock<bool> = OnceLock::new();
    // On a thread of its own, as decoders are picky about those.
    *CAN.get_or_init(|| std::thread::spawn(|| Decoder::new().is_some()).join().unwrap_or(false))
}

fn filmed(shared: &Arc<Shared>, source: &Arc<Source>, what: Reel) {
    let mut reel = source.reel.lock().unwrap();
    let to = reel.get_or_insert_with(|| {
        let (to, from) = sync_channel(2048);
        // It ends with the source, so it can't be what keeps that around.
        let (shared, source) = (shared.clone(), Arc::downgrade(source));
        std::thread::spawn(move || {
            hurry();
            project(&shared, &source, &from);
        });
        to
    });
    let _ = match what {
        Reel::End(_) => to.send(what).is_ok(),
        // With that much in line, a few more lost ones don't matter.
        Reel::Piece(..) => to.try_send(what).is_ok(),
    };
}

/// Turns pieces into pictures and hands them out, evenly spaced.
fn project(shared: &Shared, source: &Weak<Source>, from: &Receiver<Reel>) {
    hurry();
    let Some(mut decoder) = Decoder::new() else { return };
    let (mut gather, mut pace) = (Gather::default(), Pace::default());
    let mut ready: VecDeque<(Instant, u32, Option<Picture>, Strip)> = VecDeque::new();
    // Pictures went by without being decoded, so the next one has to stand alone.
    let mut blind = false;
    let mut begged = Instant::now();
    let mut reported = Instant::now();
    loop {
        let now = Instant::now();
        let nap = match ready.front() {
            Some((due, ..)) => due.saturating_duration_since(now),
            None if shared.feed.on() => Duration::from_millis(10),
            None => Duration::from_secs(1),
        };
        let what = match from.recv_timeout(nap) {
            Ok(what) => Some(what),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let Some(source) = source.upgrade() else { return };
        let now = Instant::now();
        match what {
            Some(Reel::Piece(n, body)) => {
                if gather.push(n, &body, now) && shared.feed.start(source.session) {
                    (shared.notify)();
                }
            }
            Some(Reel::End(take)) => {
                gather.end(take);
                ready.clear();
                source.delay.store(0, Relaxed);
                shared.feed.end(source.session);
                (shared.notify)();
            }
            None => {}
        }
        let (watched, tapped) = (shared.feed.watched(), shared.feed.tapped());
        if !watched && !tapped {
            gather.start_over();
            ready.clear();
            continue;
        }

        while let Some(whole) = gather.next(now) {
            // OBS does that on its own, so with the window closed there's nothing to do here.
            blind = !watched || blind && !whole.key;
            let picture = if blind { Ok(None) } else { decoder.decode(&whole.data) };
            if picture.is_err() {
                gather.start_over();
                continue;
            }
            let wait = pace.wait(whole.at, clock());
            let strip = Strip::Film { key: whole.key, data: whole.data };
            ready.push_back((Instant::now() + wait, whole.at, picture.ok().flatten().map(Picture::Video), strip));
        }
        let mut behind = watched && blind;
        while ready.front().is_some_and(|(due, ..)| *due <= Instant::now()) {
            let Some((_, at, picture, strip)) = ready.pop_front() else { break };
            if let Some(picture) = picture {
                shared.feed.put(source.session, picture);
            }
            behind |= tapped && !shared.feed.pass(source.session, strip);
            if let Some((ahead, _)) = *source.ahead.lock().unwrap() {
                let took = clock().wrapping_add(ahead).wrapping_sub(at) as i32 / 1000;
                let before = source.delay.load(Relaxed) as i32;
                let smooth = if before == 0 { took } else { before + (took - before) / 8 };
                source.delay.store(smooth.clamp(1, 5000) as u32, Relaxed);
            }
        }

        let (again, mut fresh) = gather.wants(now);
        if behind && now - begged > Duration::from_millis(300) {
            fresh = true;
        }
        if !again.is_empty() {
            let _ = source.channel.send(&Msg::Again(again));
        }
        if fresh {
            begged = now;
            let _ = source.channel.send(&Msg::Fresh);
        }
        if shared.feed.on() && now - reported > REPORT {
            reported = now;
            let _ = source.channel.send(&Msg::Report(clock(), gather.take_lost(), pace.take_late()));
        }
    }
}

/// One frame of sound, and maybe the one before it again in case that got lost.
fn heard(shared: &Shared, source: &Source, seq: u32, pcm: &[u8]) {
    let (pcm, before) = pcm.split_at(pcm.len().min(FRAME * 2));
    if pcm.len() != FRAME * 2 || source.muted() {
        return;
    }
    if before.len() == FRAME * 2
        && let Some(seq) = seq.checked_sub(1)
    {
        heard(shared, source, seq, before);
    }
    let frame: [i16; FRAME] = std::array::from_fn(|i| i16::from_le_bytes([pcm[i * 2], pcm[i * 2 + 1]]));
    let peak = frame.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
    source.peak.fetch_max(peak as u32, Relaxed);
    source.jitter.lock().unwrap().push(seq, &frame);
    if shared.listening.load(Relaxed) {
        source.ear.lock().unwrap().push(seq, &frame);
    }
}

const _: () = assert!(HEADER + FRAME * 4 + 16 < 1472, "audio must fit one unfragmented datagram");
