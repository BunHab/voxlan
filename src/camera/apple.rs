//! AVFoundation in, Core Image JPEGs out. Used by macOS and iOS alike.

use super::{Format, OnJpeg, RATE_NOW};
use crate::audio::capture::OnError;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_av_foundation::*;
use objc2_core_foundation::CGAffineTransform;
use objc2_core_graphics::CGColorSpace;
use objc2_core_image::{CIContext, CIImage};
use objc2_core_media::{CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetDimensions};
use objc2_core_video::{kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange};
use objc2_foundation::{NSDictionary, NSNumber, NSString};
use std::any::Any;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::mpsc;

#[link(name = "ImageIO", kind = "framework")]
unsafe extern "C" {
    static kCGImageDestinationLossyCompressionQuality: &'static NSString;
}

struct Ivars {
    push: OnJpeg,
    context: Retained<CIContext>,
    space: objc2_core_foundation::CFRetained<CGColorSpace>,
    options: Retained<NSDictionary<NSString, AnyObject>>,
    height: u32,
    /// How tall the camera's own pictures are.
    filmed: AtomicU32,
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
            follow_rotation(connection);
            // AVFoundation drops frames that arrive while we're still in here.
            if let Some(jpeg) = self.encode(sample) {
                (self.ivars().push)(jpeg);
            }
        }
    }
);

impl Frames {
    fn encode(&self, sample: &CMSampleBuffer) -> Option<Vec<u8>> {
        let v = self.ivars();
        // SAFETY: the sample buffer is valid for the callback; Core Image only reads from it.
        unsafe {
            let buffer = sample.image_buffer()?;
            let mut image = CIImage::imageWithCVImageBuffer(&buffer);
            let scale = v.height as f64 / v.filmed.load(Relaxed) as f64;
            if scale < 1.0 {
                image = image.imageByApplyingTransform(CGAffineTransform { a: scale, b: 0.0, c: 0.0, d: scale, tx: 0.0, ty: 0.0 });
            }
            v.context.JPEGRepresentationOfImage_colorSpace_options(&image, &v.space, &v.options).map(|d| d.to_vec())
        }
    }
}

struct Session {
    session: Retained<AVCaptureSession>,
    _frames: Retained<Frames>,
    _queue: DispatchRetained<DispatchQueue>,
}

// SAFETY: AVCaptureSession may be started and stopped from any one thread at a time, and the
// delegate is only ever touched by its serial queue.
unsafe impl Send for Session {}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: plain call on a live object. It returns once no more frames are coming.
        unsafe { self.session.stopRunning() }
    }
}

pub fn start(front: bool, want: Format, push: OnJpeg, _fail: OnError) -> Result<Box<dyn Any + Send>, String> {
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
        let format = NSNumber::new_u32(kCVPixelFormatType_420YpCbCr8BiPlanarFullRange);
        let key: &NSString = &*std::ptr::from_ref(kCVPixelBufferPixelFormatTypeKey).cast();
        let settings = NSDictionary::from_slices(&[key], &[&**format as &AnyObject]);
        output.setVideoSettings(Some(&settings));
        output.setAlwaysDiscardsLateVideoFrames(true);

        let space = CGColorSpace::new_device_rgb().ok_or("no RGB color space")?;
        let quality = NSNumber::new_f64(want.quality as f64 / 100.0);
        let options = NSDictionary::from_slices(&[kCGImageDestinationLossyCompressionQuality], &[&**quality as &AnyObject]);
        let frames = Frames::alloc().set_ivars(Ivars { push, context: CIContext::context(), space, options, height: want.height, filmed: AtomicU32::new(720) });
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
            if let Some(height) = choose(&device, want) {
                frames.ivars().filmed.store(height, Relaxed);
            }
        }
        session.commitConfiguration();
        if !ok {
            return Err("The camera is busy.".into());
        }
        watch_rotation();
        session.startRunning();
        Ok(Box::new(Session { session, _frames: frames, _queue: queue }))
    }
}

/// Has the camera film at the rate asked for, or as close as it gets, in the smallest size that
/// doesn't have to be blown up. Returns how tall that is.
unsafe fn choose(device: &AVCaptureDevice, want: Format) -> Option<u32> {
    // SAFETY: only formats and rates the device lists are set, while holding its lock.
    unsafe {
        let formats = device.formats();
        let options = formats.iter().filter_map(|f| {
            let size = CMVideoFormatDescriptionGetDimensions(&f.formatDescription());
            let rates = f.videoSupportedFrameRateRanges();
            let fastest = rates.iter().max_by(|a, b| a.maxFrameRate().total_cmp(&b.maxFrameRate()))?;
            (size.width * 9 == size.height * 16).then_some((f, fastest, size.height))
        });
        let (format, fastest, height) = options.max_by_key(|(_, fastest, height)| {
            let enough = *height >= want.height as i32;
            ((fastest.maxFrameRate().round() as u32).min(want.rate), enough, if enough { -height } else { *height })
        })?;
        device.lockForConfiguration().ok()?;
        device.setActiveFormat(&format);
        let most = fastest.maxFrameRate().round() as u32;
        let pause = if most > want.rate { CMTime::new(1, want.rate as i32) } else { fastest.minFrameDuration() };
        device.setActiveVideoMinFrameDuration(pause);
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
