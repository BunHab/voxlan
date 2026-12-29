//! The parts Android only offers to Java. The other half is `android/src/app/voxlan/Phone.kt`.

use crate::audio::aaudio;
use crate::audio::capture::{OnError, OnSamples};
use crate::camera::{self, EFFECTS, Format, Look, OnShot, Shot};
use crate::link::{Battery, Lens};
use crate::store;
use jni::objects::{GlobalRef, JByteArray, JClass, JFloatArray, JString, JValue};
use jni::sys::{jboolean, jint, jlong};
use jni::{JNIEnv, JavaVM};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// `Phone` has to be looked up on a Java thread, so it's kept from the first call in.
static PHONE: OnceLock<(JavaVM, GlobalRef)> = OnceLock::new();
static MIC: Mutex<Option<(OnSamples, OnError)>> = Mutex::new(None);
static CAMERA: Mutex<Option<(OnShot, OnError)>> = Mutex::new(None);

pub fn start_mic(push: OnSamples, fail: OnError) -> Result<(), String> {
    *MIC.lock().unwrap() = Some((push, fail));
    call("startMic", "()V", &[])
}

pub fn stop_mic() {
    *MIC.lock().unwrap() = None;
    let _ = call("stopMic", "()V", &[]);
}

pub fn start_camera(front: bool, f: Format, push: OnShot, fail: OnError) -> Result<(), String> {
    *CAMERA.lock().unwrap() = Some((push, fail));
    let [height, quality, rate] = [f.height, f.quality, f.rate].map(|n| JValue::Int(n as i32));
    call("startCamera", "(ZIIIZ)V", &[JValue::Bool(front.into()), height, quality, rate, JValue::Bool(f.video.into())])
}

pub fn stop_camera() {
    *CAMERA.lock().unwrap() = None;
    let _ = call("stopCamera", "()V", &[]);
}

/// Also holds for the next time the camera starts.
pub fn look(l: Look) {
    let _ = java("look", |env, phone| {
        let colors = env.new_float_array(9)?;
        env.set_float_array_region(&colors, 0, EFFECTS[l.effect as usize].1.as_flattened())?;
        let args = [l.zoom.into(), l.brightness.into(), l.focus.into(), l.white.into()].map(JValue::Int);
        let [zoom, brightness, focus, white] = args;
        let args = [zoom, brightness, focus, white, JValue::Bool(l.mirror.into()), JValue::Bool(l.torch.into()), JValue::Object(&colors)];
        env.call_static_method(phone, "look", "(IIIIZZ[F)V", &args).map(drop)
    });
}

/// `None` if the phone doesn't know either.
pub fn battery() -> Option<Battery> {
    let mut said = -1;
    java("battery", |env, phone| {
        said = env.call_static_method(phone, "battery", "()I", &[])?.i()?;
        Ok(())
    })
    .ok()?;
    let percent = said & 0xFF;
    (said >= 0 && percent <= 100).then_some(Battery { percent: percent as u8, charging: said & 0x100 != 0 })
}

/// Where a link sends you on to. Waits for the network.
pub fn leads_to(url: &str) -> Result<String, String> {
    let mut to = String::new();
    java("leadsTo", |env, phone| {
        let url = env.new_string(url)?;
        let said = env.call_static_method(phone, "leadsTo", "(Ljava/lang/String;)Ljava/lang/String;", &[JValue::Object(&url)])?;
        to = env.get_string(&said.l()?.into())?.into();
        Ok(())
    })?;
    Ok(to)
}

/// Quits once nothing has happened for that long. `None` calls it off.
pub fn quit_in(limit: Option<Duration>) {
    let _ = call("quitIn", "(J)V", &[JValue::Long(limit.map_or(-1, |d| d.as_millis() as i64))]);
}

fn call(method: &str, sig: &str, args: &[JValue]) -> Result<(), String> {
    java(method, |env, phone| env.call_static_method(phone, method, sig, args).map(drop))
}

fn java(what: &str, f: impl FnOnce(&mut JNIEnv, &GlobalRef) -> jni::errors::Result<()>) -> Result<(), String> {
    let (vm, phone) = PHONE.get().ok_or("voxlan is still starting")?;
    let mut env = vm.attach_current_thread().map_err(|e| e.to_string())?;
    f(&mut env, phone).map_err(|e| {
        let _ = env.exception_describe();
        let _ = env.exception_clear();
        format!("{what}: {e}")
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
        push(Shot::Jpeg(frame));
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_app_voxlan_Phone_film<'l>(env: JNIEnv<'l>, _: JClass<'l>, data: JByteArray<'l>, key: jboolean, age: jint) {
    let push = CAMERA.lock().unwrap().as_ref().map(|(push, _)| push.clone());
    if let (Some(push), Ok(data)) = (push, env.convert_byte_array(&data)) {
        push(Shot::Video { key: key != 0, age_us: age.max(0) as u32, data });
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_app_voxlan_Phone_asked<'l>(_: JNIEnv<'l>, _: JClass<'l>) -> jint {
    let (bits, fresh) = camera::ASKED.take();
    if fresh { -(bits as jint) } else { bits as jint }
}

#[unsafe(no_mangle)]
extern "system" fn Java_app_voxlan_Phone_filming<'l>(_: JNIEnv<'l>, _: JClass<'l>, rate: jint, out: jint, closest: jint, can: jint) {
    let can = |bit: u8| can >> bit & 1 != 0;
    let small = |n: jint| n.clamp(1, 255) as u8;
    let lens = Lens { rate: small(rate), zoom: (small(out), small(closest)), brightness: can(0), focus: can(1), white: can(2), torch: can(3) };
    *camera::LENS.lock().unwrap() = Some(lens);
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
