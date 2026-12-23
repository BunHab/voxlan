use std::env::var;
use std::process::Command;

fn main() {
    println!("cargo::rerun-if-changed=driver/voxlan.c");
    println!("cargo::rerun-if-changed=assets/icon.ico");

    #[cfg(windows)]
    if let Err(e) = winresource::WindowsResource::new().set_icon("assets/icon.ico").compile() {
        println!("cargo::warning=building without an icon: {e}");
    }

    // The microphone goes inside the app, which installs it when asked to.
    if var("CARGO_CFG_TARGET_OS").unwrap() == "macos" {
        let out = var("OUT_DIR").unwrap() + "/microphone";
        let built = Command::new("xcrun")
            .args(["--sdk", "macosx", "clang", "-O2", "-bundle", "-fvisibility=hidden", "-mmacosx-version-min=11.0"])
            .args(["-arch", "arm64", "-arch", "x86_64", "-framework", "CoreAudio", "-framework", "CoreFoundation"])
            .args(["driver/voxlan.c", "-o", &out])
            .status();
        assert!(built.is_ok_and(|s| s.success()), "couldn't build the microphone driver");
    }
}
