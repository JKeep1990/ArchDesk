//! The service runtime (M5): owns ID, signaling, transport and auth so the PC
//! is online before anyone logs on; capture and input run in the helper
//! (`helper_win.rs`) in the console session, reached through [`HelperBus`].
//! The controller session survives helper restarts (logon, logoff, user
//! switch, RDP connect): the proxies below keep the session crate unaware.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use archdesk_config::config::ClientConfig;
use archdesk_proto::DeviceId;
use archdesk_proto::peer;
use archdesk_proto::signaling::envelope::Body;
use archdesk_proto::signaling::{self as sig, connect_reject};
use archdesk_session::net::parse_candidates;
use archdesk_session::{
    Command, Config, ConsentAnswer, Handle, HostInput, HostMedia, Role, RoleParts, Status,
    TrustStore, VideoOut,
};

use crate::helper_ipc::{FromHelper, OpenParams, ToHelper, read_msg, send_to_helper};
use crate::identity::Identity;
use crate::service_win::{self as svc, Ctrl};
use crate::session_win::{ConfigTrust, SessionOpts};
use crate::signal::{self, Signal};
use crate::unattended::{self, AgIn, AgentSup, AuditEntry, Lockout, SupIn, SupOut, Supervisor};
use archdesk_session::xfer::{HostPolicy, PathPolicy};

/// Events into the service loop.
#[derive(Debug)]
enum Ev {
    Ctrl(Ctrl),
    /// Session `.0` needs the helper / is done with it.
    Want(u64, bool),
    HelperGone(u64),
    /// The local user pressed "Disconnect" on the indicator.
    Disconnect,
    SessionEnded(u64),
    /// Chat text typed by the local user (helper popup) for the controller.
    ChatOut(String),
    /// The user's clipboard changed (read by the helper in the user's session).
    ClipLocal(archdesk_session::xfer::ClipSnapshot),
    /// The user pastes remote content in the helper's session.
    ClipPaste {
        req: u64,
        seq: u64,
        kind: i32,
    },
    /// The local user is typing in the helper's chat popup.
    ChatTyping,
}

/// Clipboard sync in unattended sessions ([unattended] allow_clipboard and
/// [permissions] clipboard): text, images and files, through the helper.
fn clip_allowed(cfg: &ClientConfig) -> bool {
    cfg.unattended.allow_clipboard && !denied(&cfg.permissions.clipboard)
}

// ------------------------------------------------------------- policy

fn denied(v: &str) -> bool {
    v.trim().eq_ignore_ascii_case("deny")
}

/// What a trusted device may use in unattended sessions (also logged).
fn grants_text(cfg: &ClientConfig) -> String {
    let p = &cfg.permissions;
    let u = &cfg.unattended;
    let on = |b: bool| if b { "on" } else { "off" };
    format!(
        "files={} clipboard={} chat={}",
        on(u.allow_files && !denied(&p.files)),
        on(u.allow_clipboard && !denied(&p.clipboard)),
        on(u.allow_chat && !denied(&p.chat)),
    )
}

/// Host policy of an unattended session: nobody can be asked, so `ask`
/// counts as allowed for the trusted device; file operations run as the
/// logged-on user (refused with a clear message at the logon screen).
fn unattended_policy(cfg: &ClientConfig) -> Arc<HostPolicy> {
    let p = &cfg.permissions;
    let u = &cfg.unattended;
    let mut pol = HostPolicy::new(true, PathPolicy::system_default());
    let files = u.allow_files && !denied(&p.files);
    pol.files
        .store(if files { 2 } else { 0 }, Ordering::Relaxed);
    let clip = u.allow_clipboard && !denied(&p.clipboard);
    pol.clipboard_text.store(clip, Ordering::Relaxed);
    // Images and files too: the helper reads/writes the user's clipboard.
    pol.clipboard_rich.store(clip, Ordering::Relaxed);
    pol.enter_user = Some(Box::new(crate::service_win::enter_console_user));
    pol.home = crate::service_win::console_user_home();
    pol.places = Some(Box::new(crate::service_win::console_user_places));
    pol.drive_info = Some(Box::new(crate::places::drive_info));
    Arc::new(pol)
}

/// Chat from the controller goes to the helper's popup on the user's
/// desktop; clipboard offers go to the helper's clipboard window.
#[allow(clippy::type_complexity)]
fn chat_relay(
    cfg: &ClientConfig,
    bus: Arc<HelperBus>,
) -> Option<Arc<dyn Fn(archdesk_session::SessionEvent) + Send + Sync>> {
    let chat = cfg.unattended.allow_chat && !denied(&cfg.permissions.chat);
    let clip = clip_allowed(cfg);
    if !chat && !clip {
        return None;
    }
    Some(Arc::new(
        move |e: archdesk_session::SessionEvent| match &e {
            archdesk_session::SessionEvent::Chat { text, .. } if chat => {
                bus.send(&ToHelper::Chat(text.clone()));
            }
            archdesk_session::SessionEvent::ChatTyping if chat => {
                bus.send(&ToHelper::ChatTyping);
            }
            archdesk_session::SessionEvent::Files(
                archdesk_session::xfer::FilesEvent::ClipOffered { seq, kinds, .. },
            ) if clip => bus.send(&ToHelper::ClipOffer {
                seq: *seq,
                kinds: kinds.clone(),
            }),
            _ => {}
        },
    ))
}

// ------------------------------------------------------------------ helper bus

#[derive(Default)]
struct BusState {
    config: Option<peer::VideoConfig>,
    screens: Vec<peer::Screen>,
    capture: Option<peer::CaptureState>,
    cursor: Option<peer::CursorPos>,
    reconfigured: bool,
    /// Service-side message for the controller (no console session, RDP, ...).
    note: Option<(String, Instant)>,
    attached: bool,
}

/// What a session wants from the helper.
struct BusSetup {
    open: OpenParams,
    indicator: ToHelper,
    clip: Option<ToHelper>,
}

