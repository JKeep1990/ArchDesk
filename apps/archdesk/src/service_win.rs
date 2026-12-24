//! Windows service plumbing for unattended access (M5, ARCHITECTURE §5.6/§7.1):
//! self-elevation (UAC), install/uninstall/status of `ArchDeskSvc`
//! (LocalSystem, auto start, restart on failure), `%ProgramData%\ArchDesk`
//! with strict ACLs, the SoftwareSASGeneration policy, the SCM dispatcher and
//! control handler (stop/shutdown/session change), launching the helper into
//! a console session, WTS session queries and SendSAS.
//!
//! The service runtime itself (signaling, sessions, helper bus) is in
//! `service_host.rs`; pure logic in `unattended.rs`.

use std::ffi::c_void;
use std::fs::File;
use std::os::windows::io::FromRawHandle;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::*;
use windows_sys::Win32::Storage::FileSystem::{
    DELETE, FILE_APPEND_DATA, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DELETE_CHILD,
    FILE_WRITE_ATTRIBUTES, FILE_WRITE_DATA, FILE_WRITE_EA, WRITE_DAC, WRITE_OWNER,
};
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::RemoteDesktop::*;
use windows_sys::Win32::System::Services::*;
use windows_sys::Win32::System::Threading::*;

use crate::unattended::{self, AuditEntry, WinSession, Wts};

pub const SERVICE_NAME: &str = "ArchDeskSvc";
const DISPLAY_NAME: &str = "ArchDesk Unattended Access";
const DESCRIPTION: &str = "ArchDesk remote desktop: unattended access for trusted devices (login screen, UAC, locked screen). Remove with ArchDesk.exe --uninstall-service.";
/// Main data dir: SYSTEM + Administrators only (keys, config, lockout).
const SDDL_PRIVATE: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)";
/// `public` subdir: the audit log and status, readable by local users.
const SDDL_PUBLIC: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FR;;;BU)";
const SAS_KEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System";
const SAS_VALUE: &str = "SoftwareSASGeneration";
const SAS_PREV_FILE: &str = "sas.prev";
pub const STATUS_FILE: &str = "status.txt";

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_os(p: &Path) -> Vec<u16> {
    wide(&p.to_string_lossy())
}

fn last_error() -> String {
    std::io::Error::last_os_error().to_string()
}

fn from_wide_ptr(p: *const u16) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: NUL-terminated string from the OS.
    unsafe {
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(p, n))
    }
}

// ---------------------------------------------------------------------- paths

/// L9: system folders from the shell's known-folder API, not from the
/// (caller-controlled) environment of an elevated process.
fn known_folder(id: &windows_sys::core::GUID, fallback: &str) -> PathBuf {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::SHGetKnownFolderPath;
    let mut p: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: out-pointer freed with CoTaskMemFree.
    let hr = unsafe { SHGetKnownFolderPath(id, 0, std::ptr::null_mut(), &mut p) };
    let out = (hr == 0).then(|| PathBuf::from(from_wide_ptr(p)));
    // SAFETY: allocated by the shell (null-safe).
    unsafe { CoTaskMemFree(p.cast()) };
    out.filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from(fallback))
}

/// `%ProgramFiles%\ArchDesk` (admin-only write: a SYSTEM service must not run from a user folder).
pub fn program_dir() -> PathBuf {
    known_folder(
        &windows_sys::Win32::UI::Shell::FOLDERID_ProgramFiles,
        r"C:\Program Files",
    )
    .join("ArchDesk")
}

pub fn installed_exe() -> PathBuf {
    program_dir().join("ArchDesk.exe")
}

/// `%ProgramData%\ArchDesk`.
pub fn data_dir() -> PathBuf {
    known_folder(
        &windows_sys::Win32::UI::Shell::FOLDERID_ProgramData,
        r"C:\ProgramData",
    )
    .join("ArchDesk")
}

pub fn public_dir() -> PathBuf {
    data_dir().join("public")
}

pub fn service_config() -> PathBuf {
    data_dir().join(archdesk_config::paths::CONFIG_FILE)
}

pub fn audit() -> unattended::Audit {
    unattended::Audit::new(public_dir().join(unattended::AUDIT_FILE))
}

// ----------------------------------------------------------------- elevation

pub fn is_elevated() -> bool {
    // SAFETY: token query with valid out-params; handle closed.
    unsafe {
        let mut tok: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) == 0 {
            return false;
        }
        let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len = 0u32;
        let ok = GetTokenInformation(
            tok,
            TokenElevation,
            (&raw mut e).cast(),
            size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        );
        CloseHandle(tok);
        ok != 0 && e.TokenIsElevated != 0
    }
}

/// Runs this exe elevated (one UAC prompt) with `args` and waits for it.
pub fn run_elevated(args: &str) -> Result<u32, String> {
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let (verb, file, params) = (wide("runas"), wide_os(&exe), wide(args));
    // SAFETY: zeroed POD struct, fields set below.
    let mut sei: SHELLEXECUTEINFOW = unsafe { std::mem::zeroed() };
    sei.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
    sei.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC;
    sei.lpVerb = verb.as_ptr();
    sei.lpFile = file.as_ptr();
    sei.lpParameters = params.as_ptr();
    sei.nShow = 0; // SW_HIDE
    // SAFETY: valid struct with live strings.
    if unsafe { ShellExecuteExW(&mut sei) } == 0 || sei.hProcess.is_null() {
        return Err(format!(
            "elevation was cancelled or failed ({})",
            last_error()
        ));
    }
    let mut code = 1u32;
    // SAFETY: process handle owned by us.
    unsafe {
        WaitForSingleObject(sei.hProcess, INFINITE);
        GetExitCodeProcess(sei.hProcess, &mut code);
        CloseHandle(sei.hProcess);
    }
    Ok(code)
}

// ------------------------------------------------------------------------ ACL

/// Event source name in the Application log.
pub const EVENT_SOURCE: &str = "ArchDesk";

/// One informational entry in the Windows Application log (audit lines of
/// the service: sessions, trust changes, lockouts). Without a registered
/// message file Event Viewer shows the text as the event's insertion string.
pub fn event_log(text: &str) {
    use windows_sys::Win32::System::EventLog::{
        DeregisterEventSource, EVENTLOG_INFORMATION_TYPE, RegisterEventSourceW, ReportEventW,
    };
    let src = wide(EVENT_SOURCE);
    let msg = wide(text);
    let strings = [msg.as_ptr()];
    // SAFETY: valid strings; the handle is released below.
    unsafe {
        let h = RegisterEventSourceW(std::ptr::null(), src.as_ptr());
        if h.is_null() {
            return;
        }
        ReportEventW(
            h,
            EVENTLOG_INFORMATION_TYPE,
            0,
            1000,
            std::ptr::null_mut(),
            1,
            0,
            strings.as_ptr(),
            std::ptr::null(),
        );
        DeregisterEventSource(h);
    }
}

/// SYSTEM-only scratch space of the service (clipboard files etc., M6).
pub fn tmp_dir() -> PathBuf {
    data_dir().join("tmp")
}

/// Creates `%ProgramData%\ArchDesk` (+ `public`, `tmp`) safely (H3). An
/// existing directory owned by SYSTEM / Administrators keeps its contents
/// (the service's identity, config, known hosts, audit): a wrong DACL is
/// repaired IN PLACE. Only a squatted one (owned by someone else, or a
/// reparse point) is moved aside / unlinked; inside a kept directory only
/// entries not owned by SYSTEM / Administrators (planted by someone else)
/// are moved to `ArchDesk.untrusted-<ms>` next to it.
pub fn prepare_data_dir() -> Result<(), String> {
    let d = data_dir();
    secure_dir(&d, SDDL_PRIVATE)?;
    secure_dir(&public_dir(), SDDL_PUBLIC)?;
    secure_dir(&tmp_dir(), SDDL_PRIVATE)?;
    quarantine_untrusted(&d)?;
    verify_data_dir()
}

