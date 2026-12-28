//! Keeps a voice about as loud wherever the phone is, by turning it up and down slowly.

use crate::link::RATE;

/// How loud speech should end up, and how far it may be turned up or down for that, in decibels.
const GOAL: f32 = -20.0;
const MOST: f32 = 30.0;
const LEAST: f32 = -12.0;
/// 10 ms at a time.
const BLOCK: usize = RATE as usize / 100;
/// Speech stands out from what's always there by this much, and is never quieter than that.
const ABOVE: f32 = 10.0;
const FAINT: f32 = -60.0;
/// Decibels a block. Too loud is worse than too quiet, so down is quicker.
const UP: f32 = 0.04;
const DOWN: f32 = 0.4;

pub struct Leveler {
    /// Turned up by this much, in decibels.
    gain: f32,
    /// The same as a factor, where the last sample left off.
    factor: f32,
    /// How loud speech has been lately, and how loud it is without any.
    speech: Option<f32>,
    room: f32,
    sum: f32,
    count: usize,
}

impl Default for Leveler {
    fn default() -> Leveler {
        Leveler { gain: 0.0, factor: 1.0, speech: None, room: 0.0, sum: 0.0, count: 0 }
    }
}

impl Leveler {
    /// Appends as many samples to `out` as it's given, without holding any back.
    pub fn run(&mut self, samples: &[f32], out: &mut Vec<f32>) {
        for s in samples {
            self.sum += s * s;
            self.count += 1;
            if self.count == BLOCK {
                self.listen(10.0 * (self.sum / BLOCK as f32).max(1e-10).log10());
                (self.sum, self.count) = (0.0, 0);
            }
            // Glides there, as steps would crackle.
            let goal = 10f32.powf(self.gain / 20.0);
            self.factor += (goal - self.factor) / BLOCK as f32;
            out.push(s * self.factor);
        }
    }

    /// One more block, this many decibels loud.
    fn listen(&mut self, loud: f32) {
        // Between words it gets as quiet as the room is. A room only gets louder slowly.
        self.room = if loud < self.room { loud.max(-90.0) } else { self.room + 0.05 };
        if loud < FAINT.max(self.room + ABOVE) {
            // Nobody is talking. Turning up now would only bring the noise closer.
            return;
        }
        let speech = self.speech.get_or_insert(loud);
        *speech += (loud - *speech) * 0.05;
        let off = (GOAL - *speech).clamp(LEAST, MOST) - self.gain;
        self.gain += off.clamp(-DOWN, UP);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Something like words: a third of a second on, a sixth off, with a hum below it all.
    fn talk(secs: usize, volume: f32) -> Vec<f32> {
        let tone = |i: usize, hz: f32| (i as f32 / RATE as f32 * hz * std::f32::consts::TAU).sin();
        (0..secs * RATE as usize).map(|i| if i % 24_000 < 16_000 { tone(i, 200.0) * volume } else { tone(i, 100.0) * 0.0005 }).collect()
    }

    /// How loud the words are over the last two seconds.
    fn words(pcm: &[f32]) -> f32 {
        let end = &pcm[pcm.len() - 2 * RATE as usize..];
        let words: Vec<f32> = end.chunks(24_000).flat_map(|c| &c[2_000..14_000]).copied().collect();
        10.0 * (words.iter().map(|s| s * s).sum::<f32>() / words.len() as f32).log10()
    }

    fn level(l: &mut Leveler, pcm: &[f32]) -> Vec<f32> {
        let mut out = vec![];
        pcm.chunks(240).for_each(|c| l.run(c, &mut out));
        assert_eq!(out.len(), pcm.len());
        out
    }

    #[test]
    fn near_and_far_end_up_alike() {
        let mut l = Leveler::default();
        let far = words(&level(&mut l, &talk(12, 0.02)));
        let near = words(&level(&mut l, &talk(12, 0.7)));
        assert!((far - GOAL).abs() < 3.0 && (near - GOAL).abs() < 3.0, "{far} {near}");
    }

    #[test]
    fn silence_is_not_turned_up() {
        let mut l = Leveler::default();
        level(&mut l, &talk(4, 0.1));
        let before = l.gain;
        let hum: Vec<f32> = (0..20 * RATE as usize).map(|i| (i as f32 / RATE as f32 * 100.0 * std::f32::consts::TAU).sin() * 0.0005).collect();
        level(&mut l, &hum);
        assert!((l.gain - before).abs() < 0.5, "{before} {}", l.gain);
        // Nor is a fan, if that's all there ever was.
        let mut l = Leveler::default();
        level(&mut l, &hum.iter().map(|s| s * 20.0).collect::<Vec<_>>());
        assert_eq!(l.gain, 0.0);
    }
}
