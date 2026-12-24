//! Basic delay/loss-based rate control (ARCHITECTURE §4.4, first version).
//!
//! The receiver reports, every ~250 ms, frames received/lost and the queueing
//! delay estimate `avg(recv - send) - min(recv - send over 10 s)` (clock offset
//! cancels out). The sender backs off on growing delay or real loss and probes
//! upwards slowly when the path is clean.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Receiver side: one-way delay tracking.
#[derive(Default)]
pub struct DelayMeter {
    samples: VecDeque<(Instant, i64)>,
    sum: i64,
    n: i64,
}

impl DelayMeter {
    /// `local_ms - send_ms` of a received frame (only differences matter).
    pub fn add(&mut self, now: Instant, owd_ms: i64) {
        self.samples.push_back((now, owd_ms));
        while self
            .samples
            .front()
            .is_some_and(|(t, _)| now.saturating_duration_since(*t) > Duration::from_secs(10))
        {
            self.samples.pop_front();
        }
        self.sum += owd_ms;
        self.n += 1;
    }

    /// Queueing delay of the interval since the last call.
    pub fn take_queue_ms(&mut self) -> u32 {
        if self.n == 0 {
            return 0;
        }
        let avg = self.sum / self.n;
        self.sum = 0;
        self.n = 0;
        let min = self.samples.iter().map(|s| s.1).min().unwrap_or(avg);
        u32::try_from((avg - min).max(0)).unwrap_or(u32::MAX)
    }
}

/// Host side: video frames sent but not yet seen by the controller.
///
/// The controller's feedback (1.17, appended to `CH_FEEDBACK`) carries the
/// highest video frame id it has seen a fragment of and its cumulative
/// received video bytes. Frames up to that id are acknowledged (lost ones
/// too: a later frame passed them). An in-flight cap on the age of the
/// oldest unacknowledged frame and on the bytes in flight keeps a stalled
/// path (UDP inside a TCP-like VPN that buffers for tens of seconds) from
/// accumulating a backlog: while over the cap the media thread produces no
/// new frames (the next frame carries the newest image).
#[derive(Default)]
pub struct Flight {
    frames: VecDeque<(u32, u32, Instant)>,
    bytes: u64,
    acked: Option<u32>,
    /// The peer reports acknowledgements (the cap applies only then).
    pub enabled: bool,
    /// (last reported cumulative u32, running total).
    recv: Option<(u32, u64)>,
    delivered: VecDeque<(Instant, u64)>,
    sent: VecDeque<(Instant, u64)>,
    sent_total: u64,
    blocked_since: Option<Instant>,
    /// Frames given up on (never acknowledged within the TTL).
    pub expired: u64,
    /// Last feedback whose received-bytes counter advanced.
    progress_at: Option<Instant>,
}

const MAX_TRACKED: usize = 4096;
const RATE_WINDOW: Duration = Duration::from_secs(2);
/// The controller's feedback interval (`CH_FEEDBACK`).
const FEEDBACK_EVERY: Duration = Duration::from_millis(250);
/// Video still reaching the peer this recently: the frames in flight are
/// queued in front of it, not lost (no expiry).
const ARRIVING: Duration = Duration::from_secs(1);

/// `a` is later than `b` in wrapping frame-id order.
fn newer(a: u32, b: u32) -> bool {
    a != b && a.wrapping_sub(b) < 1 << 31
}

/// The in-flight cap for a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FlightLimit {
    /// Oldest unacknowledged frame at most this old ...
    pub age: Duration,
    /// ... and at most this many bytes unacknowledged.
    pub bytes: u64,
    /// Unacknowledged frames older than this are counted as lost.
    pub ttl: Duration,
}

