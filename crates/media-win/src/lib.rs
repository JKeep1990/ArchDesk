//! ArchDesk media pipeline (ROADMAP M1).
//!
//! Portable parts (compiled everywhere, unit-tested on any OS):
//! * [`tile`] — lossless tile codec (zstd over changed 64x64 tiles);
//! * [`cpuconv`] — CPU BGRA<->NV12 (fallback when no D3D11 video processor);
//! * [`stats`] — latency percentiles.
//!
//! Windows-only parts (`win`): DXGI Desktop Duplication capture with dirty/move
//! rects, `ACCESS_LOST` recovery and separate cursor metadata, GDI fallback;
//! D3D11 VideoProcessor BGRA->NV12 + scaling; Media Foundation H.264 encoder
//! (any vendor's hardware MFT -> Microsoft software MFT) with low-latency
//! settings and on-the-fly bitrate changes through `ICodecAPI`; MF H.264
//! decoder with DXVA; flip-model swapchain presenting only on new frames;
//! process/GPU resource sampling; the `--bench-loopback` pipeline.
//!
//! No GPU vendor is assumed anywhere: hardware encoders are discovered via
//! `MFTEnumEx`, tried in order and validated by actually initialising them.

pub mod cpuconv;
pub mod stats;
pub mod tile;
pub mod view;

#[cfg(windows)]
pub mod win;
