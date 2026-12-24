//! Video codec definitions, H.264 Annex-B / AVCC bitstream helpers, and bitrate profiles.
//!
//! All H.264 frames travel in Annex-B byte-stream format (`00 00 00 01` start codes) with SPS and
//! PPS prepended to every IDR keyframe. That single canonical wire representation works cleanly
//! with Android `MediaCodec`, Apple `VideoToolbox`, Windows Media Foundation, and browser
//! WebCodecs / MSE players.

use crate::link::transport::LinkProfile;
use std::sync::Arc;

/// Wire identifier for a video codec.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum VideoCodec {
    /// Independent JPEG frames (legacy fallback and universal compatibility).
    Mjpeg = 0,
    /// Hardware-accelerated H.264 / AVC Annex-B byte stream.
    H264 = 1,
}

impl VideoCodec {
    pub const fn from_u8(v: u8) -> Option<VideoCodec> {
        match v {
            0 => Some(VideoCodec::Mjpeg),
            1 => Some(VideoCodec::H264),
            _ => None,
        }
    }

    /// True when frames depend on earlier frames in the same GOP (P-frames), so mid-GOP drops
    /// require a keyframe resync instead of silently skipping one frame.
    pub const fn is_inter_frame(self) -> bool {
        matches!(self, VideoCodec::H264)
    }

    pub const fn name(self) -> &'static str {
        match self {
            VideoCodec::Mjpeg => "MJPEG",
            VideoCodec::H264 => "H.264",
        }
    }
}

/// Bitmask of codecs supported by a peer, exchanged during capability negotiation.
pub const CODEC_MJPEG: u8 = 1 << 0;
pub const CODEC_H264: u8 = 1 << 1;

/// One encoded camera frame moving through the pipeline.
#[derive(Clone, Debug)]
pub struct EncodedFrame {
    pub codec: VideoCodec,
    /// True for MJPEG frames and H.264 IDR keyframes (which carry SPS + PPS).
    pub keyframe: bool,
    /// Monotonic presentation timestamp in microseconds.
    pub pts_us: u64,
    pub width: u16,
    pub height: u16,
    pub data: Arc<Vec<u8>>,
}

impl EncodedFrame {
    pub fn mjpeg(data: Vec<u8>) -> EncodedFrame {
        EncodedFrame { codec: VideoCodec::Mjpeg, keyframe: true, pts_us: 0, width: 0, height: 0, data: Arc::new(data) }
    }

    pub fn h264(data: Vec<u8>, keyframe: bool, pts_us: u64, width: u16, height: u16) -> EncodedFrame {
        EncodedFrame { codec: VideoCodec::H264, keyframe, pts_us, width, height, data: Arc::new(data) }
    }

    pub fn len(&self) -> usize {
        self.data.len()
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }
}

/// Recommended target H.264 bitrate (bits per second) for a given height, frame rate, and
/// transport profile.
///
/// Doubling frame rate scales sub-linearly (`(fps / 30)^0.65`) because inter-frame prediction
/// exploits higher temporal correlation between closer frames.
pub fn target_bitrate_bps(height: u32, fps: u32, profile: LinkProfile) -> u32 {
    let base_30fps: f64 = match height {
        0..=240 => 450_000.0,
        241..=360 => 900_000.0,
        361..=540 => 1_800_000.0,
        541..=720 => 3_200_000.0,
        _ => 6_000_000.0,
    };
    let rate_factor = (fps.max(15) as f64 / 30.0).powf(0.65);
    let bps = base_30fps * rate_factor * profile.bitrate_scale as f64;
    (bps as u32).clamp(250_000, 35_000_000)
}

/// Minimum bitrate floor during congestion before the pacer has to skip ahead to a fresh keyframe.
pub fn min_bitrate_bps(nominal_bps: u32) -> u32 {
    (nominal_bps / 4).max(200_000)
}

/// H.264 NAL unit types we inspect in the pipeline.
pub const NAL_SLICE: u8 = 1;
pub const NAL_IDR: u8 = 5;
pub const NAL_SEI: u8 = 6;
pub const NAL_SPS: u8 = 7;
pub const NAL_PPS: u8 = 8;
pub const NAL_AUD: u8 = 9;

/// Iterates over raw NAL unit payloads (without start codes) in an Annex-B byte stream.
pub fn iter_annex_b(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    AnnexBIter { data, pos: 0 }
}

