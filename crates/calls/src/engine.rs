//! One participant's view of a call: roster, pairwise channels, frame keys
//! (own epochs with rotation, everybody else's), sealing/opening media and
//! one jitter-buffered [`Player`] per remote participant (mixed by a root
//! player). No threads, no sockets: the app feeds signaling, packets and
//! encoded audio in and sends what comes out ([`Out`]).

use std::collections::{BTreeMap, HashMap};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use archdesk_audio::Player;
use archdesk_audio::worker::Encoded;
use archdesk_proto::calls::{self as cw, MediaHeader};

use crate::keys::{self, KEY_LEN, PairKey, Replay};

/// A new own key is used this long after it was sent (the others got it).
pub const KEY_SWITCH: Duration = Duration::from_millis(300);
/// Old keys of a sender stay valid this long (packets in flight).
pub const KEY_GRACE: Duration = Duration::from_secs(5);
/// "Speaking" = audio from that participant within this window.
pub const SPEAKING: Duration = Duration::from_millis(400);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub device_id: u32,
    pub sender: u8,
    pub name: String,
    pub static_pub: [u8; 32],
    pub eph_pub: [u8; 32],
    pub muted: bool,
    pub camera: bool,
    pub screen: bool,
    /// Key pin mismatch (or refused by the user): no keys are exchanged.
    pub blocked: bool,
}

/// A pairwise message that arrived.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signal {
    /// A frame key (stored).
    Key,
    /// The peer's direct-path candidates (two-person calls).
    Cands(Vec<SocketAddr>),
}

const CANDS: u8 = 0xC0;

/// `[0xC0][n]` then per address `[4|6][ip][port u16]`.
pub fn encode_cands(addrs: &[SocketAddr]) -> Vec<u8> {
    let mut v = vec![CANDS, addrs.len().min(8) as u8];
    for a in addrs.iter().take(8) {
        match a.ip() {
            IpAddr::V4(ip) => {
                v.push(4);
                v.extend_from_slice(&ip.octets());
            }
            IpAddr::V6(ip) => {
                v.push(6);
                v.extend_from_slice(&ip.octets());
            }
        }
        v.extend_from_slice(&a.port().to_be_bytes());
    }
    v
}

pub fn decode_cands(b: &[u8]) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    let mut i = 2;
    while i < b.len() && out.len() < 8 {
        let (ip, n): (IpAddr, usize) = match b[i] {
            4 if b.len() >= i + 7 => (
                IpAddr::from(<[u8; 4]>::try_from(&b[i + 1..i + 5]).unwrap_or_default()),
                4,
            ),
            6 if b.len() >= i + 19 => (
                IpAddr::from(<[u8; 16]>::try_from(&b[i + 1..i + 17]).unwrap_or_default()),
                16,
            ),
            _ => break,
        };
        let port = u16::from_be_bytes([b[i + 1 + n], b[i + 2 + n]]);
        out.push(SocketAddr::new(ip, port));
        i += 3 + n;
    }
    out
}

/// What the app must send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Out {
    /// Pairwise key message via the server (`CallSignal`).
    Signal { to: u8, payload: Vec<u8> },
    /// Sealed media datagram to the node.
    Media(Vec<u8>),
}

/// Decrypted media.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Media {
    pub sender: u8,
    pub header: MediaHeader,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub sealed: u64,
    pub opened: u64,
    /// No key for (sender, epoch), bad tag, or a replay.
    pub rejected: u64,
    pub replays: u64,
}

pub struct Engine {
    call_id: Vec<u8>,
    me: u8,
    handle: u32,
    static_secret: [u8; 32],
    eph_secret: [u8; 32],
    members: BTreeMap<u8, Member>,
    pairs: HashMap<u8, PairKey>,
    epoch: u8,
    key: [u8; KEY_LEN],
    seq: u32,
    pending: Option<(u8, [u8; KEY_LEN], Instant)>,
    /// (sender, epoch) -> key, valid until (None = current).
    keys: HashMap<(u8, u8), ([u8; KEY_LEN], Option<Instant>)>,
    replay: HashMap<(u8, u8), Replay>,
    players: HashMap<u8, Arc<Player>>,
    /// 1.13: the shared application's audio of each participant.
    share_players: HashMap<u8, Arc<Player>>,
    heard: HashMap<u8, Instant>,
    /// Key messages that arrived before their sender's roster entry.
    stash: Vec<(u8, Vec<u8>)>,
    /// Root player: the mix of all participants (play this one).
    pub mix: Arc<Player>,
    pub stats: Stats,
}

