//! Modular video decoding on the receiving computer.
//!
//! Uses native hardware decoders where available (VideoToolbox on macOS, Media Foundation on
//! Windows) and `rune-jpeg` for MJPEG streams.

use super::codec::{EncodedFrame, VideoCodec};

/// Pixel layout produced by a [`VideoDecoder`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PixelFormat {
    /// Interleaved 8-bit RGBA/RGBX (`width * height * 4` bytes in `planes[0]`).
    Rgbx,
    /// Full-range NV12 (`width * height` Y bytes in `planes[0]`, `width * height / 2` interleaved
    /// UV bytes in `planes[1]`).
    Nv12Full,
    /// Video-range NV12 (16–235 luma, 16–240 chroma).
    Nv12Video,
}

/// One decoded video frame ready for the preview surface or fallback web streaming.
#[derive(Clone, Debug)]
pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub planes: [Vec<u8>; 2],
}

/// Decodes incoming [`EncodedFrame`]s, seamlessly switching between H.264 and MJPEG.
#[derive(Default)]
pub struct VideoDecoder {
    #[cfg(target_os = "macos")]
    h264: Option<apple::H264Decoder>,
    #[cfg(windows)]
    h264: Option<win::H264Decoder>,
}

impl VideoDecoder {
    pub fn decode(&mut self, frame: &EncodedFrame) -> Option<DecodedFrame> {
        match frame.codec {
            VideoCodec::Mjpeg => decode_mjpeg(&frame.data),
            VideoCodec::H264 => self.decode_h264(frame),
        }
    }

    pub fn reset(&mut self) {
        #[cfg(any(target_os = "macos", windows))]
        {
            self.h264 = None;
        }
    }

    #[cfg(target_os = "macos")]
    fn decode_h264(&mut self, frame: &EncodedFrame) -> Option<DecodedFrame> {
        self.h264.get_or_insert_with(apple::H264Decoder::new).decode(frame)
    }

    #[cfg(windows)]
    fn decode_h264(&mut self, frame: &EncodedFrame) -> Option<DecodedFrame> {
        let dec = match &mut self.h264 {
            Some(d) => d,
            None => self.h264.insert(win::H264Decoder::new()?),
        };
        dec.decode(frame)
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    fn decode_h264(&mut self, _frame: &EncodedFrame) -> Option<DecodedFrame> {
        None
    }
}

fn decode_mjpeg(jpeg: &[u8]) -> Option<DecodedFrame> {
    let limits = rune_jpeg::DecodeLimits { max_width: 4096, max_height: 4096, ..Default::default() };
    let d = rune_jpeg::decode_rgba8(jpeg, limits).ok()?;
    Some(DecodedFrame { width: d.info.width, height: d.info.height, format: PixelFormat::Rgbx, planes: [d.pixels, Vec::new()] })
}

#[cfg(target_os = "macos")]
mod apple {
    use super::{DecodedFrame, PixelFormat};
    use crate::camera::codec::{EncodedFrame, H264Config, annex_b_to_avcc};
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_core_media::CMTime;
    use objc2_core_video::{
        CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferGetHeight, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress,
        CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress, kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    };
    use objc2_foundation::{NSDictionary, NSNumber, NSString};
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::Mutex;

    type CFTypeRef = *const c_void;
    type CFAllocatorRef = *const c_void;
    type CFDictionaryRef = *const c_void;
    type CMFormatDescriptionRef = *mut c_void;
    type CMBlockBufferRef = *mut c_void;
    type CMSampleBufferRef = *mut c_void;
    type VTDecompressionSessionRef = *mut c_void;
    type CVImageBufferRef = *mut c_void;

    type VTDecompressionOutputCallback = unsafe extern "C" fn(
        refcon: *mut c_void,
        source_refcon: *mut c_void,
        status: i32,
        info_flags: u32,
        image_buffer: CVImageBufferRef,
        pts: CMTime,
        duration: CMTime,
    );

    #[repr(C)]
    struct VTDecompressionOutputCallbackRecord {
        callback: VTDecompressionOutputCallback,
        refcon: *mut c_void,
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFAllocatorNull: CFAllocatorRef;
        fn CFRelease(cf: CFTypeRef);
    }

