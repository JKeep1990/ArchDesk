//! Windows side of a remote session: host capture/encode and input
//! injection (SendInput), controller viewer window, host consent dialog,
//! WebSocket relay over WinHTTP, and the glue from signaling to
//! [`archdesk_session`].

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use archdesk_config::config::ClientConfig;
use archdesk_media_win::win::bench::Codec;
use archdesk_media_win::win::encoder::EncoderPref;
use archdesk_media_win::win::live::HostVideo;
use archdesk_proto::DeviceId;
use archdesk_proto::peer::{self};
use archdesk_proto::signaling::{Candidate, RelayInfo};
use archdesk_session::net::{parse_candidates, relay_udp_addr};
use archdesk_session::session::RelayParams;
use archdesk_session::xfer::{HostPolicy, PathPolicy};
use archdesk_session::{
    AudioOpts, AudioPolicy, Config, Endpoint, Handle, HostInput, HostMedia, PathKind, Role,
    RoleParts, SessionEvent, Status, VideoOut, Viewer, WsConnect, WsLink,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::identity::Identity;
use crate::net_win::WebSocket;
use crate::strings::{S, trf};

// ---------------------------------------------------------------- options

#[derive(Debug, Clone)]
pub struct SessionOpts {
    pub force_path: Option<PathKind>,
    pub kbps: u32,
    pub fps: u32,
    pub adaptive: bool,
    pub codec: Codec,
    pub encoder: EncoderPref,
    pub max_height: Option<u32>,
    pub clip: archdesk_session::xfer::ClipSettings,
    /// File transfer limit (kbit/s), 0 = automatic.
    pub bulk_kbps: u32,
    /// `[network] resume_grace_secs`: how long a silent session waits for the peer.
    pub resume_grace: std::time::Duration,
    /// `[network] p2p`: try a direct path (false = relay only).
    pub p2p: bool,
    /// Transport reports (path, NAT, check table) for the console.
    pub on_transport: Option<TransportCb>,
    /// `[audio]` + `permissions.audio_out` / `permissions.microphone`.
    pub audio: archdesk_config::config::AudioConfig,
    pub perm_audio_out: String,
    pub perm_mic: String,
    /// `[permissions]` of this PC as a host.
    pub perms: archdesk_config::config::Permissions,
}

#[derive(Clone)]
pub struct TransportCb(pub Arc<dyn Fn(&archdesk_session::TransportReport) + Send + Sync>);
impl std::fmt::Debug for TransportCb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TransportCb")
    }
}

/// Routes transport reports of the session to `opts.on_transport`.
fn transport_events(cfg: &mut Config, opts: &SessionOpts) {
    if let Some(cb) = opts.on_transport.clone() {
        cfg.on_event = Some(Arc::new(move |e: SessionEvent| {
            if let SessionEvent::Transport(r) = &e {
                (cb.0)(r);
            }
        }));
    }
}

impl SessionOpts {
    pub fn from_config(cfg: &ClientConfig) -> Self {
        let m = &cfg.media;
        SessionOpts {
            force_path: PathKind::parse(cfg.network.force_path.trim()),
            p2p: cfg.network.p2p_enabled(),
            on_transport: None,
            kbps: m.bitrate_kbps.clamp(300, 50_000),
            fps: if m.memory_saver {
                m.fps_max
                    .min(m.sw_fps_max)
                    .clamp(1, archdesk_session::session::MAX_FPS)
            } else {
                m.fps_max.clamp(1, archdesk_session::session::MAX_FPS)
            },
            adaptive: m.quality_mode != "manual",
            codec: if m.codec == "tile" {
                Codec::Tile
            } else {
                Codec::H264
            },
            encoder: match m.encoder.as_str() {
                _ if m.memory_saver => EncoderPref::Software,
                "hw" => EncoderPref::Hardware,
                "sw" => EncoderPref::Software,
                _ => EncoderPref::Auto,
            },
            max_height: if m.memory_saver {
                Some(match m.max_height {
                    0 => m.sw_max_height.max(360),
                    h => h.min(m.sw_max_height.max(360)),
                })
            } else {
                (m.max_height > 0).then_some(m.max_height)
            },
            clip: archdesk_session::xfer::ClipSettings {
                send: cfg.files.clipboard_sync && cfg.files.clipboard_send,
                receive: cfg.files.clipboard_sync && cfg.files.clipboard_receive,
                max_bytes: u64::from(cfg.files.clipboard_max_mb.clamp(1, 1024)) * 1024 * 1024,
            },
            bulk_kbps: cfg.files.speed_limit_kbps.saturating_mul(8),
            resume_grace: std::time::Duration::from_secs(u64::from(
                cfg.network.resume_grace_secs.clamp(10, 3600),
            )),
            audio: cfg.audio.clone(),
            perm_audio_out: cfg.permissions.audio_out.clone(),
            perm_mic: cfg.permissions.microphone.clone(),
            perms: cfg.permissions.clone(),
        }
    }

    /// Audio devices/options for the session (WASAPI).
    pub fn audio_opts(&self) -> AudioOpts {
        AudioOpts {
            backend: Some(Arc::new(archdesk_media_win::win::audio::WasapiBackend)),
            speaker: self.audio.receive_speaker,
            kbps: self.audio.bitrate_kbps,
            playback_device: self.audio.playback_device.clone(),
            mic_device: self.audio.mic_device.clone(),
            host_output_device: String::new(),
        }
    }

