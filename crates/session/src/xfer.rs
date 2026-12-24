//! Files, clipboard data and remote file-system operations (ARCHITECTURE §7.2,
//! capabilities `files.v1`, `clipboard.v1`). One worker thread per session
//! does all disk I/O, so the session loop (video, input) never blocks on it.
//!
//! * Remote file system: `FsRequest` (list, drives, home, mkdir, rename,
//!   delete, get) served by the host only, under [`HostPolicy`] and
//!   [`PathPolicy`] (no `..`, no device paths, no writes to system folders).
//! * Transfers: `FileOpen` / `FileChunk` (offset-addressed) / `FileDone`
//!   (CRC-32) on the bulk channel; the receiver answers `FileAck`. A partial
//!   `*.archdesk-part` file is kept, so a repeated transfer resumes at the
//!   receiver's offset; files are renamed into place only after the checksum
//!   matched. Conflict policy: rename / skip / overwrite.
//! * Clipboard: `ClipOffer` (metadata only) -> paste on the other side ->
//!   `ClipRequest` -> the data streams like a transfer (text, DIB image, files).
//! * Flow: chunks are produced only while the bulk window has room and the
//!   byte budget (token bucket, adapted by the session) allows.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use archdesk_proto::peer::{self, FsEntry, fs_request::Op, peer_message::Body as Pb};
use prost::Message;

/// Payload bytes per `FileChunk` (fits one packet with headers).
pub const CHUNK: usize = 1000;
/// Bulk messages allowed in flight (bounded memory, keeps latency of control low).
pub const BULK_WINDOW: usize = 192;
const PART: &str = ".archdesk-part";
/// Read-ahead / write-behind per file (a chunk is only [`CHUNK`] bytes).
const FILE_BUF: usize = 256 * 1024;
const MAX_CHAT: usize = 4096;

pub const PURPOSE_FILE: u32 = 0;
pub const PURPOSE_CLIP_TEXT: u32 = 1;
pub const PURPOSE_CLIP_IMAGE: u32 = 2;
pub const PURPOSE_CLIP_FILES: u32 = 3;
pub const PURPOSE_CLIP_RTF: u32 = 4;
pub const PURPOSE_CLIP_HTML: u32 = 5;
/// Peer understands `ClipKind` RTF/HTML.
pub const CAP_CLIP_RICH: &str = "clipboard.rich.v1";

/// Clipboard data kept in memory (not files).
fn mem_purpose(p: u32) -> bool {
    matches!(
        p,
        PURPOSE_CLIP_TEXT | PURPOSE_CLIP_IMAGE | PURPOSE_CLIP_RTF | PURPOSE_CLIP_HTML
    )
}

// ---------------------------------------------------------------- crc32

fn crc_table() -> &'static [u32; 256] {
    static T: std::sync::OnceLock<[u32; 256]> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let mut t = [0u32; 256];
        for (i, e) in t.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *e = c;
        }
        t
    })
}

/// Incremental CRC-32 (IEEE).
#[derive(Clone, Copy)]
pub struct Crc(u32);

impl Default for Crc {
    fn default() -> Self {
        Crc(0xFFFF_FFFF)
    }
}

impl Crc {
    pub fn update(&mut self, b: &[u8]) {
        let t = crc_table();
        for &x in b {
            self.0 = t[((self.0 ^ u32::from(x)) & 0xff) as usize] ^ (self.0 >> 8);
        }
    }
    pub fn value(&self) -> u32 {
        !self.0
    }
}

/// `[files] strong_verify`: outgoing files also carry their BLAKE3 hash
/// (`FileDone.blake3`); incoming ones with a hash are always checked.
pub static STRONG_VERIFY: AtomicBool = AtomicBool::new(false);

/// CRC-32 and, when `strong`, the BLAKE3 hash of a file.
fn hash_file(path: &Path, strong: bool) -> std::io::Result<(u32, Option<[u8; 32]>)> {
    let mut f = File::open(path)?;
    let mut c = Crc::default();
    let mut b = strong.then(blake3::Hasher::new);
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok((c.value(), b.map(|h| *h.finalize().as_bytes())));
        }
        c.update(&buf[..n]);
        if let Some(h) = b.as_mut() {
            h.update(&buf[..n]);
        }
    }
}

/// The received file matches what the sender reported (CRC always,
/// BLAKE3 when the sender sent one).
fn file_matches(path: &Path, crc: u32, blake3: &[u8]) -> bool {
    let strong = blake3.len() == 32;
    match hash_file(path, strong) {
        Ok((c, b)) => c == crc && (!strong || b.is_some_and(|h| h[..] == *blake3)),
        Err(_) => false,
    }
}

// --------------------------------------------------------------- policy

/// Which host paths the controller may touch.
#[derive(Debug, Clone, Default)]
pub struct PathPolicy {
    /// Writes below these folders are refused (system folders).
    pub deny_write: Vec<PathBuf>,
    /// Explicit permission to write to system folders.
    pub allow_system_write: bool,
    /// When non-empty, only paths below these roots are accessible.
    pub roots: Vec<PathBuf>,
}

fn lower(p: &Path) -> String {
    p.to_string_lossy()
        .replace('/', "\\")
        .trim_end_matches('\\')
        .to_lowercase()
}

fn below(p: &Path, base: &Path) -> bool {
    let (p, b) = (lower(p), lower(base));
    !b.is_empty() && (p == b || p.starts_with(&format!("{b}\\")))
}

/// Windows reserved device names (`CON`, `NUL`, `COM1`, `LPT1`, ... also
/// with an extension: `aux.txt` opens the device).
pub fn dos_device(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ((stem.starts_with("COM") || stem.starts_with("LPT"))
        && stem.len() == 4
        && stem.as_bytes()[3].is_ascii_digit())
}

/// What `p` really is on disk: the deepest existing ancestor resolved by
/// the OS (junctions, symlinks, 8.3 short names, `Windows.` -> `Windows`),
/// plus the remaining components. Lexical prefix checks alone are bypassed
/// by `C:\PROGRA~1\`, `C:\Windows.\System32` or a junction.
fn resolved(p: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cur = p.to_path_buf();
    loop {
        if let Ok(c) = std::fs::canonicalize(&cur) {
            let s = c.to_string_lossy().into_owned();
            let mut out = PathBuf::from(s.strip_prefix(r"\\?\").unwrap_or(&s));
            for r in rest.iter().rev() {
                out.push(r);
            }
            return out;
        }
        let Some(name) = cur.file_name().map(|n| n.to_os_string()) else {
            return p.to_path_buf();
        };
        rest.push(name);
        if !cur.pop() {
            return p.to_path_buf();
        }
    }
}

impl PathPolicy {
    /// Windows system folders from the environment (empty elsewhere).
    pub fn system_default() -> PathPolicy {
        let deny = [
            "SystemRoot",
            "ProgramFiles",
            "ProgramFiles(x86)",
            "ProgramW6432",
        ]
        .iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .collect();
        PathPolicy {
            deny_write: deny,
            ..Default::default()
        }
    }

    /// Validates a path received from the peer: absolute, no `..`, no device namespace.
    pub fn normalize(&self, s: &str) -> Result<PathBuf, String> {
        if s.is_empty() || s.contains('\0') || s.starts_with("\\\\") || s.starts_with("//") {
            // Device namespace (\\?\, \\.\) and UNC (\\server\share,
            // \\localhost\C$) are refused: they escape the drive rules.
            return Err(format!("invalid path '{s}'"));
        }
        let p = PathBuf::from(s);
        if !p.is_absolute() {
            return Err(format!("path must be absolute: '{s}'"));
        }
        if p.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(format!("'..' is not allowed: '{s}'"));
        }
        if p.components().any(|c| match c {
            Component::Normal(n) => {
                let n = n.to_string_lossy();
                dos_device(&n) || n.ends_with('.') || n.ends_with(' ')
            }
            _ => false,
        }) {
            return Err(format!("reserved name or trailing dot/space in '{s}'"));
        }
        // NTFS alternate data streams (`C:\dir\file.txt:stream`): a ':' is only
        // valid in the drive prefix, which is not a Normal component.
        if p.components()
            .any(|c| matches!(c, Component::Normal(n) if n.to_string_lossy().contains(':')))
        {
            return Err(format!("':' (alternate data stream) is not allowed: '{s}'"));
        }
        if !self.roots.is_empty() && !self.roots.iter().any(|r| below(&p, r)) {
            return Err(format!("outside the shared folders: '{s}'"));
        }
        Ok(p)
    }

    pub fn check_read(&self, s: &str) -> Result<PathBuf, String> {
        self.normalize(s)
    }

    pub fn check_write(&self, s: &str) -> Result<PathBuf, String> {
        let p = self.normalize(s)?;
        if !self.allow_system_write {
            // Lexically AND as resolved by the OS (8.3 names, junctions).
            let real = resolved(&p);
            if self
                .deny_write
                .iter()
                .any(|d| below(&p, d) || below(&real, &resolved(d)))
            {
                return Err(format!("writing to system folders is not allowed: '{s}'"));
            }
        }
        Ok(p)
    }
}

/// Joins a peer-supplied relative path under `base`; only plain names are accepted.
pub fn safe_join(base: &Path, rel: &str) -> Result<PathBuf, String> {
    let mut out = base.to_path_buf();
    let mut any = false;
    for part in rel.split(['/', '\\']) {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".."
            || part.contains(':')
            || part.contains('\0')
            || part.ends_with(' ')
            || part.ends_with('.')
            || dos_device(part)
        {
            return Err(format!("invalid name in '{rel}'"));
        }
        out.push(part);
        any = true;
    }
    if !any {
        return Err("empty path".into());
    }
    Ok(out)
}

/// `name (2).ext`, `name (3).ext`, ... for the first free name.
pub fn unique_name(p: &Path) -> PathBuf {
    let stem = p
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = p
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    let dir = p.parent().map(Path::to_path_buf).unwrap_or_default();
    (2..10_000)
        .map(|i| dir.join(format!("{stem} ({i}){ext}")))
        .find(|c| !c.exists())
        .unwrap_or_else(|| p.to_path_buf())
}

/// Identity guard of a host policy (controller side: none).
fn guard_for(p: Option<&HostPolicy>, host: bool) -> Result<Option<Box<dyn std::any::Any>>, String> {
    match p.filter(|_| host) {
        Some(p) => p.enter(),
        None => Ok(None),
    }
}

/// Readable I/O error (`access denied` is reported as such).
pub fn io_text(e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::PermissionDenied => "access denied".into(),
        std::io::ErrorKind::NotFound => "not found".into(),
        _ => e.to_string(),
    }
}

