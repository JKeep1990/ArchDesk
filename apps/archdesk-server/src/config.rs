//! `archdesk-server.toml` + environment overrides (ARCHITECTURE §7 "Конфиг").

use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ServerConfig {
    /// HTTP/WS listener behind nginx (`location /archdesk/ -> 127.0.0.1:8950`).
    pub listen: SocketAddr,
    /// Must be set explicitly to listen on a non-loopback address: the
    /// public entry point is nginx, the server itself stays on 127.0.0.1.
    pub allow_non_loopback: bool,
    /// Tokio worker threads (the shared host gets `CPUQuota=100%`).
    pub worker_threads: usize,
    /// Hard cap on simultaneously open TCP connections (excess waits in the backlog).
    pub max_connections: usize,
    /// Per-request processing timeout for plain HTTP endpoints.
    pub request_timeout_secs: u64,
    /// Request body limit (matches nginx `client_max_body_size 64k`).
    pub max_body_bytes: usize,
    /// How long in-flight connections may finish after SIGTERM.
    pub shutdown_grace_secs: u64,
    /// error | warn | info | debug | trace
    pub log_level: String,
    /// Device database (redb file). Its directory must be writable.
    pub database: PathBuf,
    /// Prometheus `/metrics` listener, loopback only; empty string disables it.
    pub admin_listen: String,
    /// Trust `X-Real-IP` / `X-Forwarded-For` from the local nginx: only from
    /// a loopback peer whose request carries `X-ArchDesk-Proxy` equal to the
    /// secret in `proxy_secret_file` (audit finding #2: any other local
    /// process could otherwise pick its client IP). Needs that file.
    pub trust_proxy_headers: bool,
    /// File holding only the secret nginx sends in `X-ArchDesk-Proxy`
    /// (>= 32 visible ASCII characters, 0640 root:archdesk). Never logged.
    pub proxy_secret_file: String,
    /// Registration proof-of-work difficulty (leading zero bits of SHA-256, ~1 s at 20-22).
    pub pow_bits: u32,
    /// `open` (anyone may register a new ID, rate-limited) or `closed` (only
    /// keys already in the database get their ID back; new devices are added
    /// by the admin with `--admin-add-device`). A private server should be closed.
    pub registration: String,
    /// Client heartbeat interval announced in `Welcome` (ARCHITECTURE §4.5: 25 s).
    pub heartbeat_secs: u64,
    /// A WS connection with no incoming message for this long is closed (2 missed heartbeats + slack).
    pub idle_timeout_secs: u64,
    /// Time allowed for Hello/Challenge/Auth after the WS upgrade.
    pub auth_timeout_secs: u64,
    /// How long a resume token and the "away" mailbox survive a dropped connection (M4N: 30-60 s).
    pub resume_ttl_secs: u64,
    /// A connect request without ConnectAnswer/Reject is dropped after this time.
    pub pending_session_ttl_secs: u64,
    /// Upper bound on the lifetime of a routed session in the signaling table.
    pub session_ttl_secs: u64,
    pub limits: Limits,
    pub relay: RelayConfig,
    /// `primary` (directory + signaling + its own relay, the default) or
    /// `relay` (relay-only node: UDP relay + probe ports, no database, no
    /// HTTP/WebSocket; `--relay-only` sets it too).
    pub role: String,
    /// This server's relay-node identity (`[node]`).
    pub node: NodeConfig,
    /// Primary only: the other relay nodes it hands out (`[[nodes]]`).
    pub nodes: Vec<RemoteNode>,
    /// Primary with `[[nodes]]`: load-probe period of every node (one retry
    /// within the cycle before a miss counts).
    pub node_probe_secs: u64,
    /// A node is down (alert, dropped from new sessions) only after missed
    /// probe cycles covering this long; the directory keeps a node whose
    /// last answer is younger than this.
    pub node_down_after_secs: u64,
    /// Anti-abuse: registration caps, adaptive PoW, owner quotas, scoring and bans.
    pub abuse: AbuseConfig,
    /// Telegram alerts (primary and relay nodes).
    pub alerts: AlertsConfig,
}