    /// Host audio permissions for one session.
    pub fn audio_policy(&self) -> Arc<AudioPolicy> {
        Arc::new(AudioPolicy::from_config(
            self.audio.share_speaker,
            &self.perm_audio_out,
            &self.perm_mic,
        ))
    }
}

// ------------------------------------------------------- WebSocket relay link

impl WsLink for WebSocket {
    fn send(&self, b: &[u8]) -> Result<(), String> {
        WebSocket::send(self, b)
    }
    fn recv(&self) -> Result<Option<Vec<u8>>, String> {
        WebSocket::recv(self)
    }
    fn close(&self) {
        WebSocket::close(self);
    }
}

pub(crate) fn ws_connect() -> WsConnect {
    Arc::new(|url: &str| {
        WebSocket::connect(url)
            .map(|w| Arc::new(w) as Arc<dyn WsLink>)
            .map_err(|e| e.to_string())
    })
}

// ------------------------------------------------------------- permissions

/// One `[permissions]` value; anything unknown counts as "ask".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Perm {
    Allow,
    Ask,
    Deny,
}

fn perm(v: &str) -> Perm {
    match v.trim() {
        v if v.eq_ignore_ascii_case("allow") => Perm::Allow,
        v if v.eq_ignore_ascii_case("deny") => Perm::Deny,
        _ => Perm::Ask,
    }
}

/// Applies `[permissions]` files / clipboard to a session's policy. "ask":
/// file transfer is asked once, clipboard text is on, images and files
/// through the clipboard are off (tray switch), unless `trusted`.
fn apply_permissions(p: &HostPolicy, perms: &archdesk_config::config::Permissions, trusted: bool) {
    let files = match perm(&perms.files) {
        Perm::Allow => 2,
        Perm::Ask if trusted => 2,
        Perm::Ask => 1,
        Perm::Deny => 0,
    };
    p.files.store(files, Ordering::Relaxed);
    let clip = perm(&perms.clipboard);
    p.clipboard_text
        .store(clip != Perm::Deny, Ordering::Relaxed);
    let rich = clip == Perm::Allow || (clip == Perm::Ask && trusted);
    p.clipboard_rich.store(rich, Ordering::Relaxed);
}

// ------------------------------------------------------- one session at a time

/// What a host needs to know about its running session when the next
/// request comes in: one controller at a time, but a controller that was
/// killed or lost its network must not lock itself out until the session's
/// resume grace (minutes) is over.
#[derive(Default)]
pub(crate) struct Link {
    silent: AtomicBool,
    ended: AtomicBool,
}

impl Link {
    pub(crate) fn on_status(&self, st: &Status) {
        match st {
            Status::Ended(_) => self.ended.store(true, Ordering::Relaxed),
            Status::Reconnecting => self.silent.store(true, Ordering::Relaxed),
            _ => self.silent.store(false, Ordering::Relaxed),
        }
    }
    pub(crate) fn ended(&self) -> bool {
        self.ended.load(Ordering::Relaxed)
    }
    /// Refuse a new request? Only the same device replaces a session, and
    /// only one that has gone silent.
    pub(crate) fn busy_for(&self, same_peer: bool) -> bool {
        !self.ended() && !(same_peer && self.silent.load(Ordering::Relaxed))
    }
}

/// The host's session, and the silent one of the same device it is about to
/// replace. That one stays known (it can be ended, its access revoked) until
/// the new one is accepted, and takes its place back when the login fails.
pub(crate) struct Slots<T> {
    pub(crate) now: Option<T>,
    pub(crate) before: Option<T>,
}

impl<T> Default for Slots<T> {
    fn default() -> Self {
        Slots {
            now: None,
            before: None,
        }
    }
}

impl<T> Slots<T> {
    /// A new session starts.
    pub(crate) fn begin(&mut self, new: T) {
        self.before = self.now.replace(new);
    }
    /// Drops the sessions that are `over`.
    pub(crate) fn settle(&mut self, over: impl Fn(&T) -> bool) {
        self.before.take_if(|t| over(t));
        if self.now.as_ref().is_some_and(over) {
            self.now = self.before.take();
        }
    }
    pub(crate) fn iter(&self) -> impl Iterator<Item = &T> {
        self.now.iter().chain(&self.before)
    }
}

// ------------------------------------------------------------- host media

pub(crate) type Rect = (i32, i32, i32, i32);

pub(crate) struct WinHostMedia(pub(crate) HostVideo, pub(crate) Arc<Mutex<Option<Rect>>>);

