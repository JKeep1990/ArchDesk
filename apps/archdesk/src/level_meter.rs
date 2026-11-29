//! Settings > Audio level meters: the selected microphone and the speaker
//! output (loopback), captured only while the Audio tab is open (Windows
//! shows its microphone indicator meanwhile). Two small threads, peak level
//! with a falling decay; nothing runs once the tab or window closes.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// dB shown as an empty bar.
const FLOOR_DB: f32 = -60.0;
/// Per 50 ms read: how much of the previous level stays.
const DECAY: f32 = 0.8;

#[cfg_attr(test, allow(dead_code))]
struct Running {
    stop: Arc<AtomicBool>,
    devices: (String, String),
}

static RUNNING: Mutex<Option<Running>> = Mutex::new(None);
/// [mic, speakers] levels 0..1 as f32 bits.
static LEVELS: [AtomicU32; 2] = [AtomicU32::new(0), AtomicU32::new(0)];

/// Peak of `samples` on a 0..1 scale (-60 dBFS .. 0 dBFS).
pub fn level_of(samples: &[f32]) -> f32 {
    let peak = samples.iter().fold(0f32, |m, s| m.max(s.abs()));
    if peak <= 0.0 {
        return 0.0;
    }
    ((20.0 * peak.log10() - FLOOR_DB) / -FLOOR_DB).clamp(0.0, 1.0)
}

/// Next shown level: rises at once, falls smoothly.
pub fn smooth(prev: f32, now: f32) -> f32 {
    now.max(prev * DECAY)
}

/// [mic, speakers] in 0..1.
pub fn levels() -> [f32; 2] {
    [0, 1].map(|i| f32::from_bits(LEVELS[i].load(Ordering::Relaxed)))
}

/// Runs the meters for these devices ("" = default); restarts on a change.
#[cfg_attr(test, allow(dead_code))]
pub fn ensure(mic: &str, speakers: &str) {
    let Ok(mut g) = RUNNING.lock() else { return };
    let devices = (mic.to_owned(), speakers.to_owned());
    if g.as_ref().is_some_and(|r| r.devices == devices) {
        return;
    }
    if let Some(r) = g.take() {
        r.stop.store(true, Ordering::Relaxed);
    }
    let stop = Arc::new(AtomicBool::new(false));
    #[cfg(windows)]
    {
        use archdesk_audio::Source;
        use archdesk_media_win::win::audio::WasapiCapture;
        for (i, src, dev) in [
            (0usize, Source::Microphone, devices.0.clone()),
            (1, Source::Loopback, devices.1.clone()),
        ] {
            let stop = Arc::clone(&stop);
            let _ = std::thread::Builder::new()
                .name("level-meter".into())
                .spawn(move || {
                    use archdesk_audio::Capture;
                    LEVELS[i].store(0, Ordering::Relaxed);
                    let Ok(mut cap) = WasapiCapture::open(src, &dev) else {
                        return;
                    };
                    let mut buf = Vec::new();
                    let mut shown = 0f32;
                    while !stop.load(Ordering::Relaxed) {
                        buf.clear();
                        if cap.read(Duration::from_millis(50), &mut buf).is_err() {
                            break;
                        }
                        shown = smooth(shown, level_of(&buf));
                        LEVELS[i].store(shown.to_bits(), Ordering::Relaxed);
                    }
                    LEVELS[i].store(0, Ordering::Relaxed);
                });
        }
    }
    *g = Some(Running { stop, devices });
}

/// Stops both meters (tab or window closed).
pub fn stop() {
    if let Ok(mut g) = RUNNING.lock()
        && let Some(r) = g.take()
    {
        r.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_map_dbfs_and_decay() {
        assert_eq!(level_of(&[]), 0.0);
        assert_eq!(level_of(&[0.0, 0.0]), 0.0);
        assert!((level_of(&[1.0]) - 1.0).abs() < 1e-6);
        assert!(
            (level_of(&[-0.1, 0.05]) - (40.0 / 60.0)).abs() < 1e-4,
            "-20 dBFS"
        );
        assert_eq!(level_of(&[1e-5]), 0.0, "below the floor");
        assert_eq!(smooth(0.2, 0.9), 0.9);
        assert!((smooth(1.0, 0.0) - DECAY).abs() < 1e-6);
    }
}
