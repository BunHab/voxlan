//! Apple camera capture (AVFoundation) with hardware H.264 encoding (VideoToolbox) and a fast
//! Core Image JPEG fallback. Used on both macOS and iOS.

use super::codec::{EncodedFrame, H264Config, VideoCodec, avcc_to_annex_b};
use super::{CameraBackend, CameraControl, Format, OnFrame, RATE_NOW};
use crate::audio::capture::OnError;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_av_foundation::*;
use objc2_core_foundation::{CFRetained, CGAffineTransform};
use objc2_core_graphics::CGColorSpace;
use objc2_core_image::{CIContext, CIImage};
use objc2_core_media::{CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetDimensions};
use objc2_core_video::{
    CVPixelBufferGetHeight, CVPixelBufferGetWidth, kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_foundation::{NSArray, NSDictionary, NSNull, NSNumber, NSString};
use std::ffi::c_void;
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex, mpsc};

const H264_CODEC_TYPE: u32 = u32::from_be_bytes(*b"avc1");
const CMTIME_INVALID: CMTime = CMTime { value: 0, timescale: 0, flags: objc2_core_media::CMTimeFlags(0), epoch: 0 };

type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFArrayRef = *const c_void;
type CFAllocatorRef = *const c_void;
type VTCompressionSessionRef = *mut c_void;
type CMSampleBufferRef = *const c_void;
type CMBlockBufferRef = *const c_void;
type CMFormatDescriptionRef = *const c_void;
type CVImageBufferRef = *const c_void;

type VTCompressionOutputCallback =
    unsafe extern "C" fn(output_refcon: *mut c_void, source_refcon: *mut c_void, status: i32, info_flags: u32, sample_buffer: CMSampleBufferRef);

#[link(name = "ImageIO", kind = "framework")]
unsafe extern "C" {
    static kCGImageDestinationLossyCompressionQuality: &'static NSString;
}

#[link(name = "CoreImage", kind = "framework")]
unsafe extern "C" {
    static kCIContextUseSoftwareRenderer: &'static NSString;
    static kCIContextCacheIntermediates: &'static NSString;
    static kCIContextWorkingColorSpace: &'static NSString;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: CFTypeRef;
    static kCFBooleanFalse: CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFArrayGetCount(array: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFArrayRef, idx: isize) -> CFTypeRef;
    fn CFDictionaryContainsKey(dict: CFDictionaryRef, key: CFTypeRef) -> u8;
    fn CFDictionaryGetValue(dict: CFDictionaryRef, key: CFTypeRef) -> CFTypeRef;
    fn CFBooleanGetValue(b: CFTypeRef) -> u8;
}

#[link(name = "CoreMedia", kind = "framework")]
unsafe extern "C" {
    static kCMSampleAttachmentKey_NotSync: CFStringRef;
    fn CMSampleBufferGetDataBuffer(sbuf: CMSampleBufferRef) -> CMBlockBufferRef;
    fn CMSampleBufferGetFormatDescription(sbuf: CMSampleBufferRef) -> CMFormatDescriptionRef;
    fn CMSampleBufferGetSampleAttachmentsArray(sbuf: CMSampleBufferRef, create_if_necessary: u8) -> CFArrayRef;
    fn CMSampleBufferGetPresentationTimeStamp(sbuf: CMSampleBufferRef) -> CMTime;
    fn CMBlockBufferGetDataLength(buf: CMBlockBufferRef) -> usize;
    fn CMBlockBufferCopyDataBytes(buf: CMBlockBufferRef, offset: usize, len: usize, dest: *mut c_void) -> i32;
    fn CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
        video_desc: CMFormatDescriptionRef,
        index: usize,
        ptr_out: *mut *const u8,
        size_out: *mut usize,
        count_out: *mut usize,
        nal_header_len_out: *mut i32,
    ) -> i32;
}