struct AnnexBIter<'a> {
    data: &'a [u8],
    pos: usize,
}

fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let mut i = from;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                return Some((i, 3));
            }
            if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                return Some((i, 4));
            }
        }
        i += 1;
    }
    None
}

impl<'a> Iterator for AnnexBIter<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let (start, sc_len) = find_start_code(self.data, self.pos)?;
            let nal_start = start + sc_len;
            let nal_end = match find_start_code(self.data, nal_start) {
                Some((next_start, _)) => {
                    self.pos = next_start;
                    next_start
                }
                None => {
                    self.pos = self.data.len();
                    self.data.len()
                }
            };
            if nal_start < nal_end {
                return Some(&self.data[nal_start..nal_end]);
            }
        }
    }
}

/// NAL unit type (`nal[0] & 0x1F`).
#[inline]
pub fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map_or(0, |b| b & 0x1F)
}

/// Extracted H.264 parameter sets (raw NAL bytes without start codes).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct H264Config {
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
}

impl H264Config {
    /// Extracts the first SPS and PPS from an Annex-B byte stream.
    pub fn from_annex_b(data: &[u8]) -> Option<H264Config> {
        let mut sps = None;
        let mut pps = None;
        for nal in iter_annex_b(data) {
            match nal_type(nal) {
                NAL_SPS if sps.is_none() => sps = Some(nal.to_vec()),
                NAL_PPS if pps.is_none() => pps = Some(nal.to_vec()),
                _ => {}
            }
        }
        Some(H264Config { sps: sps?, pps: pps? })
    }

    /// RFC 6381 codec string (e.g. `avc1.4d401f`) for WebCodecs and MSE.
    pub fn codec_string(&self) -> String {
        if self.sps.len() >= 4 { format!("avc1.{:02x}{:02x}{:02x}", self.sps[1], self.sps[2], self.sps[3]) } else { "avc1.42e01f".into() }
    }

    /// Builds an ISO/IEC 14496-15 `AVCDecoderConfigurationRecord` (`avcC` payload) used by fMP4
    /// and WebCodecs `description`.
    pub fn avcc_record(&self) -> Vec<u8> {
        let profile = self.sps.get(1).copied().unwrap_or(0x42);
        let compat = self.sps.get(2).copied().unwrap_or(0xE0);
        let level = self.sps.get(3).copied().unwrap_or(0x1F);
        let mut out = Vec::with_capacity(11 + self.sps.len() + self.pps.len());
        out.push(1); // configurationVersion
        out.push(profile);
        out.push(compat);
        out.push(level);
        out.push(0xFF); // 4-byte NALU length size minus 1 (3)
        out.push(0xE1); // numOfSequenceParameterSets = 1
        out.extend_from_slice(&(self.sps.len() as u16).to_be_bytes());
        out.extend_from_slice(&self.sps);
        out.push(1); // numOfPictureParameterSets = 1
        out.extend_from_slice(&(self.pps.len() as u16).to_be_bytes());
        out.extend_from_slice(&self.pps);
        out
    }

    /// Writes `00 00 00 01 <SPS> 00 00 00 01 <PPS>` into `out`.
    pub fn write_annex_b(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&self.sps);
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&self.pps);
    }
}

/// Converts an Annex-B access unit to 4-byte big-endian length-prefixed AVCC format, omitting
/// parameter-set and AUD NAL units (which decoders receive out-of-band in `avcC` / format desc).
pub fn annex_b_to_avcc(data: &[u8], out: &mut Vec<u8>) -> bool {
    out.clear();
    let mut has_vdr = false;
    for nal in iter_annex_b(data) {
        let kind = nal_type(nal);
        if matches!(kind, NAL_SPS | NAL_PPS | NAL_AUD) {
            continue;
        }
        if kind == NAL_IDR || kind == NAL_SLICE {
            has_vdr = true;
        }
        out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        out.extend_from_slice(nal);
    }
    has_vdr
}

