//! OLE drag & drop for the file manager, on a dedicated STA thread (the
//! session viewer thread that owns the file manager window is MTA, and OLE
//! drag & drop needs an STA):
//!
//! * Drag-in highlight: an `IDropTarget` on the file manager window reports
//!   the hovered point and the dropped paths through [`take_drag_in`] (the
//!   window gets [`WM_APP_DRAGIN`]); without it `WM_DROPFILES` still works.
//! * Drag-out to Explorer: remote files leave as virtual files
//!   (`FileGroupDescriptorW` + `FileContents` streams). The download into a
//!   temp folder starts on the drop (Explorer's first `FileContents` request,
//!   or the drop itself); each stream waits for its file, then serves it.
//!   Folders (P2.12): the drop downloads everything first; the descriptor
//!   Explorer asks for on the drop then lists the downloaded tree (folders
//!   before their contents, relative paths), so Explorer recreates it.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use archdesk_session::xfer::FilesCmd;
use windows::Win32::Foundation::{
    DV_E_FORMATETC, E_NOTIMPL, E_POINTER, FILETIME, GlobalFree, HGLOBAL, HWND,
    OLE_E_ADVISENOTSUPPORTED, POINTL, S_FALSE, S_OK, STG_E_READFAULT,
};
use windows::Win32::System::Com::{
    DATADIR_GET, FORMATETC, IAdviseSink, IDataObject, IDataObject_Impl, IEnumFORMATETC,
    IEnumSTATDATA, ISequentialStream_Impl, IStream, IStream_Impl, LOCKTYPE, STATFLAG, STATSTG,
    STGC, STGMEDIUM, STGMEDIUM_0, STREAM_SEEK, STREAM_SEEK_CUR, STREAM_SEEK_END, TYMED_HGLOBAL,
    TYMED_ISTREAM,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::{
    DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, DoDragDrop, IDropSource, IDropSource_Impl,
    IDropTarget, IDropTarget_Impl, OleInitialize, RegisterDragDrop, ReleaseStgMedium,
    RevokeDragDrop,
};
use windows::Win32::System::SystemServices::{MK_LBUTTON, MODIFIERKEYS_FLAGS};
use windows::Win32::UI::Shell::{
    CFSTR_FILECONTENTS, CFSTR_FILEDESCRIPTORW, FD_FILESIZE, FD_PROGRESSUI, FD_WRITESTIME,
    FILEDESCRIPTORW, FILEGROUPDESCRIPTORW, SHCreateStdEnumFmtEtc,
};
use windows::core::{BOOL, HRESULT, Ref, Result, implement};

/// Posted to the file manager window: hover changed or files were dropped.
pub const WM_APP_DRAGIN: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 60;
const WM_WAKE: u32 = windows_sys::Win32::UI::WindowsAndMessaging::WM_APP + 1;
const CF_HDROP: u16 = 15;
/// A download that stops growing for this long fails the stream.
const STALL: Duration = Duration::from_secs(120);

/// One remote file dragged out.
#[derive(Debug, Clone, PartialEq)]
pub struct OutFile {
    pub remote: String,
    pub name: String,
    pub size: u64,
    pub mtime_ms: u64,
    /// A folder (downloaded whole on the drop).
    pub dir: bool,
}

/// One entry of the descriptor: relative path (`\`-separated), folder or file.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub rel: String,
    pub size: u64,
    pub mtime_ms: u64,
    pub dir: bool,
}

/// Top-level names whose download finished (fileman reports them).
static DONE: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The file manager: the download of top-level item `name` ended (done or failed).
pub fn download_finished(name: &str) {
    if let Ok(mut d) = DONE.lock() {
        d.push(name.to_owned());
    }
}

enum Req {
    Register(isize),
    Revoke(isize),
    DragOut {
        files: Vec<OutFile>,
        temp: PathBuf,
        viewer_tid: u32,
    },
}

