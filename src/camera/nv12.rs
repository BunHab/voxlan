//! A picture from a decoder that hands out plain memory.

use super::yuv::Planes;
use jpeg_encoder::{Encoder, ImageBuffer, JpegColorType, SamplingFactor};
use rune::NativeSurface;
use rune::native_surface::{ByteFrame, ColorInfo, Format, Matrix};

pub struct Decoded {
    /// Both even.
    pub width: usize,
    pub height: usize,
    pub matrix: Matrix,
    pub light: Vec<u8>,
    pub color: Vec<u8>,
}

impl Decoded {
    pub fn show(&self, on: &NativeSurface, id: u64) {
        let color = ColorInfo { matrix: self.matrix, ..Default::default() };
        let planes = [self.light.clone(), self.color.clone()];
        let _ = on.push_bytes(ByteFrame { width: self.width as u32, height: self.height as u32, format: Format::Nv12Video, color, planes }, id);
    }

    pub fn planes(&self) -> Planes<'_> {
        Planes::nv12(self.width, self.height, &self.light, &self.color)
    }

    /// For programs that can't do better.
    pub fn jpeg(&self) -> Option<Vec<u8>> {
        let mut out = vec![];
        let mut encoder = Encoder::new(&mut out, 80);
        encoder.set_sampling_factor(SamplingFactor::F_2_2);
        encoder.encode_image(self).ok()?;
        Some(out)
    }
}

impl ImageBuffer for &Decoded {
    fn get_jpeg_color_type(&self) -> JpegColorType {
        JpegColorType::Ycbcr
    }

    fn width(&self) -> u16 {
        self.width as u16
    }

    fn height(&self) -> u16 {
        self.height as u16
    }

    /// Video leaves some room at both ends, JPEGs don't.
    fn fill_buffers(&self, y: u16, to: &mut [Vec<u8>; 4]) {
        let y = y as usize;
        let light = &self.light[y * self.width..][..self.width];
        to[0].extend(light.iter().map(|l| ((*l as i32 - 16) * 255 / 219).clamp(0, 255) as u8));
        let tint = |c: u8| ((c as i32 - 128) * 255 / 224 + 128).clamp(0, 255) as u8;
        for c in self.color[y / 2 * self.width..][..self.width].as_chunks::<2>().0 {
            to[1].extend([tint(c[0]); 2]);
            to[2].extend([tint(c[1]); 2]);
        }
    }
}
