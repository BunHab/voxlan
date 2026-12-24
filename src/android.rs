//! The parts Android only offers to Java. The other half is `android/src/app/voxlan/Phone.kt`.

use crate::audio::aaudio;
use crate::audio::capture::{OnError, OnSamples};
use crate::camera::codec::{EncodedFrame, VideoCodec};
use crate::camera::{self, Format, OnFrame};
use crate::store;
use jni::objects::{GlobalRef, JByteArray, JClass, JFloatArray, JString, JValue};
use jni::sys::{jboolean, jint, jlong};
use jni::{JNIEnv, JavaVM};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// `Phone` has to be looked up on a Java thread, so it's kept from the first call in.
static PHONE: OnceLock<(JavaVM, GlobalRef)> = OnceLock::new();
static MIC: Mutex<Option<(OnSamples, OnError)>> = Mutex::new(None);
static CAMERA: Mutex<Option<(OnFrame, OnError)>> = Mutex::new(None);

pub fn start_mic(push: OnSamples, fail: OnError) -> Result<(), String> {
    *MIC.lock().unwrap() = Some((push, fail));
    call("startMic", "()V", &[])
}

pub fn stop_mic() {
    *MIC.lock().unwrap() = None;
    let _ = call("stopMic", "()V", &[]);
}

pub fn start_camera(front: bool, f: Format, push: OnFrame, fail: OnError) -> Result<(), String> {
    *CAMERA.lock().unwrap() = Some((push, fail));
    call(
        "startCamera",
        "(ZIIIII)V",
        &[
            JValue::Bool(front.into()),
            JValue::Int(f.height as i32),
            JValue::Int(f.quality as i32),
            JValue::Int(f.rate as i32),
            JValue::Int(f.codec as i32),
            JValue::Int(f.bitrate_bps as i32),
        ],
    )
}

pub fn stop_camera() {
    *CAMERA.lock().unwrap() = None;
    let _ = call("stopCamera", "()V", &[]);
}

pub fn request_keyframe() {
    let _ = call("requestKeyFrame", "()V", &[]);
}

pub fn set_camera_bitrate(bps: u32) {
    let _ = call("setCameraBitrate", "(I)V", &[JValue::Int(bps as i32)]);
}

/// Quits once nothing has happened for that long. `None` calls it off.
pub fn quit_in(limit: Option<Duration>) {
    let _ = call("quitIn", "(J)V", &[JValue::Long(limit.map_or(-1, |d| d.as_millis() as i64))]);
}

fn call(method: &str, sig: &str, args: &[JValue]) -> Result<(), String> {
    let (vm, phone) = PHONE.get().ok_or("voxlan is still starting")?;
    let mut env = vm.attach_current_thread().map_err(|e| e.to_string())?;
    let done = env.call_static_method(phone, method, sig, args);
    done.map(drop).map_err(|e| {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
        format!("{method}: {e}")
    })
}

#[unsafe(no_mangle)]
extern "system" fn Java_app_voxlan_Phone_attach<'l>(mut env: JNIEnv<'l>, phone: JClass<'l>, dir: JString<'l>, name: JString<'l>) {
    if let Ok(dir) = env.get_string(&dir) {
        let _ = store::DATA_DIR.set(String::from(dir).into());
    }
    if let Ok(name) = env.get_string(&name) {
        let _ = store::DEVICE_NAME.set(name.into());
    }
    if let (Ok(vm), Ok(phone)) = (env.get_java_vm(), env.new_global_ref(phone)) {
        let _ = PHONE.set((vm, phone));
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_app_voxlan_Phone_audio<'l>(env: JNIEnv<'l>, _: JClass<'l>, samples: JFloatArray<'l>, len: jint) {
    let mut buf = [0.0f32; 480];
    let n = (len.max(0) as usize).min(buf.len());
    if env.get_float_array_region(&samples, 0, &mut buf[..n]).is_err() {
        return;
    }
    heard(&buf[..n]);
}

fn heard(samples: &[f32]) {
    let push = MIC.lock().unwrap().as_ref().map(|(push, _)| push.clone());
    if let Some(push) = push {
        push(samples);
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_app_voxlan_Phone_openStream<'l>(_: JNIEnv<'l>, _: JClass<'l>) -> jlong {
    aaudio::Stream::open(heard).map_or(0, |s| Box::into_raw(s) as jlong)
}

#[unsafe(no_mangle)]
extern "system" fn Java_app_voxlan_Phone_streamed<'l>(_: JNIEnv<'l>, _: JClass<'l>, stream: jlong) -> jint {
    // SAFETY: `MicService` only passes on what `openStream` gave it, and not after closing it.
    unsafe { &*(stream as *const aaudio::Stream) }.heard()
}

#[unsafe(no_mangle)]
extern "system" fn Java_app_voxlan_Phone_closeStream<'l>(_: JNIEnv<'l>, _: JClass<'l>, stream: jlong) {
    // SAFETY: as above, and it closes each one once.
    drop(unsafe { Box::from_raw(stream as *mut aaudio::Stream) });
}

#[unsafe(no_mangle)]
extern "system" fn Java_app_voxlan_Phone_frame<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    codec: jint,
    flags: jint,
    pts_us: jlong,
    width: jint,
    height: jint,
    data: JByteArray<'l>,
    len: jint,
) {
    let Some(codec) = VideoCodec::from_u8(codec as u8) else { return };
    let n = len.max(0) as usize;
    if n == 0 {
        return;
    }
    let push = CAMERA.lock().unwrap().as_ref().map(|(push, _)| push.clone());
    let Some(push) = push else { return };
    let mut bytes = vec![0i8; n];
    if env.get_byte_array_region(&data, 0, &mut bytes).is_err() {
        return;
    }
    // SAFETY: `i8` and `u8` have identical layout and alignment.
    let bytes: Vec<u8> = unsafe {
        let mut md = std::mem::ManuallyDrop::new(bytes);
        Vec::from_raw_parts(md.as_mut_ptr().cast::<u8>(), md.len(), md.capacity())
    };
    push(EncodedFrame {
        codec,
        keyframe: (flags & 1) != 0,
        pts_us: pts_us.max(0) as u64,
        width: width.clamp(0, u16::MAX as i32) as u16,
        height: height.clamp(0, u16::MAX as i32) as u16,
        data: Arc::new(bytes),
    });
}

#[unsafe(no_mangle)]
extern "system" fn Java_app_voxlan_Phone_filming<'l>(_: JNIEnv<'l>, _: JClass<'l>, rate: jint) {
    camera::RATE_NOW.store(rate.max(0) as u32, Relaxed);
}

#[unsafe(no_mangle)]
extern "system" fn Java_app_voxlan_Phone_failed<'l>(mut env: JNIEnv<'l>, _: JClass<'l>, camera: jboolean, why: JString<'l>) {
    let Ok(why) = env.get_string(&why).map(String::from) else { return };
    let fail =
        if camera != 0 { CAMERA.lock().unwrap().as_ref().map(|(_, fail)| fail.clone()) } else { MIC.lock().unwrap().as_ref().map(|(_, fail)| fail.clone()) };
    if let Some(fail) = fail {
        fail(why);
    }
}
