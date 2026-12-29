//! A sender and a receiver on one machine, over real sockets.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use voxlan::camera::{Picture, Shot};
use voxlan::link::host::Host;
use voxlan::link::sender::{Phase, Sender};
use voxlan::link::{FRAME, FRAME_MS, Notify, RATE};
use voxlan::store::Store;

fn quiet() -> Notify {
    Arc::new(|| {})
}

fn wait(what: &str, mut f: impl FnMut() -> bool) {
    let start = Instant::now();
    while !f() {
        assert!(start.elapsed() < Duration::from_secs(8), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn host(store: &Store) -> (Host, SocketAddr) {
    let h = Host::start(store.clone(), "desk", false, quiet()).unwrap();
    let addr = (Ipv4Addr::LOCALHOST, h.port()).into();
    (h, addr)
}

fn pair(h: &Host, s: &Sender) {
    wait("pairing", || matches!(s.status().phase, Phase::Pairing { .. }) && h.sources().len() == 1);
    let Phase::Pairing { code, name, .. } = s.status().phase else { unreachable!() };
    assert_eq!(name, "desk");
    assert_eq!(code, h.sources()[0].code);
    s.approve();
    h.approve(h.sources()[0].session);
    wait("live", || matches!(s.status().phase, Phase::Live { .. }) && h.sources()[0].live());
}

/// Feeds a tone in real time while pulling the mix, and returns what came out.
fn talk(h: &Host, s: &Sender, ms: usize) -> Vec<f32> {
    hear(h.mixer(), s, ms)
}

fn hear(mix: impl Fn(&mut [f32]), s: &Sender, ms: usize) -> Vec<f32> {
    let mut out = vec![];
    let start = Instant::now();
    for block in 0..ms / FRAME_MS as usize {
        let tone: Vec<f32> = (0..FRAME).map(|i| ((block * FRAME + i) as f32 / RATE as f32 * 440.0 * std::f32::consts::TAU).sin() * 0.5).collect();
        s.push_audio(&tone);
        let mut buf = [0.0; FRAME];
        mix(&mut buf);
        out.extend(buf);
        std::thread::sleep((start + Duration::from_millis(FRAME_MS * (block as u64 + 1))).saturating_duration_since(Instant::now()));
    }
    out
}

fn rms(pcm: &[f32]) -> f32 {
    (pcm.iter().map(|s| s * s).sum::<f32>() / pcm.len() as f32).sqrt()
}

#[test]
fn a_stranger_stays_silent_until_both_sides_agree() {
    let (h, addr) = host(&Store::in_memory());
    let s = Sender::start(Store::in_memory(), "phone", false, quiet());
    s.connect(addr);
    wait("pairing", || matches!(s.status().phase, Phase::Pairing { .. }));
    s.approve();
    std::thread::sleep(Duration::from_millis(100));
    assert!(rms(&talk(&h, &s, 200)) == 0.0);
    h.approve(h.sources()[0].session);
    wait("live", || matches!(s.status().phase, Phase::Live { .. }));
    let heard = talk(&h, &s, 1000);
    assert!((rms(&heard[RATE as usize / 2..]) - 0.354).abs() < 0.02);
}

#[test]
fn known_devices_connect_without_asking() {
    let (desk, phone) = (Store::in_memory(), Store::in_memory());
    {
        let (h, addr) = host(&desk);
        let s = Sender::start(phone.clone(), "phone", false, quiet());
        s.connect(addr);
        pair(&h, &s);
    }
    let (h, addr) = host(&desk);
    let s = Sender::start(phone, "phone", false, quiet());
    s.connect(addr);
    wait("live", || matches!(s.status().phase, Phase::Live { .. }) && h.sources().iter().any(|s| s.live()));
    assert!(rms(&talk(&h, &s, 600)[RATE as usize / 3..]) > 0.3);
}

#[test]
fn listening_in_is_separate_from_the_microphone() {
    let (h, addr) = host(&Store::in_memory());
    let s = Sender::start(Store::in_memory(), "phone", false, quiet());
    s.connect(addr);
    pair(&h, &s);
    assert_eq!(rms(&hear(h.ear(), &s, 200)), 0.0);
    h.listen(true);
    let (mix, ear) = (h.mixer(), h.ear());
    let both = |out: &mut [f32]| {
        let mut other = [0.0; FRAME];
        mix(&mut other);
        ear(out);
        out.iter_mut().zip(other).for_each(|(o, m)| *o = o.abs().min(m.abs()));
    };
    assert!(rms(&hear(both, &s, 1000)[RATE as usize / 2..]) > 0.2);
    // Muted for other apps, but not for whoever is testing.
    h.hush(true);
    assert_eq!(rms(&hear(h.mixer(), &s, 200)), 0.0);
    assert!(rms(&hear(h.ear(), &s, 1000)[RATE as usize / 2..]) > 0.2);
    h.hush(false);
    assert!(rms(&hear(h.mixer(), &s, 1000)[RATE as usize / 2..]) > 0.2);
    h.listen(false);
    assert_eq!(rms(&hear(h.ear(), &s, 200)), 0.0);
}

#[test]
fn boosting_the_microphone_makes_it_louder() {
    let (h, addr) = host(&Store::in_memory());
    let s = Sender::start(Store::in_memory(), "phone", false, quiet());
    s.connect(addr);
    pair(&h, &s);
    let level = |db| {
        s.tune(|t| t.boost_db = db);
        rms(&talk(&h, &s, 1000)[RATE as usize / 2..])
    };
    assert!((level(0) - 0.354).abs() < 0.02);
    // Would be far over full scale, so it has to be held back.
    let loud = level(24);
    assert!(loud > 0.8 && loud <= 1.0, "{loud}");
}

#[test]
fn both_ends_agree_on_how_the_microphone_sounds() {
    let (desk, phone) = (Store::in_memory(), Store::in_memory());
    let (h, addr) = host(&desk);
    phone.update(|s| s.tuning.boost_db = 9);
    let s = Sender::start(phone.clone(), "phone", false, quiet());
    s.connect(addr);
    pair(&h, &s);
    let source = h.sources()[0].clone();
    let shown = || source.tuning().unwrap_or_default();
    wait("the phone's settings", || shown().boost_db == 9);
    source.tune(|t| t.denoise = 2);
    source.send_tuning();
    wait("the computer's change", || phone.get().tuning == shown() && shown().denoise == 2);
    s.tune(|t| t.boost_db = 100);
    s.send_tuning();
    wait("the phone's change", || shown().boost_db == 36 && shown().denoise == 2);
}

#[test]
fn cleaned_up_sound_still_flows() {
    let (h, addr) = host(&Store::in_memory());
    let s = Sender::start(Store::in_memory(), "phone", false, quiet());
    s.connect(addr);
    pair(&h, &s);
    s.tune(|t| t.denoise = 1);
    // A steady tone counts as noise, so it's mostly gone, but never all of it at this strength.
    let left = rms(&talk(&h, &s, 1500)[RATE as usize..]);
    assert!(left > 0.05 && left < 0.36, "{left}");
}

#[test]
fn a_quiet_voice_gets_louder() {
    let (desk, phone) = (Store::in_memory(), Store::in_memory());
    let (h, addr) = host(&desk);
    let s = Sender::start(phone.clone(), "phone", false, quiet());
    s.connect(addr);
    pair(&h, &s);
    let source = h.sources()[0].clone();
    wait("the phone's settings", || source.tuning().is_some());
    source.tune(|t| t.level = true);
    source.send_tuning();
    wait("the computer's change", || phone.get().tuning.level);
    let mix = h.mixer();
    let mut loudest = 0f32;
    let start = Instant::now();
    for block in 0..900 {
        // Words with breaks in between.
        let volume = if block % 100 < 60 { 0.02 } else { 0.0 };
        let tone: Vec<f32> = (0..FRAME).map(|i| ((block * FRAME + i) as f32 / RATE as f32 * 440.0 * std::f32::consts::TAU).sin() * volume).collect();
        s.push_audio(&tone);
        let mut buf = [0.0; FRAME];
        mix(&mut buf);
        loudest = buf.iter().fold(loudest, |l, s| l.max(s.abs()));
        std::thread::sleep((start + Duration::from_millis(FRAME_MS * (block as u64 + 1))).saturating_duration_since(Instant::now()));
    }
    assert!(loudest > 0.045, "{loudest}");
}

#[test]
fn turning_a_phone_down_ends_the_call() {
    let (h, addr) = host(&Store::in_memory());
    let s = Sender::start(Store::in_memory(), "phone", false, quiet());
    s.connect(addr);
    wait("pairing", || h.sources().len() == 1);
    h.drop_source(h.sources()[0].session);
    wait("goodbye", || h.sources().is_empty() && s.status().error.is_some());
}

#[test]
fn mute_and_camera_state_get_across() {
    let (h, addr) = host(&Store::in_memory());
    let s = Sender::start(Store::in_memory(), "phone", false, quiet());
    s.connect(addr);
    pair(&h, &s);
    s.set_muted(true);
    s.send_muted();
    wait("mute", || h.sources()[0].muted());
    assert_eq!(rms(&talk(&h, &s, 200)), 0.0);

    let jpeg = vec![7u8; 150_000];
    let first = |limit| h.feed().next(0, limit).and_then(|(n, p)| Some((n, p.jpeg()?.into_owned())));
    s.push_shot(Shot::Jpeg(jpeg.clone()));
    s.camera_on();
    s.push_shot(Shot::Jpeg(jpeg.clone()));
    assert!(first(Duration::from_secs(3)) == Some((1, jpeg.clone())));
    // Faster than they can be sent, which must not leave the computer looking at an old one.
    for i in 0..100 {
        s.push_shot(Shot::Jpeg(vec![i; 150_000]));
    }
    wait("the newest frame", || first(Duration::from_millis(100)).is_some_and(|(_, jpeg)| jpeg[0] == 99));
    s.push_shot(Shot::Jpeg(jpeg));
    s.camera_off();
    wait("camera off", || !h.feed().on());
    std::thread::sleep(Duration::from_millis(200));
    assert!(!h.feed().on());
}

#[test]
fn the_computer_knows_how_full_the_phone_is() {
    use voxlan::link::Battery;
    let (h, addr) = host(&Store::in_memory());
    let s = Sender::start(Store::in_memory(), "phone", false, quiet());
    // Before there's anyone to tell.
    let full = Battery { percent: 100, charging: true };
    s.set_battery(full);
    s.connect(addr);
    pair(&h, &s);
    wait("the battery", || h.sources()[0].battery() == Some(full));
    let low = Battery { percent: 15, charging: false };
    s.set_battery(low);
    wait("less of it", || h.sources()[0].battery() == Some(low));
    assert!(low.low() && !full.low());
}

#[test]
fn the_computer_can_mute_the_phone() {
    let (h, addr) = host(&Store::in_memory());
    let s = Sender::start(Store::in_memory(), "phone", false, quiet());
    s.connect(addr);
    pair(&h, &s);
    assert!(rms(&talk(&h, &s, 1000)[RATE as usize / 2..]) > 0.3);
    h.toggle_mute();
    wait("mute", || s.muted());
    // What's left fades out.
    assert_eq!(rms(&talk(&h, &s, 500)[RATE as usize / 4..]), 0.0);
    h.toggle_mute();
    wait("the phone", || !s.muted());
    assert!(rms(&talk(&h, &s, 1000)[RATE as usize / 2..]) > 0.3);
    // One that was muted on the phone comes back from here too.
    s.set_muted(true);
    s.send_muted();
    wait("its answer", || h.sources()[0].muted());
    h.toggle_mute();
    wait("the phone", || !s.muted());
}

/// Twelve pictures, 320 by 180, of which the first stands alone.
fn clip() -> Vec<Vec<u8>> {
    let all = include_bytes!("clip.h264");
    let starts: Vec<usize> = all.windows(5).enumerate().filter(|(_, w)| w[..4] == [0, 0, 0, 1] && w[4] & 31 == 9).map(|(i, _)| i).collect();
    let ends = starts.iter().skip(1).copied().chain([all.len()]);
    starts.iter().zip(ends).map(|(a, b)| all[*a..b].to_vec()).collect()
}

fn film(h: &Host, s: &Sender) {
    if voxlan::camera::decode::Decoder::new().is_none() {
        assert!(!s.takes_video());
        return eprintln!("no decoder here");
    }
    wait("the codec", || s.takes_video());
    let clip = clip();
    assert_eq!(clip.len(), 12);
    // Twice, as if it was turned off and on in between.
    for _ in 0..2 {
        s.camera_on();
        let feed = h.feed();
        let looking = std::thread::spawn(move || {
            let (mut seen, mut got) = (feed.count(), vec![]);
            let start = Instant::now();
            while got.len() < 12 && start.elapsed() < Duration::from_secs(5) {
                if let Some((n, p)) = feed.next(seen, Duration::from_millis(100)) {
                    seen = n;
                    got.push(p);
                }
            }
            got
        });
        std::thread::sleep(Duration::from_millis(100));
        for (i, data) in clip.iter().enumerate() {
            s.push_shot(Shot::Video { key: i == 0, age_us: 5000, data: data.clone() });
            std::thread::sleep(Duration::from_millis(33));
        }
        let got = looking.join().unwrap();
        // Looking at each one is up to whoever looks, so one may slip through.
        assert!(got.len() >= 11, "{}", got.len());
        assert!(got.iter().all(|p| matches!(**p, Picture::Video(_))));
        let jpeg = got[5].jpeg().expect("a JPEG for OBS");
        assert_eq!(jpeg[..2], [0xFF, 0xD8]);
        s.camera_off();
        wait("camera off", || !h.feed().on());
        std::thread::sleep(Duration::from_millis(100));
        assert!(!h.feed().on());
    }
    let ms = h.sources()[0].camera_delay();
    assert!(ms < 200, "{ms}");
}

#[test]
fn film_gets_across() {
    let (h, addr) = host(&Store::in_memory());
    let s = Sender::start(Store::in_memory(), "phone", false, quiet());
    s.connect(addr);
    pair(&h, &s);
    film(&h, &s);
}

/// Passes calls on, but every tenth datagram gets lost.
fn bad_wifi_to(port: u16) -> SocketAddr {
    let tcp = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let at = tcp.local_addr().unwrap();
    let udp = std::net::UdpSocket::bind(at).unwrap();
    pass_on(tcp, port);
    std::thread::spawn(move || {
        let mut buf = [0; 2048];
        for i in 0u32.. {
            let Ok((n, _)) = udp.recv_from(&mut buf) else { return };
            if i % 10 != 9 {
                let _ = udp.send_to(&buf[..n], (Ipv4Addr::LOCALHOST, port));
            }
        }
    });
    at
}

#[test]
fn a_lost_packet_of_sound_goes_unnoticed() {
    let (h, _) = host(&Store::in_memory());
    let s = Sender::start(Store::in_memory(), "phone", false, quiet());
    s.connect(bad_wifi_to(h.port()));
    pair(&h, &s);
    let heard = talk(&h, &s, 4000);
    // Every frame has more than two whole waves in it, so a quiet one is missing something.
    let frames: Vec<&[f32]> = heard[RATE as usize..].chunks(FRAME).collect();
    let gaps = frames.iter().filter(|f| rms(f) < 0.3).count();
    // A tenth of them would be 60. A busy machine can still be late with a few.
    assert!(gaps < 10, "{gaps} of {}", frames.len());
}

/// What a browser gets for that address, up to where `enough` says so.
fn browse(url: &str, accept: &str, enough: impl Fn(&[u8]) -> bool) -> Vec<u8> {
    use std::io::{Read, Write};
    let (host, path) = url.strip_prefix("http://").unwrap().split_once('/').unwrap();
    let mut c = std::net::TcpStream::connect(host).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    write!(c, "GET /{path} HTTP/1.1\r\nHost: {host}\r\nAccept: {accept}\r\n\r\n").unwrap();
    let (mut all, mut buf) = (vec![], [0; 4096]);
    while !enough(&all) {
        match c.read(&mut buf).unwrap() {
            0 => break,
            n => all.extend(&buf[..n]),
        }
    }
    let body = all.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
    assert!(all.starts_with(b"HTTP/1.1 200"), "{}", String::from_utf8_lossy(&all[..body]));
    all.split_off(body)
}

#[test]
fn obs_gets_the_video_as_it_is() {
    let (h, addr) = host(&Store::in_memory());
    let web = voxlan::camera::web::Web::start(h.feed()).unwrap();
    let page = browse(&web.url(), "text/html,*/*", |_| false);
    assert!(String::from_utf8(page).unwrap().contains("VideoDecoder"));
    let s = Sender::start(Store::in_memory(), "phone", false, quiet());
    s.connect(addr);
    pair(&h, &s);
    if voxlan::camera::decode::Decoder::new().is_none() {
        return eprintln!("no decoder here");
    }
    let clip = clip();
    let size: usize = clip.iter().map(|p| p.len() + 5).sum();
    let url = format!("{}.film", web.url());
    // It says that the camera is off first.
    let watching = std::thread::spawn(move || browse(&url, "*/*", |got| got.len() > size + 400));
    std::thread::sleep(Duration::from_millis(1200));
    s.camera_on();
    for (i, data) in clip.iter().chain(&clip).enumerate() {
        s.push_shot(Shot::Video { key: i % 12 == 0, age_us: 5000, data: data.clone() });
        std::thread::sleep(Duration::from_millis(33));
    }
    let got = watching.join().unwrap();
    let mut strips = vec![];
    let mut rest = &got[..];
    while let Some((len, after)) = rest.split_first_chunk::<4>()
        && let Some((strip, after)) = after.split_at_checked(u32::from_be_bytes(*len) as usize)
    {
        strips.push(strip);
        rest = after;
    }
    strips.retain(|s| s[0] != 3);
    // Nobody looked at it here, so nothing had to be decoded.
    assert_eq!(h.feed().count(), 0);
    assert!(strips.len() >= 12, "{}", strips.len());
    assert!(strips.iter().zip(&clip).enumerate().all(|(i, (s, p))| s[0] == (i == 0) as u8 && s[1..] == p[..]));
}

/// What adb does with a phone on a cable: whatever connects over there comes out over here.
fn cable_to(port: u16) {
    pass_on(std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, voxlan::link::CABLE_PORT)).unwrap(), port);
}

fn pass_on(from: std::net::TcpListener, port: u16) {
    std::thread::spawn(move || {
        for a in from.incoming().flatten() {
            let b = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            for (mut from, mut to) in [(a.try_clone().unwrap(), b.try_clone().unwrap()), (b, a)] {
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut from, &mut to);
                    let _ = to.shutdown(std::net::Shutdown::Write);
                });
            }
        }
    });
}

