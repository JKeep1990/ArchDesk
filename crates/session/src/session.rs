//! Session engine: one thread per session drives the handshake, PAKE,
//! consent, media and input over whichever path works (P2P, UDP relay,
//! WebSocket relay). All inputs arrive on one channel, so the thread sleeps
//! until a packet, a command or the next timer.
//!
//! Paths: packets are sealed independently of the path, so a session moves
//! between P2P and relay (and survives NAT rebinding) without a new
//! handshake. While no path is confirmed, packets go out on every path;
//! duplicates are dropped by the replay window. Silence longer than
//! [`reconnect_after`] (>= 3 s, 4 x the smoothed RTT) = "reconnecting"
//! (keepalives on all paths, relay re-bind with backoff), longer than
//! `Config::resume_grace` (default 3 min) = end. Keys and state survive the
//! silence, so a peer that comes back on a new network resumes without a
//! new handshake.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use archdesk_proto::peer::{self, PeerMessage, peer_message::Body as Pb};
use archdesk_proto::relay as rw;
use prost::Message;

use crate::arq::{ArqRecv, ArqSend};
use crate::audio::{self, Audio, AudioCmd, AudioOpts, AudioPolicy, AudioStatus, CH_AUDIO};
use crate::cc::{Congestion, DelayMeter, Flight, RateCtl, flight_limit, forward_queued, rate_lag};
use crate::crypto::{Confirm, Handshake, Pake, Tunnel, ct_eq};
use crate::ice::{self, Agent, LocalView, MAIN_SOCK, V6_SOCK};
use crate::net::{Endpoint, NatReport, NatSummary, PathKind, Rendezvous, Sock, WsConnect, WsLink};
use crate::video::{self, Frame, Reassembler};
use crate::wire::{self, *};
use crate::xfer::{
    self, ChatLimiter, ClipSettings, FilesCmd, FilesEvent, FilesIn, Flow, HostPolicy, Outbound,
};

const ALIVE: Duration = Duration::from_millis(2500);
const RELAY_ALIVE: Duration = Duration::from_secs(12);
const SETUP_TIMEOUT: Duration = Duration::from_secs(20);
const CONSENT_TIMEOUT: Duration = Duration::from_secs(30);
const UDP_KEEPALIVE: Duration = Duration::from_secs(10);
const WS_KEEPALIVE: Duration = Duration::from_secs(20);
/// A verified direct pair without authenticated traffic for this long is
/// dropped in favour of the (warm) relay; shorter than `reconnect_after`, so
/// falling back is invisible. Scales with the pair's RTT (2 x sRTT) up to
/// [`DIRECT_ALIVE_MAX`]: a ~1 s VPN path is not "dead" after 1 s of silence.
const DIRECT_ALIVE: Duration = Duration::from_millis(1000);
const DIRECT_ALIVE_MAX: Duration = Duration::from_millis(3000);
/// RTT measurement challenges on the best direct pair: while on the relay
/// (confirmation for [`crate::pathsel`], keeps the pair alive) / on direct.
const MEASURE_ON_RELAY: Duration = Duration::from_millis(500);
const MEASURE_ON_DIRECT: Duration = Duration::from_millis(1000);
/// On the relay with a LAN-like LAN pair and no hold: the
/// [`crate::pathsel::CONFIRM_LAN`] answers come in fast.
const MEASURE_LAN_ON_RELAY: Duration = Duration::from_millis(200);
/// Baseline RTT window for the in-flight cap and the delay backoff (reset
/// when the path changes).
const BASE_RTT_WINDOW: Duration = Duration::from_secs(120);
/// The controller appends the highest frame id seen and cumulative video
/// bytes to `CH_FEEDBACK` (1.17); the host then caps the data in flight.
pub const CAP_FLIGHT: &str = "net.flight.v1";
/// Peer capability (`TextInput`, no version bump): the host types `TextInput` as Unicode key events;
/// controllers send text only to hosts that list it.
pub const CAP_TEXT: &str = "input.text.v1";
/// The host sends lost video fragments again on request (`CH_NACK`, no version bump).
pub const CAP_NACK: &str = "video.nack.v1";
/// Largest `TextInput.text` in one control message (UTF-8 bytes): longer
/// text is split on character boundaries by the controller.
pub const TEXT_CHUNK: usize = 1024;
/// Repair bytes per feedback interval at any bitrate (a keyframe's worth).
const REPAIR_MIN: usize = 64 * 1024;
/// Re-learn the srflx mapping this often (mapping change -> new checks).
const REGATHER: Duration = Duration::from_secs(30);
/// Both sides start an agreed check round this long after the offer.
const PUNCH_IN_MS: u32 = 400;
/// Inner channel: path challenge/response over a direct pair (`[8][0|1][nonce 8]`).
const CH_PATH: u8 = 8;
/// Inner channel: host rate report (see `send_rate_report`).
const CH_RATE: u8 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Controller,
    Host,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    Connecting,
    Authenticating,
    WaitingConsent,
    /// Per-second statistics: `kbps` = traffic in both directions, `fps` =
    /// frames shown (controller) / sent (host), `dropped` = frames lost
    /// (controller) / skipped as stale (host), `queue_ms` = estimated network
    /// queueing delay, `loop_ms` = worst wait of a packet inside this process.
    Active {
        path: PathKind,
        rtt_ms: u32,
        kbps: u32,
        fps: u32,
        dropped: u32,
        queue_ms: u32,
        loop_ms: u32,
        /// Controller: the host's effective target (reported by the host).
        target_kbps: u32,
        /// RTT baseline, encoder output, rate reasons and liveness.
        net: NetStats,
    },
    /// Host: a trusted device proved the password; no consent dialog was shown.
    AutoAccepted,
    Reconnecting,
    Ended(String),
}

/// Per-second network details (`--stats`, toolbar).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NetStats {
    /// Smoothed RTT and the 30 s minimum (baseline); queueing = srtt - min.
    pub srtt_ms: u32,
    pub min_rtt_ms: u32,
    /// Measured video output of the host encoder (kbit/s).
    pub enc_kbps: u32,
    /// Why the target last changed ("loss 4 %", "queue 180 ms", "probe up", ...).
    pub rate_reason: String,
    /// Silence after which the session shows "reconnecting" (scales with RTT).
    pub alive_ms: u32,
    /// Frame rate asked for (toolbar / config); `fps` in `Status::Active`
    /// is the one actually reached.
    pub fps_target: u32,
    /// Label of the relay node in use ("NL", "RU"; "" = single server).
    pub relay_node: String,
}

/// Highest frame rate a session negotiates (the host caps to its display
/// refresh and encoder speed).
pub const MAX_FPS: u32 = 120;

