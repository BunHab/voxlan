//! Turns a camera picture the right way up. Phones film sideways, whichever way they're held.

/// One of the picture's planes, with how far apart its rows and its pixels are.
#[derive(Clone, Copy)]
pub struct Plane<'a> {
    pub data: &'a [u8],
    pub row: usize,
    pub pixel: usize,
}

impl Plane<'_> {
    fn at(&self, x: usize, y: usize) -> u8 {
        self.data.get(y * self.row + x * self.pixel).copied().unwrap_or_default()
    }
}

/// Writes `y`, `u` and `v` to `out` as NV21, turned clockwise by a multiple of 90 degrees.
/// `width` and `height` are the picture's before that.
pub fn upright([y, u, v]: [Plane; 3], width: usize, height: usize, degrees: usize, out: &mut [u8]) {
    let (light, color) = out.split_at_mut(width * height);
    turn(width, height, degrees, light.as_chunks_mut().0, |at_x, at_y| [y.at(at_x, at_y)]);
    turn(width / 2, height / 2, degrees, color.as_chunks_mut().0, |at_x, at_y| [v.at(at_x, at_y), u.at(at_x, at_y)]);
}

fn turn<const N: usize>(width: usize, height: usize, degrees: usize, out: &mut [[u8; N]], from: impl Fn(usize, usize) -> [u8; N]) {
    // Small tiles, so what's read stays in the cache even when going down a column.
    const TILE: usize = 32;
    let (w, h) = if degrees.is_multiple_of(180) { (width, height) } else { (height, width) };
    for top in (0..h).step_by(TILE) {
        for left in (0..w).step_by(TILE) {
            for y in top..h.min(top + TILE) {
                let right = w.min(left + TILE);
                for (x, to) in (left..right).zip(&mut out[y * w + left..y * w + right]) {
                    *to = match degrees {
                        90 => from(y, height - 1 - x),
                        180 => from(width - 1 - x, height - 1 - y),
                        270 => from(width - 1 - y, x),
                        _ => from(x, y),
                    };
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_end_up_the_right_way_up() {
        // 4 by 2, with a gap after each row.
        let light = Plane { data: &[1, 2, 3, 4, 0, 5, 6, 7, 8, 0], row: 5, pixel: 1 };
        let (u, v) = (Plane { data: &[10, 0, 11], row: 4, pixel: 2 }, Plane { data: &[20, 0, 21], row: 4, pixel: 2 });
        let turned = |degrees| {
            let mut out = [0; 12];
            upright([light, u, v], 4, 2, degrees, &mut out);
            out
        };
        assert_eq!(turned(0), [1, 2, 3, 4, 5, 6, 7, 8, 20, 10, 21, 11]);
        assert_eq!(turned(90), [5, 1, 6, 2, 7, 3, 8, 4, 20, 10, 21, 11]);
        assert_eq!(turned(180), [8, 7, 6, 5, 4, 3, 2, 1, 21, 11, 20, 10]);
        assert_eq!(turned(270), [4, 8, 3, 7, 2, 6, 1, 5, 21, 11, 20, 10]);
    }
}
