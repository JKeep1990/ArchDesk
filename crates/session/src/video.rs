//! Video frame fragmentation / reassembly over the unreliable channel.
//! A lost fragment loses the frame; after a gap only a keyframe is shown
//! (the receiver asks for one), so decoders never see broken references.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use crate::wire::{CH_NACK, CH_VIDEO, MAX_INNER, u32_at};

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

/// Lost fragments of one frame: its id and their indices (none = all of it).
pub type Missing = (u32, Vec<u16>);

/// A gap this old is loss, not reordering.
const GAP_AGE: Duration = Duration::from_millis(5);
/// Without a later frame, a frame's missing end is loss after this long.
const TAIL_AGE: Duration = Duration::from_millis(40);
/// Repair requests per frame.
const ASK_MAX: u8 = 4;
/// Further behind than this: a keyframe is cheaper.
const REPAIR_SPAN: u32 = 24;
/// Fragments per NACK packet ([`encode_nack`] fits one packet).
const NACK_FRAGS: usize = 400;

/// How long a complete frame waits for the repair of an earlier one at
/// round trip `rtt`: two requests on short paths, one on long ones.
pub fn repair_hold(rtt: Duration) -> Duration {
    let two = rtt * 5 / 2 + Duration::from_millis(50);
    let one = (rtt * 13 / 10 + Duration::from_millis(60)).max(Duration::from_millis(300));
    two.min(one).clamp(HOLD, Duration::from_millis(1500))
}

/// `[CH_NACK]` then per frame `[id u32][n u8][idx u16 * n]`.
pub fn encode_nack(m: &[Missing]) -> Vec<u8> {
    let mut p = vec![CH_NACK];
    for (id, idx) in m {
        for part in idx.chunks(255).chain(idx.is_empty().then_some(&[][..])) {
            p.extend_from_slice(&id.to_le_bytes());
            p.push(part.len() as u8);
            for i in part {
                p.extend_from_slice(&i.to_le_bytes());
            }
        }
    }
    p
}

/// The entries of a NACK packet (malformed rest ignored).
pub fn parse_nack(p: &[u8]) -> Vec<Missing> {
    let mut out = Vec::new();
    let mut b = p.get(1..).unwrap_or_default();
    while let (Some(id), Some(&n)) = (u32_at(b, 0), b.get(4)) {
        let Some(idx) = b.get(5..5 + usize::from(n) * 2) else {
            break;
        };
        out.push((
            id,
            idx.as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes(*c))
                .collect(),
        ));
        b = &b[5 + usize::from(n) * 2..];
    }
    out
}

/// Host: the last sent fragments, for repairs.
#[derive(Default)]
pub struct SentFrames {
    frames: VecDeque<(u32, Vec<Vec<u8>>)>,
    bytes: usize,
}

impl SentFrames {
    const MAX_BYTES: usize = 4 << 20;
    const MAX_FRAMES: usize = 256;

    pub fn push(&mut self, id: u32, frags: &[Vec<u8>]) {
        self.bytes += frags.iter().map(Vec::len).sum::<usize>();
        self.frames.push_back((id, frags.to_vec()));
        while self.frames.len() > Self::MAX_FRAMES
            || (self.bytes > Self::MAX_BYTES && self.frames.len() > 1)
        {
            if let Some((_, f)) = self.frames.pop_front() {
                self.bytes -= f.iter().map(Vec::len).sum::<usize>();
            }
        }
    }