#[test]
fn a_cable_carries_everything() {
    let desk = Store::in_memory();
    let (h, _) = host(&desk);
    cable_to(h.port());
    let found = voxlan::link::discovery::cable().expect("the computer at the other end");
    assert_eq!((found.name.as_str(), &found.id[..]), ("desk", &desk.get().public[..8]));
    let s = Sender::start(Store::in_memory(), "phone", false, quiet());
    s.connect(found.addrs[0]);
    pair(&h, &s);
    assert!(rms(&talk(&h, &s, 1000)[RATE as usize / 2..]) > 0.3);
    assert!(h.sources()[0].wired());
    film(&h, &s);
}

#[test]
fn the_computer_learns_what_the_camera_can_do_and_steers_it() {
    let (h, addr) = host(&Store::in_memory());
    let phone = Store::in_memory();
    let s = Sender::start(phone.clone(), "phone", false, quiet());
    let lens = voxlan::link::Lens { rate: 60, zoom: (7, 70), brightness: true, ..Default::default() };
    // Before there's anyone to tell.
    s.set_lens(lens);
    s.connect(addr);
    pair(&h, &s);
    wait("lens", || h.sources()[0].lens() == Some(lens));
    wait("tuning", || h.sources()[0].tuning().is_some());
    // As fast as a slider goes. The last one counts, and it never jumps back.
    for zoom in 11..=60 {
        h.sources()[0].tune(|t| t.zoom = zoom);
        h.sources()[0].send_tuning();
        assert_eq!(h.sources()[0].tuning().unwrap().zoom, zoom);
    }
    wait("zoom", || phone.get().tuning.zoom == 60);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(h.sources()[0].tuning().unwrap().zoom, 60);
}
