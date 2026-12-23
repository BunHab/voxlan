//! Adds a microphone to Windows. Windows only loads sound drivers signed by Microsoft, so this
//! carries one that is: UnitraMic, see `driver/windows`. What's played into its speaker end
//! comes out of its microphone end.
#![allow(non_snake_case)] // Windows' own names, in `IPolicyConfig`

use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::time::{Duration, Instant};
use std::{fs, mem, ptr};
use windows::Win32::Devices::DeviceAndDriverInstallation::*;
use windows::Win32::Foundation::*;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PROPVARIANT_0_0, PROPVARIANT_0_0_0};
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::{GetExitCodeProcess, INFINITE, WaitForSingleObject};
use windows::Win32::System::Variant::VT_LPWSTR;
use windows::Win32::UI::Shell::{SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, SHStrDupW, ShellExecuteExW};
use windows::core::{GUID, HRESULT, HSTRING, IUnknown, IUnknown_Vtbl, PCWSTR, Result, interface, w};

/// Runs the part that needs an administrator, see `main.rs`.
pub const FLAG: &str = "--add-microphone";
const HARDWARE: &str = r"ROOT\UnitraVirtualAudioCable";
/// In both ends' names, whatever they get renamed to.
const MADE_BY: &str = "Unitra Virtual Audio Cable";
const FILES: [(&str, &[u8]); 5] = [
    ("VirtualAudioDriver.inf", include_bytes!("../../driver/windows/VirtualAudioDriver.inf")),
    ("VirtualAudioDriver.sys", include_bytes!("../../driver/windows/VirtualAudioDriver.sys")),
    ("virtualaudiodriver.cat", include_bytes!("../../driver/windows/virtualaudiodriver.cat")),
    ("LICENSE", include_bytes!("../../driver/windows/LICENSE")),
    ("THIRD_PARTY_NOTICES.md", include_bytes!("../../driver/windows/THIRD_PARTY_NOTICES.md")),
];

pub fn is_ours(_id: &str, name: &str) -> bool {
    name.contains(MADE_BY)
}

/// `Ok(false)` if the user said no to Windows' question.
pub fn install() -> std::result::Result<bool, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    match elevated(&exe, FLAG) {
        Ok(0) => Ok(true),
        Ok(code) if code == ERROR_SUCCESS_REBOOT_REQUIRED.0 => Err("Windows needs a restart to finish".into()),
        Ok(code) => Err(HRESULT(code as i32).message().trim_end_matches(['.', ' ']).to_owned()),
        Err(e) if e.code() == ERROR_CANCELLED.to_hresult() => Ok(false),
        Err(e) => Err(e.message()),
    }
}

/// The administrator's part. Returns the exit code.
pub fn add() -> u32 {
    let dir = std::env::temp_dir().join(format!("voxlan-microphone-{}", std::process::id()));
    let done = unpack(&dir).map_err(windows::core::Error::from).and_then(|_| unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        let before = Defaults::now();
        let restart = add_device(&dir.join(FILES[0].0))?;
        // They're only names, and Windows may not have made the ends yet if it wants a restart.
        let named = name_ends();
        before.put_back();
        if restart { Ok(ERROR_SUCCESS_REBOOT_REQUIRED.0) } else { named.map(|_| 0) }
    });
    let _ = fs::remove_dir_all(&dir);
    done.unwrap_or_else(|e| e.code().0 as u32)
}

fn unpack(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    FILES.iter().try_for_each(|(name, bytes)| fs::write(dir.join(name), bytes))
}

fn elevated(exe: &Path, arg: &str) -> Result<u32> {
    let (exe, arg) = (HSTRING::from(exe), HSTRING::from(arg));
    let mut run = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS,
        lpVerb: w!("runas"),
        lpFile: PCWSTR(exe.as_ptr()),
        lpParameters: PCWSTR(arg.as_ptr()),
        ..Default::default()
    };
    // SAFETY: the strings outlive the call, and the process handle is ours to close.
    unsafe {
        ShellExecuteExW(&mut run)?;
        WaitForSingleObject(run.hProcess, INFINITE);
        let mut code = 0;
        let got = GetExitCodeProcess(run.hProcess, &mut code);
        let _ = CloseHandle(run.hProcess);
        got.map(|_| code)
    }
}

/// Makes the made-up sound card and gives it its driver. True if Windows wants a restart.
unsafe fn add_device(inf: &Path) -> Result<bool> {
    unsafe {
        let set = SetupDiCreateDeviceInfoList(Some(&GUID_DEVCLASS_MEDIA), None)?;
        let mut device = SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
        let mut made = false;
        let done = (|| {
            if !is_there()? {
                SetupDiCreateDeviceInfoW(set, w!("MEDIA"), &GUID_DEVCLASS_MEDIA, None, None, DICD_GENERATE_ID, Some(&mut device))?;
                let ids: Vec<u8> = OsStr::new(HARDWARE).encode_wide().chain([0, 0]).flat_map(u16::to_le_bytes).collect();
                SetupDiSetDeviceRegistryPropertyW(set, &mut device, SPDRP_HARDWAREID, Some(&ids))?;
                SetupDiCallClassInstaller(DIF_REGISTERDEVICE, set, Some(&device))?;
                made = true;
            }
            let mut restart = Default::default();
            UpdateDriverForPlugAndPlayDevicesW(None, &HSTRING::from(HARDWARE), &HSTRING::from(inf), INSTALLFLAG_FORCE, Some(&mut restart))?;
            Ok(restart.as_bool())
        })();
        if done.is_err() && made {
            let _ = SetupDiCallClassInstaller(DIF_REMOVE, set, Some(&device));
        }
        let _ = SetupDiDestroyDeviceInfoList(set);
        done
    }
}

