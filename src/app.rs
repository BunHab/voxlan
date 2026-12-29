use crate::engine::{Engine, Output, Phone, ReceiveView, SENDS_BY_DEFAULT, SendView, View, glow};
use crate::link::discovery::Found;
use crate::link::sender::{Phase, Status};
use crate::view;
use rune::{App, AppSpec, Key, KeyEvent, Live, NativeSurface, TextEdit, Tx};
use rune_kit::SelectState;

/// The window to begin with. It gets taller when there's more to show, like the camera.
const SIZE: (f32, f32) = (360.0, 632.0);

/// What the card under the microphone is about.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Tab {
    #[default]
    Sound,
    Camera,
    Look,
}

impl Tab {
    pub fn name(self) -> &'static str {
        match self {
            Tab::Sound => "Sound",
            Tab::Camera => "Camera",
            Tab::Look => "Look",
        }
    }
}

pub struct State {
    /// Absent in headless snapshots.
    pub engine: Option<Engine>,
    pub view: View,
    pub glow: Live<f32>,
    pub preview: NativeSurface,
    /// A newer voxlan there is, and whether to look for one.
    pub news: Option<String>,
    pub wants_news: bool,
    /// The settings are showing instead of everything else.
    pub settings: bool,
    pub tab: Tab,
    pub outputs: SelectState,
    /// White balance and effects.
    pub lists: [SelectState; 2],
    /// The camera's address was just copied.
    pub copied: bool,
    /// The "type an address" field, while it's open.
    pub address: Option<TextEdit>,
    pub bad_address: bool,
    /// How wide the window is, how tall it was last asked to be, and what that has to fit.
    pub wide: f32,
    tall: f32,
    parts: [f32; 2],
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    pub desk: crate::desk::Desk,
}

impl State {
    fn new() -> State {
        State {
            engine: None,
            view: scene::waiting(),
            glow: Live::new(0.0),
            preview: NativeSurface::new(),
            news: None,
            wants_news: true,
            settings: false,
            tab: Tab::Sound,
            outputs: SelectState::new(),
            lists: [SelectState::new(), SelectState::new()],
            copied: false,
            address: None,
            bad_address: false,
            wide: SIZE.0,
            tall: SIZE.1,
            parts: [0.0; 2],
            #[cfg(not(any(target_os = "ios", target_os = "android")))]
            desk: Default::default(),
        }
    }

    /// Makes the window as tall as what's in it, unless it's filling the screen anyway.
    pub fn fit(&mut self, part: usize, tall: f32, tx: &mut Tx) {
        tx.live_only();
        self.parts[part] = tall;
        let tall = view::height(self.parts).max(SIZE.1);
        if tall != self.tall && !tx.window_maximized() {
            self.tall = tall;
            tx.resize_window((self.wide, tall));
        }
    }

    pub fn run(&self, f: impl FnOnce(&Engine)) {
        if let Some(e) = &self.engine {
            f(e);
        }
    }

    pub fn connect_typed(&mut self) {
        let Some(edit) = &self.address else { return };
        let typed = edit.text.to_string();
        let ok = self.engine.as_ref().is_some_and(|e| e.connect(&typed));
        self.bad_address = !ok;
        if ok {
            self.address = None;
        }
    }
}

/// Inter, cut down to European letters. The system's fonts fill in for the rest.
const FONTS: &[&[u8]] = &[
    include_bytes!("../assets/fonts/Inter-Regular.ttf"),
    include_bytes!("../assets/fonts/Inter-Medium.ttf"),
    include_bytes!("../assets/fonts/Inter-SemiBold.ttf"),
];

pub fn start() {
    let app = App::new(AppSpec::<State> {
        setup: Some(|s, wake| {
            if headless() {
                return;
            }
            let e = Engine::start(wake);
            s.view = e.view();
            s.glow = e.glow.clone();
            s.preview = e.preview.clone();
            s.engine = Some(e);
        }),
        poll: Some(poll),
        on_key: Some(on_key),
        min_size: Some((320.0, 440.0)),
        scenes: SCENES,
        fonts: FONTS,
        ..AppSpec::new("voxlan", SIZE, State::new, view::view)
    })
    .app_id("app.voxlan")
    .on_visibility(|s, visible, _| s.run(|e| e.set_visible(visible)))
    .on_quit(|s, _| s.run(|e| e.quit()));
    run(app);
}

