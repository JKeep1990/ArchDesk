//! In-app updates (owner decisions 2026-11-29).
//!
//! Source: our own server. The manifest URL is derived from the effective
//! server URL (`[server] url`, else an official build's built-in server;
//! `wss://H/archdesk/ws` -> `https://H/archdesk/dl/updates/manifest.txt`,
//! [`default_manifest_url`]); `[updates] manifest_url` overrides it. No
//! domain is in the source: no server URL = no update source.
//!
//! Trust: the Ed25519 PUBLIC key is compiled into the exe
//! (`apps/archdesk/update_key.pub`, 64 hex characters). The config can not
//! change it (`[updates] public_key` is ignored with a warning). An empty key
//! file = "this build has no update key" ([`UpdErr::NoKey`], shown in
//! Settings > About; no request is made).
//!
//! Manifest (text, one `key = value` per line, `#` comments):
//! `version`, `url` (https download), `sha256` (of the file), optional
//! `size` (bytes), `sig` = Ed25519 over
//! v1 (no `size`): `"archdesk-update-v1\n{version}\n{url}\n{sha256}"`,
//! v2 (with `size`): `"archdesk-update-v2\n{version}\n{url}\n{sha256}\n{size}"`.
//! An update is offered only when it is signed, its version is NEWER than
//! the running one (equal or lower = up to date: a replayed old manifest
//! cannot downgrade) and its download host equals the manifest host.
//!
//! Download, verification and the exe swap: [`install`]; owner-side key and
//! manifest tools: [`publish`].

use std::cmp::Ordering;
use std::sync::Mutex;

use ed25519_dalek::{Signature, Verifier, VerifyingKey};

pub mod install;
pub mod publish;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    pub version: String,
    pub url: String,
    pub sha256: String,
    /// v2 manifests: exact file size (signed).
    pub size: Option<u64>,
}

fn field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().find_map(|l| {
        let (k, v) = l.split_once('=')?;
        (k.trim() == key).then(|| v.trim().trim_matches('"'))
    })
}

fn hex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

/// Lower-case hex of `b`.
pub fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Signed message of a manifest.
pub fn signed_message(version: &str, url: &str, sha256: &str) -> String {
    format!("archdesk-update-v1\n{version}\n{url}\n{sha256}")
}

/// Signed message of a v2 manifest (with the file size).
pub fn signed_message_v2(version: &str, url: &str, sha256: &str, size: u64) -> String {
    format!("archdesk-update-v2\n{version}\n{url}\n{sha256}\n{size}")
}

/// A version string that is safe as a folder name and in messages.
fn version_ok(v: &str) -> bool {
    !v.is_empty()
        && v.len() <= 32
        && v.starts_with(|c: char| c.is_ascii_digit())
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+'))
}

/// Parses and verifies a manifest with the configured public key.
pub fn verify(text: &str, public_key_hex: &str) -> Result<Update, String> {
    let key: [u8; 32] = hex(public_key_hex)
        .and_then(|k| k.try_into().ok())
        .ok_or("updates.public_key must be 64 hex characters")?;
    let key = VerifyingKey::from_bytes(&key).map_err(|e| e.to_string())?;
    let get = |k: &str| field(text, k).ok_or_else(|| format!("manifest without '{k}'"));
    let (version, url, sha) = (get("version")?, get("url")?, get("sha256")?);
    if !url.starts_with("https://") {
        return Err("update url must be https".into());
    }
    if sha.len() != 64 || hex(sha).is_none() {
        return Err("manifest sha256 malformed".into());
    }
    if !version_ok(version) {
        return Err("manifest version malformed".into());
    }
    let size = match field(text, "size") {
        Some(s) => Some(
            s.parse::<u64>()
                .map_err(|_| "manifest size malformed".to_string())?,
        ),
        None => None,
    };
    let sig: [u8; 64] = hex(get("sig")?)
        .and_then(|s| s.try_into().ok())
        .ok_or("manifest signature malformed")?;
    let msg = match size {
        Some(n) => signed_message_v2(version, url, sha, n),
        None => signed_message(version, url, sha),
    };
    key.verify(msg.as_bytes(), &Signature::from_bytes(&sig))
        .map_err(|_| "manifest signature does not verify".to_string())?;
    Ok(Update {
        version: version.to_owned(),
        url: url.to_owned(),
        sha256: sha.to_ascii_lowercase(),
        size,
    })
}

