//! Download, verification and the exe swap of an in-app update.
//!
//! Download: `%LOCALAPPDATA%\ArchDesk\updates\<version>\ArchDesk.exe`
//! (written as `.part`, size + SHA-256 checked BEFORE anything else; a
//! mismatch deletes it). Swap of the running exe at P ([`swap`]):
//! 1. P -> `P.old` (allowed for a running image);
//! 2. the verified file -> `P.new` next to P (same volume), hashed again,
//!    then `P.new` -> P;
//! 3. start P with `--updated-from <old> --update-ack <event>`;
//! 4. wait up to [`ACK_TIMEOUT`] for the new process to signal the named
//!    event once its main window is up (its early exit = failure);
//! 5. success: the caller exits this process;
//! 6. failure / timeout: kill the new process, put `P.old` back to P.
//!
//! The new process deletes `P.old` at start (best effort, retried while the
//! old process is still exiting) and, when the unattended service runs an
//! exe with a different hash, updates it through the existing elevated
//! `--install-service` path (UAC; the service ID is kept).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{UpdErr, Update, to_hex};

/// Largest accepted download.
pub const MAX_DOWNLOAD: u64 = 64 * 1024 * 1024;
/// How long the old process waits for the new one's window.
pub const ACK_TIMEOUT: Duration = Duration::from_secs(20);
/// Prefix of the ack event name (`Local\` = this logon session only).
pub const ACK_PREFIX: &str = "Local\\ArchDesk-update-ack-";

// ---------------------------------------------------------------- SHA-256

/// Incremental SHA-256 through CNG (bcrypt.dll; no extra crate).
pub struct Sha256(windows_sys::Win32::Security::Cryptography::BCRYPT_HASH_HANDLE);

impl Sha256 {
    pub fn new() -> Result<Sha256, String> {
        use windows_sys::Win32::Security::Cryptography::{
            BCRYPT_SHA256_ALG_HANDLE, BCryptCreateHash,
        };
        let mut h = std::ptr::null_mut();
        // SAFETY: pseudo algorithm handle (Windows 10+), CNG allocates the
        // hash object itself (null buffer, length 0); `h` is our out-param.
        let st = unsafe {
            BCryptCreateHash(
                BCRYPT_SHA256_ALG_HANDLE,
                &mut h,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
                0,
                0,
            )
        };
        if st != 0 || h.is_null() {
            return Err(format!("BCryptCreateHash: NTSTATUS {st:#x}"));
        }
        Ok(Sha256(h))
    }

    pub fn update(&mut self, data: &[u8]) -> Result<(), String> {
        use windows_sys::Win32::Security::Cryptography::BCryptHashData;
        for chunk in data.chunks(1 << 30) {
            // SAFETY: live hash handle; the slice is valid for its length.
            let st = unsafe { BCryptHashData(self.0, chunk.as_ptr(), chunk.len() as u32, 0) };
            if st != 0 {
                return Err(format!("BCryptHashData: NTSTATUS {st:#x}"));
            }
        }
        Ok(())
    }

    /// Lower-case hex digest.
    pub fn finish(self) -> Result<String, String> {
        use windows_sys::Win32::Security::Cryptography::BCryptFinishHash;
        let mut out = [0u8; 32];
        // SAFETY: live hash handle, 32-byte output for SHA-256.
        let st = unsafe { BCryptFinishHash(self.0, out.as_mut_ptr(), 32, 0) };
        if st != 0 {
            return Err(format!("BCryptFinishHash: NTSTATUS {st:#x}"));
        }
        Ok(to_hex(&out))
    }
}

impl Drop for Sha256 {
    fn drop(&mut self) {
        // SAFETY: the handle from BCryptCreateHash, destroyed exactly once.
        unsafe { windows_sys::Win32::Security::Cryptography::BCryptDestroyHash(self.0) };
    }
}

/// (hex SHA-256, size) of a file.
pub fn sha256_file(p: &Path) -> Result<(String, u64), String> {
    let mut f = std::fs::File::open(p).map_err(|e| format!("{}: {e}", p.display()))?;
    let mut h = Sha256::new()?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut n = 0u64;
    loop {
        let k = f.read(&mut buf).map_err(|e| e.to_string())?;
        if k == 0 {
            break;
        }
        h.update(&buf[..k])?;
        n += k as u64;
    }
    Ok((h.finish()?, n))
}

