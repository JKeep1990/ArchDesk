//! Relay nodes (1.9): the signaling server ("primary") hands out relay
//! allocations on any of several relay nodes; relay-only nodes have no
//! database and no signaling, they validate a per-session **ticket** by HMAC
//! locally (no call home):
//!
//! * `ticket = [ver 1][node_id u16 BE][key_id u8][expiry u32 BE unix s]
//!   [controller u32 BE][host u32 BE][token 16][mac 16]` (48 bytes),
//!   `mac = HMAC-SHA256(node secret[key_id], "archdesk-relay-ticket-v1" || ticket[..32])[..16]`.
//!   Bound to the node, both device IDs, the session's relay token and an
//!   expiry (~60 s for the first bind; an active allocation may rebind later).
//!   Several key ids per node allow rotation / revocation.
//! * `BIND_TICKET [0x03][ticket 48][side u8]` -> `BIND_REPLY` (18 bytes, never
//!   larger than the request).
//! * Load probe: a 48-byte `PROBE` with flag [`PROBE_LOAD`] is answered with the
//!   normal reply plus `[active u16][max u16][used Mbit/s u16][cap Mbit/s u16]
//!   [load_score u8][flags u8: 1 = full]` (still <= the request: no amplification).
//!
//! [`choose`] is the selection rule (shared by the server and the tests):
//! cost = (RTT controller + RTT host) x load penalty, overloaded / full /
//! unreachable nodes excluded, so a lower-ping node near its limit loses to a
//! higher-ping healthy one.

use sha2::{Digest, Sha256};

pub const TICKET_LEN: usize = 48;
pub const TICKET_VER: u8 = 1;
pub const BIND_TICKET: u8 = 0x03;
/// Probe flag: also report the node's load (request must be [`PROBE_LOAD_LEN`]).
pub const PROBE_LOAD: u8 = 2;
pub const PROBE_LOAD_LEN: usize = 48;
pub const LOAD_LEN: usize = 10;
/// Ticket lifetime for the first bind.
pub const TICKET_TTL_S: u32 = 60;
const LABEL: &[u8] = b"archdesk-relay-ticket-v1";

/// HMAC-SHA256 (RFC 2104) over `parts`.
pub fn hmac_sha256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k[i];
        opad[i] ^= k[i];
    }
    let mut h = Sha256::new();
    h.update(ipad);
    for p in parts {
        h.update(p);
    }
    let inner = h.finalize();
    let mut h = Sha256::new();
    h.update(opad);
    h.update(inner);
    h.finalize().into()
}

/// Constant-time comparison.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ticket {
    pub node_id: u16,
    pub key_id: u8,
    pub expiry_s: u32,
    pub controller: u32,
    pub host: u32,
    pub token: [u8; 16],
}

impl Ticket {
    fn body(&self) -> [u8; 32] {
        let mut b = [0u8; 32];
        b[0] = TICKET_VER;
        b[1..3].copy_from_slice(&self.node_id.to_be_bytes());
        b[3] = self.key_id;
        b[4..8].copy_from_slice(&self.expiry_s.to_be_bytes());
        b[8..12].copy_from_slice(&self.controller.to_be_bytes());
        b[12..16].copy_from_slice(&self.host.to_be_bytes());
        b[16..32].copy_from_slice(&self.token);
        b
    }

    /// Serialized and authenticated with `secret`.
    pub fn seal(&self, secret: &[u8]) -> Vec<u8> {
        let body = self.body();
        let mac = hmac_sha256(secret, &[LABEL, &body]);
        let mut v = body.to_vec();
        v.extend_from_slice(&mac[..16]);
        v
    }

    /// Parses without checking the MAC (key id lookup first).
    pub fn parse(b: &[u8]) -> Option<Ticket> {
        if b.len() != TICKET_LEN || b[0] != TICKET_VER {
            return None;
        }
        Some(Ticket {
            node_id: u16::from_be_bytes([b[1], b[2]]),
            key_id: b[3],
            expiry_s: u32::from_be_bytes(b[4..8].try_into().ok()?),
            controller: u32::from_be_bytes(b[8..12].try_into().ok()?),
            host: u32::from_be_bytes(b[12..16].try_into().ok()?),
            token: b[16..32].try_into().ok()?,
        })
    }
}