#[link(name = "VideoToolbox", kind = "framework")]
unsafe extern "C" {
    static kVTCompressionPropertyKey_RealTime: CFStringRef;
    static kVTCompressionPropertyKey_AllowFrameReordering: CFStringRef;
    static kVTCompressionPropertyKey_ProfileLevel: CFStringRef;
    static kVTProfileLevel_H264_Main_AutoLevel: CFStringRef;
    static kVTCompressionPropertyKey_ExpectedFrameRate: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameInterval: CFStringRef;
    static kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration: CFStringRef;
    static kVTCompressionPropertyKey_AverageBitRate: CFStringRef;
    static kVTCompressionPropertyKey_DataRateLimits: CFStringRef;
    static kVTCompressionPropertyKey_MaxFrameDelayCount: CFStringRef;
    static kVTEncodeFrameOptionKey_ForceKeyFrame: CFStringRef;

    fn VTCompressionSessionCreate(
        allocator: CFAllocatorRef,
        width: i32,
        height: i32,
        codec_type: u32,
        encoder_spec: CFDictionaryRef,
        source_attrs: CFDictionaryRef,
        compressed_allocator: CFAllocatorRef,
        output_callback: VTCompressionOutputCallback,
        output_refcon: *mut c_void,
        session_out: *mut VTCompressionSessionRef,
    ) -> i32;
    fn VTSessionSetProperty(session: VTCompressionSessionRef, key: CFStringRef, value: CFTypeRef) -> i32;
    fn VTCompressionSessionPrepareToEncodeFrames(session: VTCompressionSessionRef) -> i32;
    fn VTCompressionSessionEncodeFrame(
        session: VTCompressionSessionRef,
        image_buffer: CVImageBufferRef,
        pts: CMTime,
        duration: CMTime,
        frame_properties: CFDictionaryRef,
        source_refcon: *mut c_void,
        info_flags_out: *mut u32,
    ) -> i32;
    fn VTCompressionSessionCompleteFrames(session: VTCompressionSessionRef, until_pts: CMTime) -> i32;
    fn VTCompressionSessionInvalidate(session: VTCompressionSessionRef);
}

/// Shared controls modified from network threads and consumed on the camera capture queue.
struct Controls {
    force_keyframe: AtomicBool,
    pending_bitrate: AtomicU32,
}

impl Controls {
    fn new() -> Arc<Controls> {
        Arc::new(Controls { force_keyframe: AtomicBool::new(false), pending_bitrate: AtomicU32::new(0) })
    }
}

struct CallbackCtx {
    push: OnFrame,
    width: u16,
    height: u16,
    avcc_buf: Mutex<Vec<u8>>,
}

/// Hardware H.264 encoder backed by Apple's `VTCompressionSession`.
pub(crate) struct AppleH264Encoder {
    session: VTCompressionSessionRef,
    cb_ctx: *mut CallbackCtx,
    width: i32,
    height: i32,
    fps: u32,
    force_dict: Retained<NSDictionary<NSString, AnyObject>>,
}

// SAFETY: `VTCompressionSessionRef` is used strictly from one serial capture queue (or test
// thread) at a time, and `Drop` invalidates the session before freeing `cb_ctx`.
unsafe impl Send for AppleH264Encoder {}

impl AppleH264Encoder {
    pub(crate) fn new(width: i32, height: i32, fps: u32, bitrate_bps: u32, push: OnFrame) -> Result<AppleH264Encoder, i32> {
        let width = (width & !1).max(16);
        let height = (height & !1).max(16);
        let cb_ctx = Box::into_raw(Box::new(CallbackCtx { push, width: width as u16, height: height as u16, avcc_buf: Mutex::new(Vec::new()) }));
        let mut session: VTCompressionSessionRef = ptr::null_mut();
        // SAFETY: all pointers are valid and `cb_ctx` outlives the session via `Drop`.
        let status = unsafe {
            VTCompressionSessionCreate(
                ptr::null(),
                width,
                height,
                H264_CODEC_TYPE,
                ptr::null(),
                ptr::null(),
                ptr::null(),
                vt_encode_callback,
                cb_ctx.cast(),
                &mut session,
            )
        };
        if status != 0 || session.is_null() {
            // SAFETY: session was not created, so `cb_ctx` was never retained by VideoToolbox.
            unsafe { drop(Box::from_raw(cb_ctx)) };
            return Err(status);
        }
        let force_dict = unsafe {
            let key: &NSString = &*kVTEncodeFrameOptionKey_ForceKeyFrame.cast();
            let val: &AnyObject = &*kCFBooleanTrue.cast();
            NSDictionary::from_slices(&[key], &[val])
        };
        let enc = AppleH264Encoder { session, cb_ctx, width, height, fps, force_dict };
        enc.configure(bitrate_bps);
        // SAFETY: `session` is valid and configured.
        unsafe {
            let _ = VTCompressionSessionPrepareToEncodeFrames(enc.session);
        }
        Ok(enc)
    }

