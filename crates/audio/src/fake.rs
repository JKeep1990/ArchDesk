//! Device-free backends for tests: a real-time sine source, a recording
//! playback sink pulled by a 10 ms timer, and a host without audio devices.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::jitter::pull_len;
use crate::{AudioBackend, Capture, Format, Player, Source};

#[derive(Default)]
pub struct Counters {
    pub capture_opens: AtomicU32,
    pub playing: AtomicU32,
    /// Played frames (stereo samples) / of them audible.
    pub played: AtomicU64,
    pub loud: AtomicU64,
    pub last_source: Mutex<Option<Source>>,
}

/// Sine source in `format` (`hz` = 0: silence) + recording playback.
pub struct SynthBackend {
    pub format: Format,
    pub hz: f32,
    /// While set, the source delivers nothing (like loopback with nothing playing).
    pub quiet: AtomicBool,
    /// Open attempts that fail first (device missing for a while).
    pub fail_opens: AtomicU32,
    pub c: Arc<Counters>,
}

impl SynthBackend {
    pub fn new(rate: u32, channels: u16, hz: f32) -> Arc<SynthBackend> {
        Arc::new(SynthBackend {
            format: Format { rate, channels },
            hz,
            quiet: AtomicBool::new(false),
            fail_opens: AtomicU32::new(0),
            c: Arc::default(),
        })
    }
}

struct Sine {
    format: Format,
    hz: f32,
    n: u64,
    next: Instant,
    owner: Arc<SynthBackend>,
}

impl Capture for Sine {
    fn format(&self) -> Format {
        self.format
    }
    fn read(&mut self, wait: Duration, out: &mut Vec<f32>) -> Result<(), String> {
        let now = Instant::now();
        if now < self.next {
            std::thread::sleep((self.next - now).min(wait));
        }
        if Instant::now() < self.next {
            return Ok(());
        }
        self.next += Duration::from_millis(10);
        let frames = u64::from(self.format.rate / 100);
        if self.owner.quiet.load(Ordering::Relaxed) {
            self.n += frames;
            return Ok(());
        }
        for _ in 0..frames {
            let t = self.n as f32 / self.format.rate as f32;
            let v = (t * self.hz * std::f32::consts::TAU).sin() * 0.4;
            out.extend(std::iter::repeat_n(v, usize::from(self.format.channels)));
            self.n += 1;
        }
        Ok(())
    }
}

struct Playback {
    stop: Arc<AtomicBool>,
    c: Arc<Counters>,
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.c.playing.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Pulls `player` every 10 ms on a thread, counting audible frames.
pub fn spawn_pull(player: Arc<Player>, c: Arc<Counters>) -> Box<dyn std::any::Any + Send> {
    let stop = Arc::new(AtomicBool::new(false));
    c.playing.fetch_add(1, Ordering::Relaxed);
    let (s2, c2) = (Arc::clone(&stop), Arc::clone(&c));
    let _ = std::thread::Builder::new()
        .name("fake-playback".into())
        .spawn(move || {
            let mut buf = vec![0.0f32; pull_len(10)];
            let mut next = Instant::now();
            while !s2.load(Ordering::Relaxed) {
                player.pull(&mut buf);
                let loud = buf
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .filter(|f| f[0].abs() > 0.01)
                    .count();
                c2.played
                    .fetch_add((buf.len() / 2) as u64, Ordering::Relaxed);
                c2.loud.fetch_add(loud as u64, Ordering::Relaxed);
                next += Duration::from_millis(10);
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        });
    Box::new(Playback { stop, c })
}

impl AudioBackend for Arc<SynthBackend> {
    fn open_capture(&self, src: Source, _device: &str) -> Result<Box<dyn Capture>, String> {
        self.c.capture_opens.fetch_add(1, Ordering::Relaxed);
        *self.c.last_source.lock().unwrap_or_else(|e| e.into_inner()) = Some(src);
        if self
            .fail_opens
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| v.checked_sub(1))
            .is_ok()
        {
            return Err("audio device not found".into());
        }
        Ok(Box::new(Sine {
            format: self.format,
            hz: self.hz,
            n: 0,
            next: Instant::now(),
            owner: Arc::clone(self),
        }))
    }
    fn start_playback(
        &self,
        player: Arc<Player>,
        _device: &str,
    ) -> Result<Box<dyn std::any::Any + Send>, String> {
        Ok(spawn_pull(player, Arc::clone(&self.c)))
    }
}

/// A PC without any audio device.
pub struct NoDevices;

impl AudioBackend for NoDevices {
    fn open_capture(&self, _: Source, _: &str) -> Result<Box<dyn Capture>, String> {
        Err("no audio device".into())
    }
    fn start_playback(
        &self,
        _: Arc<Player>,
        _: &str,
    ) -> Result<Box<dyn std::any::Any + Send>, String> {
        Err("no audio device".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Worker, WorkerCfg};
    use std::sync::mpsc;

    fn cfg() -> WorkerCfg {
        WorkerCfg {
            source: Source::Loopback,
            device: String::new(),
            channels: 2,
            voice: false,
        }
    }

    /// Capture 44.1 kHz 6-channel -> worker -> packets -> player -> playback.
    #[test]
    fn worker_to_player_end_to_end() {
        let be = SynthBackend::new(44_100, 6, 500.0);
        be.fail_opens.store(1, Ordering::Relaxed);
        let (tx, rx) = mpsc::channel();
        let w = Worker::spawn(
            Arc::new(Arc::clone(&be)),
            cfg(),
            40,
            Box::new(move |e| tx.send(e).is_ok()),
        );
        let player = Player::new();
        let guard = be.start_playback(Arc::clone(&player), "").unwrap();
        let t0 = Instant::now();
        let mut got = Vec::new();
        while t0.elapsed() < Duration::from_millis(2600) {
            if let Ok(e) = rx.recv_timeout(Duration::from_millis(50)) {
                player.push(e.seq, e.ts, &e.data, t0.elapsed().as_millis() as u64);
                got.push(e);
            }
        }
        // First open failed ("device missing"), the retry succeeded.
        assert!(be.c.capture_opens.load(Ordering::Relaxed) >= 2);
        assert_eq!(w.note(), "");
        assert!(got.len() >= 50, "{} packets", got.len());
        assert!(got.windows(2).all(|p| p[1].seq == p[0].seq.wrapping_add(1)));
        assert!(got.windows(2).all(|p| p[1].ts == p[0].ts + 960));
        let bytes: usize = got.iter().map(|e| e.data.len()).sum();
        let secs = got.len() as f64 * 0.02;
        assert!((bytes as f64 * 8.0 / secs) < 64_000.0, "bitrate guard");
        assert!(
            be.c.loud.load(Ordering::Relaxed) > 48_000,
            "nothing audible played"
        );
        drop(guard);
        assert_eq!(be.c.playing.load(Ordering::Relaxed), 0);

        // Nothing playing on the host: no packets at all (near-zero idle cost).
        be.quiet.store(true, Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(300));
        while rx.try_recv().is_ok() {}
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(rx.try_iter().count(), 0);
        // Sound again: a marker packet, sample clock moved on with wall time.
        be.quiet.store(false, Ordering::Relaxed);
        let e = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(e.marker);
        assert!(
            e.ts > got.last().unwrap().ts + 960 * 20,
            "ts follows wall time"
        );
        drop(w);
    }

    #[test]
    fn no_device_is_reported_not_fatal() {
        let w = Worker::spawn(Arc::new(NoDevices), cfg(), 40, Box::new(|_| true));
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(w.note(), "no audio device");
        assert!(NoDevices.start_playback(Player::new(), "").is_err());
    }
}
