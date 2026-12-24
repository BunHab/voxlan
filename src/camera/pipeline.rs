//! Codec-aware video pacing and adaptive bitrate control.
//!
//! MJPEG frames are independent, so replacing an unsent frame with a newer one is always safe.
//! H.264 frames depend on earlier frames in the same GOP: silently dropping a single P-frame
//! corrupts the picture until the next keyframe. This pacer keeps a bounded FIFO for H.264,
//! measures delivery latency from receiver acknowledgements, adapts encoder bitrate on congestion,
//! and cleanly flushes to a fresh IDR keyframe if the link truly stalls.

use super::codec::{EncodedFrame, VideoCodec, min_bitrate_bps, target_bitrate_bps};
use crate::link::transport::LinkProfile;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Side effects the sender should forward to the live hardware encoder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EncoderFeedback {
    pub request_keyframe: bool,
    pub set_bitrate_bps: Option<u32>,
}

/// Item popped by the sender's video writer thread.
pub enum NextVideo {
    Off,
    Frame { seq: u32, frame: EncodedFrame },
}

/// Manages outbound camera frames, backpressure, and adaptive bitrate for one connection.
pub struct VideoPacer {
    profile: LinkProfile,
    /// Pending MJPEG latest-frame slot.
    latest_mjpeg: Option<EncodedFrame>,
    /// Bounded FIFO for inter-frame codecs (H.264).
    queue: VecDeque<EncodedFrame>,
    /// Dropping H.264 P-frames after overflow until the next IDR keyframe arrives.
    awaiting_keyframe: bool,
    /// Next outbound frame sequence number.
    next_seq: u32,
    /// Frames sent and not yet acknowledged by the receiver.
    unseen: u32,
    /// Timestamps of in-flight frames for RTT estimation (`(seq, sent_at)`).
    inflight: VecDeque<(u32, Instant)>,
    /// Smoothed round-trip acknowledgement latency in milliseconds.
    srtt_ms: f32,
    /// True once the receiver has sent at least one `Seen` or `VideoAck`.
    peer_acks: bool,
    /// Current target fps and height (used for nominal bitrate & queue sizing).
    height: u32,
    fps: u32,
    /// Nominal bitrate for the current format + transport profile.
    nominal_bps: u32,
    /// Current adapted bitrate sent to the encoder.
    current_bps: u32,
    last_adjust: Instant,
    calm_since: Instant,
    /// Camera was turned off; send `VideoOff` once drained.
    off: bool,
    /// Connection closed.
    over: bool,
}

impl VideoPacer {
    pub fn new(profile: LinkProfile) -> VideoPacer {
        let now = Instant::now();
        let nominal = target_bitrate_bps(720, 60, profile);
        VideoPacer {
            profile,
            latest_mjpeg: None,
            queue: VecDeque::new(),
            awaiting_keyframe: false,
            next_seq: 1,
            unseen: 0,
            inflight: VecDeque::new(),
            srtt_ms: 0.0,
            peer_acks: false,
            height: 720,
            fps: 60,
            nominal_bps: nominal,
            current_bps: nominal,
            last_adjust: now,
            calm_since: now,
            off: false,
            over: false,
        }
    }

    pub fn profile(&self) -> LinkProfile {
        self.profile
    }

    pub fn current_bitrate_bps(&self) -> u32 {
        self.current_bps
    }

    /// Updates target format (height & fps) and resets nominal bitrate when settings change.
    pub fn configure(&mut self, height: u32, fps: u32) {
        if self.height == height && self.fps == fps {
            return;
        }
        self.height = height;
        self.fps = fps;
        self.nominal_bps = target_bitrate_bps(height, fps, self.profile);
        self.current_bps = self.nominal_bps;
        self.calm_since = Instant::now();
    }

