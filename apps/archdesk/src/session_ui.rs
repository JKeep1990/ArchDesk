//! Controller session window chrome: connection-state overlay card
//! ([`crate::ui::overlay`]), the slim auto-hide toolbar pill
//! ([`crate::ui::toolbar`], an owned layered popup that follows the viewer
//! window) and the [`Viewer`] adapter around the D3D viewer from `media-win`.
//!
//! Everything runs on the viewer thread, which pumps messages every few ms
//! while a session window exists; no timers are used. Overlay frames are
//! rendered only while the card appears or the busy spinner turns.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use archdesk_media_win::view::ScaleMode;
use archdesk_media_win::win::live::LiveViewer;
use archdesk_media_win::win::render::{Renderer, ViewerInput};
use archdesk_proto::DeviceId;
use archdesk_proto::peer::{self, PeerMessage, peer_message::Body as Pb};
use archdesk_session::video::Frame;
use archdesk_session::{AudioCmd, AudioStatus, Command, Status, Viewer};
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::GetClientRect;

use crate::strings::{S, tr, trf};
use crate::ui::overlay::{self, OvKind, OverlayModel};
use crate::ui::theme::dur;
use crate::ui::toolbar::{
    BarAction, BarModel, KEY_ALTTAB, KEY_CAD, KEY_ESC, KEY_PRINT, KEY_TASKMGR, KEY_WIN, SCALES,
    Toolbar,
};

// ------------------------------------------------------------- overlay

/// What the window shows instead of (or before) the remote image.
#[derive(Debug, Clone, PartialEq)]
pub enum Overlay {
    Connecting,
    Authenticating,
    WaitingConsent,
    /// Active but no image yet.
    WaitingImage,
    Reconnecting(Instant),
    HostProblem(String),
    Ended(String),
    /// Video is shown.
    None,
}

impl Overlay {
    /// Next overlay for a session state (`had_frame` = an image was shown already).
    pub fn on_state(&self, s: &Status, had_frame: bool, now: Instant) -> Overlay {
        match s {
            Status::Connecting => Overlay::Connecting,
            Status::Authenticating => Overlay::Authenticating,
            Status::WaitingConsent | Status::AutoAccepted => Overlay::WaitingConsent,
            Status::Reconnecting => match self {
                Overlay::Reconnecting(t) => Overlay::Reconnecting(*t),
                _ => Overlay::Reconnecting(now),
            },
            Status::Ended(why) => Overlay::Ended(why.clone()),
            Status::Active { .. } => match self {
                Overlay::HostProblem(m) => Overlay::HostProblem(m.clone()),
                Overlay::Ended(w) => Overlay::Ended(w.clone()),
                _ if had_frame => Overlay::None,
                _ => Overlay::WaitingImage,
            },
        }
    }

    /// Text to render (None = show video).
    #[cfg(test)]
    pub fn text(&self, peer: &str, now: Instant) -> Option<String> {
        let m = self.model(peer, now)?;
        Some(match m.detail {
            Some(d) => format!("{}\n{d}", m.title),
            None => m.title,
        })
    }

    /// Card contents (None = show video).
    pub fn model(&self, peer: &str, now: Instant) -> Option<OverlayModel> {
        let busy = |t: String| (t, None, OvKind::Busy);
        let (title, detail, kind) = match self {
            Overlay::Connecting => busy(trf(S::Connecting, &[peer])),
            Overlay::Authenticating => busy(tr(S::OvAuth).into()),
            Overlay::WaitingConsent => busy(tr(S::OvConsent).into()),
            Overlay::WaitingImage => busy(tr(S::OvWaitImage).into()),
            Overlay::Reconnecting(t) => {
                let s = now.saturating_duration_since(*t).as_secs();
                let clock = format!("{:02}:{:02}", s / 60, s % 60);
                // Whose network is gone: ours (no route at all) or the host's.
                let title = if local_network_up() {
                    trf(S::OvHostAway, &[&clock])
                } else {
                    trf(S::OvLocalDown, &[&clock])
                };
                (title, Some(tr(S::OvResumeHint).into()), OvKind::Busy)
            }
            Overlay::HostProblem(m) => {
                let mut parts = m.splitn(2, '\n');
                let first = parts.next().unwrap_or_default().trim().to_owned();
                let rest = parts
                    .next()
                    .map(|r| r.trim().to_owned())
                    .filter(|r| !r.is_empty());
                (first, rest, OvKind::Problem)
            }
            Overlay::Ended(why) => (
                tr(S::OvEndedTitle).into(),
                Some(format!(
                    "{}\n{}",
                    crate::strings::end_reason(why),
                    tr(S::OvCloseHint)
                )),
                OvKind::Ended,
            ),
            Overlay::None => return None,
        };
        Some(OverlayModel {
            peer: peer.to_owned(),
            title,
            detail,
            kind,
        })
    }
}

/// How long the ended session window stays to show the reason.
pub const ENDED_LINGER: Duration = Duration::from_millis(2500);

/// The window stays only briefly after the end (the reason is repeated in
/// the main window), never as a dead window.
pub fn keep_after_end(ended_at: Option<Instant>, now: Instant) -> bool {
    ended_at.is_none_or(|t| now.saturating_duration_since(t) < ENDED_LINGER)
}

