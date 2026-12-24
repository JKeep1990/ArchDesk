//! Connection policy shared by the worker and the main window (pure logic,
//! unit-tested): error classification of every controller/session/signaling
//! failure string, exponential backoff with jitter and a hard attempt cap,
//! and the connect state machine (one attempt per click, overall timeout,
//! rate-limit countdown, cancel).

use std::time::{Duration, Instant};

use crate::strings::{S, tr, trf};

/// Overall limit for one connect attempt (signaling + session setup).
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(45);
/// Backoff cap.
pub const BACKOFF_CAP: Duration = Duration::from_secs(30);
/// Consecutive failed logins with the quick backoff.
pub const MAX_LOGIN_ATTEMPTS: u32 = 10;
/// After that many: a try this often. A PC left alone must come back online
/// by itself after a long outage.
pub const SLOW_RETRY: Duration = Duration::from_secs(300);
/// Wait after a rate-limit answer that carries no "retry in N s".
pub const RATE_LIMIT_DEFAULT: Duration = Duration::from_secs(60);

/// Why a connection failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnErr {
    Offline,
    NotFound,
    WrongPassword,
    Declined,
    ConsentTimeout,
    Busy,
    /// Server or host rate limit / lockout: seconds to wait.
    RateLimited(u64),
    SignalLost,
    Unreachable,
    Version,
    Timeout,
    NotOnline,
    Cancelled,
    /// No password and the PC's key is not pinned yet: enter it once.
    FirstConnection,
    /// The PC is known but refuses connecting without a password.
    PasswordRequired,
    /// The PC presented another identity key than the pinned one.
    HostKeyChanged,
    Other(String),
}

/// Before connecting: no password to a PC whose key is not pinned cannot
/// work (key-only needs a known PC), so no attempt is started.
pub fn precheck(password: &str, host_known: bool) -> Option<ConnErr> {
    (password.trim().is_empty() && !host_known).then_some(ConnErr::FirstConnection)
}

/// The error of an attempt, knowing whether a password was typed: a "wrong
/// password" for an empty one means the PC wants its password.
pub fn after_attempt(e: ConnErr, used_password: bool) -> ConnErr {
    match e {
        ConnErr::WrongPassword if !used_password => ConnErr::PasswordRequired,
        e => e,
    }
}

impl ConnErr {
    /// The card asks for the password: focus the password field.
    pub fn wants_password(&self) -> bool {
        matches!(
            self,
            ConnErr::WrongPassword | ConnErr::PasswordRequired | ConnErr::FirstConnection
        )
    }
}

/// First number after `marker` in `s` ("retry in 12 s" -> 12).
fn number_after(s: &str, marker: &str) -> Option<u64> {
    let i = s.find(marker)? + marker.len();
    let digits: String = s[i..]
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(char::is_ascii_digit)
        .collect();
    digits.parse().ok()
}

/// Maps an error string from the worker, signaling or session layer.
pub fn classify(err: &str) -> ConnErr {
    let s = err.to_ascii_lowercase();
    let has = |k: &str| s.contains(k);
    if has("cancelled") {
        ConnErr::Cancelled
    } else if has("needs a known pc") {
        ConnErr::FirstConnection
    } else if has("identity key has changed") {
        ConnErr::HostKeyChanged
    } else if has("rate limit") || has("http 429") || has("too many") || has("locked out") {
        let n = number_after(&s, "retry in")
            .or_else(|| number_after(&s, "try again in"))
            .or_else(|| number_after(&s, "locked out for"))
            .unwrap_or(RATE_LIMIT_DEFAULT.as_secs());
        ConnErr::RateLimited(n.max(1))
    } else if has("wrong password") || has("bad password") {
        ConnErr::WrongPassword
    } else if has("declined") {
        ConnErr::Declined
    } else if has("remote user did not answer") || has("consent") {
        ConnErr::ConsentTimeout
    } else if has("not found") || has("unknown device") || has("no such") {
        ConnErr::NotFound
    } else if has("offline") {
        ConnErr::Offline
    } else if has("busy") {
        ConnErr::Busy
    } else if has("incompatible") || has("version") {
        ConnErr::Version
    } else if has("connection lost") {
        ConnErr::SignalLost
    } else if s == tr(S::NotOnline).to_ascii_lowercase() || has("not connected to the server") {
        ConnErr::NotOnline
    } else if has("timeout") || has("timed out") || has("did not answer") {
        ConnErr::Timeout
    } else if has("resolve")
        || has("unreachable")
        || has("refused")
        || has("winhttp")
        || has("could not connect")
        || has("network")
        || has("12007")
        || has("12029")
    {
        ConnErr::Unreachable
    } else {
        ConnErr::Other(err.to_owned())
    }
}

