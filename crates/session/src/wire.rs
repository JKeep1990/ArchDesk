//! Outer packet types (>= 0x10, so the relay forwards them) and inner
//! channel framing inside the encrypted payload.
//!
//! Outer:
//! * `HS        [0x10][conn_id u32][step u8][noise msg]` (handshake, plaintext Noise)
//! * `DATA      [0x11][conn_id u32][pn u64][AEAD]`
//! * `CHECK     [0x12][conn_id u32][nonce u64][mac 8]` (P2P connectivity check)
//! * `CHECK_ACK [0x13][conn_id u32][nonce u64][mac 8]`
//!
//! Inner (first byte of the decrypted payload = channel):
//! * `CTRL [0][seq u32][PeerMessage]` reliable, ordered
//! * `ACK  [1][next expected seq u32]`
//! * `VIDEO [2][frame u32][idx u16][cnt u16][flags u8][send_ms u32][data]`
//! * `PING [3][t u64]`, `PONG [4][t u64]`
//! * `FEEDBACK [5][frames u32][lost u32][queue_ms u32]`
//! * `BULK [6]` / `BULK_ACK [7]`, `PATH [8]`, `AUDIO [9]` (see [`crate::audio`]), `RATE [10]`
//! * `NACK [11]([frame u32][n u8][idx u16 * n])*` lost video fragments (cap
//!   `video.nack.v1`); `n` = 0: the whole frame

use crate::crypto::short_mac;

pub const HS: u8 = 0x10;
pub const DATA: u8 = 0x11;
pub const CHECK: u8 = 0x12;
pub const CHECK_ACK: u8 = 0x13;
pub const DATA_HDR: usize = 13;

pub const CH_CTRL: u8 = 0;
pub const CH_ACK: u8 = 1;
pub const CH_VIDEO: u8 = 2;
pub const CH_PING: u8 = 3;
pub const CH_PONG: u8 = 4;
pub const CH_FEEDBACK: u8 = 5;
/// Bulk (files, clipboard data): reliable like control, but sent only with spare capacity.
pub const CH_BULK: u8 = 6;
pub const CH_BULK_ACK: u8 = 7;
/// Controller -> host: video fragments that did not arrive.
pub const CH_NACK: u8 = 11;

/// Largest inner payload we put in one packet (outer total stays < 1200 bytes).
pub const MAX_INNER: usize = 1150;

pub fn conn_id(p: &[u8]) -> Option<u32> {
    if p.len() < 5 {
        return None;
    }
    Some(u32::from_le_bytes(p[1..5].try_into().ok()?))
}

pub fn hs(conn: u32, step: u8, msg: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(6 + msg.len());
    v.push(HS);
    v.extend_from_slice(&conn.to_le_bytes());
    v.push(step);
    v.extend_from_slice(msg);
    v
}

pub fn parse_hs(p: &[u8]) -> Option<(u32, u8, &[u8])> {
    if p.len() < 6 || p[0] != HS {
        return None;
    }
    Some((conn_id(p)?, p[5], &p[6..]))
}

pub fn check(kind: u8, conn: u32, nonce: u64, key: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(21);
    v.push(kind);
    v.extend_from_slice(&conn.to_le_bytes());
    v.extend_from_slice(&nonce.to_le_bytes());
    let mac = short_mac(key, &v);
    v.extend_from_slice(&mac);
    v
}

/// Validates a CHECK / CHECK_ACK; returns (kind, nonce).
pub fn parse_check(p: &[u8], conn: u32, key: &[u8]) -> Option<(u8, u64)> {
    if p.len() != 21 || !(p[0] == CHECK || p[0] == CHECK_ACK) || conn_id(p)? != conn {
        return None;
    }
    let mac = short_mac(key, &p[..13]);
    if !crate::crypto::ct_eq(&mac, &p[13..]) {
        return None;
    }
    Some((p[0], u64::from_le_bytes(p[5..13].try_into().ok()?)))
}

pub fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}

pub fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_mac() {
        let p = check(CHECK, 9, 77, b"key");
        assert_eq!(parse_check(&p, 9, b"key"), Some((CHECK, 77)));
        assert!(parse_check(&p, 9, b"other").is_none());
        assert!(parse_check(&p, 8, b"key").is_none());
        let h = hs(5, 1, b"abc");
        assert_eq!(parse_hs(&h), Some((5, 1, &b"abc"[..])));
    }
}
