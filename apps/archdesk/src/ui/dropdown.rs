//! Custom drop-down list for every select: themed popup drawn with
//! Direct2D (same tokens as the windows), hover/selected states, keyboard
//! (arrows, Home/End, PgUp/PgDn, Enter/Space, Esc, type-ahead), wheel
//! scrolling for long lists, closes on an outside click or when the app
//! loses focus, short fade + slide (instant with reduced motion).
//! [`pick`] runs a local modal loop like `TrackPopupMenu` and returns the id.

use std::cell::Cell;
use std::ptr::null_mut;
use std::rc::Rc;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::host::{self, Ev, Host, MenuItem, Spec, View};
use super::icons::Icon;
use super::layout::{Rect, Scale};
use super::scene::{Align, HitKind, Id, Ui};
use super::theme::{Color, RISE_DY, Theme, dur, ease, gap, icon, radius, size, ts};

const ITEM: Id = 100;
/// Visible rows before the list scrolls.
pub const MAX_ROWS: usize = 10;
const T_FOCUS: u32 = 1;

pub struct DropView {
    pub items: Vec<MenuItem>,
    /// Keyboard cursor.
    pub cursor: usize,
    pub top: usize,
    pub opened: Instant,
    /// Opens upwards (slides from below).
    pub above: bool,
    typed: String,
    typed_at: Instant,
    pub result: Rc<Cell<Option<Option<u32>>>>,
    owner_root: HWND,
}

impl DropView {
    pub fn new(items: Vec<MenuItem>) -> DropView {
        let cursor = items.iter().position(|i| i.checked).unwrap_or(0);
        let now = Instant::now();
        DropView {
            top: cursor.saturating_sub(MAX_ROWS - 1),
            items,
            cursor,
            opened: now,
            above: false,
            typed: String::new(),
            typed_at: now,
            result: Rc::new(Cell::new(None)),
            owner_root: null_mut(),
        }
    }

    fn rows(&self) -> usize {
        self.items.len().min(MAX_ROWS)
    }

    fn finish(&mut self, h: &mut Host, r: Option<u32>) {
        if self.result.get().is_none() {
            self.result.set(Some(r));
        }
        // SAFETY: our window; closed by the host outside this handler.
        unsafe { PostMessageW(h.hwnd, WM_CLOSE, 0, 0) };
    }

    fn move_to(&mut self, i: usize) {
        if self.items.is_empty() {
            return;
        }
        self.cursor = i.min(self.items.len() - 1);
        let rows = self.rows();
        if self.cursor < self.top {
            self.top = self.cursor;
        } else if self.cursor >= self.top + rows {
            self.top = self.cursor + 1 - rows;
        }
    }

    /// Next enabled item in a direction.
    fn step(&self, from: usize, down: bool) -> usize {
        let n = self.items.len();
        let mut i = from;
        for _ in 0..n {
            i = if down {
                (i + 1).min(n - 1)
            } else {
                i.saturating_sub(1)
            };
            if self.items[i].enabled {
                return i;
            }
        }
        from
    }

    /// Popup size (px) for the items.
    pub fn size(&self, ui: &Ui, min_w: i32) -> (i32, i32) {
        let tw = self
            .items
            .iter()
            .map(|i| ui.text_w(&i.text, ts::SMALL))
            .max()
            .unwrap_or(0);
        let w = ui.grid_up(
            tw + 2 * ui.px(gap::CONTROL_X)
                + ui.px(icon::S)
                + ui.px(gap::INLINE)
                + 2 * ui.px(gap::TIGHT),
        );
        let h = self.rows() as i32 * ui.px(size::COMPACT) + 2 * ui.px(gap::TIGHT);
        (w.max(min_w), h)
    }
}