/// Last ended controller session: (peer, reason) for the main window.
pub static LAST_ENDED: std::sync::Mutex<Option<(String, String)>> = std::sync::Mutex::new(None);

/// A controller session ended: remember why and wake the main window
/// (it comes to the front with the reason and a reconnect shortcut).
pub fn session_ended(peer: &str, why: &str) {
    remember_end(peer, why);
    crate::ui::post_main(crate::ui::WM_APP_SESSION_ENDED);
}

/// Stores the end reason for the main window (shown when it opens).
pub fn remember_end(peer: &str, why: &str) {
    if let Ok(mut l) = LAST_ENDED.lock() {
        *l = Some((peer.to_owned(), why.to_owned()));
    }
}

/// This PC has a route to the Internet (no packet is sent: a connected UDP
/// socket only asks the routing table). Cached for 2 s.
pub fn local_network_up() -> bool {
    use std::sync::atomic::AtomicU64;
    static AT: AtomicU64 = AtomicU64::new(0);
    static UP: AtomicBool = AtomicBool::new(true);
    let now = archdesk_config::now_ms();
    if now.saturating_sub(AT.load(Ordering::Relaxed)) >= 2000 {
        AT.store(now, Ordering::Relaxed);
        let up = ["192.0.2.1:9", "[2001:db8::1]:9"].iter().any(|a| {
            let bind = if a.starts_with('[') {
                "[::]:0"
            } else {
                "0.0.0.0:0"
            };
            std::net::UdpSocket::bind(bind)
                .and_then(|s| s.connect(a))
                .is_ok()
        });
        UP.store(up, Ordering::Relaxed);
    }
    UP.load(Ordering::Relaxed)
}

// ------------------------------------------------------------ screenshots

static SHOT_DIR: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

static SHOT_CLIP: AtomicBool = AtomicBool::new(false);
static SHOT_KEY: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// `[files] screenshot_dir` (empty = Pictures\ArchDesk), hotkey and the
/// clipboard option; applies live.
pub fn set_screenshot_prefs(dir: &str, hotkey: &str, clipboard: bool) {
    if let Ok(mut d) = SHOT_DIR.lock() {
        *d = dir.trim().to_owned();
    }
    SHOT_CLIP.store(clipboard, Ordering::Relaxed);
    let parsed = archdesk_media_win::win::render::parse_hotkey(hotkey);
    let (vk, mods) = parsed.unwrap_or((0, 0));
    Renderer::set_screenshot_hotkey(vk, mods);
    if let Ok(mut k) = SHOT_KEY.lock() {
        *k = if parsed.is_some() {
            hotkey.trim().to_owned()
        } else {
            String::new()
        };
    }
    archdesk_media_win::win::render::set_screenshot_writer(write_shot);
}

fn shot_key() -> String {
    SHOT_KEY.lock().map(|k| k.clone()).unwrap_or_default()
}

/// Saves a session screenshot as PNG (and copies it when enabled).
fn write_shot(path: &std::path::Path, w: u32, h: u32, bgra: &[u8]) -> std::io::Result<()> {
    crate::ui::gfx::write_png(path, w, h, bgra).map_err(std::io::Error::other)?;
    if SHOT_CLIP.load(Ordering::Relaxed) && !copy_image(w, h, bgra) {
        tracing::warn!("screenshot: clipboard copy failed");
    }
    Ok(())
}

/// Puts a top-down BGRA image on the clipboard as CF_DIB.
fn copy_image(w: u32, h: u32, bgra: &[u8]) -> bool {
    use windows_sys::Win32::Foundation::GlobalFree;
    use windows_sys::Win32::System::DataExchange::*;
    use windows_sys::Win32::System::Memory::*;
    let row = w as usize * 4;
    let img = row * h as usize;
    if bgra.len() < img {
        return false;
    }
    let total = 40 + img;
    // SAFETY: standard clipboard sequence; the block is owned by the
    // clipboard after SetClipboardData succeeds.
    unsafe {
        let g = GlobalAlloc(GMEM_MOVEABLE, total);
        if g.is_null() {
            return false;
        }
        let p = GlobalLock(g).cast::<u8>();
        if p.is_null() {
            GlobalFree(g);
            return false;
        }
        let hdr: [i32; 10] = [
            40,
            w as i32,
            -(h as i32),
            1 | (32 << 16),
            0,
            img as i32,
            0,
            0,
            0,
            0,
        ];
        std::ptr::copy_nonoverlapping(hdr.as_ptr().cast::<u8>(), p, 40);
        std::ptr::copy_nonoverlapping(bgra.as_ptr(), p.add(40), img);
        GlobalUnlock(g);
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            GlobalFree(g);
            return false;
        }
        EmptyClipboard();
        let ok = !SetClipboardData(8 /* CF_DIB */, g).is_null();
        CloseClipboard();
        if !ok {
            GlobalFree(g);
        }
        ok
    }
}

/// Default screenshot folder: Pictures\ArchDesk of the user.
pub fn default_screenshot_dir() -> std::path::PathBuf {
    std::env::var_os("USERPROFILE")
        .map(|p| {
            std::path::PathBuf::from(p)
                .join("Pictures")
                .join("ArchDesk")
        })
        .unwrap_or_else(|| std::path::PathBuf::from("."))
}

