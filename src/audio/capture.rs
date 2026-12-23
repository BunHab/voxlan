//! This device's microphone, as mono 48 kHz samples.

use std::any::Any;
use std::sync::Arc;

pub type OnSamples = Arc<dyn Fn(&[f32]) + Send + Sync>;
/// Things that go wrong after starting, such as a permission refused in a dialog.
pub type OnError = Arc<dyn Fn(String) + Send + Sync>;

/// Records until dropped.
pub struct Mic {
    _backend: Box<dyn Any + Send>,
}

impl Mic {
    pub fn start(push: OnSamples, fail: OnError) -> Result<Mic, String> {
        backend(push, fail).map(|b| Mic { _backend: b })
    }
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
fn backend(push: OnSamples, fail: OnError) -> Result<Box<dyn Any + Send>, String> {
    use crate::link::RATE;
    use rune::{AudioInputConfig, AudioInputStream, MicPermission, Recorder};
    // Without this macOS just records silence.
    if Recorder::permission() == MicPermission::Undetermined {
        Recorder::request_permission(move |p| {
            if p != MicPermission::Granted {
                fail(DENIED.into());
            }
        });
    } else if Recorder::permission() != MicPermission::Granted {
        return Err(DENIED.into());
    }
    let config = AudioInputConfig::new(RATE, 1).on_samples(move |s| push(s));
    Ok(Box::new(AudioInputStream::open(config).map_err(|e| e.to_string())?))
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
const DENIED: &str = "Microphone access is off. Turn it on for voxlan in your system's privacy settings.";

/// iOS keeps an app alive in the background while its voice session runs, and tidies up speech
/// on the way, so the phone goes through that rather than a plain recording.
#[cfg(target_os = "ios")]
fn backend(push: OnSamples, fail: OnError) -> Result<Box<dyn Any + Send>, String> {
    use crate::link::RATE;
    use rune::{Voice, VoiceSpec, VoiceState};
    use std::time::Duration;

    let (voice, mut mic, _speaker) = Voice::open(VoiceSpec::new(RATE, 1)).map_err(|e| e.to_string())?;
    voice.start();
    let voice = Arc::new(voice);
    let watch = Arc::downgrade(&voice);
    std::thread::Builder::new()
        .name("voxlan-mic".into())
        .spawn(move || {
            let mut buf = [0.0; 1920];
            let mut idle = 0;
            while !mic.is_closed() {
                let n = mic.read(&mut buf);
                if n > 0 {
                    idle = 0;
                    push(&buf[..n]);
                } else {
                    idle += 1;
                }
                if idle % 100 == 99
                    && let Some(VoiceState::Failed(e)) = watch.upgrade().map(|v| v.state())
                {
                    return fail(e);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        })
        .map_err(|e| e.to_string())?;
    Ok(Box::new(voice))
}

#[cfg(target_os = "android")]
fn backend(push: OnSamples, fail: OnError) -> Result<Box<dyn Any + Send>, String> {
    crate::android::start_mic(push, fail)?;
    struct Stop;
    impl Drop for Stop {
        fn drop(&mut self) {
            crate::android::stop_mic();
        }
    }
    Ok(Box::new(Stop))
}
