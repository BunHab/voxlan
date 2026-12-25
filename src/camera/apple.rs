//! AVFoundation in, H.264 or Core Image JPEGs out. Used by macOS and iOS alike.

use super::decode::{Encoder, paint};
use super::{Backend, EFFECTS, Format, LENS, Look, OnShot, Shot};
use crate::audio::capture::OnError;
use crate::link::Lens;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, define_class, msg_send};
use objc2_av_foundation::*;
use objc2_core_foundation::CGAffineTransform;
use objc2_core_graphics::CGColorSpace;
use objc2_core_image::{CIContext, CIImage, CIVector};
use objc2_core_media::{CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetDimensions};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetWidth, kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarFullRange,
};
use objc2_foundation::{NSDictionary, NSNumber, NSString, ns_string};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Mutex, mpsc};

#[link(name = "ImageIO", kind = "framework")]
unsafe extern "C" {
    static kCGImageDestinationLossyCompressionQuality: &'static NSString;
}

struct Ivars {
    push: OnShot,
    /// Makes H.264, unless the computer doesn't take it or this device can't.
    encoder: Mutex<Option<Encoder>>,
    video: AtomicBool,
    rate: u32,
    context: Retained<CIContext>,
    space: objc2_core_foundation::CFRetained<CGColorSpace>,
    options: Retained<NSDictionary<NSString, AnyObject>>,
    height: u32,
    /// How tall the camera's own pictures are.
    filmed: AtomicU32,
    look: Mutex<Look>,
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
            let v = self.ivars();
            if v.video.load(Relaxed) {
                if let Err(e) = self.film(sample) {
                    eprintln!("voxlan: back to JPEGs: {e}");
                    v.video.store(false, Relaxed);
                }
            } else if let Some(jpeg) = self.encode(sample) {
                (v.push)(Shot::Jpeg(jpeg));
            }
        }
    }
);

impl Frames {
    fn scale(&self) -> f64 {
        let v = self.ivars();
        (v.height as f64 / v.filmed.load(Relaxed) as f64).min(1.0)
    }

    fn film(&self, sample: &CMSampleBuffer) -> Result<(), String> {
        let v = self.ivars();
        // SAFETY: as in `encode`.
        unsafe {
            let Some(buffer) = sample.image_buffer() else { return Ok(()) };
            let even = |n: usize| (n as f64 * self.scale() / 2.0).round() as i32 * 2;
            let size = (even(CVPixelBufferGetWidth(&buffer)), even(CVPixelBufferGetHeight(&buffer)));
            let mut encoder = v.encoder.lock().unwrap();
            // Also when the phone is turned.
            if encoder.as_ref().is_none_or(|e| e.size != size) {
                *encoder = None;
                *encoder = Some(Encoder::new(size, v.rate)?);
            }
            let encoder = encoder.as_mut().ok_or("no encoder")?;
            let look = *v.look.lock().unwrap();
            let filmed = sample.presentation_time_stamp();
            if self.scale() == 1.0 && look.effect == 0 && !look.mirror {
                return encoder.encode(&buffer, filmed, v.push.clone());
            }
            let canvas = encoder.canvas().ok_or("nothing to paint on")?;
            paint(&v.context, &self.develop(&buffer), &canvas, &v.space);
            encoder.encode(&canvas, filmed, v.push.clone())
        }
    }

    fn encode(&self, sample: &CMSampleBuffer) -> Option<Vec<u8>> {
        let v = self.ivars();
        // SAFETY: the sample buffer is valid for the callback; Core Image only reads from it.
        unsafe {
            let image = self.develop(&*sample.image_buffer()?);
            v.context.JPEGRepresentationOfImage_colorSpace_options(&image, &v.space, &v.options).map(|d| d.to_vec())
        }
    }

