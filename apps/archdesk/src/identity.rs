//! Device identity (ARCHITECTURE §5.1): an Ed25519 identity key, an X25519
//! Noise static key and the server-issued ID, stored DPAPI-encrypted
//! (CurrentUser) in `identity.bin` next to the config. A copy of the
//! portable folder on another PC/user cannot decrypt the keys (anti-cloning).
//!
//! Invariant: an existing identity file is never replaced silently. When it
//! cannot be read, decrypted or validated, loading fails with a clear error
//! and the file stays; only `--reset-identity` (explicit) moves it aside as
//! `identity.bin.bad-<ms>` so a new identity (new ID) can be created.
//!
//! Format (inside the DPAPI blob): `ADID`, format version, Ed25519 secret,
//! X25519 secret, device ID (u32 LE) = 73 bytes for v1. Readers accept any
//! version >= 1 with these 73 bytes first and ignore what follows (`(tag u8,
//! len u16 LE, bytes)*` extensions of later versions), so newer files stay
//! readable; writers keep writing v1 until every deployed build reads
//! extensions (this one is the first), so a downgrade never loses the ID.

use std::path::Path;

use archdesk_proto::DeviceId;
use ed25519_dalek::SigningKey;

const MAGIC: &[u8; 4] = b"ADID";
/// Written format; readers accept [VERSION] and later ones.
const VERSION: u8 = 1;
/// v1 core length (magic, version, two 32-byte keys, ID).
const CORE_LEN: usize = 73;
const ENTROPY: &[u8] = b"ArchDesk identity v1";

pub struct Identity {
    pub signing: SigningKey,
    x_secret: [u8; 32],
    pub device_id: Option<DeviceId>,
    /// Set for a companion login (1.10): the service's admission of this key.
    pub cert: Option<CompanionCert>,
}

/// The device key's signature admitting a companion key (`auth::companion_payload`).
#[derive(Debug, Clone, PartialEq)]
pub struct CompanionCert {
    pub expires: u64,
    pub sig: Vec<u8>,
}

impl Identity {
    pub fn generate() -> Identity {
        let mut s = [0u8; 32];
        let mut x = [0u8; 32];
        getrandom::fill(&mut s).expect("OS RNG unavailable");
        getrandom::fill(&mut x).expect("OS RNG unavailable");
        Identity {
            signing: SigningKey::from_bytes(&s),
            x_secret: x,
            device_id: None,
            cert: None,
        }
    }

    pub fn ed25519_pub(&self) -> [u8; 32] {
        self.signing.verifying_key().to_bytes()
    }

    /// Noise static secret (never leaves this process).
    pub fn x25519_secret(&self) -> [u8; 32] {
        self.x_secret
    }

    pub fn x25519_pub(&self) -> [u8; 32] {
        x25519_dalek::x25519(self.x_secret, x25519_dalek::X25519_BASEPOINT_BYTES)
    }

    fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(73);
        b.extend_from_slice(MAGIC);
        b.push(VERSION);
        b.extend_from_slice(&self.signing.to_bytes());
        b.extend_from_slice(&self.x_secret);
        b.extend_from_slice(&self.device_id.map_or(0, DeviceId::get).to_le_bytes());
        b
    }

    fn decode(b: &[u8]) -> Option<Identity> {
        // Forward compatible: a later version keeps the v1 core first.
        if b.len() < CORE_LEN || &b[..4] != MAGIC || b[4] < 1 {
            return None;
        }
        if b.len() > CORE_LEN && !extensions_ok(&b[CORE_LEN..]) {
            return None;
        }
        let s: [u8; 32] = b[5..37].try_into().ok()?;
        let x: [u8; 32] = b[37..69].try_into().ok()?;
        let id = u32::from_le_bytes(b[69..73].try_into().ok()?);
        Some(Identity {
            signing: SigningKey::from_bytes(&s),
            x_secret: x,
            device_id: DeviceId::from_u32(id).ok(),
            cert: None,
        })
    }

    /// Reads the identity: `Ok(None)` only when there is no file. A file that
    /// cannot be read, decrypted (other user/PC, wrong DPAPI scope) or
    /// validated is an error; it is never replaced here.
    pub fn load(path: &Path) -> Result<Option<Identity>, String> {
        let blob = match std::fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: cannot be read ({e})", path.display())),
        };
        let Some(plain) = unprotect(&blob) else {
            let e = format!(
                "{}: the identity exists but cannot be decrypted by this account/PC (created by another user, SYSTEM vs. user, or copied); refusing to create a new ID. Run as the account that created it, or `ArchDesk.exe --reset-identity` to start over with a NEW ID (the old file is kept)",
                path.display()
            );
            tracing::error!("{e}");
            return Err(e);
        };
        match Identity::decode(&plain) {
            Some(i) => Ok(Some(i)),
            None => {
                let e = format!(
                    "{}: the identity file is damaged or of an unknown format; refusing to create a new ID (`ArchDesk.exe --reset-identity` starts over with a NEW ID, the old file is kept)",
                    path.display()
                );
                tracing::error!("{e}");
                Err(e)
            }
        }
    }

    /// [`Identity::load`], creating (and saving) a new identity only when no
    /// file exists (`true` = newly created).
    pub fn load_or_create(path: &Path) -> Result<(Identity, bool), String> {
        match Identity::load(path)? {
            Some(id) => Ok((id, false)),
            None => {
                tracing::info!(path = %path.display(), "no identity yet: creating one");
                let id = Identity::generate();
                id.save(path)?;
                Ok((id, true))
            }
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        let blob = protect(&self.encode())?;
        archdesk_config::write_atomic(path, &blob).map_err(|e| format!("{}: {e}", path.display()))
    }
}

/// Later-version extensions: well-formed `(tag, len u16 LE, bytes)*`.
fn extensions_ok(mut b: &[u8]) -> bool {
    while !b.is_empty() {
        if b.len() < 3 {
            return false;
        }
        let n = usize::from(u16::from_le_bytes([b[1], b[2]]));
        if b.len() < 3 + n {
            return false;
        }
        b = &b[3 + n..];
    }
    true
}

/// `--reset-identity`: moves `path` aside as `<name>.bad-<ms>` (explicit,
/// user-confirmed); the next start creates a new identity and a new ID.
pub fn reset(path: &Path) -> Result<Option<std::path::PathBuf>, String> {
    if std::fs::symlink_metadata(path).is_err() {
        return Ok(None);
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "identity.bin".into());
    let aside = path.with_file_name(format!("{name}.bad-{}", archdesk_config::now_ms()));
    std::fs::rename(path, &aside).map_err(|e| format!("{}: {e}", path.display()))?;
    tracing::warn!(old = %aside.display(), "identity reset by the user (a new ID follows)");
    Ok(Some(aside))
}

/// Public description of an identity (never private material).
pub fn describe(i: &Identity) -> String {
    let hex = |k: &[u8]| k.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let ed = i.ed25519_pub();
    let x = i.x25519_pub();
    format!(
        "ID          : {}\nidentity key: {} (ed25519, fingerprint {})\nstatic key  : {} (x25519, fingerprint {})",
        i.device_id
            .map_or_else(|| "not registered".to_owned(), |d| d.to_string()),
        hex(&ed),
        archdesk_proto::auth::key_fingerprint(&ed),
        hex(&x),
        archdesk_proto::auth::key_fingerprint(&x)
    )
}

/// `--adopt-id`: stores `id` as this identity's server ID (keys unchanged;
/// after the server admin re-bound `id` to this key). The previous file is
/// kept as `<name>.bak-<ms>`; `machine` = service file (machine-scope DPAPI).
/// Returns the backup path.
pub fn adopt_id(path: &Path, id: DeviceId, machine: bool) -> Result<std::path::PathBuf, String> {
    let mut i = Identity::load(path)?.ok_or_else(|| format!("{}: no identity", path.display()))?;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "identity.bin".into());
    let bak = path.with_file_name(format!("{name}.bak-{}", archdesk_config::now_ms()));
    std::fs::copy(path, &bak).map_err(|e| format!("backup {}: {e}", bak.display()))?;
    i.device_id = Some(id);
    let blob = protect_scoped(&i.encode(), machine)?;
    archdesk_config::write_atomic(path, &blob).map_err(|e| format!("{}: {e}", path.display()))?;
    // Read back: same keys, the new ID.
    let back = Identity::load(path)?.ok_or("identity vanished after writing")?;
    if back.ed25519_pub() != i.ed25519_pub() || back.device_id != Some(id) {
        return Err("verification after writing failed (the backup is kept)".into());
    }
    tracing::warn!(%id, backup = %bak.display(), "identity adopted a server ID");
    Ok(bak)
}

