//! Putting a newer voxlan in the place of this one, once someone presses the button.
//!
//! It comes from the same page people would get it from. Before it replaces anything it has to
//! start and say that it's the version it should be, so half a download can't break voxlan.

use crate::link::usb::{quietly, tool};
use std::path::{Path, PathBuf};
use std::process::Command;

/// What voxlan answers when it's asked for its version, see `main`.
pub fn version() -> String {
    format!("voxlan {}", env!("CARGO_PKG_VERSION"))
}

fn fetch(version: &str, file: &str, to: &Path) -> Result<(), String> {
    let url = format!("https://github.com/BunHab/voxlan/releases/download/v{version}/{file}");
    // Gives up when nothing has come in for a while, however long all of it takes.
    let ran = tool("curl")
        .args(["-fsSL", "--proto", "=https", "--proto-redir", "=https", "--connect-timeout", "20", "--speed-time", "30", "--speed-limit", "1000", "-o"])
        .arg(to)
        .arg(url)
        .output();
    succeeded("curl", ran)
}

fn succeeded(name: &str, ran: std::io::Result<std::process::Output>) -> Result<(), String> {
    match ran {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(format!("{name}: {}", String::from_utf8_lossy(&o.stderr).trim())),
        Err(e) => Err(format!("{name}: {e}")),
    }
}

/// Whether that program runs here and is that version.
pub fn check(program: &Path, version: &str) -> Result<(), String> {
    let mut c = Command::new(program);
    quietly(&mut c);
    let said = c.arg("--version").output().map_err(|e| e.to_string())?;
    let said = String::from_utf8_lossy(&said.stdout).trim().to_owned();
    if said == format!("voxlan {version}") { Ok(()) } else { Err(format!("got {said:?} instead of {version}")) }
}

/// Puts `new` where `at` is, or leaves everything as it was. Works while `at` is running.
#[cfg(any(windows, target_os = "macos"))]
fn swap(at: &Path, new: &Path, old: &Path) -> Result<(), String> {
    std::fs::rename(at, old).map_err(|e| e.to_string())?;
    std::fs::rename(new, at).map_err(|e| {
        let _ = std::fs::rename(old, at);
        e.to_string()
    })
}

/// What there is to replace. `None` if it's not from the download page, or in a place where it
/// can't be replaced.
#[cfg(windows)]
pub fn place() -> Option<PathBuf> {
    std::env::current_exe().ok().filter(|_| cfg!(not(debug_assertions)))
}

/// `Ok(false)` if whoever is sitting there changed their mind.
#[cfg(windows)]
pub fn install(at: &Path, version: &str) -> Result<bool, String> {
    let new = at.with_extension("new.exe");
    let old = at.with_extension("old.exe");
    let _ = std::fs::remove_file(&old);
    let done = fetch(version, "voxlan.exe", &new).and_then(|()| check(&new, version)).and_then(|()| swap(at, &new, &old));
    let _ = std::fs::remove_file(new);
    done.map(|()| true)
}

/// Windows doesn't delete programs while they run, so the next one does that.
#[cfg(windows)]
pub fn tidy() {
    if let Some(at) = place() {
        let _ = std::fs::remove_file(at.with_extension("old.exe"));
    }
}

#[cfg(target_os = "macos")]
pub fn place() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let app = exe.ancestors().nth(3)?;
    // Where macOS runs downloads from until they're moved, which can't be written to.
    let moved = !exe.components().any(|c| c.as_os_str() == "AppTranslocation");
    (moved && app.extension().is_some_and(|e| e == "app")).then(|| app.to_owned())
}

#[cfg(target_os = "macos")]
pub fn install(at: &Path, version: &str) -> Result<bool, String> {
    // Next to it, as only then it can be moved in one go.
    let dir = at.with_file_name(".voxlan-update");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).map_err(|e| e.to_string())?;
    let (zip, new) = (dir.join("voxlan.zip"), dir.join("new/voxlan.app"));
    let unpack = || succeeded("ditto", tool("ditto").args(["-x", "-k"]).arg(&zip).arg(dir.join("new")).output());
    let whole = || succeeded("codesign", tool("codesign").args(["--verify", "--deep", "--strict"]).arg(&new).output());
    let done = fetch(version, "voxlan-mac.zip", &zip)
        .and_then(|()| unpack())
        .and_then(|()| whole())
        .and_then(|()| check(&new.join("Contents/MacOS/voxlan"), version))
        .and_then(|()| swap(at, &new, &dir.join("old.app")));
    let _ = std::fs::remove_dir_all(dir);
    done.map(|()| true)
}

/// An AppImage, or what the .deb put there.
#[cfg(target_os = "linux")]
pub fn place() -> Option<PathBuf> {
    if let Some(image) = std::env::var_os("APPIMAGE") {
        return Some(image.into());
    }
    let exe = std::env::current_exe().ok()?;
    let ours = exe.starts_with("/usr") && succeeded("dpkg", tool("dpkg").arg("-S").arg(&exe).output()).is_ok();
    ours.then_some(exe)
}

#[cfg(target_os = "linux")]
pub fn install(at: &Path, version: &str) -> Result<bool, String> {
    use std::os::unix::fs::PermissionsExt;
    if at.starts_with("/usr") {
        // Not in /tmp, where others could swap it before it gets installed.
        let dir = crate::store::data_dir().ok_or("there's no place for it")?;
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let deb = dir.join("voxlan.deb");
        let done = fetch(version, "voxlan-linux.deb", &deb).and_then(|()| {
            let ran = Command::new("pkexec").args(["apt-get", "install", "-y"]).arg(&deb).output();
            // The password prompt was closed.
            if ran.as_ref().is_ok_and(|o| o.status.code() == Some(126)) { Ok(false) } else { succeeded("apt-get", ran).map(|()| true) }
        });
        let _ = std::fs::remove_file(deb);
        return done;
    }
    let new = at.with_extension("new");
    let runs = || std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string());
    let done = fetch(version, "voxlan-linux.AppImage", &new)
        .and_then(|()| runs())
        .and_then(|()| check(&new, version))
        .and_then(|()| std::fs::rename(&new, at).map_err(|e| e.to_string()));
    let _ = std::fs::remove_file(new);
    done.map(|()| true)
}

#[cfg(not(windows))]
pub fn tidy() {}

/// Starts what's at that place once this one has quit.
#[cfg(target_os = "linux")]
pub fn start_after(at: &Path) -> std::io::Result<()> {
    // Rune would look for the program that's running, and that one is gone.
    const WAIT: &str = "for i in $(seq 100); do kill -0 $1 2>/dev/null || break; sleep 0.1; done; exec \"$2\"";
    let mut c = Command::new("sh");
    quietly(&mut c);
    c.args(["-c", WAIT, "sh", &std::process::id().to_string()]).arg(at).spawn().map(drop)
}