/// Android's back gesture arrives as Escape too. Unused, it puts the app away as usual.
fn on_key(s: &mut State, e: &KeyEvent, _: &mut Tx) -> bool {
    if e.key != Key::Escape {
        return false;
    }
    let open = s.settings || s.address.is_some();
    if s.settings {
        s.settings = false;
    } else {
        s.address = None;
    }
    open
}

fn poll(s: &mut State, _: f64, _: &mut Tx) -> bool {
    let Some(e) = &s.engine else { return false };
    let now = e.view();
    let news = e.news();
    let changed = now != s.view || news.0 != s.news || news.1 != s.wants_news;
    (s.news, s.wants_news) = news;
    // The camera just came on or went off, so that's what people are after.
    if films(&now) != films(&s.view) {
        s.tab = if films(&now) { Tab::Camera } else { Tab::Sound };
    }
    s.view = now;
    s.copied &= matches!(&s.view, View::Receive(v) if v.camera_url.is_some());
    changed
}

fn films(v: &View) -> bool {
    match v {
        View::Send(v) => v.camera.is_some(),
        View::Receive(v) => v.camera_url.is_some(),
    }
}

#[cfg(any(target_os = "ios", target_os = "android"))]
fn run(app: App<State>) {
    app.run();
}

/// Closing the window leaves voxlan in the tray, still passing the mic along.
#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn run(app: App<State>) {
    use rune::{Tray, TrayEvent, TrayIcon, TrayItem, TraySpec};
    use std::cell::RefCell;
    thread_local!(static TRAY: RefCell<Option<Tray>> = const { RefCell::new(None) });

    // Opening it again while it's in the tray brings that one back.
    if !headless() && !rune::single_instance("app.voxlan") {
        return;
    }
    #[cfg(target_os = "macos")]
    let app = app.titlebar(rune::Titlebar::new(view::TITLEBAR));
    let handle = app.handle();
    if !headless() {
        // Windows wants to know who's talking.
        let _ = rune_notify::register(&rune_notify::Identity::new("app.voxlan", "voxlan"));
        let to = handle.clone();
        handle.update(move |s, _| crate::desk::settle(s, to));
    }
    let add_tray = move || {
        if headless() || TRAY.with_borrow(Option::is_some) {
            return;
        }
        // Shortcuts are display-only hints: the OS routes Cmd+Q / Ctrl+Q to the window's
        // own menu bar, and the tray only reflects them.
        let quit = TrayItem::action("quit", "Quit voxlan");
        let open = TrayItem::action("open", "Open voxlan");
        let menu = match "mod+q".parse::<rune::Shortcut>() {
            Ok(s) => vec![open, TrayItem::Separator, quit.key_equivalent(s)],
            Err(_) => vec![open, TrayItem::Separator, quit],
        };
        let icon = TrayIcon::rgba(TRAY_SIZE, TRAY_SIZE, tray_pixels()).template(true);
        let handle = handle.clone();
        let tray = Tray::new(TraySpec::new("app.voxlan", "voxlan", icon).tooltip("voxlan — phone as a mic").menu(menu), move |event| match event {
            TrayEvent::Menu(id) if id == "quit" => handle.quit(),
            TrayEvent::Menu(_) | TrayEvent::Activate { .. } => handle.open(),
            _ => {}
        });
        match tray {
            Ok(t) => TRAY.set(Some(t)),
            Err(e) => eprintln!("voxlan: no tray: {e}"),
        }
    };
    let hidden = crate::startup::hidden();
    let app = if hidden {
        // Nothing tells us when there's no window, so the tray can't wait for one.
        let (add_tray, handle) = (add_tray.clone(), app.handle());
        app.handle().update(move |s, _| {
            s.run(|e| e.set_visible(false));
            add_tray();
            if TRAY.with_borrow(Option::is_none) {
                handle.open();
            }
        });
        app.args([]).windowless()
    } else {
        app.keep_running()
    };
    let shown = app.handle();
    // Not release_gpu_when_closed: at this Rune revision, updates while the window is closed then
    // trip an assertion and take the app down in debug builds.
    app.on_ready(move |_| {
        add_tray();
        shown.update(|s, _| s.run(|e| e.set_visible(true)));
    })
    // Without a tray there'd be no way back in, so then closing quits as usual.
    .on_close(|_, tx| {
        if TRAY.with_borrow(Option::is_none) {
            tx.quit();
        }
    })
    .run();
}

