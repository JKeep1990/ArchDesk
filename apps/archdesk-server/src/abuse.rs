//! Anti-abuse for an open-registration server (audit A1/A2/A5/A8 follow-up).
//!
//! Registration stays open; abuse is contained instead of forbidden:
//! * **Registration caps** per hardware hint, source IP (IPv6: /64) and
//!   subnet (IPv4 /24, IPv6 /48), hourly and daily (fixed UTC windows).
//! * **Adaptive PoW**: `pow_bits` + extra bits that grow with recent
//!   registrations of the same key / subnet, with server-wide load and for
//!   unverified (no hint) or throttled sources; they relax as counts decay.
//! * **Owner quotas**: an owner is the hardware-hint cluster of a device
//!   (unverified devices: the device itself) plus its login subnet; relay
//!   sessions, relay Mbit/s share, relay lifetime and call memberships are
//!   capped per owner by reputation tier (`new` / `normal` / `trusted`, from
//!   device age and clean history).
//! * **Graduated scoring**: anomalies add points to keys (points to a whole
//!   subnet are divided by `net_score_divisor`, so one actor behind CGNAT does
//!   not ban the /24); points halve every `half_life_secs`. Over
//!   `throttle_score`: tighter caps, more PoW, `new` tier. Over `ban_score`: a
//!   temporary ban (doubles per repeat), persisted in redb.
//! * The hardware hint is a **soft signal**: a client can send any 32 bytes.
//!   It buys nothing by itself (a random hint is a fresh `new` owner); it
//!   only groups honest repeat registrations and lets the admin ban a machine.
//!
//! All tables are bounded; the hint is stored only as the salted hash the
//! client sent. The key table (`abuse.max_tracked_keys`) makes room by tiered
//! eviction (empty entries, old ban history, then low-score noise) and never
//! forgets current registration counters, recent devices or active bans; when
//! it is full of those, new registrations from unknown keys are refused
//! (fail closed). `GET /register` only reads it; the
//! difficulty it gave is remembered in a separate bounded map.

use std::collections::HashMap;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

use crate::alerts::{Alerts, Event, mask_ip};
use crate::config::{AbuseConfig, RelayConfig};
use crate::store::{Ban, Store};

pub type HwHash = [u8; 32];

/// Difficulties given by `GET /register` (separate from the key table, so a
/// flood of queries can only forget these, never counters / scores / bans).
const MAX_ADVERTISED: usize = 50_000;
/// A key table found full of live entries is not rescanned for this long.
const FULL_RESCAN: Duration = Duration::from_secs(1);
/// Retry-After of a registration refused because the key table is full.
const FULL_RETRY: Duration = Duration::from_secs(60);
/// At most one log line per this interval about a full key table.
const FULL_LOG_EVERY: Duration = Duration::from_secs(60);
/// Device -> owner facts of recently logged-in devices.
const MAX_DEVICES: usize = 50_000;
const MAX_BANS: usize = 100_000;
const DEVICES_PER_KEY: usize = 64;
/// PoW bits given in `GET /register` stay acceptable this long (one use).
const ADVERTISED_TTL: Duration = Duration::from_secs(300);
const HW_DEVICE_WINDOW: Duration = Duration::from_secs(24 * 3600);
const IP_DEVICE_WINDOW: Duration = Duration::from_secs(3600);
const DEVICE_TTL: Duration = Duration::from_secs(48 * 3600);
const GLOBAL_WINDOW_S: u64 = 600;

/// Something rules apply to: a hardware hint, an IP (IPv6: its /64) or a subnet.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Key {
    Hw(HwHash),
    Ip(IpAddr),
    /// Network address (masked) and prefix length.
    Net(IpAddr, u8),
}

fn mask(ip: IpAddr, prefix: u8) -> IpAddr {
    match ip {
        IpAddr::V4(a) => {
            let p = u32::from(prefix.min(32));
            let m = if p == 0 { 0 } else { u32::MAX << (32 - p) };
            IpAddr::V4(Ipv4Addr::from(u32::from(a) & m))
        }
        IpAddr::V6(a) => {
            let p = u32::from(prefix.min(128));
            let m = if p == 0 { 0 } else { u128::MAX << (128 - p) };
            IpAddr::V6(Ipv6Addr::from(u128::from(a) & m))
        }
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

impl Key {
    /// The IP key (IPv6 reduced to its /64, as the other limiters).
    pub fn ip(ip: IpAddr) -> Key {
        Key::Ip(crate::hub::ip_key(ip))
    }

    /// Registration / scoring subnet: IPv4 /24, IPv6 /48.
    pub fn subnet(ip: IpAddr) -> Key {
        let ip = crate::hub::ip_key(ip);
        match ip {
            IpAddr::V4(_) => Key::Net(mask(ip, 24), 24),
            IpAddr::V6(_) => Key::Net(mask(ip, 48), 48),
        }
    }

    /// Relay subnet cap: IPv4 /24, IPv6 /64.
    pub fn relay_net(ip: IpAddr) -> Key {
        let ip = crate::hub::ip_key(ip);
        match ip {
            IpAddr::V4(_) => Key::Net(mask(ip, 24), 24),
            IpAddr::V6(_) => Key::Ip(ip),
        }
    }

    /// Masked form for alerts (no full hint / IP).
    pub fn masked(&self) -> String {
        match self {
            Key::Hw(h) => format!("hw:{}…", hex(&h[..4])),
            Key::Ip(a) => format!("ip:{}", mask_ip(*a)),
            Key::Net(a, p) => format!("net:{}/{p}", mask_ip(*a)),
        }
    }

    fn hash64(&self) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.hash(&mut h);
        h.finish()
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Key::Hw(h) => write!(f, "hw:{}", hex(h)),
            Key::Ip(a) => write!(f, "ip:{a}"),
            Key::Net(a, p) => write!(f, "net:{a}/{p}"),
        }
    }
}

impl FromStr for Key {
    type Err = String;
    /// `hw:<64 hex>`, `ip:<address>` (IPv6 = its /64), `net:<address>/<prefix>`.
    fn from_str(s: &str) -> Result<Key, String> {
        let s = s.trim();
        let (kind, v) = s
            .split_once(':')
            .ok_or("expected hw:<64 hex>, ip:<address> or net:<address>/<prefix>")?;
        match kind.to_ascii_lowercase().as_str() {
            "hw" => {
                let v = v.trim();
                if v.len() != 64 || !v.is_ascii() {
                    return Err("hw: expected 64 hex digits".into());
                }
                let mut h = [0u8; 32];
                for (i, b) in h.iter_mut().enumerate() {
                    *b = u8::from_str_radix(&v[i * 2..i * 2 + 2], 16).map_err(|_| "hw: not hex")?;
                }
                Ok(Key::Hw(h))
            }
            "ip" => {
                let a: IpAddr = v.trim().parse().map_err(|e| format!("ip: {e}"))?;
                Ok(Key::ip(a))
            }
            "net" => {
                let (a, p) = v
                    .trim()
                    .split_once('/')
                    .ok_or("net: expected <address>/<prefix>")?;
                let a: IpAddr = a.parse().map_err(|e| format!("net: {e}"))?;
                let a = match a {
                    IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(a, IpAddr::V4),
                    a => a,
                };
                let p: u8 = p.parse().map_err(|_| "net: bad prefix")?;
                let max = if a.is_ipv4() { 32 } else { 128 };
                if p == 0 || p > max {
                    return Err(format!("net: prefix must be 1..={max}"));
                }
                Ok(Key::Net(mask(a, p), p))
            }
            _ => Err("expected hw:, ip: or net:".into()),
        }
    }
}

/// Reputation tier (index into the `[new, normal, trusted]` quota arrays).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    New = 0,
    Normal = 1,
    Trusted = 2,
}

impl Tier {
    pub fn name(self) -> &'static str {
        match self {
            Tier::New => "new",
            Tier::Normal => "normal",
            Tier::Trusted => "trusted",
        }
    }
}

/// A fixed counting window (hour / day index of unix time).
#[derive(Default, Clone, Copy)]
struct Window {
    idx: u64,
    n: u32,
}

impl Window {
    fn get(&self, idx: u64) -> u32 {
        if self.idx == idx { self.n } else { 0 }
    }
    fn add(&mut self, idx: u64) {
        if self.idx != idx {
            *self = Window { idx, n: 0 };
        }
        self.n = self.n.saturating_add(1);
    }
}

struct Entry {
    hour: Window,
    day: Window,
    /// Decayed new registrations (adaptive PoW) and anomaly score.
    recent: f64,
    score: f64,
    at: Instant,
    strikes: u32,
    /// Distinct devices seen recently (anomaly "many devices, few sources").
    devices: Vec<(u32, Instant)>,
    alerted_auth: bool,
}

