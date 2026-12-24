//! File manager (F, controller): "This PC" and "Remote PC" panes as cards
//! with breadcrumbs (click to type a path), sortable columns, vector file /
//! folder / drive glyphs (local drives with usage bars), multi-select, inline
//! rename, drag & drop between the panes and from Explorer, and a themed
//! transfer queue (progress, speed, time left, pause / cancel). All drawn
//! with the app's tokens; no native list views. Runs on the session viewer
//! thread; remote operations become [`FilesCmd`]s for the session, results
//! arrive as [`FilesEvent`]s.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;

use archdesk_proto::peer::{Conflict, FsEntry};
use archdesk_session::xfer::{FilesCmd, FilesEvent, XferState};
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CONTROL, VK_SHIFT};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::strings::{S, tr, trf};
use crate::ui::dialog::{self, Kind};
use crate::ui::host::{self, Ev, Host, MenuItem, Spec, View};
use crate::ui::icons::Icon;
use crate::ui::layout::{Col, Rect, Row as LRow};
use crate::ui::scene::{Align, Btn, HitKind, Id, Ui};
use crate::ui::theme::{Color, Theme, gap, icon, radius, size, sp, ts};

thread_local! {
    static FM: Cell<HWND> = const { Cell::new(std::ptr::null_mut()) };
    static CMDS: RefCell<Vec<FilesCmd>> = const { RefCell::new(Vec::new()) };
}

fn cmd(c: FilesCmd) {
    CMDS.with(|q| q.borrow_mut().push(c));
}

/// Commands produced since the last call (forwarded to the session).
pub fn take_commands() -> Vec<FilesCmd> {
    let mut v = CMDS.with(|q| std::mem::take(&mut *q.borrow_mut()));
    v.extend(crate::ole_drag::take_commands());
    v
}

// ---------------------------------------------------------------- helpers

/// "1.5 KB" (English) / "1,5 КБ" (Russian UI: local units, decimal comma).
pub fn human(b: u64) -> String {
    let ru = crate::strings::lang() == crate::strings::Lang::Ru;
    let units: [&str; 5] = if ru {
        ["Б", "КБ", "МБ", "ГБ", "ТБ"]
    } else {
        ["B", "KB", "MB", "GB", "TB"]
    };
    let mut v = b as f64;
    let mut i = 0;
    while v >= 1024.0 && i < units.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{b} {}", units[0])
    } else if ru {
        format!("{v:.1} {}", units[i]).replacen('.', ",", 1)
    } else {
        format!("{v:.1} {}", units[i])
    }
}

/// "/s" after a rate, in the UI language.
fn per_second() -> &'static str {
    if crate::strings::lang() == crate::strings::Lang::Ru {
        "/с"
    } else {
        "/s"
    }
}

/// "YYYY-MM-DD HH:MM" from ms since the epoch (UTC, or local-encoded ms).
pub fn fmt_time(ms: u64) -> String {
    if ms == 0 {
        return String::new();
    }
    let secs = (ms / 1000) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Civil-from-days (H. Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60
    )
}

pub fn rjoin(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        // The drive list: entries are drive roots.
        return name.to_string();
    }
    if dir.ends_with('\\') || dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}\\{name}")
    }
}

pub fn rparent(dir: &str) -> Option<String> {
    let t = dir.trim_end_matches(['\\', '/']);
    let i = t.rfind(['\\', '/'])?;
    let p = &t[..i];
    Some(if p.ends_with(':') {
        format!("{p}\\")
    } else {
        p.to_string()
    })
}

/// One level up; a drive root goes up to the drive list (empty path).
pub fn up(dir: &str) -> Option<String> {
    if dir.is_empty() {
        return None;
    }
    Some(rparent(dir).unwrap_or_default())
}

/// Breadcrumbs of a path: (label, path), drive list first.
pub fn crumbs(dir: &str) -> Vec<(String, String)> {
    let mut out = vec![(String::new(), String::new())];
    if dir.is_empty() {
        return out;
    }
    let mut acc = String::new();
    for (i, part) in dir.split(['\\', '/']).filter(|p| !p.is_empty()).enumerate() {
        if i == 0 && part.ends_with(':') {
            acc = format!("{part}\\");
            out.push((acc.clone(), acc.clone()));
        } else {
            acc = rjoin(
                if acc.is_empty() && dir.starts_with('/') {
                    "/"
                } else {
                    &acc
                },
                part,
            );
            out.push((part.to_string(), acc.clone()));
        }
    }
    out
}

/// Readable text for an error reported by the host.
pub fn friendly(err: &str) -> String {
    let e = err.to_ascii_lowercase();
    if e.contains("not allowed") || e.contains("does not share files") {
        tr(S::FmNotAllowed).into()
    } else if e.contains("no user") {
        tr(S::FmNoUser).into()
    } else if e.contains("access denied") || e.contains("access is denied") {
        tr(S::FmAccessDenied).into()
    } else if e.contains("not found") || e.contains("cannot find") {
        tr(S::FmNotFound).into()
    } else {
        err.to_string()
    }
}

/// The drives of this PC with their details.
fn local_drives() -> Vec<FsEntry> {
    let names: Vec<String> = (b'A'..=b'Z').map(|c| format!("{}:\\", c as char)).collect();
    let infos = crate::places::drive_infos(&names);
    names
        .into_iter()
        .zip(infos)
        .filter_map(|(name, info)| {
            let (label, kind, size, free) = info?;
            Some(FsEntry {
                name,
                dir: true,
                label,
                kind,
                size,
                free,
                ..Default::default()
            })
        })
        .collect()
}

/// Moves files and folders of this PC to the Recycle Bin. Windows itself asks
/// about those that do not fit there (a USB stick, a very large folder).
fn recycle(owner: HWND, paths: &[String]) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
        FOF_WANTNUKEWARNING, SHFILEOPSTRUCTW, SHFileOperationW,
    };
    if paths.is_empty() {
        return Ok(());
    }
    let from = double_nul(paths);
    let mut op = SHFILEOPSTRUCTW {
        hwnd: owner,
        wFunc: FO_DELETE,
        pFrom: from.as_ptr(),
        pTo: std::ptr::null(),
        fFlags: (FOF_ALLOWUNDO
            | FOF_NOCONFIRMATION
            | FOF_NOERRORUI
            | FOF_SILENT
            | FOF_WANTNUKEWARNING) as u16,
        fAnyOperationsAborted: 0,
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: std::ptr::null(),
    };
    // SAFETY: `from` is a double-NUL-terminated list that outlives the call.
    let r = unsafe { SHFileOperationW(&mut op) };
    if r == 0 {
        Ok(())
    } else {
        let e = std::io::Error::from_raw_os_error(r);
        Err(format!(
            "{}: {}",
            paths[0],
            archdesk_session::xfer::io_text(&e)
        ))
    }
}

/// `a\0b\0\0`: the path list of `SHFileOperationW`.
fn double_nul(paths: &[String]) -> Vec<u16> {
    let mut v: Vec<u16> = Vec::new();
    for p in paths {
        v.extend(p.encode_utf16());
        v.push(0);
    }
    v.push(0);
    v
}

fn local_list(dir: &str) -> Result<Vec<FsEntry>, String> {
    Ok(std::fs::read_dir(dir)
        .map_err(|e| archdesk_session::xfer::io_text(&e))?
        .filter_map(Result::ok)
        .map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            match e.metadata() {
                Ok(md) => FsEntry {
                    name,
                    dir: md.is_dir(),
                    size: if md.is_dir() { 0 } else { md.len() },
                    mtime: md
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map_or(0, |d| d.as_millis() as u64),
                    ..Default::default()
                },
                Err(_) => FsEntry {
                    name,
                    dir: e.file_type().is_ok_and(|t| t.is_dir()),
                    ..Default::default()
                },
            }
        })
        .collect())
}

fn key_down(vk: u16) -> bool {
    // SAFETY: trivial query.
    unsafe { GetKeyState(i32::from(vk)) < 0 }
}

/// Glyph for an entry.
fn glyph(e: &FsEntry, at_root: bool) -> Icon {
    if at_root {
        Icon::Drive
    } else if e.dir {
        Icon::Folder
    } else {
        Icon::File
    }
}

/// Quick-access item: glyph, label, path, (total, free) bytes.
type QuickItem = (Icon, String, String, Option<(u64, u64)>);

/// "Label (Key)" for tooltips; no key = the label alone.
fn with_key(label: &str, key: &str) -> String {
    if key.is_empty() {
        label.to_owned()
    } else {
        format!("{label} ({key})")
    }
}

/// Drive glyph from `GetDriveType` (2 removable, 4 network).
fn drive_glyph(kind: u32) -> Icon {
    match kind {
        2 => Icon::Usb,
        4 => Icon::Network,
        _ => Icon::Drive,
    }
}

fn place_glyph(kind: u32) -> Icon {
    use archdesk_session::xfer::place::*;
    match kind {
        DESKTOP => Icon::Monitor,
        DOWNLOADS => Icon::Download,
        DOCUMENTS => Icon::File,
        PICTURES => Icon::Image,
        VIDEOS => Icon::Film,
        MUSIC => Icon::Music,
        HOME => Icon::Home,
        TEMP => Icon::Clock,
        _ => Icon::Folder,
    }
}

fn place_label(kind: u32, fallback: &str) -> String {
    use archdesk_session::xfer::place::*;
    let s = match kind {
        DESKTOP => S::PlDesktop,
        DOWNLOADS => S::PlDownloads,
        DOCUMENTS => S::PlDocuments,
        PICTURES => S::PlPictures,
        VIDEOS => S::PlVideos,
        MUSIC => S::PlMusic,
        HOME => S::PlHome,
        TEMP => S::PlTemp,
        _ => return fallback.to_owned(),
    };
    tr(s).to_owned()
}

/// "Windows (C:)" or "C:".
fn drive_label(e: &FsEntry) -> String {
    let letter = e.name.trim_end_matches(['\\', '/']);
    if e.label.is_empty() {
        letter.to_owned()
    } else {
        format!("{} ({letter})", e.label)
    }
}