    fn configure(&self, bitrate_bps: u32) {
        // SAFETY: all property keys and NSNumber/CFBoolean values match Apple's VTCompressionProperties.
        unsafe {
            let set_num = |key: CFStringRef, val: Retained<NSNumber>| {
                let ptr: *const NSNumber = Retained::as_ptr(&val);
                let _ = VTSessionSetProperty(self.session, key, ptr.cast());
            };
            let _ = VTSessionSetProperty(self.session, kVTCompressionPropertyKey_RealTime, kCFBooleanTrue);
            let _ = VTSessionSetProperty(self.session, kVTCompressionPropertyKey_AllowFrameReordering, kCFBooleanFalse);
            let _ = VTSessionSetProperty(self.session, kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_Main_AutoLevel);
            set_num(kVTCompressionPropertyKey_ExpectedFrameRate, NSNumber::new_u32(self.fps));
            set_num(kVTCompressionPropertyKey_MaxKeyFrameInterval, NSNumber::new_u32(self.fps.saturating_mul(2).max(30)));
            set_num(kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration, NSNumber::new_f64(2.0));
            set_num(kVTCompressionPropertyKey_MaxFrameDelayCount, NSNumber::new_i32(1));
        }
        self.set_bitrate(bitrate_bps);
    }

    pub(crate) fn set_bitrate(&self, bitrate_bps: u32) {
        let bps = bitrate_bps.clamp(200_000, 40_000_000);
        // SAFETY: valid VideoToolbox session and CoreFoundation number/array types.
        unsafe {
            let avg = NSNumber::new_u32(bps);
            let _ = VTSessionSetProperty(self.session, kVTCompressionPropertyKey_AverageBitRate, Retained::as_ptr(&avg).cast());
            // Hard peak cap at 1.4x average over 1 second to stop IDR spikes from saturating Wi-Fi.
            let max_bytes = NSNumber::new_u32(((bps as u64 * 14 / 10) / 8).max(32_000) as u32);
            let window = NSNumber::new_f64(1.0);
            let limits = NSArray::from_slice(&[&*max_bytes as &AnyObject, &*window as &AnyObject]);
            let _ = VTSessionSetProperty(self.session, kVTCompressionPropertyKey_DataRateLimits, Retained::as_ptr(&limits).cast());
        }
    }

    pub(crate) fn encode(&self, image_buffer: CVImageBufferRef, pts: CMTime, force_keyframe: bool) -> bool {
        let props: CFDictionaryRef = if force_keyframe { Retained::as_ptr(&self.force_dict).cast() } else { ptr::null() };
        // SAFETY: `image_buffer` is valid for this call; VideoToolbox retains it if needed asynchronously.
        let status = unsafe { VTCompressionSessionEncodeFrame(self.session, image_buffer, pts, CMTIME_INVALID, props, ptr::null_mut(), ptr::null_mut()) };
        status == 0
    }

    #[cfg(test)]
    pub(crate) fn flush(&self) {
        // SAFETY: valid session.
        unsafe {
            let _ = VTCompressionSessionCompleteFrames(self.session, CMTIME_INVALID);
        }
    }
}

impl Drop for AppleH264Encoder {
    fn drop(&mut self) {
        // SAFETY: `VTCompressionSessionInvalidate` synchronously waits for any in-flight output
        // callbacks before returning, so freeing `cb_ctx` afterwards is sound.
        unsafe {
            let _ = VTCompressionSessionCompleteFrames(self.session, CMTIME_INVALID);
            VTCompressionSessionInvalidate(self.session);
            CFRelease(self.session.cast());
            drop(Box::from_raw(self.cb_ctx));
        }
    }
}

