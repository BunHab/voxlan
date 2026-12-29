//! How full this phone is, for the computer to show.

use crate::link::Battery;

/// `None` if there's no telling, or not yet.
#[cfg(target_os = "android")]
pub fn read() -> Option<Battery> {
    crate::android::battery()
}

/// UIKit only says so on the main thread, so this is what it said last.
#[cfg(target_os = "ios")]
pub fn read() -> Option<Battery> {
    use dispatch2::DispatchQueue;
    use objc2_ui_kit::{UIDevice, UIDeviceBatteryState};
    use std::sync::Mutex;
    static LAST: Mutex<Option<Battery>> = Mutex::new(None);
    DispatchQueue::main().exec_async(|| {
        let device = UIDevice::currentDevice(objc2::MainThreadMarker::new().expect("main queue"));
        device.setBatteryMonitoringEnabled(true);
        let (level, state) = (device.batteryLevel(), device.batteryState());
        let charging = state == UIDeviceBatteryState::Charging || state == UIDeviceBatteryState::Full;
        *LAST.lock().unwrap() = (level >= 0.0).then(|| Battery { percent: (level * 100.0).round() as u8, charging });
    });
    *LAST.lock().unwrap()
}

#[cfg(not(any(target_os = "ios", target_os = "android")))]
pub fn read() -> Option<Battery> {
    None
}
