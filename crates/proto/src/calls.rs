//! Calls (1.11): the SFU-lite wire format on a relay node's UDP port and
//! the clear media header. Every participant sends ONE stream of opaque
//! packets to the node; the node forwards each packet to the other members
//! of the call by its clear routing header (call handle + sender id) and
//! never sees a key: payloads are AEAD-sealed end to end with per-sender
//! keys (crates/calls). Binding is authorised by a call ticket from the
//! primary (HMAC with the node's key) and re-binding (NAT change) by a
//! per-participant key with a growing counter, like session relays.
//!
//! ```text
//! CALL_BIND_TICKET  [0x05][ticket 48]
//! CALL_BIND_AUTH    [0x06][handle u32][sender u8][counter u64][mac 16]
//! CALL_BIND_REPLY   [0x86][handle u32][sender u8][status u8]
//! CALL_MEDIA        [0x30][header 15 more bytes][ciphertext]
//! ```

use crate::nodes::{hmac_sha256, load_penalty};

pub const CALL_BIND_TICKET: u8 = 0x05;
pub const CALL_BIND_AUTH: u8 = 0x06;
pub const CALL_BIND_REPLY: u8 = 0x86;
pub const CALL_MEDIA: u8 = 0x30;
pub const TICKET_LEN: usize = 48;
pub const BIND_AUTH_LEN: usize = 1 + 4 + 1 + 8 + 16;
pub const HEADER_LEN: usize = 16;
/// Participants per call.
pub const MAX_MEMBERS: usize = 4;
/// Largest media datagram (header + sealed payload) the node forwards.
pub const MAX_PACKET: usize = 1200;
const TICKET_VER: u8 = 2;
const TICKET_LABEL: &[u8] = b"archdesk-call-ticket-v1";
const BIND_LABEL: &[u8] = b"archdesk-call-bind-v1";
const BIND_KEY_LABEL: &[u8] = b"archdesk-call-bindkey-v1";
/// Ticket lifetime for the first bind.
pub const TICKET_TTL_S: u32 = 120;

/// Bind outcome in CALL_BIND_REPLY.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallBind {
    Ok = 0,
    Refused = 1,
    /// Node at its call / member / bandwidth limit.
    Full = 2,
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// Admission of one participant to a call on one node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallTicket {
    pub node_id: u16,
    pub key_id: u8,
    pub expiry_s: u32,
    pub device_id: u32,
    pub handle: u32,
    pub sender: u8,
    /// Per-sender bitrate cap the node enforces (kbit/s).
    pub max_kbps: u32,
}

impl CallTicket {
    fn body(&self) -> [u8; 32] {
        let mut b = [0u8; 32];
        b[0] = TICKET_VER;
        b[1..3].copy_from_slice(&self.node_id.to_be_bytes());
        b[3] = self.key_id;
        b[4..8].copy_from_slice(&self.expiry_s.to_be_bytes());
        b[8..12].copy_from_slice(&self.device_id.to_be_bytes());
        b[12..16].copy_from_slice(&self.handle.to_be_bytes());
        b[16] = self.sender;
        b[17..21].copy_from_slice(&self.max_kbps.to_be_bytes());
        b
    }

    pub fn seal(&self, secret: &[u8]) -> Vec<u8> {
        let body = self.body();
        let mac = hmac_sha256(secret, &[TICKET_LABEL, &body]);
        let mut v = body.to_vec();
        v.extend_from_slice(&mac[..16]);
        v
    }

    pub fn parse(b: &[u8]) -> Option<CallTicket> {
        if b.len() != TICKET_LEN || b[0] != TICKET_VER {
            return None;
        }
        Some(CallTicket {
            node_id: u16::from_be_bytes([b[1], b[2]]),
            key_id: b[3],
            expiry_s: u32::from_be_bytes(b[4..8].try_into().ok()?),
            device_id: u32::from_be_bytes(b[8..12].try_into().ok()?),
            handle: u32::from_be_bytes(b[12..16].try_into().ok()?),
            sender: b[16],
            max_kbps: u32::from_be_bytes(b[17..21].try_into().ok()?),
        })
    }

    /// Checks MAC, node and expiry (`now_s` unix seconds) with `keys`.
    pub fn verify(
        b: &[u8],
        node_id: u16,
        keys: &[(u8, Vec<u8>)],
        now_s: u64,
    ) -> Option<CallTicket> {
        let t = CallTicket::parse(b)?;
        let secret = keys.iter().find(|(k, _)| *k == t.key_id).map(|(_, s)| s)?;
        let mac = hmac_sha256(secret, &[TICKET_LABEL, &b[..32]]);
        (ct_eq(&mac[..16], &b[32..])
            && t.node_id == node_id
            && u64::from(t.expiry_s) >= now_s
            && (1..=MAX_MEMBERS as u8).contains(&t.sender))
        .then_some(t)
    }
}

