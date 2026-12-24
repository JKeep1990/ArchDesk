//! In-memory signaling state (ARCHITECTURE §6.3: presence and routed
//! sessions live only in memory): who is online, routed connect sessions,
//! resume tokens and short "away" mailboxes for devices whose WebSocket
//! just dropped (M4N groundwork: a reconnect within `resume_ttl_secs`
//! keeps sessions routable and receives the messages queued meanwhile).
//!
//! All methods are synchronous and hold one mutex briefly; nothing here
//! awaits, so the lock is never held across an `.await`.

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use archdesk_proto::DeviceId;
use archdesk_proto::codec::encode_signaling;
use archdesk_proto::signaling::{
    self as sig, ConnectAck, ConnectReject, IncomingRequest, PresenceReply, connect_reject,
    envelope::Body, error::Code, session_report::Path as ReportPath,
};
use tokio::sync::mpsc;

use crate::config::ServerConfig;

/// Header in which the local nginx sends `proxy_secret_file`'s secret.
pub const PROXY_HEADER: &str = "x-archdesk-proxy";
use crate::metrics::Metrics;
use crate::ratelimit::{KeyedLimiter, Rate};
use crate::relay::Relay;
use crate::store::Store;

mod calls;
pub use calls::{CALL_OPS_PER_MIN, format_code, parse_code};
pub use calls::{
    INVITE_ANSWER, INVITE_ELSEWHERE, INVITE_EXPIRED, INVITE_NO_APP, INVITE_OFFLINE, INVITE_RINGING,
    INVITE_TTL, INVITE_WITHDRAWN,
};

pub type SessionToken = [u8; 16];
pub type ResumeToken = [u8; 32];

/// Bound of a connection's outbound queue; a client that falls this far
/// behind is disconnected instead of buffering without limit.
pub const OUTBOX: usize = 64;
/// Messages kept for a device that is briefly offline.
const AWAY_QUEUE: usize = 32;
/// Request-content bounds (on top of the 64 KiB message limit).
const MAX_CANDIDATES: usize = 16;
const MAX_ADDR: usize = 64;
const MAX_KEY: usize = 64;
const MAX_CAPS: usize = 32;
const MAX_PRESENCE_IDS: usize = 64;
/// L5: presence lookups (IDs) per device per minute: a contact list, not a scan.
pub const PRESENCE_IDS_PER_MIN: u32 = 256;

/// What the hub sends to a connection task.
#[derive(Debug)]
pub enum Out {
    Msg(Vec<u8>),
    Close(&'static str),
}

struct Peer {
    conn: u64,
    tx: mpsc::Sender<Out>,
    resume: ResumeToken,
}

struct Away {
    until: Instant,
    queue: VecDeque<Vec<u8>>,
}

struct Session {
    controller: u32,
    host: u32,
    created: Instant,
    answered: bool,
    /// Relay node of the current allocation (audit A6: only it can be reported dead).
    node: u32,
    last_realloc: Option<Instant>,
    /// Anti-abuse owner cluster of the controller (0 = unknown).
    owner: u64,
}

/// Audit A6: one re-allocation per session this often.
const REALLOC_GAP: Duration = Duration::from_secs(10);
/// A node is skipped for everybody only when this many different devices
/// report it within [`NODE_DOWN_WINDOW`] (one report moves that session only).
const NODE_DOWN_REPORTERS: usize = 2;
const NODE_DOWN_WINDOW: Duration = Duration::from_secs(60);

struct Resume {
    device: u32,
    /// `None` while the device is connected; set when the connection drops.
    expires: Option<Instant>,
}

#[derive(Default)]
struct State {
    online: HashMap<u32, Peer>,
    away: HashMap<u32, Away>,
    sessions: HashMap<SessionToken, Session>,
    resume: HashMap<ResumeToken, Resume>,
    /// Latest relay-node measurements per device (`NodeReport`, 1.9).
    node_reports: HashMap<u32, (Vec<sig::NodeRtt>, Instant)>,
    /// Nodes reported dead by a session (`RelayRealloc`): skipped until then.
    node_dead_until: HashMap<u32, Instant>,
    /// Recent `RelayRealloc` reports per node: (reporting device, at).
    node_down_reports: HashMap<u32, Vec<(u32, Instant)>>,
    /// Devices that opted in to presence (`Hello.presence_visible`).
    visible: std::collections::HashSet<u32>,
    /// 1.12: routing keys that logged in headless (`Hello.ui_role` 1: the
    /// unattended service, which cannot ring).
    headless: std::collections::HashSet<u32>,
    /// 1.11 group calls.
    calls: calls::Calls,
}

/// Measurements older than this are ignored.
const NODE_REPORT_TTL: Duration = Duration::from_secs(600);
/// A node reported dead is skipped this long.
const NODE_DEAD_FOR: Duration = Duration::from_secs(120);
const MAX_NODE_RTTS: usize = 16;

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// A request handled on behalf of an authenticated device. Replies for the
/// sender's own socket are returned; messages for others go through their queues.
pub struct Hub {
    pub cfg: ServerConfig,
    pub store: Arc<Store>,
    pub metrics: Metrics,
    pub relay: Arc<Relay>,
    /// The UDP relay socket (WS-relayed packets for a UDP side are sent through it).
    pub relay_socket: Mutex<Option<Arc<tokio::net::UdpSocket>>>,
    state: Mutex<State>,
    pub lim_register_new: KeyedLimiter<IpAddr>,
    pub lim_register_any: KeyedLimiter<IpAddr>,
    /// Secret of the local nginx (`X-ArchDesk-Proxy`); `None`: proxy headers
    /// are never trusted.
    proxy_secret: Option<crate::config::ProxySecret>,
    /// `GET /api/v1/register` (difficulty query) per IP / IPv6 /64.
    pub lim_register_params: KeyedLimiter<IpAddr>,
    /// Subnet (IPv4 /24, IPv6 /48) buckets in front of `lim_register_any` /
    /// `lim_register_params` (`None`: the limit is 0 = off).
    lim_register_any_net: Option<KeyedLimiter<crate::abuse::Key>>,
    lim_register_params_net: Option<KeyedLimiter<crate::abuse::Key>>,
    pub lim_ws: KeyedLimiter<IpAddr>,
    lim_conn_src: KeyedLimiter<u32>,
    lim_conn_dst: KeyedLimiter<u32>,
    /// L5: presence lookups per device (IDs per minute), against ID enumeration.
    lim_presence: KeyedLimiter<u32>,
    /// Call operations per login (create/join/invite/kick/node-down).
    lim_calls: KeyedLimiter<u32>,
    ip_conns: Mutex<HashMap<IpAddr, u32>>,
    next_conn: AtomicU64,
    /// WebSockets that have not finished the login (audit A10).
    pub pending_logins: std::sync::atomic::AtomicUsize,
    /// Anti-abuse: caps, adaptive PoW, owner quotas, scoring, bans.
    pub abuse: crate::abuse::Abuse,
    alerts: std::sync::OnceLock<crate::alerts::Alerts>,
    /// Most active relay sessions since the last daily summary.
    pub relay_peak: std::sync::atomic::AtomicUsize,
    /// Relay-only node health from the primary's load probes (smoothed).
    pub node_watch: crate::nodewatch::NodeWatch,
}

/// Routing key bit of a companion login (device IDs stay below 2^30).
pub const COMPANION_BIT: u32 = 0x8000_0000;
/// 1.12: a companion that is the notifier agent (`--tray-agent`).
pub const AGENT_BIT: u32 = 0x4000_0000;
/// Every flag bit of a routing key (the rest is the device ID).
pub const ROUTE_FLAGS: u32 = COMPANION_BIT | AGENT_BIT;

/// Who a connection routes as: the device itself, or its companion
/// (1.10: the main window next to the service; outgoing sessions only).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Route {
    pub id: DeviceId,
    pub companion: bool,
    /// 1.12: the companion is the notifier agent (own slot next to the window).
    pub agent: bool,
}

impl Route {
    /// Key in the routing tables.
    pub fn key(self) -> u32 {
        match (self.companion, self.agent) {
            (true, true) => self.id.get() | COMPANION_BIT | AGENT_BIT,
            (true, false) => self.id.get() | COMPANION_BIT,
            _ => self.id.get(),
        }
    }
}

impl std::fmt::Display for Route {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.agent {
            write!(f, "{} (notifier)", self.id)
        } else if self.companion {
            write!(f, "{} (companion)", self.id)
        } else {
            write!(f, "{}", self.id)
        }
    }
}

impl From<DeviceId> for Route {
    fn from(id: DeviceId) -> Route {
        Route {
            id,
            companion: false,
            agent: false,
        }
    }
}

/// Bounds of the keyed limiter tables (memory cap).
const LIMITER_KEYS: usize = 100_000;

/// A per-subnet bucket table (`per_min` is also the burst); 0 = none.
fn net_limiter(per_min: u32) -> Option<KeyedLimiter<crate::abuse::Key>> {
    (per_min > 0).then(|| KeyedLimiter::new(Rate::per_min(per_min, per_min), LIMITER_KEYS))
}

pub fn random_bytes<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("OS RNG unavailable");
    b
}

/// Clients behind one IPv6 /64 are treated as one source.
pub fn ip_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return IpAddr::V4(v4);
            }
            let s = v6.segments();
            IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
    }
}

fn err(id: u64, code: Code, retry_after: Duration, msg: &str) -> Vec<u8> {
    encode_signaling(
        id,
        Body::Error(sig::Error {
            code: code as i32,
            retry_after_ms: u32::try_from(retry_after.as_millis()).unwrap_or(u32::MAX),
            message: msg.into(),
        }),
    )
}

fn reject(id: u64, token: &[u8], reason: connect_reject::Reason) -> Vec<u8> {
    encode_signaling(
        id,
        Body::ConnectReject(ConnectReject {
            session_token: token.to_vec(),
            reason: reason as i32,
        }),
    )
}

fn candidates_ok(c: &[sig::Candidate]) -> bool {
    c.len() <= MAX_CANDIDATES && c.iter().all(|c| c.addr.len() <= MAX_ADDR)
}

impl Hub {
    pub fn new(cfg: ServerConfig, store: Arc<Store>) -> Hub {
        let l = cfg.limits.clone();
        // `run` refuses a configured but unusable secret file; here a missing
        // one only means "do not trust proxy headers".
        let proxy_secret = cfg.proxy_secret().ok().flatten();
        let abuse = crate::abuse::Abuse::new(
            cfg.abuse.clone(),
            cfg.pow_bits,
            l.register_per_ip_per_hour,
            Some(Arc::clone(&store)),
        );
        let relay = Relay::new(cfg.relay.clone());
        if cfg.abuse.enabled {
            relay.set_idle_input_secs(cfg.abuse.idle_relay_secs);
        }
        Hub {
            store,
            metrics: Metrics::default(),
            relay: Arc::new(relay),
            abuse,
            alerts: std::sync::OnceLock::new(),
            relay_peak: std::sync::atomic::AtomicUsize::new(0),
            node_watch: crate::nodewatch::NodeWatch::new(crate::nodewatch::Params::from_cfg(&cfg)),
            relay_socket: Mutex::new(None),
            state: Mutex::new(State::default()),
            lim_register_new: KeyedLimiter::new(
                Rate::per_hour(l.register_per_ip_per_hour, l.register_burst),
                LIMITER_KEYS,
            ),
            lim_register_any: KeyedLimiter::new(
                Rate::per_min(
                    l.register_attempts_per_ip_per_min,
                    l.register_attempts_per_ip_per_min,
                ),
                LIMITER_KEYS,
            ),
            proxy_secret,
            lim_register_params: KeyedLimiter::new(
                Rate::per_min(
                    l.register_params_per_ip_per_min,
                    l.register_params_per_ip_per_min,
                ),
                LIMITER_KEYS,
            ),
            lim_register_any_net: net_limiter(l.register_attempts_per_net_per_min),
            lim_register_params_net: net_limiter(l.register_params_per_net_per_min),
            lim_ws: KeyedLimiter::new(
                Rate::per_min(l.ws_connects_per_ip_per_min, l.ws_connects_burst),
                LIMITER_KEYS,
            ),
            lim_conn_src: KeyedLimiter::new(
                Rate::per_min(l.connect_per_source_per_min, l.connect_burst),
                LIMITER_KEYS,
            ),
            lim_conn_dst: KeyedLimiter::new(
                Rate::per_min(l.connect_per_target_per_min, l.connect_burst.max(1) * 2),
                LIMITER_KEYS,
            ),
            lim_presence: KeyedLimiter::new(
                Rate::per_min(PRESENCE_IDS_PER_MIN, PRESENCE_IDS_PER_MIN),
                LIMITER_KEYS,
            ),
            lim_calls: KeyedLimiter::new(
                Rate::per_min(CALL_OPS_PER_MIN, CALL_OPS_PER_MIN),
                LIMITER_KEYS,
            ),
            ip_conns: Mutex::new(HashMap::new()),
            next_conn: AtomicU64::new(1),
            pending_logins: std::sync::atomic::AtomicUsize::new(0),
            cfg,
        }
    }