/// Stage marker of `--install-service --reset-identity` (explicit only).
pub const RESET_MARKER: &str = "reset-identity";

fn blob_id(blob: &[u8]) -> Option<Identity> {
    unprotect(blob).as_deref().and_then(Identity::decode)
}

/// Install / update step for the service identity at `dst`: an existing,
/// readable identity is KEPT (never replaced by `staged`, the installing
/// user's); a missing one is taken from `staged`; an unreadable one stops the
/// install (file untouched) unless `reset` (then moved aside, `staged` used).
pub fn install_keep(dst: &Path, staged: Option<&[u8]>, reset: bool) -> Result<String, String> {
    if reset && let Some(a) = self::reset(dst)? {
        tracing::warn!(old = %a.display(), "service identity reset on request");
    }
    let id_text = |i: &Identity| {
        i.device_id
            .map_or_else(|| "not registered yet".to_owned(), |d| d.to_string())
    };
    match Identity::load(dst) {
        Ok(Some(cur)) => {
            let differs = staged
                .and_then(blob_id)
                .is_some_and(|s| s.ed25519_pub() != cur.ed25519_pub());
            tracing::info!(differs, "service identity kept");
            Ok(if differs {
                format!(
                    "ID    : {} (kept; the identity of the installing account differs and was not used)",
                    id_text(&cur)
                )
            } else {
                format!("ID    : {} (kept)", id_text(&cur))
            })
        }
        Ok(None) => {
            let b = staged.ok_or("no identity to install (the staging step found none)")?;
            let i = blob_id(b).ok_or("the staged identity cannot be read")?;
            archdesk_config::write_atomic(dst, b).map_err(|e| format!("{}: {e}", dst.display()))?;
            Ok(format!("ID    : {} (new service identity)", id_text(&i)))
        }
        Err(e) => Err(format!(
            "{e}\nThe install stopped before changing anything. `ArchDesk.exe --install-service --reset-identity` replaces it with a NEW ID (trusted devices and address books must be updated)."
        )),
    }
}