impl Engine {
    pub fn new(call_id: &[u8], me: u8, handle: u32, static_secret: [u8; 32]) -> Engine {
        Engine::with_eph(call_id, me, handle, static_secret, keys::random_key())
    }

    /// With a given ephemeral secret (the one announced in CallCreate/Join).
    pub fn with_eph(
        call_id: &[u8],
        me: u8,
        handle: u32,
        static_secret: [u8; 32],
        eph: [u8; 32],
    ) -> Engine {
        Engine {
            call_id: call_id.to_vec(),
            me,
            handle,
            static_secret,
            eph_secret: eph,
            members: BTreeMap::new(),
            pairs: HashMap::new(),
            epoch: 0,
            key: keys::random_key(),
            seq: 0,
            pending: None,
            keys: HashMap::new(),
            replay: HashMap::new(),
            players: HashMap::new(),
            share_players: HashMap::new(),
            heard: HashMap::new(),
            stash: Vec::new(),
            mix: Player::new(),
            stats: Stats::default(),
        }
    }

    pub fn me(&self) -> u8 {
        self.me
    }

    pub fn eph_pub(&self) -> [u8; 32] {
        keys::x25519_pub(&self.eph_secret)
    }

    pub fn handle(&self) -> u32 {
        self.handle
    }

    pub fn epoch(&self) -> u8 {
        self.epoch
    }

    /// The media node moved (new routing handle).
    pub fn set_handle(&mut self, handle: u32) {
        self.handle = handle;
    }

    pub fn members(&self) -> impl Iterator<Item = &Member> {
        self.members.values()
    }

    pub fn player(&self, sender: u8) -> Option<Arc<Player>> {
        self.players.get(&sender).cloned()
    }

    /// 1.13: the player of `sender`'s shared application sound.
    pub fn share_player(&self, sender: u8) -> Option<Arc<Player>> {
        self.share_players.get(&sender).cloned()
    }

    pub fn speaking(&self, sender: u8, now: Instant) -> bool {
        self.heard
            .get(&sender)
            .is_some_and(|t| now.saturating_duration_since(*t) < SPEAKING)
    }

    fn key_msg(&mut self, to: u8, epoch: u8, key: &[u8; KEY_LEN]) -> Option<Out> {
        let call = self.call_id.clone();
        let me = self.me;
        let p = self.pairs.get_mut(&to)?;
        Some(Out::Signal {
            to,
            payload: p.seal_key(&call, me, to, epoch, key),
        })
    }

    /// New roster (everyone, me included or not). A change of who is in the
    /// call rotates my frame key; the new key goes to everybody present.
    pub fn on_roster(&mut self, roster: Vec<Member>, now: Instant) -> Vec<Out> {
        let others: BTreeMap<u8, Member> = roster
            .into_iter()
            .filter(|m| m.sender != self.me)
            .map(|m| (m.sender, m))
            .collect();
        let before: Vec<(u8, [u8; 32], [u8; 32], bool)> = self
            .members
            .values()
            .map(|m| (m.sender, m.static_pub, m.eph_pub, m.blocked))
            .collect();
        let after: Vec<(u8, [u8; 32], [u8; 32], bool)> = others
            .values()
            .map(|m| (m.sender, m.static_pub, m.eph_pub, m.blocked))
            .collect();
        let changed = before != after;
        // Gone (or re-keyed) participants: drop channels, players, keys.
        for (s, ..) in &before {
            let still = after.iter().find(|a| a.0 == *s);
            if still.is_none_or(|a| before.iter().find(|b| b.0 == *s) != Some(a)) {
                self.pairs.remove(s);
                self.keys.retain(|(snd, _), _| snd != s);
                self.replay.retain(|(snd, _), _| snd != s);
                if still.is_none() {
                    self.players.remove(s);
                    self.share_players.remove(s);
                    self.heard.remove(s);
                }
            }
        }
        for m in others.values() {
            if !m.blocked && !self.pairs.contains_key(&m.sender) {
                let pk = PairKey::derive(
                    &self.static_secret,
                    &m.static_pub,
                    &self.eph_secret,
                    &m.eph_pub,
                    &self.call_id,
                    self.me,
                    m.sender,
                );
                self.pairs.insert(m.sender, pk);
            }
            self.players.entry(m.sender).or_insert_with(Player::new);
            self.share_players
                .entry(m.sender)
                .or_insert_with(Player::new);
        }
        self.members = others;
        self.mix.set_mix(
            self.players
                .values()
                .chain(self.share_players.values())
                .cloned()
                .collect(),
        );
        for (from, payload) in std::mem::take(&mut self.stash) {
            let _ = self.on_signal(from, &payload, now);
        }
        if !changed {
            return Vec::new();
        }
        // Rotate: next epoch, used after KEY_SWITCH (immediately when alone).
        let epoch = self.epoch.wrapping_add(1);
        let key = keys::random_key();
        let at = if self.pairs.is_empty() {
            now
        } else {
            now + KEY_SWITCH
        };
        self.pending = Some((epoch, key, at));
        let to: Vec<u8> = self.pairs.keys().copied().collect();
        let out = to
            .into_iter()
            .filter_map(|t| self.key_msg(t, epoch, &key))
            .collect();
        self.tick(now);
        out
    }

