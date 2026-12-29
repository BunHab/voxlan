use crate::app::{State, Tab};
use crate::audio::output::mic_name;
use crate::camera;
use crate::engine::{Phone, ReceiveView, SENDS_BY_DEFAULT, SendView, View};
use crate::link::sender::Phase;
use crate::link::{Cable, FARTHEST, Lens, Tuning};
use rune::{Align, Color, Cx, El, Icon, ScrollSpec, SurfaceFit, TextEdit, TextStyle, col, el, icon, row, text};
#[cfg(not(any(target_os = "ios", target_os = "android")))]
use rune_kit::ShortcutRecorder;
use rune_kit::{
    Button, ButtonVariant, Callout, ControlSize, IconButton, IconButtonVariant, Kit, PaletteSeed, SegmentedControl, Select, SelectOption, SelectState, Slider,
    Switch, TextInput,
};

static MARK: Icon = Icon {
    name: "mark",
    view: 24.0,
    body: r#"<rect x="2" y="3" width="2.8" height="6" rx="1.4" fill="currentColor"/><rect x="6.3" y="4.8" width="2.8" height="8.8" rx="1.4" fill="currentColor"/><rect x="10.6" y="6.6" width="2.8" height="11.6" rx="1.4" fill="currentColor"/><rect x="14.9" y="4.8" width="2.8" height="8.8" rx="1.4" fill="currentColor"/><rect x="19.2" y="3" width="2.8" height="6" rx="1.4" fill="currentColor"/>"#,
};
static MIC: Icon = Icon {
    name: "mic",
    view: 24.0,
    body: r#"<rect x="9" y="3" width="6" height="11" rx="3" fill="currentColor"/><path d="M5.5 11.5a6.5 6.5 0 0 0 13 0M12 18v3" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" fill="none"/>"#,
};
static MIC_OFF: Icon = Icon {
    name: "mic-off",
    view: 24.0,
    body: r#"<rect x="9" y="3" width="6" height="11" rx="3" fill="currentColor"/><path d="M5.5 11.5a6.5 6.5 0 0 0 13 0M12 18v3M4 4l16 16" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" fill="none"/>"#,
};
static SETTINGS: Icon = Icon {
    name: "settings",
    view: 24.0,
    body: r#"<path d="M4 8h7M17 8h3M4 16h3M13 16h7" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" fill="none"/><circle cx="14" cy="8" r="2.6" stroke="currentColor" stroke-width="1.8" fill="none"/><circle cx="10" cy="16" r="2.6" stroke="currentColor" stroke-width="1.8" fill="none"/>"#,
};
static CLOSE: Icon =
    Icon { name: "close", view: 24.0, body: r#"<path d="M6 6l12 12M18 6L6 18" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" fill="none"/>"# };

/// How tall the top of a Mac's window is. Its own buttons end up in the middle of that.
pub const TITLEBAR: f32 = 52.0;
/// The same for windows that keep their buttons outside.
const HEADER: f32 = 54.0;

/// How tall the window has to be to show all of the stage and what's below it.
pub fn height(parts: [f32; 2]) -> f32 {
    let top = if cfg!(target_os = "macos") { TITLEBAR } else { HEADER };
    (top + 16.0 + parts[0] + 12.0 + parts[1] + 20.0).ceil()
}

fn kit(dark: bool) -> Kit {
    let c = Color::srgb;
    Kit::from_palette(if dark {
        PaletteSeed { bg: c(0x161412), fg: c(0xF3EFE9), accent: on_air_color() }
    } else {
        PaletteSeed { bg: c(0xF7F4EF), fg: c(0x1C1917), accent: on_air_color() }
    })
    .with_touch_controls(SENDS_BY_DEFAULT)
}

/// The one strong colour. Outside the logo it only ever means "someone can hear you".
fn on_air_color() -> Color {
    Color::srgb(0xE8502E)
}

fn big(size: f32) -> TextStyle {
    TextStyle::new(size, 600.0)
}

pub fn view(s: &State, cx: &mut Cx<State>) -> El {
    let k = kit(cx.system_dark());
    let [top, right, bottom, left] = cx.safe_area();
    let mut layer = vec![];
    let (glyph, name) = if s.settings { (&CLOSE, "Close settings") } else { (&SETTINGS, "Settings") };
    // On a Mac the window's own buttons sit in the same corner.
    let lights = cx.titlebar_inset();
    let header = row()
        .w_full()
        .items_center()
        .window_drag()
        .gap(8.0)
        .child(icon(&MARK, 22.0).color(on_air_color()))
        .child(text("voxlan").font(big(17.0)).color(k.c.text_base))
        .child(el().grow(1.0))
        .children(s.news.as_ref().map(|version| newer(s, version, &k)))
        .child(
            IconButton::new(glyph)
                .variant(IconButtonVariant::GhostMuted)
                .control_size(ControlSize::Large)
                .label(name)
                .on_press(|s: &mut State| s.settings = !s.settings)
                .build(&k)
                .key("settings"),
        );
    let header = match lights {
        l if l > 0.0 => header.h(TITLEBAR).pl((l - 6.0).max(0.0)),
        _ if SENDS_BY_DEFAULT => header,
        _ => header.h(HEADER - 18.0),
    };

    let body = match &s.view {
        _ if s.settings => settings(s, &k, &mut layer),
        View::Send(v) => send(s, v, &k, &mut layer),
        View::Receive(v) => receive(s, v, &k, &mut layer),
    };
    let page = col()
        .w_full()
        .h_full()
        .on_layout_tx(|s: &mut State, [_, _, wide, _], tx| {
            s.wide = wide;
            tx.live_only();
        })
        .fill(k.c.bg_base)
        .pt(top + if lights > 0.0 { 0.0 } else { 18.0 })
        .pr(20.0 + right)
        .pb(20.0 + bottom.max(cx.keyboard_inset()))
        .pl(20.0 + left)
        .gap(16.0)
        // Muted has to look muted right away, and not fading is less work too.
        .instant_changes()
        .child(header)
        .child(body);
    rune_kit::root(page, layer)
}

/// Gets the version that just came out.
#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn newer(s: &State, version: &str, k: &Kit) -> El {
    let (name, wanted) = (format!("Get voxlan {version}"), version.to_owned());
    let label = match s.desk.place {
        _ if s.desk.updating => "Updating…".to_owned(),
        Some(_) => "Update".to_owned(),
        None => format!("Get {version}"),
    };
    let button = Button::new(label).disabled(s.desk.updating).on_press(move |s: &mut State, tx: &mut rune::Tx| crate::desk::update(s, wanted.clone(), tx));
    button.build(k).label(name).key("news")
}