/// Connection to the current helper; persists across helper restarts.
pub struct HelperBus {
    out: Mutex<Option<File>>,
    open: Mutex<Option<OpenParams>>,
    indicator: Mutex<Option<ToHelper>>,
    /// `ClipStart` of the session (replayed to a new helper).
    clip: Mutex<Option<ToHelper>>,
    st: Mutex<BusState>,
    frames_tx: Mutex<Sender<VideoOut>>,
    frames_rx: Mutex<Receiver<VideoOut>>,
    /// A [`ToHelper::Want`] is unanswered (replayed to a new helper).
    frame_wanted: AtomicBool,
    /// Generation of the session the bus works for: a replaced one that is
    /// still closing must not take frames or switch the sound off.
    owner: AtomicU64,
    /// Held while the bus goes from one session to another.
    switch: Mutex<()>,
    /// Speaker PCM from the helper (48 kHz stereo) while the session wants sound.
    audio_tx: Mutex<Sender<Vec<i16>>>,
    audio_rx: Mutex<Receiver<Vec<i16>>>,
    audio_want: AtomicBool,
    audio_note: Mutex<String>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl HelperBus {
    fn new() -> Arc<HelperBus> {
        let (tx, rx) = mpsc::channel();
        let (atx, arx) = mpsc::channel();
        Arc::new(HelperBus {
            audio_tx: Mutex::new(atx),
            audio_rx: Mutex::new(arx),
            audio_want: AtomicBool::new(false),
            audio_note: Mutex::new(String::new()),
            out: Mutex::new(None),
            open: Mutex::new(None),
            indicator: Mutex::new(None),
            clip: Mutex::new(None),
            st: Mutex::new(BusState::default()),
            frames_tx: Mutex::new(tx),
            frames_rx: Mutex::new(rx),
            frame_wanted: AtomicBool::new(false),
            owner: AtomicU64::new(0),
            switch: Mutex::new(()),
        })
    }

    fn send(&self, m: &ToHelper) {
        let mut o = lock(&self.out);
        if let Some(w) = o.as_mut()
            && send_to_helper(w, m).is_err()
        {
            *o = None;
        }
    }

    fn note(&self, text: String) {
        lock(&self.st).note = Some((text, Instant::now()));
    }

    /// New helper connected: start its reader and replay the session state.
    fn attach(self: &Arc<Self>, w: File, mut r: File, generation: u64, tx: Sender<Ev>) {
        *lock(&self.out) = Some(w);
        lock(&self.st).attached = true;
        let bus = Arc::clone(self);
        let _ = std::thread::Builder::new()
            .name("helper-rx".into())
            .spawn(move || {
                while let Ok(Some((t, b))) = read_msg(&mut r) {
                    let Ok(m) = FromHelper::decode(t, &b) else {
                        break;
                    };
                    match m {
                        FromHelper::Video { key, data } => {
                            let _ = lock(&bus.frames_tx).send(VideoOut { data, key });
                        }
                        FromHelper::Config(c) => {
                            let mut s = lock(&bus.st);
                            s.config = Some(c);
                            s.reconfigured = true;
                        }
                        FromHelper::Screens(v) => {
                            let mut s = lock(&bus.st);
                            s.screens = v;
                            s.reconfigured = true;
                        }
                        FromHelper::Capture(c) => lock(&bus.st).capture = Some(c),
                        FromHelper::Cursor(c) => lock(&bus.st).cursor = Some(c),
                        FromHelper::Disconnect => {
                            let _ = tx.send(Ev::Disconnect);
                        }
                        FromHelper::Log(s) => tracing::info!(target: "helper", "{s}"),
                        FromHelper::Audio(pcm) => {
                            if bus.audio_want.load(Ordering::Relaxed) {
                                let _ = lock(&bus.audio_tx).send(pcm);
                            }
                        }
                        FromHelper::AudioNote(n) => *lock(&bus.audio_note) = n,
                        FromHelper::Chat(text) => {
                            let _ = tx.send(Ev::ChatOut(text));
                        }
                        FromHelper::ClipLocal(s) => {
                            let _ = tx.send(Ev::ClipLocal(s));
                        }
                        FromHelper::ClipPaste { req, seq, kind } => {
                            let _ = tx.send(Ev::ClipPaste { req, seq, kind });
                        }
                        FromHelper::ChatTyping => {
                            let _ = tx.send(Ev::ChatTyping);
                        }
                    }
                }
                let _ = tx.send(Ev::HelperGone(generation));
            });
        self.replay();
    }

    /// Is a helper there?
    fn attached(&self) -> bool {
        lock(&self.st).attached
    }

    /// Tells the helper about the session: a new helper, or one that worked
    /// for the session this one replaces.
    fn replay(&self) {
        let open = *lock(&self.open);
        if let Some(p) = open {
            self.send(&ToHelper::Open(p));
            self.send(&ToHelper::Key);
            if self.frame_wanted.load(Ordering::Relaxed) {
                self.send(&ToHelper::Want);
            }
        }
        let ind = lock(&self.indicator).clone();
        if let Some(i) = ind {
            self.send(&i);
        }
        let clip = lock(&self.clip).clone();
        if let Some(c) = clip {
            self.send(&c);
        }
        // The session wants sound: the new helper (other console session) captures it.
        if self.audio_want.load(Ordering::Relaxed) {
            self.send(&ToHelper::Audio(true));
        }
    }

    /// The session `generation` was accepted: from now on the bus works for it.
    /// Until then a silent session of the same device keeps the bus.
    fn take_over(&self, generation: u64, setup: BusSetup) {
        let _g = lock(&self.switch);
        // Keys the replaced controller held down.
        self.send(&ToHelper::ReleaseAll);
        self.reset();
        self.owner.store(generation, Ordering::Relaxed);
        *lock(&self.open) = Some(setup.open);
        *lock(&self.indicator) = Some(setup.indicator);
        *lock(&self.clip) = setup.clip;
        if self.attached() {
            self.replay();
        }
    }

    /// The session `generation` ended.
    fn release(&self, generation: u64) {
        let _g = lock(&self.switch);
        if self.owner.load(Ordering::Relaxed) == generation {
            self.reset();
        }
    }

    fn detach(&self) {
        *lock(&self.out) = None;
        lock(&self.st).attached = false;
    }

    /// Forgets the session. The helper stays attached: the supervisor stops it,
    /// unless the next session takes it over ([`Self::replay`]).
    fn reset(&self) {
        self.send(&ToHelper::ClipStop);
        self.send(&ToHelper::Audio(false));
        *lock(&self.open) = None;
        *lock(&self.indicator) = None;
        *lock(&self.clip) = None;
        {
            let mut s = lock(&self.st);
            *s = BusState {
                attached: s.attached,
                ..Default::default()
            };
        }
        self.audio_want.store(false, Ordering::Relaxed);
        self.frame_wanted.store(false, Ordering::Relaxed);
        lock(&self.audio_note).clear();
        let rx = lock(&self.frames_rx);
        while rx.try_recv().is_ok() {}
        let rx = lock(&self.audio_rx);
        while rx.try_recv().is_ok() {}
    }
}

/// Audio over the helper bus: the helper in the console session captures the
/// speakers (loopback) and streams PCM; the session encodes. The controller's
/// microphone is not available in unattended sessions (ARCHITECTURE §5.6).
struct ProxyAudio {
    bus: Arc<HelperBus>,
    generation: u64,
}

struct ProxyCapture {
    bus: Arc<HelperBus>,
    generation: u64,
}

impl Drop for ProxyCapture {
    fn drop(&mut self) {
        if self.bus.owner.load(Ordering::Relaxed) != self.generation {
            return;
        }
        self.bus.audio_want.store(false, Ordering::Relaxed);
        self.bus.send(&ToHelper::Audio(false));
    }
}

impl archdesk_audio::Capture for ProxyCapture {
    fn format(&self) -> archdesk_audio::Format {
        archdesk_audio::Format {
            rate: archdesk_audio::RATE,
            channels: 2,
        }
    }
    fn read(&mut self, wait: Duration, out: &mut Vec<f32>) -> Result<(), String> {
        let rx = lock(&self.bus.audio_rx);
        let mut add = |pcm: Vec<i16>| out.extend(pcm.iter().map(|s| f32::from(*s) / 32_768.0));
        if let Ok(p) = rx.recv_timeout(wait) {
            add(p);
            while let Ok(p) = rx.try_recv() {
                add(p);
            }
        }
        Ok(())
    }
    fn note(&mut self) -> String {
        if lock(&self.bus.st).attached {
            lock(&self.bus.audio_note).clone()
        } else {
            "no user session".into()
        }
    }
}

impl archdesk_audio::AudioBackend for ProxyAudio {
    fn open_capture(
        &self,
        src: archdesk_audio::Source,
        _device: &str,
    ) -> Result<Box<dyn archdesk_audio::Capture>, String> {
        if src != archdesk_audio::Source::Loopback {
            return Err("not available in unattended sessions".into());
        }
        let rx = lock(&self.bus.audio_rx);
        while rx.try_recv().is_ok() {}
        drop(rx);
        self.bus.audio_want.store(true, Ordering::Relaxed);
        self.bus.send(&ToHelper::Audio(true));
        Ok(Box::new(ProxyCapture {
            bus: Arc::clone(&self.bus),
            generation: self.generation,
        }))
    }
    fn start_playback(
        &self,
        _player: Arc<archdesk_audio::Player>,
        _device: &str,
    ) -> Result<Box<dyn std::any::Any + Send>, String> {
        Err("not available in unattended sessions".into())
    }
}

/// HostMedia over the helper bus.
struct ProxyMedia {
    bus: Arc<HelperBus>,
    generation: u64,
    tx: Sender<Ev>,
    note_shown: Option<Instant>,
    waiting_shown: bool,
}

impl ProxyMedia {
    /// The bus works for this session (not for one that replaced it).
    fn mine(&self) -> bool {
        self.bus.owner.load(Ordering::Relaxed) == self.generation
    }
}

impl Drop for ProxyMedia {
    fn drop(&mut self) {
        let _ = self.tx.send(Ev::Want(self.generation, false));
    }
}

impl HostMedia for ProxyMedia {
    fn config(&self) -> peer::VideoConfig {
        lock(&self.bus.st).config.unwrap_or(peer::VideoConfig {
            codec: 0,
            width: 1280,
            height: 720,
            fps: 30,
        })
    }
    fn next(&mut self, wait: Duration) -> Result<Vec<VideoOut>, String> {
        if !self.mine() {
            std::thread::sleep(wait);
            return Ok(Vec::new());
        }
        if lock(&self.bus.st).reconfigured {
            return Ok(Vec::new()); // let the session send the new VideoConfig first
        }
        // The session asks only when it can send (`FrameGate`): so does the
        // helper encode. Frames made ahead would all leave late, in a burst.
        if !self.bus.frame_wanted.swap(true, Ordering::Relaxed) {
            self.bus.send(&ToHelper::Want);
        }
        let rx = lock(&self.bus.frames_rx);
        let mut v = Vec::new();
        if let Ok(f) = rx.recv_timeout(wait) {
            self.bus.frame_wanted.store(false, Ordering::Relaxed);
            v.push(f);
            while let Ok(f) = rx.try_recv() {
                v.push(f);
            }
        }
        Ok(v)
    }
    fn set_bitrate(&mut self, kbps: u32) {
        if !self.mine() {
            return;
        }
        if let Some(p) = lock(&self.bus.open).as_mut() {
            p.kbps = kbps;
        }
        self.bus.send(&ToHelper::Bitrate(kbps));
    }
    fn set_fps(&mut self, fps: u32) {
        if !self.mine() {
            return;
        }
        if let Some(p) = lock(&self.bus.open).as_mut() {
            p.fps = fps;
        }
        self.bus.send(&ToHelper::Fps(fps));
    }
    fn request_key(&mut self) {
        if self.mine() {
            self.bus.send(&ToHelper::Key);
        }
    }
    fn capture_state(&mut self) -> Option<peer::CaptureState> {
        use peer::capture_state::State;
        if !self.mine() {
            return None;
        }
        let mut s = lock(&self.bus.st);
        if let Some((text, at)) = s.note.take() {
            self.note_shown = Some(at);
            return Some(peer::CaptureState {
                state: State::Blank as i32,
                message: text,
                backend: "service".into(),
            });
        }
        if self
            .note_shown
            .is_some_and(|t| t.elapsed() > Duration::from_secs(6))
        {
            self.note_shown = None;
            drop(s);
            self.bus.send(&ToHelper::Key);
            return Some(peer::CaptureState {
                state: State::Ok as i32,
                ..Default::default()
            });
        }
        if !s.attached && !self.waiting_shown {
            self.waiting_shown = true;
            return Some(peer::CaptureState {
                state: State::Starting as i32,
                message: "Waiting for the Windows console session (service helper starting)…"
                    .into(),
                backend: "service".into(),
            });
        }
        if s.attached {
            self.waiting_shown = false;
        }
        s.capture.take()
    }
    fn screens(&self) -> Vec<peer::Screen> {
        lock(&self.bus.st).screens.clone()
    }
    fn select_monitor(&mut self, index: u32) -> Result<(), String> {
        if self.mine() {
            self.bus.send(&ToHelper::Monitor(index));
        }
        Ok(())
    }
    fn set_scale(&mut self, percent: u32) -> bool {
        if self.mine() {
            self.bus.send(&ToHelper::Scale(percent));
        }
        false
    }
    fn take_reconfigured(&mut self) -> bool {
        if !self.mine() {
            return false;
        }
        let mut s = lock(&self.bus.st);
        std::mem::take(&mut s.reconfigured) && s.config.is_some()
    }
}

/// HostInput over the helper bus; Ctrl+Alt+Del is done by the service (SendSAS).
struct ProxyInput {
    bus: Arc<HelperBus>,
    generation: u64,
    sas: bool,
}

impl ProxyInput {
    /// Only the session the bus works for controls this PC.
    fn send(&self, m: &ToHelper) {
        if self.mine() {
            self.bus.send(m);
        }
    }
    fn mine(&self) -> bool {
        self.bus.owner.load(Ordering::Relaxed) == self.generation
    }
}

impl HostInput for ProxyInput {
    fn mouse(&mut self, m: &peer::MouseEvent) {
        self.send(&ToHelper::Mouse(*m));
    }
    fn key(&mut self, k: &peer::KeyEvent) {
        self.send(&ToHelper::KeyEvent(*k));
    }
    fn special(&mut self, key: i32) {
        if !self.mine() {
            return;
        }
        if key == peer::special_key::Key::CtrlAltDel as i32 {
            if !self.sas {
                self.bus.note(
                    "Ctrl+Alt+Del is not enabled on this host (Settings > Security > enable unattended access with Ctrl+Alt+Del)."
                        .into(),
                );
                return;
            }
            match svc::send_sas() {
                Ok(()) => tracing::info!("SendSAS (Ctrl+Alt+Del)"),
                Err(e) => tracing::warn!(error = %e, "SendSAS failed"),
            }
            return;
        }
        self.send(&ToHelper::Special(key));
    }
    fn text(&mut self, text: &str) {
        self.send(&ToHelper::Text(text.to_string()));
    }
    fn release_all(&mut self) {
        self.send(&ToHelper::ReleaseAll);
    }
    fn cursor(&mut self) -> Option<peer::CursorPos> {
        if !self.mine() {
            return None;
        }
        lock(&self.bus.st).cursor.take()
    }
}

// --------------------------------------------------------------- trust store

/// Why the running session may go on (re-checked with the config, 2 s).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Grant {
    /// Nothing proven yet.
    Pending,
    /// A device with a pinned key: the ID its key is stored under.
    Trusted(u32),
    /// A new device that proved the permanent password; its key is pinned.
    Added,
    /// Proved the permanent password, but its ID has another key stored
    /// (kept as it is): this session only.
    KeyChanged,
}