impl Entry {
    fn new(now: Instant) -> Entry {
        Entry {
            hour: Window::default(),
            day: Window::default(),
            recent: 0.0,
            score: 0.0,
            at: now,
            strikes: 0,
            devices: Vec::new(),
            alerted_auth: false,
        }
    }

    fn decay(&mut self, now: Instant, half_life: f64) {
        let dt = now.saturating_duration_since(self.at).as_secs_f64();
        if dt > 0.0 {
            let f = 0.5f64.powf(dt / half_life);
            self.recent *= f;
            self.score *= f;
            self.at = now;
        }
    }

    /// Adds `id`; returns whether it was new and the distinct count.
    fn see_device(&mut self, id: u32, now: Instant, window: Duration) -> (bool, usize) {
        self.devices
            .retain(|(_, t)| now.saturating_duration_since(*t) < window);
        if let Some(d) = self.devices.iter_mut().find(|d| d.0 == id) {
            d.1 = now;
            return (false, self.devices.len());
        }
        if self.devices.len() >= DEVICES_PER_KEY {
            self.devices.remove(0);
        }
        self.devices.push((id, now));
        (true, self.devices.len())
    }

    /// Never evicted to make room: registration counters of the current
    /// hour / day (bounded by the PoW-paid registration caps). Device
    /// tracking is not: logins are free and hint / /64 are client-chosen.
    fn protected(&self, hour: u64, day: u64) -> bool {
        self.hour.get(hour) > 0 || self.day.get(day) > 0
    }

    /// Carries state of the current windows (after `decay`): counters,
    /// scores or recent devices (`sweep` keeps it).
    fn live(&self, hour: u64, day: u64) -> bool {
        self.score >= 0.05
            || self.recent >= 0.05
            || self.hour.get(hour) > 0
            || self.day.get(day) > 0
            || !self.devices.is_empty()
    }
}

struct Dev {
    hw: Option<HwHash>,
    created_ms: u64,
    ip: IpAddr,
    at: Instant,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BanRec {
    until: u64,
    strikes: u32,
    manual: bool,
    reason: String,
}

#[derive(Default)]
struct State {
    keys: HashMap<Key, Entry>,
    /// `GET /register` difficulty per IP key (one use within `ADVERTISED_TTL`).
    advertised: HashMap<Key, (u32, Instant)>,
    /// Last time the key table was found full of live entries.
    full_at: Option<Instant>,
    full_logged: Option<Instant>,
    devices: HashMap<u32, Dev>,
    bans: HashMap<Key, BanRec>,
    allow: HashMap<Key, String>,
    /// Prefix lengths used by subnet bans / allows (v4, v6) for lookups.
    prefixes: Vec<(bool, u8)>,
    /// Global new registrations: (10-min window index, current, previous).
    global: (u64, u32, u32),
    spike_alerted: u64,
}

/// Why a registration is refused.
#[derive(Debug, Clone, PartialEq)]
pub enum Refusal {
    Banned { retry: Duration },
    Capped { retry: Duration, why: &'static str },
}

/// The abuse facts of one device (from its last login).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Owner {
    pub device: u32,
    pub tier: Tier,
    /// Owner cluster id (hint cluster, or the device when unverified).
    pub owner: u64,
    /// Relay subnet id (IPv4 /24, IPv6 /64 of the login).
    pub net: u64,
    /// The owner, its IP or its subnet is banned.
    pub blocked: bool,
}

/// Counters for `/metrics` and the daily summary.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Snapshot {
    pub bans: usize,
    pub allow: usize,
    pub throttled: usize,
    pub tracked: usize,
    pub devices: usize,
}

pub struct Abuse {
    cfg: AbuseConfig,
    base_pow: u32,
    ip_hour_cap: u32,
    st: Mutex<State>,
    store: Option<Arc<Store>>,
    alerts: OnceLock<Alerts>,
    epoch: (Instant, u64),
    pub bans_applied: AtomicU64,
    pub registrations_capped: AtomicU64,
    pub registrations_banned: AtomicU64,
    pub pow_refused: AtomicU64,
    pub blocked_actions: AtomicU64,
    /// New registrations refused because the key table is full of live state.
    pub table_full_refused: AtomicU64,
    /// Score / fact updates for unknown keys not recorded (table full).
    pub table_full_skipped: AtomicU64,
    /// Ban deletions (unban, allowlist, expiry) the database refused: such a
    /// ban comes back at the next start. Shared with the persist closures.
    pub ban_delete_failed: Arc<AtomicU64>,
}

/// Owner cluster id: the hint cluster, or the device itself when unverified.
fn owner_id(device: u32, hw: Option<HwHash>) -> u64 {
    match hw {
        Some(h) => Key::Hw(h).hash64(),
        None => {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            ("device", device).hash(&mut h);
            h.finish()
        }
    }
}

