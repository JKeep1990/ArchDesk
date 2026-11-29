//! Client-side persistent state that is not security-critical:
//!
//! * `paths`: where ArchDesk keeps its files (portable next to the exe,
//!   else `%APPDATA%\ArchDesk`).
//! * `config`: `ArchDesk.toml`.
//! * `logging`: `tracing` subscriber writing a size-rotated log file (<= 5 MB).
//! * `addressbook`: `AddressBook.toml`, the local list of frequently used IDs,
//!   designed for a later server sync (stable UIDs, timestamps, tombstones,
//!   last-writer-wins merge).
//!
//! Device keys and passwords are NOT stored here (DPAPI, crate `crypto`, M2).

#![forbid(unsafe_code)]

pub mod addressbook;
pub mod config;
pub mod logging;
pub mod paths;

/// Milliseconds since the Unix epoch (0 if the clock is before 1970).
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Writes `data` to `path` atomically (temp file in the same directory + rename),
/// so a crash never leaves a half-written config or address book.
pub fn write_atomic(path: &std::path::Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let dir = path.parent().unwrap_or_else(|| std::path::Path::new("."));
    std::fs::create_dir_all(dir)?;
    let file_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "data".into());
    let tmp = dir.join(format!(".{file_name}.{}.tmp", std::process::id()));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}
