//! Local admin commands run by root on the server host (database access):
//! `archdesk-server --config <cfg> --admin-rebind-id <ID> --to-key <hex>
//! [--to-x25519 <hex>] [--force] [--yes]`.
//!
//! Re-binding gives a registered ID to another device key (lost keys: the
//! PC keeps its new keys and gets its old ID back). It needs the database
//! file lock, so the server must be stopped: every login, resume token and
//! companion certificate of the old key is then gone (resume tokens live in
//! memory; logins and companion certificates are checked against the stored
//! key). Pinned host keys live on the controllers: they see "host key
//! changed" once and must re-pin. Each run appends one line to
//! `admin-audit.log` next to the database (0600).

use std::io::Write;
use std::path::Path;

use archdesk_proto::DeviceId;
use archdesk_proto::auth::{KEY_LEN, key_fingerprint};

use crate::abuse::Key;
use crate::store::{RebindError, Store};

/// The ID was seen this recently: probably still in use, `--yes` needed.
const RECENT_MS: u64 = 10 * 60 * 1000;

pub struct RebindArgs<'a> {
    pub id: &'a str,
    pub to_key: &'a str,
    pub to_x25519: Option<&'a str>,
    pub force: bool,
    pub yes: bool,
    /// Who runs it (`$SUDO_USER` / `$USER`), for the audit line.
    pub who: &'a str,
    pub now_ms: u64,
}

fn key_hex(s: &str, what: &str) -> Result<[u8; KEY_LEN], String> {
    let s: String = s
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ':')
        .collect();
    if s.len() != KEY_LEN * 2 || !s.is_ascii() {
        return Err(format!("{what}: expected {} hex digits", KEY_LEN * 2));
    }
    let mut k = [0u8; KEY_LEN];
    for (i, b) in k.iter_mut().enumerate() {
        *b =
            u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).map_err(|_| format!("{what}: not hex"))?;
    }
    Ok(k)
}

/// `--admin-rebind-id`; returns the report printed to the admin.
pub fn rebind(db: &Path, a: &RebindArgs) -> Result<String, String> {
    let id: DeviceId = a.id.parse().map_err(|e| format!("ID {}: {e}", a.id))?;
    let ed = key_hex(a.to_key, "--to-key")?;
    let store = Store::open(db).map_err(|e| {
        format!(
            "cannot open {} ({e}). Stop the server first (systemctl stop archdesk-server): the rebind must not race live logins",
            db.display()
        )
    })?;
    let dev = store
        .get(id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("{id}: unknown ID (never registered); refusing"))?;
    // The static (X25519) key: given, or the one registered with the new key.
    let x = match a.to_x25519 {
        Some(h) => key_hex(h, "--to-x25519")?,
        None => {
            let holder = store.lookup_key(&ed).map_err(|e| e.to_string())?;
            match holder.and_then(|h| store.get(h).ok().flatten()) {
                Some(d) => d.x25519_pub,
                None if dev.ed25519_pub == ed => dev.x25519_pub,
                None => {
                    return Err(
                        "--to-x25519 is needed: the new key is not registered (print both with ArchDesk.exe --show-identity)"
                            .into(),
                    );
                }
            }
        }
    };
    if dev.ed25519_pub == ed && dev.x25519_pub == x {
        return Ok(format!(
            "{id} is already bound to {}; nothing to do",
            key_fingerprint(&ed)
        ));
    }
    let recent = a.now_ms.saturating_sub(dev.last_seen_at) < RECENT_MS;
    if recent && !a.yes {
        return Err(format!(
            "{id} was online {} s ago; its PC may still use it. Re-run with --yes to rebind anyway",
            a.now_ms.saturating_sub(dev.last_seen_at) / 1000
        ));
    }
    let r = store.rebind(id, &ed, &x, a.force).map_err(|e| match e {
        RebindError::KeyTaken(o) => format!(
            "the new key is registered as {o}; refusing (--force retires {o} and gives its key to {id})"
        ),
        e => e.to_string(),
    })?;
    let line = format!(
        "{} who={} rebind id={id} old={} new={} x25519 {} -> {} retired={}\n",
        a.now_ms,
        a.who,
        key_fingerprint(&r.old_ed25519),
        key_fingerprint(&ed),
        key_fingerprint(&r.old_x25519),
        key_fingerprint(&x),
        r.retired.map_or_else(|| "-".to_owned(), |d| d.to_string())
    );
    let log = db.with_file_name("admin-audit.log");
    audit_append(&log, &line).map_err(|e| format!("rebind done, but the audit log failed: {e}"))?;
    Ok(format!(
        "{id}: key {} -> {}{}\naudit: {}\nNext: start the server; on the PC run `ArchDesk.exe --adopt-id {} --yes` (add --service-identity for the service).",
        key_fingerprint(&r.old_ed25519),
        key_fingerprint(&ed),
        r.retired.map_or_else(String::new, |d| format!(
            " (retired {d}, which held this key)"
        )),
        log.display(),
        id.get()
    ))
}

