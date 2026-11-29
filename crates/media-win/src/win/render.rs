//! Viewer window: flip-model swapchain (`FLIP_DISCARD`, frame-latency
//! waitable object, max latency 1). Presents when a new frame arrives and
//! when the view changes (resize, pan, scale mode); the video processor
//! converts NV12 -> BGRA and scales the chosen part ([`crate::view`]) directly
//! into the back buffer.
//!
//! Session features: fit / 100% (panning follows the mouse) / fill, F11
//! fullscreen, keyboard capture (a low-level hook forwards Win, Alt+Tab, ...
//! while the window is in the foreground), IME disabled (scan codes go to the
//! remote IME), remote cursor shape or a dot cursor, screenshots (PNG via
//! the app's writer, BMP fallback).
//!
//! The window is capturable by default (Snipping Tool, Win+Shift+S,
//! recorders). [`Renderer::set_capture_excluded`] applies
//! `WDA_EXCLUDEFROMCAPTURE` (Windows 10 2004+) when the user asks for it
//! (Settings > Security) or for a loopback session ("hall of mirrors").
//! Local screenshot keys (PrintScreen, Win+Shift+S) stay local while
//! keyboard capture is on unless [`Renderer::set_send_shot_keys`] is set.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU8, AtomicU32, AtomicU64, Ordering};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_UNSPECIFIED, DXGI_FORMAT, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_MWA_NO_ALT_ENTER, DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2,
    IDXGISwapChain1, IDXGISwapChain2,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::WaitForSingleObjectEx;
use windows::Win32::UI::Input::Ime::ImmAssociateContext;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, VK_F11};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, Interface, PCWSTR, w};

use super::convert::{self, FORMAT_BGRA, VideoConverter};
use super::d3d::Gpu;
use super::{Ctx, MediaError, Result};
use crate::view::{self, ScaleMode};

const FLAG_CLOSE: u32 = 1;
const FLAG_RESIZE: u32 = 2;
const FLAG_REDRAW: u32 = 4;
static FLAGS: AtomicU32 = AtomicU32::new(0);

/// User input captured by the viewer window (coordinates normalised to
/// 0..65535 over the remote image, independent of window size and scale mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewerInput {
    Mouse {
        x: u32,
        y: u32,
        /// bit0 left, bit1 right, bit2 middle, bit3 X1, bit4 X2
        buttons: u32,
        wheel: i32,
        hwheel: i32,
    },
    Key {
        scancode: u32,
        up: bool,
        extended: bool,
    },
    FocusLost,
    /// The mouse is at the top edge of the window (show the toolbar).
    TopEdge,
    /// Fullscreen toggled (F11 or toolbar).
    Fullscreen(bool),
    /// The screenshot hotkey was pressed (stays local, never forwarded).
    Screenshot,
}

/// Screenshot hotkey: `vk | mods << 16` (mods: bit0 Ctrl, bit1 Shift,
/// bit2 Alt); 0 = none. Default F12.
static SHOT_KEY: AtomicU32 = AtomicU32::new(0x7B);
/// Key-up of a consumed hotkey is swallowed too.
static SHOT_UP: AtomicU32 = AtomicU32::new(0);

/// Hotkey modifiers bits for [`hotkey_matches`].
pub const MOD_CTRL: u8 = 1;
pub const MOD_SHIFT: u8 = 2;
pub const MOD_ALT: u8 = 4;

/// True when `vk` with exactly the modifiers `mods` is the hotkey `key`.
pub fn hotkey_matches(key: u32, vk: u32, mods: u8) -> bool {
    key != 0 && key & 0xffff == vk && (key >> 16) as u8 == mods
}

/// Parses "F12", "Ctrl+Shift+S", "Alt+P" (case-insensitive); None if invalid.
pub fn parse_hotkey(s: &str) -> Option<(u32, u8)> {
    let mut mods = 0u8;
    let mut vk = None;
    for part in s.split('+').map(str::trim).filter(|p| !p.is_empty()) {
        match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => mods |= MOD_CTRL,
            "shift" => mods |= MOD_SHIFT,
            "alt" => mods |= MOD_ALT,
            k => {
                let u = k.to_ascii_uppercase();
                vk = if let Some(n) = u.strip_prefix('F').and_then(|n| n.parse::<u32>().ok()) {
                    (1..=24).contains(&n).then_some(0x6F + n)
                } else if u.len() == 1 && u.chars().all(|c| c.is_ascii_alphanumeric()) {
                    Some(u32::from(u.as_bytes()[0]))
                } else {
                    None
                };
                vk?;
            }
        }
    }
    vk.map(|v| (v, mods))
}

