//! ArchDesk audio (ARCHITECTURE §7.2, milestone M8), portable and device-free:
//!
//! * [`resample`]: any capture format -> 48 kHz mono/stereo (downmix + linear SRC).
//! * [`codec`]: Opus 20 ms frames (pure Rust), FEC/DTX, loss concealment.
//! * [`jitter`]: adaptive jitter buffer + [`Player`] pulled by the device thread.
//! * [`worker`]: capture -> resample -> encode thread with device retry/reopen.
//! * [`fake`]: synthetic backends for tests (sine source, recording sink, no device).
//!
//! Devices are behind [`AudioBackend`]; Windows implements it with WASAPI
//! (`archdesk-media-win`), the unattended service with a helper proxy.

#![forbid(unsafe_code)]

use std::sync::Arc;
use std::time::Duration;

pub mod codec;
pub mod fake;
pub mod jitter;
pub mod resample;
pub mod worker;

pub use jitter::{Player, PlayerStats};
pub use worker::{Encoded, Worker, WorkerCfg};

/// Network sample rate.
pub const RATE: u32 = 48_000;
/// Opus frame length.
pub const FRAME_MS: u32 = 20;
/// Samples per channel in one frame.
pub const FRAME: usize = (RATE / 1000 * FRAME_MS) as usize;
/// Default Opus bitrate: with packet overhead the stream stays < ~60 kbit/s.
pub const DEFAULT_KBPS: u32 = 40;
pub const MIN_KBPS: u32 = 24;
pub const MAX_KBPS: u32 = 128;

/// 0 = default; otherwise clamped to the supported range.
pub fn clamp_kbps(k: u32) -> u32 {
    if k == 0 {
        DEFAULT_KBPS
    } else {
        k.clamp(MIN_KBPS, MAX_KBPS)
    }
}

/// Interleaved f32 PCM format of a device stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub rate: u32,
    pub channels: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// What the speakers play (WASAPI loopback of the default render device).
    Loopback,
    Microphone,
    /// Microphone for calls: acoustic echo cancellation (Windows: the Voice
    /// Capture DSP, else the driver's communications processing). The device
    /// string may name the speakers used as the echo reference
    /// ([`voice_device`]).
    Voice,
    /// What one process tree plays (window sharing in calls; WASAPI process
    /// loopback, Windows 10 2004+). The value is the process id.
    Process(u32),
    /// Everything the PC plays EXCEPT this process tree (full-screen share
    /// in calls: the call's own voices are never sent back). Process
    /// loopback in exclude mode; the value is our process id.
    SystemExcept(u32),
}

/// Separates the microphone and the speaker (echo reference) ids in the
/// device string of a [`Source::Voice`] capture (never in endpoint ids).
const VOICE_SEP: char = '\x1f';

/// Device string of a [`Source::Voice`] capture: microphone `mic` with the
/// speakers `speakers` as echo reference ("" = system default for either).
pub fn voice_device(mic: &str, speakers: &str) -> String {
    if speakers.is_empty() {
        mic.to_owned()
    } else {
        format!("{mic}{VOICE_SEP}{speakers}")
    }
}

/// (microphone, speakers) of a [`voice_device`] string.
pub fn split_voice_device(device: &str) -> (&str, &str) {
    device.split_once(VOICE_SEP).unwrap_or((device, ""))
}

/// An open capture stream.
pub trait Capture: Send {
    fn format(&self) -> Format;
    /// Waits up to `wait` for audio and appends interleaved samples in
    /// [`Capture::format`]. Nothing appended = no audio (silence/timeout).
    fn read(&mut self, wait: Duration, out: &mut Vec<f32>) -> Result<(), String>;
    /// The device behind the stream changed (new default device): reopen.
    fn stale(&mut self) -> bool {
        false
    }
    /// Device state of a proxied stream ("" = capturing).
    fn note(&mut self) -> String {
        String::new()
    }
    /// Echo cancellation of a voice stream: Some(true) = active, Some(false)
    /// = unavailable (fallback path), None = not a voice stream / unknown.
    fn echo_cancel(&self) -> Option<bool> {
        None
    }
}

/// Audio devices of the platform.
pub trait AudioBackend: Send + Sync {
    /// `device` = backend-specific id, "" = system default.
    fn open_capture(&self, src: Source, device: &str) -> Result<Box<dyn Capture>, String>;
    /// Plays `player` (pulled by the device clock) until the guard is dropped.
    /// Device loss/changes are handled inside (reopen); state goes to `player.note`.
    fn start_playback(
        &self,
        player: Arc<Player>,
        device: &str,
    ) -> Result<Box<dyn std::any::Any + Send>, String>;
}

/// Linear-interpolated change of a short block to `m` frames (time stretch for drift).
pub(crate) fn stretch(input: &[f32], channels: usize, m: usize, out: &mut Vec<f32>) {
    let n = input.len() / channels;
    if n < 2 || m < 2 {
        out.extend_from_slice(input);
        return;
    }
    let scale = (n - 1) as f64 / (m - 1) as f64;
    for i in 0..m {
        let p = i as f64 * scale;
        let a = (p.floor() as usize).min(n - 1);
        let b = (a + 1).min(n - 1);
        let f = (p - a as f64) as f32;
        for c in 0..channels {
            let x = input[a * channels + c];
            let y = input[b * channels + c];
            out.push(x + (y - x) * f);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kbps_bounds() {
        assert_eq!(clamp_kbps(0), DEFAULT_KBPS);
        assert_eq!(clamp_kbps(8), MIN_KBPS);
        assert_eq!(clamp_kbps(500), MAX_KBPS);
        assert_eq!(FRAME, 960);
    }

    #[test]
    fn stretch_keeps_ends() {
        let input: Vec<f32> = (0..10).flat_map(|i| [i as f32, -(i as f32)]).collect();
        let mut out = Vec::new();
        stretch(&input, 2, 12, &mut out);
        assert_eq!(out.len(), 24);
        assert_eq!(out[0], 0.0);
        assert!((out[22] - 9.0).abs() < 1e-5 && (out[23] + 9.0).abs() < 1e-5);
    }
}

#[cfg(test)]
mod voice_device_tests {
    use super::*;

    #[test]
    fn voice_device_carries_the_echo_reference() {
        assert_eq!(voice_device("", ""), "");
        assert_eq!(split_voice_device(""), ("", ""));
        assert_eq!(
            split_voice_device(&voice_device("{mic}", "")),
            ("{mic}", "")
        );
        assert_eq!(
            split_voice_device(&voice_device("", "{spk}")),
            ("", "{spk}")
        );
        assert_eq!(
            split_voice_device(&voice_device(
                "{0.0.1.00000000}.{a}",
                "{0.0.0.00000000}.{b}"
            )),
            ("{0.0.1.00000000}.{a}", "{0.0.0.00000000}.{b}")
        );
    }
}
