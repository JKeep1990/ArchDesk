//! ArchDesk Android core: the shared signaling logic
//! (`archdesk-signal`) over a rustls/tungstenite transport, the session
//! engine (`archdesk-session`) as a controller, and a small UniFFI API for
//! the Kotlin app (`apps/android`).
//!
//! Seams to Kotlin:
//! * [`IdentityStore`]: the identity blob (device keys + ID), kept by the app
//!   in private storage wrapped with an Android Keystore AES-GCM key.
//! * [`SessionListener`]: state, statistics, H.264 Annex-B access units (for
//!   MediaCodec), cursor position, the host key to pin, host capabilities,
//!   monitors, clipboard text and chat.
//! * [`RemoteSession`]: input (mouse, clicks, keys, text, special keys),
//!   quality, monitor, clipboard, chat and disconnect.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use archdesk_proto::DeviceId;
use archdesk_proto::peer::{self, PeerMessage, peer_message::Body as Pb};
use archdesk_session::net::{Rendezvous, parse_candidates, relay_udp_addr};
use archdesk_session::session::RelayParams;
use archdesk_session::video::Frame;
use archdesk_session::xfer::{ClipData, ClipSettings, ClipSnapshot, FilesCmd, FilesEvent};
use archdesk_session::{
    AudioOpts, Command, Config, Endpoint, Handle, RESUME_GRACE, Role, RoleParts, SessionEvent,
    Status, Viewer, WsConnect, WsLink,
};
use archdesk_signal::{Client, Companion, Hooks, LoginIdentity, Signal};
use ed25519_dalek::SigningKey;

mod logcat;
pub mod transport;

uniffi::setup_scaffolding!();

// ---------------------------------------------------------------- errors

#[derive(Debug, uniffi::Error)]
pub enum MobileError {
    Failed { msg: String },
}

impl std::fmt::Display for MobileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MobileError::Failed { msg } => f.write_str(msg),
        }
    }
}

impl From<String> for MobileError {
    fn from(msg: String) -> Self {
        MobileError::Failed { msg }
    }
}

// -------------------------------------------------------------- identity

/// Persistent storage of the identity blob (Kotlin: Keystore-wrapped file).
#[uniffi::export(with_foreign)]
pub trait IdentityStore: Send + Sync {
    /// The stored blob, or `None` when there is none yet.
    fn load(&self) -> Option<Vec<u8>>;
    /// Stores the blob; false on failure.
    fn save(&self, blob: Vec<u8>) -> bool;
}

const BLOB_MAGIC: &[u8; 4] = b"ADM1";
const BLOB_LEN: usize = 4 + 32 + 32 + 4;

/// Device keys (Ed25519 identity, X25519 Noise static) and the issued ID,
/// like the PC's `identity.bin` (but its own ID).
struct MobileIdentity {
    signing: SigningKey,
    x_secret: [u8; 32],
    device_id: Option<DeviceId>,
    store: Arc<dyn IdentityStore>,
}

impl MobileIdentity {
    fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(BLOB_LEN);
        b.extend_from_slice(BLOB_MAGIC);
        b.extend_from_slice(&self.signing.to_bytes());
        b.extend_from_slice(&self.x_secret);
        b.extend_from_slice(&self.device_id.map_or(0, |d| d.get()).to_le_bytes());
        b
    }

    fn decode(b: &[u8], store: Arc<dyn IdentityStore>) -> Result<Self, String> {
        if b.len() != BLOB_LEN || &b[..4] != BLOB_MAGIC {
            return Err("the stored identity is damaged".into());
        }
        let seed: [u8; 32] = b[4..36].try_into().map_err(|_| "bad key")?;
        let x_secret: [u8; 32] = b[36..68].try_into().map_err(|_| "bad key")?;
        let id = u32::from_le_bytes(b[68..72].try_into().map_err(|_| "bad id")?);
        Ok(MobileIdentity {
            signing: SigningKey::from_bytes(&seed),
            x_secret,
            device_id: (id != 0).then(|| DeviceId::from_u32(id).ok()).flatten(),
            store,
        })
    }

    fn load_or_create(store: Arc<dyn IdentityStore>) -> Result<Self, String> {
        if let Some(b) = store.load() {
            return Self::decode(&b, store);
        }
        let (mut s, mut x) = ([0u8; 32], [0u8; 32]);
        getrandom::fill(&mut s).map_err(|e| e.to_string())?;
        getrandom::fill(&mut x).map_err(|e| e.to_string())?;
        let i = MobileIdentity {
            signing: SigningKey::from_bytes(&s),
            x_secret: x,
            device_id: None,
            store,
        };
        i.save()?;
        tracing::info!("new device identity created");
        Ok(i)
    }
}

