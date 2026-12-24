//! Clipboard sync for one session (both roles): a hidden window listens for
//! clipboard changes (`AddClipboardFormatListener`, no polling) and offers
//! them to the peer (metadata only). A remote offer is put on the local
//! clipboard with delayed rendering: the data is fetched only when someone
//! pastes (`WM_RENDERFORMAT`). Text (CF_UNICODETEXT), images (CF_DIB) and
//! files (CF_HDROP: streamed into a temp folder first). Our own clipboard
//! writes are recognised by the owner window and never echoed back.

use std::cell::RefCell;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use archdesk_proto::peer::ClipKind;
use archdesk_session::xfer::{ClipData, ClipSettings, ClipSnapshot, FilesCmd};
use archdesk_session::{Command, Handle};
use windows_sys::Win32::Foundation::{HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::DataExchange::*;
use windows_sys::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows_sys::Win32::UI::Shell::{DROPFILES, DragQueryFileW, HDROP};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::ui::wide;

const CF_TEXT_W: u32 = 13; // CF_UNICODETEXT
const CF_DIB: u32 = 8;
const CF_HDROP: u32 = 15;

/// Registered "Rich Text Format" / "HTML Format" ids (0 = unavailable).
fn rich_formats() -> (u32, u32) {
    static F: std::sync::OnceLock<(u32, u32)> = std::sync::OnceLock::new();
    *F.get_or_init(|| {
        // SAFETY: NUL-terminated names.
        unsafe {
            (
                RegisterClipboardFormatW(wide("Rich Text Format").as_ptr()),
                RegisterClipboardFormatW(wide("HTML Format").as_ptr()),
            )
        }
    })
}

/// Bytes of clipboard format `fmt` (open clipboard) within `max`, trailing NULs cut.
unsafe fn clip_bytes(fmt: u32, max: usize) -> Option<Vec<u8>> {
    // SAFETY: the caller has the clipboard open; the handle is locked/unlocked in pairs.
    unsafe {
        if fmt == 0 || IsClipboardFormatAvailable(fmt) == 0 {
            return None;
        }
        let h = GetClipboardData(fmt);
        let n = GlobalSize(h);
        let p = GlobalLock(h).cast::<u8>();
        if p.is_null() {
            return None;
        }
        let out = (n <= max).then(|| {
            let s = std::slice::from_raw_parts(p, n);
            let end = s.iter().rposition(|&c| c != 0).map_or(0, |i| i + 1);
            s[..end].to_vec()
        });
        GlobalUnlock(h);
        out
    }
}
const WM_CLIPBOARDUPDATE: u32 = 0x031D;
const WM_RENDERFORMAT: u32 = 0x0305;
const WM_RENDERALLFORMATS: u32 = 0x0306;
const WM_OFFER: u32 = WM_APP + 11;

/// Pending remote offer: (seq, clip kinds).
type Offer = Arc<Mutex<Option<(u64, Vec<i32>)>>>;

/// Where local clipboard changes go and remote data comes from: the
/// session directly, or (service sessions) the helper's pipe to the service.
pub trait ClipLink: Send + 'static {
    /// The local clipboard changed (metadata + small payloads).
    fn local(&self, snap: ClipSnapshot);
    /// Someone pastes remote offer `seq`: fetch it (blocking, bounded).
    fn paste(&self, seq: u64, kind: ClipKind, temp_dir: PathBuf) -> Option<ClipData>;
}

/// How long a paste may wait for the remote data.
pub fn paste_wait(kind: ClipKind) -> Duration {
    if kind == ClipKind::ClipFiles {
        Duration::from_secs(600)
    } else {
        Duration::from_secs(20)
    }
}

impl ClipLink for Handle {
    fn local(&self, snap: ClipSnapshot) {
        self.send(Command::Files(FilesCmd::ClipLocal(snap)));
    }
    fn paste(&self, seq: u64, kind: ClipKind, temp_dir: PathBuf) -> Option<ClipData> {
        let (tx, rx) = mpsc::channel();
        self.send(Command::Files(FilesCmd::ClipPaste {
            seq,
            kind: kind as i32,
            temp_dir,
            reply: tx,
        }));
        rx.recv_timeout(paste_wait(kind)).ok().flatten()
    }
}

