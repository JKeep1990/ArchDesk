//! Quick-access places and drive details for the file manager, on both
//! sides: the controller's own panes and the host's answer to the PLACES /
//! DRIVES requests (resolved for the logged-on user in service sessions).

use std::path::PathBuf;

use archdesk_proto::peer::FsEntry;
use archdesk_session::xfer::place;
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::core::GUID;

fn known(id: &GUID, token: HANDLE) -> Option<PathBuf> {
    let mut p: windows_sys::core::PWSTR = std::ptr::null_mut();
    // SAFETY: valid GUID; the returned buffer is freed below.
    let hr = unsafe { SHGetKnownFolderPath(id, 0, token, &mut p) };
    if p.is_null() {
        return None;
    }
    // SAFETY: a NUL-terminated string from the shell.
    let s = unsafe {
        let mut n = 0;
        while *p.add(n) != 0 {
            n += 1;
        }
        let s = String::from_utf16_lossy(std::slice::from_raw_parts(p, n));
        windows_sys::Win32::System::Com::CoTaskMemFree(p.cast());
        s
    };
    (hr == 0 && !s.is_empty()).then(|| PathBuf::from(s))
}

/// Starts `%windir%\explorer.exe` with `args`. The full path comes from the
/// Windows known folder, never a bare `explorer.exe`: Windows process search
/// tries the application directory first, so a planted `explorer.exe` next to
/// a portable exe would run instead. If the folder can't be resolved or the
/// spawn fails, the error is logged and nothing is started.
pub fn open_explorer<I, S>(args: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<std::ffi::OsStr>,
{
    let Some(exe) = explorer_exe() else {
        tracing::error!("explorer not started: Windows folder (FOLDERID_Windows) not resolved");
        return;
    };
    if let Err(e) = std::process::Command::new(&exe).args(args).spawn() {
        tracing::error!(error = %e, exe = %exe.display(), "explorer not started");
    }
}

/// Explorer with the file `p` selected. It reads its command line itself:
/// the quotes go around the path only (the usual escaping opens another folder).
pub fn show_in_explorer(p: &std::path::Path) {
    use std::os::windows::process::CommandExt;
    let Some(exe) = explorer_exe() else {
        tracing::error!("explorer not started: Windows folder (FOLDERID_Windows) not resolved");
        return;
    };
    let r = std::process::Command::new(&exe)
        .raw_arg(select_arg(p))
        .spawn();
    if let Err(e) = r {
        tracing::error!(error = %e, exe = %exe.display(), "explorer not started");
    }
}

fn select_arg(p: &std::path::Path) -> String {
    format!("/select,\"{}\"", p.display())
}

/// `<Windows folder>\explorer.exe`, or None if the folder is not resolved.
fn explorer_exe() -> Option<PathBuf> {
    known(&FOLDERID_Windows, std::ptr::null_mut())
        .filter(|p| p.is_absolute())
        .map(|p| p.join("explorer.exe"))
}

/// Known folders for `token` (null = the current user): Desktop, Downloads,
/// Documents, Pictures, Videos, Music, home, Temp. Missing ones are skipped.
pub fn known_places(token: HANDLE) -> Vec<FsEntry> {
    let ids: [(u32, &GUID); 7] = [
        (place::DESKTOP, &FOLDERID_Desktop),
        (place::DOWNLOADS, &FOLDERID_Downloads),
        (place::DOCUMENTS, &FOLDERID_Documents),
        (place::PICTURES, &FOLDERID_Pictures),
        (place::VIDEOS, &FOLDERID_Videos),
        (place::MUSIC, &FOLDERID_Music),
        (place::HOME, &FOLDERID_Profile),
    ];
    let mut out: Vec<FsEntry> = ids
        .iter()
        .filter_map(|(k, id)| known(id, token).map(|p| (*k, p)))
        .collect::<Vec<_>>()
        .into_iter()
        .chain(
            known(&FOLDERID_LocalAppData, token)
                .map(|p| (place::TEMP, p.join("Temp")))
                .filter(|(_, p)| p.is_dir()),
        )
        .map(|(k, p)| FsEntry {
            name: p.file_name().map_or_else(
                || p.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            ),
            dir: true,
            path: p.display().to_string(),
            kind: k,
            ..Default::default()
        })
        .collect();
    out.dedup_by(|a, b| a.path == b.path);
    out
}

/// `GetDriveType` of a network drive.
const DRIVE_REMOTE: u32 = 4;

/// How long the details of a network drive are waited for: one whose server
/// is gone answers only after many seconds.
const NET_DRIVE_WAIT: std::time::Duration = std::time::Duration::from_millis(700);

/// (label, `GetDriveType`, total, free) of a drive.
pub type DriveInfo = (String, u32, u64, u64);

/// Network drives whose details are still being asked for. A server that is
/// gone keeps its probe blocked for a long time: it is not started again
/// meanwhile, so repeated refreshes do not pile up threads.
static PROBING: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

/// [`drive_infos`] of one drive root such as `C:\`.
pub fn drive_info(root: &str) -> Option<DriveInfo> {
    drive_infos(&[root.to_owned()]).pop().flatten()
}

/// Details of several drive roots; `None` for a root without a drive or
/// without a medium. The network drives are asked at the same time and share
/// one [`NET_DRIVE_WAIT`]: one that does not answer is still listed, without
/// details.
pub fn drive_infos(roots: &[String]) -> Vec<Option<DriveInfo>> {
    use std::sync::mpsc::Receiver;
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    enum Slot {
        Gone,
        Done(DriveInfo),
        Net(u32, Option<Receiver<(String, u64, u64)>>),
    }
    let deadline = std::time::Instant::now() + NET_DRIVE_WAIT;
    let slots: Vec<Slot> = roots
        .iter()
        .map(|root| {
            let w = crate::ui::wide(root);
            // SAFETY: valid string; asks for the kind only, not for the medium.
            let kind = unsafe { GetDriveTypeW(w.as_ptr()) };
            if kind <= 1 {
                return Slot::Gone;
            }
            if kind != DRIVE_REMOTE {
                if !std::path::Path::new(root).exists() {
                    return Slot::Gone;
                }
                let (label, total, free) = volume(root);
                return Slot::Done((label, kind, total, free));
            }
            let busy = {
                let mut p = PROBING.lock().unwrap_or_else(|e| e.into_inner());
                if p.contains(root) {
                    true
                } else {
                    p.push(root.clone());
                    false
                }
            };
            if busy {
                return Slot::Net(kind, None);
            }
            let (tx, rx) = std::sync::mpsc::channel();
            let r = root.clone();
            let spawned = std::thread::Builder::new()
                .name("net-drive".into())
                .spawn(move || {
                    let v = volume(&r);
                    PROBING
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .retain(|x| *x != r);
                    let _ = tx.send(v);
                });
            if spawned.is_err() {
                PROBING
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|x| x != root);
                return Slot::Net(kind, None);
            }
            Slot::Net(kind, Some(rx))
        })
        .collect();
    slots
        .into_iter()
        .map(|s| match s {
            Slot::Gone => None,
            Slot::Done(i) => Some(i),
            Slot::Net(kind, rx) => {
                let left = deadline.saturating_duration_since(std::time::Instant::now());
                let (label, total, free) = rx
                    .and_then(|rx| rx.recv_timeout(left).ok())
                    .unwrap_or_default();
                Some((label, kind, total, free))
            }
        })
        .collect()
}

