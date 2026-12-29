//! What only computers have: a shortcut that works while another app is in front, starting along
//! with the computer, and updating.

use crate::app::State;
use crate::{news, startup, update};
use rune::{AppHandle, Shortcut, ShortcutError, ShortcutId, Tx};
use rune_kit::ShortcutRecorderState;
use std::path::{Path, PathBuf};

#[derive(Default)]
pub struct Desk {
    /// The shortcut that mutes the phone, if there is one, and the field to change it in.
    pub mute_key: ShortcutRecorderState,
    /// Absent in headless snapshots.
    handle: Option<AppHandle<State>>,
    registered: Option<ShortcutId>,
    /// voxlan starts along with the computer.
    pub starts: bool,
    /// Why that couldn't be changed.
    pub trouble: Option<String>,
    /// What an update would replace, if it can.
    pub place: Option<PathBuf>,
    pub updating: bool,
}

/// Once the app is running.
pub fn settle(s: &mut State, handle: AppHandle<State>) {
    // Both may have to wait for the system.
    let to = handle.clone();
    std::thread::spawn(move || {
        startup::refresh();
        update::tidy();
        let (on, place) = (startup::on(), update::place());
        to.update(move |s, _| (s.desk.starts, s.desk.place) = (on, place));
    });
    s.desk.handle = Some(handle);
    let saved = s.engine.as_ref().and_then(|e| e.mute_key()).and_then(|k| k.parse::<Shortcut>().ok());
    if let Some(key) = saved {
        let taken = register(s, Some(&key));
        s.desk.mute_key = ShortcutRecorderState::new(Some(key));
        if let Err(e) = taken {
            eprintln!("voxlan: no shortcut: {e}");
            s.desk.mute_key.mark_unregistered();
        }
    }
}

/// Gets that version and starts it, or shows where to get it.
pub fn update(s: &mut State, version: String, tx: &mut Tx) {
    let (Some(handle), Some(place)) = (s.desk.handle.clone(), s.desk.place.clone()) else {
        let _ = tx.open_url(news::GET);
        return;
    };
    if std::mem::replace(&mut s.desk.updating, true) {
        return;
    }
    std::thread::spawn(move || {
        let done = update::install(&place, &version);
        if done == Ok(true) {
            return restart(&handle, &place);
        }
        handle.update(move |s, _| {
            s.desk.updating = false;
            if let Err(why) = done {
                // The button leads to the download page from here on.
                s.desk.place = None;
                s.settings = false;
                s.run(|e| e.complain(format!("Couldn't update: {why}. Press Get to download it yourself.")));
            }
        });
    });
}

#[cfg(target_os = "linux")]
fn restart(handle: &AppHandle<State>, place: &Path) {
    let _ = update::start_after(place);
    handle.quit();
}

#[cfg(not(target_os = "linux"))]
fn restart(handle: &AppHandle<State>, _: &Path) {
    handle.relaunch();
}

pub fn toggle_starts(s: &mut State) {
    let Some(handle) = s.desk.handle.clone() else { return };
    s.desk.starts ^= true;
    let wanted = s.desk.starts;
    std::thread::spawn(move || {
        let trouble = startup::set(wanted).err();
        let on = startup::on();
        handle.update(move |s, _| (s.desk.starts, s.desk.trouble) = (on, trouble));
    });
}

/// `None` is no shortcut at all.
pub fn set_mute_key(s: &mut State, key: Option<&Shortcut>, _: &mut Tx) -> Result<(), ShortcutError> {
    register(s, key)?;
    s.run(|e| e.set_mute_key(key.map(|k| k.to_string())));
    Ok(())
}

/// Takes the new one before letting go of the old, which stays if that fails.
fn register(s: &mut State, key: Option<&Shortcut>) -> Result<(), ShortcutError> {
    let handle = s.desk.handle.as_ref().ok_or(ShortcutError::NotRunning)?;
    let mute = |s: &mut State, _: &mut Tx| s.run(|e| e.toggle_mute());
    let new = key.map(|k| handle.register_shortcut_named(k.clone(), format!("mute-{k}"), "Mute the phone", mute)).transpose()?;
    if let Some(old) = std::mem::replace(&mut s.desk.registered, new) {
        let _ = handle.unregister_shortcut(old);
    }
    Ok(())
}
