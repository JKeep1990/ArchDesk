//! Relay-node health as the primary sees it through its UDP load probes
//! (pure state machine; the probing itself is `lib.rs watch_nodes`).
//!
//! The international UDP path between the primary and a node drops a probe
//! now and then, so one miss means nothing:
//! - a probe cycle is retried once within the cycle before it counts as a miss;
//! - a node is declared down only after consecutive missed cycles covering
//!   `node_down_after_secs` (default 120 s = 5 misses at the 30 s poll);
//! - the Telegram "down" alert goes out only then, "up again" only when a
//!   "down" was actually sent (with the outage and the recent probe loss), a
//!   still-down node is re-alerted every `node_realert_secs`, and a new
//!   "down" right after an "up" waits `node_flap_cooldown_secs`;
//! - the directory (node choice, `RelayRealloc`, calls) treats a node as
//!   alive while its last answer is younger than `node_down_after_secs`.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Probe attempts kept for the loss ratio (about 10 min at the 30 s poll
/// with retries).
pub const LOSS_WINDOW: usize = 40;

/// Timing of the watcher (from the server config).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Params {
    pub poll: Duration,
    pub down_after: Duration,
    /// 0 = no repeated "still down" alerts.
    pub realert: Duration,
    pub flap_cooldown: Duration,
}

impl Params {
    pub fn from_cfg(cfg: &crate::ServerConfig) -> Params {
        Params {
            poll: Duration::from_secs(cfg.node_probe_secs),
            down_after: Duration::from_secs(cfg.node_down_after_secs),
            realert: Duration::from_secs(cfg.alerts.node_realert_secs),
            flap_cooldown: Duration::from_secs(cfg.alerts.node_flap_cooldown_secs),
        }
    }
}

impl Default for Params {
    fn default() -> Self {
        Params {
            poll: Duration::from_secs(30),
            down_after: Duration::from_secs(120),
            realert: Duration::from_secs(1800),
            flap_cooldown: Duration::from_secs(600),
        }
    }
}

/// A state change for the log (INFO).
#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    Down {
        misses: u32,
        outage: Duration,
        loss_pct: u32,
    },
    Up {
        outage: Duration,
        loss_pct: u32,
    },
}

/// A Telegram notice.
#[derive(Debug, Clone, PartialEq)]
pub enum Notice {
    Down { outage: Duration, loss_pct: u32 },
    StillDown { outage: Duration, loss_pct: u32 },
    Up { outage: Duration, loss_pct: u32 },
}

/// What one probe cycle produced.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Outcome {
    pub change: Option<Change>,
    pub notice: Option<Notice>,
}

/// One node's probe history.
#[derive(Debug, Clone)]
pub struct Health {
    last_ok: Option<Instant>,
    /// First missed cycle of the current run of misses.
    miss_since: Option<Instant>,
    misses: u32,
    /// Declared down (threshold crossed, not answered since).
    down: bool,
    /// A "down" alert went out for the current outage.
    alerted: bool,
    last_down_alert: Option<Instant>,
    last_up_alert: Option<Instant>,
    attempts: VecDeque<bool>,
}

impl Default for Health {
    fn default() -> Self {
        Health {
            last_ok: None,
            miss_since: None,
            misses: 0,
            down: false,
            alerted: false,
            last_down_alert: None,
            last_up_alert: None,
            attempts: VecDeque::with_capacity(LOSS_WINDOW),
        }
    }
}

impl Health {
    /// Lost probe attempts in the window, percent (0 with no data).
    pub fn loss_pct(&self) -> u32 {
        let n = self.attempts.len();
        if n == 0 {
            return 0;
        }
        let lost = self.attempts.iter().filter(|ok| !**ok).count();
        u32::try_from(lost * 100 / n).unwrap_or(100)
    }

    /// Lost / sent probe attempts in the window (0.0 with no data).
    pub fn loss_ratio(&self) -> f64 {
        let n = self.attempts.len();
        if n == 0 {
            return 0.0;
        }
        let lost = self.attempts.iter().filter(|ok| !**ok).count();
        lost as f64 / n as f64
    }

    pub fn is_down(&self) -> bool {
        self.down
    }

