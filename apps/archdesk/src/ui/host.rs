//! Window host for custom-drawn views: builds the view's [`Scene`] on
//! WM_PAINT, paints it double-buffered with Direct2D, routes mouse/keyboard
//! to hit regions, keeps native EDIT children (borderless, themed) over the
//! scene's text fields, handles per-monitor DPI changes, light/dark theme and
//! "reduce animations". Timers run only while the view reports an active
//! animation or a one-shot deadline is pending: an idle window never wakes.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ptr::{null, null_mut};
use std::time::Instant;

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::{
    GetModuleHandleW, GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::{AdjustWindowRectExForDpi, GetDpiForWindow};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::gfx::{self, Surface};
use super::layout::{Rect, Scale};
use super::scene::{HitKind, Id, Prim, Scene, Ui};
use super::theme::{Color, TextStyle, Theme, dur};
use super::wide;

/// EDIT child -> parent: (field id, virtual key) for Tab / Enter / Esc.
pub const WM_APP_EDITKEY: u32 = WM_APP + 40;
pub use super::theme_mgr::WM_APP_RETHEME;
/// Programmatic focus reached an EDIT (wp = field id): EN_SETFOCUS may have
/// been raised while the view was borrowed (focus set from a handler), so
/// the view learns about it from this posted message instead.
const WM_APP_EDITFOCUS: u32 = WM_APP + 42;

const FRAME_TIMER: usize = 1;
const TIP_TIMER: usize = 2;
/// Retries messages that came while the view was busy.
const MISSED_TIMER: usize = 3;
/// Hover delay before a tooltip shows (ms).
const TIP_DELAY: u32 = 400;
const DEADLINE_BASE: usize = 1000;

/// Input routed to a view.
#[derive(Debug, Clone)]
pub enum Ev {
    Click(Id),
    DoubleClick(Id),
    /// (id or None for empty space, screen x, screen y)
    RightClick(Option<Id>, i32, i32),
    EditChanged(Id, String),
    EditFocus(Id, bool),
    /// Key not consumed by an EDIT (Enter/Esc from fields too). Return true if handled.
    Key(u32),
    /// Typed character (type-ahead in lists).
    Char(char),
    /// Mouse wheel (delta, client x).
    Wheel(i32, i32),
    /// Slider drag position (id, client x).
    Drag(Id, i32),
    /// Mouse moved while a non-slider control is pressed (id, x, y).
    DragMove(Id, i32, i32),
    /// Button released after a press on id (x, y), before any Click.
    DragEnd,
    /// Files dropped from Explorer (client x, y).
    DropFiles(Vec<std::path::PathBuf>, i32, i32),
    /// One-shot deadline set with [`Host::after`].
    Timer(u32),
    /// Application message (WM_APP + n).
    App(u32),
    /// Focus moved by the keyboard (scroll it into view).
    Focused(Id),
    /// Close requested (return false to keep the window).
    Close,
    /// The window was minimised.
    Minimized,
    /// Devices were plugged in or removed (WM_DEVICECHANGE; debounce it).
    DevicesChanged,
    /// The window was activated or shown (WM_ACTIVATE / WM_SHOWWINDOW):
    /// refresh state that may have changed elsewhere.
    Activated,
    /// The window is being destroyed.
    Destroy,
}

pub trait View: std::any::Any {
    /// Builds the frame into `ui.scene`.
    fn build(&mut self, ui: &mut Ui);
    /// Returns whether the event was handled.
    fn event(&mut self, h: &mut Host, ev: Ev) -> bool;
    /// An animation is running (keeps the frame timer alive).
    fn animating(&self, _now: Instant) -> bool {
        false
    }
    /// Background behind the scene.
    fn background(&self, th: &Theme) -> Color {
        th.p.window
    }
    /// Minimum client size, DIP.
    fn min_size(&self) -> (i32, i32) {
        (0, 0)
    }
    /// Empty areas drag the window (caption-less dialogs).
    fn draggable(&self) -> bool {
        false
    }
    /// Window title in the current language (re-applied on every paint).
    fn title(&self) -> Option<String> {
        None
    }
    /// Accepts files dragged from Explorer ([Ev::DropFiles]).
    fn accepts_files(&self) -> bool {
        false
    }
}

// ------------------------------------------------------------ preferences

pub use super::theme_mgr::{Prefs, system_dark};

/// Changes the theme preference (see [super::theme_mgr]).
pub fn set_prefs(p: Prefs) {
    super::theme_mgr::set(p);
}

/// System "show animations in Windows" (false = reduce motion).
pub fn system_motion() -> bool {
    let mut on: i32 = 1;
    // SAFETY: SPI_GETCLIENTAREAANIMATION writes a BOOL.
    unsafe {
        SystemParametersInfoW(0x1042, 0, (&raw mut on).cast(), 0);
    }
    on != 0
}

pub fn current_theme() -> Theme {
    super::theme_mgr::current()
}

/// Dark context menus (uxtheme SetPreferredAppMode/FlushMenuThemes, 1903+).
fn menu_theme(dark: bool) {
    let lib = wide("uxtheme.dll");
    // SAFETY: optional undocumented exports looked up by ordinal; absent = no-op.
    unsafe {
        let m = LoadLibraryExW(
            lib.as_ptr(),
            std::ptr::null_mut(),
            LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
        if m.is_null() {
            return;
        }
        if let Some(f) = GetProcAddress(m, 135 as _) {
            let f: unsafe extern "system" fn(i32) -> i32 = std::mem::transmute(f);
            f(if dark { 2 } else { 3 });
        }
        if let Some(f) = GetProcAddress(m, 136 as _) {
            let f: unsafe extern "system" fn() = std::mem::transmute(f);
            f();
        }
    }
}

/// Dark/light non-client area (title bar) matching the theme.
pub fn frame_theme(hwnd: HWND, th: &Theme) {
    super::theme_mgr::frame(hwnd, th);
}

// ------------------------------------------------------------------ menus

#[derive(Clone, Debug)]
pub struct MenuItem {
    pub id: u32,
    pub text: String,
    pub checked: bool,
    pub enabled: bool,
    pub sub: Vec<MenuItem>,
}

impl MenuItem {
    pub fn new(id: u32, text: impl Into<String>) -> MenuItem {
        MenuItem {
            id,
            text: text.into(),
            checked: false,
            enabled: true,
            sub: Vec::new(),
        }
    }
    pub fn check(mut self, on: bool) -> MenuItem {
        self.checked = on;
        self
    }
    pub fn enable(mut self, on: bool) -> MenuItem {
        self.enabled = on;
        self
    }
    pub fn sep() -> MenuItem {
        MenuItem::new(0, "")
    }
    /// A submenu (flattened by [`flatten_menu`] for the themed list).
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn submenu(text: impl Into<String>, sub: Vec<MenuItem>) -> MenuItem {
        MenuItem {
            sub,
            ..MenuItem::new(0, text)
        }
    }
}

fn build_menu(items: &[MenuItem]) -> HMENU {
    // SAFETY: a new popup menu filled with live strings.
    unsafe {
        let m = CreatePopupMenu();
        for it in items {
            if it.id == 0 && it.sub.is_empty() {
                AppendMenuW(m, MF_SEPARATOR, 0, null());
                continue;
            }
            let w = wide(&it.text);
            let mut f = MF_STRING;
            if it.checked {
                f |= MF_CHECKED;
            }
            if !it.enabled {
                f |= MF_GRAYED;
            }
            if it.sub.is_empty() {
                AppendMenuW(m, f, it.id as usize, w.as_ptr());
            } else {
                AppendMenuW(m, f | MF_POPUP, build_menu(&it.sub) as usize, w.as_ptr());
            }
        }
        m
    }
}

/// One flat list for the themed popup: a submenu turns into a disabled
/// caption (unique id above any real one) followed by its items.
pub fn flatten_menu(items: &[MenuItem]) -> Vec<MenuItem> {
    let mut out = Vec::new();
    for (n, it) in items.iter().enumerate() {
        if it.sub.is_empty() {
            out.push(it.clone());
        } else {
            out.push(MenuItem::new(0xFFFF_0000 + n as u32, it.text.clone()).enable(false));
            for s in flatten_menu(&it.sub) {
                out.push(MenuItem {
                    text: format!("    {}", s.text),
                    ..s
                });
            }
        }
    }
    out
}

/// Tray icon menu: our themed list at the cursor (opens above the taskbar).
/// `owner` is the (hidden) tray window; it takes the foreground first so
/// a click elsewhere closes the list.
pub fn tray_menu(owner: HWND, items: &[MenuItem]) -> Option<u32> {
    let mut p = POINT { x: 0, y: 0 };
    // SAFETY: plain calls on our window.
    let dpi = unsafe {
        GetCursorPos(&mut p);
        SetForegroundWindow(owner);
        windows_sys::Win32::UI::HiDpi::GetDpiForSystem()
    };
    super::dropdown::pick(
        owner,
        Rect::new(p.x, p.y, 1, 0),
        items,
        Scale::new(dpi.max(96)),
    )
}

/// Shows a context/dropdown menu at a screen point; returns the chosen id.
pub fn popup_menu(owner: HWND, items: &[MenuItem], x: i32, y: i32) -> Option<u32> {
    if !owner.is_null() {
        // Our themed list (same look as every dropdown), at the cursor;
        // submenus become a caption followed by their (indented) items.
        // SAFETY: plain query.
        let dpi = unsafe { GetDpiForWindow(owner) }.max(96);
        let flat = flatten_menu(items);
        return super::dropdown::pick(owner, Rect::new(x, y, 1, 0), &flat, Scale::new(dpi));
    }
    menu_theme(current_theme().dark);
    let m = build_menu(items);
    // A native menu closes at once unless its owner is the foreground
    // window: use the root owner (the session window for the toolbar).
    // SAFETY: our menu; TPM_RETURNCMD returns the id without posting.
    let r = unsafe {
        let root = GetAncestor(owner, GA_ROOTOWNER);
        let owner = if root.is_null() { owner } else { root };
        SetForegroundWindow(owner);
        let r = TrackPopupMenu(
            m,
            TPM_RETURNCMD | TPM_LEFTALIGN | TPM_TOPALIGN | TPM_RIGHTBUTTON,
            x,
            y,
            0,
            owner,
            null(),
        );
        PostMessageW(owner, WM_NULL, 0, 0);
        DestroyMenu(m);
        r
    };
    (r > 0).then_some(r as u32)
}

// ------------------------------------------------------------------- host

struct EditCtl {
    hwnd: HWND,
    font: HFONT,
    key: (bool, u16, u32),
    text_h: i32,
    fg: u32,
    bg: u32,
    /// Last applied geometry / state (only changes touch the control).
    placed: Option<(i32, i32, i32, i32, bool, bool)>,
    cue: String,
}

/// Per-window state available to view callbacks.
pub struct Host {
    pub hwnd: HWND,
    pub s: Scale,
    pub th: Theme,
    pub motion: bool,
    pub hover: Option<Id>,
    pub pressed: Option<Id>,
    pub focus: Option<Id>,
    pub ring: bool,
    pub edit_focus: Option<Id>,
    pub scene: Scene,
    edits: HashMap<Id, EditCtl>,
    brushes: HashMap<u32, HBRUSH>,
    frame_timer: bool,
    tracking: bool,
    dirty: bool,
    tip_on: bool,
    /// Hit under the mouse, enabled or not (tooltip target).
    tip_hover: Option<Id>,
    /// When the current tooltip appeared (fade-in).
    tip_since: Instant,
    pending_focus: Option<Id>,
    /// Previous frame shown over the new one while a theme cross-fade runs.
    fade: Option<(Surface, Instant)>,
}

impl Host {
    fn new(hwnd: HWND) -> Host {
        // SAFETY: plain query.
        let dpi = unsafe { GetDpiForWindow(hwnd) };
        Host {
            hwnd,
            s: Scale::new(if dpi == 0 { 96 } else { dpi }),
            th: current_theme(),
            motion: system_motion(),
            hover: None,
            pressed: None,
            focus: None,
            ring: false,
            edit_focus: None,
            scene: Scene::default(),
            edits: HashMap::new(),
            brushes: HashMap::new(),
            frame_timer: false,
            tracking: false,
            dirty: true,
            tip_on: false,
            tip_hover: None,
            tip_since: Instant::now(),
            pending_focus: None,
            fade: None,
        }
    }

    #[cfg(test)]
    pub fn frame_timer_running(&self) -> bool {
        self.frame_timer
    }

    /// Requests a repaint.
    pub fn invalidate(&mut self) {
        self.dirty = true;
        // SAFETY: our window.
        unsafe { InvalidateRect(self.hwnd, null(), 0) };
    }

    /// Makes sure the frame timer runs (call when an animation starts).
    pub fn animate(&mut self) {
        self.invalidate();
        if self.motion && !self.frame_timer {
            self.frame_timer = true;
            // SAFETY: our window.
            unsafe { SetTimer(self.hwnd, FRAME_TIMER, dur::FRAME, None) };
        }
    }

    /// One-shot [`Ev::Timer`] after `ms`.
    pub fn after(&mut self, token: u32, ms: u32) {
        after_hwnd(self.hwnd, token, ms);
    }

    /// Replaces a field's text (the view updates its own model first).
    pub fn set_text(&mut self, id: Id, s: &str) {
        if let Some(e) = self.edits.get(&id) {
            super::set_text(e.hwnd, s);
            let n = s.encode_utf16().count();
            // SAFETY: valid EDIT; caret to the end.
            unsafe { SendMessageW(e.hwnd, EM_SETSEL, n, n as LPARAM) };
        }
    }

    /// Moves keyboard focus to a field (EDIT) or a control.
    pub fn focus_id(&mut self, id: Id) {
        self.focus = Some(id);
        self.pending_focus = None;
        if let Some(e) = self.edits.get(&id) {
            // SAFETY: valid EDIT; posting to our own window.
            unsafe {
                SetFocus(e.hwnd);
                SendMessageW(e.hwnd, EM_SETSEL, 0, -1);
                PostMessageW(self.hwnd, WM_APP_EDITFOCUS, id as WPARAM, 0);
            }
        } else if self.scene.hit(id).is_some_and(|h| h.kind == HitKind::Field)
            || !self.scene.hits.iter().any(|h| h.id == id)
        {
            // The EDIT appears with the next paint: focus it then.
            self.pending_focus = Some(id);
        } else {
            // SAFETY: our window.
            unsafe { SetFocus(self.hwnd) };
        }
        self.invalidate();
    }

    /// The keyboard focus is in the EDIT of field `id` right now.
    pub fn edit_focused(&self, id: Id) -> bool {
        // SAFETY: plain query.
        let f = unsafe { GetFocus() };
        !f.is_null() && self.edits.get(&id).is_some_and(|e| e.hwnd == f)
    }

    /// Screen rectangle of a hit region (for anchoring menus).
    pub fn screen_rect(&self, id: Id) -> Option<Rect> {
        let h = self.scene.hit(id)?;
        let mut p = POINT { x: h.r.x, y: h.r.y };
        // SAFETY: our window.
        unsafe { ClientToScreen(self.hwnd, &mut p) };
        Some(Rect::new(p.x, p.y, h.r.w, h.r.h))
    }

    /// Custom drop-down list anchored below a control.
    pub fn menu_below(&self, id: Id, items: &[MenuItem]) -> Option<u32> {
        let r = self.screen_rect(id)?;
        super::dropdown::pick(self.hwnd, r, items, self.s)
    }

    pub fn client_size(&self) -> (i32, i32) {
        let mut r: RECT = unsafe { std::mem::zeroed() };
        // SAFETY: our window.
        unsafe { GetClientRect(self.hwnd, &mut r) };
        (r.right - r.left, r.bottom - r.top)
    }

    fn brush(&mut self, c: u32) -> HBRUSH {
        *self
            .brushes
            // SAFETY: a solid brush, freed with the host.
            .entry(c)
            .or_insert_with(|| unsafe { CreateSolidBrush(c) })
    }

    fn gdi_font(&self, st: TextStyle) -> (HFONT, i32) {
        let fam = gfx::text()
            .map(|t| t.family(st.mono).to_owned())
            .unwrap_or_else(|_| "Segoe UI".into());
        let face = wide(&fam);
        let px = self.s.fx(st.size).round() as i32;
        // SAFETY: valid face name; measuring with a temporary screen DC.
        unsafe {
            let f = CreateFontW(
                -px,
                0,
                0,
                0,
                i32::from(st.weight),
                0,
                0,
                0,
                u32::from(DEFAULT_CHARSET),
                0,
                0,
                u32::from(CLEARTYPE_QUALITY),
                0,
                face.as_ptr(),
            );
            let dc = GetDC(null_mut());
            let old = SelectObject(dc, f);
            let mut tm: TEXTMETRICW = std::mem::zeroed();
            GetTextMetricsW(dc, &mut tm);
            SelectObject(dc, old);
            ReleaseDC(null_mut(), dc);
            (f, tm.tmHeight)
        }
    }

    /// Creates/positions/shows EDIT children for the scene's fields.
    fn sync_edits(&mut self) {
        let mut seen = Vec::new();
        let fields: Vec<_> = self
            .scene
            .prims
            .iter()
            .filter_map(|p| match p {
                Prim::Field {
                    id,
                    r,
                    value,
                    placeholder,
                    st,
                    c,
                    bg,
                    password,
                    enabled,
                    multi,
                    ..
                } => Some((
                    *id,
                    *r,
                    (value.clone(), placeholder.clone()),
                    *st,
                    (*c, *bg),
                    (*password, *multi),
                    *enabled,
                )),
                _ => None,
            })
            .collect();
        for (id, r, (value, placeholder), st, (fg, bg), (password, multi), enabled) in fields {
            seen.push(id);
            let key = (st.mono, st.weight, self.s.fx(st.size).to_bits());
            if !self.edits.contains_key(&id) {
                let class = wide("EDIT");
                let text = wide(&value);
                let mut style = WS_CHILD | (ES_LEFT as u32);
                style |= if multi {
                    (ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN) as u32
                } else {
                    ES_AUTOHSCROLL as u32
                };
                if password {
                    style |= ES_PASSWORD as u32;
                }
                // SAFETY: child of our window; the subclass proc lives forever.
                let h = unsafe {
                    let h = CreateWindowExW(
                        0,
                        class.as_ptr(),
                        text.as_ptr(),
                        style,
                        0,
                        0,
                        0,
                        0,
                        self.hwnd,
                        id as usize as HMENU,
                        GetModuleHandleW(null()),
                        null(),
                    );
                    SetWindowSubclass(h, Some(edit_sub), id as usize, 0);
                    let cue = wide(&placeholder);
                    SendMessageW(h, EM_SETCUEBANNER, 1, cue.as_ptr() as LPARAM);
                    SendMessageW(
                        h,
                        EM_SETMARGINS,
                        (EC_LEFTMARGIN | EC_RIGHTMARGIN) as usize,
                        0,
                    );
                    h
                };
                self.edits.insert(
                    id,
                    EditCtl {
                        hwnd: h,
                        font: null_mut(),
                        key: (false, 0, 0),
                        text_h: 0,
                        fg: 0,
                        bg: 0,
                        placed: None,
                        cue: placeholder.clone(),
                    },
                );
            }
            if self.edits[&id].key != key {
                let (f, th) = self.gdi_font(st);
                let e = self.edits.get_mut(&id).expect("edit");
                // SAFETY: valid EDIT and font; the old font is freed after the switch.
                unsafe {
                    SendMessageW(e.hwnd, WM_SETFONT, f as usize, 0);
                    if !e.font.is_null() {
                        DeleteObject(e.font);
                    }
                }
                e.font = f;
                e.key = key;
                e.text_h = th;
            }
            let full = !self.scene.hide_edits
                && self
                    .scene
                    .hit(id)
                    .is_some_and(|h| h.vis.contains_rect(&h.r) && !h.vis.is_empty());
            let e = self.edits.get_mut(&id).expect("edit");
            let colors = (fg.colorref(), bg.colorref());
            let recolor = (e.fg, e.bg) != colors;
            (e.fg, e.bg) = colors;
            let h = if multi {
                r.h.max(1)
            } else {
                e.text_h.min(r.h.max(1))
            };
            let y = r.y + (r.h - h) / 2;
            let want = (r.x, y, r.w.max(1), h, full, enabled);
            // Touch the control only when something changed: no flicker, the
            // caret and selection stay where they are.
            // SAFETY: valid EDIT; live string for the cue banner.
            unsafe {
                if e.placed != Some(want) {
                    SetWindowPos(
                        e.hwnd,
                        null_mut(),
                        r.x,
                        y,
                        r.w.max(1),
                        h,
                        SWP_NOZORDER
                            | SWP_NOACTIVATE
                            | if full { SWP_SHOWWINDOW } else { SWP_HIDEWINDOW },
                    );
                    if e.placed.map(|p| p.5) != Some(enabled) {
                        windows_sys::Win32::UI::Input::KeyboardAndMouse::EnableWindow(
                            e.hwnd,
                            i32::from(enabled),
                        );
                    }
                    e.placed = Some(want);
                }
                if e.cue != placeholder {
                    let cue = wide(&placeholder);
                    SendMessageW(e.hwnd, EM_SETCUEBANNER, 1, cue.as_ptr() as LPARAM);
                    e.cue = placeholder.clone();
                    InvalidateRect(e.hwnd, null(), 1);
                } else if recolor {
                    InvalidateRect(e.hwnd, null(), 1);
                }
            }
            if full {
                for p in &mut self.scene.prims {
                    if let Prim::Field { id: fid, live, .. } = p
                        && *fid == id
                    {
                        *live = true;
                    }
                }
            }
        }
        for (id, e) in &mut self.edits {
            if !seen.contains(id) && e.placed.is_some_and(|p| p.4) {
                // SAFETY: valid EDIT; a hidden EDIT must not keep the keyboard focus.
                unsafe {
                    if GetFocus() == e.hwnd {
                        SetFocus(self.hwnd);
                    }
                    ShowWindow(e.hwnd, SW_HIDE);
                }
                e.placed = None;
            }
        }
        if let Some(id) = self.pending_focus
            && let Some(e) = self.edits.get(&id)
        {
            self.pending_focus = None;
            // SAFETY: valid EDIT; posting to our own window.
            unsafe {
                SetFocus(e.hwnd);
                SendMessageW(e.hwnd, EM_SETSEL, 0, -1);
                PostMessageW(self.hwnd, WM_APP_EDITFOCUS, id as WPARAM, 0);
            }
        }
    }

    fn field_of(&self, edit: HWND) -> Option<Id> {
        self.edits
            .iter()
            .find(|(_, e)| e.hwnd == edit)
            .map(|(id, _)| *id)
    }

    fn colors_of(&self, edit: HWND) -> Option<(u32, u32)> {
        self.edits
            .values()
            .find(|e| e.hwnd == edit)
            .map(|e| (e.fg, e.bg))
    }

    /// Theme / accent / language changed: repaint everything (cross-fade).
    fn retheme(&mut self, last: Option<&Surface>) {
        let th = current_theme();
        self.motion = system_motion();
        if th != self.th
            && self.motion
            && let Some(prev) = last
        {
            let mut copy = Surface::new();
            if copy.ensure(prev.w, prev.h) {
                // SAFETY: two live memory DCs of the same size.
                unsafe { BitBlt(copy.dc, 0, 0, prev.w, prev.h, prev.dc, 0, 0, SRCCOPY) };
                self.fade = Some((copy, Instant::now()));
            }
        }
        self.th = th;
        frame_theme(self.hwnd, &self.th);
        self.animate();
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        // SAFETY: our GDI objects.
        unsafe {
            for b in self.brushes.values() {
                DeleteObject(*b);
            }
            for e in self.edits.values() {
                if !e.font.is_null() {
                    DeleteObject(e.font);
                }
            }
        }
    }
}

unsafe extern "system" fn edit_sub(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    _data: usize,
) -> LRESULT {
    let vk = wp as u32;
    let special =
        vk == u32::from(VK_TAB) || vk == u32::from(VK_RETURN) || vk == u32::from(VK_ESCAPE);
    // Shift+Enter: a new line in multi-line inputs (default processing).
    let shift_enter = vk == u32::from(VK_RETURN)
        // SAFETY: trivial query.
        && unsafe { GetKeyState(i32::from(VK_SHIFT)) } < 0;
    match msg {
        WM_KEYDOWN if special && !shift_enter => {
            // SAFETY: notifying our parent.
            unsafe { PostMessageW(GetParent(hwnd), WM_APP_EDITKEY, id, vk as LPARAM) };
            0
        }
        // Swallow the matching characters (no beep).
        WM_CHAR if wp == 9 || (wp == 13 && !shift_enter) || wp == 27 => 0,
        WM_GETDLGCODE => {
            // SAFETY: default processing, plus "wants all keys".
            unsafe { DefSubclassProc(hwnd, msg, wp, lp) | DLGC_WANTALLKEYS as LRESULT }
        }
        // SAFETY: default processing.
        _ => unsafe { DefSubclassProc(hwnd, msg, wp, lp) },
    }
}

// ------------------------------------------------------------ window glue

struct Inner {
    host: Host,
    view: Box<dyn View>,
}

struct WinState {
    inner: RefCell<Inner>,
    surf: RefCell<Surface>,
    /// Application messages (and WM_CLOSE) that came while a handler ran a
    /// modal loop: delivered as soon as it is done.
    missed: RefCell<Vec<u32>>,
}

/// Messages routed to the view as [`Ev::App`].
fn is_app(msg: u32) -> bool {
    (WM_APP..WM_APP + 0x3000).contains(&msg)
        && msg != WM_APP_EDITKEY
        && msg != WM_APP_EDITFOCUS
        && msg != WM_APP_RETHEME
}

fn state(hwnd: HWND) -> Option<&'static WinState> {
    // SAFETY: GWLP_USERDATA holds our boxed state between NCCREATE and NCDESTROY.
    let p = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const WinState;
    // SAFETY: as above; the box outlives every message of the window.
    (!p.is_null()).then(|| unsafe { &*p })
}

/// Builds and paints the view into the window's surface.
fn render(inner: &mut Inner, surf: &mut Surface) {
    let (w, h) = inner.host.client_size();
    let Ok(tx) = gfx::text() else { return };
    let host = &mut inner.host;
    let mut ui = Ui::new(host.s, host.th, w, h, &tx);
    ui.hover = host.hover;
    ui.pressed = host.pressed;
    ui.focus = host.focus;
    ui.ring = host.ring;
    ui.motion = host.motion;
    inner.view.build(&mut ui);
    // Tooltip: hovered control after the delay, or the keyboard-focused one.
    let target = if host.tip_on {
        host.tip_hover
    } else if host.ring {
        host.focus
    } else {
        None
    };
    let mut tip_fading = false;
    if let Some(h) = target.and_then(|id| ui.scene.hit(id)).cloned()
        && let Some(t) = &h.tip
    {
        let k = if host.motion {
            (host.tip_since.elapsed().as_secs_f32() * 1000.0 / dur::FAST as f32).min(1.0)
        } else {
            1.0
        };
        tip_fading = k < 1.0;
        ui.alpha(k);
        tooltip(&mut ui, h.r, t);
        ui.unalpha();
    }
    host.scene = ui.scene;
    host.sync_edits();
    let bg = inner.view.background(&host.th);
    if let Err(e) = gfx::paint(surf, &host.scene, host.s, bg, false) {
        tracing::warn!(error = %e, "paint");
    }
    host.dirty = false;
    let now = Instant::now();
    // Theme cross-fade: the previous frame fades out over the new one.
    let fading = match &host.fade {
        Some((old, t0)) if old.w == surf.w && old.h == surf.h => {
            let k = (now - *t0).as_secs_f32() * 1000.0 / dur::BASE as f32;
            if k < 1.0 {
                let bf = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: ((1.0 - k) * 255.0) as u8,
                    AlphaFormat: 0,
                };
                // SAFETY: two live memory DCs of the same size.
                unsafe {
                    GdiAlphaBlend(
                        surf.dc, 0, 0, surf.w, surf.h, old.dc, 0, 0, old.w, old.h, bf,
                    )
                };
                true
            } else {
                false
            }
        }
        _ => false,
    };
    if !fading {
        host.fade = None;
    }
    if let Some(t) = inner.view.title()
        && super::get_text(host.hwnd) != t
    {
        super::set_text(host.hwnd, &t);
    }
    let anim = fading || tip_fading || (host.motion && inner.view.animating(now));
    if anim && !host.frame_timer {
        host.frame_timer = true;
        // SAFETY: our window.
        unsafe { SetTimer(host.hwnd, FRAME_TIMER, dur::FRAME, None) };
    } else if !anim && host.frame_timer {
        host.frame_timer = false;
        // SAFETY: our window.
        unsafe { KillTimer(host.hwnd, FRAME_TIMER) };
    }
}

