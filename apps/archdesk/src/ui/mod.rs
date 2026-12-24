//! Native Win32 UI. Custom-drawn windows (main, settings, consent, session
//! toolbar/overlays) share one design-token module ([`theme`]), a tiny
//! integer layout layer ([`layout`]), a scene/widget vocabulary ([`scene`])
//! and a Direct2D/DirectWrite backend ([`gfx`]); [`host`] glues a view to a
//! window. No framework, no idle timers: windows wake only on input, worker
//! notes or while an animation runs. Legacy helpers below build the plain
//! USER32 controls still used by the file manager and chat windows.

pub(crate) mod agent;
pub(crate) mod barpanel;
pub(crate) mod call_devices;
pub(crate) mod call_win;
mod calls_tab;
pub(crate) mod chat;
pub(crate) mod conn;
pub(crate) mod consent;
pub(crate) mod dialog;
pub(crate) mod dropdown;
pub(crate) mod gfx;
pub(crate) mod host;
pub(crate) mod icons;
pub(crate) mod incoming;
pub(crate) mod instance;
pub(crate) mod invite_picker;
pub(crate) mod layout;
mod main_win;
pub(crate) mod overlay;
pub(crate) mod scene;
mod settings;
pub(crate) mod share_picker;
pub(crate) mod snapshot;
pub(crate) mod theme;
pub(crate) mod theme_mgr;
pub(crate) mod toast;
pub(crate) mod toolbar;
pub(crate) mod update_banner;
mod worker;

pub(crate) use main_win::select_w as main_win_select_w;
pub(crate) use settings::mbps as settings_mbps;

use std::cell::Cell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::ExitCode;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};

use archdesk_config::addressbook::AddressBook;
use archdesk_config::config::ClientConfig;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
use windows_sys::Win32::Graphics::Gdi::{
    CLEARTYPE_QUALITY, COLOR_BTNFACE, CreateFontW, DEFAULT_CHARSET, FW_NORMAL, HFONT,
};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows_sys::Win32::System::Ole::CF_UNICODETEXT;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::GetDpiForSystem;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::strings;

// Static constants not exported by the enabled windows-sys features.
const SS_LEFT: u32 = 0;
const SS_NOPREFIX: u32 = 0x80;

/// Posted by the worker thread when notes are queued.
pub(crate) const WM_APP_NOTE: u32 = WM_APP + 1;

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

thread_local! {
    static FONT: Cell<HFONT> = const { Cell::new(null_mut()) };
    static DPI: Cell<u32> = const { Cell::new(96) };
    static MAIN: Cell<HWND> = const { Cell::new(null_mut()) };
}

pub(crate) fn sc(v: i32) -> i32 {
    v * DPI.get() as i32 / 96
}

/// Creates a child control at unscaled 96-DPI coordinates (legacy windows).
#[allow(clippy::too_many_arguments)]
pub(crate) fn child(
    parent: HWND,
    class: &str,
    text: &str,
    style: u32,
    ex: u32,
    r: (i32, i32, i32, i32),
    id: i32,
) -> HWND {
    let (c, t) = (wide(class), wide(text));
    // SAFETY: valid parent window and NUL-terminated strings.
    let h = unsafe {
        CreateWindowExW(
            ex,
            c.as_ptr(),
            t.as_ptr(),
            WS_CHILD | WS_VISIBLE | style,
            sc(r.0),
            sc(r.1),
            sc(r.2),
            sc(r.3),
            parent,
            id as isize as HMENU,
            GetModuleHandleW(null()),
            null(),
        )
    };
    // SAFETY: WM_SETFONT with a font handle that lives for the whole process.
    unsafe { SendMessageW(h, WM_SETFONT, FONT.get() as usize, 1) };
    h
}

#[allow(dead_code)]
pub(crate) fn label(parent: HWND, text: &str, r: (i32, i32, i32, i32)) -> HWND {
    child(parent, "STATIC", text, SS_LEFT | SS_NOPREFIX, 0, r, -1)
}

pub(crate) fn get_text(h: HWND) -> String {
    // SAFETY: valid window; the buffer is sized from GetWindowTextLengthW.
    unsafe {
        let n = GetWindowTextLengthW(h).max(0) as usize;
        let mut buf = vec![0u16; n + 1];
        let got = GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32).max(0) as usize;
        String::from_utf16_lossy(&buf[..got])
    }
}

pub(crate) fn set_text(h: HWND, s: &str) {
    let w = wide(s);
    // SAFETY: valid window and string.
    unsafe { SetWindowTextW(h, w.as_ptr()) };
}

pub(crate) fn message_box(parent: HWND, text: &str, error: bool) {
    // Themed (follows the app theme), not a native MessageBox.
    let kind = if error {
        dialog::Kind::Error
    } else {
        dialog::Kind::Info
    };
    dialog::info(parent, kind, "ArchDesk", text);
}

