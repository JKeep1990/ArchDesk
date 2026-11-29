//! Data directory resolution (ARCHITECTURE §1.1 `config`, §7 "Конфиг").
//!
//! Order:
//! 1. `--config <file>`: the directory of that file.
//! 2. Portable: the directory of the executable, if it is writable.
//! 3. `%APPDATA%\ArchDesk` (Linux/dev: `$XDG_CONFIG_HOME/archdesk` or `~/.config/archdesk`).
//!
//! Service mode (`%ProgramData%\ArchDesk`, ACL SYSTEM+Administrators) is added in M5.

use std::io;
use std::path::{Path, PathBuf};

pub const CONFIG_FILE: &str = "ArchDesk.toml";
pub const ADDRESS_BOOK_FILE: &str = "AddressBook.toml";
pub const LOG_FILE: &str = "ArchDesk.log";

/// Why this data directory was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataDirKind {
    /// Given explicitly via `--config`.
    Explicit,
    /// Next to the executable.
    Portable,
    /// Per-user profile directory.
    UserProfile,
}

/// Resolved location of all client files.
#[derive(Debug, Clone)]
pub struct DataDir {
    pub dir: PathBuf,
    pub kind: DataDirKind,
    /// Full path of the config file (may differ from `dir/ArchDesk.toml` with `--config`).
    pub config_file: PathBuf,
}

impl DataDir {
    pub fn address_book(&self) -> PathBuf {
        self.dir.join(ADDRESS_BOOK_FILE)
    }

    pub fn log_file(&self) -> PathBuf {
        self.dir.join(LOG_FILE)
    }
}

/// Returns true if files can be created in `dir`.
pub fn is_writable_dir(dir: &Path) -> bool {
    let probe = dir.join(format!(".archdesk-probe-{}", std::process::id()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(f) => {
            drop(f);
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

/// Per-user fallback directory.
pub fn user_profile_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        std::env::var_os("APPDATA").map(|p| PathBuf::from(p).join("ArchDesk"))
    } else if let Some(x) = std::env::var_os("XDG_CONFIG_HOME") {
        Some(PathBuf::from(x).join("archdesk"))
    } else {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config").join("archdesk"))
    }
}

/// Resolves the data directory. `exe_dir` is normally the directory of `std::env::current_exe()`.
pub fn resolve(explicit_config: Option<&Path>, exe_dir: Option<&Path>) -> io::Result<DataDir> {
    if let Some(cfg) = explicit_config {
        let dir = cfg
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."));
        std::fs::create_dir_all(&dir)?;
        return Ok(DataDir {
            dir,
            kind: DataDirKind::Explicit,
            config_file: cfg.to_path_buf(),
        });
    }
    if let Some(exe_dir) = exe_dir
        && is_writable_dir(exe_dir)
    {
        return Ok(DataDir {
            dir: exe_dir.to_path_buf(),
            kind: DataDirKind::Portable,
            config_file: exe_dir.join(CONFIG_FILE),
        });
    }
    let dir = user_profile_dir().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "no writable directory next to the exe and no user profile directory",
        )
    })?;
    std::fs::create_dir_all(&dir)?;
    Ok(DataDir {
        config_file: dir.join(CONFIG_FILE),
        dir,
        kind: DataDirKind::UserProfile,
    })
}

/// Directory of the running executable.
pub fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("archdesk-paths-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn portable_when_exe_dir_writable() {
        let d = tmp("portable");
        let r = resolve(None, Some(&d)).unwrap();
        assert_eq!(r.kind, DataDirKind::Portable);
        assert_eq!(r.config_file, d.join(CONFIG_FILE));
        assert_eq!(r.address_book(), d.join(ADDRESS_BOOK_FILE));
        // The probe file must not be left behind.
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn explicit_config_wins() {
        let d = tmp("explicit");
        let cfg = d.join("sub").join("my.toml");
        let r = resolve(Some(&cfg), Some(&d)).unwrap();
        assert_eq!(r.kind, DataDirKind::Explicit);
        assert_eq!(r.dir, d.join("sub"));
        assert!(r.dir.is_dir());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn non_writable_or_missing_dir_is_detected() {
        // (Not calling `resolve` here: the fallback would create a real
        // directory in the user's profile.)
        let d = tmp("missing").join("does-not-exist");
        assert!(!is_writable_dir(&d));
        if cfg!(windows) {
            assert!(user_profile_dir().unwrap().ends_with("ArchDesk"));
        }
    }
}
