//! H.264 in small pieces. Every picture builds on the one before, so unlike with sound a lost piece
//! has to be sent again, or else the whole thing starts over from a picture that stands alone.

use std::collections::{BTreeMap, VecDeque};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// A piece this big fits a datagram on any network.
pub const PIECE: usize = 1200;
/// A cable has no such limits.
pub const WIRE_PIECE: usize = 32 * 1024;
const HEADER: usize = 14;
/// How many pieces are kept in case they're asked for again.
const KEPT: usize = 512;
/// More than this missing at once isn't worth asking for.
const HOPELESS: u32 = 200;
const ASK_AGAIN: Duration = Duration::from_millis(25);
const ASK_TIMES: u8 = 4;
/// How long a picture may keep the ones after it waiting.
const GIVE_UP: Duration = Duration::from_millis(120);
const START_OVER: Duration = Duration::from_millis(300);
/// Pictures are held back this much at most to space them evenly.
const MOST_ROOM: i32 = 30_000;

/// Microseconds, on a clock of this device's own. Goes round every hour or so.
pub fn clock() -> u32 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u32
}

/// From `b` to `a`, going round included.
fn since(a: u32, b: u32) -> i32 {
    a.wrapping_sub(b) as i32
}

/// Cuts pictures into pieces and remembers the last few.
#[derive(Default)]
pub struct Cutter {
    /// Number of the next piece, and of the next picture.
    piece: u32,
    picture: u32,
    kept: VecDeque<Vec<u8>>,
}

impl Cutter {
    /// `take` tells one time the camera was on from the next, `at` is when it was filmed. `seal`
    /// gets each piece with its number and returns what goes out, to be kept.
    pub fn cut<E>(&mut self, take: u8, key: bool, at: u32, data: &[u8], size: usize, mut seal: impl FnMut(u32, &[u8]) -> Result<Vec<u8>, E>) -> Result<(), E> {
        let count = data.len().div_ceil(size) as u16;
        let mut body = Vec::with_capacity(HEADER + size);
        for (i, piece) in data.chunks(size).enumerate() {
            body.clear();
            body.extend([take, key as u8]);
            body.extend(self.picture.to_be_bytes());
            body.extend(at.to_be_bytes());
            body.extend((i as u16).to_be_bytes());
            body.extend(count.to_be_bytes());
            body.extend(piece);
            let sealed = seal(self.piece, &body)?;
            self.piece += 1;
            if self.kept.len() == KEPT {
                self.kept.pop_front();
            }
            self.kept.push_back(sealed);
        }
        self.picture = self.picture.wrapping_add(1);
        Ok(())
    }

    /// What went out as that piece, if it isn't too long ago.
    pub fn again(&self, piece: u32) -> Option<&[u8]> {
        let back = self.piece.checked_sub(piece)? as usize;
        self.kept.get(self.kept.len().checked_sub(back)?).map(Vec::as_slice)
    }
}

struct Partial {
    key: bool,
    at: u32,
    started: Instant,
    pieces: Vec<Option<Vec<u8>>>,
    left: usize,
}

/// One picture, as the encoder made it.
#[derive(Debug, PartialEq)]
pub struct Whole {
    pub key: bool,
    pub at: u32,
    pub data: Vec<u8>,
}

/// Puts the pieces back together, in order.
#[derive(Default)]
pub struct Gather {
    take: Option<u8>,
    /// Stragglers from the last time the camera was on don't turn it back on.
    over: Option<u8>,
    pictures: BTreeMap<u32, Partial>,
    /// The picture that's due. `None` while only one that stands alone will do.
    next: Option<u32>,
    /// The latest piece so far.
    latest: Option<u32>,
    /// When it was last asked for, and how often.
    missing: BTreeMap<u32, (Option<Instant>, u8)>,
    stuck: Option<Instant>,
    asked: Option<Instant>,
    /// Pieces that came right away, and ones that didn't.
    came: u32,
    lost: u32,
}

