//! A phone on a USB cable.
//!
//! Android's own tool for that, adb, can make a port of this computer show up on the phone. From
//! there on it's a connection like any other, see [`super::discovery::cable`]. adb is a program
//! of its own that keeps running and takes orders on a local port, so that's all this does.

use super::{CABLE_PORT, Cable, Notify};
use crate::store;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const ADB_PORT: u16 = 5037;

struct Shared {
    /// Where adb listens.
    adb: SocketAddr,
    port: u16,
    state: Mutex<Cable>,
    line: Mutex<Option<TcpStream>>,
    /// It wasn't running before, so it doesn't have to afterwards.
    ours: AtomicBool,
    stop: AtomicBool,
    notify: Notify,
}

/// Keeps `port` reachable from phones on a cable until dropped.
pub struct Usb(Arc<Shared>);

impl Usb {
    pub fn start(port: u16, notify: Notify) -> Usb {
        Usb::through((Ipv4Addr::LOCALHOST, ADB_PORT).into(), port, notify)
    }

    fn through(adb: SocketAddr, port: u16, notify: Notify) -> Usb {
        let shared = Arc::new(Shared {
            adb,
            port,
            state: Mutex::new(Cable::Waiting),
            line: Mutex::default(),
            ours: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            notify,
        });
        let s = shared.clone();
        std::thread::Builder::new().name("voxlan-usb".into()).spawn(move || s.run()).expect("thread");
        Usb(shared)
    }

    pub fn state(&self) -> Cable {
        self.0.state.lock().unwrap().clone()
    }
}

impl Drop for Usb {
    fn drop(&mut self) {
        self.0.stop.store(true, Relaxed);
        if let Some(l) = &*self.0.line.lock().unwrap() {
            let _ = l.shutdown(Shutdown::Both);
        }
        if self.0.ours.load(Relaxed) {
            let _ = ask(self.0.adb, &["host:kill"]);
        }
    }
}

impl Shared {
    fn set(&self, now: Cable) {
        if std::mem::replace(&mut *self.state.lock().unwrap(), now.clone()) != now {
            (self.notify)();
        }
    }

    fn run(&self) {
        while !self.stop.load(Relaxed) {
            if let Err(e) = self.watch() {
                if self.stop.load(Relaxed) {
                    return;
                }
                self.set(match self.wake() {
                    Ok(()) => Cable::Waiting,
                    Err(why) => Cable::Trouble(why),
                });
                eprintln!("voxlan: adb: {e}");
                std::thread::sleep(Duration::from_secs(2));
            }
        }
    }

    /// Gets a list of phones every time one comes or goes, for as long as adb is there.
    fn watch(&self) -> io::Result<()> {
        let mut line = ask(self.adb, &["host:track-devices"])?;
        line.set_read_timeout(None)?;
        *self.line.lock().unwrap() = Some(line.try_clone()?);
        let mut ready: Vec<String> = vec![];
        while !self.stop.load(Relaxed) {
            let list = read_text(&mut line)?;
            let plugged: Vec<(&str, &str)> = list.lines().filter_map(|l| l.split_once('\t')).filter(|(id, _)| wired(id)).collect();
            ready.retain(|id| plugged.contains(&(id.as_str(), "device")));
            for (id, _) in plugged.iter().filter(|(id, state)| *state == "device" && !ready.iter().any(|r| r == id)).collect::<Vec<_>>() {
                let (to, pass) = (format!("host:transport:{id}"), format!("reverse:forward:tcp:{CABLE_PORT};tcp:{}", self.port));
                match ask(self.adb, &[&to, &pass]).and_then(|mut l| okay(&mut l)) {
                    Ok(()) => ready.push(id.to_string()),
                    Err(e) => eprintln!("voxlan: adb: {e}"),
                }
            }
            self.set(if !ready.is_empty() {
                Cable::Ready
            } else if plugged.iter().any(|(_, state)| *state == "unauthorized") {
                Cable::Locked
            } else {
                Cable::Waiting
            });
        }
        Ok(())
    }

    /// Starts adb, and fetches it first if need be.
    fn wake(&self) -> Result<(), String> {
        if TcpStream::connect_timeout(&self.adb, Duration::from_millis(500)).is_ok() {
            return Ok(());
        }
        let adb = match find() {
            Some(a) => a,
            None => {
                self.set(Cable::Fetching);
                fetch()?
            }
        };
        run(Command::new(adb).arg("start-server"))?;
        self.ours.store(true, Relaxed);
        // Turned off while that was going on.
        if self.stop.load(Relaxed) {
            let _ = ask(self.adb, &["host:kill"]);
        }
        Ok(())
    }
}

/// adb does Wi-Fi as well, which would only be a detour.
fn wired(id: &str) -> bool {
    !id.contains(':') && !id.starts_with("adb-")
}

/// Sends orders over one connection, each once the last was understood.
fn ask(adb: SocketAddr, orders: &[&str]) -> io::Result<TcpStream> {
    let mut s = TcpStream::connect_timeout(&adb, Duration::from_millis(500))?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    for o in orders {
        s.write_all(format!("{:04x}{o}", o.len()).as_bytes())?;
        okay(&mut s)?;
    }
    Ok(s)
}

fn okay(s: &mut TcpStream) -> io::Result<()> {
    let mut said = [0; 4];
    s.read_exact(&mut said)?;
    match &said {
        b"OKAY" => Ok(()),
        _ => Err(io::Error::other(read_text(s)?)),
    }
}

