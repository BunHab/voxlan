//! Where the phone's voice comes out: normally a virtual cable that other apps see as a mic.
//! voxlan brings its own, see `driver`.

use crate::link::RATE;
use rune::{AudioOutput, AudioOutputDevice, AudioOutputSpec, AudioOutputState, SampleFormat};
use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

/// Playback side of the loopback drivers people actually install, lowercase.
const CABLES: [&str; 7] = ["voxlan", "unitra virtual audio cable", "blackhole", "cable input", "vb-cable", "voicemeeter input", "loopback audio"];

pub fn is_cable(name: &str) -> bool {
    let name = name.to_lowercase();
    CABLES.iter().any(|c| name.contains(c))
}

/// What the recording side is called, since that's the name to look for in Discord or Zoom.
pub fn mic_name(output: &str) -> String {
    // Windows adds the driver's name in brackets.
    if output.starts_with("voxlan") {
        return "voxlan".into();
    }
    output.replace("CABLE Input", "CABLE Output").replace("Voicemeeter Input", "Voicemeeter Out B1")
}

pub fn devices() -> Vec<AudioOutputDevice> {
    rune::list_audio_output_devices()
}

/// The chosen device if it's plugged in, otherwise a virtual cable if there is one. Never the
/// speakers on our own initiative: a phone in the same room would howl.
pub fn pick(all: &[AudioOutputDevice], chosen: Option<&str>) -> Option<AudioOutputDevice> {
    let by_id = chosen.and_then(|id| all.iter().find(|d| d.id() == id));
    by_id.or_else(|| all.iter().find(|d| is_cable(d.name()))).cloned()
}

/// Somewhere a person can hear, for listening in.
pub fn speakers(all: &[AudioOutputDevice]) -> Option<&AudioOutputDevice> {
    let audible = || all.iter().filter(|d| !is_cable(d.name()));
    audible().find(|d| d.is_default()).or_else(|| audible().next())
}

/// Linear gain, shared with the audio thread.
#[derive(Clone)]
pub struct Gain(Arc<AtomicU32>);

impl Gain {
    pub fn new(db: i32) -> Gain {
        let g = Gain(Arc::default());
        g.set_db(db);
        g
    }

    pub fn set_db(&self, db: i32) {
        self.0.store(10f32.powf(db as f32 / 20.0).to_bits(), Relaxed);
    }

    pub fn get(&self) -> f32 {
        f32::from_bits(self.0.load(Relaxed))
    }
}

pub struct Speaker {
    out: AudioOutput,
    pub device: String,
}

impl Speaker {
    pub fn open(device: &AudioOutputDevice, gain: Gain, mix: impl Fn(&mut [f32]) + Send + Sync + 'static) -> Result<Speaker, String> {
        let spec = AudioOutputSpec::new(SampleFormat::F32, RATE, 2)
            .device_id(device.id())
            .app_name("voxlan")
            .stream_name("Phone microphone")
            .on_render(move |stereo, _| render(stereo, gain.get(), &mix));
        let out = AudioOutput::open(spec).map_err(|e| e.to_string())?;
        out.play();
        Ok(Speaker { out, device: device.id().to_owned() })
    }

    pub fn lost(&self) -> bool {
        matches!(self.out.state(), AudioOutputState::DeviceLost(_))
    }
}

fn render(stereo: &mut [f32], gain: f32, mix: &impl Fn(&mut [f32])) -> usize {
    thread_local!(static MONO: RefCell<Vec<f32>> = const { RefCell::new(vec![]) });
    MONO.with_borrow_mut(|mono| {
        mono.clear();
        mono.resize(stereo.len() / 2, 0.0);
        mix(mono);
        for (lr, m) in stereo.as_chunks_mut::<2>().0.iter_mut().zip(&*mono) {
            lr.fill(soften(m * gain));
        }
        mono.len()
    })
}

/// Straight through at normal levels, rounded off near full scale instead of crackling.
pub fn soften(x: f32) -> f32 {
    let a = x.abs();
    if a <= 0.8 { x } else { x.signum() * (0.8 + 0.2 * ((a - 0.8) / 0.2).tanh()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(id: &str, name: &str, default: bool) -> AudioOutputDevice {
        AudioOutputDevice::new(id, name, default, 2, 48_000)
    }

    #[test]
    fn prefers_your_choice_then_a_cable_and_never_the_speakers() {
        let speakers = dev("spk", "MacBook Pro Speakers", true);
        let cable = dev("bh", "BlackHole 2ch", false);
        let all = [speakers.clone(), cable];
        assert_eq!(pick(&all, None).unwrap().id(), "bh");
        assert_eq!(pick(&all, Some("spk")).unwrap().id(), "spk");
        assert_eq!(pick(&all, Some("unplugged")).unwrap().id(), "bh");
        assert!(pick(&[speakers], None).is_none());
    }

    #[test]
    fn turning_it_up_makes_it_louder_but_never_too_loud() {
        let play = |db: i32, level: f32| {
            let mut out = [0.0; 4];
            render(&mut out, Gain::new(db).get(), &|mono: &mut [f32]| mono.fill(level));
            out[0]
        };
        assert!((play(12, 0.05) / play(0, 0.05) - 3.98).abs() < 0.01);
        assert!(play(24, 1.0) <= 1.0 && play(24, -1.0) >= -1.0);
    }

    #[test]
    fn names_the_microphone_to_look_for() {
        assert_eq!(mic_name("voxlan (Unitra Virtual Audio Cable)"), "voxlan");
        assert_eq!(mic_name("CABLE Input (VB-Audio Virtual Cable)"), "CABLE Output (VB-Audio Virtual Cable)");
    }

    #[test]
    fn plays_back_where_someone_can_hear_it() {
        let cable = dev("bh", "BlackHole 2ch", true);
        let headphones = dev("hp", "Headphones", false);
        assert_eq!(speakers(&[cable.clone(), headphones]).unwrap().id(), "hp");
        assert!(speakers(&[cable]).is_none());
    }

    #[test]
    fn loud_input_never_clips_past_full_scale() {
        let mut out = [0.0; 8];
        assert_eq!(render(&mut out, 8.0, &|m: &mut [f32]| m.fill(0.5)), 4);
        assert!(out.iter().all(|s| *s > 0.95 && *s <= 1.0));
        assert_eq!(soften(0.5), 0.5);
    }
}
