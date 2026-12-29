// No console window next to the app on Windows.
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    #[cfg(not(any(target_os = "ios", target_os = "android")))]
    if std::env::args().nth(1).as_deref() == Some("--version") {
        return println!("{}", voxlan::update::version());
    }
    // Adding the microphone needs an administrator, so voxlan starts itself again as one.
    #[cfg(windows)]
    if std::env::args().nth(1).as_deref() == Some(voxlan::audio::driver::FLAG) {
        std::process::exit(voxlan::audio::driver::add() as i32);
    }
    voxlan::app::start();
}