/// Places derived from a home folder (hosts before 1.7 have no PLACES).
fn places_guess(home: &str) -> Vec<FsEntry> {
    use archdesk_session::xfer::place::*;
    let mut v: Vec<FsEntry> = [
        (DESKTOP, "Desktop"),
        (DOWNLOADS, "Downloads"),
        (DOCUMENTS, "Documents"),
        (PICTURES, "Pictures"),
        (VIDEOS, "Videos"),
        (MUSIC, "Music"),
    ]
    .iter()
    .map(|(k, n)| FsEntry {
        name: (*n).into(),
        dir: true,
        path: rjoin(home, n),
        kind: *k,
        ..Default::default()
    })
    .collect();
    v.push(FsEntry {
        name: home.into(),
        dir: true,
        path: home.into(),
        kind: HOME,
        ..Default::default()
    });
    v
}

fn same_path(a: &str, b: &str) -> bool {
    let n = |s: &str| s.trim_end_matches(['\\', '/']).to_lowercase();
    n(a) == n(b)
}

/// Per-pane visit history (Back / Forward): bounded, a new visit after
/// going back drops the forward part. "" = the drive list.
#[derive(Default, Clone, Debug, PartialEq)]
pub struct History {
    items: Vec<String>,
    at: usize,
}

pub const HISTORY_MAX: usize = 50;

impl History {
    /// Records arriving at `p` (repeats of the current location are ignored).
    pub fn visit(&mut self, p: &str) {
        if self
            .items
            .get(self.at)
            .is_some_and(|c| same_path(c, p) && c.len() == p.len())
        {
            return;
        }
        if !self.items.is_empty() {
            self.items.truncate(self.at + 1);
        }
        self.items.push(p.to_owned());
        if self.items.len() > HISTORY_MAX {
            self.items.remove(0);
        }
        self.at = self.items.len() - 1;
    }
    pub fn back(&mut self) -> Option<String> {
        (self.at > 0 && !self.items.is_empty()).then(|| {
            self.at -= 1;
            self.items[self.at].clone()
        })
    }
    pub fn forward(&mut self) -> Option<String> {
        (self.at + 1 < self.items.len()).then(|| {
            self.at += 1;
            self.items[self.at].clone()
        })
    }
    pub fn peek_back(&self) -> Option<&str> {
        (self.at > 0)
            .then(|| self.items.get(self.at - 1).map(String::as_str))
            .flatten()
    }
    pub fn peek_forward(&self) -> Option<&str> {
        self.items.get(self.at + 1).map(String::as_str)
    }
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.items.len()
    }
}

// ----------------------------------------------------------------- model

#[derive(Default)]
pub struct Pane {
    pub cwd: String,
    pub entries: Vec<FsEntry>,
    /// Shown instead of entries: empty folder, access denied, not allowed ...
    pub state: Option<String>,
    pub sel: Vec<usize>,
    anchor: Option<usize>,
    pub sort_col: u8,
    pub asc: bool,
    pub scroll: i32,
    pub editing: bool,
    pub path_text: String,
    pub renaming: Option<usize>,
    pub rename_text: String,
    pub usage: Vec<(String, (u64, u64))>,
    list_h: i32,
    content_h: i32,
    /// Visit history (Back / Forward).
    pub hist: History,
    /// The next [`Pane::set`] comes from Back / Forward (not a new visit).
    hist_nav: bool,
    /// Quick access: known folders (`path`, `kind`) and drives (`label`, `kind`, `size`/`free`).
    pub places: Vec<FsEntry>,
    pub drives: Vec<FsEntry>,
}

impl Pane {
    fn new(_remote: bool) -> Pane {
        Pane {
            asc: true,
            ..Default::default()
        }
    }

    fn sort(&mut self) {
        let (col, asc) = (self.sort_col, self.asc);
        self.entries.sort_by(|a, b| {
            let o = match col {
                1 => a.size.cmp(&b.size),
                2 => a.mtime.cmp(&b.mtime),
                _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            };
            b.dir.cmp(&a.dir).then(if asc { o } else { o.reverse() })
        });
    }

    fn set(&mut self, cwd: &str, entries: Vec<FsEntry>, state: Option<String>) {
        if !std::mem::take(&mut self.hist_nav) {
            self.hist.visit(cwd);
        }
        self.cwd = cwd.to_string();
        self.entries = entries;
        self.state = state;
        self.sel.clear();
        self.anchor = None;
        self.scroll = 0;
        self.renaming = None;
        self.editing = false;
        self.sort();
    }

    fn selected(&self) -> Vec<(String, FsEntry)> {
        self.sel
            .iter()
            .filter_map(|i| self.entries.get(*i))
            .map(|e| (rjoin(&self.cwd, &e.name), e.clone()))
            .collect()
    }

    fn click_row(&mut self, i: usize) {
        if key_down(VK_SHIFT)
            && let Some(a) = self.anchor
        {
            let (lo, hi) = (a.min(i), a.max(i));
            self.sel = (lo..=hi).collect();
        } else if key_down(VK_CONTROL) {
            if let Some(k) = self.sel.iter().position(|x| *x == i) {
                self.sel.remove(k);
            } else {
                self.sel.push(i);
            }
            self.anchor = Some(i);
        } else {
            self.sel = vec![i];
            self.anchor = Some(i);
        }
    }
}

struct Xfer {
    id: u64,
    name: String,
    upload: bool,
    done: u64,
    total: u64,
    bps: u64,
    state: XferState,
    error: String,
}

#[derive(Clone, Copy)]
struct Drag {
    from_remote: bool,
    x0: i32,
    y0: i32,
    active: bool,
    over: Option<bool>,
}

pub struct FilesView {
    pub peer: String,
    pub l: Pane,
    pub r: Pane,
    active_remote: bool,
    rows: Vec<Xfer>,
    /// 0 = ask, 1 = skip, 2 = overwrite, 3 = keep both.
    conflict: usize,
    dense: bool,
    drag: Option<Drag>,
    /// Files from Explorer hover the window (true = over the remote target).
    drag_in: Option<bool>,
    home_pending: bool,
    remote_req: Option<String>,
    /// Pane rectangles of the last build (drag targets).
    rects: [Rect; 2],
    edit_focus: Option<Id>,
}

// ids: pane base + offsets; queue base. A folder may hold very many files:
// the rows of one pane must never reach the ids of the other.
const PL: Id = 1_000_000;
const PR: Id = 2_000_000;
const UP: Id = 1;
const REFRESH: Id = 2;
const MKDIR: Id = 3;
const RENAME: Id = 4;
const DELETE: Id = 5;
const VIEW: Id = 6;
const XFER: Id = 7;
const PATHBAR: Id = 8;
const F_PATH: Id = 9;
const SORT: Id = 10;
const BACK: Id = 11;
const FWD: Id = 12;
const DRIVE: Id = 14;
/// Quick-access items (places, then drives).
const QA: Id = 500;
const F_RENAME: Id = 13;
const CRUMB: Id = 20;
const ROW: Id = 1000;
/// Rows of a pane that can be clicked.
const MAX_ROWS: Id = PR - PL - ROW;
const Q: Id = 3_000_000;
const Q_CONFLICT: Id = 1;
const Q_CLEAR: Id = 2;
const Q_ROW: Id = 100;

fn base(remote: bool) -> Id {
    if remote { PR } else { PL }
}

impl FilesView {
    pub fn new(peer: &str) -> FilesView {
        FilesView {
            peer: peer.to_owned(),
            l: Pane::new(false),
            r: Pane::new(true),
            active_remote: false,
            rows: Vec::new(),
            conflict: 0,
            dense: false,
            drag: None,
            drag_in: None,
            home_pending: true,
            remote_req: None,
            rects: [Rect::default(); 2],
            edit_focus: None,
        }
    }

    fn pane(&mut self, remote: bool) -> &mut Pane {
        if remote { &mut self.r } else { &mut self.l }
    }

    fn go_local(&mut self, h: Option<&mut Host>, dir: &str) {
        if dir.is_empty() {
            let entries = local_drives();
            self.l.usage = entries
                .iter()
                .filter(|e| e.size > 0)
                .map(|e| (e.name.clone(), (e.size, e.free)))
                .collect();
            self.l.drives.clone_from(&entries);
            self.l.set("", entries, None);
        } else {
            match local_list(dir) {
                Ok(v) => {
                    let st = v.is_empty().then(|| tr(S::FmEmpty).to_owned());
                    self.l.set(dir, v, st);
                }
                Err(e) => {
                    self.l.set(dir, Vec::new(), Some(friendly(&e)));
                }
            }
        }
        if let Some(h) = h {
            h.invalidate();
        }
    }

    fn go_remote(&mut self, dir: &str) {
        self.remote_req = Some(dir.to_string());
        if dir.is_empty() {
            cmd(FilesCmd::Drives);
        } else {
            cmd(FilesCmd::List {
                path: dir.to_string(),
            });
        }
    }

    fn go(&mut self, h: &mut Host, remote: bool, dir: &str) {
        if remote {
            self.go_remote(dir);
        } else {
            self.go_local(Some(h), dir);
        }
    }

    /// Back (`fwd` = false) / Forward one step in the pane's history.
    fn step(&mut self, h: &mut Host, remote: bool, fwd: bool) {
        let p = self.pane(remote);
        let to = if fwd { p.hist.forward() } else { p.hist.back() };
        if let Some(to) = to {
            self.pane(remote).hist_nav = true;
            self.go(h, remote, &to);
        }
    }

    /// Quick-access items: (glyph, label, path, (total, free)) — places
    /// first, then drives (with usage when known).
    fn quick(&self, remote: bool) -> Vec<QuickItem> {
        let p = if remote { &self.r } else { &self.l };
        p.places
            .iter()
            .map(|e| {
                (
                    place_glyph(e.kind),
                    place_label(e.kind, &e.name),
                    e.path.clone(),
                    None,
                )
            })
            .chain(p.drives.iter().map(|e| {
                (
                    drive_glyph(e.kind),
                    drive_label(e),
                    e.name.clone(),
                    (e.size > 0).then_some((e.size, e.free)),
                )
            }))
            .collect()
    }

