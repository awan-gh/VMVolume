//! Windows plumbing: audiodg tweaks, start-with-Windows (plain or elevated), elevation, single instance.
use std::path::PathBuf;
use windows::{
    core::*,
    Win32::{
        Foundation::*,
        Security::{AdjustTokenPrivileges, GetTokenInformation, LookupPrivilegeValueW, TokenElevation, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES, TOKEN_ELEVATION, TOKEN_PRIVILEGES, TOKEN_QUERY},
        System::{Diagnostics::ToolHelp::*, Registry::*, Threading::*},
        UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_HIDE},
    },
};

pub fn is_admin() -> bool {
    unsafe {
        let mut tok = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok).is_err() { return false; }
        let mut e = TOKEN_ELEVATION::default();
        let mut len = 0;
        let ok = GetTokenInformation(tok, TokenElevation, Some(&mut e as *mut _ as _), std::mem::size_of::<TOKEN_ELEVATION>() as u32, &mut len).is_ok();
        let _ = CloseHandle(tok);
        ok && e.TokenIsElevated != 0
    }
}

/// Holds the single-instance mutex for the process lifetime. With `takeover`, waits up to 10 s
/// for the previous instance (which is restarting us elevated or after an update) to exit.
pub fn single_instance(takeover: bool) -> Option<HANDLE> {
    for _ in 0..if takeover { 50 } else { 1 } {
        unsafe {
            let h = CreateMutexW(None, true, w!("Local\\VMVolume.single")).ok()?;
            if GetLastError() != ERROR_ALREADY_EXISTS { return Some(h); }
            let _ = CloseHandle(h);
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    None
}

fn shell(verb: PCWSTR, file: &str, args: &str) -> bool {
    let f: Vec<u16> = file.encode_utf16().chain(Some(0)).collect();
    let a: Vec<u16> = args.encode_utf16().chain(Some(0)).collect();
    unsafe { ShellExecuteW(None, verb, PCWSTR(f.as_ptr()), PCWSTR(a.as_ptr()), None, SW_HIDE).0 as isize > 32 }
}

pub fn is_dev_build() -> bool { std::env::current_exe().unwrap_or_default().components().any(|c| c.as_os_str() == "target") }

fn exe() -> String { std::env::current_exe().unwrap_or_default().display().to_string() }

/// Relaunch this exe elevated (UAC prompt); caller quits on success.
pub fn relaunch_as_admin() -> bool { shell(w!("runas"), &exe(), "--takeover") }
/// Relaunch normally (after an update); caller quits on success.
pub fn relaunch() -> bool { std::process::Command::new(exe()).arg("--takeover").spawn().is_ok() }

// ---------- audiodg ----------
pub fn audiodg_pid() -> Option<u32> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut found = None;
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                let n = String::from_utf16_lossy(&e.szExeFile[..e.szExeFile.iter().position(|&c| c == 0).unwrap_or(0)]);
                if n.eq_ignore_ascii_case("audiodg.exe") { found = Some(e.th32ProcessID); break; }
                if Process32NextW(snap, &mut e).is_err() { break; }
            }
        }
        let _ = CloseHandle(snap);
        found
    }
}

/// audiodg runs as LOCAL SERVICE: even an elevated token needs SeDebugPrivilege switched on to modify it.
fn enable_debug_privilege() {
    unsafe {
        let mut tok = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY, &mut tok).is_err() { return; }
        let mut tp = TOKEN_PRIVILEGES { PrivilegeCount: 1, Privileges: [LUID_AND_ATTRIBUTES { Attributes: SE_PRIVILEGE_ENABLED, ..Default::default() }] };
        if LookupPrivilegeValueW(None, w!("SeDebugPrivilege"), &mut tp.Privileges[0].Luid).is_ok() {
            let _ = AdjustTokenPrivileges(tok, false, Some(&tp), 0, None, None);
        }
        let _ = CloseHandle(tok);
    }
}