/// Silence that counts as a broken path: never below 3 s, and 4 x the
/// smoothed RTT on slow relays (a 700 ms relay with a 1.5 s spike is alive).
pub fn reconnect_after(srtt_ms: u32) -> Duration {
    Duration::from_millis(u64::from(srtt_ms).saturating_mul(4).clamp(3000, 15_000))
}

/// [`reconnect_after`] that also knows the path's baseline: a slow path
/// (baseline >= 300 ms: VPN, far relay) bursts and stalls for a few RTTs
/// without being broken, so its limit is at least 8 x baseline + 2 s
/// (~1 s RTT -> 10 s; LAN unchanged at 3 s), at most 20 s.
pub fn reconnect_after_rtt(srtt_ms: u32, min_rtt_ms: u32) -> Duration {
    let by_srtt = u64::from(srtt_ms).saturating_mul(4);
    let slow = if min_rtt_ms >= 300 {
        u64::from(min_rtt_ms) * 8 + 2000
    } else {
        0
    };
    Duration::from_millis(by_srtt.max(slow).clamp(3000, 20_000))
}

/// The controller asks for a keyframe at most this often: a keyframe needs
/// a round trip plus its own transfer time; asking again earlier restarts it.
pub fn key_request_interval(srtt_ms: u32) -> Duration {
    Duration::from_millis((u64::from(srtt_ms) * 2 + 500).max(1000))
}

/// Host media pacing: bytes per ms for a target (1.5 x the target, at least
/// 4 Mbit/s) so keyframes do not leave in one burst that relays drop.
pub fn pace_bytes_per_ms(target_kbps: u32) -> f64 {
    f64::from(target_kbps.max(2667)) * 1.5 / 8.0
}

#[derive(Clone, Debug, Default)]
pub struct RelayParams {
    pub token: [u8; rw::TOKEN_LEN],
    pub udp: Option<SocketAddr>,
    pub ws_url: Option<String>,
    /// 1.9 relay node: id, label, and the ticket a relay-only node needs
    /// (`None` = the signaling server's own relay, plain BIND).
    pub node_id: u32,
    pub node_name: String,
    pub ticket: Option<Vec<u8>>,
    /// L4: this side's bind key: (re)binds are BIND_AUTH, not the bare token.
    pub bind_key: Option<[u8; 16]>,
}

impl RelayParams {
    /// The relay of a signaling `RelayInfo` for this side
    /// (`archdesk_proto::relay::SIDE_*`): UDP address (empty = the signaling
    /// host, port 8953), WebSocket fallback URL, node and bind key.
    pub fn from_info(
        server: &str,
        relay: Option<&archdesk_proto::signaling::RelayInfo>,
        side: u8,
    ) -> Option<RelayParams> {
        let r = relay?;
        Some(RelayParams {
            token: r.relay_token.as_slice().try_into().ok()?,
            udp: crate::net::relay_udp_addr(&r.udp_addr, server),
            // A relay-only node has no WebSocket relay (wss_path then points at
            // the primary's, allocated alongside as the TCP fallback).
            ws_url: (!r.wss_path.is_empty())
                .then(|| crate::net::relay_ws_url(server, &r.wss_path, side))
                .flatten(),
            node_id: r.node_id,
            node_name: r.node_name.clone(),
            ticket: (!r.ticket.is_empty()).then(|| r.ticket.clone()),
            bind_key: r.bind_key.as_slice().try_into().ok(),
        })
    }
}

/// One encoded video access unit from the host's media pipeline.
pub struct VideoOut {
    pub data: Vec<u8>,
    pub key: bool,
}

/// Host media (capture + encode), created and used on its own thread.
pub trait HostMedia {
    fn config(&self) -> peer::VideoConfig;
    fn next(&mut self, wait: Duration) -> Result<Vec<VideoOut>, String>;
    fn set_bitrate(&mut self, kbps: u32);
    fn set_fps(&mut self, fps: u32);
    fn request_key(&mut self);
    /// Capture state when it changed (no image, secure desktop, ...).
    fn capture_state(&mut self) -> Option<peer::CaptureState> {
        None
    }
    /// Monitors the controller can choose from.
    fn screens(&self) -> Vec<peer::Screen> {
        Vec::new()
    }
    /// Switches capture to monitor `index` (live).
    fn select_monitor(&mut self, _index: u32) -> Result<(), String> {
        Ok(())
    }
    /// Encode at `percent` of the native height; true if the video config changed.
    fn set_scale(&mut self, _percent: u32) -> bool {
        false
    }
    /// True once after the video config / monitors changed on their own
    /// (service helper re-attached to another Windows session).
    fn take_reconfigured(&mut self) -> bool {
        false
    }
}
pub type MediaFactory = Box<dyn FnOnce() -> Result<Box<dyn HostMedia>, String> + Send>;

/// Host input injection (SendInput on Windows).
pub trait HostInput: Send {
    fn mouse(&mut self, m: &peer::MouseEvent);
    fn key(&mut self, k: &peer::KeyEvent);
    fn special(&mut self, key: i32);
    /// Text in any language (`TextInput`, cap `input.text.v1`; at most [`TEXT_CHUNK`]
    /// bytes per call); hosts without Unicode input ignore it.
    fn text(&mut self, _text: &str) {}
    /// Releases every key/button pressed by the remote side.
    fn release_all(&mut self);
    /// Current cursor (polled ~20 Hz); `None` = unchanged/unknown.
    fn cursor(&mut self) -> Option<peer::CursorPos>;
}

/// Controller viewer window, created and used on its own thread.
pub trait Viewer {
    fn configure(&mut self, c: &peer::VideoConfig) -> Result<(), String>;
    fn frame(&mut self, f: &Frame) -> Result<(), String>;
    /// Pumps window messages; `None` once the user closed the window.
    fn pump(&mut self) -> Option<Vec<PeerMessage>>;
    fn set_cursor(&mut self, shape: u64);
    /// The host's cursor position (`0..65535` over the shared screen), sent
    /// with every `CursorPos` before [`Viewer::set_cursor`]; viewers that draw
    /// the remote cursor themselves (Android) use it.
    fn cursor_pos(&mut self, _c: &peer::CursorPos) {}
    fn set_status(&mut self, text: &str);
    /// The host reports why there is (no) image.
    fn host_state(&mut self, _s: &peer::CaptureState) {}
    /// Chat / file manager / capability events.
    fn event(&mut self, _e: &SessionEvent) {}
    /// Session state for the overlay / title (connecting, reconnecting, ended, stats).
    fn session_state(&mut self, s: &Status) {
        self.set_status(&format!("{s:?}"));
    }
    /// The host's monitors (for the monitor switcher).
    fn screens(&mut self, _s: &[peer::Screen]) {}
    /// Commands from the viewer's own controls (toolbar).
    fn commands(&mut self) -> Vec<Command> {
        Vec::new()
    }
    /// Keep the window open after the session ended (shows the reason).
    fn keep_open(&self) -> bool {
        false
    }
}
pub type ViewerFactory = Box<dyn FnOnce() -> Result<Box<dyn Viewer>, String> + Send>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ConsentAnswer {
    pub accept: bool,
    /// "Always allow this device": add it to the trusted devices.
    pub always: bool,
    /// "...and without password": the device's key alone is enough next time.
    pub no_password: bool,
    /// Watching only: remote input is not granted (the host drops it).
    pub view_only: bool,
}

