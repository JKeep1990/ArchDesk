//! Telegram alerts (`[alerts]`), primary and relay nodes.
//!
//! * The bot token is read from `telegram_bot_token_file` at start; it is
//!   never in the config, never logged, never in `/metrics`, and error texts
//!   are scrubbed of it. Debug output of [`Token`] is `***`.
//! * [`Alerts::send`] never blocks: a bounded queue (try_send), one worker task.
//!   The worker deduplicates (same event key within `dedup_secs` is counted
//!   and later reported as one digest line), rate-limits (`max_per_min`;
//!   overflow is folded into a digest) and delivers. Failures are logged at
//!   debug only.
//! * Transport: there is no TLS stack in the workspace (the musl server is
//!   built without a C compiler, so `ring`/`aws-lc` are out). `https://` goes
//!   through the system `curl` (TLS and certificate checks by curl; the URL
//!   with the token is passed on curl's stdin as a config file, so it is not
//!   visible in the process list); `http://` (a loopback TLS proxy, tests)
//!   uses a minimal built-in HTTP/1.1 POST.
//! * Messages are Russian, without secrets; device IDs, IPs and hardware
//!   hashes are masked ([`mask_id`], [`mask_ip`], `abuse::Key::masked`).

use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

use crate::config::AlertsConfig;
use crate::ratelimit::{Bucket, Rate};

/// Events waiting for the worker (beyond this they are dropped and counted).
const QUEUE: usize = 128;
/// Distinct event keys tracked for deduplication.
const DEDUP_KEYS: usize = 256;
/// Formatted messages waiting for a rate-limit token.
const PENDING: usize = 32;
const SEND_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_REPLY: usize = 64 * 1024;

/// The bot token; never printed.
#[derive(Clone)]
pub struct Token(String);

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("***")
    }
}

impl Token {
    /// Reads and checks the token file (one line, `<digits>:<chars>`). Errors
    /// name the config key and the path, never the file's contents.
    pub fn from_file(path: &str) -> Result<Token, String> {
        let p = std::path::Path::new(path.trim());
        let text = std::fs::read_to_string(p).map_err(|e| {
            format!(
                "alerts.telegram_bot_token_file {}: cannot read the Telegram bot token file: {e}",
                p.display()
            )
        })?;
        if text.trim().is_empty() {
            return Err(format!(
                "alerts.telegram_bot_token_file {}: the Telegram bot token file is empty",
                p.display()
            ));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(m) = std::fs::metadata(p)
                && m.permissions().mode() & 0o007 != 0
            {
                eprintln!(
                    "WARNING: {} (Telegram bot token) is readable by other users; run: chmod 0640 {}",
                    p.display(),
                    p.display()
                );
            }
        }
        Token::parse(&text)
            .map_err(|e| format!("alerts.telegram_bot_token_file {}: {e}", p.display()))
    }

    pub fn parse(text: &str) -> Result<Token, String> {
        let t = text.trim();
        let ok = t.len() <= 128
            && t.split_once(':').is_some_and(|(a, b)| {
                !a.is_empty()
                    && a.bytes().all(|c| c.is_ascii_digit())
                    && !b.is_empty()
                    && b.bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
            });
        if ok {
            Ok(Token(t.to_owned()))
        } else {
            Err("alerts: the token file does not hold a bot token (<digits>:<letters>)".into())
        }
    }

    /// `s` with every occurrence of the token replaced.
    fn scrub(&self, s: &str) -> String {
        s.replace(&self.0, "***")
    }
}

/// Something worth telling the owner.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    Test,
    Started {
        restart: bool,
        version: String,
        role: String,
    },
    RegistrationSpike {
        per_10min: u32,
        limit: u32,
    },
    Ban {
        key: String,
        secs: u64,
        reason: String,
        manual: bool,
    },
    Unban {
        key: String,
    },
    RelaySaturation {
        sessions: usize,
        max: usize,
        mbps: u32,
        total_mbps: u32,
    },
    /// No answer to load probes for `outage_secs` (above the threshold).
    NodeDown {
        name: String,
        outage_secs: u64,
        loss_pct: u32,
    },
    /// Still down (`node_realert_secs` after the last notice).
    NodeStillDown {
        name: String,
        outage_secs: u64,
    },
    /// Answers again after a reported outage.
    NodeUp {
        name: String,
        outage_secs: u64,
        loss_pct: u32,
    },
    /// Database / config / admin-queue problem (text without secrets).
    Error {
        what: String,
    },
    AuthFailures {
        source: String,
    },
    DailySummary(Summary),
}

