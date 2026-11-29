//! Owner-side tools (never needed on a user PC):
//! `--gen-update-key <path>` writes a new Ed25519 seed (64 hex characters)
//! to a NEW file with an owner-only DACL and prints only the public key;
//! `--sign-update --key <seed file> --file <exe> --url <https url>
//! [--version v] [--out manifest.txt]` prints / writes a v2 manifest. The
//! version defaults to the target exe's own `ProductVersion` resource (set
//! from Cargo.toml by build.rs; nothing is executed). The private key is
//! never printed.

use std::path::Path;

use ed25519_dalek::{Signer, SigningKey};

use super::{signed_message_v2, to_hex, version_ok};

fn seed_of(text: &str) -> Result<SigningKey, String> {
    let k = text
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .ok_or("the key file is empty")?;
    let b: [u8; 32] = super::hex(k)
        .and_then(|b| b.try_into().ok())
        .ok_or("the key file must hold 64 hex characters (an Ed25519 seed)")?;
    Ok(SigningKey::from_bytes(&b))
}

/// Public key (hex) of a seed.
pub fn public_hex(sk: &SigningKey) -> String {
    to_hex(&sk.verifying_key().to_bytes())
}

/// Creates `path` (fails if it exists) with an owner-only, protected DACL
/// and writes `data`.
fn create_private(path: &Path, data: &[u8]) -> Result<(), String> {
    use std::os::windows::io::FromRawHandle;
    use windows_sys::Win32::Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::{CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL};
    let sid = crate::svc_stage::current_user_sid()?;
    // Same SID check as the staging folders; owner = full control, nobody else.
    crate::svc_stage::stage_sddl(&sid)?;
    let sddl = format!("O:{sid}D:P(A;;FA;;;{sid})");
    let w = crate::service_win::wide(&path.to_string_lossy());
    let h = crate::service_win::with_sd(&sddl, |sd| {
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        // SAFETY: valid NUL-terminated path; the attributes live for the call;
        // CREATE_NEW never opens an existing file.
        unsafe {
            CreateFileW(
                w.as_ptr(),
                GENERIC_WRITE,
                0,
                &sa,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        }
    })?;
    if h == INVALID_HANDLE_VALUE || h.is_null() {
        let e = std::io::Error::last_os_error();
        return Err(if e.kind() == std::io::ErrorKind::AlreadyExists {
            format!(
                "{} already exists: refusing to overwrite a key",
                path.display()
            )
        } else {
            format!("{}: {e}", path.display())
        });
    }
    // SAFETY: a file handle we own; File closes it.
    let mut f = unsafe { std::fs::File::from_raw_handle(h) };
    use std::io::Write;
    f.write_all(data)
        .and_then(|()| f.sync_all())
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// `--gen-update-key <path>`: a new seed in a new owner-only file; returns
/// the public key (hex). Refuses an existing file.
pub fn gen_key(path: &Path) -> Result<String, String> {
    if std::fs::symlink_metadata(path).is_ok() {
        return Err(format!(
            "{} already exists: refusing to overwrite a key",
            path.display()
        ));
    }
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|e| format!("OS RNG: {e}"))?;
    let sk = SigningKey::from_bytes(&seed);
    let text = format!(
        "# ArchDesk update signing key (Ed25519 seed). Keep private, never commit.\n{}\n",
        to_hex(&seed)
    );
    seed.fill(0);
    create_private(path, text.as_bytes())?;
    Ok(public_hex(&sk))
}

/// `ProductVersion` string resource of an exe (build.rs writes the Cargo
/// version there).
pub fn exe_version(exe: &Path) -> Result<String, String> {
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileVersionInfoSizeW, GetFileVersionInfoW, VerQueryValueW,
    };
    let w = crate::service_win::wide(&exe.to_string_lossy());
    let mut ignored = 0u32;
    // SAFETY: valid NUL-terminated path.
    let n = unsafe { GetFileVersionInfoSizeW(w.as_ptr(), &mut ignored) };
    if n == 0 {
        return Err(format!(
            "{}: no version resource (pass --version)",
            exe.display()
        ));
    }
    let mut buf = vec![0u8; n as usize];
    // SAFETY: buffer of the size the API asked for.
    if unsafe { GetFileVersionInfoW(w.as_ptr(), 0, n, buf.as_mut_ptr().cast()) } == 0 {
        return Err(format!("{}: version resource unreadable", exe.display()));
    }
    let q = crate::service_win::wide("\\StringFileInfo\\040904B0\\ProductVersion");
    let mut p: *mut core::ffi::c_void = std::ptr::null_mut();
    let mut len = 0u32;
    // SAFETY: `buf` holds the version block; the returned pointer points
    // into it (UTF-16, `len` characters incl. the NUL) and is read while
    // `buf` lives.
    let s = unsafe {
        if VerQueryValueW(buf.as_ptr().cast(), q.as_ptr(), &mut p, &mut len) == 0
            || p.is_null()
            || len == 0
        {
            return Err(format!(
                "{}: no ProductVersion (pass --version)",
                exe.display()
            ));
        }
        let sl = std::slice::from_raw_parts(p.cast::<u16>(), len as usize);
        String::from_utf16_lossy(sl)
    };
    let v = s.trim_end_matches('\0').trim().to_owned();
    if !version_ok(&v) {
        return Err(format!("{}: unusable version {v:?}", exe.display()));
    }
    Ok(v)
}

