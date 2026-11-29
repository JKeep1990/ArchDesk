//! Call runtime (1.11): one call at a time on its own thread. Talks to the
//! primary through the signaling worker (Call* messages), to the media node
//! over one UDP socket (bind ticket, re-bind, keepalive, sealed media), runs
//! the microphone (voice processing) and plays the mix of all participants.
//! The UI reads [`snapshot`] and is poked with `WM_APP_CALL` on changes.

use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use archdesk_audio::worker::{Encoded, Worker, WorkerCfg};
use archdesk_audio::{AudioBackend, Source};
use archdesk_calls::video::{self as vid, Ctrl, RateCtl, Reassembler};
use archdesk_calls::{Engine, Member, Out};

use crate::call_video::{self as cv, CamCtl, CamOut, SourceFactory, VideoFrame};
use archdesk_proto::DeviceId;
use archdesk_proto::calls as cw;
use archdesk_proto::signaling::{self as sig, envelope::Body};

mod events;

/// Posted to the registered windows when the snapshot changed.
pub const WM_APP_CALL: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 0x240;
/// Keepalive to the node (NAT + liveness).
const PING_EVERY: Duration = Duration::from_secs(4);
/// Authenticated re-bind (address changes, Wi-Fi switch).
const REBIND_EVERY: Duration = Duration::from_secs(15);
/// No answer from the node for this long: ask the primary for another node.
const NODE_DEAD: Duration = Duration::from_secs(8);
/// Microphone bitrate (Opus voice, DTX/FEC).
const MIC_KBPS: u32 = 32;
/// Stereo Opus for a shared window's application sound.
const SHARE_AUDIO_KBPS: u32 = 64;

#[derive(Debug, Clone)]
pub enum Cmd {
    Create,
    Join(String),
    JoinId(Vec<u8>),
    /// Repeat the last create / join after a failed connection stage.
    Retry,
    Leave,
    Mute(bool),
    /// Several contacts at once: (id, display name).
    InviteMany(Vec<(DeviceId, String)>),
    /// 1.13: this PC shows the invitation (tell the inviter it rings).
    Ringing {
        call_id: Vec<u8>,
        inviter: u32,
    },
    /// Create a call and invite these contacts once it is joined.
    CreateInvite(Vec<(DeviceId, String)>),
    Answer {
        call_id: Vec<u8>,
        inviter: u32,
        accept: bool,
        /// Join with the microphone muted / the camera on.
        muted: bool,
        camera: bool,
    },
    /// Personal settings for one participant (only what I hear / see;
    /// remembered per contact ID).
    Personal(u8, crate::call_people::Personal),
    /// Forget the personal settings of this participant.
    ResetPersonal(u8),
    /// "Mute everyone else for me" (personal, remembered).
    MuteOthersForMe,
    /// Deafen: hear nobody (Ctrl+D).
    Deafen(bool),
    /// 1.15: host action (`archdesk_proto::calls::MOD_*`).
    Moderate {
        action: u32,
        target: u8,
        hard: bool,
    },
    /// Camera on/off (the UI asked for consent first).
    Camera(bool),
    /// Share a monitor or window (None = stop); `true` = with the PC's
    /// sound (share picker "Share computer sound", see [`share_audio_source`]).
    Share(Option<cv::ShareTarget>, bool),
    /// Switch the call's microphone / speakers live ("" = system default);
    /// only what changed restarts (see [`device_restarts`]).
    Devices {
        mic: String,
        speakers: String,
    },
}

/// Pin state of a participant's key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KeyState {
    /// Same key as last time (or first contact, now pinned).
    #[default]
    Known,
    /// A companion login (main window next to the service): not pinned.
    Unpinned,
    /// Different from the pinned key: no media keys are exchanged.
    Changed,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Tile {
    /// What I hear / see of this person (local, remembered).
    pub personal: crate::call_people::Personal,
    /// 1.15: the host of the call; muted by the host, may not unmute.
    pub host: bool,
    pub hard_muted: bool,
    pub sender: u8,
    pub device_id: u32,
    pub name: String,
    pub muted: bool,
    pub camera: bool,
    pub screen: bool,
    pub speaking: bool,
    pub volume: u32,
    pub key: KeyState,
    /// Loss / late / jitter target of that participant's audio.
    pub loss_pct: f32,
    pub target_ms: u32,
    pub kbps: u32,
}

/// Where an invitation stands (inviter's view).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InviteState {
    Invited,
    Ringing,
    Joined,
    Declined,
    Offline,
    Missed,
    /// 1.12: only the headless service is online there (no ArchDesk app).
    NoApp,
}

#[derive(Debug, Clone, PartialEq)]
pub struct InviteRow {
    pub device_id: u32,
    pub name: String,
    pub state: InviteState,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    /// Joining or in a call.
    pub active: bool,
    pub joined: bool,
    pub call_id: Vec<u8>,
    pub code: String,
    pub me: u8,
    pub creator: u8,
    pub tiles: Vec<Tile>,
    pub muted: bool,
    pub speaking: bool,
    pub camera: bool,
    pub screen: bool,
    /// What is shared ("Screen 1", a window title) and its state note.
    pub share_title: String,
    pub share_note: String,
    /// A whole monitor is shared (the call window hides itself from capture).
    pub share_screen: bool,
    /// Two-person call on a verified direct path (no media node).
    pub direct: bool,
    pub node: String,
    pub rtt_ms: Option<u32>,
    pub since: Option<Instant>,
    /// Last problem ("" = none): mic device, node full, ended reason.
    pub note: String,
    pub ended: Option<String>,
    /// Where connecting stands (`call_stage`), shown while not live.
    pub stage: crate::call_stage::Stage,
    /// Invitations sent from this call.
    pub invites: Vec<InviteRow>,
    /// Hearing nobody (deafened).
    pub deafened: bool,
    /// 1.15: the host muted me and does not allow unmuting; the call is
    /// locked; I am the host.
    pub hard_muted: bool,
    pub locked: bool,
    pub am_host: bool,
    /// The microphone runs without echo cancellation (the Voice Capture DSP
    /// did not open): the call window asks for headphones.
    pub aec_off: bool,
    /// Devices in use ("" = system default), for the device panel.
    pub mic: String,
    pub speakers: String,
}

enum In {
    Cmd(Cmd),
    Sig(Body),
    Err(String),
    Udp(Vec<u8>, Instant, SocketAddr),
    Audio(Encoded),
    /// 1.13: the shared window's application audio.
    ShareAudio(Encoded),
    Cam(CamOut),
}

pub type SendFn = Arc<dyn Fn(Body) -> Option<u64> + Send + Sync>;

/// What a call client needs from its surroundings.
struct Cfg {
    send: Option<SendFn>,
    static_secret: [u8; 32],
    server: String,
    name: String,
    mic: String,
    speakers: String,
    camera: String,
}

struct Ctx {
    cfg: Mutex<Cfg>,
    snap: Mutex<Option<Snapshot>>,
    on_change: Arc<dyn Fn() + Send + Sync>,
    backend: Arc<dyn AudioBackend>,
    video: SourceFactory,
    /// Latest picture per participant (decoded) and of the own camera.
    frames: Mutex<HashMap<u8, VideoFrame>>,
    preview: Mutex<Option<VideoFrame>>,
    share_preview: Mutex<Option<VideoFrame>>,
    throttle: cv::Throttle,
    /// Live call engines (leak check).
    live: std::sync::atomic::AtomicUsize,
}

/// One call runtime (the UI uses the process-wide one; tests run several).
pub struct Client {
    tx: Sender<In>,
    ctx: Arc<Ctx>,
}

impl Client {
    pub fn spawn(
        backend: Arc<dyn AudioBackend>,
        video: SourceFactory,
        on_change: Arc<dyn Fn() + Send + Sync>,
    ) -> Client {
        let ctx = Arc::new(Ctx {
            cfg: Mutex::new(Cfg {
                send: None,
                static_secret: [0; 32],
                server: String::new(),
                name: String::new(),
                mic: String::new(),
                speakers: String::new(),
                camera: String::new(),
            }),
            snap: Mutex::new(None),
            on_change,
            backend,
            video,
            frames: Mutex::new(HashMap::new()),
            preview: Mutex::new(None),
            share_preview: Mutex::new(None),
            throttle: cv::Throttle::new(60),
            live: std::sync::atomic::AtomicUsize::new(0),
        });
        let (tx, rx) = mpsc::channel();
        let (me, c2) = (tx.clone(), Arc::clone(&ctx));
        let _ = std::thread::Builder::new()
            .name("call".into())
            .spawn(move || run(rx, me, c2));
        Client { tx, ctx }
    }

    /// The way to the server, the login identity's X25519 secret, the server URL.
    pub fn set_link(&self, send: SendFn, static_secret: [u8; 32], server: &str) {
        if let Ok(mut c) = self.ctx.cfg.lock() {
            c.send = Some(send);
            c.static_secret = static_secret;
            c.server = server.to_owned();
        }
    }