    /// Drive picker (our dropdown) under the drive chip.
    fn pick_drive(&mut self, h: &mut Host, remote: bool) {
        let p = if remote { &self.r } else { &self.l };
        let cur = p.cwd.get(..3).unwrap_or("").to_lowercase();
        let mut items = vec![MenuItem::new(1, tr(S::FmDrives)).check(p.cwd.is_empty())];
        for (i, e) in p.drives.iter().enumerate() {
            let mut t = drive_label(e);
            if e.size > 0 {
                t = format!(
                    "{t}  \u{00b7}  {}",
                    trf(S::FmFree, &[&human(e.free), &human(e.size)])
                );
            }
            items.push(MenuItem::new(i as u32 + 2, t).check(e.name.to_lowercase() == cur));
        }
        let Some(c) = h.menu_below(base(remote) + DRIVE, &items) else {
            return;
        };
        let to = if c == 1 {
            String::new()
        } else {
            let p = if remote { &self.r } else { &self.l };
            match p.drives.get(c as usize - 2) {
                Some(e) => e.name.clone(),
                None => return,
            }
        };
        self.go(h, remote, &to);
    }

    fn refresh(&mut self, h: &mut Host, remote: bool) {
        let d = self.pane(remote).cwd.clone();
        self.go(h, remote, &d);
    }

    fn open_entry(&mut self, h: &mut Host, remote: bool, i: usize) {
        let p = self.pane(remote);
        let Some(e) = p.entries.get(i).cloned() else {
            return;
        };
        if e.dir {
            let t = rjoin(&p.cwd, &e.name);
            self.go(h, remote, &t);
        } else if remote {
            self.r.sel = vec![i];
            self.download(h);
        }
    }

    /// Conflict policy for names landing in `target` (asks when needed).
    fn conflict_for(&self, h: &Host, target: &Pane, names: &[String]) -> Option<i32> {
        match self.conflict {
            1 => return Some(Conflict::Skip as i32),
            2 => return Some(Conflict::Overwrite as i32),
            3 => return Some(Conflict::Rename as i32),
            _ => {}
        }
        let clash = names
            .iter()
            .filter(|n| {
                target
                    .entries
                    .iter()
                    .any(|e| e.name.eq_ignore_ascii_case(n))
            })
            .count();
        if clash == 0 {
            return Some(Conflict::Rename as i32);
        }
        match dialog::ask(
            h.hwnd,
            Kind::Warning,
            tr(S::FmConflictTitle),
            &trf(S::FmExistsShort, &[&clash.to_string()]),
            &[
                (tr(S::Cancel), Btn::Ghost),
                (tr(S::ConflictSkip), Btn::Secondary),
                (tr(S::FmKeepBothShort), Btn::Secondary),
                (tr(S::ConflictOverwrite), Btn::Primary),
            ],
        ) {
            Some(1) => Some(Conflict::Skip as i32),
            Some(2) => Some(Conflict::Rename as i32),
            Some(3) => Some(Conflict::Overwrite as i32),
            _ => None,
        }
    }

    fn upload(&mut self, h: &mut Host, paths: Vec<PathBuf>) {
        if paths.is_empty() || self.r.cwd.is_empty() {
            return;
        }
        let names: Vec<String> = paths
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        if let Some(conflict) = self.conflict_for(h, &self.r, &names) {
            cmd(FilesCmd::Upload {
                local: paths,
                remote_dir: self.r.cwd.clone(),
                conflict,
            });
        }
    }

    fn download(&mut self, h: &mut Host) {
        let sel = self.r.selected();
        if sel.is_empty() || self.l.cwd.is_empty() {
            return;
        }
        let names: Vec<String> = sel.iter().map(|(_, e)| e.name.clone()).collect();
        if let Some(conflict) = self.conflict_for(h, &self.l, &names) {
            cmd(FilesCmd::Download {
                remote: sel.into_iter().map(|(p, _)| p).collect(),
                local_dir: PathBuf::from(&self.l.cwd),
                conflict,
            });
        }
    }

    /// The drag of remote rows left the window: hand it to OLE (Explorer).
    fn drag_out(&mut self, h: &mut Host) {
        self.drag = None;
        let files: Vec<crate::ole_drag::OutFile> = self
            .r
            .selected()
            .into_iter()
            .map(|(remote, e)| crate::ole_drag::OutFile {
                remote,
                name: e.name,
                size: e.size,
                mtime_ms: e.mtime,
                dir: e.dir,
            })
            .collect();
        if files.is_empty() {
            return;
        }
        // SAFETY: plain query.
        let tid = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
        crate::ole_drag::drag_out(files, tid);
        h.invalidate();
    }

    fn transfer(&mut self, h: &mut Host, from_remote: bool) {
        if from_remote {
            self.download(h);
        } else {
            let paths = self
                .l
                .selected()
                .into_iter()
                .map(|(p, _)| PathBuf::from(p))
                .collect();
            self.upload(h, paths);
        }
    }

    fn delete(&mut self, h: &mut Host, remote: bool) {
        let sel = self.pane(remote).selected();
        if sel.is_empty() {
            return;
        }
        if dialog::ask(
            h.hwnd,
            Kind::Warning,
            tr(S::FmDeleteTitle),
            &trf(
                if remote {
                    S::FmConfirmDelete
                } else {
                    S::FmConfirmRecycle
                },
                &[&sel.len().to_string()],
            ),
            &[
                (tr(S::Cancel), Btn::Secondary),
                (tr(S::Remove), Btn::Danger),
            ],
        ) != Some(1)
        {
            return;
        }
        if remote {
            for (path, _) in sel {
                cmd(FilesCmd::Delete { path });
            }
            return;
        }
        let paths: Vec<String> = sel.into_iter().map(|(p, _)| p).collect();
        if let Err(e) = recycle(h.hwnd, &paths) {
            dialog::info(h.hwnd, Kind::Error, tr(S::Error), &e);
        }
        self.refresh(h, false);
    }

    fn mkdir(&mut self, h: &mut Host, remote: bool) {
        let p = self.pane(remote);
        if p.cwd.is_empty() {
            return;
        }
        let base_name = tr(S::FmNewFolderName);
        let name = (1..1000)
            .map(|i| {
                if i == 1 {
                    base_name.to_string()
                } else {
                    format!("{base_name} ({i})")
                }
            })
            .find(|n| !p.entries.iter().any(|e| e.name.eq_ignore_ascii_case(n)))
            .unwrap_or_else(|| base_name.to_string());
        let path = rjoin(&p.cwd, &name);
        if remote {
            cmd(FilesCmd::Mkdir { path });
        } else {
            if let Err(e) = std::fs::create_dir(&path) {
                dialog::info(
                    h.hwnd,
                    Kind::Error,
                    tr(S::Error),
                    &archdesk_session::xfer::io_text(&e),
                );
            }
            self.refresh(h, false);
        }
    }

    fn start_rename(&mut self, h: &mut Host, remote: bool) {
        let p = self.pane(remote);
        let Some(&i) = p.sel.first() else { return };
        let Some(e) = p.entries.get(i) else { return };
        if p.cwd.is_empty() {
            return;
        }
        p.renaming = Some(i);
        p.rename_text.clone_from(&e.name);
        let t = p.rename_text.clone();
        h.set_text(base(remote) + F_RENAME, &t);
        h.focus_id(base(remote) + F_RENAME);
        h.invalidate();
    }

    fn commit_rename(&mut self, h: &mut Host, remote: bool) {
        let p = self.pane(remote);
        let Some(i) = p.renaming.take() else { return };
        let Some(e) = p.entries.get(i).cloned() else {
            return;
        };
        let new = p.rename_text.trim().to_string();
        if new.is_empty() || new == e.name || new.contains(['\\', '/', ':']) {
            h.invalidate();
            return;
        }
        let (from, to) = (rjoin(&p.cwd, &e.name), rjoin(&p.cwd, &new));
        if remote {
            cmd(FilesCmd::Rename { from, to });
        } else {
            if let Err(err) = std::fs::rename(&from, &to) {
                dialog::info(
                    h.hwnd,
                    Kind::Error,
                    tr(S::Error),
                    &archdesk_session::xfer::io_text(&err),
                );
            }
            self.refresh(h, false);
        }
        h.invalidate();
    }

    pub fn on_files(&mut self, h: &mut Host, e: &FilesEvent) {
        match e {
            FilesEvent::Listing {
                path,
                entries,
                error,
            } => {
                if !error.is_empty() {
                    self.home_pending = false;
                    self.remote_req = None;
                    let cwd = if path.is_empty() {
                        self.r.cwd.clone()
                    } else {
                        path.clone()
                    };
                    self.r.set(&cwd, Vec::new(), Some(friendly(error)));
                } else if self.home_pending && entries.is_empty() && !path.is_empty() {
                    self.home_pending = false;
                    let p = path.clone();
                    if self.r.places.is_empty() {
                        // Older host (no PLACES): guess from its home folder.
                        self.r.places = places_guess(&p);
                    }
                    self.go_remote(&p);
                } else if path.is_empty() {
                    self.r.drives.clone_from(entries);
                    if self.r.cwd.is_empty() || self.remote_req.as_deref() == Some("") {
                        self.remote_req = None;
                        let st = entries.is_empty().then(|| tr(S::FmNoDrives).to_owned());
                        self.r.set("", entries.clone(), st);
                    }
                } else {
                    self.remote_req = None;
                    let st = entries.is_empty().then(|| tr(S::FmEmpty).to_owned());
                    self.r.set(path, entries.clone(), st);
                }
            }
            FilesEvent::OpDone { error, .. } => {
                if !error.is_empty() {
                    dialog::info(h.hwnd, Kind::Error, tr(S::Error), &friendly(error));
                }
                let d = self.r.cwd.clone();
                self.go_remote(&d);
            }
            FilesEvent::Progress {
                xfer,
                name,
                upload,
                done,
                total,
                bps,
                state,
                error,
                ..
            } => {
                let i = match self.rows.iter().position(|r| r.id == *xfer) {
                    Some(i) => i,
                    None => {
                        self.rows.push(Xfer {
                            id: *xfer,
                            name: name.clone(),
                            upload: *upload,
                            done: 0,
                            total: 0,
                            bps: 0,
                            state: XferState::Running,
                            error: String::new(),
                        });
                        self.rows.len() - 1
                    }
                };
                let finished = *state == XferState::Done && self.rows[i].state != XferState::Done;
                // A folder dragged out to Explorer waits for its download.
                if !*upload && matches!(state, XferState::Done | XferState::Failed) {
                    crate::ole_drag::download_finished(name);
                }
                let r = &mut self.rows[i];
                (r.done, r.total, r.bps, r.state) = (*done, *total, *bps, *state);
                r.error.clone_from(error);
                if finished {
                    if *upload {
                        let d = self.r.cwd.clone();
                        self.go_remote(&d);
                    } else {
                        self.refresh(h, false);
                    }
                }
            }
            FilesEvent::ClipOffered { .. } => {}
            FilesEvent::Places { entries, error } => {
                if error.is_empty() && !entries.is_empty() {
                    self.r.places.clone_from(entries);
                }
            }
        }
        h.invalidate();
    }

