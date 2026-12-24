//! Adds voxlan's own microphone on Linux. The sound server does it by itself when asked, without
//! a password, and forgets about it at logout. PipeWire and PulseAudio both listen to `pactl`.

use std::process::Command;

/// What's played into this end comes out of the microphone.
pub const ID: &str = "voxlan";
const MIC: &str = "voxlan_mic";

pub fn is_ours(id: &str, _name: &str) -> bool {
    id == ID
}

pub fn install() -> Result<bool, String> {
    let defaults = [("get-default-sink", "set-default-sink"), ("get-default-source", "set-default-source")].map(|(get, set)| (get, set, pactl(&[get])));
    let there = |kind: &str, name: &str| pactl(&["list", "short", kind]).map(|l| l.lines().any(|l| l.split('\t').nth(1) == Some(name)));
    if !there("sinks", ID)? {
        let sink = format!("sink_name={ID}");
        pactl(&["load-module", "module-null-sink", &sink, "rate=48000", "channels=2", "sink_properties=device.description=voxlan"])?;
    }
    if !there("sources", MIC)? {
        let (from, to) = (format!("master={ID}.monitor"), format!("source_name={MIC}"));
        pactl(&["load-module", "module-remap-source", &from, &to, "source_properties=device.description=voxlan"])?;
    }
    // Some switch to whatever came last. Nobody wants their music in there.
    for (get, set, was) in defaults {
        if let (Ok(was), Ok(now)) = (was, pactl(&[get]))
            && was != now
            && now.contains(ID)
        {
            // Fails if that was only a stand-in for having none.
            let _ = pactl(&[set, was.trim()]);
        }
    }
    Ok(true)
}

fn pactl(args: &[&str]) -> Result<String, String> {
    let ran = Command::new("pactl").env("LC_ALL", "C").args(args).output().map_err(|_| "pactl is missing. It's in the package pulseaudio-utils")?;
    if ran.status.success() { Ok(String::from_utf8_lossy(&ran.stdout).into_owned()) } else { Err(String::from_utf8_lossy(&ran.stderr).trim().to_owned()) }
}
