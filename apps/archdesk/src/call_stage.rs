//! Call connection lifecycle (P1, call stuck on "Connecting"): which stage
//! a call is in while it connects, with timeouts that end in a readable
//! failure instead of an endless spinner. Pure: the call runtime feeds events
//! and the clock, the window shows [`Stage`] and offers Retry / Cancel.

use std::time::{Duration, Instant};

/// Per-stage deadlines (total ~20 s): the server's answer to create / join
/// (signaling 5 s + node allocation 5 s), then the media node's bind reply.
pub const CONTACT_TIMEOUT: Duration = Duration::from_secs(10);
pub const BIND_TIMEOUT: Duration = Duration::from_secs(10);
/// Automatic retries after a failure (1, 2, 4 s apart), then manual only.
pub const MAX_AUTO_RETRIES: u32 = 3;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Stage {
    #[default]
    Idle,
    /// Create / join sent; waiting for the server (it also picks the node).
    Contacting,
    /// Joined; the ticket went to the media node, waiting for its reply.
    Binding,
    /// Bound; others are there but nothing of theirs has arrived yet.
    Keys,
    Live,
    /// The reason, for the window (with Retry / Cancel).
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fail {
    /// The server never answered create / join.
    NoAnswer,
    /// The server answered without a media node.
    NoNode,
    /// No reply from the media node (UDP blocked, node down).
    NodeUnreachable,
    /// The node refused the ticket (key / version mismatch).
    NodeRefused,
    /// The node is at its limit.
    NodeFull,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ev {
    Requested,
    Joined {
        media: bool,
    },
    BindReply {
        ok: bool,
        full: bool,
    },
    /// Someone else's media (or their key) arrived.
    PeerMedia,
    /// How many others are in the call now.
    Others(usize),
    Tick,
    Left,
}

#[derive(Debug, Clone, Default)]
pub struct Lifecycle {
    pub stage: Stage,
    pub fail: Option<Fail>,
    since: Option<Instant>,
    others: usize,
    /// Automatic retries used since the last manual start / success.
    pub auto: u32,
    /// When the next automatic retry is due.
    pub retry_at: Option<Instant>,
}

impl Lifecycle {
    /// Time spent in the current stage.
    pub fn elapsed(&self, now: Instant) -> Duration {
        self.since
            .map_or(Duration::ZERO, |t| now.saturating_duration_since(t))
    }

    fn go(&mut self, s: Stage, now: Instant) {
        if self.stage != s {
            self.stage = s;
            self.since = Some(now);
        }
    }

    fn failed(&mut self, f: Fail, now: Instant) {
        self.fail = Some(f);
        // Circuit breaker: 1, 2, 4 s, then only the user's Retry.
        let mut msg = text(f).to_owned();
        if self.auto < MAX_AUTO_RETRIES {
            let wait = 1u64 << self.auto;
            self.retry_at = Some(now + Duration::from_secs(wait));
            msg = format!(
                "{msg} {}",
                crate::strings::trf(
                    crate::strings::S::CallRetryingN,
                    &[&wait.to_string(), &(self.auto + 1).to_string()]
                )
            );
        } else {
            self.retry_at = None;
        }
        self.go(Stage::Failed(msg), now);
    }

    /// The automatic retry is due now (counts it).
    pub fn take_due_retry(&mut self, now: Instant) -> bool {
        match self.retry_at {
            Some(t) if now >= t => {
                self.retry_at = None;
                self.auto += 1;
                true
            }
            _ => false,
        }
    }

    /// The user pressed Retry / started a call: automatic retries again.
    pub fn manual(&mut self) {
        self.auto = 0;
        self.retry_at = None;
    }

    /// Applies one event; returns the stage it changed to (for the log).
    pub fn step(&mut self, ev: Ev, now: Instant) -> Option<Stage> {
        let before = self.stage.clone();
        match ev {
            Ev::Requested => {
                self.fail = None;
                self.retry_at = None;
                self.go(Stage::Contacting, now);
            }
            Ev::Joined { media: false } => self.failed(Fail::NoNode, now),
            Ev::Joined { media: true } => self.go(Stage::Binding, now),
            Ev::BindReply { ok: true, .. } if self.stage == Stage::Binding => {
                let next = if self.others > 0 {
                    Stage::Keys
                } else {
                    Stage::Live
                };
                self.go(next, now);
                self.auto = 0;
            }
            Ev::BindReply { ok: false, full } => self.failed(
                if full {
                    Fail::NodeFull
                } else {
                    Fail::NodeRefused
                },
                now,
            ),
            Ev::BindReply { .. } => {}
            Ev::PeerMedia if self.stage == Stage::Keys => self.go(Stage::Live, now),
            Ev::PeerMedia => {}
            Ev::Others(n) => {
                self.others = n;
                if n == 0 && self.stage == Stage::Keys {
                    self.go(Stage::Live, now);
                }
            }
            Ev::Tick => match self.stage {
                Stage::Contacting if self.elapsed(now) >= CONTACT_TIMEOUT => {
                    self.failed(Fail::NoAnswer, now)
                }
                Stage::Binding if self.elapsed(now) >= BIND_TIMEOUT => {
                    self.failed(Fail::NodeUnreachable, now)
                }
                // Keys: people may simply be silent; never a failure.
                _ => {}
            },
            Ev::Left => {
                *self = Lifecycle::default();
            }
        }
        (self.stage != before).then(|| self.stage.clone())
    }

    /// Media buttons (mic, camera, screen) work.
    #[cfg(test)]
    pub fn media_ready(&self) -> bool {
        matches!(self.stage, Stage::Keys | Stage::Live)
    }
}

/// The failure for the window (localized).
pub fn text(f: Fail) -> &'static str {
    use crate::strings::{S, tr};
    tr(match f {
        Fail::NoAnswer => S::CallFailNoAnswer,
        Fail::NoNode => S::CallFailNoNode,
        Fail::NodeUnreachable => S::CallFailNodeUnreachable,
        Fail::NodeRefused => S::CallFailNodeRefused,
        Fail::NodeFull => S::CallNodeFull,
    })
}

/// The stage line while connecting (localized).
pub fn stage_text(s: &Stage) -> String {
    use crate::strings::{S, tr};
    match s {
        Stage::Idle | Stage::Contacting => tr(S::CallStageContacting).into(),
        Stage::Binding => tr(S::CallStageBinding).into(),
        Stage::Keys => tr(S::CallStageKeys).into(),
        Stage::Live => String::new(),
        Stage::Failed(t) => t.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(t0: Instant, ms: u64) -> Instant {
        t0 + Duration::from_millis(ms)
    }

    #[test]
    fn happy_path_alone_and_with_others() {
        let t0 = Instant::now();
        let mut l = Lifecycle::default();
        assert_eq!(l.step(Ev::Requested, t0), Some(Stage::Contacting));
        l.step(Ev::Joined { media: true }, at(t0, 300));
        assert_eq!(l.stage, Stage::Binding);
        assert!(!l.media_ready());
        l.step(
            Ev::BindReply {
                ok: true,
                full: false,
            },
            at(t0, 400),
        );
        assert_eq!(l.stage, Stage::Live, "alone: live at once");
        // With someone there: keys first, live with their first media.
        let mut l = Lifecycle::default();
        l.step(Ev::Requested, t0);
        l.step(Ev::Others(1), t0);
        l.step(Ev::Joined { media: true }, t0);
        l.step(
            Ev::BindReply {
                ok: true,
                full: false,
            },
            t0,
        );
        assert_eq!(l.stage, Stage::Keys);
        assert!(l.media_ready(), "mic works while keys settle");
        l.step(Ev::Tick, at(t0, 60_000));
        assert_eq!(l.stage, Stage::Keys, "silence is not a failure");
        l.step(Ev::PeerMedia, at(t0, 61_000));
        assert_eq!(l.stage, Stage::Live);
    }

    /// The server never answers (the "stuck on Connecting" case).
    #[test]
    fn no_answer_fails_after_the_timeout() {
        let t0 = Instant::now();
        let mut l = Lifecycle::default();
        l.step(Ev::Requested, t0);
        l.step(Ev::Tick, at(t0, 9_000));
        assert_eq!(l.stage, Stage::Contacting);
        l.step(Ev::Tick, at(t0, 10_000));
        assert_eq!(l.fail, Some(Fail::NoAnswer));
        assert!(matches!(l.stage, Stage::Failed(_)));
        // Retry starts over.
        l.step(Ev::Requested, at(t0, 11_000));
        assert_eq!((l.stage.clone(), l.fail), (Stage::Contacting, None));
    }

    /// Unreachable node (UDP blocked / down): no bind reply -> clear error.
    #[test]
    fn unreachable_node_fails_while_binding() {
        let t0 = Instant::now();
        let mut l = Lifecycle::default();
        l.step(Ev::Requested, t0);
        l.step(Ev::Joined { media: true }, at(t0, 200));
        l.step(Ev::Tick, at(t0, 10_199));
        assert_eq!(l.stage, Stage::Binding);
        l.step(Ev::Tick, at(t0, 10_200));
        assert_eq!(l.fail, Some(Fail::NodeUnreachable));
    }

    /// A node of another version (or key) refuses the ticket; a full node;
    /// a server without a media node.
    #[test]
    fn refused_full_and_missing_nodes() {
        let t0 = Instant::now();
        for (full, want) in [(false, Fail::NodeRefused), (true, Fail::NodeFull)] {
            let mut l = Lifecycle::default();
            l.step(Ev::Requested, t0);
            l.step(Ev::Joined { media: true }, t0);
            l.step(Ev::BindReply { ok: false, full }, t0);
            assert_eq!(l.fail, Some(want));
        }
        let mut l = Lifecycle::default();
        l.step(Ev::Requested, t0);
        l.step(Ev::Joined { media: false }, t0);
        assert_eq!(l.fail, Some(Fail::NoNode));
        l.step(Ev::Left, t0);
        assert_eq!(l.stage, Stage::Idle);
    }

    /// Circuit breaker: three automatic retries 1, 2, 4 s apart, then only
    /// the user's Retry (which re-arms them); success re-arms them too.
    #[test]
    fn automatic_retries_back_off_then_stop() {
        let t0 = Instant::now();
        let mut l = Lifecycle::default();
        let mut now = t0;
        let mut waits = Vec::new();
        for _ in 0..4 {
            l.step(Ev::Requested, now);
            now += CONTACT_TIMEOUT;
            l.step(Ev::Tick, now);
            assert!(matches!(l.stage, Stage::Failed(_)));
            match l.retry_at {
                Some(t) => {
                    waits.push((t - now).as_secs());
                    assert!(!l.take_due_retry(t - Duration::from_millis(1)));
                    assert!(l.take_due_retry(t));
                    now = t;
                }
                None => break,
            }
        }
        assert_eq!(waits, vec![1, 2, 4]);
        assert_eq!(l.retry_at, None, "manual from now on");
        l.manual();
        l.step(Ev::Requested, now);
        l.step(Ev::Tick, now + CONTACT_TIMEOUT);
        assert!(l.retry_at.is_some(), "Retry re-arms the automatic ones");
    }
}