/// Why a ticket was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TicketError {
    Malformed,
    UnknownKey,
    BadMac,
    WrongNode,
    Expired,
}

/// Validates `b` for node `node_id` at `now_s` (unix seconds) with the
/// node's key list `(key_id, secret)`.
pub fn verify_ticket(
    b: &[u8],
    node_id: u16,
    keys: &[(u8, Vec<u8>)],
    now_s: u64,
) -> Result<Ticket, TicketError> {
    let t = Ticket::parse(b).ok_or(TicketError::Malformed)?;
    let secret = keys
        .iter()
        .find(|(k, _)| *k == t.key_id)
        .map(|(_, s)| s)
        .ok_or(TicketError::UnknownKey)?;
    let mac = hmac_sha256(secret, &[LABEL, &b[..32]]);
    if !ct_eq(&mac[..16], &b[32..]) {
        return Err(TicketError::BadMac);
    }
    if t.node_id != node_id {
        return Err(TicketError::WrongNode);
    }
    if u64::from(t.expiry_s) < now_s {
        return Err(TicketError::Expired);
    }
    Ok(t)
}

/// L4: authenticated (re)bind `[0x04][token 16][side][counter u64 BE][mac 16]`;
/// the counter (client clock, ms) must grow, so a captured packet cannot be
/// replayed from a spoofed address.
pub const BIND_AUTH: u8 = 0x04;
pub const BIND_AUTH_LEN: usize = 1 + 16 + 1 + 8 + 16;
const BIND_LABEL: &[u8] = b"archdesk-bind-v1";
const BIND_KEY_LABEL: &[u8] = b"archdesk-bindkey-v1";

/// A side's bind key, derived from the relay's secret (the primary's own
/// relay: a per-process secret; a relay-only node: its ticket key).
pub fn bind_key(secret: &[u8], token: &[u8; 16], side: u8) -> [u8; 16] {
    let m = hmac_sha256(secret, &[BIND_KEY_LABEL, token, &[side]]);
    m[..16].try_into().unwrap_or([0; 16])
}

pub fn bind_auth(key: &[u8], token: &[u8; 16], side: u8, counter: u64) -> Vec<u8> {
    let c = counter.to_be_bytes();
    let mac = hmac_sha256(key, &[BIND_LABEL, token, &[side], &c]);
    let mut v = vec![BIND_AUTH];
    v.extend_from_slice(token);
    v.push(side);
    v.extend_from_slice(&c);
    v.extend_from_slice(&mac[..16]);
    v
}

/// (token, side, counter) of a BIND_AUTH whose MAC verifies with `key_of(token, side)`.
pub fn verify_bind_auth(
    p: &[u8],
    key_of: impl Fn(&[u8; 16], u8) -> Option<[u8; 16]>,
) -> Option<([u8; 16], u8, u64)> {
    if p.len() != BIND_AUTH_LEN || p[0] != BIND_AUTH || p[17] > 1 {
        return None;
    }
    let token: [u8; 16] = p[1..17].try_into().ok()?;
    let side = p[17];
    let c: [u8; 8] = p[18..26].try_into().ok()?;
    let key = key_of(&token, side)?;
    let mac = hmac_sha256(&key, &[BIND_LABEL, &token, &[side], &c]);
    ct_eq(&mac[..16], &p[26..]).then_some((token, side, u64::from_be_bytes(c)))
}

pub fn bind_ticket(ticket: &[u8], side: u8) -> Vec<u8> {
    let mut v = vec![BIND_TICKET];
    v.extend_from_slice(ticket);
    v.push(side);
    v
}

/// (ticket bytes, side) of a BIND_TICKET.
pub fn parse_bind_ticket(p: &[u8]) -> Option<(&[u8], u8)> {
    if p.len() != 2 + TICKET_LEN || p[0] != BIND_TICKET || p[1 + TICKET_LEN] > 1 {
        return None;
    }
    Some((&p[1..1 + TICKET_LEN], p[1 + TICKET_LEN]))
}

/// A node's load as reported in a load probe answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Load {
    pub active: u16,
    pub max: u16,
    pub used_mbps: u16,
    pub cap_mbps: u16,
    /// 0..100: the higher of session and bandwidth utilisation.
    pub score: u8,
    pub full: bool,
}