    #[link(name = "CoreMedia", kind = "framework")]
    unsafe extern "C" {
        fn CMVideoFormatDescriptionCreateFromH264ParameterSets(
            allocator: CFAllocatorRef,
            count: usize,
            ptrs: *const *const u8,
            sizes: *const usize,
            nal_header_len: i32,
            out: *mut CMFormatDescriptionRef,
        ) -> i32;
        fn CMBlockBufferCreateWithMemoryBlock(
            structure_allocator: CFAllocatorRef,
            memory_block: *mut c_void,
            block_length: usize,
            block_allocator: CFAllocatorRef,
            custom_source: *const c_void,
            offset: usize,
            data_length: usize,
            flags: u32,
            out: *mut CMBlockBufferRef,
        ) -> i32;
        fn CMSampleBufferCreateReady(
            allocator: CFAllocatorRef,
            data_buffer: CMBlockBufferRef,
            format_desc: CMFormatDescriptionRef,
            num_samples: isize,
            num_timing_entries: isize,
            timing_array: *const c_void,
            num_size_entries: isize,
            size_array: *const usize,
            out: *mut CMSampleBufferRef,
        ) -> i32;
    }

    #[link(name = "VideoToolbox", kind = "framework")]
    unsafe extern "C" {
        fn VTDecompressionSessionCreate(
            allocator: CFAllocatorRef,
            format_desc: CMFormatDescriptionRef,
            decoder_spec: CFDictionaryRef,
            dest_attrs: CFDictionaryRef,
            callback: *const VTDecompressionOutputCallbackRecord,
            out: *mut VTDecompressionSessionRef,
        ) -> i32;
        fn VTDecompressionSessionDecodeFrame(
            session: VTDecompressionSessionRef,
            sample_buffer: CMSampleBufferRef,
            decode_flags: u32,
            source_refcon: *mut c_void,
            info_flags_out: *mut u32,
        ) -> i32;
        fn VTDecompressionSessionInvalidate(session: VTDecompressionSessionRef);
    }

    struct DecodeSlot {
        latest: Mutex<Option<DecodedFrame>>,
    }

    pub struct H264Decoder {
        config: Option<H264Config>,
        format_desc: CMFormatDescriptionRef,
        session: VTDecompressionSessionRef,
        slot: *mut DecodeSlot,
        avcc: Vec<u8>,
    }

    // SAFETY: `H264Decoder` is only driven from one thread at a time, and `Drop` invalidates the
    // session before releasing `slot`.
    unsafe impl Send for H264Decoder {}

    impl H264Decoder {
        pub fn new() -> H264Decoder {
            H264Decoder {
                config: None,
                format_desc: ptr::null_mut(),
                session: ptr::null_mut(),
                slot: Box::into_raw(Box::new(DecodeSlot { latest: Mutex::new(None) })),
                avcc: Vec::new(),
            }
        }

        pub fn decode(&mut self, frame: &EncodedFrame) -> Option<DecodedFrame> {
            if frame.keyframe
                && let Some(cfg) = H264Config::from_annex_b(&frame.data)
                && self.config.as_ref() != Some(&cfg)
            {
                self.recreate(cfg)?;
            }
            if self.session.is_null() || self.format_desc.is_null() {
                return None;
            }
            if !annex_b_to_avcc(&frame.data, &mut self.avcc) || self.avcc.is_empty() {
                return None;
            }
            // SAFETY: `self.avcc` stays alive and unmodified until `sample` and `block` are
            // released right after synchronous `VTDecompressionSessionDecodeFrame`.
            unsafe {
                let mut block: CMBlockBufferRef = ptr::null_mut();
                let st = CMBlockBufferCreateWithMemoryBlock(
                    ptr::null(),
                    self.avcc.as_mut_ptr().cast(),
                    self.avcc.len(),
                    kCFAllocatorNull,
                    ptr::null(),
                    0,
                    self.avcc.len(),
                    0,
                    &mut block,
                );
                if st != 0 || block.is_null() {
                    return None;
                }
                let sample_size = self.avcc.len();
                let mut sample: CMSampleBufferRef = ptr::null_mut();
                let st = CMSampleBufferCreateReady(ptr::null(), block, self.format_desc, 1, 0, ptr::null(), 1, &sample_size, &mut sample);
                if st != 0 || sample.is_null() {
                    CFRelease(block.cast());
                    return None;
                }
                *(*self.slot).latest.lock().unwrap() = None;
                let st = VTDecompressionSessionDecodeFrame(self.session, sample, 0, ptr::null_mut(), ptr::null_mut());
                CFRelease(sample.cast());
                CFRelease(block.cast());
                if st != 0 {
                    return None;
                }
                (*self.slot).latest.lock().unwrap().take()
            }
        }