    /// Display name and devices ("" = default).
    pub fn set_prefs(&self, name: &str, mic: &str, speakers: &str, camera: &str) {
        if let Ok(mut c) = self.ctx.cfg.lock() {
            c.name = name.chars().take(64).collect();
            c.mic = mic.to_owned();
            c.speakers = speakers.to_owned();
            c.camera = camera.to_owned();
        }
    }

    /// Latest picture of participant `sender`.
    pub fn frame(&self, sender: u8) -> Option<VideoFrame> {
        self.ctx.frames.lock().ok()?.get(&sender).cloned()
    }

    /// Latest screen-share picture of participant `sender`.
    pub fn screen(&self, sender: u8) -> Option<VideoFrame> {
        self.ctx
            .frames
            .lock()
            .ok()?
            .get(&skey(sender, cw::KIND_SCREEN))
            .cloned()
    }

    /// What this PC is sharing (small).
    pub fn share_preview(&self) -> Option<VideoFrame> {
        self.ctx.share_preview.lock().ok()?.clone()
    }

    /// Own camera preview.
    pub fn preview(&self) -> Option<VideoFrame> {
        self.ctx.preview.lock().ok()?.clone()
    }

    pub fn command(&self, c: Cmd) {
        let _ = self.tx.send(In::Cmd(c));
    }

    /// Call engines alive in this client (0 after a failed attempt: no leak).
    #[cfg(test)]
    pub fn live_engines(&self) -> usize {
        self.ctx.live.load(Ordering::Relaxed)
    }

    /// Call* message from the server.
    pub fn on_signal(&self, b: Body) {
        let _ = self.tx.send(In::Sig(b));
    }

    /// Error answer to one of our call requests.
    pub fn on_error(&self, msg: String) {
        let _ = self.tx.send(In::Err(msg));
    }

    pub fn snapshot(&self) -> Snapshot {
        self.ctx
            .snap
            .lock()
            .ok()
            .and_then(|s| s.clone())
            .unwrap_or_default()
    }
}

static GLOBAL: std::sync::OnceLock<Client> = std::sync::OnceLock::new();
static WINDOWS: [AtomicIsize; 2] = [AtomicIsize::new(0), AtomicIsize::new(0)];

fn global() -> &'static Client {
    GLOBAL.get_or_init(|| {
        Client::spawn(
            Arc::new(archdesk_media_win::win::audio::WasapiBackend),
            cv::camera_factory(),
            Arc::new(poke),
        )
    })
}

pub fn set_link(send: SendFn, static_secret: [u8; 32], server: &str) {
    global().set_link(send, static_secret, server);
}

pub fn set_prefs(name: &str, mic: &str, speakers: &str, camera: &str) {
    global().set_prefs(name, mic, speakers, camera);
}

pub fn frame(sender: u8) -> Option<VideoFrame> {
    global().frame(sender)
}

pub fn preview() -> Option<VideoFrame> {
    global().preview()
}

pub fn share_preview() -> Option<VideoFrame> {
    global().share_preview()
}

pub fn screen(sender: u8) -> Option<VideoFrame> {
    global().screen(sender)
}

/// Stream key: camera = sender, screen share = sender + 16.
fn skey(sender: u8, kind: u8) -> u8 {
    if kind == cw::KIND_SCREEN {
        sender + 16
    } else {
        sender
    }
}

/// Windows that want `WM_APP_CALL` (main window, call window).
pub fn listen(slot: usize, hwnd: isize) {
    if let Some(w) = WINDOWS.get(slot) {
        w.store(hwnd, Ordering::Relaxed);
    }
}

fn poke() {
    for w in &WINDOWS {
        let h = w.load(Ordering::Relaxed);
        if h != 0 {
            // SAFETY: plain post; a stale handle fails harmlessly.
            unsafe {
                windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                    h as _,
                    WM_APP_CALL,
                    0,
                    0,
                );
            }
        }
    }
}

pub fn snapshot() -> Snapshot {
    global().snapshot()
}

pub fn command(c: Cmd) {
    global().command(c);
}

pub fn on_signal(b: Body) {
    global().on_signal(b);
}

pub fn on_error(msg: String) {
    global().on_error(msg);
}

thread_local! {
    /// The context of the call thread running on this thread.
    static CTX: std::cell::RefCell<Option<Arc<Ctx>>> = const { std::cell::RefCell::new(None) };
}

fn ctx() -> Option<Arc<Ctx>> {
    CTX.with(|c| c.borrow().clone())
}

fn publish(s: Snapshot) {
    let Some(c) = ctx() else { return };
    let changed = c.snap.lock().map(|mut g| {
        let ch = g.as_ref() != Some(&s);
        *g = Some(s);
        ch
    });
    if changed.unwrap_or(false) {
        (c.on_change)();
    }
}

fn with_shared<R>(f: impl FnOnce(&mut Cfg) -> R) -> Option<R> {
    let c = ctx()?;
    let mut g = c.cfg.lock().ok()?;
    Some(f(&mut g))
}

fn send(b: Body) {
    let f = with_shared(|s| s.send.clone()).flatten();
    if let Some(f) = f {
        f(b);
    }
}
fn eph() -> [u8; 32] {
    archdesk_calls::keys::random_key()
}

struct Media {
    sock: Arc<UdpSocket>,
    node: SocketAddr,
    node_id: u32,
    bind_key: Option<[u8; 16]>,
    stop: Arc<AtomicBool>,
    last_rx: Instant,
    last_ping: Instant,
    last_bind: Instant,
    ping_at: Option<Instant>,
    rtt: Option<u32>,
}

impl Drop for Media {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

struct Live {
    engine: Engine,
    media: Option<Media>,
    mic: Option<Worker>,
    _play: Option<Box<dyn std::any::Any + Send>>,
    snap: Snapshot,
    volumes: HashMap<u8, u32>,
    /// Personal settings per sender (from `call_people`, by device ID).
    personal: HashMap<u8, crate::call_people::Personal>,
    bytes: HashMap<u8, (u64, Instant, u32)>,
    keys_state: HashMap<u8, KeyState>,
    last_audio: Option<Instant>,
    // video
    cam: Option<Arc<CamCtl>>,
    frame_id: u16,
    screen: Option<Arc<CamCtl>>,
    /// Process-loopback capture of the shared window's application.
    share_audio: Option<Worker>,
    sframe_id: u16,
    srate: RateCtl,
    rasm: HashMap<u8, Reassembler>,
    /// Decoder per participant; the flag stops late pictures after removal.
    decs: HashMap<u8, (Sender<Vec<u8>>, Arc<AtomicBool>)>,
    keyreq_at: HashMap<u8, Instant>,
    key_sent_at: Option<Instant>,
    rate: RateCtl,
    last_report: Instant,
    /// Per-sender cap of the media node.
    media_kbps: u32,
    /// Two-person calls: direct path to the other participant.
    p2p: Option<P2p>,
    /// Our address as the media node sees it (probe reply).
    srflx: Option<SocketAddr>,
    /// The media node accepted our ticket (reported to the server, 1.14).
    bound: bool,
    /// Since when the call is not a two-person one (direct path hysteresis).
    p2p_off_since: Option<Instant>,
    /// For the call summary: node moves, a direct path was used, most people.
    moves: u32,
    direct_used: bool,
    peak: usize,
}

struct P2p {
    peer: u8,
    cands: Vec<SocketAddr>,
    sent: bool,
    direct: Option<SocketAddr>,
    last_rx: Option<Instant>,
    started: Instant,
    last_probe: Instant,
}

/// Direct path is used while packets arrive on it within this.
const DIRECT_FRESH: Duration = Duration::from_secs(3);
/// The direct path is dropped only after this long without a two-person call.
const P2P_OFF_AFTER: Duration = Duration::from_secs(5);
/// Probing for a direct path lasts this long, then the node stays in use.
const DIRECT_TRY: Duration = Duration::from_secs(20);
const PROBE_EVERY: Duration = Duration::from_millis(500);

impl Drop for Live {
    fn drop(&mut self) {
        if let Some(c) = ctx() {
            c.live.fetch_sub(1, Ordering::Relaxed);
        }
        if let Some(c) = self.cam.take() {
            c.stop.store(true, Ordering::Relaxed);
        }
        if let Some(c) = self.screen.take() {
            c.stop.store(true, Ordering::Relaxed);
        }
        if let Some(c) = ctx() {
            if let Ok(mut f) = c.frames.lock() {
                f.clear();
            }
            if let Ok(mut p) = c.preview.lock() {
                *p = None;
            }
        }
    }
}

/// A hardware H.264 encoder exists (720p for two people).
fn hw_encoder() -> bool {
    static HW: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HW.get_or_init(|| {
        let _com = archdesk_media_win::win::ComGuard::init_mta();
        let _mf = archdesk_media_win::win::MfGuard::start().ok();
        archdesk_media_win::win::encoder::enumerate(
            archdesk_media_win::win::encoder::EncoderPref::Auto,
        )
        .iter()
        .any(|c| c.info.hardware)
    })
}

/// Keyframe requests per participant at most this often.
const KEYREQ_EVERY: Duration = Duration::from_millis(500);
/// Video loss reports.
const REPORT_EVERY: Duration = Duration::from_secs(2);

fn open_media(m: &sig::CallMedia, server: &str, me: Sender<In>) -> Result<Media, String> {
    let node = archdesk_session::net::relay_udp_addr(&m.udp_addr, server)
        .ok_or_else(|| "media node address".to_string())?;
    let sock = UdpSocket::bind(if node.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })
    .map_err(|e| format!("UDP: {e}"))?;
    let _ = sock.set_read_timeout(Some(Duration::from_millis(200)));
    let sock = Arc::new(sock);
    let stop = Arc::new(AtomicBool::new(false));
    let (s2, st2) = (Arc::clone(&sock), Arc::clone(&stop));
    std::thread::Builder::new()
        .name("call-udp".into())
        .spawn(move || {
            let mut buf = vec![0u8; 2048];
            while !st2.load(Ordering::Relaxed) {
                if let Ok((n, from)) = s2.recv_from(&mut buf)
                    && me
                        .send(In::Udp(buf[..n].to_vec(), Instant::now(), from))
                        .is_err()
                {
                    return;
                }
            }
        })
        .map_err(|e| e.to_string())?;
    let _ = sock.send_to(&cw::bind_ticket(&m.ticket), node);
    let now = Instant::now();
    Ok(Media {
        sock,
        node,
        node_id: m.node_id,
        bind_key: m.bind_key.as_slice().try_into().ok(),
        stop,
        last_rx: now,
        last_ping: now,
        last_bind: now,
        ping_at: None,
        rtt: None,
    })
}

