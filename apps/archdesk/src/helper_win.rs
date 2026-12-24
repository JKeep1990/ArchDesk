//! `ArchDesk.exe --helper --ipc <in>,<out>`: started by the service as SYSTEM
//! in the console session. Captures/encodes the input desktop (Default and
//! the Winlogon / UAC secure desktop), injects input, shows the "being
//! controlled" indicator (and the optional privacy curtain). No network: it
//! talks only to the service over the inherited pipes and exits when they close.

use std::ffi::c_void;
use std::fs::File;
use std::os::windows::io::FromRawHandle;
use std::process::ExitCode;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use archdesk_media_win::win::capture;
use archdesk_media_win::win::live::HostVideo;
use archdesk_proto::peer;
use archdesk_session::{HostInput, HostMedia};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::{NIM_ADD, NIM_DELETE};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::helper_ipc::{FromHelper, OpenParams, ToHelper, read_msg, send_from_helper};
use crate::session_win::{Rect, WinHostMedia, WinInput};
use crate::strings::{S, tr, trf};
use crate::ui::wide;
use archdesk_session::xfer::ClipData;

const WM_INDICATOR: u32 = WM_APP + 21;
const WM_AUDIO_IND: u32 = WM_APP + 22;
const WM_CHAT_IN: u32 = WM_APP + 23;
const WM_CHAT_TYPING: u32 = WM_APP + 24;
const MENU_STOP: usize = 1;

type Out = Arc<Mutex<File>>;

fn send(out: &Out, m: &FromHelper) -> bool {
    let mut f = out.lock().unwrap_or_else(|e| e.into_inner());
    send_from_helper(&mut *f, m).is_ok()
}

static UI_HWND: AtomicIsize = AtomicIsize::new(0);
static OUT: std::sync::OnceLock<Out> = std::sync::OnceLock::new();
static INDICATOR: Mutex<Option<(String, bool, bool)>> = Mutex::new(None);
/// Chat lines from the controller waiting for the UI thread.
static CHAT_IN: Mutex<Vec<String>> = Mutex::new(Vec::new());
thread_local! {
    static CHAT: std::cell::RefCell<Option<crate::chat_win::ChatWin>> = const { std::cell::RefCell::new(None) };
}
/// Clipboard sync in the user's session (unattended `allow_clipboard`).
static CLIP: Mutex<Option<crate::clipboard_win::ClipSync>> = Mutex::new(None);
/// Pastes waiting for the service's answer.
static CLIP_WAIT: Mutex<
    Option<std::collections::HashMap<u64, std::sync::mpsc::Sender<Option<ClipData>>>>,
> = Mutex::new(None);
static CLIP_REQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// The helper's clipboard link: changes and paste requests go to the
/// service over the pipe. Nothing is offered while the secure desktop
/// (logon / UAC) is the input desktop.
struct HelperClip(Out);

impl crate::clipboard_win::ClipLink for HelperClip {
    fn local(&self, snap: archdesk_session::xfer::ClipSnapshot) {
        if !capture::input_desktop_name().is_some_and(|d| d.eq_ignore_ascii_case("default")) {
            let _ = send(
                &self.0,
                &FromHelper::Log("clipboard paused: secure desktop (logon / UAC)".into()),
            );
            return;
        }
        let _ = send(&self.0, &FromHelper::ClipLocal(snap));
    }
    fn paste(
        &self,
        seq: u64,
        kind: archdesk_proto::peer::ClipKind,
        _temp_dir: std::path::PathBuf,
    ) -> Option<ClipData> {
        let req = CLIP_REQ.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = std::sync::mpsc::channel();
        CLIP_WAIT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert_with(Default::default)
            .insert(req, tx);
        // The service picks the folder for files (the user's temp folder).
        if !send(
            &self.0,
            &FromHelper::ClipPaste {
                req,
                seq,
                kind: kind as i32,
            },
        ) {
            return None;
        }
        let r = rx
            .recv_timeout(crate::clipboard_win::paste_wait(kind))
            .ok()
            .flatten();
        if let Some(m) = CLIP_WAIT.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            m.remove(&req);
        }
        r
    }
}

