//! Staging folder of `--install-service` (audit finding #3).
//!
//! The non-elevated step writes the service config and identity
//! (machine-scope DPAPI: any local account could decrypt them) into a fresh
//! folder under the installing user's own `%LOCALAPPDATA%` (never the
//! portable data dir, which may be shared): random name, created atomically
//! with a PROTECTED DACL (full control for the installing user, SYSTEM and
//! Administrators only; owner = the user). The elevated step
//! ([`VerifiedStage::open`]) opens the folder and each file WITHOUT following
//! reparse points, checks owner + DACL on the opened handles and reads each
//! file once into memory; any mismatch is an error (no fallback).

use std::ffi::c_void;
use std::io::Read;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};

use windows_sys::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, GENERIC_READ, HANDLE, INVALID_HANDLE_VALUE,
    LocalFree,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSidToSidW, GetSecurityInfo, SE_FILE_OBJECT,
};
use windows_sys::Win32::Security::{
    ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetLengthSid,
    GetSecurityDescriptorControl, GetTokenInformation, IsValidSid, OWNER_SECURITY_INFORMATION,
    PSECURITY_DESCRIPTOR, PSID, SE_DACL_PRESENT, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES,
    TOKEN_QUERY, TOKEN_USER, TokenUser, WinBuiltinAdministratorsSid, WinLocalSystemSid,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
    FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FILE_STANDARD_INFO, FileAttributeTagInfo, FileStandardInfo, GetFileInformationByHandleEx,
    GetFinalPathNameByHandleW, OPEN_EXISTING, READ_CONTROL, SYNCHRONIZE,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::service_win::{well_known, wide, with_sd};

/// Name prefix of a staging folder (`<prefix><32 hex>`).
pub const STAGE_PREFIX: &str = "ArchDesk-svc-stage-";
/// Exit code of the elevated step when it rejects the staging folder (it then
/// writes no result file: the folder is not trusted).
pub const STAGE_REJECTED_EXIT: u8 = 3;

const ACE_ALLOWED: u8 = 0;
const ACE_DENIED: u8 = 1;

fn wide_path(p: &Path) -> Vec<u16> {
    wide(&p.to_string_lossy())
}

fn os_error() -> std::io::Error {
    std::io::Error::last_os_error()
}

/// A plain `S-1-...` string (no SDDL injection through the command line).
fn plain_sid(s: &str) -> bool {
    s.len() > 4 && s.starts_with("S-1-") && s[4..].chars().all(|c| c.is_ascii_digit() || c == '-')
}

/// Descriptor of a staging folder: owner and full control for `user_sid`,
/// SYSTEM and Administrators; protected (nothing inherited from the parent);
/// files created inside inherit the three ACEs.
pub fn stage_sddl(user_sid: &str) -> Result<String, String> {
    if !plain_sid(user_sid) {
        return Err(format!("not a SID: {user_sid:?}"));
    }
    Ok(format!(
        "O:{user_sid}D:P(A;OICI;FA;;;{user_sid})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
    ))
}

fn sid_to_string(sid: PSID) -> Option<String> {
    let mut s: *mut u16 = std::ptr::null_mut();
    // SAFETY: `sid` is a valid SID owned by the caller; the string is freed
    // with LocalFree after it is copied.
    unsafe {
        if ConvertSidToStringSidW(sid, &mut s) == 0 || s.is_null() {
            return None;
        }
        let mut n = 0;
        while *s.add(n) != 0 {
            n += 1;
        }
        let out = String::from_utf16_lossy(std::slice::from_raw_parts(s, n));
        LocalFree(s.cast());
        Some(out)
    }
}

/// String SID of this process's token user (the installing account).
pub fn current_user_sid() -> Result<String, String> {
    // SAFETY: token handle owned by `OwnedHandle`; TokenUser read into an
    // 8-byte aligned buffer of the size the first call reported.
    unsafe {
        let mut tok: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) == 0 {
            return Err(format!("OpenProcessToken: {}", os_error()));
        }
        let tok = OwnedHandle::from_raw_handle(tok);
        let mut need = 0u32;
        GetTokenInformation(
            tok.as_raw_handle(),
            TokenUser,
            std::ptr::null_mut(),
            0,
            &mut need,
        );
        let mut buf = vec![0u64; (need as usize).div_ceil(8).max(16)];
        if GetTokenInformation(
            tok.as_raw_handle(),
            TokenUser,
            buf.as_mut_ptr().cast(),
            (buf.len() * 8) as u32,
            &mut need,
        ) == 0
        {
            return Err(format!("GetTokenInformation: {}", os_error()));
        }
        let tu = &*(buf.as_ptr() as *const TOKEN_USER);
        sid_to_string(tu.User.Sid).ok_or_else(|| "the token user SID is unreadable".into())
    }
}