    // ------------------------------------------------------------- draw

    fn draw_pane(&mut self, ui: &mut Ui, card: Rect, remote: bool) {
        let p = ui.th.p;
        let b = base(remote);
        let drag_over = self
            .drag
            .is_some_and(|d| d.active && d.over == Some(remote) && d.from_remote != remote)
            || (remote && self.drag_in == Some(true));
        let rad = ui.px(radius::LG);
        ui.card(card);
        if self.active_remote == remote {
            ui.stroke(card, p.accent_soft_border, rad);
        }
        let pad = ui.px(gap::CONTROL_X);
        let mut c = Col::new(card, 0);
        // Header: title + toolbar.
        let head = c.next(ui.px(size::ROW) - ui.px(sp::S8));
        let mut row = LRow::new(head.pad(pad, 0, pad, 0), ui.px(gap::TIGHT));
        let ib = ui.px(size::COMPACT);
        let label = if remote {
            tr(S::FmReceive)
        } else {
            tr(S::FmSend)
        };
        let tw = ui.button_w(label, Some(Icon::Arrow), ts::SMALL_STRONG);
        let xr = row.right_item(tw, ib);
        let pane = if remote { &self.r } else { &self.l };
        let has_sel = !pane.sel.is_empty() && !pane.cwd.is_empty();
        let other_ok = if remote {
            !self.l.cwd.is_empty()
        } else {
            !self.r.cwd.is_empty()
        };
        ui.button(
            b + XFER,
            xr,
            label,
            Btn::Primary,
            Some(Icon::Arrow),
            ts::SMALL_STRONG,
            has_sel && other_ok,
        );
        row.skip_left(0);
        row.right(ui.px(sp::S4));
        let tools = [
            (VIEW, Icon::Rows, S::FmViewTip, "", true),
            (DELETE, Icon::Trash, S::Remove, "Del", has_sel),
            (
                RENAME,
                Icon::Pencil,
                S::Rename,
                "F2",
                pane.sel.len() == 1 && !pane.cwd.is_empty(),
            ),
            (
                MKDIR,
                Icon::FolderPlus,
                S::FmNewFolder,
                "Ctrl+Shift+N",
                !pane.cwd.is_empty(),
            ),
            (REFRESH, Icon::Refresh, S::FmRefresh, "F5", true),
            (
                UP,
                Icon::Arrow,
                S::FmUp,
                "Alt+\u{2191}",
                !pane.cwd.is_empty(),
            ),
        ];
        let pane_cwd = pane.cwd.clone();
        for (id, ic, tip, key, en) in tools {
            let r = row.right_item(ib, ib);
            let kind = if id == VIEW && self.dense {
                Btn::Secondary
            } else {
                Btn::Ghost
            };
            let rot = if id == UP { -90.0 } else { 0.0 };
            let tip = with_key(tr(tip), key);
            ui.icon_button(b + id, r, ic, kind, en, Some(&tip), rot);
        }
        let title = if remote {
            format!("{} \u{00b7} {}", tr(S::FmRemotePc), self.peer)
        } else {
            tr(S::FmThisPc).to_owned()
        };
        ui.text_mid_clip(row.rest, &title, ts::BODY_STRONG, p.text, Align::Left);
        ui.hline(card.x, head.bottom() - ui.s.hair(), card.w, p.divider);
        // Path row: Back / Forward, breadcrumbs (click the free space to type
        // a path) and the drive chip (drive picker).
        let prow = c.next(ui.px(size::DEFAULT)).pad(pad, 0, pad, 0);
        let mut pr = LRow::new(prow, ui.px(gap::TIGHT));
        let (back_to, fwd_to) = {
            let p = if remote { &self.r } else { &self.l };
            (
                p.hist.peek_back().map(str::to_owned),
                p.hist.peek_forward().map(str::to_owned),
            )
        };
        let root_name = if remote {
            tr(S::FmDrives)
        } else {
            tr(S::FmThisPc)
        };
        let where_ = |p: &Option<String>| {
            p.as_ref().map(|s| {
                if s.is_empty() {
                    root_name.to_owned()
                } else {
                    s.clone()
                }
            })
        };
        for (id, to, s, key, rot) in [
            (BACK, where_(&back_to), S::FmBack, "Alt+\u{2190}", 180.0),
            (FWD, where_(&fwd_to), S::FmForward, "Alt+\u{2192}", 0.0),
        ] {
            let r = pr.left_item(ib, ib);
            let tip = match &to {
                Some(t) => format!("{}: {t} ({key})", tr(s)),
                None => with_key(tr(s), key),
            };
            ui.icon_button(
                b + id,
                r,
                Icon::Arrow,
                Btn::Ghost,
                to.is_some(),
                Some(&tip),
                rot,
            );
        }
        let chip = {
            let p = if remote { &self.r } else { &self.l };
            if p.cwd.is_empty() {
                tr(S::FmDrives).to_owned()
            } else {
                p.cwd
                    .split(['\\', '/'])
                    .next()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("/")
                    .to_owned()
            }
        };
        let cw = ui.button_w(&chip, Some(Icon::Drive), ts::SMALL_STRONG);
        let cr_ = pr.right_item(cw, ib);
        ui.button(
            b + DRIVE,
            cr_,
            &chip,
            Btn::Secondary,
            Some(Icon::Drive),
            ts::SMALL_STRONG,
            true,
        );
        ui.tip(b + DRIVE, &with_key(tr(S::FmDrivePick), "Ctrl+D"));
        let bar = pr.rest.vcenter(ib);
        let pane = if remote { &mut self.r } else { &mut self.l };
        if pane.editing {
            let v = pane.path_text.clone();
            let focus = self.edit_focus == Some(b + F_PATH);
            ui.field(
                b + F_PATH,
                bar,
                &v,
                tr(S::FmEditPath),
                ts::SMALL,
                false,
                false,
                true,
                true,
                focus,
                0,
            );
        } else {
            ui.fill(bar, p.input_inset, ui.px(radius::MD));
            ui.hit_tip(
                b + PATHBAR,
                bar,
                HitKind::Area,
                true,
                Some(tr(S::FmEditPath)),
            );
            let cr = crumbs(&pane_cwd);
            let root = if remote {
                tr(S::FmDrives)
            } else {
                tr(S::FmThisPc)
            };
            let labels: Vec<String> = cr
                .iter()
                .enumerate()
                .map(|(i, (l, _))| if i == 0 { root.to_owned() } else { l.clone() })
                .collect();
            let sep = ui.px(icon::S);
            let cpad = ui.px(sp::S8);
            let widths: Vec<i32> = labels
                .iter()
                .map(|l| ui.grid_up(ui.text_w(l, ts::SMALL) + 2 * cpad))
                .collect();
            // Fit from the end; earlier crumbs collapse into "…".
            let avail = bar.w - ui.px(sp::S4);
            let mut first = 0;
            while first + 1 < labels.len()
                && widths[first..].iter().sum::<i32>() + sep * (labels.len() - first - 1) as i32
                    > avail
            {
                first += 1;
            }
            let mut x = bar.x + ui.px(sp::S4);
            for (i, l) in labels.iter().enumerate().skip(first) {
                if i > first {
                    let ir = Rect::new(x, bar.y, sep, bar.h).vcenter(sep);
                    ui.icon_rot(ir, Icon::Chevron, p.text5, -90.0);
                    x += sep;
                }
                let w = widths[i].min(bar.right() - x);
                let r = Rect::new(x, bar.y, w.max(0), bar.h).inset_xy(0, ui.px(sp::S4));
                let id = b + CRUMB + (i as Id).min(400);
                let last = i + 1 == labels.len();
                if ui.hovered(id) {
                    ui.fill(r, p.control, ui.px(radius::SM));
                }
                ui.text_mid_clip(
                    r,
                    l,
                    if last { ts::SMALL_STRONG } else { ts::SMALL },
                    if last { p.text } else { p.text4 },
                    Align::Center,
                );
                ui.hit_tip(id, r, HitKind::Button, true, Some(&cr[i].1));
                x += w;
            }
        }
        // Quick access strip (left), then the list.
        let wide_strip = card.w >= ui.px(440);
        let sw = ui.px(if wide_strip { 144 } else { 40 });
        let mut body = c.rest;
        let strip = body.cut_left(sw, 0);
        self.draw_strip(ui, strip, remote, wide_strip);
        let pane = if remote { &mut self.r } else { &mut self.l };
        let mut c = Col::new(body, 0);
        let hh = ui.px(size::SMALL) + ui.px(sp::S4);
        let header = c.next(hh);
        let wide = body.w > ui.px(420);
        let size_w = ui.px(96);
        let date_w = if wide { ui.px(136) } else { 0 };
        let name_x = header.x + pad + ui.px(icon::S) + ui.px(gap::CONTROL_X);
        let cols = [
            (
                0u8,
                S::ColName,
                Rect::new(
                    header.x + pad,
                    header.y,
                    header.w - 2 * pad - size_w - date_w,
                    hh,
                ),
            ),
            (
                1u8,
                S::FmSize,
                Rect::new(header.right() - pad - size_w - date_w, header.y, size_w, hh),
            ),
            (
                2u8,
                S::FmModified,
                Rect::new(header.right() - pad - date_w, header.y, date_w, hh),
            ),
        ];
        for (k, s, r) in cols {
            if r.w <= 0 {
                continue;
            }
            let id = b + SORT + Id::from(k);
            let on = pane.sort_col == k;
            let al = if k == 0 { Align::Left } else { Align::Right };
            let tw = ui.text_w(tr(s), ts::CAPTION_STRONG);
            let lr = if k == 0 {
                r.pad(ui.px(icon::S) + ui.px(gap::CONTROL_X), 0, ui.px(icon::S), 0)
            } else {
                r.pad(0, 0, ui.px(icon::S), 0)
            };
            ui.text_mid_clip(
                lr,
                tr(s),
                ts::CAPTION_STRONG,
                if on { p.text2 } else { p.text5 },
                al,
            );
            if on {
                let ax = if k == 0 {
                    lr.x + tw + ui.px(sp::S4)
                } else {
                    r.right() - ui.px(icon::S)
                };
                let ar = Rect::new(ax, r.y, ui.px(icon::S), r.h).vcenter(ui.px(icon::S));
                ui.icon_rot(
                    ar,
                    Icon::Chevron,
                    p.text4,
                    if pane.asc { 180.0 } else { 0.0 },
                );
            }
            ui.hit(id, r, HitKind::Button, true);
        }
        ui.hline(header.x, header.bottom() - ui.s.hair(), header.w, p.divider);
        // List.
        let list = c.rest.pad(0, 0, 0, ui.px(sp::S4));
        pane.list_h = list.h;
        let rh = ui.px(if self.dense {
            size::COMPACT - sp::S4
        } else {
            size::DEFAULT
        });
        pane.content_h = pane.entries.len() as i32 * rh;
        pane.scroll = pane.scroll.clamp(0, (pane.content_h - list.h).max(0));
        ui.clip(list);
        if let Some(s) = &pane.state {
            let ic = if pane.entries.is_empty() && s == tr(S::FmEmpty) {
                Icon::Folder
            } else {
                Icon::Alert
            };
            let a = ui.px(size::AVATAR_LG);
            let mut cc = Col::new(
                list.vcenter(a + ui.px(gap::INLINE) + ui.line(ts::SMALL) * 2),
                ui.px(gap::INLINE),
            );
            let ir = cc.next(a).center(a, a);
            ui.dot(ir.cx(), ir.cy(), a, p.control);
            let isz = ui.px(icon::M);
            ui.icon(ir.center(isz, isz), ic, p.text4);
            let tr_ = cc.rest.pad(pad * 2, 0, pad * 2, 0);
            ui.text_wrap(
                tr_.with_h(ui.text_h(s, ts::SMALL, tr_.w)),
                s,
                ts::SMALL,
                p.text4,
            );
        }
        let at_root = pane.cwd.is_empty();
        let first = (pane.scroll / rh.max(1)) as usize;
        let n_vis = (list.h / rh.max(1)) as usize + 2;
        for i in first
            ..(first + n_vis)
                .min(pane.entries.len())
                .min(MAX_ROWS as usize)
        {
            let e = &pane.entries[i];
            let r = Rect::new(
                list.x + ui.px(sp::S4),
                list.y + i as i32 * rh - pane.scroll,
                list.w - 2 * ui.px(sp::S4),
                rh,
            );
            let id = b + ROW + i as Id;
            let sel = pane.sel.contains(&i);
            if sel {
                ui.fill(r, p.accent_soft, ui.px(radius::SM));
            } else if ui.hovered(id) {
                ui.fill(r, p.control.alpha(0.6), ui.px(radius::SM));
            }
            let isz = ui.px(icon::S);
            let ir = Rect::new(r.x + pad - ui.px(sp::S4), r.y, isz, r.h).vcenter(isz);
            let gc = if e.dir { p.accent } else { p.text4 };
            let g = if at_root {
                drive_glyph(e.kind)
            } else {
                glyph(e, false)
            };
            ui.icon(ir, g, gc);
            let nr = Rect::new(
                name_x - ui.px(sp::S4),
                r.y,
                (r.right() - pad - size_w - date_w) - (name_x - ui.px(sp::S4)),
                r.h,
            );
            if pane.renaming == Some(i) {
                let v = pane.rename_text.clone();
                let focus = self.edit_focus == Some(b + F_RENAME);
                ui.field(
                    b + F_RENAME,
                    nr.vcenter(rh - ui.px(sp::S4)),
                    &v,
                    "",
                    ts::SMALL,
                    false,
                    false,
                    false,
                    true,
                    focus,
                    0,
                );
            } else if at_root {
                ui.text_mid_clip(nr, &drive_label(e), ts::SMALL, p.text, Align::Left);
            } else {
                ui.text_mid_clip(nr, &e.name, ts::SMALL, p.text, Align::Left);
            }
            let sr = Rect::new(r.right() - pad - size_w - date_w, r.y, size_w, r.h);
            let usage = if e.size > 0 {
                Some((e.size, e.free))
            } else {
                pane.usage
                    .iter()
                    .find(|(d, _)| *d == e.name)
                    .map(|(_, u)| *u)
            };
            if at_root {
                if let Some((total, free)) = usage.as_ref() {
                    let used = 1.0 - *free as f32 / (*total).max(1) as f32;
                    let bar = Rect::new(
                        sr.x + ui.px(sp::S16),
                        sr.cy() - ui.px(2),
                        sr.w - ui.px(sp::S16),
                        ui.px(4),
                    );
                    ui.fill(bar, p.control, radius::FULL);
                    let c2 = if used > 0.9 { p.danger } else { p.accent };
                    ui.fill(
                        bar.with_w((bar.w as f32 * used).round() as i32),
                        c2,
                        radius::FULL,
                    );
                    if date_w > 0 {
                        let dr = Rect::new(r.right() - pad - date_w, r.y, date_w, r.h);
                        ui.text_mid_clip(
                            dr,
                            &trf(S::FmFree, &[&human(*free), &human(*total)]),
                            ts::CAPTION,
                            p.text5,
                            Align::Right,
                        );
                    }
                }
            } else {
                if !e.dir {
                    ui.text_mid_clip(sr, &human(e.size), ts::CAPTION, p.text4, Align::Right);
                }
                if date_w > 0 {
                    let dr = Rect::new(r.right() - pad - date_w, r.y, date_w, r.h);
                    ui.text_mid_clip(dr, &fmt_time(e.mtime), ts::CAPTION, p.text5, Align::Right);
                }
            }
            ui.hit(id, r, HitKind::Area, true);
        }
        ui.unclip();
        ui.scrollbar(list, pane.content_h, pane.scroll);
        // Drop highlight.
        if drag_over {
            ui.fill(card, p.accent.alpha(0.08), rad);
            ui.push(crate::ui::scene::Prim::Stroke {
                r: card,
                c: p.accent,
                rad,
                w: ui.px(2),
            });
            let msg = if remote {
                tr(S::FmDropSend)
            } else {
                tr(S::FmDropRecv)
            };
            let w = ui.grid_up(ui.text_w(msg, ts::SMALL_STRONG) + 2 * ui.px(gap::FIELD));
            let pr = Rect::new(
                card.cx() - w / 2,
                card.bottom() - ui.px(size::LARGE) - pad,
                w,
                ui.px(size::COMPACT),
            );
            ui.fill(pr, p.accent, radius::FULL);
            ui.text_mid(pr, msg, ts::SMALL_STRONG, p.on_accent, Align::Center);
        }
    }

