//! Call video helpers (platform independent): frame payload framing,
//! fragmentation into packets, reassembly with loss detection, keyframe
//! requests / loss reports (control packets), the quality policy (size,
//! rate, bitrate by participants, node cap and encoder) and the loss-driven
//! bitrate controller.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// Payload bytes per video packet (header 16 + AEAD tag 16 + this <= 1200).
pub const FRAG: usize = 1100;
/// Frames larger than this are dropped (a 720p keyframe is ~60-120 KB).
pub const MAX_FRAME: usize = 255 * FRAG;
/// A frame whose fragments do not complete within this is lost.
const FRAME_TIMEOUT: Duration = Duration::from_millis(500);

/// Frame payload: `[w u16][h u16][annex-b h.264]`.
pub fn frame_payload(w: u16, h: u16, au: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(4 + au.len());
    v.extend_from_slice(&w.to_be_bytes());
    v.extend_from_slice(&h.to_be_bytes());
    v.extend_from_slice(au);
    v
}

pub fn parse_frame(p: &[u8]) -> Option<(u16, u16, &[u8])> {
    if p.len() < 5 {
        return None;
    }
    Some((
        u16::from_be_bytes([p[0], p[1]]),
        u16::from_be_bytes([p[2], p[3]]),
        &p[4..],
    ))
}

/// Splits a frame payload into `(frag, frags, bytes)` pieces.
pub fn fragment(p: &[u8]) -> Vec<(u8, u8, &[u8])> {
    if p.is_empty() || p.len() > MAX_FRAME {
        return Vec::new();
    }
    let n = p.len().div_ceil(FRAG);
    p.chunks(FRAG)
        .enumerate()
        .map(|(i, c)| (i as u8, n as u8, c))
        .collect()
}

struct Partial {
    frags: Vec<Option<Vec<u8>>>,
    key: bool,
    first: Instant,
}

/// One sender's frames being put back together.
#[derive(Default)]
pub struct Reassembler {
    parts: BTreeMap<u16, Partial>,
    /// Last complete frame id handed out.
    last: Option<u16>,
    /// A frame was lost since the last keyframe: decoding must wait for one.
    pub need_key: bool,
    pub frames: u64,
    pub lost: u64,
}

/// `a` is after `b` in the 16-bit frame-id space.
fn newer(a: u16, b: u16) -> bool {
    a != b && a.wrapping_sub(b) < 0x8000
}

impl Reassembler {
    /// A fragment; returns a complete frame `(id, keyframe, payload)`.
    pub fn push(
        &mut self,
        frame: u16,
        frag: u8,
        frags: u8,
        key: bool,
        data: &[u8],
        now: Instant,
    ) -> Option<(u16, bool, Vec<u8>)> {
        if frags == 0 || frag >= frags {
            return None;
        }
        if let Some(l) = self.last
            && !newer(frame, l)
        {
            return None; // old / duplicate
        }
        let p = self.parts.entry(frame).or_insert_with(|| Partial {
            frags: vec![None; usize::from(frags)],
            key,
            first: now,
        });
        if p.frags.len() != usize::from(frags) {
            return None;
        }
        p.key |= key;
        p.frags[usize::from(frag)] = Some(data.to_vec());
        if p.frags.iter().any(Option::is_none) {
            self.expire(now);
            return None;
        }
        let p = self.parts.remove(&frame)?;
        // Frames between the last delivered one and this one are lost.
        let gap = self
            .last
            .map_or(0, |l| frame.wrapping_sub(l).wrapping_sub(1));
        if gap > 0 {
            self.lost += u64::from(gap);
            self.need_key = true;
        }
        self.parts.retain(|id, _| newer(*id, frame));
        self.last = Some(frame);
        self.frames += 1;
        if p.key {
            self.need_key = false;
        } else if self.need_key {
            return None; // undecodable until the next keyframe
        }
        Some((
            frame,
            p.key,
            p.frags.into_iter().flatten().flatten().collect(),
        ))
    }

    /// Partial frames older than the timeout count as lost.
    pub fn expire(&mut self, now: Instant) {
        let before = self.parts.len();
        self.parts
            .retain(|_, p| now.saturating_duration_since(p.first) < FRAME_TIMEOUT);
        if self.parts.len() < before {
            self.lost += (before - self.parts.len()) as u64;
            self.need_key = true;
        }
    }

    /// Loss in percent of frames since the last call (then reset).
    pub fn take_loss(&mut self) -> u8 {
        let all = self.frames + self.lost;
        let pct = (self.lost * 100).checked_div(all).unwrap_or(0).min(100) as u8;
        self.frames = 0;
        self.lost = 0;
        pct
    }
}

/// Control packet bodies (media kind `KIND_CTRL`, sealed like media).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ctrl {
    /// "Send a keyframe" to `target`.
    KeyRequest { target: u8 },
    /// Video loss seen per sender (percent).
    Report(Vec<(u8, u8)>),
}

impl Ctrl {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Ctrl::KeyRequest { target } => vec![1, *target],
            Ctrl::Report(v) => {
                let mut b = vec![2];
                for (s, l) in v.iter().take(8) {
                    b.push(*s);
                    b.push(*l);
                }
                b
            }
        }
    }

    pub fn decode(b: &[u8]) -> Option<Ctrl> {
        match b.first()? {
            1 if b.len() == 2 => Some(Ctrl::KeyRequest { target: b[1] }),
            2 if b.len() % 2 == 1 => Some(Ctrl::Report(
                b[1..].chunks(2).map(|c| (c[0], c[1].min(100))).collect(),
            )),
            _ => None,
        }
    }
}

