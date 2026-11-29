//! Persistent device registry (ARCHITECTURE §6.3 `devices`).
//!
//! Deviation from the docs (SQLite/WAL): the server is cross-built for
//! `x86_64-unknown-linux-musl` on a machine without a C compiler, and every
//! SQLite build for Rust (`rusqlite` bundled, `libsqlite3-sys`) needs one.
//! We use `redb` instead: pure Rust, single file, ACID with crash-safe
//! commits, small and with a bounded page cache. Only the `devices` table
//! exists for now; `session_log`/`bans` arrive with M4/M6.

use std::path::Path;

use archdesk_proto::DeviceId;
use archdesk_proto::auth::KEY_LEN;
use redb::{Database, ReadableTable, ReadableTableMetadata, TableDefinition};

/// device_id -> encoded [`Device`].
const DEVICES: TableDefinition<u32, &[u8]> = TableDefinition::new("devices");
/// ed25519 public key -> device_id (UNIQUE index).
const BY_KEY: TableDefinition<&[u8], u32> = TableDefinition::new("devices_by_key");
/// Anti-abuse bans: key text (`hw:..`, `ip:..`, `net:../n`) -> encoded [`Ban`].
const BANS: TableDefinition<&str, &[u8]> = TableDefinition::new("bans");
/// Allowlisted keys -> note.
const ALLOW: TableDefinition<&str, &str> = TableDefinition::new("allowlist");
/// Small server facts (`last_start_unix`).
const META: TableDefinition<&str, u64> = TableDefinition::new("meta");

/// A persisted ban (anti-abuse).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ban {
    /// Unix seconds; 0 = until unbanned.
    pub until: u64,
    /// Bans of this key so far (the next automatic one lasts longer).
    pub strikes: u32,
    /// Set by the admin (`--admin-ban`), not by scoring.
    pub manual: bool,
    pub reason: String,
}

impl Ban {
    fn encode(&self) -> Vec<u8> {
        let r = self.reason.as_bytes();
        let r = &r[..r.len().min(128)];
        let mut b = Vec::with_capacity(14 + r.len());
        b.push(1);
        b.extend_from_slice(&self.until.to_le_bytes());
        b.extend_from_slice(&self.strikes.to_le_bytes());
        b.push(u8::from(self.manual));
        b.extend_from_slice(r);
        b
    }

    fn decode(b: &[u8]) -> Option<Ban> {
        if b.len() < 14 || b[0] != 1 {
            return None;
        }
        Some(Ban {
            until: u64::from_le_bytes(b[1..9].try_into().ok()?),
            strikes: u32::from_le_bytes(b[9..13].try_into().ok()?),
            manual: b[13] != 0,
            reason: String::from_utf8_lossy(&b[14..]).into_owned(),
        })
    }
}

/// `Device.flags`: the ID was given to another key by `--admin-rebind-id`
/// (its keys are zeroed; logins with any key fail).
pub const FLAG_RETIRED: u32 = 1;

/// Result of [`Store::rebind`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rebind {
    pub old_ed25519: [u8; KEY_LEN],
    pub old_x25519: [u8; KEY_LEN],
    /// The ID the new key was registered under before (retired with `force`).
    pub retired: Option<DeviceId>,
}

#[derive(Debug)]
pub enum RebindError {
    UnknownId,
    /// The new key already belongs to this other ID (`force` retires it).
    KeyTaken(DeviceId),
    Store(StoreError),
}

impl From<StoreError> for RebindError {
    fn from(e: StoreError) -> Self {
        RebindError::Store(e)
    }
}

impl std::fmt::Display for RebindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RebindError::UnknownId => write!(f, "unknown ID (never registered)"),
            RebindError::KeyTaken(id) => write!(
                f,
                "the new key is already registered as {id} (--force retires that ID)"
            ),
            RebindError::Store(e) => write!(f, "database: {e}"),
        }
    }
}