/// `<dir>\ArchDesk-<remote ID>-<YYYYMMDD-HHMMSS>.png` (folder created).
pub fn screenshot_path(peer: &str) -> std::path::PathBuf {
    let custom = SHOT_DIR.lock().map(|d| d.clone()).unwrap_or_default();
    let dir = if custom.is_empty() {
        default_screenshot_dir()
    } else {
        std::path::PathBuf::from(custom)
    };
    let _ = std::fs::create_dir_all(&dir);
    let ms = crate::ui::chat::local_ms();
    let stamp: String = crate::fileman::fmt_time(ms)
        .chars()
        .filter(char::is_ascii_digit)
        .collect();
    let (date, time) = stamp.split_at(stamp.len().min(8));
    let secs = ms / 1000 % 60;
    dir.join(format!(
        "ArchDesk-{}-{date}-{time}{secs:02}.png",
        peer.replace(' ', "")
    ))
}

// ------------------------------------------------------- next session

static NEXT_VIEW_ONLY: AtomicBool = AtomicBool::new(false);
static NEXT_PRESET: AtomicUsize = AtomicUsize::new(0);

/// Options chosen in the main window for the next controller session.
pub fn set_next_session(view_only: bool, preset: usize) {
    NEXT_VIEW_ONLY.store(view_only, Ordering::Relaxed);
    NEXT_PRESET.store(preset, Ordering::Relaxed);
}

// --------------------------------------------------------------- viewer

/// Quality presets: (kbps, adaptive, scale %).
fn preset(i: usize) -> (u32, bool, u32) {
    match i {
        1 => (1500, true, 75),    // speed
        2 => (4000, true, 100),   // balanced
        3 => (10_000, true, 100), // quality
        4 => (0, false, 100),     // manual: slider value
        _ => (8000, true, 100),   // auto
    }
}

/// Spinner frame interval (cheap: ~15 fps while connecting only).
const SPIN_FRAME: Duration = Duration::from_millis(66);

struct OvState {
    shown: Option<OverlayModel>,
    since: Instant,
    last: Instant,
    size: (i32, i32),
}

pub struct WinViewer {
    v: LiveViewer,
    peer: String,
    bar: Option<Toolbar>,
    overlay: Overlay,
    ov: OvState,
    had_frame: bool,
    pressed: HashSet<(u32, bool)>,
    last_mouse: Option<(u32, u32, u32)>,
    view_only: bool,
    preset: usize,
    kbps: u32,
    fps: u32,
    scale: u32,
    commands: Vec<Command>,
    keys_out: Vec<PeerMessage>,
    /// In-window notifications (screenshot saved, ...).
    toasts: Option<crate::ui::toast::Toasts>,
    /// ThemeManager generation the native caption was themed with.
    theme_gen: u32,
    /// The session ended: the window closes shortly after (the main window
    /// shows the reason and offers to reconnect).
    ended_at: Option<Instant>,
    /// Docked chat panel (created on first use).
    chat: Option<crate::ui::chat::Panel>,
    /// A system line was added for the connection (once).
    chat_connected: bool,
    /// Audio: the user's toolbar choices and the session's state.
    sound_on: bool,
    mic_on: bool,
    muted: bool,
    audio: AudioStatus,
}

/// Open viewer windows in this process (idle trimming waits for 0).
static VIEWERS: AtomicUsize = AtomicUsize::new(0);

/// Number of open viewer windows.
#[cfg_attr(test, allow(dead_code))]
pub fn viewers() -> usize {
    VIEWERS.load(Ordering::Relaxed)
}

impl Drop for WinViewer {
    fn drop(&mut self) {
        VIEWERS.fetch_sub(1, Ordering::Relaxed);
        crate::fileman::close();
        // Toolbar, toasts and chat go with the fields below; this thread's
        // D2D objects are released after them (see `gfx::release_thread`).
        self.bar = None;
        self.toasts = None;
        self.chat = None;
        crate::ui::gfx::release_thread();
    }
}

impl WinViewer {
    pub fn new(peer: DeviceId, kbps: u32, fps: u32, sound_on: bool) -> Result<WinViewer, String> {
        let title = format!("ArchDesk \u{2014} {peer}");
        let v = LiveViewer::new(&title).map_err(|e| e.to_string())?;
        crate::ui::init_thread();
        let bar = Toolbar::create(
            v.hwnd() as HWND,
            BarModel {
                kbps,
                fps,
                sound_on,
                ..BarModel::default()
            },
        );
        let now = Instant::now();
        VIEWERS.fetch_add(1, Ordering::Relaxed);
        let mut w = WinViewer {
            v,
            peer: peer.to_string(),
            bar,
            overlay: Overlay::Connecting,
            ov: OvState {
                shown: None,
                since: now,
                last: now - Duration::from_secs(1),
                size: (0, 0),
            },
            had_frame: false,
            pressed: HashSet::new(),
            last_mouse: None,
            view_only: false,
            preset: 0,
            kbps,
            fps,
            scale: 100,
            commands: Vec::new(),
            keys_out: Vec::new(),
            chat: None,
            chat_connected: false,
            toasts: None,
            theme_gen: crate::ui::theme_mgr::generation(),
            ended_at: None,
            sound_on,
            mic_on: false,
            muted: false,
            audio: AudioStatus::default(),
        };
        w.toasts = crate::ui::toast::Toasts::create(w.v.hwnd() as HWND);
        crate::ui::theme_mgr::frame(w.v.hwnd() as HWND, &crate::ui::theme_mgr::current());
        // Options picked in the main window before connecting.
        if NEXT_VIEW_ONLY.swap(false, Ordering::Relaxed) {
            w.on_action(BarAction::ViewOnly(true));
        }
        let p = NEXT_PRESET.swap(0, Ordering::Relaxed);
        if p != 0 {
            w.on_action(BarAction::Preset(p));
        }
        w.render_overlay(now);
        Ok(w)
    }