/// Semantic version order: numeric `major.minor.patch` (missing parts = 0),
/// a pre-release (`-rc.1`) sorts before its release, build metadata (`+x`)
/// is ignored.
pub fn cmp_versions(a: &str, b: &str) -> Ordering {
    fn parts(s: &str) -> (Vec<u64>, Option<Vec<String>>) {
        let s = s.trim().split('+').next().unwrap_or("");
        let (core, pre) = match s.split_once('-') {
            Some((c, p)) => (c, Some(p)),
            None => (s, None),
        };
        let mut nums: Vec<u64> = core
            .split('.')
            .map(|x| x.trim().parse().unwrap_or(0))
            .collect();
        nums.resize(nums.len().max(3), 0);
        (nums, pre.map(|p| p.split('.').map(str::to_owned).collect()))
    }
    let ((ca, pa), (cb, pb)) = (parts(a), parts(b));
    let n = ca.len().max(cb.len());
    let at = |v: &Vec<u64>, i: usize| v.get(i).copied().unwrap_or(0);
    for i in 0..n {
        match at(&ca, i).cmp(&at(&cb, i)) {
            Ordering::Equal => {}
            o => return o,
        }
    }
    match (pa, pb) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(x), Some(y)) => {
            for (p, q) in x.iter().zip(&y) {
                let o = match (p.parse::<u64>(), q.parse::<u64>()) {
                    (Ok(m), Ok(n)) => m.cmp(&n),
                    (Ok(_), Err(_)) => Ordering::Less,
                    (Err(_), Ok(_)) => Ordering::Greater,
                    _ => p.cmp(q),
                };
                if o != Ordering::Equal {
                    return o;
                }
            }
            x.len().cmp(&y.len())
        }
    }
}

/// `a > b` for dotted versions ("0.10.0" > "0.9.3").
pub fn newer(a: &str, b: &str) -> bool {
    cmp_versions(a, b) == Ordering::Greater
}

/// Splits `scheme://authority/path` (no user info). `None` = not a URL.
fn split_url(url: &str) -> Option<(String, &str, &str)> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let (auth, path) = match rest.find(['/', '?', '#']) {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, "/"),
    };
    if auth.is_empty() || auth.contains('@') {
        return None;
    }
    Some((scheme.to_ascii_lowercase(), auth, path))
}