/// Whether an earlier go already made the device.
unsafe fn is_there() -> Result<bool> {
    unsafe {
        let set = SetupDiGetClassDevsW(Some(&GUID_DEVCLASS_MEDIA), None, None, DIGCF_PRESENT)?;
        let mut found = false;
        for i in 0.. {
            let mut device = SP_DEVINFO_DATA { cbSize: size_of::<SP_DEVINFO_DATA>() as u32, ..Default::default() };
            if SetupDiEnumDeviceInfo(set, i, &mut device).is_err() {
                break;
            }
            let mut ids = [0u8; 1024];
            if SetupDiGetDeviceRegistryPropertyW(set, &device, SPDRP_HARDWAREID, None, Some(&mut ids), None).is_ok() {
                let ids: Vec<u16> = ids.as_chunks::<2>().0.iter().map(|b| u16::from_le_bytes(*b)).collect();
                found |= ids.split(|c| *c == 0).any(|id| String::from_utf16_lossy(id).eq_ignore_ascii_case(HARDWARE));
            }
        }
        let _ = SetupDiDestroyDeviceInfoList(set);
        Ok(found)
    }
}

const DESCRIPTION: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0), pid: 2 };
const FULL_NAME: PROPERTYKEY = PROPERTYKEY { fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0), pid: 14 };

/// Calls both ends "voxlan", which is what people will look for in Discord or Zoom.
unsafe fn name_ends() -> Result<()> {
    unsafe {
        let start = Instant::now();
        let mut left = vec![eRender, eCapture];
        while !left.is_empty() {
            let all: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let mut still = vec![];
            for flow in left {
                if !name_end(&all, flow)? {
                    still.push(flow);
                }
            }
            left = still;
            if !left.is_empty() {
                if start.elapsed() > Duration::from_secs(15) {
                    return Err(ERROR_DEVICE_NOT_CONNECTED.into());
                }
                std::thread::sleep(Duration::from_millis(300));
            }
        }
        Ok(())
    }
}

unsafe fn name_end(all: &IMMDeviceEnumerator, flow: EDataFlow) -> Result<bool> {
    unsafe {
        let ends = all.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)?;
        for i in 0..ends.GetCount()? {
            let end = ends.Item(i)?;
            if !is_ours("", &end.OpenPropertyStore(STGM_READ)?.GetValue(&FULL_NAME)?.to_string()) {
                continue;
            }
            let props = end.OpenPropertyStore(STGM_READWRITE)?;
            props.SetValue(&DESCRIPTION, &text("voxlan")?)?;
            props.Commit()?;
            return Ok(true);
        }
        Ok(false)
    }
}

unsafe fn text(s: &str) -> Result<PROPVARIANT> {
    let mut v = PROPVARIANT::default();
    // SAFETY: a copy the variant owns and frees.
    unsafe {
        let value = PROPVARIANT_0_0_0 { pwszVal: SHStrDupW(&HSTRING::from(s))? };
        ptr::write(&mut v.Anonymous.Anonymous, mem::ManuallyDrop::new(PROPVARIANT_0_0 { vt: VT_LPWSTR, Anonymous: value, ..Default::default() }));
    }
    Ok(v)
}

const ROLES: [ERole; 3] = [eConsole, eMultimedia, eCommunications];

/// Windows likes to switch to whatever was plugged in last. Nobody wants their music in there.
struct Defaults(Vec<(EDataFlow, ERole, HSTRING)>);

impl Defaults {
    unsafe fn now() -> Defaults {
        let mut found = vec![];
        unsafe {
            if let Ok(all) = CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL) {
                for (flow, role) in [eRender, eCapture].into_iter().flat_map(|f| ROLES.map(|r| (f, r))) {
                    if let Ok(id) = all.GetDefaultAudioEndpoint(flow, role).and_then(|d| d.GetId()) {
                        found.push((flow, role, HSTRING::from_wide(id.as_wide())));
                        CoTaskMemFree(Some(id.0 as _));
                    }
                }
            }
        }
        Defaults(found)
    }

    unsafe fn put_back(&self) {
        unsafe {
            let now = Defaults::now().0;
            if let Ok(policy) = CoCreateInstance::<_, IPolicyConfig>(&POLICY_CONFIG, None, CLSCTX_ALL) {
                for was in self.0.iter().filter(|was| !now.contains(was)) {
                    let _ = policy.SetDefaultEndpoint(PCWSTR(was.2.as_ptr()), was.1);
                }
            }
        }
    }
}

const POLICY_CONFIG: GUID = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);

/// Undocumented, but it's what every sound switcher uses, and the same since Windows 7.
#[interface("f8679f50-850a-41cf-9c72-430f290290c8")]
unsafe trait IPolicyConfig: IUnknown {
    fn GetMixFormat(&self) -> HRESULT;
    fn GetDeviceFormat(&self) -> HRESULT;
    fn ResetDeviceFormat(&self) -> HRESULT;
    fn SetDeviceFormat(&self) -> HRESULT;
    fn GetProcessingPeriod(&self) -> HRESULT;
    fn SetProcessingPeriod(&self) -> HRESULT;
    fn GetShareMode(&self) -> HRESULT;
    fn SetShareMode(&self) -> HRESULT;
    fn GetPropertyValue(&self) -> HRESULT;
    fn SetPropertyValue(&self) -> HRESULT;
    fn SetDefaultEndpoint(&self, id: PCWSTR, role: ERole) -> HRESULT;
}