impl Load {
    pub fn compute(active: usize, max: usize, used_mbps: f64, cap_mbps: u32) -> Load {
        let s = (active as f64 / max.max(1) as f64)
            .max(used_mbps / f64::from(cap_mbps.max(1)))
            .clamp(0.0, 1.0);
        Load {
            active: active.min(u16::MAX as usize) as u16,
            max: max.min(u16::MAX as usize) as u16,
            used_mbps: used_mbps.round().clamp(0.0, 65_535.0) as u16,
            cap_mbps: cap_mbps.min(65_535) as u16,
            score: (s * 100.0).round() as u8,
            full: active >= max,
        }
    }

    pub fn encode(&self) -> [u8; LOAD_LEN] {
        let mut b = [0u8; LOAD_LEN];
        b[0..2].copy_from_slice(&self.active.to_be_bytes());
        b[2..4].copy_from_slice(&self.max.to_be_bytes());
        b[4..6].copy_from_slice(&self.used_mbps.to_be_bytes());
        b[6..8].copy_from_slice(&self.cap_mbps.to_be_bytes());
        b[8] = self.score;
        b[9] = u8::from(self.full);
        b
    }

    pub fn decode(b: &[u8]) -> Option<Load> {
        let b = b.get(..LOAD_LEN)?;
        Some(Load {
            active: u16::from_be_bytes([b[0], b[1]]),
            max: u16::from_be_bytes([b[2], b[3]]),
            used_mbps: u16::from_be_bytes([b[4], b[5]]),
            cap_mbps: u16::from_be_bytes([b[6], b[7]]),
            score: b[8].min(100),
            full: b[9] & 1 != 0,
        })
    }
}

/// Multiplier on a node's RTT cost for its load score; `None` = excluded.
pub fn load_penalty(score: u32, full: bool) -> Option<f64> {
    match score {
        _ if full => None,
        s if s >= 95 => None,
        s if s < 60 => Some(1.0),
        s if s >= 90 => Some(2.5),
        // 60 -> 1.0 ... 90 -> 2.5, linear.
        s => Some(1.0 + (f64::from(s) - 60.0) / 30.0 * 1.5),
    }
}

/// One candidate node with both sides' measurements.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Candidate {
    pub node_id: u32,
    /// Median RTT (ms) from the controller / the host; `None` = not measured.
    pub rtt_controller: Option<u32>,
    pub rtt_host: Option<u32>,
    /// Highest load seen by either side.
    pub load: u32,
    pub full: bool,
    pub unreachable: bool,
}

/// RTT assumed for a side that did not measure a node (old client, no report).
pub const UNKNOWN_RTT_MS: u32 = 300;

/// Cost of a node (lower is better); `None` = not usable.
pub fn cost(c: &Candidate) -> Option<f64> {
    if c.unreachable {
        return None;
    }
    let p = load_penalty(c.load, c.full)?;
    let rtt = c.rtt_controller.unwrap_or(UNKNOWN_RTT_MS) + c.rtt_host.unwrap_or(UNKNOWN_RTT_MS);
    Some(f64::from(rtt.max(1)) * p)
}

/// The node to use: minimum [`cost`]; `pinned` (a configured node id) wins
/// when usable. Ties: lower node id (the primary is 0).
pub fn choose(cands: &[Candidate], pinned: Option<u32>) -> Option<u32> {
    if let Some(id) = pinned
        && cands.iter().any(|c| c.node_id == id && cost(c).is_some())
    {
        return Some(id);
    }
    cands
        .iter()
        .filter_map(|c| cost(c).map(|k| (k, c.node_id)))
        .min_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)))
        .map(|x| x.1)
}

/// Median of a few RTT samples.
pub fn median(samples: &mut [u32]) -> Option<u32> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_unstable();
    Some(samples[samples.len() / 2])
}

