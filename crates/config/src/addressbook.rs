//! Local address book of frequently used IDs (`AddressBook.toml`).
//!
//! Product decision: no accounts — the device ID is enough — but users need
//! a list of known IDs with names and notes. It lives next to the config
//! (portable) and is designed so that a later server sync (ARCHITECTURE §7
//! "адресная книга ... синхронизация через сервер, E2E-шифрованная") needs no
//! format change:
//!
//! * every entry has a random 128-bit `uid` that is stable across devices
//!   (the sync key; the device ID itself may legitimately change, e.g. after
//!   reinstall);
//! * every change bumps `updated_ms`; deletions leave a tombstone
//!   (`deleted = true`) instead of removing the row;
//! * [`AddressBook::merge`] is a deterministic, commutative last-writer-wins
//!   merge per `uid`, which is exactly what a sync endpoint will apply.
//!
//! Example file:
//! ```toml
//! schema = 1
//!
//! [[entry]]
//! uid = "3f0c6b5e9a1d4c7b8e2f0a1b2c3d4e5f"
//! device_id = "123 456 782"
//! name = "Office PC"
//! notes = "2nd floor, ask Anna before connecting"
//! favorite = true
//! created_ms = 1760000000000
//! updated_ms = 1760000000000
//! ```

use std::path::Path;

use archdesk_proto::DeviceId;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub const SCHEMA_VERSION: u32 = 1;
pub const MAX_ENTRIES: usize = 10_000;
pub const MAX_NAME_CHARS: usize = 128;
pub const MAX_NOTES_CHARS: usize = 4096;

fn ser_id<S: Serializer>(id: &DeviceId, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&id.to_string())
}

fn de_id<'de, D: Deserializer<'de>>(d: D) -> Result<DeviceId, D::Error> {
    let s = String::deserialize(d)?;
    s.parse().map_err(serde::de::Error::custom)
}

fn is_false(b: &bool) -> bool {
    !*b
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Stable random identifier of this entry (32 lowercase hex chars).
    pub uid: String,
    #[serde(serialize_with = "ser_id", deserialize_with = "de_id")]
    pub device_id: DeviceId,
    pub name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub notes: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub favorite: bool,
    pub created_ms: u64,
    pub updated_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_connected_ms: Option<u64>,
    /// Tombstone: kept so that a deletion propagates through sync.
    #[serde(default, skip_serializing_if = "is_false")]
    pub deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AddressBook {
    pub schema: u32,
    #[serde(default, rename = "entry")]
    pub entries: Vec<Entry>,
}

impl Default for AddressBook {
    fn default() -> Self {
        AddressBook {
            schema: SCHEMA_VERSION,
            entries: Vec::new(),
        }
    }
}

#[derive(Debug, PartialEq)]
pub enum BookError {
    Io(String),
    Parse(String),
    UnsupportedSchema(u32),
    Duplicate { uid: String },
    NotFound,
    TooMany,
    InvalidField(&'static str),
}

impl std::fmt::Display for BookError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BookError::Io(e) => write!(f, "address book I/O error: {e}"),
            BookError::Parse(e) => write!(f, "address book parse error: {e}"),
            BookError::UnsupportedSchema(v) => {
                write!(f, "address book schema {v} is newer than this client")
            }
            BookError::Duplicate { uid } => write!(f, "ID already in the address book ({uid})"),
            BookError::NotFound => f.write_str("entry not found"),
            BookError::TooMany => write!(f, "address book is limited to {MAX_ENTRIES} entries"),
            BookError::InvalidField(what) => write!(f, "invalid {what}"),
        }
    }
}

impl std::error::Error for BookError {}

/// Fields a user can edit.
#[derive(Debug, Clone, Default)]
pub struct EntryEdit {
    pub name: Option<String>,
    pub notes: Option<String>,
    pub favorite: Option<bool>,
    pub device_id: Option<DeviceId>,
}

fn new_uid() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("OS random generator unavailable");
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn clean_name(name: &str) -> Result<String, BookError> {
    let n: String = name.trim().chars().filter(|c| !c.is_control()).collect();
    if n.chars().count() > MAX_NAME_CHARS {
        return Err(BookError::InvalidField("name (too long)"));
    }
    Ok(n)
}

