use std::env::var;
use std::process::Command;

fn main() {
    println!("cargo::rerun-if-changed=driver/voxlan.c");
    println!("cargo::rerun-if-changed=driver/windows/camera.cpp");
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

    // So does the webcam, once for each kind of program that may load it.
    #[cfg(windows)]
    for (target, name) in [("x86_64-pc-windows-msvc", "camera64"), ("i686-pc-windows-msvc", "camera32")] {
        let out = var("OUT_DIR").unwrap();
        let built = cc::windows_registry::find_tool(target, "cl.exe")
            .expect("Visual Studio's C++ tools")
            .to_command()
            .args(["/nologo", "/O1", "/MT", "/GS-", "/EHs-c-", "/GR-", "/W3", "/LD", "driver/windows/camera.cpp"])
            .arg(format!("/Fo{out}/{name}.obj"))
            .arg(format!("/Fe{out}/{name}.dll"))
            .args(["/link", "/DEF:driver/windows/camera.def", "/OPT:REF", "/OPT:ICF", "strmiids.lib", "ole32.lib"])
            .status();
        assert!(built.is_ok_and(|s| s.success()), "couldn't build the webcam");
    }
}