static INPUT: Mutex<Vec<ViewerInput>> = Mutex::new(Vec::new());
static VIDEO_SIZE: AtomicU64 = AtomicU64::new(0);
static LAST_POS: AtomicU64 = AtomicU64::new(0);
/// Remote cursor: a standard `IDC_*` id (0 = hidden).
static CURSOR_ID: AtomicU64 = AtomicU64::new(32512);
static CURSOR_DOT: AtomicBool = AtomicBool::new(false);
static SCALE: AtomicU8 = AtomicU8::new(0);
static PAN: AtomicU64 = AtomicU64::new((32768u64 << 32) | 32768);
static CAPTURE_KEYS: AtomicBool = AtomicBool::new(false);
static VIEWER_HWND: AtomicIsize = AtomicIsize::new(0);
static SAVED_PLACEMENT: Mutex<Option<(isize, RECT)>> = Mutex::new(None);
static DOT: AtomicIsize = AtomicIsize::new(0);
/// Width (px) at the right of the client area covered by a docked panel (chat).
static RIGHT_INSET: AtomicU32 = AtomicU32::new(0);

fn push_input(i: ViewerInput) {
    if let Ok(mut q) = INPUT.lock()
        && q.len() < 4096
    {
        q.push(i);
    }
}

fn client_of(hwnd: HWND) -> (u32, u32) {
    let mut r = RECT::default();
    unsafe {
        let _ = GetClientRect(hwnd, &mut r);
    }
    (
        (r.right - r.left).max(0) as u32,
        (r.bottom - r.top).max(0) as u32,
    )
}

/// Client area available to the video (left of a docked panel).
fn video_client(hwnd: HWND) -> (u32, u32) {
    let (w, h) = client_of(hwnd);
    (
        w.saturating_sub(RIGHT_INSET.load(Ordering::Relaxed)).max(1),
        h,
    )
}

fn video_size() -> (u32, u32) {
    let v = VIDEO_SIZE.load(Ordering::Relaxed);
    ((v >> 32) as u32, v as u32)
}

fn pan() -> (u32, u32) {
    let p = PAN.load(Ordering::Relaxed);
    ((p >> 32) as u32, p as u32)
}

fn current_layout(client: (u32, u32)) -> (view::R, view::R) {
    view::layout(
        ScaleMode::from_u8(SCALE.load(Ordering::Relaxed)),
        video_size(),
        client,
        pan(),
    )
}

fn normalize(hwnd: HWND, cx: i32, cy: i32) -> (u32, u32) {
    let client = video_client(hwnd);
    let vs = video_size();
    if vs.0 == 0 {
        let n = |c: i32, d: u32| {
            (i64::from(c.max(0)) * 65535 / i64::from(d.max(2) - 1)).min(65535) as u32
        };
        return (n(cx, client.0), n(cy, client.1));
    }
    let (s, d) = current_layout(client);
    view::to_remote(s, d, vs, (cx, cy))
}

fn mk_buttons(wp: usize) -> u32 {
    let k = wp & 0xffff;
    let mut b = 0;
    for (mask, bit) in [(0x1, 1), (0x2, 2), (0x10, 4), (0x20, 8), (0x40, 16)] {
        if k & mask != 0 {
            b |= bit;
        }
    }
    b
}

/// Small black dot with a white ring ("local cursor policy: dot").
fn dot_cursor() -> HCURSOR {
    let h = DOT.load(Ordering::Relaxed);
    if h != 0 {
        return HCURSOR(h as *mut _);
    }
    let mut and = [0xffu8; 128];
    let mut xor = [0u8; 128];
    for y in 13..20usize {
        for x in 13..20usize {
            let (dx, dy) = (x as i32 - 16, y as i32 - 16);
            let r2 = dx * dx + dy * dy;
            if r2 <= 10 {
                let (byte, bit) = (y * 4 + x / 8, 0x80u8 >> (x % 8));
                and[byte] &= !bit;
                if r2 > 4 {
                    xor[byte] |= bit; // white ring
                }
            }
        }
    }
    let c = unsafe {
        CreateCursor(
            GetModuleHandleW(None).ok().map(Into::into),
            16,
            16,
            32,
            32,
            and.as_ptr().cast(),
            xor.as_ptr().cast(),
        )
    };
    match c {
        Ok(c) => {
            DOT.store(c.0 as isize, Ordering::Relaxed);
            c
        }
        Err(_) => unsafe { LoadCursorW(None, IDC_CROSS).unwrap_or_default() },
    }
}

fn toggle_fullscreen(hwnd: HWND) -> bool {
    let mut saved = SAVED_PLACEMENT.lock().unwrap_or_else(|e| e.into_inner());
    unsafe {
        if let Some((style, r)) = saved.take() {
            SetWindowLongPtrW(hwnd, GWL_STYLE, style);
            let _ = SetWindowPos(
                hwnd,
                None,
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_FRAMECHANGED | SWP_NOZORDER | SWP_NOOWNERZORDER,
            );
            push_input(ViewerInput::Fullscreen(false));
            return false;
        }
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        let mut r = RECT::default();
        let _ = GetWindowRect(hwnd, &mut r);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut mi);
        let m = mi.rcMonitor;
        SetWindowLongPtrW(
            hwnd,
            GWL_STYLE,
            (style & !(WS_OVERLAPPEDWINDOW.0 as isize)) | (WS_POPUP.0 | WS_VISIBLE.0) as isize,
        );
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            m.left,
            m.top,
            m.right - m.left,
            m.bottom - m.top,
            SWP_FRAMECHANGED | SWP_NOOWNERZORDER,
        );
        *saved = Some((style, r));
    }
    push_input(ViewerInput::Fullscreen(true));
    true
}