/// Blocking consent question (peer ID, timeout) -> answer.
pub type Consent = Box<dyn FnOnce(u32, Duration) -> ConsentAnswer + Send>;

/// Host allow-list (ARCHITECTURE §5.6, minimal M5 slice): trusted controller
/// IDs bound to their Noise static key (pinned on the first accepted
/// connection). A trusted device that proves the password skips the consent
/// dialog; its password is the permanent one when set.
pub trait TrustStore: Send + Sync {
    /// `Some(key)` when `peer` is trusted; an empty key = not pinned yet.
    fn lookup(&self, peer: u32) -> Option<Vec<u8>>;
    /// The trusted device whose pinned key is `key` (authenticated by the
    /// Noise handshake), whatever ID the server reported.
    fn find_key(&self, _key: &[u8]) -> Option<u32> {
        None
    }
    fn pin(&self, peer: u32, key: &[u8]);
    fn add(&self, peer: u32, key: &[u8]);
    fn permanent_password(&self) -> Option<String>;
    /// Unattended host (Windows service, nobody to ask): only trusted devices
    /// with a pinned key and the permanent password get a password attempt;
    /// everything else is rejected before PAKE (ARCHITECTURE §5.6), unless
    /// [`TrustStore::admit_new`] opts in.
    fn unattended(&self) -> bool {
        false
    }
    /// Host policy for a trusted device before PAKE: `Err((reason, retry_after_ms))`
    /// = refuse (unattended disabled, device suspended, lockout).
    fn admit(&self, _peer: u32) -> Result<(), (String, u32)> {
        Ok(())
    }
    /// Unattended host only: may `peer`, whose authenticated key is not a
    /// pinned one, try the permanent password (`None` = not set)?
    /// `Err(reason)` = refused before PAKE (the default).
    fn admit_new(&self, _peer: u32, _permanent: Option<&str>) -> Result<(), String> {
        Err(NOT_PINNED_UNATTENDED.into())
    }
    /// The device let through by [`TrustStore::admit_new`] has just proven the
    /// permanent password with `key`: pin it, or refuse with `Err(reason)`.
    fn accept_new(&self, _peer: u32, _key: &[u8]) -> Result<(), String> {
        Err(NOT_PINNED_UNATTENDED.into())
    }
    /// Password result of a trusted device, or of one let through by
    /// [`TrustStore::admit_new`] (persistent lockout).
    fn note_auth(&self, _peer: u32, _ok: bool) {}
    /// Is `peer` still allowed (revocation check for active sessions)?
    fn still_trusted(&self, peer: u32) -> bool {
        self.lookup(peer).is_some()
    }
    /// `[[trusted]] no_password`: this device may connect with its pinned
    /// key alone (the Noise handshake proves the key; no password, no dialog).
    fn key_only(&self, _peer: u32) -> bool {
        false
    }
    /// The consent dialog's "...and without password".
    fn set_key_only(&self, _peer: u32, _on: bool) {}
}

/// Why an unattended host refuses a device without a pinned key.
const NOT_PINNED_UNATTENDED: &str = "not a trusted device with a pinned key (unattended host)";

/// Frames the viewer may be behind (0.75 s at 60 fps) before it is made to
/// skip ahead.
const VIEWER_QUEUE: usize = 45;

/// Capability a controller announces when it attempts a key-only login
/// (empty password field).
pub const CAP_KEY_ONLY: &str = "auth.keyonly";
/// PAKE secret of a key-only login on both sides: not typeable, and only
/// used after the host matched the peer's Noise static key to the pinned one.
const KEY_ONLY_SECRET: &str = "\u{0}archdesk-key-only\u{0}";

/// Back-pressure between the host media thread and the session: at most one
/// encoded frame in flight; while busy or congested the media thread does not
/// capture/encode, so stale frames are skipped instead of queued.
#[derive(Default)]
pub struct FrameGate {
    in_flight: std::sync::atomic::AtomicUsize,
    congested: AtomicBool,
    blocked: AtomicBool,
    stale: std::sync::atomic::AtomicU32,
}

impl FrameGate {
    /// May the next frame be produced? Counts each blocked episode as one stale frame.
    pub fn ready(&self) -> bool {
        let busy =
            self.in_flight.load(Ordering::Acquire) > 0 || self.congested.load(Ordering::Relaxed);
        if busy {
            if !self.blocked.swap(true, Ordering::Relaxed) {
                self.stale.fetch_add(1, Ordering::Relaxed);
            }
            return false;
        }
        self.blocked.store(false, Ordering::Relaxed);
        true
    }
    pub fn begin(&self) {
        self.in_flight.fetch_add(1, Ordering::AcqRel);
    }
    pub fn done(&self) {
        let _ = self
            .in_flight
            .try_update(Ordering::AcqRel, Ordering::Acquire, |v| v.checked_sub(1));
    }
    pub fn set_congested(&self, c: bool) {
        self.congested.store(c, Ordering::Relaxed);
    }
    pub fn stale(&self) -> u32 {
        self.stale.load(Ordering::Relaxed)
    }
}

pub enum RoleParts {
    Controller {
        viewer: ViewerFactory,
    },
    Host {
        media: MediaFactory,
        input: Box<dyn HostInput>,
        consent: Consent,
    },
}