struct State {
    link: Box<dyn ClipLink>,
    settings: ClipSettings,
    offer: Offer,
    current: Option<u64>,
    last_sent: Option<ClipSnapshot>,
}

thread_local! {
    static STATE: RefCell<Option<State>> = const { RefCell::new(None) };
}

/// Reads the local clipboard (text, DIB image, file list) within `max` bytes.
fn read_clipboard(hwnd: HWND, max: u64) -> Option<ClipSnapshot> {
    // SAFETY: standard clipboard reading; every handle is checked and locked/unlocked in pairs.
    unsafe {
        let mut opened = false;
        for _ in 0..5 {
            if OpenClipboard(hwnd) != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        if !opened {
            return None;
        }
        let mut snap = ClipSnapshot::default();
        if IsClipboardFormatAvailable(CF_TEXT_W) != 0 {
            let h = GetClipboardData(CF_TEXT_W);
            let p = GlobalLock(h).cast::<u16>();
            if !p.is_null() {
                let n = (GlobalSize(h) / 2).min(max as usize / 2);
                let s = std::slice::from_raw_parts(p, n);
                let end = s.iter().position(|&c| c == 0).unwrap_or(n);
                snap.text = Some(String::from_utf16_lossy(&s[..end]));
                GlobalUnlock(h);
            }
        }
        if IsClipboardFormatAvailable(CF_DIB) != 0 {
            let h = GetClipboardData(CF_DIB);
            let n = GlobalSize(h);
            let p = GlobalLock(h).cast::<u8>();
            if !p.is_null() {
                if (n as u64) <= max {
                    snap.image = Some(std::slice::from_raw_parts(p, n).to_vec());
                }
                GlobalUnlock(h);
            }
        }
        let (rtf, html) = rich_formats();
        let rich_max = (max as usize).min(archdesk_session::richclip::RICH_MAX);
        snap.rtf = clip_bytes(rtf, rich_max);
        snap.html = clip_bytes(html, rich_max);
        if IsClipboardFormatAvailable(CF_HDROP) != 0 {
            let h = GetClipboardData(CF_HDROP) as HDROP;
            let count = DragQueryFileW(h, u32::MAX, null_mut(), 0);
            for i in 0..count.min(1000) {
                let len = DragQueryFileW(h, i, null_mut(), 0);
                let mut buf = vec![0u16; len as usize + 1];
                DragQueryFileW(h, i, buf.as_mut_ptr(), buf.len() as u32);
                snap.files.push(PathBuf::from(String::from_utf16_lossy(
                    &buf[..len as usize],
                )));
            }
        }
        CloseClipboard();
        (snap.text.is_some() || snap.image.is_some() || !snap.files.is_empty()).then_some(snap)
    }
}

fn global(bytes: &[u8]) -> HANDLE {
    // SAFETY: a fresh movable block filled within its size; ownership passes to the clipboard.
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1));
        if h.is_null() {
            return null_mut();
        }
        let p = GlobalLock(h).cast::<u8>();
        if !p.is_null() {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
            GlobalUnlock(h);
        }
        h
    }
}

/// CF_HDROP block: DROPFILES header + NUL-separated wide paths + final NUL.
fn hdrop(paths: &[PathBuf]) -> Vec<u8> {
    let mut v = vec![0u8; size_of::<DROPFILES>()];
    let hdr = DROPFILES {
        pFiles: size_of::<DROPFILES>() as u32,
        pt: windows_sys::Win32::Foundation::POINT { x: 0, y: 0 },
        fNC: 0,
        fWide: 1,
    };
    // SAFETY: plain-old-data header copied into the buffer.
    unsafe {
        std::ptr::copy_nonoverlapping(
            (&raw const hdr).cast::<u8>(),
            v.as_mut_ptr(),
            size_of::<DROPFILES>(),
        )
    };
    for p in paths {
        for c in p
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
        {
            v.extend_from_slice(&c.to_le_bytes());
        }
    }
    v.extend_from_slice(&[0, 0]);
    v
}

