//! Stands in for easyfft, with only what nnnoiseless uses. Like the original, neither direction
//! is normalized. Even lengths only.

pub use num_complex;

use num_complex::Complex32 as C;
use std::array::from_fn;
use std::f32::consts::TAU;
use std::ops::{Deref, MulAssign};

pub mod prelude {
    pub use crate::{DynRealFft, DynRealIfft};
}

pub mod dyn_size {
    pub mod realfft {
        pub use crate::DynRealDft;
    }
}

pub trait DynRealFft<T> {
    fn real_fft_using(&self, output: &mut DynRealDft<T>);
}

pub trait DynRealIfft<T> {
    fn real_ifft_using(&self, output: &mut [T]);
}

/// The first half of a real signal's spectrum. The other half mirrors it.
#[derive(Clone)]
pub struct DynRealDft<T> {
    bins: Vec<num_complex::Complex<T>>,
    /// One turn around the unit circle, clockwise, in as many steps as the signal is long.
    turn: Vec<C>,
}

impl DynRealDft<f32> {
    pub fn new(offset: f32, bins: &[C], len: usize) -> Self {
        assert!(len.is_multiple_of(2) && bins.len() == len / 2);
        let bins = [&[offset.into()], bins].concat();
        DynRealDft { bins, turn: (0..len).map(|i| C::cis(-TAU * i as f32 / len as f32)).collect() }
    }

    pub fn get_offset(&self) -> &f32 {
        &self.bins[0].re
    }

    pub fn get_offset_mut(&mut self) -> &mut f32 {
        &mut self.bins[0].re
    }

    pub fn get_frequency_bins(&self) -> &[C] {
        &self.bins[1..]
    }

    pub fn get_frequency_bins_mut(&mut self) -> &mut [C] {
        &mut self.bins[1..]
    }
}

impl Deref for DynRealDft<f32> {
    type Target = [C];
    fn deref(&self) -> &[C] {
        &self.bins
    }
}

impl MulAssign<f32> for DynRealDft<f32> {
    fn mul_assign(&mut self, by: f32) {
        self.bins.iter_mut().for_each(|b| *b *= by);
    }
}

impl MulAssign<&[f32]> for DynRealDft<f32> {
    fn mul_assign(&mut self, by: &[f32]) {
        self.bins.iter_mut().zip(by).for_each(|(b, by)| *b *= by);
    }
}

impl DynRealFft<f32> for [f32] {
    /// Even samples go in as the real part and odd ones as the imaginary part, which halves the work.
    fn real_fft_using(&self, output: &mut DynRealDft<f32>) {
        let half = self.len() / 2;
        assert_eq!(output.turn.len(), self.len());
        let pairs: Vec<C> = self.as_chunks().0.iter().map(|&[re, im]| C { re, im }).collect();
        let mut z = vec![C::ZERO; half];
        fft(&pairs, &mut z, 1, &output.turn);
        for (k, bin) in output.bins.iter_mut().enumerate() {
            let (a, b) = (z[k % half], z[(half - k) % half].conj());
            *bin = ((a + b) - C::I * output.turn[k] * (a - b)) * 0.5;
        }
    }
}

impl DynRealIfft<f32> for DynRealDft<f32> {
    fn real_ifft_using(&self, output: &mut [f32]) {
        let half = output.len() / 2;
        assert_eq!(self.turn.len(), output.len());
        // A real signal has nothing imaginary at either end.
        let bin = |k: usize| if k.is_multiple_of(half) { self.bins[k].re.into() } else { self.bins[k] };
        // Backwards is forwards with everything mirrored.
        let pairs: Vec<C> = (0..half)
            .map(|k| {
                let (a, b) = (bin(k), bin(half - k).conj());
                ((a + b) + C::I * self.turn[k].conj() * (a - b)).conj()
            })
            .collect();
        let mut z = vec![C::ZERO; half];
        fft(&pairs, &mut z, 1, &self.turn);
        for (out, z) in output.as_chunks_mut().0.iter_mut().zip(z) {
            *out = [z.re, -z.im];
        }
    }
}

/// Transforms every `step`th value of `x` into `out`.
fn fft(x: &[C], out: &mut [C], step: usize, turn: &[C]) {
    let n = out.len();
    let Some(p) = [4, 2, 3, 5].into_iter().find(|p| n.is_multiple_of(*p)) else {
        assert_eq!(n, 1, "only lengths made of 2, 3 and 5");
        out[0] = x[0];
        return;
    };
    let m = n / p;
    for (i, part) in out.chunks_exact_mut(m).enumerate() {
        fft(&x[i * step..], part, step * p, turn);
    }
    // `turn` goes around once per signal, which is twice as long as what's transformed here.
    let step = step * 2;
    for k in 0..m {
        let t: [C; 5] = from_fn(|i| if i < p { out[i * m + k] * turn[i * k * step] } else { C::ZERO });
        match p {
            2 => {
                out[k] = t[0] + t[1];
                out[m + k] = t[0] - t[1];
            }
            4 => {
                let (a, b, c, d) = (t[0] + t[2], t[0] - t[2], t[1] + t[3], t[1] - t[3]);
                let d = C { re: d.im, im: -d.re };
                (out[k], out[m + k], out[2 * m + k], out[3 * m + k]) = (a + c, b + d, a - c, b - d);
            }
            _ => {
                for j in 0..p {
                    out[j * m + k] = (1..p).fold(t[0], |sum, i| sum + t[i] * turn[i * j % p * m * step]);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_definition_and_comes_back() {
        for len in [2, 8, 30, 960] {
            let mut seed = 1u32;
            let x: Vec<f32> = (0..len)
                .map(|_| {
                    seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                    seed as f32 / u32::MAX as f32 - 0.5
                })
                .collect();
            let mut dft = DynRealDft::new(0.0, &vec![C::ZERO; len / 2], len);
            x.real_fft_using(&mut dft);
            for (k, bin) in dft.iter().enumerate() {
                let want: num_complex::Complex64 = x
                    .iter()
                    .enumerate()
                    .map(|(i, x)| num_complex::Complex64::cis(-std::f64::consts::TAU * (i * k % len) as f64 / len as f64) * *x as f64)
                    .sum();
                assert!((want.re as f32 - bin.re).hypot(want.im as f32 - bin.im) < 1e-4, "{len} {k}: {bin} should be {want}");
            }
            let mut back = vec![0.0; len];
            dft.real_ifft_using(&mut back);
            assert!(back.iter().zip(&x).all(|(b, x)| (b / len as f32 - x).abs() < 1e-6), "{len}");
        }
    }
}