/// Where staging folders go: the invoking user's `%LOCALAPPDATA%` (known
/// folder, private to that user by default), `%TEMP%` as a fallback.
pub fn stage_parent() -> PathBuf {
    use windows_sys::Win32::System::Com::CoTaskMemFree;
    use windows_sys::Win32::UI::Shell::{FOLDERID_LocalAppData, SHGetKnownFolderPath};
    let mut p: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: out-pointer freed with CoTaskMemFree (null-safe); the string is
    // NUL-terminated when the call succeeds.
    let out = unsafe {
        let hr = SHGetKnownFolderPath(&FOLDERID_LocalAppData, 0, std::ptr::null_mut(), &mut p);
        let s = (hr == 0 && !p.is_null()).then(|| {
            let mut n = 0;
            while *p.add(n) != 0 {
                n += 1;
            }
            PathBuf::from(String::from_utf16_lossy(std::slice::from_raw_parts(p, n)))
        });
        CoTaskMemFree(p.cast());
        s
    };
    out.filter(|p| p.is_absolute() && p.is_dir())
        .unwrap_or_else(std::env::temp_dir)
}

/// Creates `d` with the descriptor `sddl` in one call; fails if `d` exists.
fn create_dir_sddl(d: &Path, sddl: &str) -> Result<(), String> {
    let p = wide_path(d);
    let ok = with_sd(sddl, |sd| {
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        // SAFETY: valid NUL-terminated path and attributes alive for the call.
        unsafe { CreateDirectoryW(p.as_ptr(), &sa) }
    })?;
    if ok == 0 {
        return Err(format!("{}: {}", d.display(), os_error()));
    }
    Ok(())
}

/// Creates a fresh staging folder in `parent` for `user_sid` (random name,
/// protected DACL set at creation, fails if the name exists).
pub fn create_stage(parent: &Path, user_sid: &str) -> Result<PathBuf, String> {
    let sddl = stage_sddl(user_sid)?;
    let mut r = [0u8; 16];
    getrandom::fill(&mut r).map_err(|e| format!("OS RNG: {e}"))?;
    let name: String = r.iter().map(|b| format!("{b:02x}")).collect();
    let d = parent.join(format!("{STAGE_PREFIX}{name}"));
    create_dir_sddl(&d, &sddl)?;
    Ok(d)
}

/// Deletes a staging folder (it holds DPAPI blobs) and checks that it is gone.
pub fn remove_stage(d: &Path) -> Result<(), String> {
    let r = std::fs::remove_dir_all(d);
    if std::fs::symlink_metadata(d).is_ok() {
        let why = r
            .err()
            .map_or_else(|| "still present".to_owned(), |e| e.to_string());
        return Err(format!("{}: not deleted ({why})", d.display()));
    }
    Ok(())
}

/// A SID copied out of an OS allocation.
struct Sid(Vec<u8>);

impl Sid {
    fn parse(s: &str) -> Result<Self, String> {
        if !plain_sid(s) {
            return Err(format!("expected owner is not a SID: {s:?}"));
        }
        let w = wide(s);
        let mut p: PSID = std::ptr::null_mut();
        // SAFETY: valid string; the OS SID is copied and freed with LocalFree.
        unsafe {
            if ConvertStringSidToSidW(w.as_ptr(), &mut p) == 0 || p.is_null() {
                return Err(format!("expected owner {s:?}: {}", os_error()));
            }
            let ok = IsValidSid(p) != 0;
            let n = GetLengthSid(p) as usize;
            let out = std::slice::from_raw_parts(p as *const u8, n).to_vec();
            LocalFree(p);
            if !ok {
                return Err(format!("expected owner {s:?} is not a valid SID"));
            }
            Ok(Self(out))
        }
    }