pub(crate) fn copy_to_clipboard(owner: HWND, text: &str) -> bool {
    let w = wide(text);
    let bytes = w.len() * 2;
    // SAFETY: standard clipboard sequence; the global block is handed to the
    // clipboard on success (and owned by it afterwards).
    unsafe {
        if OpenClipboard(owner) == 0 {
            return false;
        }
        EmptyClipboard();
        let h = GlobalAlloc(GMEM_MOVEABLE, bytes);
        let mut ok = false;
        if !h.is_null() {
            let p = GlobalLock(h);
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(w.as_ptr().cast::<u8>(), p.cast::<u8>(), bytes);
                GlobalUnlock(h);
                ok = !SetClipboardData(u32::from(CF_UNICODETEXT), h).is_null();
            }
        }
        CloseClipboard();
        ok
    }
}

pub(crate) fn register_class(name: &str, proc_: WNDPROC) {
    let n = wide(name);
    // The class name must outlive the registration: leak it (a few bytes, once).
    let n: &'static [u16] = Box::leak(n.into_boxed_slice());
    // SAFETY: a fully initialised WNDCLASSEXW.
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: proc_,
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: GetModuleHandleW(null()),
            hIcon: LoadIconW(GetModuleHandleW(null()), 1 as _),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: (COLOR_BTNFACE + 1) as usize as _,
            lpszMenuName: null(),
            lpszClassName: n.as_ptr(),
            hIconSm: null_mut(),
        };
        RegisterClassExW(&wc);
    }
}

pub(crate) fn make_font(points: i32, weight: u32) -> HFONT {
    let face = wide("Segoe UI");
    // SAFETY: valid face name.
    unsafe {
        CreateFontW(
            -(points * DPI.get() as i32 / 72),
            0,
            0,
            0,
            weight as i32,
            0,
            0,
            0,
            u32::from(DEFAULT_CHARSET),
            0,
            0,
            u32::from(CLEARTYPE_QUALITY),
            0,
            face.as_ptr(),
        )
    }
}

/// Paths the UI works with.
pub struct Paths {
    pub data_dir: PathBuf,
    pub config: PathBuf,
    pub book: PathBuf,
    pub identity: PathBuf,
}

/// Theme preference from the config.
pub(crate) fn prefs_of(cfg: &ClientConfig) -> host::Prefs {
    host::Prefs {
        theme: cfg.ui.theme.clone(),
        accent: theme::Accent::parse(&cfg.ui.accent),
    }
}

/// After an install / uninstall / revoke result (Settings > Security): the
/// main window re-reads the real service state for its toggle.
pub(crate) fn refresh_main_service() {
    host::with(MAIN.get(), |h, v| {
        if let Some(w) = (v as &mut dyn std::any::Any).downcast_mut::<main_win::MainWin>() {
            w.refresh_service();
            h.invalidate();
        }
    });
}

/// Called by the settings window after a successful save.
fn settings_saved(cfg: ClientConfig) {
    // Language, theme and accent apply live to every open window.
    init_prefs(&cfg);
    // Graphics: UI render target at once, the viewer with the next session.
    crate::graphics::apply_fast(&cfg.graphics, false);
    let main = MAIN.get();
    host::with(main, |h, v| {
        if let Some(w) = (v as &mut dyn std::any::Any).downcast_mut::<main_win::MainWin>()
            && let Some(rt) = w.rt.as_mut()
        {
            rt.worker
                .send(worker::Cmd::Server(cfg.server.effective_url()));
            rt.worker.send(worker::Cmd::Opts(
                crate::session_win::SessionOpts::from_config(&cfg),
            ));
            rt.cfg = cfg;
            w.refresh_service();
            h.invalidate();
        }
    });
}

/// Per-thread UI setup for windows created outside the main UI thread (session viewer, tray).
pub(crate) fn init_thread() {
    // SAFETY: trivial calls.
    let dpi = unsafe { GetDpiForSystem() };
    DPI.set(dpi.max(96));
    if FONT.get().is_null() {
        FONT.set(make_font(9, FW_NORMAL));
    }
    let icc = INITCOMMONCONTROLSEX {
        dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_BAR_CLASSES | ICC_STANDARD_CLASSES,
    };
    // SAFETY: valid struct.
    unsafe { InitCommonControlsEx(&icc) };
}

/// The main window, for posts from other UI threads (session viewer).
static MAIN_ANY: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
/// Session viewer -> main window: the chat panel width changed (save it).
pub(crate) const WM_APP_CHAT_WIDTH: u32 = WM_APP + 60;
/// Session viewer -> main window: a controller session ended (come forward).
pub(crate) const WM_APP_SESSION_ENDED: u32 = WM_APP + 61;
/// Session viewer -> main window: hardware graphics failed (persist software).
pub(crate) const WM_APP_GFX_FALLBACK: u32 = WM_APP + 62;