#[cfg(any(target_os = "ios", target_os = "android"))]
fn newer(_: &State, version: &str, k: &Kit) -> El {
    let button = Button::new(format!("Get {version}")).on_press(|_: &mut State, tx: &mut rune::Tx| _ = tx.open_url(crate::news::GET));
    button.build(k).label(format!("Get voxlan {version}")).key("news")
}

fn quiet(k: &Kit, s: impl Into<String>) -> El {
    text(s.into()).font(k.ty.body).color(k.c.text_muted).wrap()
}

/// Digits of one width, so numbers can change without the rest moving.
fn tabular(k: &Kit) -> TextStyle {
    k.ty.body.features("'tnum' 1")
}

fn trouble(k: &Kit, why: &Option<String>) -> Option<El> {
    why.as_ref().map(|w| Callout::danger().description(w.clone()).build(k).w_full())
}

fn title(k: &Kit, s: impl Into<String>) -> El {
    text(s.into()).font(big(22.0)).color(k.c.text_base).align(Align::Center).wrap()
}

fn pile() -> El {
    col().w_full().items_center().gap(12.0)
}

/// The middle of the window, which is where whatever matters right now goes.
fn stage(what: El) -> El {
    col().w_full().grow(1.0).center().child(fitted(0, what))
}

/// A computer's window is as tall as the stage and what's below it need. Where the screen is too
/// small for that, it scrolls.
fn fitted(part: usize, what: El) -> El {
    if cfg!(any(target_os = "ios", target_os = "android")) {
        return what;
    }
    col().key(format!("part-{part}")).w_full().items_center().child(what).on_layout_tx(move |s: &mut State, [.., tall], tx| s.fit(part, tall, tx))
}

/// The digits both people compare.
fn code(k: &Kit, digits: &str) -> El {
    text(digits.to_owned()).key("code").font(big(44.0).features("'tnum' 1")).color(k.c.text_base)
}

/// The microphone, glowing with your voice while someone can hear it. Both ends show the same one.
fn disc(s: &State, k: &Kit, live: bool, mic: &'static Icon) -> El {
    // A phone's whole screen is this. On a computer it's a small window in a corner.
    let size = if matches!(s.view, View::Send(_)) { 200.0 } else { 150.0 };
    let round = |part: f32| {
        let d = size * part;
        el().size(d, d).radius(d / 2.0).absolute((size - d) / 2.0, (size - d) / 2.0)
    };
    let ring = |part: f32, a: f32| {
        let e = round(part).fill(on_air_color().alpha(a));
        if live { e.live_scale(&s.glow) } else { e.opacity(0.0) }
    };
    let (fill, ink) = if live { (on_air_color(), Color::WHITE) } else { (k.c.layer_03, k.c.text_base) };
    let face = round(0.62).key("disc").fill(fill).center().child(icon(mic, size * 0.24).color(ink));
    el().size(size, size).child(ring(1.0, 0.12)).child(ring(0.82, 0.22)).child(face)
}

