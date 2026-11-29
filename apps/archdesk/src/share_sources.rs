//! What can be shared in a call: monitors and top-level application
//! windows (visible, titled, not cloaked, not ArchDesk's own), with snapshot
//! thumbnails (PrintWindow / screen copy) and app icons for the picker.

use std::sync::Arc;

use windows_sys::Win32::Foundation::{HWND, LPARAM, RECT};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::call_video::VideoFrame;

/// A shareable source.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    pub kind: Kind,
    pub title: String,
    /// Executable name ("notepad.exe"), monitors: "".
    pub app: String,
    pub thumb: Option<VideoFrame>,
    pub icon: Option<VideoFrame>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Monitor index (desktop capture order) and HMONITOR.
    Screen(usize, isize),
    Window(isize),
}

fn title_of(h: HWND) -> String {
    let mut buf = [0u16; 256];
    // SAFETY: bounded buffer.
    let n = unsafe { GetWindowTextW(h, buf.as_mut_ptr(), buf.len() as i32) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn app_of(h: HWND) -> String {
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    let mut pid = 0u32;
    // SAFETY: plain queries; the process handle is closed.
    unsafe {
        GetWindowThreadProcessId(h, &mut pid);
        let p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if p.is_null() {
            return String::new();
        }
        let mut buf = [0u16; 512];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(p, 0, buf.as_mut_ptr(), &mut n) != 0;
        windows_sys::Win32::Foundation::CloseHandle(p);
        if !ok {
            return String::new();
        }
        let path = String::from_utf16_lossy(&buf[..n as usize]);
        path.rsplit('\\').next().unwrap_or("").to_owned()
    }
}

fn cloaked(h: HWND) -> bool {
    let mut v = 0u32;
    // SAFETY: DWMWA_CLOAKED (14) into a u32.
    unsafe {
        windows_sys::Win32::Graphics::Dwm::DwmGetWindowAttribute(h, 14, (&raw mut v).cast(), 4) == 0
            && v != 0
    }
}

/// The process that owns window `h` (its sound is shared with it).
pub fn process_of(h: isize) -> Option<u32> {
    let mut pid = 0u32;
    // SAFETY: plain query (the window may be gone: pid stays 0).
    unsafe { GetWindowThreadProcessId(h as HWND, &mut pid) };
    (pid != 0 && pid != std::process::id()).then_some(pid)
}

/// Shareable windows: visible, titled, not tool windows, not cloaked, not ours.
pub fn windows() -> Vec<(isize, String, String)> {
    unsafe extern "system" fn each(h: HWND, lp: LPARAM) -> i32 {
        // SAFETY: `lp` is the Vec passed by `windows()` below.
        let v = unsafe { &mut *(lp as *mut Vec<HWND>) };
        v.push(h);
        1
    }
    let mut all: Vec<HWND> = Vec::new();
    // SAFETY: the callback only pushes into the local vector.
    unsafe { EnumWindows(Some(each), (&raw mut all) as LPARAM) };
    let me = std::process::id();
    all.into_iter()
        .filter(|&h| {
            let mut pid = 0u32;
            // SAFETY: plain window queries.
            unsafe {
                GetWindowThreadProcessId(h, &mut pid);
                let ex = GetWindowLongPtrW(h, GWL_EXSTYLE) as u32;
                IsWindowVisible(h) != 0
                    && pid != me
                    && ex & WS_EX_TOOLWINDOW == 0
                    && GetWindow(h, GW_OWNER).is_null()
                    && !cloaked(h)
            }
        })
        .filter_map(|h| {
            let t = title_of(h);
            (!t.trim().is_empty()).then(|| (h as isize, t, app_of(h)))
        })
        .collect()
}

/// BGRA of a memory DC bitmap `w`x`h` (top-down).
fn dib(w: i32, h: i32, paint: impl FnOnce(HDC)) -> Option<Vec<u8>> {
    // SAFETY: a private DIB section, selected and released in pairs.
    unsafe {
        let screen = GetDC(std::ptr::null_mut());
        let dc = CreateCompatibleDC(screen);
        let bi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..std::mem::zeroed()
            },
            ..std::mem::zeroed()
        };
        let mut bits = std::ptr::null_mut();
        let bmp = CreateDIBSection(
            screen,
            &bi,
            DIB_RGB_COLORS,
            &mut bits,
            std::ptr::null_mut(),
            0,
        );
        ReleaseDC(std::ptr::null_mut(), screen);
        if bmp.is_null() || bits.is_null() {
            DeleteDC(dc);
            return None;
        }
        let old = SelectObject(dc, bmp);
        paint(dc);
        GdiFlush();
        let px = std::slice::from_raw_parts(bits.cast::<u8>(), (w * h * 4) as usize).to_vec();
        SelectObject(dc, old);
        DeleteObject(bmp);
        DeleteDC(dc);
        Some(px)
    }
}

