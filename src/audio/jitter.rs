//! Turns datagrams that arrive whenever they like into a steady stream.
//!
//! Packets land in a small ring by sequence number and a fractional read cursor follows behind
//! the newest one. The gap between them is the latency. It is kept as small as the network has
//! shown it can be, plus a little. Two clocks never agree exactly, so the cursor runs a hair
//! fast or slow to hold that gap, which is far too little to hear.

use crate::link::{FRAME, RATE};

const SLOTS: usize = 128;
const MS: f64 = RATE as f64 / 1000.0;
const START: f64 = 30.0 * MS;
const MIN_TARGET: f64 = 8.0 * MS;
const MAX_TARGET: f64 = 160.0 * MS;
/// Kept on top of the worst delay seen lately.
const SPARE: f64 = 4.0 * MS;
/// Most the cursor may drift from real time: 0.5%, about 9 cents.
const MAX_BEND: f64 = 0.005;
/// How long things have to go well before the gap gets smaller. Doubles every time making it
/// smaller turns out to be a mistake.
const PATIENCE: usize = 2 * RATE as usize;
const MAX_PATIENCE: usize = 32 * RATE as usize;
/// 2 ms fades hide the edges of anything missing.
const FADE: f32 = 1.0 / 96.0;

pub struct Jitter {
    slots: Vec<(u32, [i16; FRAME])>,
    filled: [bool; SLOTS],
    /// One past the newest packet.
    head: u32,
    cursor: f64,
    target: f64,
    playing: bool,
    /// Smoothed head-to-cursor distance.
    gap: f64,
    gain: f32,
    held: f32,
    /// Samples played since the last look at the target.
    calm: usize,
    patience: usize,
    /// The gap got smaller since it last ran dry.
    dared: bool,
    /// How far below the usual gap things got in that time.
    dip: f64,
    pub lost: u64,
    /// The mic is muted, so running dry is expected and not the network's fault.
    pub muted: bool,
}

impl Default for Jitter {
    fn default() -> Self {
        Jitter {
            slots: vec![(0, [0; FRAME]); SLOTS],
            filled: [false; SLOTS],
            head: 0,
            cursor: 0.0,
            target: START,
            playing: false,
            gap: 0.0,
            gain: 0.0,
            held: 0.0,
            calm: 0,
            patience: PATIENCE,
            dared: false,
            dip: 0.0,
            lost: 0,
            muted: false,
        }
    }
}

impl Jitter {
    pub fn push(&mut self, seq: u32, pcm: &[i16; FRAME]) {
        // Too late to play.
        if self.playing && ((seq as f64 + 1.0) * FRAME as f64) < self.cursor {
            return;
        }
        let i = seq as usize % SLOTS;
        if self.filled[i] && self.slots[i].0 >= seq {
            return;
        }
        self.slots[i] = (seq, *pcm);
        self.filled[i] = true;
        self.head = self.head.max(seq + 1);
    }

    /// Milliseconds between hearing and playing, on this side of the network.
    pub fn latency_ms(&self) -> f32 {
        if self.playing { (self.gap / MS) as f32 } else { 0.0 }
    }

    fn sample(&self, at: i64) -> Option<f32> {
        let seq = u32::try_from(at.div_euclid(FRAME as i64)).ok()?;
        let i = seq as usize % SLOTS;
        (self.filled[i] && self.slots[i].0 == seq).then(|| self.slots[i].1[at.rem_euclid(FRAME as i64) as usize] as f32 / 32768.0)
    }

    /// Adds this stream into `out` (mono).
    pub fn mix(&mut self, out: &mut [f32]) {
        let end = self.head as f64 * FRAME as f64;
        if !self.playing {
            // Buffered audio from here on; anything older than the target is skipped.
            let oldest = self.oldest() as f64 * FRAME as f64;
            if self.head == 0 || end - oldest < self.target {
                return self.fade_out(out);
            }
            self.playing = true;
            self.cursor = end - self.target;
            self.gap = self.target;
        }

        let gap = end - self.cursor;
        // A burst after a stall leaves us far behind. Jump rather than crawl.
        if gap > self.target + 60.0 * MS {
            self.cursor = end - self.target;
            self.gap = self.target;
            self.gain = 0.0;
        }
        self.gap += (gap - self.gap) * 0.02;
        self.dip = self.dip.max(self.gap - (gap - out.len() as f64));
        // Aims to be back on target in two seconds.
        let step = 1.0 + ((self.gap - self.target) / (2.0 * RATE as f64)).clamp(-MAX_BEND, MAX_BEND);

        for (n, o) in out.iter_mut().enumerate() {
            if self.cursor + 2.0 >= end {
                self.playing = false;
                self.filled = [false; SLOTS];
                if !self.muted {
                    // The network is worse than we assumed.
                    self.target = (self.target + 10.0 * MS).min(MAX_TARGET);
                    if std::mem::take(&mut self.dared) {
                        self.patience = (self.patience * 2).min(MAX_PATIENCE);
                    }
                }
                self.calm = 0;
                self.dip = 0.0;
                return self.fade_out(&mut out[n..]);
            }
            let at = self.cursor.floor() as i64;
            let t = (self.cursor - self.cursor.floor()) as f32;
            let four = [self.sample(at - 1), self.sample(at), self.sample(at + 1), self.sample(at + 2)];
            match four {
                [a, Some(b), Some(c), d] => {
                    self.held = hermite(a.unwrap_or(b), b, c, d.unwrap_or(c), t);
                    self.gain = (self.gain + FADE).min(1.0);
                }
                _ => {
                    if self.gain == 1.0 {
                        self.lost += 1;
                    }
                    self.gain = (self.gain - FADE).max(0.0);
                }
            }
            *o += self.held * self.gain;
            self.cursor += step;
        }

        self.calm += out.len();
        if self.calm > self.patience {
            // Halfway there each time, in case it was luck.
            let enough = (self.dip + SPARE).max(MIN_TARGET);
            let less = (self.target - enough).max(0.0) / 2.0;
            self.dared |= less > MS;
            self.target -= less;
            self.calm = 0;
            self.dip = 0.0;
        }
    }