    /// Quick access: places and drives; icons only when the pane is narrow.
    fn draw_strip(&mut self, ui: &mut Ui, strip: Rect, remote: bool, labels: bool) {
        let p = ui.th.p;
        let b = base(remote);
        let items = self.quick(remote);
        let cwd = if remote { &self.r.cwd } else { &self.l.cwd }.clone();
        let n_places = if remote { &self.r } else { &self.l }.places.len();
        ui.vline(strip.right() - ui.s.hair(), strip.y, strip.h, p.divider);
        if items.is_empty() {
            return;
        }
        let inner = strip.inset(ui.px(sp::S4));
        let gap_ = if n_places > 0 && n_places < items.len() {
            ui.px(sp::S8)
        } else {
            0
        };
        let u = ui.s.unit();
        let rh =
            ((inner.h - gap_) / items.len() as i32 / u * u).clamp(ui.px(20), ui.px(size::COMPACT));
        ui.clip(strip);
        let mut y = inner.y;
        for (i, (ic, label, path, usage)) in items.iter().enumerate() {
            if i == n_places && i > 0 {
                ui.hline(
                    inner.x + ui.px(sp::S4),
                    y + gap_ / 2,
                    inner.w - ui.px(sp::S8),
                    p.divider,
                );
                y += gap_;
            }
            let r = Rect::new(inner.x, y, inner.w, rh);
            y += rh;
            let id = b + QA + i as Id;
            let on = !path.is_empty() && same_path(path, &cwd);
            if on {
                ui.fill(r, p.accent_soft, ui.px(radius::SM));
            } else if ui.hovered(id) {
                ui.fill(r, p.control.alpha(0.6), ui.px(radius::SM));
            }
            let isz = ui.px(icon::S);
            let fg = if on { p.accent } else { p.text4 };
            if labels {
                let ir = Rect::new(r.x + ui.px(sp::S8), r.y, isz, r.h).vcenter(isz);
                ui.icon(ir, *ic, fg);
                let tr_ = r.pad(
                    ui.px(sp::S8) + isz + ui.px(gap::INLINE),
                    0,
                    ui.px(sp::S4),
                    0,
                );
                ui.text_mid_clip(
                    tr_,
                    label,
                    ts::SMALL,
                    if on { p.text } else { p.text3 },
                    Align::Left,
                );
            } else {
                ui.icon(r.center(isz, isz), *ic, fg);
            }
            // Drive usage: a hairline bar along the bottom of the item.
            if let Some((total, free)) = usage {
                let used = 1.0 - *free as f32 / (*total).max(1) as f32;
                let x0 = if labels {
                    r.x + ui.px(sp::S8) + isz + ui.px(gap::INLINE)
                } else {
                    r.x + ui.px(sp::S4)
                };
                let bar = Rect::new(
                    x0,
                    r.bottom() - ui.px(4),
                    r.right() - ui.px(sp::S4) - x0,
                    ui.px(2),
                );
                ui.fill(bar, p.control, radius::FULL);
                let c2 = if used > 0.9 { p.danger } else { p.accent };
                ui.fill(
                    bar.with_w((bar.w as f32 * used).round() as i32),
                    c2,
                    radius::FULL,
                );
            }
            let key = if i < 9 {
                format!("Alt+{}", i + 1)
            } else {
                String::new()
            };
            let free = usage.map_or(String::new(), |(t, f)| {
                format!(" \u{00b7} {}", trf(S::FmFree, &[&human(f), &human(t)]))
            });
            let tip = with_key(&format!("{label} \u{2014} {path}{free}"), &key);
            ui.hit_tip(id, r, HitKind::Button, true, Some(&tip));
        }
        ui.unclip();
    }

