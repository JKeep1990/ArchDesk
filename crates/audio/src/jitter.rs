//! Adaptive jitter buffer and the [`Player`] the playback device pulls from.
//!
//! * Packets are ordered by sequence number (reordering is free); late ones
//!   are dropped, a far jump (sender restarted) resets the buffer.
//! * Playout starts once the buffered depth reaches the target; the target
//!   follows the measured arrival jitter: `spread(p95 - min) + 30 ms`,
//!   clamped to 60..120 ms.
//! * Loss: in-band FEC of the next packet if it is already here, otherwise
//!   Opus PLC. Underrun: up to 3 concealed frames, then silence and rebuffer
//!   (the sender stops sending in silence, so this is also the DTX path).
//! * Drift between sender and device clocks: depth above target + 40 ms
//!   plays frames 1% faster, below target - 30 ms 1% slower; above
//!   target + 120 ms whole frames are dropped.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use crate::codec::Decoder;
use crate::{FRAME_MS, RATE, stretch};

pub const MIN_TARGET_MS: u32 = 60;
pub const MAX_TARGET_MS: u32 = 120;
/// Concealed frames before an underrun becomes silence.
const MAX_PLC: u32 = 3;
/// Packets kept for the jitter estimate (~2 s).
const WINDOW: usize = 100;
/// More queued than this (1.2 s) = something is wrong: drop the oldest.
const MAX_QUEUED: usize = 60;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PlayerStats {
    pub received: u64,
    /// Never arrived (concealed by FEC/PLC).
    pub lost: u64,
    /// Arrived after their playout time.
    pub late: u64,
    pub concealed: u64,
    pub underruns: u64,
    /// Dropped to cut latency (drift / overflow).
    pub dropped: u64,
    pub resets: u64,
    pub target_ms: u32,
    pub depth_ms: u32,
}

pub struct Jitter {
    dec: Decoder,
    q: BTreeMap<u64, Vec<u8>>,
    /// Highest unwrapped sequence number seen.
    last: Option<u64>,
    next: Option<u64>,
    pcm: VecDeque<f32>,
    playing: bool,
    plc_run: u32,
    transit: VecDeque<i64>,
    tmp: Vec<f32>,
    pub stats: PlayerStats,
}

impl Default for Jitter {
    fn default() -> Self {
        Jitter {
            dec: Decoder::new(),
            q: BTreeMap::new(),
            last: None,
            next: None,
            pcm: VecDeque::new(),
            playing: false,
            plc_run: 0,
            transit: VecDeque::new(),
            tmp: Vec::new(),
            stats: PlayerStats {
                target_ms: MIN_TARGET_MS,
                ..PlayerStats::default()
            },
        }
    }
}

impl Jitter {
    fn reset(&mut self) {
        let stats = self.stats;
        *self = Jitter::default();
        self.stats = PlayerStats {
            resets: stats.resets + 1,
            target_ms: MIN_TARGET_MS,
            ..stats
        };
    }

    fn unwrap(&mut self, seq: u16) -> u64 {
        match self.last {
            None => {
                let e = (1u64 << 32) | u64::from(seq);
                self.last = Some(e);
                e
            }
            Some(l) => {
                let d = i64::from(seq.wrapping_sub(l as u16) as i16);
                let e = (l as i64 + d) as u64;
                if e > l {
                    self.last = Some(e);
                }
                e
            }
        }
    }

    /// Buffered audio: queued packets + decoded samples not yet played.
    pub fn depth_ms(&self) -> u32 {
        let first = self.q.keys().next().copied();
        let start = match (self.playing, self.next, first) {
            (true, Some(n), _) => Some(n),
            (_, n, Some(f)) => Some(n.map_or(f, |n| n.max(f))),
            (_, n, None) => n,
        };
        let span = match (start, self.q.keys().next_back()) {
            (Some(n), Some(&l)) if l >= n => (l - n + 1) as u32,
            _ => 0,
        };
        span * FRAME_MS + (self.pcm.len() / 2) as u32 * 1000 / RATE
    }

    fn update_target(&mut self) {
        if self.transit.len() < 5 {
            return;
        }
        let mut v: Vec<i64> = self.transit.iter().copied().collect();
        v.sort_unstable();
        let min = v[0];
        let p95 = v[(v.len() * 95 / 100).min(v.len() - 1)];
        let spread = (p95 - min).clamp(0, 1000) as u32;
        self.stats.target_ms = (spread + 30).clamp(MIN_TARGET_MS, MAX_TARGET_MS);
    }