/// Blocking question to the local user (returns true = allow).
pub type AskFn = Box<dyn Fn(&str) -> bool + Send + Sync>;

/// Runs host file operations as the logged-on user (unattended service):
/// returns a guard that reverts the identity on drop, or an explanation
/// (`no user is logged on`) that is shown in the remote pane.
pub type EnterUserFn = Box<dyn Fn() -> Result<Box<dyn std::any::Any>, String> + Send + Sync>;

/// Known folders of the logged-on user (`FsEntry.kind` = a [`place`] value,
/// `path` = full path, `name` = display name).
pub type PlacesFn = Box<dyn Fn() -> Vec<FsEntry> + Send + Sync>;
/// Drive details: (label, GetDriveType, total bytes, free bytes).
pub type DriveInfoFn = Box<dyn Fn(&str) -> Option<(String, u32, u64, u64)> + Send + Sync>;

/// FsEntry.kind of a PLACES entry.
pub mod place {
    pub const DESKTOP: u32 = 1;
    pub const DOWNLOADS: u32 = 2;
    pub const DOCUMENTS: u32 = 3;
    pub const PICTURES: u32 = 4;
    pub const VIDEOS: u32 = 5;
    pub const MUSIC: u32 = 6;
    pub const HOME: u32 = 7;
    pub const TEMP: u32 = 8;
}

/// Fallback places derived from a home folder (+ TEMP); only folders
/// that exist are returned.
pub fn places_from_home(home: &Path, temp: Option<PathBuf>) -> Vec<FsEntry> {
    use place::*;
    let mut v: Vec<(u32, PathBuf)> = [
        (DESKTOP, "Desktop"),
        (DOWNLOADS, "Downloads"),
        (DOCUMENTS, "Documents"),
        (PICTURES, "Pictures"),
        (VIDEOS, "Videos"),
        (MUSIC, "Music"),
    ]
    .into_iter()
    .map(|(k, n)| (k, home.join(n)))
    .collect();
    v.push((HOME, home.to_path_buf()));
    if let Some(t) = temp {
        v.push((TEMP, t));
    }
    v.into_iter()
        .filter(|(_, p)| p.is_dir())
        .map(|(k, p)| FsEntry {
            name: p.file_name().map_or_else(
                || p.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            ),
            dir: true,
            path: p.display().to_string(),
            kind: k,
            ..Default::default()
        })
        .collect()
}

/// Host permissions for one session (the tray toggles them live).
pub struct HostPolicy {
    pub clipboard_text: AtomicBool,
    /// Images and files through the clipboard.
    pub clipboard_rich: AtomicBool,
    /// 0 = deny, 1 = ask once, 2 = allow.
    pub files: AtomicU8,
    pub paths: PathPolicy,
    /// Asks the local user (blocking); `true` = allow for this session.
    pub ask: Option<AskFn>,
    /// Identity switch for file operations (service: the interactive user).
    pub enter_user: Option<EnterUserFn>,
    /// Home folder of that user (service: not the service's own profile).
    pub home: Option<PathBuf>,
    /// Known folders (Windows: SHGetKnownFolderPath for that user);
    /// None = derived from home.
    pub places: Option<PlacesFn>,
    /// Drive label / type / usage for the drive list.
    pub drive_info: Option<DriveInfoFn>,
}

impl HostPolicy {
    /// Defaults: clipboard text allowed; images/files and file transfer only for
    /// trusted devices, otherwise file transfer is asked once.
    pub fn new(trusted: bool, paths: PathPolicy) -> HostPolicy {
        HostPolicy {
            clipboard_text: AtomicBool::new(true),
            clipboard_rich: AtomicBool::new(trusted),
            files: AtomicU8::new(if trusted { 2 } else { 1 }),
            paths,
            ask: None,
            enter_user: None,
            home: None,
            places: None,
            drive_info: None,
        }
    }

    /// Identity guard for one file operation (`Ok(None)` = run as is).
    pub fn enter(&self) -> Result<Option<Box<dyn std::any::Any>>, String> {
        match &self.enter_user {
            Some(f) => f().map(Some),
            None => Ok(None),
        }
    }

    fn files_allowed(&self) -> bool {
        match self.files.load(Ordering::Relaxed) {
            2 => true,
            1 => {
                let ok = self.ask.as_ref().is_some_and(|a| a("file transfer"));
                self.files.store(if ok { 2 } else { 0 }, Ordering::Relaxed);
                if ok {
                    self.clipboard_rich.store(true, Ordering::Relaxed);
                }
                ok
            }
            _ => false,
        }
    }
}

/// Local clipboard settings (Settings > Files / clipboard).
#[derive(Debug, Clone, Copy)]
pub struct ClipSettings {
    pub send: bool,
    pub receive: bool,
    pub max_bytes: u64,
}

impl Default for ClipSettings {
    fn default() -> Self {
        ClipSettings {
            send: true,
            receive: true,
            max_bytes: 32 * 1024 * 1024,
        }
    }
}

/// Shared with the session: bulk window occupancy and byte budget.
#[derive(Default)]
pub struct Flow {
    pub bulk_in_flight: AtomicUsize,
    /// Current bulk budget (kbit/s); 0 = paused.
    pub rate_kbps: AtomicU32,
    /// The peer offers `clipboard.rich.v1` (RTF/HTML may be offered).
    pub peer_rich_clip: AtomicBool,
}

