//! Bounded encode/decode helpers.
//!
//! Receivers must ignore message types they do not know (ARCHITECTURE §7):
//! prost skips unknown field numbers, so a message from a newer minor version
//! decodes into an envelope whose `body` is `None`; we surface that as
//! [`Decoded::Unknown`] instead of an error.

use prost::Message;

use crate::peer::{PeerMessage, peer_message};
use crate::signaling::{Envelope, envelope};
use crate::version::PROTO_VERSION;

/// Maximum size of one signaling message. Matches nginx `client_max_body_size 64k`.
pub const MAX_SIGNALING_MSG: usize = 64 * 1024;
/// Maximum size of one reassembled peer control message (cursor shapes are the largest).
pub const MAX_PEER_MSG: usize = 256 * 1024;

/// Decoding failure.
#[derive(Debug)]
pub enum DecodeError {
    TooLarge { len: usize, max: usize },
    Malformed(prost::DecodeError),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::TooLarge { len, max } => write!(f, "message too large: {len} > {max}"),
            DecodeError::Malformed(e) => write!(f, "malformed message: {e}"),
        }
    }
}

impl std::error::Error for DecodeError {}

/// Result of decoding a message that may carry an unknown type.
#[derive(Debug, PartialEq)]
pub enum Decoded<T> {
    Known(T),
    /// A message type unknown to this build; `id` lets a server answer with an error if needed.
    Unknown {
        id: u64,
    },
}

/// Wraps a signaling body into an envelope stamped with this build's protocol version.
pub fn encode_signaling(id: u64, body: envelope::Body) -> Vec<u8> {
    Envelope {
        v: Some(PROTO_VERSION.into()),
        id,
        body: Some(body),
    }
    .encode_to_vec()
}

/// Decodes a signaling envelope with a size bound.
pub fn decode_signaling(buf: &[u8]) -> Result<Decoded<Envelope>, DecodeError> {
    if buf.len() > MAX_SIGNALING_MSG {
        return Err(DecodeError::TooLarge {
            len: buf.len(),
            max: MAX_SIGNALING_MSG,
        });
    }
    let env = Envelope::decode(buf).map_err(DecodeError::Malformed)?;
    if env.body.is_none() {
        return Ok(Decoded::Unknown { id: env.id });
    }
    Ok(Decoded::Known(env))
}

/// Encodes a peer control message.
pub fn encode_peer(body: peer_message::Body) -> Vec<u8> {
    PeerMessage { body: Some(body) }.encode_to_vec()
}