        fn recreate(&mut self, cfg: H264Config) -> Option<()> {
            self.teardown_session();
            let ptrs = [cfg.sps.as_ptr(), cfg.pps.as_ptr()];
            let sizes = [cfg.sps.len(), cfg.pps.len()];
            // SAFETY: `ptrs` and `sizes` have 2 valid entries; `self.slot` outlives `self.session`.
            unsafe {
                let mut desc: CMFormatDescriptionRef = ptr::null_mut();
                if CMVideoFormatDescriptionCreateFromH264ParameterSets(ptr::null(), 2, ptrs.as_ptr(), sizes.as_ptr(), 4, &mut desc) != 0 || desc.is_null() {
                    return None;
                }
                let pixel_fmt = NSNumber::new_u32(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange);
                let key: &NSString = &*ptr::from_ref(kCVPixelBufferPixelFormatTypeKey).cast();
                let dest_attrs = NSDictionary::from_slices(&[key], &[&**pixel_fmt as &AnyObject]);
                let cb = VTDecompressionOutputCallbackRecord { callback: vt_decode_callback, refcon: self.slot.cast() };
                let mut session: VTDecompressionSessionRef = ptr::null_mut();
                let st = VTDecompressionSessionCreate(ptr::null(), desc, ptr::null(), Retained::as_ptr(&dest_attrs).cast(), &cb, &mut session);
                if st != 0 || session.is_null() {
                    CFRelease(desc.cast());
                    return None;
                }
                self.format_desc = desc;
                self.session = session;
                self.config = Some(cfg);
            }
            Some(())
        }

        fn teardown_session(&mut self) {
            // SAFETY: invalidating the session stops any callbacks before releasing resources.
            unsafe {
                if !self.session.is_null() {
                    VTDecompressionSessionInvalidate(self.session);
                    CFRelease(self.session.cast());
                    self.session = ptr::null_mut();
                }
                if !self.format_desc.is_null() {
                    CFRelease(self.format_desc.cast());
                    self.format_desc = ptr::null_mut();
                }
            }
        }
    }

    impl Drop for H264Decoder {
        fn drop(&mut self) {
            self.teardown_session();
            // SAFETY: session is invalidated, so `slot` is no longer referenced.
            unsafe { drop(Box::from_raw(self.slot)) };
        }
    }

    unsafe extern "C" fn vt_decode_callback(refcon: *mut c_void, _: *mut c_void, status: i32, _: u32, image_buffer: CVImageBufferRef, _: CMTime, _: CMTime) {
        if status != 0 || image_buffer.is_null() || refcon.is_null() {
            return;
        }
        // SAFETY: `image_buffer` is a valid CVPixelBuffer for the duration of the callback, and
        // we lock it read-only before copying both NV12 planes cleanly without stride padding.
        unsafe {
            let pb = &*(image_buffer as *const objc2_core_video::CVBuffer);
            if CVPixelBufferLockBaseAddress(pb, CVPixelBufferLockFlags::ReadOnly) != 0 {
                return;
            }
            let width = CVPixelBufferGetWidth(pb);
            let height = CVPixelBufferGetHeight(pb);
            let y_ptr = CVPixelBufferGetBaseAddressOfPlane(pb, 0).cast::<u8>();
            let uv_ptr = CVPixelBufferGetBaseAddressOfPlane(pb, 1).cast::<u8>();
            let y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 0);
            let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb, 1);

            if !y_ptr.is_null() && !uv_ptr.is_null() && width > 0 && height > 0 && y_stride >= width && uv_stride >= width {
                let mut y = Vec::with_capacity(width * height);
                if y_stride == width {
                    y.extend_from_slice(std::slice::from_raw_parts(y_ptr, width * height));
                } else {
                    for row in 0..height {
                        y.extend_from_slice(std::slice::from_raw_parts(y_ptr.add(row * y_stride), width));
                    }
                }
                let uv_h = height / 2;
                let mut uv = Vec::with_capacity(width * uv_h);
                if uv_stride == width {
                    uv.extend_from_slice(std::slice::from_raw_parts(uv_ptr, width * uv_h));
                } else {
                    for row in 0..uv_h {
                        uv.extend_from_slice(std::slice::from_raw_parts(uv_ptr.add(row * uv_stride), width));
                    }
                }
                let slot = &*(refcon as *const DecodeSlot);
                *slot.latest.lock().unwrap() =
                    Some(DecodedFrame { width: width as u32, height: height as u32, format: PixelFormat::Nv12Full, planes: [y, uv] });
            }
            CVPixelBufferUnlockBaseAddress(pb, CVPixelBufferLockFlags::ReadOnly);
        }
    }
}