/// Lower-case host of a URL (no port, IPv6 brackets kept).
pub fn url_host(url: &str) -> Option<String> {
    let (_, auth, _) = split_url(url)?;
    let host = if auth.starts_with('[') {
        &auth[..=auth.find(']')?]
    } else {
        auth.rsplit_once(':').map_or(auth, |(h, _)| h)
    };
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// Default manifest URL for a signaling URL: `wss://H[:port]/<prefix>/ws`
/// -> `https://H[:port]/<prefix>/dl/updates/manifest.txt` (the nginx
/// download area next to the signaling path). `None` = no server or a path
/// that does not end in `/ws` (then only `[updates] manifest_url` works).
pub fn default_manifest_url(server_url: &str) -> Option<String> {
    let (scheme, auth, path) = split_url(server_url)?;
    let scheme = match scheme.as_str() {
        "wss" | "https" => "https",
        "ws" | "http" => "http",
        _ => return None,
    };
    let path = path.split(['?', '#']).next().unwrap_or("");
    let prefix = path.trim_end_matches('/').strip_suffix("/ws")?;
    Some(format!("{scheme}://{auth}{prefix}/dl/updates/manifest.txt"))
}

/// Plain http only to this PC (local test servers); everything else https.
fn loopback(host: &str) -> bool {
    let h = host.trim_matches(['[', ']']);
    h == "localhost"
        || h.parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Where the manifest is fetched from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source {
    pub manifest_url: String,
    /// The download URL must be on this host (= the manifest host).
    pub host: String,
}

impl Source {
    pub fn of(manifest_url: &str) -> Result<Source, UpdErr> {
        let url = manifest_url.trim();
        let host = url_host(url).ok_or(UpdErr::NoSource)?;
        let (scheme, _, _) = split_url(url).ok_or(UpdErr::NoSource)?;
        if scheme != "https" && !(scheme == "http" && loopback(&host)) {
            return Err(UpdErr::Manifest("the manifest URL must be https".into()));
        }
        Ok(Source {
            manifest_url: url.to_owned(),
            host,
        })
    }
}

/// The effective source: `[updates] manifest_url`, else derived from the
/// server URL. The config override also sets the host downloads must use.
pub fn source(
    cfg: &archdesk_config::config::UpdatesConfig,
    server_url: &str,
) -> Result<Source, UpdErr> {
    let url = if cfg.manifest_url.trim().is_empty() {
        default_manifest_url(server_url).ok_or(UpdErr::NoSource)?
    } else {
        cfg.manifest_url.trim().to_owned()
    };
    Source::of(&url)
}

/// The built-in key file (empty until the owner fills it).
const BUILTIN_KEY_FILE: &str = include_str!("../update_key.pub");

/// The trusted public key (hex) compiled into this exe: the first line that
/// is not empty or a `#` comment.
pub fn builtin_key() -> Result<&'static str, UpdErr> {
    key_of(BUILTIN_KEY_FILE)
}

fn key_of(file: &str) -> Result<&str, UpdErr> {
    let k = file
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .ok_or(UpdErr::NoKey)?;
    let bytes: [u8; 32] = hex(k)
        .and_then(|b| b.try_into().ok())
        .ok_or(UpdErr::BadKey)?;
    VerifyingKey::from_bytes(&bytes).map_err(|_| UpdErr::BadKey)?;
    Ok(k)
}

/// Why an update step failed (localised by [`UpdErr::text`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdErr {
    /// This build has no update key.
    NoKey,
    /// The built-in key is not a valid Ed25519 key.
    BadKey,
    /// Neither `[server] url` nor `[updates] manifest_url` gives a source.
    NoSource,
    /// Network / HTTP error (detail).
    Net(String),
    /// Manifest not trusted: format or signature (detail).
    Manifest(String),
    /// Download URL host differs from the manifest host.
    Host,
    Hash,
    Size,
    TooLarge,
    /// The exe folder is not writable (folder).
    NotWritable(String),
    /// Saving the download failed (detail).
    File(String),
    /// Replacing the exe failed (detail); the old one is in place.
    Install(String),
    /// The new process did not confirm its window in time; rolled back.
    NoAck,
}

impl UpdErr {
    pub fn text(&self) -> String {
        use crate::strings::{S, tr, trf};
        match self {
            UpdErr::NoKey => tr(S::UpdNoKey).into(),
            UpdErr::BadKey => tr(S::UpdBadKey).into(),
            UpdErr::NoSource => tr(S::UpdNoSource).into(),
            UpdErr::Net(d) => trf(S::UpdErrNet, &[d]),
            UpdErr::Manifest(d) => trf(S::UpdErrManifest, &[d]),
            UpdErr::Host => tr(S::UpdErrHost).into(),
            UpdErr::Hash => tr(S::UpdErrHash).into(),
            UpdErr::Size => tr(S::UpdErrSize).into(),
            UpdErr::TooLarge => tr(S::UpdErrTooLarge).into(),
            UpdErr::NotWritable(d) => trf(S::UpdErrNotWritable, &[d]),
            UpdErr::File(d) => trf(S::UpdErrFile, &[d]),
            UpdErr::Install(d) => trf(S::UpdErrInstall, &[d]),
            UpdErr::NoAck => tr(S::UpdErrNoAck).into(),
        }
    }

