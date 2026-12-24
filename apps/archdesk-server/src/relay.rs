//! Relay (ARCHITECTURE §4.2): UDP rendezvous + relay on 8953 and the
//! WebSocket relay `/relay/<token>` for TCP-only networks. Both sides of a
//! session may use different transports (one UDP, one WS). Payloads are
//! opaque E2E packets; the relay only enforces budgets:
//! global `total_mbps`, per session `session_mbps`, at most `max_sessions`
//! active allocations. Tokens are issued by the signaling hub per connect
//! request and expire after `idle_timeout_secs` without traffic.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use archdesk_proto::relay::{self as wire, BindStatus, FIRST_PEER_TYPE, TOKEN_LEN};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

use crate::config::RelayConfig;
use crate::ratelimit::{Bucket, KeyedLimiter, Rate};

pub type Token = [u8; TOKEN_LEN];
/// A packet queued for a WebSocket side, with its enqueue time (queue-wait metric).
pub type WsItem = (Instant, Vec<u8>);

/// Hard bound on outstanding allocations (memory cap; each is ~200 bytes).
const MAX_ALLOCS: usize = 10_000;
/// Source IPs tracked by the binding-request limiter (~60 bytes each). Audit
/// A12: large enough that a spoofed-source flood cannot fill it cheaply (the
/// limiter fails closed when full).
const MAX_PROBE_KEYS: usize = 65_536;

/// Which server socket a datagram arrived on / leaves from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// The relay port (`udp_listen`, 8953).
    Main,
    /// The binding-only port (`probe_listen`, 8954).
    Alt,
}

/// Rate-limit key: the IP, IPv6 reduced to its /64.
fn probe_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(a) if a.to_ipv4_mapped().is_none() => {
            let s = a.segments();
            IpAddr::V6(Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
        }
        IpAddr::V6(a) => IpAddr::V4(
            a.to_ipv4_mapped()
                .unwrap_or(std::net::Ipv4Addr::UNSPECIFIED),
        ),
        v4 => v4,
    }
}

/// Anti-abuse quota of one allocation's owner (the controller's owner
/// cluster, `abuse::Owner`); own relay only (relay-only nodes see device IDs
/// in tickets, not owners).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quota {
    pub owner: u64,
    pub net: u64,
    /// Controller device (scored for long sessions without input).
    pub device: u32,
    /// Active allocations per owner / per subnet; 0 = no cap.
    pub max_owner: u32,
    pub max_net: u32,
    /// The owner's share of the relay (all its allocations), kbit/s.
    pub kbps: u32,
    /// Hard lifetime of the allocation; 0 = none.
    pub max_secs: u64,
}

/// Controller bytes below this over [`INPUT_WINDOW`] = "no input".
const IDLE_INPUT_BYTES: u64 = 4096;
const INPUT_WINDOW: Duration = Duration::from_secs(600);
/// Owner buckets kept (one per owner with an allocation).
const MAX_OWNER_BUCKETS: usize = 10_000;

/// Where a relayed packet goes.
pub enum Dest {
    Udp(SocketAddr),
    Ws(mpsc::Sender<WsItem>),
}

struct Alloc {
    udp: [Option<SocketAddr>; 2],
    ws: [Option<mpsc::Sender<WsItem>>; 2],
    bucket: Bucket,
    last: Instant,
    /// L4: a side used BIND_AUTH: from then on only BIND_AUTH (with a
    /// growing counter) may move it to another address.
    authed: [bool; 2],
    ctr: [u64; 2],
    /// Ticket key id (relay-only node; bind keys derive from that key).
    kid: Option<u8>,
    /// (controller, host) device IDs; 0 = unknown (no per-device accounting).
    owners: [u32; 2],
    created: Instant,
    quota: Option<Quota>,
    /// Bytes sent by the controller side, and its value at the last input mark.
    ctrl_bytes: u64,
    input_mark: (Instant, u64),
    /// Already reported as "long, no input".
    flagged: bool,
}

impl Alloc {
    fn active(&self) -> bool {
        self.udp.iter().any(Option::is_some) || self.ws.iter().any(Option::is_some)
    }

    /// Heard from within [`LIVE_SECS`]. A session that ended keeps its binds
    /// until the idle sweep (minutes); it must not count against the
    /// per-device and per-owner caps meanwhile, or a few quick reconnects lock
    /// a device out of the relay.
    fn live(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last).as_secs() < LIVE_SECS
    }

    /// Both sides are bound: a session that can carry traffic.
    fn paired(&self) -> bool {
        (0..2).all(|i| self.udp[i].is_some() || self.ws[i].is_some())
    }
}

/// A side that is bound while the other one never comes (a failed or aborted
/// attempt) is let go after this long. Such leftovers carry nothing but count
/// against the per-device and per-owner caps, and quick retries would lock the
/// controller out of the relay.
const HALF_BOUND_SECS: u64 = 15;

/// An allocation counts against the per-device and per-owner caps while it was
/// heard from this recently (a live session sends something every few seconds).
const LIVE_SECS: u64 = 20;

struct State {
    allocs: HashMap<Token, Alloc>,
    /// Tokens of the allocations with a bound side ([`Alloc::active`]), kept
    /// up to date so a bind never walks all allocations to count them.
    active: HashSet<Token>,
    by_addr: HashMap<SocketAddr, (Token, u8)>,
    global: Bucket,
    /// Per-owner share buckets (owner id -> (bucket, kbit/s)).
    owner_buckets: HashMap<u64, (Bucket, u32)>,
}

impl State {
    fn active_allocs(&self) -> impl Iterator<Item = &Alloc> {
        self.active.iter().filter_map(|t| self.allocs.get(t))
    }
}

pub struct Relay {
    cfg: RelayConfig,
    st: Mutex<State>,
    pub bytes: AtomicU64,
    pub dropped: AtomicU64,
    pub refused_full: AtomicU64,
    /// Time from receiving a UDP datagram to handing it to the OS (µs): sum, count, max.
    pub fwd_us_sum: AtomicU64,
    pub fwd_count: AtomicU64,
    pub fwd_us_max: AtomicU64,
    /// Worst time a packet waited in a WebSocket side's queue (µs, reset on scrape).
    pub ws_wait_us_max: AtomicU64,
    /// Binding requests answered / refused by the per-IP limiter.
    pub probes: AtomicU64,
    pub probes_limited: AtomicU64,
    probe_lim: KeyedLimiter<IpAddr>,
    /// Local ports of the two sockets (0 = not running), reported in probe replies.
    pub main_port: AtomicU16,
    pub alt_port: AtomicU16,
    /// This node's id and accepted ticket keys (relay-only nodes; the
    /// primary's own relay uses tokens registered by its hub).
    node_id: u16,
    keys: Vec<(u8, Vec<u8>)>,
    pub tickets_ok: AtomicU64,
    pub tickets_rejected: AtomicU64,
    /// Forwarded rate over the last sweep interval (Mbit/s, f64 bits).
    rate_mbps: AtomicU64,
    rate_mark: Mutex<(Instant, u64)>,
    /// Secret of this process's bind keys (own relay; nodes use ticket keys).
    bind_secret: [u8; 32],
    pub binds_refused: AtomicU64,
    /// Binds refused because a device already holds `max_sessions_per_device`.
    pub refused_device: AtomicU64,
    /// Binds refused by an owner / subnet quota (anti-abuse tiers).
    pub refused_owner: AtomicU64,
    /// Packets dropped by an owner's bandwidth share.
    pub dropped_owner: AtomicU64,
    /// Idle-input threshold (`abuse.idle_relay_secs`; 0 = off).
    idle_input_secs: AtomicU64,
    /// 1.11 call forwarding on the same socket.
    pub sfu: crate::sfu::Sfu,
}