/// One status line: "ok, ID 123 456 782, written 12 d ago" or the error.
pub fn file_status(path: &Path) -> String {
    match Identity::load(path) {
        Ok(Some(i)) => {
            let age = std::fs::metadata(path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .map_or_else(|| "?".to_owned(), |d| format!("{} d", d.as_secs() / 86_400));
            format!(
                "ok (ID {}, written {age} ago, format {VERSION})",
                i.device_id
                    .map_or_else(|| "not registered".to_owned(), |d| d.to_string())
            )
        }
        Ok(None) => "missing (a new ID is created at the next start)".into(),
        Err(e) => format!("ERROR: {e}"),
    }
}

// ------------------------------------------------------------- companion (1.10)

/// `public\companion.bin`: written by the service, read by the main window.
pub const COMPANION_FILE: &str = "companion.bin";
const COMPANION_MAGIC: &[u8; 4] = b"ADCP";
/// Certificate lifetime and the renewal margin.
const COMPANION_VALID_S: u64 = 30 * 86_400;
const COMPANION_RENEW_S: u64 = 7 * 86_400;

fn companion_encode(c: &Identity) -> Vec<u8> {
    let mut b = Vec::with_capacity(145);
    b.extend_from_slice(COMPANION_MAGIC);
    b.push(1);
    b.extend_from_slice(&c.device_id.map_or(0, DeviceId::get).to_le_bytes());
    b.extend_from_slice(&c.signing.to_bytes());
    b.extend_from_slice(&c.x_secret);
    let cert = c.cert.clone().unwrap_or(CompanionCert {
        expires: 0,
        sig: vec![0; 64],
    });
    b.extend_from_slice(&cert.expires.to_le_bytes());
    b.extend_from_slice(&cert.sig);
    b
}

fn companion_decode(b: &[u8]) -> Option<Identity> {
    if b.len() != 145 || &b[..4] != COMPANION_MAGIC || b[4] != 1 {
        return None;
    }
    let id = DeviceId::from_u32(u32::from_le_bytes(b[5..9].try_into().ok()?)).ok()?;
    Some(Identity {
        signing: SigningKey::from_bytes(&b[9..41].try_into().ok()?),
        x_secret: b[41..73].try_into().ok()?,
        device_id: Some(id),
        cert: Some(CompanionCert {
            expires: u64::from_le_bytes(b[73..81].try_into().ok()?),
            sig: b[81..145].to_vec(),
        }),
    })
}

/// A companion of `service` valid at `now_s`: `prev`'s keys when it belongs to
/// the same ID (hosts keep recognising it), a fresh certificate when it
/// expires within the renewal margin. None = `prev` is still good.
pub fn companion_issue(
    service: &Identity,
    prev: Option<&Identity>,
    now_s: u64,
) -> Option<Identity> {
    use ed25519_dalek::Signer;
    let id = service.device_id?;
    let same = prev.filter(|p| p.device_id == Some(id));
    if let Some(p) = same
        && p.cert
            .as_ref()
            .is_some_and(|c| c.expires > now_s + COMPANION_RENEW_S)
    {
        return None;
    }
    let mut c = match same {
        Some(p) => Identity {
            signing: p.signing.clone(),
            x_secret: p.x_secret,
            device_id: Some(id),
            cert: None,
        },
        None => Identity {
            device_id: Some(id),
            ..Identity::generate()
        },
    };
    let expires = now_s + COMPANION_VALID_S;
    let msg = archdesk_proto::auth::companion_payload(id.get(), &c.ed25519_pub(), expires);
    c.cert = Some(CompanionCert {
        expires,
        sig: service.signing.sign(&msg).to_bytes().to_vec(),
    });
    Some(c)
}

/// Service: keeps `path` holding a valid companion of `service`.
pub fn companion_refresh(service: &Identity, path: &Path, now_s: u64) {
    let prev = std::fs::read(path)
        .ok()
        .and_then(|b| unprotect(&b))
        .and_then(|b| companion_decode(&b));
    if let Some(c) = companion_issue(service, prev.as_ref(), now_s) {
        match protect(&companion_encode(&c)) {
            Ok(blob) => {
                if let Err(e) = archdesk_config::write_atomic(path, &blob) {
                    tracing::warn!(error = %e, "companion credentials not written");
                }
            }
            Err(e) => tracing::warn!(error = %e, "companion credentials not protected"),
        }
    }
}

/// Main window / agent: the companion credentials when valid at `now_s`,
/// else why not (agent / window logs).
pub fn companion_check(path: &Path, now_s: u64) -> Result<Identity, String> {
    let raw = std::fs::read(path).map_err(|e| match e.kind() {
        std::io::ErrorKind::NotFound => {
            format!(
                "{} not written yet (the service writes it once online)",
                path.display()
            )
        }
        _ => format!("{}: cannot be read ({e})", path.display()),
    })?;
    let plain = unprotect(&raw)
        .ok_or_else(|| format!("{}: cannot be decrypted (DPAPI scope)", path.display()))?;
    let c =
        companion_decode(&plain).ok_or_else(|| format!("{}: unknown format", path.display()))?;
    match c.cert.as_ref().map(|k| k.expires) {
        Some(e) if e > now_s => Ok(c),
        e => Err(format!(
            "{}: certificate expired ({} s ago); the service renews it",
            path.display(),
            now_s.saturating_sub(e.unwrap_or(0))
        )),
    }
}

/// Service mode: new DPAPI blobs are machine-scoped (readable by SYSTEM; the
/// files are protected by the %ProgramData%\ArchDesk ACL instead).
static MACHINE_SCOPE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_machine_scope(on: bool) {
    MACHINE_SCOPE.store(on, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(windows)]
pub(crate) fn protect(data: &[u8]) -> Result<Vec<u8>, String> {
    dpapi(data, true).ok_or_else(|| "CryptProtectData failed".to_string())
}

#[cfg(windows)]
pub(crate) fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
    dpapi(data, false)
}

#[cfg(windows)]
fn dpapi(data: &[u8], encrypt: bool) -> Option<Vec<u8>> {
    dpapi_scoped(
        data,
        encrypt,
        MACHINE_SCOPE.load(std::sync::atomic::Ordering::Relaxed),
    )
}

#[cfg(windows)]
fn dpapi_scoped(data: &[u8], encrypt: bool, machine_scope: bool) -> Option<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_LOCAL_MACHINE, CRYPTPROTECT_UI_FORBIDDEN,
        CryptProtectData, CryptUnprotectData,
    };
    let machine = if machine_scope {
        CRYPTPROTECT_LOCAL_MACHINE
    } else {
        0
    };
    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(data.len()).ok()?,
        pbData: data.as_ptr().cast_mut(),
    };
    let entropy = CRYPT_INTEGER_BLOB {
        cbData: ENTROPY.len() as u32,
        pbData: ENTROPY.as_ptr().cast_mut(),
    };
    let mut out = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    // SAFETY: input/entropy point to live buffers (DPAPI does not write to them);
    // the output buffer is allocated by DPAPI and released with LocalFree below.
    let ok = unsafe {
        if encrypt {
            CryptProtectData(
                &input,
                std::ptr::null(),
                &entropy,
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN | machine,
                &mut out,
            )
        } else {
            CryptUnprotectData(
                &input,
                std::ptr::null_mut(),
                &entropy,
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut out,
            )
        }
    };
    if ok == 0 || out.pbData.is_null() {
        return None;
    }
    // SAFETY: DPAPI returned cbData bytes at pbData.
    let v = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec();
    // SAFETY: allocated by DPAPI with LocalAlloc.
    unsafe { LocalFree(out.pbData.cast()) };
    Some(v)
}

