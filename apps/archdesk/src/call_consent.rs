//! Calls: explicit consent per microphone / camera device, asked once and
//! remembered in `CallConsent.txt` next to the config (`mic:<id>` /
//! `cam:<id>` lines; "" = the default device).

use std::path::PathBuf;
use std::sync::Mutex;

const FILE: &str = "CallConsent.txt";
static DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

pub fn init(dir: &std::path::Path) {
    if let Ok(mut d) = DIR.lock() {
        *d = Some(dir.to_path_buf());
    }
}

fn path() -> Option<PathBuf> {
    DIR.lock().ok()?.as_ref().map(|d| d.join(FILE))
}

fn line(kind: &str, id: &str) -> String {
    format!("{kind}:{}", id.replace(['\r', '\n'], ""))
}

pub fn allowed(kind: &str, id: &str) -> bool {
    let want = line(kind, id);
    path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .is_some_and(|t| t.lines().any(|l| l == want))
}

pub fn allow(kind: &str, id: &str) {
    let Some(p) = path() else { return };
    if allowed(kind, id) {
        return;
    }
    let mut t = std::fs::read_to_string(&p).unwrap_or_default();
    t.push_str(&line(kind, id));
    t.push('\n');
    let _ = archdesk_config::write_atomic(&p, t.as_bytes());
}

/// Asks once per device (themed Yes/No); true = may use it.
pub fn ask(owner: windows_sys::Win32::Foundation::HWND, kind: &str, id: &str, text: &str) -> bool {
    if allowed(kind, id) {
        return true;
    }
    let ok = crate::ui::dialog::confirm(owner, text);
    if ok {
        allow(kind, id);
    }
    ok
}

#[cfg(test)]
mod tests {
    #[test]
    fn remembers_per_device() {
        let dir = std::env::temp_dir().join(format!("archdesk-consent-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        super::init(&dir);
        assert!(!super::allowed("cam", ""));
        super::allow("cam", "");
        super::allow("cam", "");
        assert!(super::allowed("cam", ""));
        assert!(!super::allowed("mic", ""));
        assert!(!super::allowed("cam", "usb#1"));
        let t = std::fs::read_to_string(dir.join(super::FILE)).unwrap();
        assert_eq!(t.lines().count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