    /// A packet from the network: `ts` = sender sample clock (48 kHz),
    /// `arrival_ms` = local monotonic clock.
    pub fn push(&mut self, seq: u16, ts: u32, data: &[u8], arrival_ms: u64) {
        if data.is_empty() {
            return;
        }
        let mut e = self.unwrap(seq);
        if let Some(n) = self.next {
            if e + 200 < n || e > n + 500 {
                // The sender restarted its stream (new capture) or jumped: start over.
                self.reset();
                e = self.unwrap(seq);
            } else if e < n {
                self.stats.late += 1;
                return;
            }
        }
        self.stats.received += 1;
        self.q.insert(e, data.to_vec());
        self.transit
            .push_back(arrival_ms as i64 - i64::from(ts) * 1000 / i64::from(RATE));
        if self.transit.len() > WINDOW {
            self.transit.pop_front();
        }
        self.update_target();
        while self.q.len() > MAX_QUEUED {
            if let Some((k, _)) = self.q.pop_first() {
                self.stats.dropped += 1;
                if self.next.is_some_and(|n| n <= k) {
                    self.next = Some(k + 1);
                }
            }
        }
    }

    fn append(&mut self, frame_from_decoder: bool) {
        // `tmp` holds the decoded frame; time-stretch it against drift.
        let target = self.stats.target_ms;
        let depth = self.depth_ms();
        let n = self.tmp.len() / 2;
        let m = if !frame_from_decoder || n == 0 {
            n
        } else if depth > target + 40 {
            n - n / 100
        } else if depth + 30 < target {
            n + n / 100
        } else {
            n
        };
        if m == n {
            self.pcm.extend(self.tmp.iter());
        } else {
            let mut out = Vec::with_capacity(m * 2);
            stretch(&self.tmp, 2, m, &mut out);
            self.pcm.extend(out);
        }
    }

    fn decoded(&mut self, f: impl FnOnce(&mut Decoder) -> Vec<f32>) {
        self.tmp = f(&mut self.dec);
    }

    /// Fills `out` (stereo interleaved, 48 kHz) with the next audio.
    pub fn pull(&mut self, out: &mut [f32]) {
        let need = out.len();
        while self.pcm.len() < need {
            if !self.playing {
                let Some(&first) = self.q.keys().next() else {
                    break;
                };
                if self.depth_ms() < self.stats.target_ms {
                    break;
                }
                // Earlier packets may still arrive while buffering: fix the start only now.
                self.next = Some(self.next.map_or(first, |n| n.max(first)));
                self.playing = true;
                self.plc_run = 0;
            }
            let Some(n) = self.next else { break };
            if let Some(d) = self.q.remove(&n) {
                self.decoded(|dec| dec.decode(&d).to_vec());
                self.next = Some(n + 1);
                self.plc_run = 0;
                self.append(true);
            } else if self.q.keys().next().is_some_and(|k| *k > n) {
                let next = self.q.get(&(n + 1)).cloned();
                self.decoded(|dec| match &next {
                    Some(p) => dec.recover(p).to_vec(),
                    None => dec.conceal().to_vec(),
                });
                self.stats.lost += 1;
                self.next = Some(n + 1);
                self.append(true);
            } else if self.plc_run < MAX_PLC {
                // Underrun: conceal (fades out), keep waiting for packet `n`.
                self.decoded(|dec| dec.conceal().to_vec());
                self.plc_run += 1;
                self.stats.concealed += 1;
                self.append(false);
            } else {
                self.playing = false;
                self.stats.underruns += 1;
                break;
            }
        }
        let have = need.min(self.pcm.len());
        for (o, s) in out.iter_mut().zip(self.pcm.drain(..have)) {
            *o = s;
        }
        out[have..].fill(0.0);
        // Hard latency cap: drop whole frames.
        while self.playing && self.depth_ms() > self.stats.target_ms + 120 {
            match self.q.pop_first() {
                Some((k, _)) => {
                    self.stats.dropped += 1;
                    self.next = Some(k + 1);
                }
                None => break,
            }
        }
        self.stats.depth_ms = self.depth_ms();
    }
}

/// Highest player volume (percent): 200 % = boost for quiet participants.
pub const MAX_VOLUME: u32 = 200;

/// Jitter buffer + volume, shared between the session (push) and the
/// playback device thread (pull).
pub struct Player {
    jitter: Mutex<Jitter>,
    /// 0..=100 %.
    volume: AtomicU32,
    muted: AtomicBool,
    /// Device state for the UI ("" = fine).
    note: Mutex<String>,
    /// Mixer mode (calls): the sum of these players is played (each with
    /// its own jitter buffer and volume), then this player's volume.
    mix: Mutex<Vec<Arc<Player>>>,
    scratch: Mutex<Vec<f32>>,
}