impl HostMedia for WinHostMedia {
    fn config(&self) -> peer::VideoConfig {
        let (codec, w, h, fps) = self.0.config();
        peer::VideoConfig {
            codec: i32::from(codec),
            width: w,
            height: h,
            fps,
        }
    }
    fn next(&mut self, wait: Duration) -> Result<Vec<VideoOut>, String> {
        self.0
            .next(wait)
            .map(|v| {
                v.into_iter()
                    .map(|e| VideoOut {
                        data: e.data,
                        key: e.key,
                    })
                    .collect()
            })
            .map_err(|e| e.to_string())
    }
    fn set_bitrate(&mut self, kbps: u32) {
        self.0.set_bitrate(kbps);
    }
    fn set_fps(&mut self, fps: u32) {
        self.0.set_fps(fps);
    }
    fn request_key(&mut self) {
        self.0.request_key();
    }
    fn screens(&self) -> Vec<peer::Screen> {
        HostVideo::screens()
            .into_iter()
            .map(|(i, name, (l, t, r, b), primary)| peer::Screen {
                index: i as u32,
                x: l,
                y: t,
                width: (r - l).max(0) as u32,
                height: (b - t).max(0) as u32,
                dpi: 0,
                primary,
                name,
            })
            .collect()
    }
    fn select_monitor(&mut self, index: u32) -> Result<(), String> {
        self.0
            .select_output(index as usize)
            .map_err(|e| e.to_string())?;
        if let Ok(mut r) = self.1.lock() {
            *r = Some(self.0.desktop_rect());
        }
        Ok(())
    }
    fn set_scale(&mut self, percent: u32) -> bool {
        self.0.set_scale(percent).unwrap_or(false)
    }
    fn take_reconfigured(&mut self) -> bool {
        let changed = self.0.take_reconfigured();
        if changed && let Ok(mut r) = self.1.lock() {
            *r = Some(self.0.desktop_rect());
        }
        changed
    }
    fn capture_state(&mut self) -> Option<peer::CaptureState> {
        self.0.take_status().map(|s| peer::CaptureState {
            state: i32::from(s.state),
            message: s.message,
            backend: s.backend.into(),
        })
    }
}

// ---------------------------------------------------------- trusted devices

pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

pub(crate) fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// Trusted devices + permanent password stored in `ArchDesk.toml` (`[security]`).
/// Re-read on every lookup, so `--trust add/remove` applies to a running host.
pub struct ConfigTrust {
    path: std::path::PathBuf,
    lock: Mutex<()>,
}

impl ConfigTrust {
    pub fn new(path: std::path::PathBuf) -> Arc<ConfigTrust> {
        Arc::new(ConfigTrust {
            path,
            lock: Mutex::new(()),
        })
    }

    /// Service, `[unattended] allow_password_only`: pins the key of a device
    /// that has just proven the permanent password. The switch is checked
    /// again on the file that is changed. `Err` = nothing was stored.
    pub(crate) fn pin_new(
        &self,
        peer: u32,
        key: &[u8],
    ) -> Result<crate::unattended::NewKey, String> {
        use crate::unattended::{NOT_PINNED, NewKey, pin_new};
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut c = ClientConfig::load_or_create(&self.path).map_err(|e| e.to_string())?;
        if !c.unattended.allow_password_only {
            return Err(NOT_PINNED.into());
        }
        let r = pin_new(&mut c, peer, &hex(key), archdesk_config::now_ms());
        if r == NewKey::Pinned {
            c.save(&self.path).map_err(|e| e.to_string())?;
        }
        Ok(r)
    }

    fn update(&self, f: impl FnOnce(&mut ClientConfig)) {
        let _g = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        match ClientConfig::load_or_create(&self.path) {
            Ok(mut c) => {
                f(&mut c);
                if let Err(e) = c.save(&self.path) {
                    tracing::error!(error = %e, "saving trusted devices failed");
                }
            }
            Err(e) => tracing::error!(error = %e, "reading the config failed"),
        }
    }

    pub(crate) fn load(&self) -> ClientConfig {
        ClientConfig::load_or_create(&self.path).unwrap_or_default()
    }
}

impl archdesk_session::TrustStore for ConfigTrust {
    fn lookup(&self, peer: u32) -> Option<Vec<u8>> {
        let c = self.load();
        let d = c.security.trusted.iter().find(|d| d.id == peer)?;
        Some(unhex(&d.key).unwrap_or_default())
    }
    fn find_key(&self, key: &[u8]) -> Option<u32> {
        let k = hex(key);
        let c = self.load();
        c.security
            .trusted
            .iter()
            .find(|d| d.key.len() == 64 && d.key.eq_ignore_ascii_case(&k))
            .map(|d| d.id)
    }
    fn pin(&self, peer: u32, key: &[u8]) {
        self.update(|c| {
            if let Some(d) = c
                .security
                .trusted
                .iter_mut()
                .find(|d| d.id == peer && d.key.is_empty())
            {
                d.key = hex(key);
            }
        });
    }
    fn add(&self, peer: u32, key: &[u8]) {
        self.update(
            |c| match c.security.trusted.iter_mut().find(|d| d.id == peer) {
                Some(d) => {
                    // A new key (re-paired device) never inherits key-only access.
                    if d.key != hex(key) {
                        d.no_password = false;
                    }
                    d.key = hex(key);
                }
                None => c
                    .security
                    .trusted
                    .push(archdesk_config::config::TrustedDevice {
                        id: peer,
                        key: hex(key),
                        name: String::new(),
                        added_ms: archdesk_config::now_ms(),
                        no_password: false,
                    }),
            },
        );
    }
    fn key_only(&self, peer: u32) -> bool {
        let c = self.load();
        c.security
            .trusted
            .iter()
            .any(|d| d.id == peer && d.no_password && !d.key.is_empty())
    }
    fn set_key_only(&self, peer: u32, on: bool) {
        self.update(|c| {
            if let Some(d) = c.security.trusted.iter_mut().find(|d| d.id == peer) {
                d.no_password = on;
            }
        });
    }
    fn permanent_password(&self) -> Option<String> {
        let c = self.load();
        let blob = unhex(&c.security.permanent_password)?;
        let plain = crate::identity::unprotect(&blob)?;
        String::from_utf8(plain).ok().filter(|p| !p.is_empty())
    }
}