impl Gather {
    /// Returns false if that wasn't a piece of anything that's still running.
    pub fn push(&mut self, n: u32, body: &[u8], now: Instant) -> bool {
        let Some((head, data)) = body.split_first_chunk::<HEADER>() else { return false };
        let word = |i: usize| u32::from_be_bytes([head[i], head[i + 1], head[i + 2], head[i + 3]]);
        let short = |i: usize| u16::from_be_bytes([head[i], head[i + 1]]) as usize;
        let (take, key, number, at, index, count) = (head[0], head[1] & 1 != 0, word(2), word(6), short(10), short(12));
        if self.over == Some(take) || index >= count {
            return false;
        }
        if self.take != Some(take) {
            *self = Gather { take: Some(take), over: self.over, ..Default::default() };
        }

        match self.latest {
            Some(l) if n <= l => _ = self.missing.remove(&n),
            Some(l) => {
                let gap = n - l - 1;
                self.lost += gap;
                self.came += 1;
                if gap > HOPELESS {
                    self.start_over();
                } else {
                    self.missing.extend((l + 1..n).map(|i| (i, (None, 0))));
                }
                self.latest = Some(n);
            }
            None => self.latest = Some(n),
        }

        if self.next.is_some_and(|due| number < due) {
            return true;
        }
        let new = || Partial { key, at, started: now, pieces: vec![None; count], left: count };
        let p = self.pictures.entry(number).or_insert_with(new);
        if let Some(slot @ None) = p.pieces.get_mut(index) {
            *slot = Some(data.to_vec());
            p.left -= 1;
        }
        true
    }

    /// The next picture, once it's complete.
    pub fn next(&mut self, now: Instant) -> Option<Whole> {
        let whole = |p: &Partial| p.left == 0;
        let ready = match self.next {
            Some(due) if self.pictures.get(&due).is_some_and(whole) => Some(due),
            // One that stands alone gets past whatever is missing before it.
            _ => self.pictures.iter().rev().find(|(_, p)| p.key && whole(p)).map(|(n, _)| *n),
        };
        if let Some(n) = ready {
            self.pictures = self.pictures.split_off(&n);
            let p = self.pictures.remove(&n)?;
            self.next = Some(n + 1);
            (self.stuck, self.asked) = (None, None);
            return Some(Whole { key: p.key, at: p.at, data: p.pieces.into_iter().flatten().flatten().collect() });
        }
        if self.next.is_none() {
            // Nothing can be done with what comes before one.
            let first = self.pictures.iter().find(|(_, p)| p.key).map_or(u32::MAX, |(n, _)| *n);
            self.pictures = self.pictures.split_off(&first);
        } else if self.pictures.keys().next_back().is_some_and(|last| Some(*last) > self.next) {
            if now - *self.stuck.get_or_insert(now) > GIVE_UP {
                self.start_over();
            }
        } else {
            self.stuck = None;
        }
        None
    }

    /// The decoder is lost, or wasn't running. Only a picture that stands alone helps now.
    pub fn start_over(&mut self) {
        self.next = None;
        self.stuck = None;
        self.pictures.clear();
        self.missing.clear();
    }

    /// Pieces to ask for, and whether to ask for a picture that stands alone.
    pub fn wants(&mut self, now: Instant) -> (Vec<u32>, bool) {
        self.missing.retain(|_, (asked, times)| *times < ASK_TIMES || asked.is_some_and(|t| now - t < ASK_AGAIN));
        let mut again = vec![];
        for (n, (asked, times)) in &mut self.missing {
            if asked.is_none_or(|t| now - t >= ASK_AGAIN) {
                (*asked, *times) = (Some(now), *times + 1);
                again.push(*n);
            }
        }
        let coming = self.pictures.values().any(|p| p.key && now - p.started < GIVE_UP);
        let fresh = self.take.is_some() && self.next.is_none() && !coming && self.asked.is_none_or(|t| now - t > START_OVER);
        if fresh {
            self.asked = Some(now);
        }
        (again, fresh)
    }

    pub fn end(&mut self, take: u8) {
        *self = Gather { over: Some(take), ..Default::default() };
    }

    /// How many out of a thousand had to be asked for since the last call.
    pub fn take_lost(&mut self) -> u16 {
        let (came, lost) = (std::mem::take(&mut self.came), std::mem::take(&mut self.lost));
        (lost as u64 * 1000 / (came as u64 + lost as u64).max(1)) as u16
    }
}