/// `--admin-add-device --to-key <ed25519 hex> --to-x25519 <hex>`: registers a
/// device on a server with `registration = "closed"` (keys from
/// `ArchDesk.exe --show-identity`). Idempotent: a known key keeps its ID.
pub fn add_device(
    db: &Path,
    to_key: &str,
    to_x25519: &str,
    who: &str,
    now_ms: u64,
) -> Result<String, String> {
    let ed = key_hex(to_key, "--to-key")?;
    let x = key_hex(to_x25519, "--to-x25519")?;
    let store = Store::open(db).map_err(|e| {
        format!(
            "cannot open {} ({e}). Stop the server first (systemctl stop archdesk-server)",
            db.display()
        )
    })?;
    let (id, existing) = store
        .register(&ed, &x, "admin", now_ms, || {
            u32::from_le_bytes(crate::hub::random_bytes())
        })
        .map_err(|e| e.to_string())?;
    if existing {
        return Ok(format!(
            "{id}: already registered to {}",
            key_fingerprint(&ed)
        ));
    }
    let line = format!(
        "{now_ms} who={who} add id={id} key={} x25519={}\n",
        key_fingerprint(&ed),
        key_fingerprint(&x)
    );
    let log = db.with_file_name("admin-audit.log");
    audit_append(&log, &line).map_err(|e| format!("added {id}, but the audit log failed: {e}"))?;
    Ok(format!(
        "{id}: registered to {}\naudit: {}",
        key_fingerprint(&ed),
        log.display()
    ))
}

/// Anti-abuse admin action (`--admin-ban`, `--admin-unban`, `--admin-allow`,
/// `--admin-unallow`). Keys: `hw:<64 hex>`, `ip:<address>`, `net:<cidr>`.
#[derive(Debug, Clone, PartialEq)]
pub enum AbuseCmd {
    Ban { key: Key, secs: u64, reason: String },
    Unban(Key),
    Allow { key: Key, note: String },
    Unallow(Key),
}

/// Prefix of queued commands next to the database (applied by the running server).
const QUEUE_PREFIX: &str = "admin-queue-";
/// The running server's view of bans / allowlist, refreshed every minute.
pub const STATE_FILE: &str = "abuse-state.txt";

fn one_line(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(120)
        .collect::<String>()
        .trim()
        .to_owned()
}

impl AbuseCmd {
    fn line(&self) -> String {
        match self {
            AbuseCmd::Ban { key, secs, reason } => {
                format!("ban {key} {secs} {}", one_line(reason))
            }
            AbuseCmd::Unban(k) => format!("unban {k}"),
            AbuseCmd::Allow { key, note } => format!("allow {key} {}", one_line(note)),
            AbuseCmd::Unallow(k) => format!("unallow {k}"),
        }
    }

