//! Turns datagrams that arrive whenever they like into a steady stream.
//!
//! Packets land in a small ring by sequence number and a fractional read cursor follows behind
//! the newest one. The gap between them is the latency. Two clocks never agree exactly, so the
//! cursor runs a hair fast or slow to hold that gap, which is far too little to hear.

use crate::link::{FRAME, RATE};

const SLOTS: usize = 64;
const MS: f64 = RATE as f64 / 1000.0;
const MIN_TARGET: f64 = 25.0 * MS;
const MAX_TARGET: f64 = 160.0 * MS;
/// Most the cursor may drift from real time: 0.4%, about 7 cents.
const MAX_BEND: f64 = 0.004;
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
    calm: usize,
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
            target: 40.0 * MS,
            playing: false,
            gap: 0.0,
            gain: 0.0,
            held: 0.0,
            calm: 0,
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
        if gap > self.target + 120.0 * MS {
            self.cursor = end - self.target;
            self.gap = self.target;
            self.gain = 0.0;
        }
        self.gap += (gap - self.gap) * 0.05;
        let step = 1.0 + ((self.gap - self.target) / (200.0 * MS)).clamp(-1.0, 1.0) * MAX_BEND;

        for (n, o) in out.iter_mut().enumerate() {
            if self.cursor + 2.0 >= end {
                self.playing = false;
                self.filled = [false; SLOTS];
                if !self.muted {
                    // The network is worse than we assumed.
                    self.target = (self.target + 10.0 * MS).min(MAX_TARGET);
                }
                self.calm = 0;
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

        // Ease back towards low latency once things have been fine for ten seconds.
        self.calm += out.len();
        if self.calm > 10 * RATE as usize {
            self.calm = 0;
            self.target = (self.target - 5.0 * MS).max(MIN_TARGET);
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

    fn tone(from: usize) -> [i16; FRAME] {
        std::array::from_fn(|i| {
            let t = (from + i) as f64 / RATE as f64;
            ((t * 440.0 * std::f64::consts::TAU).sin() * 16_000.0) as i16
        })
    }

    /// Plays `secs` through the buffer. `clock` is how fast the sender's clock runs, `deliver`
    /// says when (in ms after capture) each packet shows up, or `None` for lost.
    fn run(secs: usize, clock: f64, deliver: impl Fn(u32) -> Option<f64>) -> (Jitter, Vec<f32>) {
        let mut packets: Vec<(f64, u32)> = (0..secs as u32 * 100)
            .filter_map(|s| deliver(s).map(|late| ((s + 1) as f64 * 10.0 / clock + late, s)))
            .collect();
        packets.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut j = Jitter::default();
        let mut out = vec![];
        let mut next = packets.into_iter().peekable();
        for block in 0..secs * 100 - 20 {
            while next.peek().is_some_and(|p| p.0 <= block as f64 * 10.0) {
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
        assert!(j.latency_ms() < 45.0, "{}", j.latency_ms());
    }

    #[test]
    fn drifting_clocks_never_run_dry_or_pile_up() {
        for clock in [0.9995, 1.0005] {
            let (j, out) = run(120, clock, |_| Some(2.0));
            assert_eq!(j.lost, 0);
            assert!(j.playing);
            assert!(biggest_step(&out) < SMOOTH);
            assert!((15.0..70.0).contains(&j.latency_ms()), "{}", j.latency_ms());
        }
    }

    #[test]
    fn lost_and_reordered_packets_do_not_click() {
        let (j, out) = run(20, 1.0, |s| if s % 37 == 5 { None } else { Some((s % 7) as f64 * 4.0) });
        assert!(j.lost > 0);
        assert!(biggest_step(&out) < SMOOTH * 1.5, "{}", biggest_step(&out));
    }

    #[test]
    fn recovers_after_the_mic_goes_quiet() {
        let (j, out) = run(6, 1.0, |s| if (200..300).contains(&s) { None } else { Some(1.0) });
        assert!(j.playing);
        assert!(out[RATE as usize * 5 / 2..RATE as usize * 29 / 10].iter().all(|s| *s == 0.0));
        assert!(out[RATE as usize * 4..].iter().any(|s| s.abs() > 0.4));
        assert!(biggest_step(&out) < SMOOTH);
    }
}
