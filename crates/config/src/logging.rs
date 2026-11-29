//! `tracing` initialisation with a size-rotated log file
//! (ARCHITECTURE §8: local log rotation, <= 5 MB). One backup is kept
//! (`ArchDesk.log.1`), so the on-disk footprint is bounded by `2 * max`.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::fmt::MakeWriter;

/// A log file that is rotated when it would exceed `max_bytes`.
pub struct RotatingFile {
    inner: Mutex<Inner>,
}

struct Inner {
    path: PathBuf,
    file: Option<File>,
    size: u64,
    max: u64,
}

impl RotatingFile {
    pub fn open(path: &Path, max_bytes: u64) -> io::Result<Self> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        let size = file.metadata()?.len();
        Ok(RotatingFile {
            inner: Mutex::new(Inner {
                path: path.to_path_buf(),
                file: Some(file),
                size,
                max: max_bytes.max(4096),
            }),
        })
    }

    /// Path of the rotated backup file.
    pub fn backup_path(path: &Path) -> PathBuf {
        let mut s = path.as_os_str().to_owned();
        s.push(".1");
        PathBuf::from(s)
    }

    pub fn write_record(&self, buf: &[u8]) -> io::Result<()> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.size > 0 && g.size + buf.len() as u64 > g.max {
            g.file = None; // close before rename (required on Windows)
            let backup = Self::backup_path(&g.path);
            let _ = std::fs::rename(&g.path, &backup);
            g.file = Some(
                OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&g.path)?,
            );
            g.size = 0;
        }
        if let Some(f) = g.file.as_mut() {
            f.write_all(buf)?;
            g.size += buf.len() as u64;
        }
        Ok(())
    }
}

#[derive(Clone)]
struct Sink {
    file: Option<Arc<RotatingFile>>,
    stderr: bool,
}

/// Per-event writer handed to `tracing_subscriber::fmt`.
pub struct SinkWriter<'a>(&'a Sink);

impl Write for SinkWriter<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some(f) = &self.0.file {
            let _ = f.write_record(buf);
        }
        if self.0.stderr {
            let _ = io::stderr().write_all(buf);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for Sink {
    type Writer = SinkWriter<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        SinkWriter(self)
    }
}

/// Parses a level name; unknown names fall back to `info`.
pub fn parse_level(level: &str) -> LevelFilter {
    match level.trim().to_ascii_lowercase().as_str() {
        "off" => LevelFilter::OFF,
        "error" => LevelFilter::ERROR,
        "warn" | "warning" => LevelFilter::WARN,
        "debug" => LevelFilter::DEBUG,
        "trace" => LevelFilter::TRACE,
        _ => LevelFilter::INFO,
    }
}

/// Installs the global subscriber. `file` = (path, max bytes). Returns an
/// error string if a subscriber is already installed or the file cannot be opened
/// (in which case logging still goes to stderr if requested).
pub fn init(level: &str, file: Option<(&Path, u64)>, stderr: bool) -> Result<(), String> {
    let mut err = None;
    let file = match file {
        Some((p, max)) => match RotatingFile::open(p, max) {
            Ok(f) => Some(Arc::new(f)),
            Err(e) => {
                err = Some(format!("cannot open log file {}: {e}", p.display()));
                None
            }
        },
        None => None,
    };
    tracing_subscriber::fmt()
        .with_max_level(parse_level(level))
        .with_target(true)
        .with_writer(Sink { file, stderr })
        .try_init()
        .map_err(|e| e.to_string())?;
    match err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_and_bounds_size() {
        let dir = std::env::temp_dir().join(format!("archdesk-log-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("t.log");
        let f = RotatingFile::open(&path, 4096).unwrap();
        let line = [b'x'; 100];
        for _ in 0..200 {
            f.write_record(&line).unwrap();
        }
        let main = std::fs::metadata(&path).unwrap().len();
        let backup = std::fs::metadata(RotatingFile::backup_path(&path))
            .unwrap()
            .len();
        assert!(main <= 4096, "main {main}");
        assert!(backup <= 4096 && backup > 0, "backup {backup}");
        drop(f);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn level_parsing() {
        assert_eq!(parse_level("DEBUG"), LevelFilter::DEBUG);
        assert_eq!(parse_level("warning"), LevelFilter::WARN);
        assert_eq!(parse_level("nonsense"), LevelFilter::INFO);
    }
}