    fn parse_line(s: &str) -> Result<AbuseCmd, String> {
        let mut it = s.trim().splitn(3, ' ');
        let verb = it.next().unwrap_or("");
        let key: Key = it.next().ok_or("missing key")?.parse()?;
        let rest = it.next().unwrap_or("").trim();
        Ok(match verb {
            "ban" => {
                let (secs, reason) = rest.split_once(' ').unwrap_or((rest, ""));
                AbuseCmd::Ban {
                    key,
                    secs: secs.parse().map_err(|_| "ban: bad seconds")?,
                    reason: one_line(reason),
                }
            }
            "unban" => AbuseCmd::Unban(key),
            "allow" => AbuseCmd::Allow {
                key,
                note: one_line(rest),
            },
            "unallow" => AbuseCmd::Unallow(key),
            v => return Err(format!("unknown command {v}")),
        })
    }

    fn key(&self) -> Key {
        match self {
            AbuseCmd::Ban { key, .. } | AbuseCmd::Allow { key, .. } => *key,
            AbuseCmd::Unban(k) | AbuseCmd::Unallow(k) => *k,
        }
    }

    fn apply_to_store(&self, store: &Store, unix: u64) -> Result<String, String> {
        let e = |e: crate::store::StoreError| e.to_string();
        Ok(match self {
            AbuseCmd::Ban { key, secs, reason } => {
                let k = key.to_string();
                let strikes = store
                    .list_bans()
                    .map_err(e)?
                    .into_iter()
                    .find(|(x, _)| *x == k)
                    .map_or(0, |(_, b)| b.strikes);
                store
                    .put_ban(
                        &k,
                        &crate::store::Ban {
                            until: if *secs == 0 { 0 } else { unix + secs },
                            strikes: strikes + 1,
                            manual: true,
                            reason: one_line(reason),
                        },
                    )
                    .map_err(e)?;
                format!("banned {k}")
            }
            AbuseCmd::Unban(key) => {
                let had = store.del_ban(&key.to_string()).map_err(e)?;
                format!("{key}: {}", if had { "unbanned" } else { "was not banned" })
            }
            AbuseCmd::Allow { key, note } => {
                store.put_allow(&key.to_string(), note).map_err(e)?;
                store.del_ban(&key.to_string()).map_err(e)?;
                format!("allowlisted {key}")
            }
            AbuseCmd::Unallow(key) => {
                let had = store.del_allow(&key.to_string()).map_err(e)?;
                format!(
                    "{key}: {}",
                    if had {
                        "removed from the allowlist"
                    } else {
                        "was not allowlisted"
                    }
                )
            }
        })
    }

    /// Applies the command to the live anti-abuse state (which persists it).
    pub fn apply_live(&self, abuse: &crate::abuse::Abuse, now: std::time::Instant) -> String {
        match self {
            AbuseCmd::Ban { key, secs, reason } => {
                abuse.ban(*key, *secs, &one_line(reason), now);
                format!("banned {key}")
            }
            AbuseCmd::Unban(k) => format!("{k}: unbanned={}", abuse.unban(*k)),
            AbuseCmd::Allow { key, note } => {
                abuse.allow(*key, note);
                format!("allowlisted {key}")
            }
            AbuseCmd::Unallow(k) => format!("{k}: removed={}", abuse.unallow(*k)),
        }
    }
}