    /// A pairwise message from `from`: a frame key or direct-path candidates.
    pub fn on_signal(&mut self, from: u8, payload: &[u8], now: Instant) -> Option<Signal> {
        let call = self.call_id.clone();
        let me = self.me;
        let Some(p) = self.pairs.get_mut(&from) else {
            // The roster with that sender may still be on its way.
            if self.stash.len() < 16 {
                self.stash.push((from, payload.to_vec()));
            }
            return None;
        };
        let body = p.open_msg(&call, from, me, payload)?;
        if body.first() == Some(&CANDS) {
            return Some(Signal::Cands(decode_cands(&body)));
        }
        if body.len() != 1 + KEY_LEN {
            return None;
        }
        let (epoch, key): (u8, [u8; KEY_LEN]) = (body[0], body[1..].try_into().ok()?);
        // Earlier epochs of that sender expire after the grace time.
        for ((s, e), (_, until)) in self.keys.iter_mut() {
            if *s == from && *e != epoch && until.is_none() {
                *until = Some(now + KEY_GRACE);
            }
        }
        self.keys.insert((from, epoch), (key, None));
        Some(Signal::Key)
    }

    /// Direct-path candidates for participant `to` (sealed pairwise).
    pub fn cands_msg(&mut self, to: u8, addrs: &[SocketAddr]) -> Option<Out> {
        let call = self.call_id.clone();
        let me = self.me;
        let p = self.pairs.get_mut(&to)?;
        Some(Out::Signal {
            to,
            payload: p.seal_msg(&call, me, to, &encode_cands(addrs)),
        })
    }
    /// Switches to a pending own key when due; forgets expired keys.
    pub fn tick(&mut self, now: Instant) {
        if let Some((e, k, at)) = self.pending
            && now >= at
        {
            self.epoch = e;
            self.key = k;
            self.seq = 0;
            self.pending = None;
        }
        self.keys
            .retain(|_, (_, until)| until.is_none_or(|t| now < t));
        let live: Vec<(u8, u8)> = self.keys.keys().copied().collect();
        self.replay.retain(|k, _| live.contains(k));
    }

    /// Seals one media packet with the current own key.
    pub fn seal(
        &mut self,
        kind: u8,
        flags: u8,
        frame: u16,
        frag: u8,
        frags: u8,
        payload: &[u8],
    ) -> Vec<u8> {
        self.seq = self.seq.wrapping_add(1);
        let h = MediaHeader {
            sender: self.me,
            epoch: self.epoch,
            kind,
            flags,
            handle: self.handle,
            seq: self.seq,
            frame,
            frag,
            frags,
        };
        self.stats.sealed += 1;
        keys::seal_media(&self.key, &h.encode(), self.seq, payload)
    }

    /// Keepalive for the node (no payload; also re-opens the NAT mapping).
    pub fn ping(&mut self) -> Vec<u8> {
        self.seal(cw::KIND_PING, 0, 0, 0, 0, &[])
    }

    /// One encoded audio frame -> sealed packet.
    pub fn audio(&mut self, e: &Encoded) -> Out {
        let mut p = Vec::with_capacity(6 + e.data.len());
        p.extend_from_slice(&e.seq.to_be_bytes());
        p.extend_from_slice(&e.ts.to_be_bytes());
        p.extend_from_slice(&e.data);
        Out::Media(self.seal(cw::KIND_AUDIO, 0, 0, 0, 1, &p))
    }