fn member_of(m: &sig::CallMember) -> Option<Member> {
    Some(Member {
        device_id: m.device_id,
        sender: u8::try_from(m.sender_id).ok()?,
        name: m.name.clone(),
        static_pub: m.static_pub.as_slice().try_into().ok()?,
        eph_pub: m.eph_pub.as_slice().try_into().ok()?,
        muted: m.muted,
        camera: m.camera,
        screen: m.screen,
        blocked: false,
    })
}

/// Pins participants' keys like hosts (TOFU); a changed key blocks them.
fn key_state(m: &sig::CallMember) -> KeyState {
    let Ok(id) = DeviceId::from_u32(m.device_id) else {
        return KeyState::Unpinned;
    };
    if m.companion {
        return KeyState::Unpinned;
    }
    let pinned = crate::host_keys::pinned(id);
    if pinned.is_empty() {
        crate::host_keys::learn(id, &m.static_pub);
        KeyState::Known
    } else if pinned == m.static_pub {
        KeyState::Known
    } else {
        KeyState::Changed
    }
}

impl Live {
    fn send_media(&mut self, p: &[u8]) {
        let Some(m) = &self.media else { return };
        let now = Instant::now();
        let to = self
            .p2p
            .as_ref()
            .filter(|d| {
                d.last_rx
                    .is_some_and(|t| now.saturating_duration_since(t) < DIRECT_FRESH)
            })
            .and_then(|d| d.direct)
            .unwrap_or(m.node);
        let _ = m.sock.send_to(p, to);
    }

    /// Our candidates: local interfaces (physical LAN adapters first, VPN /
    /// virtual ones dropped) + the node-reflexive address, on the media port.
    fn local_cands(&self) -> Vec<SocketAddr> {
        let Some(m) = &self.media else {
            return Vec::new();
        };
        let port = m.sock.local_addr().map_or(0, |a| a.port());
        let mut v: Vec<SocketAddr> = crate::net_win::local_ipv4s()
            .into_iter()
            .map(|ip| SocketAddr::new(std::net::IpAddr::V4(ip), port))
            .collect();
        if let Some(s) = self.srflx {
            v.insert(0, s);
        }
        v.truncate(8);
        v
    }

    /// Two people: try a direct path (candidates via the pairwise channel,
    /// sealed pings to each candidate; a packet from the peer that opens
    /// with its key proves the path). More people: the node only.
    fn p2p_tick(&mut self, now: Instant) {
        let others: Vec<u8> = self
            .snap
            .tiles
            .iter()
            .filter(|t| t.key != KeyState::Changed)
            .map(|t| t.sender)
            .collect();
        if self.snap.tiles.len() != 1 || others.len() != 1 {
            // A roster blip (rejoin, node move) is not a third person: drop
            // the direct path only when it lasts.
            let since = *self.p2p_off_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= P2P_OFF_AFTER && self.p2p.take().is_some() {
                tracing::info!(
                    tiles = self.snap.tiles.len(),
                    "call: direct path off (not a two-person call)"
                );
            }
            return;
        }
        self.p2p_off_since = None;
        let peer = others[0];
        if self.p2p.as_ref().is_none_or(|p| p.peer != peer) {
            self.p2p = Some(P2p {
                peer,
                cands: Vec::new(),
                sent: false,
                direct: None,
                last_rx: None,
                started: now,
                last_probe: now,
            });
        }
        let ready = self.srflx.is_some()
            || self.p2p.as_ref().is_some_and(|p| {
                now.saturating_duration_since(p.started) >= Duration::from_secs(1)
            });
        if ready && self.p2p.as_ref().is_some_and(|p| !p.sent) {
            let cands = self.local_cands();
            if let Some(o) = self.engine.cands_msg(peer, &cands) {
                self.emit(vec![o]);
                if let Some(p) = self.p2p.as_mut() {
                    p.sent = true;
                }
            }
        }
        let Some(p) = self.p2p.as_ref() else { return };
        let fresh = p
            .last_rx
            .is_some_and(|t| now.saturating_duration_since(t) < DIRECT_FRESH);
        let trying = now.saturating_duration_since(p.started) < DIRECT_TRY;
        if now.saturating_duration_since(p.last_probe)
            < if fresh {
                Duration::from_secs(1)
            } else {
                PROBE_EVERY
            }
        {
            return;
        }
        let targets: Vec<SocketAddr> = match (fresh, p.direct) {
            (true, Some(d)) => vec![d],
            _ if trying => p.cands.clone(),
            _ => Vec::new(),
        };
        if targets.is_empty() {
            return;
        }
        let ping = self.engine.ping();
        if let Some(m) = &self.media {
            for t in targets {
                let _ = m.sock.send_to(&ping, t);
            }
        }
        if let Some(p) = self.p2p.as_mut() {
            p.last_probe = now;
        }
    }

    fn emit(&mut self, outs: Vec<Out>) {
        for o in outs {
            match o {
                Out::Signal { to, payload } => send(Body::CallSignal(sig::CallSignal {
                    call_id: self.snap.call_id.clone(),
                    to_sender: u32::from(to),
                    payload,
                    ..Default::default()
                })),
                Out::Media(p) => self.send_media(&p),
            }
        }
    }

    fn roster(&mut self, members: &[sig::CallMember], creator: u32, now: Instant) {
        let me = self.engine.me();
        let before: Vec<u8> = self.snap.tiles.iter().map(|t| t.sender).collect();
        let mut list = Vec::new();
        for m in members {
            let Some(mut mm) = member_of(m) else { continue };
            if mm.sender != me {
                let st = *self
                    .keys_state
                    .entry(mm.sender)
                    .or_insert_with(|| key_state(m));
                mm.blocked = st == KeyState::Changed;
            }
            list.push(mm);
        }
        self.peak = self.peak.max(members.len());
        let outs = self.engine.on_roster(list, now);
        self.emit(outs);
        self.snap.creator = u8::try_from(creator).unwrap_or(0);
        for r in &mut self.snap.invites {
            if members.iter().any(|m| m.device_id == r.device_id) {
                r.state = InviteState::Joined;
            }
        }
        self.snap.tiles = members
            .iter()
            .filter(|m| m.sender_id != u32::from(me))
            .map(|m| {
                let s = u8::try_from(m.sender_id).unwrap_or(0);
                Tile {
                    sender: s,
                    device_id: m.device_id,
                    name: m.name.clone(),
                    muted: m.muted,
                    camera: m.camera,
                    screen: m.screen,
                    volume: *self.volumes.get(&s).unwrap_or(&100),
                    key: self.keys_state.get(&s).copied().unwrap_or_default(),
                    personal: *self
                        .personal
                        .entry(s)
                        .or_insert_with(|| crate::call_people::get(m.device_id)),
                    host: m.sender_id == creator,
                    hard_muted: m.hard_muted,
                    ..Tile::default()
                }
            })
            .collect();
        if let Some(mine) = members.iter().find(|m| m.sender_id == u32::from(me)) {
            self.snap.hard_muted = mine.hard_muted;
        }
        self.snap.am_host = creator == u32::from(me);
        for t in &mut self.snap.tiles {
            t.volume = t.personal.volume;
            if let Some(p) = self.engine.player(t.sender) {
                p.set_volume(t.personal.volume);
                p.set_muted(t.personal.muted);
            }
        }
        // Newcomers need a keyframe to start; gone / camera-off participants
        // lose their decoder and picture.
        let now_senders: Vec<u8> = self.snap.tiles.iter().map(|t| t.sender).collect();
        if now_senders.iter().any(|s| !before.contains(s)) {
            for c in self.cam.iter().chain(self.screen.iter()) {
                c.force_key.store(true, Ordering::Relaxed);
            }
        }
        let video_on: Vec<u8> = self
            .snap
            .tiles
            .iter()
            .flat_map(|t| {
                [
                    t.camera.then_some(t.sender),
                    t.screen.then_some(skey(t.sender, cw::KIND_SCREEN)),
                ]
            })
            .flatten()
            .collect();
        self.decs.retain(|s, (_, alive)| {
            let keep = video_on.contains(s);
            if !keep {
                alive.store(false, Ordering::Relaxed);
            }
            keep
        });
        self.rasm.retain(|s, _| video_on.contains(s));
        if let Some(c) = ctx()
            && let Ok(mut f) = c.frames.lock()
        {
            f.retain(|s, _| video_on.contains(s));
        }
        let _ = now;
    }