/// `--admin-ban/unban/allow/unallow`: with the server stopped the database is
/// changed directly (loaded at the next start); while it runs (database
/// locked) the command is queued next to the database and the server applies
/// it within ~5 s. Audited either way.
pub fn abuse_cmd(db: &Path, cmd: &AbuseCmd, who: &str, now_ms: u64) -> Result<String, String> {
    let log = db.with_file_name("admin-audit.log");
    let audit = |how: &str| {
        audit_append(
            &log,
            &format!("{now_ms} who={who} abuse {how} {}\n", cmd.line()),
        )
    };
    match Store::open(db) {
        Ok(store) => {
            let out = cmd.apply_to_store(&store, now_ms / 1000)?;
            audit("direct").map_err(|e| format!("{out}, but the audit log failed: {e}"))?;
            Ok(format!(
                "{out} (the server loads it at start)\naudit: {}",
                log.display()
            ))
        }
        Err(e) if e.is_locked() => {
            let mut rnd = [0u8; 4];
            let _ = getrandom::fill(&mut rnd);
            let name = format!(
                "{QUEUE_PREFIX}{now_ms}-{:02x}{:02x}{:02x}{:02x}.cmd",
                rnd[0], rnd[1], rnd[2], rnd[3]
            );
            let path = db.with_file_name(name);
            write_queue_file(&path, &cmd.line())
                .map_err(|e| format!("cannot queue {}: {e}", path.display()))?;
            audit("queued").map_err(|e| format!("queued, but the audit log failed: {e}"))?;
            Ok(format!(
                "queued for the running server (applied within ~5 s): {}\naudit: {}",
                cmd.key(),
                log.display()
            ))
        }
        Err(e) => Err(format!("cannot open {}: {e}", db.display())),
    }
}

fn write_queue_file(p: &Path, line: &str) -> std::io::Result<()> {
    let mut o = std::fs::OpenOptions::new();
    o.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // Root writes it, the server user (same directory) must read it.
        o.mode(0o644);
    }
    o.open(p)?.write_all(format!("{line}\n").as_bytes())
}

/// Server side: applies and removes queued admin commands; returns what was
/// done (and errors) for the log.
pub fn apply_queue(db: &Path, abuse: &crate::abuse::Abuse, now: std::time::Instant) -> Vec<String> {
    let dir = match db.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => std::path::PathBuf::from("."),
    };
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut files: Vec<std::path::PathBuf> = rd
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(QUEUE_PREFIX) && n.ends_with(".cmd"))
        })
        .take(64)
        .collect();
    files.sort();
    let mut out = Vec::new();
    for p in files {
        let text = std::fs::metadata(&p)
            .ok()
            .filter(|m| m.len() <= 4096)
            .and_then(|_| std::fs::read_to_string(&p).ok());
        let _ = std::fs::remove_file(&p);
        let Some(text) = text else {
            out.push(format!("admin queue: unreadable {}", p.display()));
            continue;
        };
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            out.push(match AbuseCmd::parse_line(line) {
                Ok(c) => format!("admin queue: {}", c.apply_live(abuse, now)),
                Err(e) => format!("admin queue: bad command ({e})"),
            });
        }
    }
    out
}

/// `--admin-abuse-list`: bans and allowlist from the database (server
/// stopped) or the running server's state file.
pub fn abuse_list(db: &Path, now_ms: u64) -> Result<String, String> {
    match Store::open(db) {
        Ok(store) => {
            let unix = now_ms / 1000;
            let mut out = String::from("[bans]\n");
            for (k, b) in store.list_bans().map_err(|e| e.to_string())? {
                let left = match b.until {
                    0 => "permanent".to_owned(),
                    u if u <= unix => "expired".to_owned(),
                    u => format!("{} s left", u - unix),
                };
                out.push_str(&format!(
                    "{k}  {left}  strikes={}  {}  {}\n",
                    b.strikes,
                    if b.manual { "manual" } else { "auto" },
                    b.reason
                ));
            }
            out.push_str("[allowlist]\n");
            for (k, n) in store.list_allow().map_err(|e| e.to_string())? {
                out.push_str(&format!("{k}  {n}\n"));
            }
            Ok(out)
        }
        Err(e) if e.is_locked() => {
            let p = db.with_file_name(STATE_FILE);
            std::fs::read_to_string(&p).map_err(|e| {
                format!(
                    "the server is running and {} is not readable yet ({e}); it is written every minute",
                    p.display()
                )
            })
        }
        Err(e) => Err(format!("cannot open {}: {e}", db.display())),
    }
}