/// A fresh random node secret as hex (32 bytes).
pub fn secret_hex(bytes: &[u8; 32]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Parses a hex secret (at least 16 bytes).
pub fn parse_secret(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.len() < 32 || !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cand(id: u32, c: u32, h: u32, load: u32) -> Candidate {
        Candidate {
            node_id: id,
            rtt_controller: Some(c),
            rtt_host: Some(h),
            load,
            full: false,
            unreachable: false,
        }
    }

    #[test]
    fn hmac_matches_rfc4231_case_2() {
        let mac = hmac_sha256(b"Jefe", &[b"what do ya want ", b"for nothing?"]);
        let hex: String = mac.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(
            hex,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn tickets_are_bound_and_checked() {
        let keys = vec![(1u8, vec![7u8; 32]), (2, vec![9u8; 32])];
        let t = Ticket {
            node_id: 3,
            key_id: 2,
            expiry_s: 1_000,
            controller: 111_111_118,
            host: 222_222_226,
            token: [5; 16],
        };
        let b = t.seal(&keys[1].1);
        assert_eq!(b.len(), TICKET_LEN);
        assert_eq!(verify_ticket(&b, 3, &keys, 999), Ok(t));
        assert_eq!(
            verify_ticket(&b, 3, &keys, 1_001),
            Err(TicketError::Expired)
        );
        assert_eq!(
            verify_ticket(&b, 4, &keys, 999),
            Err(TicketError::WrongNode)
        );
        // Foreign / revoked key, tampered fields, truncated.
        assert_eq!(
            verify_ticket(&b, 3, &keys[..1], 999),
            Err(TicketError::UnknownKey)
        );
        let forged = Ticket { key_id: 2, ..t }.seal(&[8u8; 32]);
        assert_eq!(
            verify_ticket(&forged, 3, &keys, 999),
            Err(TicketError::BadMac)
        );
        for i in [4usize, 9, 13, 20, 40] {
            let mut x = b.clone();
            x[i] ^= 1;
            assert!(verify_ticket(&x, 3, &keys, 999).is_err(), "byte {i}");
        }
        assert_eq!(
            verify_ticket(&b[..40], 3, &keys, 999),
            Err(TicketError::Malformed)
        );
        let p = bind_ticket(&b, 1);
        assert_eq!(parse_bind_ticket(&p), Some((&b[..], 1)));
        assert!(parse_bind_ticket(&p[..30]).is_none());
    }

    #[test]
    fn load_roundtrip_and_penalty() {
        let l = Load::compute(7, 10, 20.0, 50);
        assert_eq!((l.score, l.full), (70, false));
        assert_eq!(Load::decode(&l.encode()), Some(l));
        assert!(Load::compute(10, 10, 0.0, 50).full);
        assert_eq!(Load::compute(1, 10, 48.0, 50).score, 96);
        assert_eq!(load_penalty(10, false), Some(1.0));
        assert_eq!(load_penalty(75, false), Some(1.75));
        assert_eq!(load_penalty(92, false), Some(2.5));
        assert_eq!(load_penalty(95, false), None);
        assert_eq!(load_penalty(10, true), None);
    }

    #[test]
    fn selection_rules() {
        // Lowest sum of RTTs wins.
        let nl = cand(0, 60, 70, 10);
        let ru = cand(1, 40, 50, 10);
        assert_eq!(choose(&[nl, ru], None), Some(1));
        // The lower-ping node is overloaded: the healthy one wins.
        let ru_busy = cand(1, 40, 50, 92);
        assert_eq!(choose(&[nl, ru_busy], None), Some(0));
        let ru_full = Candidate { full: true, ..ru };
        assert_eq!(choose(&[nl, ru_full], None), Some(0));
        // Unreachable excluded; nothing usable -> None.
        let ru_dead = Candidate {
            unreachable: true,
            ..ru
        };
        assert_eq!(choose(&[ru_dead], None), None);
        // A configured node wins when usable, not when overloaded.
        assert_eq!(choose(&[nl, ru], Some(0)), Some(0));
        let nl_busy = cand(0, 60, 70, 97);
        assert_eq!(choose(&[nl_busy, ru], Some(0)), Some(1));
        // One side unmeasured: assumed far, but still comparable.
        let half = Candidate {
            rtt_host: None,
            ..ru
        };
        assert_eq!(choose(&[nl, half], None), Some(0));
        assert_eq!(median(&mut [30, 10, 20]), Some(20));
        assert_eq!(median(&mut []), None);
        assert!(parse_secret(&secret_hex(&[3; 32])).is_some());
        assert!(parse_secret("abc").is_none());
    }
}