/// Spaces pictures the way they were filmed. Wi-Fi likes to hand over a few at once, and showing
/// them like that looks like stutter however many there are.
#[derive(Default)]
pub struct Pace {
    /// How long the quickest ones take, give or take what the two clocks are apart.
    least: Option<i32>,
    /// What's added so that most of the others make it as well.
    room: i32,
    /// The quickest since the last report.
    lately: Option<i32>,
}

impl Pace {
    /// How long to hold back a picture filmed at `at` that's ready `now`.
    pub fn wait(&mut self, at: u32, now: u32) -> Duration {
        let took = since(now, at);
        let least = self.least.get_or_insert(took);
        if took.wrapping_sub(*least) < 0 || took.wrapping_sub(*least) > 2_000_000 {
            *least = took;
        }
        let over = took.wrapping_sub(*least);
        // Clocks drift, and paths change.
        *least = least.wrapping_add(over / 256);
        self.lately = Some(self.lately.map_or(over, |l| l.min(over)));
        self.room = (self.room - self.room / 100).max(over.min(MOST_ROOM));
        Duration::from_micros((self.room - over).max(0) as u64)
    }

    /// By how many milliseconds even the quickest were late since the last call, which means
    /// they're piling up somewhere.
    pub fn take_late(&mut self) -> u16 {
        (self.lately.take().unwrap_or(0) / 1000).clamp(0, u16::MAX as i32) as u16
    }
}

/// Picks how many bits a second the encoder may use, by how the last ones got through.
#[derive(Default)]
pub struct Throttle {
    most: u32,
    now: u32,
}

impl Throttle {
    /// What looks fine at that size and rate, if the network plays along.
    pub fn aim(&mut self, height: u32, rate: u32) -> u32 {
        let pixels = height * height * 16 / 9 * rate;
        let most = (pixels as u64 * 11 / 100).clamp(1_000_000, 20_000_000) as u32;
        if self.most != most {
            (self.most, self.now) = (most, most);
        }
        self.now
    }