/// Four hex digits say how long it is.
fn read_text(s: &mut TcpStream) -> io::Result<String> {
    let mut len = [0; 4];
    s.read_exact(&mut len)?;
    let len = std::str::from_utf8(&len).ok().and_then(|l| usize::from_str_radix(l, 16).ok()).ok_or(io::ErrorKind::InvalidData)?;
    let mut text = vec![0; len];
    s.read_exact(&mut text)?;
    Ok(String::from_utf8_lossy(&text).into_owned())
}

const ADB: &str = if cfg!(windows) { "adb.exe" } else { "adb" };

fn find() -> Option<PathBuf> {
    let env = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let path = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect::<Vec<_>>()).unwrap_or_default();
    let tools = [
        store::data_dir(),
        env("ANDROID_HOME"),
        env("LOCALAPPDATA").map(|d| d.join("Android/Sdk")),
        env("HOME").map(|d| d.join("Library/Android/sdk")),
        env("HOME").map(|d| d.join("Android/Sdk")),
    ];
    let tools = tools.into_iter().flatten().map(|d| d.join("platform-tools"));
    tools.chain(path).map(|d| d.join(ADB)).find(|f| f.is_file())
}

/// Gets adb from Google. curl and tar come with Windows and macOS.
fn fetch() -> Result<PathBuf, String> {
    let dir = store::data_dir().ok_or("there's no place to keep adb")?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let system = if cfg!(windows) {
        "windows"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else {
        "linux"
    };
    let zip = dir.join("platform-tools.zip");
    let url = format!("https://dl.google.com/android/repository/platform-tools-latest-{system}.zip");
    let got = run(tool("curl").args(["-fsSL", "--proto", "=https", "--max-time", "300", "-o"]).arg(&zip).arg(url)).and_then(|_| unpack(&zip, &dir));
    let _ = std::fs::remove_file(&zip);
    let hint = if cfg!(target_os = "linux") { ". Install the adb package instead" } else { ". Is this computer online?" };
    got.map_err(|e| format!("Couldn't get what USB needs: {e}{hint}"))?;
    Some(dir.join("platform-tools").join(ADB)).filter(|a| a.is_file()).ok_or("The download for USB didn't have adb in it.".into())
}

/// Leaves out what's for flashing phones and such.
fn unpack(zip: &Path, dir: &Path) -> Result<(), String> {
    const REST: [&str; 7] = ["*fastboot*", "*sqlite3*", "*etc1tool*", "*hprof*", "*mke2fs*", "*make_f2fs*", "*dmtracedump*"];
    if cfg!(target_os = "linux") {
        return run(Command::new("unzip").arg("-qo").arg(zip).arg("-d").arg(dir).arg("-x").args(REST));
    }
    let mut tar = tool("tar");
    run(tar.args(REST.iter().flat_map(|r| ["--exclude", r])).arg("-xf").arg(zip).arg("-C").arg(dir))
}

/// Windows' own, not one that came with something else and can't do as much.
pub fn tool(name: &str) -> Command {
    let mut c = match std::env::var_os("SystemRoot") {
        Some(root) if cfg!(windows) => Command::new(PathBuf::from(root).join("System32").join(format!("{name}.exe"))),
        _ => Command::new(name),
    };
    quietly(&mut c);
    c
}

/// No console window popping up.
pub fn quietly(c: &mut Command) {
    #[cfg(windows)]
    std::os::windows::process::CommandExt::creation_flags(c, 0x0800_0000);
    c.stdin(Stdio::null());
}

fn run(c: &mut Command) -> Result<(), String> {
    quietly(c);
    c.stdout(Stdio::null()).stderr(Stdio::null());
    let name = Path::new(c.get_program()).file_stem().unwrap_or_default().to_string_lossy().into_owned();
    match c.status() {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!("{name} stopped with {s}")),
        Err(e) => Err(format!("{name}: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::mpsc;

    #[test]
    fn phones_get_the_port_once_they_let_us_in() {
        let adb = TcpListener::bind("127.0.0.1:0").unwrap();
        let at = adb.local_addr().unwrap();
        let (tx, asked) = mpsc::channel();
        let (plug, plugged) = mpsc::channel::<&str>();
        std::thread::spawn(move || {
            let (mut track, _) = adb.accept().unwrap();
            assert_eq!(read_text(&mut track).unwrap(), "host:track-devices");
            track.write_all(b"OKAY").unwrap();
            for list in plugged {
                track.write_all(format!("{:04x}{list}", list.len()).as_bytes()).unwrap();
                if list.contains("\tdevice") {
                    let (mut s, _) = adb.accept().unwrap();
                    for _ in 0..2 {
                        tx.send(read_text(&mut s).unwrap()).unwrap();
                        s.write_all(b"OKAY").unwrap();
                    }
                    s.write_all(b"OKAY").unwrap();
                }
            }
        });
        let (rang, rings) = mpsc::channel();
        let usb = Usb::through(at, 5555, Arc::new(move || rang.send(()).unwrap_or(())));
        let next = || {
            rings.recv_timeout(Duration::from_secs(5)).unwrap();
            usb.state()
        };
        plug.send("192.168.1.9:5555\toffline\nABC\tunauthorized\n").unwrap();
        assert_eq!(next(), Cable::Locked);
        plug.send("ABC\tdevice\n").unwrap();
        assert_eq!(next(), Cable::Ready);
        assert_eq!(asked.recv().unwrap(), "host:transport:ABC");
        assert_eq!(asked.recv().unwrap(), format!("reverse:forward:tcp:{CABLE_PORT};tcp:5555"));
        plug.send("").unwrap();
        assert_eq!(next(), Cable::Waiting);
    }
}