pub fn bind_ticket(ticket: &[u8]) -> Vec<u8> {
    let mut v = vec![CALL_BIND_TICKET];
    v.extend_from_slice(ticket);
    v
}

/// A participant's re-bind key (derived from the node key that sealed its ticket).
pub fn bind_key(secret: &[u8], handle: u32, sender: u8) -> [u8; 16] {
    let m = hmac_sha256(secret, &[BIND_KEY_LABEL, &handle.to_be_bytes(), &[sender]]);
    m[..16].try_into().unwrap_or([0; 16])
}

pub fn bind_auth(key: &[u8], handle: u32, sender: u8, counter: u64) -> Vec<u8> {
    let (h, c) = (handle.to_be_bytes(), counter.to_be_bytes());
    let mac = hmac_sha256(key, &[BIND_LABEL, &h, &[sender], &c]);
    let mut v = vec![CALL_BIND_AUTH];
    v.extend_from_slice(&h);
    v.push(sender);
    v.extend_from_slice(&c);
    v.extend_from_slice(&mac[..16]);
    v
}

/// (handle, sender, counter) of a CALL_BIND_AUTH whose MAC verifies.
pub fn verify_bind_auth(
    p: &[u8],
    key_of: impl Fn(u32, u8) -> Option<[u8; 16]>,
) -> Option<(u32, u8, u64)> {
    if p.len() != BIND_AUTH_LEN || p[0] != CALL_BIND_AUTH {
        return None;
    }
    let handle = u32::from_be_bytes(p[1..5].try_into().ok()?);
    let sender = p[5];
    let c: [u8; 8] = p[6..14].try_into().ok()?;
    let key = key_of(handle, sender)?;
    let mac = hmac_sha256(&key, &[BIND_LABEL, &p[1..5], &[sender], &c]);
    ct_eq(&mac[..16], &p[14..]).then_some((handle, sender, u64::from_be_bytes(c)))
}

pub fn bind_reply(handle: u32, sender: u8, status: CallBind) -> Vec<u8> {
    let mut v = vec![CALL_BIND_REPLY];
    v.extend_from_slice(&handle.to_be_bytes());
    v.push(sender);
    v.push(status as u8);
    v
}

pub fn parse_bind_reply(p: &[u8]) -> Option<(u32, u8, CallBind)> {
    if p.len() != 7 || p[0] != CALL_BIND_REPLY {
        return None;
    }
    let st = match p[6] {
        0 => CallBind::Ok,
        2 => CallBind::Full,
        _ => CallBind::Refused,
    };
    Some((u32::from_be_bytes(p[1..5].try_into().ok()?), p[5], st))
}

/// Media kinds (low 4 bits of header byte 3).
pub const KIND_AUDIO: u8 = 0;
pub const KIND_VIDEO: u8 = 1;
pub const KIND_SCREEN: u8 = 2;
/// Keepalive / state (also keeps the NAT binding open while muted).
pub const KIND_PING: u8 = 3;
/// Keyframe requests / loss reports between participants (sealed).
pub const KIND_CTRL: u8 = 4;
/// 1.13: the audio of a shared window's application (process loopback);
/// same payload as [`KIND_AUDIO`] (seq, ts, Opus). Older clients ignore it.
pub const KIND_SHARE_AUDIO: u8 = 5;

/// `CallModerate.action` (1.15).
pub const MOD_MUTE: u32 = 1;
pub const MOD_MUTE_ALL: u32 = 2;
pub const MOD_CAMERA_OFF: u32 = 3;
pub const MOD_STOP_SCREEN: u32 = 4;
pub const MOD_KICK: u32 = 5;
pub const MOD_BAN: u32 = 6;
pub const MOD_LOCK: u32 = 7;
pub const MOD_UNLOCK: u32 = 8;
pub const MOD_MAKE_HOST: u32 = 9;
pub const MOD_ALLOW_UNMUTE: u32 = 10;
pub const FLAG_KEY: u8 = 0x80;
pub const FLAG_END: u8 = 0x40;

/// Clear routing header of a media packet (AEAD associated data).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MediaHeader {
    pub sender: u8,
    pub epoch: u8,
    pub kind: u8,
    pub flags: u8,
    pub handle: u32,
    /// Per (sender, epoch) packet counter: the AEAD nonce, replay window.
    pub seq: u32,
    pub frame: u16,
    pub frag: u8,
    pub frags: u8,
}