/// Converts a length-prefixed AVCC buffer (as emitted by VideoToolbox) into Annex-B (`00 00 00 01`),
/// optionally prepending SPS and PPS when `config` is provided.
pub fn avcc_to_annex_b(avcc: &[u8], nal_length_size: usize, config: Option<&H264Config>, out: &mut Vec<u8>) {
    out.clear();
    if let Some(cfg) = config {
        cfg.write_annex_b(out);
    }
    let mut pos = 0;
    while pos + nal_length_size <= avcc.len() {
        let mut len = 0usize;
        for &b in &avcc[pos..pos + nal_length_size] {
            len = (len << 8) | b as usize;
        }
        pos += nal_length_size;
        if len == 0 || pos + len > avcc.len() {
            break;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&avcc[pos..pos + len]);
        pos += len;
    }
}

/// True if the Annex-B access unit contains an IDR slice.
pub fn is_annex_b_keyframe(data: &[u8]) -> bool {
    iter_annex_b(data).any(|nal| nal_type(nal) == NAL_IDR)
}

/// Minimal fragmented MP4 (fMP4) muxer for MSE fallback in browsers without WebCodecs.
pub mod fmp4 {
    use super::{H264Config, annex_b_to_avcc};

    /// Timescale in ticks per second (90 kHz standard MPEG video clock).
    pub const TIMESCALE: u32 = 90_000;

    fn write_box(out: &mut Vec<u8>, kind: &[u8; 4], body: impl FnOnce(&mut Vec<u8>)) {
        let start = out.len();
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(kind);
        body(out);
        let len = (out.len() - start) as u32;
        out[start..start + 4].copy_from_slice(&len.to_be_bytes());
    }

    fn full_box(out: &mut Vec<u8>, kind: &[u8; 4], version: u8, flags: u32, body: impl FnOnce(&mut Vec<u8>)) {
        write_box(out, kind, |b| {
            b.push(version);
            b.extend_from_slice(&flags.to_be_bytes()[1..4]);
            body(b);
        });
    }

