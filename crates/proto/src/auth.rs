//! Byte strings that are signed / hashed during registration and login
//! (ARCHITECTURE §5.1). Shared so the client and the server cannot drift apart.

use sha2::{Digest, Sha256};

/// Ed25519 / X25519 public key length.
pub const KEY_LEN: usize = 32;
/// Challenge nonce length.
pub const NONCE_LEN: usize = 32;

const REGISTER_CTX: &[u8] = b"archdesk-register-v1";
const AUTH_CTX: &[u8] = b"archdesk-auth-v1";
const POW_CTX: &[u8] = b"archdesk-pow-v1";
const COMPANION_CTX: &[u8] = b"archdesk-companion-v1";

/// Message the device identity key signs to admit a companion key (1.10).
pub fn companion_payload(device_id: u32, companion_pub: &[u8], expires_unix: u64) -> Vec<u8> {
    let mut m = Vec::with_capacity(COMPANION_CTX.len() + 4 + KEY_LEN + 8);
    m.extend_from_slice(COMPANION_CTX);
    m.extend_from_slice(&device_id.to_le_bytes());
    m.extend_from_slice(companion_pub);
    m.extend_from_slice(&expires_unix.to_le_bytes());
    m
}

/// Message signed by the identity key in `RegisterRequest.sig`
/// (proves possession of the key and binds the Noise static key to it).
pub fn register_payload(ed25519_pub: &[u8], x25519_pub: &[u8]) -> Vec<u8> {
    let mut m = Vec::with_capacity(REGISTER_CTX.len() + 2 * KEY_LEN);
    m.extend_from_slice(REGISTER_CTX);
    m.extend_from_slice(ed25519_pub);
    m.extend_from_slice(x25519_pub);
    m
}

/// Message signed in `Auth.sig` in answer to `Challenge{nonce}`.
/// Short public fingerprint of a key (SHA-256, first 8 bytes, 4 groups of 4`hex`): safe to print, log and compare by voice.
pub fn key_fingerprint(key: &[u8]) -> String {
    let h = Sha256::digest(key);
    h[..8]
        .chunks(2)
        .map(|c| format!("{:02x}{:02x}", c[0], c[1]))
        .collect::<Vec<_>>()
        .join("-")
}

pub fn auth_payload(nonce: &[u8], device_id: u32) -> Vec<u8> {
    let mut m = Vec::with_capacity(AUTH_CTX.len() + nonce.len() + 4);
    m.extend_from_slice(AUTH_CTX);
    m.extend_from_slice(nonce);
    m.extend_from_slice(&device_id.to_le_bytes());
    m
}

const HW_CTX: &[u8] = b"archdesk-hw-v1";
/// Length of [`hw_hint`] (SHA-256).
pub const HW_HINT_LEN: usize = 32;

/// 1.16 hardware hint (`RegisterRequest.hw_hint`, `Hello.hw_hint`): a salted
/// SHA-256 of a stable machine identifier (Windows `MachineGuid`). The
/// server's host name is part of the salt, so two deployments cannot
/// correlate a machine; the raw identifier (never a MAC or serial number)
/// does not leave the PC. A soft signal only: anyone can send any 32 bytes.
pub fn hw_hint(server_host: &str, machine_id: &str) -> [u8; HW_HINT_LEN] {
    let mut h = Sha256::new();
    h.update(HW_CTX);
    h.update([0]);
    h.update(server_host.trim().to_ascii_lowercase().as_bytes());
    h.update([0]);
    h.update(machine_id.trim().to_ascii_lowercase().as_bytes());
    h.finalize().into()
}

/// Number of leading zero bits of the registration proof-of-work hash.
pub fn pow_zero_bits(ed25519_pub: &[u8], x25519_pub: &[u8], nonce: u64) -> u32 {
    let mut h = Sha256::new();
    h.update(POW_CTX);
    h.update(ed25519_pub);
    h.update(x25519_pub);
    h.update(nonce.to_le_bytes());
    let d = h.finalize();
    let mut bits = 0;
    for b in d {
        if b == 0 {
            bits += 8;
        } else {
            bits += b.leading_zeros();
            break;
        }
    }
    bits
}

/// Finds a nonce with at least `bits` leading zero bits (expected 2^bits hashes).
pub fn pow_solve(ed25519_pub: &[u8], x25519_pub: &[u8], bits: u32, start: u64) -> u64 {
    let mut n = start;
    while pow_zero_bits(ed25519_pub, x25519_pub, n) < bits {
        n = n.wrapping_add(1);
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pow_roundtrip() {
        let (e, x) = ([1u8; 32], [2u8; 32]);
        let n = pow_solve(&e, &x, 10, 0);
        assert!(pow_zero_bits(&e, &x, n) >= 10);
        // Bound to the keys.
        let other = pow_solve(&[3u8; 32], &x, 10, 0);
        assert_ne!(n, other);
    }

    #[test]
    fn hw_hint_is_salted_by_server_and_stable() {
        let a = hw_hint("example.org", "1234-ABCD");
        assert_eq!(a, hw_hint(" Example.ORG ", "1234-abcd"));
        assert_ne!(a, hw_hint("example.net", "1234-ABCD"));
        assert_ne!(a, hw_hint("example.org", "1234-ABCE"));
        // Domain separated from the plain hash of the identifier.
        assert_ne!(a.as_slice(), Sha256::digest(b"1234-abcd").as_slice());
    }

    #[test]
    fn payloads_are_domain_separated() {
        let r = register_payload(&[0; 32], &[0; 32]);
        let a = auth_payload(&[0; 32], 0);
        assert_ne!(r[..16], a[..16]);
        assert_eq!(auth_payload(&[9; 32], 7).len(), 16 + 32 + 4);
    }
}
