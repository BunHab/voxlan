//! Adds voxlan's own microphone to a Mac. The plug-in is built from `driver/` and carried inside
//! the app; macOS wants an administrator to put it where the audio server looks.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};
use std::{fs, io};

/// The device's id, as set in `driver/voxlan.c`.
pub const ID: &str = "app.voxlan.microphone";
const HOME: &str = "/Library/Audio/Plug-Ins/HAL/voxlan.driver";

pub fn is_ours(id: &str, _name: &str) -> bool {
    id == ID
}

/// `Ok(false)` if the password prompt was cancelled.
pub fn install() -> Result<bool, String> {
    let dir = std::env::temp_dir().join(format!("voxlan-microphone-{}", std::process::id()));
    let bundle = dir.join("voxlan.driver");
    let done = unpack(&bundle).map_err(|e| e.to_string()).and_then(|_| ask(&script(&bundle)));
    let _ = fs::remove_dir_all(&dir);
    if !done? {
        return Ok(false);
    }
    // The audio server is restarting, which takes a moment.
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(10) {
        if super::output::devices().iter().any(|d| d.id() == ID) {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(300));
    }
    Err("it's in place, but macOS hasn't picked it up. Try restarting the Mac".into())
}

/// Writes the plug-in bundle to `dir`.
pub fn unpack(dir: &Path) -> io::Result<()> {
    let _ = fs::remove_dir_all(dir);
    let contents = dir.join("Contents");
    fs::create_dir_all(contents.join("MacOS"))?;
    fs::write(contents.join("Info.plist"), include_str!("../../driver/Info.plist"))?;
    fs::write(contents.join("MacOS/voxlan"), include_bytes!(concat!(env!("OUT_DIR"), "/microphone")))?;
    let signed = Command::new("/usr/bin/codesign").args(["--force", "--sign", "-"]).arg(dir).output()?;
    if signed.status.success() { Ok(()) } else { Err(io::Error::other(String::from_utf8_lossy(&signed.stderr).into_owned())) }
}

/// What has to run as root. Restarting the audio server is how it notices new plug-ins; anything
/// playing pauses for a second.
pub fn script(from: &Path) -> String {
    let from = from.display().to_string().replace('\'', r"'\''");
    format!("rm -rf {HOME} && cp -R '{from}' {HOME} && chown -R root:wheel {HOME} && chmod -R u+rwX,go+rX,go-w {HOME} && killall coreaudiod")
}

fn ask(script: &str) -> Result<bool, String> {
    let quoted = script.replace('\\', r"\\").replace('"', r#"\""#);
    let ran = Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(format!(r#"do shell script "{quoted}" with prompt "voxlan wants to add its microphone." with administrator privileges"#))
        .output()
        .map_err(|e| e.to_string())?;
    let said = String::from_utf8_lossy(&ran.stderr);
    if ran.status.success() {
        Ok(true)
    } else if said.contains("-128") {
        Ok(false)
    } else {
        Err(said.trim().to_owned())
    }
}
