//! E2E session crypto (ARCHITECTURE §5.3).
//!
//! 1. `Noise_XX_25519_ChaChaPoly_BLAKE2s` between the device static keys,
//!    prologue = the signaling session token (binds the handshake to it).
//! 2. Transport packets: `[0x11][conn_id u32][pn u64][AEAD(ct)]`, explicit
//!    nonce = packet number, so packets survive loss/reordering and any path
//!    change (P2P <-> relay, NAT rebinding); a 1024-packet sliding window
//!    rejects replays and the duplicates of multi-path sending.
//! 3. SPAKE2 over the tunnel with the handshake hash as identity (channel
//!    binding) + mutual key confirmation (HMAC). A man in the middle (incl.
//!    the server) gets one online guess per session and nothing to brute-force.

use hmac::{Hmac, Mac};
use sha2::Sha256;
use snow::{Builder, HandshakeState, StatelessTransportState};
use spake2::{Ed25519Group, Identity, Password, Spake2};

use crate::wire::{self, DATA};

pub const NOISE: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";
const TAG: usize = 16;
const WINDOW: u64 = 1024;

pub type Error = String;

fn e(x: impl std::fmt::Display) -> Error {
    x.to_string()
}

/// One side of the Noise XX handshake.
pub struct Handshake {
    hs: HandshakeState,
}

impl Handshake {
    pub fn new(initiator: bool, static_secret: &[u8; 32], prologue: &[u8]) -> Result<Self, Error> {
        let b = Builder::new(NOISE.parse().map_err(e)?)
            .local_private_key(static_secret)
            .prologue(prologue);
        let hs = if initiator {
            b.build_initiator()
        } else {
            b.build_responder()
        }
        .map_err(e)?;
        Ok(Handshake { hs })
    }

    pub fn write(&mut self) -> Result<Vec<u8>, Error> {
        let mut buf = vec![0u8; 256];
        let n = self.hs.write_message(&[], &mut buf).map_err(e)?;
        buf.truncate(n);
        Ok(buf)
    }

    pub fn read(&mut self, msg: &[u8]) -> Result<(), Error> {
        let mut buf = [0u8; 256];
        self.hs.read_message(msg, &mut buf).map_err(e)?;
        Ok(())
    }

    pub fn is_finished(&self) -> bool {
        self.hs.is_handshake_finished()
    }

    pub fn finish(self) -> Result<Tunnel, Error> {
        let hh = self.hs.get_handshake_hash().to_vec();
        let remote_static = self
            .hs
            .get_remote_static()
            .map(<[u8]>::to_vec)
            .unwrap_or_default();
        let ts = self.hs.into_stateless_transport_mode().map_err(e)?;
        Ok(Tunnel {
            ts,
            hh,
            remote_static,
            next_pn: 0,
            replay: Replay::default(),
        })
    }
}

/// Sliding anti-replay window over packet numbers.
#[derive(Debug)]
pub struct Replay {
    top: u64,
    bits: Box<[u64; (WINDOW / 64) as usize]>,
}

impl Default for Replay {
    fn default() -> Self {
        Replay {
            top: 0,
            bits: Box::new([0; (WINDOW / 64) as usize]),
        }
    }
}

impl Replay {
    fn bit(pn: u64) -> (usize, u64) {
        let i = pn % WINDOW;
        ((i / 64) as usize, 1u64 << (i % 64))
    }

    /// True if `pn` was not seen and is not too old.
    pub fn check(&self, pn: u64) -> bool {
        if pn >= self.top {
            return true;
        }
        if self.top - pn > WINDOW {
            return false;
        }
        let (w, m) = Self::bit(pn);
        self.bits[w] & m == 0
    }

    pub fn mark(&mut self, pn: u64) {
        if pn >= self.top {
            if pn - self.top >= WINDOW {
                self.bits.fill(0);
            } else {
                for x in self.top..=pn {
                    let (w, m) = Self::bit(x);
                    self.bits[w] &= !m;
                }
            }
            self.top = pn + 1;
        }
        let (w, m) = Self::bit(pn);
        self.bits[w] |= m;
    }
}