pub struct Config {
    pub role: Role,
    /// Signaling session token: Noise prologue, connection id and check key.
    pub session_token: Vec<u8>,
    pub static_secret: [u8; 32],
    /// Host: the expected one-time/permanent password. Controller: the typed one.
    pub password: String,
    pub peer_id: u32,
    pub remote_candidates: Vec<SocketAddr>,
    pub relay: Option<RelayParams>,
    pub ws_connect: Option<WsConnect>,
    pub force_path: Option<PathKind>,
    pub start_kbps: u32,
    pub max_kbps: u32,
    pub fps: u32,
    pub adaptive: bool,
    pub on_status: Arc<dyn Fn(Status) + Send + Sync>,
    /// Host: trusted devices + permanent password.
    pub trust: Option<Arc<dyn TrustStore>>,
    /// Chat / files / capability events for the UI.
    pub on_event: Option<Arc<dyn Fn(SessionEvent) + Send + Sync>>,
    /// Host: permissions for clipboard and files (`None` = nothing shared).
    pub host_policy: Option<Arc<HostPolicy>>,
    pub clip: ClipSettings,
    /// File transfer speed limit (kbit/s), 0 = automatic.
    pub bulk_kbps: u32,
    /// `[network] p2p = auto|off`: false = never try a direct path (relay only).
    pub p2p: bool,
    /// Audio devices and options (M8); `AudioOpts::default()` = no audio.
    pub audio: AudioOpts,
    /// Host: audio permissions for this session (`None` = no audio).
    pub audio_policy: Option<Arc<AudioPolicy>>,
    /// How long a session survives without any packet from the peer (both
    /// sides keep keys and state; the path re-binds / re-probes meanwhile),
    /// `[network] resume_grace_secs`. Short silences only show "reconnecting".
    pub resume_grace: Duration,
    /// Controller: the host's pinned Noise static key (address book entry);
    /// empty = not pinned yet. A different key ends the session before any
    /// secret is used (`SessionEvent::HostKeyChanged`); key-only logins need
    /// a pinned key. Learned after the first password-proven session
    /// (`SessionEvent::HostKeyLearned`).
    pub host_key: Vec<u8>,
    /// Tests only: simulate an attacker's endpoint.
    #[doc(hidden)]
    pub misbehave: Misbehave,
}

/// Tests only: a host that does not follow the protocol (impersonation).
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Misbehave {
    #[default]
    No,
    /// Host: never proves the password (no `PakeConfirm`), accepts at once.
    FakeHost,
}

/// Host: responder states kept for distinct handshake messages 1.
const HS_RESPONDERS: usize = 4;

/// Default for [`Config::resume_grace`].
pub const RESUME_GRACE: Duration = Duration::from_secs(180);

/// Relay re-bind interval while reconnecting: 1, 2, 4, 8, then 15 s.
pub fn rebind_backoff(attempt: u32) -> Duration {
    Duration::from_secs(match attempt {
        0 => 1,
        1 => 2,
        2 => 4,
        3 => 8,
        _ => 15,
    })
}