/// Sets (or clears with `None`) the permanent password, DPAPI-protected.
pub fn set_permanent_password(path: &std::path::Path, pw: Option<&str>) -> Result<(), String> {
    let mut c = ClientConfig::load_or_create(path).map_err(|e| e.to_string())?;
    c.security.permanent_password = match pw {
        Some(p) => hex(&crate::identity::protect(
            archdesk_session::crypto::normalize_password(p).as_bytes(),
        )?),
        None => String::new(),
    };
    c.save(path).map_err(|e| e.to_string())
}

// -------------------------------------------------------------- host input

/// Injects remote input with SendInput (scan codes, absolute virtual-desktop coordinates).
pub struct WinInput {
    rect: Arc<Mutex<Option<Rect>>>,
    buttons: u32,
    keys: HashSet<(u16, bool)>,
    /// Last reported (shape, visible, x, y): a report only when one changes.
    last_cursor: Option<(u64, bool, u32, u32)>,
    std_cursors: Vec<(isize, u64)>,
}

const IDC_IDS: [u64; 14] = [
    32512, 32513, 32514, 32515, 32516, 32642, 32643, 32644, 32645, 32646, 32648, 32649, 32650,
    32651,
];

fn send_inputs(v: &[INPUT]) {
    if v.is_empty() {
        return;
    }
    // SAFETY: a valid array of INPUT structures.
    unsafe { SendInput(v.len() as u32, v.as_ptr(), size_of::<INPUT>() as i32) };
}

fn mouse_input(dx: i32, dy: i32, data: i32, flags: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx,
                dy,
                mouseData: data as _,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

fn key_input(scan: u16, extended: bool, up: bool) -> INPUT {
    let mut flags = KEYEVENTF_SCANCODE;
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if up {
        flags |= KEYEVENTF_KEYUP;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: 0,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// One `KEYEVENTF_UNICODE` key event for a UTF-16 unit.
fn unicode_input(unit: u16, up: bool) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: 0,
                wScan: unit,
                dwFlags: KEYEVENTF_UNICODE | if up { KEYEVENTF_KEYUP } else { 0 },
                time: 0,
                dwExtraInfo: 0,
            },
        },
    }
}

/// The INPUT sequence that types `text` (`TextInput`, cap `input.text.v1`): every UTF-16
/// unit as a Unicode key down + up (a character outside the BMP is its two
/// surrogate units in order, which the target window receives as one
/// character); a line break (`\r\n`, `\r` or `\n`) is an Enter key press and
/// a tab a Tab key press by scan code; other control characters are dropped.
pub(crate) fn text_inputs(text: &str) -> Vec<INPUT> {
    let mut v = Vec::with_capacity(text.len() * 2);
    let mut after_cr = false;
    for c in text.chars() {
        match c {
            '\n' if after_cr => {}
            '\r' | '\n' => {
                v.push(key_input(0x1C, false, false));
                v.push(key_input(0x1C, false, true));
            }
            '\t' => {
                v.push(key_input(0x0F, false, false));
                v.push(key_input(0x0F, false, true));
            }
            c if c.is_control() => {}
            c => {
                let mut units = [0u16; 2];
                for &u in c.encode_utf16(&mut units).iter() {
                    v.push(unicode_input(u, false));
                    v.push(unicode_input(u, true));
                }
            }
        }
        after_cr = c == '\r';
    }
    v
}

impl WinInput {
    pub(crate) fn new(rect: Arc<Mutex<Option<Rect>>>) -> Self {
        WinInput {
            rect,
            buttons: 0,
            keys: HashSet::new(),
            last_cursor: None,
            std_cursors: Vec::new(),
        }
    }

    fn screen_rect(&self) -> Rect {
        if let Some(r) = self.rect.lock().ok().and_then(|r| *r) {
            return r;
        }
        // SAFETY: trivial.
        unsafe {
            (
                0,
                0,
                GetSystemMetrics(SM_CXSCREEN),
                GetSystemMetrics(SM_CYSCREEN),
            )
        }
    }

    fn tap(&mut self, scan: u16, ext: bool) {
        send_inputs(&[key_input(scan, ext, false), key_input(scan, ext, true)]);
    }
}