/// Page cache bound: the host is shared, the working set is tiny.
const CACHE_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub id: DeviceId,
    pub ed25519_pub: [u8; KEY_LEN],
    pub x25519_pub: [u8; KEY_LEN],
    pub created_at: u64,
    pub last_seen_at: u64,
    pub flags: u32,
    pub client_ver: String,
    /// 1.16 hardware hint (salted hash from the client; never a raw identifier).
    pub hw_hash: Option<[u8; KEY_LEN]>,
}

impl Device {
    /// Record version 1 (no hint) or 2 (hint after the fixed part).
    fn encode(&self) -> Vec<u8> {
        let ver = self.client_ver.as_bytes();
        let ver = &ver[..ver.len().min(64)];
        let mut b = Vec::with_capacity(3 * KEY_LEN + 21 + ver.len());
        b.push(if self.hw_hash.is_some() { 2 } else { 1 }); // record version
        b.extend_from_slice(&self.ed25519_pub);
        b.extend_from_slice(&self.x25519_pub);
        b.extend_from_slice(&self.created_at.to_le_bytes());
        b.extend_from_slice(&self.last_seen_at.to_le_bytes());
        b.extend_from_slice(&self.flags.to_le_bytes());
        if let Some(h) = &self.hw_hash {
            b.extend_from_slice(h);
        }
        b.extend_from_slice(ver);
        b
    }

    fn decode(id: u32, b: &[u8]) -> Option<Device> {
        const FIXED: usize = 1 + 2 * KEY_LEN + 20;
        let v = *b.first()?;
        let fixed = match v {
            1 => FIXED,
            2 => FIXED + KEY_LEN,
            _ => return None,
        };
        if b.len() < fixed {
            return None;
        }
        let k =
            |o: usize| -> [u8; KEY_LEN] { b[o..o + KEY_LEN].try_into().unwrap_or([0; KEY_LEN]) };
        let u64_at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap_or([0; 8]));
        let o = 1 + 2 * KEY_LEN;
        Some(Device {
            id: DeviceId::from_u32(id).ok()?,
            ed25519_pub: k(1),
            x25519_pub: k(1 + KEY_LEN),
            created_at: u64_at(o),
            last_seen_at: u64_at(o + 8),
            flags: u32::from_le_bytes(b[o + 16..o + 20].try_into().unwrap_or([0; 4])),
            hw_hash: (v == 2).then(|| k(FIXED)),
            client_ver: String::from_utf8_lossy(&b[fixed..]).into_owned(),
        })
    }
}

/// Boxed `redb` error (keeps `Result`s small).
#[derive(Debug)]
pub struct StoreError(Box<redb::Error>);

impl<E: Into<redb::Error>> From<E> for StoreError {
    fn from(e: E) -> Self {
        StoreError(Box::new(e.into()))
    }
}

impl StoreError {
    /// Another process (the running server) holds the database lock.
    pub fn is_locked(&self) -> bool {
        matches!(*self.0, redb::Error::DatabaseAlreadyOpen)
    }
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

pub struct Store {
    db: Database,
}

impl Store {
    /// Opens (or creates) the database file; the parent directory is created if missing.
    pub fn open(path: &Path) -> Result<Store, StoreError> {
        if let Some(dir) = path.parent()
            && !dir.as_os_str().is_empty()
        {
            std::fs::create_dir_all(dir).map_err(redb::Error::Io)?;
        }
        let db = Database::builder()
            .set_cache_size(CACHE_BYTES)
            .create(path)?;
        let txn = db.begin_write()?;
        txn.open_table(DEVICES)?;
        txn.open_table(BY_KEY)?;
        txn.open_table(BANS)?;
        txn.open_table(ALLOW)?;
        txn.open_table(META)?;
        txn.commit()?;
        Ok(Store { db })
    }

    // ---- anti-abuse persistence (bans, allowlist, meta) ----

    pub fn put_ban(&self, key: &str, ban: &Ban) -> Result<(), StoreError> {
        let txn = self.db.begin_write()?;
        txn.open_table(BANS)?.insert(key, ban.encode().as_slice())?;
        txn.commit()?;
        Ok(())
    }