static TX: Mutex<Option<mpsc::Sender<Req>>> = Mutex::new(None);
static TID: AtomicU32 = AtomicU32::new(0);
/// File commands for the session (drained by `fileman::take_commands`).
static CMDS: Mutex<Vec<FilesCmd>> = Mutex::new(Vec::new());

/// (hovered screen point or None after leave, dropped paths)
type DragIn = (Option<(i32, i32)>, Option<(Vec<PathBuf>, i32, i32)>);
static DRAG_IN: Mutex<DragIn> = Mutex::new((None, None));

/// Commands produced by drag-out (download on drop).
pub fn take_commands() -> Vec<FilesCmd> {
    CMDS.lock()
        .map(|mut c| std::mem::take(&mut *c))
        .unwrap_or_default()
}

/// Hover point (screen) and a pending drop (paths, screen point).
pub fn take_drag_in() -> DragIn {
    DRAG_IN
        .lock()
        .map(|mut d| (d.0, d.1.take()))
        .unwrap_or((None, None))
}

fn send(r: Req) {
    let Ok(mut g) = TX.lock() else { return };
    if g.is_none() {
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("ole-drag".into())
            .spawn(move || run(rx, ready_tx));
        if spawned.is_err() || ready_rx.recv_timeout(Duration::from_secs(5)).is_err() {
            return;
        }
        *g = Some(tx);
    }
    if let Some(tx) = g.as_ref() {
        let _ = tx.send(r);
    }
    // SAFETY: plain thread message (the thread has a queue: see `run`).
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::PostThreadMessageW(
            TID.load(Ordering::Relaxed),
            WM_WAKE,
            0,
            0,
        );
    }
}

/// Registers the drop target on the file manager window.
pub fn register(hwnd: isize) {
    send(Req::Register(hwnd));
}

/// Removes it (before the window goes).
pub fn revoke(hwnd: isize) {
    send(Req::Revoke(hwnd));
}

/// Starts dragging `files` out (mouse button still held), from the viewer
/// thread `viewer_tid` whose input state the drag thread shares.
pub fn drag_out(files: Vec<OutFile>, viewer_tid: u32) {
    let temp = std::env::temp_dir()
        .join("ArchDesk")
        .join(format!("drag-{}", archdesk_config::now_ms()));
    send(Req::DragOut {
        files,
        temp,
        viewer_tid,
    });
}