/// Daily numbers (`daily_summary_hour_utc`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Summary {
    /// New IDs in the last 24 h (primary).
    pub new_ids: Option<u64>,
    pub online: usize,
    pub calls: usize,
    pub relay_sessions: usize,
    pub relay_peak: usize,
    pub relay_mbps: u32,
    pub bans_active: usize,
    pub bans_24h: u64,
    pub throttled: usize,
}

impl Event {
    /// Deduplication key (same key = same alert).
    fn key(&self) -> String {
        match self {
            Event::Test => "test".into(),
            Event::Started { .. } => "start".into(),
            Event::RegistrationSpike { .. } => "reg_spike".into(),
            Event::Ban { key, .. } => format!("ban {key}"),
            Event::Unban { key } => format!("unban {key}"),
            Event::RelaySaturation { .. } => "relay_sat".into(),
            Event::NodeDown { name, .. } => format!("node_down {name}"),
            Event::NodeStillDown { name, .. } => format!("node_still_down {name}"),
            Event::NodeUp { name, .. } => format!("node_up {name}"),
            Event::Error { what } => format!("err {what}"),
            Event::AuthFailures { source } => format!("auth {source}"),
            Event::DailySummary(_) => "summary".into(),
        }
    }

    /// Short title used in digests.
    fn title(&self) -> &'static str {
        match self {
            Event::Test => "тест",
            Event::Started { .. } => "запуск",
            Event::RegistrationSpike { .. } => "всплеск регистраций",
            Event::Ban { .. } => "бан",
            Event::Unban { .. } => "снятие бана",
            Event::RelaySaturation { .. } => "релей почти заполнен",
            Event::NodeDown { .. } => "узел недоступен",
            Event::NodeStillDown { .. } => "узел всё ещё недоступен",
            Event::NodeUp { .. } => "узел снова доступен",
            Event::Error { .. } => "ошибка",
            Event::AuthFailures { .. } => "ошибки входа",
            Event::DailySummary(_) => "сводка",
        }
    }

    /// The Russian message body (no secrets; identifiers already masked).
    pub fn text(&self) -> String {
        match self {
            Event::Test => "Тестовое сообщение: оповещения работают.".into(),
            Event::Started {
                restart,
                version,
                role,
            } => format!(
                "{} ({role}), версия {version}.",
                if *restart {
                    "Сервер перезапущен"
                } else {
                    "Сервер запущен"
                }
            ),
            Event::RegistrationSpike { per_10min, limit } => format!(
                "Всплеск регистраций: ~{per_10min} новых ID за 10 мин (порог {limit}). Сложность PoW повышена автоматически."
            ),
            Event::Ban {
                key,
                secs,
                reason,
                manual,
            } => format!(
                "{} {key} на {}. Причина: {reason}.",
                if *manual {
                    "Админ забанил"
                } else {
                    "Автобан:"
                },
                human_secs(*secs)
            ),
            Event::Unban { key } => format!("Бан снят: {key}."),
            Event::RelaySaturation {
                sessions,
                max,
                mbps,
                total_mbps,
            } => format!(
                "Релей загружен более чем на 80%: сессий {sessions}/{max}, {mbps}/{total_mbps} Мбит/с."
            ),
            Event::NodeDown {
                name,
                outage_secs,
                loss_pct,
            } => format!(
                "Релей-узел {name} не отвечает на пробы {} (потери проб за ~10 мин: {loss_pct}%).",
                human_dur(*outage_secs)
            ),
            Event::NodeStillDown { name, outage_secs } => format!(
                "Релей-узел {name} всё ещё не отвечает ({}).",
                human_dur(*outage_secs)
            ),
            Event::NodeUp {
                name,
                outage_secs,
                loss_pct,
            } => format!(
                "Релей-узел {name} снова отвечает; простой ~{} (потери проб за ~10 мин: {loss_pct}%).",
                human_dur(*outage_secs)
            ),
            Event::Error { what } => format!("Ошибка: {what}."),
            Event::AuthFailures { source } => {
                format!("Много неудачных входов с {source} (источник ограничен).")
            }
            Event::DailySummary(s) => {
                let relay = format!(
                    "\n- релей: {} сессий (пик {}), {} Мбит/с",
                    s.relay_sessions, s.relay_peak, s.relay_mbps
                );
                // A relay-only node knows only its relay numbers.
                let Some(n) = s.new_ids else {
                    return format!("Сводка за сутки:{relay}");
                };
                format!(
                    "Сводка за сутки:\n- новых ID: {n}\n- онлайн сейчас: {}\n- звонков сейчас: {}{relay}\n- банов активно: {}, новых за сутки: {}\n- источников под ограничением: {}",
                    s.online, s.calls, s.bans_active, s.bans_24h, s.throttled
                )
            }
        }
    }
}

