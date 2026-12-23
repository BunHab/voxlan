//! Android's low-latency audio input. `AudioRecord` can't get at it from Java, and is some tens
//! of milliseconds slower for it.

use crate::link::RATE;
use std::ffi::c_void;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};

const INPUT: i32 = 1;
const FLOAT: i32 = 2;
const SHARED: i32 = 1;
const LOW_LATENCY: i32 = 12;
const CONTINUE: i32 = 0;

type Raw = *mut c_void;
type OnData = extern "C" fn(Raw, *mut c_void, *mut c_void, i32) -> i32;
type OnError = extern "C" fn(Raw, *mut c_void, i32);

#[link(name = "aaudio")]
unsafe extern "C" {
    fn AAudio_createStreamBuilder(builder: *mut Raw) -> i32;
    fn AAudioStreamBuilder_setDirection(builder: Raw, direction: i32);
    fn AAudioStreamBuilder_setFormat(builder: Raw, format: i32);
    fn AAudioStreamBuilder_setChannelCount(builder: Raw, channels: i32);
    fn AAudioStreamBuilder_setSampleRate(builder: Raw, rate: i32);
    fn AAudioStreamBuilder_setSharingMode(builder: Raw, mode: i32);
    fn AAudioStreamBuilder_setPerformanceMode(builder: Raw, mode: i32);
    fn AAudioStreamBuilder_setDataCallback(builder: Raw, f: OnData, user: *mut c_void);
    fn AAudioStreamBuilder_setErrorCallback(builder: Raw, f: OnError, user: *mut c_void);
    fn AAudioStreamBuilder_openStream(builder: Raw, stream: *mut Raw) -> i32;
    fn AAudioStreamBuilder_delete(builder: Raw) -> i32;
    fn AAudioStream_requestStart(stream: Raw) -> i32;
    fn AAudioStream_requestStop(stream: Raw) -> i32;
    fn AAudioStream_close(stream: Raw) -> i32;
}

/// Records until dropped.
pub struct Stream {
    raw: Raw,
    shared: &'static Shared,
}

/// What Android's threads see. Never freed: older versions can call back once more while closing,
/// and a few bytes per connection are cheaper than that crash.
struct Shared {
    push: fn(&[f32]),
    blocks: AtomicU32,
    dead: AtomicBool,
}

extern "C" fn data(_: Raw, user: *mut c_void, samples: *mut c_void, frames: i32) -> i32 {
    // SAFETY: `user` is never freed, and the samples are ours until we return.
    let (shared, samples) = unsafe { (&*(user as *const Shared), std::slice::from_raw_parts(samples as *const f32, frames.max(0) as usize)) };
    shared.blocks.fetch_add(1, Relaxed);
    (shared.push)(samples);
    CONTINUE
}

extern "C" fn error(_: Raw, user: *mut c_void, _: i32) {
    // SAFETY: as in `data`. Closing it has to wait for another thread.
    unsafe { &*(user as *const Shared) }.dead.store(true, Relaxed);
}

impl Stream {
    pub fn open(push: fn(&[f32])) -> Option<Box<Stream>> {
        let shared: &Shared = Box::leak(Box::new(Shared { push, blocks: AtomicU32::new(0), dead: AtomicBool::new(false) }));
        let user = &raw const *shared as *mut c_void;
        // SAFETY: plain calls in the documented order. The builder is deleted on every path.
        unsafe {
            let mut builder = null_mut();
            if AAudio_createStreamBuilder(&mut builder) != 0 {
                return None;
            }
            AAudioStreamBuilder_setDirection(builder, INPUT);
            AAudioStreamBuilder_setFormat(builder, FLOAT);
            AAudioStreamBuilder_setChannelCount(builder, 1);
            AAudioStreamBuilder_setSampleRate(builder, RATE as i32);
            AAudioStreamBuilder_setSharingMode(builder, SHARED);
            AAudioStreamBuilder_setPerformanceMode(builder, LOW_LATENCY);
            AAudioStreamBuilder_setDataCallback(builder, data, user);
            AAudioStreamBuilder_setErrorCallback(builder, error, user);
            let mut raw = null_mut();
            let opened = AAudioStreamBuilder_openStream(builder, &mut raw);
            AAudioStreamBuilder_delete(builder);
            if opened != 0 {
                return None;
            }
            let stream = Box::new(Stream { raw, shared });
            (AAudioStream_requestStart(raw) == 0).then_some(stream)
        }
    }

    /// Blocks of sound so far, or -1 once it's dead.
    pub fn heard(&self) -> i32 {
        if self.shared.dead.load(Relaxed) { -1 } else { (self.shared.blocks.load(Relaxed) & 0x7fff_ffff) as i32 }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: closed once, and nothing uses it afterwards.
        unsafe {
            AAudioStream_requestStop(self.raw);
            AAudioStream_close(self.raw);
        }
    }
}
