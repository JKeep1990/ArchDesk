//! Reliable, ordered control channel (selective-repeat ARQ with cumulative acks).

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
}

pub struct ArqSend {
    ch: u8,
    next: u32,
    unacked: VecDeque<Pending>,
    queue: VecDeque<Vec<u8>>,
    srtt: Option<Duration>,
    /// Session ping sRTT (ms): Karn's rule keeps `srtt` stale while every
    /// message is a retransmission (a stalled path).
    hint_ms: u32,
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
        }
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
            });
        }
        out
    }

    /// Cumulative ack: everything below `next_expected` arrived.
    pub fn on_ack(&mut self, next_expected: u32, now: Instant) -> Vec<Vec<u8>> {
        while let Some(p) = self.unacked.front() {
            if p.seq >= next_expected {
                break;
            }
            if p.tries == 0 {
                let sample = now.saturating_duration_since(p.sent);
                self.srtt = Some(match self.srtt {
                    Some(s) => (s * 7 + sample) / 8,
                    None => sample,
                });
            }
            self.unacked.pop_front();
        }
        self.flush(now)
    }

    /// Retransmissions that are due.
    pub fn due(&mut self, now: Instant) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        let rtos: Vec<Duration> = self.unacked.iter().map(|p| self.rto(p.tries)).collect();
        for (p, rto) in self.unacked.iter_mut().zip(rtos) {
            if now.saturating_duration_since(p.sent) >= rto {
                p.sent = now;
                p.tries += 1;
                out.push(p.pkt.clone());
            }
        }
        out
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.unacked
            .iter()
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
}
