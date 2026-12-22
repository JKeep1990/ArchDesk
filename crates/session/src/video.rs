//! Video frame fragmentation / reassembly over the unreliable channel.
//! A lost fragment loses the frame; after a gap only a keyframe is shown
//! (the receiver asks for one), so decoders never see broken references.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use crate::wire::{CH_VIDEO, MAX_INNER, u32_at};

const HDR: usize = 1 + 4 + 2 + 2 + 1 + 4;
pub const FRAG: usize = MAX_INNER - HDR;
/// A complete frame waits this long for an earlier, incomplete one.
const HOLD: Duration = Duration::from_millis(60);
/// An incomplete frame is abandoned this long after its LAST fragment (a
/// large keyframe over a slow relay arrives over seconds, still progressing).
const PARTIAL_TTL: Duration = Duration::from_millis(500);
/// ... and at most this long after its first one.
const PARTIAL_MAX: Duration = Duration::from_secs(6);

/// Memory caps against a hostile sender (M3): one frame <= 16 MB, at most
/// 32 frames in reassembly and 64 MB buffered in total.
pub const MAX_FRAME_BYTES: usize = 16 << 20;
pub const MAX_FRAGS: usize = MAX_FRAME_BYTES / FRAG + 1;
const MAX_PARTIAL: usize = 32;
const MAX_COMPLETE: usize = 64;
const MAX_BUFFERED: usize = 64 << 20;

pub const CODEC_H264: u8 = 1;
pub const CODEC_TILE: u8 = 2;

#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub id: u32,
    pub key: bool,
    pub codec: u8,
    pub send_ms: u32,
    pub data: Vec<u8>,
}

pub fn fragment(f: &Frame) -> Vec<Vec<u8>> {
    let chunks: Vec<&[u8]> = if f.data.is_empty() {
        vec![&[][..]]
    } else {
        f.data.chunks(FRAG).collect()
    };
    let cnt = chunks.len().min(u16::MAX as usize) as u16;
    chunks
        .iter()
        .take(cnt as usize)
        .enumerate()
        .map(|(i, c)| {
            let mut p = Vec::with_capacity(HDR + c.len());
            p.push(CH_VIDEO);
            p.extend_from_slice(&f.id.to_le_bytes());
            p.extend_from_slice(&(i as u16).to_le_bytes());
            p.extend_from_slice(&cnt.to_le_bytes());
            p.push(u8::from(f.key) | (f.codec << 1));
            p.extend_from_slice(&f.send_ms.to_le_bytes());
            p.extend_from_slice(c);
            p
        })
        .collect()
}

struct Partial {
    parts: Vec<Option<Vec<u8>>>,
    have: usize,
    key: bool,
    codec: u8,
    send_ms: u32,
    first: Instant,
    last: Instant,
}

impl Partial {
    fn bytes(&self) -> usize {
        self.parts.iter().flatten().map(Vec::len).sum()
    }
}

pub struct Reassembler {
    partial: BTreeMap<u32, Partial>,
    complete: BTreeMap<u32, (Frame, Instant)>,
    last: Option<u32>,
    need_key: bool,
    /// Payload bytes held in `partial` + `complete`.
    buffered: usize,
    pub frames: u32,
    pub lost: u32,
}

impl Default for Reassembler {
    fn default() -> Self {
        Reassembler {
            partial: BTreeMap::new(),
            complete: BTreeMap::new(),
            last: None,
            need_key: true,
            buffered: 0,
            frames: 0,
            lost: 0,
        }
    }
}

impl Reassembler {
    /// A keyframe is arriving right now (fragments within the last 300 ms):
    /// asking for another one would only restart it.
    pub fn key_in_progress(&self, now: Instant) -> bool {
        self.partial
            .values()
            .any(|p| p.key && now.saturating_duration_since(p.last) < Duration::from_millis(300))
    }

    /// True while the receiver waits for a keyframe (ask the sender for one).
    pub fn needs_key(&self) -> bool {
        self.need_key
    }

    /// The local decoder lost its reference (dropped input, restarted): hand
    /// out nothing until the next keyframe.
    pub fn require_key(&mut self) {
        self.need_key = true;
    }