/// Established tunnel: seals/opens transport packets.
pub struct Tunnel {
    ts: StatelessTransportState,
    pub hh: Vec<u8>,
    pub remote_static: Vec<u8>,
    next_pn: u64,
    replay: Replay,
}

impl Tunnel {
    pub fn seal(&mut self, conn_id: u32, plain: &[u8]) -> Vec<u8> {
        let pn = self.next_pn;
        self.next_pn += 1;
        let mut out = vec![0u8; wire::DATA_HDR + plain.len() + TAG];
        out[0] = DATA;
        out[1..5].copy_from_slice(&conn_id.to_le_bytes());
        out[5..13].copy_from_slice(&pn.to_le_bytes());
        match self.ts.write_message(pn, plain, &mut out[wire::DATA_HDR..]) {
            Ok(n) => out.truncate(wire::DATA_HDR + n),
            Err(_) => out.clear(),
        }
        out
    }

    /// Decrypts a DATA packet; `None` for forgeries, replays and duplicates.
    pub fn open(&mut self, pkt: &[u8]) -> Option<Vec<u8>> {
        if pkt.len() < wire::DATA_HDR + TAG || pkt[0] != DATA {
            return None;
        }
        let pn = u64::from_le_bytes(pkt[5..13].try_into().ok()?);
        if !self.replay.check(pn) {
            return None;
        }
        let ct = &pkt[wire::DATA_HDR..];
        let mut out = vec![0u8; ct.len()];
        let n = self.ts.read_message(pn, ct, &mut out).ok()?;
        out.truncate(n);
        self.replay.mark(pn);
        Some(out)
    }

    pub fn packets_sent(&self) -> u64 {
        self.next_pn
    }
}

/// Normalises a password / one-time code (case and surrounding spaces are not significant).
pub fn normalize_password(p: &str) -> String {
    p.trim().to_lowercase()
}

/// SPAKE2 run bound to the tunnel's handshake hash.
pub struct Pake {
    state: Spake2<Ed25519Group>,
    hh: Vec<u8>,
    pub msg: Vec<u8>,
}

/// Key confirmation values after a successful exchange.
pub struct Confirm {
    pub controller: Vec<u8>,
    pub host: Vec<u8>,
}

fn hmac(key: &[u8], label: &[u8], hh: &[u8]) -> Vec<u8> {
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC accepts any key length");
    m.update(label);
    m.update(hh);
    m.finalize().into_bytes().to_vec()
}

impl Pake {
    pub fn start(password: &str, hh: &[u8]) -> Pake {
        let pw = normalize_password(password);
        let mut id = b"archdesk-pake-v1:".to_vec();
        id.extend_from_slice(hh);
        let (state, msg) = Spake2::<Ed25519Group>::start_symmetric(
            &Password::new(pw.as_bytes()),
            &Identity::new(&id),
        );
        Pake {
            state,
            hh: hh.to_vec(),
            msg,
        }
    }

    pub fn finish(self, peer_msg: &[u8]) -> Result<Confirm, Error> {
        let key = self.state.finish(peer_msg).map_err(e)?;
        Ok(Confirm {
            controller: hmac(&key, b"controller", &self.hh),
            host: hmac(&key, b"host", &self.hh),
        })
    }
}

/// Constant-time comparison of MACs.
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// HMAC-SHA256 truncated to 8 bytes (connectivity-check authentication).
pub fn short_mac(key: &[u8], data: &[u8]) -> [u8; 8] {
    let full = hmac(key, b"check", data);
    full[..8].try_into().unwrap_or([0; 8])
}