/// `[abuse]`: registration stays open; abuse is contained by limits keyed by
/// hardware hint, IP, IPv4 /24 and IPv6 /64 (+ /48), adaptive PoW, per-owner
/// relay / call quotas by reputation tier, graduated scoring and temporary
/// bans. Tier arrays are `[new, normal, trusted]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AbuseConfig {
    /// Master switch (false = only the classic `[limits]` apply).
    pub enabled: bool,
    /// New IDs per hardware hint.
    pub register_per_hw_per_hour: u32,
    pub register_per_hw_per_day: u32,
    /// New IDs per source IP (IPv6: per /64); the hourly cap is
    /// `limits.register_per_ip_per_hour`.
    pub register_per_ip_per_day: u32,
    /// New IDs per IPv4 /24 and per IPv6 /48 (shared by CGNAT users: generous).
    pub register_per_net_per_hour: u32,
    pub register_per_net_per_day: u32,
    /// Extra PoW bits at most on top of `pow_bits` (0 = fixed difficulty).
    pub pow_max_extra_bits: u32,
    /// Server-wide new IDs per 10 minutes before PoW rises (+1 bit per doubling)
    /// and a "registration spike" alert is sent.
    pub global_registrations_per_10min: u32,
    /// Device age (hours) for the `normal` and `trusted` tiers (devices
    /// without a hardware hint need 3x as long).
    pub normal_after_hours: u64,
    pub trusted_after_days: u64,
    /// Concurrent relay sessions per owner (hint cluster; unverified: the device).
    pub relay_sessions_per_owner: [u32; 3],
    /// Concurrent relay sessions per IPv4 /24 or IPv6 /64 (all owners there).
    pub relay_sessions_per_net: u32,
    /// Share of `relay.total_mbps` one owner may use (percent, own relay).
    pub relay_mbps_share_pct: [u32; 3],
    /// Hard lifetime of one relay allocation per tier (seconds, own relay;
    /// never longer than `relay.max_session_secs`).
    pub relay_session_secs: [u64; 3],
    /// Simultaneous call memberships per owner.
    pub calls_per_owner: [u32; 3],
    /// Score at which an owner / source is throttled (+2 PoW bits, halved
    /// caps, `new` tier) and temporarily banned. Points halve every `half_life_secs`.
    pub throttle_score: u32,
    pub ban_score: u32,
    pub half_life_secs: u64,
    /// Points given to a whole subnet are divided by this (CGNAT: one bad
    /// actor must not ban a /24).
    pub net_score_divisor: u32,
    /// First automatic ban; doubles per repeated ban up to `ban_max_secs`.
    pub ban_secs: u64,
    pub ban_max_secs: u64,
    /// Distinct devices per hardware hint (24 h) / per IP (1 h) before scoring.
    pub devices_per_hw: u32,
    pub devices_per_ip: u32,
    /// A relay allocation this old whose controller sent (almost) nothing in
    /// the last 10 minutes is "long, no input" (scored); 0 disables.
    pub idle_relay_secs: u64,
    /// Keys (IPs, subnets, hints) with counters / scores held in memory.
    /// Entries with live state are never evicted to make room; when the
    /// table is full of them, new registrations from unknown keys are
    /// refused (429) until entries expire.
    pub max_tracked_keys: usize,
}

impl Default for AbuseConfig {
    fn default() -> Self {
        AbuseConfig {
            enabled: true,
            register_per_hw_per_hour: 3,
            register_per_hw_per_day: 10,
            register_per_ip_per_day: 20,
            register_per_net_per_hour: 30,
            register_per_net_per_day: 120,
            pow_max_extra_bits: 6,
            global_registrations_per_10min: 60,
            normal_after_hours: 24,
            trusted_after_days: 30,
            relay_sessions_per_owner: [2, 4, 8],
            relay_sessions_per_net: 24,
            relay_mbps_share_pct: [25, 50, 75],
            relay_session_secs: [4 * 3600, 12 * 3600, 12 * 3600],
            calls_per_owner: [2, 4, 8],
            throttle_score: 10,
            ban_score: 20,
            half_life_secs: 3600,
            net_score_divisor: 4,
            ban_secs: 3600,
            ban_max_secs: 7 * 24 * 3600,
            devices_per_hw: 5,
            devices_per_ip: 64,
            idle_relay_secs: 4 * 3600,
            max_tracked_keys: 50_000,
        }
    }
}

/// `[alerts]`: Telegram notifications. Disabled while `telegram_chat_id` is
/// empty. The bot token lives in its own file (0600/0640), never in this config.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AlertsConfig {
    pub telegram_chat_id: String,
    /// Path of a file holding only the bot token.
    pub telegram_bot_token_file: String,
    /// Bot API base; `https://` goes through the system `curl` (TLS verified
    /// by curl's CA store), `http://` is allowed for a loopback proxy / tests.
    pub api_base: String,
    /// Messages per minute at most (the rest is folded into a digest).
    pub max_per_min: u32,
    /// Repeats of the same event within this window are counted, not sent.
    pub dedup_secs: u64,
    /// UTC hour of the daily summary; 24 disables it.
    pub daily_summary_hour_utc: u32,
    /// Label in the messages ("" = node name / role).
    pub label: String,
    /// A relay node still down is reported again this often (0 = once).
    pub node_realert_secs: u64,
    /// No new "node down" this soon after its "up again" (flapping).
    pub node_flap_cooldown_secs: u64,
}

impl Default for AlertsConfig {
    fn default() -> Self {
        AlertsConfig {
            telegram_chat_id: String::new(),
            telegram_bot_token_file: String::new(),
            api_base: "https://api.telegram.org".into(),
            max_per_min: 6,
            dedup_secs: 600,
            daily_summary_hour_utc: 6,
            label: String::new(),
            node_realert_secs: 1800,
            node_flap_cooldown_secs: 600,
        }
    }
}

impl AlertsConfig {
    pub fn enabled(&self) -> bool {
        !self.telegram_chat_id.trim().is_empty()
    }
}

/// This server as a relay node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NodeConfig {
    /// Node id (the primary's own relay is 0).
    pub id: u16,
    /// Short label shown to users ("NL", "RU").
    pub name: String,
    pub region: String,
    /// Relay-only node: accepted ticket keys, `"<key id>:<hex secret>"`.
    /// Several entries = rotation; remove one to revoke it.
    pub secrets: Vec<String>,
}

impl Default for NodeConfig {
    fn default() -> Self {
        NodeConfig {
            id: 0,
            name: "main".into(),
            region: String::new(),
            secrets: Vec::new(),
        }
    }
}

impl NodeConfig {
    /// Parsed `(key id, secret)` list; malformed entries are an error.
    pub fn keys(&self) -> Result<Vec<(u8, Vec<u8>)>, String> {
        self.secrets
            .iter()
            .map(|s| {
                let (k, v) = s
                    .split_once(':')
                    .ok_or_else(|| "node.secrets: expected \"<key id>:<hex>\"".to_string())?;
                let k: u8 = k.trim().parse().map_err(|_| "node.secrets: bad key id")?;
                let v = archdesk_proto::nodes::parse_secret(v)
                    .ok_or("node.secrets: secret must be >= 16 bytes of hex")?;
                Ok((k, v))
            })
            .collect()
    }
}

