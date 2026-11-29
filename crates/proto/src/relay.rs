//! UDP rendezvous / relay wire format on port 8953 (ARCHITECTURE §4.1-4.2).
//!
//! Control packets (client <-> server) start with a type byte < 0x10:
//! * `PROBE  [0x01][nonce 8][flags u8][zero padding]`, exactly [`PROBE_LEN`] bytes ->
//!   `PROBE_REPLY [0x81][nonce 8][family 4|6][ip 4|16][port u16 BE][server port u16 BE]`
//!   (the server reflects the client's public address: the srflx candidate).
//!   The reply is never larger than the request (no amplification); shorter
//!   (pre-1.5, 9-byte) probes are ignored. Flag [`PROBE_CHANGE_PORT`] asks the
//!   server to answer from its *other* binding port (filtering test, RFC 5780 style).
//!   Probes are answered on the relay port (8953) and on the second binding
//!   port (`relay.probe_listen`, default 8954), rate-limited per source IP.
//! * `BIND   [0x02][token 16][side u8]` -> `BIND_REPLY [0x82][token 16][status u8]`
//!   (attach this address to one side of a relay allocation; repeated as keepalive
//!   and after NAT rebinding).
//!
//! Every other packet from a bound address whose first byte is >= 0x10
//! (`FIRST_PEER_TYPE`, the E2E session packets) is forwarded unchanged to the other side.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

pub const PROBE: u8 = 0x01;
pub const BIND: u8 = 0x02;
pub const PROBE_REPLY: u8 = 0x81;
pub const BIND_REPLY: u8 = 0x82;
/// Lowest type byte of peer-to-peer packets (forwarded by the relay).
pub const FIRST_PEER_TYPE: u8 = 0x10;
pub const TOKEN_LEN: usize = 16;
/// Size of a binding request; >= the largest reply (IPv6: 30 bytes).
pub const PROBE_LEN: usize = 32;
/// Reply from the other binding port of the server.
pub const PROBE_CHANGE_PORT: u8 = 1;

pub const SIDE_CONTROLLER: u8 = 0;
pub const SIDE_HOST: u8 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindStatus {
    Ok = 0,
    UnknownToken = 1,
    Full = 2,
}

pub fn probe(nonce: u64) -> Vec<u8> {
    probe_flags(nonce, 0)
}

pub fn probe_flags(nonce: u64, flags: u8) -> Vec<u8> {
    let mut v = vec![0u8; PROBE_LEN];
    v[0] = PROBE;
    v[1..9].copy_from_slice(&nonce.to_le_bytes());
    v[9] = flags;
    v
}

/// The reply; `server_port` is the local port of the server socket that answers.
pub fn probe_reply(nonce: u64, addr: SocketAddr, server_port: u16) -> Vec<u8> {
    let mut v = vec![PROBE_REPLY];
    v.extend_from_slice(&nonce.to_le_bytes());
    match addr.ip() {
        IpAddr::V4(a) => {
            v.push(4);
            v.extend_from_slice(&a.octets());
        }
        IpAddr::V6(a) => {
            v.push(6);
            v.extend_from_slice(&a.octets());
        }
    }
    v.extend_from_slice(&addr.port().to_be_bytes());
    v.extend_from_slice(&server_port.to_be_bytes());
    v
}

/// A load probe (1.9): longer request, answered with the node's load too.
pub fn probe_load(nonce: u64) -> Vec<u8> {
    let mut v = probe_flags(nonce, crate::nodes::PROBE_LOAD);
    v.resize(crate::nodes::PROBE_LOAD_LEN, 0);
    v
}

/// (nonce, flags) of a binding request (32 bytes, or 48 for a load probe).
pub fn parse_probe(p: &[u8]) -> Option<(u64, u8)> {
    let len_ok = p.len() == PROBE_LEN
        || (p.len() == crate::nodes::PROBE_LOAD_LEN
            && p.get(9).is_some_and(|f| f & crate::nodes::PROBE_LOAD != 0));
    (len_ok && p[0] == PROBE).then(|| {
        (
            u64::from_le_bytes(p[1..9].try_into().unwrap_or([0; 8])),
            p[9],
        )
    })
}

/// The node's load appended to a probe reply (1.9 load probes), if any.
pub fn parse_probe_load(p: &[u8]) -> Option<crate::nodes::Load> {
    let base = match p.get(9)? {
        4 => 18,
        6 => 30,
        _ => return None,
    };
    crate::nodes::Load::decode(p.get(base..)?)
}