impl HostInput for WinInput {
    fn mouse(&mut self, m: &peer::MouseEvent) {
        let (l, t, r, b) = self.screen_rect();
        let px = l + (i64::from(m.x.min(65535)) * i64::from((r - l - 1).max(0)) / 65535) as i32;
        let py = t + (i64::from(m.y.min(65535)) * i64::from((b - t - 1).max(0)) / 65535) as i32;
        // SAFETY: trivial.
        let (vx, vy, vw, vh) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN).max(2),
                GetSystemMetrics(SM_CYVIRTUALSCREEN).max(2),
            )
        };
        let ax = ((i64::from(px - vx) * 65535) / i64::from(vw - 1)) as i32;
        let ay = ((i64::from(py - vy) * 65535) / i64::from(vh - 1)) as i32;
        let mut v = vec![mouse_input(
            ax,
            ay,
            0,
            MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        )];
        let changed = m.buttons ^ self.buttons;
        for (bit, down, up, data) in [
            (1, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, 0),
            (2, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, 0),
            (4, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP, 0),
            (8, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 1),
            (16, MOUSEEVENTF_XDOWN, MOUSEEVENTF_XUP, 2),
        ] {
            if changed & bit != 0 {
                let f = if m.buttons & bit != 0 { down } else { up };
                v.push(mouse_input(0, 0, data, f));
            }
        }
        self.buttons = m.buttons & 31;
        if m.wheel != 0 {
            v.push(mouse_input(0, 0, m.wheel, MOUSEEVENTF_WHEEL));
        }
        if m.hwheel != 0 {
            v.push(mouse_input(0, 0, m.hwheel, MOUSEEVENTF_HWHEEL));
        }
        send_inputs(&v);
    }

    fn key(&mut self, k: &peer::KeyEvent) {
        let scan = (k.scancode & 0xff) as u16;
        if scan == 0 {
            return;
        }
        let (up, ext) = (k.flags & 1 != 0, k.flags & 2 != 0);
        if up {
            self.keys.remove(&(scan, ext));
        } else {
            self.keys.insert((scan, ext));
        }
        send_inputs(&[key_input(scan, ext, up)]);
    }

    fn special(&mut self, key: i32) {
        use peer::special_key::Key;
        match Key::try_from(key) {
            Ok(Key::Win) => self.tap(0x5B, true),
            Ok(Key::AltTab) => send_inputs(&[
                key_input(0x38, false, false),
                key_input(0x0F, false, false),
                key_input(0x0F, false, true),
                key_input(0x38, false, true),
            ]),
            Ok(Key::PrintScreen) => self.tap(0x37, true),
            Ok(Key::CtrlAltDel) => {
                tracing::warn!("Ctrl+Alt+Del needs the ArchDesk service (milestone M5)")
            }
            _ => {}
        }
    }

    fn text(&mut self, text: &str) {
        send_inputs(&text_inputs(text));
    }

    fn release_all(&mut self) {
        let mut v: Vec<INPUT> = self
            .keys
            .drain()
            .map(|(s, e)| key_input(s, e, true))
            .collect();
        for (bit, up, data) in [
            (1, MOUSEEVENTF_LEFTUP, 0),
            (2, MOUSEEVENTF_RIGHTUP, 0),
            (4, MOUSEEVENTF_MIDDLEUP, 0),
            (8, MOUSEEVENTF_XUP, 1),
            (16, MOUSEEVENTF_XUP, 2),
        ] {
            if self.buttons & bit != 0 {
                v.push(mouse_input(0, 0, data, up));
            }
        }
        self.buttons = 0;
        send_inputs(&v);
    }

    fn cursor(&mut self) -> Option<peer::CursorPos> {
        if self.std_cursors.is_empty() {
            for id in IDC_IDS {
                // SAFETY: loading a shared system cursor.
                let h = unsafe { LoadCursorW(std::ptr::null_mut(), id as usize as *const u16) };
                self.std_cursors.push((h as isize, id));
            }
        }
        // SAFETY: CURSORINFO with cbSize set.
        let mut ci: CURSORINFO = unsafe { std::mem::zeroed() };
        ci.cbSize = size_of::<CURSORINFO>() as u32;
        // SAFETY: valid struct.
        if unsafe { GetCursorInfo(&mut ci) } == 0 {
            return None;
        }
        let visible = ci.flags & CURSOR_SHOWING != 0;
        let id = self
            .std_cursors
            .iter()
            .find(|(h, _)| *h == ci.hCursor as isize)
            .map_or(32512, |(_, id)| *id);
        let shape = if visible { id } else { 0 };
        let (l, t, r, b) = self.screen_rect();
        let n = |p: i32, a: i32, z: i32| {
            (i64::from((p - a).clamp(0, (z - a).max(1))) * 65535 / i64::from((z - a).max(1))) as u32
        };
        let (x, y) = (n(ci.ptScreenPos.x, l, r), n(ci.ptScreenPos.y, t, b));
        // Position changes too (polled ~20 Hz): controllers that draw the
        // cursor themselves (Android touchpad mode) follow the host's mouse.
        let cur = (shape, visible, x, y);
        if self.last_cursor == Some(cur) {
            return None;
        }
        self.last_cursor = Some(cur);
        Some(peer::CursorPos {
            x,
            y,
            visible,
            shape_id: shape,
        })
    }
}

// ------------------------------------------------------------------ viewer

/// Frames decoded and shown by the viewer (diagnostics for the CLI).
pub static FRAMES_SHOWN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

// ----------------------------------------------------------------- consent

/// Asks the local user (custom dialog, [`crate::ui::consent`]): Allow /
/// Decline + "Always allow this device"; no answer within `timeout` = deny.
pub fn ask_consent(peer: u32, timeout: Duration) -> archdesk_session::ConsentAnswer {
    let who = DeviceId::from_u32(peer).map_or_else(|_| peer.to_string(), |d| d.to_string());
    crate::ui::consent::ask(&who, timeout)
}

// -------------------------------------------------------------- start helpers

