//! Unattended access (M5) — platform-independent logic, unit-tested:
//! audit log, persistent lockout of trusted devices, host policy, the helper
//! supervisor state machine (which Windows session to capture, when to
//! (re)launch or stop the helper) and RDP-session reporting.
//!
//! The Windows glue lives in `service_win.rs` / `helper_win.rs`.

use std::collections::{BTreeSet, HashMap};
use std::io::Write;
use std::path::{Path, PathBuf};

use archdesk_config::config::{ClientConfig, TrustedDevice, UnattendedConfig};

// ------------------------------------------------------------------ audit log

pub const AUDIT_FILE: &str = "audit.log";

/// Also send every audit line here (the service: Windows Event Log).
pub static EVENT_SINK: std::sync::OnceLock<fn(&str)> = std::sync::OnceLock::new();
const AUDIT_MAX_BYTES: u64 = 1024 * 1024;

/// `YYYY-MM-DD HH:MM:SS` (UTC) for a Unix time in milliseconds.
pub fn utc(ms: u64) -> String {
    let secs = ms / 1000;
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil from days (Howard Hinnant), valid for 1970..
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

/// One audit record: every connection attempt and session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditEntry {
    pub ts_ms: u64,
    /// Controller device ID (0 = not applicable, e.g. service events).
    pub controller: u32,
    /// attempt | accepted | refused | ended | service
    pub event: String,
    /// p2p / relay-udp / relay-wss / - .
    pub path: String,
    pub result: String,
}

impl AuditEntry {
    pub fn new(controller: u32, event: &str, path: &str, result: &str) -> Self {
        AuditEntry {
            ts_ms: archdesk_config::now_ms(),
            controller,
            event: event.into(),
            path: if path.is_empty() {
                "-".into()
            } else {
                path.into()
            },
            result: result.into(),
        }
    }

    /// Tab-separated line (tabs/newlines in fields are replaced).
    pub fn line(&self) -> String {
        let clean = |s: &str| s.replace(['\t', '\r', '\n'], " ");
        let who = match archdesk_proto::DeviceId::from_u32(self.controller) {
            Ok(d) => d.to_string(),
            Err(_) if self.controller == 0 => "-".into(),
            Err(_) => self.controller.to_string(),
        };
        format!(
            "{} UTC\t{}\t{}\t{}\t{}",
            utc(self.ts_ms),
            who,
            clean(&self.event),
            clean(&self.path),
            clean(&self.result)
        )
    }
}

/// Append-only audit file with one rotation (`audit.log.1`).
#[derive(Debug, Clone)]
pub struct Audit {
    path: PathBuf,
    max_bytes: u64,
}

impl Audit {
    pub fn new(path: PathBuf) -> Self {
        Audit {
            path,
            max_bytes: AUDIT_MAX_BYTES,
        }
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn write(&self, e: &AuditEntry) {
        tracing::info!(target: "audit", "{}", e.line());
        if let Some(sink) = EVENT_SINK.get() {
            sink(&e.line());
        }
        if std::fs::metadata(&self.path).is_ok_and(|m| m.len() > self.max_bytes) {
            let _ = std::fs::rename(&self.path, self.path.with_extension("log.1"));
        }
        let r = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .and_then(|mut f| writeln!(f, "{}", e.line()));
        if let Err(err) = r {
            tracing::warn!(error = %err, path = %self.path.display(), "audit log write failed");
        }
    }
}

/// The last `n` lines of an audit file (empty when missing).
pub fn audit_tail(path: &Path, n: usize) -> Vec<String> {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..]
        .iter()
        .map(|s| (*s).to_owned())
        .collect()
}

// -------------------------------------------------------------------- lockout

pub const LOCKOUT_FILE: &str = "lockout.txt";
const DAY_MS: u64 = 86_400_000;

/// Wrong permanent passwords of trusted devices: 5 in a row -> exponential
/// backoff (10 s .. ~10 min); `max_per_day` within 24 h -> unattended access
/// for that device is suspended until cleared locally (ARCHITECTURE §5.6).
/// Persisted, so a service restart does not reset it.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Lockout {
    /// Failure timestamps (ms) within the last 24 h.
    fails: HashMap<u32, Vec<u64>>,
    /// Consecutive failures and the time until which the device is blocked.
    streak: HashMap<u32, (u32, u64)>,
    suspended: BTreeSet<u32>,
}