/// Tooltip bubble under (or above) a control, inside the window.
fn tooltip(ui: &mut Ui, r: Rect, text: &str) {
    use super::scene::Align;
    use super::theme::{gap, radius, size, ts};
    let p = ui.th.p;
    let pad = ui.px(gap::CONTROL_X);
    let max_w = ui.px(size::TOOLTIP_MAX).min(ui.w);
    let one = ui.text_w(text, ts::SMALL) + 2 * pad;
    let w = ui.grid_up(one).min(max_w);
    let th = ui.text_h(text, ts::SMALL, w - 2 * pad);
    let h = th + 2 * ui.px(super::theme::sp::S8);
    let g = ui.px(gap::TIGHT);
    let x = (r.cx() - w / 2).clamp(0, (ui.w - w).max(0));
    let y = if r.bottom() + g + h <= ui.h {
        r.bottom() + g
    } else {
        (r.y - g - h).max(0)
    };
    let tr = Rect::new(x, y, w, h);
    // Themed: dark bubble in the dark theme, light card in the light one.
    let (bg, border, fg) = if ui.th.dark {
        (p.hud_tip, p.hud_border, p.hud_text)
    } else {
        (p.surface, p.border, p.text2)
    };
    let rad = ui.px(radius::SM);
    ui.shadow(
        tr,
        rad,
        ui.px(super::theme::sp::S4),
        ui.s.hair(),
        p.shadow.alpha(0.5),
    );
    ui.fill(tr, bg, rad);
    ui.stroke(tr, border, rad);
    let text_r = tr.pad(pad, 0, pad, 0).vcenter(th);
    if th > ui.line(ts::SMALL) {
        ui.text_wrap(text_r, text, ts::SMALL, fg);
    } else {
        ui.text_clip(text_r, text, ts::SMALL, fg, Align::Center);
    }
}