impl MediaHeader {
    pub fn encode(&self) -> [u8; HEADER_LEN] {
        let mut b = [0u8; HEADER_LEN];
        b[0] = CALL_MEDIA;
        b[1] = self.sender;
        b[2] = self.epoch;
        b[3] = (self.kind & 0x0f) | (self.flags & 0xf0);
        b[4..8].copy_from_slice(&self.handle.to_be_bytes());
        b[8..12].copy_from_slice(&self.seq.to_be_bytes());
        b[12..14].copy_from_slice(&self.frame.to_be_bytes());
        b[14] = self.frag;
        b[15] = self.frags;
        b
    }

    pub fn parse(p: &[u8]) -> Option<MediaHeader> {
        if p.len() < HEADER_LEN || p[0] != CALL_MEDIA {
            return None;
        }
        Some(MediaHeader {
            sender: p[1],
            epoch: p[2],
            kind: p[3] & 0x0f,
            flags: p[3] & 0xf0,
            handle: u32::from_be_bytes(p[4..8].try_into().ok()?),
            seq: u32::from_be_bytes(p[8..12].try_into().ok()?),
            frame: u16::from_be_bytes([p[12], p[13]]),
            frag: p[14],
            frags: p[15],
        })
    }
}

/// RTT assumed for a participant that did not measure a node.
pub const UNKNOWN_RTT_MS: u32 = 300;

/// Cost of hosting a call on a node: the participants' RTT sum times the
/// node's load penalty (`nodes::load_penalty`); None = unusable.
pub fn call_cost(rtts: &[Option<u32>], load: u32, full: bool, unreachable: bool) -> Option<f64> {
    if unreachable {
        return None;
    }
    let p = load_penalty(load, full)?;
    let sum: u32 = rtts.iter().map(|r| r.unwrap_or(UNKNOWN_RTT_MS)).sum();
    Some(f64::from(sum.max(1)) * p)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tickets_bind_and_rebind() {
        let keys = vec![(3u8, vec![0x11; 32])];
        let t = CallTicket {
            node_id: 7,
            key_id: 3,
            expiry_s: 1_000,
            device_id: 123_456_789,
            handle: 0xdead_beef,
            sender: 2,
            max_kbps: 1500,
        };
        let b = t.seal(&keys[0].1);
        assert_eq!(b.len(), TICKET_LEN);
        assert_eq!(CallTicket::verify(&b, 7, &keys, 999), Some(t));
        assert_eq!(CallTicket::verify(&b, 8, &keys, 999), None, "other node");
        assert_eq!(CallTicket::verify(&b, 7, &keys, 1_001), None, "expired");
        let mut bad = b.clone();
        bad[9] ^= 1;
        assert_eq!(CallTicket::verify(&bad, 7, &keys, 999), None, "tampered");
        // A session relay ticket never passes as a call ticket.
        let relay = crate::nodes::Ticket {
            node_id: 7,
            key_id: 3,
            expiry_s: 1_000,
            controller: 1,
            host: 2,
            token: [0; 16],
        }
        .seal(&keys[0].1);
        assert_eq!(CallTicket::verify(&relay, 7, &keys, 999), None);
        let k = bind_key(&keys[0].1, t.handle, 2);
        let p = bind_auth(&k, t.handle, 2, 42);
        assert_eq!(p.len(), BIND_AUTH_LEN);
        assert_eq!(
            verify_bind_auth(&p, |_, _| Some(k)),
            Some((t.handle, 2, 42))
        );
        assert_eq!(verify_bind_auth(&p, |_, _| Some([0; 16])), None);
        assert_eq!(
            parse_bind_reply(&bind_reply(9, 4, CallBind::Full)),
            Some((9, 4, CallBind::Full))
        );
    }

    #[test]
    fn header_round_trip_and_cost() {
        let h = MediaHeader {
            sender: 3,
            epoch: 9,
            kind: KIND_VIDEO,
            flags: FLAG_KEY | FLAG_END,
            handle: 77,
            seq: 0x0102_0304,
            frame: 513,
            frag: 2,
            frags: 5,
        };
        assert_eq!(MediaHeader::parse(&h.encode()), Some(h));
        assert_eq!(MediaHeader::parse(&[CALL_MEDIA; 3]), None);
        // A loaded near node loses to a healthy farther one.
        let near = call_cost(&[Some(20), Some(30), Some(25)], 92, false, false).unwrap();
        let far = call_cost(&[Some(60), Some(70), Some(50)], 10, false, false).unwrap();
        assert!(far < near);
        assert_eq!(call_cost(&[Some(1)], 99, false, false), None);
        assert_eq!(call_cost(&[None, Some(10)], 0, false, false), Some(310.0));
    }
}