#[cfg(windows)]
mod win {
    use super::{DecodedFrame, PixelFormat};
    use crate::camera::codec::EncodedFrame;
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx};

    pub struct H264Decoder {
        mft: IMFTransform,
        width: u32,
        height: u32,
        stride: u32,
        out_size: u32,
    }

    // SAFETY: Driven from a single preview/decode thread at a time after MTA COM init.
    unsafe impl Send for H264Decoder {}

    impl H264Decoder {
        pub fn new() -> Option<H264Decoder> {
            unsafe {
                let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
                let _ = MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET);
                let mft: IMFTransform = CoCreateInstance(&CLSID_CMSH264DecoderMFT, None, CLSCTX_INPROC_SERVER).ok()?;
                if let Ok(attrs) = mft.GetAttributes() {
                    let _ = attrs.SetUINT32(&CODECAPI_AVLowLatencyMode, 1);
                }
                let in_type = MFCreateMediaType().ok()?;
                in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video).ok()?;
                in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264).ok()?;
                mft.SetInputType(0, &in_type, 0).ok()?;

                let mut dec = H264Decoder { mft, width: 0, height: 0, stride: 0, out_size: 0 };
                dec.pick_output_type()?;
                let _ = dec.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
                let _ = dec.mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
                Some(dec)
            }
        }

        fn pick_output_type(&mut self) -> Option<()> {
            unsafe {
                for idx in 0..32 {
                    let Ok(mt) = self.mft.GetOutputAvailableType(0, idx) else { break };
                    if mt.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                        self.mft.SetOutputType(0, &mt, 0).ok()?;
                        if let Ok(packed) = mt.GetUINT64(&MF_MT_FRAME_SIZE) {
                            self.width = (packed >> 32) as u32;
                            self.height = (packed & 0xFFFF_FFFF) as u32;
                        }
                        self.stride = mt.GetUINT32(&MF_MT_DEFAULT_STRIDE).unwrap_or(self.width);
                        let info = self.mft.GetOutputStreamInfo(0).ok()?;
                        self.out_size = info.cbSize.max(self.stride * self.height * 3 / 2);
                        return Some(());
                    }
                }
                None
            }
        }

        pub fn decode(&mut self, frame: &EncodedFrame) -> Option<DecodedFrame> {
            unsafe {
                let sample = MFCreateSample().ok()?;
                let buf = MFCreateMemoryBuffer(frame.data.len() as u32).ok()?;
                let mut ptr = std::ptr::null_mut();
                buf.Lock(&mut ptr, None, None).ok()?;
                std::ptr::copy_nonoverlapping(frame.data.as_ptr(), ptr, frame.data.len());
                buf.Unlock().ok()?;
                buf.SetCurrentLength(frame.data.len() as u32).ok()?;
                sample.AddBuffer(&buf).ok()?;
                sample.SetSampleTime((frame.pts_us * 10) as i64).ok()?;
                if frame.keyframe {
                    let _ = sample.SetUINT32(&MFSampleExtension_CleanPoint, 1);
                }
                if self.mft.ProcessInput(0, &sample, 0).is_err() {
                    return None;
                }
                self.drain()
            }
        }

        fn drain(&mut self) -> Option<DecodedFrame> {
            unsafe {
                let mut latest = None;
                for _ in 0..4 {
                    let out_sample = MFCreateSample().ok()?;
                    let out_buf = MFCreateMemoryBuffer(self.out_size.max(1920 * 1080 * 2)).ok()?;
                    out_sample.AddBuffer(&out_buf).ok()?;
                    let mut outputs = [MFT_OUTPUT_DATA_BUFFER {
                        dwStreamID: 0,
                        pSample: std::mem::ManuallyDrop::new(Some(out_sample)),
                        dwStatus: 0,
                        pEvents: std::mem::ManuallyDrop::new(None),
                    }];
                    let mut status = 0u32;
                    let res = self.mft.ProcessOutput(0, &mut outputs, &mut status);
                    let got_sample = std::mem::ManuallyDrop::take(&mut outputs[0].pSample);
                    let _ = std::mem::ManuallyDrop::take(&mut outputs[0].pEvents);
                    match res {
                        Ok(()) => {
                            if let Some(s) = got_sample
                                && let Some(f) = self.extract_nv12(&s)
                            {
                                latest = Some(f);
                            }
                        }
                        Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                            self.pick_output_type()?;
                        }
                        Err(_) => break,
                    }
                }
                latest
            }
        }

        unsafe fn extract_nv12(&self, sample: &IMFSample) -> Option<DecodedFrame> {
            let w = self.width as usize;
            let h = self.height as usize;
            let stride = (self.stride as usize).max(w);
            if w == 0 || h == 0 {
                return None;
            }
            let buf = sample.ConvertToContiguousBuffer().ok()?;
            let mut ptr = std::ptr::null_mut();
            let mut cur_len = 0u32;
            buf.Lock(&mut ptr, None, Some(&mut cur_len)).ok()?;
            let needed = stride * h + stride * (h / 2);
            let out = if (cur_len as usize) >= needed {
                let bytes = std::slice::from_raw_parts(ptr, cur_len as usize);
                let mut y = Vec::with_capacity(w * h);
                for row in 0..h {
                    y.extend_from_slice(&bytes[row * stride..row * stride + w]);
                }
                let uv_base = stride * h;
                let mut uv = Vec::with_capacity(w * (h / 2));
                for row in 0..h / 2 {
                    uv.extend_from_slice(&bytes[uv_base + row * stride..uv_base + row * stride + w]);
                }
                Some(DecodedFrame { width: self.width, height: self.height, format: PixelFormat::Nv12Video, planes: [y, uv] })
            } else {
                None
            };
            let _ = buf.Unlock();
            out
        }
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use crate::camera::apple::AppleH264Encoder;
    use objc2_core_media::CMTime;
    use objc2_core_video::{
        CVPixelBufferCreate, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
        CVPixelBufferUnlockBaseAddress, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    };
    use std::ptr::{self, NonNull};
    use std::sync::{Arc, Mutex};

    #[test]
    fn videotoolbox_h264_encode_decode_roundtrip() {
        let encoded: Arc<Mutex<Vec<EncodedFrame>>> = Arc::default();
        let sink = encoded.clone();
        let enc = AppleH264Encoder::new(
            640,
            360,
            60,
            2_000_000,
            Arc::new(move |f| {
                sink.lock().unwrap().push(f);
            }),
        )
        .expect("create VideoToolbox H.264 encoder");

        // Feed 5 synthetic NV12 frames into the hardware encoder.
        for i in 0..5i64 {
            unsafe {
                let mut pb: *mut objc2_core_video::CVBuffer = ptr::null_mut();
                let st = CVPixelBufferCreate(None, 640, 360, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange, None, NonNull::from(&mut pb));
                assert_eq!(st, 0);
                let pb_ref = &*pb;
                assert_eq!(CVPixelBufferLockBaseAddress(pb_ref, CVPixelBufferLockFlags(0)), 0);
                let y = CVPixelBufferGetBaseAddressOfPlane(pb_ref, 0).cast::<u8>();
                let y_stride = CVPixelBufferGetBytesPerRowOfPlane(pb_ref, 0);
                for r in 0..360 {
                    std::ptr::write_bytes(y.add(r * y_stride), (40 + i * 35) as u8, 640);
                }
                let uv = CVPixelBufferGetBaseAddressOfPlane(pb_ref, 1).cast::<u8>();
                let uv_stride = CVPixelBufferGetBytesPerRowOfPlane(pb_ref, 1);
                for r in 0..180 {
                    std::ptr::write_bytes(uv.add(r * uv_stride), 128, 640);
                }
                CVPixelBufferUnlockBaseAddress(pb_ref, CVPixelBufferLockFlags(0));
                assert!(enc.encode(pb.cast(), CMTime::new(i * 1000, 60_000), i == 0));
                #[link(name = "CoreFoundation", kind = "framework")]
                unsafe extern "C" {
                    fn CFRelease(cf: *const std::ffi::c_void);
                }
                CFRelease(pb.cast());
            }
        }
        enc.flush();
        drop(enc);

        let frames = encoded.lock().unwrap();
        assert_eq!(frames.len(), 5, "expected 5 encoded H.264 frames");
        assert!(frames[0].keyframe, "first frame must be an IDR keyframe");

        let mut dec = VideoDecoder::default();
        let mut decoded_count = 0;
        for f in frames.iter() {
            if let Some(d) = dec.decode(f) {
                assert_eq!((d.width, d.height, d.format), (640, 360, PixelFormat::Nv12Full));
                assert_eq!(d.planes[0].len(), 640 * 360);
                assert_eq!(d.planes[1].len(), 640 * 180);
                decoded_count += 1;
            }
        }
        assert_eq!(decoded_count, 5, "expected all 5 frames to decode via VideoToolbox");
    }
}