/// Is the session of `peer` still allowed by the config on disk?
fn still_allowed(cfg: &ClientConfig, peer: u32, grant: Grant) -> bool {
    let open = cfg.unattended.allow_password_only;
    cfg.unattended.allow
        && match grant {
            Grant::Pending => open || pinned(cfg, peer),
            Grant::Trusted(id) if open => pinned(cfg, id),
            Grant::Trusted(_) | Grant::Added => pinned(cfg, peer),
            // The entry it shares the ID with was revoked: so is this one.
            Grant::KeyChanged => open && unattended::has_key(cfg, peer),
        }
}

/// Service trust: pinned devices + permanent password only, policy + lockout,
/// audit of every password result. Adds a device only through `accept_new`
/// (`[unattended] allow_password_only`, permanent password proven).
struct ServiceTrust {
    inner: Arc<ConfigTrust>,
    lockout: Arc<Mutex<Lockout>>,
    lockout_path: PathBuf,
    audit: unattended::Audit,
    grant: Arc<Mutex<Grant>>,
}

impl TrustStore for ServiceTrust {
    fn lookup(&self, peer: u32) -> Option<Vec<u8>> {
        self.inner.lookup(peer)
    }
    fn find_key(&self, key: &[u8]) -> Option<u32> {
        self.inner.find_key(key)
    }
    fn pin(&self, peer: u32, _key: &[u8]) {
        tracing::warn!(peer, "service mode: key pinning refused");
    }
    fn add(&self, peer: u32, _key: &[u8]) {
        tracing::warn!(peer, "service mode: adding devices refused");
    }
    fn permanent_password(&self) -> Option<String> {
        self.inner.permanent_password()
    }
    fn unattended(&self) -> bool {
        true
    }
    fn admit(&self, peer: u32) -> Result<(), (String, u32)> {
        let cfg = self.inner.load();
        unattended::admit(
            &cfg.unattended,
            &lock(&self.lockout),
            peer,
            archdesk_config::now_ms(),
        )
    }
    fn admit_new(&self, peer: u32, permanent: Option<&str>) -> Result<(), String> {
        let cfg = self.inner.load();
        let r = unattended::admit_new(&cfg.unattended, permanent);
        if cfg.unattended.allow_password_only {
            let (event, what) = match r {
                Err(why) => ("refused", why),
                Ok(()) if unattended::has_key(&cfg, peer) => (
                    "auth",
                    "key changed: not the pinned key of this device; permanent password required",
                ),
                Ok(()) => ("auth", "new device, permanent password required"),
            };
            self.audit.write(&AuditEntry::new(peer, event, "", what));
        }
        r.map_err(|why| format!("{why} (unattended host)"))
    }
    fn accept_new(&self, peer: u32, key: &[u8]) -> Result<(), String> {
        let grant = match self.inner.pin_new(peer, key) {
            Ok(unattended::NewKey::Pinned) => Grant::Added,
            Ok(unattended::NewKey::Changed) => Grant::KeyChanged,
            Err(e) => {
                let why = format!("new device, permanent password: key not pinned: {e}");
                self.audit
                    .write(&AuditEntry::new(peer, "refused", "", &why));
                return Err(why);
            }
        };
        *lock(&self.grant) = grant;
        Ok(())
    }
    fn note_auth(&self, peer: u32, ok: bool) {
        {
            let mut g = lock(&self.grant);
            if ok && *g == Grant::Pending {
                *g = Grant::Trusted(peer);
            }
        }
        let max = self.inner.load().unattended.max_failures_per_day;
        let mut l = lock(&self.lockout);
        let suspended = l.note(peer, ok, archdesk_config::now_ms(), max);
        l.save(&self.lockout_path);
        if !ok {
            self.audit.write(&AuditEntry::new(
                peer,
                "refused",
                "",
                "wrong permanent password",
            ));
        }
        if suspended {
            self.audit.write(&AuditEntry::new(
                peer,
                "refused",
                "",
                "device suspended (too many wrong passwords in 24 h)",
            ));
        }
    }
    fn key_only(&self, peer: u32) -> bool {
        let on = archdesk_session::TrustStore::key_only(&*self.inner, peer);
        if on {
            self.audit.write(&AuditEntry::new(
                peer,
                "auth",
                "",
                "trusted device, key only (no password)",
            ));
        }
        on
    }
}