/// Posts msg to the main window (no-op without one).
pub(crate) fn post_main(msg: u32) {
    let h = MAIN_ANY.load(std::sync::atomic::Ordering::Relaxed);
    if h != 0 {
        // SAFETY: posting to our own window (fails harmlessly once gone).
        unsafe { PostMessageW(h as HWND, msg, 0, 0) };
    }
}

/// One-time migration (favorites appeared): a contact named "Mini PC" (the
/// lead's test PC) becomes a favorite. Only the `favorite` field changes,
/// and only once (a marker file), so un-starring it later sticks.
pub(crate) fn migrate_favorites(book: &mut AddressBook, paths: &Paths) {
    let marker = paths.data_dir.join("favorites-migrated");
    if marker.exists() {
        return;
    }
    let uid = book
        .list()
        .iter()
        .find(|e| e.name.trim().eq_ignore_ascii_case("mini pc") && !e.favorite)
        .map(|e| e.uid.clone());
    if let Some(uid) = uid {
        let edit = archdesk_config::addressbook::EntryEdit {
            favorite: Some(true),
            ..Default::default()
        };
        if book.edit(&uid, edit, archdesk_config::now_ms()).is_ok()
            && let Err(e) = book.save(&paths.book)
        {
            tracing::warn!(error = %e, "address book not saved");
        }
    }
    let _ = std::fs::write(marker, b"1");
}

/// The previous run crashed: say so and offer the report folder.
fn crash_notice(owner: HWND, data_dir: &std::path::Path, crashed: bool, gfx_reset: bool) {
    if !crashed {
        return;
    }
    let dir = crate::crash::dir_of(data_dir);
    let mut text = strings::tr(strings::S::CrashText).to_owned();
    if gfx_reset {
        text.push('\n');
        text.push_str(strings::tr(strings::S::GfxResetAfterCrash));
    }
    let choice = dialog::ask(
        owner,
        dialog::Kind::Warning,
        strings::tr(strings::S::CrashTitle),
        &text,
        &[
            (strings::tr(strings::S::Close), scene::Btn::Secondary),
            (strings::tr(strings::S::CrashOpen), scene::Btn::Primary),
        ],
    );
    if choice == Some(1) {
        crate::places::open_explorer([&dir]);
    }
}

/// Language and theme preferences for this process.
pub(crate) fn init_prefs(cfg: &ClientConfig) {
    // SAFETY: trivial call.
    let sys_lang = unsafe { GetUserDefaultUILanguage() };
    strings::set_lang(strings::resolve(&cfg.ui.language, sys_lang & 0x3ff == 0x19));
    host::set_prefs(prefs_of(cfg));
    crate::session_ui::set_screenshot_prefs(
        &cfg.files.screenshot_dir,
        &cfg.files.screenshot_hotkey,
        cfg.files.screenshot_clipboard,
    );
    archdesk_media_win::win::render::Renderer::set_capture_excluded(cfg.security.hide_from_capture);
    call_win::set_hide_call_windows(cfg.security.hide_call_windows);
    chat::set_saved_width(cfg.ui.chat_width);
}

fn create_main(paths: Paths, cfg: ClientConfig) -> HWND {
    init_prefs(&cfg);
    init_thread();
    chat::set_popup_state_file(paths.data_dir.join("chat-window.txt"));
    let first_pw = strings::temp_password();
    let mut win = main_win::MainWin {
        m: main_win::MainModel::new(first_pw.clone()),
        rt: None,
        quitting: false,
    };
    win.m.net = if cfg.server.effective_url().is_empty() {
        worker::NetState::NoServer
    } else {
        worker::NetState::Connecting
    };
    if !host::system_motion() {
        win.m.settle();
    }
    let spec = host::Spec {
        class: "ArchDeskMain",
        title: "ArchDesk",
        style: WS_OVERLAPPEDWINDOW,
        ex: 0,
        size: theme::win::MAIN,
        owner: null_mut(),
        drop_shadow: false,
        center: false,
    };
    let hwnd = host::create(&spec, Box::new(win));
    if hwnd.is_null() {
        return hwnd;
    }
    MAIN.set(hwnd);
    MAIN_ANY.store(hwnd as isize, std::sync::atomic::Ordering::Relaxed);
    let mut book = AddressBook::load(&paths.book).unwrap_or_else(|e| {
        // The next save would replace it: keep what is there.
        let bad = paths
            .book
            .with_extension(format!("bad-{}", archdesk_config::now_ms()));
        let kept = std::fs::copy(&paths.book, &bad).is_ok();
        tracing::error!(error = %e, copy = %bad.display(), kept, "address book not readable");
        AddressBook::default()
    });
    migrate_favorites(&mut book, &paths);
    let notes = Arc::new(Mutex::new(VecDeque::new()));
    let q = Arc::clone(&notes);
    let target = hwnd as isize;
    let host_pw = Arc::new(Mutex::new(first_pw));
    let worker = worker::spawn(
        cfg.server.effective_url(),
        paths.identity.clone(),
        paths.config.clone(),
        crate::session_win::SessionOpts::from_config(&cfg),
        Arc::clone(&host_pw),
        move |n| {
            if let Ok(mut q) = q.lock() {
                q.push_back(n);
            }
            // SAFETY: posting to a window handle is safe even if it was destroyed.
            unsafe { PostMessageW(target as HWND, WM_APP_NOTE, 0, 0) };
        },
    );
    host::with(hwnd, |_, v| {
        if let Some(w) = (v as &mut dyn std::any::Any).downcast_mut::<main_win::MainWin>() {
            w.rt = Some(main_win::Runtime {
                paths,
                cfg,
                book,
                worker,
                notes,
                host_pw,
                my_id: None,
            });
            w.refresh_lists();
            w.refresh_service();
        }
    });
    hwnd
}

