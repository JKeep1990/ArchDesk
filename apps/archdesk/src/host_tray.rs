//! Host-side session indicator: a notification-area icon that exists only
//! while someone controls this PC ("Being controlled by <ID>"), with a menu
//! to block/allow remote input and to stop the session, and a notification
//! when the session ends. Its thread sleeps in `GetMessage`; no session = no
//! thread, so an idle host costs nothing.

use std::cell::RefCell;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};

use archdesk_session::xfer::HostPolicy;
use archdesk_session::{AudioPolicy, AudioStatus, Command, Handle};

use crate::chat_win::ChatWin;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::strings::{S, tr, trf};
use crate::ui::wide;

pub(crate) const WM_TRAY: u32 = WM_APP + 5;
const WM_END: u32 = WM_APP + 6;
const WM_CHAT: u32 = WM_APP + 7;
const WM_AUDIO: u32 = WM_APP + 8;
const MENU_ALLOW: usize = 1;
const MENU_STOP: usize = 2;
const MENU_CLIP: usize = 3;
const MENU_FILES: usize = 4;
const MENU_CHAT: usize = 5;
const MENU_SOUND: usize = 6;
const MENU_MIC: usize = 7;

struct State {
    peer: String,
    handle: Handle,
    allow_input: bool,
    ended: Arc<Mutex<Option<String>>>,
    policy: Arc<HostPolicy>,
    chat: Option<ChatWin>,
    chat_q: Arc<Mutex<Vec<String>>>,
    audio_policy: Arc<AudioPolicy>,
    audio: Arc<Mutex<AudioStatus>>,
    shown_audio: AudioStatus,
}

