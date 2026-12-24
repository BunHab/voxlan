//! A webcam called voxlan for other programs. The part they load is `driver/windows/camera.cpp`;
//! this one adds it to Windows, for the current user only, and leaves pictures for it in shared
//! memory.

use std::fs;
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicI32, AtomicI64, Ordering::*};
use windows::Win32::Foundation::*;
use windows::Win32::System::Memory::*;
use windows::Win32::System::Registry::*;
use windows::Win32::System::SystemInformation::GetTickCount64;
use windows::core::{HSTRING, PCWSTR, w};

const ID: &str = "{6B1C3A52-7E0D-4B0B-9D0E-5C1F2A9E7D41}";
/// Where DirectShow keeps its list of cameras.
const CAMERAS: &str = "{860BB310-5D01-11D0-BD3B-00A0C911CE86}";
/// Most programs are 64-bit by now, but not all.
const PARTS: [(&str, &str, &[u8]); 2] = [
    ("voxlan-camera.dll", r"Software\Classes\CLSID", include_bytes!(concat!(env!("OUT_DIR"), "/camera64.dll"))),
    ("voxlan-camera-32.dll", r"Software\Classes\Wow6432Node\CLSID", include_bytes!(concat!(env!("OUT_DIR"), "/camera32.dll"))),
];

pub fn added() -> bool {
    path_in(PARTS[0].1).is_some()
}

/// The current user's own part of the registry, so nobody has to ask an administrator.
pub fn add() -> Result<bool, String> {
    for (name, classes, bytes) in PARTS {
        let file = home()?.join(name);
        fs::create_dir_all(file.parent().unwrap()).map_err(|e| e.to_string())?;
        if fs::read(&file).ok().as_deref() != Some(bytes) {
            // Programs may still have an older one open, which can be moved but not replaced.
            let old = file.with_extension(format!("{}.old", std::process::id()));
            let _ = fs::rename(&file, &old);
            fs::write(&file, bytes).map_err(|e| e.to_string())?;
            let _ = fs::remove_file(old);
        }
        let ours = format!(r"{classes}\{ID}");
        let listed = format!(r"{classes}\{CAMERAS}\Instance\{ID}");
        set(&ours, "", "voxlan")?;
        set(&format!(r"{ours}\InprocServer32"), "", &file.to_string_lossy())?;
        set(&format!(r"{ours}\InprocServer32"), "ThreadingModel", "Both")?;
        set(&listed, "FriendlyName", "voxlan")?;
        set(&listed, "CLSID", ID)?;
        put(&listed, "FilterData", REG_BINARY, &filter_data())?;
    }
    Ok(true)
}

pub fn remove() -> Result<bool, String> {
    for (_, classes, _) in PARTS {
        for key in [format!(r"{classes}\{CAMERAS}\Instance\{ID}"), format!(r"{classes}\{ID}")] {
            // SAFETY: a plain call with strings that outlive it.
            let gone = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &HSTRING::from(key)) };
            if gone != ERROR_FILE_NOT_FOUND {
                gone.ok().map_err(|e| e.message())?;
            }
        }
    }
    // Fails while a program has them open, and then they just stay there.
    let _ = home().map(fs::remove_dir_all);
    Ok(true)
}

/// Brings one that an older voxlan added up to date.
pub fn refresh() {
    if added()
        && let Err(e) = add()
    {
        eprintln!("voxlan: couldn't update the webcam: {e}");
    }
}

fn home() -> Result<PathBuf, String> {
    let base = std::env::var_os("LOCALAPPDATA").ok_or("there's no place to keep it")?;
    Ok(PathBuf::from(base).join("voxlan").join("camera"))
}

fn path_in(classes: &str) -> Option<PathBuf> {
    let key = HSTRING::from(format!(r"{classes}\{ID}\InprocServer32"));
    let mut buf = [0u16; 1024];
    let mut size = size_of_val(&buf) as u32;
    // SAFETY: the buffer is as big as it says.
    unsafe { RegGetValueW(HKEY_CURRENT_USER, &key, PCWSTR::null(), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr().cast()), Some(&mut size)) }.ok().ok()?;
    let path = PathBuf::from(String::from_utf16_lossy(buf.split(|c| *c == 0).next()?));
    path.is_file().then_some(path)
}

fn set(key: &str, name: &str, value: &str) -> Result<(), String> {
    let bytes: Vec<u8> = value.encode_utf16().chain([0]).flat_map(u16::to_le_bytes).collect();
    put(key, name, REG_SZ, &bytes)
}

