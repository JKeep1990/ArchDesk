//! Tray mode of the main window (`[ui] tray`): closing or minimising hides
//! the window and shows a notification-area icon; click = open, right click =
//! quick menu (favorites connect, open, settings, quit). The icon lives on
//! a hidden window of the UI thread; choices go back to the main window as
//! `WM_APP` messages ([`MSG_BASE`] + offset), handled like any app message.

use std::cell::RefCell;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{NIM_ADD, NIM_DELETE, NIM_MODIFY};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::host_tray::{WM_TRAY, notify};
use crate::strings::{S, tr};
use crate::ui::wide;

/// Main-window messages: `MSG_BASE + i` = connect to favorite `i` (0..9).
pub const MSG_BASE: u32 = WM_APP + 0x200;
pub const MSG_SHOW: u32 = MSG_BASE + 0x10;
pub const MSG_SETTINGS: u32 = MSG_BASE + 0x11;
pub const MSG_QUIT: u32 = MSG_BASE + 0x12;
/// Favorites listed in the menu.
pub const MAX_FAVORITES: usize = 9;

struct Tray {
    hwnd: HWND,
    main: HWND,
    favorites: Vec<String>,
    shown: bool,
    told: bool,
}

thread_local! {
    static ST: RefCell<Option<Tray>> = const { RefCell::new(None) };
}

/// Menu entries: (main-window message, label, enabled).
pub fn menu_items(favorites: &[String]) -> Vec<(u32, String, bool)> {
    let mut v = vec![(0, tr(S::Favorites).to_owned(), false)];
    if favorites.is_empty() {
        v.push((0, tr(S::TrayNoFavorites).to_owned(), false));
    }
    for (i, f) in favorites.iter().take(MAX_FAVORITES).enumerate() {
        v.push((MSG_BASE + i as u32, f.clone(), true));
    }
    v.push((MSG_SHOW, tr(S::TrayOpenMain).to_owned(), true));
    v.push((MSG_SETTINGS, tr(S::TraySettings).to_owned(), true));
    v.push((MSG_QUIT, tr(S::TrayQuit).to_owned(), true));
    v
}

/// The message Explorer sends to every window once its taskbar is there (its
/// start or restart): tray icons must be added again.
pub fn taskbar_created() -> u32 {
    static ID: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    // SAFETY: NUL-terminated name.
    *ID.get_or_init(|| unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) })
}

extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_TRAY {
        let ev = (lp & 0xffff) as u32;
        let (main, favs) = ST.with(|s| {
            s.borrow()
                .as_ref()
                .map(|t| (t.main, t.favorites.clone()))
                .unwrap_or((null_mut(), Vec::new()))
        });
        let post = |m: u32| {
            // SAFETY: plain post to our main window.
            unsafe { PostMessageW(main, m, 0, 0) };
        };
        match ev {
            WM_LBUTTONUP | WM_LBUTTONDBLCLK => post(MSG_SHOW),
            WM_RBUTTONUP | WM_CONTEXTMENU => {
                use crate::ui::host::MenuItem;
                let items: Vec<MenuItem> = menu_items(&favs)
                    .into_iter()
                    .map(|(id, label, on)| {
                        MenuItem::new(if on { id } else { 9999 }, label).enable(on)
                    })
                    .collect();
                if let Some(id) = crate::ui::host::tray_menu(hwnd, &items)
                    && id != 9999
                {
                    post(id);
                }
            }
            _ => {}
        }
        return 0;
    }
    if msg == taskbar_created() {
        // Explorer restarted: the icon is gone, add it again.
        let shown = ST.with(|s| s.borrow().as_ref().is_some_and(|t| t.shown));
        if shown {
            notify(hwnd, NIM_ADD, Some(&tip()), None);
        }
        return 0;
    }
    // SAFETY: default processing.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

fn tip() -> String {
    tr(S::TrayMainTip).to_owned()
}

fn window() -> HWND {
    if let Some(h) = ST.with(|s| s.borrow().as_ref().map(|t| t.hwnd)) {
        return h;
    }
    let class = wide("ArchDeskMainTray");
    // SAFETY: a message-only style hidden window of this thread.
    unsafe {
        let inst = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: inst,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        CreateWindowExW(
            0,
            class.as_ptr(),
            class.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            inst,
            null(),
        )
    }
}

/// Hides `main` to the tray (icon added; a one-time balloon says so).
pub fn hide_to_tray(main: HWND, favorites: Vec<String>) {
    let hwnd = window();
    if hwnd.is_null() {
        return;
    }
    let (was_shown, told) = ST.with(|s| {
        let mut s = s.borrow_mut();
        let t = s.get_or_insert(Tray {
            hwnd,
            main,
            favorites: Vec::new(),
            shown: false,
            told: false,
        });
        t.main = main;
        t.favorites = favorites;
        let r = (t.shown, t.told);
        t.shown = true;
        t.told = true;
        r
    });
    let balloon = (!told).then(|| ("ArchDesk", tr(S::TrayStillRunning)));
    notify(
        hwnd,
        if was_shown { NIM_MODIFY } else { NIM_ADD },
        Some(&tip()),
        balloon,
    );
    // SAFETY: our window.
    unsafe { ShowWindow(main, SW_HIDE) };
}

/// Brings the main window back and removes the icon.
pub fn restore(main: HWND) {
    remove_icon();
    // SAFETY: our window.
    unsafe {
        ShowWindow(main, SW_RESTORE);
        ShowWindow(main, SW_SHOW);
        SetForegroundWindow(main);
    }
}

/// Removes the icon (window shown again, or quitting).
pub fn remove_icon() {
    let hwnd = ST.with(|s| {
        s.borrow_mut().as_mut().and_then(|t| {
            let shown = std::mem::replace(&mut t.shown, false);
            shown.then_some(t.hwnd)
        })
    });
    if let Some(h) = hwnd {
        notify(h, NIM_DELETE, None, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_lists_favorites_then_actions() {
        let m = menu_items(&["Office".into(), "Home".into()]);
        assert!(!m[0].2, "header");
        assert_eq!((m[1].0, m[1].1.as_str()), (MSG_BASE, "Office"));
        assert_eq!(m[2].0, MSG_BASE + 1);
        let ids: Vec<u32> = m[3..].iter().map(|x| x.0).collect();
        assert_eq!(ids, vec![MSG_SHOW, MSG_SETTINGS, MSG_QUIT]);
        let many: Vec<String> = (0..20).map(|i| i.to_string()).collect();
        assert_eq!(menu_items(&many).len(), 1 + MAX_FAVORITES + 3);
        let none = menu_items(&[]);
        assert_eq!(none.len(), 5);
        assert!(!none[1].2);
    }
}