/// Popup background, border and the open animation (fade + short rise from
/// the anchor side); shared by the dropdown and the toolbar panels.
pub(super) fn popup_frame(ui: &mut Ui, opened: Instant, above: bool) {
    let p = ui.th.p;
    let b = ui.bounds();
    ui.fill(b, p.surface, 0);
    ui.stroke(b, p.border, ui.px(radius::SM));
    let t = if ui.motion {
        ease::out((ui.now - opened).as_secs_f32() * 1000.0 / dur::BASE as f32)
    } else {
        1.0
    };
    let dy = ui.s.fx(RISE_DY as f32 / 2.0) * (1.0 - t) * if above { 1.0 } else { -1.0 };
    ui.alpha(t);
    ui.xform(0.0, dy, 1.0, b);
}

impl View for DropView {
    fn build(&mut self, ui: &mut Ui) {
        let p = ui.th.p;
        let b = ui.bounds();
        popup_frame(ui, self.opened, self.above);
        let pad = ui.px(gap::TIGHT);
        let ih = ui.px(size::COMPACT);
        let inner = b.inset(pad);
        ui.clip(inner);
        let rows = self.rows();
        for (row, i) in (self.top..self.items.len()).take(rows).enumerate() {
            let it = &self.items[i];
            let r = Rect::new(inner.x, inner.y + row as i32 * ih, inner.w, ih);
            let id = ITEM + i as Id;
            let hot = ui.hover.map_or(i == self.cursor, |h| h == id);
            if hot && it.enabled {
                ui.fill(r, p.control, ui.px(radius::SM));
            }
            let pad_x = ui.px(gap::CONTROL_X) - pad;
            let isz = ui.px(icon::S);
            let tr = r.pad(pad_x, 0, pad_x + isz + ui.px(gap::INLINE), 0);
            let fg = if !it.enabled {
                p.disabled
            } else if it.checked {
                p.accent
            } else {
                p.text
            };
            let st = if it.checked {
                ts::SMALL_STRONG
            } else {
                ts::SMALL
            };
            ui.text_mid_clip(tr, &it.text, st, fg, Align::Left);
            if it.checked {
                let ir = Rect::new(r.right() - pad_x - isz, r.y, isz, r.h).vcenter(isz);
                ui.icon(ir, Icon::Check, p.accent);
            }
            ui.hit(id, r, HitKind::Button, it.enabled);
        }
        ui.unclip();
        if self.items.len() > rows {
            let content = self.items.len() as i32 * ih;
            ui.scrollbar(inner, content, self.top as i32 * ih);
        }
        ui.unxform();
        ui.unalpha();
    }