/// Normal ack latency = one-way + feedback interval (250 ms) + one-way back.
/// * age: max(1 s, 1.5 x baseline + 0.5 s), <= 6 s (the slack above the
///   normal latency x the rate is what a sudden bottleneck can queue);
/// * bytes (BDP-style): 32 KB + 2 x what the target sends in `age`, or -
///   once delivery collapsed (delivered < half of what was sent one RTT
///   earlier, `rates` = (sent, delivered) kbit/s from [`Flight::rates`]) -
///   max(64 KB, 2 x what was delivered in `age`): a path that delivers
///   100 kbit/s holds a few seconds of data at most, not the tens of
///   seconds a VPN buffers.
///
/// On a slow path (baseline >= 100 ms) the byte cap is a slow start: 64 KB
/// until delivery is measured, then 2 x delivered per `age`.
///
/// LAN / fast paths: 1 s and 32 KB + 2 s of the target - far above the
/// ~0.3 s / one feedback interval a LAN frame needs to be acknowledged (no
/// 60 fps regression); a static screen (little sent, all delivered) keeps
/// the target-based cap.
pub fn flight_limit(base_rtt_ms: u32, target_kbps: u32, rates: (u32, Option<u32>)) -> FlightLimit {
    let age_ms = (u64::from(base_rtt_ms) * 3 / 2 + 500).clamp(1000, 6000);
    let by_target = 32 * 1024 + u64::from(target_kbps) * 125 * age_ms / 1000 * 2;
    let by_delivery = |d: u32| (u64::from(d) * 125 * age_ms / 1000 * 2).max(64 * 1024);
    let bytes = match rates {
        // Delivery collapsed (any path).
        (sent, Some(d)) if sent > 100 && d.saturating_mul(2) < sent => by_delivery(d),
        // Slow path (>= 100 ms): slow start - 64 KB until delivery is
        // measured, then 2 x delivered per `age` (grows ~4x per RTT).
        (_, d) if base_rtt_ms >= 100 => by_delivery(d.unwrap_or(0)).min(by_target),
        _ => by_target,
    };
    FlightLimit {
        age: Duration::from_millis(age_ms),
        bytes,
        ttl: Duration::from_millis(age_ms + u64::from(base_rtt_ms).max(1000)),
    }
}

impl Flight {
    pub fn on_sent(&mut self, id: u32, bytes: usize, now: Instant) {
        let b = bytes as u64;
        self.sent_total += b;
        push_window(&mut self.sent, now, self.sent_total);
        if self.frames.len() >= MAX_TRACKED
            && let Some((_, b, _)) = self.frames.pop_front()
        {
            self.bytes -= u64::from(b);
        }
        self.frames.push_back((id, bytes as u32, now));
        self.bytes += b;
    }

    /// Controller feedback: highest frame id seen, cumulative video bytes received.
    pub fn on_ack(&mut self, highest: u32, recv_bytes: u32, now: Instant) {
        self.enabled = true;
        if self.acked.is_none_or(|a| newer(highest, a)) {
            self.acked = Some(highest);
        }
        if let Some(a) = self.acked {
            while let Some(&(id, b, _)) = self.frames.front() {
                if newer(id, a) {
                    break;
                }
                self.frames.pop_front();
                self.bytes -= u64::from(b);
            }
        }
        // The controller's counter starts at 0 with the session.
        let total = match self.recv {
            Some((last, total)) => total + u64::from(recv_bytes.wrapping_sub(last)),
            None => u64::from(recv_bytes),
        };
        if total > self.recv.map_or(0, |r| r.1) {
            self.progress_at = Some(now);
        }
        self.recv = Some((recv_bytes, total));
        push_window(&mut self.delivered, now, total);
    }

    /// Drops frames older than `ttl` (lost; a later frame was never seen either).
    pub fn expire(&mut self, now: Instant, ttl: Duration) {
        while let Some(&(_, b, at)) = self.frames.front() {
            if now.saturating_duration_since(at) <= ttl {
                break;
            }
            self.frames.pop_front();
            self.bytes -= u64::from(b);
            self.expired += 1;
        }
    }

    pub fn in_flight(&self) -> u64 {
        self.bytes
    }

    pub fn oldest_age(&self, now: Instant) -> Duration {
        self.frames
            .front()
            .map_or(Duration::ZERO, |f| now.saturating_duration_since(f.2))
    }

    /// Over the cap (only when the peer acknowledges)? Tracks how long.
    /// `queued`: the forward path is known to hold a queue (our pings are
    /// not answered in time): unacknowledged frames are then still on their
    /// way, not lost, and are never expired (expiring them would let the
    /// next burst into the same queue). The same holds while the peer still
    /// reports newly received video (within [`ARRIVING`]): an old
    /// unacknowledged frame then waits behind those bytes. Otherwise frames
    /// older than the TTL were lost (e.g. all frames of a Wi-Fi outage) and
    /// are dropped.
    pub fn check(&mut self, now: Instant, lim: FlightLimit, queued: bool) -> bool {
        let arriving = self
            .progress_at
            .is_some_and(|t| now.saturating_duration_since(t) <= ARRIVING);
        if !queued && !arriving {
            self.expire(now, lim.ttl);
        }
        let over = self.enabled && (self.oldest_age(now) > lim.age || self.bytes > lim.bytes);
        if over {
            self.blocked_since.get_or_insert(now);
        } else {
            self.blocked_since = None;
        }
        over
    }

    pub fn blocked_for(&self, now: Instant) -> Duration {
        self.blocked_since
            .map_or(Duration::ZERO, |t| now.saturating_duration_since(t))
    }