    /// Removes a ban; `true` when there was one.
    pub fn del_ban(&self, key: &str) -> Result<bool, StoreError> {
        let txn = self.db.begin_write()?;
        let had = txn.open_table(BANS)?.remove(key)?.is_some();
        txn.commit()?;
        Ok(had)
    }

    pub fn list_bans(&self) -> Result<Vec<(String, Ban)>, StoreError> {
        let txn = self.db.begin_read()?;
        let t = txn.open_table(BANS)?;
        let mut v = Vec::new();
        for r in t.iter()? {
            let (k, b) = r?;
            if let Some(b) = Ban::decode(b.value()) {
                v.push((k.value().to_owned(), b));
            }
        }
        Ok(v)
    }

    pub fn put_allow(&self, key: &str, note: &str) -> Result<(), StoreError> {
        let txn = self.db.begin_write()?;
        let note: String = note.chars().take(128).collect();
        txn.open_table(ALLOW)?.insert(key, note.as_str())?;
        txn.commit()?;
        Ok(())
    }

    pub fn del_allow(&self, key: &str) -> Result<bool, StoreError> {
        let txn = self.db.begin_write()?;
        let had = txn.open_table(ALLOW)?.remove(key)?.is_some();
        txn.commit()?;
        Ok(had)
    }

    pub fn list_allow(&self) -> Result<Vec<(String, String)>, StoreError> {
        let txn = self.db.begin_read()?;
        let t = txn.open_table(ALLOW)?;
        let mut v = Vec::new();
        for r in t.iter()? {
            let (k, n) = r?;
            v.push((k.value().to_owned(), n.value().to_owned()));
        }
        Ok(v)
    }

    /// Stores `value` under `key`; returns the previous value.
    pub fn swap_meta(&self, key: &str, value: u64) -> Result<Option<u64>, StoreError> {
        let txn = self.db.begin_write()?;
        let old = txn.open_table(META)?.insert(key, value)?.map(|v| v.value());
        txn.commit()?;
        Ok(old)
    }

    /// New IDs registered since `since_ms` (daily summary; one table scan).
    pub fn count_created_since(&self, since_ms: u64) -> Result<u64, StoreError> {
        let txn = self.db.begin_read()?;
        let t = txn.open_table(DEVICES)?;
        let mut n = 0;
        for r in t.iter()? {
            let (id, v) = r?;
            if Device::decode(id.value(), v.value()).is_some_and(|d| d.created_at >= since_ms) {
                n += 1;
            }
        }
        Ok(n)
    }

    pub fn get(&self, id: DeviceId) -> Result<Option<Device>, StoreError> {
        let txn = self.db.begin_read()?;
        let t = txn.open_table(DEVICES)?;
        Ok(t.get(id.get())?
            .and_then(|v| Device::decode(id.get(), v.value())))
    }

    pub fn count(&self) -> Result<u64, StoreError> {
        let txn = self.db.begin_read()?;
        Ok(txn.open_table(DEVICES)?.len()?)
    }

    /// Registers a key pair. Idempotent: the same identity key always gets
    /// the same ID back (`existing = true`). `random` supplies uniformly
    /// random u32 samples for the ID.
    pub fn register(
        &self,
        ed25519_pub: &[u8; KEY_LEN],
        x25519_pub: &[u8; KEY_LEN],
        client_ver: &str,
        now_ms: u64,
        random: impl FnMut() -> u32,
    ) -> Result<(DeviceId, bool), StoreError> {
        self.register_with(ed25519_pub, x25519_pub, client_ver, now_ms, None, random)
    }