// ---------------------------------------------------------------- the loop

struct Active {
    handle: Handle,
    peer: DeviceId,
    generation: u64,
    session_token: Vec<u8>,
    link: Arc<crate::session_win::Link>,
    grant: Arc<Mutex<Grant>>,
}

/// Audit text of an accepted session.
fn accepted_text(g: Grant) -> &'static str {
    match g {
        Grant::Pending | Grant::Trusted(_) => "trusted device, permanent password",
        Grant::Added => "new device, permanent password; its key is now pinned",
        Grant::KeyChanged => {
            "key changed, permanent password; the pinned key is kept, this session only"
        }
    }
}

fn pinned(cfg: &ClientConfig, peer: u32) -> bool {
    cfg.security
        .trusted
        .iter()
        .any(|d| d.id == peer && d.key.len() == 64)
}

fn write_status(
    id: Option<DeviceId>,
    online: bool,
    session: Option<DeviceId>,
    note: &str,
    notifier: &str,
) {
    let txt = format!(
        "id={}\nidentity={}\nonline={}\nsession={}\nconsole={}\nnote={}\nnotifier={}\nupdated={}\n",
        id.map_or_else(String::new, |d| d.to_string()),
        crate::identity::file_status(&svc::data_dir().join(crate::cli::IDENTITY_FILE)),
        online,
        session.map_or_else(String::new, |d| d.to_string()),
        svc::console_session(),
        note.replace('\n', " "),
        notifier,
        unattended::utc(archdesk_config::now_ms())
    );
    let _ =
        archdesk_config::write_atomic(&svc::public_dir().join(svc::STATUS_FILE), txt.as_bytes());
}

fn mtime(p: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(p).and_then(|m| m.modified()).ok()
}