    fn psid(&self) -> PSID {
        self.0.as_ptr() as PSID
    }
}

/// The installing user, SYSTEM and Administrators: the only principals that
/// may own a staging folder / file or appear in an allow ACE.
struct Principals {
    user: Sid,
    sy: Vec<u8>,
    ba: Vec<u8>,
}

impl Principals {
    fn new(user_sid: &str) -> Result<Self, String> {
        Ok(Self {
            user: Sid::parse(user_sid)?,
            sy: well_known(WinLocalSystemSid),
            ba: well_known(WinBuiltinAdministratorsSid),
        })
    }

    fn trusted(&self, sid: PSID) -> bool {
        // SAFETY: all SIDs are valid for the duration of the call.
        unsafe {
            EqualSid(sid, self.user.psid()) != 0
                || EqualSid(sid, self.sy.as_ptr() as PSID) != 0
                || EqualSid(sid, self.ba.as_ptr() as PSID) != 0
        }
    }
}

/// Owner and DACL of an opened handle: owner is one of `p`; a DACL is
/// present (and protected when `protected`); every allow ACE names one of
/// `p` (any right for anyone else, read included, is refused: the blobs are
/// readable by any account on this PC); only allow / deny ACEs.
fn check_security(h: HANDLE, what: &Path, p: &Principals, protected: bool) -> Result<(), String> {
    let mut owner: PSID = std::ptr::null_mut();
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    // SAFETY: `h` is an open handle with READ_CONTROL; the out-pointers point
    // into `sd`, freed with LocalFree below.
    let r = unsafe {
        GetSecurityInfo(
            h,
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            &mut dacl,
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    if r != 0 {
        return Err(format!(
            "{}: security query failed ({})",
            what.display(),
            std::io::Error::from_raw_os_error(r as i32)
        ));
    }
    // SAFETY: `sd` / `owner` / `dacl` come from GetSecurityInfo above and
    // stay valid until LocalFree; ACEs are read through GetAce.
    let res = unsafe {
        (|| {
            if owner.is_null() || !p.trusted(owner) {
                let o = if owner.is_null() {
                    "none".to_owned()
                } else {
                    sid_to_string(owner).unwrap_or_else(|| "?".into())
                };
                return Err(format!(
                    "owner {o} is not the installing user, SYSTEM or Administrators"
                ));
            }
            let (mut ctl, mut rev) = (0u16, 0u32);
            if GetSecurityDescriptorControl(sd, &mut ctl, &mut rev) == 0 {
                return Err(format!("security descriptor: {}", os_error()));
            }
            if ctl & SE_DACL_PRESENT == 0 || dacl.is_null() {
                return Err("no DACL (full access for everyone)".into());
            }
            if protected && ctl & SE_DACL_PROTECTED == 0 {
                return Err("the DACL is not protected (inherits from the parent)".into());
            }
            for i in 0..u32::from((*dacl).AceCount) {
                let mut ace: *mut c_void = std::ptr::null_mut();
                if GetAce(dacl, i, &mut ace) == 0 || ace.is_null() {
                    return Err(format!("ACE {i} unreadable"));
                }
                let t = (*(ace as *const ACE_HEADER)).AceType;
                match t {
                    ACE_ALLOWED => {
                        let a = &*(ace as *const ACCESS_ALLOWED_ACE);
                        let sid = (&raw const a.SidStart) as PSID;
                        if !p.trusted(sid) {
                            return Err(format!(
                                "the DACL grants access (mask {:#x}) to {}",
                                a.Mask,
                                sid_to_string(sid).unwrap_or_else(|| "?".into())
                            ));
                        }
                    }
                    ACE_DENIED => {}
                    t => return Err(format!("unexpected ACE type {t} in the DACL")),
                }
            }
            Ok(())
        })()
    };
    // SAFETY: allocated by GetSecurityInfo.
    unsafe { LocalFree(sd) };
    res.map_err(|e| format!("{}: {e}", what.display()))
}

fn attr_tag(h: HANDLE) -> Result<u32, String> {
    let mut i = FILE_ATTRIBUTE_TAG_INFO {
        FileAttributes: 0,
        ReparseTag: 0,
    };
    // SAFETY: open handle; buffer of the right type and size.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            h,
            FileAttributeTagInfo,
            (&raw mut i).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(format!("attributes: {}", os_error()));
    }
    Ok(i.FileAttributes)
}

fn final_path(h: HANDLE) -> Result<String, String> {
    let mut buf = vec![0u16; 1024];
    loop {
        // SAFETY: open handle; buffer length passed in characters.
        let n =
            unsafe { GetFinalPathNameByHandleW(h, buf.as_mut_ptr(), buf.len() as u32, 0) } as usize;
        if n == 0 {
            return Err(format!("final path: {}", os_error()));
        }
        if n < buf.len() {
            return Ok(String::from_utf16_lossy(&buf[..n]));
        }
        buf.resize(n + 1, 0);
    }
}

/// Opens `p` without following a reparse point (`dir`: a directory handle
/// that forbids rename / delete while it is open).
fn open_no_follow(p: &Path, dir: bool) -> Result<OwnedHandle, std::io::Error> {
    let w = wide_path(p);
    let (access, share, flags) = if dir {
        (
            READ_CONTROL | FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
        )
    } else {
        (
            GENERIC_READ | READ_CONTROL,
            FILE_SHARE_READ,
            FILE_FLAG_OPEN_REPARSE_POINT,
        )
    };
    // SAFETY: valid NUL-terminated path; the handle is owned by OwnedHandle.
    unsafe {
        let h = CreateFileW(
            w.as_ptr(),
            access,
            share,
            std::ptr::null(),
            OPEN_EXISTING,
            flags,
            std::ptr::null_mut(),
        );
        if h == INVALID_HANDLE_VALUE || h.is_null() {
            return Err(os_error());
        }
        Ok(OwnedHandle::from_raw_handle(h))
    }
}

/// A staging folder opened and checked by the elevated step. The directory
/// handle stays open (no delete sharing) so the folder cannot be renamed or
/// replaced while files are read from it.
pub struct VerifiedStage {
    dir: OwnedHandle,
    final_dir: String,
    who: Principals,
}

impl VerifiedStage {
    /// Opens and checks `path`; `user_sid` is the installing user (passed by
    /// the non-elevated step). Any problem is an error.
    pub fn open(path: &Path, user_sid: &str) -> Result<Self, String> {
        let who = Principals::new(user_sid)?;
        let dir = open_no_follow(path, true).map_err(|e| format!("{}: {e}", path.display()))?;
        let h = dir.as_raw_handle();
        let a = attr_tag(h).map_err(|e| format!("{}: {e}", path.display()))?;
        if a & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(format!(
                "{}: is a reparse point (junction / link)",
                path.display()
            ));
        }
        if a & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return Err(format!("{}: not a directory", path.display()));
        }
        check_security(h, path, &who, true)?;
        let final_dir = final_path(h).map_err(|e| format!("{}: {e}", path.display()))?;
        Ok(Self {
            dir,
            final_dir,
            who,
        })
    }

    /// The resolved folder path (inside the pinned directory).
    pub fn child(&self, name: &str) -> PathBuf {
        PathBuf::from(format!("{}\\{name}", self.final_dir))
    }

    /// Reads `name` once from a checked handle: `None` = absent. Refuses a
    /// reparse point, a directory, a hard-linked file, a file outside the
    /// pinned folder and a wrong owner / DACL.
    pub fn read(&self, name: &str) -> Result<Option<Vec<u8>>, String> {
        if name.is_empty() || name.contains(['\\', '/', ':']) || name == "." || name == ".." {
            return Err(format!("bad staged file name {name:?}"));
        }
        // Keep the directory pinned for the whole read.
        let _pin = self.dir.as_raw_handle();
        let p = self.child(name);
        let f = match open_no_follow(&p, false) {
            Ok(f) => f,
            Err(e)
                if e.raw_os_error() == Some(ERROR_FILE_NOT_FOUND as i32)
                    || e.raw_os_error() == Some(ERROR_PATH_NOT_FOUND as i32) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(format!("{}: {e}", p.display())),
        };
        let h = f.as_raw_handle();
        let a = attr_tag(h).map_err(|e| format!("{}: {e}", p.display()))?;
        if a & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(format!("{}: is a reparse point (link)", p.display()));
        }
        if a & FILE_ATTRIBUTE_DIRECTORY != 0 {
            return Err(format!("{}: is a directory", p.display()));
        }
        let mut si = FILE_STANDARD_INFO {
            AllocationSize: 0,
            EndOfFile: 0,
            NumberOfLinks: 0,
            DeletePending: false,
            Directory: false,
        };
        // SAFETY: open handle; buffer of the right type and size.
        if unsafe {
            GetFileInformationByHandleEx(
                h,
                FileStandardInfo,
                (&raw mut si).cast(),
                size_of::<FILE_STANDARD_INFO>() as u32,
            )
        } == 0
        {
            return Err(format!("{}: {}", p.display(), os_error()));
        }
        if si.NumberOfLinks != 1 {
            return Err(format!(
                "{}: has {} hard links (expected 1)",
                p.display(),
                si.NumberOfLinks
            ));
        }
        let fp = final_path(h).map_err(|e| format!("{}: {e}", p.display()))?;
        if !fp.eq_ignore_ascii_case(&format!("{}\\{name}", self.final_dir)) {
            return Err(format!(
                "{}: resolves outside the staging folder",
                p.display()
            ));
        }
        check_security(h, &p, &self.who, false)?;
        let mut out = Vec::new();
        std::fs::File::from(f)
            .read_to_end(&mut out)
            .map_err(|e| format!("{}: {e}", p.display()))?;
        Ok(Some(out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Security::Authorization::GetNamedSecurityInfoW;

    /// A unique scratch folder under %TEMP%, removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let mut r = [0u8; 6];
            getrandom::fill(&mut r).unwrap();
            let n: String = r.iter().map(|b| format!("{b:02x}")).collect();
            let d = std::env::temp_dir().join(format!("archdesk-stage-test-{tag}-{n}"));
            std::fs::create_dir(&d).unwrap();
            Self(d)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn me() -> String {
        current_user_sid().unwrap()
    }

    /// (owner SID, protected, [(ace type, flags, mask, SID)]) by path.
    #[allow(clippy::type_complexity)]
    fn describe(p: &Path) -> (String, bool, Vec<(u8, u8, u32, String)>) {
        let w = wide_path(p);
        let mut owner: PSID = std::ptr::null_mut();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: valid path; out-pointers into `sd`, freed below.
        unsafe {
            let r = GetNamedSecurityInfoW(
                w.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                &mut dacl,
                std::ptr::null_mut(),
                &mut sd,
            );
            assert_eq!(r, 0, "GetNamedSecurityInfoW");
            let (mut ctl, mut rev) = (0u16, 0u32);
            assert_ne!(GetSecurityDescriptorControl(sd, &mut ctl, &mut rev), 0);
            let mut aces = Vec::new();
            assert!(!dacl.is_null());
            for i in 0..u32::from((*dacl).AceCount) {
                let mut ace: *mut c_void = std::ptr::null_mut();
                assert_ne!(GetAce(dacl, i, &mut ace), 0);
                let h = &*(ace as *const ACE_HEADER);
                let a = &*(ace as *const ACCESS_ALLOWED_ACE);
                aces.push((
                    h.AceType,
                    h.AceFlags,
                    a.Mask,
                    sid_to_string((&raw const a.SidStart) as PSID).unwrap(),
                ));
            }
            let o = sid_to_string(owner).unwrap();
            LocalFree(sd);
            (o, ctl & SE_DACL_PROTECTED != 0, aces)
        }
    }

    /// Creates a file in `d` with its own descriptor (inherited ACEs merge
    /// in unless `sddl` is protected).
    fn create_file_sddl(p: &Path, sddl: &str, data: &[u8]) {
        use std::io::Write;
        use windows_sys::Win32::Storage::FileSystem::{CREATE_NEW, FILE_ATTRIBUTE_NORMAL};
        let w = wide_path(p);
        let h = with_sd(sddl, |sd| {
            let sa = SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd,
                bInheritHandle: 0,
            };
            // SAFETY: valid path and attributes alive for the call.
            unsafe {
                CreateFileW(
                    w.as_ptr(),
                    GENERIC_READ | windows_sys::Win32::Foundation::GENERIC_WRITE,
                    0,
                    &sa,
                    CREATE_NEW,
                    FILE_ATTRIBUTE_NORMAL,
                    std::ptr::null_mut(),
                )
            }
        })
        .unwrap();
        assert_ne!(h, INVALID_HANDLE_VALUE, "{}: {}", p.display(), os_error());
        // SAFETY: fresh handle owned by the File.
        let mut f = unsafe { std::fs::File::from_raw_handle(h) };
        f.write_all(data).unwrap();
    }

    #[test]
    fn stage_is_created_with_a_protected_dacl_for_three_principals() {
        let s = Scratch::new("acl");
        let sid = me();
        let d = create_stage(&s.0, &sid).unwrap();
        assert!(
            d.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(STAGE_PREFIX)
        );
        let (owner, protected, aces) = describe(&d);
        assert_eq!(owner, sid, "owner is the creating user");
        assert!(protected, "DACL is protected");
        let mut sids: Vec<_> = aces.iter().map(|a| a.3.clone()).collect();
        sids.sort();
        let mut want = vec![
            sid.clone(),
            "S-1-5-18".to_owned(),
            "S-1-5-32-544".to_owned(),
        ];
        want.sort();
        assert_eq!(sids, want, "exactly the user, SYSTEM and Administrators");
        for (t, flags, mask, who) in &aces {
            assert_eq!(*t, ACE_ALLOWED, "{who}");
            assert_eq!(*mask, 0x001F_01FF, "{who}: full control");
            assert_eq!(*flags & 0x3, 0x3, "{who}: inherited by files and folders");
        }
        // A file written into it inherits exactly the same principals.
        std::fs::write(d.join("x.toml"), b"a = 1").unwrap();
        let (_, _, faces) = describe(&d.join("x.toml"));
        let mut fs: Vec<_> = faces.iter().map(|a| a.3.clone()).collect();
        fs.sort();
        assert_eq!(fs, want);
        // A second stage never reuses the name; creating over an existing
        // folder fails.
        let d2 = create_stage(&s.0, &sid).unwrap();
        assert_ne!(d, d2);
        assert!(create_dir_sddl(&d2, &stage_sddl(&sid).unwrap()).is_err());
        remove_stage(&d).unwrap();
        remove_stage(&d2).unwrap();
        assert!(!d.exists() && !d2.exists());
    }

    #[test]
    fn verifier_accepts_a_correct_stage() {
        let s = Scratch::new("ok");
        let sid = me();
        let d = create_stage(&s.0, &sid).unwrap();
        std::fs::write(d.join("ArchDesk.toml"), b"[server]\nurl = \"x\"\n").unwrap();
        let v = VerifiedStage::open(&d, &sid).unwrap();
        assert_eq!(
            v.read("ArchDesk.toml").unwrap().as_deref(),
            Some(&b"[server]\nurl = \"x\"\n"[..])
        );
        assert_eq!(v.read("identity.bin").unwrap(), None, "absent = None");
        assert!(v.read("..").is_err() && v.read("a\\b").is_err());
        // The pinned folder cannot be renamed while it is verified.
        assert!(std::fs::rename(&d, s.0.join("moved")).is_err());
        drop(v);
        remove_stage(&d).unwrap();
    }

    #[test]
    fn verifier_rejects_unsafe_stages() {
        let s = Scratch::new("bad");
        let sid = me();
        let three = format!("(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
        for (name, sddl, why) in [
            (
                "everyone",
                format!("O:{sid}D:P{three}(A;OICI;FW;;;WD)"),
                "S-1-1-0",
            ),
            (
                "authusers",
                format!("O:{sid}D:P{three}(A;OICI;0x1301bf;;;AU)"),
                "S-1-5-11",
            ),
            (
                "users-read",
                format!("O:{sid}D:P{three}(A;OICI;FR;;;BU)"),
                "S-1-5-32-545",
            ),
            // An explicit creation DACL is never merged with the parent's,
            // so a plain folder (ACEs inherited from %TEMP%) is the
            // non-protected case.
            ("unprotected", String::new(), "not protected"),
        ] {
            let d = s.0.join(name);
            if sddl.is_empty() {
                std::fs::create_dir(&d).unwrap();
            } else {
                create_dir_sddl(&d, &sddl).unwrap();
            }
            let e = VerifiedStage::open(&d, &sid)
                .err()
                .unwrap_or_else(|| panic!("{name}: accepted"));
            assert!(e.contains(why), "{name}: {e}");
        }
        // Owner / principal mismatch: the stage of another (expected) user.
        let good = create_stage(&s.0, &sid).unwrap();
        assert!(VerifiedStage::open(&good, "S-1-5-21-1-2-3-1001").is_err());
        assert!(VerifiedStage::open(&good, "not-a-sid").is_err());

        // A file swapped for one with a bad ACL (inherited ACEs + Everyone).
        create_file_sddl(&good.join("ArchDesk.toml"), "D:(A;;FA;;;WD)", b"x");
        let v = VerifiedStage::open(&good, &sid).unwrap();
        let e = v.read("ArchDesk.toml").unwrap_err();
        assert!(e.contains("S-1-1-0"), "{e}");
        // A file with a protected DACL that drops the inherited ACEs.
        create_file_sddl(&good.join("identity.bin"), "D:P(A;;FA;;;WD)", b"x");
        assert!(v.read("identity.bin").is_err());
        // A hard link to a staged file.
        std::fs::write(good.join("ok.bin"), b"1").unwrap();
        std::fs::hard_link(good.join("ok.bin"), good.join("link.bin")).unwrap();
        let e = v.read("link.bin").unwrap_err();
        assert!(e.contains("hard links"), "{e}");
        // A directory where a file is expected.
        std::fs::create_dir(good.join("sub")).unwrap();
        assert!(v.read("sub").is_err());
        drop(v);

        // Reparse points: a junction to a correct stage (no admin needed).
        let target = create_stage(&s.0, &sid).unwrap();
        let junction = s.0.join("junction");
        let ok = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junction)
            .arg(&target)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            let e = VerifiedStage::open(&junction, &sid)
                .err()
                .expect("junction accepted");
            assert!(e.contains("reparse point"), "{e}");
            std::fs::remove_dir(&junction).unwrap();
        } else {
            eprintln!("SKIPPED: junction sub-case (mklink /J failed in this environment)");
        }
        // A directory symlink (needs the symlink privilege / developer mode).
        let dlink = s.0.join("dirlink");
        match std::os::windows::fs::symlink_dir(&target, &dlink) {
            Ok(()) => {
                let e = VerifiedStage::open(&dlink, &sid)
                    .err()
                    .expect("symlink accepted");
                assert!(e.contains("reparse point"), "{e}");
                std::fs::remove_dir(&dlink).unwrap();
            }
            Err(e) => eprintln!("SKIPPED: directory symlink sub-case (cannot create: {e})"),
        }
        // A file symlink inside a correct stage.
        std::fs::write(target.join("real.bin"), b"1").unwrap();
        match std::os::windows::fs::symlink_file(target.join("real.bin"), target.join("fl.bin")) {
            Ok(()) => {
                let v = VerifiedStage::open(&target, &sid).unwrap();
                let e = v.read("fl.bin").unwrap_err();
                assert!(e.contains("reparse point"), "{e}");
            }
            Err(e) => eprintln!("SKIPPED: file symlink sub-case (cannot create: {e})"),
        }
        remove_stage(&target).unwrap();
        remove_stage(&good).unwrap();
    }
}