/// Apply priority/affinity to audiodg.exe. Err text is shown in the settings window.
pub fn apply_audiodg(priority: u32, affinity: u64) -> std::result::Result<String, String> {
    if priority == 0 && affinity == 0 { return Ok("not changed".into()); }
    let pid = audiodg_pid().ok_or("audiodg.exe is not running")?;
    if is_admin() { enable_debug_privilege(); }
    unsafe {
        let h = OpenProcess(PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION, false, pid).map_err(|e| {
            if is_admin() { format!("Windows refused access to audiodg.exe: {}", e.message()) }
            else { "needs administrator: turn on \"Run as administrator\" below".to_string() }
        })?;
        let mut err = None;
        if priority != 0 && SetPriorityClass(h, PROCESS_CREATION_FLAGS(priority)).is_err() { err = Some("could not set priority"); }
        if affinity != 0 && SetProcessAffinityMask(h, affinity as usize).is_err() { err = Some("could not set affinity (no such core?)"); }
        let _ = CloseHandle(h);
        match err { Some(e) => Err(e.into()), None => Ok(format!("applied to audiodg.exe (pid {pid})")) }
    }
}

/// Undo the crackle fix: Normal priority, all cores.
pub fn reset_audiodg() -> std::result::Result<String, String> {
    let pid = audiodg_pid().ok_or("audiodg.exe is not running")?;
    if is_admin() { enable_debug_privilege(); }
    unsafe {
        let h = OpenProcess(PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION, false, pid).map_err(|_| "needs administrator to reset audiodg.exe".to_string())?;
        let (mut proc_mask, mut sys_mask) = (0usize, 0usize);
        let _ = GetProcessAffinityMask(h, &mut proc_mask, &mut sys_mask);
        let ok = SetPriorityClass(h, NORMAL_PRIORITY_CLASS).is_ok() && (sys_mask == 0 || SetProcessAffinityMask(h, sys_mask).is_ok());
        let _ = CloseHandle(h);
        if ok { Ok("crackle fix off: audiodg.exe back to Normal priority, all cores".into()) } else { Err("could not reset audiodg.exe".into()) }
    }
}

/// Full path and pid of the first running process with one of these exe names.
pub fn find_process(names: &[&str]) -> Option<(u32, PathBuf)> {
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
        let mut found = None;
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                let n = String::from_utf16_lossy(&e.szExeFile[..e.szExeFile.iter().position(|&c| c == 0).unwrap_or(0)]);
                if names.iter().any(|x| n.eq_ignore_ascii_case(x)) { found = Some(e.th32ProcessID); break; }
                if Process32NextW(snap, &mut e).is_err() { break; }
            }
        }
        let _ = CloseHandle(snap);
        let pid = found?;
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len).is_ok();
        let _ = CloseHandle(h);
        ok.then(|| (pid, PathBuf::from(String::from_utf16_lossy(&buf[..len as usize]))))
    }
}

/// Wait up to `secs` for a process to exit; kill it if it does not.
pub fn wait_or_kill(pid: u32, secs: u32) {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE | PROCESS_TERMINATE, false, pid) else { return };
        if WaitForSingleObject(h, secs * 1000) != WAIT_OBJECT_0 { let _ = TerminateProcess(h, 1); let _ = WaitForSingleObject(h, 3000); }
        let _ = CloseHandle(h);
    }
}

/// Start a program through Explorer so it runs as the normal (non-elevated) user even when we are elevated.
pub fn launch_unelevated(path: &std::path::Path) -> bool {
    std::process::Command::new("explorer.exe").arg(path).spawn().is_ok()
}

/// Restart the Windows Audio service (also restarts audiodg.exe). Blocks until done; asks for UAC when not elevated.
pub fn restart_audio_service() -> bool {
    let script = "/c net stop audiosrv /y & net start audiosrv";
    if is_admin() {
        std::process::Command::new("cmd").raw_args(script).creation_flags_hidden().status().map(|s| s.success()).unwrap_or(false)
    } else {
        let ps = format!("Start-Process cmd -ArgumentList '{script}' -Verb RunAs -WindowStyle Hidden -Wait");
        std::process::Command::new("powershell").args(["-NoProfile", "-WindowStyle", "Hidden", "-Command", &ps]).creation_flags_hidden().status().map(|s| s.success()).unwrap_or(false)
    }
}

