//! The parts Android only offers to Java. The other half is `android/src/app/voxlan/Phone.kt`.

use crate::audio::aaudio;
use crate::audio::capture::{OnError, OnSamples};
use crate::camera::OnJpeg;
use crate::camera::turn::{Plane, upright};
use crate::store;
use jni::objects::{GlobalRef, JByteArray, JByteBuffer, JClass, JFloatArray, JString, JValue, ReleaseMode};
use jni::sys::{jboolean, jint, jlong};
use jni::{JNIEnv, JavaVM};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// `Phone` has to be looked up on a Java thread, so it's kept from the first call in.
static PHONE: OnceLock<(JavaVM, GlobalRef)> = OnceLock::new();
static MIC: Mutex<Option<(OnSamples, OnError)>> = Mutex::new(None);
static CAMERA: Mutex<Option<(OnJpeg, OnError)>> = Mutex::new(None);

pub fn start_mic(push: OnSamples, fail: OnError) -> Result<(), String> {
    *MIC.lock().unwrap() = Some((push, fail));
    call("startMic", "()V", &[])
}

pub fn stop_mic() {
    *MIC.lock().unwrap() = None;
    let _ = call("stopMic", "()V", &[]);
}

pub fn start_camera(front: bool, (height, quality): (u32, u32), push: OnJpeg, fail: OnError) -> Result<(), String> {
    *CAMERA.lock().unwrap() = Some((push, fail));
    call("startCamera", "(ZII)V", &[JValue::Bool(front.into()), JValue::Int(height as i32), JValue::Int(quality as i32)])
}

pub fn stop_camera() {
    *CAMERA.lock().unwrap() = None;
    let _ = call("stopCamera", "()V", &[]);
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
extern "system" fn Java_app_voxlan_Phone_jpeg<'l>(env: JNIEnv<'l>, _: JClass<'l>, frame: JByteArray<'l>) {
    let push = CAMERA.lock().unwrap().as_ref().map(|(push, _)| push.clone());
    if let (Some(push), Ok(frame)) = (push, env.convert_byte_array(&frame)) {
        push(frame);
    }
}

/// See [`upright`]. `size` is the width and height, `steps` the rows and pixels of light and colour.
#[unsafe(no_mangle)]
extern "system" fn Java_app_voxlan_Phone_upright<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    y: JByteBuffer<'l>,
    u: JByteBuffer<'l>,
    v: JByteBuffer<'l>,
    row: jint,
    color_row: jint,
    color_pixel: jint,
    width: jint,
    height: jint,
    degrees: jint,
    out: JByteArray<'l>,
) {
    let plane = |b: &JByteBuffer, row: jint, pixel: jint| {
        let (at, len) = (env.get_direct_buffer_address(b).ok()?, env.get_direct_buffer_capacity(b).ok()?);
        // SAFETY: Kotlin holds on to the image, and so to its buffers, until this returns.
        Some(Plane { data: unsafe { std::slice::from_raw_parts(at, len) }, row: row as usize, pixel: pixel as usize })
    };
    let planes = (plane(&y, row, 1), plane(&u, color_row, color_pixel), plane(&v, color_row, color_pixel));
    let (width, height) = (width as usize, height as usize);
    let (Some(y), Some(u), Some(v)) = planes else { return };
    // SAFETY: only this thread knows the array, and nothing calls into Java while it's borrowed.
    if let Ok(mut out) = unsafe { env.get_array_elements_critical(&out, ReleaseMode::CopyBack) }
        && out.len() >= width * height * 3 / 2
    {
        // SAFETY: i8 and u8 are the same size, and it's as long as it says.
        let out = unsafe { std::slice::from_raw_parts_mut(out.as_mut_ptr().cast(), width * height * 3 / 2) };
        upright([y, u, v], width, height, degrees as usize, out);
    }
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