// ---------------------------------------------------------------- API

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClipSnapshot {
    pub text: Option<String>,
    pub image: Option<Vec<u8>>,
    pub files: Vec<PathBuf>,
    /// "Rich Text Format" bytes.
    pub rtf: Option<Vec<u8>>,
    /// "HTML Format" (CF_HTML) bytes.
    pub html: Option<Vec<u8>>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ClipData {
    Text(String),
    Image(Vec<u8>),
    Files(Vec<PathBuf>),
    /// Sanitized RTF.
    Rtf(Vec<u8>),
    /// Sanitized CF_HTML block.
    Html(Vec<u8>),
}

/// Commands from the local UI.
#[derive(Debug, Clone)]
pub enum FilesCmd {
    List {
        path: String,
    },
    Drives,
    Home,
    /// Known folders of the remote user ([FilesEvent::Places]).
    Places,
    Mkdir {
        path: String,
    },
    Rename {
        from: String,
        to: String,
    },
    Delete {
        path: String,
    },
    /// Remote -> local (`conflict`: `peer::Conflict` value).
    Download {
        remote: Vec<String>,
        local_dir: PathBuf,
        conflict: i32,
    },
    /// Local -> remote.
    Upload {
        local: Vec<PathBuf>,
        remote_dir: String,
        conflict: i32,
    },
    Pause(u64),
    Resume(u64),
    Cancel(u64),
    /// The local clipboard changed.
    ClipLocal(ClipSnapshot),
    /// The local user pastes remote clipboard offer `seq` (`kind`: `peer::ClipKind`).
    ClipPaste {
        seq: u64,
        kind: i32,
        temp_dir: PathBuf,
        reply: Sender<Option<ClipData>>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XferState {
    Running,
    Paused,
    Done,
    Failed,
    Cancelled,
}

/// Events for the local UI.
#[derive(Debug, Clone)]
pub enum FilesEvent {
    /// Remote known folders (empty + error from hosts before 1.7).
    Places {
        entries: Vec<FsEntry>,
        error: String,
    },
    Listing {
        path: String,
        entries: Vec<FsEntry>,
        error: String,
    },
    OpDone {
        op: String,
        path: String,
        error: String,
    },
    /// resumed = bytes the receiver already had from an earlier attempt (not re-sent).
    Progress {
        xfer: u64,
        name: String,
        upload: bool,
        done: u64,
        total: u64,
        bps: u64,
        state: XferState,
        error: String,
        resumed: u64,
    },
    ClipOffered {
        seq: u64,
        kinds: Vec<i32>,
        size: u64,
        files: Vec<FsEntry>,
    },
}

pub enum FilesIn {
    Peer(Pb),
    Local(FilesCmd),
}

pub enum Outbound {
    Ctrl(Pb),
    Bulk(Pb),
}

pub type OutFn = Box<dyn Fn(Outbound) -> bool + Send>;
pub type EventFn = Arc<dyn Fn(FilesEvent) + Send + Sync>;

/// Starts the worker; drop the returned sender to stop it.
pub fn spawn(
    host: bool,
    policy: Option<Arc<HostPolicy>>,
    clip: ClipSettings,
    flow: Arc<Flow>,
    out: OutFn,
    events: EventFn,
) -> Sender<FilesIn> {
    let (tx, rx) = mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("files".into())
        .spawn(move || Worker::new(host, policy, clip, flow, out, events).run(rx));
    tx
}

// ------------------------------------------------------------- internals

enum Src {
    Path(PathBuf),
    Mem(Arc<Vec<u8>>),
}

struct Item {
    src: Option<Src>,
    rel: String,
    size: u64,
    mtime: u64,
}

struct Cur {
    no: u32,
    file: Option<BufReader<File>>,
    mem: Option<Arc<Vec<u8>>>,
    size: u64,
    offset: u64,
    crc: Crc,
    /// `[files] strong_verify`: BLAKE3 of everything sent (and skipped on resume).
    b3: Option<blake3::Hasher>,
}

struct Out {
    id: u64,
    purpose: u32,
    dest_dir: String,
    conflict: i32,
    items: VecDeque<Item>,
    cur: Option<Cur>,
    next_no: u32,
    paused: bool,
    total: u64,
    sent: u64,
    started: Instant,
    name: String,
    pending: HashSet<u32>,
    marker_sent: bool,
    upload: bool,
    last_event: Instant,
    resumed: u64,
}

struct InFile {
    file: BufWriter<File>,
    /// Where the next byte goes: bulk chunks arrive in order, so a seek (and
    /// with it a flush) is needed only after a resume.
    pos: u64,
    part: PathBuf,
    fin: PathBuf,
    mtime: u64,
    /// Declared size: chunks beyond it are refused (no file growth / disk fill).
    size: u64,
}

/// `offset .. offset + len` if it lies within `0 ..= limit` (checked: a
/// peer-chosen offset near `u64::MAX` must not wrap and panic, M2).
pub fn chunk_range(offset: u64, len: usize, limit: u64) -> Option<(usize, usize)> {
    let end = offset.checked_add(u64::try_from(len).ok()?)?;
    if end > limit {
        return None;
    }
    Some((usize::try_from(offset).ok()?, usize::try_from(end).ok()?))
}

struct In {
    purpose: u32,
    dest: PathBuf,
    conflict: i32,
    files: HashMap<u32, InFile>,
    mem: Vec<u8>,
    total: u64,
    received: u64,
    started: Instant,
    marker: bool,
    open: HashSet<u32>,
    top: Vec<PathBuf>,
    name: String,
    last_event: Instant,
}

struct Pending {
    op: Op,
    path: String,
    entries: Vec<FsEntry>,
    xfer: u64,
}

struct Worker {
    host: bool,
    policy: Option<Arc<HostPolicy>>,
    clip: ClipSettings,
    flow: Arc<Flow>,
    out: OutFn,
    events: EventFn,
    next_id: u64,
    reqs: HashMap<u64, Pending>,
    outs: Vec<Out>,
    ins: HashMap<u64, In>,
    clip_local: Option<(u64, ClipSnapshot)>,
    clip_seq: u64,
    waiters: HashMap<u64, (Sender<Option<ClipData>>, i32)>,
    tokens: f64,
    last_refill: Instant,
}

fn unix_ms(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn entry_of(name: String, md: &fs::Metadata) -> FsEntry {
    FsEntry {
        name,
        dir: md.is_dir(),
        size: if md.is_dir() { 0 } else { md.len() },
        mtime: md.modified().map(unix_ms).unwrap_or(0),
        ..Default::default()
    }
}

/// Files and folders below `root` as transfer items (folders first), paths relative to `root`'s parent.
fn collect(root: &Path, out: &mut Vec<Item>) -> std::io::Result<()> {
    let top = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "drive".into());
    let mut stack = vec![(root.to_path_buf(), top)];
    while let Some((p, rel)) = stack.pop() {
        let md = fs::symlink_metadata(&p)?;
        if md.file_type().is_symlink() {
            continue; // never follow links out of the selection
        }
        if md.is_dir() {
            out.push(Item {
                src: None,
                rel: rel.clone(),
                size: 0,
                mtime: 0,
            });
            let mut children: Vec<_> = fs::read_dir(&p)?.filter_map(Result::ok).collect();
            children.sort_by_key(|e| e.file_name());
            for c in children.into_iter().rev() {
                stack.push((
                    c.path(),
                    format!("{rel}/{}", c.file_name().to_string_lossy()),
                ));
            }
        } else {
            out.push(Item {
                src: Some(Src::Path(p)),
                rel,
                size: md.len(),
                mtime: md.modified().map(unix_ms).unwrap_or(0),
            });
        }
    }
    Ok(())
}

impl Worker {
    fn new(
        host: bool,
        policy: Option<Arc<HostPolicy>>,
        clip: ClipSettings,
        flow: Arc<Flow>,
        out: OutFn,
        events: EventFn,
    ) -> Self {
        Worker {
            host,
            policy,
            clip,
            flow,
            out,
            events,
            // Disjoint id spaces for the two sides.
            next_id: if host { 2 } else { 1 },
            reqs: HashMap::new(),
            outs: Vec::new(),
            ins: HashMap::new(),
            clip_local: None,
            clip_seq: 0,
            waiters: HashMap::new(),
            tokens: 0.0,
            last_refill: Instant::now(),
        }
    }

    fn id(&mut self) -> u64 {
        let i = self.next_id;
        self.next_id += 2;
        i
    }

    fn ctrl(&self, b: Pb) {
        (self.out)(Outbound::Ctrl(b));
    }

    fn bulk(&self, b: Pb) {
        (self.out)(Outbound::Bulk(b));
    }

    fn event(&self, e: FilesEvent) {
        (self.events)(e);
    }

    fn run(mut self, rx: Receiver<FilesIn>) {
        loop {
            let busy = self
                .outs
                .iter()
                .any(|o| !o.paused && (o.cur.is_some() || !o.items.is_empty() || !o.marker_sent));
            let m = if busy {
                match rx.recv_timeout(Duration::from_millis(3)) {
                    Ok(m) => Some(m),
                    Err(RecvTimeoutError::Timeout) => None,
                    Err(RecvTimeoutError::Disconnected) => return,
                }
            } else {
                match rx.recv() {
                    Ok(m) => Some(m),
                    Err(_) => return,
                }
            };
            if let Some(m) = m {
                match m {
                    FilesIn::Peer(b) => self.on_peer(b),
                    FilesIn::Local(c) => self.on_local(c),
                }
                while let Ok(m) = rx.try_recv() {
                    match m {
                        FilesIn::Peer(b) => self.on_peer(b),
                        FilesIn::Local(c) => self.on_local(c),
                    }
                }
            }
            self.pump_out();
        }
    }

    // ------------------------------------------------------------ local

    fn on_local(&mut self, c: FilesCmd) {
        let req = |w: &mut Worker, op: Op, path: String, path2: String, xfer: u64| {
            let id = w.id();
            w.reqs.insert(
                id,
                Pending {
                    op,
                    path: path.clone(),
                    entries: Vec::new(),
                    xfer,
                },
            );
            w.ctrl(Pb::FsRequest(peer::FsRequest {
                id,
                op: op as i32,
                path,
                path2,
                xfer_id: xfer,
            }));
        };
        match c {
            FilesCmd::List { path } => req(self, Op::List, path, String::new(), 0),
            FilesCmd::Drives => req(self, Op::Drives, String::new(), String::new(), 0),
            FilesCmd::Home => req(self, Op::Home, String::new(), String::new(), 0),
            FilesCmd::Places => req(self, Op::Places, String::new(), String::new(), 0),
            FilesCmd::Mkdir { path } => req(self, Op::Mkdir, path, String::new(), 0),
            FilesCmd::Rename { from, to } => req(self, Op::Rename, from, to, 0),
            FilesCmd::Delete { path } => req(self, Op::Delete, path, String::new(), 0),
            FilesCmd::Download {
                remote,
                local_dir,
                conflict,
            } => {
                for r in remote {
                    let x = self.id();
                    let name = r
                        .rsplit(['\\', '/'])
                        .find(|s| !s.is_empty())
                        .unwrap_or(&r)
                        .to_string();
                    self.ins
                        .insert(x, In::new(PURPOSE_FILE, local_dir.clone(), conflict, name));
                    req(self, Op::Get, r, String::new(), x);
                }
            }
            FilesCmd::Upload {
                local,
                remote_dir,
                conflict,
            } => {
                for l in local {
                    let mut items = Vec::new();
                    if let Err(e) = collect(&l, &mut items) {
                        self.event(FilesEvent::Progress {
                            xfer: 0,
                            name: l.display().to_string(),
                            upload: true,
                            done: 0,
                            total: 0,
                            bps: 0,
                            state: XferState::Failed,
                            error: e.to_string(),
                            resumed: 0,
                        });
                        continue;
                    }
                    let x = self.id();
                    let name = l
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    self.start_out(
                        x,
                        PURPOSE_FILE,
                        remote_dir.clone(),
                        conflict,
                        items,
                        name,
                        true,
                    );
                }
            }
            FilesCmd::Pause(x) | FilesCmd::Resume(x) => {
                let pause = matches!(c, FilesCmd::Pause(_));
                if let Some(o) = self.outs.iter_mut().find(|o| o.id == x) {
                    o.paused = pause;
                    o.last_event = Instant::now() - Duration::from_secs(1);
                } else if self.ins.contains_key(&x) {
                    // Downloads are paused at the sender.
                    self.ctrl(Pb::FileAck(peer::FileAck {
                        xfer_id: x,
                        file_no: if pause { u32::MAX - 1 } else { u32::MAX - 2 },
                        ..Default::default()
                    }));
                }
            }
            FilesCmd::Cancel(x) => {
                self.cancel(x, "cancelled", true);
            }
            FilesCmd::ClipLocal(snap) => self.clip_local(snap),
            FilesCmd::ClipPaste {
                seq,
                kind,
                temp_dir,
                reply,
            } => {
                let x = self.id();
                let purpose = match kind {
                    k if k == peer::ClipKind::ClipText as i32 => PURPOSE_CLIP_TEXT,
                    k if k == peer::ClipKind::ClipImage as i32 => PURPOSE_CLIP_IMAGE,
                    k if k == peer::ClipKind::ClipRtf as i32 => PURPOSE_CLIP_RTF,
                    k if k == peer::ClipKind::ClipHtml as i32 => PURPOSE_CLIP_HTML,
                    _ => PURPOSE_CLIP_FILES,
                };
                // M6: the temp folder is in the user's profile: create it AS
                // that user (service host), so a planted junction gains
                // nothing beyond the user's own rights.
                match self.user_guard() {
                    Ok(_g) => {
                        let _ = fs::create_dir_all(&temp_dir);
                    }
                    Err(e) => tracing::warn!(error = %e, "clipboard paste: no user identity"),
                }
                self.ins.insert(
                    x,
                    In::new(
                        purpose,
                        temp_dir,
                        peer::Conflict::Rename as i32,
                        "clipboard".into(),
                    ),
                );
                self.waiters.insert(x, (reply, kind));
                self.ctrl(Pb::ClipRequest(peer::ClipRequest {
                    seq,
                    kind,
                    xfer_id: x,
                }));
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start_out(
        &mut self,
        id: u64,
        purpose: u32,
        dest_dir: String,
        conflict: i32,
        items: Vec<Item>,
        name: String,
        upload: bool,
    ) {
        let total = items.iter().map(|i| i.size).sum();
        self.outs.push(Out {
            id,
            purpose,
            dest_dir,
            conflict,
            items: items.into(),
            cur: None,
            next_no: 0,
            paused: false,
            total,
            sent: 0,
            started: Instant::now(),
            name,
            pending: HashSet::new(),
            marker_sent: false,
            upload,
            last_event: Instant::now(),
            resumed: 0,
        });
    }

    fn cancel(&mut self, x: u64, why: &str, tell_peer: bool) {
        if tell_peer {
            self.ctrl(Pb::FileError(peer::FileError {
                xfer_id: x,
                reason: why.into(),
                fatal: true,
            }));
        }
        if let Some(i) = self.outs.iter().position(|o| o.id == x) {
            let o = self.outs.remove(i);
            self.progress_out(&o, XferState::Cancelled, why);
        }
        if let Some(inn) = self.ins.remove(&x) {
            for f in inn.files.into_values() {
                drop(f.file);
                let _ = fs::remove_file(&f.part);
            }
            self.event(FilesEvent::Progress {
                xfer: x,
                name: inn.name,
                upload: false,
                done: inn.received,
                total: inn.total,
                bps: 0,
                state: XferState::Cancelled,
                error: why.into(),
                resumed: 0,
            });
            if let Some((tx, _)) = self.waiters.remove(&x) {
                let _ = tx.send(None);
            }
        }
    }

    fn clip_local(&mut self, snap: ClipSnapshot) {
        if !self.clip.send {
            return;
        }
        let pol = self.policy.as_deref();
        let text_ok = pol.is_none_or(|p| p.clipboard_text.load(Ordering::Relaxed));
        let rich_ok = pol.is_none_or(|p| p.clipboard_rich.load(Ordering::Relaxed));
        let mut kinds = Vec::new();
        let mut size = 0u64;
        let mut files = Vec::new();
        if let Some(t) = &snap.text
            && text_ok
        {
            kinds.push(peer::ClipKind::ClipText as i32);
            size = t.len() as u64;
        }
        if let Some(i) = &snap.image
            && rich_ok
        {
            kinds.push(peer::ClipKind::ClipImage as i32);
            size = size.max(i.len() as u64);
        }
        // RTF/HTML travel with the text permission; only to peers that know them.
        let rich_text_ok = text_ok && self.flow.peer_rich_clip.load(Ordering::Relaxed);
        for (data, kind) in [
            (&snap.rtf, peer::ClipKind::ClipRtf),
            (&snap.html, peer::ClipKind::ClipHtml),
        ] {
            if let Some(d) = data
                && rich_text_ok
                && d.len() <= crate::richclip::RICH_MAX
            {
                kinds.push(kind as i32);
                size = size.max(d.len() as u64);
            }
        }
        if !snap.files.is_empty() && rich_ok {
            kinds.push(peer::ClipKind::ClipFiles as i32);
            // M6: the user's file list is inspected (and later read) with
            // the user's rights, never the service's.
            let Ok(_g) = self.user_guard() else {
                return;
            };
            for f in &snap.files {
                if let Ok(md) = fs::metadata(f) {
                    files.push(entry_of(
                        f.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                        &md,
                    ));
                }
            }
        }
        if kinds.is_empty() {
            return;
        }
        self.clip_seq += 1;
        let seq = self.clip_seq;
        self.clip_local = Some((seq, snap));
        self.ctrl(Pb::ClipOffer(peer::ClipOffer {
            seq,
            kinds,
            size,
            files,
        }));
    }

    // ------------------------------------------------------------- peer

    fn on_peer(&mut self, b: Pb) {
        match b {
            Pb::FsRequest(r) => {
                // Host: list/read/write as the interactive user when configured.
                match self.user_guard() {
                    Ok(_g) => self.serve(r),
                    Err(e) => self.deny(r.id, &e),
                }
            }
            Pb::FsReply(r) => self.on_reply(r),
            Pb::FileOpen(o) => match self.user_guard() {
                Ok(_g) => self.on_open(o),
                Err(e) => tracing::warn!(error = e, "upload refused"),
            },
            Pb::FileChunk(c) => self.on_chunk(c),
            Pb::FileDone(d) => match self.user_guard() {
                Ok(_g) => self.on_done(d),
                Err(e) => tracing::warn!(error = e, "upload refused"),
            },
            Pb::FileAck(a) => self.on_ack(a),
            Pb::FileError(e) => {
                if e.fatal {
                    self.cancel(e.xfer_id, &e.reason, false);
                } else {
                    tracing::warn!(xfer = e.xfer_id, reason = e.reason, "file error");
                }
            }
            Pb::ClipOffer(o) => {
                let pol = self.policy.as_deref();
                let allowed = |k: &i32| {
                    if *k == peer::ClipKind::ClipRtf as i32 || *k == peer::ClipKind::ClipHtml as i32
                    {
                        // Older peers never send these; the text permission covers them.
                        pol.is_none_or(|p| p.clipboard_text.load(Ordering::Relaxed))
                    } else if *k == peer::ClipKind::ClipText as i32 {
                        pol.is_none_or(|p| p.clipboard_text.load(Ordering::Relaxed))
                    } else {
                        pol.is_none_or(|p| p.clipboard_rich.load(Ordering::Relaxed))
                    }
                };
                let kinds: Vec<i32> = o.kinds.iter().copied().filter(allowed).collect();
                if self.clip.receive && !kinds.is_empty() && o.size <= self.clip.max_bytes {
                    self.event(FilesEvent::ClipOffered {
                        seq: o.seq,
                        kinds,
                        size: o.size,
                        files: o.files,
                    });
                }
            }
            Pb::ClipRequest(r) => self.on_clip_request(r),
            _ => {}
        }
    }

    /// Identity guard of the host policy (controller side: none).
    fn user_guard(&self) -> Result<Option<Box<dyn std::any::Any>>, String> {
        guard_for(self.policy.as_deref(), self.host)
    }

    fn deny(&self, id: u64, why: &str) {
        self.ctrl(Pb::FsReply(peer::FsReply {
            id,
            error: why.into(),
            ..Default::default()
        }));
    }

    /// Host: one remote file-system request.
    fn serve(&mut self, r: peer::FsRequest) {
        let Some(pol) = self.policy.clone().filter(|_| self.host) else {
            return self.deny(r.id, "this side does not share files");
        };
        if !pol.files_allowed() {
            return self.deny(r.id, "file transfer is not allowed by the remote user");
        }
        let op = Op::try_from(r.op).unwrap_or(Op::None);
        let res: Result<(), String> = (|| {
            match op {
                Op::List => {
                    let p = pol.paths.check_read(&r.path)?;
                    let mut entries: Vec<FsEntry> = fs::read_dir(&p)
                        .map_err(|e| io_text(&e))?
                        .filter_map(Result::ok)
                        .map(|e| {
                            let name = e.file_name().to_string_lossy().into_owned();
                            match e.metadata() {
                                Ok(md) => entry_of(name, &md),
                                // Access denied / in use: still listed, no size/date.
                                Err(_) => FsEntry {
                                    name,
                                    dir: e.file_type().is_ok_and(|t| t.is_dir()),
                                    ..Default::default()
                                },
                            }
                        })
                        .collect();
                    entries.sort_by(|a, b| {
                        b.dir
                            .cmp(&a.dir)
                            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
                    });
                    self.send_listing(r.id, &p.display().to_string(), entries);
                }
                Op::Drives => {
                    let mut entries = Vec::new();
                    if cfg!(windows) {
                        for c in b'A'..=b'Z' {
                            let d = format!("{}:\\", c as char);
                            // The hook knows the drive kinds: it never waits
                            // for a network drive that is not connected.
                            let info = match &pol.drive_info {
                                Some(f) => f(&d),
                                None => Path::new(&d).exists().then(|| (String::new(), 0, 0, 0)),
                            };
                            if let Some((label, kind, size, free)) = info {
                                entries.push(FsEntry {
                                    name: d,
                                    dir: true,
                                    label,
                                    kind,
                                    size,
                                    free,
                                    ..Default::default()
                                });
                            }
                        }
                    } else {
                        entries.push(FsEntry {
                            name: "/".into(),
                            dir: true,
                            ..Default::default()
                        });
                    }
                    self.send_listing(r.id, "", entries);
                }
                Op::Home => {
                    let h = pol.home.clone().unwrap_or_else(|| {
                        std::env::var_os("USERPROFILE")
                            .or_else(|| std::env::var_os("HOME"))
                            .map(PathBuf::from)
                            .unwrap_or_default()
                    });
                    self.ctrl(Pb::FsReply(peer::FsReply {
                        id: r.id,
                        path: h.display().to_string(),
                        ..Default::default()
                    }));
                }
                Op::Places => {
                    let entries = match &pol.places {
                        Some(f) => f(),
                        None => {
                            let h = pol.home.clone().unwrap_or_else(|| {
                                std::env::var_os("USERPROFILE")
                                    .or_else(|| std::env::var_os("HOME"))
                                    .map(PathBuf::from)
                                    .unwrap_or_default()
                            });
                            places_from_home(&h, std::env::var_os("TEMP").map(PathBuf::from))
                        }
                    };
                    self.send_listing(r.id, "", entries);
                }
                Op::Mkdir => {
                    let p = pol.paths.check_write(&r.path)?;
                    fs::create_dir_all(&p).map_err(|e| e.to_string())?;
                    self.ok_reply(r.id, &r.path);
                }
                Op::Rename => {
                    let (a, b) = (
                        pol.paths.check_write(&r.path)?,
                        pol.paths.check_write(&r.path2)?,
                    );
                    if b.exists() {
                        return Err("the target already exists".into());
                    }
                    fs::rename(a, b).map_err(|e| e.to_string())?;
                    self.ok_reply(r.id, &r.path2);
                }
                Op::Delete => {
                    let p = pol.paths.check_write(&r.path)?;
                    if p.parent().is_none() {
                        return Err("refusing to delete a drive root".into());
                    }
                    let md = fs::symlink_metadata(&p).map_err(|e| e.to_string())?;
                    if md.is_dir() {
                        fs::remove_dir_all(&p)
                    } else {
                        fs::remove_file(&p)
                    }
                    .map_err(|e| e.to_string())?;
                    self.ok_reply(r.id, &r.path);
                }
                Op::Get => {
                    let p = pol.paths.check_read(&r.path)?;
                    let mut items = Vec::new();
                    collect(&p, &mut items).map_err(|e| e.to_string())?;
                    let total: u64 = items.iter().map(|i| i.size).sum();
                    let name = p
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    self.ctrl(Pb::FsReply(peer::FsReply {
                        id: r.id,
                        path: r.path.clone(),
                        entries: vec![FsEntry {
                            name: name.clone(),
                            dir: p.is_dir(),
                            size: total,
                            ..Default::default()
                        }],
                        ..Default::default()
                    }));
                    self.start_out(
                        r.xfer_id,
                        PURPOSE_FILE,
                        String::new(),
                        0,
                        items,
                        name,
                        false,
                    );
                }
                Op::None => return Err("unknown operation".into()),
            }
            Ok(())
        })();
        if let Err(e) = res {
            tracing::info!(
                op = r.op,
                path = r.path,
                error = e,
                "remote file request refused"
            );
            self.deny(r.id, &e);
        }
    }

    fn ok_reply(&self, id: u64, path: &str) {
        self.ctrl(Pb::FsReply(peer::FsReply {
            id,
            path: path.into(),
            ..Default::default()
        }));
    }

    /// Splits a listing so every reply fits one control message.
    fn send_listing(&self, id: u64, path: &str, entries: Vec<FsEntry>) {
        let mut cur = peer::FsReply {
            id,
            path: path.into(),
            ..Default::default()
        };
        for e in entries {
            if cur.encoded_len() + e.encoded_len() + 8 > 900 && !cur.entries.is_empty() {
                let mut next = cur.clone();
                next.entries.clear();
                cur.more = true;
                self.ctrl(Pb::FsReply(std::mem::replace(&mut cur, next)));
            }
            cur.entries.push(e);
        }
        self.ctrl(Pb::FsReply(cur));
    }

    /// Controller: replies to our requests.
    fn on_reply(&mut self, r: peer::FsReply) {
        let Some(p) = self.reqs.get_mut(&r.id) else {
            return;
        };
        p.entries.extend(r.entries);
        if r.more {
            return;
        }
        let Some(p) = self.reqs.remove(&r.id) else {
            return;
        };
        match p.op {
            Op::Places => self.event(FilesEvent::Places {
                entries: p.entries,
                error: r.error,
            }),
            Op::List | Op::Drives | Op::Home => self.event(FilesEvent::Listing {
                path: if r.path.is_empty() { p.path } else { r.path },
                entries: p.entries,
                error: r.error,
            }),
            Op::Get => {
                if !r.error.is_empty() {
                    self.cancel(p.xfer, &r.error, false);
                    return;
                }
                if let (Some(inn), Some(e)) = (self.ins.get_mut(&p.xfer), p.entries.first()) {
                    inn.total = e.size;
                }
            }
            op => self.event(FilesEvent::OpDone {
                op: format!("{op:?}").to_lowercase(),
                path: if r.path.is_empty() { p.path } else { r.path },
                error: r.error,
            }),
        }
    }

    fn on_clip_request(&mut self, r: peer::ClipRequest) {
        let snap = match &self.clip_local {
            Some((seq, s)) if *seq == r.seq => s.clone(),
            _ => {
                self.ctrl(Pb::FileError(peer::FileError {
                    xfer_id: r.xfer_id,
                    reason: "the clipboard changed".into(),
                    fatal: true,
                }));
                return;
            }
        };
        let mem = |d: Vec<u8>, name: &str| Item {
            size: d.len() as u64,
            src: Some(Src::Mem(Arc::new(d))),
            rel: name.into(),
            mtime: 0,
        };
        let (purpose, items) = match r.kind {
            k if k == peer::ClipKind::ClipText as i32 => (
                PURPOSE_CLIP_TEXT,
                snap.text.map(|t| vec![mem(t.into_bytes(), "text")]),
            ),
            k if k == peer::ClipKind::ClipImage as i32 => (
                PURPOSE_CLIP_IMAGE,
                snap.image.map(|i| vec![mem(i, "image")]),
            ),
            k if k == peer::ClipKind::ClipRtf as i32 => {
                (PURPOSE_CLIP_RTF, snap.rtf.map(|d| vec![mem(d, "rtf")]))
            }
            k if k == peer::ClipKind::ClipHtml as i32 => {
                (PURPOSE_CLIP_HTML, snap.html.map(|d| vec![mem(d, "html")]))
            }
            _ => {
                let mut items = Vec::new();
                for f in &snap.files {
                    let _ = collect(f, &mut items);
                }
                (PURPOSE_CLIP_FILES, Some(items))
            }
        };
        match items {
            Some(items) => self.start_out(
                r.xfer_id,
                purpose,
                String::new(),
                0,
                items,
                "clipboard".into(),
                false,
            ),
            None => self.ctrl(Pb::FileError(peer::FileError {
                xfer_id: r.xfer_id,
                reason: "nothing to paste".into(),
                fatal: true,
            })),
        }
    }

    fn file_err(&self, x: u64, why: String) {
        self.ctrl(Pb::FileError(peer::FileError {
            xfer_id: x,
            reason: why,
            fatal: false,
        }));
    }

    fn on_open(&mut self, o: peer::FileOpen) {
        let x = o.xfer_id;
        if !self.ins.contains_key(&x) {
            // Only the host accepts unsolicited transfers (uploads), and only when permitted.
            let Some(pol) = self
                .policy
                .clone()
                .filter(|_| self.host && o.purpose == PURPOSE_FILE)
            else {
                return self.ctrl(Pb::FileError(peer::FileError {
                    xfer_id: x,
                    reason: "unsolicited transfer refused".into(),
                    fatal: true,
                }));
            };
            let dest = match pol
                .files_allowed()
                .then(|| pol.paths.check_write(&o.dest_dir))
            {
                Some(Ok(d)) => d,
                Some(Err(e)) => {
                    return self.ctrl(Pb::FileError(peer::FileError {
                        xfer_id: x,
                        reason: e,
                        fatal: true,
                    }));
                }
                None => {
                    return self.ctrl(Pb::FileError(peer::FileError {
                        xfer_id: x,
                        reason: "file transfer is not allowed by the remote user".into(),
                        fatal: true,
                    }));
                }
            };
            let name = o.rel_path.split('/').next().unwrap_or_default().to_string();
            self.ins
                .insert(x, In::new(PURPOSE_FILE, dest, o.conflict, name));
        }
        let Some(inn) = self.ins.get_mut(&x) else {
            return;
        };
        if mem_purpose(o.purpose) {
            inn.mem = Vec::with_capacity(o.size.min(self.clip.max_bytes) as usize);
            inn.total = o.size;
            inn.open.insert(o.file_no);
            return;
        }
        // Uploads: the write policy holds for every file, not only for the
        // folder of the first one (a junction inside it may lead elsewhere).
        let upload = self.host && inn.purpose == PURPOSE_FILE;
        let pol = self.policy.as_deref().filter(|_| upload);
        let joined = safe_join(&inn.dest, &o.rel_path).and_then(|p| match pol {
            Some(h) => h.paths.check_write(&p.to_string_lossy()),
            None => Ok(p),
        });
        let path = match joined {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(rel = o.rel_path, "rejected path from peer");
                self.ctrl(Pb::FileAck(peer::FileAck {
                    xfer_id: x,
                    file_no: o.file_no,
                    skipped: true,
                    ..Default::default()
                }));
                return self.file_err(x, e);
            }
        };
        if !o.rel_path.contains('/') {
            inn.top.push(path.clone());
        }
        if o.dir {
            if let Err(e) = fs::create_dir_all(&path) {
                self.file_err(x, e.to_string());
            }
            return;
        }
        let conflict = if inn.purpose == PURPOSE_FILE {
            inn.conflict
        } else {
            peer::Conflict::Overwrite as i32
        };
        let mut fin = path;
        if fin.exists() {
            if conflict == peer::Conflict::Skip as i32 {
                inn.received += o.size;
                return self.ctrl(Pb::FileAck(peer::FileAck {
                    xfer_id: x,
                    file_no: o.file_no,
                    skipped: true,
                    ..Default::default()
                }));
            } else if conflict != peer::Conflict::Overwrite as i32 {
                fin = unique_name(&fin);
                if let Some(t) = inn.top.last_mut()
                    && !o.rel_path.contains('/')
                {
                    t.clone_from(&fin);
                }
            }
        }
        if let Some(parent) = fin.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut part = fin.clone().into_os_string();
        part.push(PART);
        let part = PathBuf::from(part);
        // Resume: keep what an earlier attempt already wrote.
        let have = fs::metadata(&part)
            .map(|m| m.len())
            .unwrap_or(0)
            .min(o.size);
        match OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&part)
        {
            Ok(f) => {
                inn.open.insert(o.file_no);
                inn.received += have;
                inn.files.insert(
                    o.file_no,
                    InFile {
                        file: BufWriter::with_capacity(FILE_BUF, f),
                        pos: 0,
                        part,
                        fin,
                        mtime: o.mtime,
                        size: o.size,
                    },
                );
                self.ctrl(Pb::FileAck(peer::FileAck {
                    xfer_id: x,
                    file_no: o.file_no,
                    offset: have,
                    ..Default::default()
                }));
            }
            Err(e) => {
                self.ctrl(Pb::FileAck(peer::FileAck {
                    xfer_id: x,
                    file_no: o.file_no,
                    skipped: true,
                    ..Default::default()
                }));
                self.file_err(x, format!("{}: {e}", fin.display()));
            }
        }
    }

    fn on_chunk(&mut self, c: peer::FileChunk) {
        let Some(inn) = self.ins.get_mut(&c.xfer_id) else {
            return;
        };
        inn.received += c.data.len() as u64;
        if mem_purpose(inn.purpose) {
            match chunk_range(c.offset, c.data.len(), inn.total.min(self.clip.max_bytes)) {
                Some((start, end)) => {
                    if inn.mem.len() < end {
                        inn.mem.resize(end, 0);
                    }
                    inn.mem[start..end].copy_from_slice(&c.data);
                }
                None => {
                    tracing::warn!(
                        offset = c.offset,
                        len = c.data.len(),
                        "clipboard chunk out of range: dropped"
                    );
                    inn.mem.clear();
                }
            }
        } else if let Some(f) = inn.files.get_mut(&c.file_no) {
            let ok = match chunk_range(c.offset, c.data.len(), f.size) {
                Some(_) => {
                    let at = if f.pos == c.offset {
                        Ok(f.pos)
                    } else {
                        f.file.seek(SeekFrom::Start(c.offset))
                    };
                    at.and_then(|_| f.file.write_all(&c.data))
                        .map(|()| f.pos = c.offset + c.data.len() as u64)
                }
                None => Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "chunk beyond the declared file size",
                )),
            };
            if let Err(e) = ok {
                let x = c.xfer_id;
                self.file_err(x, e.to_string());
            }
        }
        self.progress_in(c.xfer_id, false);
    }

    fn on_done(&mut self, d: peer::FileDone) {
        let x = d.xfer_id;
        let Some(inn) = self.ins.get_mut(&x) else {
            return;
        };
        if d.file_no == u32::MAX {
            inn.marker = true;
        } else if mem_purpose(inn.purpose) {
            let mut c = Crc::default();
            c.update(&inn.mem);
            inn.open.remove(&d.file_no);
            if c.value() != d.crc32 {
                inn.mem.clear();
            }
        } else if let Some(f) = inn.files.remove(&d.file_no) {
            inn.open.remove(&d.file_no);
            let InFile {
                file,
                part,
                fin,
                mtime,
                ..
            } = f;
            // A write error (disk full) shows at the latest here.
            let file = match file.into_inner() {
                Ok(f) => f,
                Err(e) => {
                    let why = format!("{}: {}", fin.display(), io_text(e.error()));
                    drop(e);
                    self.ctrl(Pb::FileAck(peer::FileAck {
                        xfer_id: x,
                        file_no: d.file_no,
                        skipped: true,
                        ..Default::default()
                    }));
                    self.file_err(x, why);
                    return self.finish_in(x);
                }
            };
            let _ = file.sync_all();
            if mtime > 0 {
                let _ = file.set_modified(UNIX_EPOCH + Duration::from_millis(mtime));
            }
            drop(file);
            let ok = file_matches(&part, d.crc32, &d.blake3);
            let res = if ok {
                // Replaces an existing file in one step: a failed rename
                // leaves the old one in place.
                fs::rename(&part, &fin).map_err(|e| e.to_string())
            } else {
                let _ = fs::remove_file(&part);
                Err(format!("checksum mismatch: {}", fin.display()))
            };
            match res {
                Ok(()) => self.ctrl(Pb::FileAck(peer::FileAck {
                    xfer_id: x,
                    file_no: d.file_no,
                    done: true,
                    ..Default::default()
                })),
                Err(e) => {
                    self.ctrl(Pb::FileAck(peer::FileAck {
                        xfer_id: x,
                        file_no: d.file_no,
                        skipped: true,
                        ..Default::default()
                    }));
                    self.file_err(x, e);
                }
            }
        }
        self.finish_in(x);
    }

    fn finish_in(&mut self, x: u64) {
        let complete = self
            .ins
            .get(&x)
            .is_some_and(|i| i.marker && i.open.is_empty() && i.files.is_empty());
        if !complete {
            return;
        }
        let Some(inn) = self.ins.remove(&x) else {
            return;
        };
        self.event(FilesEvent::Progress {
            xfer: x,
            name: inn.name.clone(),
            upload: false,
            done: inn.total.max(inn.received),
            total: inn.total.max(inn.received),
            bps: 0,
            state: XferState::Done,
            error: String::new(),
            resumed: 0,
        });
        if let Some((tx, _)) = self.waiters.remove(&x) {
            let data = match inn.purpose {
                PURPOSE_CLIP_TEXT => String::from_utf8(inn.mem).ok().map(ClipData::Text),
                PURPOSE_CLIP_IMAGE => (!inn.mem.is_empty()).then_some(ClipData::Image(inn.mem)),
                PURPOSE_CLIP_RTF => crate::richclip::sanitize_rtf(&inn.mem).map(ClipData::Rtf),
                PURPOSE_CLIP_HTML => {
                    crate::richclip::sanitize_cf_html(&inn.mem).map(ClipData::Html)
                }
                _ => Some(ClipData::Files(inn.top)),
            };
            let _ = tx.send(data);
        }
    }

    fn progress_in(&mut self, x: u64, force: bool) {
        let Some(inn) = self.ins.get_mut(&x) else {
            return;
        };
        if !force && inn.last_event.elapsed() < Duration::from_millis(250) {
            return;
        }
        inn.last_event = Instant::now();
        let secs = inn.started.elapsed().as_secs_f64().max(0.001);
        let e = FilesEvent::Progress {
            xfer: x,
            name: inn.name.clone(),
            upload: false,
            done: inn.received,
            total: inn.total,
            bps: (inn.received as f64 / secs) as u64,
            state: XferState::Running,
            error: String::new(),
            resumed: 0,
        };
        self.event(e);
    }

    /// Sender side acknowledgements.
    fn on_ack(&mut self, a: peer::FileAck) {
        let Some(i) = self.outs.iter().position(|o| o.id == a.xfer_id) else {
            return;
        };
        // Receiver-driven pause/resume of downloads.
        if a.file_no == u32::MAX - 1 || a.file_no == u32::MAX - 2 {
            self.outs[i].paused = a.file_no == u32::MAX - 1;
            return;
        }
        let o = &mut self.outs[i];
        if a.skipped || a.done {
            o.pending.remove(&a.file_no);
            if a.skipped
                && let Some(c) = o.cur.as_mut()
                && c.no == a.file_no
            {
                o.sent += c.size.saturating_sub(c.offset);
                o.cur = None;
            }
        } else if let Some(c) = o.cur.as_mut()
            && c.no == a.file_no
            && a.offset > c.offset
        {
            // Resume: the receiver already has the beginning; CRC still covers it.
            let skip = a.offset.min(c.size) - c.offset;
            let mut left = skip;
            let mut buf = vec![0u8; 64 * 1024];
            if let Some(f) = c.file.as_mut() {
                while left > 0 {
                    let n = (left as usize).min(buf.len());
                    if f.read_exact(&mut buf[..n]).is_err() {
                        break;
                    }
                    c.crc.update(&buf[..n]);
                    if let Some(h) = c.b3.as_mut() {
                        h.update(&buf[..n]);
                    }
                    left -= n as u64;
                }
            }
            c.offset += skip - left;
            o.sent += skip - left;
            o.resumed += skip - left;
        }
        self.maybe_finish_out(i);
    }

    fn maybe_finish_out(&mut self, i: usize) {
        let o = &self.outs[i];
        if o.marker_sent && o.cur.is_none() && o.items.is_empty() && o.pending.is_empty() {
            let o = self.outs.remove(i);
            self.progress_out(&o, XferState::Done, "");
        }
    }

    fn progress_out(&self, o: &Out, state: XferState, error: &str) {
        if o.purpose != PURPOSE_FILE {
            return;
        }
        let secs = o.started.elapsed().as_secs_f64().max(0.001);
        self.event(FilesEvent::Progress {
            xfer: o.id,
            name: o.name.clone(),
            upload: o.upload,
            done: o.sent,
            total: o.total,
            bps: (o.sent as f64 / secs) as u64,
            state,
            error: error.into(),
            resumed: o.resumed,
        });
    }

    fn refill(&mut self) {
        let now = Instant::now();
        let rate = f64::from(self.flow.rate_kbps.load(Ordering::Relaxed)) * 125.0;
        let dt = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        self.last_refill = now;
        self.tokens = (self.tokens + dt * rate).min((rate / 4.0).max(CHUNK as f64 * 8.0));
    }

    /// Produces bulk messages while the window and budget allow.
    fn pump_out(&mut self) {
        self.refill();
        let mut i = 0;
        while i < self.outs.len() {
            if self.outs[i].paused {
                if self.outs[i].last_event.elapsed() >= Duration::from_millis(500) {
                    self.outs[i].last_event = Instant::now();
                    self.progress_out(&self.outs[i], XferState::Paused, "");
                }
                i += 1;
                continue;
            }
            loop {
                if self.flow.bulk_in_flight.load(Ordering::Relaxed) >= BULK_WINDOW
                    || self.tokens < CHUNK as f64
                {
                    return;
                }
                let o = &mut self.outs[i];
                if o.cur.is_none() {
                    let Some(item) = o.items.pop_front() else {
                        if !o.marker_sent {
                            o.marker_sent = true;
                            let id = o.id;
                            self.bulk(Pb::FileDone(peer::FileDone {
                                xfer_id: id,
                                file_no: u32::MAX,
                                crc32: 0,
                                last: true,
                                blake3: Vec::new(),
                            }));
                            self.maybe_finish_out(i);
                        }
                        break;
                    };
                    let no = o.next_no;
                    o.next_no += 1;
                    let open = peer::FileOpen {
                        xfer_id: o.id,
                        file_no: no,
                        rel_path: item.rel.clone(),
                        size: item.size,
                        mtime: item.mtime,
                        dir: item.src.is_none(),
                        dest_dir: o.dest_dir.clone(),
                        conflict: o.conflict,
                        purpose: o.purpose,
                    };
                    let (file, mem) = match item.src {
                        None => (None, None),
                        Some(Src::Mem(m)) => (None, Some(m)),
                        Some(Src::Path(p)) => match guard_for(self.policy.as_deref(), self.host)
                            .and_then(|_g| File::open(&p).map_err(|e| io_text(&e)))
                        {
                            Ok(f) => (Some(BufReader::with_capacity(FILE_BUF, f)), None),
                            Err(e) => {
                                o.sent += item.size;
                                let id = o.id;
                                self.file_err(id, format!("{}: {e}", p.display()));
                                continue;
                            }
                        },
                    };
                    let is_dir = open.dir;
                    self.tokens -= 64.0;
                    self.bulk(Pb::FileOpen(open));
                    let o = &mut self.outs[i];
                    if !is_dir {
                        o.pending.insert(no);
                        o.cur = Some(Cur {
                            no,
                            file,
                            mem,
                            size: item.size,
                            offset: 0,
                            crc: Crc::default(),
                            b3: (STRONG_VERIFY.load(Ordering::Relaxed) && !mem_purpose(o.purpose))
                                .then(blake3::Hasher::new),
                        });
                    }
                    continue;
                }
                let id = o.id;
                let Some(c) = o.cur.as_mut() else { continue };
                let n = ((c.size - c.offset) as usize).min(CHUNK);
                let mut data = vec![0u8; n];
                let ok = match (&mut c.file, &c.mem) {
                    (Some(f), _) => f.read_exact(&mut data).is_ok(),
                    (None, Some(m)) => {
                        data.copy_from_slice(&m[c.offset as usize..c.offset as usize + n]);
                        true
                    }
                    _ => true,
                };
                if !ok {
                    let no = c.no;
                    o.cur = None;
                    o.pending.remove(&no);
                    self.file_err(id, "read error (file changed?)".into());
                    continue;
                }
                if n > 0 {
                    c.crc.update(&data);
                    if let Some(h) = c.b3.as_mut() {
                        h.update(&data);
                    }
                    let offset = c.offset;
                    c.offset += n as u64;
                    o.sent += n as u64;
                    let no = c.no;
                    self.tokens -= n as f64;
                    self.bulk(Pb::FileChunk(peer::FileChunk {
                        xfer_id: id,
                        file_no: no,
                        offset,
                        data,
                    }));
                }
                let o = &mut self.outs[i];
                if let Some(c) = o.cur.as_ref()
                    && c.offset >= c.size
                {
                    let done = peer::FileDone {
                        xfer_id: id,
                        file_no: c.no,
                        crc32: c.crc.value(),
                        last: false,
                        blake3: c
                            .b3
                            .as_ref()
                            .map(|h| h.finalize().as_bytes().to_vec())
                            .unwrap_or_default(),
                    };
                    o.cur = None;
                    self.bulk(Pb::FileDone(done));
                }
                let o = &mut self.outs[i];
                if o.last_event.elapsed() >= Duration::from_millis(250) {
                    o.last_event = Instant::now();
                    self.progress_out(&self.outs[i], XferState::Running, "");
                }
            }
            i += 1;
        }
    }
}

impl In {
    fn new(purpose: u32, dest: PathBuf, conflict: i32, name: String) -> In {
        In {
            purpose,
            dest,
            conflict,
            files: HashMap::new(),
            mem: Vec::new(),
            total: 0,
            received: 0,
            started: Instant::now(),
            marker: false,
            open: HashSet::new(),
            top: Vec::new(),
            name,
            last_event: Instant::now(),
        }
    }
}

/// Chat limits: size and rate (per direction).
pub struct ChatLimiter {
    tokens: f64,
    last: Instant,
}

impl Default for ChatLimiter {
    fn default() -> Self {
        ChatLimiter {
            tokens: 10.0,
            last: Instant::now(),
        }
    }
}

impl ChatLimiter {
    /// Accepts a message (burst 10, then 2 per second) and truncates it to 4 KiB.
    pub fn accept(&mut self, text: &str) -> Option<String> {
        let now = Instant::now();
        self.tokens =
            (self.tokens + now.saturating_duration_since(self.last).as_secs_f64() * 2.0).min(10.0);
        self.last = now;
        if self.tokens < 1.0 || text.trim().is_empty() {
            return None;
        }
        self.tokens -= 1.0;
        let mut end = text.len().min(MAX_CHAT);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Some(text[..end].to_string())
    }
}

/// Mutex-guarded slot for a reply (clipboard thread waiting for data).
pub type ClipReply = Arc<Mutex<Option<ClipData>>>;

#[cfg(test)]
mod tests {
    use super::*;

    /// Optional strong verify: the CRC always, BLAKE3 when the sender sent
    /// one; a flipped byte with a matching CRC-sized check still fails.
    #[test]
    fn strong_verify_checks_blake3_when_present() {
        let dir = std::env::temp_dir().join(format!("archdesk-b3-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("f.bin");
        let data: Vec<u8> = (0..200_000u32).map(|i| (i * 7) as u8).collect();
        fs::write(&p, &data).unwrap();
        let mut c = Crc::default();
        c.update(&data);
        let b3 = *blake3::hash(&data).as_bytes();
        assert!(file_matches(&p, c.value(), &[]), "CRC only (older sender)");
        assert!(file_matches(&p, c.value(), &b3));
        let mut bad = b3;
        bad[0] ^= 1;
        assert!(!file_matches(&p, c.value(), &bad));
        assert!(!file_matches(&p, c.value() ^ 1, &b3));
        // Incremental (chunks, as sent) equals the one-shot hash.
        let mut h = blake3::Hasher::new();
        for ch in data.chunks(CHUNK) {
            h.update(ch);
        }
        assert_eq!(*h.finalize().as_bytes(), b3);
        let _ = fs::remove_dir_all(&dir);
    }
    /// M2: peer-chosen chunk offsets/lengths never wrap or exceed the limit
    /// (deterministic fuzz over hostile values; no panic is reachable).
    #[test]
    fn chunk_range_is_checked() {
        assert_eq!(chunk_range(0, 10, 10), Some((0, 10)));
        assert_eq!(chunk_range(5, 5, 10), Some((5, 10)));
        assert_eq!(chunk_range(6, 5, 10), None, "beyond declared size");
        assert_eq!(chunk_range(u64::MAX - 3, 10, u64::MAX), None, "wraps");
        assert_eq!(chunk_range(u64::MAX, 1, 32 << 20), None);
        let mut s = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..100_000 {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            let off = match s % 4 {
                0 => s,
                1 => u64::MAX - (s % 4096),
                2 => s % (64 << 20),
                _ => s % 1024,
            };
            let len = (s >> 40) as usize % 70_000;
            let limit = (s >> 20) % (40 << 20);
            if let Some((a, b)) = chunk_range(off, len, limit) {
                assert!(a <= b && b as u64 <= limit && b - a == len);
            }
        }
    }
    #[test]
    fn crc32_known_value() {
        let mut c = Crc::default();
        c.update(b"123456789");
        assert_eq!(c.value(), 0xCBF4_3926);
    }

    #[test]
    fn path_rules() {
        let base = std::env::temp_dir();
        assert!(safe_join(&base, "a/b.txt").is_ok());
        for bad in [
            "../x",
            "a/../../x",
            "C:x",
            "a:stream",
            "",
            "./.",
            "name.",
            "x\0y",
        ] {
            assert!(safe_join(&base, bad).is_err(), "{bad}");
        }
        let root = if cfg!(windows) { "C:\\Windows" } else { "/sys" };
        let pol = PathPolicy {
            deny_write: vec![PathBuf::from(root)],
            ..Default::default()
        };
        let inside = format!("{root}{}x", std::path::MAIN_SEPARATOR);
        assert!(pol.check_read(&inside).is_ok());
        assert!(pol.check_write(&inside).is_err());
        let up = if cfg!(windows) {
            "C:\\Users\\..\\Windows"
        } else {
            "/home/../sys"
        };
        assert!(pol.check_read(up).is_err());
        assert!(pol.check_read("relative\\x").is_err());
        assert!(pol.check_read("\\\\?\\C:\\x").is_err());
        let near = format!("{root}Apps");
        assert!(
            pol.check_write(&near).is_ok(),
            "prefix without a separator is another folder"
        );
    }

    /// L1: deny_write cannot be bypassed with 8.3 names, trailing dots,
    /// UNC / admin shares or DOS device names.
    #[test]
    fn deny_write_bypasses_are_refused() {
        for dev in ["CON", "nul", "aux.txt", "COM1", "lpt9.log", "CONOUT$"] {
            assert!(dos_device(dev), "{dev}");
            assert!(safe_join(&std::env::temp_dir(), dev).is_err(), "{dev}");
        }
        assert!(!dos_device("console") && !dos_device("com10") && !dos_device("auxiliary"));
        if !cfg!(windows) {
            return;
        }
        let win = std::env::var("SystemRoot").unwrap_or(r"C:\Windows".into());
        let pol = PathPolicy {
            deny_write: vec![PathBuf::from(&win)],
            ..Default::default()
        };
        let drive = &win[..2];
        for bad in [
            format!(r"{win}.\System32\x.dll"),
            format!(r"{win}\System32\x .dll"),
            r"\\localhost\C$\Windows\x.dll".to_string(),
            r"\\?\C:\Windows\x.dll".to_string(),
            format!(r"{drive}\NUL"),
        ] {
            assert!(pol.check_write(&bad).is_err(), "{bad}");
        }
        // 8.3 short name of the Windows folder resolves to it.
        if let Some(short) = short_name(&win) {
            assert!(
                pol.check_write(&format!(r"{short}\x.txt")).is_err(),
                "{short}"
            );
        }
        let ok = std::env::temp_dir().join("archdesk-ok.txt");
        assert!(pol.check_write(&ok.to_string_lossy()).is_ok());
    }

    /// #14: NTFS alternate data streams are refused in absolute paths;
    /// an ordinary drive path is still accepted.
    #[cfg(windows)]
    #[test]
    fn alternate_data_streams_are_refused() {
        let pol = PathPolicy::default();
        for bad in [
            r"C:\dir\file.txt:stream",
            r"C:\dir\file.txt:stream:$DATA",
            r"C:\dir\file.txt::$DATA",
            r"C:\dir:ads\file.txt",
        ] {
            assert!(pol.check_read(bad).is_err(), "{bad}");
            assert!(pol.check_write(bad).is_err(), "{bad}");
        }
        // Device namespace and UNC forms stay refused, with or without a stream.
        for bad in [r"\\?\C:\dir\file.txt:stream", r"\\server\share\f.txt:s"] {
            assert!(pol.check_read(bad).is_err(), "{bad}");
        }
        let ok = std::env::temp_dir().join("archdesk-ads-ok.txt");
        assert_eq!(pol.check_read(&ok.to_string_lossy()), Ok(ok.clone()));
        assert!(pol.check_read(r"C:\dir\file.txt").is_ok());
    }

    /// `C:\WINDOWS` has no short name; Program Files does (PROGRA~1).
    #[cfg(windows)]
    fn short_name(_win: &str) -> Option<String> {
        let pf = std::env::var("ProgramFiles").ok()?;
        let p = PathPolicy {
            deny_write: vec![PathBuf::from(&pf)],
            ..Default::default()
        };
        let short = format!(r"{}\PROGRA~1", &pf[..2]);
        // Only meaningful when the short name exists on this volume.
        std::fs::metadata(&short).ok()?;
        assert!(p.check_write(&format!(r"{short}\x.txt")).is_err());
        None
    }

    #[cfg(not(windows))]
    fn short_name(_win: &str) -> Option<String> {
        None
    }

    #[test]
    fn unique_names() {
        let d = std::env::temp_dir().join(format!("archdesk-uniq-{}", std::process::id()));
        let _ = fs::create_dir_all(&d);
        fs::write(d.join("a.txt"), b"1").unwrap();
        assert_eq!(unique_name(&d.join("a.txt")), d.join("a (2).txt"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn chat_limits() {
        let mut l = ChatLimiter::default();
        let long = "я".repeat(5000);
        assert!(l.accept(&long).unwrap().len() <= MAX_CHAT);
        for _ in 0..9 {
            assert!(l.accept("hi").is_some());
        }
        assert!(l.accept("flood").is_none());
    }
}
