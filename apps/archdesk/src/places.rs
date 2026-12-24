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

/// (label, `GetDriveType`, total, free) of a drive root such as `C:\`; `None`:
/// no such drive, or no medium in it. A network drive that does not answer in
/// [`NET_DRIVE_WAIT`] is still listed, without details.
pub fn drive_info(root: &str) -> Option<(String, u32, u64, u64)> {
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;
    let w = crate::ui::wide(root);
    // SAFETY: valid string; asks for the kind only, not for the medium.
    let kind = unsafe { GetDriveTypeW(w.as_ptr()) };
    if kind <= 1 {
        return None;
    }
    let (label, total, free) = if kind == DRIVE_REMOTE {
        let (tx, rx) = std::sync::mpsc::channel();
        let r = root.to_owned();
        let _ = std::thread::Builder::new()
            .name("net-drive".into())
            .spawn(move || {
                let _ = tx.send(volume(&r));
            });
        rx.recv_timeout(NET_DRIVE_WAIT).unwrap_or_default()
    } else {
        if !std::path::Path::new(root).exists() {
            return None;
        }
        volume(root)
    };
    Some((label, kind, total, free))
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
