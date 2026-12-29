//! Starting along with the computer, for those who want that. The system keeps track of it, so
//! turning it off over there works as well.

/// Leaves the window closed. There's the tray to open it with.
pub const HIDDEN: &str = "--hidden";

/// Not after an update though, as someone was just looking at it.
pub fn hidden() -> bool {
    std::env::var_os("RUNE_RELAUNCH_AFTER").is_none() && std::env::args().any(|a| a == HIDDEN)
}

/// voxlan may have been moved or updated since it was turned on.
pub fn refresh() {
    if on() {
        let _ = set(true);
    }
}

#[cfg(not(target_os = "macos"))]
fn item() -> rune::LoginItemOptions {
    rune::LoginItemOptions::new().app_id("app.voxlan").display_name("voxlan").arg(HIDDEN)
}

#[cfg(not(target_os = "macos"))]
pub fn on() -> bool {
    rune::login_item::status_with(&item()).is_enabled()
}

#[cfg(not(target_os = "macos"))]
pub fn set(on: bool) -> Result<(), String> {
    match rune::login_item::set_enabled_with(on, &item()) {
        Ok(rune::LoginItemStatus::RequiresApproval) => Err("Windows has it turned off. Turn voxlan on under Startup apps in the Task Manager.".into()),
        Ok(_) => Ok(()),
        Err(e) => Err(format!("That didn't work: {e}.")),
    }
}

/// Apple's own way can't tell an app to leave its window closed, and this one works without a
/// paid account too.
#[cfg(target_os = "macos")]
fn agent() -> Option<std::path::PathBuf> {
    std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join("Library/LaunchAgents/app.voxlan.plist"))
}

#[cfg(target_os = "macos")]
pub fn on() -> bool {
    agent().is_some_and(|a| a.is_file())
}

#[cfg(target_os = "macos")]
pub fn set(on: bool) -> Result<(), String> {
    let write = || {
        let agent = agent().ok_or(std::io::ErrorKind::NotFound)?;
        if !on {
            return std::fs::remove_file(agent);
        }
        let exe = std::env::current_exe()?;
        // Where macOS runs downloads from until they're moved. It's another place every time.
        if exe.components().any(|c| c.as_os_str() == "AppTranslocation") {
            return Err(std::io::Error::other("move voxlan to your Applications first"));
        }
        std::fs::create_dir_all(agent.parent().unwrap_or(&agent))?;
        std::fs::write(&agent, plist(&exe.to_string_lossy()))
    };
    write().map_err(|e| format!("That didn't work: {e}."))
}

#[cfg(target_os = "macos")]
fn plist(exe: &str) -> String {
    let exe = exe.replace('&', "&amp;").replace('<', "&lt;");
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>app.voxlan</string>
    <key>AssociatedBundleIdentifiers</key>
    <string>app.voxlan</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>{HIDDEN}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>ProcessType</key>
    <string>Interactive</string>
</dict>
</plist>
"#
    )
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    #[test]
    fn the_agent_is_one_macos_understands() {
        let file = std::env::temp_dir().join(format!("voxlan-agent-{}.plist", std::process::id()));
        std::fs::write(&file, super::plist("/Applications/Bits & <Bobs>/voxlan")).unwrap();
        let read = std::process::Command::new("plutil").args(["-extract", "ProgramArguments.0", "raw", "-o", "-"]).arg(&file).output().unwrap();
        std::fs::remove_file(&file).unwrap();
        assert_eq!(String::from_utf8_lossy(&read.stdout).trim(), "/Applications/Bits & <Bobs>/voxlan");
    }
}
