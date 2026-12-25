//! The video chip in Macs and iPhones, both ways.

use super::{ASKED, Shot};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2_core_foundation::{CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_core_graphics::CGColorSpace;
use objc2_core_image::{CIContext, CIImage};
use objc2_core_media::*;
use objc2_core_video::*;
use objc2_foundation::{NSDictionary, NSString};
use objc2_video_toolbox::*;
use rune::NativeSurface;
use rune::native_surface::{ColorInfo, macos::PixelBuffer};
use std::ptr::{self, NonNull};
use std::sync::{Arc, Mutex};

/// Everything the C side hands out comes with a reference that's ours.
unsafe fn made<T: objc2_core_foundation::Type>(status: i32, raw: *const T) -> Result<CFRetained<T>, String> {
    match NonNull::new(raw.cast_mut()) {
        // SAFETY: promised by the caller.
        Some(p) if status == 0 => Ok(unsafe { CFRetained::from_raw(p) }),
        _ => Err(format!("video error {status}")),
    }
}

/// What pictures have to be like for the graphics chip to take them as they are.
fn layout() -> CFRetained<CFDictionary<CFString, CFType>> {
    let format = CFNumber::new_i32(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i32);
    let shared = CFDictionary::<CFString, CFType>::empty();
    // SAFETY: constants.
    let keys = unsafe { [kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey] };
    CFDictionary::from_slices(&keys, &[format.as_ref(), shared.as_ref(), CFBoolean::new(true).as_ref()])
}

/// Splits at the start codes.
pub fn units(stream: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = stream;
    std::iter::from_fn(move || {
        let start = rest.windows(3).position(|w| w == [0, 0, 1])? + 3;
        let after = &rest[start..];
        let end = after.windows(3).position(|w| w == [0, 0, 1]).unwrap_or(after.len());
        rest = &after[end..];
        // The next code may have a zero more in front. Units themselves never end in one.
        Some(&after[..after[..end].iter().rposition(|b| *b != 0).map_or(0, |i| i + 1)])
    })
    .filter(|u| !u.is_empty())
}

#[derive(Default)]
pub struct Decoder {
    /// The two units that say what's coming.
    about: [Vec<u8>; 2],
    session: Option<(CFRetained<VTDecompressionSession>, CFRetained<CMFormatDescription>)>,
}

impl Decoder {
    pub fn new() -> Option<Decoder> {
        Some(Decoder::default())
    }

    pub fn decode(&mut self, picture: &[u8]) -> Result<Option<Decoded>, String> {
        let mut data = Vec::with_capacity(picture.len() + 16);
        let mut about = self.about.clone();
        for unit in units(picture) {
            match unit[0] & 31 {
                7 => about[0] = unit.to_vec(),
                8 => about[1] = unit.to_vec(),
                1..=5 => {
                    data.extend((unit.len() as u32).to_be_bytes());
                    data.extend(unit);
                }
                _ => {}
            }
        }
        if about != self.about {
            self.close();
            self.about = about;
        }
        if data.is_empty() {
            return Ok(None);
        }
        // SAFETY: the calls below only borrow what they're given.
        let result = unsafe { self.run(&mut data) };
        if result.is_err() {
            // The system takes it away at times, like after sleeping.
            self.close();
        }
        result
    }

    unsafe fn run(&mut self, data: &mut [u8]) -> Result<Option<Decoded>, String> {
        // SAFETY: the pointers are good for as long as each call takes, and `made` gets what the
        // calls hand over.
        unsafe {
            if self.session.is_none() {
                self.session = Some(open(&self.about)?);
            }
            let (session, format) = self.session.as_ref().ok_or("no session")?;
            let mut block = ptr::null_mut();
            let status = CMBlockBuffer::create_with_memory_block(
                None,
                ptr::null_mut(),
                data.len(),
                None,
                ptr::null(),
                0,
                data.len(),
                kCMBlockBufferAssureMemoryNowFlag,
                NonNull::from(&mut block),
            );
            let block = made(status, block)?;
            CMBlockBuffer::replace_data_bytes(NonNull::from(&mut data[0]).cast(), &block, 0, data.len());
            let mut sample = ptr::null_mut();
            let size = data.len();
            let status = CMSampleBuffer::create_ready(None, Some(&block), Some(format), 1, 0, ptr::null(), 1, &size, NonNull::from(&mut sample));
            let sample = made(status, sample)?;

            // Without any flags it's done by the time the call returns.
            let out: Arc<Mutex<Result<Option<Decoded>, String>>> = Arc::new(Mutex::new(Ok(None)));
            let to = out.clone();
            let done = RcBlock::new(move |status: i32, _: VTDecodeInfoFlags, image: *mut CVImageBuffer, _: CMTime, _: CMTime| {
                *to.lock().unwrap() = match NonNull::new(image) {
                    Some(image) if status == 0 => Ok(Some(Decoded(CFRetained::retain(image)))),
                    _ => Err(format!("video error {status}")),
                };
            });
            let status = session.decode_frame_with_output_handler(&sample, VTDecodeFrameFlags::empty(), ptr::null_mut(), RcBlock::as_ptr(&done));
            if status != 0 {
                return Err(format!("video error {status}"));
            }
            std::mem::replace(&mut *out.lock().unwrap(), Ok(None))
        }
    }

    fn close(&mut self) {
        if let Some((session, _)) = self.session.take() {
            // SAFETY: nobody uses it any more.
            unsafe { session.invalidate() };
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.close();
    }
}

type Open = (CFRetained<VTDecompressionSession>, CFRetained<CMFormatDescription>);

unsafe fn open([sps, pps]: &[Vec<u8>; 2]) -> Result<Open, String> {
    if sps.is_empty() || pps.is_empty() {
        return Err("no idea what this is".into());
    }
    // SAFETY: as in `run`.
    unsafe {
        let sets = [NonNull::from(&sps[0]), NonNull::from(&pps[0])];
        let sizes = [sps.len(), pps.len()];
        let mut format = ptr::null();
        let status =
            CMVideoFormatDescriptionCreateFromH264ParameterSets(None, 2, NonNull::from(&sets[0]), NonNull::from(&sizes[0]), 4, NonNull::from(&mut format));
        let format = made(status, format)?;
        let mut session = ptr::null_mut();
        let status = VTDecompressionSession::create(None, &format, None, Some(layout().as_opaque()), ptr::null(), NonNull::from(&mut session));
        let session = made(status, session)?;
        set(&session, kVTDecompressionPropertyKey_RealTime, CFBoolean::new(true).as_ref());
        Ok((session, format))
    }
}

unsafe fn set(session: &CFType, key: &CFString, value: &CFType) {
    // SAFETY: promised by the caller. What a chip doesn't know, it refuses, which is fine.
    unsafe { VTSessionSetProperty(session, key, Some(value)) };
}

/// Still in the graphics chip's memory.
pub struct Decoded(CFRetained<CVPixelBuffer>);

// SAFETY: the decoder is done with it, and from here on it's only read.
unsafe impl Send for Decoded {}
// SAFETY: as above.
unsafe impl Sync for Decoded {}

impl Decoded {
    pub fn show(&self, on: &NativeSurface, id: u64) {
        let raw = CFRetained::as_ptr(&self.0).as_ptr().cast();
        // SAFETY: it's a live picture that nobody changes.
        let Ok(buffer) = (unsafe { PixelBuffer::from_raw(raw) }) else { return };
        if on.push(buffer.clone(), id).is_err() {
            // Some phones label their colours in ways of their own.
            let _ = on.push(buffer.with_color(ColorInfo::default()), id);
        }
    }

    /// For programs that can't do better.
    pub fn jpeg(&self) -> Option<Vec<u8>> {
        thread_local!(static CONTEXT: Retained<CIContext> = unsafe { CIContext::context() });
        let space = CGColorSpace::new_device_rgb()?;
        // SAFETY: Core Image only reads from it.
        unsafe {
            let image = CIImage::imageWithCVImageBuffer(&self.0);
            let options = NSDictionary::<NSString, objc2::runtime::AnyObject>::new();
            CONTEXT.with(|c| c.JPEGRepresentationOfImage_colorSpace_options(&image, &space, &options)).map(|d| d.to_vec())
        }
    }

    #[cfg(test)]
    pub fn size(&self) -> (usize, usize) {
        (CVPixelBufferGetWidth(&self.0), CVPixelBufferGetHeight(&self.0))
    }
}

/// Squeezes pictures of one size.
pub struct Encoder {
    session: CFRetained<VTCompressionSession>,
    pub size: (i32, i32),
    bits: u32,
}

// SAFETY: sessions may be used from any one thread at a time.
unsafe impl Send for Encoder {}

impl Encoder {
    pub fn new(size: (i32, i32), rate: u32) -> Result<Encoder, String> {
        // SAFETY: constants and values of the types these keys take.
        unsafe {
            let mut session = ptr::null_mut();
            let status = VTCompressionSession::create(
                None,
                size.0,
                size.1,
                kCMVideoCodecType_H264,
                None,
                Some(layout().as_opaque()),
                None,
                None,
                ptr::null_mut(),
                NonNull::from(&mut session),
            );
            let session = made(status, session)?;
            set(&session, kVTCompressionPropertyKey_RealTime, CFBoolean::new(true).as_ref());
            set(&session, kVTCompressionPropertyKey_AllowFrameReordering, CFBoolean::new(false).as_ref());
            set(&session, kVTCompressionPropertyKey_ProfileLevel, kVTProfileLevel_H264_Baseline_AutoLevel.as_ref());
            set(&session, kVTCompressionPropertyKey_ExpectedFrameRate, CFNumber::new_i32(rate as i32).as_ref());
            set(&session, kVTCompressionPropertyKey_MaxKeyFrameInterval, CFNumber::new_i32(rate as i32 * 10).as_ref());
            session.prepare_to_encode_frames();
            Ok(Encoder { session, size, bits: 0 })
        }
    }

    /// Something to paint on before it's encoded.
    pub fn canvas(&self) -> Option<CFRetained<CVPixelBuffer>> {
        // SAFETY: hands out a reference on success.
        unsafe {
            let pool = self.session.pixel_buffer_pool()?;
            let mut canvas = ptr::null_mut();
            let status = CVPixelBufferPool::create_pixel_buffer(None, &pool, NonNull::from(&mut canvas));
            made(status, canvas).ok()
        }
    }

    /// `push` gets the result, on some other thread.
    pub fn encode(&mut self, picture: &CVPixelBuffer, filmed: CMTime, push: super::OnShot) -> Result<(), String> {
        let (bits, fresh) = ASKED.take();
        // SAFETY: as in `new`, and the block owns all it uses.
        unsafe {
            if bits != self.bits {
                self.bits = bits;
                set(&self.session, kVTCompressionPropertyKey_AverageBitRate, CFNumber::new_i32(bits as i32).as_ref());
            }
            let now = CFDictionary::from_slices(&[kVTEncodeFrameOptionKey_ForceKeyFrame], &[CFBoolean::new(true).as_ref() as &CFType]);
            let done = RcBlock::new(move |status: i32, _: VTEncodeInfoFlags, sample: *mut CMSampleBuffer| {
                if status == 0
                    && let Some(sample) = sample.as_ref()
                    && let Some((key, data)) = stream(sample)
                {
                    let age = CMClock::host_time_clock().time().seconds() - filmed.seconds();
                    push(Shot::Video { key, age_us: if (0.0..1.0).contains(&age) { (age * 1e6) as u32 } else { 0 }, data });
                }
            });
            let status = self.session.encode_frame_with_output_handler(
                picture,
                filmed,
                kCMTimeInvalid,
                fresh.then_some(now.as_opaque()),
                ptr::null_mut(),
                RcBlock::as_ptr(&done),
            );
            if status == 0 { Ok(()) } else { Err(format!("video error {status}")) }
        }
    }

    #[cfg(test)]
    pub fn finish(&self) {
        // SAFETY: plain call.
        unsafe { self.session.complete_frames(kCMTimeInvalid) };
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: nobody uses it any more.
        unsafe { self.session.invalidate() }
    }
}

/// The way Android and Windows have it: with start codes, and all it takes to start decoding in
/// front of pictures that stand alone.
unsafe fn stream(sample: &CMSampleBuffer) -> Option<(bool, Vec<u8>)> {
    const START: [u8; 4] = [0, 0, 0, 1];
    // SAFETY: only reads from what the sample holds on to.
    unsafe {
        let leans = |about: CFRetained<CFArray>| {
            let about = about.cast_unchecked::<CFDictionary<CFString, CFBoolean>>().get(0)?;
            about.get(kCMSampleAttachmentKey_NotSync).map(|v| v.as_bool())
        };
        let key = !sample.sample_attachments_array(false).and_then(leans).unwrap_or(false);
        let mut out = vec![];
        if key {
            let format = sample.format_description()?;
            for i in 0..2 {
                let (mut set, mut len) = (ptr::null(), 0);
                let status = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(&format, i, &mut set, &mut len, ptr::null_mut(), ptr::null_mut());
                if status != 0 || set.is_null() {
                    return None;
                }
                out.extend(START);
                out.extend(std::slice::from_raw_parts(set, len));
            }
        }
        let block = sample.data_buffer()?;
        let mut data = vec![0u8; block.data_length()];
        if data.is_empty() || block.copy_data_bytes(0, data.len(), NonNull::from(&mut data[0]).cast()) != 0 {
            return None;
        }
        let mut rest = &data[..];
        while let Some((len, after)) = rest.split_first_chunk::<4>() {
            let (unit, after) = after.split_at_checked(u32::from_be_bytes(*len) as usize)?;
            out.extend(START);
            out.extend(unit);
            rest = after;
        }
        Some((key, out))
    }
}

/// A picture of its own, for painting over what the camera made.
pub fn paint(context: &CIContext, image: &CIImage, on: &CVPixelBuffer, space: &CGColorSpace) {
    // SAFETY: the canvas is ours and big enough: anything past its edge is left out.
    unsafe {
        let e = image.extent();
        // Turned or flipped ones may have ended up elsewhere.
        let moved =
            image.imageByApplyingTransform(objc2_core_foundation::CGAffineTransform { a: 1.0, b: 0.0, c: 0.0, d: 1.0, tx: -e.origin.x, ty: -e.origin.y });
        let all = objc2_core_foundation::CGRect::new(objc2_core_foundation::CGPoint::new(0.0, 0.0), e.size);
        context.render_toCVPixelBuffer_bounds_colorSpace(&moved, on, all, Some(space));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn units_are_found_with_either_start_code() {
        let all: Vec<&[u8]> = units(&[0, 0, 0, 1, 7, 9, 0, 0, 1, 8, 0, 0, 0, 1, 5, 0, 3]).collect();
        assert_eq!(all, [&[7u8, 9][..], &[8], &[5, 0, 3]]);
    }

    #[test]
    fn what_goes_in_comes_out() {
        let Ok(mut encoder) = Encoder::new((640, 360), 30) else { return eprintln!("no encoder here") };
        let shots = Arc::new(Mutex::new(vec![]));
        for i in 0..10 {
            let canvas = encoder.canvas().unwrap();
            let to = shots.clone();
            ASKED.set_bits(1_000_000);
            if i == 5 {
                ASKED.refresh();
            }
            let filmed = unsafe { CMTime::new(i, 30) };
            encoder.encode(&canvas, filmed, Arc::new(move |s| to.lock().unwrap().push(s))).unwrap();
        }
        encoder.finish();
        let mut decoder = Decoder::new().unwrap();
        let shots = shots.lock().unwrap();
        assert_eq!(shots.len(), 10);
        for (i, shot) in shots.iter().enumerate() {
            let Shot::Video { key, data, .. } = shot else { panic!() };
            assert_eq!(*key, i == 0 || i == 5, "{i}");
            assert_eq!(decoder.decode(data).unwrap().expect("a picture").size(), (640, 360));
        }
    }
}