/// Size (when signed) and hash of a downloaded file; any mismatch deletes it.
pub fn verify_file(p: &Path, u: &Update) -> Result<(), UpdErr> {
    let r = sha256_file(p).map_err(UpdErr::File).and_then(|(sha, n)| {
        if u.size.is_some_and(|s| s != n) {
            Err(UpdErr::Size)
        } else if !sha.eq_ignore_ascii_case(&u.sha256) {
            Err(UpdErr::Hash)
        } else {
            Ok(())
        }
    });
    if r.is_err() {
        let _ = std::fs::remove_file(p);
    }
    r
}

// --------------------------------------------------------------- download

/// `%LOCALAPPDATA%\ArchDesk\updates` (private to this user).
pub fn updates_dir() -> PathBuf {
    crate::svc_stage::stage_parent()
        .join("ArchDesk")
        .join("updates")
}

/// Where a version is downloaded to.
pub fn download_path(base: &Path, version: &str) -> PathBuf {
    base.join(version).join("ArchDesk.exe")
}

/// Downloads `u` into `base` and verifies it; `progress(done, total)`.
pub fn download(
    u: &Update,
    base: &Path,
    progress: &mut dyn FnMut(u64, Option<u64>),
) -> Result<PathBuf, UpdErr> {
    let dst = download_path(base, &u.version);
    let dir = dst.parent().unwrap_or(base).to_path_buf();
    std::fs::create_dir_all(&dir).map_err(|e| UpdErr::File(e.to_string()))?;
    let part = dir.join("ArchDesk.exe.part");
    let max = u.size.unwrap_or(MAX_DOWNLOAD).min(MAX_DOWNLOAD);
    let r = (|| {
        let mut f = std::fs::File::create(&part).map_err(|e| UpdErr::File(e.to_string()))?;
        crate::net_win::download(&u.url, max, &mut f, progress).map_err(|e| {
            if e == crate::net_win::TOO_LARGE {
                UpdErr::TooLarge
            } else {
                UpdErr::Net(e)
            }
        })?;
        f.flush().map_err(|e| UpdErr::File(e.to_string()))?;
        f.sync_all().map_err(|e| UpdErr::File(e.to_string()))
    })();
    if let Err(e) = r {
        let _ = std::fs::remove_file(&part);
        return Err(e);
    }
    verify_file(&part, u)?;
    let _ = std::fs::remove_file(&dst);
    std::fs::rename(&part, &dst).map_err(|e| {
        let _ = std::fs::remove_file(&part);
        UpdErr::File(e.to_string())
    })?;
    Ok(dst)
}

// ------------------------------------------------------------------- swap

/// Starting the new exe and waiting for its window (injected in tests).
pub trait Launcher {
    type Child;
    fn spawn(&mut self, exe: &Path, args: &[String]) -> Result<Self::Child, String>;
    /// true = the new process signalled its window within `timeout`.
    fn wait_ack(&mut self, child: &mut Self::Child, timeout: Duration) -> bool;
    /// Ends the new process and waits until it is gone.
    fn kill(&mut self, child: Self::Child);
}

fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(suffix);
    PathBuf::from(s)
}

/// `P.old` next to the running exe.
pub fn old_path(exe: &Path) -> PathBuf {
    with_suffix(exe, ".old")
}