    /// Shrunk, tinted and mirrored.
    fn develop(&self, buffer: &CVPixelBuffer) -> Retained<CIImage> {
        let v = self.ivars();
        // SAFETY: Core Image only reads from it.
        unsafe {
            let mut image = CIImage::imageWithCVImageBuffer(buffer);
            let scale = self.scale();
            if scale < 1.0 {
                image = image.imageByApplyingTransform(CGAffineTransform { a: scale, b: 0.0, c: 0.0, d: scale, tx: 0.0, ty: 0.0 });
            }
            let look = *v.look.lock().unwrap();
            if look.effect != 0 {
                image = tint(&image, &EFFECTS[look.effect as usize].1);
            }
            if look.mirror {
                let e = image.extent();
                let tx = e.origin.x * 2.0 + e.size.width;
                image = image.imageByApplyingTransform(CGAffineTransform { a: -1.0, b: 0.0, c: 0.0, d: 1.0, tx, ty: 0.0 });
            }
            image
        }
    }
}

unsafe fn tint(image: &CIImage, colors: &[[f32; 3]; 3]) -> Retained<CIImage> {
    // SAFETY: these are the names and types this filter takes.
    unsafe {
        let [r, g, b] = colors.map(|[x, y, z]| CIVector::vectorWithX_Y_Z_W(x.into(), y.into(), z.into(), 0.0));
        let names = [ns_string!("inputRVector"), ns_string!("inputGVector"), ns_string!("inputBVector")];
        let params = NSDictionary::from_slices(&names, &[&*r as &AnyObject, &*g, &*b]);
        image.imageByApplyingFilter_withInputParameters(ns_string!("CIColorMatrix"), &params)
    }
}

struct Session {
    session: Retained<AVCaptureSession>,
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    device: Retained<AVCaptureDevice>,
    frames: Retained<Frames>,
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

impl Backend for Session {
    fn look(&self, look: Look) {
        *self.frames.ivars().look.lock().unwrap() = look;
        #[cfg(target_os = "ios")]
        lens::set(&self.device, look);
    }
}

pub fn start(front: bool, want: Format, look: Look, push: OnShot, _fail: OnError) -> Result<Box<dyn Backend>, String> {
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
        let device = pick(front, want.rate, video).ok_or("No camera found.")?;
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
        let ivars = Ivars {
            push,
            encoder: Mutex::default(),
            video: AtomicBool::new(want.video),
            rate: want.rate,
            context: CIContext::context(),
            space,
            options,
            height: want.height,
            filmed: AtomicU32::new(720),
            look: Mutex::new(look),
        };
        let frames = Frames::alloc().set_ivars(ivars);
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
        let mut rate = 30;
        if ok {
            session.addInput(&input);
            session.addOutput(&output);
            if let Some((height, most)) = choose(&device, want) {
                frames.ivars().filmed.store(height, Relaxed);
                rate = most as u8;
            }
        }
        session.commitConfiguration();
        if !ok {
            return Err("The camera is busy.".into());
        }
        watch_rotation();
        session.startRunning();
        #[cfg(target_os = "ios")]
        lens::set(&device, look);
        #[cfg(target_os = "ios")]
        let can = lens::about(&device);
        #[cfg(target_os = "macos")]
        let can = Lens { zoom: (10, 10), ..Default::default() };
        *LENS.lock().unwrap() = Some(Lens { rate, ..can });
        Ok(Box::new(Session { session, device, frames, _queue: queue }))
    }
}

/// Has the camera film at the rate asked for, or as close as it gets, in the smallest size that
/// doesn't have to be blown up. Returns how tall that is and how many a second.
unsafe fn choose(device: &AVCaptureDevice, want: Format) -> Option<(u32, u32)> {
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
        Some((height as u32, most.min(want.rate)))
    }
}