// ---- Receiving ----

fn receive(s: &State, v: &ReceiveView, k: &Kit, layer: &mut Vec<El>) -> El {
    let page = col().w_full().grow(1.0).min_h(0.0).gap(12.0).px(2.0).key("receive").scroll(ScrollSpec::default()).children(trouble(k, &v.trouble));
    // One question at a time.
    if let Some(p) = v.phones.iter().find(|p| !p.live) {
        return page.child(stage(new_phone(p, k)));
    }
    if v.phones.is_empty() {
        let hint = if v.address.is_empty() {
            "This computer isn't on a network right now.".to_owned()
        } else {
            format!("It connects by itself. If not, enter {} on the phone.", v.address)
        };
        return page
            .child(stage(
                pile().child(disc(s, k, false, &MIC)).child(title(k, "Open voxlan on your phone")).child(quiet(k, hint).align(Align::Center).max_w(280.0)),
            ))
            .child(fitted(1, microphone(v, k)));
    }

    let mut middle = pile();
    middle = match &v.camera_url {
        Some(url) => middle.child(picture(s, url, v, k)),
        None => middle.child(disc(s, k, v.phones.iter().any(|p| !p.muted), if v.phones.iter().all(|p| p.muted) { &MIC_OFF } else { &MIC })),
    };
    for p in &v.phones {
        middle = middle.child(live_phone(p, k));
    }
    let button = Button::new(if v.listening { "Stop test" } else { "Test audio" })
        .control_size(ControlSize::ExtraLarge)
        .on_press(|s: &mut State| s.run(|e| e.toggle_listen()))
        .build(k)
        .key("listen");
    middle = middle.child(button);
    if v.listening {
        middle = middle.child(quiet(k, "Wear headphones, or it will echo."));
    }
    for p in &v.phones {
        middle = middle.children(p.tuning.map(|t| {
            col().key(format!("tuning-{}", p.session)).w_full().items_center().pt(8.0).child(tuning(
                s,
                Some(p.session),
                t,
                v.camera_url.is_some(),
                p.lens,
                k,
                layer,
            ))
        }));
    }
    page.child(stage(middle)).child(fitted(1, microphone(v, k)))
}

fn new_phone(p: &Phone, k: &Kit) -> El {
    let session = p.session;
    let c = pile().key(format!("phone-{session}")).child(title(k, p.name.clone())).child(code(k, &p.code));
    if p.approved {
        return c.child(quiet(k, "Now press “It matches” on the phone."));
    }
    c.child(quiet(k, "Does the phone show the same code?")).child(
        row()
            .gap(8.0)
            .pt(8.0)
            .child(Button::new("No").control_size(ControlSize::ExtraLarge).on_press(move |s: &mut State| s.run(|e| e.drop_phone(session))).build(k))
            .child(
                Button::new("It matches")
                    .variant(ButtonVariant::Contrast)
                    .control_size(ControlSize::ExtraLarge)
                    .on_press(move |s: &mut State| s.run(|e| e.approve(session)))
                    .build(k),
            ),
    )
}

fn live_phone(p: &Phone, k: &Kit) -> El {
    let state = match p {
        Phone { muted: true, .. } => "Muted".to_owned(),
        // Nobody is taking the sound yet, so there's nothing to measure.
        Phone { latency_ms: 0, .. } => "Connected".to_owned(),
        _ => format!("Live{}, {} ms behind", if p.wired { " over USB" } else { "" }, p.latency_ms),
    };
    let part = |s: String, color| text(s).font(tabular(k)).color(color);
    let battery = p.battery.map(|b| {
        let color = if b.low() { k.c.danger.fg } else { k.c.text_muted };
        part(format!("{} {}%", if b.charging { "charging at" } else { "battery" }, b.percent), color).key("battery")
    });
    let comma = if battery.is_some() { "," } else { "" };
    let state = row().gap(5.0).child(part(state + comma, k.c.text_muted)).children(battery);
    col().key(format!("phone-{}", p.session)).items_center().gap(4.0).child(title(k, p.name.clone())).child(state)
}

