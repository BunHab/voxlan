//! Fan-out hub for incoming camera frames on the receiving computer.
//!
//! Distributes [`EncodedFrame`] packets to multiple consumers (the desktop preview decoder,
//! local OBS HTTP clients, and any future virtual camera sink) without dropping inter-frame H.264
//! dependencies.

use super::codec::{EncodedFrame, H264Config, VideoCodec};
use super::decode::DecodedFrame;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Keep enough recent `Arc`-backed frames (~0.5–1s at 60–120fps) so consumers never miss an
/// H.264 P-frame reference during brief scheduling jitter.
const HISTORY_CAP: usize = 96;
const KEYFRAME_DEBOUNCE: Duration = Duration::from_millis(250);

/// Callback invoked when a receiver consumer needs an immediate H.264 IDR keyframe.
pub type OnKeyFrameRequest = Arc<dyn Fn() + Send + Sync>;

/// The live camera feed from whichever phone is currently filming.
#[derive(Default)]
pub struct Feed {
    state: Mutex<FeedState>,
    fresh: Condvar,
    /// Decoded frames shared on demand when a browser client lacks hardware H.264 support.
    decoded: Mutex<DecodedState>,
    decoded_fresh: Condvar,
    decoded_watchers: AtomicUsize,
}

#[derive(Default)]
struct FeedState {
    /// First phone to turn its camera on keeps the feed until it turns it off.
    owner: Option<u32>,
    count: u64,
    codec: Option<VideoCodec>,
    width: u16,
    height: u16,
    h264_config: Option<H264Config>,
    history: VecDeque<(u64, EncodedFrame)>,
    on_keyframe: Option<OnKeyFrameRequest>,
    last_keyframe_req: Option<Instant>,
}

#[derive(Default)]
struct DecodedState {
    count: u64,
    frame: Option<Arc<DecodedFrame>>,
    on_watch: Option<OnKeyFrameRequest>,
}

/// Snapshot of the current feed metadata.
#[derive(Clone, Debug)]
pub struct FeedInfo {
    pub codec: VideoCodec,
    pub width: u16,
    pub height: u16,
    pub h264_config: Option<H264Config>,
}

impl Feed {
    pub fn on(&self) -> bool {
        self.state.lock().unwrap().owner.is_some()
    }

    pub fn info(&self) -> Option<FeedInfo> {
        let s = self.state.lock().unwrap();
        let codec = s.codec?;
        Some(FeedInfo { codec, width: s.width, height: s.height, h264_config: s.h264_config.clone() })
    }

    pub fn codec(&self) -> Option<VideoCodec> {
        self.state.lock().unwrap().codec
    }

    /// How many frames have arrived on this feed.
    pub fn count(&self) -> u64 {
        self.state.lock().unwrap().count
    }

    /// Waits for the next encoded frame after `seen`.
    ///
    /// - For MJPEG, always jumps straight to the newest frame (zero queuing lag).
    /// - For H.264, returns frames strictly in order (`seen + 1`) so inter-frame P-frame references
    ///   stay intact. If a consumer is newly attached (`seen == 0`) or fell past the history window,
    ///   it jumps to the most recent IDR keyframe in history, or asks the phone for an immediate
    ///   keyframe and waits for it.
    pub fn next_frame(&self, seen: u64, limit: Duration) -> Option<(u64, EncodedFrame)> {
        let deadline = Instant::now() + limit;
        let mut requested = false;
        loop {
            let mut s = self.state.lock().unwrap();
            if let Some(found) = pick_frame(&s, seen) {
                return Some(found);
            }
            // Newly attached or lagging H.264 consumer with no keyframe in history: ask the phone.
            if !requested && s.owner.is_some() && s.codec == Some(VideoCodec::H264) {
                let cb = maybe_keyframe_cb(&mut s);
                drop(s);
                if let Some(cb) = cb {
                    cb();
                }
                requested = true;
                s = self.state.lock().unwrap();
                if let Some(found) = pick_frame(&s, seen) {
                    return Some(found);
                }
            }
            let left = deadline.checked_duration_since(Instant::now())?;
            if left.is_zero() {
                return None;
            }
            let (s, wait) = self.fresh.wait_timeout(s, left).unwrap();
            if let Some(found) = pick_frame(&s, seen) {
                return Some(found);
            }
            if wait.timed_out() {
                return None;
            }
        }
    }