/// Binds the session's UDP socket and learns the srflx candidate from the server.
pub fn endpoint(server: &str, relay: Option<&RelayInfo>) -> Result<Endpoint, String> {
    let rv = relay_udp_addr(relay.map_or("", |r| r.udp_addr.as_str()), server);
    let port2 = relay.map_or(0, |r| u16::try_from(r.probe_port).unwrap_or(0));
    let rv = rv.map(|a| archdesk_session::net::Rendezvous::new(a, port2));
    let mut ep = Endpoint::bind_with(rv, true).map_err(|e| format!("UDP socket: {e}"))?;
    // Every session: the interfaces as they are NOW (Wi-Fi switch, hotspot,
    // VPN on/off). Physical LAN adapters first; virtual / VPN ones dropped.
    ep.apply_interfaces(&crate::net_win::local_interfaces());
    tracing::info!(candidates = ?ep.candidates, lan = ?ep.lan_ips, "session candidates");
    Ok(ep)
}

/// Candidates sent through signaling: none when `[network] p2p = off`.
pub fn advertised(ep: &Endpoint, opts: &SessionOpts) -> Vec<Candidate> {
    if opts.p2p { ep.to_proto() } else { Vec::new() }
}

pub fn relay_params(server: &str, relay: Option<&RelayInfo>, side: u8) -> Option<RelayParams> {
    RelayParams::from_info(server, relay, side)
}

/// Helpers that live while a session is active: clipboard sync (both roles),
/// tray indicator with chat and permissions (host).
#[derive(Default)]
struct Live {
    clip: Option<crate::clipboard_win::ClipSync>,
    tray: Option<crate::host_tray::Tray>,
}

/// What a host session shares, for its tray indicator.
struct HostLive {
    policy: Arc<HostPolicy>,
    audio: Arc<AudioPolicy>,
    /// `[permissions]` input / chat are not "deny".
    input: bool,
    chat: bool,
}

/// Wraps the status/event callbacks of `cfg` to run [`Live`]; returns the
/// cell that must receive the session handle once started.
fn live_session(
    cfg: &mut Config,
    peer: DeviceId,
    clip: archdesk_session::xfer::ClipSettings,
    host_live: Option<HostLive>,
) -> Arc<Mutex<Option<Handle>>> {
    let handle_cell: Arc<Mutex<Option<Handle>>> = Arc::default();
    let live: Arc<Mutex<Live>> = Arc::default();
    let user_cb = Arc::clone(&cfg.on_status);
    let (hc, l2) = (Arc::clone(&handle_cell), Arc::clone(&live));
    let host = host_live.is_some();
    let chat = host_live.as_ref().is_some_and(|h| h.chat);
    cfg.on_status = Arc::new(move |st: Status| {
        match &st {
            Status::Active { .. } => {
                let mut l = l2.lock().unwrap_or_else(|e| e.into_inner());
                if l.clip.is_none()
                    && let Some(h) = hc.lock().ok().and_then(|h| h.clone())
                {
                    if clip.send || clip.receive {
                        l.clip = Some(crate::clipboard_win::start(Box::new(h.clone()), clip));
                    }
                    if let Some(p) = &host_live {
                        l.tray = Some(crate::host_tray::start(
                            peer.to_string(),
                            h,
                            Arc::clone(&p.policy),
                            Arc::clone(&p.audio),
                            p.input,
                        ));
                    }
                }
            }
            Status::Ended(why) => {
                let mut l = l2.lock().unwrap_or_else(|e| e.into_inner());
                l.clip = None;
                if let Some(t) = l.tray.take() {
                    t.end(why);
                }
            }
            _ => {}
        }
        user_cb(st);
    });
    let l3 = Arc::clone(&live);
    let user_ev = cfg.on_event.clone();
    cfg.on_event = Some(Arc::new(move |e: SessionEvent| {
        {
            let l = l3.lock().unwrap_or_else(|e| e.into_inner());
            match &e {
                SessionEvent::Files(archdesk_session::xfer::FilesEvent::ClipOffered {
                    seq,
                    kinds,
                    ..
                }) => {
                    if let Some(c) = &l.clip {
                        c.on_offer(*seq, kinds.clone());
                    }
                }
                SessionEvent::Chat { text, .. } if chat => {
                    if let Some(t) = &l.tray {
                        t.chat(text);
                    }
                }
                SessionEvent::ChatTyping if chat => {
                    if let Some(t) = &l.tray {
                        t.typing();
                    }
                }
                SessionEvent::Audio(a) if host => {
                    if let Some(t) = &l.tray {
                        t.audio(a);
                    }
                }
                _ => {}
            }
        }
        if let Some(u) = &user_ev {
            u(e);
        }
    }));
    handle_cell
}