impl ConnErr {
    /// (title, description) for the error card.
    pub fn texts(&self, wait_s: Option<u64>) -> (String, String) {
        let t = |a: S, b: S| (tr(a).to_owned(), tr(b).to_owned());
        match self {
            ConnErr::Offline => t(S::ErrOffline, S::ErrOfflineHint),
            ConnErr::NotFound => t(S::ErrNotFound, S::ErrNotFoundHint),
            ConnErr::WrongPassword => t(S::ErrPassword, S::ErrPasswordHint),
            ConnErr::Declined => t(S::ErrDeclined, S::ErrDeclinedHint),
            ConnErr::ConsentTimeout => t(S::ErrConsentTimeout, S::ErrConsentTimeoutHint),
            ConnErr::Busy => t(S::ErrBusy, S::ErrBusyHint),
            ConnErr::RateLimited(n) => (
                tr(S::ErrRateLimited).to_owned(),
                trf(S::TryAgainIn, &[&wait_s.unwrap_or(*n).to_string()]),
            ),
            ConnErr::SignalLost => t(S::ErrSignalLost, S::ErrSignalLostHint),
            ConnErr::Unreachable => t(S::ErrUnreachable, S::ErrUnreachableHint),
            ConnErr::Version => t(S::ErrVersion, S::ErrVersionHint),
            ConnErr::Timeout => t(S::ErrTimeout, S::ErrTimeoutHint),
            ConnErr::NotOnline => t(S::ErrNotOnline, S::ErrNotOnlineHint),
            ConnErr::Cancelled => t(S::ErrCancelled, S::ErrCancelledHint),
            ConnErr::FirstConnection => t(S::ErrFirstConn, S::ErrFirstConnHint),
            ConnErr::PasswordRequired => t(S::ErrPwRequired, S::ErrPwRequiredHint),
            ConnErr::HostKeyChanged => t(S::ErrHostKey, S::ErrHostKeyHint),
            ConnErr::Other(s) => (tr(S::ErrOther).to_owned(), s.clone()),
        }
    }
}

/// Exponential backoff 1, 2, 4, 8, 16, 30, 30 ... s with +-20 % jitter
/// (`jitter` in -1..=1), never above the cap.
pub fn backoff(attempt: u32, jitter: f32) -> Duration {
    let base = Duration::from_secs(1u64 << attempt.min(5)).min(BACKOFF_CAP);
    let k = 1.0 + 0.2 * jitter.clamp(-1.0, 1.0);
    base.mul_f32(k).min(BACKOFF_CAP)
}

/// Random jitter in -1..=1.
pub fn jitter() -> f32 {
    let mut b = [0u8; 2];
    let _ = getrandom::fill(&mut b);
    f32::from(u16::from_le_bytes(b)) / f32::from(u16::MAX) * 2.0 - 1.0
}

/// Delay before login attempt `attempt + 1` after `err` (rate limits win).
pub fn login_delay(attempt: u32, err: &str, jitter: f32) -> Duration {
    let b = if attempt + 1 >= MAX_LOGIN_ATTEMPTS {
        SLOW_RETRY.mul_f32(1.0 + 0.2 * jitter.clamp(-1.0, 1.0))
    } else {
        backoff(attempt, jitter)
    };
    match classify(err) {
        ConnErr::RateLimited(n) => b.max(Duration::from_secs(n)),
        _ => b,
    }
}

/// Main-window connect state.
#[derive(Clone, Debug, PartialEq)]
pub enum Phase {
    Idle,
    Connecting { since: Instant, target: String },
    Failed { err: ConnErr, target: String },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Flow {
    pub phase: Phase,
    /// Connect button disabled until then (rate limit / lockout).
    pub blocked_until: Option<Instant>,
    /// Clicks that started an attempt (logged).
    pub attempts: u32,
}

impl Default for Flow {
    fn default() -> Self {
        Flow {
            phase: Phase::Idle,
            blocked_until: None,
            attempts: 0,
        }
    }
}

impl Flow {
    pub fn connecting(&self) -> bool {
        matches!(self.phase, Phase::Connecting { .. })
    }

    /// Seconds left of a rate-limit block.
    pub fn wait_secs(&self, now: Instant) -> Option<u64> {
        let left = self.blocked_until?.saturating_duration_since(now);
        (!left.is_zero()).then(|| left.as_secs() + u64::from(left.subsec_millis() > 0))
    }