fn kbps_rate(k: u32) -> Rate {
    let bps = f64::from(k) * 125.0;
    Rate {
        per_sec: bps,
        burst: bps,
    }
}

fn mbps(m: u32) -> Rate {
    // bytes per second; burst = 1 s worth (a keyframe must fit).
    let bps = f64::from(m) * 125_000.0;
    Rate {
        per_sec: bps,
        burst: bps,
    }
}

impl Relay {
    pub fn new(cfg: RelayConfig) -> Relay {
        let now = Instant::now();
        Relay {
            st: Mutex::new(State {
                allocs: HashMap::new(),
                active: HashSet::new(),
                by_addr: HashMap::new(),
                global: Bucket::new(mbps(cfg.total_mbps), now),
                owner_buckets: HashMap::new(),
            }),
            bytes: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            refused_full: AtomicU64::new(0),
            fwd_us_sum: AtomicU64::new(0),
            fwd_count: AtomicU64::new(0),
            fwd_us_max: AtomicU64::new(0),
            ws_wait_us_max: AtomicU64::new(0),
            probes: AtomicU64::new(0),
            probes_limited: AtomicU64::new(0),
            probe_lim: KeyedLimiter::new(
                Rate::per_sec(cfg.probe_per_ip_per_sec, cfg.probe_burst),
                MAX_PROBE_KEYS,
            ),
            main_port: AtomicU16::new(0),
            alt_port: AtomicU16::new(0),
            node_id: 0,
            keys: Vec::new(),
            tickets_ok: AtomicU64::new(0),
            tickets_rejected: AtomicU64::new(0),
            rate_mbps: AtomicU64::new(0),
            rate_mark: Mutex::new((now, 0)),
            bind_secret: {
                let mut b = [0u8; 32];
                getrandom::fill(&mut b).expect("OS RNG unavailable");
                b
            },
            binds_refused: AtomicU64::new(0),
            refused_device: AtomicU64::new(0),
            refused_owner: AtomicU64::new(0),
            dropped_owner: AtomicU64::new(0),
            idle_input_secs: AtomicU64::new(0),
            sfu: crate::sfu::Sfu::new(cfg.max_calls),
            cfg,
        }
    }

    /// The bind key of `side` for an allocation of the own relay (the hub
    /// hands it to that side in RelayInfo.bind_key).
    pub fn own_bind_key(&self, token: &Token, side: u8) -> [u8; 16] {
        archdesk_proto::nodes::bind_key(&self.bind_secret, token, side)
    }

    fn bind_key_of(&self, token: &Token, side: u8) -> Option<[u8; 16]> {
        let st = self.st();
        let a = st.allocs.get(token)?;
        match a.kid {
            Some(k) => {
                let s = self.keys.iter().find(|x| x.0 == k)?;
                Some(archdesk_proto::nodes::bind_key(&s.1, token, side))
            }
            None => Some(self.own_bind_key(token, side)),
        }
    }

    /// A relay node that accepts tickets for `node_id` signed with `keys`.
    pub fn with_node(cfg: RelayConfig, node_id: u16, keys: Vec<(u8, Vec<u8>)>) -> Relay {
        Relay {
            node_id,
            keys,
            ..Relay::new(cfg)
        }
    }

    /// Node id in this relay's call tickets (0 = the primary's own relay).
    pub fn node_id(&self) -> u16 {
        self.node_id
    }

    /// The load report of probe answers and `/metrics`.
    pub fn load(&self) -> archdesk_proto::nodes::Load {
        // A call participant counts like a session (one stream up, fan-out down).
        let (members, _) = self.sfu.counts();
        archdesk_proto::nodes::Load::compute(
            self.active() + members,
            self.cfg.max_sessions + self.cfg.max_calls * archdesk_proto::calls::MAX_MEMBERS,
            f64::from_bits(self.rate_mbps.load(Ordering::Relaxed)),
            self.cfg.total_mbps,
        )
    }

    /// BIND_TICKET: a valid ticket for this node creates the allocation on
    /// the first bind (within its expiry); an allocation that exists may be
    /// re-bound with the same ticket later (keepalive, NAT rebinding).
    pub fn bind_ticket(
        &self,
        ticket: &[u8],
        side: u8,
        from: SocketAddr,
        now: Instant,
    ) -> Option<BindStatus> {
        use archdesk_proto::nodes::{TicketError, verify_ticket};
        let unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let t = match verify_ticket(ticket, self.node_id, &self.keys, unix) {
            Ok(t) => t,
            Err(TicketError::Expired) => {
                // Authentic but old: only for an allocation that already exists.
                let t = archdesk_proto::nodes::Ticket::parse(ticket)?;
                if !self.exists(&t.token) {
                    self.tickets_rejected.fetch_add(1, Ordering::Relaxed);
                    return None;
                }
                t
            }
            Err(e) => {
                tracing::debug!(error = ?e, %from, "relay ticket rejected");
                self.tickets_rejected.fetch_add(1, Ordering::Relaxed);
                return None;
            }
        };
        self.tickets_ok.fetch_add(1, Ordering::Relaxed);
        if !self.exists(&t.token) && !self.allocate_for(t.token, [t.controller, t.host], now) {
            return Some(BindStatus::Full);
        }
        if let Some(a) = self.st().allocs.get_mut(&t.token) {
            a.kid = Some(t.key_id);
        }
        Some(self.bind_udp(t.token, side, from, now))
    }

    /// BIND_AUTH: the side proves its bind key; the counter must grow.
    pub fn bind_auth(
        &self,
        p: &[u8],
        from: SocketAddr,
        now: Instant,
    ) -> Option<(Token, BindStatus)> {
        let Some((token, side, ctr)) =
            archdesk_proto::nodes::verify_bind_auth(p, |t, s| self.bind_key_of(t, s))
        else {
            self.binds_refused.fetch_add(1, Ordering::Relaxed);
            return None;
        };
        {
            let mut st = self.st();
            let a = st.allocs.get_mut(&token)?;
            let k = usize::from(side.min(1));
            if ctr <= a.ctr[k] {
                // Replayed / old packet (possibly from a spoofed address).
                self.binds_refused.fetch_add(1, Ordering::Relaxed);
                return None;
            }
            a.ctr[k] = ctr;
            a.authed[k] = true;
        }
        Some((token, self.bind_udp_as(token, side, from, now, true)))
    }