fn blit(hwnd: HWND, surf: &Surface) {
    // SAFETY: BeginPaint/EndPaint pair on our window.
    unsafe {
        let mut ps: PAINTSTRUCT = std::mem::zeroed();
        let dc = BeginPaint(hwnd, &mut ps);
        if surf.w > 0 {
            BitBlt(dc, 0, 0, surf.w, surf.h, surf.dc, 0, 0, SRCCOPY);
        }
        EndPaint(hwnd, &ps);
    }
}

fn lparam_xy(lp: LPARAM) -> (i32, i32) {
    (
        i32::from((lp & 0xffff) as u16 as i16),
        i32::from(((lp >> 16) & 0xffff) as u16 as i16),
    )
}

/// [`Host::after`] for a host window without its view at hand (the deadline
/// arrives as `Ev::Timer(token)`; it fires again while the view is busy).
pub(crate) fn after_hwnd(hwnd: HWND, token: u32, ms: u32) {
    // SAFETY: a host window of this thread.
    unsafe { SetTimer(hwnd, DEADLINE_BASE + token as usize, ms.max(1), None) };
}

fn dispatch(inner: &mut Inner, ev: Ev) -> bool {
    let Inner { host, view } = inner;
    view.event(host, ev)
}

fn move_focus(inner: &mut Inner, back: bool) {
    let order = inner.host.scene.focus_order();
    if order.is_empty() {
        return;
    }
    let cur = inner
        .host
        .focus
        .and_then(|f| order.iter().position(|x| *x == f));
    let n = order.len();
    let next = match (cur, back) {
        (None, false) => 0,
        (None, true) => n - 1,
        (Some(i), false) => (i + 1) % n,
        (Some(i), true) => (i + n - 1) % n,
    };
    let id = order[next];
    inner.host.ring = true;
    inner.host.tip_on = false;
    inner.host.tip_since = Instant::now();
    inner.host.focus_id(id);
    dispatch(inner, Ev::Focused(id));
}