fn clean_notes(notes: &str) -> Result<String, BookError> {
    if notes.chars().count() > MAX_NOTES_CHARS {
        return Err(BookError::InvalidField("notes (too long)"));
    }
    Ok(notes
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect())
}

/// Total order used to pick the winner of two versions of the same uid:
/// newer `updated_ms` wins; on a tie a tombstone wins; then the
/// lexicographically larger serialized content (deterministic on every replica).
fn newer<'a>(a: &'a Entry, b: &'a Entry) -> &'a Entry {
    use std::cmp::Ordering::*;
    match a.updated_ms.cmp(&b.updated_ms) {
        Greater => a,
        Less => b,
        Equal => match a.deleted.cmp(&b.deleted) {
            Greater => a,
            Less => b,
            Equal => {
                let ka = (
                    &a.name,
                    &a.notes,
                    a.favorite,
                    a.device_id,
                    a.last_connected_ms,
                );
                let kb = (
                    &b.name,
                    &b.notes,
                    b.favorite,
                    b.device_id,
                    b.last_connected_ms,
                );
                if ka >= kb { a } else { b }
            }
        },
    }
}

impl AddressBook {
    /// Loads the book; a missing file is an empty book.
    pub fn load(path: &Path) -> Result<Self, BookError> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(BookError::Io(e.to_string())),
        };
        Self::from_toml(&text)
    }

    pub fn from_toml(text: &str) -> Result<Self, BookError> {
        let book: AddressBook =
            toml::from_str(text).map_err(|e| BookError::Parse(e.to_string()))?;
        if book.schema > SCHEMA_VERSION {
            return Err(BookError::UnsupportedSchema(book.schema));
        }
        if book.entries.len() > MAX_ENTRIES {
            return Err(BookError::TooMany);
        }
        Ok(book)
    }

    pub fn to_toml(&self) -> String {
        toml::to_string_pretty(self).unwrap_or_default()
    }

    /// Atomic save (temp file + rename).
    pub fn save(&self, path: &Path) -> Result<(), BookError> {
        crate::write_atomic(path, self.to_toml().as_bytes())
            .map_err(|e| BookError::Io(e.to_string()))
    }

    /// Live (non-deleted) entries: favorites first, then by name (case-insensitive).
    pub fn list(&self) -> Vec<&Entry> {
        let mut v: Vec<&Entry> = self.entries.iter().filter(|e| !e.deleted).collect();
        v.sort_by(|a, b| {
            b.favorite
                .cmp(&a.favorite)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                .then_with(|| a.device_id.cmp(&b.device_id))
        });
        v
    }

    /// Recently used entries, most recent first.
    pub fn recent(&self, limit: usize) -> Vec<&Entry> {
        let mut v: Vec<&Entry> = self
            .entries
            .iter()
            .filter(|e| !e.deleted && e.last_connected_ms.is_some())
            .collect();
        v.sort_by_key(|e| std::cmp::Reverse(e.last_connected_ms));
        v.truncate(limit);
        v
    }

    pub fn find_by_device(&self, id: DeviceId) -> Option<&Entry> {
        self.entries
            .iter()
            .find(|e| !e.deleted && e.device_id == id)
    }

    pub fn get(&self, uid: &str) -> Option<&Entry> {
        self.entries.iter().find(|e| !e.deleted && e.uid == uid)
    }

    /// Adds a new entry; the same device ID may be listed only once.
    pub fn add(
        &mut self,
        device_id: DeviceId,
        name: &str,
        notes: &str,
        now_ms: u64,
    ) -> Result<String, BookError> {
        if let Some(e) = self.find_by_device(device_id) {
            return Err(BookError::Duplicate { uid: e.uid.clone() });
        }
        if self.entries.len() >= MAX_ENTRIES {
            return Err(BookError::TooMany);
        }
        let uid = new_uid();
        self.entries.push(Entry {
            uid: uid.clone(),
            device_id,
            name: clean_name(name)?,
            notes: clean_notes(notes)?,
            favorite: false,
            created_ms: now_ms,
            updated_ms: now_ms,
            last_connected_ms: None,
            deleted: false,
        });
        Ok(uid)
    }

    fn live_mut(&mut self, uid: &str) -> Result<&mut Entry, BookError> {
        self.entries
            .iter_mut()
            .find(|e| !e.deleted && e.uid == uid)
            .ok_or(BookError::NotFound)
    }

    pub fn edit(&mut self, uid: &str, edit: EntryEdit, now_ms: u64) -> Result<(), BookError> {
        if let Some(id) = edit.device_id
            && let Some(other) = self.find_by_device(id)
            && other.uid != uid
        {
            return Err(BookError::Duplicate {
                uid: other.uid.clone(),
            });
        }
        let name = edit.name.as_deref().map(clean_name).transpose()?;
        let notes = edit.notes.as_deref().map(clean_notes).transpose()?;
        let e = self.live_mut(uid)?;
        if let Some(n) = name {
            e.name = n;
        }
        if let Some(n) = notes {
            e.notes = n;
        }
        if let Some(f) = edit.favorite {
            e.favorite = f;
        }
        if let Some(id) = edit.device_id {
            e.device_id = id;
        }
        e.updated_ms = now_ms.max(e.updated_ms + 1);
        Ok(())
    }

    /// Records a successful connection (does not count as a user edit for
    /// conflict purposes beyond bumping `updated_ms`).
    pub fn touch_connected(&mut self, device_id: DeviceId, now_ms: u64) -> bool {
        match self
            .entries
            .iter_mut()
            .find(|e| !e.deleted && e.device_id == device_id)
        {
            Some(e) => {
                e.last_connected_ms = Some(now_ms);
                e.updated_ms = now_ms.max(e.updated_ms + 1);
                true
            }
            None => false,
        }
    }

    /// Deletes an entry, leaving a tombstone (personal fields are wiped).
    pub fn remove(&mut self, uid: &str, now_ms: u64) -> Result<(), BookError> {
        let e = self.live_mut(uid)?;
        e.deleted = true;
        e.name.clear();
        e.notes.clear();
        e.favorite = false;
        e.last_connected_ms = None;
        e.updated_ms = now_ms.max(e.updated_ms + 1);
        Ok(())
    }

    /// Drops tombstones older than `cutoff_ms` (after all replicas have synced).
    pub fn purge_tombstones(&mut self, cutoff_ms: u64) {
        self.entries
            .retain(|e| !(e.deleted && e.updated_ms < cutoff_ms));
    }

    /// Last-writer-wins merge per `uid` (commutative, idempotent).
    pub fn merge(&mut self, other: &AddressBook) {
        for theirs in &other.entries {
            match self.entries.iter_mut().find(|e| e.uid == theirs.uid) {
                Some(mine) => {
                    let winner = newer(mine, theirs).clone();
                    *mine = winner;
                }
                None => self.entries.push(theirs.clone()),
            }
        }
        self.entries.sort_by(|a, b| a.uid.cmp(&b.uid));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(p: u32) -> DeviceId {
        DeviceId::from_payload(p).unwrap()
    }

    #[test]
    fn add_list_edit_remove() {
        let mut b = AddressBook::default();
        let u1 = b.add(id(11_111_111), "  Zeta PC ", "", 1000).unwrap();
        let u2 = b
            .add(id(22_222_222), "alpha", "notes\nline2", 1000)
            .unwrap();
        assert_eq!(u1.len(), 32);
        assert_ne!(u1, u2);
        assert_eq!(
            b.add(id(11_111_111), "dup", "", 1001),
            Err(BookError::Duplicate { uid: u1.clone() })
        );
        let names: Vec<_> = b.list().iter().map(|e| e.name.clone()).collect();
        assert_eq!(names, ["alpha", "Zeta PC"]);

        b.edit(
            &u1,
            EntryEdit {
                favorite: Some(true),
                ..Default::default()
            },
            2000,
        )
        .unwrap();
        assert_eq!(b.list()[0].uid, u1, "favorites first");

        assert!(b.touch_connected(id(22_222_222), 3000));
        assert_eq!(b.recent(5)[0].uid, u2);

        b.remove(&u2, 4000).unwrap();
        assert_eq!(b.list().len(), 1);
        assert!(b.find_by_device(id(22_222_222)).is_none());
        let tomb = b.entries.iter().find(|e| e.uid == u2).unwrap();
        assert!(tomb.deleted && tomb.name.is_empty() && tomb.notes.is_empty());
        // The ID can be added again after deletion (new uid).
        assert!(b.add(id(22_222_222), "again", "", 5000).is_ok());
        b.purge_tombstones(4001);
        assert!(b.entries.iter().all(|e| !e.deleted));
    }

    #[test]
    fn validation() {
        let mut b = AddressBook::default();
        let long = "x".repeat(MAX_NAME_CHARS + 1);
        assert!(matches!(
            b.add(id(1), &long, "", 0),
            Err(BookError::InvalidField(_))
        ));
        let u = b.add(id(1), "a\u{0007}b", "", 0).unwrap();
        assert_eq!(b.get(&u).unwrap().name, "ab");
        assert_eq!(
            b.edit("nope", EntryEdit::default(), 1),
            Err(BookError::NotFound)
        );
    }

    #[test]
    fn toml_roundtrip_and_schema_guard() {
        let mut b = AddressBook::default();
        let u = b
            .add(id(12_345_678), "Office", "2nd floor", 1_760_000_000_000)
            .unwrap();
        let text = b.to_toml();
        assert!(text.contains("device_id = \"123 456 78"));
        assert!(text.contains("[[entry]]"));
        let back = AddressBook::from_toml(&text).unwrap();
        assert_eq!(back, b);
        assert_eq!(back.get(&u).unwrap().notes, "2nd floor");

        let future = text.replace("schema = 1", "schema = 99");
        assert_eq!(
            AddressBook::from_toml(&future),
            Err(BookError::UnsupportedSchema(99))
        );
        let typo = text.replace("123 456 78", "123 456 77");
        assert!(matches!(
            AddressBook::from_toml(&typo),
            Err(BookError::Parse(_))
        ));
    }

    #[test]
    fn save_load_file() {
        let dir = std::env::temp_dir().join(format!("archdesk-ab-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("AddressBook.toml");
        assert_eq!(AddressBook::load(&path).unwrap(), AddressBook::default());
        let mut b = AddressBook::default();
        b.add(id(5), "five", "", 1).unwrap();
        b.save(&path).unwrap();
        assert_eq!(AddressBook::load(&path).unwrap(), b);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_is_lww_commutative_and_idempotent() {
        let mut base = AddressBook::default();
        let u = base.add(id(7), "seven", "", 100).unwrap();

        let mut a = base.clone();
        let mut b = base.clone();
        a.edit(
            &u,
            EntryEdit {
                name: Some("A-name".into()),
                ..Default::default()
            },
            200,
        )
        .unwrap();
        b.edit(
            &u,
            EntryEdit {
                notes: Some("B-notes".into()),
                ..Default::default()
            },
            300,
        )
        .unwrap();
        let ub = b.add(id(8), "eight", "", 300).unwrap();

        let mut ab = a.clone();
        ab.merge(&b);
        let mut ba = b.clone();
        ba.merge(&a);
        assert_eq!(ab, ba, "commutative");
        assert_eq!(ab.get(&u).unwrap().notes, "B-notes", "newer write wins");
        assert!(ab.get(&ub).is_some());
        let snapshot = ab.clone();
        ab.merge(&snapshot);
        assert_eq!(ab, snapshot, "idempotent");

        // A deletion with the same timestamp beats an edit.
        let mut del = base.clone();
        del.remove(&u, 500).unwrap();
        let mut ed = base.clone();
        ed.edit(
            &u,
            EntryEdit {
                name: Some("x".into()),
                ..Default::default()
            },
            500,
        )
        .unwrap();
        let mut m1 = del.clone();
        m1.merge(&ed);
        let mut m2 = ed.clone();
        m2.merge(&del);
        assert_eq!(m1, m2);
        assert!(m1.get(&u).is_none());
    }
}