    /// Convenience helper returning raw bytes of the next frame (used by legacy MJPEG consumers
    /// and existing loopback tests).
    pub fn next(&self, seen: u64, limit: Duration) -> Option<(u64, Arc<Vec<u8>>)> {
        self.next_frame(seen, limit).map(|(n, f)| (n, f.data))
    }

    /// Asks the currently streaming phone to emit an immediate H.264 IDR keyframe (debounced).
    pub fn request_keyframe(&self) {
        let cb = {
            let mut s = self.state.lock().unwrap();
            maybe_keyframe_cb(&mut s)
        };
        if let Some(cb) = cb {
            cb();
        }
    }

    /// Publishes an incoming encoded frame from `from`. Returns `true` when this frame starts the
    /// feed (or changes codec/dimensions), signalling the UI to refresh.
    pub fn put_frame(&self, from: u32, frame: EncodedFrame, on_keyframe: Option<OnKeyFrameRequest>) -> bool {
        let mut s = self.state.lock().unwrap();
        let started = s.owner.is_none();
        if *s.owner.get_or_insert(from) != from {
            return false;
        }
        if let Some(cb) = on_keyframe {
            s.on_keyframe = Some(cb);
        }
        let codec_changed = s.codec != Some(frame.codec);
        if codec_changed {
            s.history.clear();
            s.h264_config = None;
        }
        s.codec = Some(frame.codec);
        if frame.width > 0 && frame.height > 0 {
            s.width = frame.width;
            s.height = frame.height;
        }
        if frame.codec == VideoCodec::H264
            && frame.keyframe
            && let Some(cfg) = H264Config::from_annex_b(&frame.data)
        {
            s.h264_config = Some(cfg);
        }
        s.count += 1;
        let seq = s.count;
        if frame.codec == VideoCodec::Mjpeg {
            s.history.clear();
            s.history.push_back((seq, frame));
        } else {
            if s.history.len() >= HISTORY_CAP {
                s.history.pop_front();
            }
            s.history.push_back((seq, frame));
        }
        self.fresh.notify_all();
        started || codec_changed
    }

    /// Ends the feed if owned by `from`.
    pub fn end(&self, from: u32) {
        let mut s = self.state.lock().unwrap();
        if s.owner == Some(from) {
            s.owner = None;
            s.codec = None;
            s.width = 0;
            s.height = 0;
            s.h264_config = None;
            s.history.clear();
            s.on_keyframe = None;
            s.last_keyframe_req = None;
            self.fresh.notify_all();
        }
        drop(s);
        let mut d = self.decoded.lock().unwrap();
        d.frame = None;
        self.decoded_fresh.notify_all();
    }

    /// Publishes a locally decoded frame for preview / fallback browser consumers.
    pub fn put_decoded(&self, frame: Arc<DecodedFrame>) {
        let mut d = self.decoded.lock().unwrap();
        d.count += 1;
        d.frame = Some(frame);
        self.decoded_fresh.notify_all();
    }

    /// True if a fallback web client is consuming locally decoded frames (so the decode loop stays
    /// active even while the desktop window is hidden).
    pub fn wants_decoded(&self) -> bool {
        self.decoded_watchers.load(Relaxed) > 0
    }

    /// Registers a hook called whenever a fallback consumer starts watching decoded frames so
    /// the host decode thread wakes immediately even when the desktop window is hidden.
    pub fn set_on_decoded_watch(&self, hook: OnKeyFrameRequest) {
        self.decoded.lock().unwrap().on_watch = Some(hook);
    }