    /// Adds a VIDEO payload (with the channel byte); returns frames ready to decode.
    pub fn push(&mut self, p: &[u8], now: Instant) -> Vec<Frame> {
        if p.len() < HDR || p[0] != CH_VIDEO {
            return Vec::new();
        }
        let (Some(id), Some(send_ms)) = (u32_at(p, 1), u32_at(p, 10)) else {
            return Vec::new();
        };
        let idx = usize::from(u16::from_le_bytes([p[5], p[6]]));
        let cnt = usize::from(u16::from_le_bytes([p[7], p[8]]));
        let flags = p[9];
        if cnt == 0
            || idx >= cnt
            || cnt > MAX_FRAGS
            || self.last.is_some_and(|l| id <= l)
            || self.complete.contains_key(&id)
        {
            return self.release(now);
        }
        if !self.partial.contains_key(&id) && self.partial.len() >= MAX_PARTIAL {
            // Too many frames in flight: drop the oldest incomplete one.
            if let Some((&old, _)) = self.partial.iter().next()
                && let Some(o) = self.partial.remove(&old)
            {
                self.buffered -= o.bytes();
            }
        }
        if self.buffered + (p.len() - HDR) > MAX_BUFFERED {
            return self.release(now);
        }
        let e = self.partial.entry(id).or_insert_with(|| Partial {
            parts: vec![None; cnt],
            have: 0,
            key: flags & 1 != 0,
            codec: flags >> 1,
            send_ms,
            first: now,
            last: now,
        });
        e.last = now;
        if e.parts.len() == cnt && e.parts[idx].is_none() {
            e.parts[idx] = Some(p[HDR..].to_vec());
            e.have += 1;
            self.buffered += p.len() - HDR;
        }
        if e.have == e.parts.len()
            && let Some(done) = self.partial.remove(&id)
        {
            let data: Vec<u8> = done.parts.into_iter().flatten().flatten().collect();
            if self.complete.len() >= MAX_COMPLETE {
                self.buffered -= data.len();
                return self.release(now);
            }
            let f = Frame {
                id,
                key: done.key,
                codec: done.codec,
                send_ms: done.send_ms,
                data,
            };
            self.complete.insert(id, (f, now));
        }
        self.release(now)
    }