fn put(key: &str, name: &str, kind: REG_VALUE_TYPE, bytes: &[u8]) -> Result<(), String> {
    let (key, name) = (HSTRING::from(key), HSTRING::from(name));
    // SAFETY: a plain call with data that outlives it.
    let done = unsafe { RegSetKeyValueW(HKEY_CURRENT_USER, &key, &name, kind.0, Some(bytes.as_ptr().cast()), bytes.len() as u32) };
    done.ok().map_err(|e| e.message())
}

/// One way out, for video. Windows writes this down in a form of its own.
fn filter_data() -> Vec<u8> {
    const DO_NOT_USE_BY_ITSELF: u32 = 0x20_0000;
    const OUTPUT: u32 = 8;
    /// "vids", in the way of all these.
    const VIDEO: [u8; 16] = [0x76, 0x69, 0x64, 0x73, 0, 0, 0x10, 0, 0x80, 0, 0, 0xAA, 0, 0x38, 0x9B, 0x71];
    let tag = |t: &[u8; 4]| u32::from_le_bytes(*t);
    // The last two say where the GUIDs are, counting from the start.
    let words = [2, DO_NOT_USE_BY_ITSELF, 1, 0, tag(b"0pi3"), OUTPUT, 1, 1, 0, 0, tag(b"0ty3"), 0, 56, 72];
    words.into_iter().flat_map(u32::to_le_bytes).chain(VIDEO).chain([0; 16]).collect()
}

/// The same as in `camera.cpp`, which says what's what.
#[repr(C)]
struct Shared {
    latest: AtomicI32,
    width: AtomicI32,
    height: AtomicI32,
    _unused: AtomicI32,
    asked: AtomicI64,
    size: [[AtomicI32; 2]; 2],
    _pad: [u8; 24],
}

const HEADER: usize = 64;
const PICTURE: usize = 1920 * 1088 * 3 / 2;
const _: () = assert!(size_of::<Shared>() == HEADER);

pub struct Webcam {
    map: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
}

// SAFETY: the mapping isn't tied to a thread.
unsafe impl Send for Webcam {}

impl Webcam {
    pub fn open(_longest: u32) -> Result<Webcam, String> {
        // SAFETY: a new mapping, or the one a program still has from last time, of the same size.
        unsafe {
            let size = (HEADER + 2 * PICTURE) as u32;
            let map = CreateFileMappingW(INVALID_HANDLE_VALUE, None, PAGE_READWRITE, 0, size, w!(r"Local\voxlan-camera")).map_err(|e| e.message())?;
            let view = MapViewOfFile(map, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, size as usize);
            if view.Value.is_null() {
                let e = windows::core::Error::from_thread();
                let _ = CloseHandle(map);
                return Err(e.message());
            }
            Ok(Webcam { map, view })
        }
    }

    fn shared(&self) -> &Shared {
        // SAFETY: mapped for as long as `self` is there, and all of it is atomic.
        unsafe { &*self.view.Value.cast() }
    }

    /// The size some program wants right now.
    pub fn wanted(&self) -> Option<(usize, usize)> {
        let s = self.shared();
        // SAFETY: a plain call.
        let since = unsafe { GetTickCount64() } as i64 - s.asked.load(Relaxed);
        let (w, h) = (s.width.load(Relaxed), s.height.load(Relaxed));
        let sane = |n: i32| (16..=1920).contains(&n) && n % 2 == 0;
        (since < 1000 && sane(w) && sane(h) && (w * h) as usize * 3 / 2 <= PICTURE).then_some((w as usize, h as usize))
    }

    pub fn show(&mut self, width: usize, height: usize, nv12: &[u8]) -> Result<(), String> {
        let s = self.shared();
        // The one that isn't being read.
        let at = if s.latest.load(Relaxed) == 1 { 1 } else { 0 };
        assert!(nv12.len() <= PICTURE);
        // SAFETY: within the mapping. Nobody reads that half before `latest` says so.
        unsafe { ptr::copy_nonoverlapping(nv12.as_ptr(), self.view.Value.cast::<u8>().add(HEADER + at * PICTURE), nv12.len()) };
        s.size[at][0].store(width as i32, Relaxed);
        s.size[at][1].store(height as i32, Relaxed);
        s.latest.store(at as i32 + 1, Release);
        Ok(())
    }
}

impl Drop for Webcam {
    fn drop(&mut self) {
        // Programs that still look see black from here.
        self.shared().latest.store(0, Release);
        // SAFETY: both are ours, and nothing uses them any more.
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.map);
        }
    }
}