fn headless() -> bool {
    std::env::args().any(|a| ["--snap", "--tree", "--script", "--list-scenes"].contains(&a.as_str()))
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
const TRAY_SIZE: u32 = 36;

/// The logo's five bars. Not worth shipping a PNG for.
#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn tray_pixels() -> Vec<u8> {
    let mut px = vec![0; (TRAY_SIZE * TRAY_SIZE * 4) as usize];
    for (x0, top, bottom) in [(2, 3, 15), (9, 6, 24), (16, 10, 33), (23, 6, 24), (30, 3, 15)] {
        for y in top..bottom {
            for x in x0..x0 + 4 {
                // Knock the corners off.
                let edge = (x == x0 || x == x0 + 3) && (y == top || y == bottom - 1);
                px[((y * TRAY_SIZE + x) * 4 + 3) as usize] = if edge { 90 } else { 255 };
            }
        }
    }
    px
}

/// Made-up states for looking at the UI without a second device: `cargo run --features snap -- --snap out.png --scene live`.
mod scene {
    use super::*;
    use crate::link::{Cable, Lens, Tuning};

    pub const LENS: Lens = Lens { rate: 60, zoom: (7, 70), brightness: true, focus: true, white: true, torch: true };

    fn tuning() -> Tuning {
        Tuning { boost_db: 6, denoise: 2, ..Default::default() }
    }

    pub fn waiting() -> View {
        if SENDS_BY_DEFAULT { sending(Phase::Searching) } else { View::Receive(receiving(vec![])) }
    }

    pub fn sending(phase: Phase) -> View {
        View::Send(SendView {
            status: Status { phase, nearby: vec![], error: None },
            muted: false,
            tuning: tuning(),
            patience: 30,
            camera: None,
            lens: None,
            trouble: None,
        })
    }

    pub fn receiving(phones: Vec<Phone>) -> ReceiveView {
        let cable = Output { id: "vx".into(), name: "voxlan".into(), cable: true };
        let speakers = Output { id: "spk".into(), name: "MacBook Pro Speakers".into(), cable: false };
        ReceiveView {
            address: "192.168.1.20".into(),
            mute_tests: true,
            phones,
            outputs: vec![speakers, cable.clone()],
            output: Some(cable),
            webcam: cfg!(not(target_os = "macos")).then_some(true),
            usb: Cable::Waiting,
            ..Default::default()
        }
    }

    pub fn phone(live: bool) -> Phone {
        Phone {
            session: 1,
            name: "Pixel 9".into(),
            code: "482 193".into(),
            approved: live,
            live,
            muted: false,
            battery: Some(crate::link::Battery { percent: 82, charging: false }),
            tuning: Some(tuning()),
            lens: None,
            wired: false,
            latency_ms: 25,
        }
    }

    pub fn desk() -> Found {
        Found { id: [1; 8], name: "Studio PC".into(), addrs: vec![] }
    }
}

fn camera(s: &mut State, tab: Tab) {
    let mut v = scene::receiving(vec![Phone { lens: Some(scene::LENS), ..scene::phone(true) }]);
    v.camera_url = Some("http://127.0.0.1:47802/camera".into());
    v.fps = 60;
    v.camera_ms = 45;
    s.view = View::Receive(v);
    s.tab = tab;
    let _ = s.preview.push_bytes(rune::native_surface::synthetic(1280, 720, 3), 1);
}

