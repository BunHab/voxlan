//! Whether there's a newer voxlan. GitHub answers a link to the latest release with where that
//! is, which has its version in it, so that's all this asks for.

pub const LATEST: &str = "https://github.com/BunHab/voxlan/releases/latest";
/// Where to get it. Android can install the file right from the browser.
pub const GET: &str = if cfg!(target_os = "android") { "https://github.com/BunHab/voxlan/releases/latest/download/voxlan.apk" } else { LATEST };

/// The version to get, if it isn't this one. Waits for the network, and fails without one.
pub fn newer() -> Result<Option<String>, String> {
    let page = page()?;
    let (_, tag) = page.rsplit_once("/releases/tag/").ok_or("no release there")?;
    Ok(beats(tag, env!("CARGO_PKG_VERSION")).then(|| tag.trim_start_matches('v').to_owned()))
}

fn beats(tag: &str, ours: &str) -> bool {
    let numbers = |v: &str| v.trim_start_matches('v').split('.').map(|n| n.parse().ok()).collect::<Option<Vec<u32>>>();
    numbers(tag).is_some_and(|theirs| Some(theirs) > numbers(ours))
}

#[cfg(any(windows, target_os = "linux"))]
fn page() -> Result<String, String> {
    let nowhere = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let ran = crate::link::usb::tool("curl")
        .args(["-sS", "--proto", "=https", "--max-time", "30", "-o", nowhere, "-w", "%{redirect_url}", LATEST])
        .output()
        .map_err(|e| format!("curl: {e}"))?;
    if ran.status.success() { Ok(String::from_utf8_lossy(&ran.stdout).into_owned()) } else { Err(String::from_utf8_lossy(&ran.stderr).trim().to_owned()) }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
fn page() -> Result<String, String> {
    use objc2_foundation::{NSData, NSError, NSString, NSURL, NSURLResponse, NSURLSession};
    let (to, answer) = std::sync::mpsc::channel();
    let done = block2::RcBlock::new(move |_: *mut NSData, response: *mut NSURLResponse, _: *mut NSError| {
        // SAFETY: either nothing or a live object, for as long as this runs.
        let url = unsafe { response.as_ref() }.and_then(|r| r.URL()).and_then(|u| u.absoluteString());
        let _ = to.send(url.map(|u| u.to_string()));
    });
    let url = NSURL::URLWithString(&NSString::from_str(LATEST)).ok_or("bad address")?;
    // SAFETY: the block owns all it uses, and that may go to another thread.
    unsafe { NSURLSession::sharedSession().dataTaskWithURL_completionHandler(&url, &done) }.resume();
    answer.recv_timeout(std::time::Duration::from_secs(60)).ok().flatten().ok_or("no answer".into())
}

#[cfg(target_os = "android")]
fn page() -> Result<String, String> {
    crate::android::leads_to(LATEST)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_later_versions_are_news() {
        assert!(beats("v1.1.0", "1.0.0") && beats("v1.0.10", "1.0.9") && beats("v2.0.0", "1.9.9"));
        assert!(!beats("v1.0.0", "1.0.0") && !beats("v0.9.0", "1.0.0"));
        assert!(!beats("nightly", "1.0.0") && !beats("", "1.0.0"));
    }
}