/// A relay-only node the primary allocates on.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RemoteNode {
    pub id: u16,
    pub name: String,
    pub region: String,
    /// "ip:port" of its relay / probe socket (8953).
    pub udp_addr: String,
    /// Second binding port (8954), "" if not open.
    pub probe_addr: String,
    pub max_sessions: u32,
    pub total_mbps: u32,
    /// Per-session budget announced to clients.
    pub session_mbps: u32,
    /// Key the primary signs tickets with (must be in the node's `secrets`).
    pub key_id: u8,
    pub secret: String,
    /// 1.11: per-sender call cap on that node (kbit/s); 0 = no calls there.
    pub call_kbps: u32,
}

impl Default for RemoteNode {
    fn default() -> Self {
        RemoteNode {
            id: 1,
            name: String::new(),
            region: String::new(),
            udp_addr: String::new(),
            probe_addr: String::new(),
            max_sessions: 4,
            total_mbps: 20,
            session_mbps: 8,
            key_id: 1,
            secret: String::new(),
            call_kbps: 1000,
        }
    }
}

/// UDP rendezvous/relay on 8953 and the WebSocket relay `/relay/<token>` (ARCHITECTURE §4.2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RelayConfig {
    /// UDP socket for probes (srflx) and relaying; "" disables UDP (the WS relay still works).
    pub udp_listen: String,
    /// Address clients should send UDP to ("ip:port"); "" = the signaling host name, port 8953.
    pub public_addr: String,
    /// Global relay budget (both directions, all sessions).
    pub total_mbps: u32,
    /// Per-session budget.
    pub session_mbps: u32,
    /// Simultaneously active relay sessions; the next one is refused ("relay full").
    pub max_sessions: usize,
    /// An allocation without traffic for this long is released.
    pub idle_timeout_secs: u64,
    /// Second UDP socket that answers binding requests only (NAT mapping/filtering
    /// discovery, ARCHITECTURE §4.1); "" disables. Must be reachable like `udp_listen`.
    pub probe_listen: String,
    /// Binding requests per source IP (IPv6: per /64), both ports together.
    pub probe_per_ip_per_sec: u32,
    pub probe_burst: u32,
    /// 1.11 calls forwarded by this node (SFU-lite); 0 disables calls here.
    pub max_calls: usize,
    /// Per-sender cap in a call (kbit/s): 1500 ~ 480p video + audio; a
    /// small node (~20 Mbit/s) keeps calls at 360p/480p with 800-1200.
    pub call_kbps: u32,
    /// Active relay allocations one device may hold (as controller or host);
    /// the next one is refused as "relay full". 0 = no per-device limit.
    pub max_sessions_per_device: u32,
    /// Hard lifetime of one relay allocation (the client re-allocates); 0 = none.
    pub max_session_secs: u64,
    /// Audit A14: refuse plain (token-only) UDP BIND on this server's own
    /// relay; only BIND_AUTH (clients >= 1.8 with the bind key from RelayInfo)
    /// and tickets bind. Off by default for pre-L4 clients; switch it on once
    /// none remain. Relay-only nodes always refuse plain BIND.
    pub require_bind_auth: bool,
}

impl Default for RelayConfig {
    fn default() -> Self {
        RelayConfig {
            udp_listen: "0.0.0.0:8953".into(),
            public_addr: String::new(),
            total_mbps: 50,
            session_mbps: 8,
            max_sessions: 10,
            idle_timeout_secs: 60,
            probe_listen: "0.0.0.0:8954".into(),
            probe_per_ip_per_sec: 20,
            max_calls: 20,
            call_kbps: 1500,
            probe_burst: 60,
            max_sessions_per_device: 3,
            max_session_secs: 12 * 3600,
            require_bind_auth: false,
        }
    }
}

