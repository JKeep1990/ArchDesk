//! Personal per-participant call settings (local only, affect only what this
//! PC hears / sees), remembered per contact ID across calls:
//! `CallPeople.txt` next to the config, one line per device:
//! `<device id> <volume 0-200> <muted 0|1> <video off 0|1>`.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Mutex;

/// What I hear / see of one person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Personal {
    /// Percent, 0..=200 (100 = as sent).
    pub volume: u32,
    /// "Mute for me".
    pub muted: bool,
    /// "Turn off video for me" (their camera / screen is not decoded).
    pub video_off: bool,
}

impl Default for Personal {
    fn default() -> Self {
        Personal {
            volume: 100,
            muted: false,
            video_off: false,
        }
    }
}

pub const FILE: &str = "CallPeople.txt";
/// People remembered at most (oldest IDs first out by ID order).
const MAX: usize = 500;

static PATH: Mutex<Option<PathBuf>> = Mutex::new(None);

pub fn init(dir: &std::path::Path) {
    if let Ok(mut p) = PATH.lock() {
        *p = Some(dir.join(FILE));
    }
}

fn path() -> Option<PathBuf> {
    PATH.lock().ok().and_then(|p| p.clone())
}

pub fn parse(text: &str) -> BTreeMap<u32, Personal> {
    text.lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let id = it.next()?.parse().ok()?;
            let volume = it.next()?.parse::<u32>().ok()?.min(200);
            let muted = it.next()? == "1";
            let video_off = it.next()? == "1";
            Some((
                id,
                Personal {
                    volume,
                    muted,
                    video_off,
                },
            ))
        })
        .collect()
}

pub fn format(m: &BTreeMap<u32, Personal>) -> String {
    m.iter()
        .filter(|(_, p)| **p != Personal::default())
        .take(MAX)
        .map(|(id, p)| {
            format!(
                "{id} {} {} {}\n",
                p.volume,
                u8::from(p.muted),
                u8::from(p.video_off)
            )
        })
        .collect()
}

fn load() -> BTreeMap<u32, Personal> {
    path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| parse(&t))
        .unwrap_or_default()
}

/// The remembered settings of `device` (defaults when unknown).
pub fn get(device: u32) -> Personal {
    load().get(&device).copied().unwrap_or_default()
}

/// Remembers `p` for `device` (defaults = forgotten).
pub fn set(device: u32, p: Personal) {
    let Some(path) = path() else { return };
    let mut m = load();
    if p == Personal::default() {
        m.remove(&device);
    } else {
        m.insert(device, p);
    }
    if let Err(e) = archdesk_config::write_atomic(&path, format(&m).as_bytes()) {
        tracing::warn!(error = %e, "call people not saved");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn personal_settings_round_trip_and_reset() {
        let dir = std::env::temp_dir().join(format!("archdesk-people-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        init(&dir);
        assert_eq!(get(776_764_714), Personal::default());
        let p = Personal {
            volume: 180,
            muted: true,
            video_off: true,
        };
        set(776_764_714, p);
        set(
            492_496_666,
            Personal {
                volume: 40,
                ..Personal::default()
            },
        );
        assert_eq!(get(776_764_714), p, "remembered across calls");
        assert_eq!(get(492_496_666).volume, 40);
        set(776_764_714, Personal::default()); // Reset
        assert_eq!(get(776_764_714), Personal::default());
        assert!(
            !std::fs::read_to_string(dir.join(FILE))
                .unwrap()
                .contains("123456782")
        );
        // Garbage lines are ignored, volumes are capped.
        let m = parse("x\n1 999 1 0\n2 50\n");
        assert_eq!(m.len(), 1);
        assert_eq!(m[&1].volume, 200);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