fn render(fmt: u32) {
    let Some(seq) = STATE.with(|s| s.borrow().as_ref().and_then(|s| s.current)) else {
        return;
    };
    let (rtf, html) = rich_formats();
    let kind = match fmt {
        CF_TEXT_W => ClipKind::ClipText,
        CF_DIB => ClipKind::ClipImage,
        f if f == rtf => ClipKind::ClipRtf,
        f if f == html => ClipKind::ClipHtml,
        _ => ClipKind::ClipFiles,
    };
    let temp = std::env::temp_dir()
        .join("ArchDesk")
        .join(format!("clip-{seq}-{}", archdesk_config::now_ms()));
    let data = STATE.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|s| s.link.paste(seq, kind, temp))
    });
    let data = match data {
        Some(d) => d,
        None => {
            tracing::warn!(?kind, "remote clipboard data not available");
            return;
        }
    };
    let bytes = match data {
        ClipData::Text(t) => t
            .encode_utf16()
            .chain(std::iter::once(0))
            .flat_map(u16::to_le_bytes)
            .collect(),
        ClipData::Image(b) => b,
        ClipData::Files(p) => hdrop(&p),
        // Already sanitized by the session; NUL-terminated for readers.
        ClipData::Rtf(mut b) | ClipData::Html(mut b) => {
            b.push(0);
            b
        }
    };
    let h = global(&bytes);
    // SAFETY: during WM_RENDERFORMAT the clipboard is already open by the pasting app.
    unsafe { SetClipboardData(fmt, h) };
}

extern "system" fn clip_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_CLIPBOARDUPDATE => {
            // SAFETY: trivial query.
            if unsafe { GetClipboardOwner() } == hwnd {
                return 0; // our own (remote) content: never echo it back
            }
            let (send, max) = STATE.with(|s| {
                s.borrow()
                    .as_ref()
                    .map(|s| (s.settings.send, s.settings.max_bytes))
                    .unwrap_or((false, 0))
            });
            if !send {
                return 0;
            }
            if let Some(snap) = read_clipboard(hwnd, max) {
                STATE.with(|s| {
                    if let Some(s) = s.borrow_mut().as_mut()
                        && s.last_sent.as_ref() != Some(&snap)
                    {
                        s.last_sent = Some(snap.clone());
                        s.link.local(snap);
                    }
                });
            }
            0
        }
        WM_OFFER => {
            let offer = STATE.with(|s| {
                s.borrow()
                    .as_ref()
                    .and_then(|s| s.offer.lock().ok().and_then(|mut o| o.take()))
            });
            let Some((seq, kinds)) = offer else { return 0 };
            // SAFETY: we own the clipboard while setting delayed formats.
            unsafe {
                if OpenClipboard(hwnd) == 0 {
                    return 0;
                }
                EmptyClipboard();
                let (rtf, html) = rich_formats();
                for k in &kinds {
                    let fmt = match *k {
                        k if k == ClipKind::ClipText as i32 => CF_TEXT_W,
                        k if k == ClipKind::ClipImage as i32 => CF_DIB,
                        k if k == ClipKind::ClipRtf as i32 => rtf,
                        k if k == ClipKind::ClipHtml as i32 => html,
                        k if k == ClipKind::ClipFiles as i32 => CF_HDROP,
                        _ => 0,
                    };
                    if fmt == 0 {
                        continue;
                    }
                    SetClipboardData(fmt, null_mut());
                }
                CloseClipboard();
            }
            STATE.with(|s| {
                if let Some(s) = s.borrow_mut().as_mut() {
                    s.current = Some(seq);
                    s.last_sent = None;
                }
            });
            0
        }
        WM_RENDERFORMAT => {
            render(wp as u32);
            0
        }
        WM_RENDERALLFORMATS => {
            // We are going away: drop the delayed promises instead of rendering everything.
            // SAFETY: standard clipboard calls.
            unsafe {
                if OpenClipboard(hwnd) != 0 {
                    if GetClipboardOwner() == hwnd {
                        EmptyClipboard();
                    }
                    CloseClipboard();
                }
            }
            0
        }
        WM_CLOSE => {
            // SAFETY: our window.
            unsafe {
                RemoveClipboardFormatListener(hwnd);
                DestroyWindow(hwnd);
            }
            0
        }
        WM_DESTROY => {
            // SAFETY: trivial.
            unsafe { PostQuitMessage(0) };
            0
        }
        // SAFETY: default processing.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

/// Pasted remote files stay in the temp folder this long (the program that
/// pasted them may still read them).
const KEEP_MS: u64 = 3 * 24 * 3600 * 1000;

