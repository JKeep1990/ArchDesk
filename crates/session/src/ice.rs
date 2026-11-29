//! ICE-style connectivity checks between the two ArchDesk endpoints
//! (ARCHITECTURE §4.1). Pure logic, the clock is passed in.
//!
//! * Candidate pairs `(local socket, remote address)` by priority:
//!   IPv6 global > same LAN > server-reflexive > peer-reflexive > other host.
//!   The relay is not a pair: the session starts on it and keeps it warm.
//! * Checks run in time-boxed **rounds** with a small fixed number of probes
//!   per pair ([`PROBES_PER_PAIR`]). Round 0 starts with the session; later
//!   rounds are agreed through a `PathOffer` over the tunnel so both sides
//!   probe at the same moment. A failed round is retried with exponential
//!   backoff (5 s .. 120 s); a lost direct path or a mapping change starts a
//!   new round at once.
//! * A CHECK_ACK only marks a pair *succeeded*; the session proves it with
//!   the session keys (sealed traffic over the pair). Only *verified* pairs
//!   carry traffic.
//! * Both sides behind endpoint-dependent ("symmetric") mapping and no IPv6
//!   pair: no rounds at all, the session stays on the relay and says why.

use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use crate::net::{Mapping, NatSummary, ipv4_private, ipv6_global};

pub const MAIN_SOCK: usize = 0;
pub const V6_SOCK: usize = 1;
/// Probes per pair and round.
pub const PROBES_PER_PAIR: u32 = 12;
const MAX_PAIRS: usize = 24;
const FIRST_ROUND: Duration = Duration::from_secs(3);
const ROUND: Duration = Duration::from_secs(4);
const FAST: Duration = Duration::from_millis(100);
const NORMAL: Duration = Duration::from_millis(300);
const BACKOFF_MIN: Duration = Duration::from_secs(5);
const BACKOFF_MAX: Duration = Duration::from_secs(120);
const CHALLENGES: u32 = 10;

pub const IMPOSSIBLE: &str = "direct path not possible: both sides endpoint-dependent NAT, no IPv6";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairKind {
    Ipv6,
    Lan,
    Srflx,
    PeerReflexive,
    Host,
    /// The peer's srflx has OUR public IP (same NAT / same VPN exit): only
    /// a hairpin through that NAT, probed last and switched to only with
    /// extra confirmation ([`crate::pathsel`]).
    Hairpin,
}

impl PairKind {
    pub fn prio(self) -> u32 {
        match self {
            PairKind::Ipv6 => 100,
            PairKind::Lan => 90,
            PairKind::Srflx => 70,
            PairKind::PeerReflexive => 65,
            PairKind::Host => 40,
            PairKind::Hairpin => 30,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            PairKind::Ipv6 => "ipv6",
            PairKind::Lan => "lan",
            PairKind::Srflx => "srflx",
            PairKind::PeerReflexive => "prflx",
            PairKind::Host => "host",
            PairKind::Hairpin => "hairpin",
        }
    }
}

/// Hairpin pairs are probed only from this round on (the others had their chance).
const HAIRPIN_FROM_ROUND: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairState {
    Waiting,
    InProgress,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone)]
pub struct Pair {
    pub sock: usize,
    pub remote: SocketAddr,
    pub kind: PairKind,
    pub state: PairState,
    pub sent_round: u32,
    pub sent: u32,
    pub last_tx: Option<Instant>,
    pub rtt_ms: Option<u32>,
    /// Last authenticated packet received via this pair.
    pub verified_rx: Option<Instant>,
    /// Session-key challenges sent since the last CHECK_ACK.
    pub challenges: u32,
    pub last_challenge: Option<Instant>,
    /// Return routability proven: a sealed path challenge sent TO this
    /// address came back with its nonce. Only validated pairs carry traffic.
    pub validated: bool,
    /// Sealed traffic arrived from this (not yet validated) address: it
    /// gets a challenge, nothing else.
    pub probe_pending: bool,
    /// Outstanding path-challenge nonces (the last few: a slow peer's answer
    /// to an earlier challenge still counts).
    pub nonces: Vec<u64>,
    /// When each of `nonces` was sent (RTT of the answer).
    nonce_at: Vec<Instant>,
    /// Nonces of our recent CHECKs (a CHECK_ACK must echo one of them).
    pub check_nonces: Vec<u64>,
    /// Smoothed RTT of sealed challenge answers over this pair, and how
    /// many answers it is based on.
    pub srtt_ms: Option<u32>,
    pub samples: u32,
}

/// Recent CHECK nonces remembered per pair.
const CHECK_NONCES: usize = 16;