    /// Releases in-order frames; resolves gaps (call periodically too).
    pub fn release(&mut self, now: Instant) -> Vec<Frame> {
        let mut out = Vec::new();
        // Incomplete frames that will never complete.
        let mut freed = 0;
        self.partial.retain(|_, p| {
            let keep = now.saturating_duration_since(p.last) < PARTIAL_TTL
                && now.saturating_duration_since(p.first) < PARTIAL_MAX;
            if !keep {
                freed += p.bytes();
            }
            keep
        });
        self.buffered -= freed;
        while let Some((&id, (f, at))) = self.complete.iter().next() {
            let in_order = self.last.is_none_or(|l| id == l.wrapping_add(1));
            if !in_order && !f.key && now.saturating_duration_since(*at) < HOLD {
                break; // keep waiting for the missing frames
            }
            let (f, _) = self.complete.remove(&id).expect("present");
            self.buffered -= f.data.len();
            if !in_order {
                // Frames before `id` are given up.
                let mut freed = 0;
                self.partial.retain(|&p, v| {
                    if p > id {
                        true
                    } else {
                        freed += v.bytes();
                        false
                    }
                });
                self.buffered -= freed;
                if let Some(l) = self.last {
                    self.lost += id.saturating_sub(l.wrapping_add(1));
                    self.need_key = true;
                }
            }
            self.last = Some(id);
            if f.key {
                self.need_key = false;
            }
            if self.need_key {
                continue; // undecodable until the next keyframe
            }
            self.frames += 1;
            out.push(f);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// M3: a hostile host sending one fragment per new id with the maximum
    /// count cannot make the controller allocate without bound.
    #[test]
    fn hostile_fragments_stay_bounded() {
        let mut r = Reassembler::default();
        let now = Instant::now();
        let mut p = vec![CH_VIDEO; HDR + FRAG];
        for id in 0..20_000u32 {
            p[1..5].copy_from_slice(&id.to_le_bytes());
            p[5..7].copy_from_slice(&0u16.to_le_bytes());
            p[7..9].copy_from_slice(&u16::MAX.to_le_bytes()); // > MAX_FRAGS: refused
            r.push(&p, now);
            p[7..9].copy_from_slice(&((MAX_FRAGS as u16) - 1).to_le_bytes());
            r.push(&p, now);
            assert!(r.partial.len() <= MAX_PARTIAL);
            assert!(r.buffered <= MAX_BUFFERED);
        }
        let held: usize = r.partial.values().map(|p| p.parts.len()).sum();
        assert!(held <= MAX_PARTIAL * MAX_FRAGS);
        // A normal frame still goes through after the flood.
        let mut r = Reassembler::default();
        let f = Frame {
            id: 1,
            key: true,
            codec: 1,
            send_ms: 0,
            data: vec![7; 5000],
        };
        let mut out = Vec::new();
        for frag in fragment(&f) {
            out.extend(r.push(&frag, now));
        }
        assert_eq!(out, vec![f]);
        assert_eq!(r.buffered, 0);
    }

    fn frame(id: u32, key: bool, len: usize) -> Frame {
        Frame {
            id,
            key,
            codec: CODEC_H264,
            send_ms: id * 33,
            data: (0..len).map(|i| (i + id as usize) as u8).collect(),
        }
    }

    /// A big keyframe trickling in over 2 s (slow relay) still completes.
    #[test]
    fn slow_keyframe_completes() {
        let t = Instant::now();
        let mut r = Reassembler::default();
        let k = frame(0, true, FRAG * 40);
        let frags = fragment(&k);
        let mut got = Vec::new();
        for (i, p) in frags.iter().enumerate() {
            let at = t + Duration::from_millis(50 * i as u64);
            assert!(i == 0 || r.key_in_progress(at));
            got.extend(r.push(p, at));
            got.extend(r.release(at));
        }
        assert_eq!(got.len(), 1, "completed after 2 s of fragments");
        // A stalled one is still dropped.
        let k2 = frame(1, true, FRAG * 4);
        let f2 = fragment(&k2);
        r.push(&f2[0], t + Duration::from_secs(3));
        assert!(r.release(t + Duration::from_secs(4)).is_empty());
        assert!(!r.key_in_progress(t + Duration::from_secs(4)));
    }

    #[test]
    fn reassembles_reordered_fragments() {
        let t = Instant::now();
        let mut r = Reassembler::default();
        let f0 = frame(0, true, 5000);
        let mut frags = fragment(&f0);
        assert_eq!(frags.len(), 5000usize.div_ceil(FRAG));
        frags.reverse();
        let mut got = Vec::new();
        for p in &frags {
            got.extend(r.push(p, t));
        }
        assert_eq!(got, vec![f0]);
        // In-order P frame.
        let f1 = frame(1, false, 100);
        assert_eq!(r.push(&fragment(&f1)[0], t), vec![f1]);
    }

    #[test]
    fn loss_requires_keyframe() {
        let t = Instant::now();
        let mut r = Reassembler::default();
        // Before the first keyframe nothing is shown.
        assert!(r.push(&fragment(&frame(0, false, 10))[0], t).is_empty());
        assert_eq!(r.push(&fragment(&frame(1, true, 10))[0], t).len(), 1);
        // Frame 2 loses a fragment; frame 3 arrives complete.
        let f2 = fragment(&frame(2, false, 3000));
        r.push(&f2[0], t);
        assert!(
            r.push(&fragment(&frame(3, false, 10))[0], t).is_empty(),
            "held for the gap"
        );
        // After HOLD the gap is given up: 3 is dropped, a keyframe is required.
        assert!(r.release(t + Duration::from_millis(100)).is_empty());
        assert!(r.needs_key());
        assert!(r.push(&fragment(&frame(4, false, 10))[0], t).is_empty());
        let k = frame(5, true, 10);
        assert_eq!(
            r.push(&fragment(&k)[0], t + Duration::from_millis(100)),
            vec![k]
        );
        assert!(!r.needs_key());
        assert!(r.lost >= 1);
    }

    #[test]
    fn late_reorder_within_hold_is_fine() {
        let t = Instant::now();
        let mut r = Reassembler::default();
        r.push(&fragment(&frame(0, true, 10))[0], t);
        let f1 = frame(1, false, 10);
        let f2 = frame(2, false, 10);
        assert!(r.push(&fragment(&f2)[0], t).is_empty());
        assert_eq!(
            r.push(&fragment(&f1)[0], t + Duration::from_millis(10)),
            vec![f1, f2]
        );
        assert!(!r.needs_key());
    }
}