    /// Configuration states (not a failure of a running update).
    pub fn is_setup(&self) -> bool {
        matches!(self, UpdErr::NoKey | UpdErr::BadKey | UpdErr::NoSource)
    }
}

/// Upper bound of a manifest.
const MAX_MANIFEST: usize = 16 * 1024;

/// A fetched manifest checked against `key`, the source host rule and the
/// running version: `Ok(None)` = up to date (equal or older = never offered).
pub fn evaluate(
    text: &str,
    key: &str,
    src: &Source,
    running: &str,
) -> Result<Option<Update>, UpdErr> {
    let u = verify(text, key).map_err(UpdErr::Manifest)?;
    if url_host(&u.url).as_deref() != Some(src.host.as_str()) {
        return Err(UpdErr::Host);
    }
    Ok(newer(&u.version, running).then_some(u))
}

fn fetch(src: &Source) -> Result<String, UpdErr> {
    // User-Agent `ArchDesk/<version>` (net_win), no other headers: nothing
    // identifying (no ID, no hardware hint).
    let (status, body) =
        crate::net_win::http(&src.manifest_url, "GET", "", &[]).map_err(UpdErr::Net)?;
    if status != 200 {
        return Err(UpdErr::Net(format!("HTTP {status}")));
    }
    if body.len() > MAX_MANIFEST {
        return Err(UpdErr::Manifest("too large".into()));
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

fn check_typed(src: &Source, key: &str) -> Result<Option<Update>, UpdErr> {
    let text = fetch(src)?;
    evaluate(&text, key, src, env!("CARGO_PKG_VERSION"))
}

/// One manifest check against `url` and `public_key` (CLI `--check-update`
/// and the tests): `Ok(None)` = up to date.
pub fn check(url: &str, public_key: &str) -> Result<Option<Update>, String> {
    if url.trim().is_empty() || public_key.trim().is_empty() {
        return Err("no update source configured ([updates] manifest_url and public_key)".into());
    }
    let src = Source::of(url).map_err(|e| e.text())?;
    check_typed(&src, public_key).map_err(|e| e.text())
}

/// `[updates] public_key` in the config is never used (the key is built
/// in): logged once per process.
pub fn warn_config_key(cfg: &archdesk_config::config::UpdatesConfig) {
    static WARNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !cfg.public_key.trim().is_empty() && !WARNED.swap(true, std::sync::atomic::Ordering::Relaxed)
    {
        tracing::warn!(
            "[updates] public_key is ignored: the update key is built into ArchDesk.exe and cannot be changed by the config"
        );
    }
}

/// The check behind the background timer and Settings > About.
pub fn check_now(cfg: &archdesk_config::config::ClientConfig) -> Result<Option<Update>, UpdErr> {
    warn_config_key(&cfg.updates);
    let key = builtin_key()?;
    let src = source(&cfg.updates, &cfg.server.effective_url())?;
    check_typed(&src, key)
}

// ------------------------------------------------------------------ state

/// What the update flow is doing (one per process; the main window shows
/// it as a banner, Settings > About as text).
#[derive(Debug, Clone, PartialEq, Default)]
pub enum Phase {
    #[default]
    Idle,
    Checking,
    UpToDate,
    /// A check failed (shown in Settings only; the background check is silent).
    CheckFailed(UpdErr),
    Available(Update),
    Downloading {
        version: String,
        done: u64,
        total: Option<u64>,
    },
    Verifying(String),
    /// Downloaded and verified; waits for the click (session / call running).
    Ready(Update, std::path::PathBuf),
    Installing(String),
    /// The new version confirmed its window: this process exits.
    Restarting(String),
    /// A download / install step failed; `retry` offers it again.
    Failed {
        err: UpdErr,
        retry: Option<Update>,
    },
    /// This process was started by an update (notice in the main window).
    Updated(String),
}

impl Phase {
    /// A download or install is running (no new check / click).
    pub fn working(&self) -> bool {
        matches!(
            self,
            Phase::Downloading { .. }
                | Phase::Verifying(_)
                | Phase::Installing(_)
                | Phase::Restarting(_)
        )
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct State {
    pub phase: Phase,
    /// Wall clock (ms) of the last finished check.
    pub last_check_ms: Option<u64>,
    /// The service still runs an older exe after an update (reason).
    pub service_stale: Option<String>,
    /// The "Updated to" / service notice was hidden by the user.
    pub dismissed: bool,
}

static STATE: Mutex<State> = Mutex::new(State {
    phase: Phase::Idle,
    last_check_ms: None,
    service_stale: None,
    dismissed: false,
});

pub fn state() -> State {
    STATE.lock().map(|s| s.clone()).unwrap_or_default()
}

pub fn with_state<R>(f: impl FnOnce(&mut State) -> R) -> R {
    match STATE.lock() {
        Ok(mut s) => f(&mut s),
        Err(p) => f(&mut p.into_inner()),
    }
}

/// The result of a check becomes the phase (a running download / install
/// or a ready file is kept).
pub fn apply_check(s: &mut State, r: Result<Option<Update>, UpdErr>, now_ms: u64) {
    s.last_check_ms = Some(now_ms);
    if s.phase.working() || matches!(s.phase, Phase::Ready(..)) {
        return;
    }
    s.phase = match r {
        Ok(Some(u)) => Phase::Available(u),
        Ok(None) => match &s.phase {
            Phase::Updated(v) => Phase::Updated(v.clone()),
            _ => Phase::UpToDate,
        },
        Err(e) => Phase::CheckFailed(e),
    };
}

/// `--updated-from <old version>` / `--update-ack <event>` of this run.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Startup {
    pub updated_from: Option<String>,
    pub ack: Option<String>,
}

static STARTUP: Mutex<Startup> = Mutex::new(Startup {
    updated_from: None,
    ack: None,
});

pub fn set_startup(s: Startup) {
    if let Ok(mut g) = STARTUP.lock() {
        *g = s;
    }
}

pub fn startup() -> Startup {
    STARTUP.lock().map(|s| s.clone()).unwrap_or_default()
}

/// Set while this process closes for an update (no notifier start on close).
pub static EXITING_FOR_UPDATE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    fn manifest(sk: &SigningKey, version: &str, url: &str) -> String {
        let sha = "ab".repeat(32);
        let sig = sk.sign(signed_message(version, url, &sha).as_bytes());
        let sig: String = sig.to_bytes().iter().map(|b| format!("{b:02x}")).collect();
        format!("version = {version}\nurl = {url}\nsha256 = {sha}\nsig = {sig}\n")
    }

    #[test]
    fn manifests_are_verified_before_anything_is_offered() {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let pk: String = sk
            .verifying_key()
            .to_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let m = manifest(&sk, "9.9.9", "https://example.org/ArchDesk-9.9.9.zip");
        let u = verify(&m, &pk).unwrap();
        assert_eq!(u.version, "9.9.9");
        // Tampered url / version, foreign key, plain http: refused.
        assert!(verify(&m.replace("example.org", "evil.example"), &pk).is_err());
        assert!(verify(&m.replace("9.9.9", "9.9.8"), &pk).is_err());
        let other = SigningKey::from_bytes(&[8u8; 32]);
        assert!(verify(&manifest(&other, "9.9.9", "https://example.org/x"), &pk).is_err());
        assert!(verify(&manifest(&sk, "9.9.9", "http://example.org/x"), &pk).is_err());
        assert!(verify(&m, "00").is_err());
        assert!(newer("0.10.0", "0.9.3") && !newer("0.1.0", "0.1.0"));
        assert!(
            check("", "").is_err(),
            "nothing configured: no request at all"
        );
    }
}

#[cfg(test)]
mod update_rule_tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    /// A throwaway key for this test run (never written anywhere).
    fn test_key() -> (SigningKey, String) {
        let mut seed = [0u8; 32];
        getrandom::fill(&mut seed).unwrap();
        let sk = SigningKey::from_bytes(&seed);
        let pk = to_hex(&sk.verifying_key().to_bytes());
        (sk, pk)
    }

    fn v2(sk: &SigningKey, version: &str, url: &str, size: u64) -> String {
        let sha = "cd".repeat(32);
        let sig = sk.sign(signed_message_v2(version, url, &sha, size).as_bytes());
        format!(
            "# test\nversion = {version}\nurl = {url}\nsha256 = {sha}\nsize = {size}\nsig = {}\n",
            to_hex(&sig.to_bytes())
        )
    }

    fn src() -> Source {
        Source::of("https://desk.example.org/archdesk/dl/updates/manifest.txt").unwrap()
    }

    const URL: &str = "https://desk.example.org/archdesk/dl/updates/ArchDesk-2.0.0.exe";

    #[test]
    fn v2_manifest_verifies_and_only_newer_is_offered() {
        let (sk, pk) = test_key();
        let m = v2(&sk, "2.0.0", URL, 1234);
        let u = evaluate(&m, &pk, &src(), "1.9.9").unwrap().unwrap();
        assert_eq!((u.version.as_str(), u.size), ("2.0.0", Some(1234)));
        // Equal or lower = up to date (a replayed old manifest never downgrades).
        assert_eq!(evaluate(&m, &pk, &src(), "2.0.0").unwrap(), None);
        assert_eq!(evaluate(&m, &pk, &src(), "2.0.1").unwrap(), None);
        assert_eq!(evaluate(&m, &pk, &src(), "10.0.0").unwrap(), None);
        // The signed size can not be changed or dropped (v2 -> v1).
        assert!(matches!(
            evaluate(
                &m.replace("size = 1234", "size = 1235"),
                &pk,
                &src(),
                "1.0.0"
            ),
            Err(UpdErr::Manifest(_))
        ));
        let no_size: String = m
            .lines()
            .filter(|l| !l.starts_with("size"))
            .map(|l| format!("{l}\n"))
            .collect();
        assert!(matches!(
            evaluate(&no_size, &pk, &src(), "1.0.0"),
            Err(UpdErr::Manifest(_))
        ));
        // Another key: refused.
        let (_, other) = test_key();
        assert!(matches!(
            evaluate(&m, &other, &src(), "1.0.0"),
            Err(UpdErr::Manifest(_))
        ));
        // A v1 manifest (no size) still verifies.
        let sha = "cd".repeat(32);
        let sig = sk.sign(signed_message("2.0.0", URL, &sha).as_bytes());
        let m1 = format!(
            "version = 2.0.0\nurl = {URL}\nsha256 = {sha}\nsig = {}\n",
            to_hex(&sig.to_bytes())
        );
        assert_eq!(
            evaluate(&m1, &pk, &src(), "1.0.0").unwrap().unwrap().size,
            None
        );
        // Versions that are unsafe as a folder name are refused even when signed.
        let bad = v2(&sk, "..\\x", URL, 1);
        assert!(evaluate(&bad, &pk, &src(), "1.0.0").is_err());
    }

    #[test]
    fn download_must_be_https_on_the_manifest_host() {
        let (sk, pk) = test_key();
        let other_host = v2(&sk, "2.0.0", "https://evil.example/ArchDesk.exe", 1);
        assert_eq!(
            evaluate(&other_host, &pk, &src(), "1.0.0"),
            Err(UpdErr::Host)
        );
        let port_ok = v2(&sk, "2.0.0", "https://DESK.example.org:443/x.exe", 1);
        assert!(evaluate(&port_ok, &pk, &src(), "1.0.0").unwrap().is_some());
        let plain = v2(&sk, "2.0.0", "http://desk.example.org/x.exe", 1);
        assert!(matches!(
            evaluate(&plain, &pk, &src(), "1.0.0"),
            Err(UpdErr::Manifest(_))
        ));
        // The config override names the manifest host and so the download host.
        let s = source(
            &archdesk_config::config::UpdatesConfig {
                manifest_url: "https://mirror.example.net/u/manifest.txt".into(),
                ..Default::default()
            },
            "wss://desk.example.org/archdesk/ws",
        )
        .unwrap();
        assert_eq!(s.host, "mirror.example.net");
        assert_eq!(evaluate(&port_ok, &pk, &s, "1.0.0"), Err(UpdErr::Host));
        // Manifest URLs: https, plain http only to this PC.
        assert!(Source::of("http://desk.example.org/m.txt").is_err());
        assert!(Source::of("http://127.0.0.1:8080/m.txt").is_ok());
        assert_eq!(Source::of(""), Err(UpdErr::NoSource));
    }

    #[test]
    fn manifest_url_is_derived_from_the_server_url() {
        assert_eq!(
            default_manifest_url("wss://desk.example.org/archdesk/ws").as_deref(),
            Some("https://desk.example.org/archdesk/dl/updates/manifest.txt")
        );
        assert_eq!(
            default_manifest_url("wss://desk.example.org:8443/archdesk/ws/").as_deref(),
            Some("https://desk.example.org:8443/archdesk/dl/updates/manifest.txt")
        );
        assert_eq!(
            default_manifest_url("wss://h.example/ws").as_deref(),
            Some("https://h.example/dl/updates/manifest.txt")
        );
        assert_eq!(
            default_manifest_url("ws://127.0.0.1:8950/ws").as_deref(),
            Some("http://127.0.0.1:8950/dl/updates/manifest.txt")
        );
        for none in [
            "",
            "wss://h.example/",
            "wss://h.example/signal",
            "ftp://h/ws",
            "wss://u@h/ws",
        ] {
            assert_eq!(default_manifest_url(none), None, "{none}");
        }
        let cfg = archdesk_config::config::UpdatesConfig::default();
        assert!(cfg.auto_check, "background check on by default");
        assert_eq!(source(&cfg, ""), Err(UpdErr::NoSource));
        assert_eq!(
            source(&cfg, "wss://desk.example.org/archdesk/ws")
                .unwrap()
                .manifest_url,
            "https://desk.example.org/archdesk/dl/updates/manifest.txt"
        );
        // `[updates] public_key` never changes the trust key.
        let with_key = archdesk_config::config::UpdatesConfig {
            public_key: "00".repeat(32),
            ..Default::default()
        };
        assert_eq!(
            source(&with_key, "wss://desk.example.org/archdesk/ws"),
            source(&cfg, "wss://desk.example.org/archdesk/ws")
        );
    }

    #[test]
    fn built_in_key_states() {
        assert_eq!(key_of(""), Err(UpdErr::NoKey));
        assert_eq!(key_of("\n# comment only\n\n"), Err(UpdErr::NoKey));
        assert_eq!(key_of("zz"), Err(UpdErr::BadKey));
        assert_eq!(key_of(&"ab".repeat(31)), Err(UpdErr::BadKey));
        let (_, pk) = test_key();
        assert_eq!(key_of(&format!("# owner key\n{pk}\n")), Ok(pk.as_str()));
        // Whatever the committed file holds, it is one of these states.
        assert!(matches!(
            builtin_key(),
            Ok(_) | Err(UpdErr::NoKey) | Err(UpdErr::BadKey)
        ));
    }

    #[test]
    fn semver_order() {
        use std::cmp::Ordering::*;
        for (a, b, o) in [
            ("1.2.3", "1.2.3", Equal),
            ("1.2", "1.2.0", Equal),
            ("1.10.0", "1.9.9", Greater),
            ("2.0.0-rc.1", "2.0.0", Less),
            ("2.0.0-rc.2", "2.0.0-rc.10", Less),
            ("2.0.0-alpha", "2.0.0-alpha.1", Less),
            ("2.0.0+build5", "2.0.0", Equal),
            ("0.1.0", "0.0.99", Greater),
        ] {
            assert_eq!(cmp_versions(a, b), o, "{a} vs {b}");
        }
        assert!(newer("1.0.1", "1.0.0") && newer("1.0.0", "1.0.0-rc.1"));
    }
}