fn clip_message(m: ToHelper, out: &Out) {
    match m {
        ToHelper::ClipStart { max_bytes } => {
            let s = archdesk_session::xfer::ClipSettings {
                send: true,
                receive: true,
                max_bytes,
            };
            *CLIP.lock().unwrap_or_else(|e| e.into_inner()) = Some(crate::clipboard_win::start(
                Box::new(HelperClip(Arc::clone(out))),
                s,
            ));
        }
        ToHelper::ClipStop => *CLIP.lock().unwrap_or_else(|e| e.into_inner()) = None,
        ToHelper::ClipOffer { seq, kinds } => {
            if let Some(c) = CLIP.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
                c.on_offer(seq, kinds);
            }
        }
        ToHelper::ClipData { req, data } => {
            if let Some(tx) = CLIP_WAIT
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut()
                .and_then(|m| m.remove(&req))
            {
                let _ = tx.send(data);
            }
        }
        _ => {}
    }
}

/// Speaker capture for the service (M8): stop flag of the running capture.
static AUDIO: Mutex<Option<Arc<std::sync::atomic::AtomicBool>>> = Mutex::new(None);
/// Sound is being sent (indicator tooltip).
static AUDIO_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Starts/stops loopback capture of this console session's speakers.
fn audio(on: bool, out: &Out) {
    let mut g = AUDIO.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(stop) = g.take() {
        stop.store(true, Ordering::Relaxed);
    }
    if on {
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        *g = Some(Arc::clone(&stop));
        let out = Arc::clone(out);
        let _ = std::thread::Builder::new()
            .name("helper-audio".into())
            .spawn(move || audio_loop(&out, &stop));
    }
}

fn set_audio_on(on: bool) {
    if AUDIO_ON.swap(on, Ordering::Relaxed) != on {
        post(WM_AUDIO_IND);
    }
}