/// (nonce, mapped address, answering server port or 0).
pub fn parse_probe_reply(p: &[u8]) -> Option<(u64, SocketAddr, u16)> {
    if p.len() < 10 || p[0] != PROBE_REPLY {
        return None;
    }
    let nonce = u64::from_le_bytes(p[1..9].try_into().ok()?);
    let (ip, rest): (IpAddr, &[u8]) = match p[9] {
        4 if p.len() >= 16 => {
            let o: [u8; 4] = p[10..14].try_into().ok()?;
            (Ipv4Addr::from(o).into(), &p[14..])
        }
        6 if p.len() >= 28 => {
            let o: [u8; 16] = p[10..26].try_into().ok()?;
            (Ipv6Addr::from(o).into(), &p[26..])
        }
        _ => return None,
    };
    let port = u16::from_be_bytes(rest.get(..2)?.try_into().ok()?);
    let sport = rest
        .get(2..4)
        .and_then(|b| b.try_into().ok())
        .map_or(0, u16::from_be_bytes);
    Some((nonce, SocketAddr::new(ip, port), sport))
}

pub fn bind(token: &[u8; TOKEN_LEN], side: u8) -> Vec<u8> {
    let mut v = vec![BIND];
    v.extend_from_slice(token);
    v.push(side);
    v
}

pub fn parse_bind(p: &[u8]) -> Option<([u8; TOKEN_LEN], u8)> {
    if p.len() != 2 + TOKEN_LEN || p[0] != BIND || p[1 + TOKEN_LEN] > 1 {
        return None;
    }
    Some((p[1..1 + TOKEN_LEN].try_into().ok()?, p[1 + TOKEN_LEN]))
}

pub fn bind_reply(token: &[u8; TOKEN_LEN], status: BindStatus) -> Vec<u8> {
    let mut v = vec![BIND_REPLY];
    v.extend_from_slice(token);
    v.push(status as u8);
    v
}

pub fn parse_bind_reply(p: &[u8]) -> Option<([u8; TOKEN_LEN], BindStatus)> {
    if p.len() != 2 + TOKEN_LEN || p[0] != BIND_REPLY {
        return None;
    }
    let st = match p[1 + TOKEN_LEN] {
        0 => BindStatus::Ok,
        1 => BindStatus::UnknownToken,
        _ => BindStatus::Full,
    };
    Some((p[1..1 + TOKEN_LEN].try_into().ok()?, st))
}

/// Lower-case hex of a relay token (used in the WebSocket relay path `relay/<hex>`).
pub fn token_hex(t: &[u8]) -> String {
    t.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn parse_token_hex(s: &str) -> Option<[u8; TOKEN_LEN]> {
    if s.len() != TOKEN_LEN * 2 {
        return None;
    }
    let mut out = [0u8; TOKEN_LEN];
    for (i, o) in out.iter_mut().enumerate() {
        *o = u8::from_str_radix(s.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips() {
        let a: SocketAddr = "203.0.113.5:40000".parse().unwrap();
        assert_eq!(parse_probe(&probe(7)), Some((7, 0)));
        assert_eq!(
            parse_probe(&probe_flags(7, PROBE_CHANGE_PORT)),
            Some((7, PROBE_CHANGE_PORT))
        );
        assert_eq!(
            parse_probe_reply(&probe_reply(7, a, 8954)),
            Some((7, a, 8954))
        );
        let b: SocketAddr = "[2001:db8::1]:9".parse().unwrap();
        assert_eq!(parse_probe_reply(&probe_reply(1, b, 1)), Some((1, b, 1)));
        // No amplification: every reply fits in a request.
        assert!(probe_reply(1, b, 1).len() <= PROBE_LEN);
        // Legacy 9-byte probes are not answered.
        assert!(parse_probe(&[PROBE, 0, 0, 0, 0, 0, 0, 0, 0]).is_none());
        let t = [9u8; 16];
        assert_eq!(parse_bind(&bind(&t, 1)), Some((t, 1)));
        assert_eq!(
            parse_bind_reply(&bind_reply(&t, BindStatus::Full)),
            Some((t, BindStatus::Full))
        );
        assert_eq!(parse_token_hex(&token_hex(&t)), Some(t));
        assert!(parse_bind(&[2, 0]).is_none());
        assert!(parse_probe_reply(&[0x81; 12]).is_none());
        // Load probes: 48 bytes with the flag; the reply carries the load and
        // still fits in the request.
        let lp = probe_load(5);
        assert_eq!(parse_probe(&lp).map(|x| x.0), Some(5));
        let mut r = probe_reply(5, b, 1);
        r.extend_from_slice(&crate::nodes::Load::compute(3, 10, 5.0, 50).encode());
        assert!(r.len() <= lp.len());
        assert_eq!(parse_probe_load(&r).map(|l| l.score), Some(30));
        assert_eq!(parse_probe_reply(&r).map(|x| x.1), Some(b));
        // A 48-byte request without the flag is not a probe.
        let mut odd = probe(1);
        odd.resize(48, 0);
        assert!(parse_probe(&odd).is_none());
    }
}