/// 0 below ~1, then +1 per doubling (1 -> 1, 3 -> 2, 4..7 -> 3); rounded so
/// that a just-decayed count of 0.99 still counts as one.
fn log2bits(x: f64) -> u32 {
    if x < 0.5 {
        0
    } else {
        (x + 0.5).log2().floor() as u32 + 1
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Deletes a persisted ban. A failure is logged at error level with the
/// (masked) key and counted, never swallowed: the ban would silently come
/// back at the next start.
fn del_ban_logged(s: &Store, text: &str, masked: &str, failed: &AtomicU64) {
    if let Err(e) = s.del_ban(text) {
        failed.fetch_add(1, Ordering::Relaxed);
        tracing::error!(
            error = %e,
            key = masked,
            "abuse: ban not deleted from the database (it returns at the next start)"
        );
    }
}

/// Runs a store write off the async workers when inside a runtime.
fn persist(store: &Option<Arc<Store>>, f: impl FnOnce(&Store) + Send + 'static) {
    let Some(s) = store.clone() else { return };
    match tokio::runtime::Handle::try_current() {
        Ok(h) => {
            h.spawn_blocking(move || f(&s));
        }
        Err(_) => f(&s),
    }
}

fn evict_oldest<K: Clone + Eq + Hash, V>(
    map: &mut HashMap<K, V>,
    max: usize,
    at: impl Fn(&V) -> Instant,
) {
    if map.len() < max {
        return;
    }
    // Drop the oldest tenth in one pass (amortised).
    let mut times: Vec<Instant> = map.values().map(&at).collect();
    let k = (max / 10).max(1).min(times.len() - 1);
    let (_, cut, _) = times.select_nth_unstable(k);
    let cut = *cut;
    map.retain(|_, v| at(v) > cut);
}

impl Abuse {
    /// `ip_hour_cap` = `limits.register_per_ip_per_hour`.
    pub fn new(
        cfg: AbuseConfig,
        base_pow: u32,
        ip_hour_cap: u32,
        store: Option<Arc<Store>>,
    ) -> Abuse {
        Abuse {
            cfg,
            base_pow,
            ip_hour_cap,
            st: Mutex::new(State::default()),
            store,
            alerts: OnceLock::new(),
            epoch: (Instant::now(), unix_now()),
            bans_applied: AtomicU64::new(0),
            registrations_capped: AtomicU64::new(0),
            registrations_banned: AtomicU64::new(0),
            pow_refused: AtomicU64::new(0),
            blocked_actions: AtomicU64::new(0),
            table_full_refused: AtomicU64::new(0),
            table_full_skipped: AtomicU64::new(0),
            ban_delete_failed: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn set_alerts(&self, a: Alerts) {
        let _ = self.alerts.set(a);
    }

    fn alert(&self, ev: Event) {
        if let Some(a) = self.alerts.get() {
            a.send(ev);
        }
    }

    pub fn enabled(&self) -> bool {
        self.cfg.enabled
    }

    fn st(&self) -> MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn unix(&self, now: Instant) -> u64 {
        self.epoch.1 + now.saturating_duration_since(self.epoch.0).as_secs()
    }

    fn hl(&self) -> f64 {
        self.cfg.half_life_secs as f64
    }

    /// Loads persisted bans and the allowlist (start-up).
    pub fn load_persisted(&self) -> Result<(usize, usize), String> {
        let Some(s) = &self.store else {
            return Ok((0, 0));
        };
        let bans = s.list_bans().map_err(|e| e.to_string())?;
        let allow = s.list_allow().map_err(|e| e.to_string())?;
        let now = Instant::now();
        let mut st = self.st();
        for (k, b) in bans {
            if let Ok(key) = k.parse::<Key>() {
                st.keys
                    .entry(key)
                    .or_insert_with(|| Entry::new(now))
                    .strikes = b.strikes;
                st.bans.insert(
                    key,
                    BanRec {
                        until: b.until,
                        strikes: b.strikes,
                        manual: b.manual,
                        reason: b.reason,
                    },
                );
            }
        }
        for (k, n) in allow {
            if let Ok(key) = k.parse::<Key>() {
                st.allow.insert(key, n);
            }
        }
        Self::rebuild_prefixes(&mut st);
        Ok((st.bans.len(), st.allow.len()))
    }

    fn rebuild_prefixes(st: &mut State) {
        let mut p: Vec<(bool, u8)> = st
            .bans
            .keys()
            .chain(st.allow.keys())
            .filter_map(|k| match k {
                Key::Net(a, p) => Some((a.is_ipv4(), *p)),
                _ => None,
            })
            .collect();
        p.sort_unstable();
        p.dedup();
        st.prefixes = p;
    }

    /// Keys a request from (`ip`, `hw`) is judged by: exact keys plus every
    /// subnet prefix in use by bans / allows.
    fn lookup_keys(st: &State, ip: IpAddr, hw: Option<&HwHash>) -> Vec<Key> {
        let ip = crate::hub::ip_key(ip);
        let mut v = vec![Key::Ip(ip)];
        if let Some(h) = hw {
            v.push(Key::Hw(*h));
        }
        for (v4, p) in &st.prefixes {
            if *v4 == ip.is_ipv4() {
                v.push(Key::Net(mask(ip, *p), *p));
            }
        }
        v
    }

    fn allowed(st: &State, ip: IpAddr, hw: Option<&HwHash>) -> bool {
        Self::lookup_keys(st, ip, hw)
            .iter()
            .any(|k| st.allow.contains_key(k))
    }

    /// The active ban (seconds left; `u64::MAX` = permanent) matching the request.
    fn banned(st: &State, ip: IpAddr, hw: Option<&HwHash>, unix: u64) -> Option<u64> {
        Self::lookup_keys(st, ip, hw)
            .iter()
            .filter_map(|k| st.bans.get(k))
            .filter(|b| b.until == 0 || b.until > unix)
            .map(|b| {
                if b.until == 0 {
                    u64::MAX
                } else {
                    b.until - unix
                }
            })
            .max()
    }

    fn reg_keys(ip: IpAddr, hw: Option<&HwHash>) -> Vec<Key> {
        let mut v = vec![Key::ip(ip), Key::subnet(ip)];
        if let Some(h) = hw {
            v.push(Key::Hw(*h));
        }
        v
    }

    fn throttled(&self, st: &mut State, keys: &[Key], now: Instant) -> bool {
        let hl = self.hl();
        keys.iter().any(|k| {
            st.keys.get_mut(k).is_some_and(|e| {
                e.decay(now, hl);
                e.score >= f64::from(self.cfg.throttle_score)
            })
        })
    }

    fn global_rate(st: &mut State, unix: u64) -> f64 {
        let idx = unix / GLOBAL_WINDOW_S;
        if st.global.0 != idx {
            let prev = if st.global.0 + 1 == idx {
                st.global.1
            } else {
                0
            };
            st.global = (idx, 0, prev);
        }
        // Sliding estimate over the last 10 minutes.
        let frac = (unix % GLOBAL_WINDOW_S) as f64 / GLOBAL_WINDOW_S as f64;
        f64::from(st.global.2) * (1.0 - frac) + f64::from(st.global.1)
    }

    fn required(&self, st: &mut State, ip: IpAddr, hw: Option<&HwHash>, now: Instant) -> u32 {
        if !self.cfg.enabled || Self::allowed(st, ip, hw) {
            return self.base_pow;
        }
        let keys = Self::reg_keys(ip, hw);
        let hl = self.hl();
        let mut extra = u32::from(hw.is_none());
        let mut by_key = 0;
        for k in &keys {
            if let Some(e) = st.keys.get_mut(k) {
                e.decay(now, hl);
                let div = if matches!(k, Key::Net(..)) {
                    f64::from(self.cfg.net_score_divisor)
                } else {
                    1.0
                };
                by_key = by_key.max(log2bits(e.recent / div));
            }
        }
        extra += by_key;
        let g = Self::global_rate(st, self.unix(now));
        let lim = f64::from(self.cfg.global_registrations_per_10min);
        if lim > 0.0 && g >= lim {
            extra += log2bits(g / lim);
        }
        if self.throttled(st, &keys, now) {
            extra += 2;
        }
        self.base_pow + extra.min(self.cfg.pow_max_extra_bits)
    }

    /// `GET /api/v1/register`: the difficulty for this source (remembered
    /// for one POST within 5 minutes, so a concurrent registration does not
    /// invalidate work already being done). Only reads the key table (an
    /// unknown key counts as zero); the given value goes to the separate,
    /// bounded `advertised` map, whose overflow forgets only such values.
    pub fn pow_bits(&self, ip: IpAddr, hw: Option<&HwHash>, now: Instant) -> u32 {
        let mut st = self.st();
        let need = self.required(&mut st, ip, hw, now);
        if self.cfg.enabled {
            let k = Key::ip(ip);
            if !st.advertised.contains_key(&k) && st.advertised.len() >= MAX_ADVERTISED {
                st.advertised
                    .retain(|_, (_, t)| now.saturating_duration_since(*t) < ADVERTISED_TTL);
                evict_oldest(&mut st.advertised, MAX_ADVERTISED, |(_, t)| *t);
            }
            st.advertised.insert(k, (need, now));
        }
        need
    }

    /// POST check of the work; `Err(bits needed)` when too little.
    pub fn check_pow(
        &self,
        ip: IpAddr,
        hw: Option<&HwHash>,
        got: u32,
        now: Instant,
    ) -> Result<(), u32> {
        let mut st = self.st();
        let need = self.required(&mut st, ip, hw, now);
        if got >= need {
            return Ok(());
        }
        let k = Key::ip(ip);
        if let Some(&(bits, at)) = st.advertised.get(&k)
            && now.saturating_duration_since(at) < ADVERTISED_TTL
            && got >= bits
        {
            st.advertised.remove(&k);
            return Ok(());
        }
        self.pow_refused.fetch_add(1, Ordering::Relaxed);
        Err(need)
    }

    /// May this source register a *new* ID now?
    pub fn check_register(
        &self,
        ip: IpAddr,
        hw: Option<&HwHash>,
        now: Instant,
    ) -> Result<(), Refusal> {
        if !self.cfg.enabled {
            return Ok(());
        }
        let unix = self.unix(now);
        let mut st = self.st();
        if Self::allowed(&st, ip, hw) {
            return Ok(());
        }
        if let Some(left) = Self::banned(&st, ip, hw, unix) {
            self.registrations_banned.fetch_add(1, Ordering::Relaxed);
            return Err(Refusal::Banned {
                retry: Duration::from_secs(left.min(86_400)),
            });
        }
        let keys = Self::reg_keys(ip, hw);
        let throttled = self.throttled(&mut st, &keys, now);
        let cut = |n: u32, unverified: bool| {
            let mut n = n;
            if unverified {
                n = n.div_ceil(2);
            }
            if throttled {
                n = n.div_ceil(2);
            }
            n.max(1)
        };
        let c = &self.cfg;
        let (h, d) = (unix / 3600, unix / 86_400);
        let to_hour = Duration::from_secs(3600 - unix % 3600);
        let to_day = Duration::from_secs(86_400 - unix % 86_400);
        let get = |st: &State, k: &Key| {
            st.keys
                .get(k)
                .map_or((0, 0), |e| (e.hour.get(h), e.day.get(d)))
        };
        let unverified = hw.is_none();
        let (ih, id) = get(&st, &Key::ip(ip));
        let (nh, nd) = get(&st, &Key::subnet(ip));
        let mut checks = vec![
            (
                ih,
                cut(self.ip_hour_cap, unverified),
                to_hour,
                "per-IP hourly cap",
            ),
            (
                id,
                cut(c.register_per_ip_per_day, unverified),
                to_day,
                "per-IP daily cap",
            ),
            (
                nh,
                cut(c.register_per_net_per_hour, false),
                to_hour,
                "per-subnet hourly cap",
            ),
            (
                nd,
                cut(c.register_per_net_per_day, false),
                to_day,
                "per-subnet daily cap",
            ),
        ];
        if let Some(hw) = hw {
            let (hh, hd) = get(&st, &Key::Hw(*hw));
            checks.push((
                hh,
                cut(c.register_per_hw_per_hour, false),
                to_hour,
                "per-machine hourly cap",
            ));
            checks.push((
                hd,
                cut(c.register_per_hw_per_day, false),
                to_day,
                "per-machine daily cap",
            ));
        }
        for (n, cap, retry, why) in checks {
            if cap > 0 && n >= cap {
                self.registrations_capped.fetch_add(1, Ordering::Relaxed);
                return Err(Refusal::Capped { retry, why });
            }
        }
        // Fail closed: the counters of this registration must fit without
        // forgetting anyone's live state.
        let missing = keys.iter().filter(|k| !st.keys.contains_key(k)).count();
        if missing > 0 && !self.make_room(&mut st, missing, now) {
            self.table_full_refused.fetch_add(1, Ordering::Relaxed);
            self.log_full(&mut st, now, "new registration refused");
            return Err(Refusal::Capped {
                retry: FULL_RETRY,
                why: "abuse table full",
            });
        }
        Ok(())
    }

    /// Frees room for `need` new keys (plus a tenth of the table as slack,
    /// so scans are amortised) by tiered eviction: (1) entries without any
    /// state; (2) ban history (strikes) of keys without an active ban; (3)
    /// entries with only scores and / or device tracking (no counters, no
    /// active ban), lowest score + recent first; at equal score entries
    /// without devices first, then `Key::Ip` before subnet / hint keys.
    /// Never evicted: registration counters of the current hour / day and
    /// active bans; each counter needs a PoW-paid, capped registration, so
    /// filling the table with them is costly (logins are free and the hint /
    /// the /64 are attacker-chosen, so device tracking is not protected).
    /// False only when the table is full of protected entries.
    fn make_room(&self, st: &mut State, need: usize, now: Instant) -> bool {
        let max = self.cfg.max_tracked_keys.max(1);
        if st.keys.len() + need <= max {
            return true;
        }
        if st
            .full_at
            .is_some_and(|t| now.saturating_duration_since(t) < FULL_RESCAN)
        {
            return false;
        }
        let unix = self.unix(now);
        let (h, d) = (unix / 3600, unix / 86_400);
        let hl = self.hl();
        let target = (need + max / 10).min(max);
        let State { keys, bans, .. } = st;
        let banned = |k: &Key| bans.get(k).is_some_and(|b| b.until == 0 || b.until > unix);
        // Tier 1: nothing left in the entry.
        keys.retain(|k, e| {
            e.decay(now, hl);
            e.devices
                .retain(|(_, t)| now.saturating_duration_since(*t) < HW_DEVICE_WINDOW);
            e.live(h, d) || e.strikes > 0 || banned(k)
        });
        // Tier 2: ban history without an active ban.
        if max.saturating_sub(keys.len()) < target {
            keys.retain(|k, e| e.live(h, d) || banned(k));
        }
        // Tier 3: scores / device tracking, lowest score first; at equal
        // score no devices first, then IP keys first.
        let free = max.saturating_sub(keys.len());
        if free < target {
            let mut cand: Vec<(f64, bool, bool, Key)> = keys
                .iter()
                .filter(|(k, e)| !e.protected(h, d) && !banned(k))
                .map(|(k, e)| {
                    let aggregate = !matches!(k, Key::Ip(_));
                    (e.score + e.recent, !e.devices.is_empty(), aggregate, *k)
                })
                .collect();
            let m = (target - free).min(cand.len());
            if m > 0 {
                type Cand = (f64, bool, bool, Key);
                let order = |a: &Cand, b: &Cand| {
                    a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2))
                };
                if m < cand.len() {
                    cand.select_nth_unstable_by(m - 1, order);
                }
                for (_, _, _, k) in &cand[..m] {
                    keys.remove(k);
                }
            }
        }
        if keys.capacity() > 64 && keys.capacity() > keys.len() * 4 {
            keys.shrink_to_fit();
        }
        let ok = keys.len() + need <= max;
        // Full of protected entries: no further full scans for a moment, so
        // such a table cannot turn every request into an O(n) pass.
        st.full_at = (!ok).then_some(now);
        ok
    }

    fn log_full(&self, st: &mut State, now: Instant, what: &str) {
        if st
            .full_logged
            .is_some_and(|t| now.saturating_duration_since(t) < FULL_LOG_EVERY)
        {
            return;
        }
        st.full_logged = Some(now);
        tracing::warn!(
            tracked = st.keys.len(),
            max = self.cfg.max_tracked_keys,
            refused = self.table_full_refused.load(Ordering::Relaxed),
            skipped = self.table_full_skipped.load(Ordering::Relaxed),
            what,
            "abuse: key table full of live entries (fail closed)"
        );
    }

    /// The entry of `k`, created if there is room. `None`: the table is full
    /// of live state; the update is skipped (counted, logged), never made by
    /// evicting live state.
    fn entry<'a>(&self, st: &'a mut State, k: Key, now: Instant) -> Option<&'a mut Entry> {
        if !st.keys.contains_key(&k) && !self.make_room(st, 1, now) {
            self.table_full_skipped.fetch_add(1, Ordering::Relaxed);
            self.log_full(st, now, "update for an unknown key skipped");
            return None;
        }
        let hl = self.hl();
        let e = st.keys.entry(k).or_insert_with(|| Entry::new(now));
        e.decay(now, hl);
        Some(e)
    }

    /// A new ID was issued to (`ip`, `hw`).
    pub fn note_registered(&self, ip: IpAddr, hw: Option<&HwHash>, now: Instant) {
        if !self.cfg.enabled {
            return;
        }
        let unix = self.unix(now);
        let hl = self.hl();
        let mut st = self.st();
        for k in Self::reg_keys(ip, hw) {
            // The ID is issued: always counted. Room was checked by
            // `check_register`; concurrent registrations may overshoot the
            // bound by a few entries, never evict live ones.
            if !st.keys.contains_key(&k) {
                self.make_room(&mut st, 1, now);
            }
            let e = st.keys.entry(k).or_insert_with(|| Entry::new(now));
            e.decay(now, hl);
            e.hour.add(unix / 3600);
            e.day.add(unix / 86_400);
            e.recent += 1.0;
            self.add_points(&mut st, k, 1.0, "частые регистрации", None, now);
        }
        let g = Self::global_rate(&mut st, unix) + 1.0;
        st.global.1 = st.global.1.saturating_add(1);
        let lim = self.cfg.global_registrations_per_10min;
        if lim > 0 && g >= f64::from(lim) && st.spike_alerted != st.global.0 {
            st.spike_alerted = st.global.0;
            self.alert(Event::RegistrationSpike {
                per_10min: g as u32,
                limit: lim,
            });
        }
    }

    /// A new-ID registration was refused by a cap (registration burst).
    pub fn note_refused(&self, ip: IpAddr, hw: Option<&HwHash>, now: Instant) {
        if !self.cfg.enabled {
            return;
        }
        let mut st = self.st();
        for k in Self::reg_keys(ip, hw) {
            self.add_points(
                &mut st,
                k,
                3.0,
                "всплеск регистраций сверх лимита",
                None,
                now,
            );
        }
    }

    /// Records a successful login: owner facts and the "many devices on few
    /// sources" anomaly.
    pub fn note_login(
        &self,
        id: u32,
        hw: Option<HwHash>,
        created_ms: u64,
        ip: IpAddr,
        now: Instant,
    ) {
        if !self.cfg.enabled {
            return;
        }
        let mut st = self.st();
        if !st.devices.contains_key(&id) {
            evict_oldest(&mut st.devices, MAX_DEVICES, |d| d.at);
        }
        st.devices.insert(
            id,
            Dev {
                hw,
                created_ms,
                ip: crate::hub::ip_key(ip),
                at: now,
            },
        );
        if let Some(h) = hw {
            let k = Key::Hw(h);
            if let Some(e) = self.entry(&mut st, k, now) {
                let (new, n) = e.see_device(id, now, HW_DEVICE_WINDOW);
                if new && n > self.cfg.devices_per_hw as usize {
                    self.add_points(&mut st, k, 2.0, "много ID на одной машине", None, now);
                }
            }
        }
        let k = Key::ip(ip);
        if let Some(e) = self.entry(&mut st, k, now) {
            let (new, n) = e.see_device(id, now, IP_DEVICE_WINDOW);
            if new && n > self.cfg.devices_per_ip as usize {
                self.add_points(&mut st, k, 1.0, "много ID с одного адреса", None, now);
            }
        }
    }

    /// Bad login signature from `ip`: throttles the source, never bans it
    /// alone (CGNAT: a misconfigured neighbour must not lock others out).
    pub fn note_auth_failure(&self, ip: IpAddr, now: Instant) {
        if !self.cfg.enabled {
            return;
        }
        let mut st = self.st();
        let k = Key::ip(ip);
        let cap = f64::from(self.cfg.ban_score) - 1.0;
        self.add_points(&mut st, k, 0.5, "ошибки входа", Some(cap), now);
        if let Some(e) = st.keys.get_mut(&k) {
            let over = e.score >= f64::from(self.cfg.throttle_score);
            if over && !e.alerted_auth {
                e.alerted_auth = true;
                self.alert(Event::AuthFailures { source: k.masked() });
            } else if !over {
                e.alerted_auth = false;
            }
        }
    }

    /// The owner key of a device: its hint, else its login IP.
    fn owner_key(st: &State, device: u32) -> Option<Key> {
        let d = st.devices.get(&device)?;
        Some(d.hw.map_or(Key::Ip(d.ip), Key::Hw))
    }

    fn note_device(&self, device: u32, pts: f64, reason: &str, now: Instant) {
        if !self.cfg.enabled {
            return;
        }
        let mut st = self.st();
        let Some(k) = Self::owner_key(&st, device) else {
            return;
        };
        let ip = st.devices.get(&device).map(|d| d.ip);
        self.add_points(&mut st, k, pts, reason, None, now);
        if let Some(ip) = ip {
            self.add_points(&mut st, Key::subnet(ip), pts, reason, None, now);
        }
    }

    /// Wrong call code / half-open call attempt (call lockouts).
    pub fn note_call_failure(&self, device: u32, now: Instant) {
        self.note_device(device, 1.0, "неверные коды / сбои звонков", now);
    }

    /// A long relay session whose controller sends (almost) nothing.
    pub fn note_idle_relay(&self, device: u32, now: Instant) {
        self.note_device(device, 3.0, "долгий релей без ввода", now);
    }

    fn add_points(
        &self,
        st: &mut State,
        key: Key,
        pts: f64,
        reason: &str,
        cap: Option<f64>,
        now: Instant,
    ) {
        if st.allow.contains_key(&key) {
            return;
        }
        if let Key::Ip(a) = key
            && Self::allowed(st, a, None)
        {
            return;
        }
        let unix = self.unix(now);
        if st
            .bans
            .get(&key)
            .is_some_and(|b| b.until == 0 || b.until > unix)
        {
            return; // already banned: refusals do not pile up
        }
        let div = match key {
            Key::Net(..) => f64::from(self.cfg.net_score_divisor),
            _ => 1.0,
        };
        let Some(e) = self.entry(st, key, now) else {
            return;
        };
        e.score += pts / div;
        if let Some(c) = cap {
            e.score = e.score.min(c);
        }
        if e.score < f64::from(self.cfg.ban_score) {
            return;
        }
        e.strikes += 1;
        e.score = f64::from(self.cfg.throttle_score);
        let strikes = e.strikes;
        let secs = self
            .cfg
            .ban_secs
            .saturating_mul(1u64 << (strikes - 1).min(20))
            .min(self.cfg.ban_max_secs);
        self.ban_locked(st, key, secs, reason, false, strikes, now);
    }

    #[allow(clippy::too_many_arguments)]
    fn ban_locked(
        &self,
        st: &mut State,
        key: Key,
        secs: u64,
        reason: &str,
        manual: bool,
        strikes: u32,
        now: Instant,
    ) {
        let until = if secs == 0 { 0 } else { self.unix(now) + secs };
        if !st.bans.contains_key(&key) && st.bans.len() >= MAX_BANS {
            // Bounded: the ban ending first makes room (manual permanent ones stay).
            if let Some(k) = st
                .bans
                .iter()
                .filter(|(_, b)| b.until != 0)
                .min_by_key(|(_, b)| b.until)
                .map(|(k, _)| *k)
            {
                st.bans.remove(&k);
            }
        }
        let rec = BanRec {
            until,
            strikes,
            manual,
            reason: reason.chars().take(120).collect(),
        };
        st.bans.insert(key, rec.clone());
        if matches!(key, Key::Net(..)) {
            Self::rebuild_prefixes(st);
        }
        self.bans_applied.fetch_add(1, Ordering::Relaxed);
        tracing::warn!(key = %key.masked(), secs, manual, reason, "abuse: ban applied");
        let text = key.to_string();
        persist(&self.store, move |s| {
            let b = Ban {
                until: rec.until,
                strikes: rec.strikes,
                manual: rec.manual,
                reason: rec.reason,
            };
            if let Err(e) = s.put_ban(&text, &b) {
                tracing::error!(error = %e, "abuse: ban not persisted");
            }
        });
        self.alert(Event::Ban {
            key: key.masked(),
            secs,
            reason: reason.chars().take(120).collect(),
            manual,
        });
    }

    /// Admin ban (`secs` 0 = until unbanned).
    pub fn ban(&self, key: Key, secs: u64, reason: &str, now: Instant) {
        let mut st = self.st();
        let strikes = st.bans.get(&key).map_or(0, |b| b.strikes) + 1;
        self.ban_locked(&mut st, key, secs, reason, true, strikes, now);
    }

    pub fn unban(&self, key: Key) -> bool {
        let mut st = self.st();
        let had = st.bans.remove(&key).is_some();
        if let Some(e) = st.keys.get_mut(&key) {
            e.score = 0.0;
        }
        if matches!(key, Key::Net(..)) {
            Self::rebuild_prefixes(&mut st);
        }
        drop(st);
        let (text, masked) = (key.to_string(), key.masked());
        let failed = Arc::clone(&self.ban_delete_failed);
        persist(&self.store, move |s| {
            del_ban_logged(s, &text, &masked, &failed);
        });
        if had {
            self.alert(Event::Unban { key: key.masked() });
        }
        had
    }

    pub fn allow(&self, key: Key, note: &str) {
        let mut st = self.st();
        st.allow.insert(key, note.chars().take(120).collect());
        st.bans.remove(&key);
        Self::rebuild_prefixes(&mut st);
        drop(st);
        let (text, note, masked) = (key.to_string(), note.to_owned(), key.masked());
        let failed = Arc::clone(&self.ban_delete_failed);
        persist(&self.store, move |s| {
            let _ = s.put_allow(&text, &note);
            del_ban_logged(s, &text, &masked, &failed);
        });
    }

    pub fn unallow(&self, key: Key) -> bool {
        let mut st = self.st();
        let had = st.allow.remove(&key).is_some();
        Self::rebuild_prefixes(&mut st);
        drop(st);
        let text = key.to_string();
        persist(&self.store, move |s| {
            let _ = s.del_allow(&text);
        });
        had
    }

    /// Owner facts of a logged-in device (`None`: unknown device or abuse off,
    /// only the per-device limits apply).
    pub fn owner(&self, device: u32, now: Instant) -> Option<Owner> {
        if !self.cfg.enabled {
            return None;
        }
        let unix = self.unix(now);
        let mut st = self.st();
        let (hw, ip, created_ms) = {
            let d = st.devices.get_mut(&device)?;
            d.at = now;
            (d.hw, d.ip, d.created_ms)
        };
        let owner = owner_id(device, hw);
        let net = Key::relay_net(ip).hash64();
        let blocked = Self::banned(&st, ip, hw.as_ref(), unix).is_some();
        if Self::allowed(&st, ip, hw.as_ref()) {
            return Some(Owner {
                device,
                tier: Tier::Trusted,
                owner,
                net,
                blocked,
            });
        }
        let age_h = (unix * 1000).saturating_sub(created_ms) / 3_600_000;
        let mult = if hw.is_some() { 1 } else { 3 };
        let mut tier = if age_h >= self.cfg.trusted_after_days * 24 * mult {
            Tier::Trusted
        } else if age_h >= self.cfg.normal_after_hours * mult {
            Tier::Normal
        } else {
            Tier::New
        };
        let mut keys = vec![Key::Ip(ip), Key::subnet(ip)];
        if let Some(h) = hw {
            keys.push(Key::Hw(h));
        }
        if self.throttled(&mut st, &keys, now) {
            tier = Tier::New;
        } else if keys
            .iter()
            .any(|k| st.keys.get(k).is_some_and(|e| e.strikes > 0))
        {
            tier = tier.min(Tier::Normal);
        }
        Some(Owner {
            device,
            tier,
            owner,
            net,
            blocked,
        })
    }

    /// The relay quota of an owner on this server's own relay.
    pub fn relay_quota(&self, o: &Owner, relay: &RelayConfig) -> crate::relay::Quota {
        let t = o.tier as usize;
        let c = &self.cfg;
        let life = c.relay_session_secs[t];
        crate::relay::Quota {
            owner: o.owner,
            net: o.net,
            device: o.device,
            max_owner: c.relay_sessions_per_owner[t],
            max_net: c.relay_sessions_per_net,
            kbps: (u64::from(relay.total_mbps) * 1000 * u64::from(c.relay_mbps_share_pct[t]) / 100)
                .max(1) as u32,
            max_secs: match (relay.max_session_secs, life) {
                (0, l) => l,
                (m, 0) => m,
                (m, l) => m.min(l),
            },
        }
    }

    pub fn relay_sessions_cap(&self, o: &Owner) -> u32 {
        self.cfg.relay_sessions_per_owner[o.tier as usize]
    }

    pub fn calls_cap(&self, o: &Owner) -> u32 {
        self.cfg.calls_per_owner[o.tier as usize]
    }

    /// How many of `devices` belong to owner cluster `owner`.
    pub fn count_owned(&self, devices: &[u32], owner: u64) -> u32 {
        let st = self.st();
        devices
            .iter()
            .filter(|d| {
                st.devices
                    .get(d)
                    .is_some_and(|dev| owner_id(**d, dev.hw) == owner)
            })
            .count() as u32
    }

    /// Expired bans go (memory and database); idle entries are freed.
    pub fn sweep(&self, now: Instant) {
        let unix = self.unix(now);
        let hl = self.hl();
        let (h, d) = (unix / 3600, unix / 86_400);
        let mut st = self.st();
        let expired: Vec<Key> = st
            .bans
            .iter()
            .filter(|(_, b)| b.until != 0 && b.until <= unix)
            .map(|(k, _)| *k)
            .collect();
        for k in &expired {
            st.bans.remove(k);
        }
        if expired.iter().any(|k| matches!(k, Key::Net(..))) {
            Self::rebuild_prefixes(&mut st);
        }
        st.keys.retain(|_, e| {
            e.decay(now, hl);
            e.devices
                .retain(|(_, t)| now.saturating_duration_since(*t) < HW_DEVICE_WINDOW);
            e.live(h, d) || e.strikes > 0
        });
        st.advertised
            .retain(|_, (_, t)| now.saturating_duration_since(*t) < ADVERTISED_TTL);
        st.devices
            .retain(|_, dv| now.saturating_duration_since(dv.at) < DEVICE_TTL);
        drop(st);
        if !expired.is_empty() {
            let keys: Vec<(String, String)> = expired
                .iter()
                .map(|k| (k.to_string(), k.masked()))
                .collect();
            let failed = Arc::clone(&self.ban_delete_failed);
            persist(&self.store, move |s| {
                for (k, masked) in keys {
                    del_ban_logged(s, &k, &masked, &failed);
                }
            });
        }
    }

    pub fn snapshot(&self, now: Instant) -> Snapshot {
        let unix = self.unix(now);
        let st = self.st();
        Snapshot {
            bans: st
                .bans
                .values()
                .filter(|b| b.until == 0 || b.until > unix)
                .count(),
            allow: st.allow.len(),
            throttled: st
                .keys
                .values()
                .filter(|e| e.score >= f64::from(self.cfg.throttle_score))
                .count(),
            tracked: st.keys.len(),
            devices: st.devices.len(),
        }
    }

    /// Admin-local state (`abuse-state.txt` next to the database; full keys).
    pub fn state_text(&self, now: Instant) -> String {
        let unix = self.unix(now);
        let st = self.st();
        let mut bans: Vec<_> = st.bans.iter().collect();
        bans.sort_by_key(|(k, _)| **k);
        let mut out = format!("# archdesk abuse state at unix {unix}\n[bans]\n");
        for (k, b) in bans {
            let left = if b.until == 0 {
                "permanent".to_owned()
            } else {
                format!("{} s left", b.until.saturating_sub(unix))
            };
            out.push_str(&format!(
                "{k}  {left}  strikes={}  {}  {}\n",
                b.strikes,
                if b.manual { "manual" } else { "auto" },
                b.reason
            ));
        }
        out.push_str("[allowlist]\n");
        let mut allow: Vec<_> = st.allow.iter().collect();
        allow.sort_by_key(|(k, _)| **k);
        for (k, n) in allow {
            out.push_str(&format!("{k}  {n}\n"));
        }
        out.push_str("[top scores]\n");
        let mut top: Vec<_> = st
            .keys
            .iter()
            .filter(|(_, e)| e.score >= 1.0)
            .map(|(k, e)| (*k, e.score))
            .collect();
        top.sort_by(|a, b| b.1.total_cmp(&a.1));
        for (k, s) in top.into_iter().take(20) {
            out.push_str(&format!("{k}  score={s:.1}\n"));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> AbuseConfig {
        AbuseConfig::default()
    }

    fn ab(c: AbuseConfig) -> Abuse {
        Abuse::new(c, 20, 5, None)
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn keys_parse_print_and_mask() {
        let h = format!("hw:{}", "ab".repeat(32));
        let k: Key = h.parse().unwrap();
        assert_eq!(k.to_string(), h);
        assert_eq!(k.masked(), "hw:abababab…");
        let k: Key = "ip:2001:db8:1:2:3:4:5:6".parse().unwrap();
        assert_eq!(k.to_string(), "ip:2001:db8:1:2::", "IPv6 = its /64");
        let k: Key = "net:203.0.113.77/24".parse().unwrap();
        assert_eq!(k.to_string(), "net:203.0.113.0/24");
        assert_eq!(k.masked(), "net:203.0.113.x/24");
        for bad in [
            "hw:zz",
            "ip:1.2.3",
            "net:1.2.3.4",
            "net:1.2.3.4/33",
            "x:1",
            "nothing",
        ] {
            assert!(bad.parse::<Key>().is_err(), "{bad}");
        }
        assert_eq!(
            Key::subnet(ip("2001:db8:1:2::9")).to_string(),
            "net:2001:db8:1::/48"
        );
        assert_eq!(
            Key::relay_net(ip("2001:db8:1:2::9")).to_string(),
            "ip:2001:db8:1:2::"
        );
        assert_eq!(
            Key::relay_net(ip("198.51.100.9")).to_string(),
            "net:198.51.100.0/24"
        );
    }

    /// Caps per IP (hour, day), per hint and per subnet; unverified sources
    /// get half; another subnet is unaffected; the day cap resets.
    #[test]
    fn registration_caps_by_hw_ip_and_subnet() {
        let a = ab(AbuseConfig {
            register_per_hw_per_hour: 2,
            register_per_net_per_hour: 5,
            ..cfg()
        });
        let t0 = Instant::now();
        let hw = [1u8; 32];
        let src = ip("198.51.100.10");
        // Per hint: 2 per hour.
        for _ in 0..2 {
            a.check_register(src, Some(&hw), t0).unwrap();
            a.note_registered(src, Some(&hw), t0);
        }
        assert!(matches!(
            a.check_register(src, Some(&hw), t0),
            Err(Refusal::Capped {
                why: "per-machine hourly cap",
                ..
            })
        ));
        // Other hints on the same IP: the IP cap (5/h, unverified 3/h) applies.
        for i in 0..3u8 {
            let other = [10 + i; 32];
            a.check_register(src, Some(&other), t0).unwrap();
            a.note_registered(src, Some(&other), t0);
        }
        assert!(matches!(
            a.check_register(src, Some(&[3u8; 32]), t0),
            Err(Refusal::Capped {
                why: "per-IP hourly cap",
                ..
            })
        ));
        // Unverified (no hint) from a fresh IP: half the IP cap (3 of 5).
        let u = ip("198.51.102.20");
        for _ in 0..3 {
            a.check_register(u, None, t0).unwrap();
            a.note_registered(u, None, t0);
        }
        assert!(a.check_register(u, None, t0).is_err());
        // The /24 of `src` is at its 5: a third IP in it is refused, another /24 is not.
        assert!(matches!(
            a.check_register(ip("198.51.100.30"), Some(&[9u8; 32]), t0),
            Err(Refusal::Capped {
                why: "per-subnet hourly cap",
                ..
            })
        ));
        a.check_register(ip("198.51.101.30"), Some(&[9u8; 32]), t0)
            .unwrap();
        // An hour later the hourly caps are fresh again.
        let t1 = t0 + Duration::from_secs(3600);
        a.check_register(ip("198.51.100.30"), Some(&[9u8; 32]), t1)
            .unwrap();
    }

    /// PoW rises with repeated registrations from one source, for unverified
    /// clients and with global load, is capped, relaxes when quiet, and the
    /// advertised value is honoured once.
    #[test]
    fn adaptive_pow_rises_and_relaxes() {
        let a = ab(AbuseConfig {
            global_registrations_per_10min: 1000,
            ..cfg()
        });
        let t0 = Instant::now();
        let src = ip("203.0.113.5");
        let hw = [4u8; 32];
        assert_eq!(a.pow_bits(src, Some(&hw), t0), 20);
        assert_eq!(a.pow_bits(ip("203.0.113.6"), None, t0), 21, "unverified +1");
        for _ in 0..3 {
            a.note_registered(src, Some(&hw), t0);
        }
        let busy = a.pow_bits(src, Some(&hw), t0);
        assert_eq!(busy, 22, "3 recent registrations -> +2");
        // Work done at the advertised level is accepted once, even if the
        // difficulty rose meanwhile.
        a.note_registered(src, Some(&hw), t0);
        assert_eq!(a.check_pow(src, Some(&hw), 22, t0), Ok(()));
        assert_eq!(a.check_pow(src, Some(&hw), 22, t0), Err(23));
        // Capped at pow_max_extra_bits.
        for _ in 0..200 {
            a.note_registered(src, Some(&hw), t0);
        }
        assert_eq!(a.pow_bits(src, Some(&hw), t0), 26);
        // Quiet for a day: back to the base (the ban from the score aside).
        let later = t0 + Duration::from_secs(24 * 3600);
        a.sweep(later);
        assert!(a.pow_bits(src, Some(&hw), later) <= 21);
        // Global load: many registrations everywhere raise everyone's PoW.
        let g = ab(AbuseConfig {
            global_registrations_per_10min: 4,
            ..cfg()
        });
        for i in 0..8u8 {
            g.note_registered(ip(&format!("192.0.2.{i}")), Some(&[i; 32]), t0);
        }
        assert!(g.pow_bits(ip("198.51.100.99"), Some(&[99; 32]), t0) >= 22);
        // Disabled adaptation: fixed difficulty.
        let f = ab(AbuseConfig {
            pow_max_extra_bits: 0,
            ..cfg()
        });
        assert_eq!(f.pow_bits(src, None, t0), 20);
    }

    /// Graduated scoring: an IP that keeps hammering over the cap is
    /// throttled, then banned; its /24 is not (CGNAT neighbours keep
    /// registering); the ban expires; repeat bans last longer.
    #[test]
    fn scoring_bans_the_source_not_the_subnet_and_expires() {
        let a = ab(cfg());
        let t0 = Instant::now();
        let bad = ip("198.51.100.66");
        let mut banned_at = None;
        for i in 0..20 {
            if let Err(Refusal::Banned { .. }) = a.check_register(bad, None, t0) {
                banned_at = Some(i);
                break;
            }
            a.note_refused(bad, None, t0);
        }
        assert!(
            banned_at.is_some(),
            "banned after repeated over-cap attempts"
        );
        assert_eq!(a.snapshot(t0).bans, 1);
        // The neighbour in the same /24 is not banned.
        a.check_register(ip("198.51.100.67"), Some(&[5; 32]), t0)
            .unwrap();
        // Expiry after ban_secs.
        let later = t0 + Duration::from_secs(cfg().ban_secs + 1);
        a.sweep(later);
        assert_eq!(a.snapshot(later).bans, 0);
        assert!(!matches!(
            a.check_register(bad, None, later),
            Err(Refusal::Banned { .. })
        ));
        // Second strike: twice as long.
        for _ in 0..20 {
            a.note_refused(bad, None, later);
        }
        let st = a.st();
        let b = st.bans.get(&Key::ip(bad)).unwrap();
        assert_eq!(b.until - a.unix(later), cfg().ban_secs * 2);
        assert_eq!(b.strikes, 2);
    }

    /// Auth failures throttle but never ban; the allowlist is never scored;
    /// admin bans of a subnet hit every address in it; unban / unallow work.
    #[test]
    fn auth_failures_allowlist_and_admin_bans() {
        let a = ab(cfg());
        let t0 = Instant::now();
        let src = ip("192.0.2.50");
        for _ in 0..200 {
            a.note_auth_failure(src, t0);
        }
        assert_eq!(a.snapshot(t0).bans, 0, "auth failures alone never ban");
        assert_eq!(a.snapshot(t0).throttled, 1);
        let office = ip("203.0.113.10");
        a.allow("net:203.0.113.0/24".parse().unwrap(), "office");
        for _ in 0..50 {
            a.note_refused(office, None, t0);
        }
        a.check_register(office, None, t0).unwrap();
        assert!(a.unallow("net:203.0.113.0/24".parse().unwrap()));
        let net: Key = "net:198.18.0.0/16".parse().unwrap();
        a.ban(net, 0, "admin", t0);
        assert!(matches!(
            a.check_register(ip("198.18.77.1"), Some(&[1; 32]), t0),
            Err(Refusal::Banned { .. })
        ));
        a.sweep(t0 + Duration::from_secs(10 * 86_400));
        assert!(
            a.check_register(ip("198.18.77.1"), Some(&[1; 32]), t0)
                .is_err(),
            "permanent"
        );
        assert!(a.unban(net));
        a.check_register(ip("198.18.77.1"), Some(&[1; 32]), t0)
            .unwrap();
    }

    /// Tiers: new -> normal -> trusted with age (unverified 3x slower),
    /// throttled owners drop to `new`; quotas follow the tier; banned owners
    /// are blocked; unknown devices have no owner.
    #[test]
    fn tiers_grow_with_age_and_clean_history() {
        let a = ab(cfg());
        let t0 = Instant::now();
        let now_ms = a.unix(t0) * 1000;
        let hour = 3_600_000;
        let src = ip("198.51.100.1");
        a.note_login(1, Some([1; 32]), now_ms, src, t0);
        a.note_login(2, Some([2; 32]), now_ms - 25 * hour, src, t0);
        a.note_login(
            3,
            Some([3; 32]),
            now_ms - 31 * 24 * hour,
            ip("192.0.2.1"),
            t0,
        );
        a.note_login(4, None, now_ms - 25 * hour, ip("192.0.2.2"), t0);
        let tier = |id| a.owner(id, t0).unwrap().tier;
        assert_eq!(tier(1), Tier::New);
        assert_eq!(tier(2), Tier::Normal);
        assert_eq!(tier(3), Tier::Trusted);
        assert_eq!(tier(4), Tier::New, "unverified needs 3x the age");
        assert!(a.owner(99, t0).is_none());
        let relay = RelayConfig::default();
        let q = a.relay_quota(&a.owner(1, t0).unwrap(), &relay);
        assert_eq!((q.max_owner, q.kbps, q.max_secs), (2, 12_500, 4 * 3600));
        let q = a.relay_quota(&a.owner(3, t0).unwrap(), &relay);
        assert_eq!((q.max_owner, q.max_secs), (8, 12 * 3600));
        // Same hint = same owner; different hint = different owner.
        a.note_login(5, Some([3; 32]), now_ms, ip("192.0.2.9"), t0);
        assert_eq!(a.owner(5, t0).unwrap().owner, a.owner(3, t0).unwrap().owner);
        assert_ne!(a.owner(1, t0).unwrap().owner, a.owner(2, t0).unwrap().owner);
        // Bad call codes from device 3's machine: throttled -> new tier.
        for _ in 0..10 {
            a.note_call_failure(3, t0);
        }
        assert_eq!(tier(3), Tier::New);
        assert_eq!(tier(5), Tier::New, "the whole hint cluster");
        for _ in 0..10 {
            a.note_idle_relay(3, t0);
        }
        assert!(a.owner(5, t0).unwrap().blocked, "banned cluster");
        assert!(!a.owner(2, t0).unwrap().blocked);
    }

    /// Many IDs on one machine are scored; the tables stay bounded.
    #[test]
    fn many_devices_per_hint_and_bounded_tables() {
        let a = ab(cfg());
        let t0 = Instant::now();
        for id in 0..40u32 {
            a.note_login(id + 1, Some([7; 32]), 0, ip("198.51.100.200"), t0);
        }
        assert!(a.snapshot(t0).bans >= 1, "40 IDs on one hint");
        let mut big = HashMap::new();
        let base = Instant::now();
        for i in 0..1000u32 {
            evict_oldest(&mut big, 100, |t: &Instant| *t);
            big.insert(i, base + Duration::from_millis(u64::from(i)));
        }
        assert!(big.len() <= 100);
        assert!(big.contains_key(&999), "newest kept");
        // Device facts expire.
        a.sweep(t0 + DEVICE_TTL + Duration::from_secs(1));
        assert_eq!(a.snapshot(t0 + DEVICE_TTL).devices, 0);
    }

    /// Audit finding #1 (reproduction): a /48 at its hourly subnet cap must
    /// stay refused after a flood of difficulty queries from ~60 000 distinct
    /// /64s of another /48 (production table size, default config).
    #[test]
    fn get_flood_cannot_evict_capped_subnet() {
        let a = ab(cfg());
        let t0 = Instant::now();
        let capped = |i: u16| IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0xaaaa, i, 0, 0, 0, 1));
        let cap = cfg().register_per_net_per_hour;
        for i in 0..cap as u16 {
            let hw = [i as u8 + 1; 32];
            a.check_register(capped(i), Some(&hw), t0).unwrap();
            a.note_registered(capped(i), Some(&hw), t0);
        }
        let refused = |a: &Abuse| {
            matches!(
                a.check_register(capped(999), Some(&[0xee; 32]), t0),
                Err(Refusal::Capped {
                    why: "per-subnet hourly cap",
                    ..
                })
            )
        };
        assert!(refused(&a), "the /48 is at its hourly cap");
        for i in 0..60_000u32 {
            let src = IpAddr::V6(Ipv6Addr::new(
                0x2001,
                0xdb8,
                0xbbbb,
                (i & 0xffff) as u16,
                0,
                0,
                0,
                1,
            ));
            a.pow_bits(src, None, t0 + Duration::from_micros(u64::from(i) + 1));
        }
        assert!(refused(&a), "a GET flood must not reset the subnet cap");
    }

    /// Score-only entries are cheap to make (one failed login per /64): a
    /// flood of them must neither lock new users out nor push out a capped
    /// subnet's counters.
    #[test]
    fn auth_failure_flood_does_not_block_registration() {
        let max = 1_000;
        let c = AbuseConfig {
            max_tracked_keys: max,
            ..cfg()
        };
        let cap = c.register_per_net_per_hour;
        let a = ab(c);
        let t0 = Instant::now();
        let capped = |i: u16| IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0xaaaa, i, 0, 0, 0, 1));
        for i in 0..cap as u16 {
            let hw = [i as u8 + 1; 32];
            a.check_register(capped(i), Some(&hw), t0).unwrap();
            a.note_registered(capped(i), Some(&hw), t0);
        }
        let subnet_refused = |a: &Abuse| {
            matches!(
                a.check_register(capped(999), Some(&[0xee; 32]), t0),
                Err(Refusal::Capped {
                    why: "per-subnet hourly cap",
                    ..
                })
            )
        };
        assert!(subnet_refused(&a));
        for i in 0..(3 * max as u32) {
            let src = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0xcccc, i as u16, 0, 0, 0, 1));
            a.note_auth_failure(src, t0);
        }
        assert!(a.snapshot(t0).tracked <= max, "bounded");
        let fresh = ip("192.0.2.150");
        a.check_register(fresh, Some(&[0x77; 32]), t0)
            .expect("a fresh source still registers");
        a.note_registered(fresh, Some(&[0x77; 32]), t0);
        assert!(subnet_refused(&a), "the capped subnet keeps its counters");
        assert_eq!(a.table_full_refused.load(Ordering::Relaxed), 0);
    }

    /// Logins are free and the hint / /64 are client-chosen: one device
    /// logging in again and again with fresh hints and /64s must neither lock
    /// new users out nor push out a capped subnet's counters.
    #[test]
    fn login_flood_with_fresh_hints_does_not_block_registration() {
        let max = 1_000;
        let c = AbuseConfig {
            max_tracked_keys: max,
            ..cfg()
        };
        let cap = c.register_per_net_per_hour;
        let a = ab(c);
        let t0 = Instant::now();
        let capped = |i: u16| IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0xaaaa, i, 0, 0, 0, 1));
        for i in 0..cap as u16 {
            let hw = [i as u8 + 1; 32];
            a.check_register(capped(i), Some(&hw), t0).unwrap();
            a.note_registered(capped(i), Some(&hw), t0);
        }
        let subnet_refused = |a: &Abuse| {
            matches!(
                a.check_register(capped(999), Some(&[0xee; 32]), t0),
                Err(Refusal::Capped {
                    why: "per-subnet hourly cap",
                    ..
                })
            )
        };
        assert!(subnet_refused(&a));
        let created_ms = a.unix(t0) * 1000;
        for i in 0..(3 * max as u32) {
            let mut hw = [0x40u8; 32];
            hw[..4].copy_from_slice(&i.to_le_bytes());
            let src = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0xeeee, i as u16, 0, 0, 0, 1));
            a.note_login(4242, Some(hw), created_ms, src, t0);
        }
        assert!(a.snapshot(t0).tracked <= max, "bounded");
        let fresh = ip("192.0.2.160");
        a.check_register(fresh, Some(&[0x78; 32]), t0)
            .expect("a fresh source still registers");
        a.note_registered(fresh, Some(&[0x78; 32]), t0);
        assert!(subnet_refused(&a), "the capped subnet keeps its counters");
        assert_eq!(a.table_full_refused.load(Ordering::Relaxed), 0);
    }

    /// Eviction takes low-score noise first: a throttled source survives a
    /// flood of single-failure entries.
    #[test]
    fn high_score_key_survives_noise_eviction() {
        let max = 1_000;
        let a = ab(AbuseConfig {
            max_tracked_keys: max,
            ..cfg()
        });
        let t0 = Instant::now();
        let bad = ip("198.51.100.99");
        for _ in 0..30 {
            a.note_auth_failure(bad, t0);
        }
        let score = |a: &Abuse| a.st().keys.get(&Key::ip(bad)).map(|e| e.score);
        assert!(score(&a).unwrap() >= f64::from(cfg().throttle_score));
        for i in 0..(5 * max as u32) {
            let src = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0xdddd, i as u16, 0, 0, 0, 1));
            a.note_auth_failure(src, t0 + Duration::from_millis(u64::from(i)));
        }
        assert!(a.snapshot(t0).tracked <= max, "bounded");
        assert!(
            score(&a).is_some_and(|s| s >= f64::from(cfg().throttle_score)),
            "the high-score key was evicted"
        );
        assert_eq!(a.snapshot(t0).throttled, 1);
    }

    /// Difficulty queries only read the key table: no entries, however many
    /// sources ask; the value given is still honoured once by the POST.
    #[test]
    fn get_does_not_grow_abuse_table() {
        let a = ab(AbuseConfig {
            max_tracked_keys: 1_000,
            ..cfg()
        });
        let t0 = Instant::now();
        for i in 0..5_000u32 {
            let src = IpAddr::V6(Ipv6Addr::new(
                0x2001,
                0xdb8,
                (i >> 16) as u16,
                (i & 0xffff) as u16,
                0,
                0,
                0,
                1,
            ));
            assert_eq!(a.pow_bits(src, None, t0), 21);
        }
        assert_eq!(a.snapshot(t0).tracked, 0, "GET created anti-abuse entries");
        assert!(a.st().advertised.len() <= MAX_ADVERTISED);
        // The remembered difficulty still works (one use).
        let src = ip("198.51.100.44");
        let hw = [8u8; 32];
        let bits = a.pow_bits(src, Some(&hw), t0);
        for _ in 0..3 {
            a.note_registered(src, Some(&hw), t0);
        }
        assert_eq!(a.check_pow(src, Some(&hw), bits, t0), Ok(()));
        assert!(a.check_pow(src, Some(&hw), bits, t0).is_err());
    }

    /// A key table full of live entries is not made room in by forgetting
    /// them: capped subnets stay capped, new registrations from unknown keys
    /// are refused (counted), memory stays bounded; once the entries expire
    /// registrations work again.
    #[test]
    fn full_abuse_table_fails_closed_and_keeps_live_state() {
        let max = 200;
        let c = AbuseConfig {
            max_tracked_keys: max,
            ..cfg()
        };
        let cap = c.register_per_net_per_hour;
        let a = ab(c);
        let t0 = Instant::now();
        let capped = |i: u16| IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0xaaaa, i, 0, 0, 0, 1));
        for i in 0..cap as u16 {
            let hw = [i as u8 + 1; 32];
            a.check_register(capped(i), Some(&hw), t0).unwrap();
            a.note_registered(capped(i), Some(&hw), t0);
        }
        let subnet_refused = |a: &Abuse, t: Instant| {
            matches!(
                a.check_register(capped(999), Some(&[0xee; 32]), t),
                Err(Refusal::Capped {
                    why: "per-subnet hourly cap",
                    ..
                })
            )
        };
        assert!(subnet_refused(&a, t0));
        // Fill the table with live entries (real registrations, one per /24).
        let other = |i: u32| IpAddr::V4(Ipv4Addr::new(10, (i >> 8) as u8, i as u8, 1));
        let mut full_at = None;
        for i in 0..(max as u32) {
            match a.check_register(other(i), None, t0) {
                Ok(()) => a.note_registered(other(i), None, t0),
                Err(Refusal::Capped {
                    why: "abuse table full",
                    retry,
                }) => {
                    assert!(retry > Duration::ZERO);
                    full_at = Some(i);
                    break;
                }
                Err(e) => panic!("unexpected {e:?}"),
            }
        }
        assert!(full_at.is_some(), "the table filled up");
        assert!(a.table_full_refused.load(Ordering::Relaxed) >= 1);
        assert!(a.snapshot(t0).tracked <= max, "bounded");
        // Live state survived: the capped /48 is still refused, and scoring an
        // unknown key is skipped (counted), not done by evicting someone.
        assert!(subnet_refused(&a, t0));
        a.note_refused(ip("192.0.2.200"), None, t0);
        assert!(a.table_full_skipped.load(Ordering::Relaxed) >= 1);
        assert!(subnet_refused(&a, t0));
        // Two days later every entry has expired: room again.
        let later = t0 + Duration::from_secs(2 * 86_400 + 1);
        a.check_register(ip("192.0.2.201"), None, later).unwrap();
        a.note_registered(ip("192.0.2.201"), None, later);
        assert!(a.snapshot(later).tracked <= max);
    }

    /// The admin state text lists bans and the allowlist with full keys.
    #[test]
    fn state_text_lists_everything() {
        let a = ab(cfg());
        let t0 = Instant::now();
        a.ban("ip:192.0.2.7".parse().unwrap(), 600, "spam", t0);
        a.allow(
            format!("hw:{}", "0c".repeat(32)).parse().unwrap(),
            "owner pc",
        );
        let s = a.state_text(t0);
        assert!(
            s.contains("ip:192.0.2.7  600 s left  strikes=1  manual  spam"),
            "{s}"
        );
        assert!(
            s.contains(&format!("hw:{}  owner pc", "0c".repeat(32))),
            "{s}"
        );
    }
}