impl Player {
    pub fn new() -> Arc<Player> {
        Arc::new(Player {
            jitter: Mutex::new(Jitter::default()),
            volume: AtomicU32::new(100),
            muted: AtomicBool::new(false),
            note: Mutex::new(String::new()),
            mix: Mutex::new(Vec::new()),
            scratch: Mutex::new(Vec::new()),
        })
    }

    fn j(&self) -> std::sync::MutexGuard<'_, Jitter> {
        self.jitter.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn push(&self, seq: u16, ts: u32, data: &[u8], arrival_ms: u64) {
        self.j().push(seq, ts, data, arrival_ms);
    }

    /// Device callback: `out` = interleaved stereo at 48 kHz.
    pub fn pull(&self, out: &mut [f32]) {
        let kids = self.mix.lock().map(|k| k.clone()).unwrap_or_default();
        if kids.is_empty() {
            self.j().pull(out);
        } else {
            out.fill(0.0);
            let mut tmp = self.scratch.lock().unwrap_or_else(|e| e.into_inner());
            tmp.resize(out.len(), 0.0);
            for k in &kids {
                k.pull(&mut tmp);
                out.iter_mut().zip(tmp.iter()).for_each(|(o, t)| *o += t);
            }
            // Soft limit: several loud talkers never wrap around.
            out.iter_mut().for_each(|s| {
                if s.abs() > 0.9 {
                    *s = s.signum() * (0.9 + (s.abs() - 0.9).min(1.0) * 0.1);
                }
            });
        }
        let v = self.volume.load(Ordering::Relaxed).min(MAX_VOLUME);
        if self.muted.load(Ordering::Relaxed) || v == 0 {
            out.fill(0.0);
        } else if v != 100 {
            // Perceptual curve: 50% ~ -12 dB, 200% ~ +12 dB (clamped).
            let g = (v as f32 / 100.0).powi(2);
            out.iter_mut().for_each(|s| *s = (*s * g).clamp(-1.0, 1.0));
        }
    }

    /// Plays the sum of players (calls: one player per participant).
    pub fn set_mix(&self, players: Vec<Arc<Player>>) {
        if let Ok(mut m) = self.mix.lock() {
            *m = players;
        }
    }

    /// 0..=`MAX_VOLUME` percent (calls: per participant up to 200 %).
    pub fn set_volume(&self, percent: u32) {
        self.volume
            .store(percent.min(MAX_VOLUME), Ordering::Relaxed);
    }

    pub fn set_muted(&self, m: bool) {
        self.muted.store(m, Ordering::Relaxed);
    }

    pub fn stats(&self) -> PlayerStats {
        self.j().stats
    }

    pub fn set_note(&self, n: &str) {
        let mut g = self.note.lock().unwrap_or_else(|e| e.into_inner());
        if *g != n {
            n.clone_into(&mut g);
        }
    }