    /// (sent, delivered) video kbit/s: delivered over the last 2 s (by
    /// feedback arrival), sent over the 2 s that ended `lag` earlier (what
    /// those reports can already have seen: one RTT + a feedback interval).
    /// Delivered is `None` until the peer reported over at least 1 s.
    ///
    /// A sudden collapse on a slow path shows here with the first feedback
    /// that sees it (see [`Flight::fast_collapse`]): then both rates are
    /// those of the last feedback interval.
    pub fn rates(&self, now: Instant, lag: Duration) -> (u32, Option<u32>) {
        if let Some((sent, got)) = self.fast_collapse(lag) {
            return (sent, Some(got));
        }
        let at = now.checked_sub(lag).unwrap_or(now);
        let delivered = if self.enabled {
            span_kbps(&self.delivered, now)
        } else {
            None
        };
        (span_kbps(&self.sent, at).unwrap_or(0), delivered)
    }

    /// (sent, delivered) kbit/s over the last feedback interval when the
    /// peer received less than half of what was sent one baseline RTT
    /// earlier (`lag` - the feedback interval: the bytes that interval can
    /// have seen); `None` otherwise, on fast paths (baseline < 100 ms: LAN
    /// keeps the 2 s windows) and without recent feedback.
    ///
    /// Why (stall through a VPN, 3000 -> 250 kbit/s at 500 ms RTT): only
    /// the age cap noticed the collapse, ~1.2 s after it began; by then
    /// ~460 KB sat in the tunnel = ~15 s of RTT to drain. The first feedback
    /// that sees the collapse (~0.75 s) now switches the byte cap to the
    /// delivered rate ([`flight_limit`]: 64 KB at 250 kbit/s), which blocks
    /// new frames at once.
    fn fast_collapse(&self, lag: Duration) -> Option<(u32, u32)> {
        let rtt = lag.checked_sub(FEEDBACK_EVERY)?;
        if !self.enabled || rtt < Duration::from_millis(100) {
            return None;
        }
        let &(t1, v1) = self.delivered.back()?;
        let (t0, v0) = value_at(&self.delivered, t1.checked_sub(FEEDBACK_EVERY)?)?;
        let span = t1.saturating_duration_since(t0);
        // Sparse feedback (an outage) is no short window.
        if span > 3 * FEEDBACK_EVERY {
            return None;
        }
        let (_, s1) = value_at(&self.sent, t1.checked_sub(rtt)?)?;
        let (_, s0) = value_at(&self.sent, t0.checked_sub(rtt)?)?;
        let kbps = |b: u64| (b as f64 * 8.0 / 1000.0 / span.as_secs_f64()) as u32;
        let (sent, got) = (kbps(s1.saturating_sub(s0)), kbps(v1.saturating_sub(v0)));
        (sent > 100 && got.saturating_mul(2) < sent).then_some((sent, got))
    }
}

/// The forward path holds a queue: the last ping took far longer than the
/// baseline, or a ping has been waiting for its answer for long
/// (`ping_wait_ms`: since the first ping sent after the last answer).
pub fn forward_queued(base_rtt_ms: u32, last_rtt_ms: u32, ping_wait_ms: u32) -> bool {
    last_rtt_ms > base_rtt_ms.saturating_mul(2) + 1000
        || ping_wait_ms > base_rtt_ms.saturating_mul(2) + 2000
}

/// The `lag` for [`Flight::rates`]: one baseline RTT + one feedback interval.
pub fn rate_lag(base_rtt_ms: u32) -> Duration {
    Duration::from_millis(u64::from(base_rtt_ms).min(5000) + 250)
}

/// History kept for [`Flight::rates`] (the sent side is read up to 6 s back).
const HISTORY: Duration = Duration::from_secs(10);

fn push_window(w: &mut VecDeque<(Instant, u64)>, now: Instant, total: u64) {
    w.push_back((now, total));
    while w
        .front()
        .is_some_and(|(t, _)| now.saturating_duration_since(*t) > HISTORY)
    {
        w.pop_front();
    }
}

/// Counter value at `t` (the last sample at or before it).
fn value_at(w: &VecDeque<(Instant, u64)>, t: Instant) -> Option<(Instant, u64)> {
    w.iter().rev().find(|s| s.0 <= t).copied()
}