/// A fresh path-challenge nonce for `p` (the last [`CHECK_NONCES`] stay valid).
fn push_nonce(p: &mut Pair, now: Instant) -> u64 {
    let n = u64::from_le_bytes(crate::net::rand8());
    if p.nonces.len() >= CHECK_NONCES {
        p.nonces.remove(0);
        if !p.nonce_at.is_empty() {
            p.nonce_at.remove(0);
        }
    }
    p.nonces.push(n);
    p.nonce_at.push(now);
    n
}

/// One connectivity check to send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    pub sock: usize,
    pub to: SocketAddr,
}

/// What this side knows about itself.
#[derive(Debug, Clone, Default)]
pub struct LocalView {
    pub host_v4: Option<IpAddr>,
    /// All local IPv4 interface addresses (multi-homed PCs): a remote
    /// address in the /24 of any of them is a LAN pair.
    pub lan_v4: Vec<IpAddr>,
    pub has_v6: bool,
    pub nat: NatSummary,
    /// Our server-reflexive IP: a peer srflx with the same IP is behind the
    /// same NAT / VPN exit (hairpin only).
    pub srflx_ip: Option<IpAddr>,
    /// Relay / rendezvous server IPs: a peer "srflx" on the relay host
    /// itself (the VPN exit IS the server) is never a direct path.
    pub relay_ips: Vec<IpAddr>,
    /// All our own interface addresses (virtual adapters included): a
    /// remote candidate equal to one of them is our own interface.
    pub own_v4: Vec<IpAddr>,
}

pub struct Agent {
    pub local: LocalView,
    pub remote_nat: Option<NatSummary>,
    pairs: Vec<Pair>,
    round: u32,
    round_end: Option<Instant>,
    backoff: Duration,
    next_round: Option<Instant>,
    had_direct: bool,
    pub probes_total: u64,
    pub rounds_failed: u32,
    pub fail_reason: String,
    pub first_verified: Option<Instant>,
    /// Diagnostics (`--p2p-diag`): answers that did not match anything we sent.
    pub rejected_acks: u32,
    pub rejected_responses: u32,
    pub last_reject: String,
    /// Remote candidates already logged as dropped / deprioritized.
    noted: Vec<SocketAddr>,
    /// Last challenge answer: (sock, pair, kind, RTT ms).
    sample: Option<(usize, SocketAddr, PairKind, u32)>,
}

impl Agent {
    pub fn new(local: LocalView, now: Instant) -> Agent {
        Agent {
            local,
            remote_nat: None,
            pairs: Vec::new(),
            round: 0,
            round_end: Some(now + FIRST_ROUND),
            backoff: BACKOFF_MIN,
            next_round: None,
            had_direct: false,
            probes_total: 0,
            rounds_failed: 0,
            fail_reason: String::new(),
            first_verified: None,
            rejected_acks: 0,
            rejected_responses: 0,
            last_reject: String::new(),
            noted: Vec::new(),
            sample: None,
        }
    }

    pub fn round(&self) -> u32 {
        self.round
    }

    pub fn pairs(&self) -> &[Pair] {
        &self.pairs
    }