    /// Builds the `ftyp` + `moov` initialization segment for a video stream.
    pub fn init_segment(cfg: &H264Config, width: u16, height: u16) -> Vec<u8> {
        let w = width.max(16);
        let h = height.max(16);
        let avcc = cfg.avcc_record();
        let mut out = Vec::with_capacity(512 + avcc.len());

        write_box(&mut out, b"ftyp", |b| {
            b.extend_from_slice(b"iso5");
            b.extend_from_slice(&512u32.to_be_bytes());
            b.extend_from_slice(b"iso5iso6mp41avc1");
        });

        write_box(&mut out, b"moov", |b| {
            full_box(b, b"mvhd", 0, 0, |b| {
                b.extend_from_slice(&0u32.to_be_bytes()); // creation
                b.extend_from_slice(&0u32.to_be_bytes()); // modification
                b.extend_from_slice(&TIMESCALE.to_be_bytes());
                b.extend_from_slice(&0u32.to_be_bytes()); // duration (live)
                b.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // rate 1.0
                b.extend_from_slice(&0x0100u16.to_be_bytes()); // volume 1.0
                b.extend_from_slice(&[0; 10]); // reserved
                // identity matrix
                for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
                    b.extend_from_slice(&v.to_be_bytes());
                }
                b.extend_from_slice(&[0; 24]); // pre_defined
                b.extend_from_slice(&2u32.to_be_bytes()); // next_track_ID
            });

            write_box(b, b"trak", |b| {
                full_box(b, b"tkhd", 0, 0x03, |b| {
                    b.extend_from_slice(&0u32.to_be_bytes());
                    b.extend_from_slice(&0u32.to_be_bytes());
                    b.extend_from_slice(&1u32.to_be_bytes()); // track_ID
                    b.extend_from_slice(&0u32.to_be_bytes());
                    b.extend_from_slice(&0u32.to_be_bytes()); // duration
                    b.extend_from_slice(&[0; 8]);
                    b.extend_from_slice(&0u16.to_be_bytes()); // layer
                    b.extend_from_slice(&0u16.to_be_bytes()); // alt group
                    b.extend_from_slice(&0u16.to_be_bytes()); // volume
                    b.extend_from_slice(&0u16.to_be_bytes());
                    for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
                        b.extend_from_slice(&v.to_be_bytes());
                    }
                    b.extend_from_slice(&((w as u32) << 16).to_be_bytes());
                    b.extend_from_slice(&((h as u32) << 16).to_be_bytes());
                });

                write_box(b, b"mdia", |b| {
                    full_box(b, b"mdhd", 0, 0, |b| {
                        b.extend_from_slice(&0u32.to_be_bytes());
                        b.extend_from_slice(&0u32.to_be_bytes());
                        b.extend_from_slice(&TIMESCALE.to_be_bytes());
                        b.extend_from_slice(&0u32.to_be_bytes());
                        b.extend_from_slice(&0x55C4u16.to_be_bytes()); // und
                        b.extend_from_slice(&0u16.to_be_bytes());
                    });

                    full_box(b, b"hdlr", 0, 0, |b| {
                        b.extend_from_slice(&0u32.to_be_bytes());
                        b.extend_from_slice(b"vide");
                        b.extend_from_slice(&[0; 12]);
                        b.extend_from_slice(b"voxlan\0");
                    });

                    write_box(b, b"minf", |b| {
                        full_box(b, b"vmhd", 0, 1, |b| b.extend_from_slice(&[0; 8]));
                        write_box(b, b"dinf", |b| {
                            full_box(b, b"dref", 0, 0, |b| {
                                b.extend_from_slice(&1u32.to_be_bytes());
                                full_box(b, b"url ", 0, 1, |_| {});
                            });
                        });
                        write_box(b, b"stbl", |b| {
                            full_box(b, b"stsd", 0, 0, |b| {
                                b.extend_from_slice(&1u32.to_be_bytes());
                                write_box(b, b"avc1", |b| {
                                    b.extend_from_slice(&[0; 6]);
                                    b.extend_from_slice(&1u16.to_be_bytes()); // data_reference_index
                                    b.extend_from_slice(&[0; 16]);
                                    b.extend_from_slice(&w.to_be_bytes());
                                    b.extend_from_slice(&h.to_be_bytes());
                                    b.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // horiz 72 dpi
                                    b.extend_from_slice(&0x0048_0000u32.to_be_bytes()); // vert 72 dpi
                                    b.extend_from_slice(&0u32.to_be_bytes());
                                    b.extend_from_slice(&1u16.to_be_bytes()); // frame_count
                                    b.extend_from_slice(&[0; 32]); // compressorname
                                    b.extend_from_slice(&0x0018u16.to_be_bytes()); // depth
                                    b.extend_from_slice(&0xFFFFu16.to_be_bytes()); // pre_defined = -1
                                    write_box(b, b"avcC", |b| b.extend_from_slice(&avcc));
                                });
                            });
                            full_box(b, b"stts", 0, 0, |b| b.extend_from_slice(&0u32.to_be_bytes()));
                            full_box(b, b"stsc", 0, 0, |b| b.extend_from_slice(&0u32.to_be_bytes()));
                            full_box(b, b"stsz", 0, 0, |b| b.extend_from_slice(&[0; 8]));
                            full_box(b, b"stco", 0, 0, |b| b.extend_from_slice(&0u32.to_be_bytes()));
                        });
                    });
                });
            });

            write_box(b, b"mvex", |b| {
                full_box(b, b"trex", 0, 0, |b| {
                    b.extend_from_slice(&1u32.to_be_bytes()); // track_ID
                    b.extend_from_slice(&1u32.to_be_bytes()); // default_sample_description_index
                    b.extend_from_slice(&1500u32.to_be_bytes()); // default_sample_duration (~60fps)
                    b.extend_from_slice(&0u32.to_be_bytes());
                    b.extend_from_slice(&0u32.to_be_bytes());
                });
            });
        });

        out
    }

    /// Builds one single-frame `moof` + `mdat` media segment from an Annex-B access unit.
    pub fn media_segment(seq: u32, decode_time: u64, duration: u32, keyframe: bool, annex_b: &[u8], avcc_scratch: &mut Vec<u8>, out: &mut Vec<u8>) -> bool {
        if !annex_b_to_avcc(annex_b, avcc_scratch) || avcc_scratch.is_empty() {
            return false;
        }
        out.clear();
        let sample_flags: u32 = if keyframe { 0x0200_0000 } else { 0x0101_0000 };
        let mut data_offset_pos = 0usize;

        write_box(out, b"moof", |b| {
            full_box(b, b"mfhd", 0, 0, |b| b.extend_from_slice(&seq.to_be_bytes()));
            write_box(b, b"traf", |b| {
                // default-base-is-moof (0x020000)
                full_box(b, b"tfhd", 0, 0x02_0000, |b| b.extend_from_slice(&1u32.to_be_bytes()));
                full_box(b, b"tfdt", 1, 0, |b| b.extend_from_slice(&decode_time.to_be_bytes()));
                // data-offset-present (0x001) | sample-duration (0x100) | sample-size (0x200) | sample-flags (0x400)
                full_box(b, b"trun", 0, 0x00_0701, |b| {
                    b.extend_from_slice(&1u32.to_be_bytes()); // sample_count
                    data_offset_pos = b.len();
                    b.extend_from_slice(&0u32.to_be_bytes()); // patched below
                    b.extend_from_slice(&duration.max(1).to_be_bytes());
                    b.extend_from_slice(&(avcc_scratch.len() as u32).to_be_bytes());
                    b.extend_from_slice(&sample_flags.to_be_bytes());
                });
            });
        });

        let moof_len = out.len();
        let data_offset = (moof_len + 8) as u32;
        out[data_offset_pos..data_offset_pos + 4].copy_from_slice(&data_offset.to_be_bytes());

        write_box(out, b"mdat", |b| b.extend_from_slice(avcc_scratch));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::link::transport::TransportKind;

    #[test]
    fn annex_b_and_avcc_roundtrip() {
        let sps = vec![0x67, 0x4d, 0x40, 0x1f, 0x9a, 0x64];
        let pps = vec![0x68, 0xee, 0x3c, 0x80];
        let idr = vec![0x65, 0x88, 0x84, 0x21, 0xff];

        let mut annex = vec![];
        annex.extend_from_slice(&[0, 0, 0, 1]);
        annex.extend_from_slice(&sps);
        annex.extend_from_slice(&[0, 0, 1]);
        annex.extend_from_slice(&pps);
        annex.extend_from_slice(&[0, 0, 0, 1]);
        annex.extend_from_slice(&idr);

        assert!(is_annex_b_keyframe(&annex));
        let cfg = H264Config::from_annex_b(&annex).expect("sps+pps");
        assert_eq!(cfg.sps, sps);
        assert_eq!(cfg.pps, pps);
        assert_eq!(cfg.codec_string(), "avc1.4d401f");

        let mut avcc = vec![];
        assert!(annex_b_to_avcc(&annex, &mut avcc));
        assert_eq!(avcc.len(), 4 + idr.len());

        let mut back = vec![];
        avcc_to_annex_b(&avcc, 4, Some(&cfg), &mut back);
        let nals: Vec<&[u8]> = iter_annex_b(&back).collect();
        assert_eq!(nals, vec![sps.as_slice(), pps.as_slice(), idr.as_slice()]);
    }

    #[test]
    fn fmp4_segments_have_valid_box_lengths() {
        let cfg = H264Config { sps: vec![0x67, 0x42, 0xe0, 0x1f], pps: vec![0x68, 0xce, 0x3c, 0x80] };
        let init = fmp4::init_segment(&cfg, 1280, 720);
        assert_eq!(&init[4..8], b"ftyp");
        let ftyp_len = u32::from_be_bytes(init[0..4].try_into().unwrap()) as usize;
        assert_eq!(&init[ftyp_len + 4..ftyp_len + 8], b"moov");
        let moov_len = u32::from_be_bytes(init[ftyp_len..ftyp_len + 4].try_into().unwrap()) as usize;
        assert_eq!(ftyp_len + moov_len, init.len());

        let annex = [0, 0, 0, 1, 0x65, 1, 2, 3, 4];
        let mut scratch = vec![];
        let mut seg = vec![];
        assert!(fmp4::media_segment(1, 0, 1500, true, &annex, &mut scratch, &mut seg));
        assert_eq!(&seg[4..8], b"moof");
        let moof_len = u32::from_be_bytes(seg[0..4].try_into().unwrap()) as usize;
        assert_eq!(&seg[moof_len + 4..moof_len + 8], b"mdat");
    }

    #[test]
    fn wired_profile_gets_higher_bitrate_than_lan() {
        let lan = target_bitrate_bps(1080, 60, LinkProfile::for_kind(TransportKind::Lan));
        let wired = target_bitrate_bps(1080, 60, LinkProfile::for_kind(TransportKind::Wired));
        assert!(wired > lan);
        assert!(lan > target_bitrate_bps(720, 30, LinkProfile::for_kind(TransportKind::Lan)));
    }
}