    /// [`Store::register`] with the 1.16 hardware hint of a new device.
    pub fn register_with(
        &self,
        ed25519_pub: &[u8; KEY_LEN],
        x25519_pub: &[u8; KEY_LEN],
        client_ver: &str,
        now_ms: u64,
        hw_hash: Option<[u8; KEY_LEN]>,
        mut random: impl FnMut() -> u32,
    ) -> Result<(DeviceId, bool), StoreError> {
        if let Some(id) = self.lookup_key(ed25519_pub)? {
            return Ok((id, true));
        }
        let txn = self.db.begin_write()?;
        let id = {
            let mut by_key = txn.open_table(BY_KEY)?;
            // Re-check inside the write transaction (writers are serialized).
            let existing = by_key.get(&ed25519_pub[..])?.map(|v| v.value());
            if let Some(id) = existing {
                drop(by_key);
                txn.abort()?;
                return Ok((DeviceId::from_u32(id).map_err(id_err)?, true));
            }
            let mut devices = txn.open_table(DEVICES)?;
            let id = loop {
                let Some(id) = DeviceId::from_random_u32(random()) else {
                    continue;
                };
                if devices.get(id.get())?.is_none() {
                    break id;
                }
            };
            let dev = Device {
                id,
                ed25519_pub: *ed25519_pub,
                x25519_pub: *x25519_pub,
                created_at: now_ms,
                last_seen_at: now_ms,
                flags: 0,
                client_ver: client_ver.to_owned(),
                hw_hash,
            };
            devices.insert(id.get(), dev.encode().as_slice())?;
            by_key.insert(&ed25519_pub[..], id.get())?;
            id
        };
        txn.commit()?;
        Ok((id, false))
    }

    pub fn lookup_key(&self, ed25519_pub: &[u8]) -> Result<Option<DeviceId>, StoreError> {
        let txn = self.db.begin_read()?;
        let t = txn.open_table(BY_KEY)?;
        match t.get(ed25519_pub)? {
            Some(v) => Ok(Some(DeviceId::from_u32(v.value()).map_err(id_err)?)),
            None => Ok(None),
        }
    }

    /// Admin (`--admin-rebind-id`): `id` now belongs to the key pair
    /// (`ed25519`, `x25519`). The old key loses the ID (its index entry goes;
    /// logins, resume tokens and companion certificates of the old key fail
    /// because they are all checked against the stored key). When the new key
    /// was registered as another ID, that ID is refused unless `force`, which
    /// retires it (keys zeroed, [`FLAG_RETIRED`]). One transaction.
    pub fn rebind(
        &self,
        id: DeviceId,
        ed25519: &[u8; KEY_LEN],
        x25519: &[u8; KEY_LEN],
        force: bool,
    ) -> Result<Rebind, RebindError> {
        let txn = self.db.begin_write().map_err(StoreError::from)?;
        let r = {
            let mut devices = txn.open_table(DEVICES).map_err(StoreError::from)?;
            let mut by_key = txn.open_table(BY_KEY).map_err(StoreError::from)?;
            let cur = devices
                .get(id.get())
                .map_err(StoreError::from)?
                .and_then(|v| Device::decode(id.get(), v.value()))
                .ok_or(RebindError::UnknownId)?;
            let holder = by_key
                .get(&ed25519[..])
                .map_err(StoreError::from)?
                .map(|v| v.value());
            let mut retired = None;
            if let Some(other) = holder
                && other != id.get()
            {
                let other_id = DeviceId::from_u32(other).map_err(id_err)?;
                if !force {
                    return Err(RebindError::KeyTaken(other_id));
                }
                let od = devices
                    .get(other)
                    .map_err(StoreError::from)?
                    .and_then(|v| Device::decode(other, v.value()));
                if let Some(mut od) = od {
                    od.ed25519_pub = [0; KEY_LEN];
                    od.x25519_pub = [0; KEY_LEN];
                    od.flags |= FLAG_RETIRED;
                    devices
                        .insert(other, od.encode().as_slice())
                        .map_err(StoreError::from)?;
                }
                retired = Some(other_id);
            }
            if cur.ed25519_pub != *ed25519 {
                by_key
                    .remove(&cur.ed25519_pub[..])
                    .map_err(StoreError::from)?;
            }
            by_key
                .insert(&ed25519[..], id.get())
                .map_err(StoreError::from)?;
            let mut d = cur.clone();
            d.ed25519_pub = *ed25519;
            d.x25519_pub = *x25519;
            d.flags &= !FLAG_RETIRED;
            devices
                .insert(id.get(), d.encode().as_slice())
                .map_err(StoreError::from)?;
            Rebind {
                old_ed25519: cur.ed25519_pub,
                old_x25519: cur.x25519_pub,
                retired,
            }
        };
        txn.commit().map_err(StoreError::from)?;
        Ok(r)
    }