/// Loopback -> 48 kHz stereo PCM -> service (the service encodes); retries
/// every 2 s without a device, reopens when the default device changes.
fn audio_loop(out: &Out, stop: &std::sync::atomic::AtomicBool) {
    use archdesk_audio::AudioBackend as _;
    let be = archdesk_media_win::win::audio::WasapiBackend;
    let (mut raw, mut pcm) = (Vec::new(), Vec::new());
    while !stop.load(Ordering::Relaxed) {
        let mut cap = match be.open_capture(archdesk_audio::Source::Loopback, "") {
            Ok(c) => c,
            Err(e) => {
                send(out, &FromHelper::AudioNote(e));
                for _ in 0..40 {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                continue;
            }
        };
        send(out, &FromHelper::AudioNote(String::new()));
        set_audio_on(true);
        let mut rs =
            archdesk_audio::resample::Resampler::new(cap.format(), archdesk_audio::RATE, 2);
        while !stop.load(Ordering::Relaxed) {
            raw.clear();
            if cap.read(Duration::from_millis(100), &mut raw).is_err() || cap.stale() {
                break;
            }
            if raw.is_empty() {
                continue;
            }
            pcm.clear();
            rs.process(&raw, &mut pcm);
            let s: Vec<i16> = pcm
                .iter()
                .map(|v| (v.clamp(-1.0, 1.0) * 32_767.0) as i16)
                .collect();
            if !send(out, &FromHelper::Audio(s)) {
                set_audio_on(false);
                return;
            }
        }
    }
    set_audio_on(false);
}

/// Windows app theme of the logged-on user (the helper runs as SYSTEM, whose
/// own HKCU says nothing about the user's choice).
fn user_apps_dark() -> Option<bool> {
    use windows_sys::Win32::System::Registry::{HKEY, KEY_READ, RegCloseKey, RegOpenCurrentUser};
    let _as_user = crate::service_win::enter_console_user().ok()?;
    let mut k: HKEY = std::ptr::null_mut();
    // SAFETY: impersonating the console user; the key is closed below.
    if unsafe { RegOpenCurrentUser(KEY_READ, &mut k) } != 0 {
        return None;
    }
    let d = crate::ui::theme_mgr::read_apps_dark(k);
    // SAFETY: our key.
    unsafe { RegCloseKey(k) };
    d
}

/// Same theme as the app: [ui] theme/accent of the service config, uto
/// = the logged-on user's Windows theme.
fn init_theme(data: &archdesk_config::paths::DataDir) {
    if let Ok(cfg) = archdesk_config::config::ClientConfig::load_or_create(&data.config_file) {
        crate::ui::init_prefs(&cfg);
    }
    crate::ui::theme_mgr::set_system_source(user_apps_dark);
    crate::ui::chat::set_popup_state_file(data.dir.join("chat-window.txt"));
}

pub fn run(ipc: &str, data: &archdesk_config::paths::DataDir) -> Result<ExitCode, String> {
    init_theme(data);
    let (a, b) = ipc
        .split_once(',')
        .and_then(|(a, b)| Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?)))
        .ok_or("--ipc: expected <in>,<out> handle values")?;
    if a == 0 || b == 0 {
        return Err("--ipc: bad handles".into());
    }
    // SAFETY: inheritable pipe handles passed by the service on our command line.
    let (mut rd, wr) = unsafe {
        (
            File::from_raw_handle(a as *mut c_void),
            File::from_raw_handle(b as *mut c_void),
        )
    };
    capture::set_follow_input_desktop(true);
    let out: Out = Arc::new(Mutex::new(wr));
    let _ = OUT.set(Arc::clone(&out));
    tracing::info!(desktop = ?capture::input_desktop_name(), "helper started");
    let rect: Arc<Mutex<Option<Rect>>> = Arc::default();
    let (mtx, mrx) = mpsc::channel::<ToHelper>();
    {
        let (out, rect) = (Arc::clone(&out), Arc::clone(&rect));
        std::thread::Builder::new()
            .name("helper-media".into())
            .spawn(move || media_loop(mrx, out, rect))
            .map_err(|e| e.to_string())?;
    }
    {
        let rect = Arc::clone(&rect);
        let aout = Arc::clone(&out);
        std::thread::Builder::new()
            .name("helper-input".into())
            .spawn(move || {
                let mut input = WinInput::new(rect);
                let mut win_down = false;
                let mut last_attach = Instant::now() - Duration::from_secs(1);
                while let Ok(Some((t, b))) = read_msg(&mut rd) {
                    let Ok(m) = ToHelper::decode(t, &b) else {
                        break;
                    };
                    let inject = matches!(
                        m,
                        ToHelper::Mouse(_)
                            | ToHelper::KeyEvent(_)
                            | ToHelper::Special(_)
                            | ToHelper::Text(_)
                            | ToHelper::ReleaseAll
                    );
                    if inject && last_attach.elapsed() >= Duration::from_millis(100) {
                        // Follow the input desktop (secure desktop for UAC / lock screen).
                        capture::attach_input_desktop();
                        last_attach = Instant::now();
                    }
                    match m {
                        ToHelper::Mouse(e) => input.mouse(&e),
                        ToHelper::KeyEvent(k) => {
                            let sc = k.scancode & 0xff;
                            let up = k.flags & 1 != 0;
                            if sc == 0x5B || sc == 0x5C {
                                win_down = !up;
                            }
                            if sc == 0x26 && !up && win_down {
                                // Win+L cannot be injected; lock directly.
                                input.release_all();
                                win_down = false;
                                // SAFETY: trivial call (interactive desktop process).
                                unsafe { windows_sys::Win32::System::Shutdown::LockWorkStation() };
                                continue;
                            }
                            input.key(&k);
                        }
                        ToHelper::Special(s) => input.special(s),
                        ToHelper::Text(t) => input.text(&t),
                        ToHelper::ReleaseAll => input.release_all(),
                        ToHelper::Indicator {
                            peer,
                            notify,
                            curtain,
                        } => {
                            *INDICATOR.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some((peer, notify, curtain));
                            post(WM_INDICATOR);
                        }
                        ToHelper::End => break,
                        ToHelper::Audio(on) => audio(on, &aout),
                        ToHelper::Chat(text) => {
                            CHAT_IN.lock().unwrap_or_else(|e| e.into_inner()).push(text);
                            post(WM_CHAT_IN);
                        }
                        ToHelper::ChatTyping => post(WM_CHAT_TYPING),
                        m @ (ToHelper::ClipStart { .. }
                        | ToHelper::ClipStop
                        | ToHelper::ClipOffer { .. }
                        | ToHelper::ClipData { .. }) => clip_message(m, &aout),
                        other => {
                            if mtx.send(other).is_err() {
                                break;
                            }
                        }
                    }
                }
                input.release_all();
                audio(false, &aout);
                *CLIP.lock().unwrap_or_else(|e| e.into_inner()) = None;
                post(WM_CLOSE);
                std::thread::sleep(Duration::from_secs(2));
                std::process::exit(0);
            })
            .map_err(|e| e.to_string())?;
    }
    ui_loop();
    Ok(ExitCode::SUCCESS)
}