fn frame_of(w: usize, h: usize, mut px: Vec<u8>, max_w: usize, max_h: usize) -> VideoFrame {
    for p in px.chunks_mut(4) {
        p[3] = 255;
    }
    let nv = archdesk_media_win::win::camera::bgra_to_nv12(&px, w, h, false, w & !1, h & !1);
    let (tw, th, t) = archdesk_media_win::win::camera::nv12_to_bgra(
        &nv,
        w & !1,
        h & !1,
        w & !1,
        h & !1,
        max_w,
        max_h,
    );
    VideoFrame {
        w: tw as u32,
        h: th as u32,
        px: Arc::new(t),
    }
}

/// Snapshot thumbnail of a window (PrintWindow full content).
pub fn window_thumb(h: isize, max_w: usize, max_h: usize) -> Option<VideoFrame> {
    let mut r = RECT {
        left: 0,
        top: 0,
        right: 0,
        bottom: 0,
    };
    // SAFETY: plain query.
    unsafe { GetWindowRect(h as HWND, &mut r) };
    let (w, hh) = (
        (r.right - r.left).clamp(2, 4096),
        (r.bottom - r.top).clamp(2, 4096),
    );
    let px = dib(w, hh, |dc| {
        // SAFETY: PW_RENDERFULLCONTENT (2) into our DC.
        unsafe { windows_sys::Win32::Storage::Xps::PrintWindow(h as HWND, dc, 2) };
    })?;
    Some(frame_of(w as usize, hh as usize, px, max_w, max_h))
}

/// Snapshot thumbnail of a screen area (monitor).
pub fn screen_thumb(r: (i32, i32, i32, i32), max_w: usize, max_h: usize) -> Option<VideoFrame> {
    let (w, h) = ((r.2 - r.0).max(2), (r.3 - r.1).max(2));
    let px = dib(w, h, |dc| {
        // SAFETY: copy from the screen DC into our DC.
        unsafe {
            let s = GetDC(std::ptr::null_mut());
            BitBlt(dc, 0, 0, w, h, s, r.0, r.1, SRCCOPY);
            ReleaseDC(std::ptr::null_mut(), s);
        }
    })?;
    Some(frame_of(w as usize, h as usize, px, max_w, max_h))
}

/// The window's icon as 32x32 BGRA.
pub fn window_icon(h: isize) -> Option<VideoFrame> {
    // SAFETY: icon handles belong to the window class / are not freed.
    unsafe {
        let mut res: usize = 0;
        SendMessageTimeoutW(
            h as HWND,
            WM_GETICON,
            ICON_BIG as usize,
            0,
            SMTO_ABORTIFHUNG,
            50,
            &mut res,
        );
        let mut icon = res as HICON;
        if icon.is_null() {
            icon = GetClassLongPtrW(h as HWND, GCLP_HICON) as HICON;
        }
        if icon.is_null() {
            return None;
        }
        let px = dib(32, 32, |dc| {
            let bg = CreateSolidBrush(0x0020_2020);
            let r = RECT {
                left: 0,
                top: 0,
                right: 32,
                bottom: 32,
            };
            FillRect(dc, &r, bg);
            DeleteObject(bg);
            DrawIconEx(dc, 0, 0, icon, 32, 32, 0, std::ptr::null_mut(), DI_NORMAL);
        })?;
        Some(frame_of(32, 32, px, 32, 32))
    }
}

/// Monitors and windows with thumbnails (and icons) for the picker.
pub fn list(thumbs: bool) -> Vec<Source> {
    let mut v: Vec<Source> = archdesk_media_win::win::live::HostVideo::screens()
        .into_iter()
        .map(|(i, name, r, primary)| Source {
            kind: Kind::Screen(i, monitor_at(r)),
            title: if primary {
                format!("{name} \u{2605}")
            } else {
                name
            },
            app: String::new(),
            thumb: thumbs.then(|| screen_thumb(r, 240, 135)).flatten(),
            icon: None,
        })
        .collect();
    v.extend(windows().into_iter().map(|(h, title, app)| Source {
        kind: Kind::Window(h),
        title,
        app,
        thumb: thumbs.then(|| window_thumb(h, 240, 135)).flatten(),
        icon: thumbs.then(|| window_icon(h)).flatten(),
    }));
    v
}

fn monitor_at(r: (i32, i32, i32, i32)) -> isize {
    let p = windows_sys::Win32::Foundation::POINT {
        x: (r.0 + r.2) / 2,
        y: (r.1 + r.3) / 2,
    };
    // SAFETY: plain query.
    unsafe { MonitorFromPoint(p, MONITOR_DEFAULTTONEAREST) as isize }
}

/// Picker filter: title or app name contains every word of `q` (any case).
pub fn matches(s: &Source, q: &str) -> bool {
    let hay = format!("{} {}", s.title, s.app).to_lowercase();
    q.split_whitespace()
        .all(|w| hay.contains(&w.to_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_words() {
        let s = Source {
            kind: Kind::Window(1),
            title: "Report.docx - Word".into(),
            app: "WINWORD.EXE".into(),
            thumb: None,
            icon: None,
        };
        assert!(matches(&s, "word report"));
        assert!(matches(&s, ""));
        assert!(!matches(&s, "excel"));
    }
}