impl LoginIdentity for MobileIdentity {
    fn signing(&self) -> &SigningKey {
        &self.signing
    }
    fn x25519_pub(&self) -> [u8; 32] {
        x25519_dalek::x25519(self.x_secret, x25519_dalek::X25519_BASEPOINT_BYTES)
    }
    fn companion(&self) -> Option<Companion> {
        None
    }
    fn device_id(&self) -> Option<DeviceId> {
        self.device_id
    }
    fn set_device_id(&mut self, id: Option<DeviceId>) {
        self.device_id = id;
    }
    fn save(&self) -> Result<(), String> {
        if self.store.save(self.encode()) {
            Ok(())
        } else {
            Err("cannot store the identity".into())
        }
    }
}

struct MobileHooks {
    app_version: String,
}

impl Hooks for MobileHooks {
    fn client_ver(&self) -> String {
        format!("android-{}", self.app_version)
    }
    // No hardware hint (unverified tier on the server) and no
    // relay-node measurements (the server picks by its own numbers).
}

// -------------------------------------------------------------- listener

/// Session events for the app; called on Rust threads (the viewer thread for
/// video, the session thread for state).
#[uniffi::export(with_foreign)]
pub trait SessionListener: Send + Sync {
    /// `connecting` | `authenticating` | `waiting_consent` | `connected` |
    /// `reconnecting` | `view_only` | `first_frame`; final: `ended` |
    /// `host_key_changed` (the pinned key does not match).
    fn on_state(&self, state: String, detail: String);
    /// Once a second while active.
    fn on_stats(&self, path: String, rtt_ms: u32, kbps: u32, fps: u32, dropped: u32);
    /// `codec` 1 = H.264, 2 = tile (not decoded on Android yet).
    fn on_video_config(&self, codec: u32, width: u32, height: u32, fps: u32);
    /// One H.264 Annex-B access unit.
    fn on_frame(&self, data: Vec<u8>, key: bool, frame_id: u32);
    /// Host cursor, `0..65535` over the shared screen.
    fn on_cursor(&self, x: u32, y: u32, visible: bool);
    /// The host proved the password: pin this key for its ID.
    fn on_host_key(&self, key: Vec<u8>);
    /// The host's capabilities (`input.text.v1`, `clipboard.v1`, ...).
    fn on_caps(&self, caps: Vec<String>);
    /// The host's monitors (for the monitor switcher).
    fn on_screens(&self, screens: Vec<ScreenInfo>);
    /// The host's clipboard text changed (only when the host shares it).
    fn on_clipboard(&self, text: String);
    /// A chat message from the host (`typing` = "is typing", text empty).
    fn on_chat(&self, text: String, typing: bool);
}

/// One host monitor (`peer::Screen`).
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct ScreenInfo {
    pub index: u32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    pub name: String,
}

/// How long a kept signaling connection may take to answer before it is replaced.
const ALIVE_TIMEOUT: Duration = Duration::from_secs(3);

/// Largest clipboard text taken from or given to the host.
pub const CLIP_MAX_BYTES: u64 = 1024 * 1024;

// ------------------------------------------------------------------ core

#[derive(uniffi::Object)]
pub struct Core {
    server: String,
    client: Client,
    allow_insecure: bool,
    ident: Mutex<MobileIdentity>,
    signal: Mutex<Option<Signal>>,
}

#[derive(uniffi::Record)]
pub struct LoginInfo {
    pub device_id: String,
    pub registered_ms: u64,
    pub login_ms: u64,
}

fn now_ms(t: Instant) -> u64 {
    t.elapsed().as_millis() as u64
}

#[uniffi::export]
impl Core {
    /// `server`: `wss://host/archdesk/ws`; `allow_insecure`: plain ws:// to
    /// any host (debug builds, emulator -> 10.0.2.2); `app_version`: the
    /// APK's versionName, reported to the server.
    #[uniffi::constructor]
    pub fn new(
        server: String,
        allow_insecure: bool,
        app_version: String,
        store: Arc<dyn IdentityStore>,
    ) -> Result<Arc<Core>, MobileError> {
        logcat::init();
        transport::parse_url(&server, allow_insecure)?;
        let ident = MobileIdentity::load_or_create(store)?;
        Ok(Arc::new(Core {
            server,
            client: Client {
                transport: Arc::new(transport::NetTransport { allow_insecure }),
                hooks: Arc::new(MobileHooks { app_version }),
            },
            allow_insecure,
            ident: Mutex::new(ident),
            signal: Mutex::new(None),
        }))
    }

