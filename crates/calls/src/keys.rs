//! Call cryptography.
//!
//! * Pairwise channel between two participants: HKDF-SHA256 over
//!   X25519(static, static) || X25519(ephemeral, ephemeral), salt = call id,
//!   one key per direction. The static keys are the device keys (the
//!   server's registered key, pinned by the clients), so only the real
//!   devices can read or forge key messages; the per-call ephemerals give
//!   forward secrecy.
//! * Media: each sender has its own 32-byte frame key per epoch, sent to
//!   every other participant over the pairwise channels and rotated on every
//!   roster change (someone joined: no access to earlier media; someone
//!   left: no access to later media). Packets are ChaCha20-Poly1305 sealed;
//!   the clear routing header is the associated data, the per-key packet
//!   counter is the nonce and drives a replay window.

use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Key, Nonce};
use hkdf::Hkdf;
use sha2::Sha256;

pub const KEY_LEN: usize = 32;
const PAIR_INFO: &[u8] = b"archdesk-call-pair-v1";
const KEY_MSG_AAD: &[u8] = b"archdesk-call-key-v1";
const KEY_MSG_VER: u8 = 1;
/// Replay window per (sender, epoch), packets.
pub const WINDOW: u32 = 256;

pub fn random_key() -> [u8; KEY_LEN] {
    let mut k = [0u8; KEY_LEN];
    getrandom::fill(&mut k).expect("OS RNG unavailable");
    k
}

pub fn x25519_pub(secret: &[u8; 32]) -> [u8; 32] {
    x25519_dalek::x25519(*secret, x25519_dalek::X25519_BASEPOINT_BYTES)
}

/// Directional keys of the channel with one peer, with message counters.
#[derive(Clone)]
pub struct PairKey {
    send: [u8; KEY_LEN],
    recv: [u8; KEY_LEN],
    send_ctr: u64,
    recv_ctr: u64,
}

impl PairKey {
    /// Both sides derive the same pair (directions swapped).
    pub fn derive(
        my_static: &[u8; 32],
        peer_static_pub: &[u8; 32],
        my_eph: &[u8; 32],
        peer_eph_pub: &[u8; 32],
        call_id: &[u8],
        me: u8,
        peer: u8,
    ) -> PairKey {
        let ss = x25519_dalek::x25519(*my_static, *peer_static_pub);
        let ee = x25519_dalek::x25519(*my_eph, *peer_eph_pub);
        let mut ikm = [0u8; 64];
        ikm[..32].copy_from_slice(&ss);
        ikm[32..].copy_from_slice(&ee);
        let hk = Hkdf::<Sha256>::new(Some(call_id), &ikm);
        let dir = |a: u8, b: u8| {
            let mut out = [0u8; KEY_LEN];
            let info = [PAIR_INFO, &[a, b]].concat();
            hk.expand(&info, &mut out).expect("32 bytes from HKDF");
            out
        };
        PairKey {
            send: dir(me, peer),
            recv: dir(peer, me),
            send_ctr: 0,
            recv_ctr: 0,
        }
    }

    fn aad(call_id: &[u8], from: u8, to: u8) -> Vec<u8> {
        [KEY_MSG_AAD, call_id, &[from, to]].concat()
    }

    /// A pairwise message: `[ver][counter u64 BE][sealed body]`.
    pub fn seal_msg(&mut self, call_id: &[u8], from: u8, to: u8, body: &[u8]) -> Vec<u8> {
        self.send_ctr += 1;
        let c = self.send_ctr.to_be_bytes();
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&c);
        let aead = ChaCha20Poly1305::new(Key::from_slice(&self.send));
        let ct = aead
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: body,
                    aad: &Self::aad(call_id, from, to),
                },
            )
            .unwrap_or_default();
        let mut v = vec![KEY_MSG_VER];
        v.extend_from_slice(&c);
        v.extend_from_slice(&ct);
        v
    }

    /// Body of a message from `from` to `to`; replays and forgeries are refused.
    pub fn open_msg(&mut self, call_id: &[u8], from: u8, to: u8, msg: &[u8]) -> Option<Vec<u8>> {
        if msg.len() < 9 || msg[0] != KEY_MSG_VER {
            return None;
        }
        let ctr = u64::from_be_bytes(msg[1..9].try_into().ok()?);
        if ctr <= self.recv_ctr {
            return None;
        }
        let mut nonce = [0u8; 12];
        nonce[4..].copy_from_slice(&msg[1..9]);
        let aead = ChaCha20Poly1305::new(Key::from_slice(&self.recv));
        let pt = aead
            .decrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &msg[9..],
                    aad: &Self::aad(call_id, from, to),
                },
            )
            .ok()?;
        self.recv_ctr = ctr;
        Some(pt)
    }

    /// Frame key message (body = epoch || key).
    pub fn seal_key(
        &mut self,
        call_id: &[u8],
        from: u8,
        to: u8,
        epoch: u8,
        key: &[u8; KEY_LEN],
    ) -> Vec<u8> {
        let mut pt = vec![epoch];
        pt.extend_from_slice(key);
        self.seal_msg(call_id, from, to, &pt)
    }

    /// (epoch, key) of a key message.
    pub fn open_key(
        &mut self,
        call_id: &[u8],
        from: u8,
        to: u8,
        msg: &[u8],
    ) -> Option<(u8, [u8; KEY_LEN])> {
        let pt = self.open_msg(call_id, from, to, msg)?;
        if pt.len() != 1 + KEY_LEN {
            return None;
        }
        Some((pt[0], pt[1..].try_into().ok()?))
    }
}
fn nonce(seq: u32) -> [u8; 12] {
    let mut n = [0u8; 12];
    n[8..].copy_from_slice(&seq.to_be_bytes());
    n
}