type Scene = (&'static str, fn(&mut State));
const SCENES: &[Scene] = &[
    ("waiting", |s| s.view = View::Receive(scene::receiving(vec![]))),
    ("pairing", |s| s.view = View::Receive(scene::receiving(vec![scene::phone(false)]))),
    ("live", |s| {
        s.view = View::Receive(scene::receiving(vec![scene::phone(true)]));
        s.glow.set(glow(0.6));
    }),
    ("low", |s| {
        let battery = Some(crate::link::Battery { percent: 9, charging: false });
        s.view = View::Receive(scene::receiving(vec![Phone { battery, ..scene::phone(true) }]));
    }),
    ("listening", |s| {
        let mut v = scene::receiving(vec![scene::phone(true)]);
        v.listening = true;
        s.view = View::Receive(v);
        s.glow.set(glow(0.6));
    }),
    ("settings", |s| {
        s.view = View::Receive(scene::receiving(vec![scene::phone(true)]));
        s.settings = true;
        s.news = Some("1.2.0".into());
    }),
    ("camera", |s| camera(s, Tab::Camera)),
    ("look", |s| camera(s, Tab::Look)),
    ("no-cable", |s| {
        let mut v = scene::receiving(vec![]);
        v.can_add_mic = true;
        v.outputs.pop();
        v.output = None;
        s.view = View::Receive(v);
    }),
    ("phone-searching", |s| s.view = scene::sending(Phase::Searching)),
    ("phone-pairing", |s| s.view = scene::sending(Phase::Pairing { name: "Studio PC".into(), code: "482 193".into(), ours: false })),
    ("phone-live", |s| {
        s.view = scene::sending(Phase::Live { name: "Studio PC".into() });
        s.glow.set(glow(0.6));
    }),
    ("phone-camera", |s| {
        s.view = scene::sending(Phase::Live { name: "Studio PC".into() });
        if let View::Send(v) = &mut s.view {
            (v.camera, v.lens, v.tuning.rate) = (Some(true), Some(crate::link::Lens { rate: 30, ..scene::LENS }), 2);
        }
        s.tab = Tab::Camera;
    }),
    ("phone-look", |s| {
        s.view = scene::sending(Phase::Live { name: "Studio PC".into() });
        if let View::Send(v) = &mut s.view {
            (v.camera, v.lens) = (Some(false), Some(scene::LENS));
        }
        s.tab = Tab::Look;
    }),
    ("phone-muted", |s| {
        s.view = scene::sending(Phase::Live { name: "Studio PC".into() });
        if let View::Send(v) = &mut s.view {
            v.muted = true;
        }
    }),
    ("phone-settings", |s| {
        s.view = scene::sending(Phase::Live { name: "Studio PC".into() });
        s.settings = true;
    }),
    ("phone-choose", |s| {
        s.view = scene::sending(Phase::Searching);
        s.address = Some(TextEdit::new(""));
        if let View::Send(v) = &mut s.view {
            v.status.nearby = vec![scene::desk(), Found { id: [2; 8], name: "Living room Mac".into(), addrs: vec![] }];
            v.status.error = Some("Studio PC didn't confirm the code.".into());
        }
    }),
];

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    fn show(name: &str) -> Runtime<State> {
        let mut s = State::new();
        SCENES.iter().find(|(n, _)| *n == name).unwrap().1(&mut s);
        let mut rt = Runtime::new(s, view::view, (390.0, 700.0), Env { system_dark: true, scale: 2.0 });
        rt.frame(0.0);
        rt.frame(0.1);
        rt
    }

    #[test]
    fn every_scene_lays_out() {
        for (name, _) in SCENES {
            show(name);
        }
    }

    fn press(rt: &mut Runtime<State>, key: &str) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("no {key}"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        rt.frame(1.0 / 60.0);
    }

    #[test]
    fn settings_open_and_close() {
        let mut rt = show("live");
        assert!(rt.find("listen").is_some());
        press(&mut rt, "settings");
        assert!(rt.find("listen").is_none() && rt.find("options").is_some());
        press(&mut rt, "settings");
        assert!(rt.find("listen").is_some());
    }

    #[test]
    fn going_back_leaves_the_settings_first() {
        let mut rt = show("live");
        rt.on_key = Some(on_key);
        press(&mut rt, "settings");
        rt.key(KeyEvent { key: Key::Escape, mods: Default::default() });
        rt.frame(0.1);
        assert!(rt.find("listen").is_some() && !rt.state.settings);
    }

    #[test]
    fn the_window_makes_room_for_the_camera() {
        assert_eq!(show("live").state.tall, SIZE.1);
        assert_eq!(show("listening").state.tall, SIZE.1);
        assert_eq!(show("pairing").state.tall, SIZE.1);
        let mut rt = show("camera");
        let tall = rt.state.tall;
        assert!(tall > SIZE.1 && tall < 820.0, "{tall}");
        // Neither the settings nor being that tall already change it.
        press(&mut rt, "settings");
        press(&mut rt, "settings");
        assert_eq!(rt.state.tall, tall);
        rt.state.view = View::Receive(scene::receiving(vec![scene::phone(true)]));
        press(&mut rt, "settings");
        press(&mut rt, "settings");
        rt.frame(0.2);
        assert_eq!(rt.state.tall, SIZE.1);
    }

    #[test]
    fn news_leads_to_the_download() {
        let mut rt = show("settings");
        press(&mut rt, "news");
        assert_eq!(rt.take_url_requests(), [crate::news::LATEST]);
        assert!(show("live").find("news").is_none());
    }

    #[test]
    fn a_bad_address_is_pointed_out() {
        let mut rt = show("phone-choose");
        press(&mut rt, "connect");
        assert!(rt.state.bad_address);
    }
}