    /// The issued ID (`123 456 789`), if registered.
    pub fn device_id(&self) -> Option<String> {
        self.lock_ident().device_id.map(|d| d.to_string())
    }

    /// This device's Noise static public key (hex): what a PC pins in
    /// `[[security.trusted]] key` (like `ArchDesk.exe --show-identity`).
    pub fn static_key_hex(&self) -> String {
        self.lock_ident()
            .x25519_pub()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// Registers (proof of work, once) and logs in; keeps the connection. A
    /// kept one is checked first: after the background or a network change it
    /// is often dead without TCP having noticed.
    pub fn login(&self) -> Result<LoginInfo, MobileError> {
        let mut sg = self.signal.lock().unwrap_or_else(|e| e.into_inner());
        let mut ident = self.lock_ident();
        let t = Instant::now();
        let fresh = ident.device_id.is_none();
        let id = archdesk_signal::ensure_registered(&self.client, &self.server, &mut *ident)?;
        let registered_ms = if fresh { now_ms(t) } else { 0 };
        let t = Instant::now();
        if sg.as_ref().is_none_or(|s| !s.check_alive(ALIVE_TIMEOUT)) {
            *sg = None;
            *sg = Some(archdesk_signal::login_with(
                &self.client,
                &self.server,
                &mut *ident,
                None,
            )?);
        }
        let info = LoginInfo {
            device_id: id.to_string(),
            registered_ms,
            login_ms: now_ms(t),
        };
        tracing::info!(
            id = %info.device_id,
            registered_ms,
            login_ms = info.login_ms,
            "online"
        );
        Ok(info)
    }

    /// Leaves the server (the ID stays); the next login or connect returns.
    pub fn logout(&self) {
        let old = self.signal.lock().unwrap_or_else(|e| e.into_inner()).take();
        // Waits for its threads, without the lock.
        drop(old);
    }

    /// Connects to `id` as a controller (blocking: signaling + session
    /// start; the session runs on Rust threads afterwards).
    pub fn connect(
        &self,
        id: String,
        password: String,
        host_key: Vec<u8>,
        listener: Arc<dyn SessionListener>,
    ) -> Result<Arc<RemoteSession>, MobileError> {
        let t0 = Instant::now();
        let target: DeviceId = id
            .parse()
            .map_err(|e: archdesk_proto::device_id::DeviceIdError| e.to_string())?;
        if password.is_empty() {
            return Err("enter the password shown on the remote PC"
                .to_string()
                .into());
        }
        listener.on_state("connecting".into(), "signaling".into());
        self.login()?;
        let login_ms = now_ms(t0);
        let sg = self.signal.lock().unwrap_or_else(|e| e.into_inner());
        let s = sg.as_ref().ok_or_else(|| "not logged in".to_string())?;
        let (x_pub, x_secret) = {
            let i = self.lock_ident();
            (i.x25519_pub(), i.x_secret)
        };
        let ep = endpoint(&self.server)?;
        let out = archdesk_signal::connect_to(
            s,
            target,
            x_pub.to_vec(),
            ep.to_proto(),
            Duration::from_secs(30),
        )?;
        let signal_ms = now_ms(t0);
        tracing::info!(
            ms = out.setup.as_millis() as u64,
            candidates = out.remote_candidates.len(),
            relay = out.relay.is_some(),
            "signaling done"
        );
        let input = Arc::new(InputQueue::default());
        let marks = Arc::new(Marks {
            t0,
            login_ms,
            signal_ms,
            active_ms: Mutex::new(None),
        });
        let (l1, l2, m1) = (
            Arc::clone(&listener),
            Arc::clone(&listener),
            Arc::clone(&marks),
        );
        let active_seen = AtomicBool::new(false);
        // The session handle, for clipboard requests from the event callback.
        let handle_slot: Arc<Mutex<Option<Handle>>> = Arc::new(Mutex::new(None));
        let (hs, l3) = (Arc::clone(&handle_slot), Arc::clone(&listener));
        let allow = self.allow_insecure;
        let ws_connect: WsConnect = Arc::new(move |url: &str| {
            transport::Ws::connect(url, allow)
                .map(|w| Arc::new(w) as Arc<dyn WsLink>)
                .map_err(|e| e.to_string())
        });
        let cfg = Config {
            role: Role::Controller,
            session_token: out.session_token,
            static_secret: x_secret,
            password,
            peer_id: target.get(),
            remote_candidates: parse_candidates(&out.remote_candidates),
            relay: RelayParams::from_info(
                &self.server,
                out.relay.as_ref(),
                archdesk_proto::relay::SIDE_CONTROLLER,
            ),
            ws_connect: Some(ws_connect),
            force_path: None,
            start_kbps: 4000,
            max_kbps: 8000,
            fps: 30,
            adaptive: true,
            on_status: Arc::new(move |st: Status| match st {
                Status::Connecting => l1.on_state("connecting".into(), "tunnel".into()),
                Status::Authenticating => l1.on_state("authenticating".into(), String::new()),
                Status::WaitingConsent => l1.on_state("waiting_consent".into(), String::new()),
                Status::AutoAccepted => {}
                Status::Reconnecting => l1.on_state("reconnecting".into(), String::new()),
                Status::Ended(why) => l1.on_state("ended".into(), why),
                Status::Active {
                    path,
                    rtt_ms,
                    kbps,
                    fps,
                    dropped,
                    ..
                } => {
                    if !active_seen.swap(true, Ordering::Relaxed) {
                        let ms = now_ms(m1.t0);
                        *m1.active_ms.lock().unwrap_or_else(|e| e.into_inner()) = Some(ms);
                        tracing::info!(ms, path = path.as_str(), "session active");
                        l1.on_state("connected".into(), path.as_str().into());
                    }
                    l1.on_stats(path.as_str().into(), rtt_ms, kbps, fps, dropped);
                }
            }),
            trust: None,
            on_event: Some(Arc::new(move |e: SessionEvent| match e {
                SessionEvent::HostKeyLearned(k) => l2.on_host_key(k),
                SessionEvent::HostKeyChanged { .. } => l2.on_state(
                    "host_key_changed".into(),
                    "the remote PC presented a different key than before; session stopped".into(),
                ),
                SessionEvent::Transport(r) => {
                    tracing::info!(path = r.path.as_str(), fail = %r.fail, "transport")
                }
                SessionEvent::PeerCaps(c) => l2.on_caps(c),
                SessionEvent::ViewOnlyGranted => l2.on_state("view_only".into(), String::new()),
                SessionEvent::Chat { text, .. } => l2.on_chat(text, false),
                SessionEvent::ChatTyping => l2.on_chat(String::new(), true),
                SessionEvent::Files(FilesEvent::ClipOffered { seq, kinds, .. })
                    if kinds.contains(&(peer::ClipKind::ClipText as i32)) =>
                {
                    let h = hs.lock().unwrap_or_else(|e| e.into_inner()).clone();
                    if let Some(h) = h {
                        fetch_clip_text(h, seq, Arc::clone(&l3));
                    }
                }
                _ => {}
            })),
            host_policy: None,
            // Text only: the app offers/reads text; the host decides what it shares.
            clip: ClipSettings {
                send: true,
                receive: true,
                max_bytes: CLIP_MAX_BYTES,
            },
            bulk_kbps: 0,
            p2p: true,
            audio: AudioOpts::default(),
            audio_policy: None,
            resume_grace: RESUME_GRACE,
            host_key,
            misbehave: Default::default(),
        };
        let (vl, vi, vm) = (
            Arc::clone(&listener),
            Arc::clone(&input),
            Arc::clone(&marks),
        );
        let viewer: archdesk_session::ViewerFactory = Box::new(move || {
            Ok(Box::new(AndroidViewer {
                l: vl,
                input: vi,
                marks: vm,
                frames: 0,
            }) as Box<dyn Viewer>)
        });
        let handle = archdesk_session::start(ep, cfg, RoleParts::Controller { viewer });
        *handle_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle.clone());
        Ok(Arc::new(RemoteSession { handle, input }))
    }
}