unsafe extern "C" fn vt_encode_callback(refcon: *mut c_void, _: *mut c_void, status: i32, _info_flags: u32, sample_buffer: CMSampleBufferRef) {
    if status != 0 || sample_buffer.is_null() || refcon.is_null() {
        return;
    }
    // SAFETY: `refcon` points to a live `CallbackCtx` until `VTCompressionSessionInvalidate` returns.
    unsafe {
        let ctx = &*(refcon as *const CallbackCtx);
        let data_buf = CMSampleBufferGetDataBuffer(sample_buffer);
        if data_buf.is_null() {
            return;
        }
        let len = CMBlockBufferGetDataLength(data_buf);
        if len == 0 {
            return;
        }

        // Keyframe check: absence of kCMSampleAttachmentKey_NotSync (or value == false) means sync/IDR.
        let mut keyframe = true;
        let attachments = CMSampleBufferGetSampleAttachmentsArray(sample_buffer, 0);
        if !attachments.is_null() && CFArrayGetCount(attachments) > 0 {
            let dict = CFArrayGetValueAtIndex(attachments, 0);
            if !dict.is_null() && CFDictionaryContainsKey(dict, kCMSampleAttachmentKey_NotSync) != 0 {
                let not_sync = CFDictionaryGetValue(dict, kCMSampleAttachmentKey_NotSync);
                if !not_sync.is_null() && CFBooleanGetValue(not_sync) != 0 {
                    keyframe = false;
                }
            }
        }

        let mut nal_len_size = 4usize;
        let mut config = None;
        if keyframe {
            let fmt = CMSampleBufferGetFormatDescription(sample_buffer);
            if !fmt.is_null() {
                let (mut sps_ptr, mut sps_len) = (ptr::null(), 0usize);
                let (mut pps_ptr, mut pps_len) = (ptr::null(), 0usize);
                let mut hdr_len = 4i32;
                let ok_sps = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, 0, &mut sps_ptr, &mut sps_len, ptr::null_mut(), &mut hdr_len) == 0;
                let ok_pps = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(fmt, 1, &mut pps_ptr, &mut pps_len, ptr::null_mut(), ptr::null_mut()) == 0;
                if hdr_len == 1 || hdr_len == 2 || hdr_len == 4 {
                    nal_len_size = hdr_len as usize;
                }
                if ok_sps && ok_pps && !sps_ptr.is_null() && !pps_ptr.is_null() && sps_len > 0 && pps_len > 0 {
                    let sps = std::slice::from_raw_parts(sps_ptr, sps_len).to_vec();
                    let pps = std::slice::from_raw_parts(pps_ptr, pps_len).to_vec();
                    config = Some(H264Config { sps, pps });
                }
            }
        }

        let mut avcc = ctx.avcc_buf.lock().unwrap();
        avcc.resize(len, 0);
        if CMBlockBufferCopyDataBytes(data_buf, 0, len, avcc.as_mut_ptr().cast()) != 0 {
            return;
        }
        let mut annex_b = Vec::with_capacity(len + 64);
        avcc_to_annex_b(&avcc, nal_len_size, config.as_ref(), &mut annex_b);
        drop(avcc);
        if annex_b.is_empty() {
            return;
        }

        let pts = CMSampleBufferGetPresentationTimeStamp(sample_buffer);
        let pts_us = if pts.timescale > 0 && pts.value >= 0 { (pts.value as i128 * 1_000_000 / pts.timescale as i128) as u64 } else { 0 };
        (ctx.push)(EncodedFrame::h264(annex_b, keyframe, pts_us, ctx.width, ctx.height));
    }
}

struct MjpegState {
    context: Retained<CIContext>,
    space: CFRetained<CGColorSpace>,
    options: Retained<NSDictionary<NSString, AnyObject>>,
}

struct H264State {
    encoder: Option<AppleH264Encoder>,
    bitrate_bps: u32,
}

enum EncoderKind {
    H264(Mutex<H264State>),
    Mjpeg(MjpegState),
}

struct Ivars {
    push: OnFrame,
    want: Format,
    controls: Arc<Controls>,
    encoder: EncoderKind,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements and this type doesn't implement Drop.
    #[unsafe(super(NSObject))]
    #[name = "VoxlanFrames"]
    #[ivars = Ivars]
    struct Frames;

    unsafe impl NSObjectProtocol for Frames {}

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for Frames {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn frame(&self, _: &AVCaptureOutput, sample: &CMSampleBuffer, connection: &AVCaptureConnection) {
            autoreleasepool(|_| {
                follow_rotation(connection);
                // AVFoundation drops frames that arrive while we're still in here.
                self.handle_sample(sample);
            });
        }
    }
);