    /// Updates `last_seen_at` / `client_ver` (callers throttle this; one commit per call).
    pub fn touch(&self, id: DeviceId, now_ms: u64, client_ver: &str) -> Result<(), StoreError> {
        self.touch_with(id, now_ms, client_ver, None)
    }

    /// [`Store::touch`]; a given hardware hint replaces the stored one.
    pub fn touch_with(
        &self,
        id: DeviceId,
        now_ms: u64,
        client_ver: &str,
        hw_hash: Option<[u8; KEY_LEN]>,
    ) -> Result<(), StoreError> {
        let txn = self.db.begin_write()?;
        {
            let mut t = txn.open_table(DEVICES)?;
            let dev = t
                .get(id.get())?
                .and_then(|v| Device::decode(id.get(), v.value()));
            if let Some(mut dev) = dev {
                dev.last_seen_at = now_ms;
                if !client_ver.is_empty() {
                    client_ver.clone_into(&mut dev.client_ver);
                }
                if hw_hash.is_some() {
                    dev.hw_hash = hw_hash;
                }
                t.insert(id.get(), dev.encode().as_slice())?;
            }
        }
        txn.commit()?;
        Ok(())
    }
}

fn id_err(e: archdesk_proto::device_id::DeviceIdError) -> StoreError {
    redb::Error::Corrupted(format!("bad device id in database: {e}")).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("archdesk-store-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d.join("db.redb")
    }

    #[test]
    fn register_is_idempotent_and_persistent() {
        let path = tmp("persist");
        let mut seq = [7u32, 7, 123_456_789, 55].into_iter().cycle();
        let (a, b) = {
            let s = Store::open(&path).unwrap();
            let (a, ex) = s
                .register(&[1; 32], &[2; 32], "0.1.0", 10, || seq.next().unwrap())
                .unwrap();
            assert!(!ex);
            let (a2, ex) = s.register(&[1; 32], &[9; 32], "0.1.0", 11, || 0).unwrap();
            assert!(ex);
            assert_eq!(a, a2);
            // Same random sample again -> collision is skipped, another ID is drawn.
            let (b, _) = s
                .register(&[3; 32], &[4; 32], "0.1.0", 12, || seq.next().unwrap())
                .unwrap();
            assert_ne!(a, b);
            s.touch(b, 99, "0.2.0").unwrap();
            (a, b)
        };
        let s = Store::open(&path).unwrap();
        assert_eq!(s.count().unwrap(), 2);
        let da = s.get(a).unwrap().unwrap();
        assert_eq!(da.ed25519_pub, [1; 32]);
        assert_eq!(da.x25519_pub, [2; 32]);
        let db = s.get(b).unwrap().unwrap();
        assert_eq!((db.last_seen_at, db.client_ver.as_str()), (99, "0.2.0"));
        assert_eq!(
            s.register(&[1; 32], &[2; 32], "", 0, || 0).unwrap(),
            (a, true)
        );
        assert!(s.get(DeviceId::from_payload(1).unwrap()).unwrap().is_none());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// 1.16: the hardware hint is stored (record v2), v1 records still decode,
    /// bans / allowlist / meta persist across a reopen.
    #[test]
    fn hw_hint_bans_and_allowlist_persist() {
        let path = tmp("abuse");
        let mut n = [31u32, 32].into_iter().cycle();
        let (a, b) = {
            let s = Store::open(&path).unwrap();
            let (a, _) = s
                .register_with(&[1; 32], &[2; 32], "v", 5, Some([7; 32]), || {
                    n.next().unwrap()
                })
                .unwrap();
            let (b, _) = s
                .register(&[3; 32], &[4; 32], "v", 6, || n.next().unwrap())
                .unwrap();
            s.touch_with(b, 9, "", Some([8; 32])).unwrap();
            let ban = Ban {
                until: 123,
                strikes: 2,
                manual: true,
                reason: "test".into(),
            };
            s.put_ban("ip:198.51.100.1", &ban).unwrap();
            s.put_ban("hw:00", &ban).unwrap();
            assert!(s.del_ban("hw:00").unwrap());
            assert!(!s.del_ban("hw:00").unwrap());
            s.put_allow("net:203.0.113.0/24", "office").unwrap();
            assert_eq!(s.swap_meta("last_start_unix", 10).unwrap(), None);
            (a, b)
        };
        let s = Store::open(&path).unwrap();
        assert_eq!(s.get(a).unwrap().unwrap().hw_hash, Some([7; 32]));
        let db = s.get(b).unwrap().unwrap();
        assert_eq!((db.hw_hash, db.client_ver.as_str()), (Some([8; 32]), "v"));
        let bans = s.list_bans().unwrap();
        assert_eq!(bans.len(), 1);
        assert_eq!(bans[0].0, "ip:198.51.100.1");
        assert_eq!((bans[0].1.until, bans[0].1.strikes), (123, 2));
        assert!(bans[0].1.manual);
        assert_eq!(
            s.list_allow().unwrap(),
            vec![("net:203.0.113.0/24".to_owned(), "office".to_owned())]
        );
        assert_eq!(s.swap_meta("last_start_unix", 11).unwrap(), Some(10));
        assert_eq!(s.count_created_since(6).unwrap(), 1);
        // A v1 record (no hint) decodes.
        let v1 = Device {
            hw_hash: None,
            ..s.get(a).unwrap().unwrap()
        }
        .encode();
        assert_eq!(v1[0], 1);
        assert_eq!(Device::decode(a.get(), &v1).unwrap().hw_hash, None);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// `--admin-rebind-id`: the ID moves to the new key; the old key no longer
    /// maps to it; a key registered as another ID is refused unless forced
    /// (then that ID is retired); unknown IDs are refused.
    #[test]
    fn rebind_moves_the_id_to_a_new_key() {
        let path = tmp("rebind");
        let s = Store::open(&path).unwrap();
        let mut n = [11u32, 22, 33].into_iter().cycle();
        let (old, _) = s
            .register(&[1; 32], &[2; 32], "", 1, || n.next().unwrap())
            .unwrap();
        let (cur, _) = s
            .register(&[5; 32], &[6; 32], "", 2, || n.next().unwrap())
            .unwrap();
        // Unknown ID.
        let unknown = DeviceId::from_payload(4_242_424).unwrap();
        assert!(matches!(
            s.rebind(unknown, &[5; 32], &[6; 32], false),
            Err(RebindError::UnknownId)
        ));
        // The new key is the other ID's: refused without force, nothing changed.
        assert!(matches!(
            s.rebind(old, &[5; 32], &[6; 32], false),
            Err(RebindError::KeyTaken(id)) if id == cur
        ));
        assert_eq!(s.get(old).unwrap().unwrap().ed25519_pub, [1; 32]);
        // Forced: old ID -> new key; the key's previous ID is retired.
        let r = s.rebind(old, &[5; 32], &[6; 32], true).unwrap();
        assert_eq!(r.old_ed25519, [1; 32]);
        assert_eq!(r.retired, Some(cur));
        let d = s.get(old).unwrap().unwrap();
        assert_eq!((d.ed25519_pub, d.x25519_pub), ([5; 32], [6; 32]));
        assert_eq!(s.lookup_key(&[5; 32]).unwrap(), Some(old));
        assert_eq!(s.lookup_key(&[1; 32]).unwrap(), None, "old key unbound");
        let rd = s.get(cur).unwrap().unwrap();
        assert_eq!(rd.ed25519_pub, [0; 32]);
        assert_eq!(rd.flags & FLAG_RETIRED, FLAG_RETIRED);
        // Registering with the new key returns the rebound ID (idempotent).
        assert_eq!(
            s.register(&[5; 32], &[6; 32], "", 3, || 0).unwrap(),
            (old, true)
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