    /// Enqueues a newly encoded camera frame.
    pub fn push(&mut self, frame: EncodedFrame) -> EncoderFeedback {
        let mut fb = EncoderFeedback::default();
        self.off = false;
        match frame.codec {
            VideoCodec::Mjpeg => {
                self.queue.clear();
                self.awaiting_keyframe = false;
                self.latest_mjpeg = Some(frame);
            }
            VideoCodec::H264 => {
                self.latest_mjpeg = None;
                if self.awaiting_keyframe {
                    if !frame.keyframe {
                        return fb;
                    }
                    self.awaiting_keyframe = false;
                }
                // A fresh IDR supersedes any unsent older GOP still waiting in the queue.
                if frame.keyframe {
                    self.queue.clear();
                }
                let max_q = self.max_h264_queue();
                if self.queue.len() >= max_q {
                    // Severe congestion: flush stale P-frames, drop until a fresh IDR, and reduce bitrate.
                    self.queue.clear();
                    self.awaiting_keyframe = true;
                    fb.request_keyframe = true;
                    fb.set_bitrate_bps = self.step_down_bitrate(true);
                    return fb;
                }
                self.queue.push_back(frame);
            }
        }
        fb
    }

    /// Records a receiver acknowledgement (`VideoAck` or legacy `Seen`) and updates ABR state.
    pub fn on_ack(&mut self, seq: Option<u32>) -> EncoderFeedback {
        self.peer_acks = true;
        self.unseen = self.unseen.saturating_sub(1);
        let now = Instant::now();

        if let Some(acked_seq) = seq {
            while let Some(&(front_seq, sent_at)) = self.inflight.front() {
                if front_seq <= acked_seq {
                    self.inflight.pop_front();
                    if front_seq == acked_seq {
                        let rtt_ms = now.saturating_duration_since(sent_at).as_secs_f32() * 1000.0;
                        self.srtt_ms = if self.srtt_ms == 0.0 { rtt_ms } else { self.srtt_ms * 0.8 + rtt_ms * 0.2 };
                    }
                } else {
                    break;
                }
            }
        } else if let Some((_, sent_at)) = self.inflight.pop_front() {
            let rtt_ms = now.saturating_duration_since(sent_at).as_secs_f32() * 1000.0;
            self.srtt_ms = if self.srtt_ms == 0.0 { rtt_ms } else { self.srtt_ms * 0.8 + rtt_ms * 0.2 };
        }

        let mut fb = EncoderFeedback::default();
        let limit = self.inflight_limit();
        let target_ms = self.profile.target_inflight_ms as f32;

        let congested = self.unseen >= limit || self.srtt_ms > target_ms * 2.0 || self.queue.len() >= (self.max_h264_queue() * 2 / 3).max(2);
        if congested {
            self.calm_since = now;
            fb.set_bitrate_bps = self.step_down_bitrate(false);
        } else if self.unseen <= 2 && self.queue.is_empty() && (self.srtt_ms == 0.0 || self.srtt_ms < target_ms) {
            if self.current_bps < self.nominal_bps && now.saturating_duration_since(self.calm_since) >= Duration::from_secs(4) {
                let raised = ((self.current_bps as u64 * 11) / 10).min(self.nominal_bps as u64) as u32;
                if raised > self.current_bps {
                    self.current_bps = raised;
                    self.last_adjust = now;
                    self.calm_since = now;
                    fb.set_bitrate_bps = Some(raised);
                }
            }
        } else {
            self.calm_since = now;
        }
        fb
    }

    pub fn set_off(&mut self) {
        self.latest_mjpeg = None;
        self.queue.clear();
        self.awaiting_keyframe = false;
        self.off = true;
    }

    pub fn set_over(&mut self) {
        self.over = true;
    }

    pub fn is_over(&self) -> bool {
        self.over
    }

    /// True when the writer thread can immediately pull an action.
    pub fn ready(&self) -> bool {
        if self.over || self.off {
            return true;
        }
        let has_frame = self.latest_mjpeg.is_some() || !self.queue.is_empty();
        if !has_frame {
            return false;
        }
        !self.peer_acks || self.unseen < self.inflight_limit()
    }