    fn st(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The client's address: the proxy headers only when the peer is loopback
    /// AND it proved to be the local nginx (`X-ArchDesk-Proxy` equal to the
    /// secret, constant-time); otherwise the socket peer.
    pub fn client_ip(&self, headers: &axum::http::HeaderMap, peer: IpAddr) -> IpAddr {
        let trusted = peer.is_loopback()
            && self.proxy_secret.as_ref().is_some_and(|s| {
                headers
                    .get(PROXY_HEADER)
                    .is_some_and(|v| s.matches(v.as_bytes()))
            });
        crate::api::client_ip(headers, peer, trusted)
    }

    /// Rate limit of any `POST /api/v1/register`: the source's subnet
    /// (IPv4 /24, IPv6 /48), then the source (IPv4 address, IPv6 /64).
    pub fn check_register_any(&self, ip: IpAddr, now: Instant) -> Result<(), Duration> {
        let net = crate::abuse::Key::subnet(ip);
        let outer = self.lim_register_any_net.as_ref().map(|l| (l, &net));
        crate::ratelimit::check_nested(outer, &self.lim_register_any, &ip_key(ip), now)
    }

    /// Rate limit of `GET /api/v1/register` (difficulty query), like
    /// [`Hub::check_register_any`] with its own buckets.
    pub fn check_register_params(&self, ip: IpAddr, now: Instant) -> Result<(), Duration> {
        let net = crate::abuse::Key::subnet(ip);
        let outer = self.lim_register_params_net.as_ref().map(|l| (l, &net));
        crate::ratelimit::check_nested(outer, &self.lim_register_params, &ip_key(ip), now)
    }

    /// Telegram alerts for this hub and its abuse module (set once at start).
    pub fn set_alerts(&self, a: crate::alerts::Alerts) {
        self.abuse.set_alerts(a.clone());
        let _ = self.alerts.set(a);
    }

    pub fn alert(&self, ev: crate::alerts::Event) {
        if let Some(a) = self.alerts.get() {
            a.send(ev);
        }
    }

    pub fn alerts(&self) -> Option<&crate::alerts::Alerts> {
        self.alerts.get()
    }

    /// Anti-abuse refusal for a banned owner (connect, calls).
    fn blocked(&self, env_id: u64) -> Vec<Vec<u8>> {
        self.abuse.blocked_actions.fetch_add(1, Ordering::Relaxed);
        self.metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
        vec![err(
            env_id,
            Code::RateLimited,
            Duration::from_secs(600),
            "temporarily blocked (abuse protection)",
        )]
    }

    pub fn next_conn_id(&self) -> u64 {
        self.next_conn.fetch_add(1, Ordering::Relaxed)
    }

    pub fn resume_ttl(&self) -> Duration {
        Duration::from_secs(self.cfg.resume_ttl_secs)
    }

    // ---- per-IP connection accounting ----

    /// Reserves one WebSocket slot for `ip`; `false` when the per-IP cap is reached.
    pub fn ip_acquire(&self, ip: IpAddr) -> bool {
        let mut m = self.ip_conns.lock().unwrap_or_else(|e| e.into_inner());
        let n = m.entry(ip).or_insert(0);
        if *n >= self.cfg.limits.ws_per_ip {
            return false;
        }
        *n += 1;
        true
    }

    pub fn ip_release(&self, ip: IpAddr) {
        let mut m = self.ip_conns.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = m.get_mut(&ip) {
            *n -= 1;
            if *n == 0 {
                m.remove(&ip);
            }
        }
    }

    // ---- presence ----

    /// Consumes a resume token if it belongs to `device` and has not expired.
    pub fn take_resume(&self, token: &[u8], device: DeviceId, now: Instant) -> bool {
        let Ok(token) = <ResumeToken>::try_from(token) else {
            return false;
        };
        let mut st = self.st();
        match st.resume.get(&token) {
            Some(r) if r.device == device.get() && r.expires.is_none_or(|e| now < e) => {
                st.resume.remove(&token);
                true
            }
            _ => false,
        }
    }

    /// Marks `device` online on connection `conn`. Returns the queued
    /// messages to flush first, or `None` when the presence table is full.
    /// A previous connection of the same device is told to close.
    pub fn go_online(
        &self,
        device: impl Into<Route>,
        conn: u64,
        tx: mpsc::Sender<Out>,
        resume: ResumeToken,
        now: Instant,
    ) -> Option<Vec<Vec<u8>>> {
        let id = device.into().key();
        let mut st = self.st();
        if !st.online.contains_key(&id) && st.online.len() >= self.cfg.limits.max_online {
            return None;
        }
        let queued = st
            .away
            .remove(&id)
            .map(|a| a.queue.into())
            .unwrap_or_default();
        if let Some(old) = st.online.insert(id, Peer { conn, tx, resume }) {
            st.resume.remove(&old.resume);
            let _ = old
                .tx
                .try_send(Out::Close("replaced by a newer connection"));
        }
        st.resume.insert(
            resume,
            Resume {
                device: id,
                expires: None,
            },
        );
        let _ = now;
        Some(queued)
    }

    /// Connection `conn` of `device` ended: keep a mailbox and the resume
    /// token alive for `resume_ttl_secs`.
    pub fn go_offline(&self, device: impl Into<Route>, conn: u64, now: Instant) {
        let id = device.into().key();
        let until = now + self.resume_ttl();
        let mut st = self.st();
        let Some(p) = st.online.get(&id) else { return };
        if p.conn != conn {
            return; // already replaced by a newer connection
        }
        let p = st.online.remove(&id).expect("checked above");
        if let Some(r) = st.resume.get_mut(&p.resume) {
            r.expires = Some(until);
        }
        st.away.insert(
            id,
            Away {
                until,
                queue: VecDeque::new(),
            },
        );
    }

    /// Asks every connection to close (shutdown).
    pub fn close_all(&self) {
        let st = self.st();
        for p in st.online.values() {
            let _ = p.tx.try_send(Out::Close("server shutting down"));
        }
    }

    pub fn online_count(&self) -> usize {
        self.st().online.len()
    }

    pub fn session_count(&self) -> usize {
        self.st().sessions.len()
    }

    /// Queues `msg` for `device`: live connection, or the away mailbox.
    fn deliver(&self, st: &mut State, device: u32, msg: Vec<u8>) -> bool {
        if let Some(p) = st.online.get(&device) {
            match p.tx.try_send(Out::Msg(msg)) {
                Ok(()) => return true,
                Err(mpsc::error::TrySendError::Full(_)) => {
                    // Too slow: drop it (its task ends when the sender is gone).
                    tracing::info!(device, "outbound queue full, disconnecting");
                    self.metrics
                        .slow_disconnects
                        .fetch_add(1, Ordering::Relaxed);
                    st.online.remove(&device);
                    return false;
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    st.online.remove(&device);
                    return false;
                }
            }
        }
        if let Some(a) = st.away.get_mut(&device) {
            if a.queue.len() >= AWAY_QUEUE {
                a.queue.pop_front();
            }
            a.queue.push_back(msg);
            return true;
        }
        false
    }

    // ---- routing ----

    /// Handles one decoded envelope from authenticated `me`; returns replies
    /// for `me`'s own socket.
    pub fn handle(
        &self,
        me: impl Into<Route>,
        env_id: u64,
        body: Body,
        now: Instant,
    ) -> Vec<Vec<u8>> {
        let route: Route = me.into();
        let me_id = route.key();
        match body {
            b @ (Body::CallCreate(_)
            | Body::CallJoin(_)
            | Body::CallLeave(_)
            | Body::CallState(_)
            | Body::CallInvite(_)
            | Body::CallInviteAnswer(_)
            | Body::CallKick(_)
            | Body::CallModerate(_)
            | Body::CallSignal(_)
            | Body::CallNodeDown(_)) => self.on_call(route, env_id, b, now),
            Body::Ping(p) => vec![encode_signaling(env_id, Body::Pong(sig::Pong { t: p.t }))],
            Body::PresenceQuery(q) => {
                if q.ids.len() > MAX_PRESENCE_IDS {
                    return vec![err(
                        env_id,
                        Code::BadRequest,
                        Duration::ZERO,
                        "too many ids",
                    )];
                }
                // One token per looked-up ID.
                for _ in &q.ids {
                    if let Err(wait) = self.lim_presence.check(&me_id, now) {
                        self.metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
                        return vec![err(
                            env_id,
                            Code::RateLimited,
                            wait,
                            "too many presence lookups",
                        )];
                    }
                }
                let st = self.st();
                // Only devices that chose to be visible are ever reported.
                let online = q
                    .ids
                    .into_iter()
                    .filter(|id| st.online.contains_key(id) && st.visible.contains(id))
                    .collect();
                vec![encode_signaling(
                    env_id,
                    Body::PresenceReply(PresenceReply { online }),
                )]
            }
            Body::ConnectRequest(req) => self.connect_request(me_id, env_id, req, now),
            Body::NodeReport(r) => {
                if r.rtts.len() <= MAX_NODE_RTTS {
                    self.st().node_reports.insert(me_id, (r.rtts, now));
                }
                vec![]
            }
            Body::RelayRealloc(r) => self.relay_realloc(me_id, env_id, r, now),
            Body::ConnectAnswer(a) => {
                let Ok(token) = SessionToken::try_from(a.session_token.as_slice()) else {
                    return vec![err(env_id, Code::BadRequest, Duration::ZERO, "bad token")];
                };
                if !candidates_ok(&a.candidates) {
                    return vec![err(env_id, Code::BadRequest, Duration::ZERO, "candidates")];
                }
                let mut st = self.st();
                let ctrl = match st.sessions.get_mut(&token) {
                    Some(s) if s.host == me_id && !s.answered => {
                        s.answered = true;
                        s.controller
                    }
                    _ => return vec![err(env_id, Code::NotFound, Duration::ZERO, "no session")],
                };
                self.metrics.connect_answers.fetch_add(1, Ordering::Relaxed);
                let msg = encode_signaling(0, Body::ConnectAnswer(a));
                self.deliver(&mut st, ctrl, msg);
                vec![]
            }
            Body::ConnectReject(r) => {
                let Ok(token) = SessionToken::try_from(r.session_token.as_slice()) else {
                    return vec![err(env_id, Code::BadRequest, Duration::ZERO, "bad token")];
                };
                let mut st = self.st();
                let other = match st.sessions.get(&token) {
                    Some(s) if s.host == me_id => s.controller,
                    Some(s) if s.controller == me_id => s.host,
                    _ => return vec![err(env_id, Code::NotFound, Duration::ZERO, "no session")],
                };
                st.sessions.remove(&token);
                self.metrics.connect_rejects.fetch_add(1, Ordering::Relaxed);
                let reason = connect_reject::Reason::try_from(r.reason)
                    .unwrap_or(connect_reject::Reason::Declined);
                self.deliver(&mut st, other, reject(0, &token, reason));
                vec![]
            }
            Body::CandidateUpdate(c) => {
                let Ok(token) = SessionToken::try_from(c.session_token.as_slice()) else {
                    return vec![err(env_id, Code::BadRequest, Duration::ZERO, "bad token")];
                };
                if c.candidate
                    .as_ref()
                    .is_some_and(|c| c.addr.len() > MAX_ADDR)
                {
                    return vec![err(env_id, Code::BadRequest, Duration::ZERO, "candidate")];
                }
                let mut st = self.st();
                let other = match st.sessions.get(&token) {
                    Some(s) if s.host == me_id => s.controller,
                    Some(s) if s.controller == me_id => s.host,
                    _ => return vec![err(env_id, Code::NotFound, Duration::ZERO, "no session")],
                };
                self.metrics.candidates.fetch_add(1, Ordering::Relaxed);
                self.deliver(
                    &mut st,
                    other,
                    encode_signaling(0, Body::CandidateUpdate(c)),
                );
                vec![]
            }
            Body::SessionReport(r) => {
                if let Ok(token) = SessionToken::try_from(r.session_token.as_slice()) {
                    let mut st = self.st();
                    let mine = st
                        .sessions
                        .get(&token)
                        .is_some_and(|s| s.host == me_id || s.controller == me_id);
                    if mine {
                        st.sessions.remove(&token);
                        let path = ReportPath::try_from(r.path).unwrap_or(ReportPath::Unspecified);
                        self.metrics.report(path);
                        self.metrics.report_nat(&r);
                        tracing::info!(
                            path = path.as_str_name(),
                            nat_local = %r.nat_local.chars().take(16).collect::<String>(),
                            nat_remote = %r.nat_remote.chars().take(16).collect::<String>(),
                            direct_ms = r.direct_ms,
                            direct_fail = %r.direct_fail.chars().take(64).collect::<String>(),
                            switches = r.path_switches,
                            "session report"
                        );
                    }
                }
                vec![]
            }
            // Login messages after login, and server->client messages, are protocol errors.
            _ => vec![err(
                env_id,
                Code::BadRequest,
                Duration::ZERO,
                "unexpected message",
            )],
        }
    }

    fn connect_request(
        &self,
        me: u32,
        env_id: u64,
        req: sig::ConnectRequest,
        now: Instant,
    ) -> Vec<Vec<u8>> {
        self.metrics
            .connect_requests
            .fetch_add(1, Ordering::Relaxed);
        let bad = |m: &str| vec![err(env_id, Code::BadRequest, Duration::ZERO, m)];
        let Ok(target) = DeviceId::from_u32(req.target_id) else {
            return bad("invalid target id");
        };
        let target = target.get();
        // A companion is the same PC as its device.
        if target == me & !ROUTE_FLAGS {
            return bad("cannot connect to yourself");
        }
        if req.noise_pub.len() > MAX_KEY
            || !candidates_ok(&req.candidates)
            || req.caps.len() > MAX_CAPS
            || req.caps.iter().any(|c| c.len() > MAX_ADDR)
        {
            return bad("request too large");
        }
        if let Err(wait) = self
            .lim_conn_src
            .check(&me, now)
            .and_then(|()| self.lim_conn_dst.check(&target, now))
        {
            self.metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
            return vec![err(
                env_id,
                Code::RateLimited,
                wait,
                "too many connect requests",
            )];
        }
        // Anti-abuse: a banned owner cluster gets no sessions / relays.
        let owner = self.abuse.owner(me & !ROUTE_FLAGS, now);
        if owner.is_some_and(|o| o.blocked) {
            return self.blocked(env_id);
        }

        let mut st = self.st();
        if !st.online.contains_key(&target) {
            self.metrics.connect_offline.fetch_add(1, Ordering::Relaxed);
            return vec![reject(env_id, &[], connect_reject::Reason::Offline)];
        }
        // One pending request per (controller, target): a repeated request
        // (retry, second click) withdraws the older one (audit A5).
        let older: Vec<SessionToken> = st
            .sessions
            .iter()
            .filter(|(_, s)| s.controller == me && s.host == target && !s.answered)
            .map(|(t, _)| *t)
            .collect();
        for t in older {
            st.sessions.remove(&t);
            self.deliver(
                &mut st,
                target,
                reject(0, &t, connect_reject::Reason::Cancelled),
            );
        }
        let (mut pending_mine, mut mine, mut theirs, mut pending_theirs) = (0, 0, 0, 0);
        for s in st.sessions.values() {
            if s.controller == me && !s.answered {
                pending_mine += 1;
            }
            if s.controller == me || s.host == me {
                mine += 1;
            }
            // Audit A5: others' unanswered requests cannot make the target
            // "busy" for its real sessions; they have their own, smaller cap.
            if s.host == target && !s.answered {
                pending_theirs += 1;
            } else if s.controller == target || s.host == target {
                theirs += 1;
            }
        }
        let l = &self.cfg.limits;
        if pending_mine >= l.pending_per_device || mine >= l.sessions_per_device {
            self.metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
            return vec![err(
                env_id,
                Code::RateLimited,
                Duration::from_secs(5),
                "too many open sessions",
            )];
        }
        if theirs >= l.sessions_per_device || pending_theirs >= l.pending_per_target {
            return vec![reject(env_id, &[], connect_reject::Reason::Busy)];
        }

        let token: SessionToken = random_bytes();
        // 1.9: a relay node by both sides' measurements, only when both
        // sides speak 1.9 (the controller sent RTTs, the host a report).
        let host_rtts = st
            .node_reports
            .get(&target)
            .filter(|(_, t)| now.saturating_duration_since(*t) < NODE_REPORT_TTL)
            .map(|(v, _)| v.clone());
        let node = match (&host_rtts, req.node_rtts.is_empty()) {
            (Some(h), false) if req.node_rtts.len() <= MAX_NODE_RTTS => {
                self.pick_node(&st, &req.node_rtts, h, None, now)
            }
            _ => u32::from(self.cfg.node.id),
        };
        let node = self.node_within_quota(&st, node, owner.as_ref());
        st.sessions.insert(
            token,
            Session {
                controller: me,
                host: target,
                created: now,
                answered: false,
                node,
                last_realloc: None,
                owner: owner.map_or(0, |o| o.owner),
            },
        );
        let relay = self.relay_info(node, me, target, owner.as_ref(), now);
        let incoming = encode_signaling(
            0,
            Body::IncomingRequest(IncomingRequest {
                from_id: me & !ROUTE_FLAGS,
                noise_pub: req.noise_pub,
                candidates: req.candidates,
                session_token: token.to_vec(),
                relay: self.for_side(&relay, archdesk_proto::relay::SIDE_HOST),
            }),
        );
        if !self.deliver(&mut st, target, incoming) {
            st.sessions.remove(&token);
            return vec![reject(env_id, &[], connect_reject::Reason::Offline)];
        }
        vec![encode_signaling(
            env_id,
            Body::ConnectAck(ConnectAck {
                session_token: token.to_vec(),
                target_id: target,
                relay: self.for_side(&relay, archdesk_proto::relay::SIDE_CONTROLLER),
            }),
        )]
    }

    /// `Hello.ui_role` of a login: headless logins never get invitations.
    pub fn set_headless(&self, route: Route, on: bool) {
        let mut st = self.st();
        if on {
            st.headless.insert(route.key());
        } else {
            st.headless.remove(&route.key());
        }
    }

    /// The live logins of `device` that can show UI (window as the device,
    /// window companion, notifier agent), and whether any login is online.
    fn ui_routes(st: &State, device: u32) -> (Vec<u32>, bool) {
        let keys = [
            device,
            device | COMPANION_BIT,
            device | COMPANION_BIT | AGENT_BIT,
        ];
        let live: Vec<u32> = keys
            .into_iter()
            .filter(|k| st.online.contains_key(k))
            .collect();
        let any = !live.is_empty();
        (
            live.into_iter()
                .filter(|k| !st.headless.contains(k))
                .collect(),
            any,
        )
    }

    /// `Hello.presence_visible` of a logged-in device.
    pub fn set_visible(&self, device: DeviceId, on: bool) {
        let mut st = self.st();
        if on {
            st.visible.insert(device.get());
        } else {
            st.visible.remove(&device.get());
        }
    }

    /// The relay nodes clients should measure: this server's own relay (id
    /// 0) plus the configured relay-only nodes. Empty for a single server
    /// without `[[nodes]]` (old behaviour: nothing to choose).
    pub fn node_list(&self) -> Vec<sig::RelayNode> {
        if self.cfg.nodes.is_empty() {
            return Vec::new();
        }
        let r = &self.cfg.relay;
        let mut v = vec![sig::RelayNode {
            id: u32::from(self.cfg.node.id),
            name: self.cfg.node.name.clone(),
            region: self.cfg.node.region.clone(),
            udp_addr: r.public_addr.clone(),
            probe_addr: String::new(),
            max_sessions: u32::try_from(r.max_sessions).unwrap_or(u32::MAX),
            total_mbps: r.total_mbps,
        }];
        v.extend(self.cfg.nodes.iter().map(|n| sig::RelayNode {
            id: u32::from(n.id),
            name: n.name.clone(),
            region: n.region.clone(),
            udp_addr: n.udp_addr.clone(),
            probe_addr: n.probe_addr.clone(),
            max_sessions: n.max_sessions,
            total_mbps: n.total_mbps,
        }));
        v
    }

    /// Node with the lowest RTT sum x load penalty (`nodes::choose`); the own
    /// relay (0) when nothing better is usable.
    fn pick_node(
        &self,
        st: &State,
        ctrl: &[sig::NodeRtt],
        host: &[sig::NodeRtt],
        exclude: Option<u32>,
        now: Instant,
    ) -> u32 {
        use archdesk_proto::nodes::{Candidate, choose};
        let mut ids: Vec<u32> = vec![u32::from(self.cfg.node.id)];
        ids.extend(self.cfg.nodes.iter().map(|n| u32::from(n.id)));
        let find = |v: &[sig::NodeRtt], id: u32| v.iter().find(|r| r.node_id == id).cloned();
        let cands: Vec<Candidate> = ids
            .into_iter()
            .filter(|id| Some(*id) != exclude)
            .filter(|id| st.node_dead_until.get(id).is_none_or(|t| now >= *t))
            // Probe view: one lost probe never drops a node (nodewatch.rs).
            .filter(|id| self.node_watch.usable(*id, now))
            .map(|id| {
                let (c, h) = (find(ctrl, id), find(host, id));
                let own = id == u32::from(self.cfg.node.id);
                let local = own.then(|| self.relay.load());
                Candidate {
                    node_id: id,
                    rtt_controller: c.as_ref().filter(|r| !r.unreachable).map(|r| r.rtt_ms),
                    rtt_host: h.as_ref().filter(|r| !r.unreachable).map(|r| r.rtt_ms),
                    // The own relay's load is known exactly; remote ones as reported.
                    load: local.map_or_else(
                        || {
                            c.iter()
                                .chain(h.iter())
                                .map(|r| r.load_score)
                                .max()
                                .unwrap_or(0)
                        },
                        |l| u32::from(l.score),
                    ),
                    full: local
                        .map_or_else(|| c.iter().chain(h.iter()).any(|r| r.full), |l| l.full),
                    // Unreachable for either side = unusable (a relay both reach).
                    unreachable: c.as_ref().is_some_and(|r| r.unreachable)
                        || h.as_ref().is_some_and(|r| r.unreachable),
                }
            })
            .collect();
        let chosen = choose(&cands, None).unwrap_or(u32::from(self.cfg.node.id));
        tracing::debug!(chosen, ?cands, "relay node chosen");
        chosen
    }

    /// Anti-abuse on relay-only nodes (they see device IDs, not owners): an
    /// owner already holding its tier's number of sessions on remote nodes
    /// gets the own relay instead, where its quota is enforced exactly.
    fn node_within_quota(&self, st: &State, node: u32, owner: Option<&crate::abuse::Owner>) -> u32 {
        let own = u32::from(self.cfg.node.id);
        let Some(o) = owner else { return node };
        if node == own {
            return node;
        }
        let cap = self.abuse.relay_sessions_cap(o) as usize;
        let held = st
            .sessions
            .values()
            .filter(|s| s.owner == o.owner && s.node != own)
            .count();
        if cap > 0 && held >= cap { own } else { node }
    }

    /// The relay allocation on node `node`: the own relay (token registered
    /// locally) or a relay-only node (ticket); a node allocation also gets a
    /// local WebSocket-relay token as the TCP fallback.
    fn relay_info(
        &self,
        node: u32,
        ctrl: u32,
        host: u32,
        owner: Option<&crate::abuse::Owner>,
        now: Instant,
    ) -> Option<sig::RelayInfo> {
        // Device IDs (a companion counts as its device) for the relay's
        // per-device allocation cap, here and in node tickets.
        let (ctrl, host) = (ctrl & !ROUTE_FLAGS, host & !ROUTE_FLAGS);
        let token: [u8; 16] = random_bytes();
        let quota = owner.map(|o| self.abuse.relay_quota(o, &self.cfg.relay));
        let local = self.relay.allocate_with(token, [ctrl, host], quota, now);
        let own = |t: [u8; 16]| sig::RelayInfo {
            relay_token: t.to_vec(),
            udp_addr: self.cfg.relay.public_addr.clone(),
            wss_path: format!("relay/{}", archdesk_proto::relay::token_hex(&t)),
            max_kbps: self.relay.session_kbps(),
            probe_port: u32::from(self.relay.alt_port.load(Ordering::Relaxed)),
            node_id: u32::from(self.cfg.node.id),
            node_name: self.cfg.node.name.clone(),
            ticket: Vec::new(),
            bind_key: Vec::new(),
        };
        let Some(n) = self.cfg.nodes.iter().find(|n| u32::from(n.id) == node) else {
            return local.then(|| own(token));
        };
        let secret = archdesk_proto::nodes::parse_secret(&n.secret)?;
        let expiry = u32::try_from(now_unix() + u64::from(archdesk_proto::nodes::TICKET_TTL_S))
            .unwrap_or(u32::MAX);
        let ticket = archdesk_proto::nodes::Ticket {
            node_id: n.id,
            key_id: n.key_id,
            expiry_s: expiry,
            controller: ctrl,
            host,
            token,
        }
        .seal(&secret);
        let probe_port = n
            .probe_addr
            .parse::<std::net::SocketAddr>()
            .map_or(0, |a| u32::from(a.port()));
        Some(sig::RelayInfo {
            relay_token: token.to_vec(),
            udp_addr: n.udp_addr.clone(),
            // TCP fallback through this server's WebSocket relay.
            wss_path: if local {
                format!("relay/{}", archdesk_proto::relay::token_hex(&token))
            } else {
                String::new()
            },
            max_kbps: n.session_mbps * 1000,
            probe_port,
            node_id: node,
            node_name: n.name.clone(),
            ticket,
            bind_key: Vec::new(),
        })
    }

    /// `info` for one side: with that side's BIND_AUTH key (L4).
    fn for_side(&self, info: &Option<sig::RelayInfo>, side: u8) -> Option<sig::RelayInfo> {
        let mut r = info.clone()?;
        let token: [u8; 16] = r.relay_token.as_slice().try_into().ok()?;
        let key = match self.cfg.nodes.iter().find(|n| u32::from(n.id) == r.node_id) {
            Some(n) => archdesk_proto::nodes::bind_key(
                &archdesk_proto::nodes::parse_secret(&n.secret)?,
                &token,
                side,
            ),
            None => self.relay.own_bind_key(&token, side),
        };
        r.bind_key = key.to_vec();
        Some(r)
    }

    /// The session's relay node died: allocate on the best other node and
    /// tell both sides (`RelayAllocated`).
    fn relay_realloc(
        &self,
        me: u32,
        env_id: u64,
        r: sig::RelayRealloc,
        now: Instant,
    ) -> Vec<Vec<u8>> {
        let Ok(token) = SessionToken::try_from(r.session_token.as_slice()) else {
            return vec![err(env_id, Code::BadRequest, Duration::ZERO, "bad token")];
        };
        let mut st = self.st();
        let Some((ctrl, host, cur, last)) = st
            .sessions
            .get(&token)
            .filter(|s| s.controller == me || s.host == me)
            .map(|s| (s.controller, s.host, s.node, s.last_realloc))
        else {
            return vec![err(env_id, Code::NotFound, Duration::ZERO, "no session")];
        };
        // Audit A6: only the session's own node, not too often.
        if r.exclude_node != cur {
            return vec![err(
                env_id,
                Code::BadRequest,
                Duration::ZERO,
                "not this session's node",
            )];
        }
        if let Some(t) = last
            && now.saturating_duration_since(t) < REALLOC_GAP
        {
            return vec![err(
                env_id,
                Code::RateLimited,
                REALLOC_GAP.saturating_sub(now.saturating_duration_since(t)),
                "relay re-allocation too frequent",
            )];
        }
        // Skipped for everybody only when several devices report it.
        let reporter = me & !ROUTE_FLAGS;
        let reports = st.node_down_reports.entry(cur).or_default();
        reports.retain(|(d, t)| {
            now.saturating_duration_since(*t) < NODE_DOWN_WINDOW && *d != reporter
        });
        reports.push((reporter, now));
        if reports.len() >= NODE_DOWN_REPORTERS {
            st.node_dead_until.insert(cur, now + NODE_DEAD_FOR);
        }
        let get = |id: u32| {
            st.node_reports
                .get(&id)
                .map(|(v, _)| v.clone())
                .unwrap_or_default()
        };
        let (c, h) = (get(ctrl), get(host));
        let owner = self.abuse.owner(ctrl & !ROUTE_FLAGS, now);
        if owner.is_some_and(|o| o.blocked) {
            drop(st);
            return self.blocked(env_id);
        }
        let node = self.pick_node(&st, &c, &h, Some(r.exclude_node), now);
        let node = self.node_within_quota(&st, node, owner.as_ref());
        let Some(relay) = self.relay_info(node, ctrl, host, owner.as_ref(), now) else {
            return vec![err(env_id, Code::Internal, Duration::ZERO, "relay full")];
        };
        if let Some(s) = st.sessions.get_mut(&token) {
            s.node = node;
            s.last_realloc = Some(now);
        }
        tracing::info!(from = r.exclude_node, to = node, "relay node re-allocated");
        let relay = Some(relay);
        let msg = |side: u8| {
            encode_signaling(
                0,
                Body::RelayAllocated(sig::RelayAllocated {
                    session_token: token.to_vec(),
                    relay: self.for_side(&relay, side),
                }),
            )
        };
        let (mc, mh) = (
            msg(archdesk_proto::relay::SIDE_CONTROLLER),
            msg(archdesk_proto::relay::SIDE_HOST),
        );
        self.deliver(&mut st, ctrl, mc);
        self.deliver(&mut st, host, mh);
        vec![]
    }

    /// Periodic cleanup: unanswered requests time out (controller gets
    /// `ConnectReject{TIMEOUT}`), sessions whose parties are both gone are
    /// dropped, expired mailboxes / resume tokens / idle buckets are freed.
    pub fn sweep(&self, now: Instant) {
        let pending_ttl = Duration::from_secs(self.cfg.pending_session_ttl_secs);
        let session_ttl = Duration::from_secs(self.cfg.session_ttl_secs);
        {
            let mut st = self.st();
            st.node_reports
                .retain(|_, (_, t)| now.saturating_duration_since(*t) < NODE_REPORT_TTL);
            st.node_dead_until.retain(|_, t| now < *t);
            st.node_down_reports.retain(|_, v| {
                v.retain(|(_, t)| now.saturating_duration_since(*t) < NODE_DOWN_WINDOW);
                !v.is_empty()
            });
            self.sweep_calls(&mut st, now);
            st.away.retain(|_, a| now < a.until);
            {
                // A device dropped for a full or closed queue never went
                // through `go_offline`: its token starts to expire here.
                let State { online, resume, .. } = &mut *st;
                let ttl = self.resume_ttl();
                resume.retain(|token, r| {
                    if r.expires.is_none()
                        && online.get(&r.device).is_none_or(|p| p.resume != *token)
                    {
                        r.expires = Some(now + ttl);
                    }
                    r.expires.is_none_or(|e| now < e)
                });
            }
            let mut timed_out = Vec::new();
            let State {
                online,
                away,
                sessions,
                ..
            } = &mut *st;
            sessions.retain(|token, s| {
                let age = now.saturating_duration_since(s.created);
                if !s.answered && age >= pending_ttl {
                    timed_out.push((*token, s.controller, s.host));
                    return false;
                }
                let present = |d: u32| online.contains_key(&d) || away.contains_key(&d);
                age < session_ttl && (present(s.controller) || present(s.host))
            });
            for (token, ctrl, host) in timed_out {
                self.deliver(
                    &mut st,
                    ctrl,
                    reject(0, &token, connect_reject::Reason::Timeout),
                );
                self.deliver(
                    &mut st,
                    host,
                    reject(0, &token, connect_reject::Reason::Timeout),
                );
            }
            if st.sessions.capacity() > 64 && st.sessions.capacity() > st.sessions.len() * 4 {
                st.sessions.shrink_to_fit();
            }
        }
        for device in self.relay.sweep(now) {
            self.abuse.note_idle_relay(device, now);
        }
        self.abuse.sweep(now);
        self.relay_peak
            .fetch_max(self.relay.active(), Ordering::Relaxed);
        if let Some((sessions, max, mbps, total_mbps)) = self.relay.saturation() {
            self.alert(crate::alerts::Event::RelaySaturation {
                sessions,
                max,
                mbps,
                total_mbps,
            });
        }
        self.lim_register_new.prune(now);
        self.lim_register_any.prune(now);
        self.lim_register_params.prune(now);
        for l in [&self.lim_register_any_net, &self.lim_register_params_net]
            .into_iter()
            .flatten()
        {
            l.prune(now);
        }
        self.lim_ws.prune(now);
        self.lim_conn_src.prune(now);
        self.lim_conn_dst.prune(now);
        self.lim_presence.prune(now);
        self.lim_calls.prune(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use archdesk_proto::codec::{Decoded, decode_signaling};

    fn hub() -> Hub {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("archdesk-hub-{}-{n}", std::process::id()));
        let store = Arc::new(Store::open(&dir.join("db.redb")).unwrap());
        let cfg = ServerConfig {
            pending_session_ttl_secs: 1,
            ..ServerConfig::default()
        };
        Hub::new(cfg, store)
    }

    fn body(b: &[u8]) -> Body {
        match decode_signaling(b).unwrap() {
            Decoded::Known(e) => e.body.unwrap(),
            Decoded::Unknown { .. } => panic!("unknown"),
        }
    }

    fn online(h: &Hub, id: DeviceId, now: Instant) -> mpsc::Receiver<Out> {
        let (tx, rx) = mpsc::channel(OUTBOX);
        h.go_online(id, h.next_conn_id(), tx, random_bytes(), now)
            .unwrap();
        rx
    }

    /// A device dropped because its queue was full: its resume token still
    /// works for a while, then it goes (it used to stay forever).
    #[test]
    fn resume_token_of_a_dropped_slow_device_expires() {
        let h = hub();
        let t0 = Instant::now();
        let id = DeviceId::from_payload(4711).unwrap();
        let (tx, _rx) = mpsc::channel(1);
        let token: ResumeToken = random_bytes();
        h.go_online(id, h.next_conn_id(), tx, token, t0).unwrap();
        {
            let mut st = h.st();
            assert!(h.deliver(&mut st, id.get(), vec![1]));
            assert!(!h.deliver(&mut st, id.get(), vec![2]), "the queue is full");
        }
        assert_eq!(h.online_count(), 0);
        h.sweep(t0);
        assert_eq!(h.st().resume.len(), 1);
        h.sweep(t0 + h.resume_ttl() + Duration::from_secs(1));
        assert_eq!(h.st().resume.len(), 0);
        // One that is connected keeps its token.
        let _rx = online(&h, id, t0);
        h.sweep(t0 + h.resume_ttl() * 10);
        assert_eq!(h.st().resume.len(), 1);
    }

    /// Anti-abuse in routing: a banned owner cluster gets no connect / relay;
    /// devices without abuse facts (no login seen) keep the classic limits;
    /// an unbanned owner works again and its relay carries its quota.
    #[test]
    fn banned_owner_gets_no_sessions() {
        let h = hub();
        let t0 = Instant::now();
        let (a, b) = (
            DeviceId::from_payload(1111).unwrap(),
            DeviceId::from_payload(2222).unwrap(),
        );
        let _ra = online(&h, a, t0);
        let _rb = online(&h, b, t0);
        let src: IpAddr = "198.51.100.1".parse().unwrap();
        h.abuse.note_login(a.get(), Some([9; 32]), 0, src, t0);
        let key = crate::abuse::Key::Hw([9; 32]);
        h.abuse.ban(key, 600, "test", t0);
        let req = |to: DeviceId| {
            Body::ConnectRequest(sig::ConnectRequest {
                target_id: to.get(),
                ..Default::default()
            })
        };
        match body(&h.handle(a, 1, req(b), t0)[0]) {
            Body::Error(e) => {
                assert_eq!(e.code, Code::RateLimited as i32);
                assert!(e.message.contains("temporarily blocked"), "{}", e.message);
            }
            o => panic!("{o:?}"),
        }
        assert!(matches!(
            body(&h.handle(b, 2, req(a), t0)[0]),
            Body::ConnectAck(_)
        ));
        assert!(h.abuse.unban(key));
        match body(&h.handle(a, 3, req(b), t0)[0]) {
            Body::ConnectAck(ack) => assert!(ack.relay.is_some()),
            o => panic!("{o:?}"),
        }
    }

    #[test]
    fn ipv6_is_keyed_by_64() {
        let a: IpAddr = "2001:db8:1:2:aaaa::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:bbbb::2".parse().unwrap();
        assert_eq!(ip_key(a), ip_key(b));
        let m: IpAddr = "::ffff:1.2.3.4".parse().unwrap();
        assert_eq!(ip_key(m), "1.2.3.4".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn pending_request_times_out_and_away_mailbox_queues() {
        let h = hub();
        let t0 = Instant::now();
        let (a, b) = (
            DeviceId::from_payload(1111).unwrap(),
            DeviceId::from_payload(2222).unwrap(),
        );
        let mut ra = online(&h, a, t0);
        let mut rb = online(&h, b, t0);
        let req = sig::ConnectRequest {
            target_id: b.get(),
            ..Default::default()
        };
        let r = h.handle(a, 5, Body::ConnectRequest(req), t0);
        assert!(matches!(body(&r[0]), Body::ConnectAck(_)));
        assert!(matches!(rb.try_recv(), Ok(Out::Msg(_))));
        // b drops; the timeout notice for b is queued in its mailbox.
        h.go_offline(b, 2, t0);
        h.sweep(t0 + Duration::from_secs(2));
        match ra.try_recv() {
            Ok(Out::Msg(m)) => match body(&m) {
                Body::ConnectReject(r) => {
                    assert_eq!(r.reason, connect_reject::Reason::Timeout as i32)
                }
                o => panic!("{o:?}"),
            },
            o => panic!("{o:?}"),
        }
        assert_eq!(h.session_count(), 0);
        let (tx, _rx) = mpsc::channel(OUTBOX);
        let q = h
            .go_online(b, 99, tx, random_bytes(), t0 + Duration::from_secs(2))
            .unwrap();
        assert_eq!(q.len(), 1);
    }

    /// 1.10: the main window logs in as the companion of the service's ID:
    /// it connects out (the host sees the real ID, the answer comes back to
    /// the companion), is never a target, and does not displace the service.
    #[test]
    fn companion_connects_out_and_is_never_a_target() {
        let h = hub();
        let t0 = Instant::now();
        let (a, b) = (
            DeviceId::from_payload(3333).unwrap(),
            DeviceId::from_payload(4444).unwrap(),
        );
        let comp = Route {
            id: a,
            companion: true,
            agent: false,
        };
        let mut ra = online(&h, a, t0);
        let (tx, mut rc) = mpsc::channel(OUTBOX);
        h.go_online(comp, h.next_conn_id(), tx, random_bytes(), t0)
            .unwrap();
        let mut rb = online(&h, b, t0);
        assert!(ra.try_recv().is_err(), "the service stays connected");
        let r = h.handle(
            comp,
            1,
            Body::ConnectRequest(sig::ConnectRequest {
                target_id: b.get(),
                ..Default::default()
            }),
            t0,
        );
        let Body::ConnectAck(ack) = body(&r[0]) else {
            panic!()
        };
        let Ok(Out::Msg(m)) = rb.try_recv() else {
            panic!()
        };
        let Body::IncomingRequest(inc) = body(&m) else {
            panic!()
        };
        assert_eq!(inc.from_id, a.get());
        h.handle(
            b,
            2,
            Body::ConnectAnswer(sig::ConnectAnswer {
                session_token: ack.session_token,
                ..Default::default()
            }),
            t0,
        );
        assert!(
            matches!(rc.try_recv(), Ok(Out::Msg(_))),
            "answer to the companion"
        );
        assert!(ra.try_recv().is_err(), "not to the service");
        // Connecting to the own ID (the service) is refused; incoming
        // requests for the ID go to the service only.
        let r = h.handle(
            comp,
            3,
            Body::ConnectRequest(sig::ConnectRequest {
                target_id: a.get(),
                ..Default::default()
            }),
            t0,
        );
        assert!(matches!(body(&r[0]), Body::Error(_)));
        h.handle(
            b,
            4,
            Body::ConnectRequest(sig::ConnectRequest {
                target_id: a.get(),
                ..Default::default()
            }),
            t0,
        );
        assert!(matches!(ra.try_recv(), Ok(Out::Msg(_))));
        assert!(rc.try_recv().is_err());
    }

    // ---------------------------------------------------------- calls (1.11)

    /// A registered device with X25519 key `[n; 32]`.
    fn device(h: &Hub, n: u8) -> DeviceId {
        let mut seed = u32::from(n) * 7919;
        h.store
            .register(&[n; 32], &[n; 32], "t", 0, || {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                seed
            })
            .unwrap()
            .0
    }

    fn drain(rx: &mut mpsc::Receiver<Out>) -> Vec<Body> {
        let mut v = Vec::new();
        while let Ok(Out::Msg(m)) = rx.try_recv() {
            v.push(body(&m));
        }
        v
    }

    fn joined(r: &[Vec<u8>]) -> sig::CallJoined {
        match body(&r[0]) {
            Body::CallJoined(j) => j,
            o => panic!("{o:?}"),
        }
    }

    /// Control plane: create -> code, join by code (and id), roster pushed to
    /// everyone, 4 members max, pairwise signals relayed with the server-set
    /// sender, state flags, kick only by the creator (creator handover on
    /// leave), invitations to online contacts only, node choice over all
    /// participants (RTT sum x load) with failover, call ends when empty.
    #[test]
    fn calls_roster_signals_kick_invite_and_nodes() {
        let h = three_node_hub();
        let t0 = Instant::now();
        let ids: Vec<DeviceId> = (1..=6).map(|n| device(&h, 40 + n)).collect();
        let mut rx: Vec<_> = ids.iter().map(|d| online(&h, *d, t0)).collect();
        let keys = |i: usize| ((40 + i as u8 + 1), [9u8; 32]);
        // RU (1) is closest for everyone but loaded; DE (2) healthy.
        let rtts = vec![rtt(0, 80, 0), rtt(1, 20, 93), rtt(2, 40, 10)];
        let create = |i: usize| {
            let (k, e) = keys(i);
            h.handle(
                ids[i],
                1,
                Body::CallCreate(sig::CallCreate {
                    name: format!("p{i}"),
                    static_pub: vec![k; 32],
                    eph_pub: e.to_vec(),
                    node_rtts: rtts.clone(),
                    ..Default::default()
                }),
                t0,
            )
        };
        let j0 = joined(&create(0));
        assert_eq!(j0.sender_id, 1);
        assert_eq!(
            j0.media.as_ref().unwrap().node_id,
            2,
            "loaded RU loses to DE"
        );
        let code = j0.code.clone();
        assert_eq!(parse_code(&code).map(|c| c >= 100_000), Some(true));
        // Wrong static key (not the registered one): refused.
        let r = h.handle(
            ids[1],
            2,
            Body::CallJoin(sig::CallJoin {
                code: code.clone(),
                static_pub: vec![1; 32],
                eph_pub: vec![2; 32],
                ..Default::default()
            }),
            t0,
        );
        assert!(matches!(body(&r[0]), Body::Error(_)));
        let join = |i: usize, by_id: bool| {
            let (k, e) = keys(i);
            h.handle(
                ids[i],
                3,
                Body::CallJoin(sig::CallJoin {
                    code: if by_id { String::new() } else { code.clone() },
                    call_id: if by_id {
                        j0.call_id.clone()
                    } else {
                        Vec::new()
                    },
                    name: format!("p{i}"),
                    static_pub: vec![k; 32],
                    eph_pub: e.to_vec(),
                    node_rtts: rtts.clone(),
                    ..Default::default()
                }),
                t0,
            )
        };
        let j1 = joined(&join(1, false));
        let j2 = joined(&join(2, true));
        let j3 = joined(&join(3, false));
        assert_eq!((j1.sender_id, j2.sender_id, j3.sender_id), (2, 3, 4));
        assert_eq!(j3.roster.len(), 4);
        // Each ticket is for its own sender and node.
        let t3 =
            archdesk_proto::calls::CallTicket::parse(&j3.media.as_ref().unwrap().ticket).unwrap();
        assert_eq!((t3.sender, t3.node_id, t3.device_id), (4, 2, ids[3].get()));
        // Full.
        let r = join(4, false);
        assert!(matches!(body(&r[0]), Body::CallEnded(ref e) if e.reason == "full"));
        // Everyone got roster updates; the creator saw the 4-member roster.
        let b0 = drain(&mut rx[0]);
        assert!(
            b0.iter()
                .any(|b| matches!(b, Body::CallRoster(r) if r.members.len() == 4))
        );
        for r in rx.iter_mut().take(4).skip(1) {
            drain(r);
        }
        // Pairwise signal 1 -> 3, sender set by the server (no spoofing).
        h.handle(
            ids[0],
            4,
            Body::CallSignal(sig::CallSignal {
                to_sender: 3,
                from_sender: 4,
                payload: vec![7; 40],
                ..Default::default()
            }),
            t0,
        );
        let b2 = drain(&mut rx[2]);
        assert!(
            matches!(&b2[..], [Body::CallSignal(s)] if s.from_sender == 1 && s.payload == vec![7; 40])
        );
        assert!(drain(&mut rx[1]).is_empty());
        // State flags go into the roster.
        h.handle(
            ids[1],
            5,
            Body::CallState(sig::CallState {
                muted: true,
                ..Default::default()
            }),
            t0,
        );
        let b3 = drain(&mut rx[3]);
        assert!(b3.iter().any(|b| matches!(b, Body::CallRoster(r)
            if r.members.iter().any(|m| m.sender_id == 2 && m.muted))));
        // Only the creator removes people.
        let r = h.handle(
            ids[1],
            6,
            Body::CallKick(sig::CallKick {
                sender_id: 3,
                ..Default::default()
            }),
            t0,
        );
        assert!(matches!(body(&r[0]), Body::Error(_)));
        h.handle(
            ids[0],
            7,
            Body::CallKick(sig::CallKick {
                sender_id: 3,
                ..Default::default()
            }),
            t0,
        );
        assert!(
            drain(&mut rx[2])
                .iter()
                .any(|b| matches!(b, Body::CallEnded(e) if e.reason == "kicked"))
        );
        // Invitation: an online contact gets it with the code (inviter: ringing
        // once the invitee confirms, 1.13); offline = state.
        let r = h.handle(
            ids[0],
            8,
            Body::CallInvite(sig::CallInvite {
                target_id: ids[4].get(),
                ..Default::default()
            }),
            t0,
        );
        assert!(r.is_empty(), "delivered is not ringing yet");
        let b4 = drain(&mut rx[4]);
        assert!(
            matches!(&b4[..], [Body::CallInvited(i)] if i.code == code && i.from_id == ids[0].get() && i.members == 3)
        );
        let Body::CallInvited(inv) = &b4[0] else {
            panic!()
        };
        drain(&mut rx[0]);
        h.handle(
            ids[4],
            10,
            Body::CallInviteAnswer(sig::CallInviteAnswer {
                call_id: inv.call_id.clone(),
                inviter_id: ids[0].get(),
                state: calls::INVITE_RINGING,
                ..Default::default()
            }),
            t0,
        );
        assert!(drain(&mut rx[0]).iter().any(
            |b| matches!(b, Body::CallInviteAnswer(a) if a.state == calls::INVITE_RINGING && a.from_id == ids[4].get())
        ));
        h.go_offline(ids[5], 6, t0);
        let r = h.handle(
            ids[0],
            9,
            Body::CallInvite(sig::CallInvite {
                target_id: ids[5].get(),
                ..Default::default()
            }),
            t0,
        );
        assert!(
            matches!(body(&r[0]), Body::CallInviteAnswer(ref a) if a.state == calls::INVITE_OFFLINE)
        );
        // Decline reaches the inviter.
        h.handle(
            ids[4],
            10,
            Body::CallInviteAnswer(sig::CallInviteAnswer {
                call_id: j0.call_id.clone(),
                inviter_id: ids[0].get(),
                accept: false,
                ..Default::default()
            }),
            t0,
        );
        assert!(drain(&mut rx[0]).iter().any(
            |b| matches!(b, Body::CallInviteAnswer(a) if !a.accept && a.from_id == ids[4].get())
        ));
        // Failover: DE dies -> everyone gets media on another node, once most
        // members report it (one member alone is that member's link).
        let later = t0 + Duration::from_secs(11);
        let down = |i: usize| {
            h.handle(
                ids[i],
                11,
                Body::CallNodeDown(sig::CallNodeDown {
                    node_id: 2,
                    ..Default::default()
                }),
                later,
            )
        };
        down(1);
        assert!(
            !drain(&mut rx[0])
                .iter()
                .any(|b| matches!(b, Body::CallMediaUpdate(_))),
            "a single report does not move the call"
        );
        down(3);
        for i in [0, 1, 3] {
            let b = drain(&mut rx[i]);
            assert!(
                b.iter().any(|b| matches!(b, Body::CallMediaUpdate(u) if u.media.as_ref().is_some_and(|m| m.node_id != 2))),
                "member {i}: {b:?}"
            );
        }
        // Creator leaves: the next lowest sender becomes creator; then all leave.
        h.handle(ids[0], 12, Body::CallLeave(sig::CallLeave::default()), t0);
        assert!(
            drain(&mut rx[1])
                .iter()
                .any(|b| matches!(b, Body::CallRoster(r) if r.creator_sender == 2))
        );
        h.handle(ids[1], 13, Body::CallLeave(sig::CallLeave::default()), t0);
        h.handle(ids[3], 14, Body::CallLeave(sig::CallLeave::default()), t0);
        let r = join(4, false);
        assert!(
            matches!(body(&r[0]), Body::CallEnded(ref e) if e.reason == "not found"),
            "empty call is gone"
        );
    }

    /// An unanswered invitation expires: the inviter gets "missed", the
    /// invitee's notification is withdrawn; joining settles it.
    #[test]
    fn invitations_expire_and_names_travel() {
        let h = three_node_hub();
        let t0 = Instant::now();
        let (a, b, c) = (device(&h, 71), device(&h, 72), device(&h, 73));
        let mut ra = online(&h, a, t0);
        let mut rb = online(&h, b, t0);
        let mut rc = online(&h, c, t0);
        h.handle(
            a,
            1,
            Body::CallCreate(sig::CallCreate {
                name: "Anna".into(),
                static_pub: vec![71; 32],
                eph_pub: vec![1; 32],
                ..Default::default()
            }),
            t0,
        );
        for t in [b, c] {
            h.handle(
                a,
                2,
                Body::CallInvite(sig::CallInvite {
                    target_id: t.get(),
                    ..Default::default()
                }),
                t0,
            );
        }
        let inv = drain(&mut rb);
        assert!(
            inv.iter()
                .any(|x| matches!(x, Body::CallInvited(i) if i.names == vec!["Anna".to_owned()]))
        );
        let Some(Body::CallInvited(i)) =
            inv.into_iter().find(|x| matches!(x, Body::CallInvited(_)))
        else {
            panic!()
        };
        // B joins in time (settled); C never answers.
        h.handle(
            b,
            3,
            Body::CallJoin(sig::CallJoin {
                call_id: i.call_id,
                static_pub: vec![72; 32],
                eph_pub: vec![2; 32],
                ..Default::default()
            }),
            t0,
        );
        drain(&mut ra);
        drain(&mut rc);
        h.sweep(t0 + calls::INVITE_TTL + Duration::from_secs(1));
        let fa = drain(&mut ra);
        assert!(fa.iter().any(|x| matches!(x, Body::CallInviteAnswer(s) if s.state == calls::INVITE_EXPIRED && s.from_id == c.get())));
        assert!(
            !fa.iter()
                .any(|x| matches!(x, Body::CallInviteAnswer(s) if s.from_id == b.get()))
        );
        assert!(
            drain(&mut rc).iter().any(
                |x| matches!(x, Body::CallInviteAnswer(s) if s.state == calls::INVITE_WITHDRAWN)
            )
        );
    }

    /// 1.12: invitations go to every login that can ring (window companion,
    /// notifier agent), never only to a headless service; the inviter hears
    /// ringing / no app / offline; answering on one login closes the others.
    #[test]
    fn invitations_reach_ui_logins_not_the_headless_service() {
        let h = three_node_hub();
        let t0 = Instant::now();
        let (a, svc, solo, gone) = (
            device(&h, 81),
            device(&h, 82),
            device(&h, 83),
            device(&h, 84),
        );
        let mut ra = online(&h, a, t0);
        // (a) service + window companion + notifier agent.
        let mut rs = online(&h, svc, t0);
        h.set_headless(svc.into(), true);
        let comp = Route {
            id: svc,
            companion: true,
            agent: false,
        };
        let agent = Route {
            id: svc,
            companion: true,
            agent: true,
        };
        let (tx, mut rw) = mpsc::channel(OUTBOX);
        h.go_online(comp, h.next_conn_id(), tx, random_bytes(), t0)
            .unwrap();
        let (tx, mut rg) = mpsc::channel(OUTBOX);
        h.go_online(agent, h.next_conn_id(), tx, random_bytes(), t0)
            .unwrap();
        // (b) service only.
        let mut ro = online(&h, solo, t0);
        h.set_headless(solo.into(), true);
        h.handle(
            a,
            1,
            Body::CallCreate(sig::CallCreate {
                name: "Anna".into(),
                static_pub: vec![81; 32],
                eph_pub: vec![1; 32],
                ..Default::default()
            }),
            t0,
        );
        let invite = |t: DeviceId| {
            let r = h.handle(
                a,
                2,
                Body::CallInvite(sig::CallInvite {
                    target_id: t.get(),
                    ..Default::default()
                }),
                t0,
            );
            match r.first().map(|m| body(m)) {
                None => None,
                Some(Body::CallInviteAnswer(s)) => Some(s.state),
                Some(b) => panic!("{b:?}"),
            }
        };
        let invited = |v: &[Body]| v.iter().any(|x| matches!(x, Body::CallInvited(_)));
        assert_eq!(
            invite(svc),
            None,
            "delivered; ringing comes with the confirmation"
        );
        assert!(invited(&drain(&mut rw)), "window companion rings");
        let g = drain(&mut rg);
        assert!(invited(&g), "notifier agent rings");
        assert!(
            !invited(&drain(&mut rs)),
            "the headless service is not a UI"
        );
        assert_eq!(invite(solo), Some(calls::INVITE_NO_APP));
        assert!(invited(&drain(&mut ro)), "the service still hears it");
        // (c) nothing online.
        assert_eq!(invite(gone), Some(calls::INVITE_OFFLINE));
        drain(&mut ra);
        // The window answers: the agent closes without a missed entry.
        let Some(Body::CallInvited(i)) = g.into_iter().find(|x| matches!(x, Body::CallInvited(_)))
        else {
            panic!()
        };
        h.handle(
            comp,
            3,
            Body::CallInviteAnswer(sig::CallInviteAnswer {
                call_id: i.call_id.clone(),
                inviter_id: a.get(),
                accept: true,
                ..Default::default()
            }),
            t0,
        );
        assert!(
            drain(&mut rg).iter().any(
                |x| matches!(x, Body::CallInviteAnswer(s) if s.state == calls::INVITE_ELSEWHERE)
            )
        );
        assert!(
            !drain(&mut rw)
                .iter()
                .any(|x| matches!(x, Body::CallInviteAnswer(_))),
            "not to the answering login"
        );
        assert!(drain(&mut ra).iter().any(
            |x| matches!(x, Body::CallInviteAnswer(s) if s.state == calls::INVITE_ANSWER && s.accept)
        ));
    }

    /// 1.15 host moderation: only the host acts; hard mute sticks (the
    /// target cannot unmute) until allowed; remove / ban / lock; host transfer.
    #[test]
    fn host_moderation_is_enforced_by_the_server() {
        use archdesk_proto::calls as cw;
        let h = three_node_hub();
        let t0 = Instant::now();
        let ids: Vec<DeviceId> = (0..4).map(|i| device(&h, 101 + i)).collect();
        let mut rx: Vec<_> = ids.iter().map(|d| online(&h, *d, t0)).collect();
        let r = h.handle(
            ids[0],
            1,
            Body::CallCreate(sig::CallCreate {
                name: "host".into(),
                static_pub: vec![101; 32],
                eph_pub: vec![1; 32],
                ..Default::default()
            }),
            t0,
        );
        let Body::CallJoined(j) = body(&r[0]) else {
            panic!()
        };
        let call_id = j.call_id.clone();
        for (i, d) in ids.iter().enumerate().take(3).skip(1) {
            h.handle(
                *d,
                2,
                Body::CallJoin(sig::CallJoin {
                    call_id: call_id.clone(),
                    static_pub: vec![101 + i as u8; 32],
                    eph_pub: vec![2; 32],
                    ..Default::default()
                }),
                t0,
            );
        }
        let md = |who: usize, action: u32, target: u32, hard: bool| {
            h.handle(
                ids[who],
                3,
                Body::CallModerate(sig::CallModerate {
                    call_id: call_id.clone(),
                    action,
                    target_sender: target,
                    hard,
                }),
                t0,
            )
        };
        let roster = |rx: &mut mpsc::Receiver<Out>| {
            drain(rx)
                .into_iter()
                .filter_map(|b| match b {
                    Body::CallRoster(r) => Some(r),
                    _ => None,
                })
                .next_back()
        };
        for r in rx.iter_mut() {
            drain(r);
        }
        // Not the host: refused.
        let r = md(1, cw::MOD_MUTE, 3, true);
        assert!(matches!(body(&r[0]), Body::Error(e) if e.code == Code::Unauthorized as i32));
        // Hard mute of sender 2: told, roster flags, cannot unmute itself.
        assert!(md(0, cw::MOD_MUTE, 2, true).is_empty());
        assert!(
            drain(&mut rx[1])
                .iter()
                .any(|b| matches!(b, Body::CallModerated(m) if m.action == cw::MOD_MUTE && m.hard))
        );
        h.handle(
            ids[1],
            4,
            Body::CallState(sig::CallState {
                call_id: call_id.clone(),
                muted: false,
                ..Default::default()
            }),
            t0,
        );
        let ro = roster(&mut rx[0]).unwrap();
        let m2 = ro.members.iter().find(|m| m.sender_id == 2).unwrap();
        assert!(m2.muted && m2.hard_muted, "hard mute sticks");
        md(0, cw::MOD_ALLOW_UNMUTE, 2, false);
        h.handle(
            ids[1],
            5,
            Body::CallState(sig::CallState {
                call_id: call_id.clone(),
                muted: false,
                ..Default::default()
            }),
            t0,
        );
        let ro = roster(&mut rx[0]).unwrap();
        assert!(!ro.members.iter().find(|m| m.sender_id == 2).unwrap().muted);
        // Lock: a new person is refused; ban: removed and cannot return.
        md(0, cw::MOD_LOCK, 0, false);
        let r = h.handle(
            ids[3],
            6,
            Body::CallJoin(sig::CallJoin {
                call_id: call_id.clone(),
                static_pub: vec![104; 32],
                eph_pub: vec![2; 32],
                ..Default::default()
            }),
            t0,
        );
        assert!(matches!(body(&r[0]), Body::CallEnded(e) if e.reason == "locked"));
        let text = h.metrics.render(0, 0, 0);
        assert!(
            text.contains("archdesk_calls_joins_failed_total{stage=\"locked\"} 1"),
            "{text}"
        );
        assert!(text.contains("archdesk_calls_node_moves_total{reason=\"node_down\"}"));
        assert!(text.contains("archdesk_invites_delivered_total"));
        md(0, cw::MOD_UNLOCK, 0, false);
        md(0, cw::MOD_BAN, 3, false);
        assert!(
            drain(&mut rx[2])
                .iter()
                .any(|b| matches!(b, Body::CallEnded(e) if e.reason == "banned"))
        );
        let r = h.handle(
            ids[2],
            7,
            Body::CallJoin(sig::CallJoin {
                call_id: call_id.clone(),
                static_pub: vec![103; 32],
                eph_pub: vec![2; 32],
                ..Default::default()
            }),
            t0,
        );
        assert!(matches!(body(&r[0]), Body::CallEnded(e) if e.reason == "banned"));
        // Host transfer: the old host can no longer act, the new one can.
        md(0, cw::MOD_MAKE_HOST, 2, false);
        assert_eq!(roster(&mut rx[0]).unwrap().creator_sender, 2);
        let r = md(0, cw::MOD_LOCK, 0, false);
        assert!(matches!(body(&r[0]), Body::Error(_)));
        assert!(md(1, cw::MOD_KICK, 1, false).is_empty());
        assert!(
            drain(&mut rx[0])
                .iter()
                .any(|b| matches!(b, Body::CallEnded(e) if e.reason == "kicked"))
        );
    }
    /// 1.14: members that report binding but never bind are removed after
    /// 30 s ("media not connected"); bound ones stay; three such failures
    /// put the device into a 60 s cooldown for create / join.
    #[test]
    fn half_open_members_are_swept_and_repeated_failures_cool_down() {
        let h = three_node_hub();
        let t0 = Instant::now();
        let (a, b) = (device(&h, 91), device(&h, 92));
        let mut ra = online(&h, a, t0);
        let mut rb = online(&h, b, t0);
        let create = |d: DeviceId, s: u8, at: Instant| {
            h.handle(
                d,
                1,
                Body::CallCreate(sig::CallCreate {
                    name: "x".into(),
                    static_pub: vec![s; 32],
                    eph_pub: vec![1; 32],
                    reports_bound: true,
                    ..Default::default()
                }),
                at,
            )
        };
        // B binds (reports it) and stays; A never binds and is removed.
        let r = create(b, 92, t0);
        let Body::CallJoined(jb) = body(&r[0]) else {
            panic!()
        };
        h.handle(
            b,
            2,
            Body::CallState(sig::CallState {
                call_id: jb.call_id.clone(),
                media_bound: true,
                ..Default::default()
            }),
            t0 + Duration::from_secs(1),
        );
        let mut t = t0;
        for round in 0..3 {
            let r = create(a, 91, t);
            assert!(matches!(body(&r[0]), Body::CallJoined(_)), "round {round}");
            drain(&mut ra);
            t += calls::HALF_OPEN + Duration::from_secs(1);
            h.sweep(t);
            assert!(
                drain(&mut ra)
                    .iter()
                    .any(|x| matches!(x, Body::CallEnded(e) if e.reason == "media not connected")),
                "round {round}: half-open member removed"
            );
        }
        assert!(
            !drain(&mut rb)
                .iter()
                .any(|x| matches!(x, Body::CallEnded(_))),
            "the bound member stays"
        );
        assert_eq!(
            h.metrics.calls_joins_failed[5].load(std::sync::atomic::Ordering::Relaxed),
            3,
            "media_not_connected counted"
        );
        // Cooldown after three failures, over after 60 s.
        let r = create(a, 91, t);
        assert!(matches!(body(&r[0]), Body::Error(e) if e.code == Code::RateLimited as i32));
        let r = create(a, 91, t + Duration::from_secs(61));
        assert!(matches!(body(&r[0]), Body::CallJoined(_)));
        // Clients that do not report binding (older) are never swept.
        let r = h.handle(
            b,
            3,
            Body::CallCreate(sig::CallCreate {
                name: "old".into(),
                static_pub: vec![92; 32],
                eph_pub: vec![2; 32],
                ..Default::default()
            }),
            t,
        );
        assert!(matches!(body(&r[0]), Body::CallJoined(_)));
        drain(&mut rb);
        h.sweep(t + Duration::from_secs(120));
        assert!(
            !drain(&mut rb)
                .iter()
                .any(|x| matches!(x, Body::CallEnded(e) if e.reason == "media not connected"))
        );
    }
    /// Joins are rate limited (join-code guessing) and members whose login
    /// stays away leave the call.
    #[test]
    fn call_joins_are_limited_and_absent_members_leave() {
        let h = three_node_hub();
        let t0 = Instant::now();
        let a = device(&h, 61);
        let b = device(&h, 62);
        let _ra = online(&h, a, t0);
        let mut rb = online(&h, b, t0);
        let j = joined(&h.handle(
            a,
            1,
            Body::CallCreate(sig::CallCreate {
                static_pub: vec![61; 32],
                eph_pub: vec![1; 32],
                ..Default::default()
            }),
            t0,
        ));
        let mut limited = false;
        for n in 0..CALL_OPS_PER_MIN + 1 {
            let r = h.handle(
                b,
                2,
                Body::CallJoin(sig::CallJoin {
                    code: format_code(100_000 + n),
                    static_pub: vec![62; 32],
                    eph_pub: vec![2; 32],
                    ..Default::default()
                }),
                t0,
            );
            limited |=
                matches!(body(&r[0]), Body::Error(ref e) if e.code == Code::RateLimited as i32);
        }
        assert!(limited);
        let later = t0 + Duration::from_secs(120);
        let r = h.handle(
            b,
            3,
            Body::CallJoin(sig::CallJoin {
                call_id: j.call_id.clone(),
                static_pub: vec![62; 32],
                eph_pub: vec![2; 32],
                ..Default::default()
            }),
            later,
        );
        assert_eq!(joined(&r).sender_id, 2);
        drain(&mut rb);
        // a's login is gone for longer than the grace: it leaves.
        h.go_offline(a, 1, later);
        h.sweep(later + Duration::from_secs(1));
        h.sweep(later + Duration::from_secs(62));
        assert!(
            drain(&mut rb)
                .iter()
                .any(|x| matches!(x, Body::CallRoster(r) if r.members.len() == 1))
        );
    }
    // ---------------------------------------------------------- relay nodes (1.9)

    const SECRET_RU: [u8; 32] = [0x5a; 32];
    const SECRET_DE: [u8; 32] = [0x6b; 32];

    /// Primary "NL" (node 0, own relay) + relay-only nodes RU (1) and DE (2).
    fn three_node_hub() -> Hub {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = N.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("archdesk-hub3-{}-{n}", std::process::id()));
        let store = Arc::new(Store::open(&dir.join("db.redb")).unwrap());
        let node = |id: u16, name: &str, s: [u8; 32]| crate::config::RemoteNode {
            id,
            name: name.into(),
            udp_addr: format!("203.0.113.{id}:8953"),
            key_id: 1,
            secret: archdesk_proto::nodes::secret_hex(&s),
            ..Default::default()
        };
        let cfg = ServerConfig {
            node: crate::config::NodeConfig {
                id: 0,
                name: "NL".into(),
                ..Default::default()
            },
            nodes: vec![node(1, "RU", SECRET_RU), node(2, "DE", SECRET_DE)],
            limits: crate::config::Limits {
                pending_per_device: 64,
                sessions_per_device: 64,
                connect_burst: 64,
                ..Default::default()
            },
            ..ServerConfig::default()
        };
        cfg.validate().unwrap();
        Hub::new(cfg, store)
    }

    fn rtt(id: u32, ms: u32, load: u32) -> sig::NodeRtt {
        sig::NodeRtt {
            node_id: id,
            rtt_ms: ms,
            load_score: load,
            ..Default::default()
        }
    }

    /// Connect with the controller's and the host's measurements; returns
    /// the relay info both get.
    fn connect_with(
        h: &Hub,
        ctrl: (&[sig::NodeRtt], DeviceId),
        host: (&[sig::NodeRtt], DeviceId),
        now: Instant,
    ) -> sig::RelayInfo {
        h.handle(
            host.1,
            1,
            Body::NodeReport(sig::NodeReport {
                rtts: host.0.to_vec(),
            }),
            now,
        );
        let r = h.handle(
            ctrl.1,
            2,
            Body::ConnectRequest(sig::ConnectRequest {
                target_id: host.1.get(),
                node_rtts: ctrl.0.to_vec(),
                ..Default::default()
            }),
            now,
        );
        match body(&r[0]) {
            Body::ConnectAck(a) => a.relay.unwrap(),
            o => panic!("{o:?}"),
        }
    }

    /// The selection on the primary: lowest RTT sum wins; an overloaded
    /// low-RTT node loses to a healthy higher-RTT one; the ticket is valid
    /// only on its node; a dead node mid-session is replaced (both sides
    /// get the new allocation); old clients (no measurements) stay on the
    /// primary's own relay.
    #[test]
    fn three_nodes_pick_by_rtt_sum_and_load_and_fail_over() {
        let h = three_node_hub();
        let t0 = Instant::now();
        let (a, b) = (
            DeviceId::from_payload(3333).unwrap(),
            DeviceId::from_payload(4444).unwrap(),
        );
        let (_ra, mut rb) = (online(&h, a, t0), online(&h, b, t0));
        let nl = h.node_list();
        assert_eq!(nl.len(), 3);
        assert_eq!((nl[0].name.as_str(), nl[1].name.as_str()), ("NL", "RU"));
        // 1. Lowest RTT sum: RU (30 + 40) beats NL (80 + 90) and DE (60 + 70).
        let c = [rtt(0, 80, 5), rtt(1, 30, 10), rtt(2, 60, 10)];
        let hh = [rtt(0, 90, 5), rtt(1, 40, 10), rtt(2, 70, 10)];
        let ri = connect_with(&h, (&c, a), (&hh, b), t0);
        assert_eq!((ri.node_id, ri.node_name.as_str()), (1, "RU"));
        assert_eq!(ri.ticket.len(), archdesk_proto::nodes::TICKET_LEN);
        assert!(!ri.wss_path.is_empty(), "TCP fallback through the primary");
        // The ticket opens RU, not DE (foreign node / foreign key).
        let unix = now_unix();
        let ru_keys = vec![(1u8, SECRET_RU.to_vec())];
        let de_keys = vec![(1u8, SECRET_DE.to_vec())];
        let tk = archdesk_proto::nodes::verify_ticket(&ri.ticket, 1, &ru_keys, unix).unwrap();
        assert_eq!((tk.controller, tk.host), (a.get(), b.get()));
        assert!(archdesk_proto::nodes::verify_ticket(&ri.ticket, 2, &de_keys, unix).is_err());
        assert!(
            archdesk_proto::nodes::verify_ticket(&ri.ticket, 1, &ru_keys, unix + 3600).is_err()
        );
        // 2. RU is overloaded (score 92 seen by the host): DE wins despite a higher ping.
        let hh2 = [rtt(0, 90, 5), rtt(1, 40, 92), rtt(2, 70, 10)];
        let ri2 = connect_with(&h, (&c, a), (&hh2, b), t0);
        assert_eq!(ri2.node_id, 2, "busy low-ping node loses");
        // ... and RU full: also DE.
        let mut full = rtt(1, 30, 50);
        full.full = true;
        let ri3 = connect_with(
            &h,
            (&[rtt(0, 80, 5), full, rtt(2, 60, 10)], a),
            (&hh, b),
            t0,
        );
        assert_eq!(ri3.node_id, 2);
        // 3. RU dies mid-session: the controller asks for another node; both
        //    sides receive RelayAllocated on a different, healthy node.
        while rb.try_recv().is_ok() {}
        let token = {
            let r = h.handle(
                a,
                9,
                Body::ConnectRequest(sig::ConnectRequest {
                    target_id: b.get(),
                    node_rtts: c.to_vec(),
                    ..Default::default()
                }),
                t0,
            );
            match body(&r[0]) {
                Body::ConnectAck(k) => {
                    assert_eq!(k.relay.unwrap().node_id, 1);
                    k.session_token
                }
                o => panic!("{o:?}"),
            }
        };
        while rb.try_recv().is_ok() {}
        let out = h.handle(
            a,
            10,
            Body::RelayRealloc(sig::RelayRealloc {
                session_token: token.clone(),
                exclude_node: 1,
            }),
            t0,
        );
        assert!(out.is_empty());
        let moved = |m: Out| match m {
            Out::Msg(m) => match body(&m) {
                Body::RelayAllocated(r) => r,
                o => panic!("{o:?}"),
            },
            o => panic!("{o:?}"),
        };
        let mb = moved(rb.try_recv().unwrap());
        assert_eq!(mb.session_token, token);
        let new = mb.relay.unwrap();
        assert_eq!(new.node_id, 2, "next best after RU");
        // Audit A6: the same session cannot re-allocate again at once, and
        // only its current node (now DE) can be reported.
        let again = |exclude: u32, at: Instant| {
            h.handle(
                a,
                13,
                Body::RelayRealloc(sig::RelayRealloc {
                    session_token: token.clone(),
                    exclude_node: exclude,
                }),
                at,
            )
        };
        assert!(
            matches!(body(&again(2, t0)[0]), Body::Error(ref e) if e.code == Code::RateLimited as i32)
        );
        let t1 = t0 + REALLOC_GAP;
        assert!(
            matches!(body(&again(1, t1)[0]), Body::Error(ref e) if e.code == Code::BadRequest as i32)
        );
        // One device's report moved that session only: RU is still chosen.
        let ru_session = |at: Instant| {
            let r = h.handle(
                a,
                14,
                Body::ConnectRequest(sig::ConnectRequest {
                    target_id: b.get(),
                    node_rtts: c.to_vec(),
                    ..Default::default()
                }),
                at,
            );
            match body(&r[0]) {
                Body::ConnectAck(k) => (k.relay.unwrap().node_id, k.session_token),
                o => panic!("{o:?}"),
            }
        };
        let (n, tok2) = ru_session(t1);
        assert_eq!(n, 1, "a single report does not exclude RU for everybody");
        // A second device (the host) reports RU too: now it is skipped.
        h.handle(
            b,
            15,
            Body::RelayRealloc(sig::RelayRealloc {
                session_token: tok2,
                exclude_node: 1,
            }),
            t1,
        );
        let ri4 = connect_with(&h, (&c, a), (&hh, b), t1 + Duration::from_secs(1));
        assert_ne!(ri4.node_id, 1);
        // A stranger cannot move someone else's session.
        let x = DeviceId::from_payload(5555).unwrap();
        let _rx = online(&h, x, t0);
        let r = h.handle(
            x,
            11,
            Body::RelayRealloc(sig::RelayRealloc {
                session_token: token,
                exclude_node: 2,
            }),
            t0,
        );
        assert!(matches!(body(&r[0]), Body::Error(_)));
        // 4. Old controller (no measurements): the primary's own relay.
        let r = h.handle(
            a,
            12,
            Body::ConnectRequest(sig::ConnectRequest {
                target_id: b.get(),
                ..Default::default()
            }),
            t0,
        );
        match body(&r[0]) {
            Body::ConnectAck(k) => {
                let r = k.relay.unwrap();
                assert!(r.node_id == 0 && r.ticket.is_empty());
            }
            o => panic!("{o:?}"),
        }
    }

    /// L5: presence lookups are rate limited per device (no ID scanning).
    #[test]
    fn presence_lookups_are_rate_limited() {
        let h = hub();
        let t0 = Instant::now();
        let a = DeviceId::from_payload(6666).unwrap();
        let _rx = online(&h, a, t0);
        let q = |n: u32| sig::PresenceQuery {
            ids: (0..n).map(|i| 100_000_000 + i).collect(),
        };
        // Presence is opt-in: an online device that did not choose to be
        // visible is never reported.
        let b = DeviceId::from_payload(7777).unwrap();
        let _rb = online(&h, b, t0);
        let r = h.handle(
            a,
            1,
            Body::PresenceQuery(sig::PresenceQuery { ids: vec![b.get()] }),
            t0,
        );
        assert!(matches!(body(&r[0]), Body::PresenceReply(ref p) if p.online.is_empty()));
        h.set_visible(b, true);
        let r = h.handle(
            a,
            1,
            Body::PresenceQuery(sig::PresenceQuery { ids: vec![b.get()] }),
            t0,
        );
        assert!(matches!(body(&r[0]), Body::PresenceReply(ref p) if p.online == vec![b.get()]));
        let mut ok = 0;
        for _ in 0..10 {
            let r = h.handle(a, 1, Body::PresenceQuery(q(64)), t0);
            if matches!(body(&r[0]), Body::PresenceReply(_)) {
                ok += 1;
            }
        }
        assert_eq!(ok, (PRESENCE_IDS_PER_MIN as usize - 2) / 64, "{ok}");
        // Recovers with time.
        let r = h.handle(
            a,
            1,
            Body::PresenceQuery(q(64)),
            t0 + Duration::from_secs(60),
        );
        assert!(matches!(body(&r[0]), Body::PresenceReply(_)));
    }

    /// Audit A5: strangers' unanswered requests cannot make a device "busy"
    /// for good: they have their own cap, a repeated request replaces the
    /// older one, and answered sessions are counted separately.
    #[test]
    fn pending_requests_cannot_block_a_target() {
        // Generous connect rate limits: only the pending caps are tested.
        let h = three_node_hub();
        let t0 = Instant::now();
        let victim = DeviceId::from_payload(1000).unwrap();
        let mut rv = online(&h, victim, t0);
        let req = |from: DeviceId| {
            let r = h.handle(
                from,
                1,
                Body::ConnectRequest(sig::ConnectRequest {
                    target_id: victim.get(),
                    ..Default::default()
                }),
                t0,
            );
            body(&r[0])
        };
        let cap = h.cfg.limits.pending_per_target;
        let attackers: Vec<DeviceId> = (0..cap as u32 + 1)
            .map(|i| DeviceId::from_payload(2000 + i).unwrap())
            .collect();
        let _rx: Vec<_> = attackers.iter().map(|d| online(&h, *d, t0)).collect();
        // The same controller asking again withdraws its older request.
        assert!(matches!(req(attackers[0]), Body::ConnectAck(_)));
        assert!(matches!(req(attackers[0]), Body::ConnectAck(_)));
        assert_eq!(h.session_count(), 1);
        let got = drain(&mut rv);
        assert!(got.iter().any(|b| matches!(b, Body::ConnectReject(r)
            if r.reason == connect_reject::Reason::Cancelled as i32)));
        for d in &attackers[1..cap] {
            assert!(matches!(req(*d), Body::ConnectAck(_)));
        }
        // Pending cap reached: the next stranger gets "busy".
        assert!(matches!(req(attackers[cap]),
            Body::ConnectReject(r) if r.reason == connect_reject::Reason::Busy as i32));
        // The victim answers one: answered sessions do not use pending slots.
        drain(&mut rv);
        let tok = {
            let st = h.st();
            *st.sessions
                .iter()
                .find(|(_, s)| s.controller == attackers[1].get())
                .unwrap()
                .0
        };
        h.handle(
            victim,
            2,
            Body::ConnectAnswer(sig::ConnectAnswer {
                session_token: tok.to_vec(),
                ..Default::default()
            }),
            t0,
        );
        assert!(matches!(req(attackers[cap]), Body::ConnectAck(_)));
    }

    /// Audit A8: guessing join codes runs into the failed-attempt cooldown.
    #[test]
    fn wrong_join_codes_cool_down() {
        let h = hub();
        let t0 = Instant::now();
        let d = device(&h, 77);
        let _rx = online(&h, d, t0);
        let join = |code: &str, at: Instant| {
            let r = h.handle(
                d,
                1,
                Body::CallJoin(sig::CallJoin {
                    code: code.into(),
                    static_pub: vec![77; 32],
                    eph_pub: vec![1; 32],
                    ..Default::default()
                }),
                at,
            );
            body(&r[0])
        };
        for code in ["111 111", "111 112", "111 113"] {
            assert!(matches!(join(code, t0), Body::CallEnded(ref e) if e.reason == "not found"));
        }
        assert!(matches!(join("111 114", t0),
            Body::Error(ref e) if e.code == Code::RateLimited as i32));
        // After the cooldown the device may try again.
        assert!(matches!(
            join("111 115", t0 + Duration::from_secs(61)),
            Body::CallEnded(_)
        ));
    }
}
