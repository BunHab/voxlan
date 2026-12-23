//! Takes fans, traffic and typing out of a voice, with the small neural network from RNNoise.

use nnnoiseless::DenoiseState;

/// It works on 10 ms at a time, and answers 10 ms late.
pub const BLOCK: usize = DenoiseState::FRAME_SIZE;
/// How much of the noise each strength leaves in: all of it, then 9 dB and 18 dB less, then as
/// little as it can. Leaving some is easier on the voice.
const LEFT: [f32; 4] = [1.0, 0.35, 0.12, 0.0];
pub const STRONGEST: u8 = LEFT.len() as u8 - 1;

pub struct Denoiser {
    network: Box<DenoiseState<'static>>,
    /// The block being filled, and the one before it, which is what the network answers with.
    filling: Vec<f32>,
    before: [f32; BLOCK],
}

impl Default for Denoiser {
    fn default() -> Denoiser {
        Denoiser { network: DenoiseState::new(), filling: Vec::with_capacity(BLOCK), before: [0.0; BLOCK] }
    }
}

impl Denoiser {
    /// Appends to `out` whatever is ready.
    pub fn run(&mut self, samples: &[f32], strength: u8, out: &mut Vec<f32>) {
        // The network was made for 16 bit samples.
        const SCALE: f32 = 32768.0;
        let left = LEFT[strength.min(STRONGEST) as usize];
        for s in samples {
            self.filling.push(s * SCALE);
            if self.filling.len() == BLOCK {
                let mut clean = [0.0; BLOCK];
                self.network.process_frame(&mut clean, &self.filling);
                out.extend(clean.iter().zip(&self.before).map(|(c, b)| (c + (b - c) * left) / SCALE));
                self.before.copy_from_slice(&self.filling);
                self.filling.clear();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(pcm: &[f32]) -> f32 {
        (pcm.iter().map(|s| s * s).sum::<f32>() / pcm.len() as f32).sqrt()
    }

    #[test]
    fn stronger_leaves_less_noise() {
        // Mostly low, like a fan.
        let (mut seed, mut low) = (1u32, 0.0);
        let fan: Vec<f32> = (0..96_000)
            .map(|_| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                low += (seed as f32 / u32::MAX as f32 - 0.5 - low) * 0.05;
                low * 0.4
            })
            .collect();
        let left = |strength| {
            let mut out = vec![];
            let mut d = Denoiser::default();
            fan.chunks(240).for_each(|c| d.run(c, strength, &mut out));
            assert_eq!(out.len(), fan.len());
            rms(&out[48_000..]) / rms(&fan[48_000..])
        };
        let all: Vec<f32> = (0..=STRONGEST).map(left).collect();
        assert!((all[0] - 1.0).abs() < 0.02, "{all:?}");
        assert!(all.is_sorted_by(|a, b| a > b) && all[3] < 0.1, "{all:?}");
    }
}
