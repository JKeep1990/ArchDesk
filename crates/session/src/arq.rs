//! Reliable, ordered control channel (selective-repeat ARQ).
//!
//! The ACK is `[ack channel][next expected u32]`, plus a bitmap of what
//! arrived after the first hole (bit `i` = `next expected + 1 + i`) while
//! there is one. Older peers read only the first five bytes and never send
//! the bitmap; then three duplicate ACKs trigger the fast retransmission.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use crate::wire::{CH_ACK, CH_CTRL, u32_at};

/// Maximum unacknowledged messages; further sends wait in `queue`.
const WINDOW: usize = 256;
const MIN_RTO: Duration = Duration::from_millis(150);
const MAX_RTO: Duration = Duration::from_secs(2);

struct Pending {
    seq: u32,
    pkt: Vec<u8>,
    sent: Instant,
    tries: u32,
    /// Reported as received by the ACK bitmap: never sent again.
    sacked: bool,
}

/// Packets reported as received after a hole before the hole counts as lost
/// (reordering is not loss).
const REORDER: u32 = 3;

pub struct ArqSend {
    ch: u8,
    next: u32,
    unacked: VecDeque<Pending>,
    queue: VecDeque<Vec<u8>>,
    srtt: Option<Duration>,
    /// Session ping sRTT (ms): Karn's rule keeps `srtt` stale while every
    /// message is a retransmission (a stalled path).
    hint_ms: u32,
    /// The peer sends ACK bitmaps.
    peer_sacks: bool,
    dup_acks: u32,
    /// The session is closing: no retransmission backoff.
    urgent: bool,
    /// Packets sent for the first time / again since [`Self::take_loss`].
    fresh: u32,
    resent: u32,
}

/// RTO cap on slow paths: max(2 s, 2 x path sRTT), at most this.
const MAX_RTO_SLOW: Duration = Duration::from_secs(15);

impl Default for ArqSend {
    fn default() -> Self {
        Self::new(CH_CTRL)
    }
}

impl ArqSend {
    /// A sender on data channel ch (control or bulk).
    pub fn new(ch: u8) -> Self {
        ArqSend {
            ch,
            next: 0,
            unacked: VecDeque::new(),
            queue: VecDeque::new(),
            srtt: None,
            hint_ms: 0,
            peer_sacks: false,
            dup_acks: 0,
            urgent: false,
            fresh: 0,
            resent: 0,
        }
    }

    /// The session is closing: the last messages (the Bye) are repeated at
    /// the base interval, without backoff, so they arrive on a lossy path
    /// before the bounded wait for their ACK is over.
    pub fn set_urgent(&mut self) {
        self.urgent = true;
    }

    /// (packets sent for the first time, retransmissions) since the last call.
    pub fn take_loss(&mut self) -> (u32, u32) {
        (
            std::mem::take(&mut self.fresh),
            std::mem::take(&mut self.resent),
        )
    }

    /// The session's smoothed ping RTT (updates the RTO floor and cap).
    pub fn set_rtt_hint(&mut self, srtt_ms: u32) {
        self.hint_ms = srtt_ms;
    }

    fn rto(&self, tries: u32) -> Duration {
        let hint = Duration::from_millis(u64::from(self.hint_ms));
        let base = self
            .srtt
            .map_or(Duration::from_millis(300), |r| (r * 2).max(MIN_RTO))
            .max(hint * 5 / 4);
        let cap = MAX_RTO.max(hint * 2).min(MAX_RTO_SLOW);
        let tries = if self.urgent { 0 } else { tries };
        (base * 2u32.saturating_pow(tries.min(4))).min(cap)
    }

    /// Queues a message; returns the packets (inner payloads) to send now.
    pub fn push(&mut self, msg: &[u8], now: Instant) -> Vec<Vec<u8>> {
        self.queue.push_back(msg.to_vec());
        self.flush(now)
    }