/// Writes the running server's state file (0600).
pub fn write_state_file(db: &Path, text: &str) -> std::io::Result<()> {
    let p = db.with_file_name(STATE_FILE);
    let tmp = db.with_file_name(format!("{STATE_FILE}.tmp"));
    let mut o = std::fs::OpenOptions::new();
    o.create(true).write(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(&tmp)?.write_all(text.as_bytes())?;
    std::fs::rename(&tmp, &p)
}

fn audit_append(p: &Path, line: &str) -> std::io::Result<()> {
    let mut o = std::fs::OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(p)?.write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn args<'a>(id: &'a str, key: &'a str) -> RebindArgs<'a> {
        RebindArgs {
            id,
            to_key: key,
            to_x25519: None,
            force: false,
            yes: false,
            who: "root",
            now_ms: 10_000_000_000,
        }
    }

    #[test]
    fn rebind_refuses_unsafe_cases_and_audits() {
        let dir = std::env::temp_dir().join(format!("archdesk-admin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = dir.join("db.redb");
        let (old, cur) = {
            let s = Store::open(&db).unwrap();
            let mut n = [101u32, 202].into_iter().cycle();
            let (old, _) = s
                .register(&[1; 32], &[2; 32], "", 1, || n.next().unwrap())
                .unwrap();
            let (cur, _) = s
                .register(&[5; 32], &[6; 32], "", 2, || n.next().unwrap())
                .unwrap();
            (old, cur)
        };
        let k5 = "05".repeat(32);
        let k9 = "09".repeat(32);
        let ids = old.to_string();
        // Bad input / unknown ID / unregistered key without --to-x25519.
        assert!(rebind(&db, &args("123", &k5)).is_err());
        assert!(rebind(&db, &args(&ids, "zz")).is_err());
        let ghost = DeviceId::from_payload(4_242_424).unwrap().to_string();
        assert!(
            rebind(&db, &args(&ghost, &k5))
                .unwrap_err()
                .contains("unknown")
        );
        assert!(
            rebind(&db, &args(&ids, &k9))
                .unwrap_err()
                .contains("--to-x25519")
        );
        // Key held by another ID: refused unless --force.
        assert!(
            rebind(&db, &args(&ids, &k5))
                .unwrap_err()
                .contains("--force")
        );
        // Recently online (last_seen 2 ms ago in the test clock): needs --yes.
        let recent = RebindArgs {
            force: true,
            now_ms: 1_000,
            ..args(&ids, &k5)
        };
        assert!(rebind(&db, &recent).unwrap_err().contains("--yes"));
        // Forced: done, audited, the other ID retired.
        let out = rebind(
            &db,
            &RebindArgs {
                force: true,
                ..args(&ids, &k5)
            },
        )
        .unwrap();
        assert!(out.contains(&cur.to_string()), "{out}");
        let log = std::fs::read_to_string(dir.join("admin-audit.log")).unwrap();
        assert!(log.contains("who=root rebind"), "{log}");
        assert!(log.contains(&key_fingerprint(&[5; 32])));
        assert!(!log.contains(&k5), "no raw keys in the audit");
        let s = Store::open(&db).unwrap();
        assert_eq!(s.lookup_key(&[5; 32]).unwrap(), Some(old));
        drop(s);
        // Audit A19: non-ASCII input is refused, not a panic.
        let odd = format!("a{}a", "é".repeat(31));
        assert_eq!(odd.len(), 64);
        assert!(rebind(&db, &args(&ids, &odd)).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Anti-abuse admin commands: direct on a stopped server's database,
    /// queued (and applied by the running server) while it holds the lock;
    /// list reads the database or the state file; everything audited.
    #[test]
    fn abuse_commands_direct_queued_and_listed() {
        let dir = std::env::temp_dir().join(format!("archdesk-abuse-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = dir.join("db.redb");
        let ban = AbuseCmd::Ban {
            key: "ip:198.51.100.9".parse().unwrap(),
            secs: 600,
            reason: "spam\nline".into(),
        };
        let out = abuse_cmd(&db, &ban, "root", 1_000_000).unwrap();
        assert!(out.contains("banned ip:198.51.100.9"), "{out}");
        let allow = AbuseCmd::Allow {
            key: "net:203.0.113.0/24".parse().unwrap(),
            note: "office".into(),
        };
        abuse_cmd(&db, &allow, "root", 1_000_000).unwrap();
        let list = abuse_list(&db, 1_000_000).unwrap();
        assert!(
            list.contains("ip:198.51.100.9  600 s left  strikes=1  manual  spam line"),
            "{list}"
        );
        assert!(list.contains("net:203.0.113.0/24  office"), "{list}");
        // Server running (database locked): queued, then applied live.
        let store = Arc::new(Store::open(&db).unwrap());
        let unban = AbuseCmd::Unban("ip:198.51.100.9".parse().unwrap());
        let out = abuse_cmd(&db, &unban, "root", 2_000_000).unwrap();
        assert!(out.contains("queued"), "{out}");
        let hw = format!("hw:{}", "ab".repeat(32));
        let out = abuse_cmd(
            &db,
            &AbuseCmd::Ban {
                key: hw.parse().unwrap(),
                secs: 0,
                reason: "admin".into(),
            },
            "root",
            2_000_001,
        )
        .unwrap();
        assert!(out.contains("queued"), "{out}");
        std::fs::write(dir.join("admin-queue-0-bad.cmd"), "explode ip:1.2.3.4\n").unwrap();
        let abuse = crate::abuse::Abuse::new(
            crate::config::AbuseConfig::default(),
            20,
            5,
            Some(Arc::clone(&store)),
        );
        abuse.load_persisted().unwrap();
        let done = apply_queue(&db, &abuse, std::time::Instant::now());
        assert_eq!(done.len(), 3, "{done:?}");
        assert!(done.iter().any(|d| d.contains("bad command")), "{done:?}");
        assert!(
            apply_queue(&db, &abuse, std::time::Instant::now()).is_empty(),
            "consumed"
        );
        // Persisted by the live state (written inline outside a runtime).
        let bans = store.list_bans().unwrap();
        assert_eq!(bans.len(), 1, "{bans:?}");
        assert_eq!(bans[0].0, hw);
        assert_eq!(bans[0].1.until, 0);
        write_state_file(&db, &abuse.state_text(std::time::Instant::now())).unwrap();
        let list = abuse_list(&db, 2_000_002).unwrap();
        assert!(list.contains(&format!("{hw}  permanent")), "{list}");
        drop(abuse);
        drop(store);
        let log = std::fs::read_to_string(dir.join("admin-audit.log")).unwrap();
        assert_eq!(log.matches(" abuse ").count(), 4, "{log}");
        assert!(log.contains("abuse queued unban ip:198.51.100.9"), "{log}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Audit A2: `--admin-add-device` registers a key (idempotent, audited).
    #[test]
    fn add_device_registers_once_and_audits() {
        let dir = std::env::temp_dir().join(format!("archdesk-add-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = dir.join("db.redb");
        let (k, x) = ("0a".repeat(32), "0b".repeat(32));
        let out = add_device(&db, &k, &x, "root", 5).unwrap();
        assert!(out.contains("registered"), "{out}");
        let again = add_device(&db, &k, &x, "root", 6).unwrap();
        assert!(again.contains("already"), "{again}");
        assert!(add_device(&db, "zz", &x, "root", 7).is_err());
        let s = Store::open(&db).unwrap();
        let id = s.lookup_key(&[0x0a; 32]).unwrap().unwrap();
        assert_eq!(s.get(id).unwrap().unwrap().x25519_pub, [0x0b; 32]);
        drop(s);
        let log = std::fs::read_to_string(dir.join("admin-audit.log")).unwrap();
        assert_eq!(log.matches(" add id=").count(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