impl Lockout {
    pub fn check(&self, peer: u32, now_ms: u64) -> Result<(), (String, u32)> {
        if self.suspended.contains(&peer) {
            return Err((
                "device suspended after too many wrong passwords (clear it on the host)".into(),
                0,
            ));
        }
        if let Some(&(n, until)) = self.streak.get(&peer)
            && n >= 5
            && now_ms < until
        {
            return Err((
                "too many wrong passwords; try again later".into(),
                u32::try_from(until - now_ms).unwrap_or(u32::MAX),
            ));
        }
        Ok(())
    }

    /// Records a password result; true when the device just got suspended.
    pub fn note(&mut self, peer: u32, ok: bool, now_ms: u64, max_per_day: u32) -> bool {
        if ok {
            self.streak.remove(&peer);
            return false;
        }
        let v = self.fails.entry(peer).or_default();
        v.retain(|t| now_ms.saturating_sub(*t) < DAY_MS);
        v.push(now_ms);
        let day = v.len() as u32;
        let s = self.streak.entry(peer).or_insert((0, 0));
        s.0 += 1;
        if s.0 >= 5 {
            s.1 = now_ms + (10_000u64 << (s.0 - 5).min(6));
        }
        day >= max_per_day.max(1) && self.suspended.insert(peer)
    }

    #[cfg(test)]
    pub fn is_suspended(&self, peer: u32) -> bool {
        self.suspended.contains(&peer)
    }

    #[cfg(test)]
    pub fn clear(&mut self, peer: u32) {
        self.fails.remove(&peer);
        self.streak.remove(&peer);
        self.suspended.remove(&peer);
    }

    #[cfg(test)]
    pub fn clear_all(&mut self) {
        *self = Lockout::default();
    }

    /// Text form: `s <id>` (suspended), `f <id> <ms>` (failure), `k <id> <n> <until>` (streak).
    pub fn to_text(&self) -> String {
        let mut out = String::new();
        for id in &self.suspended {
            out += &format!("s {id}\n");
        }
        let mut ids: Vec<_> = self.fails.keys().copied().collect();
        ids.sort_unstable();
        for id in ids {
            for t in &self.fails[&id] {
                out += &format!("f {id} {t}\n");
            }
        }
        let mut ks: Vec<_> = self.streak.iter().collect();
        ks.sort_unstable();
        for (id, (n, until)) in ks {
            out += &format!("k {id} {n} {until}\n");
        }
        out
    }

    pub fn from_text(s: &str) -> Lockout {
        let mut l = Lockout::default();
        for line in s.lines() {
            let p: Vec<&str> = line.split_whitespace().collect();
            let n = |i: usize| p.get(i).and_then(|v| v.parse::<u64>().ok());
            match (p.first().copied(), n(1)) {
                (Some("s"), Some(id)) => {
                    l.suspended.insert(id as u32);
                }
                (Some("f"), Some(id)) => {
                    if let Some(t) = n(2) {
                        l.fails.entry(id as u32).or_default().push(t);
                    }
                }
                (Some("k"), Some(id)) => {
                    if let (Some(c), Some(u)) = (n(2), n(3)) {
                        l.streak.insert(id as u32, (c as u32, u));
                    }
                }
                _ => {}
            }
        }
        l
    }

    pub fn load(path: &Path) -> Lockout {
        Lockout::from_text(&std::fs::read_to_string(path).unwrap_or_default())
    }

    pub fn save(&self, path: &Path) {
        if let Err(e) = archdesk_config::write_atomic(path, self.to_text().as_bytes()) {
            tracing::warn!(error = %e, "saving the lockout state failed");
        }
    }
}

// --------------------------------------------------------------------- policy

/// Host policy for a trusted device before PAKE (service mode).
pub fn admit(
    policy: &UnattendedConfig,
    lockout: &Lockout,
    peer: u32,
    now_ms: u64,
) -> Result<(), (String, u32)> {
    if !policy.allow {
        return Err(("unattended access is disabled on this PC".into(), 0));
    }
    lockout.check(peer, now_ms)
}

/// Shortest permanent password (Settings, CLI, password-only logins).
pub const PERMANENT_PW_MIN: usize = 10;
/// Why a device without a pinned key is refused while
/// `[unattended] allow_password_only` is off.
pub const NOT_PINNED: &str = "not a trusted device with a pinned key";
/// Name of the trusted entry of a device that proved the permanent password.
pub const ADDED_BY_PASSWORD: &str = "added by password";

