//! "Is this thing on?": records a few seconds of the phone, then plays them back. Playing it
//! live instead would let the phone hear itself and howl.

use crate::link::RATE;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

pub const SECONDS: usize = 4;
const LEN: usize = SECONDS * RATE as usize;
/// About -50 dB. A quiet room stays under it, a voice doesn't.
const QUIET: f32 = 0.003;

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Check {
    #[default]
    Idle,
    Recording,
    Playing,
    /// Nothing worth playing back came through.
    Silent,
}

/// Listens in on what is sent to the cable while a check is running.
#[derive(Default)]
pub struct Tape {
    on: AtomicBool,
    pcm: Mutex<Vec<f32>>,
}

impl Tape {
    pub fn start(&self) {
        let mut pcm = self.pcm.lock().unwrap();
        pcm.clear();
        // Up front, so the audio thread never has to allocate.
        pcm.reserve(LEN);
        self.on.store(true, Relaxed);
    }

    pub fn record(&self, mono: &[f32]) {
        if !self.on.load(Relaxed) {
            return;
        }
        let mut pcm = self.pcm.lock().unwrap();
        let room = LEN - pcm.len();
        pcm.extend_from_slice(&mono[..mono.len().min(room)]);
        if pcm.len() == LEN {
            self.on.store(false, Relaxed);
        }
    }

    pub fn full(&self) -> bool {
        !self.on.load(Relaxed)
    }

    /// The recording, unless it's just silence.
    pub fn stop(&self) -> Option<Vec<f32>> {
        self.on.store(false, Relaxed);
        let pcm = std::mem::take(&mut *self.pcm.lock().unwrap());
        pcm.iter().any(|s| s.abs() > QUIET).then_some(pcm)
    }
}

/// Plays `pcm` once, then silence.
pub fn once(pcm: Vec<f32>) -> impl Fn(&mut [f32]) + Send + Sync + 'static {
    let at = AtomicUsize::new(0);
    move |out| {
        let from = at.fetch_add(out.len(), Relaxed).min(pcm.len());
        for (o, s) in out.iter_mut().zip(&pcm[from..]) {
            *o = *s;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plays_back_what_it_heard() {
        let tape = Tape::default();
        tape.record(&[0.9; 480]);
        tape.start();
        for _ in 0..LEN / 480 + 5 {
            tape.record(&[0.5; 480]);
        }
        assert!(tape.full());
        let play = once(tape.stop().unwrap());
        let mut heard = vec![0.0; LEN + 100];
        for block in heard.chunks_mut(441) {
            play(block);
        }
        assert!(heard[..LEN].iter().all(|s| *s == 0.5));
        assert!(heard[LEN..].iter().all(|s| *s == 0.0));
    }

    #[test]
    fn silence_is_reported_instead_of_played() {
        let tape = Tape::default();
        tape.start();
        tape.record(&[0.001; 480]);
        assert_eq!(tape.stop(), None);
    }
}