    /// Registers a consumer of locally decoded frames; decrements on drop.
    pub fn watch_decoded(self: &Arc<Self>) -> DecodedWatch {
        self.decoded_watchers.fetch_add(1, Relaxed);
        let hook = self.decoded.lock().unwrap().on_watch.clone();
        if let Some(h) = hook {
            h();
        }
        DecodedWatch(self.clone())
    }

    /// Waits for a decoded frame newer than `seen`.
    pub fn next_decoded(&self, seen: u64, limit: Duration) -> Option<(u64, Arc<DecodedFrame>)> {
        let d = self.decoded.lock().unwrap();
        let (d, _) = self.decoded_fresh.wait_timeout_while(d, limit, |d| d.count <= seen || d.frame.is_none()).unwrap();
        (d.count > seen).then(|| d.frame.clone().map(|f| (d.count, f))).flatten()
    }
}

pub struct DecodedWatch(Arc<Feed>);

impl Drop for DecodedWatch {
    fn drop(&mut self) {
        self.0.decoded_watchers.fetch_sub(1, Relaxed);
    }
}

fn maybe_keyframe_cb(s: &mut FeedState) -> Option<OnKeyFrameRequest> {
    let cb = s.on_keyframe.as_ref()?.clone();
    let now = Instant::now();
    if s.last_keyframe_req.is_some_and(|t| now.saturating_duration_since(t) < KEYFRAME_DEBOUNCE) {
        return None;
    }
    s.last_keyframe_req = Some(now);
    Some(cb)
}

fn pick_frame(s: &FeedState, seen: u64) -> Option<(u64, EncodedFrame)> {
    let &(latest_seq, _) = s.history.back()?;
    if latest_seq <= seen {
        return None;
    }
    // Intra-frame codecs can always jump straight to the newest frame.
    if s.codec != Some(VideoCodec::H264) {
        return s.history.back().cloned();
    }
    let &(oldest_seq, _) = s.history.front()?;
    if seen > 0 && seen + 1 >= oldest_seq {
        // Sequential delivery: pick the immediate next frame (`seen + 1`).
        let idx = (seen + 1 - oldest_seq) as usize;
        if let Some(entry) = s.history.get(idx) {
            return Some(entry.clone());
        }
    }
    // Newly attached consumer (`seen == 0`) or fell behind: start at the newest IDR keyframe > `seen`.
    s.history.iter().rev().find(|(seq, f)| *seq > seen && f.keyframe).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU32;

    #[test]
    fn h264_consumers_receive_frames_in_order_and_start_on_keyframe() {
        let feed = Feed::default();
        feed.put_frame(1, EncodedFrame::h264(vec![1], false, 1, 1280, 720), None);
        feed.put_frame(1, EncodedFrame::h264(vec![2], true, 2, 1280, 720), None);
        feed.put_frame(1, EncodedFrame::h264(vec![3], false, 3, 1280, 720), None);
        feed.put_frame(1, EncodedFrame::h264(vec![4], false, 4, 1280, 720), None);

        // Fresh consumer jumps to the IDR (seq 2), then reads 3 and 4 sequentially.
        let (n, f) = feed.next_frame(0, Duration::from_millis(50)).unwrap();
        assert_eq!((n, f.data[0], f.keyframe), (2, 2, true));
        let (n, f) = feed.next_frame(n, Duration::from_millis(50)).unwrap();
        assert_eq!((n, f.data[0]), (3, 3));
        let (n, f) = feed.next_frame(n, Duration::from_millis(50)).unwrap();
        assert_eq!((n, f.data[0]), (4, 4));
    }

    #[test]
    fn missing_keyframe_triggers_request_callback() {
        let feed = Feed::default();
        let reqs = Arc::new(AtomicU32::new(0));
        let r = reqs.clone();
        let cb: OnKeyFrameRequest = Arc::new(move || {
            r.fetch_add(1, Relaxed);
        });
        feed.put_frame(1, EncodedFrame::h264(vec![1], false, 1, 1280, 720), Some(cb));
        assert!(feed.next_frame(0, Duration::from_millis(20)).is_none());
        assert_eq!(reqs.load(Relaxed), 1);
    }
}