    /// Decoder thread of `sender` (created on its first frame).
    fn decoder(&mut self, sender: u8) -> Option<&Sender<Vec<u8>>> {
        let c = ctx()?;
        let (tx, _) = self.decs.entry(sender).or_insert_with(|| {
            let alive = Arc::new(AtomicBool::new(true));
            let a2 = Arc::clone(&alive);
            let tx = cv::spawn_decoder(Box::new(move |f| {
                if !a2.load(Ordering::Relaxed) {
                    return;
                }
                if let Ok(mut m) = c.frames.lock() {
                    m.insert(sender, f);
                }
                if c.throttle.due() {
                    (c.on_change)();
                }
            }));
            (tx, alive)
        });
        Some(tx)
    }
    /// Personal settings of `sender`: applied to its player, remembered.
    fn set_personal(&mut self, sender: u8, p: crate::call_people::Personal) {
        self.personal.insert(sender, p);
        if let Some(pl) = self.engine.player(sender) {
            pl.set_volume(p.volume);
            pl.set_muted(p.muted);
        }
        if let Some(t) = self.snap.tiles.iter_mut().find(|t| t.sender == sender) {
            t.personal = p;
            t.volume = p.volume;
            crate::call_people::set(t.device_id, p);
        }
    }

    /// Video and control packets (audio went into the players already).
    fn on_media(&mut self, m: archdesk_calls::Media, at: Instant) {
        let h = m.header;
        // "Video off for me": that person's camera / screen is not decoded.
        if matches!(h.kind, cw::KIND_VIDEO | cw::KIND_SCREEN)
            && self.personal.get(&m.sender).is_some_and(|p| p.video_off)
        {
            return;
        }
        match h.kind {
            cw::KIND_VIDEO | cw::KIND_SCREEN => {
                let key = skey(m.sender, h.kind);
                let r = self.rasm.entry(key).or_default();
                match r.push(
                    h.frame,
                    h.frag,
                    h.frags,
                    h.flags & cw::FLAG_KEY != 0,
                    &m.payload,
                    at,
                ) {
                    Some((_, _, payload)) => {
                        if let Some(d) = self.decoder(key) {
                            let _ = d.send(payload);
                        }
                    }
                    None if r.need_key => {
                        let due = self
                            .keyreq_at
                            .get(&key)
                            .is_none_or(|t| at.saturating_duration_since(*t) >= KEYREQ_EVERY);
                        if due {
                            self.keyreq_at.insert(key, at);
                            let o = self.engine.ctrl(&Ctrl::KeyRequest { target: key });
                            self.emit(vec![o]);
                        }
                    }
                    None => {}
                }
            }
            cw::KIND_CTRL => match Ctrl::decode(&m.payload) {
                Some(Ctrl::KeyRequest { target })
                    if target == self.engine.me()
                        || target == skey(self.engine.me(), cw::KIND_SCREEN) =>
                {
                    let due = self.key_sent_at.is_none_or(|t| {
                        at.saturating_duration_since(t) >= Duration::from_millis(500)
                    });
                    let c = if target == self.engine.me() {
                        &self.cam
                    } else {
                        &self.screen
                    };
                    if due && let Some(c) = c {
                        self.key_sent_at = Some(at);
                        c.force_key.store(true, Ordering::Relaxed);
                    }
                }
                Some(Ctrl::Report(v)) => {
                    let me = self.engine.me();
                    if let Some((_, loss)) = v.iter().find(|(s, _)| *s == me)
                        && let Some(k) = self.rate.on_loss(*loss, at)
                        && let Some(c) = &self.cam
                    {
                        c.kbps.store(k, Ordering::Relaxed);
                    }
                    let sk = skey(me, cw::KIND_SCREEN);
                    if let Some((_, loss)) = v.iter().find(|(s, _)| *s == sk)
                        && let Some(k) = self.srate.on_loss(*loss, at)
                        && let Some(c) = &self.screen
                    {
                        c.kbps.store(k, Ordering::Relaxed);
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn start_camera(&mut self, me: &Sender<In>) {
        let Some(c) = ctx() else { return };
        let dev = c.cfg.lock().map(|g| g.camera.clone()).unwrap_or_default();
        let q = vid::quality(self.snap.tiles.len() + 1, self.media_kbps, hw_encoder());
        self.rate.set_max(q.kbps);
        let ctl = Arc::new(CamCtl::default());
        ctl.kbps
            .store(self.rate.kbps.min(q.kbps), Ordering::Relaxed);
        let tx = me.clone();
        cv::spawn_camera(
            Arc::clone(&c.video),
            dev,
            q,
            Arc::clone(&ctl),
            Box::new(move |o| tx.send(In::Cam(o)).is_ok()),
        );
        self.cam = Some(ctl);
    }

    fn stop_camera(&mut self) {
        if let Some(c) = self.cam.take() {
            c.stop.store(true, Ordering::Relaxed);
        }
        if let Some(c) = ctx()
            && let Ok(mut p) = c.preview.lock()
        {
            *p = None;
        }
    }

    fn send_state(&self) {
        send(Body::CallState(sig::CallState {
            call_id: self.snap.call_id.clone(),
            muted: self.snap.muted,
            camera: self.snap.camera,
            screen: self.snap.screen,
            media_bound: self.bound,
        }));
    }

    /// Screen share: most of the per-sender budget; the camera drops to
    /// a small stream meanwhile. `sound`: also the PC's sound.
    fn start_screen(&mut self, target: cv::ShareTarget, sound: bool, me: &Sender<In>) {
        // 1.13 / 2026-11-28: PC sound only with the picker's checkbox.
        if let Some(source) = share_audio_source(
            Some(&target),
            sound,
            std::process::id(),
            crate::share_sources::process_of,
        ) && let Some(be) = ctx().map(|c| Arc::clone(&c.backend))
        {
            tracing::info!(?source, "[calls] sharing the PC sound");
            let tx = me.clone();
            self.share_audio = Some(Worker::spawn(
                be,
                WorkerCfg {
                    source,
                    device: String::new(),
                    channels: 2,
                    voice: false,
                },
                SHARE_AUDIO_KBPS,
                Box::new(move |e| tx.send(In::ShareAudio(e)).is_ok()),
            ));
        }
        let budget = self.media_kbps.saturating_sub(vid::AUDIO_KBPS);
        let cam_kbps = if self.cam.is_some() { 250 } else { 0 };
        let kbps = budget.saturating_sub(cam_kbps).clamp(250, 1200);
        if let Some(c) = &self.cam {
            self.rate.set_max(cam_kbps.max(vid::MIN_KBPS));
            c.kbps.store(self.rate.kbps, Ordering::Relaxed);
        }
        self.srate = RateCtl::new(kbps);
        let ctl = Arc::new(CamCtl::default());
        ctl.kbps.store(kbps, Ordering::Relaxed);
        let tx = me.clone();
        cv::spawn_screen(
            target,
            Arc::clone(&ctl),
            Box::new(move |o| tx.send(In::Cam(o)).is_ok()),
        );
        self.screen = Some(ctl);
    }

    fn stop_screen(&mut self) {
        if let Some(c) = self.screen.take() {
            c.stop.store(true, Ordering::Relaxed);
        }
        self.share_audio = None;
        self.snap.share_title.clear();
        self.snap.share_note.clear();
        self.snap.share_screen = false;
        if let Some(c) = ctx()
            && let Ok(mut p) = c.share_preview.lock()
        {
            *p = None;
        }
        if let Some(c) = &self.cam {
            let q = vid::quality(self.snap.tiles.len() + 1, self.media_kbps, hw_encoder());
            self.rate.set_max(q.kbps);
            self.rate.kbps = q.kbps.min(self.rate.kbps.max(q.kbps / 2));
            c.kbps.store(self.rate.kbps, Ordering::Relaxed);
        }
    }

    fn refresh(&mut self, now: Instant) {
        for t in &mut self.snap.tiles {
            t.speaking = self.engine.speaking(t.sender, now);
            if let Some(p) = self.engine.player(t.sender) {
                let s = p.stats();
                let all = s.received + s.lost;
                t.loss_pct = if all == 0 {
                    0.0
                } else {
                    s.lost as f32 * 100.0 / all as f32
                };
                t.target_ms = s.target_ms;
            }
            if let Some((_, _, k)) = self.bytes.get(&t.sender) {
                t.kbps = *k;
            }
        }
        self.snap.rtt_ms = self.media.as_ref().and_then(|m| m.rtt);
    }
}

impl Live {
    /// One line at the end of a call (no secrets): what happened overall.
    fn summary(&self, reason: &str) {
        let secs = self.snap.since.map_or(0, |s| s.elapsed().as_secs());
        let loss = if self.snap.tiles.is_empty() {
            0.0
        } else {
            self.snap.tiles.iter().map(|t| t.loss_pct).sum::<f32>() / self.snap.tiles.len() as f32
        };
        let jitter = self
            .snap
            .tiles
            .iter()
            .map(|t| t.target_ms)
            .max()
            .unwrap_or(0);
        tracing::info!(
            duration_s = secs,
            node = %self.snap.node,
            moves = self.moves,
            path = if self.direct_used { "p2p+relay" } else { "relay" },
            loss_pct = format!("{loss:.1}"),
            jitter_target_ms = jitter,
            participants = self.peak,
            reason,
            "[calls] call summary"
        );
    }
}

/// What PC sound a share sends: nothing without a share (`None`) or
/// without the checkbox (`sound`); a window = its process tree (`pid_of`
/// the window); a whole screen =
/// everything EXCEPT our own process tree (`own_pid`: the call's voices
/// are never sent back).
pub fn share_audio_source(
    target: Option<&cv::ShareTarget>,
    sound: bool,
    own_pid: u32,
    pid_of: impl Fn(isize) -> Option<u32>,
) -> Option<Source> {
    if !sound {
        return None;
    }
    match *target? {
        cv::ShareTarget::Window { hwnd, .. } => pid_of(hwnd).map(Source::Process),
        cv::ShareTarget::Screen(_) => Some(Source::SystemExcept(own_pid)),
    }
}

/// Which streams a device change restarts: (microphone, playback). The
/// echo canceller uses the speakers as its reference, so new speakers
/// restart the microphone too.
pub fn device_restarts(old: (&str, &str), new: (&str, &str)) -> (bool, bool) {
    let speakers = old.1 != new.1;
    (old.0 != new.0 || speakers, speakers)
}

fn start_audio(live: &mut Live, me: &Sender<In>) {
    // Playback first: the echo canceller needs an active render stream.
    start_play(live);
    start_mic(live, me);
}

/// (Re)starts the call microphone: echo-cancelled against the speakers.
fn start_mic(live: &mut Live, me: &Sender<In>) {
    let (mic, speakers) = with_shared(|s| (s.mic.clone(), s.speakers.clone())).unwrap_or_default();
    let Some(be) = ctx().map(|c| Arc::clone(&c.backend)) else {
        return;
    };
    live.snap.mic.clone_from(&mic);
    let tx = me.clone();
    // The old capture stops before the new one opens the device.
    live.mic = None;
    live.mic = Some(Worker::spawn(
        be,
        WorkerCfg {
            source: Source::Voice,
            device: archdesk_audio::voice_device(&mic, &speakers),
            channels: 1,
            voice: true,
        },
        MIC_KBPS,
        Box::new(move |e| tx.send(In::Audio(e)).is_ok()),
    ));
}

/// (Re)starts the playback of the mix on the call's speakers.
fn start_play(live: &mut Live) {
    let speakers = with_shared(|s| s.speakers.clone()).unwrap_or_default();
    let Some(be) = ctx().map(|c| Arc::clone(&c.backend)) else {
        return;
    };
    live.snap.speakers.clone_from(&speakers);
    // The old stream stops before the new one opens.
    live._play = None;
    match be.start_playback(Arc::clone(&live.engine.mix), &speakers) {
        Ok(g) => live._play = Some(g),
        Err(e) => live.snap.note = e,
    }
}

fn run(rx: Receiver<In>, me: Sender<In>, context: Arc<Ctx>) {
    CTX.with(|c| *c.borrow_mut() = Some(context));
    let mut live: Option<Live> = None;
    let mut pending_eph: Option<[u8; 32]> = None;
    // (muted, camera) for the next join (answered invitation).
    let mut join_opts = (false, false);
    let mut after_join: Vec<(DeviceId, String)> = Vec::new();
    // Connection stage (timeouts, Retry) and what Retry repeats.
    let mut life = crate::call_stage::Lifecycle::default();
    let mut retry: Option<Cmd> = None;
    let mut req_at = Instant::now();
    let mut first_peer_media = false;
    // An automatic retry is being sent (does not re-arm the breaker).
    let mut auto_retry = false;
    // Invitations of a CreateInvite, re-sent when that call is created again.
    let mut invite_list: Vec<(DeviceId, String)> = Vec::new();
    loop {
        let ev = match rx.recv_timeout(Duration::from_millis(200)) {
            Ok(e) => Some(e),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => return,
        };
        let now = Instant::now();
        let (secret, server, name) =
            with_shared(|s| (s.static_secret, s.server.clone(), s.name.clone()))
                .unwrap_or_default();
        let static_pub = archdesk_calls::keys::x25519_pub(&secret);
        match ev {
            Some(In::Cmd(Cmd::Ringing { call_id, inviter })) => {
                if crate::signal::SERVER_CALL_ACK.load(std::sync::atomic::Ordering::Relaxed) {
                    send(Body::CallInviteAnswer(sig::CallInviteAnswer {
                        call_id,
                        inviter_id: inviter,
                        state: 1,
                        ..Default::default()
                    }));
                }
            }
            Some(In::Cmd(Cmd::CreateInvite(list))) => {
                invite_list.clone_from(&list);
                after_join = list;
                let _ = me.send(In::Cmd(Cmd::Create));
            }
            Some(In::Cmd(Cmd::Retry)) => {
                life.manual();
                if let Some(c) = retry.clone() {
                    tracing::info!("[calls] retry (user)");
                    let _ = me.send(In::Cmd(c));
                }
            }
            Some(In::Cmd(Cmd::Create)) => {
                let e = eph();
                pending_eph = Some(e);
                live = None;
                retry = Some(Cmd::Create);
                req_at = now;
                first_peer_media = false;
                if !std::mem::take(&mut auto_retry) {
                    life.manual();
                } else if after_join.is_empty() {
                    after_join.clone_from(&invite_list);
                }
                life.step(crate::call_stage::Ev::Requested, now);
                tracing::info!(
                    nodes = crate::relay_nodes::for_connect().len(),
                    "[calls] create request sent"
                );
                publish(Snapshot {
                    active: true,
                    stage: life.stage.clone(),
                    ..Snapshot::default()
                });
                send(Body::CallCreate(sig::CallCreate {
                    name,
                    static_pub: static_pub.to_vec(),
                    eph_pub: archdesk_calls::keys::x25519_pub(&e).to_vec(),
                    node_rtts: crate::relay_nodes::for_connect(),
                    reports_bound: true,
                }));
            }
            Some(In::Cmd(c @ (Cmd::Join(_) | Cmd::JoinId(_)))) => {
                let e = eph();
                pending_eph = Some(e);
                if let Some(l) = &live {
                    send(Body::CallLeave(sig::CallLeave {
                        call_id: l.snap.call_id.clone(),
                    }));
                }
                live = None;
                retry = Some(c.clone());
                req_at = now;
                first_peer_media = false;
                if !std::mem::take(&mut auto_retry) {
                    life.manual();
                }
                life.step(crate::call_stage::Ev::Requested, now);
                tracing::info!(
                    by_code = matches!(c, Cmd::Join(_)),
                    "[calls] join request sent"
                );
                publish(Snapshot {
                    active: true,
                    stage: life.stage.clone(),
                    ..Snapshot::default()
                });
                let (code, call_id) = match c {
                    Cmd::Join(code) => (code, Vec::new()),
                    Cmd::JoinId(id) => (String::new(), id),
                    _ => unreachable!(),
                };
                send(Body::CallJoin(sig::CallJoin {
                    code,
                    call_id,
                    name,
                    static_pub: static_pub.to_vec(),
                    eph_pub: archdesk_calls::keys::x25519_pub(&e).to_vec(),
                    node_rtts: crate::relay_nodes::for_connect(),
                    reports_bound: true,
                }));
            }
            Some(In::Cmd(Cmd::Leave)) => {
                if let Some(l) = live.take() {
                    l.summary("left");
                    send(Body::CallLeave(sig::CallLeave {
                        call_id: l.snap.call_id.clone(),
                    }));
                    crate::call_history::record(&l.snap);
                }
                pending_eph = None;
                life.step(crate::call_stage::Ev::Left, now);
                retry = None;
                publish(Snapshot::default());
            }
            Some(In::Cmd(Cmd::Mute(on))) => {
                if let Some(l) = live.as_mut() {
                    if !on && l.snap.hard_muted {
                        // The host does not allow unmuting (yet).
                        l.snap.note = crate::strings::tr(crate::strings::S::CallHardMuted).into();
                    } else {
                        l.snap.muted = on;
                        l.send_state();
                    }
                }
            }
            Some(In::Cmd(Cmd::Personal(s, p))) => {
                if let Some(l) = live.as_mut() {
                    l.set_personal(s, p);
                }
            }
            Some(In::Cmd(Cmd::ResetPersonal(s))) => {
                if let Some(l) = live.as_mut() {
                    l.set_personal(s, crate::call_people::Personal::default());
                }
            }
            Some(In::Cmd(Cmd::MuteOthersForMe)) => {
                if let Some(l) = live.as_mut() {
                    let all: Vec<(u8, crate::call_people::Personal)> = l
                        .snap
                        .tiles
                        .iter()
                        .map(|t| (t.sender, t.personal))
                        .collect();
                    for (s, p) in all {
                        l.set_personal(s, crate::call_people::Personal { muted: true, ..p });
                    }
                }
            }
            Some(In::Cmd(Cmd::Deafen(on))) => {
                if let Some(l) = live.as_mut() {
                    l.snap.deafened = on;
                    l.engine.mix.set_muted(on);
                }
            }
            Some(In::Cmd(Cmd::Moderate {
                action,
                target,
                hard,
            })) => {
                if let Some(l) = live.as_ref() {
                    send(Body::CallModerate(sig::CallModerate {
                        call_id: l.snap.call_id.clone(),
                        action,
                        target_sender: u32::from(target),
                        hard,
                    }));
                }
            }
            Some(In::Sig(Body::CallModerated(m))) => {
                if let Some(l) = live.as_mut()
                    && l.snap.call_id == m.call_id
                {
                    l.on_moderated(&m, &me);
                }
            }
            Some(In::Cmd(Cmd::Camera(on))) => {
                if let Some(l) = live.as_mut() {
                    if on && l.cam.is_none() {
                        l.start_camera(&me);
                    } else if !on {
                        l.stop_camera();
                    }
                    l.snap.camera = on;
                    l.send_state();
                }
            }
            Some(In::Cmd(Cmd::Share(target, sound))) => {
                if let Some(l) = live.as_mut() {
                    l.on_share(target, sound, &me);
                }
            }
            Some(In::Cmd(Cmd::Devices { mic, speakers })) => {
                let old = with_shared(|s| {
                    let old = (s.mic.clone(), s.speakers.clone());
                    s.mic.clone_from(&mic);
                    s.speakers.clone_from(&speakers);
                    old
                })
                .unwrap_or_default();
                let (m, p) = device_restarts((&old.0, &old.1), (&mic, &speakers));
                tracing::info!(
                    mic_restart = m,
                    playback_restart = p,
                    "[calls] devices changed"
                );
                if let Some(l) = live.as_mut() {
                    if p {
                        start_play(l);
                    }
                    if m {
                        start_mic(l, &me);
                    }
                }
            }
            Some(In::Cam(o)) => {
                if let Some(l) = live.as_mut() {
                    l.on_cam(o);
                }
            }
            Some(In::Cmd(Cmd::InviteMany(list))) => {
                if let Some(l) = live.as_mut() {
                    l.invite_many(list);
                }
            }
            Some(In::Cmd(Cmd::Answer {
                call_id,
                inviter,
                accept,
                muted,
                camera,
            })) => {
                join_opts = (muted, camera);
                send(Body::CallInviteAnswer(sig::CallInviteAnswer {
                    call_id: call_id.clone(),
                    inviter_id: inviter,
                    accept,
                    ..Default::default()
                }));
                if accept {
                    let _ = me.send(In::Cmd(Cmd::JoinId(call_id)));
                }
            }
            Some(In::Sig(Body::CallJoined(j))) => {
                let Some(e) = pending_eph.take() else {
                    continue;
                };
                let sender = u8::try_from(j.sender_id).unwrap_or(0);
                let handle = j.media.as_ref().map_or(0, |m| m.handle);
                if let Some(c) = ctx() {
                    c.live.fetch_add(1, Ordering::Relaxed);
                }
                let mut l = Live::joined(&j, sender, handle, secret, e, now);
                if let Some(m) = &j.media {
                    l.snap.node = m.node_name.clone();
                    match open_media(m, &server, me.clone()) {
                        Ok(md) => {
                            // Our node-reflexive address (direct-path candidate).
                            let _ = md
                                .sock
                                .send_to(&archdesk_proto::relay::probe(u64::from(sender)), md.node);
                            l.media = Some(md);
                        }
                        Err(e) => l.snap.note = e,
                    }
                }
                tracing::info!(
                    ms = now.saturating_duration_since(req_at).as_millis() as u64,
                    members = j.roster.len(),
                    node = j.media.as_ref().map_or("(none)", |m| m.node_name.as_str()),
                    node_id = j.media.as_ref().map_or(0, |m| m.node_id),
                    media_open = l.media.is_some(),
                    "[calls] joined; ticket sent to the media node"
                );
                life.step(
                    crate::call_stage::Ev::Others(j.roster.len().saturating_sub(1)),
                    now,
                );
                life.step(
                    crate::call_stage::Ev::Joined {
                        media: l.media.is_some(),
                    },
                    now,
                );
                // Retry: the creator alone makes a new call; others rejoin.
                retry = Some(if j.creator_sender == j.sender_id && j.roster.len() <= 1 {
                    Cmd::Create
                } else {
                    Cmd::JoinId(j.call_id.clone())
                });
                l.roster(&j.roster, j.creator_sender, now);
                start_audio(&mut l, &me);
                let (m, c) = std::mem::take(&mut join_opts);
                if m || c {
                    l.snap.muted = m;
                    if c {
                        l.start_camera(&me);
                        l.snap.camera = true;
                    }
                    l.send_state();
                }
                live = Some(l);
                if !after_join.is_empty() {
                    let _ = me.send(In::Cmd(Cmd::InviteMany(std::mem::take(&mut after_join))));
                }
            }
            Some(In::Sig(Body::CallRoster(r))) => {
                if let Some(l) = live.as_mut()
                    && l.snap.call_id == r.call_id
                {
                    l.roster(&r.members, r.creator_sender, now);
                }
            }
            Some(In::Sig(Body::CallSignal(s))) => {
                if let Some(l) = live.as_mut() {
                    let from = u8::try_from(s.from_sender).unwrap_or(0);
                    if let Some(archdesk_calls::Signal::Cands(c)) =
                        l.engine.on_signal(from, &s.payload, now)
                        && let Some(p) = l.p2p.as_mut()
                        && p.peer == from
                    {
                        p.cands = c;
                        p.started = now;
                    }
                }
            }
            Some(In::Sig(Body::CallMediaUpdate(u))) => {
                if let Some(l) = live.as_mut() {
                    l.moves += 1;
                }
                if let Some(l) = live.as_mut()
                    && let Some(m) = &u.media
                {
                    l.engine.set_handle(m.handle);
                    l.media_kbps = m.max_kbps;
                    l.snap.node = m.node_name.clone();
                    for c in l.cam.iter().chain(l.screen.iter()) {
                        c.force_key.store(true, Ordering::Relaxed);
                    }
                    l.media = None;
                    match open_media(m, &server, me.clone()) {
                        Ok(md) => l.media = Some(md),
                        Err(e) => l.snap.note = e,
                    }
                }
            }
            Some(In::Sig(Body::CallEnded(e))) => {
                if let Some(l) = live.take() {
                    l.summary(&e.reason);
                    crate::call_history::record(&l.snap);
                }
                pending_eph = None;
                publish(Snapshot {
                    ended: Some(e.reason),
                    ..Snapshot::default()
                });
                continue;
            }
            Some(In::Sig(Body::CallInviteAnswer(a))) => {
                if let Some(l) = live.as_mut() {
                    l.on_invite_answer(&a);
                }
            }
            Some(In::Sig(_)) => {}
            Some(In::Err(msg)) => {
                tracing::warn!(error = %msg, joined = live.is_some(), "[calls] server error");
                if let Some(l) = live.as_mut() {
                    l.snap.note = msg;
                } else if pending_eph.take().is_some() {
                    publish(Snapshot {
                        ended: Some(msg),
                        ..Snapshot::default()
                    });
                    continue;
                }
            }
            Some(In::Udp(p, at, from)) => {
                if let Some(l) = live.as_mut()
                    && l.on_udp(&mut life, &p, at, from).is_break()
                {
                    continue;
                }
            }
            Some(In::ShareAudio(e)) => {
                if let Some(l) = live.as_mut()
                    && l.share_audio.is_some()
                {
                    let o = l.engine.share_audio(&e);
                    l.emit(vec![o]);
                }
            }
            Some(In::Audio(e)) => {
                if let Some(l) = live.as_mut() {
                    l.last_audio = Some(now);
                    if !l.snap.muted {
                        let o = l.engine.audio(&e);
                        l.emit(vec![o]);
                    }
                }
            }
            None => {}
        }
        // Connection stage: timeouts (no answer, unreachable node) and progress.
        if let Some(l) = live.as_ref() {
            life.step(
                crate::call_stage::Ev::Others(l.engine.members().count()),
                now,
            );
            if l.engine.stats.opened > 0 {
                if !first_peer_media {
                    first_peer_media = true;
                    tracing::info!(
                        ms = now.saturating_duration_since(req_at).as_millis() as u64,
                        "[calls] first media from a participant"
                    );
                }
                life.step(crate::call_stage::Ev::PeerMedia, now);
            }
        }
        let before = life.stage.clone();
        if let Some(s) = life.step(crate::call_stage::Ev::Tick, now) {
            tracing::warn!(stage = ?s, after_ms = now.saturating_duration_since(req_at).as_millis() as u64, "[calls] connection stage failed");
            // Tear everything down (socket, workers, ticket, membership): the
            // user can start / join / answer another call at once.
            if let Some(l) = live.take() {
                send(Body::CallLeave(sig::CallLeave {
                    call_id: l.snap.call_id.clone(),
                }));
            }
            pending_eph = None;
            publish(Snapshot {
                active: true,
                stage: s,
                ..Snapshot::default()
            });
        } else if live.is_none() && life.take_due_retry(now) {
            if let Some(c) = retry.clone() {
                tracing::info!(n = life.auto, "[calls] automatic retry");
                auto_retry = true;
                let _ = me.send(In::Cmd(c));
            }
        } else if before != life.stage {
            tracing::info!(stage = ?life.stage, "[calls] stage");
        }
        // Timers: key switch, keepalive, re-bind, node liveness, video reports.
        if let Some(l) = live.as_mut() {
            l.tick(&life, now);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(what: &str, secs: u64, f: impl Fn() -> bool) {
        let end = Instant::now() + Duration::from_secs(secs);
        while !f() {
            assert!(Instant::now() < end, "timed out: {what}");
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn quiet_client() -> Client {
        let be: Arc<dyn AudioBackend> =
            Arc::new(archdesk_audio::fake::SynthBackend::new(48_000, 1, 440.0));
        let video: SourceFactory = Arc::new(|_, w, h, fps| {
            Ok(Box::new(cv::Synthetic::new(w, h, fps)) as Box<dyn cv::VideoSource>)
        });
        Client::spawn(be, video, Arc::new(|| {}))
    }

    /// A server that never answers (the "stuck on Connecting" case): the
    /// attempt fails after the contact deadline with a readable stage,
    /// nothing stays alive, an automatic retry follows, Cancel ends it.
    #[test]
    fn stuck_attempt_times_out_and_frees_everything() {
        let c = quiet_client();
        c.set_link(Arc::new(|_| None), [7; 32], "ws://127.0.0.1:9/ws");
        c.command(Cmd::Create);
        wait("contacting", 2, || {
            c.snapshot().stage == crate::call_stage::Stage::Contacting
        });
        wait("failed (no answer)", 15, || {
            matches!(c.snapshot().stage, crate::call_stage::Stage::Failed(_))
        });
        let s = c.snapshot();
        assert!(s.active && !s.joined, "window stays with Retry / Cancel");
        assert_eq!(c.live_engines(), 0);
        // Circuit breaker: the first automatic retry after 1 s.
        wait("automatic retry", 4, || {
            c.snapshot().stage == crate::call_stage::Stage::Contacting
        });
        c.command(Cmd::Leave);
        wait("cancelled", 3, || !c.snapshot().active);
        assert_eq!(c.live_engines(), 0);
    }

    /// The server answers but its media node does not (UDP blocked / node
    /// down / stale node): binding fails, the membership is left and the
    /// engine (socket, workers) is gone.
    #[test]
    fn unreachable_media_node_ends_in_a_clear_error() {
        let dir = std::env::temp_dir().join(format!("archdesk-call-dead-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::host_keys::init(&dir);
        crate::call_history::init(&dir);
        let free = || {
            std::net::UdpSocket::bind("127.0.0.1:0")
                .unwrap()
                .local_addr()
                .unwrap()
                .port()
        };
        let (port, dead) = (free(), free());
        let mut cfg = archdesk_server::ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            admin_listen: String::new(),
            database: dir.join("server.redb"),
            pow_bits: 8,
            ..Default::default()
        };
        cfg.limits.register_per_ip_per_hour = 100;
        cfg.relay.udp_listen = format!("127.0.0.1:{port}");
        // Clients are sent to a port where nothing answers.
        cfg.relay.public_addr = format!("127.0.0.1:{dead}");
        cfg.relay.probe_listen = String::new();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = rt
            .block_on(tokio::net::TcpListener::bind(cfg.listen))
            .unwrap();
        let url = format!("ws://{}/ws", listener.local_addr().unwrap());
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server = rt.spawn(archdesk_server::run(cfg, listener, async move {
            let _ = stop_rx.await;
        }));
        let c = Arc::new(quiet_client());
        let path = dir.join("a.bin");
        let (mut ident, _) = crate::identity::Identity::load_or_create(&path).unwrap();
        let c2 = Arc::clone(&c);
        let sink: crate::signal::Sink = Arc::new(move |e| {
            if let Some(archdesk_proto::signaling::Envelope { body: Some(b), .. }) = e {
                match b {
                    Body::CallJoined(_)
                    | Body::CallRoster(_)
                    | Body::CallEnded(_)
                    | Body::CallSignal(_)
                    | Body::CallMediaUpdate(_) => c2.on_signal(b),
                    Body::Error(e) => c2.on_error(e.message),
                    _ => {}
                }
            }
        });
        let s = crate::signal::login_with(&url, &mut ident, &path, Some(sink)).unwrap();
        let s = Arc::new(Mutex::new(s));
        c.set_link(
            Arc::new(move |b| s.lock().ok()?.send(b).ok()),
            ident.x25519_secret(),
            &url,
        );
        c.command(Cmd::Create);
        wait("binding", 10, || {
            c.snapshot().stage == crate::call_stage::Stage::Binding
        });
        assert_eq!(c.live_engines(), 1);
        wait("failed (node unreachable)", 15, || {
            matches!(c.snapshot().stage, crate::call_stage::Stage::Failed(_))
        });
        assert_eq!(c.live_engines(), 0, "engine, socket and workers gone");
        assert!(!c.snapshot().joined);
        c.command(Cmd::Leave);
        let _ = stop_tx.send(());
        let _ = rt.block_on(server);
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// Busy switch: accepting an invitation while in a call leaves the old
    /// call (CallLeave: the server drops the membership, the empty call ends)
    /// and releases its engine; exactly one engine stays, in the new call.
    #[test]
    fn accepting_while_in_a_call_switches_calls_cleanly() {
        let dir = std::env::temp_dir().join(format!("archdesk-call-switch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::host_keys::init(&dir);
        crate::call_history::init(&dir);
        let port = std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut cfg = archdesk_server::ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            admin_listen: String::new(),
            database: dir.join("server.redb"),
            pow_bits: 8,
            ..Default::default()
        };
        cfg.limits.register_per_ip_per_hour = 100;
        cfg.relay.udp_listen = format!("127.0.0.1:{port}");
        cfg.relay.public_addr = format!("127.0.0.1:{port}");
        cfg.relay.probe_listen = String::new();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = rt
            .block_on(tokio::net::TcpListener::bind(cfg.listen))
            .unwrap();
        let url = format!("ws://{}/ws", listener.local_addr().unwrap());
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server = rt.spawn(archdesk_server::run(cfg, listener, async move {
            let _ = stop_rx.await;
        }));
        let client = |name: &str| {
            let c = Arc::new(quiet_client());
            let path = dir.join(format!("{name}.bin"));
            let (mut ident, _) = crate::identity::Identity::load_or_create(&path).unwrap();
            let c2 = Arc::clone(&c);
            let sink: crate::signal::Sink = Arc::new(move |e| {
                if let Some(archdesk_proto::signaling::Envelope { body: Some(b), .. }) = e {
                    match b {
                        Body::CallJoined(_)
                        | Body::CallRoster(_)
                        | Body::CallEnded(_)
                        | Body::CallSignal(_)
                        | Body::CallMediaUpdate(_)
                        | Body::CallInviteAnswer(_) => c2.on_signal(b),
                        Body::Error(e) => c2.on_error(e.message),
                        _ => {}
                    }
                }
            });
            let s = crate::signal::login_with(&url, &mut ident, &path, Some(sink)).unwrap();
            let id = s.device_id;
            let s = Arc::new(Mutex::new(s));
            c.set_link(
                Arc::new(move |b| s.lock().ok()?.send(b).ok()),
                ident.x25519_secret(),
                &url,
            );
            c.set_prefs(name, "", "", "");
            (c, id)
        };
        let (a, _) = client("Anna");
        let (b, bid) = client("Bob");
        let (d, _) = client("Dan");
        a.command(Cmd::Create);
        wait("A in call 1", 10, || a.snapshot().joined);
        let first = a.snapshot();
        b.command(Cmd::Create);
        wait("B in call 2", 10, || b.snapshot().joined);
        let second = b.snapshot().call_id;
        assert_ne!(first.call_id, second);
        // A accepts B's invitation while in call 1.
        a.command(Cmd::Answer {
            call_id: second.clone(),
            inviter: bid.get(),
            accept: true,
            muted: false,
            camera: false,
        });
        wait("A in call 2", 10, || {
            let s = a.snapshot();
            s.joined && s.call_id == second
        });
        wait("both in call 2", 10, || b.snapshot().tiles.len() == 1);
        assert_eq!(a.live_engines(), 1, "the old engine is gone");
        // Call 1 had only A: it ended on the server (no double membership).
        d.command(Cmd::Join(first.code.clone()));
        wait("call 1 gone", 10, || {
            d.snapshot().ended.is_some() || !d.snapshot().active
        });
        assert!(!d.snapshot().joined);
        a.command(Cmd::Leave);
        b.command(Cmd::Leave);
        let _ = stop_tx.send(());
        let _ = rt.block_on(server);
        let _ = std::fs::remove_dir_all(&dir);
    }
    /// Two call clients (synthetic microphones) against an in-process
    /// server with its UDP relay: create -> code -> join, both rosters, audio
    /// flows end to end through the SFU (speaking ring on the other side),
    /// mute reaches the other side, leave shrinks the roster, history kept.
    #[test]
    fn two_clients_call_through_the_server_sfu() {
        let dir = std::env::temp_dir().join(format!("archdesk-call-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        crate::host_keys::init(&dir);
        crate::call_history::init(&dir);
        let port = std::net::UdpSocket::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut cfg = archdesk_server::ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            admin_listen: String::new(),
            database: dir.join("server.redb"),
            pow_bits: 8,
            ..Default::default()
        };
        cfg.limits.register_per_ip_per_hour = 100;
        cfg.relay.udp_listen = format!("127.0.0.1:{port}");
        cfg.relay.public_addr = format!("127.0.0.1:{port}");
        cfg.relay.probe_listen = String::new();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = rt
            .block_on(tokio::net::TcpListener::bind(cfg.listen))
            .unwrap();
        let url = format!("ws://{}/ws", listener.local_addr().unwrap());
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server = rt.spawn(archdesk_server::run(cfg, listener, async move {
            let _ = stop_rx.await;
        }));

        let client = |name: &str, hz: f32| {
            let be: Arc<dyn AudioBackend> =
                Arc::new(archdesk_audio::fake::SynthBackend::new(48_000, 1, hz));
            let video: SourceFactory = Arc::new(|_, w, h, fps| {
                Ok(Box::new(cv::Synthetic::new(w, h, fps)) as Box<dyn cv::VideoSource>)
            });
            let c = Arc::new(Client::spawn(be, video, Arc::new(|| {})));
            let path = dir.join(format!("{name}.bin"));
            let (mut ident, _) = crate::identity::Identity::load_or_create(&path).unwrap();
            let c2 = Arc::clone(&c);
            let sink: crate::signal::Sink = Arc::new(move |e| {
                if let Some(Envelope { body: Some(b), .. }) = e {
                    match b {
                        Body::CallJoined(_)
                        | Body::CallRoster(_)
                        | Body::CallEnded(_)
                        | Body::CallSignal(_)
                        | Body::CallMediaUpdate(_)
                        | Body::CallInviteAnswer(_) => c2.on_signal(b),
                        Body::Error(e) => c2.on_error(e.message),
                        _ => {}
                    }
                }
            });
            let s = crate::signal::login_with(&url, &mut ident, &path, Some(sink)).unwrap();
            let s = Arc::new(Mutex::new(s));
            c.set_link(
                Arc::new(move |b| s.lock().ok()?.send(b).ok()),
                ident.x25519_secret(),
                &url,
            );
            c.set_prefs(name, "", "", "");
            c
        };
        use archdesk_proto::signaling::Envelope;
        let a = client("Anna", 330.0);
        let b = client("Bob", 550.0);
        a.command(Cmd::Create);
        wait("A joined", 10, || a.snapshot().joined);
        let code = a.snapshot().code;
        assert_eq!(code.len(), 7, "{code}");
        b.command(Cmd::Join(code.clone()));
        wait("both rosters", 10, || {
            a.snapshot().tiles.len() == 1 && b.snapshot().tiles.len() == 1
        });
        assert_eq!(b.snapshot().tiles[0].name, "Anna");
        // Synthetic microphones: each side hears the other (SFU fan-out, E2E keys).
        wait("A heard at B", 15, || {
            b.snapshot().tiles.first().is_some_and(|t| t.speaking)
        });
        wait("B heard at A", 15, || {
            a.snapshot().tiles.first().is_some_and(|t| t.speaking)
        });
        // Two people: a verified direct path replaces the node; audio keeps flowing.
        wait("direct path", 20, || {
            a.snapshot().direct && b.snapshot().direct
        });
        wait("A heard at B (direct)", 10, || {
            b.snapshot().tiles.first().is_some_and(|t| t.speaking)
        });
        // Video: A's (synthetic) camera -> H.264 -> SFU -> B's decoder -> picture.
        a.command(Cmd::Camera(true));
        wait("camera flag at B", 10, || {
            b.snapshot().tiles.first().is_some_and(|t| t.camera)
        });
        wait("A's preview", 10, || a.preview().is_some());
        let sa = b.snapshot().tiles[0].sender;
        wait("A's picture at B", 20, || {
            b.frame(sa)
                .is_some_and(|f| f.w > 0 && f.px.len() == (f.w * f.h * 4) as usize)
        });
        a.command(Cmd::Camera(false));
        wait("camera off at B", 10, || {
            b.snapshot().tiles.first().is_some_and(|t| !t.camera)
        });
        wait("picture dropped", 10, || b.frame(sa).is_none());
        // Mute travels through the roster.
        a.command(Cmd::Mute(true));
        wait("mute seen", 10, || {
            b.snapshot().tiles.first().is_some_and(|t| t.muted)
        });
        // B leaves: A's grid shrinks; B is idle again with a history entry.
        b.command(Cmd::Leave);
        wait("roster shrinks", 10, || a.snapshot().tiles.is_empty());
        wait("B idle", 10, || !b.snapshot().active);
        assert!(!crate::call_history::load().is_empty());
        a.command(Cmd::Leave);
        let _ = stop_tx.send(());
        let _ = rt.block_on(server);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod share_sound_tests {
    use super::*;

    #[test]
    fn pc_sound_needs_a_share_and_the_checkbox() {
        let pid_of = |h: isize| (h == 0x42).then_some(4242);
        let win = cv::ShareTarget::Window {
            hwnd: 0x42,
            cursor: true,
        };
        let screen = cv::ShareTarget::Screen(0);
        // No share: no share-audio worker, box or not.
        assert_eq!(share_audio_source(None, true, 7, pid_of), None);
        assert_eq!(share_audio_source(None, false, 7, pid_of), None);
        // A share without the box: none.
        assert_eq!(share_audio_source(Some(&win), false, 7, pid_of), None);
        assert_eq!(share_audio_source(Some(&screen), false, 7, pid_of), None);
        // With the box: the window's process tree / everything but us.
        assert_eq!(
            share_audio_source(Some(&win), true, 7, pid_of),
            Some(Source::Process(4242))
        );
        assert_eq!(
            share_audio_source(Some(&screen), true, 7, pid_of),
            Some(Source::SystemExcept(7))
        );
        // A window whose process is gone: none (the share continues).
        let gone = cv::ShareTarget::Window {
            hwnd: 0x99,
            cursor: false,
        };
        assert_eq!(share_audio_source(Some(&gone), true, 7, pid_of), None);
        // Off by default in the config.
        assert!(
            !archdesk_config::config::ClientConfig::default()
                .calls
                .share_sound
        );
    }

    #[test]
    fn device_changes_restart_only_what_is_needed() {
        assert_eq!(device_restarts(("", ""), ("", "")), (false, false));
        assert_eq!(device_restarts(("", ""), ("m", "")), (true, false));
        // New speakers: playback and the echo-cancelled microphone.
        assert_eq!(device_restarts(("m", ""), ("m", "s")), (true, true));
    }
}