    fn oldest(&self) -> u32 {
        // Walk back from the head while packets are contiguous.
        let mut s = self.head;
        while s > 0 {
            let i = (s - 1) as usize % SLOTS;
            if !self.filled[i] || self.slots[i].0 != s - 1 {
                break;
            }
            s -= 1;
        }
        s
    }

    fn fade_out(&mut self, out: &mut [f32]) {
        for o in out {
            if self.gain <= 0.0 {
                break;
            }
            self.gain = (self.gain - FADE).max(0.0);
            *o += self.held * self.gain;
        }
    }
}

fn hermite(a: f32, b: f32, c: f32, d: f32, t: f32) -> f32 {
    let c1 = 0.5 * (c - a);
    let c2 = a - 2.5 * b + 2.0 * c - 0.5 * d;
    let c3 = 0.5 * (d - a) + 1.5 * (b - c);
    ((c3 * t + c2) * t + c1) * t + b
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::FRAME_MS;

    const PER_SEC: usize = 1000 / FRAME_MS as usize;

    fn tone(from: usize) -> [i16; FRAME] {
        std::array::from_fn(|i| {
            let t = (from + i) as f64 / RATE as f64;
            ((t * 440.0 * std::f64::consts::TAU).sin() * 16_000.0) as i16
        })
    }

    /// Plays `secs` through the buffer. `clock` is how fast the sender's clock runs, `deliver`
    /// says when (in ms after capture) each packet shows up, or `None` for lost.
    fn run(secs: usize, clock: f64, deliver: impl Fn(u32) -> Option<f64>) -> (Jitter, Vec<f32>) {
        let mut packets: Vec<(f64, u32)> = (0..(secs * PER_SEC) as u32)
            .filter_map(|s| deliver(s).map(|late| ((s + 1) as f64 * FRAME_MS as f64 / clock + late, s)))
            .collect();
        packets.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut j = Jitter::default();
        let mut out = vec![];
        let mut next = packets.into_iter().peekable();
        for block in 0..secs * PER_SEC - 40 {
            while next.peek().is_some_and(|p| p.0 <= block as f64 * FRAME_MS as f64) {
                let s = next.next().unwrap().1;
                j.push(s, &tone(s as usize * FRAME));
            }
            let mut buf = [0.0; FRAME];
            j.mix(&mut buf);
            out.extend(buf);
        }
        (j, out)
    }

    fn biggest_step(pcm: &[f32]) -> f32 {
        pcm.windows(2).map(|w| (w[1] - w[0]).abs()).fold(0.0, f32::max)
    }

    // A 440 Hz tone at this level moves at most ~0.028 per sample; a click would be far more.
    const SMOOTH: f32 = 0.04;

    #[test]
    fn a_clean_network_plays_without_gaps() {
        let (j, out) = run(10, 1.0, |_| Some(2.0));
        assert_eq!(j.lost, 0);
        assert!(biggest_step(&out) < SMOOTH);
        let rms = (out[RATE as usize..].iter().map(|s| s * s).sum::<f32>() / (out.len() - RATE as usize) as f32).sqrt();
        assert!((rms - 0.345).abs() < 0.01, "{rms}");
        assert!(j.latency_ms() < 16.0, "{}", j.latency_ms());
    }

    #[test]
    fn drifting_clocks_never_run_dry_or_pile_up() {
        for clock in [0.9995, 1.0005] {
            let (j, out) = run(120, clock, |_| Some(2.0));
            assert_eq!(j.lost, 0);
            assert!(j.playing);
            assert!(biggest_step(&out) < SMOOTH);
            assert!((5.0..22.0).contains(&j.latency_ms()), "{}", j.latency_ms());
        }
    }

    #[test]
    fn lost_and_reordered_packets_do_not_click() {
        let (j, out) = run(20, 1.0, |s| if s % 37 == 5 { None } else { Some((s % 7) as f64 * 3.0) });
        assert!(j.lost > 0);
        assert!(biggest_step(&out) < SMOOTH * 1.5, "{}", biggest_step(&out));
    }

    #[test]
    fn a_shaky_network_costs_delay_but_settles_down() {
        // Now and then everything is held up for 25 ms.
        let late = |s: u32| 1.0 + (25.0 - (s % 500) as f64 * FRAME_MS as f64).max(0.0);
        let (j, out) = run(120, 1.0, |s| Some(late(s)));
        assert!(j.playing);
        assert!((25.0..60.0).contains(&j.latency_ms()), "{}", j.latency_ms());
        assert!(out[out.len() / 2..].chunks(FRAME).all(|c| c.iter().any(|s| s.abs() > 0.1)), "ran dry late on");
    }

    #[test]
    fn recovers_after_the_mic_goes_quiet() {
        let (j, out) = run(6, 1.0, |s| if (400..600).contains(&s) { None } else { Some(1.0) });
        assert!(j.playing);
        assert!(out[RATE as usize * 5 / 2..RATE as usize * 29 / 10].iter().all(|s| *s == 0.0));
        assert!(out[RATE as usize * 4..].iter().any(|s| s.abs() > 0.4));
        assert!(biggest_step(&out) < SMOOTH);
    }
}
