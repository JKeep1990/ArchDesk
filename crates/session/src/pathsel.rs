//! Path selection hysteresis between the (warm) relay and a verified direct
//! pair. Pure logic, the clock is passed in.
//!
//! Bug 2026-10-28: both PCs behind one full-tunnel VPN; the "direct" pair
//! hairpinned through the VPN exit, answered only now and then, and the
//! session flipped p2p <-> relay 8+ times in 12 s, each flip stalling media.
//! Rules now:
//! * relay -> direct only after [`CONFIRM`] consecutive sealed challenge
//!   answers whose RTT is not worse than the relay's (hairpin pairs:
//!   [`CONFIRM_HAIRPIN`] answers clearly better than the relay);
//! * at least [`MIN_DWELL`] on a path before going direct again;
//! * a fallback (direct went silent) holds the relay for an exponential
//!   backoff (5 s .. 120 s, reset after 60 s of stable direct);
//! * at most [`MAX_SWITCHES_PER_MIN`] switches per minute, then the relay
//!   is kept for [`STICKY_RELAY`];
//! * on direct: back to the relay when it is much slower than the relay was.
//!
//! LAN fast lane: a verified LAN pair (private host candidate in our own
//! /24, proven by the sealed nonce challenge, not a hairpin) whose answers
//! come back at a LAN-like RTT (<= [`LAN_RTT_MS`]) switches after
//! [`CONFIRM_LAN`] such answers, without comparing against the relay sRTT
//! (a relay can not beat a LAN-like RTT by anything that matters, and a
//! near-zero relay RTT made the 5 ms tolerance reject scheduler jitter).
//! Dwell, backoff and the switch cap apply unchanged; a LAN pair with a
//! slower RTT (LAN subnet routed into a VPN tunnel) gets the full rules.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub const CONFIRM: u32 = 3;
pub const CONFIRM_HAIRPIN: u32 = 6;
/// LAN fast lane: consecutive LAN-like answers before relay -> direct.
pub const CONFIRM_LAN: u32 = 2;
/// Largest RTT that still counts as a LAN (Wi-Fi power save included).
pub const LAN_RTT_MS: u32 = 50;
pub const MIN_DWELL: Duration = Duration::from_secs(5);
pub const BACKOFF_MIN: Duration = Duration::from_secs(5);
pub const BACKOFF_MAX: Duration = Duration::from_secs(120);
/// Direct this long without trouble resets the backoff.
pub const STABLE: Duration = Duration::from_secs(60);
pub const MAX_SWITCHES_PER_MIN: usize = 4;
pub const STICKY_RELAY: Duration = Duration::from_secs(300);
/// On direct: this long much slower than the relay -> back to the relay.
const SLOWER_FOR: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Move {
    Stay,
    ToDirect,
    ToRelay,
}

/// What the session knows right now.
#[derive(Debug, Clone, Copy, Default)]
pub struct Inputs {
    /// A verified direct pair received authenticated traffic recently.
    pub direct_alive: bool,
    /// Smoothed RTT of that pair (sealed challenge answers).
    pub direct_srtt: Option<u32>,
    /// The pair is a hairpin through our own NAT / VPN exit.
    pub hairpin: bool,
    /// A relay (UDP or WebSocket) is usable.
    pub relay_up: bool,
    /// Smoothed RTT measured while on the relay.
    pub relay_srtt: Option<u32>,
}

/// Direct RTT `d` is acceptable against relay RTT `r`: not worse (5 %
/// measurement tolerance, at least 5 ms); a hairpin must be clearly better.
pub fn acceptable(d: u32, r: Option<u32>, hairpin: bool) -> bool {
    match r {
        None => !hairpin,
        Some(r) if hairpin => d.saturating_add((r / 5).max(30)) <= r,
        Some(r) => d <= r + (r / 20).max(5),
    }
}