    fn draw_queue(&mut self, ui: &mut Ui, card: Rect) {
        let p = ui.th.p;
        ui.card(card);
        let pad = ui.px(gap::CONTROL_X);
        let mut c = Col::new(card, 0);
        let head = c.next(ui.px(size::LARGE));
        let mut row = LRow::new(head.pad(pad, 0, pad, 0), ui.px(gap::INLINE));
        let opts = [
            tr(S::FmConflictAsk),
            tr(S::ConflictSkip),
            tr(S::ConflictOverwrite),
            tr(S::FmKeepBoth),
        ];
        let sw = crate::ui::main_win_select_w(ui, &opts);
        let sr = row.right_item(sw, ui.px(size::COMPACT) - ui.px(sp::S4));
        ui.select(Q + Q_CONFLICT, sr, opts[self.conflict.min(3)], true, true);
        ui.tip(Q + Q_CONFLICT, tr(S::TipConflict));
        let any_done = self
            .rows
            .iter()
            .any(|r| r.state != XferState::Running && r.state != XferState::Paused);
        let cl = tr(S::FmClearDone);
        let cw = ui.button_w(cl, None, ts::SMALL_STRONG);
        let crr = row.right_item(cw, ui.px(size::COMPACT) - ui.px(sp::S4));
        ui.button(
            Q + Q_CLEAR,
            crr,
            cl,
            Btn::Ghost,
            None,
            ts::SMALL_STRONG,
            any_done,
        );
        ui.text_mid_clip(
            row.rest,
            tr(S::FmTransfers),
            ts::BODY_STRONG,
            p.text,
            Align::Left,
        );
        ui.hline(card.x, head.bottom() - ui.s.hair(), card.w, p.divider);
        let list = c.rest.pad(0, 0, 0, ui.px(sp::S4));
        ui.clip(list);
        if self.rows.is_empty() {
            ui.text_mid(
                list,
                tr(S::FmNoTransfers),
                ts::SMALL,
                p.text5,
                Align::Center,
            );
        }
        let rh = ui.px(size::ROW) - ui.px(sp::S12);
        for (k, x) in self.rows.iter().rev().enumerate() {
            let r = Rect::new(list.x, list.y + k as i32 * rh, list.w, rh);
            if r.y > list.bottom() {
                break;
            }
            let i = self.rows.len() - 1 - k;
            let mut rr = LRow::new(r.pad(pad, 0, pad, 0), ui.px(gap::CONTROL_X));
            let a = ui.px(size::AVATAR) - ui.px(sp::S4);
            let ar = rr.left_item(a, a);
            let (tone, ic) = match x.state {
                XferState::Done => (p.success, Icon::Check),
                XferState::Failed => (p.danger, Icon::Alert),
                XferState::Cancelled => (p.text5, Icon::Close),
                _ => (p.accent, Icon::Arrow),
            };
            ui.fill(ar, tone.alpha(0.14), ui.px(radius::MD));
            let isz = ui.px(icon::S);
            let rot = if ic == Icon::Arrow && !x.upload {
                90.0
            } else if ic == Icon::Arrow {
                -90.0
            } else {
                0.0
            };
            ui.icon_rot(ar.center(isz, isz), ic, tone, rot);
            let ib = ui.px(size::COMPACT) - ui.px(sp::S4);
            let live = matches!(x.state, XferState::Running | XferState::Paused);
            let cr = rr.right_item(ib, ib);
            ui.icon_button(
                Q + Q_ROW + i as Id * 4 + 1,
                cr,
                Icon::Close,
                Btn::Ghost,
                live,
                Some(tr(S::Cancel)),
                0.0,
            );
            let pr = rr.right_item(ib, ib);
            let paused = x.state == XferState::Paused;
            ui.icon_button(
                Q + Q_ROW + i as Id * 4,
                pr,
                if paused { Icon::Play } else { Icon::Pause },
                Btn::Ghost,
                live,
                Some(tr(if paused { S::FmResume } else { S::FmPause })),
                0.0,
            );
            let frac = if x.total == 0 {
                f32::from(u8::from(x.state == XferState::Done))
            } else {
                x.done as f32 / x.total as f32
            };
            let pct = (frac * 100.0).round() as u32;
            let status = match x.state {
                XferState::Done => format!("{} \u{00b7} {}", tr(S::FmDone), human(x.total)),
                XferState::Failed => format!("{}: {}", tr(S::Error), friendly(&x.error)),
                XferState::Cancelled => tr(S::Cancel).to_owned(),
                XferState::Paused => format!("{} \u{00b7} {pct} %", tr(S::FmPaused)),
                XferState::Running => {
                    let eta = if x.bps > 0 && x.total > x.done {
                        (x.total - x.done) / x.bps
                    } else {
                        0
                    };
                    let left = if eta > 0 {
                        format!(
                            " \u{00b7} {}",
                            trf(S::FmLeft, &[&format!("{}:{:02}", eta / 60, eta % 60)])
                        )
                    } else {
                        String::new()
                    };
                    format!("{pct} % \u{00b7} {}{}{left}", human(x.bps), per_second())
                }
            };
            let (h1, h2) = (ui.line(ts::SMALL), ui.line(ts::CAPTION));
            let tb = rr.rest.vcenter(h1 + h2 + ui.px(sp::S4));
            ui.text_clip(tb.with_h(h1), &x.name, ts::SMALL, p.text, Align::Left);
            let bar = Rect::new(tb.x, tb.y + h1 + ui.px(2), tb.w, ui.px(2));
            ui.fill(bar, p.control, radius::FULL);
            ui.fill(
                bar.with_w((bar.w as f32 * frac).round() as i32),
                tone,
                radius::FULL,
            );
            ui.text_clip(
                Rect::new(tb.x, bar.bottom() + ui.px(2), tb.w, h2),
                &status,
                ts::CAPTION,
                p.text5,
                Align::Left,
            );
        }
        ui.unclip();
    }
}

impl View for FilesView {
    fn build(&mut self, ui: &mut Ui) {
        let pad = ui.px(gap::ROW_X);
        let b = ui.bounds().inset(pad);
        let mut c = Col::new(b, pad);
        let qh = ui.px(176);
        let q = c.bottom(qh);
        let panes = c.rest;
        let u = ui.s.unit();
        let pw = (panes.w - pad) / 2 / u * u;
        let lr = Rect::new(panes.x, panes.y, pw, panes.h);
        let rr = Rect::new(panes.right() - pw, panes.y, pw, panes.h);
        self.rects = [lr, rr];
        self.draw_pane(ui, lr, false);
        self.draw_pane(ui, rr, true);
        self.draw_queue(ui, q);
    }

    fn background(&self, th: &Theme) -> Color {
        th.p.window
    }

    fn min_size(&self) -> (i32, i32) {
        (760, 520)
    }

    fn title(&self) -> Option<String> {
        Some(trf(S::FmTitle, &[&self.peer]))
    }

    fn accepts_files(&self) -> bool {
        true
    }

    fn event(&mut self, h: &mut Host, ev: Ev) -> bool {
        match ev {
            Ev::Click(id) => self.click(h, id),
            Ev::DoubleClick(id) => {
                let (remote, off) = if id >= PR {
                    (true, id - PR)
                } else {
                    (false, id.saturating_sub(PL))
                };
                if (ROW..ROW + MAX_ROWS).contains(&off) {
                    self.open_entry(h, remote, (off - ROW) as usize);
                }
            }
            Ev::RightClick(Some(id), x, y) if id < Q => self.context(h, id, x, y),
            Ev::DragMove(id, x, y) => {
                let (remote, off) = if (PR..Q).contains(&id) {
                    (true, id - PR)
                } else {
                    (false, id.saturating_sub(PL))
                };
                // After an OLE drag-out the button-up went to OLE: stale moves.
                if id >= Q || !(ROW..ROW + MAX_ROWS).contains(&off) || !left_button_down() {
                    return false;
                }
                let d = self.drag.get_or_insert(Drag {
                    from_remote: remote,
                    x0: x,
                    y0: y,
                    active: false,
                    over: None,
                });
                if !d.active
                    && ((x - d.x0).abs() > h.s.px(sp::S8) || (y - d.y0).abs() > h.s.px(sp::S8))
                {
                    d.active = true;
                    let i = (off - ROW) as usize;
                    let p = if remote { &mut self.r } else { &mut self.l };
                    if !p.sel.contains(&i) {
                        p.sel = vec![i];
                    }
                }
                let over = self
                    .rects
                    .iter()
                    .position(|r| r.contains(x, y))
                    .map(|k| k == 1);
                if let Some(d) = self.drag.as_mut()
                    && d.over != over
                {
                    d.over = over;
                }
                if remote && self.drag.is_some_and(|d| d.active) && outside(h.hwnd, x, y) {
                    self.drag_out(h);
                }
                h.invalidate();
            }
            Ev::DragEnd => {
                let Some(d) = self.drag.take() else {
                    return false;
                };
                h.invalidate();
                if !d.active {
                    return false;
                }
                if d.over == Some(!d.from_remote) {
                    self.transfer(h, d.from_remote);
                }
                return true;
            }
            Ev::App(crate::ole_drag::WM_APP_DRAGIN) => {
                let (hover, dropped) = crate::ole_drag::take_drag_in();
                let hwnd = h.hwnd;
                let client = |(x, y): (i32, i32)| {
                    let mut p = windows_sys::Win32::Foundation::POINT { x, y };
                    // SAFETY: our window.
                    unsafe { windows_sys::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut p) };
                    (p.x, p.y)
                };
                let target = |v: &Self, (x, y): (i32, i32)| {
                    v.rects[1].contains(x, y) || !v.rects[0].contains(x, y)
                };
                let over = hover.map(|p| target(self, client(p)));
                if over != self.drag_in {
                    self.drag_in = over;
                    h.invalidate();
                }
                if let Some((paths, x, y)) = dropped {
                    self.drag_in = None;
                    h.invalidate();
                    if target(self, client((x, y))) {
                        self.upload(h, paths);
                    }
                }
            }
            Ev::DropFiles(paths, x, y) => {
                if self.rects[1].contains(x, y) || !self.rects[0].contains(x, y) {
                    self.upload(h, paths);
                }
            }
            Ev::EditChanged(id, t) => {
                let remote = id >= PR;
                let off = id - base(remote);
                let p = self.pane(remote);
                match off {
                    F_PATH => p.path_text = t,
                    F_RENAME => p.rename_text = t,
                    _ => return false,
                }
            }
            Ev::EditFocus(id, on) => {
                self.edit_focus = on.then_some(id);
                let remote = id >= PR;
                let off = id - base(remote);
                if !on {
                    if off == F_RENAME {
                        self.commit_rename(h, remote);
                    } else if off == F_PATH {
                        self.pane(remote).editing = false;
                    }
                }
                h.invalidate();
            }
            Ev::Key(vk) => return self.key(h, vk),
            Ev::Wheel(delta, x) => {
                let remote = self.rects[1].x <= x;
                let p = self.pane(remote);
                let step = h.s.px(size::DEFAULT) * 3;
                p.scroll =
                    (p.scroll - delta * step / 120).clamp(0, (p.content_h - p.list_h).max(0));
                h.invalidate();
            }
            Ev::Close => {
                // Hide only: transfers continue in the background.
                // SAFETY: our window.
                unsafe { ShowWindow(h.hwnd, SW_HIDE) };
                return false;
            }
            Ev::Destroy => FM.with(|f| f.set(std::ptr::null_mut())),
            _ => return false,
        }
        true
    }
}