/// What to do with a pre-existing data directory entry (H3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirAction {
    Keep,
    /// Admin-owned but writable by others: owner + DACL set again in place.
    RepairAcl,
    /// Owned by someone else (or unreadable security): moved aside.
    MoveAside,
    /// A junction / symlink / file where a directory belongs: unlinked.
    RemoveLink,
}

/// `state` = (owner is SYSTEM/Administrators, writable by a non-admin);
/// `None` = the security query failed.
pub fn dir_action(is_dir: bool, reparse: bool, state: Option<(bool, bool)>) -> DirAction {
    match state {
        _ if reparse || !is_dir => DirAction::RemoveLink,
        None | Some((false, _)) => DirAction::MoveAside,
        Some((true, true)) => DirAction::RepairAcl,
        Some((true, false)) => DirAction::Keep,
    }
}

fn secure_dir(d: &Path, sddl: &str) -> Result<(), String> {
    if let Ok(m) = std::fs::symlink_metadata(d) {
        let state = (!is_reparse(&m) && m.is_dir())
            .then(|| sec_state(d).ok())
            .flatten();
        match dir_action(m.is_dir(), is_reparse(&m), state) {
            DirAction::Keep => {}
            DirAction::RepairAcl => {
                tracing::warn!(dir = %d.display(), "data directory ACL repaired in place (contents kept)");
            }
            DirAction::RemoveLink => {
                tracing::warn!(dir = %d.display(), "link / file in place of the data directory removed");
                // A junction / file: remove the link itself, never its target.
                std::fs::remove_dir(d)
                    .or_else(|_| std::fs::remove_file(d))
                    .map_err(|e| format!("{}: {e}", d.display()))?;
            }
            DirAction::MoveAside => {
                let aside = d.with_extension(format!("untrusted-{}", archdesk_config::now_ms()));
                tracing::warn!(dir = %d.display(), aside = %aside.display(), "squatted data directory (not admin-owned) moved aside");
                std::fs::rename(d, &aside).map_err(|e| format!("{}: {e}", d.display()))?;
            }
        }
    }
    if std::fs::symlink_metadata(d).is_err() {
        create_dir_with_sd(d, sddl)?;
    }
    set_owner_and_acl(d, sddl)
}

/// Top-level entries of the kept data dir: admin-owned ones get the right
/// ACL again; ones owned by someone else / links move out (never deleted).
fn quarantine_untrusted(d: &Path) -> Result<(), String> {
    let entries = std::fs::read_dir(d).map_err(|e| format!("{}: {e}", d.display()))?;
    let mut q: Option<PathBuf> = None;
    for e in entries.flatten() {
        let p = e.path();
        let Ok(m) = std::fs::symlink_metadata(&p) else {
            continue;
        };
        let st = if is_reparse(&m) {
            None
        } else {
            sec_state(&p).ok()
        };
        match st {
            Some((true, false)) => {}
            Some((true, true)) => {
                let sddl = if e.file_name() == "public" {
                    SDDL_PUBLIC
                } else {
                    SDDL_PRIVATE
                };
                tracing::warn!(path = %p.display(), "ACL repaired in place");
                set_owner_and_acl(&p, sddl)?;
            }
            _ => {
                let qd = q.get_or_insert_with(|| {
                    d.with_extension(format!("untrusted-{}", archdesk_config::now_ms()))
                });
                let _ = std::fs::create_dir_all(&*qd);
                tracing::warn!(path = %p.display(), "entry not owned by SYSTEM/Administrators moved out of the data directory");
                std::fs::rename(&p, qd.join(e.file_name()))
                    .map_err(|err| format!("{}: {err}", p.display()))?;
            }
        }
    }
    Ok(())
}

fn is_reparse(m: &std::fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    m.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

/// Owner Administrators + the protected DACL, as one descriptor.
/// P4.20: `public\companion.bin` is readable only by SYSTEM, Administrators
/// and the user logged on to the console (not every local account). A SID
/// that is not a plain `S-1-...` string is ignored (no SDDL injection).
pub fn companion_sddl(user_sid: Option<&str>) -> String {
    let base = "D:P(A;;FA;;;SY)(A;;FA;;;BA)";
    match user_sid.filter(|s| {
        s.starts_with("S-1-")
            && s.chars()
                .all(|c| c.is_ascii_digit() || c == '-' || c == 'S')
    }) {
        Some(s) => format!("{base}(A;;FR;;;{s})"),
        None => base.to_owned(),
    }
}

/// String SID of the user logged on to the console session.
pub fn console_user_sid() -> Option<String> {
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    let tok = console_user_token()?;
    // SAFETY: token queries into a sized buffer; the token and the string are freed.
    unsafe {
        let mut need = 0u32;
        GetTokenInformation(tok, TokenUser, std::ptr::null_mut(), 0, &mut need);
        let mut buf = vec![0u8; need.max(64) as usize];
        let ok = GetTokenInformation(
            tok,
            TokenUser,
            buf.as_mut_ptr().cast(),
            buf.len() as u32,
            &mut need,
        ) != 0;
        CloseHandle(tok);
        if !ok {
            return None;
        }
        let tu = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut s: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW(tu.User.Sid, &mut s) == 0 || s.is_null() {
            return None;
        }
        let out = from_wide_ptr(s);
        LocalFree(s.cast());
        Some(out)
    }
}

/// Applies [`companion_sddl`] for the current console user to `path`.
pub fn restrict_companion(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    set_owner_and_acl(path, &companion_sddl(console_user_sid().as_deref()))
}

fn full_sddl(sddl: &str) -> String {
    format!("O:BAG:SY{sddl}")
}

pub(crate) fn with_sd<R>(
    sddl: &str,
    f: impl FnOnce(PSECURITY_DESCRIPTOR) -> R,
) -> Result<R, String> {
    let s = wide(sddl);
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: valid string; the descriptor is freed with LocalFree.
    unsafe {
        if ConvertStringSecurityDescriptorToSecurityDescriptorW(
            s.as_ptr(),
            SDDL_REVISION_1,
            &mut sd,
            std::ptr::null_mut(),
        ) == 0
        {
            return Err(format!("SDDL: {}", last_error()));
        }
        let r = f(sd);
        LocalFree(sd);
        Ok(r)
    }
}

fn create_dir_with_sd(d: &Path, sddl: &str) -> Result<(), String> {
    use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
    if let Some(parent) = d.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let p = wide_os(d);
    let ok = with_sd(&full_sddl(sddl), |sd| {
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        // SAFETY: valid path and attributes.
        unsafe { CreateDirectoryW(p.as_ptr(), &sa) }
    })?;
    if ok == 0 {
        return Err(format!("{}: {}", d.display(), last_error()));
    }
    Ok(())
}

/// Sets owner (Administrators) and the protected DACL by name: Windows
/// propagates the inheritable ACEs to all existing children.
fn set_owner_and_acl(d: &Path, sddl: &str) -> Result<(), String> {
    use windows_sys::Win32::Security::Authorization::{SE_FILE_OBJECT, SetNamedSecurityInfoW};
    let p = wide_os(d);
    let r = with_sd(&full_sddl(sddl), |sd| {
        // SAFETY: descriptor from the OS; the pointers stay valid during the call.
        unsafe {
            let (mut owner, mut od) = (std::ptr::null_mut(), 0);
            let (mut dacl, mut present, mut dd) = (std::ptr::null_mut(), 0, 0);
            GetSecurityDescriptorOwner(sd, &mut owner, &mut od);
            GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut dd);
            SetNamedSecurityInfoW(
                p.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION
                    | DACL_SECURITY_INFORMATION
                    | PROTECTED_DACL_SECURITY_INFORMATION,
                owner,
                std::ptr::null_mut(),
                dacl,
                std::ptr::null(),
            )
        }
    })?;
    if r != 0 {
        return Err(format!("ACL on {}: error {r}", d.display()));
    }
    Ok(())
}