impl Frames {
    fn handle_sample(&self, sample: &CMSampleBuffer) {
        let v = self.ivars();
        // SAFETY: `sample` is valid for the duration of the delegate callback.
        unsafe {
            let Some(buffer) = sample.image_buffer() else { return };
            let src_w = CVPixelBufferGetWidth(&buffer) as i32;
            let src_h = CVPixelBufferGetHeight(&buffer) as i32;
            if src_w <= 0 || src_h <= 0 {
                return;
            }
            let (out_w, out_h) = target_dimensions(src_w, src_h, v.want.height as i32);

            match &v.encoder {
                EncoderKind::H264(state) => {
                    let mut state = state.lock().unwrap();
                    let pending_bps = v.controls.pending_bitrate.swap(0, Relaxed);
                    if pending_bps > 0 {
                        state.bitrate_bps = pending_bps;
                        if let Some(enc) = &state.encoder {
                            enc.set_bitrate(pending_bps);
                        }
                    }
                    let need_recreate = state.encoder.as_ref().is_none_or(|e| e.width != out_w || e.height != out_h);
                    if need_recreate {
                        state.encoder = None;
                        if let Ok(enc) = AppleH264Encoder::new(out_w, out_h, v.want.rate, state.bitrate_bps, v.push.clone()) {
                            state.encoder = Some(enc);
                        }
                    }
                    if let Some(enc) = &state.encoder {
                        let force_kf = v.controls.force_keyframe.swap(false, Relaxed);
                        let pts = CMSampleBufferGetPresentationTimeStamp(ptr::from_ref(sample).cast());
                        let raw_buf: CVImageBufferRef = NonNull::from(&*buffer).as_ptr().cast();
                        enc.encode(raw_buf, pts, force_kf);
                    }
                }
                EncoderKind::Mjpeg(mjpeg) => {
                    let mut image = CIImage::imageWithCVImageBuffer(&buffer);
                    let scale = out_h as f64 / src_h as f64;
                    if scale < 0.99 {
                        image = image.imageByApplyingTransform(CGAffineTransform { a: scale, b: 0.0, c: 0.0, d: scale, tx: 0.0, ty: 0.0 });
                    }
                    if let Some(data) = mjpeg.context.JPEGRepresentationOfImage_colorSpace_options(&image, &mjpeg.space, &mjpeg.options) {
                        let pts = CMSampleBufferGetPresentationTimeStamp(ptr::from_ref(sample).cast());
                        let pts_us = if pts.timescale > 0 && pts.value >= 0 { (pts.value as i128 * 1_000_000 / pts.timescale as i128) as u64 } else { 0 };
                        (v.push)(EncodedFrame {
                            codec: VideoCodec::Mjpeg,
                            keyframe: true,
                            pts_us,
                            width: out_w as u16,
                            height: out_h as u16,
                            data: Arc::new(data.to_vec()),
                        });
                    }
                }
            }
        }
    }
}

/// Scales `(src_w, src_h)` so the shorter side matches `want_short` (without upscaling),
/// rounded to even dimensions as required by 4:2:0 H.264.
fn target_dimensions(src_w: i32, src_h: i32, want_short: i32) -> (i32, i32) {
    let short = src_w.min(src_h);
    let (w, h) = if short <= want_short {
        (src_w, src_h)
    } else {
        let scale = want_short as f64 / short as f64;
        ((src_w as f64 * scale).round() as i32, (src_h as f64 * scale).round() as i32)
    };
    ((w & !1).max(16), (h & !1).max(16))
}

struct Session {
    session: Retained<AVCaptureSession>,
    frames: Retained<Frames>,
    controls: Arc<Controls>,
    _queue: DispatchRetained<DispatchQueue>,
}

// SAFETY: AVCaptureSession may be started and stopped from any one thread at a time, and the
// delegate is only ever touched by its serial queue.
unsafe impl Send for Session {}

impl CameraControl for Controls {
    fn request_keyframe(&self) {
        self.force_keyframe.store(true, Relaxed);
    }

    fn set_bitrate(&self, bps: u32) {
        self.pending_bitrate.store(bps, Relaxed);
    }
}

impl CameraBackend for Session {
    fn control(&self) -> Arc<dyn CameraControl> {
        self.controls.clone()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: `stopRunning()` blocks until no more callbacks can be delivered on `_queue`.
        unsafe { self.session.stopRunning() };
        if let EncoderKind::H264(state) = &self.frames.ivars().encoder {
            state.lock().unwrap().encoder = None;
        }
    }
}