unsafe fn pick(front: bool, rate: u32, video: &NSString) -> Option<Retained<AVCaptureDevice>> {
    if cfg!(target_os = "ios") {
        let side = if front { AVCaptureDevicePosition::Front } else { AVCaptureDevicePosition::Back };
        // SAFETY: valid constants.
        unsafe {
            // The first two are several lenses acting as one, which don't go as fast.
            let kinds = [AVCaptureDeviceTypeBuiltInTripleCamera, AVCaptureDeviceTypeBuiltInDualWideCamera, AVCaptureDeviceTypeBuiltInWideAngleCamera];
            let kinds = if rate > 60 { &kinds[2..] } else { &kinds[..] };
            let d = kinds.iter().find_map(|k| AVCaptureDevice::defaultDeviceWithDeviceType_mediaType_position(k, Some(video), side));
            if d.is_some() {
                return d;
            }
        }
    }
    // SAFETY: valid constant.
    unsafe { AVCaptureDevice::defaultDeviceWithMediaType(video) }
}

/// The parts of a camera only iPhones let an app get at.
#[cfg(target_os = "ios")]
mod lens {
    use super::*;
    use crate::camera::WHITES;
    use crate::link::FARTHEST;

    /// What the camera calls the main lens. Ones with a wide lens count from that.
    unsafe fn main(d: &AVCaptureDevice) -> f64 {
        // SAFETY: plain getter.
        unsafe { d.virtualDeviceSwitchOverVideoZoomFactors() }.firstObject().map_or(1.0, |n| n.doubleValue())
    }

    pub fn about(d: &AVCaptureDevice) -> Lens {
        // SAFETY: plain getters.
        unsafe {
            let tenths = |z: f64| (z / main(d) * 10.0).round().clamp(1.0, 100.0) as u8;
            Lens {
                rate: 0,
                zoom: (tenths(d.minAvailableVideoZoomFactor()), tenths(d.maxAvailableVideoZoomFactor())),
                brightness: d.minExposureTargetBias() < d.maxExposureTargetBias(),
                focus: d.isLockingFocusWithCustomLensPositionSupported(),
                white: d.isLockingWhiteBalanceWithCustomDeviceGainsSupported(),
                torch: d.hasTorch(),
            }
        }
    }

    pub fn set(d: &AVCaptureDevice, look: Look) {
        let can = about(d);
        // SAFETY: only what the device says it can do, within its limits, while holding its lock.
        unsafe {
            if d.lockForConfiguration().is_err() {
                return;
            }
            d.setVideoZoomFactor((look.zoom as f64 / 10.0 * main(d)).clamp(d.minAvailableVideoZoomFactor(), d.maxAvailableVideoZoomFactor()));
            if can.brightness {
                let bias = (look.brightness as f32 / 3.0).clamp(d.minExposureTargetBias(), d.maxExposureTargetBias());
                d.setExposureTargetBias_completionHandler(bias, None);
            }
            if look.focus > 0 && can.focus {
                d.setFocusModeLockedWithLensPosition_completionHandler((look.focus - 1) as f32 / (FARTHEST - 1) as f32, None);
            } else if d.isFocusModeSupported(AVCaptureFocusMode::ContinuousAutoFocus) {
                d.setFocusMode(AVCaptureFocusMode::ContinuousAutoFocus);
            }
            if look.white > 0 && can.white {
                let light = AVCaptureWhiteBalanceTemperatureAndTintValues { temperature: WHITES[look.white as usize].1 as f32, tint: 0.0 };
                let (gains, most) = (d.deviceWhiteBalanceGainsForTemperatureAndTintValues(light), d.maxWhiteBalanceGain());
                let gains = AVCaptureWhiteBalanceGains {
                    redGain: gains.redGain.clamp(1.0, most),
                    greenGain: gains.greenGain.clamp(1.0, most),
                    blueGain: gains.blueGain.clamp(1.0, most),
                };
                d.setWhiteBalanceModeLockedWithDeviceWhiteBalanceGains_completionHandler(gains, None);
            } else if d.isWhiteBalanceModeSupported(AVCaptureWhiteBalanceMode::ContinuousAutoWhiteBalance) {
                d.setWhiteBalanceMode(AVCaptureWhiteBalanceMode::ContinuousAutoWhiteBalance);
            }
            if can.torch {
                d.setTorchMode(if look.torch { AVCaptureTorchMode::On } else { AVCaptureTorchMode::Off });
            }
            d.unlockForConfiguration();
        }
    }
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