// Non-Windows builds (CI type checks only): no DPAPI, plain bytes.
#[cfg(not(windows))]
pub(crate) fn protect(data: &[u8]) -> Result<Vec<u8>, String> {
    Ok(data.to_vec())
}

#[cfg(not(windows))]
fn protect_scoped(data: &[u8], _machine: bool) -> Result<Vec<u8>, String> {
    Ok(data.to_vec())
}

#[cfg(windows)]
fn protect_scoped(data: &[u8], machine: bool) -> Result<Vec<u8>, String> {
    dpapi_scoped(data, true, machine).ok_or_else(|| "CryptProtectData failed".to_string())
}

#[cfg(not(windows))]
pub(crate) fn unprotect(data: &[u8]) -> Option<Vec<u8>> {
    Some(data.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn companion_is_signed_by_the_service_and_renewed() {
        use ed25519_dalek::Verifier;
        let mut svc = Identity::generate();
        svc.device_id = Some(DeviceId::from_payload(4242).unwrap());
        let c = companion_issue(&svc, None, 1_000).unwrap();
        let cert = c.cert.clone().unwrap();
        assert_eq!(c.device_id, svc.device_id);
        assert_ne!(c.ed25519_pub(), svc.ed25519_pub());
        let msg = archdesk_proto::auth::companion_payload(
            svc.device_id.unwrap().get(),
            &c.ed25519_pub(),
            cert.expires,
        );
        let sig = ed25519_dalek::Signature::from_slice(&cert.sig).unwrap();
        assert!(svc.signing.verifying_key().verify(&msg, &sig).is_ok());
        // Round trip through the file encoding.
        let back = companion_decode(&companion_encode(&c)).unwrap();
        assert_eq!(back.ed25519_pub(), c.ed25519_pub());
        assert_eq!(back.x25519_pub(), c.x25519_pub());
        assert_eq!(back.cert, c.cert);
        // Still good: nothing new; close to expiry: same keys, new certificate.
        assert!(companion_issue(&svc, Some(&c), 2_000).is_none());
        let renewed = companion_issue(&svc, Some(&c), cert.expires - 3_600).unwrap();
        assert_eq!(renewed.ed25519_pub(), c.ed25519_pub());
        assert!(renewed.cert.unwrap().expires > cert.expires);
        // Another ID (service re-registered): fresh keys.
        let mut other = Identity::generate();
        other.device_id = Some(DeviceId::from_payload(77).unwrap());
        let fresh = companion_issue(&other, Some(&c), 2_000).unwrap();
        assert_ne!(fresh.ed25519_pub(), c.ed25519_pub());
        // File round trip with expiry.
        let dir = std::env::temp_dir().join(format!("archdesk-comp-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join(COMPANION_FILE);
        companion_refresh(&svc, &path, 1_000);
        assert!(companion_check(&path, 1_000).is_ok());
        assert!(
            companion_check(&path, 1_000 + COMPANION_VALID_S)
                .err()
                .unwrap()
                .contains("expired")
        );
        assert!(
            companion_check(&dir.join("none.bin"), 1_000)
                .err()
                .unwrap()
                .contains("not written yet")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_load_and_tamper() {
        let dir = std::env::temp_dir().join(format!("archdesk-ident-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("identity.bin");
        let (mut a, created) = Identity::load_or_create(&path).unwrap();
        assert!(created);
        a.device_id = Some(DeviceId::from_payload(1234).unwrap());
        a.save(&path).unwrap();
        let raw = std::fs::read(&path).unwrap();
        #[cfg(windows)]
        assert!(
            !raw.windows(32).any(|w| w == a.signing.to_bytes()),
            "key stored in clear"
        );
        let (b, created) = Identity::load_or_create(&path).unwrap();
        assert!(!created);
        assert_eq!(b.ed25519_pub(), a.ed25519_pub());
        assert_eq!(b.x25519_pub(), a.x25519_pub());
        assert_eq!(b.device_id, a.device_id);
        // A blob that cannot be decrypted (other account / PC): an error, the
        // file is kept as it is, never replaced by a new identity.
        let mut bad = raw;
        let n = bad.len();
        bad[n - 1] ^= 0xff;
        std::fs::write(&path, &bad).unwrap();
        #[cfg(windows)]
        {
            let e = Identity::load_or_create(&path).err().expect("must refuse");
            assert!(e.contains("--reset-identity"), "{e}");
            assert_eq!(std::fs::read(&path).unwrap(), bad, "file untouched");
            assert!(file_status(&path).starts_with("ERROR"));
            // Explicit reset: moved aside, then a fresh identity.
            let aside = reset(&path).unwrap().unwrap();
            assert_eq!(std::fs::read(&aside).unwrap(), bad);
            let (c, created) = Identity::load_or_create(&path).unwrap();
            assert!(created);
            assert_ne!(c.ed25519_pub(), a.ed25519_pub());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An in-place update keeps the service identity: the next install's
    /// staged identity (another account's, e.g. SYSTEM's fresh one) never
    /// replaces the existing one; a broken one stops the install untouched.
    #[test]
    fn service_identity_survives_updates() {
        let dir = std::env::temp_dir().join(format!("archdesk-upd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dst = dir.join("identity.bin");
        let blob = |i: &Identity| protect(&i.encode()).unwrap();
        let mut a = Identity::generate();
        a.device_id = Some(DeviceId::from_payload(49_249_666).unwrap());
        let mut b = Identity::generate();
        b.device_id = Some(DeviceId::from_payload(905_493).unwrap());
        // First install: the staged identity becomes the service's.
        let n = install_keep(&dst, Some(&blob(&a)), false).unwrap();
        assert!(n.contains("new service identity"), "{n}");
        // Update from another account (different staged identity): kept.
        let n = install_keep(&dst, Some(&blob(&b)), false).unwrap();
        assert!(n.contains("kept"), "{n}");
        let now = Identity::load(&dst).unwrap().unwrap();
        assert_eq!(now.ed25519_pub(), a.ed25519_pub());
        assert_eq!(now.device_id, a.device_id);
        // Update without a staged identity: kept as well.
        install_keep(&dst, None, false).unwrap();
        assert_eq!(
            Identity::load(&dst).unwrap().unwrap().device_id,
            a.device_id
        );
        #[cfg(windows)]
        {
            // Unreadable existing identity: refused, file untouched.
            let mut raw = std::fs::read(&dst).unwrap();
            let k = raw.len() - 1;
            raw[k] ^= 0xff;
            std::fs::write(&dst, &raw).unwrap();
            assert!(install_keep(&dst, Some(&blob(&b)), false).is_err());
            assert_eq!(std::fs::read(&dst).unwrap(), raw);
            // Explicit reset: moved aside, the staged one is installed.
            let n = install_keep(&dst, Some(&blob(&b)), true).unwrap();
            assert!(n.contains("new service identity"), "{n}");
            assert_eq!(
                Identity::load(&dst).unwrap().unwrap().device_id,
                b.device_id
            );
            let kept = std::fs::read_dir(&dir).unwrap().flatten().any(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with("identity.bin.bad-")
            });
            assert!(kept, "old file kept aside");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--adopt-id`: keys stay, the ID changes, a backup of the old file is
    /// kept; a missing or unreadable identity is refused.
    #[test]
    fn adopt_id_keeps_keys_and_backs_up() {
        let dir = std::env::temp_dir().join(format!("archdesk-adopt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("identity.bin");
        let target = DeviceId::from_payload(77_676_471).unwrap();
        assert!(adopt_id(&path, target, false).is_err(), "no identity");
        let mut a = Identity::generate();
        a.device_id = Some(DeviceId::from_payload(905_493).unwrap());
        a.save(&path).unwrap();
        let before = std::fs::read(&path).unwrap();
        let bak = adopt_id(&path, target, false).unwrap();
        assert_eq!(std::fs::read(&bak).unwrap(), before);
        let b = Identity::load(&path).unwrap().unwrap();
        assert_eq!(b.device_id, Some(target));
        assert_eq!(b.ed25519_pub(), a.ed25519_pub());
        assert_eq!(b.x25519_pub(), a.x25519_pub());
        let d = describe(&b);
        assert!(d.contains(&target.to_string()));
        assert!(
            !d.contains(
                &a.signing
                    .to_bytes()
                    .iter()
                    .map(|x| format!("{x:02x}"))
                    .collect::<String>()
            ),
            "no private key printed"
        );
        #[cfg(windows)]
        {
            // Machine scope (service file) round trip.
            adopt_id(&path, target, true).unwrap();
            assert_eq!(
                Identity::load(&path).unwrap().unwrap().device_id,
                Some(target)
            );
            // Unreadable file: refused, untouched.
            let mut raw = std::fs::read(&path).unwrap();
            let k = raw.len() - 1;
            raw[k] ^= 0xff;
            std::fs::write(&path, &raw).unwrap();
            assert!(adopt_id(&path, target, false).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), raw);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// v1 files of earlier builds load; later versions with extensions load
    /// (forward compatible); garbage is refused; machine-scope DPAPI round trip.
    #[test]
    fn format_versions_and_machine_scope() {
        let mut a = Identity::generate();
        a.device_id = Some(DeviceId::from_payload(4924).unwrap());
        // Exactly what builds up to 1.11 wrote.
        let v1 = a.encode();
        assert_eq!(v1.len(), CORE_LEN);
        assert_eq!(v1[4], 1);
        let back = Identity::decode(&v1).unwrap();
        assert_eq!(back.ed25519_pub(), a.ed25519_pub());
        assert_eq!(back.device_id, a.device_id);
        // A future v2 with an unknown extension (tag 9, 3 bytes).
        let mut v2 = v1.clone();
        v2[4] = 2;
        v2.extend_from_slice(&[9, 3, 0, 1, 2, 3]);
        let f = Identity::decode(&v2).unwrap();
        assert_eq!(f.x25519_pub(), a.x25519_pub());
        assert_eq!(f.device_id, a.device_id);
        // Broken extension / short / wrong magic / version 0: refused.
        let mut broken = v2.clone();
        broken.truncate(v2.len() - 1);
        assert!(Identity::decode(&broken).is_none());
        assert!(Identity::decode(&v1[..72]).is_none());
        let mut m = v1.clone();
        m[0] = b'X';
        assert!(Identity::decode(&m).is_none());
        let mut z = v1.clone();
        z[4] = 0;
        assert!(Identity::decode(&z).is_none());
        #[cfg(windows)]
        {
            // The service's machine-scope blob decrypts without the flag too.
            let blob = dpapi_scoped(&v1, true, true).unwrap();
            assert_eq!(unprotect(&blob).unwrap(), v1);
        }
    }
}
