//! What only computers have: a shortcut that works while another app is in front.

use crate::app::State;
use rune::{AppHandle, Shortcut, ShortcutError, ShortcutId, Tx};
use rune_kit::ShortcutRecorderState;

#[derive(Default)]
pub struct Desk {
    /// The shortcut that mutes the phone, if there is one, and the field to change it in.
    pub mute_key: ShortcutRecorderState,
    /// Absent in headless snapshots.
    handle: Option<AppHandle<State>>,
    registered: Option<ShortcutId>,
}

/// Once the app is running.
pub fn settle(s: &mut State, handle: AppHandle<State>) {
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