/// Rate and size limits (ARCHITECTURE §5.4). `*_per_min`/`*_per_hour` are the
/// sustained token-bucket rate, `*_burst` the bucket size.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// New device registrations per client IP.
    pub register_per_ip_per_hour: u32,
    pub register_burst: u32,
    /// Any registration attempt (incl. idempotent re-registration) per IP.
    pub register_attempts_per_ip_per_min: u32,
    /// `GET /api/v1/register` (difficulty query) per IP (IPv6: per /64);
    /// also the bucket size.
    pub register_params_per_ip_per_min: u32,
    /// The same two requests per subnet (IPv4 /24, IPv6 /48; also the
    /// bucket size): many sources of one subnet share this budget. Checked
    /// before the per-IP bucket; a request the per-IP bucket refuses does
    /// not use it. 0 = no subnet limit.
    pub register_attempts_per_net_per_min: u32,
    pub register_params_per_net_per_min: u32,
    /// WebSocket connects (logins) per IP.
    pub ws_connects_per_ip_per_min: u32,
    pub ws_connects_burst: u32,
    /// Simultaneous WebSocket connections per IP (CGNAT shares IPs: keep it generous).
    pub ws_per_ip: u32,
    /// Online devices in total (presence table bound).
    pub max_online: usize,
    /// ConnectRequest per source device and per target device.
    pub connect_per_source_per_min: u32,
    pub connect_per_target_per_min: u32,
    pub connect_burst: u32,
    /// Messages per second per connection (sustained) and burst.
    pub msgs_per_sec: u32,
    pub msgs_burst: u32,
    /// Pending connect requests a controller may have at once.
    pub pending_per_device: usize,
    /// Routed sessions (pending + established) per device.
    pub sessions_per_device: usize,
    /// Unanswered incoming requests a device may have at once (others get
    /// "busy"); answered sessions count against `sessions_per_device` only.
    pub pending_per_target: usize,
    /// WebSockets that have not finished the login yet (server-wide).
    pub max_pending_logins: usize,
    /// 1.11: calls on this server at once.
    pub max_calls: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            register_per_ip_per_hour: 5,
            register_burst: 5,
            register_attempts_per_ip_per_min: 30,
            register_params_per_ip_per_min: 30,
            register_attempts_per_net_per_min: 120,
            register_params_per_net_per_min: 120,
            ws_connects_per_ip_per_min: 30,
            ws_connects_burst: 20,
            ws_per_ip: 64,
            max_online: 20_000,
            connect_per_source_per_min: 10,
            connect_per_target_per_min: 30,
            connect_burst: 5,
            msgs_per_sec: 20,
            msgs_burst: 60,
            pending_per_device: 4,
            sessions_per_device: 16,
            pending_per_target: 8,
            max_pending_logins: 512,
            max_calls: 200,
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            listen: SocketAddr::from(([127, 0, 0, 1], 8950)),
            allow_non_loopback: false,
            worker_threads: 2,
            max_connections: 4096,
            request_timeout_secs: 10,
            max_body_bytes: 64 * 1024,
            shutdown_grace_secs: 10,
            log_level: "info".into(),
            database: PathBuf::from("/var/lib/archdesk/archdesk.redb"),
            admin_listen: "127.0.0.1:8951".into(),
            trust_proxy_headers: true,
            proxy_secret_file: String::new(),
            pow_bits: 20,
            registration: "open".into(),
            heartbeat_secs: 25,
            idle_timeout_secs: 65,
            auth_timeout_secs: 10,
            resume_ttl_secs: 60,
            pending_session_ttl_secs: 45,
            session_ttl_secs: 12 * 3600,
            limits: Limits::default(),
            relay: RelayConfig::default(),
            role: "primary".into(),
            node: NodeConfig::default(),
            nodes: Vec::new(),
            node_probe_secs: 30,
            node_down_after_secs: 120,
            abuse: AbuseConfig::default(),
            alerts: AlertsConfig::default(),
        }
    }
}

/// Shortest accepted proxy secret (characters).
pub const PROXY_SECRET_MIN: usize = 32;
const PROXY_SECRET_MAX: usize = 256;

/// The secret the local nginx proves itself with (`X-ArchDesk-Proxy`).
/// Debug never shows it.
#[derive(Clone)]
pub struct ProxySecret(Vec<u8>);

impl std::fmt::Debug for ProxySecret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ProxySecret(***)")
    }
}

impl ProxySecret {
    /// Checks the file content: trimmed, PROXY_SECRET_MIN..=256 visible ASCII
    /// characters (a valid HTTP header value).
    pub fn parse(text: &str) -> Result<ProxySecret, String> {
        let t = text.trim();
        if t.len() < PROXY_SECRET_MIN || t.len() > PROXY_SECRET_MAX {
            return Err(format!(
                "the proxy secret must be {PROXY_SECRET_MIN}..={PROXY_SECRET_MAX} characters (generate one with: openssl rand -hex 32)"
            ));
        }
        if !t.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(
                "the proxy secret must be visible ASCII without spaces (openssl rand -hex 32)"
                    .into(),
            );
        }
        Ok(ProxySecret(t.as_bytes().to_vec()))
    }

    /// Constant-time comparison with a received header value.
    pub fn matches(&self, got: &[u8]) -> bool {
        let mut diff = u8::from(got.len() != self.0.len());
        for (i, b) in self.0.iter().enumerate() {
            diff |= b ^ got.get(i).copied().unwrap_or(0);
        }
        diff == 0
    }
}