pub fn start(front: bool, want: Format, push: OnFrame, _fail: OnError) -> Result<Box<dyn CameraBackend>, String> {
    let (tx, granted) = mpsc::channel();
    rune::Camera::request_permission(move |p| {
        let _ = tx.send(p == rune::MediaPermission::Granted);
    });
    if granted.recv() != Ok(true) {
        return Err("Camera access is off. Turn it on for voxlan in Settings.".into());
    }
    // SAFETY: straightforward AVFoundation setup on objects owned here; inputs and outputs are
    // checked with canAdd before being added, as the API requires.
    unsafe {
        let video = AVMediaTypeVideo.ok_or("no video support")?;
        let device = pick(front, video).ok_or("No camera found.")?;
        let input = AVCaptureDeviceInput::deviceInputWithDevice_error(&device).map_err(|e| e.localizedDescription().to_string())?;
        let output = AVCaptureVideoDataOutput::new();
        let pixel_fmt = NSNumber::new_u32(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange);
        let key: &NSString = &*ptr::from_ref(kCVPixelBufferPixelFormatTypeKey).cast();
        let settings = NSDictionary::from_slices(&[key], &[&**pixel_fmt as &AnyObject]);
        output.setVideoSettings(Some(&settings));
        output.setAlwaysDiscardsLateVideoFrames(true);

        let controls = Controls::new();
        let encoder = match want.codec {
            VideoCodec::H264 => EncoderKind::H264(Mutex::new(H264State { encoder: None, bitrate_bps: want.bitrate_bps })),
            VideoCodec::Mjpeg => {
                let space = CGColorSpace::new_device_rgb().ok_or("no RGB color space")?;
                let quality = NSNumber::new_f64(want.quality as f64 / 100.0);
                let options = NSDictionary::from_slices(&[kCGImageDestinationLossyCompressionQuality], &[&**quality as &AnyObject]);
                let no = NSNumber::new_bool(false);
                let null = NSNull::null();
                let ctx_opts = NSDictionary::from_slices(
                    &[kCIContextUseSoftwareRenderer, kCIContextCacheIntermediates, kCIContextWorkingColorSpace],
                    &[&**no as &AnyObject, &**no as &AnyObject, &**null as &AnyObject],
                );
                let context = CIContext::contextWithOptions(Some(&ctx_opts));
                EncoderKind::Mjpeg(MjpegState { context, space, options })
            }
        };

        let frames = Frames::alloc().set_ivars(Ivars { push, want, controls: controls.clone(), encoder });
        let frames: Retained<Frames> = msg_send![super(frames), init];
        let queue = DispatchQueue::new("app.voxlan.camera", None);
        output.setSampleBufferDelegate_queue(Some(ProtocolObject::from_ref(&*frames)), Some(&queue));

        let session = AVCaptureSession::new();
        #[cfg(target_os = "ios")]
        session.setAutomaticallyConfiguresApplicationAudioSession(false);
        session.beginConfiguration();
        if session.canSetSessionPreset(AVCaptureSessionPreset1280x720) {
            session.setSessionPreset(AVCaptureSessionPreset1280x720);
        }
        let ok = session.canAddInput(&input) && session.canAddOutput(&output);
        if ok {
            session.addInput(&input);
            session.addOutput(&output);
            let _ = choose(&device, want);
        }
        session.commitConfiguration();
        if !ok {
            return Err("The camera is busy.".into());
        }
        watch_rotation();
        session.startRunning();
        Ok(Box::new(Session { session, frames, controls, _queue: queue }))
    }
}