fn human_secs(s: u64) -> String {
    match s {
        0 => "бессрочно".into(),
        s if s < 3600 => format!("{} мин", s.div_ceil(60)),
        s if s < 2 * 86400 => format!("{} ч", s.div_ceil(3600)),
        s => format!("{} дн", s.div_ceil(86400)),
    }
}

/// Outage length: `2 мин 30 с`, `1 ч 5 мин`.
fn human_dur(s: u64) -> String {
    match s {
        s if s < 60 => format!("{s} с"),
        s if s < 3600 && s % 60 == 0 => format!("{} мин", s / 60),
        s if s < 3600 => format!("{} мин {} с", s / 60, s % 60),
        s => format!("{} ч {} мин", s / 3600, (s % 3600) / 60),
    }
}

/// `123 456 789` -> `123 *** ***` (no full IDs in messages).
pub fn mask_id(id: u32) -> String {
    let s = id.to_string();
    let head: String = s.chars().take(3).collect();
    format!("{head} *** ***")
}

/// `203.0.113.7` -> `203.0.113.x`; IPv6 keeps its first two groups.
pub fn mask_ip(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            format!("{}.{}.{}.x", o[0], o[1], o[2])
        }
        IpAddr::V6(v) => {
            let s = v.segments();
            format!("{:x}:{:x}::/32", s[0], s[1])
        }
    }
}

/// Counters exported on `/metrics` (never the token).
#[derive(Default)]
pub struct AlertStats {
    pub sent: AtomicU64,
    pub failed: AtomicU64,
    pub dropped: AtomicU64,
    pub deduplicated: AtomicU64,
}

/// Cloneable handle; a disabled one ignores everything.
#[derive(Clone, Default)]
pub struct Alerts {
    tx: Option<mpsc::Sender<Event>>,
    pub stats: Arc<AlertStats>,
}

/// Where and how messages go (shared by the worker and `--alerts-test`).
#[derive(Clone, Debug)]
pub struct Sender {
    base: String,
    chat_id: String,
    token: Token,
    label: String,
}

impl Sender {
    pub fn new(cfg: &AlertsConfig, label: &str) -> Result<Sender, String> {
        let token = Token::from_file(&cfg.telegram_bot_token_file)?;
        Sender::with_token(cfg, label, token)
    }

    pub fn with_token(cfg: &AlertsConfig, label: &str, token: Token) -> Result<Sender, String> {
        let chat = cfg.telegram_chat_id.trim();
        let chat_ok = !chat.is_empty()
            && chat.len() <= 64
            && (chat
                .strip_prefix('-')
                .unwrap_or(chat)
                .bytes()
                .all(|c| c.is_ascii_digit())
                || chat.strip_prefix('@').is_some_and(|c| {
                    !c.is_empty() && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                }));
        if !chat_ok {
            return Err("alerts.telegram_chat_id must be a number or @channel".into());
        }
        let label = if cfg.label.trim().is_empty() {
            label.trim().to_owned()
        } else {
            cfg.label.trim().to_owned()
        };
        Ok(Sender {
            base: cfg.api_base.trim().trim_end_matches('/').to_owned(),
            chat_id: chat.to_owned(),
            token,
            label: label.chars().take(32).collect(),
        })
    }

