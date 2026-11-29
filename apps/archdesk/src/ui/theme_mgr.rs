//! ThemeManager: the single source of truth for the UI theme of this process.
//!
//! - `[ui] theme` (auto | dark | light) + `[ui] accent`, set once at start-up
//!   and on every Settings change ([`set`]);
//! - "auto" follows the Windows app theme and re-applies when it changes
//!   (`WM_SETTINGCHANGE "ImmersiveColorSet"` reaches every top-level window;
//!   [`system_changed`] re-reads it);
//! - every custom window reads [`current`] at creation, before its first
//!   paint (no dark flash), and registers for the broadcast ([`register`]);
//!   windows with their own painting (toolbar, toasts) poll [`generation`];
//! - native title bars follow through [`frame`] (`DWMWA_USE_IMMERSIVE_DARK_MODE`).

use std::sync::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute;
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RegGetValueW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW;

use super::theme::{Accent, Theme, resolve_dark};
use super::wide;

/// Preferences (theme / accent / language) changed: repaint live.
pub const WM_APP_RETHEME: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 41;

/// Theme preference of this process (`[ui] theme` / `[ui] accent`).
#[derive(Clone, Debug, PartialEq)]
pub struct Prefs {
    pub theme: String,
    pub accent: Accent,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs {
            theme: "auto".into(),
            accent: Accent::Blue,
        }
    }
}

struct State {
    prefs: Prefs,
    /// Cached Windows app theme (re-read on system changes).
    system_dark: Option<bool>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
/// Every live themed window of the process (all UI threads).
static WINDOWS: Mutex<Vec<isize>> = Mutex::new(Vec::new());
/// Bumped whenever the resolved theme may have changed.
static GEN: AtomicU32 = AtomicU32::new(0);
/// Alternative source of the "apps use dark theme" flag (the service helper
/// runs as SYSTEM and reads the logged-on user's hive instead of its own).
static SYSTEM_SOURCE: OnceLock<fn() -> Option<bool>> = OnceLock::new();

/// Reads `AppsUseLightTheme` under `root` (None = missing).
pub fn read_apps_dark(root: HKEY) -> Option<bool> {
    let key = wide("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize");
    let val = wide("AppsUseLightTheme");
    let mut data: u32 = 1;
    let mut len = 4u32;
    // SAFETY: valid strings and output buffer.
    let r = unsafe {
        RegGetValueW(
            root,
            key.as_ptr(),
            val.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&raw mut data).cast(),
            &mut len,
        )
    };
    (r == 0).then_some(data == 0)
}

fn read_system_dark() -> bool {
    if let Some(f) = SYSTEM_SOURCE.get()
        && let Some(d) = f()
    {
        return d;
    }
    read_apps_dark(HKEY_CURRENT_USER).unwrap_or(false)
}

/// Uses `f` instead of HKCU for the Windows app theme (set once).
pub fn set_system_source(f: fn() -> Option<bool>) {
    let _ = SYSTEM_SOURCE.set(f);
    system_changed();
}

/// Windows "apps use dark theme" (cached).
pub fn system_dark() -> bool {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let s = g.get_or_insert_with(|| State {
        prefs: Prefs::default(),
        system_dark: None,
    });
    if let Some(d) = s.system_dark {
        return d;
    }
    let d = read_system_dark();
    s.system_dark = Some(d);
    d
}

pub fn prefs() -> Prefs {
    STATE
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|s| s.prefs.clone()))
        .unwrap_or_default()
}

/// The theme every window must use right now.
pub fn current() -> Theme {
    let p = prefs();
    Theme::new(resolve_dark(&p.theme, system_dark()), p.accent)
}

/// Changes the preference and re-themes every window live.
pub fn set(p: Prefs) {
    {
        let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
        match g.as_mut() {
            Some(s) => s.prefs = p,
            None => {
                *g = Some(State {
                    prefs: p,
                    system_dark: None,
                });
            }
        }
    }
    broadcast();
}

/// The Windows theme may have changed (WM_SETTINGCHANGE / WM_THEMECHANGED):
/// re-read it; broadcast when the resolved theme changed. Returns whether it did.
pub fn system_changed() -> bool {
    let d = read_system_dark();
    let old = {
        let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
        let s = g.get_or_insert_with(|| State {
            prefs: Prefs::default(),
            system_dark: None,
        });
        s.system_dark.replace(d)
    };
    let changed = old != Some(d);
    if changed {
        broadcast();
    }
    changed
}

/// Generation counter: changes whenever windows must re-read [`current`].
pub fn generation() -> u32 {
    GEN.load(Ordering::Relaxed)
}

/// Posts [`WM_APP_RETHEME`] to every registered window.
pub fn broadcast() {
    GEN.fetch_add(1, Ordering::Relaxed);
    let all = WINDOWS.lock().map(|w| w.clone()).unwrap_or_default();
    for h in all {
        // SAFETY: posting to our own windows (WM_SETTINGCHANGE cannot be
        // posted: it carries a pointer).
        unsafe { PostMessageW(h as HWND, WM_APP_RETHEME, 0, 0) };
    }
}

pub fn register(hwnd: HWND) {
    if let Ok(mut w) = WINDOWS.lock() {
        w.push(hwnd as isize);
    }
}

pub fn unregister(hwnd: HWND) {
    if let Ok(mut w) = WINDOWS.lock() {
        w.retain(|h| *h != hwnd as isize);
    }
}

/// Dark/light non-client area (title bar) matching the theme.
pub fn frame(hwnd: HWND, th: &Theme) {
    let dark: i32 = i32::from(th.dark);
    let caption = th.p.window.colorref();
    // SAFETY: documented DWM attributes; failures (older Windows) are ignored.
    unsafe {
        DwmSetWindowAttribute(hwnd, 20, (&raw const dark).cast(), 4);
        DwmSetWindowAttribute(hwnd, 35, (&raw const caption).cast(), 4);
        DwmSetWindowAttribute(hwnd, 34, (&raw const caption).cast(), 4);
    }
}