fn run(rx: mpsc::Receiver<Req>, ready: mpsc::Sender<()>) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, TranslateMessage,
    };
    // SAFETY: thread setup; the queue exists after PeekMessage.
    unsafe {
        if OleInitialize(None).is_err() {
            return;
        }
        let mut m: MSG = std::mem::zeroed();
        PeekMessageW(&mut m, std::ptr::null_mut(), 0, 0, PM_NOREMOVE);
        TID.store(
            windows_sys::Win32::System::Threading::GetCurrentThreadId(),
            Ordering::Relaxed,
        );
    }
    let _ = ready.send(());
    let mut targets: Vec<(isize, IDropTarget)> = Vec::new();
    loop {
        // SAFETY: standard message loop.
        let mut m = unsafe { std::mem::zeroed() };
        if unsafe { GetMessageW(&mut m, std::ptr::null_mut(), 0, 0) } <= 0 {
            return;
        }
        if m.hwnd.is_null() && m.message == WM_WAKE {
            while let Ok(r) = rx.try_recv() {
                handle(r, &mut targets);
            }
            continue;
        }
        // SAFETY: standard message loop.
        unsafe {
            TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
}

fn handle(r: Req, targets: &mut Vec<(isize, IDropTarget)>) {
    match r {
        Req::Register(hwnd) => {
            let t: IDropTarget = Target { hwnd }.into();
            // SAFETY: the window belongs to this process.
            match unsafe { RegisterDragDrop(HWND(hwnd as _), &t) } {
                Ok(()) => targets.push((hwnd, t)),
                Err(e) => tracing::debug!(error = %e, "file manager drop target unavailable"),
            }
        }
        Req::Revoke(hwnd) => {
            if let Some(i) = targets.iter().position(|(h, _)| *h == hwnd) {
                targets.remove(i);
                // SAFETY: registered above.
                let _ = unsafe { RevokeDragDrop(HWND(hwnd as _)) };
            }
        }
        Req::DragOut {
            files,
            temp,
            viewer_tid,
        } => {
            let sh = Arc::new(Shared {
                files,
                temp,
                started: AtomicBool::new(false),
                dropping: AtomicBool::new(false),
                tree: Mutex::new(None),
            });
            let data: IDataObject = DataObj::new(Arc::clone(&sh)).into();
            let src: IDropSource = Source {
                sh: Arc::clone(&sh),
            }
            .into();
            let mut eff = DROPEFFECT_NONE;
            // SAFETY: shares the input state of the thread holding the mouse
            // button, so the OLE loop's capture works; detached afterwards.
            unsafe {
                use windows_sys::Win32::System::Threading::AttachThreadInput;
                use windows_sys::Win32::System::Threading::GetCurrentThreadId;
                use windows_sys::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
                let me = GetCurrentThreadId();
                let attached = AttachThreadInput(me, viewer_tid, 1) != 0;
                ReleaseCapture();
                let hr = DoDragDrop(&data, &src, DROPEFFECT_COPY, &mut eff);
                if attached {
                    AttachThreadInput(me, viewer_tid, 0);
                }
                tracing::info!(
                    hr = hr.0,
                    effect = eff.0,
                    files = sh.files.len(),
                    "drag-out finished"
                );
            }
        }
    }
}

// ------------------------------------------------------------- drag-out

struct Shared {
    files: Vec<OutFile>,
    temp: PathBuf,
    started: AtomicBool,
    /// The mouse button went up over a target: the drop is happening.
    dropping: AtomicBool,
    /// Folders: the downloaded tree (built once the downloads finished).
    tree: Mutex<Option<Vec<Entry>>>,
}

impl Shared {
    /// Downloads everything into the temp folder (once, on the drop).
    fn start(&self) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = std::fs::create_dir_all(&self.temp);
        if let Ok(mut d) = DONE.lock() {
            d.clear();
        }
        if let Ok(mut c) = CMDS.lock() {
            c.push(FilesCmd::Download {
                remote: self.files.iter().map(|f| f.remote.clone()).collect(),
                local_dir: self.temp.clone(),
                conflict: 2,
            });
        }
    }
}

impl Shared {
    fn has_dirs(&self) -> bool {
        self.files.iter().any(|f| f.dir)
    }

    /// What the descriptor lists: the downloaded tree once built, else the
    /// dragged items themselves.
    fn entries(&self) -> Vec<Entry> {
        if let Some(t) = self.tree.lock().ok().and_then(|t| t.clone()) {
            return t;
        }
        self.files
            .iter()
            .map(|f| Entry {
                rel: f.name.clone(),
                size: f.size,
                mtime_ms: f.mtime_ms,
                dir: f.dir,
            })
            .collect()
    }

