//! Protocol versioning (ARCHITECTURE §7).
//!
//! * `major` changes are incompatible: peers with different majors refuse to
//!   talk and show "please update". The server accepts clients of major `N`
//!   and `N-1`.
//! * `minor` changes only add protobuf fields, messages or capability
//!   strings; two peers with the same major speak `min(minor_a, minor_b)`.

use std::fmt;

/// Current protocol version spoken by this build.
/// 1.8: no new messages; hardened semantics (controller requires the host's
/// PAKE confirmation and pinned host key, nonce-validated direct paths).
/// 1.9: relay nodes (Welcome.relay_nodes, NodeRtt/NodeReport, RelayRealloc,
/// RelayInfo.node_id/ticket, BIND_TICKET, load probes).
/// 1.10: rich clipboard (ClipKind RTF/HTML, cap `clipboard.rich.v1`);
/// companion logins (Hello.companion_*: main window next to the service).
/// 1.11: group calls (Call* signaling messages, SFU-lite forwarding on relay
/// nodes: proto/src/calls.rs; Welcome feature `calls.v1`).
/// 1.12: Hello.ui_role, invitations routed to UI logins (window / notifier
/// agent), CallInviteAnswer states 5 (no app) and 6 (answered elsewhere);
/// Welcome feature `calls.notify.v1`.
/// 1.13: the invitee's window / agent confirms it shows an invitation
/// (CallInviteAnswer state 1 to the server, only when Welcome lists
/// `calls.ack.v1`); the inviter sees "ringing" only then.
/// 1.14: half-open call members (CallCreate/CallJoin.reports_bound,
/// CallState.media_bound; removed after 30 s without binding), failed-attempt
/// cooldown.
/// 1.15: host moderation (CallModerate / CallModerated, CallMember.hard_muted,
/// CallRoster.locked; Welcome feature `calls.moderate.v1`).
/// 1.16: anti-abuse hardware hint (RegisterRequest.hw_hint, Hello.hw_hint,
/// `GET /api/v1/register?hw=`), adaptive registration PoW; Welcome feature
/// `abuse.hw.v1`. Older clients keep working in the stricter default tier.
/// 1.17: peer capability `net.flight.v1`: the controller appends the highest
/// video frame id seen and its cumulative video bytes to the inner feedback
/// channel (older hosts read only the first 13 bytes); the host caps the
/// video in flight and backs off on stalls. No new messages.
/// Not a version bump (owner decision 2026-11-30): `TextInput` (peer
/// message 26) is gated by the capability `input.text.v1` only: text in any
/// language from the controller, typed by the host as Unicode key events
/// (Android client soft keyboard). Older hosts ignore it.
pub const PROTO_VERSION: Version = Version {
    major: 1,
    minor: 17,
};

/// Protocol version `major.minor`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// Which side must be updated to restore compatibility.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateSide {
    Local,
    Remote,
}

/// Version negotiation failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IncompatibleVersion {
    pub local: Version,
    pub remote: Version,
    /// The side running the older major.
    pub update: UpdateSide,
}

impl fmt::Display for IncompatibleVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let who = match self.update {
            UpdateSide::Local => "this client",
            UpdateSide::Remote => "the remote side",
        };
        write!(
            f,
            "incompatible protocol version (local {}, remote {}): please update {who}",
            self.local, self.remote
        )
    }
}

impl std::error::Error for IncompatibleVersion {}

fn incompatible(local: Version, remote: Version) -> IncompatibleVersion {
    IncompatibleVersion {
        local,
        remote,
        update: if local.major < remote.major {
            UpdateSide::Local
        } else {
            UpdateSide::Remote
        },
    }
}

/// Peer-to-peer negotiation: same major required; the session speaks the
/// lower minor.
pub fn negotiate_peer(local: Version, remote: Version) -> Result<Version, IncompatibleVersion> {
    if local.major != remote.major {
        return Err(incompatible(local, remote));
    }
    Ok(Version {
        major: local.major,
        minor: local.minor.min(remote.minor),
    })
}

/// Server-side check: majors `N` and `N-1` are supported (`N` = server major).
/// Returns the version the server will speak with that client.
pub fn server_accepts(server: Version, client: Version) -> Result<Version, IncompatibleVersion> {
    if client.major == server.major {
        return Ok(Version {
            major: server.major,
            minor: server.minor.min(client.minor),
        });
    }
    if server.major > 0 && client.major == server.major - 1 {
        // Talk the client's (older) major with whatever minor it announced.
        return Ok(client);
    }
    Err(incompatible(server, client))
}

impl From<crate::signaling::ProtoVersion> for Version {
    fn from(v: crate::signaling::ProtoVersion) -> Self {
        Version {
            major: v.major,
            minor: v.minor,
        }
    }
}

impl From<Version> for crate::signaling::ProtoVersion {
    fn from(v: Version) -> Self {
        crate::signaling::ProtoVersion {
            major: v.major,
            minor: v.minor,
        }
    }
}

impl From<crate::peer::ProtoVersion> for Version {
    fn from(v: crate::peer::ProtoVersion) -> Self {
        Version {
            major: v.major,
            minor: v.minor,
        }
    }
}

impl From<Version> for crate::peer::ProtoVersion {
    fn from(v: Version) -> Self {
        crate::peer::ProtoVersion {
            major: v.major,
            minor: v.minor,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn v(major: u32, minor: u32) -> Version {
        Version { major, minor }
    }

    #[test]
    fn peer_same_major_uses_lower_minor() {
        assert_eq!(negotiate_peer(v(1, 3), v(1, 1)), Ok(v(1, 1)));
        assert_eq!(negotiate_peer(v(1, 0), v(1, 7)), Ok(v(1, 0)));
    }

    #[test]
    fn peer_different_major_is_rejected_with_update_hint() {
        let e = negotiate_peer(v(1, 0), v(2, 0)).unwrap_err();
        assert_eq!(e.update, UpdateSide::Local);
        let e = negotiate_peer(v(3, 0), v(2, 9)).unwrap_err();
        assert_eq!(e.update, UpdateSide::Remote);
        assert!(e.to_string().contains("please update the remote side"));
    }

    #[test]
    fn server_supports_n_and_n_minus_1() {
        assert_eq!(server_accepts(v(2, 1), v(2, 4)), Ok(v(2, 1)));
        assert_eq!(server_accepts(v(2, 1), v(1, 9)), Ok(v(1, 9)));
        assert!(server_accepts(v(2, 1), v(0, 5)).is_err());
        assert!(server_accepts(v(2, 1), v(3, 0)).is_err());
        assert!(server_accepts(v(0, 1), v(0, 0)).is_ok());
    }

    #[test]
    fn ordering_and_display() {
        assert!(v(1, 10) > v(1, 9));
        assert!(v(2, 0) > v(1, 99));
        assert_eq!(PROTO_VERSION.to_string(), "1.17");
    }
}