/// Service body: runs until the SCM stops the service.
pub fn run(cfg_path: PathBuf, ctrl: Receiver<Ctrl>) {
    crate::identity::set_machine_scope(true);
    // No UI here: the server sends call invitations to the window / agent.
    crate::signal::UI_ROLE.store(
        archdesk_proto::UI_ROLE_HEADLESS,
        std::sync::atomic::Ordering::Relaxed,
    );
    let data = cfg_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(svc::data_dir);
    let ident_path = data.join(crate::cli::IDENTITY_FILE);
    let audit = svc::audit();
    let lockout_path = data.join(unattended::LOCKOUT_FILE);
    let lockout = Arc::new(Mutex::new(Lockout::load(&lockout_path)));
    let config_trust = ConfigTrust::new(cfg_path.clone());
    let mut cfg = ClientConfig::load_or_create(&cfg_path).unwrap_or_default();
    let mut cfg_time = mtime(&cfg_path);
    audit.write(&AuditEntry::new(0, "service", "", "started"));

    let (tx, rx) = mpsc::channel::<Ev>();
    {
        let tx = tx.clone();
        std::thread::spawn(move || {
            while let Ok(c) = ctrl.recv() {
                if tx.send(Ev::Ctrl(c)).is_err() {
                    break;
                }
            }
        });
    }
    let bus = HelperBus::new();
    let mut sup = Supervisor::default();
    // 1.12: the call notifier in the logged-on user's session.
    let mut agent_sup = AgentSup::default();
    let mut agent: Option<svc::AgentProc> = None;
    let mut agent_desc = String::new();
    let mut helper: Option<svc::HelperProc> = None;
    let mut helper_gen = 0u64;
    let mut session_gen = 0u64;
    let mut slots: crate::session_win::Slots<Active> = Default::default();
    let mut signal: Option<Signal> = None;
    let mut failures = 0u32;
    let mut next_try = Instant::now();
    let mut ident: Option<Identity> = None;
    let mut last_check = Instant::now();
    let mut last_note = String::new();
    let mut status_dirty = true;

    'main: loop {
        // (Re)connect to the signaling server.
        if signal.is_none() && Instant::now() >= next_try && !cfg.server.effective_url().is_empty()
        {
            if ident.is_none() {
                match Identity::load_or_create(&ident_path) {
                    Ok((i, created)) => {
                        if created {
                            tracing::warn!("service: new identity created (new ID)");
                        }
                        ident = Some(i);
                    }
                    Err(e) => {
                        // Never a silent new ID: stay offline, say why, keep the file.
                        tracing::error!(error = %e, "service identity unreadable: staying offline");
                        if last_note != e {
                            svc::event_log(&format!("ArchDesk service: {e}"));
                            last_note = e;
                            status_dirty = true;
                        }
                        next_try = Instant::now() + Duration::from_secs(60);
                    }
                }
            }
            if let Some(id) = ident.as_mut() {
                match signal::login(&cfg.server.effective_url(), id, &ident_path) {
                    Ok(s) => {
                        tracing::info!(id = %s.device_id, "service online");
                        failures = 0;
                        signal = Some(s);
                        status_dirty = true;
                    }
                    Err(e) => {
                        failures += 1;
                        let wait = Duration::from_millis(500 << failures.min(6))
                            .min(Duration::from_secs(60));
                        tracing::warn!(error = %e, retry_s = wait.as_secs(), "service login failed");
                        next_try = Instant::now() + wait;
                    }
                }
            }
        }

        // Wait for signaling or service events.
        let mut evs: Vec<Ev> = Vec::new();
        if let Some(s) = signal.as_ref() {
            match s.recv(Duration::from_millis(300)) {
                Ok(Some(e)) => {
                    // 1.9: the relay node of the running session moved.
                    if let Some(Body::RelayAllocated(m)) = &e.body
                        && let Some(a) = slots.iter().find(|a| a.session_token == m.session_token)
                        && let Some(rp) = crate::session_win::relay_params(
                            &cfg.server.effective_url(),
                            m.relay.as_ref(),
                            archdesk_proto::relay::SIDE_HOST,
                        )
                    {
                        a.handle.send(archdesk_session::Command::Relay(rp));
                    }
                    if let Some(Body::CallInvited(i)) = &e.body {
                        tracing::info!(
                            from = i.from_id,
                            "[calls] invite received on the service: dropped (no UI in session 0; the notifier agent / window shows it)"
                        );
                    }
                    if let Some(Body::IncomingRequest(r)) = e.body {
                        let me = ident.as_ref();
                        let answer = on_incoming(
                            &r,
                            &cfg,
                            &cfg_path,
                            me,
                            &mut slots,
                            &mut session_gen,
                            &audit,
                            &bus,
                            &tx,
                            &config_trust,
                            &lockout,
                            &lockout_path,
                        );
                        let body = match answer {
                            Ok(c) => Body::ConnectAnswer(sig::ConnectAnswer {
                                session_token: r.session_token.clone(),
                                candidates: c,
                            }),
                            Err(reason) => Body::ConnectReject(sig::ConnectReject {
                                session_token: r.session_token.clone(),
                                reason: reason as i32,
                            }),
                        };
                        if s.send(body).is_err() {
                            signal = None;
                        }
                        status_dirty = true;
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(error = %e, "signaling lost; reconnecting");
                    signal = None;
                    next_try = Instant::now() + Duration::from_secs(1);
                    status_dirty = true;
                }
            }
            while let Ok(e) = rx.try_recv() {
                evs.push(e);
            }
        } else if let Ok(e) = rx.recv_timeout(Duration::from_millis(500)) {
            evs.push(e);
            while let Ok(e) = rx.try_recv() {
                evs.push(e);
            }
        }

        // Service events -> supervisor.
        let now = archdesk_config::now_ms();
        let mut outs = Vec::new();
        let mut agent_outs = Vec::new();
        for e in evs {
            match e {
                Ev::Ctrl(Ctrl::Stop) => break 'main,
                Ev::Ctrl(Ctrl::Session(w)) => {
                    tracing::info!(event = ?w, "session change");
                    // Another console user: companion.bin ACL follows (status write).
                    status_dirty = true;
                    agent_outs.extend(agent_sup.step(AgIn::Wts(w), now));
                    outs.extend(sup.step(SupIn::Console(svc::console_session()), now));
                    outs.extend(sup.step(SupIn::Wts(w), now));
                    if sup.wanted() {
                        rdp_check(&cfg, &bus);
                    }
                }
                // Not (or no longer) the session the bus works for.
                Ev::Want(g, _) if g != bus.owner.load(Ordering::Relaxed) => {}
                Ev::Want(_, w) => {
                    outs.extend(sup.step(SupIn::Console(svc::console_session()), now));
                    outs.extend(sup.step(SupIn::Want(w), now));
                    if w {
                        rdp_check(&cfg, &bus);
                    }
                }
                Ev::HelperGone(g) if g == helper_gen => {
                    bus.detach();
                    if let Some(h) = helper.take() {
                        h.stop();
                    }
                    outs.extend(sup.step(SupIn::HelperExited, now));
                }
                Ev::HelperGone(_) => {}
                Ev::Disconnect => {
                    for a in slots.iter() {
                        audit.write(&AuditEntry::new(
                            a.peer.get(),
                            "ended",
                            "",
                            "disconnected by the local user",
                        ));
                        a.handle.send(Command::Close);
                    }
                }
                Ev::ChatOut(text) => {
                    if let Some(a) = &slots.now {
                        a.handle.send(Command::Chat(text));
                    }
                }
                Ev::ChatTyping => {
                    if let Some(a) = &slots.now {
                        a.handle.send(Command::ChatTyping);
                    }
                }
                Ev::ClipLocal(s) => {
                    if let Some(a) = &slots.now {
                        a.handle
                            .send(Command::Files(archdesk_session::xfer::FilesCmd::ClipLocal(
                                s,
                            )));
                    }
                }
                Ev::ClipPaste { req, seq, kind } => {
                    let Some(a) = &slots.now else {
                        bus.send(&ToHelper::ClipData { req, data: None });
                        continue;
                    };
                    // Files land in the logged-on user's temp folder, written
                    // as that user (xfer impersonates, M6); never a shared temp.
                    let temp = crate::service_win::console_user_home()
                        .map(|h| h.join("AppData").join("Local").join("Temp"))
                        .unwrap_or_else(crate::service_win::tmp_dir)
                        .join("ArchDesk")
                        .join(format!("clip-{seq}-{}", archdesk_config::now_ms()));
                    let (rtx, rrx) = mpsc::channel();
                    a.handle.send(Command::Files(
                        archdesk_session::xfer::FilesCmd::ClipPaste {
                            seq,
                            kind,
                            temp_dir: temp,
                            reply: rtx,
                        },
                    ));
                    let bus2 = Arc::clone(&bus);
                    let k = archdesk_proto::peer::ClipKind::try_from(kind)
                        .unwrap_or(archdesk_proto::peer::ClipKind::ClipText);
                    let _ =
                        std::thread::Builder::new()
                            .name("clip-paste".into())
                            .spawn(move || {
                                let data = rrx
                                    .recv_timeout(crate::clipboard_win::paste_wait(k))
                                    .ok()
                                    .flatten();
                                bus2.send(&ToHelper::ClipData { req, data });
                            });
                }
                Ev::SessionEnded(g) => {
                    slots.settle(|a| a.generation == g);
                    bus.release(g);
                    status_dirty = true;
                }
            }
        }
        if sup.wanted() || sup.running().is_some() {
            outs.extend(sup.step(SupIn::Console(svc::console_session()), now));
            outs.extend(sup.step(SupIn::Tick, now));
        }
        // Notifier agent: exit, console / logon state, restart.
        if let Some(code) = agent.as_ref().and_then(svc::AgentProc::exited) {
            agent = None;
            agent_outs.extend(agent_sup.step(AgIn::Exited(code), now));
        }
        let console = svc::console_session();
        // Machine policy: `[calls] notifier` of the service config (default on).
        agent_outs.extend(agent_sup.step(AgIn::Enabled(cfg.calls.notifier), now));
        agent_outs.extend(agent_sup.step(
            AgIn::Console {
                session: console,
                user: svc::user_logged_on(console),
            },
            now,
        ));
        for o in agent_outs {
            match o {
                // The configured URL only: the agent is the same exe and
                // resolves the built-in server itself.
                SupOut::Launch(s) => match svc::launch_agent(s, &cfg.server.url) {
                    Ok(p) => agent = Some(p),
                    Err(e) => {
                        tracing::warn!(error = %e, "notifier launch failed");
                        agent_sup.step(AgIn::Exited(1), now);
                    }
                },
                SupOut::Kill => {
                    if let Some(p) = agent.take() {
                        p.kill();
                    }
                }
                SupOut::Note(n) => tracing::info!(note = n, "notifier"),
            }
        }
        let d = agent_sup.describe();
        if d != agent_desc {
            agent_desc = d;
            status_dirty = true;
        }
        for o in outs {
            match o {
                SupOut::Launch(session) => match svc::launch_helper(session, &cfg_path) {
                    Ok(h) => {
                        helper_gen += 1;
                        let (w, r) = match (h.to_helper.try_clone(), h.from_helper.try_clone()) {
                            (Ok(w), Ok(r)) => (w, r),
                            _ => {
                                h.stop();
                                let _ = tx.send(Ev::HelperGone(helper_gen));
                                continue;
                            }
                        };
                        bus.attach(w, r, helper_gen, tx.clone());
                        helper = Some(h);
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "helper launch failed");
                        bus.note(format!("Capture helper could not start: {e}"));
                        helper_gen += 1;
                        let _ = tx.send(Ev::HelperGone(helper_gen));
                        // Processed next round as an exit: the supervisor backs off.
                        helper = None;
                    }
                },
                SupOut::Kill => {
                    bus.detach();
                    if let Some(h) = helper.take() {
                        h.stop();
                    }
                }
                SupOut::Note(n) => {
                    tracing::info!(note = n, "supervisor");
                    if n != last_note {
                        last_note = n;
                        status_dirty = true;
                    }
                }
            }
        }

        // Every 2 s: config reload (revocation applies to active sessions).
        if last_check.elapsed() >= Duration::from_secs(2) {
            last_check = Instant::now();
            // Read before the config: a key pinned meanwhile is then in it.
            let grants: Vec<Grant> = slots.iter().map(|a| *lock(&a.grant)).collect();
            let t = mtime(&cfg_path);
            if t != cfg_time {
                cfg_time = t;
                cfg = ClientConfig::load_or_create(&cfg_path).unwrap_or_default();
                *lock(&lockout) = Lockout::load(&lockout_path);
                tracing::info!("service config reloaded");
            }
            for (a, g) in slots.iter().zip(grants) {
                if still_allowed(&cfg, a.peer.get(), g) {
                    continue;
                }
                audit.write(&AuditEntry::new(
                    a.peer.get(),
                    "ended",
                    "",
                    "access revoked on the host",
                ));
                a.handle.send(Command::Close);
            }
        }
        if status_dirty {
            status_dirty = false;
            // 1.10: the main window may go online as this ID's companion.
            if let Some(i) = ident.as_ref() {
                let cp = svc::public_dir().join(crate::identity::COMPANION_FILE);
                crate::identity::companion_refresh(i, &cp, archdesk_config::now_ms() / 1000);
                // P4.20: only the console user (and admins) may read it.
                if let Err(e) = svc::restrict_companion(&cp) {
                    tracing::warn!(error = %e, "companion ACL");
                }
            }
            write_status(
                ident.as_ref().and_then(|i| i.device_id),
                signal.is_some(),
                slots.now.as_ref().map(|a| a.peer),
                &last_note,
                &agent_desc,
            );
        }
    }

    // Stop.
    for a in slots.iter() {
        a.handle.send(Command::Close);
    }
    if slots.now.is_some() {
        std::thread::sleep(Duration::from_millis(300));
    }
    bus.detach();
    if let Some(h) = helper.take() {
        h.stop();
    }
    // The agent would exit by itself within 30 s (service gone); stop it now.
    if let Some(p) = agent.take() {
        p.kill();
    }
    write_status(
        ident.as_ref().and_then(|i| i.device_id),
        false,
        None,
        "service stopped",
        "none (service stopped)",
    );
    audit.write(&AuditEntry::new(0, "service", "", "stopped"));
}