    /// Pulls the next action to send on the wire. Caller should check [`Self::ready`] first.
    pub fn pop(&mut self) -> Option<NextVideo> {
        if self.over {
            return None;
        }
        if std::mem::take(&mut self.off) {
            return Some(NextVideo::Off);
        }
        if self.peer_acks && self.unseen >= self.inflight_limit() {
            return None;
        }
        let frame = self.queue.pop_front().or_else(|| self.latest_mjpeg.take())?;
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1).max(1);
        self.unseen += 1;
        if self.inflight.len() >= 64 {
            self.inflight.pop_front();
        }
        self.inflight.push_back((seq, Instant::now()));
        Some(NextVideo::Frame { seq, frame })
    }

    fn inflight_limit(&self) -> u32 {
        self.profile.inflight_limit(self.fps)
    }

    fn max_h264_queue(&self) -> usize {
        (self.inflight_limit() as usize * 2).clamp(6, 24)
    }

    fn step_down_bitrate(&mut self, force: bool) -> Option<u32> {
        let now = Instant::now();
        if !force && now.saturating_duration_since(self.last_adjust) < Duration::from_millis(1500) {
            return None;
        }
        let floor = min_bitrate_bps(self.nominal_bps);
        let lowered = ((self.current_bps as u64 * 3) / 4).max(floor as u64) as u32;
        if lowered < self.current_bps {
            self.current_bps = lowered;
            self.last_adjust = now;
            self.calm_since = now;
            Some(lowered)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::transport::TransportKind;

    #[test]
    fn mjpeg_replaces_stale_frames_freely() {
        let mut p = VideoPacer::new(LinkProfile::for_kind(TransportKind::Lan));
        p.push(EncodedFrame::mjpeg(vec![1; 100]));
        p.push(EncodedFrame::mjpeg(vec![2; 100]));
        p.push(EncodedFrame::mjpeg(vec![3; 100]));
        let Some(NextVideo::Frame { frame, .. }) = p.pop() else { panic!("expected frame") };
        assert_eq!(frame.data[0], 3);
        assert!(p.pop().is_none());
    }

    #[test]
    fn h264_preserves_gop_order_and_recovers_cleanly_on_overflow() {
        let mut p = VideoPacer::new(LinkProfile::for_kind(TransportKind::Lan));
        p.configure(720, 60);
        let before_bps = p.current_bitrate_bps();

        // Push an IDR + P-frames up to overflow.
        p.push(EncodedFrame::h264(vec![1], true, 0, 1280, 720));
        let mut triggered = EncoderFeedback::default();
        for i in 2..40u8 {
            let fb = p.push(EncodedFrame::h264(vec![i], false, i as u64 * 16_666, 1280, 720));
            if fb.request_keyframe {
                triggered = fb;
                break;
            }
        }
        assert!(triggered.request_keyframe);
        assert!(triggered.set_bitrate_bps.is_some_and(|b| b < before_bps));

        // Non-keyframes are ignored until a fresh IDR arrives.
        p.push(EncodedFrame::h264(vec![90], false, 999, 1280, 720));
        assert!(p.pop().is_none());

        // Fresh IDR resumes cleanly.
        p.push(EncodedFrame::h264(vec![99], true, 1000, 1280, 720));
        let Some(NextVideo::Frame { frame, .. }) = p.pop() else { panic!("expected idr") };
        assert!(frame.keyframe);
        assert_eq!(frame.data[0], 99);
    }

    #[test]
    fn fresh_h264_keyframe_supersedes_unsent_older_gop() {
        let mut p = VideoPacer::new(LinkProfile::for_kind(TransportKind::Lan));
        p.push(EncodedFrame::h264(vec![1], true, 0, 1280, 720));
        p.push(EncodedFrame::h264(vec![2], false, 16_666, 1280, 720));
        p.push(EncodedFrame::h264(vec![3], true, 33_333, 1280, 720));
        let Some(NextVideo::Frame { frame, .. }) = p.pop() else { panic!("expected frame") };
        assert_eq!(frame.data[0], 3);
        assert!(p.pop().is_none());
    }
}
