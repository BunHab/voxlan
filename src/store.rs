//! What survives a restart: this device's key, who it trusts, and a few preferences.

use crate::link::Tuning;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// Set by the Android host before the app starts; everywhere else it is derived from the env.
pub static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();
pub static DEVICE_NAME: OnceLock<String> = OnceLock::new();

#[derive(Clone, Serialize, Deserialize)]
pub struct Trusted {
    #[serde(with = "hex32")]
    pub key: [u8; 32],
    pub name: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    #[serde(with = "hex32")]
    pub secret: [u8; 32],
    #[serde(with = "hex32")]
    pub public: [u8; 32],
    pub trusted: Vec<Trusted>,
    /// `Some(true)` sends, `Some(false)` receives, `None` picks by platform.
    pub sends: Option<bool>,
    /// Output device id. `None` looks for a virtual cable.
    pub output: Option<String>,
    #[serde(flatten)]
    pub tuning: Tuning,
    /// Seconds a phone stays open without a computer. Zero is forever.
    pub patience: u32,
    /// Other apps hear nothing while the sound is being tested.
    pub mute_tests: bool,
    /// Look for phones on a USB cable too.
    pub usb: bool,
    /// The shortcut that mutes the phone, such as "ctrl+shift+m".
    pub mute_key: Option<String>,
    /// Look for a newer voxlan once a day.
    pub news: bool,
}

impl Default for Settings {
    fn default() -> Self {
        let (secret, public) = crate::link::secure::keypair();
        Settings {
            secret,
            public,
            trusted: vec![],
            sends: None,
            output: None,
            tuning: Tuning::default(),
            patience: 30,
            mute_tests: true,
            usb: false,
            mute_key: None,
            news: true,
        }
    }
}

impl Settings {
    /// `None` is forever.
    pub fn patience(&self) -> Option<Duration> {
        (self.patience > 0).then(|| Duration::from_secs(self.patience.into()))
    }
}

/// Settings behind a lock, written back on every change.
#[derive(Clone)]
pub struct Store {
    inner: Arc<Mutex<Settings>>,
    path: Option<PathBuf>,
}

impl Store {
    pub fn open() -> Store {
        let path = data_dir().map(|d| d.join("settings.json"));
        let found = path.as_ref().and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice(&b).ok());
        let store = Store { inner: Arc::new(Mutex::new(found.clone().unwrap_or_default())), path };
        if found.is_none() {
            store.save(&store.get());
        }
        store
    }

    /// Never touches disk. For tests and headless snapshots.
    pub fn in_memory() -> Store {
        Store { inner: Arc::default(), path: None }
    }

    pub fn get(&self) -> Settings {
        self.inner.lock().unwrap().clone()
    }

    pub fn update(&self, f: impl FnOnce(&mut Settings)) {
        let mut s = self.inner.lock().unwrap();
        f(&mut s);
        self.save(&s);
    }

    pub fn trusts(&self, key: &[u8; 32]) -> bool {
        self.inner.lock().unwrap().trusted.iter().any(|t| &t.key == key)
    }

    pub fn trust(&self, key: [u8; 32], name: &str) {
        self.update(|s| {
            s.trusted.retain(|t| t.key != key);
            s.trusted.push(Trusted { key, name: name.to_owned() });
        });
    }

    fn save(&self, s: &Settings) {
        let Some(path) = &self.path else { return };
        if let Err(e) = write_private(path, &serde_json::to_vec_pretty(s).unwrap()) {
            eprintln!("voxlan: couldn't save {}: {e}", path.display());
        }
    }
}

/// The file holds the device's private key, so nobody else on the machine gets to read it.
fn write_private(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    opts.open(&tmp)?.write_all(bytes)?;
    std::fs::rename(tmp, path)
}

pub fn data_dir() -> Option<PathBuf> {
    if let Some(d) = DATA_DIR.get() {
        return Some(d.clone());
    }
    let env = |k| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    // Lets two copies run side by side on one machine.
    if let Some(d) = env("VOXLAN_HOME") {
        return Some(d);
    }
    let base = if cfg!(windows) {
        env("APPDATA")
    } else if cfg!(any(target_os = "macos", target_os = "ios")) {
        env("HOME").map(|h| h.join("Library/Application Support"))
    } else {
        env("XDG_CONFIG_HOME").or_else(|| env("HOME").map(|h| h.join(".config")))
    };
    base.map(|b| b.join("voxlan"))
}

pub fn device_name() -> String {
    if let Some(n) = DEVICE_NAME.get() {
        return n.clone();
    }
    #[cfg(windows)]
    let name = std::env::var("COMPUTERNAME").ok();
    #[cfg(unix)]
    let name = {
        let mut buf = [0u8; 256];
        // SAFETY: the buffer is writable for the length passed.
        let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len() - 1) } == 0;
        let end = buf.iter().position(|b| *b == 0).unwrap_or(0);
        ok.then(|| String::from_utf8_lossy(&buf[..end]).trim_end_matches(".local").to_owned())
    };
    clean_name(&name.unwrap_or_default())
}

/// Names come off the network, so keep them short and printable.
pub fn clean_name(raw: &str) -> String {
    let s: String = raw.chars().filter(|c| !c.is_control()).take(40).collect();
    let s = s.trim();
    if s.is_empty() { "Unnamed device".into() } else { s.into() }
}

mod hex32 {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(v: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&v.iter().map(|b| format!("{b:02x}")).collect::<String>())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u8; 32], D::Error> {
        let s = String::deserialize(d)?;
        let mut out = [0; 32];
        if s.len() != 64 || !s.is_ascii() {
            return Err(D::Error::custom("expected 64 hex digits"));
        }
        for (i, b) in out.iter_mut().enumerate() {
            *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).map_err(D::Error::custom)?;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_from_older_versions_still_open() {
        let old = Settings { patience: 0, ..Default::default() };
        let mut json = serde_json::to_value(&old).unwrap();
        let fields = json.as_object_mut().unwrap();
        fields.remove("denoise");
        fields.insert("gain_db".into(), 3.into());
        fields.insert("boost_db".into(), 6.into());
        let new: Settings = serde_json::from_value(json).unwrap();
        assert_eq!((new.secret, new.patience), (old.secret, 0));
        assert_eq!(new.tuning, Tuning { boost_db: 6, ..Default::default() });
    }
}
