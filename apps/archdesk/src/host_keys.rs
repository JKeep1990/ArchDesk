//! Controller side: pinned identity (Noise static) keys of the PCs this
//! device connected to (security review H2). One entry per contact ID in
//! `KnownHosts.txt` (`<id> <hex key>` per line) next to the config: pinned after the first session in
//! which the host proved the password; a changed key stops the session and
//! shows a warning (never accepted silently); key-only logins require a pin.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use archdesk_proto::DeviceId;

pub const FILE: &str = "KnownHosts.txt";

static DIR: OnceLock<PathBuf> = OnceLock::new();
static LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Default, Clone, PartialEq)]
pub struct KnownHosts {
    /// Device ID (string) -> host key (hex, 32 bytes).
    pub hosts: BTreeMap<String, String>,
    /// IDs whose PC presented a different key (`<id> <hex> changed`).
    pub changed: std::collections::BTreeSet<String>,
}

impl KnownHosts {
    pub fn load(path: &Path) -> KnownHosts {
        let text = std::fs::read_to_string(path).unwrap_or_default();
        let mut k = KnownHosts::default();
        for l in text.lines() {
            let mut it = l.split_whitespace();
            let (Some(id), Some(key)) = (it.next(), it.next()) else {
                continue;
            };
            if it.next() == Some("changed") {
                k.changed.insert(id.to_owned());
            }
            k.hosts.insert(id.to_owned(), key.to_owned());
        }
        k
    }

    pub fn save(&self, path: &Path) {
        let text: String = self
            .hosts
            .iter()
            .map(|(id, k)| {
                if self.changed.contains(id) {
                    format!("{id} {k} changed\n")
                } else {
                    format!("{id} {k}\n")
                }
            })
            .collect();
        if let Err(e) = archdesk_config::write_atomic(path, text.as_bytes()) {
            tracing::warn!(error = %e, "saving known host keys failed");
        }
    }

    pub fn get(&self, id: u32) -> Vec<u8> {
        self.hosts
            .get(&id.to_string())
            .and_then(|h| hex_decode(h))
            .unwrap_or_default()
    }

    pub fn set(&mut self, id: u32, key: &[u8]) {
        self.hosts.insert(id.to_string(), hex_encode(key));
    }

    pub fn forget(&mut self, id: u32) -> bool {
        self.changed.remove(&id.to_string());
        self.hosts.remove(&id.to_string()).is_some()
    }
}

fn hex_encode(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if s.len() != 64 || !s.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

/// Sets the data directory (once, at start-up).
pub fn init(dir: &Path) {
    let _ = DIR.set(dir.to_path_buf());
}

fn path() -> Option<PathBuf> {
    DIR.get().map(|d| d.join(FILE))
}

/// The pinned key of `id` (empty = none yet).
pub fn pinned(id: DeviceId) -> Vec<u8> {
    let Some(p) = path() else { return Vec::new() };
    let _g = LOCK.lock();
    KnownHosts::load(&p).get(id.get())
}

/// What the controller knows about a contact's identity key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostState {
    /// Key pinned: connecting without a password is possible.
    Known,
    /// Never connected with the password: the first connection needs it.
    NeedsPassword,
    /// The PC presented another key than the pinned one (warning).
    KeyChanged,
}

/// State of `id` (address book badges, connect pre-check).
pub fn state(id: DeviceId) -> HostState {
    let Some(p) = path() else {
        return HostState::NeedsPassword;
    };
    let _g = LOCK.lock();
    let k = KnownHosts::load(&p);
    if k.changed.contains(&id.get().to_string()) {
        HostState::KeyChanged
    } else if k.get(id.get()).is_empty() {
        HostState::NeedsPassword
    } else {
        HostState::Known
    }
}

/// The PC of `id` presented a different key (kept until forgotten).
pub fn mark_changed(id: DeviceId) {
    let Some(p) = path() else { return };
    let _g = LOCK.lock();
    let mut k = KnownHosts::load(&p);
    if k.changed.insert(id.get().to_string()) {
        k.save(&p);
    }
}

/// Pins `key` for `id` (first password-proven session).
pub fn learn(id: DeviceId, key: &[u8]) {
    let Some(p) = path() else { return };
    let _g = LOCK.lock();
    let mut k = KnownHosts::load(&p);
    if k.get(id.get()).is_empty() {
        k.set(id.get(), key);
        k.save(&p);
        tracing::info!(peer = %id, "pinned the host's identity key");
    }
}

/// Forgets the pin of `id` (the user confirmed a legitimate key change;
/// the next connection must prove the password again).
pub fn forget(id: DeviceId) {
    let Some(p) = path() else { return };
    let _g = LOCK.lock();
    let mut k = KnownHosts::load(&p);
    if k.forget(id.get()) {
        k.save(&p);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pins_roundtrip_and_reject_garbage() {
        let dir = std::env::temp_dir().join(format!("archdesk-kh-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let p = dir.join(FILE);
        let mut k = KnownHosts::default();
        k.set(123_456_782, &[7u8; 32]);
        k.save(&p);
        assert_eq!(KnownHosts::load(&p).get(123_456_782), vec![7u8; 32]);
        std::fs::write(&p, "123456782 zz\n").unwrap();
        assert!(
            KnownHosts::load(&p).get(123_456_782).is_empty(),
            "bad hex = no pin"
        );
        let mut k = KnownHosts::load(&p);
        assert!(k.forget(123_456_782));
        // The "changed" flag survives a reload and is cleared by forgetting.
        k.set(5, &[1u8; 32]);
        k.changed.insert("5".into());
        k.save(&p);
        let mut k = KnownHosts::load(&p);
        assert!(k.changed.contains("5") && k.get(5) == vec![1u8; 32]);
        k.forget(5);
        assert!(k.changed.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