pub struct PathSel {
    on_direct: bool,
    last_switch: Option<Instant>,
    good: u32,
    /// Consecutive LAN-like answers on a LAN pair (fast lane).
    lan_good: u32,
    switches: VecDeque<Instant>,
    hold_until: Option<Instant>,
    backoff: Duration,
    slower_since: Option<Instant>,
    /// A decision worth one log line (taken by the session).
    pub note: Option<String>,
}

impl Default for PathSel {
    fn default() -> Self {
        PathSel {
            on_direct: false,
            last_switch: None,
            good: 0,
            lan_good: 0,
            switches: VecDeque::new(),
            hold_until: None,
            backoff: BACKOFF_MIN,
            slower_since: None,
            note: None,
        }
    }
}

impl PathSel {
    pub fn on_direct(&self) -> bool {
        self.on_direct
    }

    /// Consecutive good direct samples so far.
    pub fn good(&self) -> u32 {
        self.good
    }

    /// Remaining relay hold (backoff / switch cap), if any.
    pub fn held(&self, now: Instant) -> Option<Duration> {
        self.hold_until
            .and_then(|t| t.checked_duration_since(now))
            .filter(|d| !d.is_zero())
    }

    /// A sealed challenge answer on the best direct pair (RTT in ms).
    pub fn on_sample(&mut self, rtt_ms: u32, relay_srtt: Option<u32>, hairpin: bool) {
        self.on_pair_sample(rtt_ms, relay_srtt, hairpin, false);
    }

    /// [`Self::on_sample`] that also knows whether the pair is a verified
    /// LAN pair (fast lane, see the module docs).
    pub fn on_pair_sample(
        &mut self,
        rtt_ms: u32,
        relay_srtt: Option<u32>,
        hairpin: bool,
        lan: bool,
    ) {
        if self.on_direct {
            return;
        }
        if acceptable(rtt_ms, relay_srtt, hairpin) {
            self.good = self.good.saturating_add(1);
        } else {
            self.good = 0;
        }
        if lan && !hairpin && rtt_ms <= LAN_RTT_MS {
            self.lan_good = self.lan_good.saturating_add(1);
        } else {
            self.lan_good = 0;
        }
    }

    /// The LAN fast lane is open for this pair right now.
    fn lan_ready(&self, i: &Inputs, lan: bool) -> bool {
        lan && !i.hairpin
            && self.lan_good >= CONFIRM_LAN
            && i.direct_srtt.is_some_and(|d| d <= LAN_RTT_MS)
    }