    fn bar(&self, f: impl FnOnce(&mut BarModel)) {
        if let Some(b) = &self.bar {
            b.model(f);
        }
    }

    fn client(&self) -> ((i32, i32), u32) {
        let hwnd = self.v.hwnd() as HWND;
        // SAFETY: plain queries on the viewer window.
        unsafe {
            let mut r: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut r);
            let dpi = GetDpiForWindow(hwnd);
            (
                (r.right - r.left, r.bottom - r.top),
                if dpi == 0 { 96 } else { dpi },
            )
        }
    }

    /// Presents the overlay card when it changes, while it appears, while
    /// the spinner turns (busy states) and after a resize.
    fn render_overlay(&mut self, now: Instant) {
        let Some(m) = self.overlay.model(&self.peer, now) else {
            self.ov.shown = None;
            return;
        };
        let (size, dpi) = self.client();
        // Cap the bitmap so a 4K full screen stays cheap; the viewer scales it.
        let k = (1920.0 / size.0.max(1) as f32).min(1.0);
        let size = (
            ((size.0 as f32 * k) as i32).max(1),
            ((size.1 as f32 * k) as i32).max(1),
        );
        let dpi = ((dpi as f32 * k) as u32).max(96);
        let motion = crate::ui::host::system_motion();
        let changed = self.ov.shown.as_ref() != Some(&m);
        let kind_changed = self.ov.shown.as_ref().map(|s| s.kind) != Some(m.kind);
        if kind_changed {
            self.ov.since = now;
        }
        let appear = if motion {
            ((now - self.ov.since).as_secs_f32() * 1000.0 / dur::BASE as f32).min(1.0)
        } else {
            1.0
        };
        let appearing = appear < 1.0;
        let spinning = m.kind == OvKind::Busy && motion;
        let due = now.saturating_duration_since(self.ov.last)
            >= if appearing {
                Duration::from_millis(u64::from(dur::FRAME))
            } else {
                SPIN_FRAME
            };
        if !(changed || size != self.ov.size || ((appearing || spinning) && due)) {
            return;
        }
        let spin = if spinning {
            (now - self.ov.since).as_secs_f32() % 1.0
        } else {
            0.0
        };
        let ease = crate::ui::theme::ease::out(appear);
        if let Some(s) = overlay::render(&m, size.0, size.1, dpi, ease, spin, None) {
            let px = overlay::pixels(&s);
            self.v.show_image(&px, s.w as u32, s.h as u32);
        }
        self.ov.shown = Some(m);
        self.ov.size = size;
        self.ov.last = now;
    }

    fn quality(&mut self) {
        let (k, adaptive, scale) = preset(self.preset);
        let kbps = if k == 0 { self.kbps } else { k };
        if k != 0 {
            self.kbps = k;
        }
        self.scale = if self.preset == 4 { self.scale } else { scale };
        let (p, kb, sc) = (self.preset, self.kbps, self.scale);
        self.bar(|b| {
            b.preset = p;
            b.kbps = kb;
            b.scale = sc;
        });
        self.commands.push(Command::Quality {
            kbps,
            fps: self.fps,
            adaptive,
            scale: self.scale,
        });
    }

    fn key_tap(&mut self, keys: &[(u32, bool)]) {
        let ev = |s: u32, e: bool, up: bool| PeerMessage {
            body: Some(Pb::KeyEvent(peer::KeyEvent {
                scancode: s,
                flags: u32::from(up) | (u32::from(e) << 1),
            })),
        };
        for &(s, e) in keys {
            self.keys_out.push(ev(s, e, false));
        }
        for &(s, e) in keys.iter().rev() {
            self.keys_out.push(ev(s, e, true));
        }
    }

    fn on_action(&mut self, a: BarAction) {
        if let Some(b) = &self.bar {
            b.activity(Instant::now());
        }
        match a {
            BarAction::Preset(i) => {
                self.preset = i;
                self.quality();
            }
            BarAction::Bitrate(k) => {
                self.kbps = k.clamp(300, 20_000);
                self.preset = 4;
                self.quality();
            }
            BarAction::Fps(i) => {
                let steps = super::ui::toolbar::fps_steps();
                self.fps = steps[i.min(steps.len() - 1)];
                let f = self.fps;
                self.bar(|b| b.fps = f);
                self.quality();
            }
            BarAction::Scale(i) => {
                self.scale = SCALES[i.min(SCALES.len() - 1)];
                let sc = self.scale;
                self.bar(|b| b.scale = sc);
                let (k, adaptive, _) = preset(self.preset);
                self.commands.push(Command::Quality {
                    kbps: if k == 0 { self.kbps } else { k },
                    fps: self.fps,
                    adaptive,
                    scale: self.scale,
                });
            }
            BarAction::Monitor(i) => {
                self.bar(|b| b.monitor = i);
                self.commands.push(Command::SelectMonitor(i as u32));
            }
            BarAction::View(i) => {
                self.bar(|b| b.view_mode = i);
                Renderer::set_scale_mode(ScaleMode::from_u8(i as u8));
            }
            BarAction::ViewOnly(on) => {
                self.view_only = on;
                self.bar(|b| b.view_only = on);
                self.release_keys();
                self.commands.push(Command::ViewOnly(on));
            }
            BarAction::Capture(on) => {
                self.bar(|b| b.capture = on);
                Renderer::set_keyboard_capture(on);
            }
            BarAction::ShotKeys(on) => {
                self.bar(|b| b.shot_keys = on);
                Renderer::set_send_shot_keys(on);
            }
            BarAction::Dot(on) => {
                self.bar(|b| b.dot = on);
                Renderer::set_cursor_dot(on);
            }
            BarAction::Pin(on) => self.bar(|b| b.pinned = on),
            BarAction::Fullscreen => {
                self.v.toggle_fullscreen();
            }
            BarAction::Screenshot => {
                let path = screenshot_path(&self.peer);
                self.v.screenshot(path.clone());
                if let Some(t) = &self.toasts {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    t.push(crate::ui::toast::Spec {
                        icon: crate::ui::icons::Icon::Camera,
                        tone: crate::ui::toast::Tone::Success,
                        title: tr(S::ShotSaved).into(),
                        body: name,
                        action: Some((
                            tr(S::OpenFolder).into(),
                            crate::ui::toast::Action::ShowInFolder(path),
                        )),
                        life: crate::ui::toast::LIFE,
                    });
                }
            }
            BarAction::Disconnect => self.commands.push(Command::Close),
            BarAction::Chat => {
                // Second click hides the panel again (slide out).
                if let Some(c) = self.chat_win() {
                    c.toggle();
                }
                self.chat_badge();
            }
            BarAction::Files => crate::fileman::toggle(self.v.hwnd() as HWND, &self.peer),
            BarAction::Sound(on) => {
                self.sound_on = on;
                self.commands.push(Command::Audio(AudioCmd::Speaker(on)));
                self.audio_buttons();
            }
            BarAction::Mic(on) => {
                self.mic_on = on && self.audio.mic_allowed;
                self.commands
                    .push(Command::Audio(AudioCmd::Mic(self.mic_on)));
                self.audio_buttons();
            }
            BarAction::Volume(v) => {
                self.muted = false;
                self.bar(|b| b.volume = v);
                self.commands.push(Command::Audio(AudioCmd::Volume(v)));
                self.commands.push(Command::Audio(AudioCmd::Mute(false)));
                self.audio_buttons();
            }
            BarAction::MuteToggle => {
                self.muted = !self.muted;
                self.commands
                    .push(Command::Audio(AudioCmd::Mute(self.muted)));
                self.audio_buttons();
            }
            BarAction::Key(k) => match k {
                KEY_CAD => self.special(peer::special_key::Key::CtrlAltDel),
                KEY_WIN => self.special(peer::special_key::Key::Win),
                KEY_ALTTAB => self.special(peer::special_key::Key::AltTab),
                KEY_PRINT => self.special(peer::special_key::Key::PrintScreen),
                KEY_ESC => self.key_tap(&[(0x01, false)]),
                KEY_TASKMGR => self.key_tap(&[(0x1D, false), (0x2A, false), (0x01, false)]),
                _ => {}
            },
        }
    }

    /// Sound / microphone buttons show the explicit state.
    fn audio_buttons(&self) {
        let a = &self.audio;
        let (sound, muted, mic) = (
            self.sound_on && a.speaker_allowed,
            self.muted,
            a.mic_on || self.mic_on,
        );
        let (sp, mo) = (a.speaker_supported, a.mic_supported && a.mic_allowed);
        self.bar(|b| {
            b.speaker_ok = sp;
            b.mic_ok = mo;
            b.sound_on = sound;
            b.muted = muted;
            b.mic_on = mic;
        });
    }

    fn chat_win(&mut self) -> Option<&mut crate::ui::chat::Panel> {
        if self.chat.is_none() {
            self.chat = crate::ui::chat::Panel::new(self.v.hwnd() as HWND, &self.peer);
        }
        self.chat.as_mut()
    }

    fn chat_line(&mut self, mine: bool, system: bool, text: String) {
        if let Some(c) = self.chat_win() {
            c.push(crate::ui::chat::ChatMsg {
                mine,
                system,
                text,
                at_ms: crate::ui::chat::local_ms(),
            });
        }
        self.chat_badge();
    }

    /// Unread badge on the chat button.
    fn chat_badge(&self) {
        let n = self.chat.as_ref().map_or(0, crate::ui::chat::Panel::unread);
        self.bar(|b| b.unread = n);
    }

    fn special(&mut self, k: peer::special_key::Key) {
        self.keys_out.push(PeerMessage {
            body: Some(Pb::SpecialKey(peer::SpecialKey { key: k as i32 })),
        });
    }

    /// Key-ups for everything still held (focus loss, view-only, session end).
    fn release_keys(&mut self) {
        for (s, e) in self.pressed.drain() {
            self.keys_out.push(PeerMessage {
                body: Some(Pb::KeyEvent(peer::KeyEvent {
                    scancode: s,
                    flags: 1 | (u32::from(e) << 1),
                })),
            });
        }
    }
}