pub(crate) fn well_known(kind: WELL_KNOWN_SID_TYPE) -> Vec<u8> {
    let mut buf = vec![0u8; SECURITY_MAX_SID_SIZE as usize];
    let mut n = buf.len() as u32;
    // SAFETY: buffer of the maximum SID size.
    unsafe { CreateWellKnownSid(kind, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut n) };
    buf.truncate(n as usize);
    buf
}

/// Rights that let a principal change the directory or its contents.
const WRITE_RIGHTS: u32 = FILE_WRITE_DATA
    | FILE_APPEND_DATA
    | FILE_WRITE_EA
    | FILE_WRITE_ATTRIBUTES
    | FILE_DELETE_CHILD
    | DELETE
    | WRITE_DAC
    | WRITE_OWNER
    | GENERIC_WRITE
    | GENERIC_ALL;

/// `d` is owned by SYSTEM / Administrators, not a reparse point, and no one
/// else may write to it (`read_users`: Users may read, e.g. `public`).
fn dir_check(d: &Path, _read_users: bool) -> Result<(), String> {
    let m = std::fs::symlink_metadata(d).map_err(|e| format!("{}: {e}", d.display()))?;
    if is_reparse(&m) {
        return Err(format!("{} is a reparse point", d.display()));
    }
    match sec_state(d)? {
        (false, _) => Err(format!(
            "{}: not owned by SYSTEM/Administrators",
            d.display()
        )),
        (true, true) => Err(format!("{}: writable by a non-administrator", d.display())),
        (true, false) => Ok(()),
    }
}

/// (owner is SYSTEM/Administrators, writable by a non-admin principal); a
/// missing DACL counts as writable by everyone.
fn sec_state(d: &Path) -> Result<(bool, bool), String> {
    use windows_sys::Win32::Security::Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT};
    let (sy, ba) = (
        well_known(WinLocalSystemSid),
        well_known(WinBuiltinAdministratorsSid),
    );
    let p = wide_os(d);
    // SAFETY: out-pointers into the descriptor freed with LocalFree below.
    unsafe {
        let (mut owner, mut dacl, mut sd) = (
            std::ptr::null_mut(),
            std::ptr::null_mut::<ACL>(),
            std::ptr::null_mut(),
        );
        let r = GetNamedSecurityInfoW(
            p.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut sd,
        );
        if r != 0 {
            return Err(format!("{}: security query failed ({r})", d.display()));
        }
        let trusted = |sid: PSID| {
            EqualSid(sid, sy.as_ptr() as PSID) != 0 || EqualSid(sid, ba.as_ptr() as PSID) != 0
        };
        let owner_ok = !owner.is_null() && trusted(owner);
        let mut others_write = false;
        if dacl.is_null() {
            others_write = true;
        } else {
            for i in 0..u32::from((*dacl).AceCount) {
                let mut ace: *mut c_void = std::ptr::null_mut();
                if GetAce(dacl, i, &mut ace) == 0 {
                    continue;
                }
                let h = &*(ace as *const ACE_HEADER);
                if h.AceType != 0
                /* ACCESS_ALLOWED_ACE_TYPE */
                {
                    continue;
                }
                let a = &*(ace as *const ACCESS_ALLOWED_ACE);
                let sid = (&raw const a.SidStart) as PSID;
                if a.Mask & WRITE_RIGHTS != 0 && !trusted(sid) {
                    others_write = true;
                    break;
                }
            }
        }
        LocalFree(sd);
        Ok((owner_ok, others_write))
    }
}

/// Service start / install check (H3): the data dir, its subdirs and every
/// top-level file must be admin-owned, no reparse points, not user-writable.
/// The service refuses to run otherwise (nothing from there is trusted).
pub fn verify_data_dir() -> Result<(), String> {
    let d = data_dir();
    dir_check(&d, false)?;
    dir_check(&public_dir(), true)?;
    for e in std::fs::read_dir(&d).map_err(|e| format!("{}: {e}", d.display()))? {
        let e = e.map_err(|e| e.to_string())?;
        dir_check(&e.path(), e.file_name() == "public")?;
    }
    Ok(())
}

// ------------------------------------------------------------------- registry

mod reg {
    use super::wide;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::*;

    fn open(path: &str) -> Option<HKEY> {
        let p = wide(path);
        let mut h: HKEY = std::ptr::null_mut();
        // SAFETY: valid strings/out-param.
        let r = unsafe {
            RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                p.as_ptr(),
                0,
                std::ptr::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_READ | KEY_WRITE,
                std::ptr::null(),
                &mut h,
                std::ptr::null_mut(),
            )
        };
        (r == ERROR_SUCCESS).then_some(h)
    }

    pub fn get_dword(path: &str, name: &str) -> Option<u32> {
        let h = open(path)?;
        let n = wide(name);
        let (mut v, mut len, mut ty) = (0u32, 4u32, 0u32);
        // SAFETY: 4-byte buffer.
        let r = unsafe {
            let r = RegQueryValueExW(
                h,
                n.as_ptr(),
                std::ptr::null(),
                &mut ty,
                (&raw mut v).cast(),
                &mut len,
            );
            RegCloseKey(h);
            r
        };
        (r == ERROR_SUCCESS && ty == REG_DWORD).then_some(v)
    }

    pub fn set_dword(path: &str, name: &str, v: Option<u32>) -> Result<(), String> {
        let h = open(path).ok_or("cannot open the policy key (administrator rights needed)")?;
        let n = wide(name);
        // SAFETY: valid key and buffers.
        let r = unsafe {
            let r = match v {
                Some(v) => RegSetValueExW(h, n.as_ptr(), 0, REG_DWORD, (&raw const v).cast(), 4),
                None => RegDeleteValueW(h, n.as_ptr()),
            };
            RegCloseKey(h);
            r
        };
        if r == ERROR_SUCCESS || (v.is_none() && r == 2) {
            Ok(())
        } else {
            Err(format!("registry {path}\\{name}: error {r}"))
        }
    }
}

/// Ctrl+Alt+Del from services (SoftwareSASGeneration = 1 or 3). The previous
/// value is remembered once and restored when disabled/uninstalled.
pub fn set_sas_policy(on: bool) -> Result<(), String> {
    let prev = data_dir().join(SAS_PREV_FILE);
    let cur = reg::get_dword(SAS_KEY, SAS_VALUE);
    if on {
        if !prev.exists() {
            let txt = cur.map_or_else(|| "none".to_owned(), |v| v.to_string());
            std::fs::write(&prev, txt).map_err(|e| e.to_string())?;
        }
        let v = match cur {
            Some(2 | 3) => 3, // keep Ease of Access apps allowed if they were
            _ => 1,
        };
        reg::set_dword(SAS_KEY, SAS_VALUE, Some(v))
    } else if let Ok(txt) = std::fs::read_to_string(&prev) {
        let old = txt.trim().parse::<u32>().ok();
        reg::set_dword(SAS_KEY, SAS_VALUE, old)?;
        let _ = std::fs::remove_file(&prev);
        Ok(())
    } else {
        Ok(())
    }
}

pub fn sas_policy() -> Option<u32> {
    reg::get_dword(SAS_KEY, SAS_VALUE)
}