fn picture(s: &State, url: &str, v: &ReceiveView, k: &Kit) -> El {
    let url = url.to_owned();
    let rate = match (v.fps, v.camera_ms) {
        (0, _) => String::new(),
        (fps, 0) => format!("{fps} fps"),
        (fps, ms) => format!("{fps} fps, {ms} ms"),
    };
    let add = Button::new("Add webcam").on_press(|s: &mut State| s.run(|e| e.toggle_webcam())).build(k).key("add-webcam");
    col()
        .w_full()
        .items_center()
        .gap(8.0)
        .child(el().key("preview").w_full().h(203.0).radius(14.0).fill(Color::BLACK).clip_rounded(14.0).native_surface(&s.preview, SurfaceFit::Fit))
        .child(
            row()
                .w_full()
                .items_center()
                .px(4.0)
                .child(text(rate).font(tabular(k)).color(k.c.text_muted).grow(1.0))
                .children((v.webcam == Some(false)).then_some(add))
                .child(
                    Button::new(if s.copied { "Copied, for a Browser source" } else { "Copy link for OBS" })
                        .variant(ButtonVariant::GhostMuted)
                        .on_press(move |s: &mut State, tx: &mut rune::Tx| {
                            tx.copy(url.clone());
                            s.copied = true;
                        })
                        .build(k)
                        .key("obs"),
                ),
        )
}

/// How other apps get at the phone, or what's missing for that.
fn microphone(v: &ReceiveView, k: &Kit) -> El {
    let line = |s: String| quiet(k, s).align(Align::Center);
    let c = col().w_full().items_center().gap(10.0);
    match &v.output {
        Some(o) if o.cable && v.listening && v.mute_tests => c.child(line("Other apps hear nothing during the test.".into())),
        Some(o) if o.cable => {
            let what = if v.webcam == Some(true) && v.camera_url.is_some() { "microphone and camera" } else { "microphone" };
            c.child(line(format!("In other apps, pick “{}” as the {what}.", mic_name(&o.name))))
        }
        _ if v.can_add_mic => {
            let add = Button::new("Add microphone").variant(ButtonVariant::Contrast).on_press(|s: &mut State| s.run(|e| e.add_mic())).build(k);
            c.child(line("Other apps can't use the phone as a microphone yet.".into())).child(add.key("add-mic"))
        }
        Some(o) => c.child(line(format!("Playing on {}. Until you stop the test, other apps can't use it as a microphone.", o.name))),
        None => c.child(line("Pick where the phone should play in the settings.".into())),
    }
}

/// How the microphone sounds and the camera looks. The same on both ends, and they keep up with
/// each other. `lens` is the camera that's filming, if one is.
fn tuning(s: &State, phone: Option<u32>, t: Tuning, camera: bool, lens: Option<Lens>, k: &Kit, layer: &mut Vec<El>) -> El {
    let tabs = [Tab::Sound, Tab::Camera, Tab::Look];
    let shown = &tabs[..if lens.is_some() { 3 } else { 2 }];
    let tab = match s.tab {
        _ if !camera => Tab::Sound,
        Tab::Look if lens.is_none() => Tab::Camera,
        t => t,
    };
    let c = Controls { phone, t, k };
    let rows = match tab {
        Tab::Sound => c.sound(),
        Tab::Camera => c.camera(lens),
        Tab::Look => c.look(lens.unwrap_or_default(), s, layer),
    };
    let names: Vec<&str> = shown.iter().map(|t| t.name()).collect();
    let pick = SegmentedControl::new(&names, tabs.iter().position(|t| *t == tab))
        .label("What to change")
        .width(None)
        .on_pick(move |s: &mut State, i, _| s.tab = tabs[i])
        .build(k)
        .key("tabs");
    let mut card = col().key("tuning").w_full().px(16.0).py(14.0).gap(14.0).radius(16.0).border(1.0, k.c.border_weak);
    for (i, r) in rows.into_iter().enumerate() {
        card = card.children((i > 0).then(|| el().w_full().h(1.0).fill(k.c.border_weak))).child(r);
    }
    col().w_full().max_w(360.0).gap(10.0).children(camera.then_some(pick)).child(card)
}

/// Rows that change one thing each, on the phone with that session or on this one.
struct Controls<'a> {
    phone: Option<u32>,
    t: Tuning,
    k: &'a Kit,
}