    fn st(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn session_kbps(&self) -> u32 {
        self.cfg.session_mbps * 1000
    }

    /// Registers a token issued by the signaling hub (owners unknown).
    pub fn allocate(&self, token: Token, now: Instant) -> bool {
        self.allocate_for(token, [0, 0], now)
    }

    /// Registers a token for the session of `owners` = (controller, host)
    /// device IDs (audit A1: per-device cap of active allocations).
    pub fn allocate_for(&self, token: Token, owners: [u32; 2], now: Instant) -> bool {
        self.allocate_with(token, owners, None, now)
    }

    /// `abuse.idle_relay_secs`: report allocations this old whose controller
    /// sends (almost) nothing ([`Relay::sweep`] returns their devices).
    pub fn set_idle_input_secs(&self, s: u64) {
        self.idle_input_secs.store(s, Ordering::Relaxed);
    }

    /// Like [`Relay::allocate_for`], with the controller owner's quota.
    pub fn allocate_with(
        &self,
        token: Token,
        owners: [u32; 2],
        quota: Option<Quota>,
        now: Instant,
    ) -> bool {
        let mut st = self.st();
        if st.allocs.len() >= MAX_ALLOCS {
            return false;
        }
        if let Some(q) = quota
            && !st.owner_buckets.contains_key(&q.owner)
            && st.owner_buckets.len() >= MAX_OWNER_BUCKETS
        {
            return false;
        }
        st.allocs.insert(
            token,
            Alloc {
                udp: [None, None],
                ws: [None, None],
                bucket: Bucket::new(mbps(self.cfg.session_mbps), now),
                last: now,
                authed: [false; 2],
                ctr: [0; 2],
                kid: None,
                owners,
                created: now,
                quota,
                ctrl_bytes: 0,
                input_mark: (now, 0),
                flagged: false,
            },
        );
        if let Some(q) = quota {
            let rate = kbps_rate(q.kbps);
            let e = st
                .owner_buckets
                .entry(q.owner)
                .or_insert_with(|| (Bucket::new(rate, now), q.kbps));
            e.1 = q.kbps;
        }
        true
    }

    /// Audit A7: bytes the node sends on behalf of the SFU fan-out come out of
    /// the same global budget as relayed sessions.
    pub fn take_global(&self, bytes: usize, now: Instant) -> bool {
        let total = mbps(self.cfg.total_mbps);
        let ok = self.st().global.take_n(total, now, bytes as f64);
        if !ok {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        ok
    }

    pub fn exists(&self, token: &Token) -> bool {
        self.st().allocs.contains_key(token)
    }

    pub fn active(&self) -> usize {
        self.st().active.len()
    }

    fn admit(&self, st: &State, token: &Token, now: Instant) -> BindStatus {
        let Some(a) = st.allocs.get(token) else {
            return BindStatus::UnknownToken;
        };
        if a.active() {
            return BindStatus::Ok;
        }
        if st.active_allocs().filter(|x| x.live(now)).count() >= self.cfg.max_sessions {
            self.refused_full.fetch_add(1, Ordering::Relaxed);
            return BindStatus::Full;
        }
        // Audit A1: one device cannot occupy the whole relay.
        let cap = self.cfg.max_sessions_per_device as usize;
        if cap > 0 {
            for dev in a.owners.into_iter().filter(|d| *d != 0) {
                let held = st
                    .active_allocs()
                    .filter(|x| x.live(now) && x.owners.contains(&dev))
                    .count();
                if held >= cap {
                    self.refused_device.fetch_add(1, Ordering::Relaxed);
                    return BindStatus::Full;
                }
            }
        }
        // Anti-abuse: the controller's owner cluster and its subnet.
        if let Some(q) = a.quota {
            let (mut owner, mut net) = (0u32, 0u32);
            for x in st.active_allocs().filter(|x| x.live(now)) {
                if let Some(o) = x.quota {
                    owner += u32::from(o.owner == q.owner);
                    net += u32::from(o.net == q.net);
                }
            }
            if (q.max_owner > 0 && owner >= q.max_owner) || (q.max_net > 0 && net >= q.max_net) {
                self.refused_owner.fetch_add(1, Ordering::Relaxed);
                return BindStatus::Full;
            }
        }
        BindStatus::Ok
    }

    pub fn bind_udp(&self, token: Token, side: u8, addr: SocketAddr, now: Instant) -> BindStatus {
        self.bind_udp_as(token, side, addr, now, false)
    }

    /// `auth`: the bind proved the side's key (BIND_AUTH). An authenticated
    /// side cannot be moved by an unauthenticated bind (L4: the token is
    /// visible in clear in every BIND).
    fn bind_udp_as(
        &self,
        token: Token,
        side: u8,
        addr: SocketAddr,
        now: Instant,
        auth: bool,
    ) -> BindStatus {
        let mut st = self.st();
        let s = self.admit(&st, &token, now);
        if s != BindStatus::Ok {
            return s;
        }
        let side = usize::from(side.min(1));
        if !auth
            && let Some(a) = st.allocs.get(&token)
            && a.authed[side]
            && a.udp[side].is_some_and(|old| old != addr)
        {
            self.binds_refused.fetch_add(1, Ordering::Relaxed);
            return BindStatus::UnknownToken;
        }
        let old = st.allocs.get(&token).and_then(|a| a.udp[side]);
        if let Some(old) = old
            && old != addr
        {
            st.by_addr.remove(&old); // NAT rebinding: the side moved to a new address
        }
        if let Some(prev) = st.by_addr.insert(addr, (token, side as u8))
            && prev.0 != token
            && let Some(a) = st.allocs.get_mut(&prev.0)
        {
            a.udp[usize::from(prev.1)] = None;
            if !a.active() {
                st.active.remove(&prev.0);
            }
        }
        if let Some(a) = st.allocs.get_mut(&token) {
            a.udp[side] = Some(addr);
            a.last = now;
            st.active.insert(token);
        }
        BindStatus::Ok
    }

    pub fn bind_ws(
        &self,
        token: Token,
        side: u8,
        tx: mpsc::Sender<WsItem>,
        now: Instant,
    ) -> BindStatus {
        let mut st = self.st();
        let s = self.admit(&st, &token, now);
        if s == BindStatus::Ok
            && let Some(a) = st.allocs.get_mut(&token)
        {
            a.ws[usize::from(side.min(1))] = Some(tx);
            a.last = now;
            st.active.insert(token);
        }
        s
    }

    pub fn unbind_ws(&self, token: &Token, side: u8, tx: &mpsc::Sender<WsItem>) {
        let mut st = self.st();
        if let Some(a) = st.allocs.get_mut(token) {
            let slot = &mut a.ws[usize::from(side.min(1))];
            if slot.as_ref().is_some_and(|s| s.same_channel(tx)) {
                *slot = None;
            }
            if !a.active() {
                st.active.remove(token);
            }
        }
    }

    fn route_locked(
        &self,
        st: &mut State,
        token: &Token,
        side: u8,
        len: usize,
        now: Instant,
    ) -> Option<Dest> {
        let total = mbps(self.cfg.total_mbps);
        let per = mbps(self.cfg.session_mbps);
        let State {
            allocs,
            global,
            owner_buckets,
            ..
        } = st;
        let a = allocs.get_mut(token)?;
        a.last = now;
        if side.min(1) == wire::SIDE_CONTROLLER {
            a.ctrl_bytes += len as u64;
        }
        let other = usize::from(1 - side.min(1));
        let dest = match (&a.ws[other], a.udp[other]) {
            (Some(tx), _) => Dest::Ws(tx.clone()),
            (None, Some(addr)) => Dest::Udp(addr),
            (None, None) => return None,
        };
        let n = len as f64;
        if let Some(q) = a.quota
            && let Some((b, kbps)) = owner_buckets.get_mut(&q.owner)
            && !b.take_n(kbps_rate(*kbps), now, n)
        {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            self.dropped_owner.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        if !a.bucket.take_n(per, now, n) || !global.take_n(total, now, n) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        self.bytes.fetch_add(len as u64, Ordering::Relaxed);
        Some(dest)
    }

    pub fn route_udp(&self, from: SocketAddr, len: usize, now: Instant) -> Option<Dest> {
        let mut st = self.st();
        let (token, side) = *st.by_addr.get(&from)?;
        self.route_locked(&mut st, &token, side, len, now)
    }

    pub fn route_ws(&self, token: &Token, side: u8, len: usize, now: Instant) -> Option<Dest> {
        let mut st = self.st();
        self.route_locked(&mut st, token, side, len, now)
    }

    /// Releases allocations idle for longer than `idle_timeout_secs` (and
    /// past their lifetime). Returns the controller devices of allocations
    /// that just became "long, no input" (anti-abuse scoring).
    pub fn sweep(&self, now: Instant) -> Vec<u32> {
        let idle = Duration::from_secs(self.cfg.idle_timeout_secs);
        let max_age = match self.cfg.max_session_secs {
            0 => Duration::MAX,
            s => Duration::from_secs(s),
        };
        let idle_input = match self.idle_input_secs.load(Ordering::Relaxed) {
            0 => None,
            s => Some(Duration::from_secs(s)),
        };
        let mut flagged = Vec::new();
        let mut st = self.st();
        // Idle allocations go; so do busy ones past the hard lifetime (audit A1)
        // or past their owner tier's lifetime.
        st.allocs.retain(|_, a| {
            let age = now.saturating_duration_since(a.created);
            let tier_age = a
                .quota
                .and_then(|q| (q.max_secs > 0).then(|| Duration::from_secs(q.max_secs)))
                .unwrap_or(Duration::MAX);
            if let (Some(limit), Some(q)) = (idle_input, a.quota)
                && !a.flagged
                && a.active()
                && now.saturating_duration_since(a.input_mark.0) >= INPUT_WINDOW
            {
                let sent = a.ctrl_bytes.saturating_sub(a.input_mark.1);
                if age >= limit && sent < IDLE_INPUT_BYTES {
                    a.flagged = true;
                    flagged.push(q.device);
                }
                a.input_mark = (now, a.ctrl_bytes);
            }
            let waited = now.saturating_duration_since(a.last);
            let abandoned = a.active() && !a.paired() && waited.as_secs() >= HALF_BOUND_SECS;
            waited < idle && !abandoned && age < max_age && age < tier_age
        });
        let State {
            allocs,
            active,
            by_addr,
            owner_buckets,
            ..
        } = &mut *st;
        active.retain(|t| allocs.contains_key(t));
        by_addr.retain(|_, (t, _)| allocs.contains_key(t));
        let live: std::collections::HashSet<u64> = allocs
            .values()
            .filter_map(|a| a.quota.map(|q| q.owner))
            .collect();
        owner_buckets.retain(|o, _| live.contains(o));
        drop(st);
        self.sfu.sweep(now);
        self.probe_lim.prune(now);
        let total = self.bytes.load(Ordering::Relaxed) + self.sfu.bytes.load(Ordering::Relaxed);
        if let Ok(mut m) = self.rate_mark.lock() {
            let secs = now.saturating_duration_since(m.0).as_secs_f64();
            if secs >= 1.0 {
                let mbps = (total.saturating_sub(m.1)) as f64 * 8.0 / secs / 1e6;
                self.rate_mbps.store(mbps.to_bits(), Ordering::Relaxed);
                *m = (now, total);
            }
        }
        flagged
    }

    /// Relay load over 80% of sessions or bandwidth (saturation alert):
    /// (active sessions, max sessions, Mbit/s now, total Mbit/s).
    pub fn saturation(&self) -> Option<(usize, usize, u32, u32)> {
        let active = self.active();
        let max = self.cfg.max_sessions;
        let used = f64::from_bits(self.rate_mbps.load(Ordering::Relaxed));
        let total = self.cfg.total_mbps;
        let hot = (max > 0 && active * 5 >= max * 4) || used * 5.0 >= f64::from(total) * 4.0;
        hot.then_some((active, max, used.round() as u32, total))
    }

    /// Current forwarded rate (Mbit/s, rounded).
    pub fn mbps_now(&self) -> u32 {
        f64::from_bits(self.rate_mbps.load(Ordering::Relaxed)).round() as u32
    }

    /// Handles one UDP datagram received on `on`; returns the reply/forward
    /// to send and the socket to send it from.
    pub fn on_udp(
        &self,
        from: SocketAddr,
        p: &[u8],
        now: Instant,
        on: Via,
    ) -> Option<(Vec<u8>, Dest, Via)> {
        match p.first().copied() {
            Some(wire::PROBE) => {
                let (n, flags) = wire::parse_probe(p)?;
                if self.probe_lim.check(&probe_key(from.ip()), now).is_err() {
                    self.probes_limited.fetch_add(1, Ordering::Relaxed);
                    return None;
                }
                self.probes.fetch_add(1, Ordering::Relaxed);
                let alt_up = self.alt_port.load(Ordering::Relaxed) != 0;
                let via = match (flags & wire::PROBE_CHANGE_PORT != 0 && alt_up, on) {
                    (true, Via::Main) => Via::Alt,
                    (true, Via::Alt) => Via::Main,
                    (false, v) => v,
                };
                let port = match via {
                    Via::Main => self.main_port.load(Ordering::Relaxed),
                    Via::Alt => self.alt_port.load(Ordering::Relaxed),
                };
                // Never larger than the request: no amplification.
                let mut out = wire::probe_reply(n, from, port);
                if flags & archdesk_proto::nodes::PROBE_LOAD != 0 {
                    out.extend_from_slice(&self.load().encode());
                }
                (out.len() <= p.len()).then_some((out, Dest::Udp(from), via))
            }
            // The binding port answers nothing else.
            _ if on == Via::Alt => None,
            Some(archdesk_proto::nodes::BIND_AUTH) => {
                let (token, st) = self.bind_auth(p, from, now)?;
                // 18-byte reply to a 42-byte request.
                Some((wire::bind_reply(&token, st), Dest::Udp(from), Via::Main))
            }
            Some(archdesk_proto::nodes::BIND_TICKET) => {
                let (ticket, side) = archdesk_proto::nodes::parse_bind_ticket(p)?;
                let st = self.bind_ticket(ticket, side, from, now)?;
                let t = archdesk_proto::nodes::Ticket::parse(ticket)?;
                // 18-byte reply to a 50-byte request.
                Some((wire::bind_reply(&t.token, st), Dest::Udp(from), Via::Main))
            }
            // A relay-only node binds by ticket only (no open relay); a primary
            // with `require_bind_auth` (audit A14) accepts BIND_AUTH only.
            Some(wire::BIND) if !self.keys.is_empty() || self.cfg.require_bind_auth => {
                if self.cfg.require_bind_auth {
                    self.binds_refused.fetch_add(1, Ordering::Relaxed);
                }
                None
            }
            Some(wire::BIND) => {
                let (token, side) = wire::parse_bind(p)?;
                let st = self.bind_udp(token, side, from, now);
                // Audit A11: answers for unknown tokens (anyone can send them,
                // from any spoofed source) are rate-limited like probes.
                if st == BindStatus::UnknownToken
                    && self.probe_lim.check(&probe_key(from.ip()), now).is_err()
                {
                    self.probes_limited.fetch_add(1, Ordering::Relaxed);
                    return None;
                }
                Some((wire::bind_reply(&token, st), Dest::Udp(from), Via::Main))
            }
            Some(t) if t >= FIRST_PEER_TYPE => {
                let d = self.route_udp(from, p.len(), now)?;
                Some((p.to_vec(), d, Via::Main))
            }
            _ => None,
        }
    }
    pub fn note_forward(&self, us: u64) {
        self.fwd_us_sum.fetch_add(us, Ordering::Relaxed);
        self.fwd_count.fetch_add(1, Ordering::Relaxed);
        self.fwd_us_max.fetch_max(us, Ordering::Relaxed);
    }

    pub fn note_ws_wait(&self, us: u64) {
        self.ws_wait_us_max.fetch_max(us, Ordering::Relaxed);
    }

    /// Forwards immediately: no batching, one datagram in, one out. `alt` is
    /// the binding-only socket (change-port replies leave through it).
    pub async fn run_udp(self: Arc<Self>, sock: Arc<UdpSocket>, alt: Option<Arc<UdpSocket>>) {
        if let Ok(a) = sock.local_addr() {
            self.main_port.store(a.port(), Ordering::Relaxed);
        }
        if let Some(a) = alt.as_ref().and_then(|s| s.local_addr().ok()) {
            self.alt_port.store(a.port(), Ordering::Relaxed);
            let me = Arc::clone(&self);
            let (s, m) = (Arc::clone(alt.as_ref().unwrap_or(&sock)), Arc::clone(&sock));
            tokio::spawn(async move { me.serve(s, Some(m), Via::Alt).await });
        }
        self.serve(sock, alt, Via::Main).await;
    }

    async fn serve(self: Arc<Self>, sock: Arc<UdpSocket>, other: Option<Arc<UdpSocket>>, on: Via) {
        let mut buf = vec![0u8; 2048];
        loop {
            let (n, from) = match sock.recv_from(&mut buf).await {
                Ok(x) => x,
                Err(e) => {
                    // ICMP port unreachable surfaces here on some platforms: keep going.
                    tracing::debug!(error = %e, "relay recv");
                    continue;
                }
            };
            let t0 = Instant::now();
            // 1.11 calls: bind / media fan-out (main port only).
            if on == Via::Main
                && matches!(
                    buf[0],
                    archdesk_proto::calls::CALL_BIND_TICKET
                        | archdesk_proto::calls::CALL_BIND_AUTH
                        | archdesk_proto::calls::CALL_MEDIA
                )
            {
                match self
                    .sfu
                    .on_udp(&buf[..n], from, t0, self.node_id, &self.keys)
                {
                    crate::sfu::Out::Reply(r) => {
                        let _ = sock.send_to(&r, from).await;
                    }
                    crate::sfu::Out::Fanout(dests) => {
                        if !self.take_global(n * dests.len(), t0) {
                            continue;
                        }
                        for d in dests {
                            let _ = sock.send_to(&buf[..n], d).await;
                        }
                        self.note_forward(t0.elapsed().as_micros() as u64);
                    }
                    crate::sfu::Out::Drop => {}
                }
                continue;
            }
            if let Some((out, dest, via)) = self.on_udp(from, &buf[..n], t0, on) {
                let peer_pkt = buf[0] >= FIRST_PEER_TYPE;
                let tx = if via == on {
                    &sock
                } else {
                    other.as_ref().unwrap_or(&sock)
                };
                match dest {
                    Dest::Udp(a) => {
                        let _ = tx.send_to(&out, a).await;
                    }
                    Dest::Ws(tx) => {
                        let _ = tx.try_send((t0, out));
                    }
                }
                if peer_pkt {
                    self.note_forward(t0.elapsed().as_micros() as u64);
                }
            }
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> RelayConfig {
        RelayConfig {
            session_mbps: 1,
            total_mbps: 2,
            max_sessions: 2,
            ..RelayConfig::default()
        }
    }

    #[test]
    fn caps_sessions_and_bandwidth() {
        let r = Relay::new(cfg());
        let t0 = Instant::now();
        let a: SocketAddr = "1.1.1.1:1".parse().unwrap();
        let b: SocketAddr = "2.2.2.2:2".parse().unwrap();
        for t in 0..3u8 {
            assert!(r.allocate([t; 16], t0));
        }
        assert_eq!(r.bind_udp([0; 16], 0, a, t0), BindStatus::Ok);
        assert_eq!(r.bind_udp([0; 16], 1, b, t0), BindStatus::Ok);
        assert_eq!(
            r.bind_udp([1; 16], 0, "3.3.3.3:3".parse().unwrap(), t0),
            BindStatus::Ok
        );
        // Third active session refused; an already active one may rebind.
        assert_eq!(
            r.bind_udp([2; 16], 0, "4.4.4.4:4".parse().unwrap(), t0),
            BindStatus::Full
        );
        assert_eq!(
            r.bind_udp([9; 16], 0, "4.4.4.4:4".parse().unwrap(), t0),
            BindStatus::UnknownToken
        );
        // Forwarding a->b, until the 1 Mbit/s (125 kB burst) session budget is used up.
        let mut sent = 0usize;
        while let Some(Dest::Udp(to)) = r.route_udp(a, 1200, t0) {
            assert_eq!(to, b);
            sent += 1200;
        }
        assert!((120_000..=125_000).contains(&sent), "{sent}");
        assert!(r.dropped.load(Ordering::Relaxed) >= 1);
        // Refills with time.
        assert!(
            r.route_udp(a, 1200, t0 + Duration::from_millis(100))
                .is_some()
        );
        // NAT rebinding moves side 0 to a new address.
        let a2: SocketAddr = "1.1.1.1:999".parse().unwrap();
        r.bind_udp([0; 16], 0, a2, t0);
        assert!(r.route_udp(a, 10, t0 + Duration::from_secs(1)).is_none());
        assert!(r.route_udp(a2, 10, t0 + Duration::from_secs(1)).is_some());
        // Idle allocations expire.
        r.sweep(t0 + Duration::from_secs(120));
        assert!(!r.exists(&[0; 16]));
        assert_eq!(r.active(), 0);
    }

    /// Audit A1/A11/A7: one device cannot hold more than
    /// `max_sessions_per_device` active allocations (as controller or host);
    /// allocations die after `max_session_secs` even with traffic; unknown-token
    /// BIND answers are rate-limited; the SFU budget is the global one.
    #[test]
    fn relay_caps_per_device_lifetime_and_reflection() {
        let r = Relay::new(RelayConfig {
            max_sessions: 10,
            max_sessions_per_device: 2,
            max_session_secs: 100,
            total_mbps: 2,
            session_mbps: 1,
            ..RelayConfig::default()
        });
        let t0 = Instant::now();
        let addr = |n: u8| SocketAddr::from(([198, 51, 100, n], 1000));
        // Device 7 controls two sessions and hosts a third: the third is refused.
        assert!(r.allocate_for([1; 16], [7, 8], t0));
        assert!(r.allocate_for([2; 16], [7, 9], t0));
        assert!(r.allocate_for([3; 16], [5, 7], t0));
        assert!(r.allocate_for([4; 16], [5, 6], t0));
        assert_eq!(r.bind_udp([1; 16], 0, addr(1), t0), BindStatus::Ok);
        assert_eq!(r.bind_udp([2; 16], 0, addr(2), t0), BindStatus::Ok);
        assert_eq!(r.bind_udp([3; 16], 1, addr(3), t0), BindStatus::Full);
        assert_eq!(r.refused_device.load(Ordering::Relaxed), 1);
        // Other devices are unaffected; an active one may rebind.
        assert_eq!(r.bind_udp([4; 16], 0, addr(4), t0), BindStatus::Ok);
        assert_eq!(r.bind_udp([1; 16], 0, addr(11), t0), BindStatus::Ok);
        // Hard lifetime: traffic keeps it idle-free, the age still ends it.
        let late = t0 + Duration::from_secs(99);
        let _ = r.route_udp(addr(11), 10, late);
        r.sweep(late);
        assert!(r.exists(&[1; 16]));
        let later = t0 + Duration::from_secs(101);
        let _ = r.route_udp(addr(11), 10, later);
        r.sweep(later);
        assert!(!r.exists(&[1; 16]), "max_session_secs");
        // Unknown tokens: answered within the probe budget only.
        let spoofed: SocketAddr = "203.0.113.200:53".parse().unwrap();
        let answered = (0..200)
            .filter(|_| {
                r.on_udp(spoofed, &wire::bind(&[0xee; 16], 0), t0, Via::Main)
                    .is_some()
            })
            .count();
        assert_eq!(answered, RelayConfig::default().probe_burst as usize);
        // SFU fan-out: the global 2 Mbit/s (250 kB burst) bucket is shared.
        let r2 = Relay::new(cfg());
        assert!(r2.take_global(200_000, t0));
        assert!(!r2.take_global(100_000, t0));
    }

    /// Anti-abuse owner quotas on the own relay: active allocations per owner
    /// and per subnet, the owner's bandwidth share across its allocations,
    /// the tier lifetime and the "long, no input" report.
    #[test]
    fn owner_quotas_share_lifetime_and_idle_input() {
        let r = Relay::new(RelayConfig {
            max_sessions: 20,
            max_sessions_per_device: 0,
            total_mbps: 100,
            session_mbps: 50,
            ..RelayConfig::default()
        });
        r.set_idle_input_secs(1200);
        let t0 = Instant::now();
        let q = |owner: u64, net: u64| Quota {
            owner,
            net,
            device: 77,
            max_owner: 2,
            max_net: 3,
            kbps: 1000,
            max_secs: 3600,
        };
        let addr = |n: u8| SocketAddr::from(([198, 51, 100, n], 2000));
        for t in 1..=5u8 {
            let quota = match t {
                1..=3 => q(1, 9),
                4 => q(2, 9),
                _ => q(3, 8),
            };
            assert!(r.allocate_with([t; 16], [u32::from(t), 100], Some(quota), t0));
        }
        assert_eq!(r.bind_udp([1; 16], 0, addr(1), t0), BindStatus::Ok);
        assert_eq!(r.bind_udp([2; 16], 0, addr(2), t0), BindStatus::Ok);
        // Owner 1 holds two: the third is refused.
        assert_eq!(r.bind_udp([3; 16], 0, addr(3), t0), BindStatus::Full);
        assert_eq!(r.refused_owner.load(Ordering::Relaxed), 1);
        // Owner 2 in the same subnet: 3rd of the subnet's 3 is fine...
        assert_eq!(r.bind_udp([4; 16], 0, addr(4), t0), BindStatus::Ok);
        // ...another owner elsewhere too.
        assert_eq!(r.bind_udp([5; 16], 0, addr(5), t0), BindStatus::Ok);
        // Owner 1's 1 Mbit/s share (125 kB burst) spans both its sessions.
        for t in [1u8, 2] {
            assert_eq!(r.bind_udp([t; 16], 1, addr(100 + t), t0), BindStatus::Ok);
        }
        let mut sent = 0usize;
        for i in 0..400 {
            let from = if i % 2 == 0 { addr(1) } else { addr(2) };
            if r.route_udp(from, 1000, t0).is_some() {
                sent += 1000;
            }
        }
        assert!((120_000..=125_000).contains(&sent), "{sent}");
        assert!(r.dropped_owner.load(Ordering::Relaxed) > 0);
        // Sessions older than 1200 s whose controller sent < 4 KB over the
        // last 10 min are reported once (4 and 5 now; 1 and 2 sent a lot at
        // t0, so only after the next quiet window).
        let keep_alive = |at: Instant| {
            for t in [1u8, 2] {
                let _ = r.route_udp(addr(100 + t), 100, at); // host -> controller
            }
            let _ = r.route_udp(addr(4), 100, at);
            let _ = r.route_udp(addr(5), 100, at);
        };
        let t1 = t0 + Duration::from_secs(1300);
        keep_alive(t1);
        assert_eq!(r.sweep(t1), vec![77, 77]);
        let t3 = t1 + Duration::from_secs(601);
        keep_alive(t3);
        assert_eq!(r.sweep(t3), vec![77, 77], "1 and 2; 4 and 5 not again");
        keep_alive(t3 + Duration::from_secs(700));
        assert!(r.sweep(t3 + Duration::from_secs(700)).is_empty(), "once");
        // Tier lifetime (3600 s) ends them even with traffic.
        let mut t = t3 + Duration::from_secs(700);
        while t + Duration::from_secs(50) < t0 + Duration::from_secs(3600) {
            t += Duration::from_secs(50);
            keep_alive(t);
            r.sweep(t);
        }
        assert!(r.exists(&[1; 16]));
        let t2 = t0 + Duration::from_secs(3601);
        keep_alive(t2);
        r.sweep(t2);
        assert!(!r.exists(&[1; 16]));
    }

    #[test]
    fn probe_and_control_types() {
        let r = Relay::new(cfg());
        let from: SocketAddr = "203.0.113.9:5555".parse().unwrap();
        let now = Instant::now();
        r.main_port.store(8953, Ordering::Relaxed);
        let (out, _, via) = r.on_udp(from, &wire::probe(42), now, Via::Main).unwrap();
        assert_eq!(wire::parse_probe_reply(&out), Some((42, from, 8953)));
        assert_eq!(via, Via::Main);
        // Change-port without a second socket: answered from the same one.
        let ch = wire::probe_flags(1, wire::PROBE_CHANGE_PORT);
        assert_eq!(r.on_udp(from, &ch, now, Via::Main).unwrap().2, Via::Main);
        r.alt_port.store(8954, Ordering::Relaxed);
        let (out, _, via) = r.on_udp(from, &ch, now, Via::Main).unwrap();
        assert_eq!(via, Via::Alt);
        assert_eq!(wire::parse_probe_reply(&out).unwrap().2, 8954);
        assert!(out.len() <= ch.len(), "no amplification");
        // Legacy short probes, unbound peer packets and unknown control bytes are ignored.
        assert!(
            r.on_udp(from, &[1, 0, 0, 0, 0, 0, 0, 0, 0], now, Via::Main)
                .is_none()
        );
        assert!(r.on_udp(from, &[0x11, 1, 2], now, Via::Main).is_none());
        assert!(r.on_udp(from, &[0x05], now, Via::Main).is_none());
        // The binding port ignores BIND and peer packets.
        assert!(
            r.on_udp(from, &wire::bind(&[0; 16], 0), now, Via::Alt)
                .is_none()
        );
    }

    #[test]
    fn probes_are_rate_limited_per_ip() {
        let r = Relay::new(cfg());
        let now = Instant::now();
        let mut ok = 0;
        for port in 0..200u16 {
            // Same IP, any port; IPv6 counted per /64.
            let from = SocketAddr::new("198.51.100.7".parse().unwrap(), 1000 + port);
            ok += usize::from(r.on_udp(from, &wire::probe(1), now, Via::Main).is_some());
        }
        assert_eq!(ok, 60, "burst");
        assert_eq!(r.probes_limited.load(Ordering::Relaxed), 140);
        let a: SocketAddr = "[2001:db8:1:2::5]:1".parse().unwrap();
        let b: SocketAddr = "[2001:db8:1:2::9]:1".parse().unwrap();
        assert_eq!(probe_key(a.ip()), probe_key(b.ip()));
        // Another IP is unaffected; time refills.
        let other: SocketAddr = "198.51.100.8:1".parse().unwrap();
        assert!(r.on_udp(other, &wire::probe(1), now, Via::Main).is_some());
        let from: SocketAddr = "198.51.100.7:1".parse().unwrap();
        assert!(
            r.on_udp(
                from,
                &wire::probe(1),
                now + Duration::from_secs(1),
                Via::Main
            )
            .is_some()
        );
    }

    fn ticket(node: u16, key: &[u8], token: [u8; 16], expiry: u32) -> Vec<u8> {
        archdesk_proto::nodes::Ticket {
            node_id: node,
            key_id: 1,
            expiry_s: expiry,
            controller: 111,
            host: 222,
            token,
        }
        .seal(key)
    }

    fn unix() -> u32 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as u32
    }

    /// Relay-only node: only valid tickets for THIS node create allocations
    /// (no open relay); plain BIND is refused; an expired ticket only rebinds
    /// an existing allocation; replies never exceed requests; allocations
    /// stay bounded under a flood of valid tickets.
    #[test]
    fn relay_node_accepts_only_its_tickets() {
        let key = [7u8; 32];
        let r = Relay::with_node(cfg(), 5, vec![(1, key.to_vec())]);
        let now = Instant::now();
        let (a, b): (SocketAddr, SocketAddr) = (
            "198.51.100.1:1000".parse().unwrap(),
            "198.51.100.2:2000".parse().unwrap(),
        );
        let tk = ticket(5, &key, [1; 16], unix() + 60);
        for (from, side) in [(a, 0u8), (b, 1u8)] {
            let req = archdesk_proto::nodes::bind_ticket(&tk, side);
            let (out, _, _) = r.on_udp(from, &req, now, Via::Main).unwrap();
            assert!(out.len() < req.len(), "no amplification");
            assert_eq!(wire::parse_bind_reply(&out).unwrap().1, BindStatus::Ok);
        }
        // Peer packets now flow a -> b.
        assert!(
            matches!(r.on_udp(a, &[0x11, 1, 2, 3], now, Via::Main), Some((_, Dest::Udp(to), _)) if to == b)
        );
        // Foreign node, foreign key, tampered, plain BIND: nothing.
        let bad = [
            ticket(6, &key, [2; 16], unix() + 60),
            ticket(5, &[8u8; 32], [3; 16], unix() + 60),
            {
                let mut x = ticket(5, &key, [4; 16], unix() + 60);
                x[20] ^= 1;
                x
            },
            ticket(5, &key, [5; 16], unix() - 10),
        ];
        let c: SocketAddr = "198.51.100.3:3000".parse().unwrap();
        for t in &bad {
            assert!(
                r.on_udp(c, &archdesk_proto::nodes::bind_ticket(t, 0), now, Via::Main)
                    .is_none()
            );
        }
        assert!(
            r.on_udp(c, &wire::bind(&[1; 16], 0), now, Via::Main)
                .is_none(),
            "plain BIND refused"
        );
        assert_eq!(r.tickets_rejected.load(Ordering::Relaxed), 4);
        // Expired but authentic: rebinding the existing allocation works.
        let old = ticket(5, &key, [1; 16], unix() - 10);
        let (out, _, _) = r
            .on_udp(
                a,
                &archdesk_proto::nodes::bind_ticket(&old, 0),
                now,
                Via::Main,
            )
            .unwrap();
        assert_eq!(wire::parse_bind_reply(&out).unwrap().1, BindStatus::Ok);
        // Load probe: carries the load, still <= the request.
        r.main_port.store(8953, Ordering::Relaxed);
        let lp = wire::probe_load(9);
        let (out, _, _) = r.on_udp(c, &lp, now, Via::Main).unwrap();
        assert!(out.len() <= lp.len());
        let l = wire::parse_probe_load(&out).unwrap();
        // Call members count as slots too (max_calls x 4).
        let max = 2 + cfg().max_calls * archdesk_proto::calls::MAX_MEMBERS;
        assert_eq!((l.active, usize::from(l.max)), (1, max));
        // Flood of valid tickets: allocations bounded, refused as Full
        // beyond max_sessions once they become active.
        let r2 = Relay::with_node(cfg(), 5, vec![(1, key.to_vec())]);
        let t0 = Instant::now();
        for i in 0..12_000u32 {
            let mut tok = [0u8; 16];
            tok[..4].copy_from_slice(&i.to_le_bytes());
            let from = SocketAddr::new(std::net::Ipv4Addr::from(0x0a00_0000 + i).into(), 1);
            let _ = r2.bind_ticket(&ticket(5, &key, tok, unix() + 60), 0, from, now);
        }
        assert!(r2.st().allocs.len() <= MAX_ALLOCS);
        assert!(r2.active() <= 2, "max_sessions enforced");
        assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
    }

    /// A session that ended (both sides still bound until the idle sweep) does
    /// not hold the per-device cap: the same device can connect again at once.
    #[test]
    fn an_ended_session_does_not_hold_the_device_cap() {
        let r = Relay::new(RelayConfig {
            max_sessions: 10,
            ..cfg()
        });
        let t0 = Instant::now();
        let addr = |n: u8, side: u8| SocketAddr::from(([198, 51, 100, n], 2000 + u16::from(side)));
        let cap = cfg().max_sessions_per_device as u8;
        for t in 1..=cap {
            assert!(r.allocate_for([t; 16], [500, 900], t0));
            assert_eq!(r.bind_udp([t; 16], 0, addr(t, 0), t0), BindStatus::Ok);
            assert_eq!(r.bind_udp([t; 16], 1, addr(t, 1), t0), BindStatus::Ok);
        }
        let n = cap + 1;
        assert!(r.allocate_for([n; 16], [500, 900], t0));
        assert_eq!(
            r.bind_udp([n; 16], 0, addr(n, 0), t0),
            BindStatus::Full,
            "all live"
        );
        let later = t0 + Duration::from_secs(LIVE_SECS + 1);
        assert_eq!(
            r.bind_udp([n; 16], 0, addr(n, 0), later),
            BindStatus::Ok,
            "the others are quiet"
        );
    }

    /// A host that bound and whose controller never came is released after
    /// HALF_BOUND_SECS; a paired session is kept (until idle).
    #[test]
    fn a_half_bound_attempt_is_released_but_a_pair_is_kept() {
        let r = Relay::new(cfg());
        let t0 = Instant::now();
        let addr = |n: u8| SocketAddr::from(([198, 51, 100, n], 2000));
        for t in 1..=2u8 {
            assert!(r.allocate_for([t; 16], [u32::from(t), 100], t0));
            assert_eq!(r.bind_udp([t; 16], 0, addr(t), t0), BindStatus::Ok);
        }
        assert_eq!(r.bind_udp([2; 16], 1, addr(102), t0), BindStatus::Ok);
        let _ = r.sweep(t0 + Duration::from_secs(HALF_BOUND_SECS - 1));
        assert_eq!(r.active(), 2, "still waiting for the controller");
        let _ = r.sweep(t0 + Duration::from_secs(HALF_BOUND_SECS + 1));
        assert_eq!(r.active(), 1, "the half-bound one is gone");
        assert!(r.exists(&[2; 16]) && !r.exists(&[1; 16]));
    }

    /// The kept set of active allocations follows every way a side is bound
    /// or released: UDP, an address moving to another token, WebSocket, sweep.
    #[test]
    fn active_count_follows_binds_releases_and_sweep() {
        let r = Relay::new(cfg());
        let now = Instant::now();
        let addr: SocketAddr = "198.51.100.1:1000".parse().unwrap();
        let (t1, t2) = ([1u8; 16], [2u8; 16]);
        assert!(r.allocate(t1, now) && r.allocate(t2, now));
        assert_eq!(r.active(), 0);
        assert_eq!(r.bind_udp(t1, 0, addr, now), BindStatus::Ok);
        assert_eq!(r.active(), 1);
        // The same address now belongs to t2: t1 has no side left.
        assert_eq!(r.bind_udp(t2, 0, addr, now), BindStatus::Ok);
        assert_eq!(r.active(), 1);
        let (tx, _rx) = mpsc::channel(1);
        assert_eq!(r.bind_ws(t1, 1, tx.clone(), now), BindStatus::Ok);
        assert_eq!(r.active(), 2);
        r.unbind_ws(&t1, 1, &tx);
        assert_eq!(r.active(), 1);
        r.sweep(now + Duration::from_secs(cfg().idle_timeout_secs + 1));
        assert_eq!(r.active(), 0);
    }

    /// L4: once a side bound with its key (BIND_AUTH), the clear-text token
    /// alone (plain BIND, a replayed or forged BIND_AUTH from a spoofed
    /// address) cannot redirect that side; a fresh BIND_AUTH (NAT rebinding)
    /// can.
    #[test]
    fn authenticated_binds_cannot_be_hijacked() {
        let r = Relay::new(cfg());
        let now = Instant::now();
        let token = [3u8; 16];
        assert!(r.allocate(token, now));
        let key = r.own_bind_key(&token, 0);
        let (a, a2, x): (SocketAddr, SocketAddr, SocketAddr) = (
            "198.51.100.1:1000".parse().unwrap(),
            "198.51.100.1:1001".parse().unwrap(),
            "192.0.2.66:6666".parse().unwrap(),
        );
        let ok = |out: Option<(Vec<u8>, Dest, Via)>| {
            out.and_then(|o| wire::parse_bind_reply(&o.0))
                .is_some_and(|x| x.1 == BindStatus::Ok)
        };
        let b1 = archdesk_proto::nodes::bind_auth(&key, &token, 0, 1);
        assert!(b1.len() > 18, "reply never larger");
        assert!(ok(r.on_udp(a, &b1, now, Via::Main)));
        // Hijack attempts from x.
        assert!(
            !ok(r.on_udp(x, &wire::bind(&token, 0), now, Via::Main)),
            "plain BIND"
        );
        assert!(r.on_udp(x, &b1, now, Via::Main).is_none(), "replay");
        let forged = archdesk_proto::nodes::bind_auth(&[9u8; 16], &token, 0, 99);
        assert!(r.on_udp(x, &forged, now, Via::Main).is_none(), "wrong key");
        let other_side = r.own_bind_key(&token, 1);
        let wrong = archdesk_proto::nodes::bind_auth(&other_side, &token, 0, 100);
        assert!(
            r.on_udp(x, &wrong, now, Via::Main).is_none(),
            "other side's key"
        );
        assert_eq!(r.st().allocs[&token].udp[0], Some(a));
        // The real side after NAT rebinding: higher counter, new address.
        let b2 = archdesk_proto::nodes::bind_auth(&key, &token, 0, 2);
        assert!(ok(r.on_udp(a2, &b2, now, Via::Main)));
        assert_eq!(r.st().allocs[&token].udp[0], Some(a2));
        assert!(r.binds_refused.load(Ordering::Relaxed) >= 4);
    }

    /// Audit A14: with `require_bind_auth` a plain BIND (token only) never
    /// binds a side, BIND_AUTH still does.
    #[test]
    fn plain_bind_can_be_switched_off() {
        let r = Relay::new(RelayConfig {
            require_bind_auth: true,
            ..cfg()
        });
        let now = Instant::now();
        let token = [4u8; 16];
        assert!(r.allocate(token, now));
        let a: SocketAddr = "198.51.100.7:7000".parse().unwrap();
        assert!(
            r.on_udp(a, &wire::bind(&token, 0), now, Via::Main)
                .is_none()
        );
        assert_eq!(r.st().allocs[&token].udp[0], None, "plain BIND refused");
        let key = r.own_bind_key(&token, 0);
        let b = archdesk_proto::nodes::bind_auth(&key, &token, 0, 1);
        let out = r.on_udp(a, &b, now, Via::Main);
        assert!(
            out.and_then(|o| wire::parse_bind_reply(&o.0))
                .is_some_and(|x| x.1 == BindStatus::Ok)
        );
        assert_eq!(r.st().allocs[&token].udp[0], Some(a));
        // Default: plain BIND still works for old clients.
        let r2 = Relay::new(cfg());
        assert!(r2.allocate(token, now));
        assert!(
            r2.on_udp(a, &wire::bind(&token, 0), now, Via::Main)
                .is_some()
        );
        assert_eq!(r2.st().allocs[&token].udp[0], Some(a));
    }
}
