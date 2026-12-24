//! A sender and a receiver on one machine, over real sockets.

use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::time::{Duration, Instant};
use voxlan::camera::CameraControl;
use voxlan::camera::codec::{EncodedFrame, VideoCodec};
use voxlan::link::host::Host;
use voxlan::link::sender::{Phase, Sender};
use voxlan::link::transport::{AcceptedLink, Acceptor, ConnectedLink, Connector, Endpoint, LinkProfile, TransportKind};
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
    wait("mute", || h.sources()[0].muted());
    assert_eq!(rms(&talk(&h, &s, 200)), 0.0);

    let jpeg = vec![7u8; 150_000];
    s.push_jpeg(jpeg.clone());
    s.camera_on();
    s.push_jpeg(jpeg.clone());
    let (n, got) = h.feed().next(0, Duration::from_secs(3)).expect("frame");
    assert_eq!((n, &*got), (1, &jpeg));
    // Faster than they can be sent, which must not leave the computer looking at an old one.
    for i in 0..100 {
        s.push_jpeg(vec![i; 150_000]);
    }
    wait("the newest frame", || h.feed().next(0, Duration::from_millis(100)).is_some_and(|(_, jpeg)| jpeg[0] == 99));
    s.push_jpeg(jpeg);
    s.camera_off();
    wait("camera off", || !h.feed().on());
    std::thread::sleep(Duration::from_millis(200));
    assert!(!h.feed().on());
}

#[test]
fn h264_codec_negotiation_streaming_and_keyframe_requests() {
    let (h, addr) = host(&Store::in_memory());
    let s = Sender::start(Store::in_memory(), "phone", false, quiet());
    s.connect(addr);
    pair(&h, &s);

    #[cfg(target_os = "macos")]
    wait("h264 negotiated", || s.preferred_codec() == VideoCodec::H264);

    struct TestControl(Arc<AtomicU32>);
    impl CameraControl for TestControl {
        fn request_keyframe(&self) {
            self.0.fetch_add(1, Relaxed);
        }
    }
    let kf_reqs = Arc::new(AtomicU32::new(0));
    s.set_camera_control(Some(Arc::new(TestControl(kf_reqs.clone()))));
    s.camera_on();

    let idr = vec![0, 0, 0, 1, 0x67, 0x4d, 0x40, 0x1f, 0, 0, 0, 1, 0x68, 0xee, 0, 0, 0, 1, 0x65, 1, 2, 3];
    let p1 = vec![0, 0, 0, 1, 0x41, 4, 5, 6];
    let p2 = vec![0, 0, 0, 1, 0x41, 7, 8, 9];
    s.push_video(EncodedFrame::h264(idr.clone(), true, 10_000, 1920, 1080));
    s.push_video(EncodedFrame::h264(p1.clone(), false, 26_666, 1920, 1080));
    s.push_video(EncodedFrame::h264(p2.clone(), false, 43_333, 1920, 1080));

    let feed = h.feed();
    let (n, f0) = feed.next_frame(0, Duration::from_secs(3)).expect("idr");
    assert_eq!((f0.codec, f0.keyframe, f0.width, f0.height, f0.pts_us), (VideoCodec::H264, true, 1920, 1080, 10_000));
    assert_eq!(&*f0.data, &idr);
    let (n, f1) = feed.next_frame(n, Duration::from_secs(3)).expect("p1");
    assert_eq!((f1.keyframe, f1.pts_us, &*f1.data), (false, 26_666, &p1));
    let (_, f2) = feed.next_frame(n, Duration::from_secs(3)).expect("p2");
    assert_eq!((f2.keyframe, f2.pts_us, &*f2.data), (false, 43_333, &p2));

    // Receiver requesting a keyframe reaches the sender's camera control.
    feed.request_keyframe();
    wait("keyframe request", || kf_reqs.load(Relaxed) >= 1);
}

#[test]
fn modular_wired_stream_only_transport_carries_audio_and_video() {
    struct MockWiredAcceptor {
        listener: TcpListener,
        port: u16,
    }
    impl Acceptor for MockWiredAcceptor {
        fn accept(&self) -> std::io::Result<AcceptedLink> {
            let (s, _) = self.listener.accept()?;
            let _ = s.set_nodelay(true);
            Ok(AcceptedLink { stream: Box::new(s), profile: LinkProfile::for_kind(TransportKind::Wired) })
        }
        fn kind(&self) -> TransportKind {
            TransportKind::Wired
        }
        fn wake(&self) {
            let _ = TcpStream::connect((Ipv4Addr::LOCALHOST, self.port));
        }
    }

    struct MockWiredConnector;
    impl Connector for MockWiredConnector {
        fn connect(&self, endpoint: &Endpoint) -> std::io::Result<ConnectedLink> {
            let Endpoint::Lan(addrs) = endpoint;
            let s = TcpStream::connect(addrs[0])?;
            let _ = s.set_nodelay(true);
            // Stream-only wired link: no UDP datagrams at all.
            Ok(ConnectedLink { stream: Box::new(s), datagrams: None, profile: LinkProfile::for_kind(TransportKind::Wired) })
        }
    }

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let wired_addr = listener.local_addr().unwrap();
    let h = Host::start(Store::in_memory(), "desk", false, quiet()).unwrap();
    h.add_acceptor(MockWiredAcceptor { listener, port: wired_addr.port() }).unwrap();

    let s = Sender::start_with_connector(Store::in_memory(), "usb-phone", false, Arc::new(MockWiredConnector), quiet());
    s.connect(wired_addr);
    pair(&h, &s);

    assert_eq!(s.link_profile().kind, TransportKind::Wired);
    assert_eq!(h.sources()[0].profile.kind, TransportKind::Wired);

    // Audio travels cleanly over the encrypted stream without UDP.
    let heard = talk(&h, &s, 800);
    assert!(rms(&heard[RATE as usize / 2..]) > 0.3, "expected audio over wired stream");

    // H.264 video travels cleanly over the same wired stream.
    s.camera_on();
    let idr = vec![0, 0, 0, 1, 0x67, 0x4d, 0x40, 0x1f, 0, 0, 0, 1, 0x68, 0xee, 0, 0, 0, 1, 0x65, 42];
    s.push_video(EncodedFrame::h264(idr.clone(), true, 5000, 1280, 720));
    let (_, got) = h.feed().next_frame(0, Duration::from_secs(3)).expect("wired frame");
    assert_eq!((got.codec, got.keyframe, &*got.data), (VideoCodec::H264, true, &idr));
}