impl ServerConfig {
    /// The proxy secret when proxy headers are trusted (`Ok(None)`: headers
    /// are not trusted, or a relay-only node without HTTP). `trust_proxy_headers`
    /// without a readable, long enough `proxy_secret_file` is an error: a silent
    /// fallback would either keep the spoofing hole or put every client behind
    /// the proxy's own IP (one rate-limit bucket).
    pub fn proxy_secret(&self) -> Result<Option<ProxySecret>, String> {
        if !self.trust_proxy_headers || self.relay_only() {
            return Ok(None);
        }
        let hint = "create it (openssl rand -hex 32 > /etc/archdesk/proxy.secret; chown root:archdesk; chmod 0640), set proxy_secret_file, add `proxy_set_header X-ArchDesk-Proxy <secret>;` to every nginx location that proxies to the server and reload nginx (or set trust_proxy_headers = false without a proxy)";
        let path = self.proxy_secret_file.trim();
        if path.is_empty() {
            return Err(format!(
                "trust_proxy_headers = true needs proxy_secret_file: {hint}"
            ));
        }
        let p = Path::new(path);
        let text = std::fs::read_to_string(p)
            .map_err(|e| format!("proxy_secret_file {}: {e}; {hint}", p.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(m) = std::fs::metadata(p)
                && m.permissions().mode() & 0o007 != 0
            {
                eprintln!(
                    "WARNING: {} (proxy secret) is readable by other users; run: chmod 0640 {} && chgrp archdesk {} (then rotate the secret)",
                    p.display(),
                    p.display(),
                    p.display()
                );
            }
        }
        ProxySecret::parse(&text)
            .map(Some)
            .map_err(|e| format!("proxy_secret_file {}: {e}", p.display()))
    }

    pub fn from_toml(text: &str) -> Result<Self, String> {
        toml::from_str(text).map_err(|e| e.to_string())
    }

    /// Loads `path` (missing file = defaults), then applies `ARCHDESK_*` env overrides.
    pub fn load(path: Option<&Path>) -> Result<Self, String> {
        let mut cfg = match path {
            Some(p) => match std::fs::read_to_string(p) {
                Ok(t) => Self::from_toml(&t).map_err(|e| format!("{}: {e}", p.display()))?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return Err(format!("config file {} not found", p.display()));
                }
                Err(e) => return Err(format!("{}: {e}", p.display())),
            },
            None => ServerConfig::default(),
        };
        cfg.apply_env(|k| std::env::var(k).ok())?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Environment overrides: `ARCHDESK_LISTEN`, `ARCHDESK_LOG_LEVEL`,
    /// `ARCHDESK_MAX_CONNECTIONS`, `ARCHDESK_WORKER_THREADS`.
    pub fn apply_env(&mut self, get: impl Fn(&str) -> Option<String>) -> Result<(), String> {
        if let Some(v) = get("ARCHDESK_LISTEN") {
            self.listen = v.parse().map_err(|e| format!("ARCHDESK_LISTEN: {e}"))?;
        }
        if let Some(v) = get("ARCHDESK_LOG_LEVEL") {
            self.log_level = v;
        }
        if let Some(v) = get("ARCHDESK_MAX_CONNECTIONS") {
            self.max_connections = v
                .parse()
                .map_err(|e| format!("ARCHDESK_MAX_CONNECTIONS: {e}"))?;
        }
        if let Some(v) = get("ARCHDESK_WORKER_THREADS") {
            self.worker_threads = v
                .parse()
                .map_err(|e| format!("ARCHDESK_WORKER_THREADS: {e}"))?;
        }
        if let Some(v) = get("ARCHDESK_DATABASE") {
            self.database = PathBuf::from(v);
        }
        Ok(())
    }

    /// Parsed admin listener (`None` when disabled).
    pub fn admin_addr(&self) -> Result<Option<SocketAddr>, String> {
        if self.admin_listen.trim().is_empty() {
            return Ok(None);
        }
        let a: SocketAddr = self
            .admin_listen
            .parse()
            .map_err(|e| format!("admin_listen: {e}"))?;
        if !a.ip().is_loopback() {
            return Err("admin_listen must be a loopback address".into());
        }
        Ok(Some(a))
    }

    /// A relay-only node (no database, no signaling).
    pub fn relay_only(&self) -> bool {
        self.role.trim().eq_ignore_ascii_case("relay")
    }

    /// `registration = "closed"`: no new IDs over the API.
    pub fn registration_closed(&self) -> bool {
        self.registration.trim().eq_ignore_ascii_case("closed")
    }

    /// Risky but valid settings (logged and sent as alerts at start).
    pub fn warnings(&self) -> Vec<String> {
        let mut w = Vec::new();
        if !self.relay_only() && !self.registration_closed() {
            if !self.abuse.enabled {
                w.push("регистрация открыта, а [abuse] выключен".to_owned());
            }
            if self.pow_bits < 16 {
                w.push(format!(
                    "регистрация открыта, pow_bits = {} (< 16)",
                    self.pow_bits
                ));
            }
        }
        w
    }

    /// The file holds relay-node secrets (`[node] secrets` or `[[nodes]] secret`).
    pub fn has_secrets(&self) -> bool {
        !self.node.secrets.is_empty() || self.nodes.iter().any(|n| !n.secret.is_empty())
    }

    pub fn validate(&self) -> Result<(), String> {
        match self.role.trim().to_ascii_lowercase().as_str() {
            "primary" | "" => {}
            "relay" => {
                if self.node.keys()?.is_empty() {
                    return Err("role = \"relay\" needs at least one [node] secrets entry (archdesk-server --gen-node-secret)".into());
                }
                if self.relay.udp_listen.trim().is_empty() {
                    return Err("role = \"relay\" needs relay.udp_listen".into());
                }
                if self.node.id == 0 {
                    return Err("node.id 0 is the primary's own relay; pick 1..".into());
                }
            }
            r => return Err(format!("role must be primary or relay, not {r}")),
        }
        match self.registration.trim().to_ascii_lowercase().as_str() {
            "open" | "closed" => {}
            r => return Err(format!("registration must be open or closed, not {r}")),
        }
        self.node.keys()?;
        let mut ids = std::collections::HashSet::from([self.node.id]);
        for n in &self.nodes {
            if !ids.insert(n.id) {
                return Err(format!(
                    "[[nodes]] id {} used twice (0 = this server)",
                    n.id
                ));
            }
            n.udp_addr
                .parse::<SocketAddr>()
                .map_err(|e| format!("[[nodes]] {}: udp_addr: {e}", n.id))?;
            if archdesk_proto::nodes::parse_secret(&n.secret).is_none() {
                return Err(format!(
                    "[[nodes]] {}: secret must be >= 16 bytes of hex",
                    n.id
                ));
            }
        }
        if !(5..=600).contains(&self.node_probe_secs) {
            return Err("node_probe_secs must be 5..=600".into());
        }
        if self.node_down_after_secs < self.node_probe_secs || self.node_down_after_secs > 3600 {
            return Err("node_down_after_secs must be node_probe_secs..=3600".into());
        }
        // A relay-only node has no HTTP listener: the loopback rule does not apply.
        if !self.relay_only() && !self.listen.ip().is_loopback() && !self.allow_non_loopback {
            return Err(format!(
                "listen = {} is not a loopback address; the server must sit behind nginx \
                 (set allow_non_loopback = true to override)",
                self.listen
            ));
        }
        if self.worker_threads == 0 || self.worker_threads > 64 {
            return Err("worker_threads must be 1..=64".into());
        }
        if self.max_connections == 0 {
            return Err("max_connections must be > 0".into());
        }
        if self.max_body_bytes == 0 || self.max_body_bytes > 16 * 1024 * 1024 {
            return Err("max_body_bytes must be 1..=16 MiB".into());
        }
        self.admin_addr()?;
        if self.pow_bits > 32 {
            return Err("pow_bits must be 0..=32".into());
        }
        if self.heartbeat_secs == 0 || self.idle_timeout_secs <= self.heartbeat_secs {
            return Err("idle_timeout_secs must exceed heartbeat_secs (> 0)".into());
        }
        if self.auth_timeout_secs == 0 || self.pending_session_ttl_secs == 0 {
            return Err("auth_timeout_secs and pending_session_ttl_secs must be > 0".into());
        }
        let r = &self.relay;
        if !r.udp_listen.trim().is_empty() {
            r.udp_listen
                .parse::<SocketAddr>()
                .map_err(|e| format!("relay.udp_listen: {e}"))?;
        }
        if !r.probe_listen.trim().is_empty() {
            r.probe_listen
                .parse::<SocketAddr>()
                .map_err(|e| format!("relay.probe_listen: {e}"))?;
        }
        if r.probe_per_ip_per_sec == 0 || r.probe_burst == 0 {
            return Err("relay.probe_per_ip_per_sec and probe_burst must be > 0".into());
        }
        if r.total_mbps == 0 || r.session_mbps == 0 || r.session_mbps > r.total_mbps {
            return Err("relay: need 0 < session_mbps <= total_mbps".into());
        }
        if r.idle_timeout_secs == 0 {
            return Err("relay.idle_timeout_secs must be > 0".into());
        }
        let l = &self.limits;
        if l.msgs_per_sec == 0 || l.ws_per_ip == 0 || l.max_online == 0 {
            return Err("limits.msgs_per_sec, ws_per_ip and max_online must be > 0".into());
        }
        if l.pending_per_target == 0 || l.max_pending_logins == 0 {
            return Err("limits.pending_per_target and max_pending_logins must be > 0".into());
        }
        if l.register_params_per_ip_per_min == 0 {
            return Err("limits.register_params_per_ip_per_min must be > 0".into());
        }
        let a = &self.abuse;
        if a.pow_max_extra_bits > 12 || self.pow_bits + a.pow_max_extra_bits > 32 {
            return Err("abuse.pow_max_extra_bits must be 0..=12 and pow_bits + it <= 32".into());
        }
        if a.throttle_score == 0 || a.ban_score <= a.throttle_score {
            return Err("abuse: need 0 < throttle_score < ban_score".into());
        }
        if a.half_life_secs == 0 || a.net_score_divisor == 0 || a.ban_secs == 0 {
            return Err("abuse.half_life_secs, net_score_divisor and ban_secs must be > 0".into());
        }
        if a.ban_max_secs < a.ban_secs {
            return Err("abuse.ban_max_secs must be >= ban_secs".into());
        }
        if a.relay_mbps_share_pct.iter().any(|p| *p == 0 || *p > 100) {
            return Err("abuse.relay_mbps_share_pct: each 1..=100".into());
        }
        if !(1_000..=1_000_000).contains(&a.max_tracked_keys) {
            return Err("abuse.max_tracked_keys must be 1000..=1000000".into());
        }
        let al = &self.alerts;
        if al.enabled() {
            if al.telegram_bot_token_file.trim().is_empty() {
                return Err("alerts.telegram_bot_token_file is required with telegram_chat_id (the token is never put in this config)".into());
            }
            let base = al.api_base.trim();
            if let Some(rest) = base.strip_prefix("http://") {
                // Plain HTTP carries the bot token in the path: loopback only
                // (a local TLS proxy or a test mock).
                if !http_authority_is_loopback(rest) {
                    return Err("alerts.api_base: http:// (no TLS) is allowed only to a loopback host (127.0.0.0/8, [::1] or localhost); use https://".into());
                }
            } else if !base.starts_with("https://") {
                return Err("alerts.api_base must start with https:// or http://".into());
            }
            if al.max_per_min == 0 {
                return Err("alerts.max_per_min must be > 0".into());
            }
            if al.daily_summary_hour_utc > 24 {
                return Err("alerts.daily_summary_hour_utc must be 0..=24 (24 = off)".into());
            }
        }
        Ok(())
    }
}

/// `rest` is a URL after `http://`. True when its host is loopback: an IPv4
/// in 127.0.0.0/8, `[::1]` or exactly `localhost` (any case). Userinfo
/// (`user@`) is skipped, so the host is what follows the last `@`; an
/// optional `:port` must be a number.
fn http_authority_is_loopback(rest: &str) -> bool {
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    // (host, the rest after it: "" or ":port", bracketed IPv6)
    let (host, after, v6) = if let Some(b) = hostport.strip_prefix('[') {
        let Some((h, a)) = b.split_once(']') else {
            return false;
        };
        (h, a, true)
    } else {
        match hostport.find(':') {
            Some(i) => (&hostport[..i], &hostport[i..], false),
            None => (hostport, "", false),
        }
    };
    let port_ok = after.is_empty()
        || after.strip_prefix(':').is_some_and(|p| {
            !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok()
        });
    port_ok
        && if v6 {
            host.parse::<std::net::Ipv6Addr>()
                .is_ok_and(|ip| ip.is_loopback())
        } else {
            host.eq_ignore_ascii_case("localhost")
                || host
                    .parse::<std::net::Ipv4Addr>()
                    .is_ok_and(|ip| ip.octets()[0] == 127)
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shipped relay-node and primary examples parse and validate (with
    /// a real secret filled in); bad roles / secrets / duplicate ids fail.
    #[test]
    fn node_configs_validate() {
        let hex = archdesk_proto::nodes::secret_hex(&[3; 32]);
        let relay = include_str!("../../../deploy/relay.toml.example")
            .replace("REPLACE_WITH_64_HEX_CHARS", &hex);
        let c = ServerConfig::from_toml(&relay).unwrap();
        c.validate().unwrap();
        assert!(c.relay_only());
        assert_eq!(c.node.keys().unwrap(), vec![(1, vec![3; 32])]);
        let prim =
            ServerConfig::from_toml(include_str!("../../../deploy/archdesk-server.toml.example"))
                .unwrap();
        prim.validate().unwrap();
        assert!(!prim.relay_only());
        // The documented [abuse] section is the defaults; alerts stay off.
        assert_eq!(prim.abuse, AbuseConfig::default());
        assert!(!prim.alerts.enabled() && !c.alerts.enabled());
        // Relay role without secrets / with node id 0 / a bad role / dup ids.
        let mut x = c.clone();
        x.node.secrets.clear();
        assert!(x.validate().is_err());
        let mut x = c.clone();
        x.node.id = 0;
        assert!(x.validate().is_err());
        let mut x = c.clone();
        x.role = "mirror".into();
        assert!(x.validate().is_err());
        let mut x = prim.clone();
        x.nodes = vec![
            RemoteNode {
                id: 1,
                udp_addr: "203.0.113.1:8953".into(),
                secret: hex.clone(),
                ..Default::default()
            },
            RemoteNode {
                id: 1,
                udp_addr: "203.0.113.2:8953".into(),
                secret: hex.clone(),
                ..Default::default()
            },
        ];
        assert!(x.validate().is_err());
        x.nodes.pop();
        x.validate().unwrap();
        x.nodes[0].secret = "short".into();
        assert!(x.validate().is_err());
        // Node-down timing: defaults, TOML keys, bounds.
        let d = ServerConfig::default();
        assert_eq!((d.node_probe_secs, d.node_down_after_secs), (30, 120));
        assert_eq!(
            (d.alerts.node_realert_secs, d.alerts.node_flap_cooldown_secs),
            (1800, 600)
        );
        let t = ServerConfig::from_toml(
            "node_down_after_secs = 300
[alerts]
node_realert_secs = 0
",
        )
        .unwrap();
        assert_eq!(t.node_down_after_secs, 300);
        assert_eq!(t.alerts.node_realert_secs, 0);
        t.validate().unwrap();
        let short = ServerConfig {
            node_down_after_secs: 10,
            ..ServerConfig::default()
        };
        assert!(short.validate().is_err(), "shorter than one probe period");
        let fast = ServerConfig {
            node_probe_secs: 1,
            ..ServerConfig::default()
        };
        assert!(fast.validate().is_err());
    }
    /// `[alerts]` needs a token *file* (never an inline token) and a sane
    /// base; `[abuse]` thresholds are checked; warnings name risky setups.
    #[test]
    fn alerts_and_abuse_validation() {
        let ok = ServerConfig::from_toml(
            "[alerts]\ntelegram_chat_id = \"-100\"\ntelegram_bot_token_file = \"/etc/archdesk/t\"\n",
        )
        .unwrap();
        ok.validate().unwrap();
        assert!(ok.alerts.enabled());
        let no_file = ServerConfig::from_toml("[alerts]\ntelegram_chat_id = \"-100\"\n").unwrap();
        assert!(no_file.validate().is_err());
        assert!(
            ServerConfig::from_toml("[alerts]\ntelegram_bot_token = \"1:x\"\n").is_err(),
            "no inline token key"
        );
        let mut x = ok.clone();
        x.alerts.api_base = "ftp://x".into();
        assert!(x.validate().is_err());
        x.alerts.api_base = "http://198.51.100.1:8080".into();
        assert!(x.validate().is_err());
        let mut x = ServerConfig::default();
        x.abuse.ban_score = x.abuse.throttle_score;
        assert!(x.validate().is_err());
        let mut x = ServerConfig::default();
        x.abuse.relay_mbps_share_pct = [0, 50, 75];
        assert!(x.validate().is_err());
        let mut x = ServerConfig::default();
        x.abuse.enabled = false;
        assert!(x.warnings().iter().any(|w| w.contains("[abuse]")));
        assert!(ServerConfig::default().warnings().is_empty());
    }

    /// `alerts.api_base`: `http://` only to a parsed loopback host (userinfo,
    /// port and IPv6 brackets handled); `https://` to anything.
    #[test]
    fn alerts_api_base_http_only_to_loopback() {
        let mut c = ServerConfig::from_toml(
            "[alerts]\ntelegram_chat_id = \"-100\"\ntelegram_bot_token_file = \"/etc/archdesk/t\"\n",
        )
        .unwrap();
        for good in [
            "http://127.0.0.1:8080",
            "http://127.5.6.7",
            "http://[::1]:9",
            "http://localhost",
            "http://LOCALHOST:1",
            "http://127.0.0.1:8080/tg/",
            "https://anything",
        ] {
            c.alerts.api_base = good.into();
            assert!(c.validate().is_ok(), "{good} must be accepted");
        }
        for bad in [
            "http://198.51.100.1",
            "http://localhost.evil.example",
            "http://127.0.0.1.evil.example",
            "http://user@evil.example",
            "http://localhost@evil.example",
            "http://127.0.0.1@evil.example",
            "http://[::2]",
            "http://128.0.0.1",
            "http://localhost:",
            "http://localhost:+80",
            "http://localhost:99999",
            "http://[::1",
            "http://[::1]x",
            "ftp://localhost",
        ] {
            c.alerts.api_base = bad.into();
            assert!(c.validate().is_err(), "{bad} must be rejected");
        }
    }

    #[test]
    fn defaults_are_valid_and_loopback() {
        let c = ServerConfig::default();
        c.validate().unwrap();
        assert_eq!(c.listen.to_string(), "127.0.0.1:8950");
    }

    #[test]
    fn toml_and_env_overrides() {
        let mut c =
            ServerConfig::from_toml("listen = \"127.0.0.1:9000\"\nmax_connections = 10\n").unwrap();
        assert_eq!(c.listen.port(), 9000);
        assert_eq!(c.max_connections, 10);
        c.apply_env(|k| match k {
            "ARCHDESK_LISTEN" => Some("127.0.0.1:9001".into()),
            "ARCHDESK_MAX_CONNECTIONS" => Some("20".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(c.listen.port(), 9001);
        assert_eq!(c.max_connections, 20);
        assert!(
            c.apply_env(|k| (k == "ARCHDESK_LISTEN").then(|| "bogus".into()))
                .is_err()
        );
    }

    #[test]
    fn rejects_unknown_keys_and_public_listen() {
        assert!(ServerConfig::from_toml("lisen = \"127.0.0.1:1\"").is_err());
        let c = ServerConfig::from_toml("listen = \"0.0.0.0:8950\"").unwrap();
        assert!(c.validate().is_err());
        let c = ServerConfig::from_toml("listen = \"0.0.0.0:8950\"\nallow_non_loopback = true")
            .unwrap();
        assert!(c.validate().is_ok());
    }

    #[test]
    fn limits_table_and_admin() {
        let c = ServerConfig::from_toml(
            "pow_bits = 8\nadmin_listen = \"\"\n[limits]\nregister_per_ip_per_hour = 100\n",
        )
        .unwrap();
        assert_eq!(c.limits.register_per_ip_per_hour, 100);
        assert_eq!(c.limits.ws_per_ip, Limits::default().ws_per_ip);
        assert_eq!(c.admin_addr().unwrap(), None);
        assert!(ServerConfig::from_toml("[limits]\nbogus = 1").is_err());
        let c = ServerConfig::from_toml("admin_listen = \"0.0.0.0:8951\"").unwrap();
        assert!(c.validate().is_err());
    }

    /// Subnet limits of the registration endpoints: an existing config
    /// without the keys gets the defaults; 0 turns them off and is valid.
    #[test]
    fn subnet_register_limits_default_and_off() {
        let c = ServerConfig::from_toml("[limits]\nregister_params_per_ip_per_min = 30\n").unwrap();
        assert_eq!(c.limits.register_params_per_net_per_min, 120);
        assert_eq!(c.limits.register_attempts_per_net_per_min, 120);
        let c = ServerConfig::from_toml(
            "[limits]\nregister_params_per_net_per_min = 0\nregister_attempts_per_net_per_min = 0\n",
        )
        .unwrap();
        assert_eq!(c.limits.register_params_per_net_per_min, 0);
        assert!(c.validate().is_ok());
    }

    /// Audit finding #2: trusting proxy headers needs a readable secret file
    /// of >= 32 visible characters; errors say how to fix it; the secret is
    /// never shown; untrusted proxies and relay-only nodes need none.
    #[test]
    fn proxy_secret_file_is_required_and_checked() {
        let dir = std::env::temp_dir().join(format!("archdesk-cfg-proxy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut c = ServerConfig::default();
        assert!(c.trust_proxy_headers);
        let e = c.proxy_secret().unwrap_err();
        assert!(
            e.contains("proxy_secret_file") && e.contains("X-ArchDesk-Proxy"),
            "{e}"
        );
        c.proxy_secret_file = dir.join("missing.secret").to_string_lossy().into_owned();
        assert!(c.proxy_secret().unwrap_err().contains("missing.secret"));
        let short = dir.join("short.secret");
        std::fs::write(&short, "abc123\n").unwrap();
        c.proxy_secret_file = short.to_string_lossy().into_owned();
        assert!(c.proxy_secret().unwrap_err().contains("32"));
        let spaced = dir.join("spaced.secret");
        std::fs::write(&spaced, format!("{} {}", "a".repeat(20), "b".repeat(20))).unwrap();
        c.proxy_secret_file = spaced.to_string_lossy().into_owned();
        assert!(c.proxy_secret().is_err(), "spaces are not header-safe");
        let good = dir.join("good.secret");
        let secret = "0123456789abcdef".repeat(4); // gitleaks:allow (test pattern)
        std::fs::write(&good, format!("{secret}\n")).unwrap();
        c.proxy_secret_file = good.to_string_lossy().into_owned();
        let s = c.proxy_secret().unwrap().expect("trusted with a secret");
        assert!(s.matches(secret.as_bytes()));
        assert!(!s.matches(&secret.as_bytes()[1..]));
        assert!(!s.matches(format!("{secret}0").as_bytes()));
        assert!(!s.matches(b""));
        assert!(!format!("{s:?}").contains("0123"), "Debug hides the secret");
        // No proxy trust / relay-only: no secret needed.
        let off = ServerConfig {
            trust_proxy_headers: false,
            ..ServerConfig::default()
        };
        assert!(off.proxy_secret().unwrap().is_none());
        let relay = ServerConfig {
            role: "relay".into(),
            ..ServerConfig::default()
        };
        assert!(relay.proxy_secret().unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