/// Keyboard capture: while the viewer is the foreground window, every key
/// (incl. Win, Alt+Tab, Alt+Esc, Ctrl+Esc) goes to the remote PC instead of
/// the local shell. F11 stays local (fullscreen). Ctrl+Alt+Del cannot be
/// intercepted (secure attention sequence): use the toolbar.
unsafe extern "system" fn keyboard_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32
        && CAPTURE_KEYS.load(Ordering::Relaxed)
        && unsafe { GetForegroundWindow() }.0 as isize == VIEWER_HWND.load(Ordering::Relaxed)
    {
        // SAFETY: for HC_ACTION, lParam points to a KBDLLHOOKSTRUCT.
        let k = unsafe { &*(lp.0 as *const KBDLLHOOKSTRUCT) };
        if k.flags.0 & LLKHF_INJECTED.0 == 0 && k.vkCode != u32::from(VK_F11.0) {
            let up = k.flags.0 & LLKHF_UP.0 != 0;
            let extended = k.flags.0 & LLKHF_EXTENDED.0 != 0;
            let send = SEND_SHOT_KEYS.load(Ordering::Relaxed);
            let mods = shot_mods(k.vkCode, up);
            // The app's own screenshot hotkey: never forwarded.
            let hk_mods = ((mods >> 2) & 1) | (mods & 2) | ((mods >> 1) & 4);
            if !up && hotkey_matches(SHOT_KEY.load(Ordering::Relaxed), k.vkCode, hk_mods) {
                SHOT_UP.store(k.vkCode, Ordering::Relaxed);
                push_input(ViewerInput::Screenshot);
                return LRESULT(1);
            }
            if up && SHOT_UP.load(Ordering::Relaxed) == k.vkCode {
                SHOT_UP.store(0, Ordering::Relaxed);
                return LRESULT(1);
            }
            if !send {
                match shot_key(k.vkCode, up, mods) {
                    ShotKey::Local => {
                        return unsafe { CallNextHookEx(None, code, wp, lp) };
                    }
                    ShotKey::Snip => {
                        // Release the modifiers on the remote, then run the
                        // shortcut locally (injected keys pass this hook).
                        for (sc, ext) in held_mod_scancodes() {
                            push_input(ViewerInput::Key {
                                scancode: sc,
                                up: true,
                                extended: ext,
                            });
                        }
                        inject_snip();
                        return LRESULT(1);
                    }
                    ShotKey::Swallow => return LRESULT(1),
                    ShotKey::Remote => {}
                }
            }
            push_input(ViewerInput::Key {
                scancode: k.scanCode,
                up,
                extended,
            });
            return LRESULT(1);
        }
    }
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

/// Ctrl / Shift / Alt state for messages (keys reach the window normally).
fn key_mods() -> u8 {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_MENU, VK_SHIFT};
    // SAFETY: trivial queries.
    let down = |k: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY| unsafe {
        GetKeyState(i32::from(k.0)) < 0
    };
    (u8::from(down(VK_CONTROL)) * MOD_CTRL)
        | (u8::from(down(VK_SHIFT)) * MOD_SHIFT)
        | (u8::from(down(VK_MENU)) * MOD_ALT)
}

/// Tracked modifier state of physical keys seen by the hook (the hook
/// swallows them, so `GetAsyncKeyState` cannot be used): bit0 Win, bit1 Shift.
static HOOK_MODS: AtomicU8 = AtomicU8::new(0);
/// S down was turned into a local Win+Shift+S: swallow its key-up too.
static SNIP_PENDING: AtomicBool = AtomicBool::new(false);
static SEND_SHOT_KEYS: AtomicBool = AtomicBool::new(false);
static EXCLUDE_CAPTURE: AtomicBool = AtomicBool::new(false);

const VK_S: u32 = 0x53;
const VK_SNAPSHOT_: u32 = 0x2C;
const VK_LWIN_: u32 = 0x5B;
const VK_RWIN_: u32 = 0x5C;
const VK_SHIFT_: u32 = 0x10;
const VK_LSHIFT_: u32 = 0xA0;
const VK_RSHIFT_: u32 = 0xA1;