    fn flush(&mut self, now: Instant) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        while self.unacked.len() < WINDOW
            && let Some(m) = self.queue.pop_front()
        {
            let seq = self.next;
            self.next += 1;
            let mut pkt = Vec::with_capacity(5 + m.len());
            pkt.push(self.ch);
            pkt.extend_from_slice(&seq.to_le_bytes());
            pkt.extend_from_slice(&m);
            out.push(pkt.clone());
            self.unacked.push_back(Pending {
                seq,
                pkt,
                sent: now,
                tries: 0,
                sacked: false,
            });
            self.fresh += 1;
        }
        out
    }

    /// Cumulative ack: everything below `next_expected` arrived.
    pub fn on_ack(&mut self, next_expected: u32, now: Instant) -> Vec<Vec<u8>> {
        while let Some(p) = self.unacked.front() {
            if p.seq >= next_expected {
                break;
            }
            // A packet the bitmap reported was measured then.
            if p.tries == 0 && !p.sacked {
                let sample = now.saturating_duration_since(p.sent);
                self.sample(sample);
            }
            self.unacked.pop_front();
        }
        self.flush(now)
    }

    fn sample(&mut self, rtt: Duration) {
        self.srtt = Some(match self.srtt {
            Some(s) => (s * 7 + rtt) / 8,
            None => rtt,
        });
    }

    /// An ACK payload (after the channel byte): the cumulative part and the
    /// bitmap, if any. Returns new packets and the ones known to be lost.
    pub fn on_ack_payload(&mut self, body: &[u8], now: Instant) -> Vec<Vec<u8>> {
        let Some(next) = u32_at(body, 0) else {
            return Vec::new();
        };
        let bits = &body[4..];
        let advanced = self.unacked.front().is_some_and(|p| p.seq < next);
        let mut out = self.on_ack(next, now);
        let Some(first) = self.unacked.front().map(|p| p.seq) else {
            self.dup_acks = 0;
            return out;
        };
        // Not older than the front: a late ACK says nothing about holes.
        if next != first {
            return out;
        }
        // Everything below this is lost unless it arrived.
        let mut lost_below = first;
        if bits.is_empty() {
            self.dup_acks = if advanced { 0 } else { self.dup_acks + 1 };
            if self.peer_sacks || self.dup_acks < REORDER {
                return out;
            }
            self.dup_acks = 0;
            lost_below = first + 1;
        } else {
            self.peer_sacks = true;
            let mut above = 0;
            for i in (0..bits.len() * 8).rev() {
                if bits[i / 8] & (1 << (i % 8)) == 0 {
                    continue;
                }
                above += 1;
                if let Some(p) = self.unacked.get_mut(i + 1)
                    && !p.sacked
                {
                    p.sacked = true;
                    if p.tries == 0 {
                        let sample = now.saturating_duration_since(p.sent);
                        self.sample(sample);
                    }
                }
                if above == REORDER {
                    lost_below = first + i as u32 + 1;
                }
            }
        }
        // Each hole once per round trip.
        let again = self
            .srtt
            .unwrap_or(MIN_RTO)
            .max(Duration::from_millis(u64::from(self.hint_ms)))
            .max(Duration::from_millis(10));
        let mut resent = 0;
        for p in self.unacked.iter_mut().take_while(|p| p.seq < lost_below) {
            if !p.sacked && (p.tries == 0 || now.saturating_duration_since(p.sent) >= again) {
                p.sent = now;
                p.tries += 1;
                resent += 1;
                out.push(p.pkt.clone());
            }
        }
        self.resent += resent;
        out
    }

    /// Retransmissions that are due.
    pub fn due(&mut self, now: Instant) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let rtos: Vec<Duration> = self.unacked.iter().map(|p| self.rto(p.tries)).collect();
        for (p, rto) in self.unacked.iter_mut().zip(rtos) {
            if !p.sacked && now.saturating_duration_since(p.sent) >= rto {
                p.sent = now;
                p.tries += 1;
                out.push(p.pkt.clone());
            }
        }
        self.resent += out.len() as u32;
        out
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.unacked
            .iter()
            .filter(|p| !p.sacked)
            .map(|p| p.sent + self.rto(p.tries))
            .min()
    }

    pub fn in_flight(&self) -> usize {
        self.unacked.len() + self.queue.len()
    }

    pub fn rtt(&self) -> Option<Duration> {
        self.srtt
    }
}