    /// One attempt per click: refused while connecting or blocked.
    pub fn start(&mut self, target: &str, now: Instant) -> bool {
        if self.connecting() || self.wait_secs(now).is_some() {
            return false;
        }
        self.attempts += 1;
        tracing::info!(attempt = self.attempts, target, "connect attempt");
        self.phase = Phase::Connecting {
            since: now,
            target: target.to_owned(),
        };
        true
    }

    /// The session layer took over (extends the deadline).
    pub fn progress(&mut self, now: Instant) {
        if let Phase::Connecting { since, .. } = &mut self.phase {
            *since = now;
        }
    }

    /// Shows a card for `target` without any network attempt (pre-check).
    pub fn refuse(&mut self, target: &str, err: ConnErr) {
        if self.connecting() {
            return;
        }
        self.phase = Phase::Failed {
            err,
            target: target.to_owned(),
        };
    }

    pub fn fail(&mut self, err: ConnErr, now: Instant) {
        if let ConnErr::RateLimited(n) = err {
            self.blocked_until = Some(now + Duration::from_secs(n));
        }
        let target = match &self.phase {
            Phase::Connecting { target, .. } | Phase::Failed { target, .. } => target.clone(),
            Phase::Idle => String::new(),
        };
        tracing::info!(attempt = self.attempts, ?err, "connect failed");
        self.phase = Phase::Failed { err, target };
    }

    pub fn succeed(&mut self) {
        self.phase = Phase::Idle;
    }

    /// Cancels a running attempt; true if there was one.
    pub fn cancel(&mut self, now: Instant) -> bool {
        if self.connecting() {
            self.fail(ConnErr::Cancelled, now);
            true
        } else {
            false
        }
    }

    pub fn dismiss(&mut self) {
        if matches!(self.phase, Phase::Failed { .. }) {
            self.phase = Phase::Idle;
        }
    }

    /// Clock: overall timeout and the end of a block. True when something changed.
    pub fn tick(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if let Phase::Connecting { since, .. } = &self.phase
            && now.saturating_duration_since(*since) >= CONNECT_TIMEOUT
        {
            self.fail(ConnErr::Timeout, now);
            changed = true;
        }
        if self.blocked_until.is_some_and(|t| t <= now) {
            self.blocked_until = None;
            changed = true;
        }
        changed
    }