impl Core {
    fn lock_ident(&self) -> std::sync::MutexGuard<'_, MobileIdentity> {
        self.ident.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Asks the host for clipboard offer `seq` as text (on a helper thread: the
/// reply comes from the session thread) and hands it to the app.
fn fetch_clip_text(h: Handle, seq: u64, l: Arc<dyn SessionListener>) {
    let (tx, rx) = mpsc::channel();
    h.send(Command::Files(FilesCmd::ClipPaste {
        seq,
        kind: peer::ClipKind::ClipText as i32,
        temp_dir: std::env::temp_dir(),
        reply: tx,
    }));
    let _ = std::thread::Builder::new()
        .name("clip-in".into())
        .spawn(move || {
            if let Ok(Some(ClipData::Text(t))) = rx.recv_timeout(Duration::from_secs(20)) {
                l.on_clipboard(t);
            }
        });
}

/// The session's UDP socket; srflx learned from the server (like the PC).
fn endpoint(server: &str) -> Result<Endpoint, String> {
    let rv = relay_udp_addr("", server).map(|a| Rendezvous::new(a, 0));
    let ep = Endpoint::bind_with(rv, true).map_err(|e| format!("UDP socket: {e}"))?;
    tracing::info!(candidates = ?ep.candidates, "session candidates");
    Ok(ep)
}

// ---------------------------------------------------------------- viewer

#[derive(Default)]
struct InputQueue {
    msgs: Mutex<Vec<PeerMessage>>,
    closed: AtomicBool,
}

impl InputQueue {
    /// Moves that wait to be sent collapse into the newest one: only where
    /// the cursor ends up matters. Buttons, the wheel and keys keep their order.
    fn push(&self, b: Pb) {
        let mut q = self.msgs.lock().unwrap_or_else(|e| e.into_inner());
        if let Pb::MouseEvent(new) = &b
            && new.wheel == 0
            && new.hwheel == 0
            && let [.., before, last] = q.as_mut_slice()
            && let (Some(Pb::MouseEvent(p)), Some(Pb::MouseEvent(l))) =
                (&before.body, &mut last.body)
            && p.buttons == new.buttons
            && l.buttons == new.buttons
            && l.wheel == 0
            && l.hwheel == 0
        {
            *l = *new;
            return;
        }
        q.push(PeerMessage { body: Some(b) });
    }
}

/// Connect timeline (ms since `connect` was called).
struct Marks {
    t0: Instant,
    login_ms: u64,
    signal_ms: u64,
    active_ms: Mutex<Option<u64>>,
}

struct AndroidViewer {
    l: Arc<dyn SessionListener>,
    input: Arc<InputQueue>,
    marks: Arc<Marks>,
    frames: u64,
}

impl Viewer for AndroidViewer {
    fn configure(&mut self, c: &peer::VideoConfig) -> Result<(), String> {
        tracing::info!(
            codec = c.codec,
            w = c.width,
            h = c.height,
            fps = c.fps,
            "video config"
        );
        self.l
            .on_video_config(c.codec as u32, c.width, c.height, c.fps);
        Ok(())
    }

    fn frame(&mut self, f: &Frame) -> Result<(), String> {
        if self.frames == 0 {
            let m = &self.marks;
            let first = now_ms(m.t0);
            let active = m.active_ms.lock().map_or(None, |a| *a).unwrap_or(0);
            let detail = format!(
                "login {} ms, signaling {} ms, session active {} ms, first frame {} ms (key {}, {} bytes)",
                m.login_ms,
                m.signal_ms,
                active,
                first,
                f.key,
                f.data.len()
            );
            tracing::info!("{detail}");
            self.l.on_state("first_frame".into(), detail);
        }
        self.frames += 1;
        self.l.on_frame(f.data.clone(), f.key, f.id);
        Ok(())
    }

    fn pump(&mut self) -> Option<Vec<PeerMessage>> {
        if self.input.closed.load(Ordering::Relaxed) {
            return None;
        }
        Some(std::mem::take(
            &mut *self.input.msgs.lock().unwrap_or_else(|e| e.into_inner()),
        ))
    }

    fn set_cursor(&mut self, _shape: u64) {}

    fn cursor_pos(&mut self, c: &peer::CursorPos) {
        self.l.on_cursor(c.x, c.y, c.visible);
    }

    fn screens(&mut self, s: &[peer::Screen]) {
        self.l.on_screens(
            s.iter()
                .map(|s| ScreenInfo {
                    index: s.index,
                    width: s.width,
                    height: s.height,
                    primary: s.primary,
                    name: s.name.clone(),
                })
                .collect(),
        );
    }

    fn set_status(&mut self, _text: &str) {}

    /// Reported through `on_status` already.
    fn session_state(&mut self, _s: &Status) {}
}

// --------------------------------------------------------------- session

#[derive(uniffi::Object)]
pub struct RemoteSession {
    handle: Handle,
    input: Arc<InputQueue>,
}

/// Bit 0 left, 1 right, 2 middle (`MouseEvent.buttons`).
pub const BUTTON_LEFT: u32 = 1;

/// Quality presets of the desktop toolbar: (kbit/s, adaptive, scale %).
/// 0 Auto, 1 Speed, 2 Balance, 3 Quality (same numbers as `session_ui::preset`).
pub fn quality_preset(preset: u32) -> (u32, bool, u32) {
    match preset {
        1 => (1500, true, 75),
        2 => (4000, true, 100),
        3 => (10_000, true, 100),
        _ => (8000, true, 100),
    }
}

/// Frame rate the app asks for (phones: 30 is plenty and saves battery).
pub const FPS: u32 = 30;

/// Mouse events of `count` clicks of `button` at (x, y): move there, then
/// down/up `count` times, all in one batch (the host sees them well within
/// its double-click time).
pub fn click_events(x: u32, y: u32, held: u32, button: u32, count: u32) -> Vec<peer::MouseEvent> {
    let ev = |b: u32| peer::MouseEvent {
        x: x.min(65535),
        y: y.min(65535),
        buttons: b,
        wheel: 0,
        hwheel: 0,
    };
    let mut v = vec![ev(held & !button)];
    for _ in 0..count.clamp(1, 3) {
        v.push(ev((held & !button) | button));
        v.push(ev(held & !button));
    }
    v
}

#[uniffi::export]
impl RemoteSession {
    /// Absolute mouse state; `x`, `y` in `0..65535` over the remote screen;
    /// `wheel` / `hwheel` in WHEEL_DELTA units (120 = one notch).
    pub fn mouse(&self, x: u32, y: u32, buttons: u32, wheel: i32, hwheel: i32) {
        self.input.push(Pb::MouseEvent(peer::MouseEvent {
            x: x.min(65535),
            y: y.min(65535),
            buttons,
            wheel,
            hwheel,
        }));
    }

    /// `count` clicks (1 = click, 2 = double click) of `button` (1 left,
    /// 2 right, 4 middle) at a point; `held` = buttons that stay pressed.
    pub fn click(&self, x: u32, y: u32, held: u32, button: u32, count: u32) {
        for m in click_events(x, y, held, button, count) {
            self.input.push(Pb::MouseEvent(m));
        }
    }

    /// Left click at a point: move, press, release.
    pub fn tap(&self, x: u32, y: u32) {
        self.click(x, y, 0, BUTTON_LEFT, 1);
    }

    /// One key by PC scan code (set 1), press or release.
    pub fn key(&self, scancode: u32, up: bool, extended: bool) {
        self.input.push(Pb::KeyEvent(peer::KeyEvent {
            scancode,
            flags: u32::from(up) | (u32::from(extended) << 1),
        }));
    }

    /// Text in any language (`TextInput`, hosts with `input.text.v1`).
    pub fn text(&self, text: String) {
        if !text.is_empty() {
            self.input.push(Pb::TextInput(peer::TextInput { text }));
        }
    }

    /// `SpecialKey.Key`: 1 Ctrl+Alt+Del, 2 Win, 3 Alt+Tab, 4 Print Screen.
    pub fn special(&self, key: i32) {
        self.handle.send(Command::SpecialKey(key));
    }

    /// Quality preset: 0 Auto, 1 Speed, 2 Balance, 3 Quality.
    pub fn quality(&self, preset: u32) {
        let (kbps, adaptive, scale) = quality_preset(preset);
        self.handle.send(Command::Quality {
            kbps,
            fps: FPS,
            adaptive,
            scale,
        });
    }

    /// The decoder dropped input or was restarted: ask for a new keyframe.
    pub fn request_keyframe(&self) {
        self.handle.send(Command::RequestKeyframe);
    }

    /// Show another host monitor (`ScreenInfo.index`).
    pub fn select_monitor(&self, index: u32) {
        self.handle.send(Command::SelectMonitor(index));
    }

    /// The phone's clipboard text changed: offer it to the host.
    pub fn clipboard(&self, text: String) {
        if text.is_empty() || text.len() as u64 > CLIP_MAX_BYTES {
            return;
        }
        self.handle
            .send(Command::Files(FilesCmd::ClipLocal(ClipSnapshot {
                text: Some(text),
                ..Default::default()
            })));
    }

    /// Sends a chat message to the host.
    pub fn chat(&self, text: String) {
        if !text.trim().is_empty() {
            self.handle.send(Command::Chat(text));
        }
    }

    /// "Typing..." for the host (the session sends it at most every 2 s).
    pub fn chat_typing(&self) {
        self.handle.send(Command::ChatTyping);
    }

    /// Ends the session (Bye to the host). Not `close`: Kotlin objects
    /// already have `AutoCloseable.close` (frees the Rust object).
    pub fn disconnect(&self) {
        self.input.closed.store(true, Ordering::Relaxed);
        self.handle.send(Command::Close);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Mem(Mutex<Option<Vec<u8>>>);
    impl IdentityStore for Mem {
        fn load(&self) -> Option<Vec<u8>> {
            self.0.lock().unwrap().clone()
        }
        fn save(&self, blob: Vec<u8>) -> bool {
            *self.0.lock().unwrap() = Some(blob);
            true
        }
    }

    #[test]
    fn identity_blob_round_trip() {
        let store = Arc::new(Mem::default());
        let mut a = MobileIdentity::load_or_create(store.clone()).unwrap();
        a.set_device_id(Some(DeviceId::from_payload(12_345_678).unwrap()));
        a.save().unwrap();
        let b = MobileIdentity::load_or_create(store.clone()).unwrap();
        assert_eq!(a.signing.to_bytes(), b.signing.to_bytes());
        assert_eq!(a.x25519_pub(), b.x25519_pub());
        assert_eq!(b.device_id, a.device_id);
        assert!(MobileIdentity::decode(&[0; 10], store).is_err());
    }

    #[test]
    fn waiting_mouse_moves_collapse_but_presses_and_wheel_stay() {
        let q = InputQueue::default();
        let ev = |x, buttons, wheel| {
            Pb::MouseEvent(peer::MouseEvent {
                x,
                y: 0,
                buttons,
                wheel,
                hwheel: 0,
            })
        };
        for e in [
            ev(1, 0, 0),
            ev(2, 0, 0),
            ev(3, 0, 0),
            ev(4, 1, 0), // press: its point must reach the PC
            ev(5, 1, 0),
            ev(6, 1, 0),
            ev(6, 0, 0), // release
            ev(6, 0, 120),
            ev(7, 0, 120),
            ev(8, 0, 0),
        ] {
            q.push(e);
        }
        let got: Vec<_> = q
            .msgs
            .lock()
            .unwrap()
            .iter()
            .map(|m| match &m.body {
                Some(Pb::MouseEvent(e)) => (e.x, e.buttons, e.wheel),
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            got,
            [
                (1, 0, 0),
                (3, 0, 0),
                (4, 1, 0),
                (6, 1, 0),
                (6, 0, 0),
                (6, 0, 120),
                (7, 0, 120),
                (8, 0, 0),
            ]
        );
    }

    #[test]
    fn double_click_is_two_down_up_pairs_at_one_point() {
        let v = click_events(100, 70_000, 0, BUTTON_LEFT, 2);
        let b: Vec<u32> = v.iter().map(|m| m.buttons).collect();
        assert_eq!(b, vec![0, 1, 0, 1, 0]);
        assert!(v.iter().all(|m| m.x == 100 && m.y == 65535));
        // Right click while the left button is held (drag): left stays down.
        let r: Vec<u32> = click_events(1, 1, 1, 2, 1)
            .iter()
            .map(|m| m.buttons)
            .collect();
        assert_eq!(r, vec![1, 3, 1]);
        // Count is bounded.
        assert_eq!(click_events(0, 0, 0, 1, 0).len(), 3);
        assert_eq!(click_events(0, 0, 0, 1, 99).len(), 7);
    }

    #[test]
    fn quality_presets_match_the_desktop_toolbar() {
        assert_eq!(quality_preset(0), (8000, true, 100));
        assert_eq!(quality_preset(1), (1500, true, 75));
        assert_eq!(quality_preset(2), (4000, true, 100));
        assert_eq!(quality_preset(3), (10_000, true, 100));
        assert_eq!(quality_preset(42), quality_preset(0));
    }
}