    /// Folders: starts the download and waits until every dragged item has
    /// finished (no progress for [`STALL`] = give up), then lists the tree.
    fn wait_tree(&self) -> bool {
        if self.tree.lock().is_ok_and(|t| t.is_some()) {
            return true;
        }
        self.start();
        let mut last = (u64::MAX, Instant::now());
        loop {
            let done = DONE.lock().map(|d| d.clone()).unwrap_or_default();
            if self.files.iter().all(|f| done.contains(&f.name)) {
                let mut v = Vec::new();
                for f in &self.files {
                    walk(&self.temp, &f.name, &mut v);
                }
                if let Ok(mut t) = self.tree.lock() {
                    *t = Some(v);
                }
                return true;
            }
            let size = tree_bytes(&self.temp);
            if size != last.0 {
                last = (size, Instant::now());
            } else if last.1.elapsed() > STALL {
                return false;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// `root\rel` and everything below it, folders before their contents;
/// unfinished `*.archdesk-part` files are left out.
pub fn walk(root: &std::path::Path, rel: &str, out: &mut Vec<Entry>) {
    let p = root.join(rel);
    let Ok(m) = std::fs::metadata(&p) else { return };
    let mtime_ms = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64);
    if m.is_dir() {
        out.push(Entry {
            rel: rel.to_owned(),
            size: 0,
            mtime_ms,
            dir: true,
        });
        let mut kids: Vec<String> = std::fs::read_dir(&p)
            .map(|r| {
                r.flatten()
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        kids.sort();
        for k in kids {
            walk(root, &format!("{rel}\\{k}"), out);
        }
    } else if !rel.ends_with(".archdesk-part") {
        out.push(Entry {
            rel: rel.to_owned(),
            size: m.len(),
            mtime_ms,
            dir: false,
        });
    }
}

fn tree_bytes(p: &std::path::Path) -> u64 {
    std::fs::read_dir(p).map_or(0, |r| {
        r.flatten()
            .map(|e| match e.metadata() {
                Ok(m) if m.is_dir() => tree_bytes(&e.path()),
                Ok(m) => m.len(),
                Err(_) => 0,
            })
            .sum()
    })
}

impl Drop for Shared {
    fn drop(&mut self) {
        // Explorer let go of every stream: the copies are done.
        let _ = std::fs::remove_dir_all(&self.temp);
    }
}

/// Unix ms -> FILETIME.
pub fn filetime(ms: u64) -> FILETIME {
    let t = ms
        .saturating_mul(10_000)
        .saturating_add(116_444_736_000_000_000);
    FILETIME {
        dwLowDateTime: t as u32,
        dwHighDateTime: (t >> 32) as u32,
    }
}

/// `FILEGROUPDESCRIPTORW` bytes for `files` (names cut to 259 UTF-16 units).
pub fn descriptors(files: &[Entry]) -> Vec<u8> {
    let head = std::mem::offset_of!(FILEGROUPDESCRIPTORW, fgd);
    let one = std::mem::size_of::<FILEDESCRIPTORW>();
    let mut v = vec![0u8; head + one * files.len().max(1)];
    v[..4].copy_from_slice(&(files.len() as u32).to_le_bytes());
    for (i, f) in files.iter().enumerate() {
        let mut d = FILEDESCRIPTORW {
            // FD_ATTRIBUTES (4): folders are created as folders.
            dwFlags: (FD_FILESIZE.0 | FD_WRITESTIME.0 | FD_PROGRESSUI.0) as u32 | 4,
            // FILE_ATTRIBUTE_DIRECTORY / FILE_ATTRIBUTE_NORMAL
            dwFileAttributes: if f.dir { 0x10 } else { 0x80 },
            ftLastWriteTime: filetime(f.mtime_ms),
            nFileSizeHigh: (f.size >> 32) as u32,
            nFileSizeLow: f.size as u32,
            ..Default::default()
        };
        for (k, c) in f.rel.encode_utf16().take(259).enumerate() {
            d.cFileName[k] = c;
        }
        // SAFETY: in-bounds unaligned write of a plain struct.
        unsafe {
            std::ptr::write_unaligned(
                v.as_mut_ptr().add(head + i * one).cast::<FILEDESCRIPTORW>(),
                d,
            );
        }
    }
    v
}

fn cf(name: windows::core::PCWSTR) -> u16 {
    // SAFETY: a constant NUL-terminated name.
    unsafe { windows::Win32::System::DataExchange::RegisterClipboardFormatW(name) as u16 }
}

fn fmt(cf: u16, tymed: i32, lindex: i32) -> FORMATETC {
    FORMATETC {
        cfFormat: cf,
        ptd: std::ptr::null_mut(),
        dwAspect: 1, // DVASPECT_CONTENT
        lindex,
        tymed: tymed as u32,
    }
}

fn hglobal(bytes: &[u8]) -> Result<HGLOBAL> {
    // SAFETY: a fresh movable block filled within its size.
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))?;
        let p = GlobalLock(h).cast::<u8>();
        if p.is_null() {
            let _ = GlobalFree(Some(h));
            return Err(E_POINTER.into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
        let _ = GlobalUnlock(h);
        Ok(h)
    }
}

#[implement(IDataObject)]
struct DataObj {
    sh: Arc<Shared>,
    cf_desc: u16,
    cf_contents: u16,
}

impl DataObj {
    fn new(sh: Arc<Shared>) -> DataObj {
        DataObj {
            sh,
            cf_desc: cf(CFSTR_FILEDESCRIPTORW),
            cf_contents: cf(CFSTR_FILECONTENTS),
        }
    }
}

impl IDataObject_Impl for DataObj_Impl {
    fn GetData(&self, f: *const FORMATETC) -> Result<STGMEDIUM> {
        // SAFETY: OLE passes a valid FORMATETC.
        let f = unsafe { f.as_ref() }.ok_or(windows::core::Error::from(E_POINTER))?;
        if f.cfFormat == self.cf_desc && f.tymed & TYMED_HGLOBAL.0 as u32 != 0 {
            // Folders on the drop: the full downloaded tree (waits for it).
            if self.sh.has_dirs() && self.sh.dropping.load(Ordering::SeqCst) && !self.sh.wait_tree()
            {
                return Err(STG_E_READFAULT.into());
            }
            let h = hglobal(&descriptors(&self.sh.entries()))?;
            return Ok(STGMEDIUM {
                tymed: TYMED_HGLOBAL.0 as u32,
                u: STGMEDIUM_0 { hGlobal: h },
                pUnkForRelease: std::mem::ManuallyDrop::new(None),
            });
        }
        if f.cfFormat == self.cf_contents && f.tymed & TYMED_ISTREAM.0 as u32 != 0 {
            let idx = usize::try_from(f.lindex).unwrap_or(usize::MAX);
            let entries = self.sh.entries();
            let Some(e) = entries.get(idx).filter(|e| !e.dir) else {
                return Err(DV_E_FORMATETC.into());
            };
            self.sh.start();
            let s: IStream = FileStream {
                sh: Arc::clone(&self.sh),
                rel: e.rel.clone(),
                size: e.size,
                mtime_ms: e.mtime_ms,
                pos: AtomicU64::new(0),
                file: Mutex::new(None),
            }
            .into();
            return Ok(STGMEDIUM {
                tymed: TYMED_ISTREAM.0 as u32,
                u: STGMEDIUM_0 {
                    pstm: std::mem::ManuallyDrop::new(Some(s)),
                },
                pUnkForRelease: std::mem::ManuallyDrop::new(None),
            });
        }
        Err(DV_E_FORMATETC.into())
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, f: *const FORMATETC) -> HRESULT {
        // SAFETY: OLE passes a valid FORMATETC.
        match unsafe { f.as_ref() } {
            Some(f) if f.cfFormat == self.cf_desc && f.tymed & TYMED_HGLOBAL.0 as u32 != 0 => S_OK,
            Some(f) if f.cfFormat == self.cf_contents && f.tymed & TYMED_ISTREAM.0 as u32 != 0 => {
                S_OK
            }
            _ => DV_E_FORMATETC,
        }
    }

    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, out: *mut FORMATETC) -> HRESULT {
        // SAFETY: OLE passes a writable FORMATETC.
        if let Some(o) = unsafe { out.as_mut() } {
            o.ptd = std::ptr::null_mut();
        }
        E_NOTIMPL
    }

    fn SetData(&self, _: *const FORMATETC, m: *const STGMEDIUM, release: BOOL) -> Result<()> {
        // Explorer reports "performed drop effect" etc.: accepted and dropped.
        if release.as_bool() && !m.is_null() {
            // SAFETY: we own the medium when `release` is set.
            unsafe { ReleaseStgMedium(m.cast_mut()) };
        }
        Ok(())
    }

    fn EnumFormatEtc(&self, dir: u32) -> Result<IEnumFORMATETC> {
        if dir != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        let list = [
            fmt(self.cf_desc, TYMED_HGLOBAL.0, -1),
            fmt(self.cf_contents, TYMED_ISTREAM.0, -1),
        ];
        // SAFETY: a copy of the list is kept by the enumerator.
        unsafe { SHCreateStdEnumFmtEtc(&list) }
    }

    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> Result<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _: u32) -> Result<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> Result<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

#[implement(IStream)]
struct FileStream {
    sh: Arc<Shared>,
    rel: String,
    size: u64,
    mtime_ms: u64,
    pos: AtomicU64,
    file: Mutex<Option<File>>,
}

impl FileStream {
    /// Waits for the downloaded file (complete = final name with full size).
    fn ready(&self) -> bool {
        let fin = self.sh.temp.join(&self.rel);
        let part = self.sh.temp.join(format!("{}.archdesk-part", self.rel));
        let mut last = (u64::MAX, Instant::now());
        loop {
            if std::fs::metadata(&fin).is_ok_and(|m| m.len() == self.size)
                && let Ok(file) = File::open(&fin)
                && let Ok(mut g) = self.file.lock()
            {
                *g = Some(file);
                return true;
            }
            let grown = std::fs::metadata(&part).map_or(0, |m| m.len());
            if grown != last.0 {
                last = (grown, Instant::now());
            } else if last.1.elapsed() > STALL {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl ISequentialStream_Impl for FileStream_Impl {
    fn Read(&self, pv: *mut core::ffi::c_void, cb: u32, read: *mut u32) -> HRESULT {
        let have = self.file.lock().is_ok_and(|g| g.is_some());
        if !have && !self.ready() {
            return STG_E_READFAULT;
        }
        let Ok(mut g) = self.file.lock() else {
            return STG_E_READFAULT;
        };
        let Some(file) = g.as_mut() else {
            return STG_E_READFAULT;
        };
        let pos = self.pos.load(Ordering::Relaxed);
        // SAFETY: OLE gives a writable buffer of `cb` bytes.
        let buf = unsafe { std::slice::from_raw_parts_mut(pv.cast::<u8>(), cb as usize) };
        let mut n = 0;
        if file.seek(SeekFrom::Start(pos)).is_err() {
            return STG_E_READFAULT;
        }
        while n < buf.len() {
            match file.read(&mut buf[n..]) {
                Ok(0) => break,
                Ok(k) => n += k,
                Err(_) => return STG_E_READFAULT,
            }
        }
        self.pos.store(pos + n as u64, Ordering::Relaxed);
        if !read.is_null() {
            // SAFETY: optional out pointer.
            unsafe { *read = n as u32 };
        }
        if n == buf.len() { S_OK } else { S_FALSE }
    }

    fn Write(&self, _: *const core::ffi::c_void, _: u32, _: *mut u32) -> HRESULT {
        E_NOTIMPL
    }
}

impl IStream_Impl for FileStream_Impl {
    fn Seek(&self, mv: i64, origin: STREAM_SEEK, newpos: *mut u64) -> Result<()> {
        let size = self.size as i64;
        let base = match origin {
            STREAM_SEEK_CUR => self.pos.load(Ordering::Relaxed) as i64,
            STREAM_SEEK_END => size,
            _ => 0,
        };
        let p = (base + mv).max(0) as u64;
        self.pos.store(p, Ordering::Relaxed);
        if !newpos.is_null() {
            // SAFETY: optional out pointer.
            unsafe { *newpos = p };
        }
        Ok(())
    }

    fn SetSize(&self, _: u64) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn CopyTo(&self, _: Ref<IStream>, _: u64, _: *mut u64, _: *mut u64) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Commit(&self, _: &STGC) -> Result<()> {
        Ok(())
    }

    fn Revert(&self) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Stat(&self, st: *mut STATSTG, _: &STATFLAG) -> Result<()> {
        // SAFETY: OLE passes a writable STATSTG.
        let st = unsafe { st.as_mut() }.ok_or(windows::core::Error::from(E_POINTER))?;
        *st = STATSTG {
            r#type: 2, // STGTY_STREAM
            cbSize: self.size,
            mtime: filetime(self.mtime_ms),
            ..Default::default()
        };
        Ok(())
    }

    fn Clone(&self) -> Result<IStream> {
        Err(E_NOTIMPL.into())
    }
}

#[implement(IDropSource)]
struct Source {
    sh: Arc<Shared>,
}

impl IDropSource_Impl for Source_Impl {
    fn QueryContinueDrag(&self, esc: BOOL, keys: MODIFIERKEYS_FLAGS) -> HRESULT {
        if esc.as_bool() {
            windows::Win32::Foundation::DRAGDROP_S_CANCEL
        } else if keys.0 & MK_LBUTTON.0 == 0 {
            self.sh.dropping.store(true, Ordering::SeqCst);
            windows::Win32::Foundation::DRAGDROP_S_DROP
        } else {
            S_OK
        }
    }

    fn GiveFeedback(&self, _: DROPEFFECT) -> HRESULT {
        windows::Win32::Foundation::DRAGDROP_S_USEDEFAULTCURSORS
    }
}

// ------------------------------------------------------------- drag-in

#[implement(IDropTarget)]
struct Target {
    hwnd: isize,
}

impl Target_Impl {
    fn note(&self, hover: Option<(i32, i32)>, dropped: Option<(Vec<PathBuf>, i32, i32)>) {
        if let Ok(mut d) = DRAG_IN.lock() {
            d.0 = hover;
            if dropped.is_some() {
                d.1 = dropped;
            }
        }
        // SAFETY: plain post to the file manager window.
        unsafe {
            windows_sys::Win32::UI::WindowsAndMessaging::PostMessageW(
                self.hwnd as _,
                WM_APP_DRAGIN,
                0,
                0,
            );
        }
    }
}

fn has_files(d: &IDataObject) -> bool {
    let f = fmt(CF_HDROP, TYMED_HGLOBAL.0, -1);
    // SAFETY: a valid FORMATETC.
    (unsafe { d.QueryGetData(&f) }) == S_OK
}

fn set_effect(e: *mut DROPEFFECT, v: DROPEFFECT) {
    // SAFETY: OLE passes a writable effect.
    if let Some(e) = unsafe { e.as_mut() } {
        *e = v;
    }
}

impl IDropTarget_Impl for Target_Impl {
    fn DragEnter(
        &self,
        d: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        e: *mut DROPEFFECT,
    ) -> Result<()> {
        let ok = d.as_ref().is_some_and(has_files);
        set_effect(e, if ok { DROPEFFECT_COPY } else { DROPEFFECT_NONE });
        if ok {
            self.note(Some((pt.x, pt.y)), None);
        }
        Ok(())
    }

    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, pt: &POINTL, e: *mut DROPEFFECT) -> Result<()> {
        set_effect(e, DROPEFFECT_COPY);
        self.note(Some((pt.x, pt.y)), None);
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        self.note(None, None);
        Ok(())
    }

    fn Drop(
        &self,
        d: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        e: *mut DROPEFFECT,
    ) -> Result<()> {
        let mut paths = Vec::new();
        if let Some(d) = d.as_ref() {
            let f = fmt(CF_HDROP, TYMED_HGLOBAL.0, -1);
            // SAFETY: the medium is released after reading the HDROP.
            unsafe {
                if let Ok(mut m) = d.GetData(&f) {
                    use windows_sys::Win32::UI::Shell::DragQueryFileW;
                    let h = m.u.hGlobal.0 as windows_sys::Win32::UI::Shell::HDROP;
                    let n = DragQueryFileW(h, u32::MAX, std::ptr::null_mut(), 0);
                    for i in 0..n.min(10_000) {
                        let len = DragQueryFileW(h, i, std::ptr::null_mut(), 0);
                        let mut buf = vec![0u16; len as usize + 1];
                        DragQueryFileW(h, i, buf.as_mut_ptr(), buf.len() as u32);
                        paths.push(PathBuf::from(String::from_utf16_lossy(
                            &buf[..len as usize],
                        )));
                    }
                    ReleaseStgMedium(&mut m);
                }
            }
        }
        set_effect(
            e,
            if paths.is_empty() {
                DROPEFFECT_NONE
            } else {
                DROPEFFECT_COPY
            },
        );
        self.note(None, (!paths.is_empty()).then_some((paths, pt.x, pt.y)));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptors_carry_names_sizes_and_times() {
        let files = vec![
            Entry {
                rel: "a.txt".into(),
                size: 5_000_000_000,
                mtime_ms: 0,
                dir: false,
            },
            Entry {
                rel: "б.bin".into(),
                size: 7,
                mtime_ms: 1_000,
                dir: false,
            },
        ];
        let v = descriptors(&files);
        let head = std::mem::offset_of!(FILEGROUPDESCRIPTORW, fgd);
        let one = std::mem::size_of::<FILEDESCRIPTORW>();
        assert_eq!(v.len(), head + 2 * one);
        assert_eq!(u32::from_le_bytes(v[..4].try_into().unwrap()), 2);
        // SAFETY: in-bounds unaligned reads.
        let d: [FILEDESCRIPTORW; 2] = unsafe {
            [
                std::ptr::read_unaligned(v.as_ptr().add(head).cast()),
                std::ptr::read_unaligned(v.as_ptr().add(head + one).cast()),
            ]
        };
        let size =
            |d: &FILEDESCRIPTORW| (u64::from(d.nFileSizeHigh) << 32) | u64::from(d.nFileSizeLow);
        assert_eq!(size(&d[0]), 5_000_000_000);
        assert_eq!(size(&d[1]), 7);
        let name = |d: &FILEDESCRIPTORW| {
            let n = d.cFileName;
            let end = n.iter().position(|&c| c == 0).unwrap();
            String::from_utf16(&n[..end]).unwrap()
        };
        assert_eq!(name(&d[0]), "a.txt");
        assert_eq!(name(&d[1]), "б.bin");
        let ft = d[1].ftLastWriteTime;
        let t = (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime);
        assert_eq!(t, 116_444_736_000_000_000 + 10_000_000);
        assert_eq!(
            u32::from_le_bytes(descriptors(&[])[..4].try_into().unwrap()),
            0
        );
        let attr = { d[0].dwFileAttributes };
        assert_eq!(attr, 0x80);
    }

    /// Folder drag-out: the downloaded tree is listed folders first, with
    /// relative paths; unfinished parts are left out; folders get the
    /// directory attribute.
    #[test]
    fn folder_tree_lists_folders_before_contents() {
        let root = std::env::temp_dir().join(format!("archdesk-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("Docs").join("sub")).unwrap();
        std::fs::write(root.join("Docs").join("a.txt"), b"hello").unwrap();
        std::fs::write(root.join("Docs").join("sub").join("b.bin"), [1u8; 3]).unwrap();
        std::fs::write(root.join("Docs").join("c.archdesk-part"), b"x").unwrap();
        let mut v = Vec::new();
        walk(&root, "Docs", &mut v);
        let rels: Vec<(&str, bool, u64)> =
            v.iter().map(|e| (e.rel.as_str(), e.dir, e.size)).collect();
        assert_eq!(
            rels,
            vec![
                ("Docs", true, 0),
                ("Docs\\a.txt", false, 5),
                ("Docs\\sub", true, 0),
                ("Docs\\sub\\b.bin", false, 3),
            ]
        );
        assert_eq!(tree_bytes(&root), 9);
        let d = descriptors(&v);
        let head = std::mem::offset_of!(FILEGROUPDESCRIPTORW, fgd);
        // SAFETY: in-bounds unaligned read.
        let first: FILEDESCRIPTORW =
            unsafe { std::ptr::read_unaligned(d.as_ptr().add(head).cast()) };
        let attr = { first.dwFileAttributes };
        assert_eq!(attr, 0x10);
        assert_ne!(first.dwFlags & 4, 0, "FD_ATTRIBUTES");
        let _ = std::fs::remove_dir_all(&root);
    }
}
