//! A webcam called voxlan for other programs. Linux makes one out of v4l2loopback, a module for
//! its kernel that every distribution has: what goes in at one end is the camera at the other.

use super::yuv::to_yuyv;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

fn device() -> Option<PathBuf> {
    fs::read_dir("/sys/class/video4linux").ok()?.flatten().find_map(|d| {
        let name = fs::read_to_string(d.path().join("name")).ok()?;
        (name.trim() == "voxlan").then(|| PathBuf::from("/dev").join(d.file_name()))
    })
}

pub fn added() -> bool {
    device().is_some()
}

pub fn refresh() {}

/// Now and after every restart. Another program may have the module running already, and newer
/// ones can add a camera to that.
const ADD: &str = "\
echo v4l2loopback > /etc/modules-load.d/voxlan.conf
echo 'options v4l2loopback exclusive_caps=1 card_label=voxlan' > /etc/modprobe.d/voxlan.conf
modprobe v4l2loopback
grep -qx voxlan /sys/class/video4linux/*/name || v4l2loopback-ctl add -n voxlan -x 1";

/// Other programs may have cameras in there too.
const REMOVE: &str = "\
rm -f /etc/modules-load.d/voxlan.conf /etc/modprobe.d/voxlan.conf
if [ $(ls /sys/devices/virtual/video4linux | wc -l) = 1 ]; then modprobe -r v4l2loopback
else v4l2loopback-ctl delete /dev/$(basename $(dirname $(grep -lx voxlan /sys/class/video4linux/*/name))); fi";

pub fn add() -> Result<bool, String> {
    let there = |program: &str| Command::new("sh").args(["-c", program]).output().is_ok_and(|o| o.status.success());
    if !there("PATH=$PATH:/sbin:/usr/sbin modinfo v4l2loopback") {
        return Err("install the package v4l2loopback-dkms first (v4l2loopback on Fedora)".into());
    }
    if !as_root(ADD)? {
        return Ok(false);
    }
    for _ in 0..20 {
        // It takes a moment until we may write to it.
        if device().is_some_and(|d| OpenOptions::new().write(true).open(d).is_ok()) {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err("the camera didn't show up. Restarting the computer may help".into())
}

pub fn remove() -> Result<bool, String> {
    as_root(REMOVE)
}

/// `Ok(false)` if the password prompt was cancelled.
fn as_root(script: &str) -> Result<bool, String> {
    let ran = Command::new("pkexec").args(["sh", "-c", script]).output().map_err(|e| format!("pkexec: {e}"))?;
    match ran.status.code() {
        Some(0) => Ok(true),
        Some(126) => Ok(false),
        _ => Err(String::from_utf8_lossy(&ran.stderr).trim().to_owned()),
    }
}

/// `struct v4l2_format` for plain video, which has more to it than anyone uses here.
#[repr(C, align(8))]
struct Format {
    kind: u32,
    _gap: u32,
    width: u32,
    height: u32,
    pixels: [u8; 4],
    field: u32,
    bytes_per_line: u32,
    size: u32,
    colors: u32,
    _rest: [u32; 43],
}

const SET_FORMAT: libc::c_ulong = 0xC0D0_5605;
const _: () = assert!(size_of::<Format>() == 0xD0);

pub struct Webcam {
    device: File,
    size: (usize, usize),
    packed: Vec<u8>,
}

impl Webcam {
    /// Programs can't pick a size here, so it goes by the phone's.
    pub fn open(longest: u32) -> Result<Webcam, String> {
        let path = device().ok_or("it's gone")?;
        let device = OpenOptions::new().read(true).write(true).custom_flags(libc::O_NONBLOCK).open(path).map_err(|e| e.to_string())?;
        let size = if longest > 1280 { (1920, 1080) } else { (1280, 720) };
        let (width, height) = (size.0 as u32, size.1 as u32);
        const OUTPUT: u32 = 2;
        const PROGRESSIVE: u32 = 1;
        const SRGB: u32 = 8;
        let mut f = Format {
            kind: OUTPUT,
            _gap: 0,
            width,
            height,
            pixels: *b"YUYV",
            field: PROGRESSIVE,
            bytes_per_line: width * 2,
            size: width * height * 2,
            colors: SRGB,
            _rest: [0; 43],
        };
        // SAFETY: the struct is the size the request says and outlives the call.
        if unsafe { libc::ioctl(device.as_raw_fd(), SET_FORMAT as _, &mut f) } != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        // Someone may still be watching in the size of last time.
        Ok(Webcam { device, size: (f.width as usize & !1, f.height as usize & !1), packed: vec![] })
    }

    pub fn wanted(&self) -> Option<(usize, usize)> {
        Some(self.size)
    }

    pub fn show(&mut self, width: usize, _height: usize, nv12: &[u8]) -> Result<(), String> {
        to_yuyv(nv12, width, &mut self.packed);
        match self.device.write_all(&self.packed) {
            Err(e) if e.kind() != ErrorKind::WouldBlock => Err(e.to_string()),
            _ => Ok(()),
        }
    }
}