pub struct ArqRecv {
    ack_ch: u8,
    expected: u32,
    held: BTreeMap<u32, Vec<u8>>,
}

impl Default for ArqRecv {
    fn default() -> Self {
        Self::new(CH_ACK)
    }
}

impl ArqRecv {
    /// A receiver answering on ack channel ck_ch.
    pub fn new(ack_ch: u8) -> Self {
        ArqRecv {
            ack_ch,
            expected: 0,
            held: BTreeMap::new(),
        }
    }

    /// Takes a CTRL payload (after the channel byte); returns the messages now
    /// deliverable in order and the ACK packet to send back.
    pub fn on_data(&mut self, body: &[u8]) -> (Vec<Vec<u8>>, Vec<u8>) {
        let mut out = Vec::new();
        if let Some(seq) = u32_at(body, 0) {
            let msg = body[4..].to_vec();
            if seq == self.expected {
                out.push(msg);
                self.expected += 1;
                while let Some(m) = self.held.remove(&self.expected) {
                    out.push(m);
                    self.expected += 1;
                }
            } else if seq > self.expected && seq - self.expected < WINDOW as u32 * 4 {
                self.held.insert(seq, msg);
            }
        }
        let mut ack = vec![self.ack_ch];
        ack.extend_from_slice(&self.expected.to_le_bytes());
        // What arrived beyond the first hole (at most one send window).
        if let Some((&last, _)) = self
            .held
            .range(..=self.expected + WINDOW as u32)
            .next_back()
        {
            let mut bits = vec![0u8; ((last - self.expected - 1) / 8 + 1) as usize];
            for (&seq, _) in self.held.range(..=last) {
                let i = (seq - self.expected - 1) as usize;
                bits[i / 8] |= 1 << (i % 8);
            }
            ack.extend_from_slice(&bits);
        }
        (out, ack)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A slow / stalled path (ping sRTT 4 s): no retransmission every 2 s.
    #[test]
    fn rto_follows_the_path_rtt() {
        let t0 = Instant::now();
        let mut s = ArqSend::default();
        let _ = s.push(&[1], t0);
        assert_eq!(
            s.due(t0 + Duration::from_millis(400)).len(),
            1,
            "default 300 ms"
        );
        let mut s = ArqSend::default();
        s.set_rtt_hint(4000);
        let _ = s.push(&[1], t0);
        assert!(s.due(t0 + Duration::from_secs(4)).is_empty());
        assert_eq!(s.due(t0 + Duration::from_millis(5100)).len(), 1);
        // Backoff capped at 2 x the path RTT (8 s), not 2 s.
        let t1 = t0 + Duration::from_millis(5100);
        assert!(s.due(t1 + Duration::from_secs(7)).is_empty());
        assert_eq!(s.due(t1 + Duration::from_millis(8100)).len(), 1);
    }

    #[test]
    fn delivers_in_order_with_loss_and_reorder() {
        let t0 = Instant::now();
        let mut s = ArqSend::default();
        let mut r = ArqRecv::default();
        let pkts: Vec<Vec<u8>> = (0..5u8).flat_map(|i| s.push(&[i], t0)).collect();
        // Deliver 0, 2, 4 (1 and 3 lost), out of order.
        let mut got = Vec::new();
        for i in [0usize, 4, 2] {
            let (m, ack) = r.on_data(&pkts[i][1..]);
            got.extend(m);
            s.on_ack(u32_at(&ack, 1).unwrap(), t0);
        }
        assert_eq!(got, vec![vec![0u8]]);
        assert_eq!(s.in_flight(), 4);
        // Retransmission after the RTO fills the gaps.
        let re = s.due(t0 + Duration::from_secs(1));
        assert_eq!(re.len(), 4);
        for p in re {
            let (m, _) = r.on_data(&p[1..]);
            got.extend(m);
        }
        assert_eq!(got, (0..5u8).map(|i| vec![i]).collect::<Vec<_>>());
        // Duplicates are not delivered twice.
        assert!(r.on_data(&pkts[1][1..]).0.is_empty());
    }

    /// The bitmap: only the holes are sent again, at once and once per round trip.
    #[test]
    fn a_hole_is_repaired_without_waiting_for_the_timer() {
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        let mut s = ArqSend::default();
        let mut r = ArqRecv::default();
        let pkts: Vec<Vec<u8>> = (0..40u8).flat_map(|i| s.push(&[i], t0)).collect();
        let (mut got, mut re) = (Vec::new(), Vec::new());
        for (i, p) in pkts.iter().enumerate() {
            if i == 3 || i == 20 {
                continue; // lost
            }
            let (m, ack) = r.on_data(&p[1..]);
            got.extend(m);
            re.extend(s.on_ack_payload(&ack[1..], at(20)));
        }
        assert_eq!(re, vec![pkts[3].clone(), pkts[20].clone()]);
        // Nothing that arrived is repeated by the timer either.
        assert_eq!(s.due(at(5000)).len(), 2);
        for p in re {
            let (m, ack) = r.on_data(&p[1..]);
            got.extend(m);
            assert!(s.on_ack_payload(&ack[1..], at(5001)).is_empty());
        }
        assert_eq!(got, (0..40u8).map(|i| vec![i]).collect::<Vec<_>>());
        assert_eq!(s.in_flight(), 0);
        assert_eq!(s.take_loss(), (40, 4));
    }

    /// Two packets swapped on the way are no loss.
    #[test]
    fn reordering_is_not_loss() {
        let t0 = Instant::now();
        let mut s = ArqSend::default();
        let mut r = ArqRecv::default();
        let pkts: Vec<Vec<u8>> = (0..4u8).flat_map(|i| s.push(&[i], t0)).collect();
        for i in [1usize, 2, 0, 3] {
            let (_, ack) = r.on_data(&pkts[i][1..]);
            assert!(s.on_ack_payload(&ack[1..], t0).is_empty());
        }
        assert_eq!(s.in_flight(), 0);
    }

    /// A peer without the bitmap (<= 0.2.3): three duplicate ACKs.
    #[test]
    fn duplicate_acks_of_an_older_peer_repair_the_first_hole() {
        let t0 = Instant::now();
        let mut s = ArqSend::default();
        let pkts: Vec<Vec<u8>> = (0..9u8).flat_map(|i| s.push(&[i], t0)).collect();
        let dup = 0u32.to_le_bytes();
        assert!(s.on_ack_payload(&dup, t0).is_empty());
        assert!(s.on_ack_payload(&dup, t0).is_empty());
        assert_eq!(s.on_ack_payload(&dup, t0), vec![pkts[0].clone()]);
        assert!(s.on_ack_payload(&dup, t0).is_empty());
    }

    /// Garbage ACKs of a hostile peer change nothing and never panic.
    #[test]
    fn hostile_acks_are_harmless() {
        let t0 = Instant::now();
        let mut s = ArqSend::default();
        assert!(s.on_ack_payload(&[], t0).is_empty());
        let _ = s.push(&[1], t0);
        assert!(s.on_ack_payload(&[0, 0, 0], t0).is_empty());
        let mut a = 0u32.to_le_bytes().to_vec();
        a.extend_from_slice(&[0xff; 1000]);
        assert!(s.on_ack_payload(&a, t0).len() <= 1);
        let _ = s.on_ack_payload(&u32::MAX.to_le_bytes(), t0);
        assert!(s.on_ack_payload(&a, t0).is_empty());
    }

    /// Closing: the Bye is repeated without backoff.
    #[test]
    fn urgent_retransmissions_do_not_back_off() {
        let t0 = Instant::now();
        let mut s = ArqSend::default();
        s.set_rtt_hint(1);
        s.srtt = Some(Duration::from_millis(1));
        let _ = s.push(&[1], t0);
        s.set_urgent();
        let sent: usize = (0..=120)
            .map(|i| s.due(t0 + Duration::from_millis(i * 10)).len())
            .sum();
        assert_eq!(sent, 8, "every 150 ms in 1.2 s");
    }
}