    fn body(&self, text: &str) -> String {
        let full = if self.label.is_empty() {
            format!("ArchDesk: {text}")
        } else {
            format!("ArchDesk [{}]: {text}", self.label)
        };
        format!(
            "{{\"chat_id\":\"{}\",\"text\":\"{}\",\"disable_web_page_preview\":true}}",
            json_escape(&self.chat_id),
            json_escape(&full)
        )
    }

    /// Sends one message now; the error text never contains the token.
    pub async fn deliver(&self, text: &str) -> Result<(), String> {
        let url = format!("{}/bot{}/sendMessage", self.base, self.token.0);
        let body = self.body(text);
        let r = tokio::time::timeout(SEND_TIMEOUT, async {
            if let Some(rest) = url.strip_prefix("http://") {
                post_plain(rest, &body).await
            } else {
                post_curl(&url, &body).await
            }
        })
        .await
        .unwrap_or_else(|_| Err("timeout".into()));
        r.map_err(|e| self.token.scrub(&e))
    }
}

pub fn json_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o
}

/// A value for a curl config file line (`key = "value"`).
pub fn curl_quote(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

/// The curl config (stdin) for one POST: the token stays off the command line.
pub fn curl_config(url: &str, body: &str) -> String {
    format!(
        "url = {}\nheader = \"Content-Type: application/json\"\ndata-binary = {}\n",
        curl_quote(url),
        curl_quote(body)
    )
}

fn reply_ok(status: u16, body: &[u8]) -> Result<(), String> {
    let text = String::from_utf8_lossy(body);
    if status == 200 && text.contains("\"ok\":true") {
        Ok(())
    } else {
        // Telegram's own description (no token in it); bounded.
        let d: String = text.chars().take(160).collect();
        Err(format!("HTTP {status}: {d}"))
    }
}

async fn post_curl(url: &str, body: &str) -> Result<(), String> {
    use std::process::Stdio;
    let mut child = tokio::process::Command::new("curl")
        .args(["-sS", "--max-time", "12", "-w", "\n%{http_code}", "-K", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("curl not available: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(curl_config(url, body).as_bytes())
            .await
            .map_err(|e| format!("curl stdin: {e}"))?;
    }
    let out = child
        .wait_with_output()
        .await
        .map_err(|e| format!("curl: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let (resp, code) = stdout.rsplit_once('\n').unwrap_or(("", &stdout));
    let status: u16 = code.trim().parse().unwrap_or(0);
    if status == 0 {
        let e: String = String::from_utf8_lossy(&out.stderr)
            .chars()
            .take(160)
            .collect();
        return Err(format!("curl failed: {}", e.trim()));
    }
    reply_ok(status, resp.as_bytes())
}

/// Minimal HTTP/1.1 POST (`host[:port]/path`, no TLS).
async fn post_plain(rest: &str, body: &str) -> Result<(), String> {
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    let addr = if hostport.contains(':') && !hostport.ends_with(']') {
        hostport.to_owned()
    } else {
        format!("{hostport}:80")
    };
    let mut s = tokio::net::TcpStream::connect(&addr)
        .await
        .map_err(|e| format!("connect: {e}"))?;
    let head = format!(
        "POST {path} HTTP/1.1\r\nHost: {hostport}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes())
        .await
        .map_err(|e| format!("write: {e}"))?;
    s.write_all(body.as_bytes())
        .await
        .map_err(|e| format!("write: {e}"))?;
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = s.read(&mut chunk).await.map_err(|e| format!("read: {e}"))?;
        if n == 0 || buf.len() + n > MAX_REPLY {
            buf.extend_from_slice(&chunk[..n.min(MAX_REPLY.saturating_sub(buf.len()))]);
            break;
        }
        buf.extend_from_slice(&chunk[..n]);
    }
    let status: u16 = buf
        .get(9..12)
        .and_then(|b| std::str::from_utf8(b).ok())
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let body_at = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map_or(buf.len(), |i| i + 4);
    reply_ok(status, &buf[body_at..])
}

impl Alerts {
    pub fn disabled() -> Alerts {
        Alerts::default()
    }

    /// Configured `[alerts]` must be usable (token file readable, not empty,
    /// a bot token; chat id valid). The server refuses to start otherwise,
    /// and `--check-config` reports the same error. Disabled = `Ok`.
    pub fn check(cfg: &AlertsConfig) -> Result<(), String> {
        if !cfg.enabled() {
            return Ok(());
        }
        Sender::new(cfg, "").map(|_| ())
    }

    /// Starts the worker (inside a tokio runtime). Disabled config = disabled handle.
    pub fn start(cfg: &AlertsConfig, label: &str) -> Result<Alerts, String> {
        if !cfg.enabled() {
            return Ok(Alerts::disabled());
        }
        let sender = Sender::new(cfg, label)?;
        Ok(Alerts::spawn(sender, cfg))
    }

    /// Worker with an explicit sender (tests).
    pub fn spawn(sender: Sender, cfg: &AlertsConfig) -> Alerts {
        let (tx, rx) = mpsc::channel(QUEUE);
        let stats = Arc::new(AlertStats::default());
        let w = Worker {
            sender,
            rate: Rate::per_min(cfg.max_per_min, cfg.max_per_min),
            dedup: Duration::from_secs(cfg.dedup_secs),
            stats: Arc::clone(&stats),
        };
        tokio::spawn(w.run(rx));
        Alerts {
            tx: Some(tx),
            stats,
        }
    }

    pub fn enabled(&self) -> bool {
        self.tx.is_some()
    }

    /// Queues an event; never blocks (a full queue drops it).
    pub fn send(&self, ev: Event) {
        if let Some(tx) = &self.tx
            && tx.try_send(ev).is_err()
        {
            self.stats.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn render_metrics(&self) -> String {
        let c = |a: &AtomicU64| a.load(Ordering::Relaxed);
        format!(
            "# TYPE archdesk_alerts_total counter\narchdesk_alerts_total{{result=\"sent\"}} {}\narchdesk_alerts_total{{result=\"failed\"}} {}\narchdesk_alerts_total{{result=\"dropped\"}} {}\narchdesk_alerts_total{{result=\"deduplicated\"}} {}\n",
            c(&self.stats.sent),
            c(&self.stats.failed),
            c(&self.stats.dropped),
            c(&self.stats.deduplicated)
        )
    }
}

struct Worker {
    sender: Sender,
    rate: Rate,
    dedup: Duration,
    stats: Arc<AlertStats>,
}

/// Dedup / rate-limit state, separate from I/O so it can be tested.
pub struct Gate {
    rate: Rate,
    dedup: Duration,
    bucket: Bucket,
    /// key -> (first seen, repeats since, title)
    seen: HashMap<String, (Instant, u32, &'static str)>,
    pending: VecDeque<String>,
    overflow: u32,
}

impl Gate {
    pub fn new(rate: Rate, dedup: Duration, now: Instant) -> Gate {
        Gate {
            rate,
            dedup,
            bucket: Bucket::new(rate, now),
            seen: HashMap::new(),
            pending: VecDeque::new(),
            overflow: 0,
        }
    }

    /// Takes an event; `false` when it was a repeat (counted, not queued).
    pub fn push(&mut self, ev: &Event, now: Instant) -> bool {
        let key = ev.key();
        if let Some(e) = self.seen.get_mut(&key)
            && now.saturating_duration_since(e.0) < self.dedup
            && !matches!(ev, Event::Test)
        {
            e.1 += 1;
            return false;
        }
        if self.seen.len() >= DEDUP_KEYS {
            // Oldest key goes (bounded memory).
            if let Some(k) = self
                .seen
                .iter()
                .min_by_key(|(_, v)| v.0)
                .map(|(k, _)| k.clone())
            {
                self.seen.remove(&k);
            }
        }
        self.seen.insert(key, (now, 0, ev.title()));
        self.queue(ev.text());
        true
    }

    fn queue(&mut self, text: String) {
        if self.pending.len() >= PENDING {
            self.overflow += 1;
        } else {
            self.pending.push_back(text);
        }
    }

    /// Expired dedup windows with repeats become one digest line.
    pub fn tick(&mut self, now: Instant) {
        let dedup = self.dedup;
        let mut digest = Vec::new();
        self.seen.retain(|_, (at, n, title)| {
            if now.saturating_duration_since(*at) < dedup {
                return true;
            }
            if *n > 0 {
                digest.push(format!("{title}: ещё {n}"));
            }
            false
        });
        if !digest.is_empty() {
            digest.sort();
            self.queue(format!(
                "Повторы за {} мин: {}.",
                dedup.as_secs().div_ceil(60),
                digest.join("; ")
            ));
        }
        if self.overflow > 0 && self.pending.len() < PENDING {
            let n = std::mem::take(&mut self.overflow);
            self.pending
                .push_back(format!("Пропущено сообщений из-за лимита: {n}."));
        }
    }

    /// The next message allowed by the rate limit.
    pub fn next(&mut self, now: Instant) -> Option<String> {
        if self.pending.is_empty() || self.bucket.take(self.rate, now).is_err() {
            return None;
        }
        self.pending.pop_front()
    }
}

impl Worker {
    async fn run(self, mut rx: mpsc::Receiver<Event>) {
        let mut gate = Gate::new(self.rate, self.dedup, Instant::now());
        let mut tick = tokio::time::interval(Duration::from_secs(5));
        loop {
            tokio::select! {
                ev = rx.recv() => match ev {
                    Some(ev) => {
                        if !gate.push(&ev, Instant::now()) {
                            self.stats.deduplicated.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    None => break,
                },
                _ = tick.tick() => gate.tick(Instant::now()),
            }
            while let Some(text) = gate.next(Instant::now()) {
                match self.sender.deliver(&text).await {
                    Ok(()) => {
                        self.stats.sent.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => {
                        self.stats.failed.fetch_add(1, Ordering::Relaxed);
                        tracing::debug!(error = %e, "alert not delivered");
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(base: &str) -> AlertsConfig {
        AlertsConfig {
            telegram_chat_id: "-100123".into(),
            telegram_bot_token_file: "unused".into(),
            api_base: base.into(),
            max_per_min: 2,
            dedup_secs: 60,
            ..AlertsConfig::default()
        }
    }

    const TOKEN: &str = "123456:AAbb-cc_DD";

    #[test]
    fn token_is_checked_and_never_printed() {
        assert!(Token::parse("garbage").is_err());
        assert!(Token::parse("12:ab cd").is_err());
        assert!(Token::parse(":abc").is_err());
        let t = Token::parse(&format!(" {TOKEN}\n")).unwrap();
        assert_eq!(format!("{t:?}"), "***");
        assert_eq!(t.scrub(&format!("x {TOKEN} y")), "x *** y");
        let s = Sender::with_token(&cfg("http://127.0.0.1:1"), "main", t).unwrap();
        assert!(!format!("{s:?}").contains("AAbb"));
        // Chat id must be numeric or @channel.
        let mut c = cfg("http://x");
        c.telegram_chat_id = "1; rm".into();
        assert!(Sender::with_token(&c, "", Token::parse(TOKEN).unwrap()).is_err());
    }

    /// Configured alerts with a missing, empty or malformed token file are a
    /// configuration error naming `alerts.telegram_bot_token_file` (never the
    /// file's contents); without `[alerts]` nothing is read.
    #[test]
    fn check_refuses_an_unusable_token_file() {
        let dir = std::env::temp_dir().join(format!("archdesk-alerts-tok-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = |n: &str| dir.join(n).to_string_lossy().into_owned();
        let with_file = |p: String| AlertsConfig {
            telegram_bot_token_file: p,
            ..cfg("https://api.telegram.org")
        };
        // Missing.
        let e = Alerts::check(&with_file(path("missing.token"))).unwrap_err();
        assert!(e.starts_with("alerts.telegram_bot_token_file "), "{e}");
        assert!(
            e.contains("missing.token") && e.contains("cannot read"),
            "{e}"
        );
        // Empty after trimming.
        std::fs::write(dir.join("empty.token"), " \r\n\t\n").unwrap();
        let e = Alerts::check(&with_file(path("empty.token"))).unwrap_err();
        assert!(e.starts_with("alerts.telegram_bot_token_file "), "{e}");
        assert!(e.contains("empty"), "{e}");
        // Not a bot token: the error never echoes the contents.
        std::fs::write(dir.join("bad.token"), "not-a-token-QWERTY").unwrap();
        let e = Alerts::check(&with_file(path("bad.token"))).unwrap_err();
        assert!(e.starts_with("alerts.telegram_bot_token_file "), "{e}");
        assert!(!e.contains("QWERTY"), "{e}");
        // A usable file passes; alerts off never reads the file.
        std::fs::write(dir.join("ok.token"), format!("{TOKEN}\n")).unwrap();
        Alerts::check(&with_file(path("ok.token"))).unwrap();
        let off = AlertsConfig {
            telegram_chat_id: String::new(),
            ..with_file(path("missing.token"))
        };
        Alerts::check(&off).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn curl_config_and_json_are_escaped() {
        assert_eq!(json_escape("a\"b\\c\nd"), "a\\\"b\\\\c\\nd");
        let cfgtext = curl_config("https://h/bot1:x/sendMessage", "{\"t\":\"a\\nb\"}");
        assert!(cfgtext.contains("url = \"https://h/bot1:x/sendMessage\""));
        assert!(cfgtext.contains("data-binary = \"{\\\"t\\\":\\\"a\\\\nb\\\"}\""));
        assert_eq!(cfgtext.lines().count(), 3, "one line per option");
    }

    #[test]
    fn masking_and_texts_have_no_full_ids() {
        assert_eq!(mask_id(123_456_789), "123 *** ***");
        assert_eq!(mask_ip("203.0.113.7".parse().unwrap()), "203.0.113.x");
        assert_eq!(mask_ip("2001:db8:1:2::5".parse().unwrap()), "2001:db8::/32");
        let t = Event::Ban {
            key: "ip:203.0.113.x".into(),
            secs: 3600,
            reason: "всплеск регистраций".into(),
            manual: false,
        }
        .text();
        assert!(t.contains("1 ч") && t.contains("203.0.113.x"), "{t}");
        let s = Event::DailySummary(Summary {
            new_ids: Some(5),
            ..Summary::default()
        })
        .text();
        assert!(s.contains("новых ID: 5"), "{s}");
        let up = Event::NodeUp {
            name: "RU".into(),
            outage_secs: 270,
            loss_pct: 12,
        }
        .text();
        assert!(
            up.contains("простой ~4 мин 30 с") && up.contains("12%"),
            "{up}"
        );
        let still = Event::NodeStillDown {
            name: "RU".into(),
            outage_secs: 3900,
        }
        .text();
        assert!(still.contains("1 ч 5 мин"), "{still}");
    }

    /// Same key within the window is counted once and later reported as a
    /// digest; the rate limit folds the overflow into one line.
    #[test]
    fn gate_deduplicates_and_rate_limits() {
        let t0 = Instant::now();
        let mut g = Gate::new(Rate::per_min(2, 2), Duration::from_secs(60), t0);
        let down = Event::NodeDown {
            name: "n1".into(),
            outage_secs: 150,
            loss_pct: 80,
        };
        assert!(g.push(&down, t0));
        assert!(!g.push(&down, t0));
        assert!(!g.push(&down, t0 + Duration::from_secs(10)));
        assert!(g.push(
            &Event::NodeUp {
                name: "n1".into(),
                outage_secs: 200,
                loss_pct: 70,
            },
            t0
        ));
        assert!(g.push(&Event::Test, t0));
        // Two tokens: two messages now, the third waits.
        assert!(g.next(t0).is_some());
        assert!(g.next(t0).is_some());
        assert!(g.next(t0).is_none());
        assert!(g.next(t0 + Duration::from_secs(30)).is_some());
        // Window over: one digest line for the two repeats.
        g.tick(t0 + Duration::from_secs(61));
        let d = g.next(t0 + Duration::from_secs(90)).unwrap();
        assert!(d.contains("узел недоступен: ещё 2"), "{d}");
        // Overflow beyond PENDING becomes one line.
        let mut g = Gate::new(Rate::per_min(1, 1), Duration::from_secs(60), t0);
        for i in 0..(PENDING + 5) {
            g.push(
                &Event::Error {
                    what: format!("e{i}"),
                },
                t0,
            );
        }
        while g.pending.len() > 1 {
            g.pending.pop_front();
        }
        g.tick(t0);
        assert!(
            g.pending
                .iter()
                .any(|m| m.contains("Пропущено сообщений из-за лимита: 5"))
        );
    }

    /// Local mock of the Bot API: the request has the token in the path only,
    /// the JSON body has the chat id and the Russian text; failures are errors
    /// without the token.
    #[tokio::test]
    async fn delivers_to_a_local_mock() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        let srv = tokio::spawn(async move {
            let mut got = Vec::new();
            for reply in ["{\"ok\":true}", "{\"ok\":false,\"description\":\"bad\"}"] {
                let (mut s, _) = l.accept().await.unwrap();
                let mut buf = vec![0u8; 8192];
                let mut n = 0;
                loop {
                    let k = s.read(&mut buf[n..]).await.unwrap();
                    n += k;
                    if k == 0 {
                        break;
                    }
                    let text = String::from_utf8_lossy(&buf[..n]).to_string();
                    if let Some(i) = text.find("\r\n\r\n") {
                        let len: usize = text
                            .lines()
                            .find_map(|l| l.strip_prefix("Content-Length: "))
                            .unwrap()
                            .trim()
                            .parse()
                            .unwrap();
                        if n >= i + 4 + len || k == 0 {
                            break;
                        }
                    }
                }
                got.push(String::from_utf8_lossy(&buf[..n]).to_string());
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                s.write_all(resp.as_bytes()).await.unwrap();
            }
            got
        });
        let s = Sender::with_token(
            &cfg(&format!("http://{addr}")),
            "main",
            Token::parse(TOKEN).unwrap(),
        )
        .unwrap();
        s.deliver(&Event::Test.text()).await.unwrap();
        let e = s.deliver("второе").await.unwrap_err();
        assert!(e.contains("bad") && !e.contains("AAbb"), "{e}");
        let reqs = srv.await.unwrap();
        assert!(reqs[0].starts_with(&format!("POST /bot{TOKEN}/sendMessage HTTP/1.1")));
        assert!(reqs[0].contains("\"chat_id\":\"-100123\""));
        assert!(reqs[0].contains("ArchDesk [main]: Тестовое сообщение"));
        // Nothing listening: an error, no token in it.
        let dead = Sender::with_token(&cfg("http://127.0.0.1:1"), "", Token::parse(TOKEN).unwrap())
            .unwrap();
        let e = dead.deliver("x").await.unwrap_err();
        assert!(!e.contains("AAbb"), "{e}");
    }

    /// The worker never blocks the caller and delivers through the gate.
    #[tokio::test]
    async fn worker_delivers_and_counts() {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let mut buf = vec![0u8; 8192];
                let _ = s.read(&mut buf).await;
                let r = "{\"ok\":true}";
                let _ = s
                    .write_all(
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{r}", r.len())
                            .as_bytes(),
                    )
                    .await;
            }
        });
        let c = cfg(&format!("http://{addr}"));
        let a = Alerts::spawn(
            Sender::with_token(&c, "", Token::parse(TOKEN).unwrap()).unwrap(),
            &c,
        );
        for _ in 0..3 {
            a.send(Event::NodeDown {
                name: "n".into(),
                outage_secs: 120,
                loss_pct: 100,
            });
        }
        for _ in 0..200 {
            if a.stats.sent.load(Ordering::Relaxed) >= 1
                && a.stats.deduplicated.load(Ordering::Relaxed) >= 2
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(a.stats.sent.load(Ordering::Relaxed), 1);
        assert_eq!(a.stats.deduplicated.load(Ordering::Relaxed), 2);
        assert!(!a.render_metrics().contains("AAbb"));
        // A disabled handle ignores everything.
        Alerts::disabled().send(Event::Test);
    }
}