impl Controls<'_> {
    fn name(&self, s: &str) -> El {
        text(s.to_owned()).font(self.k.ty.body).color(self.k.c.text_base)
    }

    fn set(&self, change: impl Fn(&mut Tuning, usize) + Clone + 'static) -> impl Fn(&mut State, usize, &mut rune::Tx) + Clone + 'static {
        let phone = self.phone;
        move |s, i, _| s.run(|e| e.tune(phone, |t| change(t, i)))
    }

    fn choice(&self, label: &'static str, choices: &[&str], now: u8, change: fn(&mut Tuning, u8)) -> El {
        let pick = SegmentedControl::new(choices, Some(now.into())).label(label).width(None).on_pick(self.set(move |t, i| change(t, i as u8))).build(self.k);
        col().w_full().gap(10.0).child(self.name(label)).child(pick)
    }

    /// The same with names that are too long for that.
    fn list(&self, label: &'static str, names: [&'static str; 5], now: u8, change: fn(&mut Tuning, u8), (s, at): (&State, usize), layer: &mut Vec<El>) -> El {
        let phone = self.phone;
        let options: Vec<SelectOption> = names.map(|n| SelectOption::new(n, n)).into();
        let open: fn(&mut State) -> &mut SelectState = if at == 0 { |s| &mut s.lists[0] } else { |s| &mut s.lists[1] };
        let pick = Select::options(label, options)
            .current(names.get(now as usize).copied())
            .label(label)
            .open_state(&s.lists[at], open)
            .on_choose(move |s: &mut State, id: &str, _| {
                let i = names.iter().position(|n| *n == id).unwrap_or(0);
                s.run(|e| e.tune(phone, |t| change(t, i as u8)));
            })
            .build(self.k, layer);
        row().w_full().items_center().child(self.name(label).grow(1.0)).child(pick)
    }

    /// `now` out of a range, with words for it next to the name.
    fn slider(&self, label: &'static str, words: String, now: f32, range: (f32, f32), change: fn(&mut Tuning, f32)) -> El {
        let phone = self.phone;
        let bar = Slider::new(label, now)
            .range(range.0..=range.1)
            .step(1.0)
            .label(label)
            .hide_label()
            .value_text(words.clone())
            .on_change(move |s: &mut State, v, _| s.run(|e| e.tune(phone, |t| change(t, v))));
        let head = row().w_full().items_center().gap(8.0).child(self.name(label));
        head.child(text(words).font(tabular(self.k)).color(self.k.c.text_muted).grow(1.0)).child(bar.width(140.0).build(self.k))
    }

    fn switch(&self, label: &'static str, on: bool, change: fn(&mut Tuning)) -> El {
        let phone = self.phone;
        let switch = Switch::new(on).label(label).hide_label().on_toggle(move |s: &mut State| s.run(|e| e.tune(phone, change)));
        row().items_center().gap(10.0).child(self.name(label)).child(switch.build(self.k))
    }

    fn sound(&self) -> Vec<El> {
        let (t, k) = (self.t, self.k);
        let phone = self.phone;
        let step = |label: &'static str, name: &'static str, by: i8| {
            Button::new(label).on_press(move |s: &mut State| s.run(|e| e.tune(phone, |t| t.boost_db += by))).build(k).label(name).key(name)
        };
        let now = if t.boost_db == 0 { "0 dB".into() } else { format!("{:+} dB", t.boost_db) };
        let boost = row()
            .w_full()
            .items_center()
            .gap(8.0)
            .child(self.name("Mic boost").grow(1.0))
            .child(step("−", "Quieter", -3))
            .child(text(now).font(tabular(k)).color(k.c.text_muted).w(56.0).align(Align::Center))
            .child(step("+", "Louder", 3));
        let level = self.name("Automatic volume").grow(1.0);
        let switch = Switch::new(t.level).label("Automatic volume").hide_label().on_toggle(move |s: &mut State| s.run(|e| e.tune(phone, |t| t.level ^= true)));
        let level = row().w_full().items_center().child(level).child(switch.build(k));
        vec![boost, level, self.choice("Noise cancelling", &["Off", "Low", "Mid", "High"], t.denoise, |t, i| t.denoise = i)]
    }

    fn camera(&self, lens: Option<Lens>) -> Vec<El> {
        let (t, k) = (self.t, self.k);
        let size = self.choice("Video quality", &["240", "360", "540", "720", "1080"], t.size, |t, i| t.size = i);
        let pick = SegmentedControl::new(&["30", "60", "120"], Some(t.rate.into()))
            .label("Frames per second")
            .width(Some(150.0))
            .on_pick(self.set(|t, i| t.rate = i as u8))
            .build(k);
        let rate = row().w_full().items_center().child(self.name("Frames per second").grow(1.0)).child(pick);
        let slower = lens.filter(|l| (l.rate as u32) < camera::RATES[t.rate as usize]);
        let limit = slower.map(|l| quiet(k, format!("This camera goes up to {}.", l.rate)).key("limit"));
        let mut rows = vec![size, col().w_full().gap(10.0).child(rate).children(limit)];
        rows.extend(lens.filter(|l| l.zoom.0 < l.zoom.1).map(|l| self.zoom(l.zoom)));
        rows
    }

    /// Phones pick the lens that goes with it, so a button for each is just a place to jump to.
    fn zoom(&self, (out, closest): (u8, u8)) -> El {
        let phone = self.phone;
        let now = self.t.zoom.clamp(out, closest);
        let stops: Vec<u8> =
            [out.min(10), 10, 20, 50].into_iter().filter(|z| (out..=closest).contains(z)).collect::<std::collections::BTreeSet<_>>().into_iter().collect();
        let names: Vec<String> = stops.iter().map(|z| times(*z).trim_end_matches('×').to_owned()).collect();
        let at = stops.iter().position(|z| *z == now);
        let lenses = SegmentedControl::new(&names, at)
            .label("Lens")
            .width(Some(46.0 * stops.len() as f32))
            .on_pick(self.set(move |t, i| t.zoom = stops[i]))
            .build(self.k);
        let bar = Slider::new("zoom", now.into())
            .range(out.into()..=closest.into())
            .step(1.0)
            .label("Zoom")
            .hide_label()
            .value_text(times(now))
            .on_change(move |s: &mut State, v, _| s.run(|e| e.tune(phone, |t| t.zoom = v as u8)));
        let head = row().w_full().items_center().gap(8.0).child(self.name("Zoom"));
        let head = head.child(text(times(now)).font(tabular(self.k)).color(self.k.c.text_muted).grow(1.0)).child(lenses);
        col().w_full().gap(10.0).child(head).child(bar.fill().build(self.k))
    }

    fn look(&self, lens: Lens, s: &State, layer: &mut Vec<El>) -> Vec<El> {
        let t = self.t;
        let mut rows = vec![];
        if lens.brightness {
            let words = if t.brightness == 0 { String::new() } else { format!("{:+}", t.brightness) };
            rows.push(self.slider("Brightness", words, t.brightness.into(), (-6.0, 6.0), |t, v| t.brightness = v as i8));
        }
        if lens.focus {
            let words = match t.focus {
                0 => "Auto".into(),
                1 => "Closest".into(),
                FARTHEST => "Far".into(),
                n => n.to_string(),
            };
            rows.push(self.slider("Focus", words, t.focus.into(), (0.0, FARTHEST.into()), |t, v| t.focus = v as u8));
        }
        if lens.white {
            rows.push(self.list("White balance", camera::WHITES.map(|w| w.0), t.white, |t, i| t.white = i, (s, 0), layer));
        }
        rows.push(self.list("Effect", camera::EFFECTS.map(|e| e.0), t.effect, |t, i| t.effect = i, (s, 1), layer));
        let light = lens.torch.then(|| self.switch("Light", t.torch, |t| t.torch ^= true));
        rows.push(row().w_full().justify_between().child(self.switch("Mirror", t.mirror, |t| t.mirror ^= true)).children(light));
        rows
    }
}