/// The exe's folder accepts new files (a probe file is created and deleted).
fn writable(dir: &Path) -> bool {
    let mut r = [0u8; 8];
    let _ = getrandom::fill(&mut r);
    let probe = dir.join(format!(".archdesk-write-probe-{}", to_hex(&r)));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(f) => {
            drop(f);
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Removes `p`, retrying while an exiting process still maps it.
fn remove_retry(p: &Path, tries: u32) -> bool {
    for i in 0..tries {
        match std::fs::remove_file(p) {
            Ok(()) => return true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return true,
            Err(_) if i + 1 < tries => std::thread::sleep(Duration::from_millis(100)),
            Err(_) => {}
        }
    }
    false
}

/// Puts `old` back to `exe` after a failed swap (the new file is removed or
/// moved aside first).
fn restore(exe: &Path, old: &Path) -> Result<(), String> {
    if exe.exists() && !remove_retry(exe, 30) {
        let aside = with_suffix(exe, &format!(".failed-{}", archdesk_config::now_ms()));
        std::fs::rename(exe, &aside).map_err(|e| format!("{}: {e}", exe.display()))?;
    }
    std::fs::rename(old, exe).map_err(|e| format!("{}: {e}", old.display()))
}

/// Arguments of the new process: the old process's `--config` /
/// `--server` / `--verbose`, then `--updated-from` and `--update-ack`.
pub fn new_args(passthrough: &[String], old_version: &str, ack: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut it = passthrough.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--config" | "--server" => {
                if let Some(v) = it.next() {
                    out.push(a.clone());
                    out.push(v.clone());
                }
            }
            "--verbose" | "-v" => out.push(a.clone()),
            _ => {}
        }
    }
    out.extend([
        "--updated-from".to_owned(),
        old_version.to_owned(),
        "--update-ack".to_owned(),
        ack.to_owned(),
    ]);
    out
}

/// The swap state machine (module docs). `file` is the verified download
/// with hash `sha256`; `Ok` = the new process runs and confirmed its window
/// (the caller exits). On any `Err` the old exe is at `exe` again.
pub fn swap<L: Launcher>(
    exe: &Path,
    file: &Path,
    sha256: &str,
    args: &[String],
    launcher: &mut L,
) -> Result<(), UpdErr> {
    let dir = exe
        .parent()
        .ok_or_else(|| UpdErr::Install("no folder".into()))?;
    if !writable(dir) {
        return Err(UpdErr::NotWritable(dir.display().to_string()));
    }
    let old = old_path(exe);
    let new = with_suffix(exe, ".new");
    // Leftovers of an earlier attempt.
    let _ = std::fs::remove_file(&new);
    if old.exists() && !remove_retry(&old, 5) {
        let aside = with_suffix(&old, &format!("-{}", archdesk_config::now_ms()));
        std::fs::rename(&old, &aside).map_err(|e| UpdErr::Install(e.to_string()))?;
    }
    // The new file next to P first (same volume: the final step is a rename),
    // checked again there.
    archdesk_config::copy_synced(file, &new).map_err(|e| UpdErr::Install(e.to_string()))?;
    match sha256_file(&new) {
        Ok((h, _)) if h.eq_ignore_ascii_case(sha256) => {}
        Ok(_) => {
            let _ = std::fs::remove_file(&new);
            return Err(UpdErr::Hash);
        }
        Err(e) => {
            let _ = std::fs::remove_file(&new);
            return Err(UpdErr::Install(e));
        }
    }
    // 1. P -> P.old
    if let Err(e) = std::fs::rename(exe, &old) {
        let _ = std::fs::remove_file(&new);
        return Err(UpdErr::Install(e.to_string()));
    }
    // 2. P.new -> P
    if let Err(e) = std::fs::rename(&new, exe) {
        let _ = std::fs::remove_file(&new);
        return match restore(exe, &old) {
            Ok(()) => Err(UpdErr::Install(e.to_string())),
            Err(r) => Err(UpdErr::Install(format!("{e}; restore: {r}"))),
        };
    }
    // 3. start, 4. wait for the window.
    let failed = match launcher.spawn(exe, args) {
        Ok(mut child) => {
            if launcher.wait_ack(&mut child, ACK_TIMEOUT) {
                return Ok(());
            }
            launcher.kill(child);
            UpdErr::NoAck
        }
        Err(e) => UpdErr::Install(e),
    };
    // 6. roll back.
    match restore(exe, &old) {
        Ok(()) => Err(failed),
        Err(r) => Err(UpdErr::Install(format!("{}; restore: {r}", failed.text()))),
    }
}

// ------------------------------------------------------------ real launch

/// A named, manual-reset event the new process sets once its window is up.
pub struct AckEvent {
    pub name: String,
    handle: windows_sys::Win32::Foundation::HANDLE,
}

// SAFETY: a kernel event handle may be used and closed from any thread.
unsafe impl Send for AckEvent {}