/// May a device without a (matching) pinned key try the permanent password?
/// Only with `[unattended] allow_password_only` and a password long enough.
pub fn admit_new(policy: &UnattendedConfig, password: Option<&str>) -> Result<(), &'static str> {
    if !policy.allow_password_only {
        return Err(NOT_PINNED);
    }
    if password.is_none_or(|p| p.trim().chars().count() < PERMANENT_PW_MIN) {
        return Err("permanent password too short/not set");
    }
    Ok(())
}

/// `peer` has an entry with a key (its own check: the presented key differs).
pub fn has_key(cfg: &ClientConfig, peer: u32) -> bool {
    cfg.security
        .trusted
        .iter()
        .any(|d| d.id == peer && !d.key.is_empty())
}

/// What a proven permanent password did to the trusted devices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NewKey {
    /// The key was stored: the next logins are key-bound.
    Pinned,
    /// The ID has an entry with another key: nothing was changed.
    Changed,
}

/// Stores the authenticated key (hex) of a device that has just proven the
/// permanent password. Never replaces a key; never grants key-only logins
/// (an entry still without a key loses `no_password`).
pub fn pin_new(cfg: &mut ClientConfig, peer: u32, key_hex: &str, now_ms: u64) -> NewKey {
    let list = &mut cfg.security.trusted;
    if list
        .iter()
        .any(|d| d.id == peer && d.key.eq_ignore_ascii_case(key_hex))
    {
        return NewKey::Pinned;
    }
    if list.iter().any(|d| d.id == peer && !d.key.is_empty()) {
        return NewKey::Changed;
    }
    match list.iter_mut().find(|d| d.id == peer) {
        Some(d) => {
            d.key = key_hex.to_owned();
            d.no_password = false;
        }
        None => list.push(TrustedDevice {
            id: peer,
            key: key_hex.to_owned(),
            name: ADDED_BY_PASSWORD.into(),
            added_ms: now_ms,
            no_password: false,
        }),
    }
    NewKey::Pinned
}

/// "Revoke all trusted devices": clears the allow-list; returns how many were removed.
pub fn revoke_all(cfg: &mut ClientConfig) -> usize {
    let n = cfg.security.trusted.len();
    cfg.security.trusted.clear();
    n
}

/// Trusted devices usable for unattended access (key pinned).
pub fn pinned_devices(cfg: &ClientConfig) -> usize {
    cfg.security
        .trusted
        .iter()
        .filter(|d| d.key.len() == 64)
        .count()
}

// ------------------------------------------------------------ helper supervisor

/// Windows session id meaning "no console session" (WTSGetActiveConsoleSessionId).
pub const NO_SESSION: u32 = 0xFFFF_FFFF;

/// Session-change notifications (WTS_* of SERVICE_CONTROL_SESSIONCHANGE).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wts {
    ConsoleConnect(u32),
    ConsoleDisconnect(u32),
    RemoteConnect(u32),
    RemoteDisconnect(u32),
    Logon(u32),
    Logoff(u32),
    Lock(u32),
    Unlock(u32),
    Other(u32, u32),
}