/// A v2 manifest for `file` at `url`, signed with the seed in `key_text`.
pub fn manifest(key_text: &str, file: &Path, url: &str, version: &str) -> Result<String, String> {
    if !url.starts_with("https://") || super::url_host(url).is_none() {
        return Err("--url must be an https URL".into());
    }
    if !version_ok(version) {
        return Err(format!("unusable version {version:?}"));
    }
    let sk = seed_of(key_text)?;
    let (sha, size) = super::install::sha256_file(file)?;
    let sig = sk.sign(signed_message_v2(version, url, &sha, size).as_bytes());
    Ok(format!(
        "# ArchDesk update manifest (format 2)\nversion = {version}\nurl = {url}\nsha256 = {sha}\nsize = {size}\nsig = {}\n",
        to_hex(&sig.to_bytes())
    ))
}

/// `--sign-update`: reads the key, signs, prints or writes the manifest.
pub fn sign(
    key: &Path,
    file: &Path,
    url: &str,
    version: Option<&str>,
    out: Option<&Path>,
) -> Result<String, String> {
    let key_text = std::fs::read_to_string(key).map_err(|e| format!("{}: {e}", key.display()))?;
    let version = match version {
        Some(v) => v.to_owned(),
        None => exe_version(file)?,
    };
    let m = manifest(&key_text, file, url, &version)?;
    if let Some(o) = out {
        std::fs::write(o, &m).map_err(|e| format!("{}: {e}", o.display()))?;
    }
    Ok(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> std::path::PathBuf {
        let mut r = [0u8; 4];
        getrandom::fill(&mut r).unwrap();
        let d = std::env::temp_dir().join(format!(
            "archdesk-pub-{name}-{}-{}",
            std::process::id(),
            to_hex(&r)
        ));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// `--gen-update-key` writes a seed once and never overwrites it; the
    /// printed public key belongs to the stored seed.
    #[test]
    fn gen_key_refuses_to_overwrite() {
        let d = tmp("gen");
        let k = d.join("update.key");
        let public = gen_key(&k).unwrap();
        let text = std::fs::read_to_string(&k).unwrap();
        assert_eq!(public_hex(&seed_of(&text).unwrap()), public);
        assert!(
            !text.contains(&public),
            "the file holds the seed, not the public key"
        );
        let err = gen_key(&k).unwrap_err();
        assert!(err.contains("refusing to overwrite"), "{err}");
        assert_eq!(std::fs::read_to_string(&k).unwrap(), text, "unchanged");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `--sign-update` output verifies with the matching public key only.
    #[test]
    fn signed_manifest_verifies_with_the_matching_key() {
        let d = tmp("sign");
        let key = d.join("update.key");
        let public = gen_key(&key).unwrap();
        let exe = d.join("ArchDesk-9.0.0.exe");
        std::fs::write(&exe, b"pretend exe").unwrap();
        let url = "https://desk.example.org/archdesk/dl/updates/ArchDesk-9.0.0.exe";
        let out = d.join("manifest.txt");
        let m = sign(&key, &exe, url, Some("9.0.0"), Some(&out)).unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), m);
        let key_text = std::fs::read_to_string(&key).unwrap();
        let seed_line = key_text
            .lines()
            .find(|l| !l.trim().is_empty() && !l.starts_with('#'))
            .unwrap();
        assert!(
            !m.contains(seed_line.trim()),
            "never prints the private key"
        );
        let src =
            crate::updates::Source::of("https://desk.example.org/archdesk/dl/updates/manifest.txt")
                .unwrap();
        let u = crate::updates::evaluate(&m, &public, &src, "1.0.0")
            .unwrap()
            .unwrap();
        let (sha, size) = crate::updates::install::sha256_file(&exe).unwrap();
        assert_eq!((u.version.as_str(), u.url.as_str()), ("9.0.0", url));
        assert_eq!((u.sha256.clone(), u.size), (sha, Some(size)));
        assert_eq!(crate::updates::install::verify_file(&exe, &u), Ok(()));
        // Another key does not verify it.
        let other = d.join("other.key");
        let other_pub = gen_key(&other).unwrap();
        assert!(crate::updates::verify(&m, &other_pub).is_err());
        // Bad inputs: plain http URL, unusable version.
        assert!(
            sign(
                &key,
                &exe,
                "http://desk.example.org/x.exe",
                Some("9.0.0"),
                None
            )
            .is_err()
        );
        assert!(sign(&key, &exe, url, Some("../9"), None).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }
}