fn post(msg: u32) {
    let h = UI_HWND.load(Ordering::Relaxed);
    if h != 0 {
        // SAFETY: posting to our own window.
        unsafe { PostMessageW(h as HWND, msg, 0, 0) };
    }
}

/// Starts capture and encoder; the reason goes to the controller otherwise.
fn open_media(p: &OpenParams, rect: &Arc<Mutex<Option<Rect>>>, out: &Out) -> Option<WinHostMedia> {
    use archdesk_media_win::win::bench::Codec;
    use archdesk_media_win::win::encoder::EncoderPref;
    let codec = if p.codec == 1 {
        Codec::Tile
    } else {
        Codec::H264
    };
    let enc = match p.encoder {
        1 => EncoderPref::Hardware,
        2 => EncoderPref::Software,
        _ => EncoderPref::Auto,
    };
    let mh = (p.max_height > 0).then_some(p.max_height);
    match HostVideo::open(0, codec, enc, p.fps.max(1), p.kbps.max(100), mh) {
        Ok(v) => {
            tracing::info!(
                encoder = v.encoder_name(),
                backend = v.backend(),
                "helper capture started"
            );
            if let Ok(mut r) = rect.lock() {
                *r = Some(v.desktop_rect());
            }
            let mut m = WinHostMedia(v, Arc::clone(rect));
            m.request_key();
            Some(m)
        }
        Err(e) => {
            tracing::warn!(error = %e, "helper capture failed");
            let _ = send(
                out,
                &FromHelper::Capture(peer::CaptureState {
                    state: peer::capture_state::State::Unavailable as i32,
                    message: format!("capture failed in the helper: {e}"),
                    backend: String::new(),
                }),
            );
            None
        }
    }
}

/// A failed capture is opened again this often.
const REOPEN_EVERY: Duration = Duration::from_secs(2);
/// Without a [`ToHelper::Want`]: cursor and capture state are polled this often.
const IDLE_POLL: Duration = Duration::from_millis(20);

