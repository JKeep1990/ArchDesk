//! "Start with Windows": a per-user `HKCU\...\Run` entry pointing at this
//! exe (portable-friendly: no installer, no admin rights; moving the exe
//! simply makes the entry stale, which [`enabled`] reports as off).

use windows_sys::Win32::Foundation::ERROR_SUCCESS;
use windows_sys::Win32::System::Registry::*;

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const VALUE: &str = "ArchDesk";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The command line stored in the Run key.
pub fn command() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    Some(format!("\"{}\"", exe.display()))
}

fn read(value: &str) -> Option<String> {
    read_in(RUN, value)
}

fn read_in(key: &str, value: &str) -> Option<String> {
    let (k, v) = (wide(key), wide(value));
    let mut buf = vec![0u16; 1024];
    let mut len = (buf.len() * 2) as u32;
    // SAFETY: valid strings and buffer of `len` bytes.
    let r = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            k.as_ptr(),
            v.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut len,
        )
    };
    (r == ERROR_SUCCESS).then(|| {
        let n = buf.iter().position(|c| *c == 0).unwrap_or(0);
        String::from_utf16_lossy(&buf[..n])
    })
}

/// On when the Run entry points at THIS exe.
pub fn enabled() -> bool {
    read(VALUE).is_some_and(|v| {
        Some(v.trim().to_ascii_lowercase()) == command().map(|c| c.to_ascii_lowercase())
    })
}

pub fn set(on: bool) -> Result<(), String> {
    set_value(RUN, VALUE, on.then(command).flatten().as_deref())
}

fn set_value(key_path: &str, value: &str, data: Option<&str>) -> Result<(), String> {
    let (k, v) = (wide(key_path), wide(value));
    let mut key: HKEY = std::ptr::null_mut();
    // SAFETY: valid strings / out-param; the key is closed below.
    unsafe {
        if RegCreateKeyExW(
            HKEY_CURRENT_USER,
            k.as_ptr(),
            0,
            std::ptr::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            std::ptr::null(),
            &mut key,
            std::ptr::null_mut(),
        ) != ERROR_SUCCESS
        {
            return Err("cannot open the Run key".into());
        }
        let r = match data {
            Some(d) => {
                let w = wide(d);
                RegSetValueExW(
                    key,
                    v.as_ptr(),
                    0,
                    REG_SZ,
                    w.as_ptr().cast(),
                    (w.len() * 2) as u32,
                )
            }
            None => {
                let r = RegDeleteValueW(key, v.as_ptr());
                if r == windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND {
                    ERROR_SUCCESS
                } else {
                    r
                }
            }
        };
        RegCloseKey(key);
        if r != ERROR_SUCCESS {
            return Err(format!("Run key: error {r}"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Round trip in a scratch key (the real Run key is never touched by tests).
    #[test]
    fn run_entry_roundtrip() {
        let key = r"Software\ArchDeskTest";
        let name = format!("v{}", std::process::id());
        set_value(key, &name, Some("\"C:\\x\\ArchDesk.exe\"")).unwrap();
        assert_eq!(
            read_in(key, &name).as_deref(),
            Some("\"C:\\x\\ArchDesk.exe\"")
        );
        set_value(key, &name, None).unwrap();
        assert!(read_in(key, &name).is_none());
        set_value(key, &name, None).unwrap(); // deleting twice is fine
        assert!(command().is_some_and(|c| c.starts_with('"') && c.ends_with('"')));
    }
}