impl AckEvent {
    pub fn create() -> Result<AckEvent, String> {
        use windows_sys::Win32::System::Threading::CreateEventW;
        let mut r = [0u8; 8];
        getrandom::fill(&mut r).map_err(|e| e.to_string())?;
        let name = format!("{ACK_PREFIX}{}-{}", std::process::id(), to_hex(&r));
        let w = crate::service_win::wide(&name);
        // SAFETY: default security, manual reset, initially not set, valid name.
        let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, w.as_ptr()) };
        if handle.is_null() {
            return Err(format!("CreateEvent: {}", std::io::Error::last_os_error()));
        }
        Ok(AckEvent { name, handle })
    }
}

impl Drop for AckEvent {
    fn drop(&mut self) {
        // SAFETY: our event handle, closed once.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.handle) };
    }
}

/// Launches the real process and waits on the event and its process handle.
pub struct RealLauncher {
    pub ack: AckEvent,
}

impl Launcher for RealLauncher {
    type Child = std::process::Child;

    fn spawn(&mut self, exe: &Path, args: &[String]) -> Result<Self::Child, String> {
        std::process::Command::new(exe)
            .args(args)
            .spawn()
            .map_err(|e| format!("{}: {e}", exe.display()))
    }

    fn wait_ack(&mut self, child: &mut Self::Child, timeout: Duration) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::WaitForMultipleObjects;
        let hs = [self.ack.handle, child.as_raw_handle()];
        let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX);
        // SAFETY: two live handles (our event, the child's process handle).
        let r = unsafe { WaitForMultipleObjects(2, hs.as_ptr(), 0, ms) };
        // Index 0 = the event; 1 = the process ended first; else timeout.
        r == WAIT_OBJECT_0
    }

    fn kill(&mut self, mut child: Self::Child) {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// A name the old process created (`Local\ArchDesk-update-ack-<pid>-<hex>`).
pub fn ack_name_ok(name: &str) -> bool {
    name.strip_prefix(ACK_PREFIX).is_some_and(|rest| {
        !rest.is_empty()
            && rest.len() <= 40
            && rest.chars().all(|c| c.is_ascii_hexdigit() || c == '-')
    })
}

/// New process: tells the old one that the main window is up.
pub fn signal_ack(name: &str) -> Result<(), String> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{EVENT_MODIFY_STATE, OpenEventW, SetEvent};
    if !ack_name_ok(name) {
        return Err(format!("not an update ack event: {name:?}"));
    }
    let w = crate::service_win::wide(name);
    // SAFETY: valid name; the handle is closed below.
    unsafe {
        let h = OpenEventW(EVENT_MODIFY_STATE, 0, w.as_ptr());
        if h.is_null() {
            return Err(format!("OpenEvent: {}", std::io::Error::last_os_error()));
        }
        let ok = SetEvent(h);
        CloseHandle(h);
        if ok == 0 {
            return Err(format!("SetEvent: {}", std::io::Error::last_os_error()));
        }
    }
    Ok(())
}

/// New process: deletes the downloads and `P.old` once the old process is
/// gone (up to ~60 s).
pub fn cleanup_old_exe() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let old = old_path(&exe);
    let _ = std::thread::Builder::new()
        .name("update-cleanup".into())
        .spawn(move || {
            // The download was copied next to the exe: no longer needed.
            prune_downloads(&updates_dir(), "");
            for _ in 0..120 {
                match std::fs::remove_file(&old) {
                    Ok(()) => {
                        tracing::info!(file = %old.display(), "previous exe deleted after the update");
                        return;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                    Err(_) => std::thread::sleep(Duration::from_millis(500)),
                }
            }
            tracing::warn!(file = %old.display(), "previous exe could not be deleted");
        });
}