/// Seals a media payload: `header` (clear, associated data) || ciphertext.
pub fn seal_media(key: &[u8; KEY_LEN], header: &[u8], seq: u32, payload: &[u8]) -> Vec<u8> {
    let aead = ChaCha20Poly1305::new(Key::from_slice(key));
    let ct = aead
        .encrypt(
            Nonce::from_slice(&nonce(seq)),
            Payload {
                msg: payload,
                aad: header,
            },
        )
        .unwrap_or_default();
    let mut v = header.to_vec();
    v.extend_from_slice(&ct);
    v
}

/// Opens a packet sealed by [`seal_media`] (`hlen` = header length).
pub fn open_media(key: &[u8; KEY_LEN], packet: &[u8], hlen: usize, seq: u32) -> Option<Vec<u8>> {
    let aead = ChaCha20Poly1305::new(Key::from_slice(key));
    aead.decrypt(
        Nonce::from_slice(&nonce(seq)),
        Payload {
            msg: packet.get(hlen..)?,
            aad: packet.get(..hlen)?,
        },
    )
    .ok()
}

/// Sliding replay window over packet counters.
#[derive(Debug, Clone, Default)]
pub struct Replay {
    top: Option<u32>,
    bits: [u64; (WINDOW / 64) as usize],
}

impl Replay {
    fn bit(&mut self, off: u32) -> (&mut u64, u64) {
        (&mut self.bits[(off / 64) as usize], 1u64 << (off % 64))
    }

    /// True (and remembered) for a counter not seen before and not too old.
    pub fn check(&mut self, seq: u32) -> bool {
        match self.top {
            None => {
                self.top = Some(seq);
                *self.bit(0).0 |= 1;
                true
            }
            Some(top) if seq > top => {
                let shift = seq - top;
                if shift >= WINDOW {
                    self.bits = Default::default();
                } else {
                    // Shift the bitmap by `shift` positions (oldest drop out).
                    let mut nb = [0u64; (WINDOW / 64) as usize];
                    for off in 0..WINDOW - shift {
                        let (w, m) = self.bit(off);
                        if *w & m != 0 {
                            let o = off + shift;
                            nb[(o / 64) as usize] |= 1 << (o % 64);
                        }
                    }
                    self.bits = nb;
                }
                self.top = Some(seq);
                *self.bit(0).0 |= 1;
                true
            }
            Some(top) => {
                let off = top - seq;
                if off >= WINDOW {
                    return false;
                }
                let (w, m) = self.bit(off);
                if *w & m != 0 {
                    return false;
                }
                *w |= m;
                true
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_keys_match_and_reject_replays_and_strangers() {
        let (sa, sb, ea, eb) = ([1u8; 32], [2u8; 32], [3u8; 32], [4u8; 32]);
        let call = b"call-0123456789a";
        let mut a = PairKey::derive(&sa, &x25519_pub(&sb), &ea, &x25519_pub(&eb), call, 1, 2);
        let mut b = PairKey::derive(&sb, &x25519_pub(&sa), &eb, &x25519_pub(&ea), call, 2, 1);
        let k = random_key();
        let m = a.seal_key(call, 1, 2, 7, &k);
        assert_eq!(b.open_key(call, 1, 2, &m), Some((7, k)));
        assert_eq!(b.open_key(call, 1, 2, &m), None, "replay");
        // Wrong direction / sender label, other call, impostor with another static key.
        let m2 = a.seal_key(call, 1, 2, 8, &k);
        assert_eq!(b.open_key(call, 3, 2, &m2), None);
        assert_eq!(b.open_key(b"other-call-00000", 1, 2, &m2), None);
        let mut evil = PairKey::derive(
            &[9; 32],
            &x25519_pub(&sb),
            &ea,
            &x25519_pub(&eb),
            call,
            1,
            2,
        );
        let forged = evil.seal_key(call, 1, 2, 9, &k);
        assert_eq!(b.open_key(call, 1, 2, &forged), None);
        assert_eq!(b.open_key(call, 1, 2, &m2), Some((8, k)));
    }

    #[test]
    fn media_seal_open_and_replay_window() {
        let k = random_key();
        let p = seal_media(&k, b"HDR", 5, b"hello");
        assert_eq!(open_media(&k, &p, 3, 5).as_deref(), Some(&b"hello"[..]));
        assert_eq!(open_media(&k, &p, 3, 6), None, "nonce bound");
        let mut t = p.clone();
        t[1] ^= 1;
        assert_eq!(open_media(&k, &t, 3, 5), None, "header is authenticated");
        assert_eq!(open_media(&random_key(), &p, 3, 5), None);
        let mut r = Replay::default();
        assert!(r.check(10));
        assert!(!r.check(10));
        assert!(r.check(12));
        assert!(r.check(11));
        assert!(!r.check(11));
        assert!(r.check(10 + WINDOW + 5));
        assert!(!r.check(12), "too old");
        assert!(r.check(10 + WINDOW + 4));
    }
}
