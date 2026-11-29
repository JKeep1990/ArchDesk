//! Capture worker: device -> 48 kHz -> Opus 20 ms frames -> sink, on its own
//! thread. Waits on the device (event-driven backends sleep in the kernel),
//! skips encoding after 200 ms of digital silence (an idle host costs ~0),
//! reopens on errors/device changes with a backoff, and reports the device
//! state ("" = fine) for the UI.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::codec::Encoder;
use crate::resample::Resampler;
use crate::{AudioBackend, Capture, FRAME, RATE, Source};

/// One encoded frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Encoded {
    pub seq: u16,
    /// Sample clock (48 kHz) of the first sample; follows wall time across gaps.
    pub ts: u32,
    /// First packet after silence / a gap.
    pub marker: bool,
    pub data: Vec<u8>,
}

/// Returns false when the receiver is gone (the worker stops).
pub type Sink = Box<dyn FnMut(Encoded) -> bool + Send>;

#[derive(Debug, Clone)]
pub struct WorkerCfg {
    pub source: Source,
    pub device: String,
    /// 2 = stereo (speakers), 1 = mono (microphone).
    pub channels: usize,
    pub voice: bool,
}

/// Silent frames (20 ms) before encoding stops.
const HANGOVER: u32 = 10;
/// Peak below this is digital silence (~ -84 dBFS).
const SILENCE: f32 = 6.0e-5;

pub struct Worker {
    stop: Arc<AtomicBool>,
    kbps: Arc<AtomicU32>,
    note: Arc<Mutex<String>>,
    /// [`crate::Capture::echo_cancel`] of the open stream: 0 unknown, 1 on, 2 off.
    aec: Arc<AtomicU8>,
    pub sent: Arc<AtomicU32>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        // The thread notices within one device wait (<= 100 ms) and exits.
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Worker {
    pub fn spawn(backend: Arc<dyn AudioBackend>, cfg: WorkerCfg, kbps: u32, sink: Sink) -> Worker {
        let w = Worker {
            stop: Arc::default(),
            kbps: Arc::new(AtomicU32::new(kbps)),
            note: Arc::default(),
            aec: Arc::default(),
            sent: Arc::default(),
        };
        let (stop, k, note, sent, aec) = (
            Arc::clone(&w.stop),
            Arc::clone(&w.kbps),
            Arc::clone(&w.note),
            Arc::clone(&w.sent),
            Arc::clone(&w.aec),
        );
        let _ = std::thread::Builder::new()
            .name("audio-capture".into())
            .spawn(move || run(&*backend, &cfg, &stop, &k, &note, &sent, &aec, sink));
        w
    }

    /// Echo cancellation of the open stream (see [`crate::Capture::echo_cancel`]).
    pub fn echo_cancel(&self) -> Option<bool> {
        match self.aec.load(Ordering::Relaxed) {
            1 => Some(true),
            2 => Some(false),
            _ => None,
        }
    }

    pub fn set_kbps(&self, kbps: u32) {
        self.kbps.store(kbps, Ordering::Relaxed);
    }

    /// Device problem for the UI ("" = capturing).
    pub fn note(&self) -> String {
        self.note.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

fn set_note(note: &Mutex<String>, s: &str) {
    let mut g = note.lock().unwrap_or_else(|e| e.into_inner());
    if *g != s {
        if !s.is_empty() {
            tracing::info!(state = s, "audio capture");
        }
        s.clone_into(&mut g);
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    backend: &dyn AudioBackend,
    cfg: &WorkerCfg,
    stop: &AtomicBool,
    kbps: &AtomicU32,
    note: &Mutex<String>,
    sent: &AtomicU32,
    aec: &AtomicU8,
    mut sink: Sink,
) {
    let ch = cfg.channels.clamp(1, 2);
    let mut enc = match Encoder::new(ch, cfg.voice, kbps.load(Ordering::Relaxed)) {
        Ok(e) => e,
        Err(e) => {
            set_note(note, &e);
            return;
        }
    };
    let t0 = Instant::now();
    let mut cap: Option<(Box<dyn Capture>, Resampler)> = None;
    let mut retry_at = t0;
    let mut backoff = Duration::from_secs(1);
    let (mut raw, mut acc, mut frame) = (Vec::new(), Vec::new(), Vec::with_capacity(FRAME * ch));
    let mut pos: u64 = 0;
    let mut seq: u16 = 0;
    let mut silent_run = 0u32;
    let mut marker = true;
    let mut last_data: Option<Instant> = None;
    while !stop.load(Ordering::Relaxed) {
        let now = Instant::now();
        if cap.is_none() {
            if now < retry_at {
                std::thread::sleep((retry_at - now).min(Duration::from_millis(200)));
                continue;
            }
            match backend.open_capture(cfg.source, &cfg.device) {
                Ok(c) => {
                    let f = c.format();
                    tracing::info!(source = ?cfg.source, rate = f.rate, channels = f.channels, "audio capture opened");
                    let state = match c.echo_cancel() {
                        Some(true) => 1,
                        Some(false) => 2,
                        None => 0,
                    };
                    aec.store(state, Ordering::Relaxed);
                    cap = Some((c, Resampler::new(f, RATE, ch)));
                    set_note(note, "");
                    backoff = Duration::from_secs(1);
                    acc.clear();
                    marker = true;
                }
                Err(e) => {
                    set_note(note, &e);
                    retry_at = now + backoff;
                    backoff = (backoff * 2).min(Duration::from_secs(5));
                    continue;
                }
            }
        }
        let Some((c, rs)) = cap.as_mut() else {
            continue;
        };
        raw.clear();
        if let Err(e) = c.read(Duration::from_millis(100), &mut raw) {
            tracing::warn!(error = %e, "audio capture lost; reopening");
            set_note(note, &e);
            cap = None;
            retry_at = Instant::now() + Duration::from_millis(500);
            continue;
        }
        set_note(note, &c.note());
        if c.stale() {
            tracing::info!("audio device changed; reopening");
            cap = None;
            continue;
        }
        if raw.is_empty() {
            continue;
        }
        let now = Instant::now();
        // After a gap without data (nothing played), keep the sample clock on wall time.
        if last_data.is_none_or(|t| now.saturating_duration_since(t) > Duration::from_millis(150)) {
            let wall = t0.elapsed().as_micros() as u64 * u64::from(RATE) / 1_000_000;
            if wall > pos {
                pos = wall;
            }
            acc.clear();
            marker = true;
        }
        last_data = Some(now);
        rs.process(&raw, &mut acc);
        let n = FRAME * ch;
        let mut start = 0;
        while acc.len() - start >= n {
            frame.clear();
            frame.extend_from_slice(&acc[start..start + n]);
            start += n;
            let ts = pos as u32;
            pos += FRAME as u64;
            if frame.iter().all(|s| s.abs() < SILENCE) {
                silent_run += 1;
            } else {
                silent_run = 0;
            }
            if silent_run > HANGOVER {
                marker = true;
                continue;
            }
            enc.set_kbps(kbps.load(Ordering::Relaxed));
            let data = match enc.encode(&frame) {
                Ok(d) => d,
                Err(e) => {
                    tracing::warn!(error = %e, "opus encode failed");
                    continue;
                }
            };
            if data.len() <= 2 {
                // DTX frame: the receiver conceals / plays silence by itself.
                marker = true;
                continue;
            }
            let e = Encoded {
                seq,
                ts,
                marker,
                data,
            };
            seq = seq.wrapping_add(1);
            marker = false;
            sent.fetch_add(1, Ordering::Relaxed);
            if !sink(e) {
                return;
            }
        }
        acc.drain(..start);
    }
}