    /// Smoothed view for the directory: usable unless the latest cycles
    /// missed and the last answer (or the first miss when it never answered)
    /// is at least `down_after` old. One lost probe never flips it.
    pub fn usable(&self, p: &Params, now: Instant) -> bool {
        if self.misses == 0 {
            return true;
        }
        let since = self.last_ok.or(self.miss_since).unwrap_or(now);
        now.saturating_duration_since(since) < p.down_after
    }

    /// One probe cycle: `attempts` are the results of its probes (the retry
    /// included); the cycle is answered when any of them is.
    pub fn record(&mut self, p: &Params, now: Instant, attempts: &[bool]) -> Outcome {
        for ok in attempts {
            if self.attempts.len() >= LOSS_WINDOW {
                self.attempts.pop_front();
            }
            self.attempts.push_back(*ok);
        }
        let loss_pct = self.loss_pct();
        let mut out = Outcome::default();
        if attempts.iter().any(|ok| *ok) {
            let outage = self
                .miss_since
                .map_or(Duration::ZERO, |t| now.saturating_duration_since(t));
            if self.down {
                out.change = Some(Change::Up { outage, loss_pct });
            }
            if self.alerted {
                out.notice = Some(Notice::Up { outage, loss_pct });
                self.last_up_alert = Some(now);
            }
            self.last_ok = Some(now);
            self.miss_since = None;
            self.misses = 0;
            self.down = false;
            self.alerted = false;
            return out;
        }
        self.misses += 1;
        let since = *self.miss_since.get_or_insert(now);
        let outage = now.saturating_duration_since(since);
        if !self.down && self.misses >= 2 && outage >= p.down_after {
            self.down = true;
            out.change = Some(Change::Down {
                misses: self.misses,
                outage,
                loss_pct,
            });
        }
        if !self.down {
            return out;
        }
        if !self.alerted {
            // Flapping: no new "down" right after an "up"; deferred while
            // the node stays down, dropped when it comes back first.
            let cooled = self
                .last_up_alert
                .is_none_or(|t| now.saturating_duration_since(t) >= p.flap_cooldown);
            if cooled {
                self.alerted = true;
                self.last_down_alert = Some(now);
                out.notice = Some(Notice::Down { outage, loss_pct });
            }
        } else if !p.realert.is_zero()
            && self
                .last_down_alert
                .is_some_and(|t| now.saturating_duration_since(t) >= p.realert)
        {
            self.last_down_alert = Some(now);
            out.notice = Some(Notice::StillDown { outage, loss_pct });
        }
        out
    }
}

/// Health of every configured relay-only node (shared by the watcher, the
/// directory and `/metrics`).
pub struct NodeWatch {
    pub params: Params,
    nodes: Mutex<HashMap<u32, Health>>,
}