fn media_loop(rx: Receiver<ToHelper>, out: Out, rect: Arc<Mutex<Option<Rect>>>) {
    use std::sync::mpsc::RecvTimeoutError;
    // Attach before any COM/D3D object exists on this thread.
    capture::attach_input_desktop();
    let mut media: Option<WinHostMedia> = None;
    let mut params: Option<OpenParams> = None;
    let mut want = false;
    let mut cursor = WinInput::new(Arc::clone(&rect));
    let mut last_cursor = Instant::now();
    let send_config = |m: &WinHostMedia, out: &Out| {
        send(out, &FromHelper::Config(m.config())) && send(out, &FromHelper::Screens(m.screens()))
    };
    loop {
        // With a picture to make: only what is queued already; else wait.
        let wait = match (&media, &params) {
            (Some(_), _) if want => Duration::ZERO,
            (Some(_), _) => IDLE_POLL,
            (None, Some(_)) => REOPEN_EVERY,
            (None, None) => Duration::from_secs(3600),
        };
        let first = match rx.recv_timeout(wait) {
            Ok(c) => Some(c),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let mut open = first.is_none() && media.is_none();
        let cmds: Vec<ToHelper> = first.into_iter().chain(rx.try_iter()).collect();
        for c in cmds {
            match (c, media.as_mut()) {
                (ToHelper::Want, _) => want = true,
                (ToHelper::Open(p), _) => {
                    params = Some(p);
                    media = None;
                    open = true;
                }
                (ToHelper::Bitrate(k), Some(m)) => m.set_bitrate(k),
                (ToHelper::Fps(f), Some(m)) => m.set_fps(f),
                (ToHelper::Key, Some(m)) => m.request_key(),
                (ToHelper::Monitor(i), Some(m)) => match m.select_monitor(i) {
                    Ok(()) => {
                        if !send_config(m, &out) {
                            return;
                        }
                    }
                    Err(e) => tracing::warn!(error = %e, "monitor switch failed"),
                },
                (ToHelper::Scale(p), Some(m)) => {
                    if m.set_scale(p) && !send_config(m, &out) {
                        return;
                    }
                }
                _ => {}
            }
        }
        if open && let Some(p) = &params {
            media = open_media(p, &rect, &out);
            if let Some(m) = &media
                && !send_config(m, &out)
            {
                return;
            }
        }
        let Some(m) = media.as_mut() else { continue };
        if want {
            match m.next(Duration::from_millis(30)) {
                Ok(v) => {
                    want = v.is_empty();
                    for f in v {
                        if !send(
                            &out,
                            &FromHelper::Video {
                                key: f.key,
                                data: f.data,
                            },
                        ) {
                            return;
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(error = %e, "helper capture error");
                    media = None; // opened again in a moment
                    continue;
                }
            }
        }
        // The display changed: the new size goes out before the next frame.
        if m.take_reconfigured() && !send_config(m, &out) {
            return;
        }
        if let Some(s) = m.capture_state()
            && !send(&out, &FromHelper::Capture(s))
        {
            return;
        }
        if last_cursor.elapsed() >= Duration::from_millis(50) {
            last_cursor = Instant::now();
            if let Some(c) = cursor.cursor()
                && !send(&out, &FromHelper::Cursor(c))
            {
                return;
            }
        }
    }
}

// --------------------------------------------------------------- indicator UI

struct Ui {
    hwnd: HWND,
    tray: bool,
    curtain: HWND,
}

static UI: Mutex<Option<usize>> = Mutex::new(None);

/// Text painted on the privacy curtain: the local user always sees who
/// controls the PC (the curtain covers the taskbar and its tray indicator).
static CURTAIN_TEXT: Mutex<Vec<u16>> = Mutex::new(Vec::new());

fn curtain_text(peer: &str) -> String {
    trf(S::CurtainText, &[peer])
}

/// One centred line per monitor (DC coordinates of each monitor rectangle).
unsafe extern "system" fn curtain_monitor(
    _mon: windows_sys::Win32::Graphics::Gdi::HMONITOR,
    hdc: windows_sys::Win32::Graphics::Gdi::HDC,
    rc: *mut windows_sys::Win32::Foundation::RECT,
    _data: LPARAM,
) -> windows_sys::core::BOOL {
    use windows_sys::Win32::Graphics::Gdi::{
        DT_CALCRECT, DT_CENTER, DT_NOPREFIX, DT_WORDBREAK, DrawTextW,
    };
    let mut text = CURTAIN_TEXT
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    if rc.is_null() || text.is_empty() {
        return 1;
    }
    // SAFETY: rc comes from EnumDisplayMonitors and is valid for this call.
    let mon = unsafe { *rc };
    let pad = crate::ui::theme::sp::S48;
    let flags = DT_CENTER | DT_WORDBREAK | DT_NOPREFIX;
    let mut r = mon;
    r.left += pad;
    r.right -= pad;
    // SAFETY: valid DC from BeginPaint; text is a local buffer with an explicit length.
    unsafe {
        // DT_VCENTER works for single lines only: measure, then centre by hand.
        let mut m = r;
        DrawTextW(
            hdc,
            text.as_mut_ptr(),
            text.len() as i32,
            &mut m,
            flags | DT_CALCRECT,
        );
        let h = m.bottom - m.top;
        r.top = mon.top + ((mon.bottom - mon.top) - h).max(0) / 2;
        r.bottom = r.top + h;
        DrawTextW(hdc, text.as_mut_ptr(), text.len() as i32, &mut r, flags);
    }
    1
}

unsafe extern "system" fn curtain_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    use windows_sys::Win32::Graphics::Gdi::{
        BeginPaint, CreateFontW, DEFAULT_CHARSET, DeleteObject, EndPaint, EnumDisplayMonitors,
        FillRect, PAINTSTRUCT, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
    };
    if msg != WM_PAINT {
        // SAFETY: default handling.
        return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    }
    let pal = crate::ui::theme::Palette::new(true, crate::ui::theme::Accent::default());
    let style = crate::ui::theme::ts::TITLE;
    // SAFETY: paint cycle of our own window on its thread; GDI objects are released below.
    unsafe {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let hdc = BeginPaint(hwnd, &mut ps);
        FillRect(hdc, &ps.rcPaint, GetStockObject(BLACK_BRUSH) as _);
        let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForWindow(hwnd).max(96);
        let px = (style.size * dpi as f32 / 96.0).round() as i32;
        let face = wide(crate::ui::theme::FONT_UI[crate::ui::theme::FONT_UI.len() - 1]);
        let font = CreateFontW(
            -px,
            0,
            0,
            0,
            i32::from(style.weight),
            0,
            0,
            0,
            u32::from(DEFAULT_CHARSET),
            0,
            0,
            0,
            0,
            face.as_ptr(),
        );
        let old = SelectObject(hdc, font);
        SetBkMode(hdc, TRANSPARENT as _);
        SetTextColor(hdc, pal.text3.colorref());
        EnumDisplayMonitors(hdc, null(), Some(curtain_monitor), 0);
        SelectObject(hdc, old);
        DeleteObject(font);
        EndPaint(hwnd, &ps);
    }
    0
}

fn curtain_on(owner: HWND, peer: &str) -> HWND {
    *CURTAIN_TEXT.lock().unwrap_or_else(|e| e.into_inner()) =
        curtain_text(peer).encode_utf16().collect();
    let class = wide("ArchDeskCurtain");
    // SAFETY: standard window creation on this (UI) thread.
    unsafe {
        let inst = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(curtain_proc),
            hInstance: inst,
            lpszClassName: class.as_ptr(),
            hbrBackground: GetStockObject(BLACK_BRUSH) as _,
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        let (x, y, w, h) = (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        );
        let hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED | WS_EX_TRANSPARENT,
            class.as_ptr(),
            null(),
            WS_POPUP,
            x,
            y,
            w,
            h,
            owner,
            null_mut(),
            inst,
            null(),
        );
        if hwnd.is_null() {
            return null_mut();
        }
        SetLayeredWindowAttributes(hwnd, 0, 255, LWA_ALPHA);
        // Excluded from capture (Windows 10 2004+): black locally, visible remotely.
        if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) == 0 {
            tracing::warn!("privacy curtain not supported on this Windows version");
            DestroyWindow(hwnd);
            return null_mut();
        }
        ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        hwnd
    }
}