fn times(zoom: u8) -> String {
    if zoom.is_multiple_of(10) { format!("{}×", zoom / 10) } else { format!("{:.1}×", zoom as f32 / 10.0) }
}

// ---- Settings ----

fn settings(s: &State, k: &Kit, layer: &mut Vec<El>) -> El {
    let line = |label: String| {
        row().w_full().min_h(52.0).items_center().gap(12.0).child(text(label).font(k.ty.body).color(k.c.text_base).truncate().grow(1.0).shrink())
    };
    let roles = SegmentedControl::new(&["Send", "Receive"], Some(matches!(s.view, View::Receive(_)) as usize))
        .label("What this device does")
        .on_pick(|s: &mut State, i, _| {
            s.run(|e| e.set_sends(i == 0));
            s.address = None;
            if let Some(e) = &s.engine {
                s.view = e.view();
            }
        })
        .build(k);
    let page = col().w_full().grow(1.0).min_h(0.0).px(2.0).key("options").scroll(ScrollSpec::default()).child(line("Mode".into()).child(roles));
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    let page = page.child(line("Mute shortcut".into()).child(mute_key(s, k))).children(
        // Nobody would guess the second half.
        s.desk.mute_key.is_recording().then(|| quiet(k, "Press the keys together. Backspace leaves you without a shortcut.")),
    );
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    let page = {
        let starts = Switch::new(s.desk.starts).label("Start with the computer").hide_label().on_toggle(crate::desk::toggle_starts);
        page.child(line("Start with the computer".into()).child(starts.build(k).key("starts"))).children(s.desk.trouble.clone().map(|why| quiet(k, why)))
    };
    let news = Switch::new(s.wants_news).label("Tell me about new versions").hide_label().on_toggle(|s: &mut State| s.run(|e| e.toggle_news()));
    let page = page.child(line("Tell me about new versions".into()).child(news.build(k).key("wants-news")));
    let v = match &s.view {
        View::Receive(v) => v,
        View::Send(v) if cfg!(any(target_os = "ios", target_os = "android", feature = "snap")) => return page.child(patience(v.patience, k)),
        View::Send(_) => return page,
    };

    let options: Vec<SelectOption> = v.outputs.iter().map(|o| SelectOption::new(o.id.clone(), o.name.clone())).collect();
    let picker = Select::options("output", options)
        .current(v.output.as_ref().map(|o| o.id.as_str()))
        .placeholder("Nowhere yet")
        .label("Play the phone into")
        .open_state(&s.outputs, |s: &mut State| &mut s.outputs)
        .on_choose(|s: &mut State, id: &str, _| s.run(|e| e.set_output(Some(id.to_owned()))))
        .build(k, layer);
    let mut page = page.child(line("Play into".into()).child(picker));
    let mute = Switch::new(v.mute_tests).label("Mute the mic while testing audio").hide_label().on_toggle(|s: &mut State| s.run(|e| e.toggle_mute_tests()));
    page = page.child(line("Mute the mic while testing audio".into()).child(mute.build(k).key("mute-tests")));
    let usb = Switch::new(v.usb != Cable::Off).label("Phones on a USB cable").hide_label().on_toggle(|s: &mut State| s.run(|e| e.toggle_usb()));
    page = page.child(line("Phones on a USB cable".into()).child(usb.build(k).key("usb"))).children(cable(&v.usb).map(|how| quiet(k, how)));
    if let Some(on) = v.webcam {
        let webcam = Switch::new(on).label("Webcam for other apps").hide_label().on_toggle(|s: &mut State| s.run(|e| e.toggle_webcam()));
        page = page.child(line("Webcam for other apps".into()).child(webcam.build(k).key("webcam")));
    }
    for p in v.phones.iter().filter(|p| p.live) {
        let session = p.session;
        let bye = Button::new("Disconnect").on_press(move |s: &mut State| s.run(|e| e.drop_phone(session))).build(k);
        page = page.child(line(p.name.clone()).key(format!("bye-{session}")).child(bye));
    }
    page
}