fn show_chat(st: &mut State, incoming: &[String]) {
    if st.chat.is_none() {
        st.chat = ChatWin::new(null_mut(), &trf(S::ChatTitle, &[&st.peer]));
    }
    if let Some(c) = st.chat.as_mut() {
        if !incoming.is_empty() {
            c.reveal();
        }
        for m in incoming {
            c.append(&st.peer, m);
        }
        if incoming.is_empty() {
            c.show(true);
        }
    }
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

pub(crate) fn copy_into(dst: &mut [u16], s: &str) {
    let w: Vec<u16> = s.encode_utf16().take(dst.len() - 1).collect();
    dst[..w.len()].copy_from_slice(&w);
    dst[w.len()] = 0;
}

pub(crate) fn notify(hwnd: HWND, msg: u32, tip: Option<&str>, balloon: Option<(&str, &str)>) {
    // SAFETY: a zero-initialised NOTIFYICONDATAW is valid; fields are set below.
    let mut d: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
    d.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    d.hWnd = hwnd;
    d.uID = 1;
    d.uFlags = NIF_MESSAGE | NIF_ICON;
    d.uCallbackMessage = WM_TRAY;
    // SAFETY: the exe's icon resource (id 1), or the stock application icon.
    d.hIcon = unsafe {
        let i = LoadIconW(GetModuleHandleW(null()), 1 as _);
        if i.is_null() {
            LoadIconW(null_mut(), IDI_APPLICATION)
        } else {
            i
        }
    };
    if let Some(t) = tip {
        d.uFlags |= NIF_TIP;
        copy_into(&mut d.szTip, t);
    }
    if let Some((title, text)) = balloon {
        d.uFlags |= NIF_INFO;
        copy_into(&mut d.szInfoTitle, title);
        copy_into(&mut d.szInfo, text);
        d.dwInfoFlags = NIIF_INFO;
    }
    // SAFETY: valid structure.
    unsafe { Shell_NotifyIconW(msg, &d) };
}

fn show_menu(hwnd: HWND) {
    let (header, allow, clip, files, sound, mic, mic_locked) = STATE.with(|s| {
        let s = s.borrow();
        s.as_ref().map_or(
            (String::new(), true, false, false, false, false, true),
            |s| {
                (
                    tip(&s.peer, &s.shown_audio),
                    s.allow_input,
                    s.policy.clipboard_rich.load(Ordering::Relaxed),
                    s.policy.files.load(Ordering::Relaxed) == 2,
                    s.audio_policy.speaker.load(Ordering::Relaxed),
                    s.audio_policy.mic_on(),
                    s.audio_policy.mic_locked(),
                )
            },
        )
    });
    // Our themed list (same component as every dropdown), light/dark live.
    {
        use crate::ui::host::MenuItem;
        let items = [
            MenuItem::new(9999, header.clone()).enable(false),
            MenuItem::new(MENU_ALLOW as u32, tr(S::TrayAllowInput)).check(allow),
            MenuItem::new(MENU_CLIP as u32, tr(S::TrayAllowClipboardRich)).check(clip),
            MenuItem::new(MENU_FILES as u32, tr(S::TrayAllowFiles)).check(files),
            MenuItem::new(MENU_SOUND as u32, tr(S::TraySendSound)).check(sound),
            MenuItem::new(
                MENU_MIC as u32,
                tr(if mic_locked {
                    S::TrayMicLocked
                } else {
                    S::TrayAllowMic
                }),
            )
            .check(mic)
            .enable(!mic_locked),
            MenuItem::new(MENU_CHAT as u32, tr(S::TrayChat)),
            MenuItem::new(MENU_STOP as u32, tr(S::TrayStop)),
        ];
        let id = crate::ui::host::tray_menu(hwnd, &items).map_or(0, |c| c as usize);
        STATE.with(|s| {
            if let Some(s) = s.borrow_mut().as_mut() {
                match id {
                    MENU_ALLOW => {
                        s.allow_input = !s.allow_input;
                        s.handle.send(Command::AllowInput(s.allow_input));
                    }
                    MENU_STOP => s.handle.send(Command::Close),
                    MENU_CLIP => {
                        let on = !s.policy.clipboard_rich.load(Ordering::Relaxed);
                        s.policy.clipboard_rich.store(on, Ordering::Relaxed);
                    }
                    MENU_FILES => {
                        let on = s.policy.files.load(Ordering::Relaxed) != 2;
                        s.policy
                            .files
                            .store(if on { 2 } else { 0 }, Ordering::Relaxed);
                    }
                    MENU_CHAT => show_chat(s, &[]),
                    // The session applies the policy within one timer tick.
                    MENU_SOUND => {
                        let on = !s.audio_policy.speaker.load(Ordering::Relaxed);
                        s.audio_policy.speaker.store(on, Ordering::Relaxed);
                    }
                    MENU_MIC => {
                        let on = !s.audio_policy.mic_on();
                        s.audio_policy.set_mic(on);
                    }
                    _ => {}
                }
            }
        });
    }
}

extern "system" fn tray_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TRAY => {
            let ev = (lp & 0xffff) as u32;
            if ev == WM_LBUTTONUP || ev == WM_RBUTTONUP || ev == WM_CONTEXTMENU {
                show_menu(hwnd);
            }
            0
        }
        WM_CHAT if wp == 1 => {
            // The controller is typing: only an open chat shows it.
            STATE.with(|s| {
                if let Some(c) = s.borrow().as_ref().and_then(|s| s.chat.as_ref()) {
                    c.peer_typing();
                }
            });
            0
        }
        WM_CHAT => {
            STATE.with(|s| {
                if let Some(s) = s.borrow_mut().as_mut() {
                    let msgs: Vec<String> = s
                        .chat_q
                        .lock()
                        .map(|mut q| std::mem::take(&mut *q))
                        .unwrap_or_default();
                    show_chat(s, &msgs);
                }
            });
            0
        }
        WM_AUDIO => {
            let update = STATE.with(|s| {
                let mut s = s.borrow_mut();
                let s = s.as_mut()?;
                let now = s.audio.lock().map(|a| a.clone()).unwrap_or_default();
                let mic_started = now.mic_on && !s.shown_audio.mic_on;
                s.shown_audio = now.clone();
                Some((tip(&s.peer, &now), mic_started))
            });
            if let Some((t, mic_started)) = update {
                let balloon = mic_started.then(|| ("ArchDesk", tr(S::TrayMicActive)));
                notify(hwnd, NIM_MODIFY, Some(&t), balloon);
            }
            0
        }
        WM_END => {
            let (peer, why) = STATE.with(|s| {
                let s = s.borrow();
                s.as_ref().map_or((String::new(), String::new()), |s| {
                    (
                        s.peer.clone(),
                        s.ended
                            .lock()
                            .ok()
                            .and_then(|e| e.clone())
                            .unwrap_or_default(),
                    )
                })
            });
            notify(
                hwnd,
                NIM_MODIFY,
                Some("ArchDesk"),
                Some(("ArchDesk", &trf(S::TrayEnded, &[&peer, &why]))),
            );
            // SAFETY: our window; the timer only exists for these few seconds.
            unsafe { SetTimer(hwnd, 1, 6000, None) };
            0
        }
        WM_TIMER => {
            notify(hwnd, NIM_DELETE, None, None);
            // SAFETY: our window.
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            // SAFETY: trivial.
            unsafe { PostQuitMessage(0) };
            0
        }
        // Explorer restarted: the icon is gone, add it again.
        m if m == crate::main_tray::taskbar_created() => {
            let tip = STATE.with(|s| s.borrow().as_ref().map(|s| trf(S::TrayTip, &[&s.peer])));
            if let Some(t) = tip {
                notify(hwnd, NIM_ADD, Some(&t), None);
            }
            0
        }
        // SAFETY: default processing.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// Tooltip: who controls this PC + what audio flows (visible indicator).
fn tip(peer: &str, a: &AudioStatus) -> String {
    let mut t = trf(S::TrayTip, &[peer]);
    if a.speaker_on {
        t.push_str(" · ");
        t.push_str(tr(S::TraySoundActive));
    }
    if a.mic_on {
        t.push_str(" · ");
        t.push_str(tr(S::TrayMicActive));
    }
    t
}

/// The indicator of one host session.
pub struct Tray {
    hwnd: Arc<AtomicIsize>,
    ended: Arc<Mutex<Option<String>>>,
    chat_q: Arc<Mutex<Vec<String>>>,
    audio: Arc<Mutex<AudioStatus>>,
}

impl Tray {
    /// Audio state changed: tooltip (and a notification when the microphone starts).
    pub fn audio(&self, a: &AudioStatus) {
        if let Ok(mut s) = self.audio.lock() {
            *s = a.clone();
        }
        let h = self.hwnd.load(Ordering::Acquire);
        if h != 0 {
            // SAFETY: posting to our window.
            unsafe { PostMessageW(h as HWND, WM_AUDIO, 0, 0) };
        }
    }

    /// An incoming chat message: shown in the host chat popup.
    pub fn chat(&self, text: &str) {
        if let Ok(mut q) = self.chat_q.lock() {
            q.push(text.to_owned());
        }
        let h = self.hwnd.load(Ordering::Acquire);
        if h != 0 {
            // SAFETY: posting to our window.
            unsafe { PostMessageW(h as HWND, WM_CHAT, 0, 0) };
        }
    }

    /// The controller is typing in the chat.
    pub fn typing(&self) {
        let h = self.hwnd.load(Ordering::Acquire);
        if h != 0 {
            // SAFETY: posting to our window.
            unsafe { PostMessageW(h as HWND, WM_CHAT, 1, 0) };
        }
    }

    /// Shows "ended: <why>" and removes the icon a few seconds later.
    pub fn end(&self, why: &str) {
        if let Ok(mut e) = self.ended.lock() {
            *e = Some(why.to_owned());
        }
        let h = self.hwnd.load(Ordering::Acquire);
        if h != 0 {
            // SAFETY: posting to our window (or to a destroyed handle, which fails harmlessly).
            unsafe { PostMessageW(h as HWND, WM_END, 0, 0) };
        }
    }
}

/// Starts the indicator for a session with `peer` (display form of the ID).
pub fn start(
    peer: String,
    handle: Handle,
    policy: Arc<HostPolicy>,
    audio_policy: Arc<AudioPolicy>,
    allow_input: bool,
) -> Tray {
    let audio: Arc<Mutex<AudioStatus>> = Arc::default();
    let a2 = Arc::clone(&audio);
    let hwnd = Arc::new(AtomicIsize::new(0));
    let ended: Arc<Mutex<Option<String>>> = Arc::default();
    let chat_q: Arc<Mutex<Vec<String>>> = Arc::default();
    let (h2, e2, q2) = (Arc::clone(&hwnd), Arc::clone(&ended), Arc::clone(&chat_q));
    let _ = std::thread::Builder::new()
        .name("host-tray".into())
        .spawn(move || {
            crate::ui::register_class("ArchDeskTray", Some(tray_proc));
            let class = wide("ArchDeskTray");
            // SAFETY: a hidden popup window that only receives tray callbacks.
            let w = unsafe {
                CreateWindowExW(
                    WS_EX_TOOLWINDOW,
                    class.as_ptr(),
                    null(),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    null(),
                )
            };
            if w.is_null() {
                return;
            }
            STATE.with(|s| {
                *s.borrow_mut() = Some(State {
                    peer: peer.clone(),
                    handle,
                    allow_input,
                    ended: e2,
                    policy,
                    chat: None,
                    chat_q: q2,
                    audio_policy,
                    audio: a2,
                    shown_audio: AudioStatus::default(),
                })
            });
            notify(
                w,
                NIM_ADD,
                Some(&trf(S::TrayTip, &[&peer])),
                Some(("ArchDesk", &trf(S::TrayStarted, &[&peer]))),
            );
            h2.store(w as isize, Ordering::Release);
            tracing::info!(peer, "host indicator shown");
            // SAFETY: standard message loop on this thread's window.
            unsafe {
                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                    for text in ChatWin::take_sent() {
                        STATE.with(|s| {
                            if let Some(s) = s.borrow_mut().as_mut() {
                                if let Some(c) = s.chat.as_mut() {
                                    c.append(tr(S::You), &text);
                                }
                                s.handle.send(Command::Chat(text));
                            }
                        });
                    }
                    if ChatWin::take_typing() {
                        STATE.with(|s| {
                            if let Some(s) = s.borrow().as_ref() {
                                s.handle.send(Command::ChatTyping);
                            }
                        });
                    }
                }
                STATE.with(|s| s.borrow_mut().take());
            }
            h2.store(0, Ordering::Release);
        });
    Tray {
        hwnd,
        ended,
        chat_q,
        audio,
    }
}