    fn recent_switches(&mut self, now: Instant) -> usize {
        while self
            .switches
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) > Duration::from_secs(60))
        {
            self.switches.pop_front();
        }
        self.switches.len()
    }

    fn switch(&mut self, now: Instant, direct: bool) {
        self.on_direct = direct;
        self.last_switch = Some(now);
        self.switches.push_back(now);
        self.good = 0;
        self.lan_good = 0;
        self.slower_since = None;
    }

    fn fall_back(&mut self, now: Instant, why: &str) -> Move {
        self.switch(now, false);
        let hold = self.backoff;
        self.backoff = (self.backoff * 2).min(BACKOFF_MAX);
        let (until, what) = if self.recent_switches(now) >= MAX_SWITCHES_PER_MIN {
            (
                now + STICKY_RELAY,
                format!(
                    "switch cap ({MAX_SWITCHES_PER_MIN}/min) reached: staying on the relay for {} s",
                    STICKY_RELAY.as_secs()
                ),
            )
        } else {
            (
                now + hold,
                format!("next direct attempt in >= {} s", hold.as_secs()),
            )
        };
        self.hold_until = Some(until);
        self.note = Some(format!("path: direct -> relay ({why}); {what}"));
        Move::ToRelay
    }

    pub fn tick(&mut self, now: Instant, i: &Inputs) -> Move {
        self.tick_pair(now, i, false)
    }

    /// [`Self::tick`]; `lan`: the best direct pair is a verified LAN pair.
    pub fn tick_pair(&mut self, now: Instant, i: &Inputs, lan: bool) -> Move {
        if self.on_direct {
            if !i.direct_alive {
                return self.fall_back(now, "direct path silent");
            }
            if !i.relay_up {
                self.slower_since = None;
                return Move::Stay;
            }
            let much_slower = matches!(
                (i.direct_srtt, i.relay_srtt),
                (Some(d), Some(r)) if d > r + r / 2 + 100
            );
            if much_slower {
                let since = *self.slower_since.get_or_insert(now);
                if now.saturating_duration_since(since) >= SLOWER_FOR {
                    return self.fall_back(now, "direct much slower than the relay");
                }
            } else {
                self.slower_since = None;
            }
            if self
                .last_switch
                .is_some_and(|t| now.saturating_duration_since(t) >= STABLE)
            {
                self.backoff = BACKOFF_MIN;
            }
            return Move::Stay;
        }
        if !i.direct_alive {
            self.good = 0;
            self.lan_good = 0;
            return Move::Stay;
        }
        if !i.relay_up {
            // Nothing else works: use the direct pair at once.
            self.switch(now, true);
            return Move::ToDirect;
        }
        if self.held(now).is_some()
            || self
                .last_switch
                .is_some_and(|t| now.saturating_duration_since(t) < MIN_DWELL)
        {
            return Move::Stay;
        }
        let fast = self.lan_ready(i, lan);
        let need = if fast {
            CONFIRM_LAN
        } else if i.hairpin {
            CONFIRM_HAIRPIN
        } else {
            CONFIRM
        };
        if !fast
            && (self.good < need
                || i.direct_srtt
                    .is_some_and(|d| !acceptable(d, i.relay_srtt, i.hairpin)))
        {
            return Move::Stay;
        }
        if self.recent_switches(now) >= MAX_SWITCHES_PER_MIN {
            self.hold_until = Some(now + STICKY_RELAY);
            self.note = Some(format!(
                "path: switch cap ({MAX_SWITCHES_PER_MIN}/min) reached: staying on the relay for {} s",
                STICKY_RELAY.as_secs()
            ));
            return Move::Stay;
        }
        self.switch(now, true);
        self.note = Some(format!(
            "path: relay -> direct after {need} confirmed checks{} (direct {} ms, relay {} ms)",
            if fast { " (LAN)" } else { "" },
            i.direct_srtt.map_or("?".into(), |d| d.to_string()),
            i.relay_srtt.map_or("?".into(), |r| r.to_string())
        ));
        Move::ToDirect
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn up(d: u32, r: u32) -> Inputs {
        Inputs {
            direct_alive: true,
            direct_srtt: Some(d),
            hairpin: false,
            relay_up: true,
            relay_srtt: Some(r),
        }
    }

    /// The 2026-10-28 log: the direct pair answers for ~1-2 s, goes silent
    /// for ~1 s, answers again... Before: a switch on every change (8 in
    /// 12 s). Now at most a few switches per minute, then the relay sticks.
    #[test]
    fn intermittent_direct_does_not_flap() {
        let t0 = Instant::now();
        let mut s = PathSel::default();
        let mut switches = 0;
        for step in 0..1200u64 {
            let now = t0 + Duration::from_millis(step * 100);
            // 1.5 s alive, 1 s silent, repeating (5 min).
            let alive = (step % 25) < 15;
            if alive && step % 3 == 0 {
                s.on_sample(800, Some(900), false);
            }
            let mut i = up(800, 900);
            i.direct_alive = alive;
            if s.tick(now, &i) != Move::Stay {
                switches += 1;
            }
        }
        assert!(switches <= MAX_SWITCHES_PER_MIN + 1, "{switches} switches");
        assert!(!s.on_direct(), "ends on the relay");
        assert!(
            s.held(t0 + Duration::from_secs(120)).is_some(),
            "sticky relay"
        );
    }

    #[test]
    fn needs_confirmed_checks_and_never_a_slower_path() {
        let t0 = Instant::now();
        let mut s = PathSel::default();
        // Slower than the relay: never taken, however many answers.
        for k in 0..10 {
            s.on_sample(300, Some(200), false);
            assert_eq!(
                s.tick(t0 + Duration::from_millis(k * 100), &up(300, 200)),
                Move::Stay
            );
        }
        // Equal or better: after CONFIRM answers.
        for k in 0..CONFIRM - 1 {
            s.on_sample(5, Some(6), false);
            assert_eq!(
                s.tick(t0 + Duration::from_secs(2 + u64::from(k)), &up(5, 6)),
                Move::Stay
            );
        }
        s.on_sample(5, Some(6), false);
        assert_eq!(
            s.tick(t0 + Duration::from_secs(9), &up(5, 6)),
            Move::ToDirect
        );
        // Silent direct: back to the relay at once, then a backoff hold.
        let mut i = up(5, 6);
        i.direct_alive = false;
        let t1 = t0 + Duration::from_secs(10);
        assert_eq!(s.tick(t1, &i), Move::ToRelay);
        for _ in 0..CONFIRM {
            s.on_sample(5, Some(6), false);
        }
        assert_eq!(
            s.tick(t1 + Duration::from_secs(1), &up(5, 6)),
            Move::Stay,
            "held"
        );
        for _ in 0..CONFIRM {
            s.on_sample(5, Some(6), false);
        }
        assert_eq!(
            s.tick(t1 + Duration::from_secs(6), &up(5, 6)),
            Move::ToDirect
        );
    }

    #[test]
    fn hairpin_needs_more_and_clearly_better() {
        let t0 = Instant::now();
        let mut s = PathSel::default();
        let mut i = up(850, 900);
        i.hairpin = true;
        for k in 0..20 {
            s.on_sample(850, Some(900), true);
            assert_eq!(s.tick(t0 + Duration::from_millis(k * 100), &i), Move::Stay);
        }
        i.direct_srtt = Some(300);
        for k in 0..CONFIRM_HAIRPIN - 1 {
            s.on_sample(300, Some(900), true);
            assert_eq!(
                s.tick(t0 + Duration::from_secs(3 + u64::from(k)), &i),
                Move::Stay
            );
        }
        s.on_sample(300, Some(900), true);
        assert_eq!(s.tick(t0 + Duration::from_secs(10), &i), Move::ToDirect);
    }

    #[test]
    fn relay_down_uses_direct_and_slow_direct_goes_back() {
        let t0 = Instant::now();
        let mut s = PathSel::default();
        let mut i = up(50, 40);
        i.relay_up = false;
        assert_eq!(s.tick(t0, &i), Move::ToDirect);
        // Relay back, direct much slower for 5 s: back to the relay.
        let slow = up(900, 300);
        let mut last = Move::Stay;
        for k in 0..60 {
            last = s.tick(t0 + Duration::from_millis(1000 + k * 100), &slow);
            if last != Move::Stay {
                break;
            }
        }
        assert_eq!(last, Move::ToRelay);
    }

    /// CI 2026-11-15: a jittery first answer (22 ms) against a ~0 ms relay
    /// held the LAN pair on the relay for ~5 s (sRTT had to decay below
    /// relay + 5 ms). A verified LAN pair at a LAN-like RTT now switches
    /// after [`CONFIRM_LAN`] answers, whatever the relay measures.
    #[test]
    fn lan_pair_switches_fast_despite_a_near_zero_relay() {
        let t0 = Instant::now();
        let mut s = PathSel::default();
        let i = up(22, 0);
        s.on_pair_sample(22, Some(0), false, true);
        assert_eq!(s.tick_pair(t0, &i, true), Move::Stay, "one answer");
        // The same pair without the LAN flag: the full rules hold it.
        let mut n = PathSel::default();
        for k in 0..CONFIRM + 2 {
            n.on_pair_sample(22, Some(0), false, false);
            assert_eq!(
                n.tick_pair(t0 + Duration::from_millis(u64::from(k) * 200), &i, false),
                Move::Stay
            );
        }
        s.on_pair_sample(1, Some(0), false, true);
        assert_eq!(
            s.tick_pair(t0 + Duration::from_millis(200), &i, true),
            Move::ToDirect
        );
        assert!(s.note.as_deref().is_some_and(|n| n.contains("(LAN)")));
    }

    /// A LAN pair whose answers are not LAN-like (LAN subnet routed into a
    /// VPN tunnel) and a hairpin never take the fast lane.
    #[test]
    fn slow_lan_pair_and_hairpin_get_the_full_rules() {
        let t0 = Instant::now();
        let mut s = PathSel::default();
        let i = up(300, 900);
        for k in 0..CONFIRM - 1 {
            s.on_pair_sample(300, Some(900), false, true);
            assert_eq!(
                s.tick_pair(t0 + Duration::from_millis(u64::from(k) * 200), &i, true),
                Move::Stay
            );
        }
        s.on_pair_sample(300, Some(900), false, true);
        assert_eq!(
            s.tick_pair(t0 + Duration::from_secs(1), &i, true),
            Move::ToDirect
        );
        assert!(s.note.as_deref().is_some_and(|n| !n.contains("(LAN)")));

        let mut h = PathSel::default();
        let mut hi = up(5, 900);
        hi.hairpin = true;
        for k in 0..CONFIRM_HAIRPIN - 1 {
            h.on_pair_sample(5, Some(900), true, true);
            assert_eq!(
                h.tick_pair(t0 + Duration::from_millis(u64::from(k) * 200), &hi, true),
                Move::Stay
            );
        }
        h.on_pair_sample(5, Some(900), true, true);
        assert_eq!(
            h.tick_pair(t0 + Duration::from_secs(2), &hi, true),
            Move::ToDirect
        );
    }

    /// A spike breaks the LAN streak; after a fallback the backoff hold and
    /// the dwell apply to the fast lane too.
    #[test]
    fn lan_fast_lane_keeps_backoff_and_dwell() {
        let t0 = Instant::now();
        let mut s = PathSel::default();
        let i = up(2, 40);
        s.on_pair_sample(2, Some(40), false, true);
        s.on_pair_sample(80, Some(40), false, true);
        s.on_pair_sample(2, Some(40), false, true);
        assert_eq!(s.tick_pair(t0, &i, true), Move::Stay, "streak broken");
        s.on_pair_sample(2, Some(40), false, true);
        assert_eq!(s.tick_pair(t0, &i, true), Move::ToDirect);
        let mut dead = i;
        dead.direct_alive = false;
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(s.tick_pair(t1, &dead, true), Move::ToRelay);
        for k in 1..50u64 {
            s.on_pair_sample(2, Some(40), false, true);
            let now = t1 + Duration::from_millis(k * 100);
            assert_eq!(s.tick_pair(now, &i, true), Move::Stay, "held at {k}");
        }
        s.on_pair_sample(2, Some(40), false, true);
        assert_eq!(
            s.tick_pair(t1 + Duration::from_secs(5), &i, true),
            Move::ToDirect
        );
    }

    /// The 2026-10-28 flapping pattern on a LAN pair: the fast lane changes
    /// only the confirmation, the switch cap still ends it on the relay.
    #[test]
    fn intermittent_lan_pair_does_not_flap() {
        let t0 = Instant::now();
        let mut s = PathSel::default();
        let mut switches = 0;
        for step in 0..1200u64 {
            let now = t0 + Duration::from_millis(step * 100);
            let alive = (step % 25) < 15;
            if alive && step % 2 == 0 {
                s.on_pair_sample(3, Some(40), false, true);
            }
            let mut i = up(3, 40);
            i.direct_alive = alive;
            if s.tick_pair(now, &i, true) != Move::Stay {
                switches += 1;
            }
        }
        assert!(switches <= MAX_SWITCHES_PER_MIN + 1, "{switches} switches");
        assert!(!s.on_direct(), "ends on the relay");
    }
}