/// Camera / encoder settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quality {
    pub w: u32,
    pub h: u32,
    pub fps: u32,
    pub kbps: u32,
}

/// Audio share of the per-sender budget.
pub const AUDIO_KBPS: u32 = 40;

/// Size and rate for `members` participants, the node's per-sender cap and
/// whether a hardware encoder exists: 720p only for two people with a
/// hardware encoder and room; 480p for groups; 360p on small budgets.
pub fn quality(members: usize, node_kbps: u32, hw_encoder: bool) -> Quality {
    let budget = node_kbps.saturating_sub(AUDIO_KBPS).max(150);
    if budget >= 1400 && members <= 2 && hw_encoder {
        Quality {
            w: 1280,
            h: 720,
            fps: 30,
            kbps: budget.min(1800),
        }
    } else if budget >= 700 {
        Quality {
            w: 854,
            h: 480,
            fps: if members > 2 { 20 } else { 24 },
            kbps: budget.min(if members > 2 { 800 } else { 1000 }),
        }
    } else {
        Quality {
            w: 640,
            h: 360,
            fps: 15,
            kbps: budget.min(500),
        }
    }
}

/// Loss-driven bitrate: down 20 % on > 5 % loss, up 10 % after 10 s clean.
#[derive(Debug, Clone)]
pub struct RateCtl {
    pub kbps: u32,
    max: u32,
    clean_since: Option<Instant>,
}

pub const MIN_KBPS: u32 = 120;

impl RateCtl {
    pub fn new(max: u32) -> RateCtl {
        RateCtl {
            kbps: max,
            max,
            clean_since: None,
        }
    }

    pub fn set_max(&mut self, max: u32) {
        self.max = max.max(MIN_KBPS);
        self.kbps = self.kbps.min(self.max);
    }

    /// Worst loss reported for this sender; returns a new bitrate if it changed.
    pub fn on_loss(&mut self, loss_pct: u8, now: Instant) -> Option<u32> {
        let before = self.kbps;
        if loss_pct > 5 {
            self.kbps = (self.kbps * 4 / 5).max(MIN_KBPS);
            self.clean_since = None;
        } else if loss_pct <= 1 {
            let since = *self.clean_since.get_or_insert(now);
            if now.saturating_duration_since(since) >= Duration::from_secs(10) {
                self.kbps = (self.kbps * 11 / 10).min(self.max);
                self.clean_since = Some(now);
            }
        } else {
            self.clean_since = None;
        }
        (self.kbps != before).then_some(self.kbps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fragments_reassemble_in_any_order_and_loss_needs_a_keyframe() {
        let t = Instant::now();
        let big: Vec<u8> = (0..5000u32).map(|i| i as u8).collect();
        let p = frame_payload(640, 360, &big);
        let f = fragment(&p);
        assert_eq!(f.len(), p.len().div_ceil(FRAG));
        let mut r = Reassembler::default();
        let mut out = None;
        for (i, n, d) in f.iter().rev() {
            out = out.or(r.push(1, *i, *n, true, d, t));
        }
        let (id, key, data) = out.unwrap();
        assert_eq!((id, key), (1, true));
        assert_eq!(parse_frame(&data), Some((640, 360, &big[..])));
        // Frame 2 lost; 3 (delta) is undecodable; 4 (key) recovers.
        assert!(r.push(3, 0, 1, false, b"delta", t).is_none());
        assert!(r.need_key);
        assert_eq!(r.push(4, 0, 1, true, b"key", t).map(|x| x.0), Some(4));
        assert!(!r.need_key);
        assert!(r.push(4, 0, 1, true, b"dup", t).is_none(), "duplicate");
        // A frame missing a fragment times out and counts as lost.
        assert!(r.push(5, 0, 2, false, b"half", t).is_none());
        r.expire(t + Duration::from_secs(1));
        assert!(r.need_key);
        assert!(r.take_loss() > 0);
        assert!(fragment(&vec![0; MAX_FRAME + 1]).is_empty());
        // Frame ids wrap.
        let mut w = Reassembler::default();
        assert!(w.push(0xffff, 0, 1, true, b"a", t).is_some());
        assert!(w.push(0, 0, 1, false, b"b", t).is_some());
    }

    #[test]
    fn control_quality_and_rate() {
        for c in [
            Ctrl::KeyRequest { target: 3 },
            Ctrl::Report(vec![(1, 4), (2, 30)]),
        ] {
            assert_eq!(Ctrl::decode(&c.encode()), Some(c));
        }
        assert_eq!(Ctrl::decode(&[9]), None);
        assert_eq!(quality(2, 2000, true).h, 720);
        assert_eq!(quality(2, 2000, false).h, 480);
        assert_eq!(quality(4, 1500, true).h, 480);
        assert_eq!(quality(4, 800, true).h, 480, "RU node cap 800");
        assert_eq!(quality(3, 500, true).h, 360);
        let t = Instant::now();
        let mut r = RateCtl::new(1000);
        assert_eq!(r.on_loss(10, t), Some(800));
        assert_eq!(r.on_loss(3, t), None);
        assert_eq!(r.on_loss(0, t), None);
        assert_eq!(r.on_loss(0, t + Duration::from_secs(11)), Some(880));
        for _ in 0..30 {
            r.on_loss(50, t);
        }
        assert_eq!(r.kbps, MIN_KBPS);
    }
}