/// Simulates Ctrl+Alt+Del (from the service; needs the policy above).
pub fn send_sas() -> Result<(), String> {
    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    let lib = wide("sas.dll");
    // SAFETY: documented export `VOID SendSAS(BOOL AsUser)`.
    unsafe {
        let m = LoadLibraryExW(
            lib.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
        if m.is_null() {
            return Err("sas.dll not available".into());
        }
        let f = GetProcAddress(m, c"SendSAS".as_ptr().cast()).ok_or("SendSAS not found")?;
        let f: unsafe extern "system" fn(i32) = std::mem::transmute(f);
        f(0);
    }
    Ok(())
}

// ----------------------------------------------------------------------- SCM

struct Sc(SC_HANDLE);
impl Drop for Sc {
    fn drop(&mut self) {
        // SAFETY: handle owned by us.
        unsafe { CloseServiceHandle(self.0) };
    }
}

fn scm(access: u32) -> Result<Sc, String> {
    // SAFETY: local SCM.
    let h = unsafe { OpenSCManagerW(std::ptr::null(), std::ptr::null(), access) };
    if h.is_null() {
        return Err(format!("service manager: {}", last_error()));
    }
    Ok(Sc(h))
}

fn open_service(m: &Sc, access: u32) -> Option<Sc> {
    let n = wide(SERVICE_NAME);
    // SAFETY: valid handle and name.
    let h = unsafe { OpenServiceW(m.0, n.as_ptr(), access) };
    (!h.is_null()).then_some(Sc(h))
}

fn state_of(s: &Sc) -> Option<u32> {
    // SAFETY: zeroed POD out-param.
    let mut st: SERVICE_STATUS = unsafe { std::mem::zeroed() };
    // SAFETY: valid handle.
    (unsafe { QueryServiceStatus(s.0, &mut st) } != 0).then_some(st.dwCurrentState)
}

#[derive(Debug, Clone, Default)]
pub struct SvcStatus {
    pub installed: bool,
    pub running: bool,
    pub state: String,
    pub image: String,
}

pub fn query() -> SvcStatus {
    let Ok(m) = scm(SC_MANAGER_CONNECT) else {
        return SvcStatus::default();
    };
    let Some(s) = open_service(&m, SERVICE_QUERY_STATUS | SERVICE_QUERY_CONFIG) else {
        return SvcStatus::default();
    };
    let st = state_of(&s).unwrap_or(0);
    let mut buf = vec![0u8; 8192];
    let mut need = 0u32;
    // SAFETY: buffer large enough for QUERY_SERVICE_CONFIGW + strings (8 KB max).
    let image = unsafe {
        if QueryServiceConfigW(s.0, buf.as_mut_ptr().cast(), buf.len() as u32, &mut need) != 0 {
            let c = &*buf.as_ptr().cast::<QUERY_SERVICE_CONFIGW>();
            from_wide_ptr(c.lpBinaryPathName)
        } else {
            String::new()
        }
    };
    SvcStatus {
        installed: true,
        running: st == SERVICE_RUNNING,
        state: match st {
            SERVICE_RUNNING => "running",
            SERVICE_STOPPED => "stopped",
            SERVICE_START_PENDING => "starting",
            SERVICE_STOP_PENDING => "stopping",
            _ => "unknown",
        }
        .into(),
        image,
    }
}

pub fn is_running() -> bool {
    query().running
}

fn stop_and_wait(s: &Sc) {
    // SAFETY: zeroed POD out-param, valid handle.
    unsafe {
        let mut st: SERVICE_STATUS = std::mem::zeroed();
        ControlService(s.0, SERVICE_CONTROL_STOP, &mut st);
    }
    let t = Instant::now();
    while t.elapsed() < Duration::from_secs(20) {
        if matches!(state_of(s), Some(SERVICE_STOPPED) | None) {
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    // It hangs: an update must not leave the old version running.
    if let Some(pid) = service_pid(s) {
        tracing::warn!(pid, "the service does not stop: ending its process");
        // SAFETY: the handle of the service's own process is closed here.
        unsafe {
            let h = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid);
            if !h.is_null() {
                TerminateProcess(h, 1);
                WaitForSingleObject(h, 5000);
                CloseHandle(h);
            }
        }
    }
}

/// Process of the running service.
fn service_pid(s: &Sc) -> Option<u32> {
    // SAFETY: zeroed POD out-param of the size passed, valid handle.
    unsafe {
        let mut st: SERVICE_STATUS_PROCESS = std::mem::zeroed();
        let mut need = 0u32;
        let ok = QueryServiceStatusEx(
            s.0,
            SC_STATUS_PROCESS_INFO,
            (&raw mut st).cast(),
            size_of::<SERVICE_STATUS_PROCESS>() as u32,
            &mut need,
        );
        (ok != 0 && st.dwProcessId != 0).then_some(st.dwProcessId)
    }
}

/// Starts the service again after a failed update step: an unattended PC must
/// not stay unreachable because, say, the disk was full.
fn start_again() {
    let Ok(m) = scm(SC_MANAGER_CONNECT) else {
        return;
    };
    if let Some(s) = open_service(&m, SERVICE_START) {
        // SAFETY: valid handle, no arguments.
        if unsafe { StartServiceW(s.0, 0, std::ptr::null()) } == 0 {
            tracing::error!(error = %last_error(), "the service was not started again");
        }
    }
}

fn image_path() -> String {
    format!(
        "\"{}\" --service --config \"{}\"",
        installed_exe().display(),
        service_config().display()
    )
}

fn register_service() -> Result<(), String> {
    let m = scm(SC_MANAGER_ALL_ACCESS)?;
    let (name, disp, img) = (wide(SERVICE_NAME), wide(DISPLAY_NAME), wide(&image_path()));
    let s = match open_service(&m, SERVICE_ALL_ACCESS) {
        Some(s) => {
            // SAFETY: valid handle; null = unchanged.
            let ok = unsafe {
                ChangeServiceConfigW(
                    s.0,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    img.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                    disp.as_ptr(),
                )
            };
            if ok == 0 {
                return Err(format!("ChangeServiceConfig: {}", last_error()));
            }
            s
        }
        None => {
            // SAFETY: valid handle and strings; null account = LocalSystem.
            let h = unsafe {
                CreateServiceW(
                    m.0,
                    name.as_ptr(),
                    disp.as_ptr(),
                    SERVICE_ALL_ACCESS,
                    SERVICE_WIN32_OWN_PROCESS,
                    SERVICE_AUTO_START,
                    SERVICE_ERROR_NORMAL,
                    img.as_ptr(),
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    std::ptr::null(),
                    std::ptr::null(),
                )
            };
            if h.is_null() {
                return Err(format!("CreateService: {}", last_error()));
            }
            Sc(h)
        }
    };
    let mut desc = wide(DESCRIPTION);
    let d = SERVICE_DESCRIPTIONW {
        lpDescription: desc.as_mut_ptr(),
    };
    let mut actions = [
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 5000,
        },
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 10_000,
        },
        SC_ACTION {
            Type: SC_ACTION_RESTART,
            Delay: 30_000,
        },
    ];
    let fa = SERVICE_FAILURE_ACTIONSW {
        dwResetPeriod: 86_400,
        lpRebootMsg: std::ptr::null_mut(),
        lpCommand: std::ptr::null_mut(),
        cActions: actions.len() as u32,
        lpsaActions: actions.as_mut_ptr(),
    };
    // SAFETY: valid handle and structures that outlive the calls.
    unsafe {
        ChangeServiceConfig2W(s.0, SERVICE_CONFIG_DESCRIPTION, (&raw const d).cast());
        if ChangeServiceConfig2W(s.0, SERVICE_CONFIG_FAILURE_ACTIONS, (&raw const fa).cast()) == 0 {
            tracing::warn!(error = %last_error(), "setting the recovery actions failed");
        }
        if StartServiceW(s.0, 0, std::ptr::null()) == 0 {
            let e = GetLastError();
            if e != ERROR_SERVICE_ALREADY_RUNNING {
                return Err(format!(
                    "StartService: {}",
                    std::io::Error::from_raw_os_error(e as i32)
                ));
            }
        }
    }
    Ok(())
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// Copies this exe to `%ProgramFiles%\ArchDesk` (atomic rename, rollback on failure).
fn install_exe() -> Result<(), String> {
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let dst = installed_exe();
    if same_file(&me, &dst) {
        return Ok(());
    }
    std::fs::create_dir_all(program_dir()).map_err(|e| e.to_string())?;
    let tmp = dst.with_extension("exe.new");
    archdesk_config::copy_synced(&me, &tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    let old = dst.with_extension("exe.old");
    let _ = std::fs::remove_file(&old);
    if dst.exists() {
        std::fs::rename(&dst, &old).map_err(|e| format!("{}: {e}", dst.display()))?;
    }
    if let Err(e) = std::fs::rename(&tmp, &dst) {
        let _ = std::fs::rename(&old, &dst);
        return Err(format!("{}: {e}", dst.display()));
    }
    let _ = std::fs::remove_file(&old);
    Ok(())
}

// ---------------------------------------------------------- install / remove

/// Fills an empty `[server] url` of `Program Files\ArchDesk\ArchDesk.toml`
/// (only when that file exists; other lines untouched).
fn fill_installed_server_url(url: &str) {
    if url.trim().is_empty() {
        return;
    }
    let p = program_dir().join(archdesk_config::paths::CONFIG_FILE);
    let Ok(text) = std::fs::read_to_string(&p) else {
        return;
    };
    if let Some(out) = archdesk_config::config::fill_empty_server_url(&text, url.trim()) {
        match archdesk_config::write_atomic(&p, out.as_bytes()) {
            Ok(()) => {
                tracing::info!(path = %p.display(), "installed copy's config: server URL filled")
            }
            Err(e) => tracing::warn!(error = %e, "installed copy's config not updated"),
        }
    }
}

/// Elevated part of `--install-service`: `stage` holds the config and identity
/// prepared (machine-scope DPAPI) by the non-elevated user process. Every
/// staged file is read ONCE from the checked stage (audit finding #3) before
/// anything changes; only those in-memory bytes are used.
pub fn install_from_stage(stage: &crate::svc_stage::VerifiedStage) -> Result<String, String> {
    if !is_elevated() {
        return Err("administrator rights are required".into());
    }
    let data = stage
        .read(archdesk_config::paths::CONFIG_FILE)?
        .ok_or("the staging folder holds no config")?;
    let text = std::str::from_utf8(&data).map_err(|e| format!("staged config: {e}"))?;
    let cfg = archdesk_config::config::ClientConfig::from_toml(text).map_err(|e| e.to_string())?;
    // The service's identity survives updates: never replaced by the staged
    // one; an unreadable one stops the install before anything changes.
    let staged = stage.read(crate::cli::IDENTITY_FILE)?;
    let reset = stage.read(crate::identity::RESET_MARKER)?.is_some();
    prepare_data_dir()?;
    let id_note = crate::identity::install_keep(
        &data_dir().join(crate::cli::IDENTITY_FILE),
        staged.as_deref(),
        reset,
    )?;
    let m = scm(SC_MANAGER_ALL_ACCESS)?;
    let was_running = open_service(&m, SERVICE_ALL_ACCESS).is_some_and(|s| {
        let running = state_of(&s) == Some(SERVICE_RUNNING);
        stop_and_wait(&s);
        running
    });
    drop(m);
    let dd = data_dir();
    let steps = || -> Result<(), String> {
        // Service-side state that is not part of the user's config survives updates.
        archdesk_config::write_atomic(&service_config(), &data).map_err(|e| e.to_string())?;
        set_sas_policy(cfg.unattended.allow_sas)?;
        // Re-enabling on the host is the local confirmation that lifts suspensions.
        let _ = std::fs::remove_file(dd.join(unattended::LOCKOUT_FILE));
        install_exe()?;
        // A config next to the installed exe wins over %APPDATA% for windows
        // started from Program Files (notifier Join): never leave it serverless.
        // Only a configured URL is copied: an empty one stays empty, and the
        // installed copy (same exe) resolves the built-in server itself.
        fill_installed_server_url(&cfg.server.url);
        register_service()
    };
    if let Err(e) = steps() {
        if was_running {
            start_again();
        }
        return Err(e);
    }
    audit().write(&AuditEntry::new(
        0,
        "service",
        "",
        &format!(
            "installed/updated; {} trusted device(s) with pinned keys; Ctrl+Alt+Del {}",
            unattended::pinned_devices(&cfg),
            if cfg.unattended.allow_sas {
                "enabled"
            } else {
                "disabled"
            }
        ),
    ));
    Ok(format!(
        "ArchDesk service installed and started.\n  {id_note}\n  exe   : {}\n  data  : {}\n  trusted devices with pinned keys: {}\n  Ctrl+Alt+Del (SoftwareSASGeneration): {}",
        installed_exe().display(),
        dd.display(),
        unattended::pinned_devices(&cfg),
        if cfg.unattended.allow_sas {
            "enabled"
        } else {
            "disabled"
        }
    ))
}

/// Elevated `--uninstall-service`: no service, no policy, no files left.
pub fn uninstall() -> Result<String, String> {
    if !is_elevated() {
        return Err("administrator rights are required".into());
    }
    let m = scm(SC_MANAGER_ALL_ACCESS)?;
    let mut out = String::new();
    if let Some(s) = open_service(&m, SERVICE_ALL_ACCESS | 0x0001_0000) {
        stop_and_wait(&s);
        // SAFETY: valid handle.
        if unsafe { DeleteService(s.0) } == 0 {
            return Err(format!("DeleteService: {}", last_error()));
        }
        out += "service removed\n";
    } else {
        out += "service was not installed\n";
    }
    drop(m);
    if let Err(e) = set_sas_policy(false) {
        out += &format!("warning: restoring the SAS policy failed: {e}\n");
    }
    let me = std::env::current_exe().ok();
    let pd = program_dir();
    let running_from_pd = me.as_deref().is_some_and(|m| m.starts_with(&pd));
    if running_from_pd {
        // Cannot delete the running exe: remove it at the next reboot.
        use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_DELAY_UNTIL_REBOOT, MoveFileExW};
        for p in [installed_exe(), pd.clone()] {
            let w = wide_os(&p);
            // SAFETY: valid string; null target = delete.
            unsafe { MoveFileExW(w.as_ptr(), std::ptr::null(), MOVEFILE_DELAY_UNTIL_REBOOT) };
        }
        out += &format!("{} is removed at the next reboot\n", pd.display());
    } else if pd.exists() {
        std::fs::remove_dir_all(&pd).map_err(|e| format!("{}: {e}", pd.display()))?;
        out += &format!("removed {}\n", pd.display());
    }
    let dd = data_dir();
    if dd.exists() {
        std::fs::remove_dir_all(&dd).map_err(|e| format!("{}: {e}", dd.display()))?;
        out += &format!("removed {}\n", dd.display());
    }
    out += "The portable ArchDesk.exe keeps its own ID and settings.";
    Ok(out)
}

/// Elevated `--stop-service` (Settings > Security toggle off, 2026-11-29):
/// the service stops and is set to manual start, so it stays off after a
/// reboot; files, config, identity and the SAS policy stay. Turning it on
/// again (`--install-service`) sets automatic start and starts it.
pub fn stop_service() -> Result<String, String> {
    if !is_elevated() {
        return Err("administrator rights are required".into());
    }
    let m = scm(SC_MANAGER_ALL_ACCESS)?;
    let Some(s) = open_service(&m, SERVICE_ALL_ACCESS) else {
        return Ok("service was not installed".into());
    };
    // SAFETY: valid handle; SERVICE_NO_CHANGE / null = unchanged.
    let ok = unsafe {
        ChangeServiceConfigW(
            s.0,
            SERVICE_NO_CHANGE,
            SERVICE_DEMAND_START,
            SERVICE_NO_CHANGE,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if ok == 0 {
        return Err(format!("ChangeServiceConfig: {}", last_error()));
    }
    stop_and_wait(&s);
    let stopped = matches!(state_of(&s), Some(SERVICE_STOPPED) | None);
    audit().write(&AuditEntry::new(
        0,
        "service",
        "",
        "stopped from Settings (manual start)",
    ));
    if stopped {
        Ok("ArchDesk service stopped; it stays installed and does not start with Windows until it is turned on again.".into())
    } else {
        Err("the service did not stop within 20 s (set to manual start)".into())
    }
}

/// Elevated `--revoke-all` for the service config (+ lockout state).
pub fn revoke_all_service() -> Result<usize, String> {
    let p = service_config();
    if !p.exists() {
        return Ok(0);
    }
    let mut c =
        archdesk_config::config::ClientConfig::load_or_create(&p).map_err(|e| e.to_string())?;
    let n = unattended::revoke_all(&mut c);
    c.save(&p).map_err(|e| e.to_string())?;
    let _ = std::fs::remove_file(data_dir().join(unattended::LOCKOUT_FILE));
    audit().write(&AuditEntry::new(
        0,
        "service",
        "",
        &format!("all trusted devices revoked ({n})"),
    ));
    Ok(n)
}

// ------------------------------------------------------------- WTS sessions

pub fn console_session() -> u32 {
    // SAFETY: trivial.
    unsafe { WTSGetActiveConsoleSessionId() }
}

pub fn sessions() -> Vec<WinSession> {
    let mut out = Vec::new();
    let mut info: *mut WTS_SESSION_INFOW = std::ptr::null_mut();
    let mut n = 0u32;
    // SAFETY: OS-allocated array freed with WTSFreeMemory.
    unsafe {
        if WTSEnumerateSessionsW(std::ptr::null_mut(), 0, 1, &mut info, &mut n) == 0 {
            return out;
        }
        for s in std::slice::from_raw_parts(info, n as usize) {
            let station = from_wide_ptr(s.pWinStationName);
            let mut p: windows_sys::core::PWSTR = std::ptr::null_mut();
            let mut len = 0u32;
            let user = if WTSQuerySessionInformationW(
                std::ptr::null_mut(),
                s.SessionId,
                WTSUserName,
                &mut p,
                &mut len,
            ) != 0
            {
                let u = from_wide_ptr(p);
                WTSFreeMemory(p.cast());
                u
            } else {
                String::new()
            };
            out.push(WinSession {
                id: s.SessionId,
                state: s.State as u32,
                user,
                remote: station.to_ascii_lowercase().starts_with("rdp"),
            });
        }
        WTSFreeMemory(info.cast());
    }
    out
}

/// Moves session `from` (disconnected RDP) to the console (opt-in policy).
pub fn connect_to_console(from: u32) -> Result<(), String> {
    let empty = wide("");
    // SAFETY: valid args; runs as SYSTEM.
    if unsafe { WTSConnectSessionW(from, console_session(), empty.as_ptr(), 0) } == 0 {
        return Err(format!("WTSConnectSession: {}", last_error()));
    }
    Ok(())
}

// ------------------------------------------------------------- helper launch

pub struct HelperProc {
    pub process: HANDLE,
    pub pid: u32,
    pub to_helper: File,
    pub from_helper: File,
}

// SAFETY: a process handle is usable from any thread.
unsafe impl Send for HelperProc {}

impl HelperProc {
    /// Asks the helper to exit (closing its input), then terminates it.
    pub fn stop(self) {
        let HelperProc {
            process,
            mut to_helper,
            from_helper,
            pid,
        } = self;
        tracing::info!(pid, "stopping the helper");
        let _ =
            crate::helper_ipc::send_to_helper(&mut to_helper, &crate::helper_ipc::ToHelper::End);
        drop(to_helper);
        // SAFETY: our process handle.
        unsafe {
            if WaitForSingleObject(process, 1500) != WAIT_OBJECT_0 {
                TerminateProcess(process, 1);
            }
            CloseHandle(process);
        }
        drop(from_helper);
    }
}

/// An anonymous pipe with both ends NOT inheritable: the child's end is made
/// inheritable only right before CreateProcess (audit #13), so other launches
/// in the service never see it.
fn pipe() -> Result<(HANDLE, HANDLE), String> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: std::ptr::null_mut(),
        bInheritHandle: 0,
    };
    let (mut r, mut w): (HANDLE, HANDLE) = (std::ptr::null_mut(), std::ptr::null_mut());
    // SAFETY: valid out-params.
    if unsafe { CreatePipe(&mut r, &mut w, &sa, 1 << 20) } == 0 {
        return Err(format!("CreatePipe: {}", last_error()));
    }
    Ok((r, w))
}

/// Starts `ArchDesk.exe --helper` as SYSTEM in `session` (never 0) on
/// `winsta0\default` with inherited pipe ends. The helper inherits exactly
/// its two pipe ends (`down_r`, `up_w`, passed by value in `--ipc`) through a
/// `PROC_THREAD_ATTRIBUTE_HANDLE_LIST` (audit #13). The helper itself follows
/// the input desktop (Winlogon / UAC secure desktop).
pub fn launch_helper(session: u32, cfg: &Path) -> Result<HelperProc, String> {
    if session == 0 || session == unattended::NO_SESSION {
        return Err("no interactive session to capture (never session 0)".into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let (down_r, down_w) = pipe()?;
    let (up_r, up_w) = match pipe() {
        Ok(p) => p,
        Err(e) => {
            // SAFETY: handles owned here.
            unsafe {
                CloseHandle(down_r);
                CloseHandle(down_w);
            }
            return Err(e);
        }
    };
    let close = |hs: &[HANDLE]| {
        for h in hs {
            // SAFETY: handles owned here.
            unsafe { CloseHandle(*h) };
        }
    };
    // SYSTEM token moved to the target session.
    let mut tok: HANDLE = std::ptr::null_mut();
    let mut dup: HANDLE = std::ptr::null_mut();
    // SAFETY: token calls with valid out-params.
    let ok = unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_SESSIONID,
            &mut tok,
        ) != 0
            && DuplicateTokenEx(
                tok,
                0x0200_0000, // MAXIMUM_ALLOWED
                std::ptr::null(),
                SecurityImpersonation,
                TokenPrimary,
                &mut dup,
            ) != 0
            && SetTokenInformation(dup, TokenSessionId, (&raw const session).cast(), 4) != 0
    };
    if !tok.is_null() {
        close(&[tok]);
    }
    if !ok {
        let e = last_error();
        if !dup.is_null() {
            close(&[dup]);
        }
        close(&[down_r, down_w, up_r, up_w]);
        return Err(format!("helper token for session {session}: {e}"));
    }
    let mut cmd = wide(&format!(
        "\"{}\" --helper --ipc {},{} --config \"{}\"",
        exe.display(),
        down_r as usize,
        up_w as usize,
        cfg.display()
    ));
    let mut desktop = wide("winsta0\\default");
    // SAFETY: zeroed POD structs.
    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = size_of::<STARTUPINFOW>() as u32;
    si.lpDesktop = desktop.as_mut_ptr();
    // The child's ends become inheritable only now, and only they are listed.
    let list = crate::inherit::set_inheritable(down_r, true)
        .and_then(|()| crate::inherit::set_inheritable(up_w, true))
        .and_then(|()| crate::inherit::HandleList::new(&[down_r, up_w]));
    let mut list = match list {
        Ok(l) => l,
        Err(e) => {
            close(&[dup, down_r, down_w, up_r, up_w]);
            return Err(format!("helper handle list: {e}"));
        }
    };
    let six = list.startup_info(si);
    // SAFETY: zeroed POD out-param.
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: valid token, mutable command line, extended startup info whose
    // attribute list (`list`) and desktop string outlive the call.
    let ok = unsafe {
        CreateProcessAsUserW(
            dup,
            std::ptr::null(),
            cmd.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            1,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT | crate::inherit::FLAGS,
            std::ptr::null(),
            std::ptr::null(),
            (&raw const six).cast(),
            &mut pi,
        )
    };
    let err = last_error();
    drop(list);
    close(&[dup, down_r, up_w]);
    if ok == 0 {
        close(&[down_w, up_r]);
        return Err(format!("CreateProcessAsUser (session {session}): {err}"));
    }
    close(&[pi.hThread]);
    tracing::info!(session, pid = pi.dwProcessId, "helper started");
    // SAFETY: we own these pipe ends now.
    let (to_helper, from_helper) = unsafe {
        (
            File::from_raw_handle(down_w as _),
            File::from_raw_handle(up_r as _),
        )
    };
    Ok(HelperProc {
        process: pi.hProcess,
        pid: pi.dwProcessId,
        to_helper,
        from_helper,
    })
}

/// A user is logged on to `session` (WTSQueryUserToken works there).
pub fn user_logged_on(session: u32) -> bool {
    if session == 0 || session == unattended::NO_SESSION {
        return false;
    }
    let mut tok: HANDLE = std::ptr::null_mut();
    // SAFETY: plain query; the token is closed.
    unsafe {
        if WTSQueryUserToken(session, &mut tok) != 0 && !tok.is_null() {
            CloseHandle(tok);
            true
        } else {
            false
        }
    }
}

/// The notifier agent process (`--tray-agent`, runs as the logged-on user).
pub struct AgentProc {
    process: HANDLE,
    pub pid: u32,
}

// SAFETY: a process handle is usable from any thread.
unsafe impl Send for AgentProc {}

impl AgentProc {
    /// Exit code once the process ended.
    pub fn exited(&self) -> Option<u32> {
        let mut code = 0u32;
        // SAFETY: our process handle.
        unsafe {
            (WaitForSingleObject(self.process, 0) == WAIT_OBJECT_0
                && GetExitCodeProcess(self.process, &mut code) != 0)
                .then_some(code)
        }
    }

    pub fn kill(self) {
        tracing::info!(pid = self.pid, "stopping the notifier");
        // SAFETY: our process handle (closed by Drop).
        unsafe { TerminateProcess(self.process, 0) };
    }
}

impl Drop for AgentProc {
    fn drop(&mut self) {
        // SAFETY: our process handle.
        unsafe { CloseHandle(self.process) };
    }
}

/// Starts `ArchDesk.exe --tray-agent` as the user logged on to `session`
/// (own token and environment, so it reads that user's config).
pub fn launch_agent(session: u32, server: &str) -> Result<AgentProc, String> {
    use windows_sys::Win32::System::Environment::{
        CreateEnvironmentBlock, DestroyEnvironmentBlock,
    };
    if session == 0 || session == unattended::NO_SESSION {
        return Err("no interactive session (never session 0)".into());
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut tok: HANDLE = std::ptr::null_mut();
    // SAFETY: plain query; the token is closed below.
    if unsafe { WTSQueryUserToken(session, &mut tok) } == 0 || tok.is_null() {
        return Err(format!("no user logged on in session {session}"));
    }
    let mut env: *mut c_void = std::ptr::null_mut();
    // SAFETY: the user's token; the block is destroyed below.
    let has_env = unsafe { CreateEnvironmentBlock(&mut env, tok, 0) } != 0;
    // The service's server URL: the agent's own config may have none.
    let srv = if server.trim().is_empty() || server.contains('"') {
        String::new()
    } else {
        format!(" --server \"{}\"", server.trim())
    };
    let mut cmd = wide(&format!("\"{}\" --tray-agent{srv}", exe.display()));
    let mut desktop = wide("winsta0\\default");
    // SAFETY: zeroed POD structs.
    let mut si: STARTUPINFOW = unsafe { std::mem::zeroed() };
    si.cb = size_of::<STARTUPINFOW>() as u32;
    si.lpDesktop = desktop.as_mut_ptr();
    // SAFETY: zeroed POD out-param.
    let mut pi: PROCESS_INFORMATION = unsafe { std::mem::zeroed() };
    // SAFETY: valid token, mutable command line, startup info, env block.
    let ok = unsafe {
        CreateProcessAsUserW(
            tok,
            std::ptr::null(),
            cmd.as_mut_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            0,
            CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            if has_env { env } else { std::ptr::null() },
            std::ptr::null(),
            &si,
            &mut pi,
        )
    };
    let err = last_error();
    // SAFETY: owned here.
    unsafe {
        if has_env {
            DestroyEnvironmentBlock(env);
        }
        CloseHandle(tok);
    }
    if ok == 0 {
        return Err(format!("notifier start (session {session}): {err}"));
    }
    // SAFETY: not needed.
    unsafe { CloseHandle(pi.hThread) };
    tracing::info!(session, pid = pi.dwProcessId, "notifier started");
    Ok(AgentProc {
        process: pi.hProcess,
        pid: pi.dwProcessId,
    })
}

// ------------------------------------------------------- service dispatcher

/// Events from the SCM control handler to the service loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ctrl {
    Stop,
    Session(Wts),
}

static CTRL_TX: OnceLock<Mutex<Option<Sender<Ctrl>>>> = OnceLock::new();
static STATUS_HANDLE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static SERVICE_BODY: OnceLock<Box<dyn Fn(std::sync::mpsc::Receiver<Ctrl>) + Send + Sync>> =
    OnceLock::new();

fn report(state: u32, exit: u32) {
    let h = STATUS_HANDLE.load(std::sync::atomic::Ordering::Relaxed);
    if h == 0 {
        return;
    }
    let st = SERVICE_STATUS {
        dwServiceType: SERVICE_WIN32_OWN_PROCESS,
        dwCurrentState: state,
        dwControlsAccepted: if state == SERVICE_RUNNING {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
        } else {
            0
        },
        dwWin32ExitCode: exit,
        dwServiceSpecificExitCode: 0,
        dwCheckPoint: 0,
        dwWaitHint: if state == SERVICE_RUNNING { 0 } else { 10_000 },
    };
    // SAFETY: handle from RegisterServiceCtrlHandlerExW.
    unsafe { SetServiceStatus(h as SERVICE_STATUS_HANDLE, &st) };
}

fn send_ctrl(c: Ctrl) {
    if let Some(m) = CTRL_TX.get()
        && let Ok(g) = m.lock()
        && let Some(tx) = g.as_ref()
    {
        let _ = tx.send(c);
    }
}

unsafe extern "system" fn handler(
    control: u32,
    event: u32,
    data: *mut c_void,
    _: *mut c_void,
) -> u32 {
    match control {
        SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
            report(SERVICE_STOP_PENDING, 0);
            send_ctrl(Ctrl::Stop);
            NO_ERROR
        }
        SERVICE_CONTROL_SESSIONCHANGE => {
            let sid = if data.is_null() {
                unattended::NO_SESSION
            } else {
                // SAFETY: the SCM passes a WTSSESSION_NOTIFICATION for this control.
                unsafe { (*data.cast::<WTSSESSION_NOTIFICATION>()).dwSessionId }
            };
            send_ctrl(Ctrl::Session(Wts::from_raw(event, sid)));
            NO_ERROR
        }
        SERVICE_CONTROL_INTERROGATE => NO_ERROR,
        _ => ERROR_CALL_NOT_IMPLEMENTED,
    }
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut windows_sys::core::PWSTR) {
    let name = wide(SERVICE_NAME);
    // SAFETY: valid name and handler.
    let h =
        unsafe { RegisterServiceCtrlHandlerExW(name.as_ptr(), Some(handler), std::ptr::null()) };
    if h.is_null() {
        return;
    }
    STATUS_HANDLE.store(h as usize, std::sync::atomic::Ordering::Relaxed);
    report(SERVICE_START_PENDING, 0);
    let _ = crate::unattended::EVENT_SINK.set(event_log);
    // H3: never run on (or read config from) a directory a user controls.
    if let Err(e) = verify_data_dir() {
        tracing::error!(error = %e, "service data directory is not protected: refusing to run (reinstall with --install-service)");
        report(SERVICE_STOPPED, ERROR_ACCESS_DENIED);
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    if let Ok(mut g) = CTRL_TX.get_or_init(|| Mutex::new(None)).lock() {
        *g = Some(tx);
    }
    report(SERVICE_RUNNING, 0);
    if let Some(body) = SERVICE_BODY.get() {
        body(rx);
    }
    report(SERVICE_STOPPED, 0);
}

/// `--service`: runs under the SCM until stopped; `body` is the service loop.
pub fn dispatch(
    body: Box<dyn Fn(std::sync::mpsc::Receiver<Ctrl>) + Send + Sync>,
) -> Result<(), String> {
    let _ = SERVICE_BODY.set(body);
    let mut name = wide(SERVICE_NAME);
    let table = [
        SERVICE_TABLE_ENTRYW {
            lpServiceName: name.as_mut_ptr(),
            lpServiceProc: Some(service_main),
        },
        SERVICE_TABLE_ENTRYW {
            lpServiceName: std::ptr::null_mut(),
            lpServiceProc: None,
        },
    ];
    // SAFETY: valid, NUL-terminated table; blocks until the service stops.
    if unsafe { StartServiceCtrlDispatcherW(table.as_ptr()) } == 0 {
        return Err(format!(
            "--service is started by the Windows service manager only ({})",
            last_error()
        ));
    }
    Ok(())
}

/// Read by the UI: `key=value` lines in `public\status.txt`.
pub fn read_public_status() -> Vec<(String, String)> {
    std::fs::read_to_string(public_dir().join(STATUS_FILE))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect()
}

// ------------------------------------------------- interactive user identity

/// Reverts the thread to the service identity and closes the user token.
struct AsUser(HANDLE);

impl Drop for AsUser {
    fn drop(&mut self) {
        // SAFETY: undo of ImpersonateLoggedOnUser on this thread; our token.
        unsafe {
            RevertToSelf();
            CloseHandle(self.0);
        }
    }
}

/// Token of the user logged on to the console session (None: logon screen).
fn console_user_token() -> Option<HANDLE> {
    // SAFETY: plain WTS queries; the token is owned by the caller.
    unsafe {
        let sid = WTSGetActiveConsoleSessionId();
        if sid == u32::MAX {
            return None;
        }
        let mut tok: HANDLE = std::ptr::null_mut();
        (WTSQueryUserToken(sid, &mut tok) != 0 && !tok.is_null()).then_some(tok)
    }
}

/// Runs the calling thread as the logged-on interactive user until the
/// returned guard is dropped (file manager in unattended sessions).
pub fn enter_console_user() -> Result<Box<dyn std::any::Any>, String> {
    let tok = console_user_token().ok_or_else(|| "no user is logged on".to_string())?;
    // SAFETY: valid primary token of the console user; reverted by the guard.
    if unsafe { ImpersonateLoggedOnUser(tok) } == 0 {
        // SAFETY: our token.
        unsafe { CloseHandle(tok) };
        return Err("could not act as the logged-on user".into());
    }
    Ok(Box::new(AsUser(tok)))
}

/// Known folders (Desktop, Downloads, ...) of the logged-on interactive user.
pub fn console_user_places() -> Vec<archdesk_proto::peer::FsEntry> {
    let Some(tok) = console_user_token() else {
        return Vec::new();
    };
    let v = crate::places::known_places(tok);
    // SAFETY: our token.
    unsafe { CloseHandle(tok) };
    v
}

/// Profile folder of the logged-on interactive user.
pub fn console_user_home() -> Option<PathBuf> {
    let tok = console_user_token()?;
    let mut buf = vec![0u16; 1024];
    let mut len = buf.len() as u32;
    // SAFETY: valid token and buffer of `len` characters.
    let ok = unsafe {
        let ok = windows_sys::Win32::UI::Shell::GetUserProfileDirectoryW(
            tok,
            buf.as_mut_ptr(),
            &mut len,
        );
        CloseHandle(tok);
        ok
    };
    (ok != 0).then(|| {
        let n = buf.iter().position(|c| *c == 0).unwrap_or(0);
        PathBuf::from(String::from_utf16_lossy(&buf[..n]))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn companion_acl_names_only_the_console_user() {
        assert_eq!(companion_sddl(None), "D:P(A;;FA;;;SY)(A;;FA;;;BA)");
        assert_eq!(
            companion_sddl(Some("S-1-5-21-1-2-3-1001")),
            "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FR;;;S-1-5-21-1-2-3-1001)"
        );
        // Anything but a plain SID string is dropped (no ACE injection).
        assert_eq!(
            companion_sddl(Some("S-1-1-0)(A;;FA;;;WD")),
            "D:P(A;;FA;;;SY)(A;;FA;;;BA)"
        );
        assert!(!companion_sddl(Some("S-1-5-32-545")).contains("BU"));
    }

    /// H3: an admin-owned data dir is repaired in place (identity kept); a
    /// squatted one (owned by someone else) moves aside; links are unlinked.
    #[test]
    fn data_dir_is_repaired_in_place_and_squatters_move_aside() {
        assert_eq!(
            dir_action(true, false, Some((true, false))),
            DirAction::Keep
        );
        assert_eq!(
            dir_action(true, false, Some((true, true))),
            DirAction::RepairAcl
        );
        assert_eq!(
            dir_action(true, false, Some((false, false))),
            DirAction::MoveAside
        );
        assert_eq!(
            dir_action(true, false, Some((false, true))),
            DirAction::MoveAside
        );
        assert_eq!(dir_action(true, false, None), DirAction::MoveAside);
        assert_eq!(
            dir_action(true, true, Some((true, false))),
            DirAction::RemoveLink
        );
        assert_eq!(dir_action(false, false, None), DirAction::RemoveLink);
        // The live query on a folder of this test: a decision, never an error.
        let d = std::env::temp_dir().join(format!("archdesk-h3-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        let st = sec_state(&d).expect("security query");
        let a = dir_action(true, false, Some(st));
        assert_ne!(a, DirAction::RemoveLink);
        let _ = std::fs::remove_dir_all(&d);
    }
    /// L9: the service paths come from the known-folder API (an attacker-set
    /// %ProgramData% in the elevated installer's environment is ignored).
    #[test]
    fn service_paths_are_known_folders() {
        let d = data_dir();
        assert!(
            d.is_absolute() && d.ends_with("ArchDesk"),
            "{}",
            d.display()
        );
        assert!(d.parent().is_some_and(Path::exists));
        assert!(program_dir().parent().is_some_and(Path::exists));
        if let Some(env) = std::env::var_os("ProgramData") {
            assert_eq!(d.parent().unwrap(), Path::new(&env));
        }
    }

    /// H3: a directory a standard user created (owner = that user, user
    /// write ACEs inherited from its parent) is never accepted as the
    /// service data directory.
    #[test]
    fn user_created_directory_is_not_trusted() {
        let d = std::env::temp_dir().join(format!("archdesk-squat-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&d);
        assert!(dir_check(&d, false).is_err(), "user-writable dir accepted");
        let f = d.join("ArchDesk.toml");
        std::fs::write(&f, "[unattended]\nallow = true\n").unwrap();
        assert!(dir_check(&f, false).is_err(), "user-owned config accepted");
        let _ = std::fs::remove_dir_all(&d);
        assert!(full_sddl(SDDL_PRIVATE).starts_with("O:BA"));
    }
}