/// (label, total, free) of a volume; empty values when it does not answer.
fn volume(root: &str) -> (String, u64, u64) {
    use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetVolumeInformationW};
    let w = crate::ui::wide(root);
    let mut label = [0u16; 128];
    // SAFETY: valid buffers; optional outputs are null.
    let ok = unsafe {
        GetVolumeInformationW(
            w.as_ptr(),
            label.as_mut_ptr(),
            label.len() as u32,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
        )
    };
    let n = label.iter().position(|c| *c == 0).unwrap_or(0);
    let label = if ok != 0 {
        String::from_utf16_lossy(&label[..n])
    } else {
        String::new()
    };
    let (mut free, mut total, mut tfree) = (0u64, 0u64, 0u64);
    // SAFETY: valid string and out-params.
    unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut free, &mut total, &mut tfree) };
    (label, total, free)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explorer_gets_the_path_in_plain_quotes() {
        assert_eq!(
            select_arg(std::path::Path::new(r"C:\My Pictures\a b.png")),
            r#"/select,"C:\My Pictures\a b.png""#
        );
    }

    #[test]
    fn drive_details_of_real_and_missing_drives() {
        let sys = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        let (_, kind, total, free) = drive_info(&format!("{sys}\\")).expect("system drive");
        assert!(kind > 1 && total > 0 && free <= total);
        let missing = (b'A'..=b'Z')
            .map(|c| format!("{}:\\", c as char))
            .find(|d| {
                // SAFETY: plain query with a valid string.
                unsafe {
                    windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(
                        crate::ui::wide(d).as_ptr(),
                    ) == 1
                }
            });
        if let Some(d) = missing {
            assert_eq!(drive_info(&d), None);
        }
    }

    /// Several roots at once: one answer per root, in order, and a repeated
    /// call while nothing is blocked gives the same.
    #[test]
    fn several_drives_are_answered_in_order() {
        let sys = format!(
            "{}\\",
            std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into())
        );
        let roots = vec![sys.clone(), "?:\\".to_owned(), sys];
        let a = drive_infos(&roots);
        assert_eq!(a.len(), 3);
        assert!(a[0].is_some() && a[1].is_none() && a[2].is_some());
        assert_eq!(a[0].as_ref().map(|d| d.1), a[2].as_ref().map(|d| d.1));
        assert!(PROBING.lock().unwrap_or_else(|e| e.into_inner()).is_empty());
    }

    #[test]
    fn explorer_is_the_full_path_in_the_windows_folder() {
        let exe = explorer_exe().expect("Windows folder resolves");
        assert!(exe.is_absolute(), "{}", exe.display());
        assert!(
            exe.file_name()
                .is_some_and(|n| n.eq_ignore_ascii_case("explorer.exe")),
            "{}",
            exe.display()
        );
        assert!(exe.is_file(), "{}", exe.display());
    }
}