impl Wts {
    /// From the `dwEventType` / session id of SERVICE_CONTROL_SESSIONCHANGE.
    pub fn from_raw(kind: u32, session: u32) -> Wts {
        match kind {
            1 => Wts::ConsoleConnect(session),
            2 => Wts::ConsoleDisconnect(session),
            3 => Wts::RemoteConnect(session),
            4 => Wts::RemoteDisconnect(session),
            5 => Wts::Logon(session),
            6 => Wts::Logoff(session),
            7 => Wts::Lock(session),
            8 => Wts::Unlock(session),
            k => Wts::Other(k, session),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SupIn {
    /// A controller session needs (true) / no longer needs (false) the helper.
    Want(bool),
    /// Current active console session (queried by the service on every event).
    Console(u32),
    Wts(Wts),
    /// The helper process exited or its pipe broke.
    HelperExited,
    Tick,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SupOut {
    /// Launch the helper into this session (never 0).
    Launch(u32),
    /// Stop the running helper.
    Kill,
    /// Something to log/report to the controller.
    Note(String),
}

/// Decides where the helper runs. Never session 0; the helper runs only while
/// a controller session wants it; it follows the console session across
/// logon/logoff/user switch/RDP connect without ending the controller session.
#[derive(Debug, Default)]
pub struct Supervisor {
    want: bool,
    console: Option<u32>,
    running: Option<u32>,
    fails: u32,
    retry_at_ms: u64,
}

impl Supervisor {
    pub fn running(&self) -> Option<u32> {
        self.running
    }

    pub fn wanted(&self) -> bool {
        self.want
    }

    pub fn step(&mut self, ev: SupIn, now_ms: u64) -> Vec<SupOut> {
        let mut out = Vec::new();
        match ev {
            SupIn::Want(w) => {
                if w && !self.want {
                    self.fails = 0;
                    self.retry_at_ms = 0;
                }
                self.want = w;
            }
            SupIn::Console(s) => {
                self.console = (s != 0 && s != NO_SESSION).then_some(s);
            }
            SupIn::Wts(w) => match w {
                Wts::Lock(s) if Some(s) == self.console => {
                    out.push(SupOut::Note(format!("session {s} locked (secure desktop)")))
                }
                Wts::Unlock(s) if Some(s) == self.console => {
                    out.push(SupOut::Note(format!("session {s} unlocked")))
                }
                Wts::RemoteConnect(s) => out.push(SupOut::Note(format!(
                    "session {s} connected over RDP: the console shows the login screen"
                ))),
                Wts::RemoteDisconnect(s) => {
                    out.push(SupOut::Note(format!("RDP session {s} disconnected")))
                }
                Wts::Logoff(s) => out.push(SupOut::Note(format!("user logged off session {s}"))),
                Wts::Logon(s) => out.push(SupOut::Note(format!("user logged on in session {s}"))),
                _ => {}
            },
            SupIn::HelperExited => {
                if self.running.take().is_some() && self.want {
                    self.fails += 1;
                    let backoff = (500u64 << self.fails.min(5)).min(10_000);
                    self.retry_at_ms = now_ms + backoff;
                    out.push(SupOut::Note(format!(
                        "helper exited; restarting in {} ms",
                        backoff
                    )));
                }
            }
            SupIn::Tick => {}
        }
        // Reconcile.
        if !self.want {
            if self.running.take().is_some() {
                out.push(SupOut::Kill);
            }
            return out;
        }
        if let Some(r) = self.running
            && Some(r) != self.console
        {
            out.push(SupOut::Kill);
            self.running = None;
            if let Some(c) = self.console {
                out.push(SupOut::Note(format!(
                    "console moved from session {r} to {c}: re-attaching capture"
                )));
            }
        }
        if self.running.is_none()
            && let Some(c) = self.console
            && now_ms >= self.retry_at_ms
        {
            out.push(SupOut::Launch(c));
            self.running = Some(c);
        }
        out
    }
}

// ------------------------------------------------------ notifier agent (1.12)

/// Exit code of `--tray-agent` when the user turned it off (no restart
/// until that session logs off / a new logon).
pub const AGENT_EXIT_DISABLED: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgIn {
    /// `[calls] notifier` policy of the service (on by default).
    Enabled(bool),
    /// Active console session and whether a user is logged on there.
    Console {
        session: u32,
        user: bool,
    },
    Wts(Wts),
    /// The agent process ended with this exit code.
    Exited(u32),
}

/// Keeps one notifier agent (`ArchDesk.exe --tray-agent`) in the console
/// session while a user is logged on there: started at logon / session
/// switch, restarted with backoff when it crashes, stopped when the console
/// moves; an agent the user turned off stays off for that logon.
#[derive(Debug)]
pub struct AgentSup {
    enabled: bool,
    console: Option<u32>,
    user: bool,
    running: Option<u32>,
    off_for: Option<u32>,
    fails: u32,
    retry_at_ms: u64,
}

impl Default for AgentSup {
    fn default() -> Self {
        AgentSup {
            enabled: true,
            console: None,
            user: false,
            running: None,
            off_for: None,
            fails: 0,
            retry_at_ms: 0,
        }
    }
}

impl AgentSup {
    #[cfg(test)]
    pub fn running(&self) -> Option<u32> {
        self.running
    }

    /// One line for the public status (`--service-status`).
    pub fn describe(&self) -> String {
        match (self.running, self.console) {
            (Some(s), _) => format!("agent in session {s}"),
            _ if !self.enabled => "off (service policy)".into(),
            (None, Some(c)) if self.off_for == Some(c) => "off (turned off by the user)".into(),
            (None, Some(_)) if !self.user => "none (no user logged on)".into(),
            (None, None) => "none (no console session)".into(),
            (None, Some(_)) => format!("restarting (attempt {})", self.fails + 1),
        }
    }

    pub fn step(&mut self, ev: AgIn, now_ms: u64) -> Vec<SupOut> {
        let mut out = Vec::new();
        match ev {
            AgIn::Enabled(e) => self.enabled = e,
            AgIn::Console { session, user } => {
                self.console = (session != 0 && session != NO_SESSION).then_some(session);
                self.user = user;
            }
            AgIn::Wts(Wts::Logoff(s)) => {
                if self.console == Some(s) {
                    self.user = false; // until the next console query says otherwise
                }
                if self.running == Some(s) {
                    // The process ends with the session; nothing to restart.
                    self.running = None;
                }
                if self.off_for == Some(s) {
                    self.off_for = None;
                }
                self.fails = 0;
                self.retry_at_ms = 0;
            }
            AgIn::Wts(Wts::Logon(s)) => {
                if self.off_for == Some(s) {
                    self.off_for = None;
                }
                self.fails = 0;
                self.retry_at_ms = 0;
            }
            AgIn::Wts(_) => {}
            AgIn::Exited(code) => {
                if let Some(s) = self.running.take() {
                    if code == AGENT_EXIT_DISABLED {
                        self.off_for = Some(s);
                        out.push(SupOut::Note(format!(
                            "notifier turned off by the user in session {s}"
                        )));
                    } else {
                        self.fails += 1;
                        let backoff = (1000u64 << self.fails.min(6)).min(60_000);
                        self.retry_at_ms = now_ms + backoff;
                        out.push(SupOut::Note(format!(
                            "notifier exited ({code}); restarting in {backoff} ms"
                        )));
                    }
                }
            }
        }
        let want =
            self.enabled && self.user && self.console.is_some() && self.off_for != self.console;
        if let Some(r) = self.running
            && (!want || Some(r) != self.console)
        {
            out.push(SupOut::Kill);
            self.running = None;
        }
        if want
            && self.running.is_none()
            && now_ms >= self.retry_at_ms
            && let Some(c) = self.console
        {
            out.push(SupOut::Launch(c));
            self.running = Some(c);
        }
        out
    }
}

// --------------------------------------------------------------- RDP sessions

/// State of a Windows session as reported by WTSEnumerateSessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WinSession {
    pub id: u32,
    /// WTS_CONNECTSTATE_CLASS: 0 active, 4 disconnected, ...
    pub state: u32,
    pub user: String,
    /// Remote (RDP) session rather than the console.
    pub remote: bool,
}

/// What the controller should be told about RDP sessions, and the session to
/// reconnect to the console when the (opt-in) policy allows it.
pub fn rdp_report(
    sessions: &[WinSession],
    console: u32,
    reconnect: bool,
) -> (Option<String>, Option<u32>) {
    let console_user = sessions
        .iter()
        .find(|s| s.id == console)
        .is_some_and(|s| !s.user.is_empty());
    if console_user {
        return (None, None);
    }
    let rdp = sessions
        .iter()
        .find(|s| s.id != 0 && s.id != console && !s.user.is_empty() && (s.state == 4 || s.remote));
    match rdp {
        Some(s) if s.state == 4 && reconnect => (
            Some(format!(
                "user {} is in disconnected RDP session {}: moving it to the console",
                s.user, s.id
            )),
            Some(s.id),
        ),
        Some(s) if s.state == 4 => (
            Some(format!(
                "user {} is in a disconnected RDP session ({}); the console shows the login screen. Log on there, or enable \"reconnect RDP session to console\" on the host.",
                s.user, s.id
            )),
            None,
        ),
        Some(s) => (
            Some(format!(
                "user {} is connected over RDP (session {}); the console shows the login screen",
                s.user, s.id
            )),
            None,
        ),
        None => (None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
    fn record(s: &str) {
        SEEN.lock().unwrap().push(s.to_owned());
    }

    /// Every audit line also goes to the event sink (the service sets the
    /// Windows Event Log there).
    #[test]
    fn audit_lines_reach_the_event_sink() {
        let _ = EVENT_SINK.set(record);
        let p = std::env::temp_dir().join(format!("archdesk-ev-{}.log", std::process::id()));
        let a = Audit::new(p.clone());
        a.write(&AuditEntry::new(
            123_456_782,
            "session started",
            "relay",
            "ok",
        ));
        assert!(
            SEEN.lock()
                .unwrap()
                .iter()
                .any(|l| l.contains("session started"))
        );
        let _ = std::fs::remove_file(p);
    }
    #[test]
    fn utc_format() {
        assert_eq!(utc(0), "1970-01-01 00:00:00");
        assert_eq!(utc(1_760_443_200_000), "2025-10-14 12:00:00");
        assert_eq!(utc(951_782_400_000 + 3_661_000), "2000-02-29 01:01:01");
    }

    #[test]
    fn audit_lines_and_tail() {
        let dir = std::env::temp_dir().join(format!("archdesk-audit-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut a = Audit::new(dir.join(AUDIT_FILE));
        a.max_bytes = 300;
        for i in 0..10 {
            let mut e = AuditEntry::new(123_456_782, "attempt", "", &format!("r{i}\tx\ny"));
            e.ts_ms = 0;
            a.write(&e);
        }
        let tail = audit_tail(a.path(), 3);
        assert_eq!(tail.len(), 3);
        assert_eq!(
            tail[2],
            "1970-01-01 00:00:00 UTC\t123 456 782\tattempt\t-\tr9 x y"
        );
        assert!(dir.join("audit.log.1").exists(), "rotated");
        assert!(audit_tail(&dir.join("missing"), 5).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lockout_backoff_suspend_persist_and_clear() {
        let mut l = Lockout::default();
        let p = 7;
        for i in 0..4 {
            assert!(!l.note(p, false, 1000 + i, 20));
        }
        assert!(l.check(p, 2000).is_ok(), "4 failures: still allowed");
        l.note(p, false, 2000, 20);
        let (why, ms) = l.check(p, 2001).unwrap_err();
        assert!(why.contains("later") && ms > 9000, "{why} {ms}");
        assert!(l.check(p, 2000 + 10_001).is_ok(), "backoff expires");
        l.note(p, true, 20_000, 20);
        assert!(l.check(p, 20_001).is_ok(), "success resets the streak");
        // Daily limit: 3 per day in this test.
        let mut l = Lockout::default();
        assert!(!l.note(p, false, 0, 3));
        assert!(!l.note(p, false, 1, 3));
        assert!(l.note(p, false, 2, 3), "third failure suspends");
        assert!(l.is_suspended(p));
        assert!(l.check(p, DAY_MS * 10).unwrap_err().0.contains("suspended"));
        // Old failures fall out of the 24 h window.
        let mut w = Lockout::default();
        w.note(9, false, 0, 3);
        w.note(9, true, 1, 3);
        w.note(9, false, 2, 3);
        assert!(!w.note(9, false, DAY_MS + 5, 3), "first failure expired");
        // Persistence round trip.
        let back = Lockout::from_text(&l.to_text());
        assert_eq!(back, l);
        assert!(back.is_suspended(p));
        let mut c = back.clone();
        c.clear(p);
        assert!(c.check(p, 3).is_ok());
        let mut all = l.clone();
        all.clear_all();
        assert_eq!(all, Lockout::default());
    }

    #[test]
    fn policy_and_revoke() {
        let mut pol = UnattendedConfig::default();
        let l = Lockout::default();
        assert!(admit(&pol, &l, 5, 0).is_ok());
        pol.allow = false;
        assert!(admit(&pol, &l, 5, 0).unwrap_err().0.contains("disabled"));
        let mut cfg = ClientConfig::default();
        for (id, key) in [(1, "ab".repeat(32)), (2, String::new())] {
            cfg.security
                .trusted
                .push(archdesk_config::config::TrustedDevice {
                    id,
                    key,
                    ..Default::default()
                });
        }
        assert_eq!(pinned_devices(&cfg), 1);
        assert_eq!(revoke_all(&mut cfg), 2);
        assert!(cfg.security.trusted.is_empty());
        assert!(
            !UnattendedConfig::default().privacy_curtain,
            "curtain off by default"
        );
        assert!(!UnattendedConfig::default().reconnect_rdp_to_console);
        assert!(!UnattendedConfig::default().allow_sas);
    }

    /// Password-only logins: refused as before while the switch is off, and
    /// without a long enough permanent password.
    #[test]
    fn password_only_needs_the_switch_and_a_long_password() {
        let mut p = UnattendedConfig::default();
        assert_eq!(admit_new(&p, Some("long-enough-pw")), Err(NOT_PINNED));
        assert_eq!(admit_new(&p, None), Err(NOT_PINNED));
        p.allow_password_only = true;
        assert_eq!(admit_new(&p, Some("long-enough-pw")), Ok(()));
        assert_eq!(admit_new(&p, Some("0123456789")), Ok(()));
        for bad in [None, Some(""), Some("012345678"), Some("  012345678  ")] {
            assert!(
                admit_new(&p, bad)
                    .unwrap_err()
                    .contains("too short/not set")
            );
        }
    }

    #[test]
    fn proven_password_pins_a_new_key_but_never_replaces_one() {
        let (k1, k2) = ("ab".repeat(32), "cd".repeat(32));
        let mut c = ClientConfig::default();
        assert!(!has_key(&c, 5));
        assert_eq!(pin_new(&mut c, 5, &k1, 77), NewKey::Pinned);
        assert!(has_key(&c, 5));
        let d = c.security.trusted[0].clone();
        assert_eq!((d.id, &d.key, d.added_ms), (5, &k1, 77));
        assert_eq!(d.name, ADDED_BY_PASSWORD);
        assert!(!d.no_password);
        // The same key again: one entry.
        assert_eq!(pin_new(&mut c, 5, &k1, 78), NewKey::Pinned);
        // Another key under the same ID: the old entry stays as it was.
        assert_eq!(pin_new(&mut c, 5, &k2, 79), NewKey::Changed);
        assert_eq!(c.security.trusted, vec![d]);
        // An entry waiting for its key gets it, but not key-only access.
        c.security.trusted.push(TrustedDevice {
            id: 6,
            name: "phone".into(),
            no_password: true,
            ..Default::default()
        });
        assert_eq!(pin_new(&mut c, 6, &k2, 80), NewKey::Pinned);
        let d = &c.security.trusted[1];
        assert_eq!((d.key.as_str(), d.name.as_str()), (k2.as_str(), "phone"));
        assert!(!d.no_password);
        assert_eq!(c.security.trusted.len(), 2);
    }

    fn run(s: &mut Supervisor, evs: &[SupIn], now: u64) -> Vec<SupOut> {
        evs.iter().flat_map(|e| s.step(*e, now)).collect()
    }

    #[test]
    fn supervisor_runs_helper_only_while_wanted() {
        let mut s = Supervisor::default();
        // Idle service: console known, no session -> no helper.
        assert!(run(&mut s, &[SupIn::Console(1), SupIn::Tick], 0).is_empty());
        // Controller session starts -> launch into the console session.
        assert_eq!(s.step(SupIn::Want(true), 0), vec![SupOut::Launch(1)]);
        assert_eq!(s.running(), Some(1));
        // Lock / unlock: the helper follows the secure desktop itself.
        let o = run(
            &mut s,
            &[SupIn::Wts(Wts::Lock(1)), SupIn::Wts(Wts::Unlock(1))],
            1,
        );
        assert!(o.iter().all(|x| matches!(x, SupOut::Note(_))), "{o:?}");
        // Session ends -> helper stops.
        assert_eq!(s.step(SupIn::Want(false), 2), vec![SupOut::Kill]);
        assert_eq!(s.running(), None);
    }

    #[test]
    fn supervisor_never_uses_session_zero_and_follows_console() {
        let mut s = Supervisor::default();
        // Console in transition (no session) / session 0: nothing to launch.
        assert!(run(&mut s, &[SupIn::Console(NO_SESSION), SupIn::Want(true)], 0).is_empty());
        assert!(s.step(SupIn::Console(0), 0).is_empty());
        // Login screen appears in session 1.
        assert_eq!(s.step(SupIn::Console(1), 0), vec![SupOut::Launch(1)]);
        // User logs on / fast user switching: console moves to session 2.
        let o = run(
            &mut s,
            &[
                SupIn::Wts(Wts::ConsoleDisconnect(1)),
                SupIn::Console(NO_SESSION),
            ],
            1,
        );
        assert!(o.contains(&SupOut::Kill), "{o:?}");
        let o = run(
            &mut s,
            &[SupIn::Wts(Wts::ConsoleConnect(2)), SupIn::Console(2)],
            2,
        );
        assert_eq!(o.last(), Some(&SupOut::Launch(2)), "{o:?}");
        // Logoff of a session that is not the console: helper stays.
        let o = run(&mut s, &[SupIn::Wts(Wts::Logoff(5)), SupIn::Console(2)], 3);
        assert!(!o.contains(&SupOut::Kill));
        assert!(s.wanted());
    }

    #[test]
    fn supervisor_restarts_crashed_helper_with_backoff() {
        let mut s = Supervisor::default();
        run(&mut s, &[SupIn::Console(1), SupIn::Want(true)], 0);
        let o = s.step(SupIn::HelperExited, 100);
        assert!(matches!(o.as_slice(), [SupOut::Note(_)]), "{o:?}");
        assert!(s.step(SupIn::Tick, 500).is_empty(), "still backing off");
        assert_eq!(s.step(SupIn::Tick, 1200), vec![SupOut::Launch(1)]);
        // Exit after the controller left: no restart.
        s.step(SupIn::Want(false), 1300);
        assert!(s.step(SupIn::HelperExited, 1400).is_empty());
        assert!(s.step(SupIn::Tick, 99_999).is_empty());
    }

    #[test]
    fn notifier_agent_follows_logon_sessions_and_restarts() {
        let mut a = AgentSup::default();
        let con = |s, user| AgIn::Console { session: s, user };
        // Login screen: no user, no agent.
        assert!(a.step(con(1, false), 0).is_empty());
        assert_eq!(a.describe(), "none (no user logged on)");
        // Logon -> start in that session.
        a.step(AgIn::Wts(Wts::Logon(1)), 0);
        assert_eq!(a.step(con(1, true), 0), vec![SupOut::Launch(1)]);
        assert_eq!(a.describe(), "agent in session 1");
        // Crash -> backoff, then a restart.
        let o = a.step(AgIn::Exited(0xC000_0005), 100);
        assert!(matches!(o.as_slice(), [SupOut::Note(_)]), "{o:?}");
        assert!(a.step(con(1, true), 500).is_empty(), "backing off");
        assert_eq!(a.step(con(1, true), 2200), vec![SupOut::Launch(1)]);
        // Fast user switch to session 2: old one stopped, new one started.
        let o = a.step(con(2, true), 3000);
        assert_eq!(o, vec![SupOut::Kill, SupOut::Launch(2)]);
        // Logoff of session 2: the process ends with it; no restart without a user.
        a.step(AgIn::Wts(Wts::Logoff(2)), 4000);
        assert!(a.step(con(2, false), 4000).is_empty());
        assert!(a.step(AgIn::Exited(1), 4100).is_empty(), "already gone");
        assert_eq!(a.running(), None);
    }

    #[test]
    fn notifier_turned_off_stays_off_until_the_next_logon() {
        let mut a = AgentSup::default();
        let con = |s, user| AgIn::Console { session: s, user };
        a.step(con(1, true), 0);
        a.step(AgIn::Exited(AGENT_EXIT_DISABLED), 10);
        assert!(a.step(con(1, true), 999_999).is_empty());
        assert_eq!(a.describe(), "off (turned off by the user)");
        a.step(AgIn::Wts(Wts::Logoff(1)), 1_000_000);
        a.step(AgIn::Wts(Wts::Logon(1)), 1_000_001);
        assert_eq!(a.step(con(1, true), 1_000_002), vec![SupOut::Launch(1)]);
        // Service policy off: stopped.
        assert_eq!(a.step(AgIn::Enabled(false), 1_000_003), vec![SupOut::Kill]);
    }

    #[test]
    fn wts_raw_codes() {
        assert_eq!(Wts::from_raw(1, 3), Wts::ConsoleConnect(3));
        assert_eq!(Wts::from_raw(4, 2), Wts::RemoteDisconnect(2));
        assert_eq!(Wts::from_raw(7, 1), Wts::Lock(1));
        assert_eq!(Wts::from_raw(8, 1), Wts::Unlock(1));
        assert_eq!(Wts::from_raw(10, 1), Wts::Other(10, 1));
    }

    #[test]
    fn rdp_reporting() {
        let s = |id, state, user: &str, remote| WinSession {
            id,
            state,
            user: user.into(),
            remote,
        };
        // User on the console: nothing to report.
        let v = [s(0, 4, "", false), s(1, 0, "anna", false)];
        assert_eq!(rdp_report(&v, 1, false), (None, None));
        // Disconnected RDP session, console at the login screen.
        let v = [s(1, 0, "", false), s(2, 4, "anna", true)];
        let (msg, rc) = rdp_report(&v, 1, false);
        assert!(msg.unwrap().contains("disconnected RDP"));
        assert_eq!(rc, None, "reconnect is opt-in");
        assert_eq!(rdp_report(&v, 1, true).1, Some(2));
        // Active RDP session: report, never steal it.
        let v = [s(1, 0, "", false), s(3, 0, "bob", true)];
        let (msg, rc) = rdp_report(&v, 1, true);
        assert!(msg.unwrap().contains("over RDP"));
        assert_eq!(rc, None);
    }
}