/// Has the camera film at the rate asked for, or as close as it gets, in the smallest 8-bit 4:2:0
/// size that doesn't have to be blown up.
unsafe fn choose(device: &AVCaptureDevice, want: Format) -> Option<u32> {
    // SAFETY: only formats and frame durations the device itself advertises are set under lock.
    unsafe {
        let formats = device.formats();
        let collect = |only_wide: bool| {
            formats
                .iter()
                .filter_map(|f| {
                    let desc = f.formatDescription();
                    let size = CMVideoFormatDescriptionGetDimensions(&desc);
                    if only_wide && size.width * 9 != size.height * 16 {
                        return None;
                    }
                    let sub = desc.media_sub_type();
                    let fast_yuv = sub == kCVPixelFormatType_420YpCbCr8BiPlanarFullRange || sub == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
                    let rates = f.videoSupportedFrameRateRanges();
                    let fastest = rates.iter().max_by(|a, b| a.maxFrameRate().total_cmp(&b.maxFrameRate()))?;
                    Some((f, fastest, size.height, fast_yuv))
                })
                .max_by_key(|(_, fastest, height, fast_yuv)| {
                    let enough = *height >= want.height as i32;
                    ((fastest.maxFrameRate().round() as u32).min(want.rate), *fast_yuv, enough, if enough { -height } else { *height })
                })
        };
        let (format, fastest, height, _) = collect(true).or_else(|| collect(false))?;
        device.lockForConfiguration().ok()?;
        device.setActiveFormat(&format);
        let most = fastest.maxFrameRate().round() as u32;
        let min_dur = fastest.minFrameDuration();
        let max_dur = fastest.maxFrameDuration();
        let want_dur = if most > want.rate { CMTime::new(1, want.rate as i32) } else { min_dur };
        // Clamp within the format's advertised range so AVFoundation never rejects the duration.
        let pause = if want_dur.compare(min_dur) < 0 {
            min_dur
        } else if want_dur.compare(max_dur) > 0 {
            max_dur
        } else {
            want_dur
        };
        device.setActiveVideoMinFrameDuration(pause);
        // Locking max frame duration stops auto-exposure from halving FPS in indoor light.
        device.setActiveVideoMaxFrameDuration(pause);
        device.unlockForConfiguration();
        RATE_NOW.store(most.min(want.rate), Relaxed);
        Some(height as u32)
    }
}

unsafe fn pick(front: bool, video: &NSString) -> Option<Retained<AVCaptureDevice>> {
    if cfg!(target_os = "ios") {
        let side = if front { AVCaptureDevicePosition::Front } else { AVCaptureDevicePosition::Back };
        // SAFETY: valid constants.
        let d = unsafe { AVCaptureDevice::defaultDeviceWithDeviceType_mediaType_position(AVCaptureDeviceTypeBuiltInWideAngleCamera, Some(video), side) };
        if d.is_some() {
            return d;
        }
    }
    // SAFETY: valid constant.
    unsafe { AVCaptureDevice::defaultDeviceWithMediaType(video) }
}

#[cfg(target_os = "macos")]
fn watch_rotation() {}
#[cfg(target_os = "macos")]
fn follow_rotation(_: &AVCaptureConnection) {}

/// How the phone is held, as an `AVCaptureVideoOrientation`. UIKit only says so on the main
/// thread, frames arrive on another.
#[cfg(target_os = "ios")]
static HELD: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(1);

#[cfg(target_os = "ios")]
fn watch_rotation() {
    use objc2_ui_kit::{UIDevice, UIDeviceOrientation};
    DispatchQueue::main().exec_async(|| {
        let device = UIDevice::currentDevice(objc2::MainThreadMarker::new().expect("main queue"));
        device.beginGeneratingDeviceOrientationNotifications();
        // The sensor's idea of left and right is mirrored from the device's.
        let held = match device.orientation() {
            UIDeviceOrientation::Portrait => 1,
            UIDeviceOrientation::PortraitUpsideDown => 2,
            UIDeviceOrientation::LandscapeLeft => 3,
            UIDeviceOrientation::LandscapeRight => 4,
            // Flat on a table: keep whatever it was.
            _ => return,
        };
        HELD.store(held, std::sync::atomic::Ordering::Relaxed);
    });
}

#[cfg(target_os = "ios")]
#[allow(deprecated)] // The replacement needs iOS 17.
fn follow_rotation(connection: &AVCaptureConnection) {
    static FRAMES: AtomicU32 = AtomicU32::new(0);
    if FRAMES.fetch_add(1, Relaxed).is_multiple_of(15) {
        watch_rotation();
    }
    let want = AVCaptureVideoOrientation(HELD.load(Relaxed));
    // SAFETY: orientation is one of the four valid values and support is checked first.
    unsafe {
        if connection.isVideoOrientationSupported() && connection.videoOrientation() != want {
            connection.setVideoOrientation(want);
        }
    }
}