/// Decodes a peer control message with a size bound.
pub fn decode_peer(buf: &[u8]) -> Result<Decoded<peer_message::Body>, DecodeError> {
    if buf.len() > MAX_PEER_MSG {
        return Err(DecodeError::TooLarge {
            len: buf.len(),
            max: MAX_PEER_MSG,
        });
    }
    let msg = PeerMessage::decode(buf).map_err(DecodeError::Malformed)?;
    Ok(match msg.body {
        Some(b) => Decoded::Known(b),
        None => Decoded::Unknown { id: 0 },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer;
    use crate::signaling::{self, Candidate, candidate};

    #[test]
    fn signaling_roundtrip() {
        let body = envelope::Body::ConnectRequest(signaling::ConnectRequest {
            target_id: 123_456_782,
            noise_pub: vec![7; 32],
            candidates: vec![Candidate {
                kind: candidate::Kind::Host as i32,
                addr: "192.168.1.10:50000".into(),
                priority: 100,
            }],
            caps: vec!["video.h264".into(), "input.v1".into()],
            ..Default::default()
        });
        let bytes = encode_signaling(42, body.clone());
        match decode_signaling(&bytes).unwrap() {
            Decoded::Known(env) => {
                assert_eq!(env.id, 42);
                assert_eq!(env.v, Some(PROTO_VERSION.into()));
                assert_eq!(env.body, Some(body));
            }
            Decoded::Unknown { .. } => panic!("expected known"),
        }
    }

    /// Simulates a message from a newer minor version: an envelope with a
    /// body field number this build does not know (999), plus an unknown
    /// extra field inside a known message.
    #[test]
    fn unknown_types_and_fields_are_ignored() {
        // field 2 (id) = 9, field 999 (length-delimited) = "xyz"
        let mut bytes = vec![0x10, 0x09];
        // tag for field 999, wire type 2: (999 << 3) | 2 = 7994 -> varint 0xBA 0x3E
        bytes.extend_from_slice(&[0xBA, 0x3E, 3, b'x', b'y', b'z']);
        assert_eq!(
            decode_signaling(&bytes).unwrap(),
            Decoded::Unknown { id: 9 }
        );

        // Known Ping{t=5} followed by unknown field 77 varint inside Ping.
        let ping = signaling::Ping { t: 5 }.encode_to_vec();
        let mut ping_ext = ping.clone();
        ping_ext.extend_from_slice(&[(77 << 3) as u8 | 0x80, 77 >> 4, 1]);
        let mut env = vec![0x10, 0x01];
        env.push((14 << 3) | 2); // field 14 = ping
        env.push(ping_ext.len() as u8);
        env.extend_from_slice(&ping_ext);
        match decode_signaling(&env).unwrap() {
            Decoded::Known(e) => {
                assert_eq!(e.body, Some(envelope::Body::Ping(signaling::Ping { t: 5 })))
            }
            Decoded::Unknown { .. } => panic!("ping should be known"),
        }
    }

    #[test]
    fn size_limits_enforced() {
        let big = vec![0u8; MAX_SIGNALING_MSG + 1];
        assert!(matches!(
            decode_signaling(&big),
            Err(DecodeError::TooLarge { .. })
        ));
        let big = vec![0u8; MAX_PEER_MSG + 1];
        assert!(matches!(
            decode_peer(&big),
            Err(DecodeError::TooLarge { .. })
        ));
    }

    #[test]
    fn malformed_is_error_not_panic() {
        // Truncated length-delimited field.
        assert!(matches!(
            decode_signaling(&[0x52, 0x10, 0x01]),
            Err(DecodeError::Malformed(_))
        ));
        // Garbage of every length up to 64 bytes must never panic.
        let mut x: u32 = 0x1234_5678;
        for len in 0..64 {
            let buf: Vec<u8> = (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 17;
                    x ^= x << 5;
                    x as u8
                })
                .collect();
            let _ = decode_signaling(&buf);
            let _ = decode_peer(&buf);
        }
    }

    #[test]
    fn peer_roundtrip() {
        let body = peer_message::Body::QualitySettings(peer::QualitySettings {
            mode: peer::quality_settings::Mode::Manual as i32,
            bitrate_kbps: 4000,
            fps: 30,
            scale_percent: 75,
            codec: peer::Codec::H264 as i32,
        });
        let bytes = encode_peer(body.clone());
        assert_eq!(decode_peer(&bytes).unwrap(), Decoded::Known(body));
        assert_eq!(decode_peer(&[]).unwrap(), Decoded::Unknown { id: 0 });
    }

    /// `TextInput` (cap `input.text.v1`): any script plus astral characters survive the round
    /// trip; a build without the message (older host) sees an empty body and
    /// ignores it (an unknown oneof member is skipped).
    #[test]
    fn text_input_roundtrip_and_old_peers_ignore_it() {
        let text = "Привет, 世界 👋\u{1F600}".to_string();
        let body = peer_message::Body::TextInput(peer::TextInput { text });
        let bytes = encode_peer(body.clone());
        assert_eq!(decode_peer(&bytes).unwrap(), Decoded::Known(body));
        // Field 26, wire type 2: tag (26 << 3) | 2 = 210 -> varint 0xD2 0x01.
        assert_eq!(&bytes[..2], &[0xD2, 0x01]);
        // A future oneof member (field 99, unknown here) decodes to Unknown,
        // exactly what a 1.17 host sees for `TextInput`.
        let future = [0x9A, 0x06, 2, 0x0A, 0x00];
        assert_eq!(decode_peer(&future).unwrap(), Decoded::Unknown { id: 0 });
    }
}