/// Windows 11 keeps each tray icon's "show in taskbar" choice under HKCU\Control Panel\NotifyIconSettings.
/// Turn ours on the first time only (IsPromoted absent), so a later choice by the user is respected.
/// Returns true once our entry was found.
pub fn promote_tray_icon() -> bool {
    let me = exe().to_lowercase();
    unsafe {
        let mut root = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, w!(r"Control Panel\NotifyIconSettings"), Some(0), KEY_READ, &mut root).is_err() { return false; }
        let mut found = false;
        for i in 0.. {
            let mut name = [0u16; 64];
            let mut len = name.len() as u32;
            if RegEnumKeyExW(root, i, Some(PWSTR(name.as_mut_ptr())), &mut len, None, None, None, None).is_err() { break; }
            let mut sub = HKEY::default();
            if RegOpenKeyExW(root, PCWSTR(name.as_ptr()), Some(0), KEY_READ | KEY_SET_VALUE, &mut sub).is_err() { continue; }
            let mut buf = [0u16; 1024];
            let mut blen = (buf.len() * 2) as u32;
            let path = if RegGetValueW(sub, None, w!("ExecutablePath"), RRF_RT_REG_SZ, None, Some(buf.as_mut_ptr() as _), Some(&mut blen)).is_ok() {
                String::from_utf16_lossy(&buf[..buf.iter().position(|&c| c == 0).unwrap_or(0)]).to_lowercase()
            } else { String::new() };
            if path == me {
                found = true;
                if RegGetValueW(sub, None, w!("IsPromoted"), RRF_RT_REG_DWORD, None, None, None).is_err() {
                    let one = 1u32.to_le_bytes();
                    let _ = RegSetValueExW(sub, w!("IsPromoted"), Some(0), REG_DWORD, Some(&one));
                }
            }
            let _ = RegCloseKey(sub);
            if found { break; }
        }
        let _ = RegCloseKey(root);
        found
    }
}

// ---------- start Voicemeeter first ----------
const VM_TASK: &str = "VMVolume Voicemeeter";

fn startup_folder() -> PathBuf {
    PathBuf::from(std::env::var("APPDATA").unwrap_or_default()).join(r"Microsoft\Windows\Start Menu\Programs\Startup")
}

/// Logon task for Voicemeeter: runs as the normal user (not elevated) the moment you sign in, with a
/// higher task priority than the default, so it no longer waits for Explorer's delayed Startup folder.
fn voicemeeter_task_xml(exe: &std::path::Path) -> String {
    format!(r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit><Priority>4</Priority>
  </Settings>
  <Actions Context="Author"><Exec><Command>{exe}</Command></Exec></Actions>
</Task>"#, user = std::env::var("USERNAME").unwrap_or_default(), exe = exe.display())
}

/// On: create the Voicemeeter logon task and move Voicemeeter's Startup-folder shortcut aside (so it does
/// not start twice). Off: delete the task and put the shortcut back.
pub fn set_voicemeeter_first(on: bool, exe: Option<&std::path::Path>) -> std::result::Result<String, String> {
    if is_dev_build() { return Err("not changed from a development build".into()); }
    let backup = crate::settings::dir().join("startup-backup");
    if on {
        let exe = exe.ok_or("Voicemeeter is not installed")?;
        let xml = std::env::temp_dir().join("vmvolume-voicemeeter-task.xml");
        let utf16: Vec<u8> = std::iter::once(0xFEFFu16).chain(voicemeeter_task_xml(exe).encode_utf16()).flat_map(|c| c.to_le_bytes()).collect();
        std::fs::write(&xml, utf16).map_err(|e| e.to_string())?;
        let ok = std::process::Command::new("schtasks").raw_args(&format!("/Create /F /TN \"{VM_TASK}\" /XML \"{}\"", xml.display()))
            .creation_flags_hidden().status().map(|s| s.success()).unwrap_or(false);
        let _ = std::fs::remove_file(&xml);
        if !ok { return Err("could not create the logon task".into()); }
        let _ = std::fs::create_dir_all(&backup);
        for e in std::fs::read_dir(startup_folder()).into_iter().flatten().flatten() {
            let name = e.file_name().to_string_lossy().to_lowercase();
            if name.contains("voicemeeter") && name.ends_with(".lnk") { let _ = std::fs::rename(e.path(), backup.join(e.file_name())); }
        }
        Ok(format!("Voicemeeter now starts first at sign-in ({})", exe.display()))
    } else {
        let _ = std::process::Command::new("schtasks").raw_args(&format!("/Delete /F /TN \"{VM_TASK}\"")).creation_flags_hidden().status();
        for e in std::fs::read_dir(&backup).into_iter().flatten().flatten() {
            let _ = std::fs::rename(e.path(), startup_folder().join(e.file_name()));
        }
        Ok("Voicemeeter starts from its own Startup shortcut again".into())
    }
}

pub fn cpu_count() -> usize { std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).min(64) }