#[allow(clippy::too_many_arguments)]
pub fn start_controller(
    server: &str,
    ident: &Identity,
    target: DeviceId,
    password: &str,
    ep: Endpoint,
    session_token: Vec<u8>,
    relay: Option<&RelayInfo>,
    remote: &[Candidate],
    opts: &SessionOpts,
    on_status: Arc<dyn Fn(Status) + Send + Sync>,
) -> Handle {
    let mut cfg = Config {
        role: Role::Controller,
        session_token,
        static_secret: ident.x25519_secret(),
        password: password.to_owned(),
        peer_id: target.get(),
        remote_candidates: parse_candidates(remote),
        relay: relay_params(server, relay, archdesk_proto::relay::SIDE_CONTROLLER),
        ws_connect: Some(ws_connect()),
        force_path: opts.force_path,
        start_kbps: opts.kbps.min(4000),
        max_kbps: opts.kbps,
        fps: opts.fps,
        adaptive: opts.adaptive,
        on_status,
        trust: None,
        on_event: None,
        host_policy: None,
        clip: opts.clip,
        bulk_kbps: opts.bulk_kbps,
        resume_grace: opts.resume_grace,
        host_key: crate::host_keys::pinned(target),
        misbehave: Default::default(),
        p2p: opts.p2p,
        audio: opts.audio_opts(),
        audio_policy: None,
    };
    transport_events(&mut cfg, opts);
    let token = cfg.session_token.clone();
    // H2: pin the host key after the first password-proven session; a
    // changed key stopped the session: warn, and forget it only on request.
    let prev = cfg.on_event.take();
    cfg.on_event = Some(Arc::new(move |e: SessionEvent| {
        match &e {
            SessionEvent::HostKeyLearned(k) => crate::host_keys::learn(target, k),
            SessionEvent::RelayDown { node_id } => {
                crate::relay_nodes::request_realloc(token.clone(), *node_id);
            }
            SessionEvent::HostKeyChanged { .. } => {
                crate::host_keys::mark_changed(target);
                let _ = std::thread::Builder::new()
                    .name("host-key".into())
                    .spawn(move || {
                        if crate::ui::dialog::confirm(
                            std::ptr::null_mut(),
                            &trf(S::HostKeyChanged, &[&target.to_string()]),
                        ) {
                            crate::host_keys::forget(target);
                        }
                    });
            }
            _ => {}
        }
        if let Some(p) = &prev {
            p(e);
        }
    }));
    let cell = live_session(&mut cfg, target, opts.clip, None);
    let (kbps, fps, sound) = (opts.kbps, opts.fps, opts.audio.receive_speaker);
    let viewer: archdesk_session::ViewerFactory = Box::new(move || {
        crate::session_ui::WinViewer::new(target, kbps, fps, sound)
            .map(|v| Box::new(v) as Box<dyn Viewer>)
    });
    let h = archdesk_session::start(ep, cfg, RoleParts::Controller { viewer });
    if let Ok(mut c) = cell.lock() {
        *c = Some(h.clone());
    }
    h
}

