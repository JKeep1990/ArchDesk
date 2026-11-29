//! Local, short call history (`CallHistory.txt` next to the config): the
//! last 20 calls as `start_ms|duration_s|participants|names`.

use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Instant;

const FILE: &str = "CallHistory.txt";
pub const KEEP: usize = 20;

static DIR: Mutex<Option<PathBuf>> = Mutex::new(None);
static BASE: Mutex<Option<Instant>> = Mutex::new(None);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub start_ms: u64,
    pub duration_s: u64,
    pub count: u32,
    pub names: String,
}

pub fn init(dir: &std::path::Path) {
    if let Ok(mut d) = DIR.lock() {
        *d = Some(dir.to_path_buf());
    }
}

/// Monotonic milliseconds (jitter buffer arrival clock).
pub fn mono_ms(t: Instant) -> u64 {
    let base = *BASE
        .lock()
        .map(|mut b| *b.get_or_insert(t))
        .as_ref()
        .unwrap_or(&t);
    t.saturating_duration_since(base).as_millis() as u64
}

pub fn parse(text: &str) -> Vec<Entry> {
    text.lines()
        .filter_map(|l| {
            let mut f = l.splitn(4, '|');
            Some(Entry {
                start_ms: f.next()?.parse().ok()?,
                duration_s: f.next()?.parse().ok()?,
                count: f.next()?.parse().ok()?,
                names: f.next().unwrap_or("").replace(['\r', '\n'], " "),
            })
        })
        .collect()
}

pub fn format(entries: &[Entry]) -> String {
    entries
        .iter()
        .map(|e| {
            format!(
                "{}|{}|{}|{}\n",
                e.start_ms,
                e.duration_s,
                e.count,
                e.names.replace(['|', '\r', '\n'], " ")
            )
        })
        .collect()
}

fn path() -> Option<PathBuf> {
    DIR.lock().ok()?.as_ref().map(|d| d.join(FILE))
}

/// Newest first.
pub fn load() -> Vec<Entry> {
    path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| parse(&t))
        .unwrap_or_default()
}

/// Adds a finished call (newest first, at most [`KEEP`]).
pub fn add(e: Entry) {
    let Some(p) = path() else { return };
    let mut v = load();
    v.insert(0, e);
    v.truncate(KEEP);
    let _ = archdesk_config::write_atomic(&p, format(&v).as_bytes());
}

/// Records the call of `snap` when it was joined.
pub fn record(snap: &crate::call::Snapshot) {
    let Some(since) = snap.since.filter(|_| snap.joined) else {
        return;
    };
    let dur = since.elapsed().as_secs();
    let names: Vec<String> = snap
        .tiles
        .iter()
        .map(|t| {
            if t.name.is_empty() {
                t.device_id.to_string()
            } else {
                t.name.clone()
            }
        })
        .collect();
    add(Entry {
        start_ms: archdesk_config::now_ms().saturating_sub(dur * 1000),
        duration_s: dur,
        count: snap.tiles.len() as u32 + 1,
        names: names.join(", "),
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_and_sanitising() {
        let e = vec![
            Entry {
                start_ms: 5,
                duration_s: 61,
                count: 3,
                names: "Anna | Bob\nX".into(),
            },
            Entry {
                start_ms: 1,
                duration_s: 0,
                count: 2,
                names: String::new(),
            },
        ];
        let back = parse(&format(&e));
        assert_eq!(back.len(), 2);
        assert_eq!(back[0].names, "Anna   Bob X");
        assert_eq!(back[1], e[1]);
        assert!(parse("garbage\n1|2").is_empty());
    }
}