    /// The fragments asked for that are still known.
    pub fn get(&self, m: &Missing) -> Vec<Vec<u8>> {
        let Some((_, f)) = self.frames.iter().find(|f| f.0 == m.0) else {
            return Vec::new();
        };
        if m.1.is_empty() {
            return f.clone();
        }
        m.1.iter()
            .filter_map(|i| f.get(usize::from(*i)).cloned())
            .collect()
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
    /// Round trip for repairs; `None` = the host cannot repair.
    repair: Option<Duration>,
    /// Highest frame id seen.
    seen: Option<u32>,
    /// Frames with a gap: (requests sent, last request or first sight).
    asked: BTreeMap<u32, (u8, Instant)>,
    /// Fragments received / asked for / received although asked for (late,
    /// not lost) since [`Self::take_loss`].
    count: (u32, u32, u32),
    /// Ids handed out by the last call that waited for a gap: their delay
    /// says nothing about the path.
    pub late: Vec<u32>,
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
            repair: None,
            seen: None,
            asked: BTreeMap::new(),
            count: (0, 0, 0),
            late: Vec::new(),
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

    /// The host repairs lost fragments; `rtt` = the path's round trip.
    pub fn set_repair(&mut self, rtt: Duration) {
        self.repair = Some(rtt);
    }

    /// (lost, received) fragments since the last call.
    pub fn take_loss(&mut self) -> (u32, u32) {
        let (got, asked, twice) = std::mem::take(&mut self.count);
        (asked.saturating_sub(twice), got)
    }

    /// A gap is being repaired (call [`Self::missing`] again soon).
    pub fn repairing(&self) -> bool {
        !self.asked.is_empty()
    }

    /// What to ask the host for now.
    pub fn missing(&mut self, now: Instant) -> Vec<Missing> {
        let (Some(rtt), Some(seen)) = (self.repair, self.seen) else {
            return Vec::new();
        };
        // Waiting for a keyframe: only what follows one is of any use.
        let start = if self.need_key {
            let p = self.partial.iter().find(|(_, p)| p.key).map(|x| *x.0);
            let c = self.complete.iter().find(|(_, c)| c.0.key).map(|x| *x.0);
            p.into_iter().chain(c).min()
        } else {
            self.last.map(|l| l.wrapping_add(1))
        };
        let Some(start) = start.filter(|s| *s <= seen && seen - *s <= REPAIR_SPAN) else {
            self.asked.clear();
            return Vec::new();
        };
        self.asked.retain(|id, _| *id >= start);
        let mut out = Vec::new();
        let mut room = NACK_FRAGS;
        for id in start..=seen {
            if self.complete.contains_key(&id) || room == 0 {
                self.asked.remove(&id);
                continue;
            }
            let mut idx: Vec<u16> = Vec::new();
            if let Some(p) = self.partial.get(&id) {
                // Up to the last fragment seen; the end only once the host
                // must have sent it (a later frame, or silence).
                let ended = id < seen || now.saturating_duration_since(p.last) >= TAIL_AGE;
                let end = if ended {
                    p.parts.len()
                } else {
                    p.parts.iter().rposition(Option::is_some).unwrap_or(0)
                };
                idx.extend((0..end).filter(|i| p.parts[*i].is_none()).map(|i| i as u16));
                if idx.is_empty() {
                    self.asked.remove(&id);
                    continue;
                }
            }
            let (tries, at) = self.asked.entry(id).or_insert((0, now));
            let wait = if *tries == 0 {
                GAP_AGE
            } else {
                rtt * 5 / 4 + Duration::from_millis(10)
            };
            if *tries < ASK_MAX && now.saturating_duration_since(*at) >= wait {
                (*tries, *at) = (*tries + 1, now);
                idx.truncate(room);
                if *tries == 1 {
                    self.count.1 += idx.len().max(1) as u32;
                }
                room = room.saturating_sub(idx.len().max(3));
                out.push((id, idx));
            }
        }
        out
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
            self.count.2 += 1;
            return self.release(now);
        }
        self.seen = Some(self.seen.map_or(id, |s| s.max(id)));
        self.count.0 += 1;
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
        } else {
            self.count.2 += 1;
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
        self.late.clear();
        let hold = self.repair.map_or(HOLD, repair_hold);
        // Incomplete frames that will never complete.
        let mut freed = 0;
        self.partial.retain(|_, p| {
            let keep = now.saturating_duration_since(p.last) < PARTIAL_TTL.max(hold)
                && now.saturating_duration_since(p.first) < PARTIAL_MAX;
            if !keep {
                freed += p.bytes();
            }
            keep
        });
        self.buffered -= freed;
        while let Some((&id, (f, at))) = self.complete.iter().next() {
            let in_order = self.last.is_none_or(|l| id == l.wrapping_add(1));
            if !in_order && !f.key && now.saturating_duration_since(*at) < hold {
                break; // keep waiting for the missing frames
            }
            if now.saturating_duration_since(*at) > GAP_AGE || self.asked.contains_key(&id) {
                self.late.push(id);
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
            self.asked.retain(|a, _| *a > id);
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

    fn ms(v: u64) -> Duration {
        Duration::from_millis(v)
    }

    /// A lost fragment is asked for once per round trip, only it is sent
    /// again, and no frame (and no keyframe) is lost.
    #[test]
    fn a_lost_fragment_is_repaired() {
        let t = Instant::now();
        let (mut r, mut sent) = (Reassembler::default(), SentFrames::default());
        r.set_repair(ms(20));
        let frames = [
            frame(0, true, FRAG * 3),
            frame(1, false, FRAG * 5),
            frame(2, false, FRAG * 2),
        ];
        let mut got = Vec::new();
        for (n, f) in frames.iter().enumerate() {
            let frags = fragment(f);
            sent.push(f.id, &frags);
            for (i, p) in frags.iter().enumerate() {
                if (n, i) != (1, 2) {
                    got.extend(r.push(p, t));
                }
            }
        }
        assert_eq!(got, frames[..1]);
        assert!(r.missing(t).is_empty(), "may be reordered");
        assert!(r.repairing());
        let m = r.missing(t + ms(6));
        assert_eq!(m, vec![(1, vec![2])]);
        assert!(r.missing(t + ms(10)).is_empty(), "once per round trip");
        assert_eq!(r.missing(t + ms(50)), m, "the request may be lost too");
        assert_eq!(parse_nack(&encode_nack(&m)), m);
        for p in m.iter().flat_map(|m| sent.get(m)) {
            got.extend(r.push(&p, t + ms(60)));
        }
        assert_eq!(got, frames);
        assert_eq!((r.lost, r.needs_key(), r.repairing()), (0, false, false));
        assert_eq!(r.late, vec![1, 2], "their delay is not the path's");
    }

    /// A frame of which nothing arrived is asked for as a whole.
    #[test]
    fn a_lost_frame_is_repaired() {
        let t = Instant::now();
        let mut r = Reassembler::default();
        r.set_repair(ms(5));
        let f: Vec<Frame> = (0..3).map(|i| frame(i, i == 0, 100)).collect();
        assert_eq!(r.push(&fragment(&f[0])[0], t).len(), 1);
        assert!(r.push(&fragment(&f[2])[0], t).is_empty());
        assert!(r.missing(t).is_empty());
        let m = r.missing(t + ms(6));
        assert_eq!(m, vec![(1, vec![])]);
        assert_eq!(parse_nack(&encode_nack(&m)), m);
        assert_eq!(r.push(&fragment(&f[1])[0], t + ms(12)), f[1..]);
    }

    /// No answer: the old way (keyframe) after a bounded wait.
    #[test]
    fn repairs_give_up() {
        let t = Instant::now();
        let mut r = Reassembler::default();
        r.set_repair(ms(5));
        r.push(&fragment(&frame(0, true, 100))[0], t);
        r.push(&fragment(&frame(2, false, 100))[0], t);
        let asked: usize = (0..300).map(|i| r.missing(t + ms(i)).len()).sum();
        assert_eq!(asked, usize::from(ASK_MAX));
        assert!(!r.needs_key());
        r.release(t + repair_hold(ms(5)) + ms(1));
        assert!(r.needs_key());
        assert!(r.missing(t + ms(400)).is_empty());
        assert!(repair_hold(ms(1)) >= HOLD);
        assert!(repair_hold(ms(300)) < ms(500));
    }

    /// Without the capability nothing is asked for; NACKs of a hostile
    /// controller are bounded by what was sent.
    #[test]
    fn repairs_need_the_capability_and_are_bounded() {
        let t = Instant::now();
        let mut r = Reassembler::default();
        r.push(&fragment(&frame(0, true, 100))[0], t);
        r.push(&fragment(&frame(2, false, 100))[0], t);
        assert!(r.missing(t + ms(50)).is_empty());
        let mut s = SentFrames::default();
        for id in 0..2000 {
            s.push(id, &fragment(&frame(id, false, FRAG * 60)));
            assert!(s.bytes <= SentFrames::MAX_BYTES && s.frames.len() <= SentFrames::MAX_FRAMES);
        }
        assert!(s.get(&(3, vec![])).is_empty());
        assert_eq!(s.get(&(1999, vec![0, 59, 60, 9999])).len(), 2);
        assert!(parse_nack(&[CH_NACK, 1, 0, 0, 0, 200, 1]).is_empty());
        assert!(parse_nack(&[]).is_empty());
    }
}