/// Download folders of other versions are deleted (best effort).
pub fn prune_downloads(base: &Path, keep: &str) {
    let Ok(rd) = std::fs::read_dir(base) else {
        return;
    };
    for e in rd.flatten() {
        if e.file_name().to_string_lossy() != keep && e.path().is_dir() {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

// ---------------------------------------------------------------- service

/// The unattended service is installed and its exe differs from this one.
pub fn service_outdated() -> bool {
    if !crate::service_win::query().installed {
        return false;
    }
    let (Ok(me), svc) = (std::env::current_exe(), crate::service_win::installed_exe()) else {
        return false;
    };
    match (sha256_file(&me), sha256_file(&svc)) {
        (Ok((a, _)), Ok((b, _))) => a != b,
        // The service exe is unreadable / missing: the install path fixes it.
        (Ok(_), Err(_)) => true,
        _ => false,
    }
}

/// Ctrl+Alt+Del setting the service has now (kept by the update).
fn service_sas() -> bool {
    std::fs::read_to_string(crate::service_win::service_config())
        .ok()
        .and_then(|t| archdesk_config::config::ClientConfig::from_toml(&t).ok())
        .map_or_else(
            || crate::service_win::sas_policy().is_some_and(|v| v == 1 || v == 3),
            |c| c.unattended.allow_sas,
        )
}

/// Updates the service to this exe through `--install-service` (UAC; the ID
/// is kept). Blocks until the elevated step ends.
pub fn update_service(data: &archdesk_config::paths::DataDir) -> Result<String, String> {
    crate::service_cli::install_run(data, service_sas(), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let mut r = [0u8; 4];
        getrandom::fill(&mut r).unwrap();
        let d = std::env::temp_dir().join(format!(
            "archdesk-upd-{name}-{}-{}",
            std::process::id(),
            to_hex(&r)
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn sha(data: &[u8]) -> String {
        let mut h = Sha256::new().unwrap();
        h.update(data).unwrap();
        h.finish().unwrap()
    }

    /// Injected "spawn" and "ack": records what happened, no real process.
    #[derive(Default)]
    struct Fake {
        spawn_err: bool,
        ack: bool,
        spawned: Vec<(PathBuf, Vec<String>, Vec<u8>)>,
        killed: u32,
    }

    impl Launcher for Fake {
        type Child = u32;
        fn spawn(&mut self, exe: &Path, args: &[String]) -> Result<u32, String> {
            if self.spawn_err {
                return Err("cannot start".into());
            }
            // What would run: the bytes at P at spawn time.
            let bytes = std::fs::read(exe).unwrap();
            self.spawned.push((exe.to_path_buf(), args.to_vec(), bytes));
            Ok(7)
        }
        fn wait_ack(&mut self, child: &mut u32, timeout: Duration) -> bool {
            assert_eq!((*child, timeout), (7, ACK_TIMEOUT));
            self.ack
        }
        fn kill(&mut self, child: u32) {
            assert_eq!(child, 7);
            self.killed += 1;
        }
    }

    struct Setup {
        dir: PathBuf,
        exe: PathBuf,
        file: PathBuf,
        sha: String,
    }

    fn setup(name: &str) -> Setup {
        let dir = tmp(name);
        let exe = dir.join("ArchDesk.exe");
        std::fs::write(&exe, b"old exe").unwrap();
        let dl = dir.join("dl");
        std::fs::create_dir_all(&dl).unwrap();
        let file = dl.join("ArchDesk.exe");
        std::fs::write(&file, b"new exe").unwrap();
        Setup {
            dir,
            exe,
            file,
            sha: sha(b"new exe"),
        }
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n != "dl")
            .collect();
        v.sort();
        v
    }

    #[test]
    fn swap_success_starts_the_new_exe_and_keeps_p_old() {
        let s = setup("ok");
        let args = new_args(&[], "1.0.0", "Local\\ArchDesk-update-ack-1-ab");
        let mut l = Fake {
            ack: true,
            ..Default::default()
        };
        swap(&s.exe, &s.file, &s.sha, &args, &mut l).unwrap();
        assert_eq!(std::fs::read(&s.exe).unwrap(), b"new exe");
        assert_eq!(std::fs::read(old_path(&s.exe)).unwrap(), b"old exe");
        assert_eq!(l.spawned.len(), 1);
        let (p, a, ran) = &l.spawned[0];
        assert_eq!((p, ran.as_slice()), (&s.exe, b"new exe".as_slice()));
        assert_eq!(
            a,
            &[
                "--updated-from",
                "1.0.0",
                "--update-ack",
                "Local\\ArchDesk-update-ack-1-ab"
            ]
        );
        assert_eq!(l.killed, 0);
        assert_eq!(leftovers(&s.dir), ["ArchDesk.exe", "ArchDesk.exe.old"]);
        let _ = std::fs::remove_dir_all(&s.dir);
    }

    #[test]
    fn no_ack_kills_the_new_process_and_restores_the_old_exe() {
        let s = setup("noack");
        let mut l = Fake::default();
        assert_eq!(
            swap(&s.exe, &s.file, &s.sha, &[], &mut l),
            Err(UpdErr::NoAck)
        );
        assert_eq!(l.killed, 1);
        assert_eq!(std::fs::read(&s.exe).unwrap(), b"old exe");
        assert_eq!(leftovers(&s.dir), ["ArchDesk.exe"]);
        let _ = std::fs::remove_dir_all(&s.dir);
    }

    #[test]
    fn spawn_failure_restores_the_old_exe() {
        let s = setup("spawn");
        // A stale P.old of an earlier attempt does not block the swap.
        std::fs::write(old_path(&s.exe), b"stale").unwrap();
        let mut l = Fake {
            spawn_err: true,
            ..Default::default()
        };
        assert!(matches!(
            swap(&s.exe, &s.file, &s.sha, &[], &mut l),
            Err(UpdErr::Install(_))
        ));
        assert_eq!(std::fs::read(&s.exe).unwrap(), b"old exe");
        assert_eq!(leftovers(&s.dir), ["ArchDesk.exe"]);
        let _ = std::fs::remove_dir_all(&s.dir);
    }

    #[test]
    fn a_changed_download_or_a_missing_folder_changes_nothing() {
        let s = setup("hash");
        let mut l = Fake {
            ack: true,
            ..Default::default()
        };
        // The file next to P is hashed again before anything is renamed.
        assert_eq!(
            swap(&s.exe, &s.file, &sha(b"other"), &[], &mut l),
            Err(UpdErr::Hash)
        );
        assert!(l.spawned.is_empty());
        assert_eq!(std::fs::read(&s.exe).unwrap(), b"old exe");
        assert_eq!(leftovers(&s.dir), ["ArchDesk.exe"]);
        // Not writable (here: a folder that does not exist): a clear error.
        let gone = s.dir.join("missing").join("ArchDesk.exe");
        assert!(matches!(
            swap(&gone, &s.file, &s.sha, &[], &mut l),
            Err(UpdErr::NotWritable(_))
        ));
        assert!(l.spawned.is_empty());
        let _ = std::fs::remove_dir_all(&s.dir);
    }

    #[test]
    fn downloads_are_checked_before_anything_else() {
        let d = tmp("verify");
        let f = d.join("ArchDesk.exe.part");
        let good = Update {
            version: "2.0.0".into(),
            url: "https://h.example/x.exe".into(),
            sha256: sha(b"payload"),
            size: Some(7),
        };
        std::fs::write(&f, b"payload").unwrap();
        assert_eq!(verify_file(&f, &good), Ok(()));
        assert!(f.exists());
        let wrong_size = Update {
            size: Some(8),
            ..good.clone()
        };
        assert_eq!(verify_file(&f, &wrong_size), Err(UpdErr::Size));
        assert!(!f.exists(), "a mismatch deletes the file");
        std::fs::write(&f, b"payloaX").unwrap();
        assert_eq!(verify_file(&f, &good), Err(UpdErr::Hash));
        assert!(!f.exists());
        // Known SHA-256 vector (CNG).
        assert_eq!(
            sha(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            download_path(&d, "2.0.0"),
            d.join("2.0.0").join("ArchDesk.exe")
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn new_process_arguments_and_ack_names() {
        let pass: Vec<String> = [
            "--config",
            "C:\\p\\ArchDesk.toml",
            "--updated-from",
            "0.9.0",
            "--verbose",
            "--server",
            "wss://h/ws",
            "--update-ack",
            "x",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            new_args(&pass, "1.0.0", "E"),
            [
                "--config",
                "C:\\p\\ArchDesk.toml",
                "--verbose",
                "--server",
                "wss://h/ws",
                "--updated-from",
                "1.0.0",
                "--update-ack",
                "E"
            ]
        );
        assert!(ack_name_ok(
            "Local\\ArchDesk-update-ack-1234-0011aabb22cc33dd"
        ));
        for bad in [
            "",
            "Global\\ArchDesk-update-ack-1-ab",
            "Local\\ArchDesk-update-ack-",
            "Local\\ArchDesk-update-ack-1\\..\\x",
            "Local\\Other",
        ] {
            assert!(!ack_name_ok(bad), "{bad}");
        }
        assert!(signal_ack("Local\\Other").is_err());
    }
}