/// Host question "allow file transfer?" (topmost Yes/No; no answer in 30 s = no).
fn ask_files(peer: DeviceId) -> bool {
    // Themed topmost dialog (follows the app theme); default No.
    crate::ui::dialog::confirm(
        std::ptr::null_mut(),
        &trf(S::AskFiles, &[&peer.to_string()]),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn start_host(
    server: &str,
    ident: &Identity,
    from: DeviceId,
    password: &str,
    ep: Endpoint,
    session_token: Vec<u8>,
    relay: Option<&RelayInfo>,
    remote: &[Candidate],
    opts: &SessionOpts,
    on_status: Arc<dyn Fn(Status) + Send + Sync>,
    trust: Option<Arc<dyn archdesk_session::TrustStore>>,
) -> Handle {
    let rect: Arc<Mutex<Option<Rect>>> = Arc::default();
    let r2 = Arc::clone(&rect);
    let o = opts.clone();
    let media: archdesk_session::MediaFactory = Box::new(move || {
        let v = HostVideo::open(0, o.codec, o.encoder, o.fps, o.kbps, o.max_height)
            .map_err(|e| e.to_string())?;
        tracing::info!(
            encoder = v.encoder_name(),
            backend = v.backend(),
            "host capture started"
        );
        if let Ok(mut r) = r2.lock() {
            *r = Some(v.desktop_rect());
        }
        let r2 = Arc::clone(&r2);
        Ok(Box::new(WinHostMedia(v, r2)) as Box<dyn HostMedia>)
    });
    // The ID comes from the server: the rights of a trusted device are
    // given only once its key and password are proven (`AutoAccepted`).
    let mut policy = HostPolicy::new(false, PathPolicy::system_default());
    apply_permissions(&policy, &opts.perms, false);
    policy.ask = Some(Box::new(move |_| ask_files(from)));
    policy.places = Some(Box::new(|| {
        crate::places::known_places(std::ptr::null_mut())
    }));
    policy.drive_info = Some(Box::new(crate::places::drive_info));
    let policy = Arc::new(policy);
    let audio_policy = opts.audio_policy();
    let on_status: Arc<dyn Fn(Status) + Send + Sync> = {
        let (p, perms) = (Arc::clone(&policy), opts.perms.clone());
        Arc::new(move |st| {
            if st == Status::AutoAccepted {
                apply_permissions(&p, &perms, true);
            }
            on_status(st);
        })
    };
    let mut cfg = Config {
        role: Role::Host,
        session_token,
        static_secret: ident.x25519_secret(),
        password: password.to_owned(),
        peer_id: from.get(),
        remote_candidates: parse_candidates(remote),
        relay: relay_params(server, relay, archdesk_proto::relay::SIDE_HOST),
        ws_connect: Some(ws_connect()),
        force_path: opts.force_path,
        start_kbps: opts.kbps.min(4000),
        max_kbps: opts.kbps,
        fps: opts.fps,
        adaptive: opts.adaptive,
        on_status,
        trust,
        on_event: None,
        host_policy: Some(Arc::clone(&policy)),
        clip: opts.clip,
        bulk_kbps: opts.bulk_kbps,
        resume_grace: opts.resume_grace,
        host_key: Vec::new(),
        misbehave: Default::default(),
        p2p: opts.p2p,
        audio: opts.audio_opts(),
        audio_policy: Some(Arc::clone(&audio_policy)),
    };
    transport_events(&mut cfg, opts);
    let input = perm(&opts.perms.input) != Perm::Deny;
    let live = HostLive {
        policy,
        audio: audio_policy,
        input,
        chat: perm(&opts.perms.chat) != Perm::Deny,
    };
    let cell = live_session(&mut cfg, from, opts.clip, Some(live));
    let h = archdesk_session::start(
        ep,
        cfg,
        RoleParts::Host {
            media,
            input: Box::new(WinInput::new(rect)),
            consent: Box::new(ask_consent),
        },
    );
    if !input {
        h.send(archdesk_session::Command::AllowInput(false));
    }
    if let Ok(mut c) = cell.lock() {
        *c = Some(h.clone());
    }
    h
}

#[cfg(test)]
mod text_input_tests {
    use super::*;

    /// (unit or scan code, flags) of each key event, without injecting.
    fn events(t: &str) -> Vec<(u16, u32)> {
        text_inputs(t)
            .iter()
            .map(|i| {
                assert_eq!(i.r#type, INPUT_KEYBOARD);
                // SAFETY: keyboard inputs only (checked above).
                let k = unsafe { i.Anonymous.ki };
                assert_eq!(k.wVk, 0);
                (k.wScan, k.dwFlags)
            })
            .collect()
    }

    const DOWN: u32 = KEYEVENTF_UNICODE;
    const UP: u32 = KEYEVENTF_UNICODE | KEYEVENTF_KEYUP;

    #[test]
    fn cyrillic_is_unicode_down_up_per_char() {
        assert_eq!(
            events("Пр"),
            vec![(0x41F, DOWN), (0x41F, UP), (0x440, DOWN), (0x440, UP)]
        );
    }

    #[test]
    fn astral_characters_go_as_surrogate_pairs() {
        // U+1F44B WAVING HAND = D83D DC4B.
        assert_eq!(
            events("👋"),
            vec![(0xD83D, DOWN), (0xD83D, UP), (0xDC4B, DOWN), (0xDC4B, UP)]
        );
    }

    #[test]
    fn line_breaks_and_tabs_are_keys_controls_dropped() {
        let enter = [
            (0x1C, KEYEVENTF_SCANCODE),
            (0x1C, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP),
        ];
        let tab = [
            (0x0F, KEYEVENTF_SCANCODE),
            (0x0F, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP),
        ];
        let a = [(u16::from(b'a'), DOWN), (u16::from(b'a'), UP)];
        let mut want = Vec::new();
        want.extend_from_slice(&a);
        want.extend_from_slice(&enter);
        want.extend_from_slice(&enter);
        want.extend_from_slice(&tab);
        want.extend_from_slice(&enter);
        want.extend_from_slice(&a);
        // "\r\n" is one Enter, "\n" another, "\x07" (bell) is dropped.
        assert_eq!(events("a\r\n\n\t\r\x07a"), want);
        assert!(events("").is_empty());
    }

    /// `[permissions]` hold in attended sessions; a trusted device gets more
    /// only once it has proven itself.
    #[test]
    fn permissions_apply_to_attended_sessions() {
        use std::sync::atomic::Ordering::Relaxed;
        let p = HostPolicy::new(false, PathPolicy::default());
        let state = |files: &str, clip: &str, trusted| {
            let perms = archdesk_config::config::Permissions {
                files: files.into(),
                clipboard: clip.into(),
                ..Default::default()
            };
            apply_permissions(&p, &perms, trusted);
            (
                p.files.load(Relaxed),
                p.clipboard_text.load(Relaxed),
                p.clipboard_rich.load(Relaxed),
            )
        };
        assert_eq!(state("ask", "ask", false), (1, true, false));
        assert_eq!(state("ask", "ask", true), (2, true, true));
        assert_eq!(state("allow", "allow", false), (2, true, true));
        for trusted in [false, true] {
            assert_eq!(state("deny", " Deny ", trusted), (0, false, false));
        }
    }

    /// Only the same device replaces a session, and only a silent one.
    #[test]
    fn a_failed_login_gives_the_silent_session_its_place_back() {
        let mut s = Slots::default();
        s.begin(1);
        s.begin(2);
        assert_eq!(s.iter().copied().collect::<Vec<_>>(), [2, 1]);
        s.settle(|t| *t == 2); // wrong password
        assert_eq!((s.now, s.before), (Some(1), None));
        s.begin(3);
        s.settle(|t| *t == 1); // accepted: the old one was closed
        assert_eq!((s.now, s.before), (Some(3), None));
        s.begin(4);
        s.settle(|_| true);
        assert_eq!((s.now, s.before), (None, None));
    }

    /// Only the same device replaces a session, and only a silent one.
    #[test]
    fn a_silent_session_gives_way_to_the_same_pc() {
        let l = Link::default();
        assert!(l.busy_for(true) && l.busy_for(false));
        l.on_status(&Status::Reconnecting);
        assert!(!l.busy_for(true) && l.busy_for(false));
        l.on_status(&Status::Authenticating);
        assert!(l.busy_for(true), "it came back");
        l.on_status(&Status::Ended("closed".into()));
        assert!(!l.busy_for(true) && !l.busy_for(false));
    }
}
