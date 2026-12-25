//! What webcams deliver: pictures of a fixed size, as NV12. That's how bright every pixel is,
//! then the colour of every two by two.

use super::Picture;
use rune_jpeg::{DecodeLimits, DecodeOptions, UpsampleFilter, decode_raw_with_options};

/// A picture as it lies in memory.
pub struct Planes<'a> {
    w: usize,
    h: usize,
    light: &'a [u8],
    /// Bytes from one pixel's light to the next one's.
    step: usize,
    color: &'a [u8],
    /// Pixels to a colour, either way.
    per: usize,
    /// From 0 to 255. Video leaves some at both ends.
    full: bool,
}

impl<'a> Planes<'a> {
    pub fn nv12(w: usize, h: usize, light: &'a [u8], color: &'a [u8]) -> Planes<'a> {
        Planes { w, h, light, step: 1, color, per: 2, full: false }
    }

    #[cfg_attr(target_os = "android", allow(dead_code))]
    pub fn size(&self) -> (u32, u32) {
        (self.w as u32, self.h as u32)
    }

    /// All three next to each other, as JPEGs have them.
    fn packed(w: usize, h: usize, ycc: &'a [u8]) -> Planes<'a> {
        Planes { w, h, light: ycc, step: 3, color: &ycc[1..], per: 1, full: true }
    }
}

/// Fits it into the middle of a picture that size, black around it. Both have to be even.
pub fn paint(picture: &Picture, width: usize, height: usize, out: &mut Vec<u8>) -> Option<()> {
    let jpeg = match picture {
        Picture::Jpeg(j) => j,
        Picture::Video(d) => {
            fit(&d.planes(), width, height, out);
            return Some(());
        }
    };
    let limits = DecodeLimits { max_width: 4096, max_height: 4096, ..Default::default() };
    let d = decode_raw_with_options(jpeg, DecodeOptions::new(limits).with_upsample(UpsampleFilter::Nearest)).ok()?;
    let (w, h) = (d.info.width as usize, d.info.height as usize);
    (w > 1 && h > 1 && d.pixels.len() == w * h * 3).then(|| fit(&Planes::packed(w, h, &d.pixels), width, height, out))
}

/// Where a pixel comes from: two neighbours, and how much of the second out of 256.
type Mix = (usize, usize, u32);

fn mixes(from: usize, to: usize) -> Vec<Mix> {
    let step = from as f32 / to as f32;
    let mix = |i| {
        let at = ((i as f32 + 0.5) * step - 0.5).clamp(0.0, (from - 1) as f32);
        (at as usize, (at as usize + 1).min(from - 1), (at.fract() * 256.0) as u32)
    };
    (0..to).map(mix).collect()
}

fn fit(p: &Planes, width: usize, height: usize, out: &mut Vec<u8>) {
    let (w, h) = (p.w, p.h);
    // Even all around, so that colours stay on their pixels.
    let (tw, th) = if w * height > h * width { (width, (h * width / w) & !1) } else { ((w * height / h) & !1, height) };
    let (tw, th) = (tw.max(2), th.max(2));
    let (left, top) = ((width - tw) / 4 * 2, (height - th) / 4 * 2);
    out.clear();
    out.resize(width * height, 16);
    out.resize(width * height * 3 / 2, 128);
    let (light, color) = out.split_at_mut(width * height);

    let narrow = |i: usize, room: usize| if p.full { (16 + (i * room + 127) / 255) as u8 } else { i as u8 };
    let bright: [u8; 256] = std::array::from_fn(|i| narrow(i, 219));
    let tint: [u8; 256] = std::array::from_fn(|i| narrow(i, 224));
    let same = (tw, th) == (w, h);
    let (xs, ys) = (mixes(w, tw), mixes(h, th));
    for (y, &(y0, y1, fy)) in ys.iter().enumerate() {
        let line = |y: usize| &p.light[y * w * p.step..][..w * p.step];
        let (a, b) = (line(y0), line(y1));
        let row = &mut light[(top + y) * width + left..][..tw];
        if same && !p.full {
            row.copy_from_slice(a);
        } else if same {
            row.iter_mut().zip(a.iter().step_by(p.step)).for_each(|(o, l)| *o = bright[*l as usize]);
        } else {
            for (o, &(x0, x1, fx)) in row.iter_mut().zip(&xs) {
                let across = |r: &[u8]| r[x0 * p.step] as u32 * (256 - fx) + r[x1 * p.step] as u32 * fx;
                *o = bright[((across(a) * (256 - fy) + across(b) * fy) >> 16) as usize];
            }
        }
        if y % 2 == 0 {
            let row = &mut color[(top + y) / 2 * width + left..][..tw];
            let tints = &p.color[y0 / p.per * w * p.step..];
            for (o, &(x0, ..)) in row.as_chunks_mut::<2>().0.iter_mut().zip(xs.iter().step_by(2)) {
                let at = if p.per == 2 { x0 & !1 } else { x0 * p.step };
                *o = [tint[tints[at] as usize], tint[tints[at + 1] as usize]];
            }
        }
    }
}