/// Updates and returns the tracked modifiers for this key event.
fn shot_mods(vk: u32, up: bool) -> u8 {
    let bit = match vk {
        VK_LWIN_ | VK_RWIN_ => 1,
        VK_SHIFT_ | VK_LSHIFT_ | VK_RSHIFT_ => 2,
        0x11 | 0xA2 | 0xA3 => 4,
        0x12 | 0xA4 | 0xA5 => 8,
        _ => 0,
    };
    if bit != 0 {
        if up {
            HOOK_MODS.fetch_and(!bit, Ordering::Relaxed);
        } else {
            HOOK_MODS.fetch_or(bit, Ordering::Relaxed);
        }
    }
    HOOK_MODS.load(Ordering::Relaxed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShotKey {
    /// Forward to the remote PC as usual.
    Remote,
    /// Let the local shell have it (PrintScreen).
    Local,
    /// Win+Shift+S: inject the shortcut locally.
    Snip,
    /// Key-up of an S that became a local snip.
    Swallow,
}

/// Decides where a screenshot key goes while keyboard capture is on.
fn shot_key(vk: u32, up: bool, mods: u8) -> ShotKey {
    if vk == VK_SNAPSHOT_ {
        return ShotKey::Local;
    }
    if vk == VK_S {
        if up {
            if SNIP_PENDING.swap(false, Ordering::Relaxed) {
                return ShotKey::Swallow;
            }
        } else if mods & 3 == 3 {
            SNIP_PENDING.store(true, Ordering::Relaxed);
            return ShotKey::Snip;
        }
    }
    ShotKey::Remote
}

fn held_mod_scancodes() -> [(u32, bool); 2] {
    [(0x5B, true), (0x2A, false)]
}

/// Sends Win+Shift+S to the local shell (Snipping Tool overlay).
fn inject_snip() {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
        VIRTUAL_KEY,
    };
    let key = |vk: u32, up: bool| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(vk as u16),
                wScan: 0,
                dwFlags: if up {
                    KEYEVENTF_KEYUP
                } else {
                    KEYBD_EVENT_FLAGS(0)
                },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let seq = [
        key(VK_LWIN_, false),
        key(VK_LSHIFT_, false),
        key(VK_S, false),
        key(VK_S, true),
        key(VK_LSHIFT_, true),
        key(VK_LWIN_, true),
    ];
    // SAFETY: plain array of keyboard inputs.
    unsafe { SendInput(&seq, std::mem::size_of::<INPUT>() as i32) };
}

fn apply_affinity(hwnd: HWND, exclude: bool) {
    let a = if exclude {
        WDA_EXCLUDEFROMCAPTURE
    } else {
        WDA_NONE
    };
    // SAFETY: our window.
    if let Err(e) = unsafe { SetWindowDisplayAffinity(hwnd, a) } {
        tracing::warn!(error = %e, exclude, "SetWindowDisplayAffinity failed");
    }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CLOSE => {
            FLAGS.fetch_or(FLAG_CLOSE, Ordering::SeqCst);
            LRESULT(0)
        }
        WM_SIZE => {
            FLAGS.fetch_or(FLAG_RESIZE | FLAG_REDRAW, Ordering::SeqCst);
            LRESULT(0)
        }
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP
        | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_XBUTTONDOWN | WM_XBUTTONUP => {
            let cx = (lp.0 & 0xffff) as i16 as i32;
            let cy = ((lp.0 >> 16) & 0xffff) as i16 as i32;
            if msg == WM_MOUSEMOVE {
                if cy < 6 {
                    push_input(ViewerInput::TopEdge);
                }
                // 100% / fill: the visible part follows the mouse.
                if SCALE.load(Ordering::Relaxed) != ScaleMode::Fit.as_u8() {
                    let (cw, ch) = video_client(hwnd);
                    let f = |c: i32, d: u32| {
                        (i64::from(c.clamp(0, d as i32)) * 65535 / i64::from(d.max(1))) as u64
                    };
                    let p = (f(cx, cw) << 32) | f(cy, ch);
                    if PAN.swap(p, Ordering::Relaxed) != p {
                        FLAGS.fetch_or(FLAG_REDRAW, Ordering::SeqCst);
                    }
                }
            }
            let (x, y) = normalize(hwnd, cx, cy);
            LAST_POS.store((u64::from(x) << 32) | u64::from(y), Ordering::Relaxed);
            let buttons = mk_buttons(wp.0);
            unsafe {
                if buttons != 0 && msg != WM_MOUSEMOVE {
                    SetCapture(hwnd);
                } else if buttons == 0 {
                    let _ = ReleaseCapture();
                }
            }
            push_input(ViewerInput::Mouse {
                x,
                y,
                buttons,
                wheel: 0,
                hwheel: 0,
            });
            LRESULT(if msg == WM_XBUTTONDOWN || msg == WM_XBUTTONUP {
                1
            } else {
                0
            })
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let delta = ((wp.0 >> 16) & 0xffff) as i16 as i32;
            let p = LAST_POS.load(Ordering::Relaxed);
            push_input(ViewerInput::Mouse {
                x: (p >> 32) as u32,
                y: p as u32,
                buttons: mk_buttons(wp.0),
                wheel: if msg == WM_MOUSEWHEEL { delta } else { 0 },
                hwheel: if msg == WM_MOUSEHWHEEL { delta } else { 0 },
            });
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN if wp.0 == usize::from(VK_F11.0) => {
            toggle_fullscreen(hwnd);
            LRESULT(0)
        }
        WM_KEYUP | WM_SYSKEYUP if wp.0 == usize::from(VK_F11.0) => LRESULT(0),
        WM_KEYDOWN | WM_SYSKEYDOWN
            if hotkey_matches(SHOT_KEY.load(Ordering::Relaxed), wp.0 as u32, key_mods()) =>
        {
            SHOT_UP.store(wp.0 as u32, Ordering::Relaxed);
            push_input(ViewerInput::Screenshot);
            LRESULT(0)
        }
        WM_KEYUP | WM_SYSKEYUP if SHOT_UP.load(Ordering::Relaxed) == wp.0 as u32 => {
            SHOT_UP.store(0, Ordering::Relaxed);
            LRESULT(0)
        }
        WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP => {
            // Only reached when keyboard capture is off (the hook takes the keys otherwise).
            push_input(ViewerInput::Key {
                scancode: ((lp.0 >> 16) & 0xff) as u32,
                up: msg == WM_KEYUP || msg == WM_SYSKEYUP,
                extended: (lp.0 >> 24) & 1 != 0,
            });
            // Alt/F10 go to the remote PC, not to our window menu.
            LRESULT(0)
        }
        WM_KILLFOCUS => {
            // Focus moved (e.g. to the Snipping Tool overlay): release keys
            // only; the window stays visible and keeps its last frame.
            push_input(ViewerInput::FocusLost);
            HOOK_MODS.store(0, Ordering::Relaxed);
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_PAINT => {
            // Re-present the last frame after occlusion, capture overlays,
            // DPI or display changes (the swapchain has no redirection bitmap).
            FLAGS.fetch_or(FLAG_REDRAW, Ordering::SeqCst);
            unsafe {
                let _ = windows::Win32::Graphics::Gdi::ValidateRect(Some(hwnd), None);
            }
            LRESULT(0)
        }
        WM_ACTIVATE | WM_DISPLAYCHANGE | WM_DPICHANGED | WM_DWMCOMPOSITIONCHANGED => {
            FLAGS.fetch_or(FLAG_REDRAW, Ordering::SeqCst);
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_SETCURSOR if (lp.0 & 0xffff) as u32 == HTCLIENT => {
            let id = CURSOR_ID.load(Ordering::Relaxed);
            unsafe {
                if CURSOR_DOT.load(Ordering::Relaxed) {
                    SetCursor(Some(dot_cursor()));
                } else if id == 0 {
                    SetCursor(None);
                } else {
                    let c = LoadCursorW(None, PCWSTR(id as usize as *const u16)).ok();
                    SetCursor(c);
                }
            }
            LRESULT(1)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

const SWAP_FLAGS: DXGI_SWAP_CHAIN_FLAG = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;

/// Screenshot writer: (path, width, height, top-down opaque BGRA).
pub type ShotWriter = fn(&std::path::Path, u32, u32, &[u8]) -> std::io::Result<()>;
static SHOT_WRITER: std::sync::OnceLock<ShotWriter> = std::sync::OnceLock::new();

/// Replaces the BMP writer (the app saves PNG and may copy to the clipboard).
pub fn set_screenshot_writer(w: ShotWriter) {
    let _ = SHOT_WRITER.set(w);
}

/// Writes a top-down BGRA image as a 32-bit BMP.
pub fn write_bmp(path: &std::path::Path, w: u32, h: u32, bgra: &[u8]) -> std::io::Result<()> {
    let img = (w * h * 4) as usize;
    let mut f = Vec::with_capacity(54 + img);
    f.extend_from_slice(b"BM");
    f.extend_from_slice(&((54 + img) as u32).to_le_bytes());
    f.extend_from_slice(&[0; 4]);
    f.extend_from_slice(&54u32.to_le_bytes());
    f.extend_from_slice(&40u32.to_le_bytes());
    f.extend_from_slice(&(w as i32).to_le_bytes());
    f.extend_from_slice(&(-(h as i32)).to_le_bytes());
    f.extend_from_slice(&1u16.to_le_bytes());
    f.extend_from_slice(&32u16.to_le_bytes());
    f.extend_from_slice(&[0; 24]);
    f.extend_from_slice(&bgra[..img.min(bgra.len())]);
    std::fs::write(path, f)
}

struct LastFrame {
    texture: ID3D11Texture2D,
    slice: u32,
    format: DXGI_FORMAT,
    w: u32,
    h: u32,
}

pub struct Renderer {
    hwnd: HWND,
    gpu: Gpu,
    swap: IDXGISwapChain1,
    waitable: HANDLE,
    conv: Option<(DXGI_FORMAT, VideoConverter)>,
    upload: Option<(DXGI_FORMAT, u32, u32, ID3D11Texture2D)>,
    last: Option<LastFrame>,
    hook: Option<HHOOK>,
    screenshot: Option<PathBuf>,
    pub presented: u64,
}

impl Renderer {
    pub fn new(gpu: &Gpu, title: &str, width: u32, height: u32) -> Result<Self> {
        unsafe {
            let instance = GetModuleHandleW(None).ctx("GetModuleHandleW")?;
            let class = w!("ArchDeskViewer");
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(wndproc),
                hInstance: instance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                hIcon: LoadIconW(
                    Some(instance.into()),
                    PCWSTR(std::ptr::without_provenance::<u16>(1)),
                )
                .unwrap_or_default(),
                lpszClassName: class,
                ..Default::default()
            };
            RegisterClassExW(&wc); // fails harmlessly if already registered
            let hwnd = CreateWindowExW(
                WS_EX_NOREDIRECTIONBITMAP,
                class,
                &HSTRING::from(title),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                width as i32,
                height as i32,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .ctx("CreateWindowExW")?;
            if EXCLUDE_CAPTURE.load(Ordering::Relaxed) {
                apply_affinity(hwnd, true);
            }
            // Keystrokes go to the remote IME as scan codes.
            let _ = ImmAssociateContext(hwnd, Default::default());

            let dxgi_device: IDXGIDevice = gpu.device.cast().ctx("IDXGIDevice")?;
            let adapter = dxgi_device.GetAdapter().ctx("GetAdapter")?;
            let factory: IDXGIFactory2 = adapter.GetParent().ctx("IDXGIFactory2")?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: 0,
                Height: 0,
                Format: FORMAT_BGRA,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_UNSPECIFIED,
                Flags: SWAP_FLAGS.0 as u32,
            };
            let swap = match factory.CreateSwapChainForHwnd(&gpu.device, hwnd, &desc, None, None) {
                Ok(s) => s,
                Err(e) => {
                    let _ = DestroyWindow(hwnd);
                    return Err(e).ctx("CreateSwapChainForHwnd");
                }
            };
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
            let swap2: IDXGISwapChain2 = swap.cast().ctx("IDXGISwapChain2")?;
            let _ = swap2.SetMaximumFrameLatency(1);
            let waitable = swap2.GetFrameLatencyWaitableObject();
            FLAGS.store(0, Ordering::SeqCst);
            VIEWER_HWND.store(hwnd.0 as isize, Ordering::Relaxed);
            let hook = SetWindowsHookExW(
                WH_KEYBOARD_LL,
                Some(keyboard_hook),
                Some(instance.into()),
                0,
            )
            .ok();
            Ok(Renderer {
                hwnd,
                gpu: gpu.clone(),
                swap,
                waitable,
                conv: None,
                upload: None,
                last: None,
                hook,
                screenshot: None,
                presented: 0,
            })
        }
    }

    /// Raw window handle (for owned popups such as the session toolbar).
    pub fn hwnd_raw(&self) -> isize {
        self.hwnd.0 as isize
    }

    /// Processes window messages (and redraws after resize/pan); false once the user closed the window.
    pub fn pump(&mut self) -> bool {
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if FLAGS.fetch_and(!FLAG_REDRAW, Ordering::SeqCst) & FLAG_REDRAW != 0
            && let Some(l) = self
                .last
                .as_ref()
                .map(|l| (l.texture.clone(), l.slice, l.format, l.w, l.h))
        {
            let _ = self.present_texture(&l.0, l.1, l.2, l.3, l.4);
        }
        FLAGS.load(Ordering::SeqCst) & FLAG_CLOSE == 0
    }

    /// Input events captured since the last call.
    pub fn take_input() -> Vec<ViewerInput> {
        INPUT
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default()
    }

    /// Shows the remote cursor shape (`IDC_*` id, 0 = hidden) over the video.
    pub fn set_cursor_id(id: u64) {
        CURSOR_ID.store(id, Ordering::Relaxed);
    }

    /// Local cursor policy: remote shape (`false`) or a small dot (`true`).
    pub fn set_cursor_dot(dot: bool) {
        CURSOR_DOT.store(dot, Ordering::Relaxed);
    }

    /// Keeps the video left of a docked panel px wide (0 = none); redraws.
    pub fn set_right_inset(px: u32) {
        if RIGHT_INSET.swap(px, Ordering::Relaxed) != px {
            FLAGS.fetch_or(FLAG_REDRAW, Ordering::SeqCst);
        }
    }

    /// Current docked-panel width (px).
    pub fn right_inset() -> u32 {
        RIGHT_INSET.load(Ordering::Relaxed)
    }

    pub fn set_scale_mode(m: ScaleMode) {
        SCALE.store(m.as_u8(), Ordering::Relaxed);
        FLAGS.fetch_or(FLAG_REDRAW, Ordering::SeqCst);
    }

    /// Screenshot hotkey (`vk`, modifiers; vk 0 = none).
    pub fn set_screenshot_hotkey(vk: u32, mods: u8) {
        SHOT_KEY.store(
            if vk == 0 {
                0
            } else {
                vk | u32::from(mods) << 16
            },
            Ordering::Relaxed,
        );
    }

    /// Keyboard capture (Win, Alt+Tab, ... to the remote) while focused.
    pub fn set_keyboard_capture(on: bool) {
        CAPTURE_KEYS.store(on, Ordering::Relaxed);
    }

    /// With keyboard capture on: also send PrintScreen / Win+Shift+S to the
    /// remote PC (default off: they take a local screenshot).
    pub fn set_send_shot_keys(on: bool) {
        SEND_SHOT_KEYS.store(on, Ordering::Relaxed);
    }

    /// Hides the viewer from local screen capture (`WDA_EXCLUDEFROMCAPTURE`)
    /// or makes it capturable again; applies to the current and future windows.
    pub fn set_capture_excluded(on: bool) {
        EXCLUDE_CAPTURE.store(on, Ordering::Relaxed);
        let h = VIEWER_HWND.load(Ordering::Relaxed);
        if h != 0 {
            apply_affinity(HWND(h as *mut _), on);
        }
    }

    pub fn toggle_fullscreen(&self) -> bool {
        toggle_fullscreen(self.hwnd)
    }

    /// Saves the next presented image (window content) as a BMP.
    pub fn request_screenshot(&mut self, path: PathBuf) {
        self.screenshot = Some(path);
        FLAGS.fetch_or(FLAG_REDRAW, Ordering::SeqCst);
    }

    /// Sizes the window for a `w`x`h` image: 1:1 when it fits in 85% of the
    /// monitor work area, else scaled down with the aspect ratio kept; centred.
    pub fn fit_window(&self, w: u32, h: u32) {
        unsafe {
            if SAVED_PLACEMENT.lock().map(|s| s.is_some()).unwrap_or(false) {
                return; // fullscreen
            }
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let _ = GetMonitorInfoW(
                MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST),
                &mut mi,
            );
            let wa = mi.rcWork;
            let max = (
                ((wa.right - wa.left) * 85 / 100) as u32,
                ((wa.bottom - wa.top) * 85 / 100) as u32,
            );
            let (cw, ch) = view::initial_size((w, h), max);
            let mut r = RECT {
                left: 0,
                top: 0,
                right: cw as i32,
                bottom: ch as i32,
            };
            let _ = AdjustWindowRectEx(
                &mut r,
                WS_OVERLAPPEDWINDOW,
                false,
                WS_EX_NOREDIRECTIONBITMAP,
            );
            let (ww, wh) = (r.right - r.left, r.bottom - r.top);
            let x = wa.left + ((wa.right - wa.left) - ww) / 2;
            let y = wa.top + ((wa.bottom - wa.top) - wh) / 2;
            let _ = SetWindowPos(
                self.hwnd,
                None,
                x,
                y.max(wa.top),
                ww,
                wh,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    pub fn set_title(&self, title: &str) {
        unsafe {
            let _ = SetWindowTextW(self.hwnd, &HSTRING::from(title));
        }
    }

    fn client_size(&self) -> (u32, u32) {
        client_of(self.hwnd)
    }

    fn handle_resize(&mut self) -> Result<()> {
        if FLAGS.fetch_and(!FLAG_RESIZE, Ordering::SeqCst) & FLAG_RESIZE == 0 {
            return Ok(());
        }
        // All references to the back buffers must be gone before ResizeBuffers.
        self.conv = None;
        let (w, h) = self.client_size();
        if w == 0 || h == 0 {
            return Ok(());
        }
        unsafe {
            self.swap
                .ResizeBuffers(0, w, h, DXGI_FORMAT_UNKNOWN, SWAP_FLAGS)
                .ctx("ResizeBuffers")
        }
    }

    /// Presents `src_w`x`src_h` from slice `slice` of `texture` (NV12 or BGRA)
    /// using the current scale mode. Returns false if the window is minimised.
    pub fn present_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        slice: u32,
        format: DXGI_FORMAT,
        src_w: u32,
        src_h: u32,
    ) -> Result<bool> {
        VIDEO_SIZE.store(
            (u64::from(src_w) << 32) | u64::from(src_h),
            Ordering::Relaxed,
        );
        self.last = Some(LastFrame {
            texture: texture.clone(),
            slice,
            format,
            w: src_w,
            h: src_h,
        });
        self.handle_resize()?;
        let (cw, ch) = self.client_size();
        if cw == 0 || ch == 0 {
            return Ok(false);
        }
        unsafe {
            WaitForSingleObjectEx(self.waitable, 100, true);
        }
        let back: ID3D11Texture2D = unsafe { self.swap.GetBuffer(0) }.ctx("GetBuffer")?;
        if self.conv.as_ref().map(|(f, _)| *f) != Some(format) {
            let c = VideoConverter::new(&self.gpu, (src_w, src_h), format, (cw, ch), FORMAT_BGRA)?;
            self.conv = Some((format, c));
        }
        let Some((_, conv)) = self.conv.as_mut() else {
            return Err(MediaError::msg("render", "no converter"));
        };
        let inset = RIGHT_INSET
            .load(Ordering::Relaxed)
            .min(cw.saturating_sub(1));
        let (s, d) = current_layout((cw - inset, ch));
        let rect = |r: view::R| RECT {
            left: r.l,
            top: r.t,
            right: r.r,
            bottom: r.b,
        };
        conv.blt(texture, slice, rect(s), &back, rect(d))?;
        if let Some(path) = self.screenshot.take() {
            let st = convert::texture(&self.gpu, cw, ch, FORMAT_BGRA, true)?;
            let mut buf = Vec::new();
            convert::read_back(&self.gpu, &st, &back, cw, ch, FORMAT_BGRA, &mut buf)?;
            for p in buf.as_chunks_mut::<4>().0 {
                p[3] = 0xff;
            }
            let writer = SHOT_WRITER.get().copied().unwrap_or(write_bmp);
            match writer(&path, cw, ch, &buf) {
                Ok(()) => tracing::info!(path = %path.display(), "screenshot saved"),
                Err(e) => tracing::warn!(error = %e, "screenshot failed"),
            }
        }
        let hr = unsafe { self.swap.Present(0, DXGI_PRESENT(0)) };
        hr.ok().ctx("Present")?;
        self.presented += 1;
        Ok(true)
    }

    /// Uploads a CPU image (NV12 contiguous or BGRA, stride = width*bpp) and presents it.
    pub fn present_memory(
        &mut self,
        data: &[u8],
        format: DXGI_FORMAT,
        w: u32,
        h: u32,
    ) -> Result<bool> {
        let need_new =
            !matches!(&self.upload, Some((f, uw, uh, _)) if *f == format && *uw == w && *uh == h);
        if need_new {
            let t = convert::texture(&self.gpu, w, h, format, false)?;
            self.upload = Some((format, w, h, t));
        }
        let Some((_, _, _, tex)) = self.upload.clone() else {
            return Err(MediaError::msg("render", "no upload texture"));
        };
        let pitch = if convert::is_ycbcr(format) { w } else { w * 4 };
        unsafe {
            self.gpu
                .context
                .UpdateSubresource(&tex, 0, None, data.as_ptr().cast(), pitch, 0);
        }
        self.present_texture(&tex, 0, format, w, h)
    }
}

impl Drop for Renderer {
    fn drop(&mut self) {
        self.conv = None;
        self.last = None;
        unsafe {
            if let Some(h) = self.hook.take() {
                let _ = UnhookWindowsHookEx(h);
            }
            if !self.waitable.is_invalid() {
                let _ = CloseHandle(self.waitable);
            }
            let _ = DestroyWindow(self.hwnd);
        }
        VIEWER_HWND.store(0, Ordering::Relaxed);
        if let Ok(mut s) = SAVED_PLACEMENT.lock() {
            *s = None;
        }
    }
}

#[cfg(test)]
mod shot_tests {
    use super::*;

    #[test]
    fn screenshot_hotkey_parse_and_match() {
        assert_eq!(parse_hotkey("F12"), Some((0x7B, 0)));
        assert_eq!(
            parse_hotkey("ctrl+shift+s"),
            Some((0x53, MOD_CTRL | MOD_SHIFT))
        );
        assert_eq!(parse_hotkey("Alt + P"), Some((0x50, MOD_ALT)));
        assert_eq!(parse_hotkey("Ctrl+"), None);
        assert_eq!(parse_hotkey("Hyper+X"), None);
        let k = 0x53 | u32::from(MOD_CTRL | MOD_SHIFT) << 16;
        assert!(hotkey_matches(k, 0x53, MOD_CTRL | MOD_SHIFT));
        assert!(!hotkey_matches(k, 0x53, MOD_CTRL), "exact modifiers");
        assert!(!hotkey_matches(0, 0x53, 0));
    }

    #[test]
    fn screenshot_keys_stay_local() {
        HOOK_MODS.store(0, Ordering::Relaxed);
        assert_eq!(shot_key(VK_SNAPSHOT_, false, 0), ShotKey::Local);
        assert_eq!(
            shot_key(VK_S, false, shot_mods(VK_S, false)),
            ShotKey::Remote
        );
        assert_eq!(shot_key(VK_S, true, 0), ShotKey::Remote);
        shot_mods(VK_LWIN_, false);
        let m = shot_mods(VK_LSHIFT_, false);
        assert_eq!(shot_key(VK_S, false, m), ShotKey::Snip);
        assert_eq!(shot_key(VK_S, true, m), ShotKey::Swallow);
        shot_mods(VK_LWIN_, true);
        let m = shot_mods(VK_LSHIFT_, true);
        assert_eq!(m, 0);
        assert_eq!(shot_key(VK_S, false, m), ShotKey::Remote);
    }
}