    /// A 1 s clock is needed (countdowns / timeout).
    pub fn needs_tick(&self, now: Instant) -> bool {
        self.connecting() || self.wait_secs(now).is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// After the quick tries it goes on every few minutes, never gives up.
    #[test]
    fn login_retries_never_stop() {
        for a in [MAX_LOGIN_ATTEMPTS - 1, 50, 100_000] {
            let d = login_delay(a, "winhttp error 12007", 0.0);
            assert_eq!(d, SLOW_RETRY);
        }
        assert!(login_delay(3, "winhttp error 12007", 0.0) < BACKOFF_CAP);
        assert!(login_delay(200, "x", -1.0) >= SLOW_RETRY / 2);
    }

    /// Connect without password: an unknown PC gets the "enter its password
    /// once" card before any attempt; a known PC is tried key-only, and its
    /// refusal turns into "password required" (field focused), never a dead end.
    #[test]
    fn first_connection_and_password_required_paths() {
        let now = Instant::now();
        assert_eq!(precheck("", false), Some(ConnErr::FirstConnection));
        assert_eq!(precheck("  ", false), Some(ConnErr::FirstConnection));
        assert_eq!(precheck("", true), None, "known PC: key-only attempt");
        assert_eq!(precheck("pw", false), None);
        let mut f = Flow::default();
        f.refuse("123 456 782", ConnErr::FirstConnection);
        assert!(!f.connecting() && f.attempts == 0, "no network attempt");
        assert!(matches!(&f.phase, Phase::Failed { err, target }
            if *err == ConnErr::FirstConnection && target == "123 456 782"));
        assert!(ConnErr::FirstConnection.wants_password());
        // The user types the password: a normal attempt starts.
        assert!(f.start("123 456 782", now));
        f.refuse("x", ConnErr::FirstConnection);
        assert!(f.connecting(), "a running attempt is not replaced");
        // Known PC, key-only refused by the host.
        let e = after_attempt(classify("wrong password"), false);
        assert_eq!(e, ConnErr::PasswordRequired);
        assert!(e.wants_password());
        assert_eq!(
            after_attempt(classify("wrong password"), true),
            ConnErr::WrongPassword
        );
        // Session-layer messages of the hardened handshake.
        assert_eq!(
            classify(
                "connecting without a password needs a known PC: connect once with its password"
            ),
            ConnErr::FirstConnection
        );
        assert_eq!(
            classify("the remote PC's identity key has changed (possible impersonation)"),
            ConnErr::HostKeyChanged
        );
        assert!(!ConnErr::HostKeyChanged.wants_password());
        for e in [
            ConnErr::FirstConnection,
            ConnErr::PasswordRequired,
            ConnErr::HostKeyChanged,
        ] {
            let (t, d) = e.texts(None);
            assert!(!t.is_empty() && !d.is_empty());
        }
    }

    #[test]
    fn backoff_schedule() {
        let s: Vec<u64> = (0..8).map(|a| backoff(a, 0.0).as_secs()).collect();
        assert_eq!(s, vec![1, 2, 4, 8, 16, 30, 30, 30]);
        for a in 0..20 {
            for j in [-1.0, -0.3, 0.0, 0.5, 1.0] {
                let d = backoff(a, j);
                assert!(d <= BACKOFF_CAP, "capped");
                assert!(d >= Duration::from_millis(800), "never a tight loop");
            }
        }
        assert_eq!(backoff(1, 1.0).as_millis(), 2400);
        // A rate limit waits at least as long as the server asks.
        let d = login_delay(
            0,
            "server refused (HTTP 429): slow down; retry in 90 s",
            0.0,
        );
        assert_eq!(d, Duration::from_secs(90));
        assert_eq!(
            login_delay(0, "rate limited by the server, try again later", 0.0),
            RATE_LIMIT_DEFAULT
        );
        // Total wait before the cap of attempts is reached is bounded and > 2 min.
        let total: Duration = (0..MAX_LOGIN_ATTEMPTS).map(|a| backoff(a, 0.0)).sum();
        assert!(total >= Duration::from_secs(120) && total <= Duration::from_secs(300));
    }

    #[test]
    fn classification() {
        use ConnErr::*;
        for (s, e) in [
            ("the remote device is offline", Offline),
            ("declined by the remote side", Declined),
            ("declined by the remote user", Declined),
            ("the remote user did not answer", ConsentTimeout),
            ("the remote device did not answer", Timeout),
            ("wrong password", WrongPassword),
            ("the remote device is busy", Busy),
            ("incompatible versions", Version),
            ("connection lost", SignalLost),
            ("timeout", Timeout),
            ("cancelled", Cancelled),
            ("rate limited", RateLimited(60)),
            (
                "locked out for 120 s after wrong passwords",
                RateLimited(120),
            ),
            ("server refused (HTTP 429): x; retry in 7 s", RateLimited(7)),
            ("WinHTTP error 12007 (name not resolved)", Unreachable),
            ("device not found", NotFound),
        ] {
            assert_eq!(classify(s), e, "{s}");
        }
        assert!(matches!(classify("weird"), Other(_)));
    }

    #[test]
    fn state_machine_offline_ratelimit_cancel_timeout() {
        let t0 = Instant::now();
        let mut f = Flow::default();
        assert!(f.start("1", t0));
        assert!(!f.start("1", t0), "one attempt at a time");
        // Offline -> error state with the target kept for Retry.
        f.fail(classify("the remote device is offline"), t0);
        assert_eq!(
            f.phase,
            Phase::Failed {
                err: ConnErr::Offline,
                target: "1".into()
            }
        );
        assert!(!f.needs_tick(t0), "a final state does not tick");
        // Rate limit -> countdown, button blocked until it ends.
        assert!(f.start("1", t0));
        f.fail(classify("rate limited; retry in 5 s"), t0);
        assert_eq!(f.wait_secs(t0), Some(5));
        assert_eq!(f.wait_secs(t0 + Duration::from_millis(2500)), Some(3));
        assert!(!f.start("1", t0 + Duration::from_secs(2)));
        assert!(f.tick(t0 + Duration::from_secs(5)));
        assert_eq!(f.wait_secs(t0 + Duration::from_secs(5)), None);
        assert!(f.start("1", t0 + Duration::from_secs(5)));
        // Cancel at any time.
        assert!(f.cancel(t0 + Duration::from_secs(6)));
        assert!(matches!(
            f.phase,
            Phase::Failed {
                err: ConnErr::Cancelled,
                ..
            }
        ));
        assert!(!f.cancel(t0), "nothing to cancel");
        // Nothing spins forever: the overall timeout ends an attempt.
        let t1 = t0 + Duration::from_secs(10);
        assert!(f.start("2", t1));
        assert!(!f.tick(t1 + Duration::from_secs(44)));
        f.progress(t1 + Duration::from_secs(20));
        assert!(!f.tick(t1 + Duration::from_secs(64)));
        assert!(f.tick(t1 + Duration::from_secs(65)));
        assert!(matches!(
            f.phase,
            Phase::Failed {
                err: ConnErr::Timeout,
                ..
            }
        ));
        assert_eq!(f.attempts, 4);
    }
}
