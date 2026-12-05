//! ArchDesk E2E session (ARCHITECTURE §4, §5.3): portable, no Windows APIs.
//!
//! * [`crypto`]: Noise XX tunnel, SPAKE2 password proof, anti-replay.
//! * [`wire`]: outer packets and inner channels.
//! * [`arq`]: reliable ordered control channel.
//! * [`video`]: frame fragmentation/reassembly with keyframe recovery.
//! * [`cc`]: delay/loss-based rate control.
//! * [`net`]: UDP/IPv6 endpoint, candidates, NAT discovery, WebSocket relay link trait.
//! * [`ice`]: connectivity checks over candidate pairs (direct path upgrade).
//! * [`pathsel`]: relay <-> direct switching hysteresis.
//! * [`session`]: the session engine (controller and host roles).

#![forbid(unsafe_code)]

pub mod arq;
pub mod audio;
pub mod cc;
pub mod crypto;
pub mod ice;
pub mod net;
pub mod pathsel;
pub mod richclip;
pub mod session;
pub mod video;
pub mod wire;
pub mod xfer;

pub use audio::{AudioCmd, AudioOpts, AudioPolicy, AudioStatus};
pub use net::{Endpoint, PathKind, WsConnect, WsLink};
pub use session::{
    CAP_KEY_ONLY, CAP_TEXT, CAPS, Command, Config, Consent, ConsentAnswer, FrameGate, Handle,
    HostInput, HostMedia, MediaFactory, NetStats, RESUME_GRACE, RelayParams, Role, RoleParts,
    SessionEvent, Status, TEXT_CHUNK, TransportReport, TrustStore, VideoOut, Viewer, ViewerFactory,
    key_request_interval, pace_bytes_per_ms, rebind_backoff, reconnect_after, reconnect_after_rtt,
    start,
};