/// The same with colours in between, which is what more programs on Linux understand.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn to_yuyv(nv12: &[u8], width: usize, out: &mut Vec<u8>) {
    let (light, color) = nv12.split_at(nv12.len() / 3 * 2);
    out.clear();
    for (y, row) in light.chunks(width).enumerate() {
        let tints = &color[y / 2 * width..][..width];
        for (l, c) in row.as_chunks::<2>().0.iter().zip(tints.as_chunks::<2>().0) {
            out.extend([l[0], c[0], l[1], c[1]]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Upper half bright red, lower half black.
    fn flag(w: usize, h: usize) -> Vec<u8> {
        (0..h).flat_map(|y| [if y < h / 2 { [76, 85, 255] } else { [0, 128, 128] }].repeat(w)).flatten().collect()
    }

    #[test]
    fn pictures_end_up_in_the_middle() {
        let mut out = vec![];
        // Held upright, in a camera that lies flat.
        fit(&Planes::packed(360, 640, &flag(360, 640)), 1280, 720, &mut out);
        assert_eq!(out.len(), 1280 * 720 * 3 / 2);
        let at = |x: usize, y: usize| (out[y * 1280 + x], out[1280 * 720 + y / 2 * 1280 + x / 2 * 2], out[1280 * 720 + y / 2 * 1280 + x / 2 * 2 + 1]);
        assert_eq!(at(100, 300), (16, 128, 128));
        assert_eq!(at(640, 100), (81, 91, 240));
        assert_eq!(at(640, 600), (16, 128, 128));
        assert_eq!((at(436, 100).0, at(439, 100).0), (16, 81));
    }

    #[test]
    fn nothing_changes_at_the_same_size() {
        let mut out = vec![];
        fit(&Planes::packed(64, 36, &flag(64, 36)), 64, 36, &mut out);
        assert!(out[..64 * 18].iter().all(|l| *l == 81) && out[64 * 18..64 * 36].iter().all(|l| *l == 16));
        let (light, color) = out.split_at(64 * 36);
        let mut again = vec![];
        fit(&Planes::nv12(64, 36, light, color), 64, 36, &mut again);
        assert!(out == again);
        fit(&Planes::nv12(64, 36, light, color), 128, 72, &mut again);
        assert_eq!((again[0], &again[128 * 72..][..2], again[128 * 71]), (81, &[91, 240][..], 16));
        let mut packed = vec![];
        to_yuyv(&out, 64, &mut packed);
        assert_eq!((packed.len(), &packed[..4]), (64 * 36 * 2, &[81, 91, 81, 240][..]));
    }

    #[test]
    fn odd_shapes_are_fine() {
        for (w, h) in [(2, 2000), (2000, 2), (426, 240), (1920, 1080)] {
            fit(&Planes::packed(w, h, &flag(w, h)), 640, 360, &mut vec![]);
            let (w, h) = (w & !1, h & !1);
            fit(&Planes::nv12(w, h, &vec![0; w * h], &vec![0; w * h / 2]), 640, 360, &mut vec![]);
        }
    }
}
