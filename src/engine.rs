//! Runs the whole show off the UI thread, so audio keeps flowing with the window closed or the
//! phone locked. The UI reads [`View`] and calls the methods on [`Engine`]; that's all it does.

use crate::audio::capture::Mic;
use crate::audio::output::{self, Speaker};
use crate::camera::{self, Camera, Shot, web::Web};
use crate::link::host::{Feed, Host};
use crate::link::sender::{Phase, Sender, Status};
#[cfg(not(any(target_os = "ios", target_os = "android")))]
use crate::link::usb::Usb;
use crate::link::{Battery, Cable, Lens, Notify, Tuning, discovery};
use crate::store::{Store, device_name};
use rune::{Live, NativeSurface};
use std::net::{Ipv4Addr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Phones send, computers receive, unless told otherwise.
pub const SENDS_BY_DEFAULT: bool = cfg!(any(target_os = "ios", target_os = "android"));
/// How often to look for a newer voxlan, and how soon again if that didn't work.
const NEWS: Duration = Duration::from_secs(24 * 3600);
const NO_NEWS: Duration = Duration::from_secs(3600);
const METER: Duration = Duration::from_millis(50);
/// How often to look at the battery, which is plenty for how fast it changes.
const BATTERY: Duration = Duration::from_secs(60);
/// The camera waits this long for the computer to come back, say on a cable.
const RECONNECT: Duration = Duration::from_secs(5);

/// Everything the window shows.
#[derive(Clone, Debug, PartialEq)]
pub enum View {
    Send(SendView),
    Receive(ReceiveView),
}

#[derive(Clone, Debug, PartialEq)]
pub struct SendView {
    pub status: Status,
    pub muted: bool,
    pub tuning: Tuning,
    /// See [`crate::store::Settings::patience`].
    pub patience: u32,
    /// `Some(front)` while filming.
    pub camera: Option<bool>,
    /// What that camera can do, once it has said so.
    pub lens: Option<Lens>,
    pub trouble: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReceiveView {
    /// For typing in by hand when discovery is blocked.
    pub address: String,
    pub phones: Vec<Phone>,
    pub outputs: Vec<Output>,
    pub output: Option<Output>,
    pub camera_url: Option<String>,
    /// Camera frames that made it to the screen over the last second.
    pub fps: u32,
    /// How long they took to get here. Zero if there's no telling.
    pub camera_ms: u32,
    /// The phone is playing through the speakers right now.
    pub listening: bool,
    /// See [`crate::store::Settings::mute_tests`].
    pub mute_tests: bool,
    /// voxlan's own microphone could be added to this computer, but hasn't been.
    pub can_add_mic: bool,
    /// Whether other apps can pick voxlan as their webcam. `None` if this system doesn't let it.
    pub webcam: Option<bool>,
    /// See [`crate::store::Settings::usb`].
    pub usb: Cable,
    pub trouble: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Phone {
    pub session: u32,
    pub name: String,
    pub code: String,
    pub approved: bool,
    pub live: bool,
    pub muted: bool,
    /// Older phones don't say, nor do computers.
    pub battery: Option<Battery>,
    /// Older phones don't say.
    pub tuning: Option<Tuning>,
    pub lens: Option<Lens>,
    /// On a USB cable.
    pub wired: bool,
    pub latency_ms: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    pub id: String,
    pub name: String,
    pub cable: bool,
}

enum Role {
    Send(Arc<Sender>),
    Receive(Arc<Host>, Option<Arc<Web>>),
}

impl Role {
    fn start(sends: bool, store: &Store, notify: &Notify) -> Result<Role, String> {
        if sends {
            return Ok(Role::Send(Arc::new(Sender::start(store.clone(), &device_name(), true, notify.clone()))));
        }
        let host = Host::start(store.clone(), &device_name(), true, notify.clone()).map_err(|e| format!("Couldn't open a port: {e}"))?;
        let web = Web::start(host.feed()).ok().map(Arc::new);
        Ok(Role::Receive(Arc::new(host), web))
    }
}

struct Inner {
    store: Store,
    role: Mutex<Option<Role>>,
    view: Mutex<View>,
    ui: Mutex<Option<rune::Waker>>,
    bell: Bell,
    muted: AtomicBool,
    camera: Mutex<Option<bool>>,
    trouble: Mutex<Option<String>>,
    /// Nobody is looking at a hidden window, so don't decode or animate for it.
    visible: AtomicBool,
    /// Camera frames handed to the window so far.
    shown: AtomicU64,
    listen: AtomicBool,
    /// The list of audio devices is out of date.
    stale: AtomicBool,
    news: Mutex<Option<String>>,
    /// When to look again. `None` while that's going on.
    next_news: Mutex<Option<Instant>>,
    /// Along with the port it's for.
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    usb: Mutex<Option<(u16, Usb)>>,
}

/// Wakes the engine's thread.
#[derive(Default)]
struct Bell {
    rung: Mutex<bool>,
    cond: Condvar,
}

impl Bell {
    fn ring(&self) {
        *self.rung.lock().unwrap() = true;
        self.cond.notify_one();
    }

    fn wait(&self, limit: Duration) -> bool {
        let (mut rung, _) = self.cond.wait_timeout_while(self.rung.lock().unwrap(), limit, |r| !*r).unwrap();
        std::mem::take(&mut *rung)
    }
}

#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
    /// How loud it is, as a scale for the rings around the microphone.
    pub glow: Live<f32>,
    pub preview: NativeSurface,
}

impl Engine {
    /// There is only ever one. Android can throw the window away while the phone sleeps and make
    /// a new one later, which should pick up where the old one was.
    pub fn start(ui: rune::Waker) -> Engine {
        static ONE: Mutex<Option<Engine>> = Mutex::new(None);
        let mut one = ONE.lock().unwrap();
        if let Some(e) = &*one {
            e.preview.set_waker(ui.clone());
            *e.inner.ui.lock().unwrap() = Some(ui);
            return e.clone();
        }
        one.insert(Engine::new(ui)).clone()
    }

    fn new(ui: rune::Waker) -> Engine {
        // Without it, pictures would only be drawn when something else changes, like the meter.
        let preview = NativeSurface::new();
        preview.set_waker(ui.clone());
        let store = Store::open();
        let settings = store.get();
        let sends = settings.sends.unwrap_or(SENDS_BY_DEFAULT);
        let engine = Engine {
            inner: Arc::new(Inner {
                view: Mutex::new(blank(sends)),
                store,
                role: Mutex::default(),
                ui: Mutex::new(Some(ui)),
                bell: Bell::default(),
                muted: AtomicBool::new(false),
                camera: Mutex::default(),
                trouble: Mutex::default(),
                visible: AtomicBool::new(true),
                shown: AtomicU64::new(0),
                listen: AtomicBool::new(false),
                stale: AtomicBool::new(false),
                news: Mutex::default(),
                next_news: Mutex::new(Some(Instant::now())),
                #[cfg(not(any(target_os = "ios", target_os = "android")))]
                usb: Mutex::default(),
            }),
            glow: Live::new(glow(0.0)),
            preview,
        };
        engine.inner.become_role(sends);
        let e = engine.clone();
        std::thread::Builder::new().name("voxlan-engine".into()).spawn(move || e.run()).expect("thread");
        engine
    }

    /// The version of a newer voxlan, if there is one, and whether anyone wants to know.
    pub fn news(&self) -> (Option<String>, bool) {
        let wanted = self.inner.store.get().news;
        (self.inner.news.lock().unwrap().clone().filter(|_| wanted), wanted)
    }

    pub fn toggle_news(&self) {
        self.inner.store.update(|s| s.news ^= true);
        self.inner.redraw();
        self.inner.bell.ring();
    }

    fn look_for_news(&self) {
        let e = self.clone();
        std::thread::spawn(move || {
            let mut wait = NEWS;
            match crate::news::newer() {
                Ok(found) => *e.inner.news.lock().unwrap() = found,
                Err(why) => {
                    eprintln!("voxlan: no news: {why}");
                    wait = NO_NEWS;
                }
            }
            *e.inner.next_news.lock().unwrap() = Some(Instant::now() + wait);
            e.inner.redraw();
        });
    }

    pub fn view(&self) -> View {
        self.inner.view.lock().unwrap().clone()
    }

    pub fn set_sends(&self, sends: bool) {
        self.inner.store.update(|s| s.sends = Some(sends));
        *self.inner.camera.lock().unwrap() = None;
        *self.inner.view.lock().unwrap() = blank(sends);
        self.inner.become_role(sends);
        self.inner.bell.ring();
    }

    pub fn set_visible(&self, visible: bool) {
        self.inner.visible.store(visible, Relaxed);
        if visible && self.sender().is_some() {
            // Old news from while the phone was asleep. It comes back if it's still true.
            *self.inner.trouble.lock().unwrap() = None;
        }
        self.inner.bell.ring();
    }

    fn sender(&self) -> Option<Arc<Sender>> {
        match &*self.inner.role.lock().unwrap() {
            Some(Role::Send(s)) => Some(s.clone()),
            _ => None,
        }
    }

    fn host(&self) -> Option<Arc<Host>> {
        match &*self.inner.role.lock().unwrap() {
            Some(Role::Receive(h, _)) => Some(h.clone()),
            _ => None,
        }
    }

    /// Runs a command that may touch the network without holding up a frame.
    fn sending(&self, f: impl FnOnce(&Sender) + Send + 'static) {
        if let Some(s) = self.sender() {
            let e = self.clone();
            std::thread::spawn(move || {
                f(&s);
                e.inner.bell.ring();
            });
        }
    }

    /// This device's microphone, or all the phones that are connected.
    pub fn toggle_mute(&self) {
        if let Some(s) = self.sender() {
            s.set_muted(!s.muted());
            self.sending(|s| s.send_muted());
        } else if let Some(h) = self.host() {
            std::thread::spawn(move || h.toggle_mute());
        }
        self.inner.bell.ring();
    }

    /// See [`crate::store::Settings::mute_key`].
    pub fn mute_key(&self) -> Option<String> {
        self.inner.store.get().mute_key
    }

    pub fn set_mute_key(&self, key: Option<String>) {
        self.inner.store.update(|s| s.mute_key = key);
    }

    /// `None` turns it off; `Some(true)` is the side facing you.
    pub fn set_camera(&self, camera: Option<bool>) {
        *self.inner.camera.lock().unwrap() = camera;
        *self.inner.trouble.lock().unwrap() = None;
        // These were about what it was pointed at.
        self.tune(None, |t| (t.zoom, t.focus, t.torch) = (10, 0, false));
    }

    pub fn pick(&self, id: [u8; 8]) {
        self.sending(move |s| s.pick(id));
    }

    /// False if that isn't an address.
    pub fn connect(&self, address: &str) -> bool {
        let addr = discovery::parse_address(address);
        if let Some(a) = addr {
            self.sending(move |s| s.connect(a));
        }
        addr.is_some()
    }

    pub fn confirm_code(&self) {
        self.sending(|s| s.approve());
    }

    pub fn disconnect(&self) {
        self.sending(|s| s.disconnect());
    }

    pub fn search(&self) {
        self.sending(|s| s.resume());
    }

    pub fn approve(&self, session: u32) {
        if let Some(h) = self.host() {
            std::thread::spawn(move || h.approve(session));
        }
    }

    pub fn drop_phone(&self, session: u32) {
        if let Some(h) = self.host() {
            h.drop_source(session);
        }
    }

    pub fn set_output(&self, id: Option<String>) {
        self.inner.store.update(|s| s.output = id);
        self.inner.bell.ring();
    }

    /// Changes a phone's microphone, or this device's own without one.
    pub fn tune(&self, phone: Option<u32>, change: impl FnOnce(&mut Tuning)) {
        match phone {
            None => {
                if let Some(s) = self.sender() {
                    s.tune(change);
                    self.sending(|s| s.send_tuning());
                }
            }
            Some(session) => {
                if let Some(p) = self.host().and_then(|h| h.sources().into_iter().find(|s| s.session == session)) {
                    p.tune(change);
                    std::thread::spawn(move || p.send_tuning());
                }
            }
        }
        self.inner.bell.ring();
    }

    pub fn set_patience(&self, seconds: u32) {
        self.inner.store.update(|s| s.patience = seconds);
        self.inner.bell.ring();
    }

    pub fn toggle_mute_tests(&self) {
        self.inner.store.update(|s| s.mute_tests ^= true);
        self.inner.bell.ring();
    }

    pub fn toggle_usb(&self) {
        self.inner.store.update(|s| s.usb ^= true);
        self.inner.bell.ring();
    }

    /// Plays the phone through the speakers as it comes in.
    pub fn toggle_listen(&self) {
        *self.inner.trouble.lock().unwrap() = None;
        match self.view() {
            // That's where it goes to begin with.
            View::Receive(ReceiveView { output: Some(o), .. }) if !o.cable => self.inner.store.update(|s| s.output = None),
            _ => drop(self.inner.listen.fetch_xor(true, Relaxed)),
        }
        self.inner.bell.ring();
    }

    /// Asks for an administrator, then other apps can pick "voxlan" as their mic.
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    pub fn add_mic(&self) {
        use crate::audio::driver;
        static BUSY: AtomicBool = AtomicBool::new(false);
        if BUSY.swap(true, Relaxed) {
            return;
        }
        let e = self.clone();
        std::thread::spawn(move || {
            *e.inner.trouble.lock().unwrap() = None;
            match driver::install() {
                Ok(true) => {
                    if let Some(d) = output::devices().iter().find(|d| driver::is_ours(d.id(), d.name())) {
                        e.set_output(Some(d.id().to_owned()));
                    }
                }
                Ok(false) => {}
                Err(why) => e.inner.complain()(format!("Couldn't add the microphone: {why}.")),
            }
            BUSY.store(false, Relaxed);
            e.inner.stale.store(true, Relaxed);
            e.inner.bell.ring();
        });
    }

    #[cfg(any(target_os = "ios", target_os = "android"))]
    pub fn add_mic(&self) {}

    /// Lets other apps pick "voxlan" as their webcam, or stops that.
    #[cfg(any(windows, target_os = "linux"))]
    pub fn toggle_webcam(&self) {
        use crate::camera::webcam;
        static BUSY: AtomicBool = AtomicBool::new(false);
        if BUSY.swap(true, Relaxed) {
            return;
        }
        let e = self.clone();
        std::thread::spawn(move || {
            *e.inner.trouble.lock().unwrap() = None;
            let (done, what) = if webcam::added() { (webcam::remove(), "remove") } else { (webcam::add(), "add") };
            if let Err(why) = done {
                e.inner.complain()(format!("Couldn't {what} the webcam: {why}."));
            }
            BUSY.store(false, Relaxed);
            e.inner.stale.store(true, Relaxed);
            e.inner.bell.ring();
        });
    }

    #[cfg(not(any(windows, target_os = "linux")))]
    pub fn toggle_webcam(&self) {}

    /// Shows what went wrong.
    pub fn complain(&self, why: String) {
        self.inner.complain()(why);
    }

    /// Nothing is left running that voxlan started.
    pub fn quit(&self) {
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        drop(self.inner.usb.lock().unwrap().take());
    }

    fn run(self) {
        let mut work = Work::default();
        let mut last_look = Instant::now() - Duration::from_secs(9);
        loop {
            let metering = work.live && self.inner.visible.load(Relaxed);
            let rung = self.inner.bell.wait(if metering { METER } else { Duration::from_secs(1) });
            if rung || last_look.elapsed() > Duration::from_secs(1) {
                last_look = Instant::now();
                if self.inner.store.get().news && self.inner.next_news.lock().unwrap().take_if(|at| *at <= Instant::now()).is_some() {
                    self.look_for_news();
                }
                let view = match (self.sender(), self.host()) {
                    (Some(s), _) => work.send(&self, &s),
                    (_, Some(h)) => work.receive(&self, &h),
                    _ => self.view(),
                };
                self.show(view);
            }
            let peak = match (self.sender(), self.host()) {
                (Some(s), _) => s.take_peak(),
                (_, Some(h)) => h.sources().iter().map(|s| s.take_peak()).fold(0.0, f32::max),
                _ => 0.0,
            };
            work.level = to_meter(peak).max(work.level * 0.75);
            if work.level < 0.01 || !work.live {
                work.level = 0.0;
            }
            if metering || !work.live {
                self.glow.set(glow(work.level));
            }
        }
    }

    fn show(&self, view: View) {
        let mut shown = self.inner.view.lock().unwrap();
        if *shown == view {
            return;
        }
        // The user may have switched sides while this was being put together.
        if std::mem::discriminant(&*shown) == std::mem::discriminant(&view) {
            *shown = view;
        }
        drop(shown);
        self.inner.redraw();
    }
}

impl Inner {
    fn redraw(&self) {
        if let Some(w) = &*self.ui.lock().unwrap() {
            w();
        }
    }

    fn become_role(self: &Arc<Self>, sends: bool) {
        let notify = self.ringer();
        // The old one goes first: it holds the port the new one may want.
        drop(self.role.lock().unwrap().take());
        match Role::start(sends, &self.store, &notify) {
            Ok(r) => {
                if let Role::Send(s) = &r {
                    s.set_muted(self.muted.load(Relaxed));
                }
                *self.role.lock().unwrap() = Some(r);
                *self.trouble.lock().unwrap() = None;
            }
            Err(e) => *self.trouble.lock().unwrap() = Some(e),
        }
    }

    fn ringer(self: &Arc<Self>) -> Notify {
        let me = Arc::downgrade(self);
        Arc::new(move || {
            if let Some(me) = me.upgrade() {
                me.bell.ring();
            }
        })
    }

    fn complain(self: &Arc<Self>) -> Arc<dyn Fn(String) + Send + Sync> {
        let me = Arc::downgrade(self);
        Arc::new(move |e| {
            if let Some(me) = me.upgrade() {
                *me.trouble.lock().unwrap() = Some(e);
                me.bell.ring();
            }
        })
    }
}

/// Hardware the engine's thread owns, opened only while there's a use for it.
#[derive(Default)]
struct Work {
    mic: Option<Mic>,
    /// When the mic refused to start, so we don't hammer it.
    mic_failed: Option<Instant>,
    camera: Option<Camera>,
    /// What the computer was last told about it.
    lens: Option<Lens>,
    /// The same, and when to look again.
    battery: (Option<Battery>, Option<Instant>),
    speaker: Option<Speaker>,
    /// For listening in.
    ear: Option<Speaker>,
    /// Phones we've already said are running out.
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    warned: Vec<String>,
    previewing: Arc<AtomicBool>,
    #[cfg(any(windows, target_os = "linux"))]
    webcamming: Arc<AtomicBool>,
    webcam: Option<bool>,
    /// The system's own parts have been looked after once.
    settled: bool,
    /// When the camera's frames were last counted, how many had been handed to the window and drawn
    /// by then, and the rate since.
    frames: Option<(Instant, (u64, u64), u32)>,
    last_live: Option<Instant>,
    live: bool,
    /// What Android was last told about quitting.
    #[cfg(target_os = "android")]
    quit_in: Option<Option<Duration>>,
    level: f32,
    outputs: Vec<Output>,
    outputs_at: Option<Instant>,
    address: String,
}

impl Work {
    fn send(&mut self, e: &Engine, s: &Arc<Sender>) -> View {
        self.speaker = None;
        self.ear = None;
        e.inner.listen.store(false, Relaxed);
        let status = s.status();
        self.live = matches!(status.phase, Phase::Live { .. });
        if self.live {
            self.last_live = Some(Instant::now());
        } else if status.phase == Phase::Idle || self.last_live.is_none_or(|t| t.elapsed() > RECONNECT) {
            *e.inner.camera.lock().unwrap() = None;
        }
        e.quit();

        let settings = e.inner.store.get();
        let patience = settings.patience();
        #[cfg(target_os = "android")]
        {
            let company = self.live || matches!(status.phase, Phase::Pairing { .. });
            let quit_in = if company { None } else { patience };
            if self.quit_in != Some(quit_in) {
                self.quit_in = Some(quit_in);
                crate::android::quit_in(quit_in);
            }
        }

        // An iPhone only keeps running in the background while the mic is on, so leave it on while
        // the computer is away for a bit. Android has a service for that.
        let lingers = cfg!(target_os = "ios") && status.phase != Phase::Idle;
        let wanted = self.live || (lingers && self.last_live.is_some_and(|t| patience.is_none_or(|p| t.elapsed() < p)));
        if !wanted {
            self.mic = None;
            self.mic_failed = None;
        } else if self.live && self.mic.is_none() && self.mic_failed.is_none_or(|t| t.elapsed() > Duration::from_secs(5)) {
            let to = Arc::downgrade(s);
            let push = Arc::new(move |pcm: &[f32]| {
                if let Some(s) = to.upgrade() {
                    s.push_audio(pcm);
                }
            });
            match Mic::start(push, e.inner.complain()) {
                Ok(m) => {
                    self.mic = Some(m);
                    self.mic_failed = None;
                }
                Err(why) => {
                    self.mic_failed = Some(Instant::now());
                    *e.inner.trouble.lock().unwrap() = Some(why);
                }
            }
        }

        if self.live && self.battery.1.is_none_or(|at| at <= Instant::now()) {
            let now = crate::battery::read();
            // An iPhone takes a moment the first time.
            let wait = if now.is_none() && self.battery.1.is_none() { Duration::from_secs(2) } else { BATTERY };
            self.battery.1 = Some(Instant::now() + wait);
            if let Some(b) = now.filter(|_| now != self.battery.0) {
                self.battery.0 = now;
                e.sending(move |s| s.set_battery(b));
            }
        }

        // The computer may have changed it. This outlasts switching sides.
        let muted = s.muted();
        e.inner.muted.store(muted, Relaxed);

        let look = settings.tuning.into();
        let want = e.inner.camera.lock().unwrap().map(|front| (front, settings.tuning.size, settings.tuning.rate, s.takes_video()));
        if self.camera.as_ref().map(|c| c.settings) != want {
            self.camera = None;
            match want {
                None => {
                    self.lens = None;
                    s.camera_off();
                }
                Some(asked) => {
                    s.camera_on();
                    let to = Arc::downgrade(s);
                    let push = Arc::new(move |shot: Shot| {
                        if let Some(s) = to.upgrade() {
                            s.push_shot(shot);
                        }
                    });
                    let complain = e.inner.complain();
                    let inner = Arc::downgrade(&e.inner);
                    let fail = Arc::new(move |why| {
                        if let Some(i) = inner.upgrade() {
                            *i.camera.lock().unwrap() = None;
                        }
                        complain(why);
                    });
                    match Camera::start(asked, look, push, fail.clone()) {
                        Ok(c) => self.camera = Some(c),
                        Err(why) => {
                            s.camera_off();
                            fail(why);
                        }
                    }
                }
            }
        }
        let mut lens = None;
        if let Some(c) = &mut self.camera {
            c.look(look);
            lens = *camera::LENS.lock().unwrap();
        }
        if let Some(l) = lens.filter(|_| lens != self.lens) {
            self.lens = lens;
            e.sending(move |s| s.set_lens(l));
        }
        View::Send(SendView {
            status,
            muted,
            tuning: settings.tuning,
            patience: settings.patience,
            camera: self.camera.as_ref().map(|c| c.settings.0),
            lens,
            trouble: e.inner.trouble.lock().unwrap().clone(),
        })
    }

    /// Says so once when a phone runs low, as the window is usually closed by then.
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    fn warn(&mut self, phones: &[Phone]) {
        for p in phones.iter().filter(|p| p.live) {
            let Some(b) = p.battery else { continue };
            // By name, so that a phone that drops off and comes back doesn't get another one.
            if !b.low() {
                self.warned.retain(|w| *w != p.name);
            } else if !self.warned.contains(&p.name) {
                self.warned.push(p.name.clone());
                let title = format!("{} is at {}%", p.name, b.percent);
                rune_notify::post(&rune_notify::Notification::new("battery", title).body("Plug it in to keep your microphone going."));
            }
        }
    }

    fn receive(&mut self, e: &Engine, h: &Arc<Host>) -> View {
        self.mic = None;
        self.camera = None;
        // A new sender starts out not knowing it.
        self.battery = (None, None);
        self.last_live = None;
        let phones: Vec<Phone> = h
            .sources()
            .iter()
            .map(|s| Phone {
                session: s.session,
                name: s.name.clone(),
                code: s.code.clone(),
                approved: s.approved(),
                live: s.live(),
                muted: s.muted(),
                battery: s.battery(),
                tuning: s.tuning(),
                lens: s.lens(),
                wired: s.wired(),
                // Rounded so the number (and the window) isn't redrawn every second.
                latency_ms: (s.latency_ms() / 5.0).round() as u32 * 5,
            })
            .collect();
        self.live = phones.iter().any(|p| p.live);
        #[cfg(not(any(target_os = "ios", target_os = "android")))]
        self.warn(&phones);

        let settings = e.inner.store.get();
        if !std::mem::replace(&mut self.settled, true) {
            settle(e);
        }
        let usb = usb(e, settings.usb.then(|| h.port()));
        // Asking the system is slow-ish. Devices don't come and go that often.
        let rest = if self.live && self.ear.is_none() { 15 } else { 5 };
        let rested = self.outputs_at.is_none_or(|t| t.elapsed() > Duration::from_secs(rest));
        let stale = rested && e.inner.visible.load(Relaxed) || self.outputs_at.is_none() || e.inner.stale.swap(false, Relaxed);
        let lost = self.speaker.as_ref().is_some_and(Speaker::lost);
        let mut devices = None;
        if stale || lost || (self.live && self.speaker.is_none()) {
            let all = output::devices();
            self.outputs = all.iter().map(|d| to_output(d.id(), d.name())).collect();
            self.outputs_at = Some(Instant::now());
            self.webcam = webcam_added();
            self.address = lan_address().map(|a| a.to_string()).unwrap_or_default();
            devices = Some(all);
        }
        let output = match &settings.output {
            Some(id) if self.outputs.iter().any(|o| &o.id == id) => self.outputs.iter().find(|o| &o.id == id).cloned(),
            _ => self.outputs.iter().find(|o| o.cable).cloned(),
        };

        let current = self.speaker.as_ref().map(|s| s.device.clone());
        let want = output.as_ref().filter(|_| self.live).map(|o| o.id.clone());
        let mut trouble = e.inner.trouble.lock().unwrap().clone();
        if lost || current != want {
            self.speaker = None;
            let all = devices.get_or_insert_with(output::devices);
            if let Some(d) = want.and_then(|id| output::pick(all, Some(&id))) {
                match Speaker::open(&d, h.mixer()) {
                    Ok(s) => self.speaker = Some(s),
                    Err(why) => trouble = Some(format!("Couldn't play into {}: {why}", d.name())),
                }
            }
        }

        // Once the phone is gone, or plays out loud anyway, there's nothing to listen in on.
        if !self.live || output.as_ref().is_some_and(|o| !o.cable) {
            e.inner.listen.store(false, Relaxed);
        }
        let listening = e.inner.listen.load(Relaxed);
        h.listen(listening);
        h.hush(listening && settings.mute_tests);
        if !listening {
            self.ear = None;
        } else if devices.is_some() || self.ear.as_ref().is_none_or(Speaker::lost) {
            let all = devices.unwrap_or_else(output::devices);
            let to = output::speakers(&all);
            // Follows along when headphones are plugged in.
            if self.ear.as_ref().is_none_or(|s| s.lost() || to.is_some_and(|d| d.id() != s.device)) {
                self.ear = None;
                match to.ok_or("there are no speakers".to_owned()).and_then(|d| Speaker::open(d, h.ear())) {
                    Ok(s) => self.ear = Some(s),
                    Err(why) => {
                        e.inner.listen.store(false, Relaxed);
                        e.inner.complain()(format!("Couldn't play the phone here: {why}"));
                    }
                }
            }
        }

        let feed = h.feed();
        let show = feed.on() && e.inner.visible.load(Relaxed);
        if show && !self.previewing.swap(true, Relaxed) {
            let (e, on) = (e.clone(), self.previewing.clone());
            std::thread::spawn(move || preview(&e, &feed, &on));
        } else if !show {
            self.previewing.store(false, Relaxed);
        }
        #[cfg(any(windows, target_os = "linux"))]
        if self.webcam == Some(true) && h.feed().on() && !self.webcamming.swap(true, Relaxed) {
            let (e, feed, on) = (e.clone(), h.feed(), self.webcamming.clone());
            std::thread::spawn(move || {
                if let Err(why) = webcam(&feed) {
                    e.inner.complain()(format!("Couldn't show the phone's camera to other apps: {why}."));
                    while feed.on() {
                        std::thread::sleep(Duration::from_millis(500));
                    }
                }
                on.store(false, Relaxed);
            });
        }
        let feed = h.feed();
        let camera_url = feed.on().then(|| e.camera_url()).flatten();
        let count = (e.inner.shown.load(Relaxed), e.preview.counts().0);
        let (since, before, _) = *self.frames.get_or_insert((Instant::now(), count, 0));
        if since.elapsed() >= Duration::from_secs(1) {
            let (new, drawn) = (count.0 - before.0, count.1.saturating_sub(before.1));
            // Some may have come too close together to all be drawn. Without a graphics chip nobody counts.
            let seen = if count.1 > 0 { new.min(drawn) } else { new };
            self.frames = Some((Instant::now(), count, (seen as f32 / since.elapsed().as_secs_f32()).round() as u32));
        }
        let camera_ms = h.sources().iter().map(|s| s.camera_delay()).max().unwrap_or(0);

        let out_loud = self.speaker.is_some() && output.as_ref().is_some_and(|o| !o.cable);

        View::Receive(ReceiveView {
            address: self.address.clone(),
            phones,
            outputs: self.outputs.clone(),
            output,
            camera_url,
            fps: self.frames.map_or(0, |(.., rate)| rate),
            // Rounded for the same reason.
            camera_ms: camera_ms.div_ceil(5) * 5,
            listening: self.ear.is_some() || out_loud,
            mute_tests: settings.mute_tests,
            can_add_mic: self.can_add_mic(),
            webcam: self.webcam,
            usb,
            trouble,
        })
    }
}

impl Work {
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    fn can_add_mic(&self) -> bool {
        !self.outputs.iter().any(|o| crate::audio::driver::is_ours(&o.id, &o.name))
    }

    #[cfg(any(target_os = "ios", target_os = "android"))]
    fn can_add_mic(&self) -> bool {
        false
    }
}

impl Engine {
    fn camera_url(&self) -> Option<String> {
        match &*self.inner.role.lock().unwrap() {
            Some(Role::Receive(_, Some(w))) => Some(w.url()),
            _ => None,
        }
    }
}

/// Brings what voxlan added to the system up to date. On Linux that's gone after every login, but
/// nobody has to be asked.
fn settle(_e: &Engine) {
    #[cfg(any(windows, target_os = "linux"))]
    std::thread::spawn(camera::webcam::refresh);
    #[cfg(target_os = "linux")]
    {
        let e = _e.clone();
        std::thread::spawn(move || {
            if let Err(why) = crate::audio::driver::install() {
                e.inner.complain()(format!("Couldn't add the microphone: {why}."));
            }
            e.inner.stale.store(true, Relaxed);
            e.inner.bell.ring();
        });
    }
}

#[cfg(any(windows, target_os = "linux"))]
fn webcam_added() -> Option<bool> {
    Some(camera::webcam::added())
}

/// macOS only takes one from developers who pay Apple for it.
#[cfg(not(any(windows, target_os = "linux")))]
fn webcam_added() -> Option<bool> {
    None
}

/// Hands the camera on to other apps, for as long as it's on.
#[cfg(any(windows, target_os = "linux"))]
fn webcam(feed: &Feed) -> Result<(), String> {
    use crate::camera::{webcam::Webcam, yuv};
    let mut open = None;
    let (mut seen, mut picture) = (0, vec![]);
    while feed.on() {
        // Unpacking them is work, so only while someone looks.
        if open.as_ref().is_some_and(|cam: &Webcam| cam.wanted().is_none()) {
            std::thread::sleep(Duration::from_millis(100));
            continue;
        }
        let Some((n, new)) = feed.next(seen, Duration::from_millis(500)) else { continue };
        seen = n;
        let cam = match &mut open {
            Some(cam) => cam,
            None => {
                let Some((width, height)) = new.size() else { continue };
                open.insert(Webcam::open(width.max(height))?)
            }
        };
        if let Some((width, height)) = cam.wanted()
            && yuv::paint(&new, width, height, &mut picture).is_some()
        {
            cam.show(width, height, &picture)?;
        }
    }
    Ok(())
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn usb(e: &Engine, port: Option<u16>) -> Cable {
    let mut usb = e.inner.usb.lock().unwrap();
    if usb.as_ref().map(|(p, _)| *p) != port {
        *usb = None;
        *usb = port.map(|p| (p, Usb::start(p, e.inner.ringer())));
    }
    usb.as_ref().map_or(Cable::Off, |(_, u)| u.state())
}

#[cfg(any(target_os = "ios", target_os = "android"))]
fn usb(_: &Engine, _: Option<u16>) -> Cable {
    Cable::Off
}

fn blank(sends: bool) -> View {
    if sends {
        let status = Status { phase: Phase::Searching, nearby: vec![], error: None };
        View::Send(SendView { status, muted: false, tuning: Tuning::default(), patience: 30, camera: None, lens: None, trouble: None })
    } else {
        View::Receive(ReceiveView::default())
    }
}

fn to_output(id: &str, name: &str) -> Output {
    Output { id: id.into(), name: name.into(), cable: output::is_cable(name) }
}

fn preview(e: &Engine, feed: &Feed, on: &AtomicBool) {
    let mut seen = 0;
    let mut id = 0;
    while on.load(Relaxed) && feed.on() {
        let Some((n, picture)) = feed.next(seen, Duration::from_millis(500)) else { continue };
        seen = n;
        id += 1;
        picture.show(&e.preview, id);
        e.inner.shown.fetch_add(1, Relaxed);
    }
    e.preview.clear();
    on.store(false, Relaxed);
}

/// The rings start out hidden behind the button.
pub fn glow(level: f32) -> f32 {
    0.6 + 0.4 * level
}

/// -50 dB to full scale becomes 0 to 1.
fn to_meter(peak: f32) -> f32 {
    ((20.0 * peak.max(1e-6).log10() + 50.0) / 50.0).clamp(0.0, 1.0)
}

/// The address other devices would use. Nothing is sent; this only asks the routing table.
fn lan_address() -> Option<Ipv4Addr> {
    let s = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    s.connect((Ipv4Addr::new(192, 0, 2, 1), 9)).ok()?;
    match s.local_addr().ok()? {
        std::net::SocketAddr::V4(a) if !a.ip().is_loopback() && !a.ip().is_unspecified() => Some(*a.ip()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_meter_covers_speech() {
        assert_eq!(to_meter(0.0), 0.0);
        assert_eq!(to_meter(1.0), 1.0);
        assert!((0.4..0.8).contains(&to_meter(0.05)));
    }
}