    /// 1.13: one encoded frame of the shared application's audio.
    pub fn share_audio(&mut self, e: &Encoded) -> Out {
        let mut p = Vec::with_capacity(6 + e.data.len());
        p.extend_from_slice(&e.seq.to_be_bytes());
        p.extend_from_slice(&e.ts.to_be_bytes());
        p.extend_from_slice(&e.data);
        Out::Media(self.seal(cw::KIND_SHARE_AUDIO, 0, 0, 0, 1, &p))
    }

    /// One encoded video frame (`kind` video or screen) -> sealed packets.
    pub fn video(&mut self, kind: u8, frame: u16, key: bool, payload: &[u8]) -> Vec<Out> {
        let parts: Vec<(u8, u8, Vec<u8>)> = crate::video::fragment(payload)
            .into_iter()
            .map(|(i, n, d)| (i, n, d.to_vec()))
            .collect();
        parts
            .into_iter()
            .map(|(i, n, d)| {
                let mut flags = if key { cw::FLAG_KEY } else { 0 };
                if i + 1 == n {
                    flags |= cw::FLAG_END;
                }
                Out::Media(self.seal(kind, flags, frame, i, n, &d))
            })
            .collect()
    }

    /// A control message (keyframe request, loss report) to everyone.
    pub fn ctrl(&mut self, c: &crate::video::Ctrl) -> Out {
        Out::Media(self.seal(cw::KIND_CTRL, 0, 0, 0, 1, &c.encode()))
    }

    /// Opens a packet from the node: Some = authentic, fresh, from a member.
    pub fn open(&mut self, packet: &[u8]) -> Option<Media> {
        let h = MediaHeader::parse(packet)?;
        if h.sender == self.me || !self.members.contains_key(&h.sender) {
            self.stats.rejected += 1;
            return None;
        }
        let Some((key, _)) = self.keys.get(&(h.sender, h.epoch)) else {
            self.stats.rejected += 1;
            return None;
        };
        let Some(payload) = keys::open_media(key, packet, cw::HEADER_LEN, h.seq) else {
            self.stats.rejected += 1;
            return None;
        };
        // Replay check only after authentication (no state from forgeries).
        if !self
            .replay
            .entry((h.sender, h.epoch))
            .or_default()
            .check(h.seq)
        {
            self.stats.replays += 1;
            self.stats.rejected += 1;
            return None;
        }
        self.stats.opened += 1;
        Some(Media {
            sender: h.sender,
            header: h,
            payload,
        })
    }

    /// A datagram from the node; audio goes into that participant's player.
    pub fn on_packet(&mut self, packet: &[u8], now: Instant, arrival_ms: u64) -> Option<Media> {
        let m = self.open(packet)?;
        if m.header.kind == cw::KIND_AUDIO && m.payload.len() >= 6 {
            let seq = u16::from_be_bytes([m.payload[0], m.payload[1]]);
            let ts = u32::from_be_bytes(m.payload[2..6].try_into().ok()?);
            if let Some(p) = self.players.get(&m.sender) {
                p.push(seq, ts, &m.payload[6..], arrival_ms);
            }
            self.heard.insert(m.sender, now);
            return None;
        }
        // The shared application's sound: its own player (not "speaking").
        if m.header.kind == cw::KIND_SHARE_AUDIO && m.payload.len() >= 6 {
            let seq = u16::from_be_bytes([m.payload[0], m.payload[1]]);
            let ts = u32::from_be_bytes(m.payload[2..6].try_into().ok()?);
            if let Some(p) = self.share_players.get(&m.sender) {
                p.push(seq, ts, &m.payload[6..], arrival_ms);
            }
            return None;
        }
        Some(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn candidates_round_trip() {
        let v: Vec<SocketAddr> = vec![
            "192.168.1.5:5000".parse().unwrap(),
            "[2001:db8::1]:443".parse().unwrap(),
        ];
        assert_eq!(decode_cands(&encode_cands(&v)), v);
        assert!(decode_cands(&[CANDS, 3, 9]).is_empty());
        assert_eq!(encode_cands(&v).len(), 2 + 7 + 19);
    }
}