    pub fn report(&mut self, lost: u16, late: u16) -> u32 {
        self.now = if lost > 50 || late > 40 {
            self.now / 10 * 7
        } else if lost < 20 && late < 15 {
            self.now + self.most / 20
        } else {
            self.now
        };
        self.now = self.now.clamp((self.most / 10).max(400_000), self.most.max(400_000));
        self.now
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pictures of a few pieces each, every tenth standing alone.
    fn film(cutter: &mut Cutter, take: u8, count: u32) -> Vec<(u32, Vec<u8>)> {
        let mut out = vec![];
        for i in 0..count {
            let data: Vec<u8> = (0..PIECE as u32 * 3 + i).map(|b| (b * 7 + i) as u8).collect();
            let sealed = cutter.cut(take, i % 10 == 0, i * 16_667, &data, PIECE, |n, body| {
                out.push((n, body.to_vec()));
                Ok::<_, ()>(body.to_vec())
            });
            sealed.unwrap();
        }
        out
    }

    fn drain(g: &mut Gather, now: Instant) -> Vec<u32> {
        std::iter::from_fn(|| g.next(now)).map(|w| w.at / 16_667).collect()
    }

    #[test]
    fn pictures_come_out_as_they_went_in() {
        let (mut c, mut g, now) = (Cutter::default(), Gather::default(), Instant::now());
        for (n, body) in film(&mut c, 1, 3) {
            assert!(g.push(n, &body, now));
        }
        let first = g.next(now).unwrap();
        assert_eq!((first.key, first.data.len()), (true, PIECE * 3));
        assert_eq!(first.data[5], 35);
        assert_eq!(drain(&mut g, now), [1, 2]);
        assert_eq!(g.wants(now), (vec![], false));
        assert_eq!(g.take_lost(), 0);
    }

    #[test]
    fn lost_pieces_are_sent_again() {
        let (mut c, mut g, now) = (Cutter::default(), Gather::default(), Instant::now());
        for (n, body) in film(&mut c, 1, 9) {
            if n % 5 != 3 {
                g.push(n, &body, now);
            }
        }
        assert_eq!(drain(&mut g, now), [0]);
        let (again, fresh) = g.wants(now);
        assert_eq!((&again[..], fresh), (&[3, 8, 13, 18, 23, 28, 33][..], false));
        assert!(g.wants(now).0.is_empty());
        assert_eq!(g.wants(now + ASK_AGAIN).0, again);
        for n in again {
            g.push(n, c.again(n).unwrap(), now);
        }
        assert_eq!(drain(&mut g, now), [1, 2, 3, 4, 5, 6, 7, 8]);
        assert!(g.take_lost() > 100);
    }

    #[test]
    fn it_starts_over_when_one_never_comes() {
        let (mut c, mut g, now) = (Cutter::default(), Gather::default(), Instant::now());
        for (n, body) in film(&mut c, 1, 25) {
            // All of the third picture, until the next one that stands alone.
            if body[5] != 2 && body[5] < 10 {
                g.push(n, &body, now);
            }
        }
        assert_eq!(drain(&mut g, now), [0, 1]);
        assert!(!g.wants(now).1);
        let later = now + GIVE_UP + Duration::from_millis(1);
        assert_eq!(drain(&mut g, later), [] as [u32; 0]);
        assert!(g.wants(later).1);
        assert!(!g.wants(later).1);
        let mut c = Cutter::default();
        for (n, body) in film(&mut c, 1, 25) {
            if body[5] >= 10 {
                g.push(n, &body, later);
            }
        }
        // Straight to the newest that stands alone.
        assert_eq!(drain(&mut g, later), [20, 21, 22, 23, 24]);
    }

    #[test]
    fn nothing_comes_after_the_end() {
        let (mut c, mut g, now) = (Cutter::default(), Gather::default(), Instant::now());
        let old = film(&mut c, 1, 2);
        g.push(old[0].0, &old[0].1, now);
        g.end(1);
        assert!(!g.push(old[1].0, &old[1].1, now));
        assert_eq!(g.wants(now), (vec![], false));
        for (n, body) in film(&mut c, 2, 2) {
            assert!(g.push(n, &body, now));
        }
        assert_eq!(drain(&mut g, now), [0, 1]);
    }

    #[test]
    fn rubbish_is_ignored() {
        let mut g = Gather::default();
        assert!(!g.push(0, &[1; 5], Instant::now()));
        assert!(!g.push(0, &[0; 40], Instant::now()));
        assert!(Cutter::default().again(7).is_none());
    }

    #[test]
    fn bunched_up_pictures_are_spaced_out() {
        let mut pace = Pace::default();
        // The phone's clock is way ahead, and about to go round.
        let filmed = |i: u32| (i * 16_667).wrapping_sub(3_000_000);
        let mut shown = vec![];
        for i in 0..400u32 {
            // Three at a time.
            let came = (i / 3 * 3 + 2) * 16_667 + 9_000;
            shown.push(came + pace.wait(filmed(i), came).as_micros() as u32);
        }
        let gaps: Vec<u32> = shown.windows(2).skip(200).map(|w| w[1] - w[0]).collect();
        let odd = gaps.iter().filter(|g| !(12_000..22_000).contains(*g)).count();
        assert!(odd < gaps.len() / 2, "{gaps:?}");
        assert_eq!(pace.take_late(), 0);
        // Everything takes longer all of a sudden.
        for i in 400..430u32 {
            pace.wait(filmed(i), i * 16_667 + 100_000);
        }
        assert!(pace.take_late() > 50);
    }

    #[test]
    fn a_bad_network_gets_fewer_bits() {
        let mut t = Throttle::default();
        let most = t.aim(720, 60);
        assert!((4_000_000..8_000_000).contains(&most));
        let after = (0..4).map(|_| t.report(0, 80)).last().unwrap();
        assert!(after < most / 3);
        assert_eq!(t.aim(720, 60), after);
        assert_eq!((0..40).map(|_| t.report(0, 0)).last(), Some(most));
        assert!(t.aim(1080, 60) > most);
    }
}