/// Transport telemetry (logs, `--stats`, `--p2p-diag`, `SessionReport`).
#[derive(Debug, Clone)]
pub struct TransportReport {
    pub path: PathKind,
    /// Verified direct pair in use: (remote, kind).
    pub direct: Option<(SocketAddr, &'static str)>,
    pub nat_local: &'static str,
    pub nat_remote: &'static str,
    /// Session start -> first verified direct path.
    pub direct_ms: Option<u32>,
    /// Why there is no direct path ("" = direct works or not tried yet).
    pub fail: String,
    pub switches: u32,
    pub probes: u64,
    pub round: u32,
    /// Candidate pair check table.
    pub table: String,
}

/// Session events for the UI (chat, files, capabilities of the peer).
#[derive(Debug, Clone)]
pub enum SessionEvent {
    Chat {
        text: String,
        ts_ms: u64,
    },
    /// The peer is typing a chat message (show "typing..." for ~3 s).
    ChatTyping,
    Files(FilesEvent),
    PeerCaps(Vec<String>),
    /// Path/NAT state: on every path change, after each check round and at the end.
    Transport(TransportReport),
    /// Audio state changed (indicators, toolbar).
    Audio(AudioStatus),
    /// Controller: the host proved the password; pin this key for it.
    HostKeyLearned(Vec<u8>),
    /// The host allowed watching only (no remote input).
    ViewOnlyGranted,
    /// The relay node of this session stopped answering (no BIND reply for
    /// a while and no other working path): ask the server for another node.
    RelayDown {
        node_id: u32,
    },
    /// Controller: the host presented a different key than the pinned one;
    /// the session was stopped (show a warning, never accept silently).
    HostKeyChanged {
        pinned: Vec<u8>,
        presented: Vec<u8>,
    },
}

/// Capabilities this build offers in `PeerHello`.
pub const CAPS: [&str; 13] = [
    "video.h264",
    "video.tile",
    "input.v1",
    "monitors.v1",
    "chat.v1",
    "clipboard.v1",
    "files.v1",
    xfer::CAP_CLIP_RICH,
    audio::CAP_OUT,
    audio::CAP_IN,
    CAP_FLIGHT,
    CAP_TEXT,
    CAP_NACK,
];

/// Commands from the UI (toolbar).
#[derive(Debug, Clone)]
pub enum Command {
    /// The local user is typing in the chat (sent at most every 2 s).
    ChatTyping,
    /// Send a chat message.
    Chat(String),
    /// File manager / clipboard action.
    Files(FilesCmd),
    /// `scale` = encoded height in % of the host monitor (100 = native).
    Quality {
        kbps: u32,
        fps: u32,
        adaptive: bool,
        scale: u32,
    },
    ViewOnly(bool),
    /// Controller: show another host monitor.
    SelectMonitor(u32),
    /// Controller: the local decoder needs a new keyframe (it dropped input
    /// or was restarted). Rate-limited like requests after packet loss.
    RequestKeyframe,
    /// Host: allow / block remote input for this session.
    AllowInput(bool),
    SpecialKey(i32),
    /// Controller: speaker/microphone toggles, volume, bitrate.
    Audio(AudioCmd),
    /// The session's relay moved to another node (the old one died).
    Relay(RelayParams),
    Close,
}

enum MediaCmd {
    Bitrate(u32),
    Fps(u32),
    Key,
    Monitor(u32),
    Scale(u32),
}

enum ViewerMsg {
    Config(peer::VideoConfig),
    Frame(Frame),
    Cursor(peer::CursorPos),
    State(Status),
    HostState(peer::CaptureState),
    Screens(Vec<peer::Screen>),
    Event(SessionEvent),
}

enum Ev {
    /// (path, local socket index, source, packet, time it was read from the network)
    Net(PathKind, usize, SocketAddr, Vec<u8>, Instant),
    CaptureState(peer::CaptureState),
    Screens(Vec<peer::Screen>),
    FilesOut(Outbound),
    FilesEvent(FilesEvent),
    /// (stream, encoded frame) from the local capture worker.
    AudioOut(u8, archdesk_audio::Encoded),
    WsUp(Arc<dyn WsLink>),
    WsDown,
    Cmd(Command),
    MediaConfig(peer::VideoConfig),
    Video(Vec<VideoOut>),
    MediaErr(String),
    Input(PeerMessage),
    ViewerClosed(Option<String>),
    Consent(ConsentAnswer),
}

#[derive(Clone, Debug)]
pub struct Handle {
    tx: Sender<Ev>,
}

impl Handle {
    pub fn send(&self, c: Command) {
        let _ = self.tx.send(Ev::Cmd(c));
    }
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum Phase {
    Handshake,
    Pake,
    Consent,
    Active,
}

/// Password attempts of untrusted / unpinned peers in one hour, host-wide
/// (all IDs and keys together); more are refused until the hour rolls.
pub const GLOBAL_FAILS_PER_HOUR: usize = 20;

/// Password attempts: keyed by the peer's AUTHENTICATED Noise static key
/// (not the server-reported ID: rotating IDs does not reset the count);
/// 5 in a row lock that key out with an exponential backoff (ARCHITECTURE
/// §5.3 p.6). An attempt counts when the PAKE starts (parallel attempts
/// cannot race past the limit) and is cleared when the password is proven.
#[derive(Default)]
struct Guard {
    per_key: HashMap<Vec<u8>, (u32, Instant)>,
    global: std::collections::VecDeque<Instant>,
}

fn guard() -> &'static Mutex<Guard> {
    static G: std::sync::OnceLock<Mutex<Guard>> = std::sync::OnceLock::new();
    G.get_or_init(|| Mutex::new(Guard::default()))
}

fn locked_out(key: &[u8], trusted: bool, now: Instant) -> Option<Duration> {
    let mut g = guard().lock().ok()?;
    if let Some(&(fails, until)) = g.per_key.get(key)
        && fails >= 5
        && now < until
    {
        return Some(until - now);
    }
    if trusted {
        return None;
    }
    while g
        .global
        .front()
        .is_some_and(|t| now.saturating_duration_since(*t) >= Duration::from_secs(3600))
    {
        g.global.pop_front();
    }
    (g.global.len() >= GLOBAL_FAILS_PER_HOUR)
        .then(|| (g.global[0] + Duration::from_secs(3600)).saturating_duration_since(now))
}

fn begin_attempt(key: &[u8], trusted: bool, now: Instant) {
    if let Ok(mut g) = guard().lock() {
        if !trusted {
            g.global.push_back(now);
        }
        let e = g.per_key.entry(key.to_vec()).or_insert((0, now));
        e.0 += 1;
        if e.0 >= 5 {
            let secs = 10u64 << (e.0 - 5).min(6); // 10 s .. 640 s (≈ 10 min)
            e.1 = now + Duration::from_secs(secs);
        }
    }
}

fn note_password(key: &[u8], trusted: bool, ok: bool) {
    if ok && let Ok(mut g) = guard().lock() {
        g.per_key.remove(key);
        if !trusted {
            g.global.pop_back();
        }
    }
}

/// Tests: forget all attempts.
#[doc(hidden)]
pub fn reset_password_guard() {
    if let Ok(mut g) = guard().lock() {
        *g = Guard::default();
    }
}

/// Starts the session thread.
pub fn start(ep: Endpoint, cfg: Config, parts: RoleParts) -> Handle {
    let (tx, rx) = mpsc::channel();
    let h = Handle { tx: tx.clone() };
    let _ = std::thread::Builder::new()
        .name("session".into())
        .spawn(move || {
            let stop = Arc::new(AtomicBool::new(false));
            let s = Session::new(ep, cfg, parts, tx, Arc::clone(&stop));
            let mut s = match s {
                Ok(s) => s,
                Err((e, cb)) => {
                    cb(Status::Ended(e));
                    return;
                }
            };
            s.run(rx);
            stop.store(true, Ordering::Relaxed);
        });
    h
}

fn spawn_udp_reader(
    sock: Sock,
    idx: usize,
    relay: Arc<Mutex<Option<SocketAddr>>>,
    tx: Sender<Ev>,
    stop: Arc<AtomicBool>,
) {
    let _ = std::thread::Builder::new()
        .name("session-udp".into())
        .spawn(move || {
            let mut buf = vec![0u8; 2048];
            while !stop.load(Ordering::Relaxed) {
                match sock.recv_from(&mut buf) {
                    Ok((n, from)) => {
                        let r = *relay.lock().unwrap_or_else(|e| e.into_inner());
                        let kind = if Some(from) == r {
                            PathKind::RelayUdp
                        } else {
                            PathKind::Direct
                        };
                        if tx
                            .send(Ev::Net(kind, idx, from, buf[..n].to_vec(), Instant::now()))
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    // e.g. ICMP "port unreachable" (WSAECONNRESET): keep reading.
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
        });
}

struct Session {
    cfg: Config,
    conn: u32,
    tx: Sender<Ev>,
    stop: Arc<AtomicBool>,
    /// [MAIN_SOCK] IPv4, [V6_SOCK] IPv6 (if any).
    socks: Vec<Option<Sock>>,
    t0: Instant,
    // paths
    /// Direct target: the best verified pair, else the best answered one.
    direct: Option<(usize, SocketAddr)>,
    agent: Agent,
    nat: NatReport,
    rendezvous: Option<Rendezvous>,
    local_cands: Vec<SocketAddr>,
    remote_nat_label: &'static str,
    offer_sent: bool,
    last_regather: Instant,
    regather_nonce: u64,
    direct_last_tx: Instant,
    switches: u32,
    last_path: Option<PathKind>,
    direct_ms: Option<u32>,
    reported_fail: String,
    relay_addr: Option<SocketAddr>,
    /// The relay address the UDP reader classifies packets by (changes on a node move).
    relay_shared: Arc<Mutex<Option<SocketAddr>>>,
    /// RelayDown was reported for the current node.
    relay_down_sent: bool,
    relay_bound: bool,
    relay_rx: Option<Instant>,
    last_bind: Option<Instant>,
    ws: Option<Arc<dyn WsLink>>,
    ws_rx: Option<Instant>,
    ws_connecting: bool,
    ws_tx: Option<mpsc::SyncSender<Vec<u8>>>,
    ws_pending: Arc<std::sync::atomic::AtomicUsize>,
    ws_dropped: u64,
    ws_next_try: Instant,
    ws_last_tx: Instant,
    udp_last_tx: Instant,
    // crypto
    hs: Option<Handshake>,
    hs_out: Option<(u8, Vec<u8>)>,
    /// Host: responder states per distinct message 1 (msg1, state, msg2),
    /// at most [`HS_RESPONDERS`]: a stray or forged message 1 cannot replace
    /// the real one (L2).
    hs_resp: Vec<(Vec<u8>, Handshake, Vec<u8>)>,
    hs_last: Instant,
    tunnel: Option<Tunnel>,
    got_data: bool,
    pake: Option<Pake>,
    confirm: Option<Confirm>,
    // control
    phase: Phase,
    arq_s: ArqSend,
    arq_r: ArqRecv,
    last_rx: Instant,
    reconnecting: bool,
    last_ping: Instant,
    rtt_ms: u32,
    started: Instant,
    end_at: Option<(Instant, String)>,
    // media
    reasm: Reassembler,
    delay: DelayMeter,
    fb_frames: u32,
    fb_lost: u32,
    last_fb: Instant,
    last_key_req: Option<Instant>,
    frame_id: u32,
    codec: u8,
    rate: RateCtl,
    bytes_sec: u64,
    kbps: u32,
    last_stat: Instant,
    last_status: Option<Status>,
    // role parts
    viewer_factory: Option<ViewerFactory>,
    viewer_tx: Option<Sender<ViewerMsg>>,
    /// Frames handed to the viewer thread and not shown yet.
    viewer_frames: Arc<AtomicUsize>,
    /// The viewer fell behind: frames are dropped until it caught up and a
    /// new keyframe came.
    viewer_gate: events::ViewerGate,
    media_factory: Option<MediaFactory>,
    media_tx: Option<Sender<MediaCmd>>,
    input: Option<Box<dyn HostInput>>,
    consent: Option<Consent>,
    view_only: bool,
    last_cursor_poll: Instant,
    // trust
    trusted: bool,
    pin_needed: bool,
    /// Unattended host: no pinned key, allowed to try the permanent password
    /// ([`TrustStore::admit_new`]); no consent dialog.
    new_device: bool,
    input_allowed: bool,
    scale: u32,
    // chat / files
    arq_bs: ArqSend,
    arq_br: ArqRecv,
    files_tx: Option<Sender<FilesIn>>,
    flow: Arc<Flow>,
    chat_in: ChatLimiter,
    chat_out: ChatLimiter,
    chat_id: u64,
    bulk_rtt_min: Option<Duration>,
    last_bulk_adapt: Instant,
    // latency / stats
    gate: Arc<FrameGate>,
    fps_target: u32,
    fps_now: u32,
    last_clean: Instant,
    stat_frames: u32,
    stat_lost_base: u32,
    stat_stale_base: u32,
    last_queue_ms: u32,
    loop_max_ms: u32,
    audio: Audio,
    // RTT baseline and liveness
    srtt_ms: u32,
    rtt_win: std::collections::VecDeque<(Instant, u32)>,
    // host: measured encoder output, pacing, keyframe coalescing
    video_bytes_sec: u64,
    enc_kbps: u32,
    pacer: std::collections::VecDeque<Vec<u8>>,
    pace_tokens: f64,
    pace_at: Instant,
    gate_pending: u32,
    last_key_sent: Option<Instant>,
    // controller: what the host reports
    remote_target: u32,
    remote_enc: u32,
    remote_reason: String,
    last_typing: Option<Instant>,
    rebind_attempt: u32,
    /// Host: the controller asked for a key-only login / it was granted.
    peer_key_only: bool,
    key_only_auth: bool,
    /// Controller: the host proved the password (its `PakeConfirm` MAC
    /// matched). Nothing but the handshake is processed before (H1).
    host_confirmed: bool,
    /// Host: the trusted device the authenticated key belongs to.
    trust_peer: u32,
    // path hysteresis, baseline RTT, in-flight cap
    sel: crate::pathsel::PathSel,
    /// Smoothed ping RTT measured while not on the direct path.
    relay_srtt: Option<u32>,
    base_win: std::collections::VecDeque<(Instant, u32)>,
    /// Host: video frames in flight (acknowledged by the controller's feedback).
    flight: Flight,
    ws_congested: bool,
    flight_blocked: bool,
    /// Controller: highest video frame id seen, cumulative video bytes.
    vid_hi: Option<u32>,
    /// The peer knows [`CAP_NACK`].
    peer_nack: bool,
    /// Host: sent fragments kept for repairs; repair bytes still allowed
    /// (refilled with every feedback).
    sent_frames: video::SentFrames,
    repair_budget: usize,
    vid_bytes: u32,
    /// First ping sent since the last answer (a queued forward path).
    ping_wait: Option<Instant>,
}

/// WebSocket relay send queue (packets); beyond it packets are dropped, never queued.
const WS_QUEUE: usize = 64;

type StatusCb = Arc<dyn Fn(Status) + Send + Sync>;

// `impl Session` is split by concern into these submodules.
mod ctrl;
mod events;
mod handshake;
mod inbound;
mod maintain;
mod rate;
mod send;
mod timers;

impl Session {
    fn new(
        ep: Endpoint,
        cfg: Config,
        parts: RoleParts,
        tx: Sender<Ev>,
        stop: Arc<AtomicBool>,
    ) -> Result<Session, (String, StatusCb)> {
        let cb = Arc::clone(&cfg.on_status);
        if cfg.session_token.len() < 4 {
            return Err(("bad session token".into(), cb));
        }
        let conn = u32::from_le_bytes(cfg.session_token[..4].try_into().unwrap_or([0; 4]));
        let now = Instant::now();
        let relay_addr = cfg.relay.as_ref().and_then(|r| r.udp);
        let relay_shared = Arc::new(Mutex::new(relay_addr));
        spawn_udp_reader(
            Arc::clone(&ep.sock),
            MAIN_SOCK,
            Arc::clone(&relay_shared),
            tx.clone(),
            Arc::clone(&stop),
        );
        let p2p = cfg.p2p && cfg.force_path.is_none_or(|f| f == PathKind::Direct);
        let sock6 = ep.sock6.clone().filter(|_| p2p);
        if let Some(s) = &sock6 {
            spawn_udp_reader(
                Arc::clone(s),
                V6_SOCK,
                Arc::default(),
                tx.clone(),
                Arc::clone(&stop),
            );
        }
        // LAN pairs only against physical adapters when the platform
        // classified them (a VPN / WSL address must not make a "LAN" pair).
        let lan_v4: Vec<std::net::IpAddr> = ep.lan_ips.clone().unwrap_or_else(|| {
            ep.candidates
                .iter()
                .filter(|a| Some(**a) != ep.srflx && a.is_ipv4())
                .map(|a| a.ip())
                .collect()
        });
        let host_v4 = ep
            .nat
            .local
            .map(|a| a.ip())
            .filter(|ip| ep.lan_ips.as_ref().is_none_or(|l| l.contains(ip)));
        let relay_ips: Vec<std::net::IpAddr> = relay_addr
            .iter()
            .chain(ep.rendezvous.iter().map(|r| &r.main))
            .map(SocketAddr::ip)
            .collect();
        let mut agent = Agent::new(
            LocalView {
                host_v4,
                lan_v4,
                has_v6: sock6.is_some(),
                nat: ep.nat.summary(),
                srflx_ip: ep.srflx.map(|a| a.ip()),
                relay_ips,
                own_v4: ep
                    .own_ips
                    .iter()
                    .copied()
                    .filter(|ip| ip.is_ipv4())
                    .collect(),
            },
            now,
        );
        if p2p {
            agent.add_remote(&cfg.remote_candidates);
        }
        let local_cands: Vec<SocketAddr> = ep
            .candidates
            .iter()
            .copied()
            .filter(|a| a.is_ipv4() || sock6.is_some())
            .collect();
        tracing::info!(
            nat = ep.nat.label(),
            mapped = ?ep.nat.mapped,
            ipv6 = ?ep.nat.ipv6,
            p2p,
            "transport: local candidates {:?}",
            local_cands
        );
        let (viewer_factory, media_factory, input, consent) = match parts {
            RoleParts::Controller { viewer } => (Some(viewer), None, None, None),
            RoleParts::Host {
                media,
                input,
                consent,
            } => (None, Some(media), Some(input), Some(consent)),
        };
        let rate = RateCtl::new(cfg.start_kbps, cfg.max_kbps, cfg.adaptive, now);
        let atx = tx.clone();
        let audio = Audio::new(
            cfg.role == Role::Host,
            cfg.audio.clone(),
            cfg.audio_policy.clone(),
            Arc::new(move |s, e| atx.send(Ev::AudioOut(s, e)).is_ok()),
        );
        Ok(Session {
            audio,
            conn,
            tx,
            stop,
            socks: vec![Some(ep.sock), sock6],
            t0: now,
            direct: None,
            agent,
            nat: ep.nat,
            rendezvous: ep.rendezvous,
            local_cands,
            remote_nat_label: "unknown",
            offer_sent: false,
            last_regather: now,
            regather_nonce: 0,
            direct_last_tx: now,
            switches: 0,
            last_path: None,
            direct_ms: None,
            reported_fail: String::new(),
            relay_addr,
            relay_shared,
            relay_down_sent: false,
            relay_bound: false,
            relay_rx: None,
            last_bind: None,
            ws: None,
            ws_rx: None,
            ws_connecting: false,
            ws_tx: None,
            ws_pending: Arc::default(),
            ws_dropped: 0,
            ws_next_try: now
                + Duration::from_millis(if cfg.force_path == Some(PathKind::RelayWs) {
                    0
                } else {
                    1500
                }),
            ws_last_tx: now,
            udp_last_tx: now,
            hs: None,
            hs_out: None,
            hs_resp: Vec::new(),
            hs_last: now,
            tunnel: None,
            got_data: false,
            pake: None,
            confirm: None,
            phase: Phase::Handshake,
            arq_s: ArqSend::default(),
            arq_r: ArqRecv::default(),
            last_rx: now,
            reconnecting: false,
            last_ping: now,
            rtt_ms: 0,
            started: now,
            end_at: None,
            reasm: Reassembler::default(),
            delay: DelayMeter::default(),
            fb_frames: 0,
            fb_lost: 0,
            last_fb: now,
            last_key_req: None,
            frame_id: 0,
            codec: video::CODEC_H264,
            rate,
            bytes_sec: 0,
            kbps: 0,
            last_stat: now,
            last_status: None,
            viewer_factory,
            viewer_tx: None,
            viewer_frames: Arc::default(),
            viewer_gate: events::ViewerGate::default(),
            media_factory,
            media_tx: None,
            input,
            consent,
            view_only: false,
            last_cursor_poll: now,
            trusted: false,
            pin_needed: false,
            new_device: false,
            input_allowed: true,
            scale: 100,
            arq_bs: ArqSend::new(CH_BULK),
            arq_br: ArqRecv::new(CH_BULK_ACK),
            files_tx: None,
            flow: Arc::new(Flow::default()),
            chat_in: ChatLimiter::default(),
            chat_out: ChatLimiter::default(),
            chat_id: 0,
            bulk_rtt_min: None,
            last_bulk_adapt: now,
            gate: Arc::default(),
            fps_target: cfg.fps,
            fps_now: cfg.fps,
            last_clean: now,
            stat_frames: 0,
            stat_lost_base: 0,
            stat_stale_base: 0,
            last_queue_ms: 0,
            loop_max_ms: 0,
            srtt_ms: 0,
            rtt_win: std::collections::VecDeque::new(),
            video_bytes_sec: 0,
            enc_kbps: 0,
            pacer: std::collections::VecDeque::new(),
            pace_tokens: 0.0,
            pace_at: now,
            gate_pending: 0,
            last_key_sent: None,
            remote_target: 0,
            remote_enc: 0,
            remote_reason: String::new(),
            last_typing: None,
            rebind_attempt: 0,
            peer_key_only: false,
            key_only_auth: false,
            host_confirmed: false,
            trust_peer: 0,
            sel: crate::pathsel::PathSel::default(),
            relay_srtt: None,
            base_win: std::collections::VecDeque::new(),
            flight: Flight::default(),
            ws_congested: false,
            flight_blocked: false,
            vid_hi: None,
            peer_nack: false,
            sent_frames: video::SentFrames::default(),
            repair_budget: REPAIR_MIN,
            vid_bytes: 0,
            ping_wait: None,
            cfg,
        })
    }

    fn status(&mut self, s: Status) {
        let same_kind = matches!(
            (&self.last_status, &s),
            (Some(Status::Active { path: a, .. }), Status::Active { path: b, .. }) if a == b
        ) && matches!(s, Status::Active { .. });
        if self.last_status.as_ref() == Some(&s) {
            return;
        }
        if let Some(v) = &self.viewer_tx {
            let _ = v.send(ViewerMsg::State(s.clone()));
        }
        if !same_kind || !matches!(s, Status::Active { .. }) {
            tracing::info!(?s, "session status");
        }
        (self.cfg.on_status)(s.clone());
        self.last_status = Some(s);
    }

    fn side(&self) -> u8 {
        match self.cfg.role {
            Role::Controller => rw::SIDE_CONTROLLER,
            Role::Host => rw::SIDE_HOST,
        }
    }

    fn now_ms(&self) -> u32 {
        self.t0.elapsed().as_millis() as u32
    }

    // ---------------------------------------------------------------- paths

    fn alive(t: Option<Instant>, now: Instant) -> bool {
        t.is_some_and(|t| now.saturating_duration_since(t) < ALIVE)
    }

    fn allowed(&self, k: PathKind) -> bool {
        (k != PathKind::Direct || self.cfg.p2p) && self.cfg.force_path.is_none_or(|f| f == k)
    }

    fn media(&mut self, c: MediaCmd) {
        if let Some(m) = &self.media_tx {
            let _ = m.send(c);
        }
    }

    /// Security stop: tell the peer (so it does not wait for a resume), then end.
    fn abort(&mut self, why: &str) {
        self.send_ctrl(Pb::Bye(peer::Bye {
            reason: peer::bye::Reason::User as i32,
        }));
        self.end(why);
    }

    fn end(&mut self, why: &str) {
        if self.end_at.is_none() {
            self.arq_s.set_urgent();
            self.end_at = Some((Instant::now() + Duration::from_millis(300), why.to_string()));
        }
    }
}

fn media_thread(
    factory: MediaFactory,
    rx: Receiver<MediaCmd>,
    tx: Sender<Ev>,
    kbps: u32,
    fps: u32,
    gate: Arc<FrameGate>,
) {
    let mut m = match factory() {
        Ok(m) => m,
        Err(e) => {
            let _ = tx.send(Ev::MediaErr(e));
            return;
        }
    };
    m.set_bitrate(kbps);
    m.set_fps(fps);
    m.request_key();
    if tx.send(Ev::MediaConfig(m.config())).is_err() || tx.send(Ev::Screens(m.screens())).is_err() {
        return;
    }
    loop {
        loop {
            match rx.try_recv() {
                Ok(MediaCmd::Bitrate(k)) => m.set_bitrate(k),
                Ok(MediaCmd::Fps(f)) => m.set_fps(f),
                Ok(MediaCmd::Key) => m.request_key(),
                Ok(MediaCmd::Monitor(i)) => match m.select_monitor(i) {
                    Ok(()) => {
                        let _ = tx.send(Ev::MediaConfig(m.config()));
                    }
                    Err(e) => tracing::warn!(error = %e, monitor = i, "monitor switch failed"),
                },
                Ok(MediaCmd::Scale(p)) => {
                    if m.set_scale(p) {
                        let _ = tx.send(Ev::MediaConfig(m.config()));
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        }
        if let Some(s) = m.capture_state()
            && tx.send(Ev::CaptureState(s)).is_err()
        {
            return;
        }
        if m.take_reconfigured()
            && (tx.send(Ev::MediaConfig(m.config())).is_err()
                || tx.send(Ev::Screens(m.screens())).is_err())
        {
            return;
        }
        if !gate.ready() {
            // The previous frame is still being sent or the send path is congested:
            // do not capture/encode now; the next frame will carry the newest image.
            std::thread::sleep(Duration::from_millis(2));
            continue;
        }
        match m.next(Duration::from_millis(30)) {
            Ok(v) if v.is_empty() => {}
            Ok(v) => {
                gate.begin();
                if tx.send(Ev::Video(v)).is_err() {
                    return;
                }
            }
            Err(e) => {
                let _ = tx.send(Ev::MediaErr(e));
                return;
            }
        }
    }
}

fn viewer_thread(
    factory: ViewerFactory,
    rx: Receiver<ViewerMsg>,
    tx: Sender<Ev>,
    frames: Arc<AtomicUsize>,
) {
    let mut v = match factory() {
        Ok(v) => v,
        Err(e) => {
            let _ = tx.send(Ev::ViewerClosed(Some(format!("viewer: {e}"))));
            return;
        }
    };
    loop {
        let first = rx.recv_timeout(Duration::from_millis(8));
        let mut msgs = Vec::new();
        match first {
            Ok(m) => msgs.push(m),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                // Session over: optionally keep showing the reason until the user closes the window.
                while v.keep_open() && v.pump().is_some() {
                    std::thread::sleep(Duration::from_millis(15));
                }
                return;
            }
        }
        while let Ok(m) = rx.try_recv() {
            msgs.push(m);
        }
        for m in msgs {
            let r = match m {
                ViewerMsg::Config(c) => v.configure(&c),
                ViewerMsg::Frame(f) => {
                    let r = v.frame(&f);
                    frames.fetch_sub(1, Ordering::Relaxed);
                    r
                }
                ViewerMsg::Cursor(c) => {
                    v.cursor_pos(&c);
                    v.set_cursor(c.shape_id);
                    Ok(())
                }
                ViewerMsg::State(s) => {
                    v.session_state(&s);
                    Ok(())
                }
                ViewerMsg::Screens(s) => {
                    v.screens(&s);
                    Ok(())
                }
                ViewerMsg::Event(e) => {
                    v.event(&e);
                    Ok(())
                }
                ViewerMsg::HostState(s) => {
                    v.host_state(&s);
                    Ok(())
                }
            };
            if let Err(e) = r {
                tracing::warn!(error = %e, "viewer");
            }
        }
        match v.pump() {
            None => {
                let _ = tx.send(Ev::ViewerClosed(None));
                return;
            }
            Some(inputs) => {
                for i in inputs {
                    let _ = tx.send(Ev::Input(i));
                }
                for c in v.commands() {
                    let _ = tx.send(Ev::Cmd(c));
                }
            }
        }
    }
}

#[cfg(test)]
mod guard_tests {
    use super::*;

    /// M4: password attempts are charged to the authenticated key when the
    /// PAKE starts (parallel attempts cannot race past the limit, rotating
    /// IDs changes nothing), and a host-wide budget stops spraying keys.
    #[test]
    fn lockout_follows_the_key_and_counts_parallel_attempts() {
        let now = Instant::now();
        reset_password_guard();
        let k = [1u8; 32];
        for _ in 0..5 {
            assert!(locked_out(&k, false, now).is_none());
            begin_attempt(&k, false, now); // none of them finished yet
        }
        assert!(
            locked_out(&k, false, now).is_some(),
            "5 parallel attempts lock the key"
        );
        // A proven password clears that key's streak.
        note_password(&k, false, true);
        assert!(locked_out(&k, false, now).is_none());
        // Many keys: the host-wide budget refuses further untrusted attempts.
        reset_password_guard();
        for i in 0..GLOBAL_FAILS_PER_HOUR {
            begin_attempt(&[i as u8 + 10; 32], false, now);
        }
        assert!(
            locked_out(&[200; 32], false, now).is_some(),
            "global budget"
        );
        assert!(
            locked_out(&[200; 32], true, now).is_none(),
            "pinned keys exempt"
        );
        assert!(
            locked_out(&[200; 32], false, now + Duration::from_secs(3601)).is_none(),
            "the hour rolls"
        );
        reset_password_guard();
    }
}