/// RDP reporting (and the opt-in reconnect of a disconnected RDP session).
fn rdp_check(cfg: &ClientConfig, bus: &HelperBus) {
    let console = svc::console_session();
    let (msg, target) = unattended::rdp_report(
        &svc::sessions(),
        console,
        cfg.unattended.reconnect_rdp_to_console,
    );
    if let Some(m) = msg {
        tracing::info!(note = m, "rdp");
        bus.note(m);
    }
    if let Some(t) = target
        && let Err(e) = svc::connect_to_console(t)
    {
        tracing::warn!(error = %e, "reconnecting the RDP session to the console failed");
    }
}

#[allow(clippy::too_many_arguments)]
fn on_incoming(
    r: &sig::IncomingRequest,
    cfg: &ClientConfig,
    cfg_path: &Path,
    ident: Option<&Identity>,
    slots: &mut crate::session_win::Slots<Active>,
    session_gen: &mut u64,
    audit: &unattended::Audit,
    bus: &Arc<HelperBus>,
    tx: &Sender<Ev>,
    config_trust: &Arc<ConfigTrust>,
    lockout: &Arc<Mutex<Lockout>>,
    lockout_path: &Path,
) -> Result<Vec<sig::Candidate>, connect_reject::Reason> {
    let peer = r.from_id;
    audit.write(&AuditEntry::new(peer, "attempt", "", "incoming request"));
    let refuse = |why: &str, reason| {
        audit.write(&AuditEntry::new(peer, "refused", "", why));
        Err(reason)
    };
    let Some(ident) = ident else {
        return refuse(
            "service identity not loaded",
            connect_reject::Reason::Declined,
        );
    };
    slots.settle(|a| a.link.ended());
    if slots
        .now
        .as_ref()
        .is_some_and(|a| a.link.busy_for(a.peer.get() == peer))
    {
        return refuse(
            "busy (another session is active)",
            connect_reject::Reason::Busy,
        );
    }
    if !cfg.unattended.allow {
        return refuse(
            "unattended access is disabled on this PC",
            connect_reject::Reason::Declined,
        );
    }
    if !pinned(cfg, peer)
        && let Err(why) = unattended::admit_new(
            &cfg.unattended,
            cfg.unattended
                .allow_password_only
                .then(|| config_trust.permanent_password())
                .flatten()
                .as_deref(),
        )
    {
        return refuse(why, connect_reject::Reason::Declined);
    }
    let Ok(from) = DeviceId::from_u32(peer) else {
        return refuse("bad device id", connect_reject::Reason::Declined);
    };
    let server = cfg.server.effective_url();
    let ep = match crate::session_win::endpoint(&server, r.relay.as_ref()) {
        Ok(ep) => ep,
        Err(e) => return refuse(&e, connect_reject::Reason::Declined),
    };
    // Closed once the new session is accepted (key and password proven): a
    // failed login must not cost the silent session its place.
    let replaced = Arc::new(Mutex::new(slots.now.as_ref().map(|old| old.handle.clone())));
    *session_gen += 1;
    let generation = *session_gen;
    let opts = SessionOpts::from_config(cfg);
    let cands = crate::session_win::advertised(&ep, &opts);
    let open = OpenParams {
        codec: u8::from(opts.codec == archdesk_media_win::win::bench::Codec::Tile),
        encoder: match opts.encoder {
            archdesk_media_win::win::encoder::EncoderPref::Hardware => 1,
            archdesk_media_win::win::encoder::EncoderPref::Software => 2,
            _ => 0,
        },
        fps: opts.fps,
        kbps: opts.kbps,
        max_height: opts.max_height.unwrap_or(0),
    };
    let indicator = ToHelper::Indicator {
        peer: from.to_string(),
        notify: cfg.unattended.notify_user,
        curtain: cfg.unattended.privacy_curtain,
    };
    let clip_max = u64::from(cfg.files.clipboard_max_mb.max(1)) << 20;
    let clip = clip_allowed(cfg).then_some(ToHelper::ClipStart {
        max_bytes: clip_max,
    });
    let setup = Mutex::new(Some(BusSetup {
        open,
        indicator,
        clip,
    }));
    let b2 = Arc::clone(bus);
    let grant = Arc::new(Mutex::new(Grant::Pending));
    let trust = Arc::new(ServiceTrust {
        inner: Arc::clone(config_trust),
        lockout: Arc::clone(lockout),
        lockout_path: lockout_path.to_path_buf(),
        audit: audit.clone(),
        grant: Arc::clone(&grant),
    });
    let g2 = Arc::clone(&grant);
    let a2 = audit.clone();
    let tx2 = tx.clone();
    let grants = grants_text(cfg);
    let started = Instant::now();
    let shown = Arc::new(AtomicBool::new(false));
    let link = Arc::new(crate::session_win::Link::default());
    let l2 = Arc::clone(&link);
    let on_status = Arc::new(move |st: Status| {
        l2.on_status(&st);
        match &st {
            Status::AutoAccepted => {
                // Before the session starts video, sound and input.
                if let Some(s) = lock(&setup).take() {
                    b2.take_over(generation, s);
                }
                a2.write(&AuditEntry::new(
                    peer,
                    "accepted",
                    "",
                    &format!("{}; {grants}", accepted_text(*lock(&g2))),
                ));
                if let Some(old) = replaced.lock().ok().and_then(|mut o| o.take()) {
                    a2.write(&AuditEntry::new(
                        peer,
                        "ended",
                        "",
                        "the same device connects again: its silent session was closed",
                    ));
                    old.send(Command::Close);
                }
            }
            Status::Active { path, .. } => {
                if !shown.swap(true, Ordering::Relaxed) {
                    a2.write(&AuditEntry::new(
                        peer,
                        "active",
                        path.as_str(),
                        "session running",
                    ));
                }
            }
            Status::Ended(why) => {
                a2.write(&AuditEntry::new(
                    peer,
                    "ended",
                    "",
                    &format!("{why} (after {} s)", started.elapsed().as_secs()),
                ));
                let _ = tx2.send(Ev::SessionEnded(generation));
            }
            _ => {}
        }
    });
    let (bm, tm) = (Arc::clone(bus), tx.clone());
    let media: archdesk_session::MediaFactory = Box::new(move || {
        let _ = tm.send(Ev::Want(generation, true));
        // Wait (bounded) for the helper's first video config.
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(15) && lock(&bm.st).config.is_none() {
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(Box::new(ProxyMedia {
            bus: bm,
            generation,
            tx: tm,
            note_shown: None,
            waiting_shown: false,
        }) as Box<dyn HostMedia>)
    });
    let config = Config {
        role: Role::Host,
        session_token: r.session_token.clone(),
        static_secret: ident.x25519_secret(),
        // Never used: unattended accepts the permanent password only.
        password: String::new(),
        peer_id: peer,
        remote_candidates: parse_candidates(&r.candidates),
        relay: crate::session_win::relay_params(
            &server,
            r.relay.as_ref(),
            archdesk_proto::relay::SIDE_HOST,
        ),
        ws_connect: Some(crate::session_win::ws_connect()),
        force_path: None,
        start_kbps: opts.kbps.min(4000),
        max_kbps: opts.kbps,
        fps: opts.fps,
        adaptive: opts.adaptive,
        on_status,
        trust: Some(trust as Arc<dyn TrustStore>),
        on_event: chat_relay(cfg, Arc::clone(bus)),
        // Files (as the logged-on user) and clipboard text for trusted
        // devices, per [permissions] and [unattended] allow_*.
        host_policy: Some(unattended_policy(cfg)),
        clip: archdesk_session::xfer::ClipSettings {
            send: clip_allowed(cfg),
            receive: clip_allowed(cfg),
            max_bytes: clip_max,
        },
        bulk_kbps: 0,
        resume_grace: std::time::Duration::from_secs(u64::from(
            cfg.network.resume_grace_secs.clamp(10, 3600),
        )),
        host_key: Vec::new(),
        misbehave: Default::default(),
        p2p: opts.p2p,
        audio: archdesk_session::AudioOpts {
            backend: Some(Arc::new(ProxyAudio {
                bus: Arc::clone(bus),
                generation,
            })),
            kbps: cfg.audio.bitrate_kbps,
            ..Default::default()
        },
        // Microphone: never in unattended mode (§5.6); sound per Settings.
        audio_policy: Some(Arc::new(archdesk_session::AudioPolicy::from_config(
            cfg.audio.share_speaker,
            &cfg.permissions.audio_out,
            "deny",
        ))),
    };
    let _ = cfg_path;
    let handle = archdesk_session::start(
        ep,
        config,
        RoleParts::Host {
            media,
            input: Box::new(ProxyInput {
                bus: Arc::clone(bus),
                generation,
                sas: cfg.unattended.allow_sas,
            }),
            consent: Box::new(|_, _| ConsentAnswer::default()),
        },
    );
    slots.begin(Active {
        handle,
        peer: from,
        generation,
        session_token: r.session_token.clone(),
        link,
        grant,
    });
    Ok(cands)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A controller that was killed connects again: its new session takes the
    /// running helper over. (The helper was cut off, and the new session
    /// waited for a picture forever.)
    #[test]
    fn a_new_session_takes_the_running_helper_over() {
        let bus = HelperBus::new();
        let path = std::env::temp_dir().join(format!("archdesk-bus-{}", std::process::id()));
        *lock(&bus.out) = Some(File::create(&path).unwrap());
        lock(&bus.st).attached = true;
        let (tx, _rx) = mpsc::channel();
        let media = |generation| ProxyMedia {
            bus: Arc::clone(&bus),
            generation,
            tx: tx.clone(),
            note_shown: None,
            waiting_shown: false,
        };
        let open = OpenParams {
            codec: 0,
            encoder: 0,
            fps: 30,
            kbps: 4000,
            max_height: 0,
        };
        *lock(&bus.open) = Some(open);
        bus.owner.store(1, Ordering::Relaxed);
        let mut old = media(1);
        // What `on_incoming` and `Ev::Want` do for the second session.
        bus.reset();
        bus.owner.store(2, Ordering::Relaxed);
        *lock(&bus.open) = Some(open);
        assert!(bus.attached(), "the helper is kept");
        bus.replay();
        // The helper answers for the new session; the old one must not take it.
        lock(&bus.st).config = Some(old.config());
        lock(&bus.st).reconfigured = true;
        assert!(!old.take_reconfigured());
        old.set_bitrate(100);
        let mut new = media(2);
        assert!(new.take_reconfigured());
        assert!(new.next(Duration::from_millis(1)).unwrap().is_empty());
        assert_eq!(lock(&bus.open).unwrap().kbps, 4000);
        *lock(&bus.out) = None;
        let mut f = File::open(&path).unwrap();
        let mut sent = Vec::new();
        while let Ok(Some((t, b))) = read_msg(&mut f) {
            sent.push(ToHelper::decode(t, &b).unwrap());
        }
        let _ = std::fs::remove_file(&path);
        let at = |f: fn(&ToHelper) -> bool| sent.iter().position(f);
        let opened = at(|m| matches!(m, ToHelper::Open(_))).expect("capture opened again");
        assert!(at(|m| matches!(m, ToHelper::Want)).expect("a picture asked for") > opened);
        assert!(at(|m| matches!(m, ToHelper::Audio(false))).expect("quiet") < opened);
        assert!(at(|m| matches!(m, ToHelper::Bitrate(_))).is_none());
    }

    /// The silent session keeps the bus while the same device logs in again,
    /// and only the session that has it controls the PC.
    #[test]
    fn the_bus_changes_hands_when_the_new_session_is_accepted() {
        let bus = HelperBus::new();
        let setup = || BusSetup {
            open: OpenParams {
                codec: 0,
                encoder: 0,
                fps: 30,
                kbps: 4000,
                max_height: 0,
            },
            indicator: ToHelper::Indicator {
                peer: "1".into(),
                notify: false,
                curtain: false,
            },
            clip: None,
        };
        let input = |generation| ProxyInput {
            bus: Arc::clone(&bus),
            generation,
            sas: false,
        };
        let cursor = || lock(&bus.st).cursor = Some(peer::CursorPos::default());
        bus.take_over(1, setup());
        let (mut old, mut new) = (input(1), input(2));
        // The new login (generation 2) failed: nothing changed.
        bus.release(2);
        assert!(lock(&bus.open).is_some());
        cursor();
        assert!(new.cursor().is_none() && old.cursor().is_some());
        // It was accepted: the end of the old one takes nothing away.
        bus.take_over(2, setup());
        bus.release(1);
        assert!(lock(&bus.open).is_some());
        cursor();
        assert!(old.cursor().is_none() && new.cursor().is_some());
        bus.release(2);
        assert!(lock(&bus.open).is_none());
    }

    const PW: &str = "Permanent-Pass-1";
    const PEER: u32 = 123_456_782;

    /// A service trust store on a fresh config file.
    fn service_trust(name: &str, open: bool, pw: Option<&str>) -> (PathBuf, ServiceTrust) {
        let dir =
            std::env::temp_dir().join(format!("archdesk-svctrust-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ArchDesk.toml");
        let mut cfg = ClientConfig::default();
        cfg.unattended.allow_password_only = open;
        cfg.save(&path).unwrap();
        crate::session_win::set_permanent_password(&path, pw).unwrap();
        let t = ServiceTrust {
            inner: ConfigTrust::new(path),
            lockout: Arc::default(),
            lockout_path: dir.join(unattended::LOCKOUT_FILE),
            audit: unattended::Audit::new(dir.join(unattended::AUDIT_FILE)),
            grant: Arc::new(Mutex::new(Grant::Pending)),
        };
        (dir, t)
    }

    fn audit_text(t: &ServiceTrust) -> String {
        std::fs::read_to_string(t.audit.path()).unwrap_or_default()
    }

    /// Switch off: refused with the same reason as ever, nothing is stored
    /// even if the later step is reached.
    #[test]
    fn password_only_off_refuses_new_devices() {
        let (dir, t) = service_trust("off", false, Some(PW));
        let pw = t.permanent_password();
        assert_eq!(
            t.admit_new(PEER, pw.as_deref()).unwrap_err(),
            "not a trusted device with a pinned key (unattended host)"
        );
        assert!(audit_text(&t).is_empty(), "no new audit lines");
        assert!(t.accept_new(PEER, &[7; 32]).is_err());
        t.pin(PEER, &[7; 32]);
        t.add(PEER, &[7; 32]);
        assert!(t.inner.load().security.trusted.is_empty());
        assert_eq!(*lock(&t.grant), Grant::Pending);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn proven_password_pins_the_new_device() {
        let (dir, t) = service_trust("on", true, Some(PW));
        let pw = t.permanent_password();
        t.admit_new(PEER, pw.as_deref()).unwrap();
        assert!(t.inner.load().security.trusted.is_empty(), "not yet proven");
        t.accept_new(PEER, &[7; 32]).unwrap();
        t.note_auth(PEER, true);
        assert_eq!(*lock(&t.grant), Grant::Added);
        let cfg = t.inner.load();
        let d = &cfg.security.trusted[0];
        assert_eq!(d.name, unattended::ADDED_BY_PASSWORD);
        assert!(pinned(&cfg, PEER) && !d.no_password);
        assert_eq!(t.find_key(&[7; 32]), Some(PEER));
        assert!(!t.key_only(PEER));
        assert!(audit_text(&t).contains("new device, permanent password"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn wrong_passwords_of_new_devices_lock_out_and_never_pin() {
        let (dir, t) = service_trust("wrong", true, Some(PW));
        for _ in 0..5 {
            t.note_auth(PEER, false);
        }
        assert!(t.admit(PEER).is_err(), "backoff after 5");
        for _ in 5..20 {
            t.note_auth(PEER, false);
        }
        assert!(lock(&t.lockout).is_suspended(PEER));
        assert!(t.inner.load().security.trusted.is_empty());
        assert!(audit_text(&t).contains("wrong permanent password"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_changed_key_is_audited_and_never_replaces_the_pinned_one() {
        let (dir, t) = service_trust("changed", true, Some(PW));
        t.accept_new(PEER, &[7; 32]).unwrap();
        let before = t.inner.load().security;
        *lock(&t.grant) = Grant::Pending;
        let pw = t.permanent_password();
        t.admit_new(PEER, pw.as_deref()).unwrap();
        t.accept_new(PEER, &[8; 32]).unwrap();
        t.note_auth(PEER, true);
        assert_eq!(*lock(&t.grant), Grant::KeyChanged);
        assert_eq!(t.inner.load().security, before);
        assert_eq!(t.find_key(&[8; 32]), None);
        assert!(audit_text(&t).contains("key changed"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn password_only_needs_a_long_permanent_password() {
        for (name, pw) in [("none", None), ("short", Some("012345678"))] {
            let (dir, t) = service_trust(name, true, pw);
            let p = t.permanent_password();
            assert!(
                t.admit_new(PEER, p.as_deref())
                    .unwrap_err()
                    .contains("too short/not set")
            );
            assert!(audit_text(&t).contains("permanent password too short/not set"));
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// The 2 s re-check: a new device is not cut off while it logs in, and
    /// loses access with the switch (key changed) or its entry (pinned).
    #[test]
    fn running_sessions_follow_the_switch_and_the_entries() {
        let mut c = ClientConfig::default();
        assert!(!still_allowed(&c, PEER, Grant::Pending));
        c.unattended.allow_password_only = true;
        assert!(still_allowed(&c, PEER, Grant::Pending));
        assert!(!still_allowed(&c, PEER, Grant::Added), "entry revoked");
        assert!(!still_allowed(&c, PEER, Grant::KeyChanged));
        unattended::pin_new(&mut c, PEER, &"ab".repeat(32), 1);
        for g in [Grant::Added, Grant::KeyChanged, Grant::Trusted(PEER)] {
            assert!(still_allowed(&c, PEER, g), "{g:?}");
        }
        // A pinned key under another ID counts with its own entry.
        assert!(still_allowed(&c, 5, Grant::Trusted(PEER)));
        assert!(!still_allowed(&c, PEER, Grant::Trusted(5)));
        c.unattended.allow_password_only = false;
        assert!(still_allowed(&c, PEER, Grant::Added), "key-bound by now");
        assert!(still_allowed(&c, PEER, Grant::Trusted(PEER)));
        assert!(!still_allowed(&c, PEER, Grant::KeyChanged));
        c.unattended.allow = false;
        assert!(!still_allowed(&c, PEER, Grant::Added));
    }

    /// Unattended clipboard follows [unattended] allow_clipboard and
    /// [permissions] clipboard, for text and rich content alike.
    #[test]
    fn unattended_clipboard_policy() {
        let mut cfg = ClientConfig::default();
        cfg.unattended.allow_clipboard = true;
        assert!(clip_allowed(&cfg));
        let p = unattended_policy(&cfg);
        assert!(p.clipboard_text.load(Ordering::Relaxed));
        assert!(p.clipboard_rich.load(Ordering::Relaxed));
        cfg.permissions.clipboard = "deny".into();
        assert!(!clip_allowed(&cfg));
        assert!(
            !unattended_policy(&cfg)
                .clipboard_rich
                .load(Ordering::Relaxed)
        );
        cfg.permissions.clipboard = "allow".into();
        cfg.unattended.allow_clipboard = false;
        assert!(!clip_allowed(&cfg));
        assert!(grants_text(&cfg).contains("clipboard=off"));
    }
}