    pub fn note(&self) -> String {
        self.note.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Samples in one device pull of `ms` milliseconds (stereo).
pub fn pull_len(ms: u32) -> usize {
    (RATE / 1000 * ms) as usize * 2
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::FRAME;
    use crate::codec::Encoder;

    fn packets(n: usize) -> Vec<Vec<u8>> {
        let mut e = Encoder::new(2, false, 40).unwrap();
        (0..n)
            .map(|f| {
                let pcm: Vec<f32> = (0..FRAME)
                    .flat_map(|i| {
                        let t = (f * FRAME + i) as f32 / RATE as f32;
                        let v = (t * 330.0 * std::f32::consts::TAU).sin() * 0.4;
                        [v, v]
                    })
                    .collect();
                e.encode(&pcm).unwrap()
            })
            .collect()
    }

    fn energy(x: &[f32]) -> f32 {
        x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32
    }

    /// Plays 10 ms pulls while packets arrive by `schedule(i) -> arrival ms`.
    fn run(
        j: &mut Jitter,
        pk: &[Vec<u8>],
        mut order: Vec<usize>,
        arrival: impl Fn(usize) -> u64,
        ms: u64,
    ) -> Vec<f32> {
        order.sort_by_key(|i| arrival(*i));
        let mut out = Vec::new();
        let mut k = 0;
        let mut buf = vec![0.0; pull_len(10)];
        for t in (0..ms).step_by(10) {
            while k < order.len() && arrival(order[k]) <= t {
                let i = order[k];
                j.push(i as u16, (i * FRAME) as u32, &pk[i], arrival(i));
                k += 1;
            }
            j.pull(&mut buf);
            out.extend_from_slice(&buf);
        }
        out
    }

    #[test]
    fn clean_stream_plays_at_min_target() {
        let pk = packets(100);
        let mut j = Jitter::default();
        let out = run(&mut j, &pk, (0..100).collect(), |i| i as u64 * 20, 2000);
        assert_eq!(j.stats.lost, 0);
        assert_eq!(j.stats.target_ms, MIN_TARGET_MS);
        // Starts after ~60 ms of buffering, then plays continuously.
        let first = out.iter().position(|v| v.abs() > 0.01).unwrap() / 2;
        assert!(first <= 48 * 100, "starts late: {first}");
        let mid = &out[pull_len(200)..pull_len(1950)];
        assert!(energy(mid) > 0.03, "no audio");
        assert_eq!(j.stats.underruns, 0);
    }

    #[test]
    fn reorder_and_loss_are_concealed() {
        let pk = packets(150);
        let mut j = Jitter::default();
        // Every 10th lost, every 7th 25 ms late (reordered).
        let order: Vec<usize> = (0..150).filter(|i| i % 10 != 5).collect();
        let arrival = |i: usize| i as u64 * 20 + if i % 7 == 3 { 25 } else { 0 };
        let out = run(&mut j, &pk, order, arrival, 3300);
        assert_eq!(j.stats.lost, 15, "{:?}", j.stats);
        assert_eq!(
            j.stats.late, 0,
            "reordered packets must still play: {:?}",
            j.stats
        );
        let mid = &out[pull_len(300)..pull_len(2800)];
        // Concealment keeps the level up (no 20 ms holes of silence).
        let holes = mid
            .chunks(pull_len(10))
            .filter(|c| energy(c) < 0.001)
            .count();
        assert!(holes <= 2, "{holes} silent 10 ms blocks");
    }

    #[test]
    fn jitter_raises_target_and_silence_rebuffers() {
        let pk = packets(200);
        let mut j = Jitter::default();
        // ±40 ms jitter for the first 100 packets.
        let arrival = |i: usize| i as u64 * 20 + if i.is_multiple_of(3) { 70 } else { 0 };
        let order: Vec<usize> = (0..100).collect();
        run(&mut j, &pk, order, arrival, 2100);
        assert!(j.stats.target_ms >= 90, "{:?}", j.stats);
        // Then the sender goes silent (DTX: no packets): conceal, then silence.
        let mut buf = vec![0.0; pull_len(10)];
        for _ in 0..50 {
            j.pull(&mut buf);
        }
        assert!(energy(&buf) < 1e-6);
        assert!(j.stats.underruns >= 1);
        // A sender restart (far jump of the sequence) resets cleanly.
        j.push(60_000, 0, &pk[0], 10_000);
        assert_eq!(j.stats.resets, 1);
    }

    #[test]
    fn late_packets_dropped_and_drift_bounded() {
        let pk = packets(400);
        let mut j = Jitter::default();
        // Sender clock 3% fast: packets every 19.4 ms, device pulls every 10 ms.
        let arrival = |i: usize| (i as f64 * 19.4) as u64;
        run(&mut j, &pk, (0..400).collect(), arrival, 7800);
        assert!(
            j.stats.depth_ms <= j.stats.target_ms + 140,
            "latency grew: {:?}",
            j.stats
        );
        let before = j.stats.late;
        let old = (j.next.unwrap() as u16).wrapping_sub(3);
        j.push(old, 0, &pk[0], 8000);
        assert_eq!(j.stats.late, before + 1);
    }

    #[test]
    fn player_volume_and_mute() {
        let pk = packets(20);
        let p = Player::new();
        for (i, d) in pk.iter().enumerate() {
            p.push(i as u16, (i * FRAME) as u32, d, i as u64 * 20);
        }
        let mut a = vec![0.0; pull_len(100)];
        p.pull(&mut a);
        p.set_volume(50);
        let mut b = vec![0.0; pull_len(100)];
        p.pull(&mut b);
        assert!(energy(&b) < energy(&a) * 0.2 && energy(&b) > 0.0);
        p.set_volume(200);
        let mut c = vec![0.0; pull_len(100)];
        p.pull(&mut c);
        assert!(c.iter().all(|v| v.abs() <= 1.0), "boost stays in range");
        p.set_muted(true);
        p.pull(&mut b);
        assert!(b.iter().all(|v| *v == 0.0));
    }
}