    /// Pair kind of a remote candidate, or why it is not a direct path.
    fn classify(&self, r: SocketAddr) -> Result<(usize, PairKind), &'static str> {
        match r.ip() {
            IpAddr::V6(a) => (self.local.has_v6 && (ipv6_global(&a) || a.is_loopback()))
                .then_some((V6_SOCK, PairKind::Ipv6))
                .ok_or("no usable IPv6"),
            IpAddr::V4(a) if a.is_loopback() => Ok((MAIN_SOCK, PairKind::Lan)),
            ip @ IpAddr::V4(a) if ipv4_private(&a) => {
                if self.local.own_v4.contains(&ip) {
                    return Err(
                        "one of our own interface addresses (same virtual adapter on both PCs)",
                    );
                }
                let same = self
                    .local
                    .host_v4
                    .iter()
                    .chain(self.local.lan_v4.iter())
                    .any(|l| matches!(l, IpAddr::V4(l) if l.octets()[..3] == a.octets()[..3]));
                Ok((MAIN_SOCK, if same { PairKind::Lan } else { PairKind::Host }))
            }
            ip @ IpAddr::V4(_) => {
                if self.local.relay_ips.contains(&ip) {
                    Err(
                        "peer srflx is the relay server's own IP (VPN exit on the server): the relay is the same path",
                    )
                } else if self.local.srflx_ip == Some(ip) {
                    Ok((MAIN_SOCK, PairKind::Hairpin))
                } else {
                    Ok((MAIN_SOCK, PairKind::Srflx))
                }
            }
        }
    }

    fn find(&self, sock: usize, remote: SocketAddr) -> Option<usize> {
        self.pairs
            .iter()
            .position(|p| p.sock == sock && p.remote == remote)
    }

    fn add_pair(&mut self, sock: usize, remote: SocketAddr, kind: PairKind) -> Option<usize> {
        if let Some(i) = self.find(sock, remote) {
            return Some(i);
        }
        if self.pairs.len() >= MAX_PAIRS {
            return None;
        }
        self.pairs.push(Pair {
            sock,
            remote,
            kind,
            state: PairState::Waiting,
            sent_round: 0,
            sent: 0,
            last_tx: None,
            rtt_ms: None,
            verified_rx: None,
            challenges: 0,
            last_challenge: None,
            validated: false,
            probe_pending: false,
            nonces: Vec::new(),
            nonce_at: Vec::new(),
            check_nonces: Vec::new(),
            srtt_ms: None,
            samples: 0,
        });
        Some(self.pairs.len() - 1)
    }

    /// Remote candidates from signaling or a `PathOffer`. Dropped and
    /// deprioritized ones are logged once each.
    pub fn add_remote(&mut self, addrs: &[SocketAddr]) {
        for a in addrs {
            match self.classify(*a) {
                Ok((s, k)) => {
                    if k == PairKind::Hairpin {
                        self.note(*a, "deprioritized (hairpin, last resort): peer srflx has our own public IP (same NAT / VPN exit)");
                    }
                    self.add_pair(s, *a, k);
                }
                Err(why) => self.note(*a, why),
            }
        }
    }

    fn note(&mut self, a: SocketAddr, why: &str) {
        if !self.noted.contains(&a) {
            self.noted.push(a);
            tracing::info!(candidate = %a, reason = why, "remote candidate dropped or deprioritized");
        }
    }

    /// Kind of a pair learned from an unknown source (a check or sealed
    /// traffic): peer-reflexive, hairpin when it has our public IP, none
    /// from the relay host's own IP.
    fn learned_kind(&mut self, from: SocketAddr) -> Option<PairKind> {
        match from.ip() {
            ip @ IpAddr::V4(a) if !a.is_loopback() && !ipv4_private(&a) => {
                if self.local.relay_ips.contains(&ip) {
                    self.note(
                        from,
                        "source is the relay server's own IP (VPN exit on the server)",
                    );
                    None
                } else if self.local.srflx_ip == Some(ip) {
                    Some(PairKind::Hairpin)
                } else {
                    Some(PairKind::PeerReflexive)
                }
            }
            _ => Some(PairKind::PeerReflexive),
        }
    }

    /// True when no direct path can be expected (both symmetric, no IPv6 pair).
    pub fn impossible(&self) -> bool {
        let peer = self.remote_nat.as_ref().map(|n| n.mapping);
        self.local.nat.mapping == Mapping::Dependent
            && peer == Some(Mapping::Dependent)
            && !self.pairs.iter().any(|p| p.kind == PairKind::Ipv6)
            && !self.pairs.iter().any(|p| p.kind == PairKind::Lan)
    }

    pub fn set_remote_nat(&mut self, n: NatSummary) {
        self.remote_nat = Some(n);
        if self.impossible() {
            self.fail_reason = IMPOSSIBLE.into();
            self.next_round = None;
        }
    }

    pub fn round_active(&self, now: Instant) -> bool {
        self.round_end.is_some_and(|e| now < e)
    }

    /// Starts round `round` (>= the next number) at `at`.
    pub fn start_round(&mut self, round: u32, at: Instant) {
        self.round = round.max(self.round + 1);
        self.round_end = Some(at + ROUND);
        self.next_round = None;
        for p in &mut self.pairs {
            p.sent_round = 0;
            p.last_tx = p.last_tx.filter(|t| *t <= at);
            if matches!(p.state, PairState::Failed | PairState::InProgress) {
                p.state = PairState::Waiting;
            }
        }
    }

    /// Controller: a new round should be agreed now (backoff elapsed, direct
    /// lost, or `soon()` requested). Returns the round number to offer.
    pub fn round_due(&self, now: Instant) -> Option<u32> {
        if self.impossible() || self.round_active(now) || self.pairs.is_empty() {
            return None;
        }
        self.next_round
            .is_some_and(|t| now >= t)
            .then_some(self.round + 1)
    }

    /// Ask for a new round right away (mapping change, new candidates, lost path).
    pub fn soon(&mut self, now: Instant) {
        self.backoff = BACKOFF_MIN;
        self.next_round = Some(now);
    }

    fn finish_round(&mut self, now: Instant) {
        self.round_end = None;
        for p in &mut self.pairs {
            if p.state == PairState::InProgress || p.state == PairState::Waiting {
                p.state = PairState::Failed;
            }
        }
        if self.best(now).is_some() || self.pairs.iter().any(|p| p.state == PairState::Succeeded) {
            return;
        }
        self.rounds_failed += 1;
        self.fail_reason = if self.impossible() {
            IMPOSSIBLE.into()
        } else if self.pairs.is_empty() {
            "no usable remote candidates".into()
        } else {
            let peer = self
                .remote_nat
                .as_ref()
                .map_or("unknown", |n| crate::net::mapping_label(n.mapping));
            format!(
                "no check answered in round {} (local NAT {}, remote NAT {peer}); retry in {} s",
                self.round,
                crate::net::mapping_label(self.local.nat.mapping),
                self.backoff.as_secs()
            )
        };
        if !self.impossible() {
            self.next_round = Some(now + self.backoff);
            self.backoff = (self.backoff * 2).min(BACKOFF_MAX);
        }
    }

    /// Checks to send now (at most [`PROBES_PER_PAIR`] per pair and round).
    pub fn poll(&mut self, now: Instant, alive: Duration) -> Vec<Probe> {
        if let Some(e) = self.round_end
            && now >= e
        {
            self.finish_round(now);
        }
        let best = self.best_prio(now, alive);
        if best.is_none() && self.had_direct {
            // The verified path died: look for a direct path again right away.
            self.had_direct = false;
            self.soon(now);
        }
        if !self.round_active(now) || self.impossible() {
            return Vec::new();
        }
        let mut out = Vec::new();
        let round = self.round;
        for p in &mut self.pairs {
            // Done, or nothing better to find than what already works.
            // Hairpin pairs: last resort, after the others had two rounds.
            if (p.kind == PairKind::Hairpin && round < HAIRPIN_FROM_ROUND)
                || p.state == PairState::Succeeded
                || p.verified_rx
                    .is_some_and(|t| now.saturating_duration_since(t) < alive)
                || best.is_some_and(|b| p.kind.prio() <= b)
                || p.sent_round >= PROBES_PER_PAIR
            {
                continue;
            }
            let every = if p.sent_round < 5 { FAST } else { NORMAL };
            if p.last_tx
                .is_none_or(|t| now.saturating_duration_since(t) >= every)
            {
                p.last_tx = Some(now);
                p.sent_round += 1;
                p.sent += 1;
                p.state = PairState::InProgress;
                out.push(Probe {
                    sock: p.sock,
                    to: p.remote,
                });
            }
        }
        self.probes_total += out.len() as u64;
        out
    }

    /// An authenticated CHECK from `from` arrived on `sock` (the session acks
    /// it). Unknown sources become peer-reflexive pairs and get a triggered check.
    pub fn on_check(&mut self, sock: usize, from: SocketAddr, now: Instant) -> bool {
        if self.find(sock, from).is_some() {
            return false;
        }
        let Some(kind) = self.learned_kind(from) else {
            return false;
        };
        let Some(i) = self.add_pair(sock, from, kind) else {
            return false;
        };
        if !self.round_active(now) && !self.impossible() {
            self.round_end = Some(now + ROUND);
        }
        self.pairs[i].last_tx = None;
        true
    }

    /// A CHECK to `to` is being sent with `nonce` (its ACK must echo it).
    pub fn note_check(&mut self, sock: usize, to: SocketAddr, nonce: u64) {
        if let Some(i) = self.find(sock, to) {
            let v = &mut self.pairs[i].check_nonces;
            if v.len() >= CHECK_NONCES {
                v.remove(0);
            }
            v.push(nonce);
        }
    }

    /// A CHECK_ACK arrived: the pair works in both directions (not yet proven
    /// with the session keys). Only an ACK echoing one of OUR recent check
    /// nonces to that very address counts (no replayed / unsolicited ACKs).
    /// Returns true when the pair newly succeeded.
    pub fn on_ack(&mut self, sock: usize, from: SocketAddr, nonce: u64, now: Instant) -> bool {
        // The nonce identifies the pair the CHECK went TO (only a receiver
        // there learned it); the answer's source may differ (NAT port
        // rewrite, multi-homed host): that pair is the one that works.
        let Some(i) = self.with_nonce(sock, from, |p| &p.check_nonces, nonce) else {
            self.rejected_acks += 1;
            self.last_reject = format!("ACK from {from}: no matching check");
            return false;
        };
        let p = &mut self.pairs[i];
        let k = p.check_nonces.iter().position(|n| *n == nonce).unwrap_or(0);
        p.check_nonces.remove(k);
        let new = p.state != PairState::Succeeded;
        p.state = PairState::Succeeded;
        p.challenges = 0;
        p.rtt_ms = p
            .last_tx
            .map(|t| now.saturating_duration_since(t).as_millis() as u32);
        new
    }

    /// Answered but unproven (or no longer alive) pairs to challenge with the
    /// session keys: every 300 ms, at most [CHALLENGES] times, then the pair
    /// goes back to the checks of the next round.
    /// Returns (sock, address, nonce) of the sealed challenges to send.
    pub fn to_challenge(&mut self, now: Instant, alive: Duration) -> Vec<(usize, SocketAddr, u64)> {
        let mut out = Vec::new();
        for p in &mut self.pairs {
            if !(p.state == PairState::Succeeded || p.probe_pending)
                || (p.validated
                    && p.verified_rx
                        .is_some_and(|t| now.saturating_duration_since(t) < alive))
            {
                continue;
            }
            if p.challenges >= CHALLENGES {
                p.state = PairState::Failed;
                p.probe_pending = false;
                continue;
            }
            if p.last_challenge
                .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_millis(300))
            {
                p.last_challenge = Some(now);
                p.challenges += 1;
                out.push((p.sock, p.remote, push_nonce(p, now)));
            }
        }
        out
    }

    /// RTT measurement on the best validated, alive pair (also keeps it
    /// alive while the session uses the relay): one sealed challenge every
    /// `every`. Answers feed [`Pair::srtt_ms`] and [`Agent::take_sample`].
    pub fn measure(
        &mut self,
        now: Instant,
        alive: Duration,
        every: Duration,
    ) -> Option<(usize, SocketAddr, u64)> {
        let (sock, remote, _) = self.best_within(now, alive)?;
        let i = self.find(sock, remote)?;
        let p = &mut self.pairs[i];
        if !p.validated
            || p.last_challenge
                .is_some_and(|t| now.saturating_duration_since(t) < every)
        {
            return None;
        }
        p.last_challenge = Some(now);
        Some((p.sock, p.remote, push_nonce(p, now)))
    }

    /// The last challenge answer: (sock, pair, kind, RTT ms).
    pub fn take_sample(&mut self) -> Option<(usize, SocketAddr, PairKind, u32)> {
        self.sample.take()
    }

    /// Smoothed RTT of the best validated pair (alive or not).
    pub fn best_pair_srtt(&self) -> Option<u32> {
        self.pairs
            .iter()
            .filter(|p| p.validated)
            .max_by_key(|p| p.kind.prio())
            .and_then(|p| p.srtt_ms)
    }

    /// (smoothed RTT, samples) of a pair.
    pub fn pair_rtt(&self, sock: usize, remote: SocketAddr) -> Option<(u32, u32)> {
        let p = &self.pairs[self.find(sock, remote)?];
        p.srtt_ms.map(|s| (s, p.samples))
    }

    /// Sealed (session-key) traffic arrived via `from`. A validated pair
    /// stays alive; an unknown / unvalidated source only earns a challenge
    /// (a copied packet from a spoofed address must not move the stream).
    pub fn on_sealed_rx(&mut self, sock: usize, from: SocketAddr, now: Instant) {
        let i = match self.find(sock, from) {
            Some(i) => Some(i),
            None => match self.learned_kind(from) {
                Some(k) => self.add_pair(sock, from, k),
                None => None,
            },
        };
        if let Some(i) = i {
            if self.pairs[i].validated {
                self.pairs[i].verified_rx = Some(now);
                return;
            }
            self.pairs[i].probe_pending = true;
            // The peer answers from another port of the same host (e.g. a
            // NAT rewriting the source port): keep that host's validated
            // pair alive; the new address itself still has to prove itself.
            if let Some(v) = self
                .pairs
                .iter_mut()
                .find(|p| p.sock == sock && p.validated && p.remote.ip() == from.ip())
            {
                v.verified_rx = Some(now);
            }
        }
    }

    /// Pair on `sock` holding `nonce` in `list` (the exact source first).
    fn with_nonce(
        &self,
        sock: usize,
        from: SocketAddr,
        list: impl Fn(&Pair) -> &Vec<u64>,
        nonce: u64,
    ) -> Option<usize> {
        self.find(sock, from)
            .filter(|i| list(&self.pairs[*i]).contains(&nonce))
            .or_else(|| {
                self.pairs
                    .iter()
                    .position(|p| p.sock == sock && list(p).contains(&nonce))
            })
    }

    /// Our sealed challenge came back with its `nonce` (sealed with the
    /// session keys, so it is the peer, and only a receiver at the address
    /// the challenge went TO knows the nonce): that pair is validated.
    pub fn on_path_response(
        &mut self,
        sock: usize,
        from: SocketAddr,
        nonce: u64,
        now: Instant,
    ) -> bool {
        let Some(i) = self.with_nonce(sock, from, |p| &p.nonces, nonce) else {
            self.rejected_responses += 1;
            self.last_reject = format!("path answer from {from}: no matching challenge");
            return false;
        };
        let p = &mut self.pairs[i];
        let mut sample = None;
        if let Some(at) = p
            .nonces
            .iter()
            .position(|n| *n == nonce)
            .and_then(|k| p.nonce_at.get(k).copied())
        {
            let rtt = now.saturating_duration_since(at).as_millis() as u32;
            p.srtt_ms = Some(p.srtt_ms.map_or(rtt, |s| (s * 7 + rtt) / 8));
            p.samples += 1;
            sample = Some((p.sock, p.remote, p.kind, rtt));
        }
        p.nonces.clear();
        p.nonce_at.clear();
        p.validated = true;
        p.probe_pending = false;
        let (s, r) = (p.sock, p.remote);
        if sample.is_some() {
            self.sample = sample;
        }
        self.on_verified(s, r, now);
        true
    }
    /// Marks a validated pair verified (tests and [`Self::on_path_response`]).
    fn on_verified(&mut self, sock: usize, from: SocketAddr, now: Instant) {
        if let Some(i) = self.find(sock, from) {
            let p = &mut self.pairs[i];
            p.state = PairState::Succeeded;
            p.verified_rx = Some(now);
            p.challenges = 0;
            self.had_direct = true;
            self.first_verified.get_or_insert(now);
            self.fail_reason.clear();
        }
    }

    fn best_prio(&self, now: Instant, alive: Duration) -> Option<u32> {
        self.best_alive(now, alive).map(|p| p.kind.prio())
    }

    fn best_alive(&self, now: Instant, alive: Duration) -> Option<&Pair> {
        self.pairs
            .iter()
            .filter(|p| {
                p.verified_rx
                    .is_some_and(|t| now.saturating_duration_since(t) < alive)
            })
            .max_by_key(|p| (p.kind.prio(), u32::MAX - p.rtt_ms.unwrap_or(999)))
    }

    /// The best verified, alive pair.
    pub fn best(&self, now: Instant) -> Option<(usize, SocketAddr, PairKind)> {
        self.best_alive(now, Duration::from_secs(1))
            .map(|p| (p.sock, p.remote, p.kind))
    }

    pub fn best_within(
        &self,
        now: Instant,
        alive: Duration,
    ) -> Option<(usize, SocketAddr, PairKind)> {
        self.best_alive(now, alive)
            .map(|p| (p.sock, p.remote, p.kind))
    }

    /// The best pair that answered a check (target before verification).
    pub fn best_succeeded(&self) -> Option<(usize, SocketAddr)> {
        self.pairs
            .iter()
            .filter(|p| p.state == PairState::Succeeded)
            .max_by_key(|p| p.kind.prio())
            .map(|p| (p.sock, p.remote))
    }

    pub fn next_wake(&self, now: Instant) -> Option<Duration> {
        if self.round_active(now) {
            return Some(FAST.min(Duration::from_millis(50)));
        }
        self.next_round.map(|t| t.saturating_duration_since(now))
    }

    /// Candidate pair table (`--p2p-diag`).
    pub fn table(&self, now: Instant) -> String {
        let mut s = format!(
            "{:<4} {:<46} {:<6} {:<10} {:>4} {:>6} {:<5} {:>3} {}\n",
            "sock", "remote", "kind", "state", "sent", "rtt", "valid", "chl", "verified"
        );
        for p in &self.pairs {
            s.push_str(&format!(
                "{:<4} {:<46} {:<6} {:<10} {:>4} {:>6} {:<5} {:>3} {}\n",
                if p.sock == V6_SOCK { "v6" } else { "v4" },
                p.remote.to_string(),
                p.kind.as_str(),
                format!("{:?}", p.state).to_lowercase(),
                p.sent,
                p.rtt_ms.map_or("-".into(), |r| format!("{r}ms")),
                if p.validated { "yes" } else { "no" },
                p.challenges,
                p.verified_rx.map_or("-".into(), |t| format!(
                    "{} ms ago",
                    now.saturating_duration_since(t).as_millis()
                ))
            ));
        }
        if self.rejected_acks + self.rejected_responses > 0 {
            s.push_str(&format!(
                "rejected: {} ACKs, {} path answers; last: {}\n",
                self.rejected_acks, self.rejected_responses, self.last_reject
            ));
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    fn agent(m: Mapping, v6: bool) -> (Agent, Instant) {
        let t = Instant::now();
        let local = LocalView {
            host_v4: Some("192.168.1.10".parse().unwrap()),
            lan_v4: Vec::new(),
            has_v6: v6,
            nat: NatSummary {
                mapping: m,
                ..NatSummary::default()
            },
            ..LocalView::default()
        };
        (Agent::new(local, t), t)
    }

    /// Bug 2026-10-28: both PCs behind one full-tunnel VPN whose exit is the
    /// relay server. The peer's srflx (= the server IP) is dropped, an srflx
    /// equal to ours (same NAT) becomes a hairpin pair probed only from
    /// round 2, a candidate equal to our own virtual adapter is dropped, and
    /// the LAN pair stays the best.
    #[test]
    fn same_nat_and_relay_ip_srflx_are_not_direct_paths() {
        let (mut g, t) = agent(Mapping::Independent, false);
        g.local.srflx_ip = Some("203.0.113.10".parse().unwrap());
        g.local.relay_ips = vec!["203.0.113.10".parse().unwrap()];
        g.local.own_v4 = vec!["172.18.0.1".parse().unwrap()];
        g.add_remote(&[
            a("172.18.0.1:64933"),
            a("203.0.113.10:57130"),
            a("192.168.1.157:64933"),
        ]);
        let kinds: Vec<_> = g.pairs().iter().map(|p| (p.remote, p.kind)).collect();
        assert_eq!(kinds, vec![(a("192.168.1.157:64933"), PairKind::Lan)]);
        // A source with the relay IP never becomes a pair.
        assert!(!g.on_check(MAIN_SOCK, a("203.0.113.10:40000"), t));
        // Same public IP, not the relay: hairpin, last resort.
        g.local.relay_ips.clear();
        g.add_remote(&[a("203.0.113.10:57130")]);
        assert_eq!(g.pairs()[1].kind, PairKind::Hairpin);
        let sent: Vec<SocketAddr> = (0..30)
            .flat_map(|i| g.poll(t + Duration::from_millis(100 * i), Duration::from_secs(1)))
            .map(|p| p.to)
            .collect();
        assert!(!sent.contains(&a("203.0.113.10:57130")), "not in round 0");
        assert!(sent.contains(&a("192.168.1.157:64933")));
        g.start_round(2, t + Duration::from_secs(10));
        let sent: Vec<SocketAddr> = (0..10)
            .flat_map(|i| {
                g.poll(
                    t + Duration::from_millis(10_000 + 100 * i),
                    Duration::from_secs(1),
                )
            })
            .map(|p| p.to)
            .collect();
        assert!(
            sent.contains(&a("203.0.113.10:57130")),
            "probed from round 2"
        );
    }

    #[test]
    fn challenge_answers_measure_the_pair_rtt() {
        let (mut g, t) = agent(Mapping::Independent, false);
        let r = a("192.168.1.20:5000");
        g.add_remote(&[r]);
        let _ = g.poll(t, Duration::from_secs(1));
        g.note_check(MAIN_SOCK, r, 1);
        assert!(g.on_ack(MAIN_SOCK, r, 1, t));
        let n = g.to_challenge(t, Duration::from_secs(1))[0].2;
        let t1 = t + Duration::from_millis(40);
        assert!(g.on_path_response(MAIN_SOCK, r, n, t1));
        assert_eq!(g.take_sample().map(|s| s.3), Some(40));
        assert!(
            g.measure(t1, Duration::from_secs(1), Duration::from_millis(500))
                .is_none()
        );
        let t2 = t1 + Duration::from_millis(500);
        let (_, _, n) = g
            .measure(t2, Duration::from_secs(1), Duration::from_millis(500))
            .expect("measure");
        assert!(g.on_path_response(MAIN_SOCK, r, n, t2 + Duration::from_millis(20)));
        assert_eq!(g.pair_rtt(MAIN_SOCK, r), Some(((40 * 7 + 20) / 8, 2)));
    }

    #[test]
    fn priorities_and_probe_cap() {
        let (mut g, t) = agent(Mapping::Independent, true);
        g.add_remote(&[
            a("203.0.113.5:4000"),
            a("192.168.1.20:5000"),
            a("10.82.0.7:5000"),
            a("[2a00:1450::1]:6000"),
            a("[fe80::1]:6000"),
        ]);
        let kinds: Vec<_> = g.pairs().iter().map(|p| p.kind).collect();
        assert_eq!(
            kinds,
            vec![
                PairKind::Srflx,
                PairKind::Lan,
                PairKind::Host,
                PairKind::Ipv6
            ]
        );
        // Round 0 lasts 3 s; each pair gets at most PROBES_PER_PAIR checks.
        let mut n = 0;
        for ms in (0..4000).step_by(10) {
            n += g
                .poll(t + Duration::from_millis(ms), Duration::from_secs(1))
                .len();
        }
        assert!(n <= 4 * PROBES_PER_PAIR as usize, "{n}");
        assert!(n >= 4 * 8, "{n}");
        // Failed round -> backoff.
        assert!(!g.fail_reason.is_empty());
        let later = t + Duration::from_secs(4);
        assert_eq!(g.round_due(later), None);
        assert_eq!(g.round_due(later + Duration::from_secs(6)), Some(1));
    }

    #[test]
    fn verified_pair_wins_and_loss_triggers_new_round() {
        let (mut g, t) = agent(Mapping::Independent, true);
        g.add_remote(&[a("203.0.113.5:4000"), a("[2a00:1450::1]:6000")]);
        let _ = g.poll(t, Duration::from_secs(1));
        let (v4, v6) = (a("203.0.113.5:4000"), a("[2a00:1450::1]:6000"));
        assert!(!g.on_ack(MAIN_SOCK, v4, 7, t), "unsolicited ACK");
        g.note_check(MAIN_SOCK, v4, 7);
        assert!(!g.on_ack(MAIN_SOCK, v4, 8, t), "wrong nonce");
        assert!(g.on_ack(MAIN_SOCK, v4, 7, t));
        assert!(!g.on_ack(MAIN_SOCK, v4, 7, t), "replayed ACK");
        assert_eq!(g.best(t), None, "ack alone is not enough");
        // Sealed traffic alone does not verify: a challenge must come back.
        g.on_sealed_rx(V6_SOCK, v6, t);
        assert_eq!(g.best(t), None);
        let ch = g.to_challenge(t, Duration::from_secs(1));
        for (s, r, n) in ch {
            assert!(!g.on_path_response(s, r, n ^ 1, t), "wrong nonce");
            assert!(g.on_path_response(s, r, n, t));
        }
        assert_eq!(g.best(t).unwrap().2, PairKind::Ipv6);
        // Both die: a new round is requested at once.
        let late = t + Duration::from_secs(10);
        let _ = g.poll(late, Duration::from_secs(1));
        assert_eq!(g.round_due(late), Some(1));
    }

    /// A slow peer answers an EARLIER challenge after a newer one was sent:
    /// still accepted (each nonce stays valid for a few rounds), while a
    /// nonce we never sent is not.
    #[test]
    fn late_answer_to_an_earlier_challenge_counts() {
        let (mut g, t) = agent(Mapping::Independent, true);
        let r = a("192.168.1.20:5000");
        g.add_remote(&[r]);
        let _ = g.poll(t, Duration::from_secs(1));
        g.note_check(MAIN_SOCK, r, 1);
        assert!(g.on_ack(MAIN_SOCK, r, 1, t));
        let first = g.to_challenge(t, Duration::from_secs(1))[0].2;
        let later = t + Duration::from_millis(350);
        let second = g.to_challenge(later, Duration::from_secs(1))[0].2;
        assert_ne!(first, second);
        assert!(!g.on_path_response(MAIN_SOCK, r, first ^ second ^ 1, later));
        assert!(
            g.on_path_response(MAIN_SOCK, r, first, later),
            "late answer"
        );
        assert_eq!(g.best(later).map(|b| b.1), Some(r));
        assert_eq!(g.rejected_responses, 1);
        assert!(g.table(later).contains("rejected"));
    }

    /// M1: a copied, decryptable packet sent from a spoofed address must not
    /// move the stream there; only the address that echoes OUR challenge does.
    #[test]
    fn spoofed_source_cannot_take_over_the_path() {
        let (mut g, t) = agent(Mapping::Independent, true);
        let legit = a("203.0.113.5:4000");
        let victim = a("198.51.100.9:53");
        g.add_remote(&[legit]);
        let _ = g.poll(t, Duration::from_secs(1));
        g.on_sealed_rx(MAIN_SOCK, victim, t);
        for _ in 0..50 {
            g.on_sealed_rx(MAIN_SOCK, victim, t);
        }
        assert_eq!(g.best(t), None, "never used before validation");
        assert_eq!(g.best_succeeded(), None, "not a send target either");
        // The challenge goes to the victim, who cannot answer it: after
        // CHALLENGES tries the pair fails.
        let mut sent = 0;
        for k in 0..40u64 {
            sent += g
                .to_challenge(t + Duration::from_millis(300 * k), Duration::from_secs(1))
                .iter()
                .filter(|c| c.1 == victim)
                .count();
        }
        assert!(sent <= CHALLENGES as usize, "{sent}");
        assert!(!g.on_path_response(MAIN_SOCK, victim, 0, t));
        assert_eq!(g.best(t), None);
    }

    #[test]
    fn both_symmetric_without_ipv6_stays_on_relay() {
        let (mut g, t) = agent(Mapping::Dependent, false);
        g.add_remote(&[a("203.0.113.5:4000")]);
        g.set_remote_nat(NatSummary {
            mapping: Mapping::Dependent,
            ..NatSummary::default()
        });
        assert!(g.impossible());
        assert_eq!(g.fail_reason, IMPOSSIBLE);
        assert_eq!(g.round_due(t + Duration::from_secs(600)), None);
        // With IPv6 on both sides it is possible again.
        let (mut g, _) = agent(Mapping::Dependent, true);
        g.add_remote(&[a("[2a00:1450::1]:6000")]);
        g.set_remote_nat(NatSummary {
            mapping: Mapping::Dependent,
            ..NatSummary::default()
        });
        assert!(!g.impossible());
    }

    #[test]
    fn peer_reflexive_from_unknown_source() {
        let (mut g, t) = agent(Mapping::Independent, false);
        assert!(g.on_check(MAIN_SOCK, a("198.51.100.9:7777"), t));
        assert_eq!(g.pairs()[0].kind, PairKind::PeerReflexive);
        assert_eq!(
            g.poll(t, Duration::from_secs(1)).len(),
            1,
            "triggered check"
        );
    }
}