    fn animating(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.opened) < Duration::from_millis(u64::from(dur::BASE))
    }

    fn background(&self, th: &Theme) -> Color {
        th.p.surface
    }

    fn event(&mut self, h: &mut Host, ev: Ev) -> bool {
        match ev {
            Ev::Click(id) if id >= ITEM => {
                let i = (id - ITEM) as usize;
                let r = self.items.get(i).filter(|x| x.enabled).map(|x| x.id);
                self.finish(h, r);
            }
            Ev::Key(vk) => {
                let n = self.items.len();
                if n == 0 {
                    self.finish(h, None);
                    return true;
                }
                let rows = self.rows();
                let vk = vk as u16;
                match vk {
                    VK_DOWN => self.move_to(self.step(self.cursor, true)),
                    VK_UP => self.move_to(self.step(self.cursor, false)),
                    VK_HOME => self.move_to(0),
                    VK_END => self.move_to(n - 1),
                    VK_NEXT => self.move_to(self.cursor + rows),
                    VK_PRIOR => self.move_to(self.cursor.saturating_sub(rows)),
                    VK_RETURN | VK_SPACE => {
                        let r = self
                            .items
                            .get(self.cursor)
                            .filter(|x| x.enabled)
                            .map(|x| x.id);
                        self.finish(h, r);
                        return true;
                    }
                    VK_ESCAPE | VK_TAB => {
                        self.finish(h, None);
                        return true;
                    }
                    _ => return false,
                }
                h.hover = None;
                h.invalidate();
            }
            Ev::Char(c) => {
                let now = Instant::now();
                if now.saturating_duration_since(self.typed_at) > Duration::from_secs(1) {
                    self.typed.clear();
                }
                self.typed_at = now;
                self.typed.extend(c.to_lowercase());
                if let Some(i) = self
                    .items
                    .iter()
                    .position(|x| x.enabled && x.text.to_lowercase().starts_with(&self.typed))
                {
                    self.move_to(i);
                    h.hover = None;
                    h.invalidate();
                }
            }
            Ev::Wheel(delta, _) => {
                let max = self.items.len().saturating_sub(self.rows());
                let step = (delta / 120).unsigned_abs() as usize * 3;
                self.top = if delta > 0 {
                    self.top.saturating_sub(step)
                } else {
                    (self.top + step).min(max)
                };
                h.invalidate();
            }
            Ev::Timer(T_FOCUS) => {
                // The app lost the foreground (click into another program).
                // SAFETY: trivial query.
                let fg = test_fg().unwrap_or_else(|| unsafe { GetForegroundWindow() });
                if lost_foreground(fg, self.owner_root, h.hwnd) {
                    self.finish(h, None);
                } else {
                    h.after(T_FOCUS, 100);
                }
            }
            Ev::Close => {
                if self.result.get().is_none() {
                    self.result.set(Some(None));
                }
                return true;
            }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
thread_local! {
    /// Tests: the window that counts as foreground (the test runner's own
    /// console is the real one).
    pub static TEST_FG: std::cell::Cell<HWND> = const { std::cell::Cell::new(null_mut()) };
}

/// The real foreground window, or the test override.
pub fn test_fg_or(fg: HWND) -> HWND {
    test_fg().unwrap_or(fg)
}

fn test_fg() -> Option<HWND> {
    #[cfg(test)]
    {
        let h = TEST_FG.with(std::cell::Cell::get);
        if !h.is_null() {
            return Some(h);
        }
    }
    None
}

/// The app lost the foreground (the list must close): the foreground window
/// is neither the list nor anything in the owner chain of `owner_root`.
/// Comparing against the immediate owner closed the toolbar's lists 100 ms
/// after opening (the toolbar never becomes the foreground window).
pub fn lost_foreground(fg: HWND, owner_root: HWND, popup: HWND) -> bool {
    if fg == popup || fg == owner_root {
        return false;
    }
    // SAFETY: plain query (null-safe).
    let fg_root = unsafe { GetAncestor(fg, GA_ROOTOWNER) };
    fg.is_null() || fg_root != owner_root
}

/// Shows the list under (or above) `anchor` (screen px) and returns the chosen id.
pub fn pick(owner: HWND, anchor: Rect, items: &[MenuItem], s: Scale) -> Option<u32> {
    let items: Vec<MenuItem> = items.iter().filter(|i| i.id != 0).cloned().collect();
    if items.is_empty() {
        return None;
    }
    let mut view = DropView::new(items);
    let result = Rc::clone(&view.result);
    // SAFETY: plain query.
    // The root OWNER: for the session toolbar (an owned, never-activated
    // popup) that is the session window, which keeps the foreground.
    view.owner_root = unsafe { GetAncestor(owner, GA_ROOTOWNER) };
    let tx = super::gfx::text().ok()?;
    let probe = Ui::new(s, host::current_theme(), 0, 0, &tx);
    let (w, h) = view.size(&probe, anchor.w);
    // Below the anchor, or above when the work area ends.
    let gap_px = s.px(gap::TIGHT);
    let r = RECT {
        left: anchor.x,
        top: anchor.y,
        right: anchor.right(),
        bottom: anchor.bottom(),
    };
    let mut mi: MONITORINFO = unsafe { std::mem::zeroed() };
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    // SAFETY: valid rect and struct.
    unsafe { GetMonitorInfoW(MonitorFromRect(&r, MONITOR_DEFAULTTONEAREST), &mut mi) };
    let work = mi.rcWork;
    let mut y = anchor.bottom() + gap_px;
    if y + h > work.bottom && anchor.y - gap_px - h >= work.top {
        y = anchor.y - gap_px - h;
        view.above = true;
    }
    let x = anchor.x.min(work.right - w).max(work.left);
    let spec = Spec {
        class: "ArchDeskDropdown",
        title: "",
        style: WS_POPUP,
        ex: WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        size: (s.dip(w), s.dip(h)),
        owner,
        drop_shadow: true,
        center: false,
    };
    let popup = host::create(&spec, Box::new(view));
    if popup.is_null() {
        return None;
    }
    let pref: i32 = 3; // DWMWCP_ROUNDSMALL (Windows 11)
    // SAFETY: our popup; documented DWM attribute; standard message loop.
    unsafe {
        windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute(
            popup,
            33,
            (&raw const pref).cast(),
            4,
        );
        SetWindowPos(popup, HWND_TOP, x, y, w, h, SWP_NOACTIVATE | SWP_SHOWWINDOW);
    }
    host::with(popup, |hh, _| hh.after(T_FOCUS, 100));
    // SAFETY: local modal loop; keyboard goes to the list, outside clicks close it.
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while result.get().is_none() && IsWindow(popup) != 0 {
            let got = GetMessageW(&mut msg, null_mut(), 0, 0);
            if got <= 0 {
                if got == 0 {
                    PostQuitMessage(msg.wParam as i32);
                }
                break;
            }
            match msg.message {
                WM_KEYDOWN | WM_SYSKEYDOWN => {
                    let vk = msg.wParam as u32;
                    host::with(popup, |hh, v| v.event(hh, Ev::Key(vk)));
                    // Let WM_CHAR follow for type-ahead.
                    TranslateMessage(&msg);
                    continue;
                }
                WM_CHAR => {
                    if let Some(c) = char::from_u32(msg.wParam as u32).filter(|c| !c.is_control()) {
                        host::with(popup, |hh, v| v.event(hh, Ev::Char(c)));
                    }
                    continue;
                }
                WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_NCLBUTTONDOWN
                | WM_NCRBUTTONDOWN
                    if msg.hwnd != popup =>
                {
                    result.set(Some(None));
                    continue;
                }
                WM_MOUSEWHEEL if msg.hwnd != popup => {
                    msg.hwnd = popup;
                }
                _ => {}
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        if IsWindow(popup) != 0 {
            DestroyWindow(popup);
        }
    }
    result.get().flatten()
}

/// Demo popup for snapshots (`hover` row highlighted).
pub fn demo(items: &[(&str, bool)]) -> DropView {
    let items = items
        .iter()
        .enumerate()
        .map(|(i, (t, on))| MenuItem::new(i as u32 + 1, *t).check(*on))
        .collect();
    let mut v = DropView::new(items);
    v.opened = Instant::now() - Duration::from_secs(5);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyboard_cursor_skips_disabled_and_scrolls() {
        let mut items: Vec<MenuItem> = (0..15)
            .map(|i| MenuItem::new(i + 1, format!("item {i}")))
            .collect();
        items[1].enabled = false;
        items[5].checked = true;
        let mut v = DropView::new(items);
        assert_eq!(v.cursor, 5, "starts on the selected item");
        v.move_to(0);
        assert_eq!(v.step(0, true), 2, "skips the disabled row");
        assert_eq!(v.step(2, false), 0);
        v.move_to(14);
        assert_eq!(v.top, 14 + 1 - MAX_ROWS, "keeps the cursor visible");
        v.move_to(0);
        assert_eq!(v.top, 0);
        assert_eq!(v.rows(), MAX_ROWS);
    }
}