/// Runs the window until it is closed.
static CONFIG_PATH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// ArchDesk.toml of this run (calls read the camera device from it).
pub fn config_path() -> PathBuf {
    CONFIG_PATH.get().cloned().unwrap_or_default()
}

pub(crate) fn set_config_path(p: &std::path::Path) {
    let _ = CONFIG_PATH.set(p.to_path_buf());
}

/// `--answer-call` (started by the notifier agent): answered once online.
pub static PENDING_ANSWER: Mutex<Option<String>> = Mutex::new(None);

pub fn run(paths: Paths, cfg: ClientConfig) -> Result<ExitCode, String> {
    // One window per ID and session: a second launch hands its intent to the
    // running window and exits (instance.rs); an update restart never defers.
    let intent = {
        let answer = PENDING_ANSWER.lock().ok().and_then(|p| p.clone());
        let ended = crate::session_ui::LAST_ENDED
            .lock()
            .ok()
            .and_then(|l| l.clone());
        instance::intent_of(
            answer.as_deref(),
            ended.as_ref().map(|(p, w)| (p.as_str(), w.as_str())),
        )
    };
    let startup = crate::updates::startup();
    let skip = instance::bypass(startup.updated_from.is_some(), startup.ack.is_some());
    init_prefs(&cfg);
    if let instance::Acquire::Exit = instance::acquire(&paths.data_dir, &intent, skip) {
        return Ok(ExitCode::SUCCESS);
    }
    let _ = CONFIG_PATH.set(paths.config.clone());
    // The notifier agent (installed exe) follows this window's settings.
    agent::remember_config(&paths.config);
    let data_dir = paths.data_dir.clone();
    // A crash last time: hardware graphics options go back to the safe
    // defaults (software UI, automatic presentation) before anything paints.
    let crashed = crate::crash::take_pending(&data_dir);
    let mut cfg = cfg;
    let gfx_reset = crashed && cfg.graphics != archdesk_config::config::GraphicsConfig::default();
    if gfx_reset {
        cfg.graphics = archdesk_config::config::GraphicsConfig::default();
        if let Err(e) = cfg.save(&paths.config) {
            tracing::warn!(error = %e, "graphics reset not saved");
        }
    }
    crate::graphics::apply_fast(&cfg.graphics, crashed);
    let hwnd = create_main(paths, cfg);
    if hwnd.is_null() {
        return Err("could not create the main window".into());
    }
    instance::window_up(hwnd);
    // SAFETY: our window.
    unsafe { ShowWindow(hwnd, SW_SHOW) };
    // Started by an in-app update: the old process waits for this window.
    let after_update = update_banner::on_window_up();
    host::with(hwnd, |h, _| {
        h.after(main_win::T_UPDATE, update_banner::FIRST_CHECK_MS);
        if after_update {
            h.after(main_win::T_UPD_SVC, update_banner::SERVICE_CHECK_MS);
        }
    });
    post_main(update_banner::WM_APP_UPDATE);
    crash_notice(hwnd, &data_dir, crashed, gfx_reset);
    // Started by the notifier for an accepted invitation: watch login / join.
    if PENDING_ANSWER.lock().is_ok_and(|p| p.is_some()) {
        incoming::answer_begin();
        host::with(hwnd, |h, _| h.after(main_win::T_ANSWER, 1000));
    }
    // Opened after a `--connect` session: show how it ended.
    if crate::session_ui::LAST_ENDED
        .lock()
        .is_ok_and(|l| l.is_some())
    {
        post_main(WM_APP_SESSION_ENDED);
    }
    // SAFETY: standard message loop on this thread's windows.
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests;