// ---------- start with Windows ----------
const RUN_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const TASK: &str = "VMVolume";

fn set_run_key(on: bool) {
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, RUN_KEY, Some(0), KEY_SET_VALUE, &mut key).is_err() { return; }
        if on {
            let v: Vec<u16> = format!("\"{}\"", exe()).encode_utf16().chain(Some(0)).collect();
            let _ = RegSetValueExW(key, w!("VMVolume"), Some(0), REG_SZ, Some(std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2)));
        } else {
            let _ = RegDeleteValueW(key, w!("VMVolume"));
        }
        let _ = RegCloseKey(key);
    }
}

fn task_exists() -> bool {
    std::process::Command::new("schtasks").args(["/Query", "/TN", TASK]).creation_flags_hidden().status().map(|s| s.success()).unwrap_or(false)
}

/// Logon task XML: elevated, no 72 h time limit, runs on battery.
fn task_xml() -> String {
    format!(r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers><LogonTrigger><Enabled>true</Enabled><UserId>{user}</UserId></LogonTrigger></Triggers>
  <Principals><Principal id="Author"><UserId>{user}</UserId><LogonType>InteractiveToken</LogonType><RunLevel>HighestAvailable</RunLevel></Principal></Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries><StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit><Priority>5</Priority>
  </Settings>
  <Actions Context="Author"><Exec><Command>{exe}</Command></Exec></Actions>
</Task>"#, user = std::env::var("USERNAME").unwrap_or_default(), exe = exe())
}

/// Make the startup entry match the settings. Creating/removing the elevated task shows one UAC prompt
/// unless we are already elevated.
pub fn apply_startup(on: bool, admin: bool) {
    if is_dev_build() { return; } // a cargo build must never take over the installed copy's startup entries
    let want_task = on && admin;
    set_run_key(on && !admin);
    let has_task = task_exists();
    if want_task {
        let xml = std::env::temp_dir().join("vmvolume-task.xml");
        let utf16: Vec<u8> = std::iter::once(0xFEFFu16).chain(task_xml().encode_utf16()).flat_map(|c| c.to_le_bytes()).collect();
        if std::fs::write(&xml, utf16).is_err() { return; }
        let args = format!("/Create /F /TN {TASK} /XML \"{}\"", xml.display());
        if is_admin() { let _ = std::process::Command::new("schtasks").raw_args(&args).creation_flags_hidden().status(); }
        else { shell(w!("runas"), "schtasks.exe", &args); }
    } else if has_task {
        let args = format!("/Delete /F /TN {TASK}");
        if is_admin() { let _ = std::process::Command::new("schtasks").raw_args(&args).creation_flags_hidden().status(); }
        else { shell(w!("runas"), "schtasks.exe", &args); }
    }
}

trait CmdExt { fn creation_flags_hidden(&mut self) -> &mut Self; fn raw_args(&mut self, a: &str) -> &mut Self; }
impl CmdExt for std::process::Command {
    fn creation_flags_hidden(&mut self) -> &mut Self {
        use std::os::windows::process::CommandExt;
        self.creation_flags(0x0800_0000).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()) // CREATE_NO_WINDOW
    }
    fn raw_args(&mut self, a: &str) -> &mut Self { use std::os::windows::process::CommandExt; self.raw_arg(a) }
}