impl FilesView {
    fn click(&mut self, h: &mut Host, id: Id) {
        if id >= Q {
            let off = id - Q;
            match off {
                Q_CONFLICT => {
                    let opts = [
                        tr(S::FmConflictAsk),
                        tr(S::ConflictSkip),
                        tr(S::ConflictOverwrite),
                        tr(S::FmKeepBoth),
                    ];
                    let items: Vec<MenuItem> = opts
                        .iter()
                        .enumerate()
                        .map(|(i, o)| MenuItem::new(i as u32 + 1, *o).check(i == self.conflict))
                        .collect();
                    if let Some(c) = h.menu_below(id, &items) {
                        self.conflict = (c - 1) as usize;
                    }
                }
                Q_CLEAR => self
                    .rows
                    .retain(|r| matches!(r.state, XferState::Running | XferState::Paused)),
                o if o >= Q_ROW => {
                    let i = ((o - Q_ROW) / 4) as usize;
                    if let Some(x) = self.rows.get(i) {
                        let xid = x.id;
                        match (o - Q_ROW) % 4 {
                            0 if x.state == XferState::Paused => cmd(FilesCmd::Resume(xid)),
                            0 => cmd(FilesCmd::Pause(xid)),
                            1 => cmd(FilesCmd::Cancel(xid)),
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
            h.invalidate();
            return;
        }
        let remote = id >= PR;
        let off = id - base(remote);
        self.active_remote = remote;
        match off {
            UP => {
                if let Some(u) = up(&self.pane(remote).cwd) {
                    self.go(h, remote, &u);
                }
            }
            REFRESH => self.refresh(h, remote),
            BACK => self.step(h, remote, false),
            FWD => self.step(h, remote, true),
            DRIVE => self.pick_drive(h, remote),
            q if (QA..QA + 100).contains(&q) => self.open_quick(h, remote, (q - QA) as usize),
            MKDIR => self.mkdir(h, remote),
            RENAME => self.start_rename(h, remote),
            DELETE => self.delete(h, remote),
            VIEW => self.dense = !self.dense,
            XFER => self.transfer(h, remote),
            PATHBAR => {
                let p = self.pane(remote);
                p.editing = true;
                p.path_text = p.cwd.clone();
                let t = p.path_text.clone();
                h.set_text(base(remote) + F_PATH, &t);
                h.focus_id(base(remote) + F_PATH);
            }
            s if (SORT..SORT + 3).contains(&s) => {
                let k = (s - SORT) as u8;
                let p = self.pane(remote);
                p.asc = if p.sort_col == k { !p.asc } else { true };
                p.sort_col = k;
                p.sel.clear();
                p.sort();
            }
            c if (CRUMB..CRUMB + 400).contains(&c) => {
                let cr = crumbs(&self.pane(remote).cwd);
                if let Some((_, path)) = cr.get((c - CRUMB) as usize) {
                    let path = path.clone();
                    self.go(h, remote, &path);
                }
            }
            r if (ROW..ROW + MAX_ROWS).contains(&r) => {
                self.pane(remote).click_row((r - ROW) as usize)
            }
            _ => {}
        }
        h.invalidate();
    }

    fn open_quick(&mut self, h: &mut Host, remote: bool, i: usize) {
        if let Some((_, _, path, _)) = self.quick(remote).get(i) {
            let path = path.clone();
            self.go(h, remote, &path);
        }
    }

    fn context(&mut self, h: &mut Host, id: Id, x: i32, y: i32) {
        let remote = id >= PR;
        let off = id - base(remote);
        self.active_remote = remote;
        if (ROW..ROW + MAX_ROWS).contains(&off) {
            let i = (off - ROW) as usize;
            let p = self.pane(remote);
            if !p.sel.contains(&i) {
                p.sel = vec![i];
                p.anchor = Some(i);
            }
        }
        h.invalidate();
        let p = self.pane(remote);
        let (has, one, root) = (!p.sel.is_empty(), p.sel.len() == 1, p.cwd.is_empty());
        let items = [
            MenuItem::new(1, tr(S::FmOpen)).enable(one),
            MenuItem::new(2, tr(if remote { S::FmReceive } else { S::FmSend }))
                .enable(has && !root),
            MenuItem::sep(),
            MenuItem::new(3, tr(S::Rename)).enable(one && !root),
            MenuItem::new(4, tr(S::Remove)).enable(has && !root),
            MenuItem::new(5, tr(S::FmNewFolder)).enable(!root),
            MenuItem::new(6, tr(S::FmRefresh)),
        ];
        match host::popup_menu(h.hwnd, &items, x, y) {
            Some(1) => {
                if let Some(&i) = self.pane(remote).sel.first() {
                    self.open_entry(h, remote, i);
                }
            }
            Some(2) => self.transfer(h, remote),
            Some(3) => self.start_rename(h, remote),
            Some(4) => self.delete(h, remote),
            Some(5) => self.mkdir(h, remote),
            Some(6) => self.refresh(h, remote),
            _ => {}
        }
    }

    fn key(&mut self, h: &mut Host, vk: u32) -> bool {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
        let remote = self.active_remote;
        let vk = vk as u16;
        // Inline editors first.
        if let Some(f) = self.edit_focus {
            let off = f - base(f >= PR);
            match (off, vk) {
                (F_RENAME, VK_RETURN) => self.commit_rename(h, f >= PR),
                (F_RENAME, VK_ESCAPE) => {
                    self.pane(f >= PR).renaming = None;
                    h.focus_id(0);
                }
                (F_PATH, VK_RETURN) => {
                    let p = self.pane(f >= PR);
                    p.editing = false;
                    let t = p.path_text.trim().to_string();
                    self.go(h, f >= PR, &t);
                }
                (F_PATH, VK_ESCAPE) => {
                    self.pane(f >= PR).editing = false;
                    h.focus_id(0);
                }
                _ => return false,
            }
            h.invalidate();
            return true;
        }
        let n = self.pane(remote).entries.len();
        let (alt, ctrl, shift) = (key_down(VK_MENU), key_down(VK_CONTROL), key_down(VK_SHIFT));
        match vk {
            VK_DELETE => self.delete(h, remote),
            VK_F2 => self.start_rename(h, remote),
            VK_F5 => self.refresh(h, remote),
            // Backspace / Alt+Left / mouse or keyboard "back": one step back.
            VK_BACK | VK_BROWSER_BACK => self.step(h, remote, false),
            VK_LEFT if alt => self.step(h, remote, false),
            VK_RIGHT | VK_BROWSER_FORWARD if alt || vk == VK_BROWSER_FORWARD => {
                self.step(h, remote, true);
            }
            VK_UP if alt => {
                if let Some(u) = up(&self.pane(remote).cwd) {
                    self.go(h, remote, &u);
                }
            }
            k if alt && (0x31..=0x39).contains(&k) => {
                self.open_quick(h, remote, usize::from(k - 0x31));
            }
            0x44 if ctrl => self.pick_drive(h, remote),
            0x4E if ctrl && shift => self.mkdir(h, remote),
            VK_TAB => self.active_remote = !self.active_remote,
            VK_RETURN => {
                if let Some(&i) = self.pane(remote).sel.first() {
                    self.open_entry(h, remote, i);
                }
            }
            VK_UP | VK_DOWN if n > 0 => {
                let p = self.pane(remote);
                let cur = p.sel.last().copied().unwrap_or(0);
                let next = if vk == VK_UP {
                    cur.saturating_sub(1)
                } else {
                    (cur + 1).min(n - 1)
                };
                p.sel = vec![next];
                p.anchor = Some(next);
            }
            0x41 if key_down(VK_CONTROL) => {
                let p = self.pane(remote);
                p.sel = (0..n).collect();
            }
            _ => return false,
        }
        h.invalidate();
        true
    }
}

// ------------------------------------------------------------------- API

fn with_fm<R>(f: impl FnOnce(&mut Host, &mut FilesView) -> R) -> Option<R> {
    let hwnd = FM.with(Cell::get);
    if hwnd.is_null() {
        return None;
    }
    host::with(hwnd, |h, v| {
        (v as &mut dyn std::any::Any)
            .downcast_mut::<FilesView>()
            .map(|fv| f(h, fv))
    })
    .flatten()
}

/// Whether the file manager window is shown.
pub fn is_visible() -> bool {
    let h = FM.with(Cell::get);
    // SAFETY: plain query.
    !h.is_null() && unsafe { IsWindowVisible(h) } != 0
}

/// Toolbar toggle: shows the file manager, or hides it when it is shown
/// (transfers keep running while hidden).
pub fn toggle(owner: HWND, peer: &str) {
    if is_visible() {
        // SAFETY: our window.
        unsafe { ShowWindow(FM.with(Cell::get), SW_HIDE) };
    } else {
        open(owner, peer);
    }
}

/// Opens (or brings back) the file manager for the session with `peer`.
pub fn open(owner: HWND, peer: &str) {
    let existing = FM.with(Cell::get);
    if !existing.is_null() {
        // SAFETY: our window.
        unsafe {
            ShowWindow(existing, SW_SHOW);
            SetForegroundWindow(existing);
        }
        return;
    }
    let mut v = FilesView::new(peer);
    let home = std::env::var("USERPROFILE").unwrap_or_else(|_| "C:\\".into());
    v.l.places = crate::places::known_places(std::ptr::null_mut());
    v.l.drives = local_drives();
    v.go_local(None, &home);
    let spec = Spec {
        class: "ArchDeskFiles",
        title: &trf(S::FmTitle, &[peer]),
        style: WS_OVERLAPPEDWINDOW,
        ex: 0,
        size: (1000, 640),
        owner,
        drop_shadow: false,
        center: true,
    };
    let hwnd = host::create(&spec, Box::new(v));
    if hwnd.is_null() {
        return;
    }
    FM.with(|f| f.set(hwnd));
    crate::ole_drag::register(hwnd as isize);
    cmd(FilesCmd::Places);
    cmd(FilesCmd::Drives);
    cmd(FilesCmd::Home);
    // SAFETY: our window.
    unsafe { ShowWindow(hwnd, SW_SHOW) };
}

/// Session events for the file manager (ignored while it was never opened).
pub fn on_event(e: &FilesEvent) {
    with_fm(|h, v| v.on_files(h, e));
}

/// Closes the window (session ended).
pub fn close() {
    let h = FM.with(|f| f.replace(std::ptr::null_mut()));
    if !h.is_null() {
        crate::ole_drag::revoke(h as isize);
        // SAFETY: our window.
        unsafe { DestroyWindow(h) };
    }
}

/// Demo window content for snapshots / layout tests.
pub fn demo() -> FilesView {
    let mut v = FilesView::new("541 209 033");
    let e = |n: &str, dir: bool, size: u64, mtime: u64| FsEntry {
        name: n.into(),
        dir,
        size,
        mtime,
        ..Default::default()
    };
    let t = 1_760_000_000_000;
    // Demo names follow the UI language (no Russian names in English snapshots).
    let ru = crate::strings::lang() == crate::strings::Lang::Ru;
    let pick = |r: &'static str, e: &'static str| if ru { r } else { e };
    v.l.set(
        "C:\\Users\\demo\\Documents",
        vec![
            e(pick("Проекты", "Projects"), true, 0, t),
            e(pick("Отчёты 2026", "Reports 2026"), true, 0, t - 86_400_000),
            e(
                pick(
                    "Очень длинное имя файла с отчётом о результатах квартала.xlsx",
                    "A very long file name of the quarterly results report.xlsx",
                ),
                false,
                1_234_567,
                t - 3_600_000,
            ),
            e("archdesk.log", false, 48_211, t - 600_000),
            e("photo.jpg", false, 3_400_000, t - 7_200_000),
        ],
        None,
    );
    v.l.sel = vec![2];
    let drive = |n: &str, label: &str, kind: u32, total: u64, free: u64| FsEntry {
        name: n.into(),
        dir: true,
        label: label.into(),
        kind,
        size: total,
        free,
        ..Default::default()
    };
    v.l.places = places_guess("C:\\Users\\demo");
    v.l.drives = vec![
        drive("C:\\", "Windows", 3, 500_000_000_000, 210_000_000_000),
        drive("E:\\", "USB", 2, 64_000_000_000, 30_000_000_000),
    ];
    v.r.places = places_guess("C:\\Users\\office");
    v.r.drives = vec![
        drive(
            "C:\\",
            pick("Система", "System"),
            3,
            500_000_000_000,
            120_000_000_000,
        ),
        drive(
            "D:\\",
            pick("Данные", "Data"),
            3,
            1_000_000_000_000,
            40_000_000_000,
        ),
        drive("Z:\\", pick("Общая", "Share"), 4, 0, 0),
    ];
    let remote_drives = v.r.drives.clone();
    v.r.set("", remote_drives, None);
    v.l.hist.visit("C:\\Users\\demo");
    v.l.hist.visit("C:\\Users\\demo\\Documents");
    v.home_pending = false;
    v.rows = vec![
        Xfer {
            id: 1,
            name: pick("Проекты.zip", "Projects.zip").into(),
            upload: true,
            done: 45_000_000,
            total: 100_000_000,
            bps: 1_200_000,
            state: XferState::Running,
            error: String::new(),
        },
        Xfer {
            id: 2,
            name: "archdesk.log".into(),
            upload: false,
            done: 48_211,
            total: 48_211,
            bps: 0,
            state: XferState::Done,
            error: String::new(),
        },
    ];
    v
}

/// Demo with the remote pane in an error state (no user logged on).
pub fn demo_state() -> FilesView {
    let mut v = demo();
    v.r.set("", Vec::new(), Some(tr(S::FmNoUser).into()));
    v.rows.clear();
    v
}

/// The left mouse button is physically down.
fn left_button_down() -> bool {
    // SAFETY: plain query.
    unsafe { windows_sys::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(0x01) < 0 }
}

/// Is the client point outside the window's client area?
fn outside(hwnd: HWND, x: i32, y: i32) -> bool {
    let mut r = windows_sys::Win32::Foundation::RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: our window.
    unsafe { GetClientRect(hwnd, &mut r) };
    x < 0 || y < 0 || x >= r.right || y >= r.bottom
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder with very many files: its rows stay out of the other pane's
    /// and the queue's controls.
    #[test]
    fn row_ids_never_reach_other_controls() {
        const { assert!(MAX_ROWS > 500_000) };
        assert_eq!(PL + ROW + MAX_ROWS, PR);
        const { assert!(PR + ROW + MAX_ROWS <= Q) };
    }

    #[test]
    fn deleted_local_files_go_to_the_recycle_bin_call() {
        let v = double_nul(&["C:\\a".into(), "C:\\b".into()]);
        assert_eq!(String::from_utf16_lossy(&v), "C:\\a\0C:\\b\0\0");
        assert!(recycle(std::ptr::null_mut(), &[]).is_ok());
        let gone = std::env::temp_dir().join("archdesk-no-such-file.bin");
        assert!(recycle(std::ptr::null_mut(), &[gone.display().to_string()]).is_err());
    }

    #[test]
    fn history_back_forward_bounded() {
        let mut h = History::default();
        assert_eq!(h.back(), None);
        assert_eq!(h.forward(), None);
        h.visit("C:\\a");
        h.visit("C:\\a"); // repeat ignored
        h.visit("");
        h.visit("D:\\x");
        assert_eq!(h.len(), 3);
        assert_eq!(h.peek_back(), Some(""));
        // Back goes exactly one step, also to the drive list and other drives.
        assert_eq!(h.back().as_deref(), Some(""));
        assert_eq!(h.back().as_deref(), Some("C:\\a"));
        assert_eq!(h.back(), None);
        assert_eq!(h.peek_forward(), Some(""));
        assert_eq!(h.forward().as_deref(), Some(""));
        // A new visit after going back drops the forward part.
        h.visit("E:\\");
        assert_eq!(h.forward(), None);
        assert_eq!(h.peek_back(), Some(""));
        assert_eq!(h.len(), 3);
        // Bounded.
        let mut b = History::default();
        for i in 0..(HISTORY_MAX + 20) {
            b.visit(&format!("C:\\{i}"));
        }
        assert_eq!(b.len(), HISTORY_MAX);
        let mut steps = 0;
        while b.back().is_some() {
            steps += 1;
        }
        assert_eq!(steps, HISTORY_MAX - 1);
        assert_eq!(b.forward().as_deref(), Some("C:\\21"));
    }

    #[test]
    fn pane_set_records_history_except_back_forward() {
        let mut p = Pane::new(false);
        p.set("C:\\a", Vec::new(), None);
        p.set("C:\\b", Vec::new(), None);
        p.set("C:\\b", Vec::new(), None); // refresh
        assert_eq!(p.hist.len(), 2);
        let to = p.hist.back().unwrap();
        p.hist_nav = true;
        p.set(&to, Vec::new(), None);
        assert_eq!(p.hist.len(), 2);
        assert_eq!(p.hist.peek_forward(), Some("C:\\b"));
    }

    #[test]
    fn helpers() {
        assert_eq!(rjoin("C:\\", "a"), "C:\\a");
        assert_eq!(rjoin("C:\\x", "a"), "C:\\x\\a");
        assert_eq!(rparent("C:\\x\\y").as_deref(), Some("C:\\x"));
        assert_eq!(rparent("C:\\x").as_deref(), Some("C:\\"));
        assert_eq!(rparent("C:\\"), None);
        assert_eq!(up("C:\\").as_deref(), Some(""), "drive root -> drive list");
        assert_eq!(up(""), None);
        assert_eq!(rjoin("", "D:\\"), "D:\\");
        assert!(friendly("file transfer is not allowed by the remote user").len() > 3);
        assert_eq!(friendly("weird"), "weird");
        assert_eq!(human(1536), "1.5 KB");
        assert_eq!(fmt_time(0), "");
        assert_eq!(fmt_time(1_700_000_000_000), "2023-11-14 22:13");
        let c = crumbs("C:\\Users\\me");
        assert_eq!(c.len(), 4);
        assert_eq!(c[1], ("C:\\".to_string(), "C:\\".to_string()));
        assert_eq!(c[3].1, "C:\\Users\\me");
        assert_eq!(crumbs("").len(), 1);
    }

    #[test]
    fn selection() {
        let mut p = Pane::new(false);
        p.entries = (0..5)
            .map(|i| FsEntry {
                name: format!("f{i}"),
                ..Default::default()
            })
            .collect();
        p.click_row(1);
        assert_eq!(p.sel, vec![1]);
        p.click_row(3);
        assert_eq!(p.sel, vec![3]);
        assert_eq!(p.selected()[0].0, "f3");
    }
}