/// Derives the X25519 public key of a secret (for advertising the Noise static key).
pub fn x25519_public(secret: &[u8; 32]) -> [u8; 32] {
    x25519_dalek::x25519(*secret, x25519_dalek::X25519_BASEPOINT_BYTES)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// L2: does a failed read leave the handshake state usable?
    #[test]
    fn failed_reads_keep_handshake_state() {
        let p = [1u8; 16];
        let mut i = Handshake::new(true, &[2; 32], &p).unwrap();
        let mut r = Handshake::new(false, &[3; 32], &p).unwrap();
        let m1 = i.write().unwrap();
        assert!(r.read(&[9u8; 5]).is_err());
        r.read(&m1).unwrap();
        let m2 = r.write().unwrap();
        let mut bad = m2.clone();
        bad[40] ^= 1;
        assert!(i.read(&bad).is_err());
        assert!(i.read(&[7u8; 20]).is_err());
        i.read(&m2).expect("initiator survives bad message 2");
        let m3 = i.write().unwrap();
        let mut bad3 = m3.clone();
        bad3[10] ^= 1;
        assert!(r.read(&bad3).is_err());
        r.read(&m3).expect("responder survives bad message 3");
    }
    fn keys() -> ([u8; 32], [u8; 32]) {
        let mut a = [0u8; 32];
        let mut b = [0u8; 32];
        getrandom::fill(&mut a).unwrap();
        getrandom::fill(&mut b).unwrap();
        (a, b)
    }

    pub(crate) fn pair(prologue_a: &[u8], prologue_b: &[u8]) -> Result<(Tunnel, Tunnel), Error> {
        let (a, b) = keys();
        let mut i = Handshake::new(true, &a, prologue_a)?;
        let mut r = Handshake::new(false, &b, prologue_b)?;
        r.read(&i.write()?)?;
        i.read(&r.write()?)?;
        r.read(&i.write()?)?;
        assert!(i.is_finished() && r.is_finished());
        let (ti, tr) = (i.finish()?, r.finish()?);
        assert_eq!(ti.hh, tr.hh);
        assert_eq!(tr.remote_static, x25519_public(&a).to_vec());
        Ok((ti, tr))
    }

    #[test]
    fn handshake_seal_open_replay_tamper() {
        let (mut c, mut h) = pair(b"tok", b"tok").unwrap();
        let p1 = c.seal(7, b"hello");
        let p2 = c.seal(7, b"world");
        // Reordered delivery works, duplicates/replays do not.
        assert_eq!(h.open(&p2).unwrap(), b"world");
        assert_eq!(h.open(&p1).unwrap(), b"hello");
        assert!(h.open(&p1).is_none());
        let mut bad = c.seal(7, b"x");
        let n = bad.len();
        bad[n - 1] ^= 1;
        assert!(h.open(&bad).is_none());
        // Other direction uses the other key.
        let back = h.seal(7, b"pong");
        assert!(h.open(&back).is_none());
        assert_eq!(c.open(&back).unwrap(), b"pong");
    }

    #[test]
    fn prologue_mismatch_fails() {
        assert!(pair(b"token-a", b"token-b").is_err());
    }

    #[test]
    fn replay_window() {
        let mut r = Replay::default();
        r.mark(5000);
        assert!(!r.check(5000));
        assert!(r.check(4999));
        assert!(!r.check(3000)); // too old
        r.mark(4999);
        assert!(!r.check(4999));
        r.mark(9000); // big jump clears the window
        assert!(r.check(8999));
        assert!(!r.check(4999));
    }

    #[test]
    fn pake_right_and_wrong_password() {
        let hh = [3u8; 32];
        let (c, h) = (Pake::start("AbC-123 ", &hh), Pake::start("abc-123", &hh));
        let (cm, hm) = (c.msg.clone(), h.msg.clone());
        let (cc, hc) = (c.finish(&hm).unwrap(), h.finish(&cm).unwrap());
        assert!(ct_eq(&cc.controller, &hc.controller) && ct_eq(&cc.host, &hc.host));
        let (c, h) = (Pake::start("right", &hh), Pake::start("wrong", &hh));
        let (cm, hm) = (c.msg.clone(), h.msg.clone());
        let (cc, hc) = (c.finish(&hm).unwrap(), h.finish(&cm).unwrap());
        assert!(!ct_eq(&cc.controller, &hc.controller));
        // Different channel binding = different keys even with the same password.
        let (c, h) = (Pake::start("same", &[1; 32]), Pake::start("same", &[2; 32]));
        let (cm, hm) = (c.msg.clone(), h.msg.clone());
        let ok = match (c.finish(&hm), h.finish(&cm)) {
            (Ok(a), Ok(b)) => ct_eq(&a.controller, &b.controller),
            _ => false,
        };
        assert!(!ok);
    }
}