/// Works while another app is in front, so in the middle of a game too.
#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn mute_key(s: &State, k: &Kit) -> El {
    ShortcutRecorder::new("mute-key", &s.desk.mute_key, |s: &mut State| &mut s.desk.mute_key)
        .label("Mute shortcut")
        .width(170.0)
        .on_change(crate::desk::set_mute_key)
        .build(k)
}

/// What's left to do before a cable works.
fn cable(usb: &Cable) -> Option<String> {
    Some(match usb {
        Cable::Off => return None,
        Cable::Fetching => "Getting what that needs from Google…".into(),
        Cable::Waiting => "Android only. Turn on USB debugging in the phone's developer options, then plug it in.".into(),
        Cable::Locked => "Allow USB debugging on the phone.".into(),
        Cable::Ready => "A phone is plugged in.".into(),
        Cable::Trouble(why) => why.clone(),
    })
}

/// How long a phone waits for a computer before it quits.
fn patience(now: u32, k: &Kit) -> El {
    const CHOICES: [u32; 4] = [30, 5 * 60, 30 * 60, 0];
    let label = "Close without a computer after";
    let pick = SegmentedControl::new(&["30 s", "5 min", "30 min", "Never"], CHOICES.iter().position(|c| *c == now))
        .label(label)
        .width(None)
        .on_pick(|s: &mut State, i, _| s.run(|e| e.set_patience(CHOICES[i])))
        .build(k);
    col().w_full().pt(14.0).gap(12.0).child(text(label).font(k.ty.body).color(k.c.text_base)).child(pick)
}

// ---- Sending ----