/// `clip-<seq>-<ms>` / `drag-<ms>`: when we created that temp folder.
fn temp_created(name: &str) -> Option<u64> {
    let ms = match name.strip_prefix("clip-") {
        Some(r) => {
            r.split_once('-')
                .filter(|(q, _)| q.parse::<u64>().is_ok())?
                .1
        }
        None => name.strip_prefix("drag-")?,
    };
    ms.parse().ok()
}

/// Deletes the folders of earlier pastes and drags from the temp folder.
pub fn clean_temp() {
    let now = archdesk_config::now_ms();
    let Ok(dir) = std::fs::read_dir(std::env::temp_dir().join("ArchDesk")) else {
        return;
    };
    for e in dir.flatten() {
        let old = temp_created(&e.file_name().to_string_lossy())
            .is_some_and(|t| now.saturating_sub(t) > KEEP_MS);
        // `file_type` does not follow links.
        if old && e.file_type().is_ok_and(|t| t.is_dir()) {
            let _ = std::fs::remove_dir_all(e.path());
        }
    }
}

/// Clipboard sync of one session.
pub struct ClipSync {
    hwnd: Arc<AtomicIsize>,
    offer: Offer,
}

impl ClipSync {
    /// A remote clipboard offer: put it on the local clipboard (delayed rendering).
    pub fn on_offer(&self, seq: u64, kinds: Vec<i32>) {
        if let Ok(mut o) = self.offer.lock() {
            *o = Some((seq, kinds));
        }
        self.post(WM_OFFER);
    }

    fn post(&self, msg: u32) {
        let h = self.hwnd.load(Ordering::Acquire);
        if h != 0 {
            // SAFETY: posting to our window (fails harmlessly once destroyed).
            unsafe { PostMessageW(h as HWND, msg, 0, 0) };
        }
    }
}

impl Drop for ClipSync {
    fn drop(&mut self) {
        self.post(WM_CLOSE);
    }
}

pub fn start(link: Box<dyn ClipLink>, settings: ClipSettings) -> ClipSync {
    let hwnd = Arc::new(AtomicIsize::new(0));
    let offer: Offer = Arc::default();
    let (h2, o2) = (Arc::clone(&hwnd), Arc::clone(&offer));
    let _ = std::thread::Builder::new()
        .name("clipboard".into())
        .spawn(move || {
            crate::ui::register_class("ArchDeskClipboard", Some(clip_proc));
            let c = wide("ArchDeskClipboard");
            // SAFETY: hidden window used only for clipboard messages.
            let w = unsafe {
                CreateWindowExW(
                    0,
                    c.as_ptr(),
                    null(),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    null_mut(),
                    null_mut(),
                    null_mut(),
                    null(),
                )
            };
            if w.is_null() {
                return;
            }
            STATE.with(|s| {
                *s.borrow_mut() = Some(State {
                    link,
                    settings,
                    offer: o2,
                    current: None,
                    last_sent: None,
                })
            });
            // SAFETY: valid window.
            unsafe { AddClipboardFormatListener(w) };
            h2.store(w as isize, Ordering::Release);
            // SAFETY: standard message loop (sleeps until a clipboard event).
            unsafe {
                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
            h2.store(0, Ordering::Release);
        });
    ClipSync { hwnd, offer }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hdrop_layout() {
        let v = hdrop(&[PathBuf::from("C:\\a.txt"), PathBuf::from("D:\\б")]);
        assert_eq!(
            u32::from_le_bytes(v[..4].try_into().unwrap()) as usize,
            size_of::<DROPFILES>()
        );
        let tail: Vec<u16> = v[size_of::<DROPFILES>()..]
            .chunks(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        let s = String::from_utf16_lossy(&tail);
        assert_eq!(s, "C:\\a.txt\0D:\\б\0\0");
    }

    #[test]
    fn only_our_temp_folders_are_cleaned() {
        assert_eq!(
            super::temp_created("clip-7-1766500000000"),
            Some(1_766_500_000_000)
        );
        assert_eq!(
            super::temp_created("drag-1766500000000"),
            Some(1_766_500_000_000)
        );
        for other in [
            "clip-7",
            "clip-x-1",
            "clip-1-2-3",
            "drag-",
            "drag-a",
            "notes",
            "",
        ] {
            assert_eq!(super::temp_created(other), None, "{other}");
        }
    }
}
