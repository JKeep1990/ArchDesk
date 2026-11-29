//! Group calls (protocol 1.11): see `docs/kb/calls.md`.
//!
//! * [`keys`]: pairwise E2E channels between participants and per-sender
//!   frame keys (AEAD, replay window).
//! * [`engine`]: one participant's call state: roster -> key rotation,
//!   sealing/opening media, a jitter-buffered player per participant mixed
//!   into one output.

pub mod engine;
pub mod keys;
pub mod video;

pub use engine::{Engine, Media, Member, Out, Signal};