fn with_ui(f: impl FnOnce(&mut Ui)) {
    let p = *UI.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(p) = p {
        // SAFETY: the Ui lives on the UI thread's stack for the whole loop; only that thread calls this.
        f(unsafe { &mut *(p as *mut Ui) });
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CHAT_TYPING => {
            CHAT.with(|c| {
                if let Some(w) = c.borrow().as_ref() {
                    w.peer_typing();
                }
            });
            0
        }
        WM_CHAT_IN => {
            let lines: Vec<String> =
                std::mem::take(&mut *CHAT_IN.lock().unwrap_or_else(|e| e.into_inner()));
            let peer = INDICATOR
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map(|i| i.0.clone())
                .unwrap_or_default();
            CHAT.with(|c| {
                let mut c = c.borrow_mut();
                if c.is_none() {
                    *c = crate::chat_win::ChatWin::new(null_mut(), &trf(S::ChatTitle, &[&peer]));
                }
                if let Some(w) = c.as_mut() {
                    w.reveal();
                    for l in &lines {
                        w.append(&peer, l);
                    }
                }
            });
            0
        }
        WM_INDICATOR => {
            let ind = INDICATOR.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some((peer, notify, curtain)) = ind {
                with_ui(|u| {
                    let tip = trf(S::TrayTip, &[&peer]);
                    let started = trf(S::TrayStarted, &[&peer]);
                    let balloon = notify.then_some(("ArchDesk", started.as_str()));
                    crate::host_tray::notify(hwnd, NIM_ADD, Some(&tip), balloon);
                    u.tray = true;
                    if curtain && u.curtain.is_null() {
                        u.curtain = curtain_on(hwnd, &peer);
                    }
                });
            }
            0
        }
        WM_AUDIO_IND => {
            let ind = INDICATOR.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if let Some((peer, _, _)) = ind {
                let mut tip = trf(S::TrayTip, &[&peer]);
                if AUDIO_ON.load(Ordering::Relaxed) {
                    tip.push_str(" · ");
                    tip.push_str(crate::strings::tr(S::TraySoundActive));
                }
                crate::host_tray::notify(
                    hwnd,
                    windows_sys::Win32::UI::Shell::NIM_MODIFY,
                    Some(&tip),
                    None,
                );
            }
            0
        }
        crate::host_tray::WM_TRAY => {
            let ev = (lp & 0xffff) as u32;
            if ev == WM_RBUTTONUP || ev == WM_LBUTTONUP || ev == WM_CONTEXTMENU {
                // Our themed list (same look as the app's dropdowns).
                {
                    let items = [crate::ui::host::MenuItem::new(
                        MENU_STOP as u32,
                        tr(S::TrayStop),
                    )];
                    let cmd = crate::ui::host::tray_menu(hwnd, &items).unwrap_or(0);
                    if cmd as usize == MENU_STOP
                        && let Some(o) = OUT.get()
                    {
                        let _ = send(o, &FromHelper::Disconnect);
                    }
                }
            }
            0
        }
        WM_CLOSE => {
            with_ui(|u| {
                if u.tray {
                    crate::host_tray::notify(hwnd, NIM_DELETE, None, None);
                }
                if !u.curtain.is_null() {
                    // SAFETY: our window.
                    unsafe { DestroyWindow(u.curtain) };
                }
            });
            // SAFETY: our window.
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            // SAFETY: trivial.
            unsafe { PostQuitMessage(0) };
            0
        }
        // SAFETY: default handling.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn ui_loop() {
    let class = wide("ArchDeskHelper");
    // SAFETY: window creation and message loop on this thread.
    unsafe {
        let inst = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: inst,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        let hwnd = CreateWindowExW(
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
            inst,
            null(),
        );
        // Explorer (medium integrity) must reach this SYSTEM window with tray callbacks (UIPI).
        ChangeWindowMessageFilterEx(hwnd, crate::host_tray::WM_TRAY, MSGFLT_ALLOW, null_mut());
        let mut ui = Ui {
            hwnd,
            tray: false,
            curtain: null_mut(),
        };
        *UI.lock().unwrap_or_else(|e| e.into_inner()) = Some(&raw mut ui as usize);
        UI_HWND.store(ui.hwnd as isize, Ordering::Relaxed);
        if INDICATOR.lock().is_ok_and(|i| i.is_some()) {
            PostMessageW(hwnd, WM_INDICATOR, 0, 0);
        }
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
            // Lines typed in the chat popup go to the controller.
            for text in crate::chat_win::ChatWin::take_sent() {
                if let Some(out) = OUT.get() {
                    send(out, &FromHelper::Chat(text));
                }
            }
            if crate::chat_win::ChatWin::take_typing()
                && let Some(out) = OUT.get()
            {
                send(out, &FromHelper::ChatTyping);
            }
        }
        CHAT.with(|c| c.borrow_mut().take());
        UI_HWND.store(0, Ordering::Relaxed);
        *UI.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[cfg(test)]
mod tests {
    /// The privacy curtain names the controlling device (no silent black screen).
    #[test]
    fn curtain_text_names_the_controller() {
        let t = super::curtain_text("123 456 782");
        assert!(t.contains("123 456 782"), "{t}");
        assert!(!t.contains("{0}"), "{t}");
    }
}
