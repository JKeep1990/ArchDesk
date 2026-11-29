//! ArchDesk wire protocol shared by the client and the server.
//!
//! * [`signaling`] / [`peer`]: prost types generated from `proto/*.proto`.
//! * [`version`]: protocol versioning and compatibility rules (ARCHITECTURE §7).
//! * [`device_id`]: the 9-digit Luhn-checked device ID (ARCHITECTURE §5.2).
//! * [`codec`]: bounded encode/decode helpers that implement the
//!   "ignore unknown message types" rule.

#![forbid(unsafe_code)]

/// Signaling messages (client <-> server), ARCHITECTURE §6.1.
#[allow(clippy::all, clippy::pedantic, missing_docs)]
pub mod signaling {
    include!(concat!(env!("OUT_DIR"), "/archdesk.signaling.rs"));
}

/// Peer control messages (inside the E2E tunnel, channel 0), ARCHITECTURE §6.2.
#[allow(clippy::all, clippy::pedantic, missing_docs)]
pub mod peer {
    include!(concat!(env!("OUT_DIR"), "/archdesk.peer.rs"));
}

pub mod auth;
pub mod calls;
pub mod codec;
pub mod device_id;
pub mod nodes;
pub mod relay;
pub mod version;

pub use device_id::DeviceId;
pub use version::{PROTO_VERSION, Version};

/// `Hello.ui_role` (1.12): a window or an older client.
pub const UI_ROLE_WINDOW: u32 = 0;
/// `Hello.ui_role`: the unattended service (no UI, cannot ring).
pub const UI_ROLE_HEADLESS: u32 = 1;
/// `Hello.ui_role`: the notifier agent (`--tray-agent`, toasts only).
pub const UI_ROLE_AGENT: u32 = 2;