/// kbit/s of a cumulative byte counter over [`RATE_WINDOW`] ending at
/// `end`; `None` while the history covers less than 1 s of it.
fn span_kbps(w: &VecDeque<(Instant, u64)>, end: Instant) -> Option<u32> {
    let start = end.checked_sub(RATE_WINDOW)?;
    let (_, v1) = value_at(w, end)?;
    let (t0, v0) = value_at(w, start).or_else(|| w.front().copied())?;
    let span = end.saturating_duration_since(t0.max(start));
    if span < Duration::from_secs(1) {
        return None;
    }
    Some((v1.saturating_sub(v0) as f64 * 8.0 / 1000.0 / span.as_secs_f64()) as u32)
}

/// Lowest target a delay backoff goes to (kbit/s).
pub const BACKOFF_FLOOR_KBPS: u32 = 100;
/// After a delay backoff the target climbs back slowly for this long.
const SLOW_RECOVERY: Duration = Duration::from_secs(20);

/// Inputs of the delay / stall backoff ([`RateCtl::on_congestion`]), once a second.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Congestion {
    /// How long the in-flight cap has blocked new frames (0 = not blocked).
    pub blocked_ms: u32,
    pub srtt_ms: u32,
    /// RTT baseline (30 s minimum).
    pub min_rtt_ms: u32,
    /// Video sent / delivered to the controller over the last 2 s.
    pub sent_kbps: u32,
    pub delivered_kbps: Option<u32>,
    /// Time since the last authenticated packet from the peer: a total
    /// outage is not congestion we caused (no backoff then).
    pub peer_silent_ms: u32,
}

/// Sender side.
pub struct RateCtl {
    pub target: u32,
    pub max: u32,
    pub min: u32,
    pub adaptive: bool,
    /// Why the target last changed (for `--stats` / logs).
    pub reason: String,
    last_up: Instant,
    last_down: Instant,
    /// Gentle increases until then (after a delay backoff).
    slow_until: Option<Instant>,
    calm_since: Option<Instant>,
}

impl RateCtl {
    pub fn new(start_kbps: u32, max_kbps: u32, adaptive: bool, now: Instant) -> Self {
        RateCtl {
            target: start_kbps.min(max_kbps),
            max: max_kbps,
            min: 300.min(max_kbps),
            adaptive,
            reason: "start".into(),
            last_up: now,
            last_down: now,
            slow_until: None,
            calm_since: None,
        }
    }

    /// Delay / stall backoff (both modes; the manual bitrate is a ceiling,
    /// not a promise): when the delivered rate collapsed (< half of what was
    /// sent) and either the in-flight cap keeps blocking (the network does
    /// not drain what we send) or the RTT is inflated far above its
    /// baseline (> 3 x base + 400 ms), the target is halved
    /// (at most to 0.8 x delivered, never below [`BACKOFF_FLOOR_KBPS`]) at
    /// most once per max(1 s, 2 x baseline). Afterwards it climbs back
    /// slowly. A constant high RTT (VPN / far relay, ~1 s) is no trigger.
    /// Returns the new target when it changed.
    pub fn on_congestion(&mut self, c: &Congestion, now: Instant) -> Option<u32> {
        let base = c.min_rtt_ms.max(1);
        // Blocked by the cap AND a queue shows in the RTT (a slow start on
        // a long but healthy path also blocks for a moment, at the baseline).
        let stalled =
            c.blocked_ms >= base.max(1000) && c.srtt_ms > base.saturating_add((base / 2).max(250));
        let inflated = c.srtt_ms > base.saturating_mul(3).saturating_add(400);
        // Collapse = the path delivers less than half of what we sent one
        // RTT earlier, or (while the cap blocks, so nothing is sent) less
        // than half of the target. Never on a slow start (nothing measured).
        let old = self.target;
        let below = |x: u32| {
            c.delivered_kbps
                .is_some_and(|d| x > 100 && d.saturating_mul(2) < x)
        };
        let severe = c.peer_silent_ms < 1000
            && ((stalled && below(old)) || (inflated && below(c.sent_kbps)));
        if severe {
            self.calm_since = None;
            let spacing = Duration::from_millis(u64::from(base).saturating_mul(2).max(1000));
            if now.saturating_duration_since(self.last_down) < spacing {
                return None;
            }
            let half = old / 2;
            let by_delivery = c
                .delivered_kbps
                .filter(|d| *d > 0)
                .map_or(half, |d| d.saturating_mul(4) / 5);
            let t = half.min(by_delivery).max(BACKOFF_FLOOR_KBPS).min(old);
            self.last_down = now;
            self.slow_until = Some(now + SLOW_RECOVERY);
            // Short: the host reports at most 60 bytes of it to the controller.
            self.reason = format!(
                "delay backoff: {}, rtt {}/{} ms, got {} kbps",
                if stalled {
                    format!("stall {} ms", c.blocked_ms)
                } else {
                    "rtt up".to_string()
                },
                c.srtt_ms,
                c.min_rtt_ms,
                c.delivered_kbps.unwrap_or(0)
            );
            self.target = t;
            return (t != old).then_some(t);
        }
        // Manual mode has no feedback-driven probing: return to the chosen
        // bitrate step by step once the path is calm (3 s): +25 % (at least
        // 100 kbit/s) every 2 s; a new stall cuts it again at once.
        if !self.adaptive && old < self.max {
            let calm = c.blocked_ms == 0 && c.srtt_ms <= base.saturating_mul(2) + 200;
            if !calm {
                self.calm_since = None;
                return None;
            }
            let since = *self.calm_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= Duration::from_secs(3)
                && now.saturating_duration_since(self.last_up) >= Duration::from_secs(2)
            {
                self.last_up = now;
                self.target = (old + (old / 4).max(100)).min(self.max);
                self.reason = if self.target >= self.max {
                    "manual".into()
                } else {
                    "recovering after delay backoff".into()
                };
                return Some(self.target);
            }
        }
        None
    }