impl NodeWatch {
    pub fn new(params: Params) -> NodeWatch {
        NodeWatch {
            params,
            nodes: Mutex::new(HashMap::new()),
        }
    }

    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<u32, Health>> {
        self.nodes.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn record(&self, node: u32, now: Instant, attempts: &[bool]) -> Outcome {
        let p = self.params;
        self.map()
            .entry(node)
            .or_default()
            .record(&p, now, attempts)
    }

    /// Smoothed directory view; a node never probed is usable.
    pub fn usable(&self, node: u32, now: Instant) -> bool {
        self.map()
            .get(&node)
            .is_none_or(|h| h.usable(&self.params, now))
    }

    /// `/metrics`: per-node probe loss ratio over the window and up/down.
    pub fn render_metrics(&self, now: Instant) -> String {
        let m = self.map();
        if m.is_empty() {
            return String::new();
        }
        let mut ids: Vec<u32> = m.keys().copied().collect();
        ids.sort_unstable();
        let mut loss = String::from("# TYPE archdesk_relay_node_probe_loss_ratio gauge\n");
        let mut up = String::from("# TYPE archdesk_relay_node_up gauge\n");
        for id in ids {
            let h = &m[&id];
            loss.push_str(&format!(
                "archdesk_relay_node_probe_loss_ratio{{node=\"{id}\"}} {:.3}\n",
                h.loss_ratio()
            ));
            up.push_str(&format!(
                "archdesk_relay_node_up{{node=\"{id}\"}} {}\n",
                u8::from(h.usable(&self.params, now))
            ));
        }
        loss.push_str(&up);
        loss
    }
}

/// Runs one probe cycle: `attempt(i)` up to `tries` times, `retry_after`
/// apart, stopping at the first answer. Returns every attempt's result.
pub async fn probe_cycle<F, Fut>(mut attempt: F, tries: u32, retry_after: Duration) -> Vec<bool>
where
    F: FnMut(u32) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let mut out = Vec::with_capacity(tries as usize);
    for i in 0..tries.max(1) {
        if i > 0 && !retry_after.is_zero() {
            tokio::time::sleep(retry_after).await;
        }
        let ok = attempt(i).await;
        out.push(ok);
        if ok {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);
    const MISS: &[bool] = &[false, false];
    const OK: &[bool] = &[true];

    /// Feeds `cycles` 30 s apart starting at `t`; returns the outcomes and
    /// the time of the next cycle.
    fn feed(h: &mut Health, p: &Params, t: Instant, cycles: &[&[bool]]) -> (Vec<Outcome>, Instant) {
        let mut now = t;
        let mut v = Vec::new();
        for c in cycles {
            v.push(h.record(p, now, c));
            now += p.poll;
        }
        (v, now)
    }

    fn notices(v: &[Outcome]) -> Vec<Notice> {
        v.iter().filter_map(|o| o.notice.clone()).collect()
    }

    #[test]
    fn single_loss_is_silent() {
        let p = Params::default();
        let mut h = Health::default();
        let t0 = Instant::now();
        let (v, t) = feed(&mut h, &p, t0, &[OK, MISS, OK, MISS, MISS, OK]);
        assert!(v.iter().all(|o| *o == Outcome::default()), "{v:?}");
        assert!(!h.is_down());
        assert!(h.usable(&p, t));
        // 6 of 9 attempts lost.
        assert_eq!(h.loss_pct(), 66);
    }

    /// A cycle answered on the retry counts as answered (the lost first
    /// attempt still shows in the loss ratio).
    #[test]
    fn retry_within_cycle_counts_as_answered() {
        let p = Params::default();
        let mut h = Health::default();
        let t0 = Instant::now();
        let retried: &[bool] = &[false, true];
        let (v, t) = feed(&mut h, &p, t0, &[retried; 10]);
        assert!(v.iter().all(|o| *o == Outcome::default()));
        assert!(!h.is_down() && h.usable(&p, t));
        assert!((h.loss_ratio() - 0.5).abs() < 1e-9);
    }

    #[tokio::test]
    async fn probe_cycle_retries_once_and_stops_on_answer() {
        let mut calls = 0;
        let r = probe_cycle(
            |i| {
                calls += 1;
                async move { i == 1 }
            },
            2,
            Duration::ZERO,
        )
        .await;
        assert_eq!(r, vec![false, true]);
        assert_eq!(calls, 2);
        let r = probe_cycle(|_| async { true }, 2, Duration::ZERO).await;
        assert_eq!(r, vec![true], "no retry after an answer");
        let r = probe_cycle(|_| async { false }, 2, Duration::ZERO).await;
        assert_eq!(r, vec![false, false]);
    }

    #[test]
    fn threshold_crossing_alerts_once() {
        let p = Params::default();
        let mut h = Health::default();
        let t0 = Instant::now();
        let (v, _) = h_feed_down(&mut h, &p, t0, 10);
        // Misses at 30..150 s: the 5th (first miss + 120 s) crosses.
        let first = v.iter().position(|o| o.notice.is_some()).unwrap();
        assert_eq!(first, 5, "{v:?}");
        assert!(matches!(
            v[first].change,
            Some(Change::Down { misses: 5, .. })
        ));
        assert_eq!(
            v[first].notice,
            Some(Notice::Down {
                outage: 120 * S,
                loss_pct: 90
            })
        );
        assert_eq!(notices(&v).len(), 1, "{v:?}");
        assert_eq!(v.iter().filter(|o| o.change.is_some()).count(), 1);
    }

    /// OK at t0, then `n` missed cycles.
    fn h_feed_down(h: &mut Health, p: &Params, t0: Instant, n: usize) -> (Vec<Outcome>, Instant) {
        let mut cycles: Vec<&[bool]> = vec![OK];
        cycles.extend(std::iter::repeat_n(MISS, n));
        feed(h, p, t0, &cycles)
    }

    #[test]
    fn recovery_is_one_message_with_duration() {
        let p = Params::default();
        let mut h = Health::default();
        let t0 = Instant::now();
        let (_, t) = h_feed_down(&mut h, &p, t0, 8);
        let o = h.record(&p, t, OK);
        // First miss at t0 + 30 s, answer at t0 + 270 s.
        assert_eq!(
            o.notice,
            Some(Notice::Up {
                outage: 240 * S,
                loss_pct: 88
            })
        );
        assert!(matches!(o.change, Some(Change::Up { .. })));
        let (v, _) = feed(&mut h, &p, t + p.poll, &[OK, OK]);
        assert!(notices(&v).is_empty());
        // Recovery before the threshold: nothing at all.
        let mut h = Health::default();
        let (_, t) = h_feed_down(&mut h, &p, t0, 3);
        assert_eq!(h.record(&p, t, OK), Outcome::default());
    }

    /// Down 2.5 min, up, down again: the second "down" waits for the
    /// cooldown, and its "up" is not sent when the "down" never was.
    #[test]
    fn flapping_does_not_spam() {
        let p = Params::default();
        let mut h = Health::default();
        let t0 = Instant::now();
        let mut cycles: Vec<&[bool]> = Vec::new();
        for _ in 0..6 {
            cycles.push(OK);
            cycles.extend(std::iter::repeat_n(MISS, 6));
        }
        cycles.push(OK);
        let (v, _) = feed(&mut h, &p, t0, &cycles);
        let n = notices(&v);
        // 6 outages of 150 s in ~21 min: down + up, then one more pair
        // after the 10 min cooldown.
        assert_eq!(
            n.iter()
                .filter(|x| matches!(x, Notice::Down { .. }))
                .count(),
            2,
            "{n:?}"
        );
        assert_eq!(
            n.iter().filter(|x| matches!(x, Notice::Up { .. })).count(),
            2,
            "{n:?}"
        );
        // Every state change is still logged.
        assert_eq!(v.iter().filter(|o| o.change.is_some()).count(), 12);
    }

    #[test]
    fn still_down_realerts_every_interval() {
        let p = Params::default();
        let mut h = Health::default();
        let t0 = Instant::now();
        // 2 h of misses: down at 150 s, then every 30 min.
        let (v, _) = h_feed_down(&mut h, &p, t0, 240);
        let n = notices(&v);
        assert!(matches!(n[0], Notice::Down { .. }));
        assert_eq!(n.len(), 4, "{n:?}");
        assert!(n[1..].iter().all(|x| matches!(x, Notice::StillDown { .. })));
        assert_eq!(
            n[1],
            Notice::StillDown {
                outage: 1920 * S,
                loss_pct: 100
            }
        );
        // Re-alerts off.
        let p0 = Params {
            realert: Duration::ZERO,
            ..p
        };
        let mut h = Health::default();
        let (v, _) = h_feed_down(&mut h, &p0, t0, 240);
        assert_eq!(notices(&v).len(), 1);
    }

    #[test]
    fn smoothed_view_for_the_directory() {
        let p = Params::default();
        let w = NodeWatch::new(p);
        let t0 = Instant::now();
        assert!(w.usable(1, t0), "never probed = usable");
        w.record(1, t0, OK);
        // One lost cycle (and its retry): still usable.
        w.record(1, t0 + 30 * S, MISS);
        assert!(w.usable(1, t0 + 31 * S));
        w.record(1, t0 + 60 * S, OK);
        assert!(w.usable(1, t0 + 61 * S));
        // Really dead: dropped once the last answer is 2 min old.
        for k in 3..=6 {
            w.record(1, t0 + k * 30 * S, MISS);
            assert_eq!(w.usable(1, t0 + k * 30 * S), k < 6, "k = {k}");
        }
        // Back on the first answer.
        w.record(1, t0 + 210 * S, OK);
        assert!(w.usable(1, t0 + 210 * S));
        // A node that never answered goes after `down_after` of misses.
        for k in 0..=4 {
            w.record(2, t0 + k * 30 * S, MISS);
        }
        assert!(!w.usable(2, t0 + 120 * S));
        let m = w.render_metrics(t0 + 210 * S);
        assert!(
            m.contains("archdesk_relay_node_probe_loss_ratio{node=\"1\"} 0.769"),
            "{m}"
        );
        assert!(m.contains("archdesk_relay_node_up{node=\"1\"} 1"), "{m}");
        assert!(m.contains("archdesk_relay_node_up{node=\"2\"} 0"), "{m}");
    }
}