fn send(s: &State, v: &SendView, k: &Kit, layer: &mut Vec<El>) -> El {
    let page = col().w_full().grow(1.0).min_h(0.0).gap(12.0).children(trouble(k, &v.trouble)).children(trouble(k, &v.status.error));
    match &v.status.phase {
        Phase::Live { name } => page.child(on_air(s, v, name, k, layer)),
        Phase::Connecting { name } => page.child(stage(pile().child(disc(s, k, false, &MIC)).child(title(k, format!("Connecting to {name}"))))),
        Phase::Pairing { name, code: digits, ours } => {
            let ask = pile().child(title(k, name.clone())).child(code(k, digits));
            page.child(stage(if *ours {
                ask.child(quiet(k, format!("Now confirm it on {name}.")))
            } else {
                ask.child(quiet(k, "Does the computer show the same code?")).child(
                    row()
                        .gap(8.0)
                        .pt(8.0)
                        .child(Button::new("No").control_size(ControlSize::ExtraLarge).on_press(|s: &mut State| s.run(|e| e.disconnect())).build(k))
                        .child(
                            Button::new("It matches")
                                .variant(ButtonVariant::Contrast)
                                .control_size(ControlSize::ExtraLarge)
                                .on_press(|s: &mut State| s.run(|e| e.confirm_code()))
                                .build(k),
                        ),
                )
            }))
        }
        Phase::Idle => page
            .child(stage(
                pile().child(disc(s, k, false, &MIC_OFF)).child(title(k, "Not connected")).child(
                    Button::new("Connect")
                        .variant(ButtonVariant::Contrast)
                        .control_size(ControlSize::ExtraLarge)
                        .on_press(|s: &mut State| s.run(|e| e.search()))
                        .build(k),
                ),
            ))
            .child(by_address(s, k)),
        Phase::Searching if v.status.nearby.is_empty() => page
            .child(stage(
                pile()
                    .child(disc(s, k, false, &MIC))
                    .child(title(k, "Looking for your computer"))
                    .child(quiet(k, "Open voxlan there too, on the same network.").align(Align::Center).max_w(280.0)),
            ))
            .child(by_address(s, k)),
        Phase::Searching => {
            let mut list =
                col().w_full().grow(1.0).min_h(0.0).gap(8.0).px(2.0).key("nearby").scroll(ScrollSpec::default()).child(title(k, "Connect to").self_start());
            for f in &v.status.nearby {
                let id = f.id;
                list = list.child(
                    Button::new(f.name.clone())
                        .control_size(ControlSize::ExtraLarge)
                        .on_press(move |s: &mut State| s.run(|e| e.pick(id)))
                        .build(k)
                        .key(format!("near-{id:02x?}"))
                        .w_full(),
                );
            }
            page.child(list).child(by_address(s, k))
        }
    }
}

fn on_air(s: &State, v: &SendView, name: &str, k: &Kit, layer: &mut Vec<El>) -> El {
    // All of it is the button, so there's no missing it.
    let button = disc(s, k, !v.muted, if v.muted { &MIC_OFF } else { &MIC })
        .key("mute")
        .role("button")
        .label(if v.muted { "Unmute" } else { "Mute" })
        .focusable(true)
        .on_press(|s: &mut State| s.run(|e| e.toggle_mute()));
    let state = if v.muted { "Muted. Tap to talk." } else { "Live. Tap to mute." };
    let mut controls = row().w_full().justify_center().gap(8.0);
    if camera::SUPPORTED {
        let cam = v.camera;
        controls = controls.child(
            Button::new(if cam.is_some() { "Stop camera" } else { "Start camera" })
                .control_size(ControlSize::ExtraLarge)
                .on_press(move |s: &mut State| s.run(|e| e.set_camera(if cam.is_some() { None } else { Some(false) })))
                .build(k)
                .key("camera"),
        );
        if let (Some(front), true) = (cam, camera::HAS_TWO) {
            controls = controls.child(
                Button::new("Flip")
                    .control_size(ControlSize::ExtraLarge)
                    .on_press(move |s: &mut State| s.run(|e| e.set_camera(Some(!front))))
                    .build(k)
                    .key("flip"),
            );
        }
    }
    controls = controls.child(
        Button::new("Disconnect")
            .variant(ButtonVariant::Ghost)
            .control_size(ControlSize::ExtraLarge)
            .on_press(|s: &mut State| s.run(|e| e.disconnect()))
            .build(k),
    );
    let middle = pile().gap(20.0).child(button).child(col().items_center().gap(4.0).child(title(k, name)).child(quiet(k, state))).child(tuning(
        s,
        None,
        v.tuning,
        camera::SUPPORTED,
        v.lens,
        k,
        layer,
    ));
    let middle = col().w_full().grow(1.0).min_h(0.0).px(2.0).key("live").scroll(ScrollSpec::default()).child(stage(middle));
    col().w_full().grow(1.0).min_h(0.0).gap(12.0).child(middle).child(fitted(1, controls))
}

fn by_address(s: &State, k: &Kit) -> El {
    let Some(edit) = &s.address else {
        return Button::new("Enter an address instead")
            .variant(ButtonVariant::GhostMuted)
            .control_size(ControlSize::Large)
            .on_press(|s: &mut State| s.address = Some(TextEdit::new("")))
            .build(k)
            .self_center();
    };
    let field = TextInput::new(edit)
        .label("The computer's address")
        .placeholder("192.168.1.20")
        .on_edit(|s: &mut State| s.address.get_or_insert_with(|| TextEdit::new("")))
        .on_submit(|s: &mut State, _: &mut rune::Tx| s.connect_typed())
        .build(k)
        .key("address")
        .grow(1.0);
    let connect = Button::new("Connect").control_size(ControlSize::Large).on_press(|s: &mut State| s.connect_typed()).build(k).key("connect");
    let mut c = col().w_full().gap(6.0).child(row().w_full().gap(8.0).items_center().child(field).child(connect));
    if s.bad_address {
        c = c.child(quiet(k, "That should look like 192.168.1.20. The computer shows its own."));
    }
    c
}