    pub fn set_max(&mut self, max_kbps: u32, adaptive: bool) {
        self.max = max_kbps.max(100);
        self.adaptive = adaptive;
        if !adaptive || self.target > self.max {
            self.target = self.max;
            self.reason = if adaptive { "cap" } else { "manual" }.into();
        }
    }

    /// Returns the new target when it changed noticeably.
    pub fn on_feedback(
        &mut self,
        frames: u32,
        lost: u32,
        queue_ms: u32,
        now: Instant,
    ) -> Option<u32> {
        if !self.adaptive {
            return None;
        }
        let total = frames.saturating_add(lost).max(1);
        let loss = lost as f32 / total as f32;
        let old = self.target;
        let since_down = now.saturating_duration_since(self.last_down);
        let slow = self.slow_until.is_some_and(|t| now < t);
        // `queue_ms` is the RELATIVE queueing delay (one-way delay above its
        // 10 s minimum): a constant high RTT (slow relay) never lowers the rate.
        let why = |kind: &str| {
            if loss > 0.03 {
                format!("{kind}: loss {:.0} %", loss * 100.0)
            } else {
                format!("{kind}: queue {queue_ms} ms")
            }
        };
        let t = if (queue_ms > 150 || loss > 0.10) && since_down > Duration::from_millis(300) {
            self.last_down = now;
            self.reason = why("down 30 %");
            old * 7 / 10
        } else if (queue_ms > 60 || loss > 0.03) && since_down > Duration::from_millis(500) {
            self.last_down = now;
            self.reason = why("down 10 %");
            old * 9 / 10
        } else if queue_ms < 25
            && loss < 0.01
            // No frame at all in the interval says nothing about the path
            // (a stall reports "queue 0"): no probing up on it.
            && frames + lost > 0
            && now.saturating_duration_since(self.last_up) > Duration::from_secs(1)
            && since_down > if slow { Duration::from_secs(3) } else { Duration::from_secs(2) }
        {
            self.last_up = now;
            if old < self.max {
                self.reason = if slow {
                    "probe up: recovering after delay backoff".into()
                } else {
                    "probe up: clean path".into()
                };
            }
            // Faster recovery far below the cap (x1.25), gentle near it and
            // after a delay backoff (x1.08).
            let step = if old * 2 < self.max && !slow {
                old / 4
            } else {
                old / 12
            };
            old + step.max(50)
        } else {
            old
        };
        // Below `min` only after a delay backoff: stay there until probed up.
        self.target = t.clamp(self.min.min(old).min(self.max), self.max);
        (self.target.abs_diff(old) * 20 > old).then_some(self.target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backs_off_on_delay_and_recovers() {
        let t0 = Instant::now();
        let mut c = RateCtl::new(4000, 8000, true, t0);
        let t = t0 + Duration::from_secs(1);
        assert_eq!(c.on_feedback(30, 0, 200, t), Some(2800));
        assert!(
            c.on_feedback(30, 0, 200, t).is_none(),
            "rate limited back-off"
        );
        let mut now = t;
        for _ in 0..30 {
            now += Duration::from_millis(1100);
            c.on_feedback(30, 0, 5, now);
        }
        assert!(c.target > 4000 && c.target <= 8000, "{}", c.target);
        c.set_max(1000, false);
        assert_eq!(c.target, 1000);
        assert!(
            c.on_feedback(1, 50, 900, now + Duration::from_secs(5))
                .is_none(),
            "manual mode"
        );
    }

    /// A constant 500 ms RTT relay with no loss: the one-way delay is high
    /// but constant, so the queueing estimate stays ~0 and the target climbs
    /// to the configured maximum.
    #[test]
    fn constant_high_rtt_keeps_max_bitrate() {
        let t0 = Instant::now();
        let mut m = DelayMeter::default();
        let mut c = RateCtl::new(4000, 12_000, true, t0);
        let mut now = t0;
        for i in 0..240 {
            now += Duration::from_millis(250);
            for k in 0..8 {
                // 250 ms one-way (500 ms RTT) +- 3 ms jitter, clock offset 7 s.
                m.add(now, 7000 + 250 + ((i + k) % 7) as i64 - 3);
            }
            c.on_feedback(8, 0, m.take_queue_ms(), now);
        }
        assert_eq!(c.target, 12_000, "{}", c.reason);
    }

    #[test]
    fn reasons_are_reported() {
        let t0 = Instant::now();
        let mut c = RateCtl::new(4000, 8000, true, t0);
        c.on_feedback(30, 0, 200, t0 + Duration::from_secs(1));
        assert!(c.reason.contains("queue 200 ms"), "{}", c.reason);
        c.on_feedback(20, 5, 0, t0 + Duration::from_secs(2));
        assert!(c.reason.contains("loss 20 %"), "{}", c.reason);
    }

    #[test]
    fn flight_acks_by_highest_id_and_expires() {
        let t = Instant::now();
        let mut f = Flight::default();
        for id in [u32::MAX - 1, u32::MAX, 0, 1] {
            f.on_sent(id, 1000, t);
        }
        assert_eq!(f.in_flight(), 4000);
        let lim = flight_limit(10, 1000, (0, None));
        assert!(!f.check(t, lim, false), "not enabled before the peer acks");
        // Wrapping ids: 0 is later than u32::MAX; frame u32::MAX - 1 was lost.
        f.on_ack(0, 2000, t + Duration::from_millis(100));
        assert_eq!(f.in_flight(), 1000);
        f.on_ack(u32::MAX, 2000, t + Duration::from_millis(150));
        assert_eq!(f.in_flight(), 1000, "an older ack changes nothing");
        assert!(
            f.check(t + Duration::from_millis(1600), lim, false),
            "too old"
        );
        assert!(f.blocked_for(t + Duration::from_millis(1700)) >= Duration::from_millis(100));
        // A queued path keeps its frames (they are still on their way) ...
        assert!(f.check(t + Duration::from_secs(10), lim, true));
        assert_eq!(f.in_flight(), 1000);
        // ... an answering one gives them up as lost (no deadlock after an outage).
        assert!(!f.check(t + Duration::from_secs(10), lim, false));
        assert_eq!((f.in_flight(), f.expired), (0, 1));
        assert!(forward_queued(500, 2100, 0) && forward_queued(500, 600, 3500));
        assert!(!forward_queued(500, 600, 1200));
    }

    /// One bottleneck link in front of a deep FIFO (UDP inside a TCP-like
    /// VPN), the host behind the in-flight cap and both rate controllers;
    /// 5 ms steps. Returns targets per second, the worst queueing delay per
    /// phase, frames sent and whether the cap ever blocked.
    struct SimOut {
        targets: Vec<(u64, u32)>,
        max_queue: Vec<u64>,
        sent: u64,
        blocked: bool,
        reasons: Vec<String>,
    }

    fn simulate(
        adaptive: bool,
        start: u32,
        max: u32,
        fps: u64,
        one_way: u64,
        phases: &[(u64, u32)],
    ) -> SimOut {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let mut rate = RateCtl::new(start, max, adaptive, t0);
        let mut fl = Flight {
            enabled: true,
            ..Flight::default()
        };
        let mut dm = DelayMeter::default();
        let mut link_free = 0f64;
        let mut link: VecDeque<(u64, u32, u32, u64)> = VecDeque::new();
        let mut fb: VecDeque<(u64, u32, u32, u32, u32)> = VecDeque::new();
        let mut pings: VecDeque<(u64, u64)> = VecDeque::new();
        let (mut hi, mut bytes, mut frames) = (None::<u32>, 0u32, 0u32);
        let mut srtt = 0u32;
        let (mut last_rtt, mut ping_wait) = (0u32, None::<u64>);
        let mut base: VecDeque<(u64, u32)> = VecDeque::new();
        let mut out = SimOut {
            targets: Vec::new(),
            max_queue: vec![0; phases.len()],
            sent: 0,
            blocked: false,
            reasons: Vec::new(),
        };
        // Video starts after the handshake (pings already measured the RTT).
        let (mut id, mut next_frame) = (0u32, 2000u64);
        let end = phases.last().unwrap().0;
        for ms in (0..end).step_by(5) {
            let ph = phases.iter().position(|p| ms < p.0).unwrap();
            let cap = f64::from(phases[ph].1);
            let now = at(ms);
            let min = base.iter().map(|b| b.1).min().unwrap_or(srtt);
            let lim = flight_limit(min, rate.target, fl.rates(now, rate_lag(min)));
            let wait = ping_wait.map_or(0, |t| ms - t) as u32;
            let blocked = fl.check(now, lim, forward_queued(min, last_rtt, wait));
            out.blocked |= blocked;
            if ms >= next_frame {
                next_frame += 1000 / fps;
                if !blocked {
                    let b = (rate.target * 125 / fps as u32).max(200);
                    let depart = (ms as f64).max(link_free) + f64::from(b) * 8.0 / cap;
                    link_free = depart;
                    link.push_back((depart as u64 + one_way, id, b, ms));
                    fl.on_sent(id, b as usize, now);
                    id = id.wrapping_add(1);
                    out.sent += 1;
                }
            }
            if ms % 1000 == 0 {
                pings.push_back(((ms as f64).max(link_free) as u64 + 2 * one_way, ms));
                ping_wait.get_or_insert(ms);
            }
            while link.front().is_some_and(|f| f.0 <= ms) {
                let (arr, i, b, sent) = link.pop_front().unwrap();
                hi = Some(i);
                bytes = bytes.wrapping_add(b);
                frames += 1;
                dm.add(now, (arr - sent) as i64);
                let q = arr - sent - one_way;
                out.max_queue[ph] = out.max_queue[ph].max(q);
            }
            while pings.front().is_some_and(|p| p.0 <= ms) {
                let (_, sent) = pings.pop_front().unwrap();
                let rtt = (ms - sent) as u32;
                last_rtt = rtt;
                ping_wait = None;
                srtt = if srtt == 0 { rtt } else { (srtt * 7 + rtt) / 8 };
                base.push_back((ms, rtt));
                while base.front().is_some_and(|b| ms - b.0 > 120_000) {
                    base.pop_front();
                }
            }
            if ms % 250 == 0
                && let Some(h) = hi
            {
                fb.push_back((ms + one_way, h, bytes, frames, dm.take_queue_ms()));
                frames = 0;
            }
            while fb.front().is_some_and(|f| f.0 <= ms) {
                let (_, h, b, n, q) = fb.pop_front().unwrap();
                fl.on_ack(h, b, now);
                rate.on_feedback(n, 0, q, now);
            }
            if ms % 1000 == 500 {
                let (sent, delivered) = fl.rates(now, rate_lag(min));
                let c = Congestion {
                    blocked_ms: fl.blocked_for(now).as_millis() as u32,
                    srtt_ms: srtt.max(wait),
                    min_rtt_ms: min,
                    sent_kbps: sent,
                    delivered_kbps: delivered,
                    peer_silent_ms: 0,
                };
                rate.on_congestion(&c, now);
                if out.reasons.last() != Some(&rate.reason) {
                    out.reasons.push(rate.reason.clone());
                }
                out.targets.push((ms, rate.target));
            }
        }
        out
    }

    fn target_at(o: &SimOut, ms: u64) -> u32 {
        o.targets
            .iter()
            .rev()
            .find(|t| t.0 <= ms)
            .map_or(0, |t| t.1)
    }

    /// The 2026-10-28 log: manual 4000 kbit/s through a VPN that delivers
    /// ~150 kbit/s, 250 ms each way. Before: the target never moved and the
    /// tunnel queue grew to tens of seconds (RTT 47 s). Now the backoff cuts
    /// the target to the floor within seconds, the queue stays bounded, and
    /// once the path recovers the manual bitrate comes back - slowly.
    #[test]
    fn stalled_vpn_backs_off_and_recovers_slowly() {
        let o = simulate(
            false,
            4000,
            4000,
            30,
            250,
            &[(60_000, 150), (180_000, 20_000)],
        );
        eprintln!(
            "max queue {:?} ms; target @5 s {} @10 s {} @70 s {} @90 s {}",
            o.max_queue,
            target_at(&o, 5_000),
            target_at(&o, 10_000),
            target_at(&o, 70_000),
            target_at(&o, 90_000)
        );
        assert!(target_at(&o, 15_000) <= 300, "{:?}", o.targets);
        assert!(
            o.max_queue[0] < 15_000,
            "queue bounded: {} ms",
            o.max_queue[0]
        );
        assert!(
            o.reasons.iter().any(|r| r.starts_with("delay backoff")),
            "{:?}",
            o.reasons
        );
        // The queue drains: the last 10 s of the slow phase have a short queue.
        let late = simulate(false, 4000, 4000, 30, 250, &[(50_000, 150), (60_000, 150)]);
        assert!(
            late.max_queue[1] < 5_000,
            "steady queue {} ms",
            late.max_queue[1]
        );
        // Recovery: slow at first, back to the manual bitrate later.
        assert!(target_at(&o, 66_000) < 1000, "{:?}", o.targets);
        assert_eq!(target_at(&o, 179_000), 4000, "{:?}", o.targets);
    }

    /// A fast tunnel that suddenly drops to 250 kbit/s under a manual
    /// 3000 kbit/s (the `stalled_tunnel_backs_off_and_recovers` scenario):
    /// the first feedback that sees the collapse blocks new frames, so the
    /// tunnel queues well under 10 s (before: ~1.2 s of full rate = ~15 s).
    #[test]
    fn sudden_collapse_is_caught_by_the_first_feedback() {
        let o = simulate(
            false,
            3000,
            3000,
            30,
            250,
            &[(8_000, 50_000), (40_000, 250)],
        );
        assert!(o.max_queue[1] < 10_000, "queue {:?} ms", o.max_queue);
        assert!(target_at(&o, 20_000) <= 600, "{:?}", o.targets);
    }

    /// Frames waiting behind video that still reaches the peer are queued,
    /// not lost: they are not expired (expiring them let the next burst into
    /// the same queue); once nothing arrives any more they are.
    #[test]
    fn frames_behind_arriving_video_do_not_expire() {
        let t = Instant::now();
        let at = |ms: u64| t + Duration::from_millis(ms);
        let mut f = Flight::default();
        f.on_sent(1, 1000, t);
        f.on_sent(2, 1000, t);
        let lim = flight_limit(500, 1000, (0, None));
        // Fragments of frame 1 keep arriving (a slow queue) ...
        for ms in (250..=3000).step_by(250) {
            f.on_ack(1, 100 + ms as u32 / 10, at(ms));
        }
        assert_eq!(f.in_flight(), 1000);
        assert!(f.check(at(3000), lim, false), "frame 2 still on its way");
        assert_eq!((f.in_flight(), f.expired), (1000, 0));
        // ... then nothing does: frame 2 was lost.
        assert!(!f.check(at(4100), lim, false));
        assert_eq!((f.in_flight(), f.expired), (0, 1));
    }

    /// Adaptive mode, same stall: the feedback controller and the backoff
    /// together keep the queue bounded; recovery climbs back above 2 Mbit/s.
    #[test]
    fn stalled_vpn_adaptive_mode() {
        let o = simulate(
            true,
            4000,
            8000,
            30,
            250,
            &[(60_000, 150), (180_000, 20_000)],
        );
        assert!(o.max_queue[0] < 15_000, "{} ms", o.max_queue[0]);
        assert!(target_at(&o, 20_000) <= 400, "{:?}", o.targets);
        assert!(target_at(&o, 179_000) > 2000, "{:?}", o.targets);
    }

    /// The physics baseline over that VPN: ~1 s RTT with enough capacity is
    /// normal - no backoff, the manual bitrate stays, every frame is sent.
    #[test]
    fn constant_one_second_rtt_is_not_congestion() {
        let o = simulate(false, 4000, 4000, 30, 500, &[(60_000, 20_000)]);
        assert!(o.targets.iter().all(|t| t.1 == 4000), "{:?}", o.reasons);
        // Only the slow start (first ~3 s of video) skips frames.
        assert!(o.sent >= 58 * 30 * 93 / 100, "{} frames", o.sent);
    }

    /// LAN, 60 fps at 20 Mbit/s: the in-flight cap never blocks, no backoff.
    #[test]
    fn lan_60_fps_is_never_capped() {
        let o = simulate(true, 20_000, 20_000, 60, 1, &[(30_000, 100_000)]);
        assert!(!o.blocked, "cap blocked on a LAN");
        assert!(o.sent >= 28 * 60 * 99 / 100, "{} frames", o.sent);
        assert!(
            !o.reasons.iter().any(|r| r.starts_with("delay")),
            "{:?}",
            o.reasons
        );
        assert_eq!(target_at(&o, 29_000), 20_000);
    }

    #[test]
    fn delay_meter_removes_offset() {
        let t = Instant::now();
        let mut m = DelayMeter::default();
        for d in [1000, 1002, 1001] {
            m.add(t, d);
        }
        assert!(m.take_queue_ms() <= 1);
        for d in [1100, 1120] {
            m.add(t, d);
        }
        assert!(m.take_queue_ms() >= 100);
    }
}