impl Viewer for WinViewer {
    fn configure(&mut self, c: &peer::VideoConfig) -> Result<(), String> {
        let codec = u8::try_from(c.codec).unwrap_or(1);
        self.v
            .configure(codec, c.width, c.height, c.fps)
            .map_err(|e| e.to_string())
    }
    fn frame(&mut self, f: &Frame) -> Result<(), String> {
        if matches!(self.overlay, Overlay::Ended(_) | Overlay::HostProblem(_)) {
            return Ok(());
        }
        if let Err(e) = self.v.frame(&f.data) {
            // The decoder lost its reference: only a keyframe helps (the
            // session limits how often it asks).
            self.commands.push(Command::RequestKeyframe);
            return Err(e.to_string());
        }
        self.had_frame = true;
        if self.overlay != Overlay::None && !matches!(self.overlay, Overlay::Reconnecting(_)) {
            self.overlay = Overlay::None;
            self.ov.shown = None;
        }
        crate::session_win::FRAMES_SHOWN.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    fn pump(&mut self) -> Option<Vec<PeerMessage>> {
        let inputs = self.v.pump()?;
        let now = Instant::now();
        let mut out = std::mem::take(&mut self.keys_out);
        let msg = |b: Pb| PeerMessage { body: Some(b) };
        for i in inputs {
            match i {
                ViewerInput::Mouse {
                    x,
                    y,
                    buttons,
                    wheel,
                    hwheel,
                } => {
                    if wheel == 0 && hwheel == 0 && self.last_mouse == Some((x, y, buttons)) {
                        continue;
                    }
                    self.last_mouse = Some((x, y, buttons));
                    out.push(msg(Pb::MouseEvent(peer::MouseEvent {
                        x,
                        y,
                        buttons,
                        wheel,
                        hwheel,
                    })));
                }
                ViewerInput::Key {
                    scancode,
                    up,
                    extended,
                } => {
                    if up {
                        self.pressed.remove(&(scancode, extended));
                    } else {
                        // Repeats (key held) are forwarded as further key-downs.
                        self.pressed.insert((scancode, extended));
                    }
                    out.push(msg(Pb::KeyEvent(peer::KeyEvent {
                        scancode,
                        flags: u32::from(up) | (u32::from(extended) << 1),
                    })));
                }
                ViewerInput::FocusLost => {
                    self.release_keys();
                    out.append(&mut self.keys_out);
                }
                ViewerInput::TopEdge => {
                    if let Some(b) = &self.bar {
                        b.activity(now);
                    }
                }
                ViewerInput::Fullscreen(_) => {}
                ViewerInput::Screenshot => self.on_action(BarAction::Screenshot),
            }
        }
        for a in crate::ui::toolbar::take_actions() {
            self.on_action(a);
        }
        let sent = self
            .chat
            .as_mut()
            .map(crate::ui::chat::Panel::take_sent)
            .unwrap_or_default();
        if let Some(c) = self.chat.as_mut() {
            c.tick();
        }
        // The panel already shows our own messages.
        for text in sent {
            self.commands.push(Command::Chat(text));
        }
        if self
            .chat
            .as_mut()
            .is_some_and(crate::ui::chat::Panel::take_typing)
        {
            self.commands.push(Command::ChatTyping);
        }
        for c in crate::fileman::take_commands() {
            self.commands.push(Command::Files(c));
        }
        out.append(&mut self.keys_out);
        if let Some(t) = &self.toasts {
            // Hardware graphics gave up: software from now on (persisted by
            // the main window) and a toast says so.
            let viewer = archdesk_media_win::win::live::take_fallback();
            let ui = crate::ui::gfx::UI_FELL_BACK.swap(false, Ordering::Relaxed);
            if viewer || ui {
                t.push(crate::ui::toast::Spec {
                    icon: crate::ui::icons::Icon::Monitor,
                    tone: crate::ui::toast::Tone::Error,
                    title: tr(S::GfxFellBack).into(),
                    body: String::new(),
                    action: None,
                    life: crate::ui::toast::LIFE,
                });
                crate::ui::post_main(crate::ui::WM_APP_GFX_FALLBACK);
            }
            t.update(Renderer::right_inset() as i32);
        }
        let g = crate::ui::theme_mgr::generation();
        if g != self.theme_gen {
            // Live theme change: native caption of the session window too.
            self.theme_gen = g;
            crate::ui::theme_mgr::frame(self.v.hwnd() as HWND, &crate::ui::theme_mgr::current());
        }
        // Unread badge follows the panel (messages while hidden / scrolled up).
        self.chat_badge();
        // Pressed look of the chat / files toggles follows their windows.
        let chat_open = self.chat.as_ref().is_some_and(|c| c.visible());
        let files_open = crate::fileman::is_visible();
        self.bar(|b| {
            b.chat_open = chat_open;
            b.files_open = files_open;
        });
        if let Some(b) = &self.bar {
            b.update(now);
        }
        if self.overlay != Overlay::None {
            self.render_overlay(now);
        }
        if self.view_only {
            out.retain(|m| {
                !matches!(
                    m.body,
                    Some(Pb::MouseEvent(_) | Pb::KeyEvent(_) | Pb::SpecialKey(_))
                )
            });
        }
        Some(out)
    }
    fn set_cursor(&mut self, shape: u64) {
        self.v.set_cursor(shape);
    }
    fn set_status(&mut self, text: &str) {
        self.v.set_status(text);
    }
    fn host_state(&mut self, s: &peer::CaptureState) {
        use peer::capture_state::State;
        let what = match State::try_from(s.state) {
            Ok(State::Ok) => {
                if matches!(self.overlay, Overlay::HostProblem(_)) {
                    self.overlay = Overlay::WaitingImage;
                    self.render_overlay(Instant::now());
                }
                return;
            }
            Ok(State::Starting) => tr(S::OvWaitImage),
            Ok(State::Blank) => tr(S::OvBlank),
            Ok(State::SecureDesktop) => tr(S::OvSecure),
            Ok(State::Unavailable) => tr(S::OvNoCapture),
            Err(_) => tr(S::OvNoImage),
        };
        let text = if s.message.is_empty() {
            what.to_string()
        } else {
            format!(
                "{what}\n{} {}",
                s.message,
                trf(S::OvCaptureBy, &[&s.backend])
            )
        };
        self.overlay = Overlay::HostProblem(text);
        self.render_overlay(Instant::now());
    }
    fn session_state(&mut self, s: &Status) {
        if let Status::Ended(why) = s
            && self.ended_at.is_none()
        {
            self.ended_at = Some(Instant::now());
            session_ended(&self.peer.to_string(), why);
        }
        // System lines in the chat: connected (once) / ended.
        match s {
            Status::Active { .. } if !self.chat_connected => {
                self.chat_connected = true;
                let t = trf(S::ChatConnected, &[&self.peer]);
                self.chat_line(false, true, t);
            }
            Status::Ended(why) if self.chat.is_some() => {
                let t = trf(S::ChatEnded, &[why]);
                self.chat_line(false, true, t);
            }
            _ => {}
        }
        let now = Instant::now();
        let next = self.overlay.on_state(s, self.had_frame, now);
        if next != self.overlay {
            let leaving_reconnect =
                matches!(self.overlay, Overlay::Reconnecting(_)) && next == Overlay::None;
            self.overlay = next;
            if !leaving_reconnect {
                self.render_overlay(now);
            } else {
                self.ov.shown = None;
            }
        }
        if matches!(s, Status::Reconnecting | Status::Ended(_)) {
            self.release_keys();
        }
        let rtt = match s {
            Status::Active { rtt_ms, .. } => Some(*rtt_ms),
            _ => None,
        };
        self.bar(|b| b.rtt = rtt);
        if let Status::Active {
            rtt_ms,
            target_kbps,
            fps,
            dropped,
            net,
            ..
        } = s
        {
            // Quality colour: queueing (RTT above the baseline) and loss.
            let queue = net.srtt_ms.saturating_sub(net.min_rtt_ms);
            let loss = dropped * 100 / (fps + dropped).max(1);
            let link = (net.min_rtt_ms > 0).then_some((queue, loss));
            let mbps = |k: u32| format!("{:.1}", f64::from(k) / 1000.0);
            let mut t = trf(
                S::StatsTip,
                &[
                    &rtt_ms.to_string(),
                    &net.min_rtt_ms.to_string(),
                    &mbps(*target_kbps),
                    &mbps(net.enc_kbps),
                    &fps.to_string(),
                ],
            );
            if !net.rate_reason.is_empty() {
                t.push_str(" \u{00b7} ");
                t.push_str(&net.rate_reason);
            }
            let k = shot_key();
            self.bar(|b| {
                b.stats = t;
                b.shot_key = k;
                b.link = link;
            });
        }
        let title = match s {
            Status::Active {
                path,
                rtt_ms,
                fps,
                net,
                ..
            } => {
                let node = &net.relay_node;
                let p = match path {
                    archdesk_session::PathKind::Direct => "P2P".to_owned(),
                    // "relay NL" when the server runs several relay nodes.
                    archdesk_session::PathKind::RelayUdp if !node.is_empty() => {
                        format!("relay {node}")
                    }
                    archdesk_session::PathKind::RelayUdp => "relay UDP".into(),
                    archdesk_session::PathKind::RelayWs => "relay WSS".into(),
                };
                format!(
                    // target / actual frame rate
                    "ArchDesk \u{2014} {} \u{2014} {p} \u{00b7} {rtt_ms} ms \u{00b7} {}/{fps} fps",
                    self.peer, net.fps_target
                )
            }
            Status::Reconnecting => {
                format!(
                    "ArchDesk \u{2014} {} \u{2014} {}",
                    self.peer,
                    tr(S::Reconnecting)
                )
            }
            Status::Ended(_) => {
                format!("ArchDesk \u{2014} {} \u{2014} {}", self.peer, tr(S::Ended))
            }
            _ => format!("ArchDesk \u{2014} {}", self.peer),
        };
        self.v.set_title(&title);
    }
    fn screens(&mut self, screens: &[peer::Screen]) {
        if screens.is_empty() {
            return;
        }
        let names: Vec<String> = screens
            .iter()
            .map(|s| {
                let mut t = trf(S::Monitor, &[&(s.index + 1).to_string()]);
                t.push_str(&format!(" \u{00b7} {}\u{00d7}{}", s.width, s.height));
                if s.primary {
                    t.push_str(" *");
                }
                t
            })
            .collect();
        self.bar(|b| {
            // Sent again when the host's displays change: the chosen monitor
            // stays, unless it is gone.
            if b.monitor >= names.len() {
                b.monitor = 0;
            }
            b.monitors = names;
        });
    }
    fn event(&mut self, e: &archdesk_session::SessionEvent) {
        use archdesk_session::SessionEvent;
        match e {
            // Handled where the session is started (`session_win::start_controller`).
            SessionEvent::HostKeyLearned(_)
            | SessionEvent::HostKeyChanged { .. }
            | SessionEvent::RelayDown { .. } => {}
            // The host allowed watching only: the toolbar shows it.
            SessionEvent::ViewOnlyGranted => self.bar(|b| b.view_only = true),
            SessionEvent::Chat { text, .. } => self.chat_line(false, false, text.clone()),
            SessionEvent::ChatTyping => {
                if let Some(c) = self.chat.as_mut() {
                    c.peer_typing();
                }
            }
            SessionEvent::Files(f) => {
                // Finished / failed transfers also show a toast in the session window.
                if let (
                    Some(t),
                    archdesk_session::xfer::FilesEvent::Progress {
                        state,
                        upload,
                        name,
                        error,
                        ..
                    },
                ) = (&self.toasts, f)
                {
                    use crate::ui::toast::{Spec, Tone};
                    use archdesk_session::xfer::XferState;
                    let spec = |tone, icon, title: S, body: String| Spec {
                        icon,
                        tone,
                        title: tr(title).into(),
                        body,
                        action: None,
                        life: crate::ui::toast::LIFE,
                    };
                    match state {
                        XferState::Done if *upload => t.push(spec(
                            Tone::Info,
                            crate::ui::icons::Icon::Check,
                            S::FmSentT,
                            name.clone(),
                        )),
                        XferState::Done => t.push(spec(
                            Tone::Success,
                            crate::ui::icons::Icon::Folder,
                            S::FmReceivedT,
                            name.clone(),
                        )),
                        XferState::Failed => t.push(spec(
                            Tone::Error,
                            crate::ui::icons::Icon::Alert,
                            S::FmFailedT,
                            format!("{name}: {}", crate::fileman::friendly(error)),
                        )),
                        _ => {}
                    }
                }
                crate::fileman::on_event(f);
            }
            SessionEvent::PeerCaps(caps) => {
                let chat = caps.iter().any(|c| c == "chat.v1");
                let files = caps.iter().any(|c| c == "files.v1");
                self.bar(|b| {
                    b.chat_ok = chat;
                    b.files_ok = files;
                });
            }
            SessionEvent::Transport(_) => {}
            SessionEvent::Audio(a) => {
                if !a.mic_allowed && self.mic_on {
                    // Revoked by the host: the microphone stays off until switched on again.
                    self.mic_on = false;
                    self.commands.push(Command::Audio(AudioCmd::Mic(false)));
                }
                if a.note != self.audio.note && !a.note.is_empty() {
                    tracing::info!(note = a.note, "audio");
                }
                self.audio = a.clone();
                self.audio_buttons();
            }
        }
    }
    fn commands(&mut self) -> Vec<Command> {
        std::mem::take(&mut self.commands)
    }
    fn keep_open(&self) -> bool {
        keep_after_end(self.ended_at, Instant::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use archdesk_session::PathKind;

    fn active() -> Status {
        Status::Active {
            path: PathKind::RelayUdp,
            rtt_ms: 40,
            kbps: 900,
            fps: 30,
            dropped: 0,
            queue_ms: 2,
            loop_ms: 0,
            target_kbps: 4000,
            net: archdesk_session::NetStats::default(),
        }
    }

    #[test]
    fn overlay_state_machine() {
        let t0 = Instant::now();
        let o = Overlay::Connecting;
        let o = o.on_state(&Status::Authenticating, false, t0);
        assert_eq!(o, Overlay::Authenticating);
        let o = o.on_state(&Status::WaitingConsent, false, t0);
        let o = o.on_state(&active(), false, t0);
        assert_eq!(o, Overlay::WaitingImage, "active without an image yet");
        let o = Overlay::None.on_state(&Status::Reconnecting, true, t0);
        assert_eq!(o, Overlay::Reconnecting(t0));
        // The reconnect timer keeps its start while still reconnecting.
        let later = t0 + Duration::from_secs(3);
        let o2 = o.on_state(&Status::Reconnecting, true, later);
        assert_eq!(o2, Overlay::Reconnecting(t0));
        assert!(o2.text("1", later).unwrap().contains('3'));
        assert_eq!(o2.on_state(&active(), true, later), Overlay::None);
        // A host capture problem stays until the host reports OK.
        let hp = Overlay::HostProblem("black".into());
        assert_eq!(hp.on_state(&active(), true, later), hp);
        let e = Overlay::None.on_state(&Status::Ended("wrong password".into()), true, later);
        assert!(e.text("1", later).unwrap().contains("wrong password"));
        assert_eq!(e.model("1", later).unwrap().kind, OvKind::Ended);
        assert_eq!(Overlay::None.text("1", later), None);
    }

    #[test]
    fn presets() {
        assert_eq!(preset(0), (8000, true, 100));
        assert_eq!(preset(1).2, 75);
        assert!(!preset(4).1);
    }
}