fn activate(inner: &mut Inner, id: Id) {
    let enabled = inner.host.scene.hit(id).is_some_and(|h| h.enabled);
    if enabled {
        dispatch(inner, Ev::Click(id));
    }
}

fn shift_down() -> bool {
    // SAFETY: trivial query.
    unsafe { GetKeyState(i32::from(VK_SHIFT)) < 0 }
}

extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_NCCREATE {
        // SAFETY: lParam is the CREATESTRUCTW with our boxed state.
        unsafe {
            let cs = &*(lp as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            // Give the host its window before any sizing message arrives.
            if let Some(st) = state(hwnd)
                && let Ok(mut inner) = st.inner.try_borrow_mut()
            {
                inner.host = Host::new(hwnd);
            }
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
    }
    let Some(st) = state(hwnd) else {
        // SAFETY: default processing.
        return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    };
    if msg == WM_NCDESTROY {
        super::theme_mgr::unregister(hwnd);
        // Destroyed with its owner while one of its handlers runs a modal
        // loop: that handler still uses the state, so it is never freed.
        let busy = st.inner.try_borrow_mut().is_err() || st.surf.try_borrow_mut().is_err();
        // SAFETY: reclaim the box leaked at creation, unless it is in use.
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            if !busy {
                drop(Box::from_raw(std::ptr::from_ref(st).cast_mut()));
            }
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
    }
    if msg == WM_PAINT {
        if let (Ok(mut inner), Ok(mut surf)) = (st.inner.try_borrow_mut(), st.surf.try_borrow_mut())
        {
            render(&mut inner, &mut surf);
            blit(hwnd, &surf);
        } else if let Ok(surf) = st.surf.try_borrow() {
            blit(hwnd, &surf);
        } else {
            // SAFETY: validate to stop WM_PAINT repeating.
            unsafe { ValidateRect(hwnd, null()) };
        }
        return 0;
    }
    if msg == WM_ERASEBKGND {
        return 1;
    }
    // A second launch handing over to the main window (works while a modal
    // dialog of the window holds the view).
    if msg == WM_COPYDATA
        && let Some(r) = super::instance::on_copydata(hwnd, lp)
    {
        return r;
    }
    // Everything else needs the state; re-entrant messages (sent while a
    // handler runs a modal loop) fall back to default processing.
    let Ok(mut guard) = st.inner.try_borrow_mut() else {
        // Not lost: application messages wait, and the default WM_CLOSE would
        // destroy the window under the handler that is still running.
        if is_app(msg) || msg == WM_CLOSE {
            let mut m = st.missed.borrow_mut();
            if !m.contains(&msg) {
                m.push(msg);
            }
            // SAFETY: our window.
            unsafe { SetTimer(hwnd, MISSED_TIMER, 50, None) };
            return 0;
        }
        // SAFETY: default processing.
        return unsafe { DefWindowProcW(hwnd, msg, wp, lp) };
    };
    let inner = &mut *guard;
    match msg {
        WM_MOUSEMOVE => {
            let (x, y) = lparam_xy(lp);
            let hov = inner
                .host
                .scene
                .hit_at(x, y)
                .filter(|h| h.enabled)
                .map(|h| h.id);
            // Tooltips also explain disabled controls.
            let tip_hov = inner.host.scene.hit_at(x, y).map(|h| h.id);
            if hov != inner.host.hover || tip_hov != inner.host.tip_hover {
                inner.host.hover = hov;
                inner.host.tip_hover = tip_hov;
                inner.host.tip_on = false;
                let tip = tip_hov
                    .and_then(|id| inner.host.scene.hit(id))
                    .is_some_and(|h| h.tip.is_some());
                // SAFETY: our window.
                unsafe {
                    if tip {
                        SetTimer(hwnd, TIP_TIMER, TIP_DELAY, None);
                    } else {
                        KillTimer(hwnd, TIP_TIMER);
                    }
                }
                inner.host.invalidate();
            }
            if !inner.host.tracking {
                inner.host.tracking = true;
                let mut t = TRACKMOUSEEVENT {
                    cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                    dwFlags: TME_LEAVE,
                    hwndTrack: hwnd,
                    dwHoverTime: 0,
                };
                // SAFETY: valid struct.
                unsafe { TrackMouseEvent(&mut t) };
            }
            if let Some(p) = inner.host.pressed {
                if inner
                    .host
                    .scene
                    .hit(p)
                    .is_some_and(|h| h.kind == HitKind::Slider)
                {
                    dispatch(inner, Ev::Drag(p, x));
                } else {
                    dispatch(inner, Ev::DragMove(p, x, y));
                }
            }
            0
        }
        WM_MOUSELEAVE => {
            inner.host.tracking = false;
            inner.host.tip_on = false;
            inner.host.tip_hover = None;
            if inner.host.hover.take().is_some() {
                inner.host.invalidate();
            }
            0
        }
        WM_LBUTTONDOWN | WM_LBUTTONDBLCLK => {
            let (x, y) = lparam_xy(lp);
            let hit = inner.host.scene.hit_at(x, y).cloned();
            inner.host.ring = false;
            inner.host.tip_on = false;
            match hit {
                Some(h) if h.enabled => {
                    if msg == WM_LBUTTONDBLCLK && h.kind == HitKind::Area {
                        dispatch(inner, Ev::DoubleClick(h.id));
                        return 0;
                    }
                    inner.host.pressed = Some(h.id);
                    inner.host.hover = Some(h.id);
                    // SAFETY: our window.
                    unsafe { SetCapture(hwnd) };
                    if h.kind == HitKind::Field {
                        inner.host.focus_id(h.id);
                    } else {
                        inner.host.focus = Some(h.id);
                        // SAFETY: our window.
                        unsafe { SetFocus(hwnd) };
                    }
                    if h.kind == HitKind::Slider {
                        dispatch(inner, Ev::Drag(h.id, x));
                    }
                }
                _ => {
                    inner.host.focus = None;
                    // SAFETY: our window.
                    unsafe { SetFocus(hwnd) };
                }
            }
            inner.host.invalidate();
            0
        }
        WM_LBUTTONUP => {
            let (x, y) = lparam_xy(lp);
            // SAFETY: trivial.
            unsafe { ReleaseCapture() };
            if let Some(p) = inner.host.pressed.take() {
                let over = inner.host.scene.hit_at(x, y).map(|h| h.id) == Some(p);
                let kind = inner.host.scene.hit(p).map(|h| h.kind);
                inner.host.invalidate();
                // A drag that ended returns true: no click then.
                if dispatch(inner, Ev::DragEnd) {
                    return 0;
                }
                if over && kind != Some(HitKind::Field) && kind != Some(HitKind::Slider) {
                    activate(inner, p);
                }
            }
            0
        }
        WM_RBUTTONUP => {
            let (x, y) = lparam_xy(lp);
            let id = inner
                .host
                .scene
                .hit_at(x, y)
                .filter(|h| h.enabled)
                .map(|h| h.id);
            let mut p = POINT { x, y };
            // SAFETY: our window.
            unsafe { ClientToScreen(hwnd, &mut p) };
            dispatch(inner, Ev::RightClick(id, p.x, p.y));
            0
        }
        WM_MOUSEWHEEL => {
            let delta = i32::from(((wp >> 16) & 0xffff) as u16 as i16);
            let (sx, sy) = lparam_xy(lp);
            let mut p = POINT { x: sx, y: sy };
            // SAFETY: our window.
            unsafe { ScreenToClient(hwnd, &mut p) };
            dispatch(inner, Ev::Wheel(delta, p.x));
            0
        }
        WM_XBUTTONUP => {
            // Mouse back / forward buttons arrive as the browser keys.
            let vk = if (wp >> 16) & 0xffff == 1 {
                VK_BROWSER_BACK
            } else {
                VK_BROWSER_FORWARD
            };
            dispatch(inner, Ev::Key(u32::from(vk)));
            1
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = wp as u32;
            if dispatch(inner, Ev::Key(vk)) {
                return 0;
            }
            if vk == u32::from(VK_TAB) {
                move_focus(inner, shift_down());
                return 0;
            }
            if (vk == u32::from(VK_SPACE) || vk == u32::from(VK_RETURN))
                && let Some(f) = inner.host.focus
            {
                activate(inner, f);
                return 0;
            }
            drop(guard);
            // SAFETY: default processing.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_DROPFILES => {
            let h = wp as windows_sys::Win32::UI::Shell::HDROP;
            let mut paths = Vec::new();
            let mut pt = POINT { x: 0, y: 0 };
            // SAFETY: a valid HDROP until DragFinish.
            unsafe {
                use windows_sys::Win32::UI::Shell::{DragFinish, DragQueryFileW, DragQueryPoint};
                DragQueryPoint(h, &mut pt);
                let n = DragQueryFileW(h, u32::MAX, null_mut(), 0);
                for i in 0..n {
                    let len = DragQueryFileW(h, i, null_mut(), 0);
                    let mut buf = vec![0u16; len as usize + 1];
                    DragQueryFileW(h, i, buf.as_mut_ptr(), buf.len() as u32);
                    paths.push(std::path::PathBuf::from(String::from_utf16_lossy(
                        &buf[..len as usize],
                    )));
                }
                DragFinish(h);
            }
            dispatch(inner, Ev::DropFiles(paths, pt.x, pt.y));
            0
        }
        WM_CHAR => {
            if let Some(c) = char::from_u32(wp as u32).filter(|c| !c.is_control()) {
                dispatch(inner, Ev::Char(c));
            }
            0
        }
        WM_APP_EDITFOCUS => {
            let id = wp as Id;
            if inner.host.edit_focused(id) && inner.host.edit_focus != Some(id) {
                inner.host.edit_focus = Some(id);
                inner.host.focus = Some(id);
                dispatch(inner, Ev::EditFocus(id, true));
                inner.host.invalidate();
            }
            0
        }
        WM_APP_EDITKEY => {
            let (id, vk) = (wp as Id, lp as u32);
            if vk == u32::from(VK_TAB) {
                inner.host.focus = Some(id);
                move_focus(inner, shift_down());
            } else {
                dispatch(inner, Ev::Key(vk));
            }
            0
        }
        WM_COMMAND => {
            let code = ((wp >> 16) & 0xffff) as u32;
            let ctl = lp as HWND;
            if let Some(id) = inner.host.field_of(ctl) {
                match code {
                    EN_CHANGE => {
                        let t = super::get_text(ctl);
                        dispatch(inner, Ev::EditChanged(id, t));
                    }
                    EN_SETFOCUS => {
                        inner.host.edit_focus = Some(id);
                        inner.host.focus = Some(id);
                        dispatch(inner, Ev::EditFocus(id, true));
                        inner.host.invalidate();
                    }
                    EN_KILLFOCUS => {
                        if inner.host.edit_focus == Some(id) {
                            inner.host.edit_focus = None;
                        }
                        dispatch(inner, Ev::EditFocus(id, false));
                        inner.host.invalidate();
                    }
                    _ => {}
                }
            }
            0
        }
        WM_CTLCOLOREDIT | WM_CTLCOLORSTATIC => {
            let ctl = lp as HWND;
            if let Some((fg, bg)) = inner.host.colors_of(ctl) {
                let dc = wp as HDC;
                // SAFETY: the DC passed with the message.
                unsafe {
                    SetTextColor(dc, fg);
                    SetBkColor(dc, bg);
                }
                return inner.host.brush(bg) as LRESULT;
            }
            drop(guard);
            // SAFETY: default processing.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_TIMER => {
            if wp == MISSED_TIMER {
                // SAFETY: our window.
                unsafe { KillTimer(hwnd, MISSED_TIMER) };
                let missed = std::mem::take(&mut *st.missed.borrow_mut());
                for m in missed {
                    // SAFETY: our window.
                    unsafe { PostMessageW(hwnd, m, 0, 0) };
                }
            } else if wp == FRAME_TIMER && inner.host.fade.is_some() {
                inner.host.invalidate();
            } else if wp == TIP_TIMER {
                // SAFETY: our window.
                unsafe { KillTimer(hwnd, TIP_TIMER) };
                inner.host.tip_on = inner.host.tip_hover.is_some();
                inner.host.tip_since = Instant::now();
                inner.host.invalidate();
            } else if wp == FRAME_TIMER {
                if inner.host.motion && inner.view.animating(Instant::now()) {
                    inner.host.invalidate();
                } else {
                    inner.host.frame_timer = false;
                    // SAFETY: our window.
                    unsafe { KillTimer(hwnd, FRAME_TIMER) };
                    inner.host.invalidate();
                }
            } else if wp >= DEADLINE_BASE {
                // SAFETY: our window.
                unsafe { KillTimer(hwnd, wp) };
                dispatch(inner, Ev::Timer((wp - DEADLINE_BASE) as u32));
            }
            0
        }
        WM_ACTIVATE | WM_SHOWWINDOW => {
            // WA_INACTIVE = 0 in the low word; WM_SHOWWINDOW wParam = shown.
            let on = if msg == WM_ACTIVATE {
                wp & 0xffff != 0
            } else {
                wp != 0
            };
            if on {
                dispatch(inner, Ev::Activated);
            }
            drop(guard);
            // SAFETY: default processing (focus on activation).
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_DEVICECHANGE => {
            // DBT_DEVNODES_CHANGED (7), arrival (0x8000), removal (0x8004).
            if matches!(wp, 0x0007 | 0x8000 | 0x8004) {
                dispatch(inner, Ev::DevicesChanged);
            }
            1
        }
        WM_SIZE => {
            inner.host.invalidate();
            if wp as u32 == SIZE_MINIMIZED {
                dispatch(inner, Ev::Minimized);
            }
            0
        }
        WM_GETMINMAXINFO => {
            let (w, h) = inner.view.min_size();
            if w > 0 {
                let s = inner.host.s;
                let mut r = RECT {
                    left: 0,
                    top: 0,
                    right: s.px(w),
                    bottom: s.px(h),
                };
                // SAFETY: plain queries; lParam is a MINMAXINFO.
                unsafe {
                    let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
                    let ex = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
                    AdjustWindowRectExForDpi(&mut r, style, 0, ex, s.dpi);
                    let mmi = &mut *(lp as *mut MINMAXINFO);
                    mmi.ptMinTrackSize.x = r.right - r.left;
                    mmi.ptMinTrackSize.y = r.bottom - r.top;
                }
            }
            0
        }
        WM_DPICHANGED => {
            let dpi = (wp & 0xffff) as u32;
            inner.host.s = Scale::new(dpi);
            for e in inner.host.edits.values_mut() {
                e.key = (false, 0, 0);
            }
            // SAFETY: lParam is the suggested RECT.
            unsafe {
                let r = &*(lp as *const RECT);
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
            inner.host.invalidate();
            0
        }
        WM_SETTINGCHANGE | WM_THEMECHANGED | WM_APP_RETHEME => {
            if msg != WM_APP_RETHEME {
                // uto follows Windows: refresh the cached system theme
                // (broadcasts to every window when it changed).
                super::theme_mgr::system_changed();
            }
            let surf = st.surf.try_borrow().ok();
            inner.host.retheme(surf.as_deref());
            drop(surf);
            drop(guard);
            // SAFETY: default processing.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        WM_SETFOCUS => 0,
        WM_NCHITTEST if inner.view.draggable() => {
            let (sx, sy) = lparam_xy(lp);
            let mut p = POINT { x: sx, y: sy };
            // SAFETY: our window.
            unsafe { ScreenToClient(hwnd, &mut p) };
            if inner.host.scene.hit_at(p.x, p.y).is_some() {
                HTCLIENT as LRESULT
            } else {
                HTCAPTION as LRESULT
            }
        }
        WM_CLOSE => {
            if dispatch(inner, Ev::Close) {
                drop(guard);
                // SAFETY: our window.
                unsafe { DestroyWindow(hwnd) };
            }
            0
        }
        WM_DESTROY => {
            dispatch(inner, Ev::Destroy);
            0
        }
        m if is_app(m) => {
            dispatch(inner, Ev::App(m));
            0
        }
        _ => {
            drop(guard);
            // SAFETY: default processing.
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
    }
}

fn ensure_class(name: &str, drop_shadow: bool) {
    thread_local! {
        static DONE: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    }
    if DONE.with(|d| d.borrow().iter().any(|n| n == name)) {
        return;
    }
    let n: &'static [u16] = Box::leak(wide(name).into_boxed_slice());
    // SAFETY: a fully initialised WNDCLASSEXW.
    unsafe {
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS | if drop_shadow { CS_DROPSHADOW } else { 0 },
            lpfnWndProc: Some(wndproc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: GetModuleHandleW(null()),
            hIcon: LoadIconW(GetModuleHandleW(null()), 1 as _),
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            hbrBackground: null_mut(),
            lpszMenuName: null(),
            lpszClassName: n.as_ptr(),
            hIconSm: null_mut(),
        };
        RegisterClassExW(&wc);
    }
    DONE.with(|d| d.borrow_mut().push(name.to_owned()));
}

/// Window creation parameters.
pub struct Spec<'a> {
    pub class: &'a str,
    pub title: &'a str,
    pub style: u32,
    pub ex: u32,
    /// Client size, DIP.
    pub size: (i32, i32),
    pub owner: HWND,
    pub drop_shadow: bool,
    /// Centre over the owner (else on the work area).
    pub center: bool,
}

/// Creates a hidden custom-drawn window for `view`.
pub fn create(spec: &Spec, view: Box<dyn View>) -> HWND {
    ensure_class(spec.class, spec.drop_shadow);
    let st = Box::new(WinState {
        inner: RefCell::new(Inner {
            host: Host::new(null_mut()),
            view,
        }),
        surf: RefCell::new(Surface::new()),
        missed: RefCell::new(Vec::new()),
    });
    let raw = Box::into_raw(st);
    let (c, t) = (wide(spec.class), wide(spec.title));
    // SAFETY: valid class/strings; `raw` is reclaimed in WM_NCDESTROY.
    let hwnd = unsafe {
        CreateWindowExW(
            spec.ex,
            c.as_ptr(),
            t.as_ptr(),
            spec.style | WS_CLIPCHILDREN,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            100,
            100,
            spec.owner,
            null_mut(),
            GetModuleHandleW(null()),
            raw.cast(),
        )
    };
    if hwnd.is_null() {
        return hwnd;
    }

    super::theme_mgr::register(hwnd);
    if let Some(s) = state(hwnd) {
        let mut inner = s.inner.borrow_mut();
        let host = Host::new(hwnd);
        inner.host = host;
        if inner.view.accepts_files() {
            // SAFETY: our window.
            unsafe { windows_sys::Win32::UI::Shell::DragAcceptFiles(hwnd, 1) };
        }
        frame_theme(hwnd, &inner.host.th);
        let sc = inner.host.s;
        place(hwnd, spec, sc);
    }
    hwnd
}

/// Sizes the client area for the DPI and positions the window.
fn place(hwnd: HWND, spec: &Spec, s: Scale) {
    let mut r = RECT {
        left: 0,
        top: 0,
        right: s.px(spec.size.0),
        bottom: s.px(spec.size.1),
    };
    // SAFETY: plain window geometry calls.
    unsafe {
        AdjustWindowRectExForDpi(&mut r, spec.style, 0, spec.ex, s.dpi);
        let (w, h) = (r.right - r.left, r.bottom - r.top);
        let mut area: RECT = std::mem::zeroed();
        if spec.center && !spec.owner.is_null() {
            GetWindowRect(spec.owner, &mut area);
        } else {
            SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut area).cast(), 0);
        }
        let x = area.left + ((area.right - area.left) - w) / 2;
        let y = area.top + ((area.bottom - area.top) - h) / 2;
        // Stay on that monitor: one left of or above the primary one has
        // negative coordinates.
        let mut mi: MONITORINFO = std::mem::zeroed();
        mi.cbSize = size_of::<MONITORINFO>() as u32;
        GetMonitorInfoW(MonitorFromRect(&area, MONITOR_DEFAULTTONEAREST), &mut mi);
        let work = mi.rcWork;
        SetWindowPos(
            hwnd,
            null_mut(),
            x.min(work.right - w).max(work.left),
            y.min(work.bottom - h).max(work.top),
            w,
            h,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// Builds and paints a (possibly hidden) window now (tests).
#[cfg(test)]
pub fn render_now(hwnd: HWND) {
    if let Some(st) = state(hwnd) {
        render(&mut st.inner.borrow_mut(), &mut st.surf.borrow_mut());
    }
}

/// Runs `f` with the window's host and view (None while a handler is active).
pub fn with<R>(hwnd: HWND, f: impl FnOnce(&mut Host, &mut dyn View) -> R) -> Option<R> {
    let st = state(hwnd)?;
    let mut inner = st.inner.try_borrow_mut().ok()?;
    let Inner { host, view } = &mut *inner;
    Some(f(host, view.as_mut()))
}
