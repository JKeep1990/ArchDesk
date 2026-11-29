//! Compact, sectioned popup for the session toolbar (quality, keys, sound,
//! monitors): each section is a caption plus ONE small control (segmented
//! buttons, a dropdown row that opens its own short list, check rows or
//! action buttons), so nothing is expanded into a long scrolling list.
//! Not modal: it stays open while several settings are changed in a row
//! (see [`closes`]); Esc (an inner list first), a click outside (passed on
//! to that window), the same toolbar icon again or a one-shot action close
//! it. Tab / Shift+Tab move between the controls, Enter / Space activate.
//! The last used section keeps the focus when the same panel opens again.

use std::collections::HashMap;
use std::ptr::null_mut;
use std::sync::Mutex;
use std::time::Instant;

use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromRect,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::host::{self, Ev, Host, MenuItem, Spec, View};
use super::layout::{Col, Rect, Row, Scale};
use super::scene::{Align, Btn, Id, Ui};
use super::theme::{Color, Theme, dur, gap, size, ts};

/// One section of the panel.
#[derive(Clone, Debug)]
pub enum Section {
    /// Segmented buttons (one choice); the checked item is selected.
    Seg { title: String, items: Vec<MenuItem> },
    /// A row with the current value; opens its own short list.
    Pick { title: String, items: Vec<MenuItem> },
    /// Check rows (each item toggles).
    Checks { title: String, items: Vec<MenuItem> },
    /// Small buttons that act at once (e.g. send Ctrl+Alt+Del).
    Actions { title: String, items: Vec<MenuItem> },
}

impl Section {
    fn title(&self) -> &str {
        match self {
            Section::Seg { title, .. }
            | Section::Pick { title, .. }
            | Section::Checks { title, .. }
            | Section::Actions { title, .. } => title,
        }
    }
}

/// Panel width (DIP).
pub const W: i32 = 368;
const T_FOCUS: u32 = 1;
const BASE: Id = 1000;
/// Hit ids per section.
const PER: Id = 100;

/// The last section used per panel key (focus on reopen).
static LAST: Mutex<Option<HashMap<String, usize>>> = Mutex::new(None);

fn last_section(key: &str) -> Option<usize> {
    LAST.lock().ok()?.as_ref()?.get(key).copied()
}

fn set_last_section(key: &str, i: usize) {
    if let Ok(mut g) = LAST.lock() {
        g.get_or_insert_with(HashMap::new).insert(key.to_owned(), i);
    }
}

pub struct PanelView {
    pub key: String,
    pub sections: Vec<Section>,
    pub opened: Instant,
    pub above: bool,
    on_pick: Option<OnPick>,
    owner_root: HWND,
    /// The panel has been the foreground window (a later switch to the
    /// session window = a click outside the panel).
    had_fg: bool,
    closing: bool,
    /// Hit id -> (section, item index).
    map: Vec<(Id, usize, usize)>,
}

/// Rows of the action buttons (3 per row).
const ACTIONS_PER_ROW: usize = 3;

impl PanelView {
    pub fn new(key: &str, sections: Vec<Section>) -> PanelView {
        PanelView {
            key: key.to_owned(),
            sections,
            opened: Instant::now(),
            above: false,
            on_pick: None,
            owner_root: null_mut(),
            had_fg: false,
            closing: false,
            map: Vec::new(),
        }
    }

    fn control_rows(s: &Section) -> i32 {
        match s {
            Section::Seg { .. } | Section::Pick { .. } => 1,
            Section::Checks { items, .. } => items.len() as i32,
            Section::Actions { items, .. } => items.len().div_ceil(ACTIONS_PER_ROW) as i32,
        }
    }

    /// Height (px) for the sections.
    pub fn height(&self, ui: &Ui) -> i32 {
        let pad = ui.px(gap::CONTROL_X);
        let cap = ui.line(ts::OVERLINE) + ui.px(gap::TIGHT);
        let row = ui.px(size::COMPACT);
        let g = ui.px(gap::TIGHT);
        let mut h = pad;
        for (i, s) in self.sections.iter().enumerate() {
            if i > 0 {
                h += ui.px(gap::FIELD);
            }
            let n = Self::control_rows(s);
            h += cap + n * row + (n - 1).max(0) * g;
        }
        h + pad
    }

    fn finish(&mut self, h: &mut Host) {
        if !self.closing {
            self.closing = true;
            // SAFETY: our window; closed outside this handler.
            unsafe { PostMessageW(h.hwnd, WM_CLOSE, 0, 0) };
        }
    }

    /// Applies the choice `id` of section `si` to the shown state at once
    /// (the model catches up a moment later) and reports it.
    fn choose(&mut self, si: usize, id: u32) -> bool {
        let mut on = true;
        match self.sections.get_mut(si) {
            Some(Section::Seg { items, .. } | Section::Pick { items, .. }) => {
                for i in items.iter_mut() {
                    i.checked = i.id == id;
                }
            }
            Some(Section::Checks { items, .. }) => {
                if let Some(i) = items.iter_mut().find(|i| i.id == id) {
                    i.checked = !i.checked;
                    on = i.checked;
                }
            }
            _ => {}
        }
        self.on_pick.as_mut().is_some_and(|f| f(id, on))
    }

    fn hit_id(sec: usize, item: usize) -> Id {
        BASE + sec as Id * PER + item as Id
    }

    /// First focusable control of the remembered section.
    pub fn initial_focus(&self) -> Option<Id> {
        let s = last_section(&self.key)?;
        (s < self.sections.len()).then(|| Self::hit_id(s, 0))
    }
}

/// Text of the checked item (the current value of a section).
fn current(items: &[MenuItem]) -> &str {
    items
        .iter()
        .find(|i| i.checked)
        .or(items.first())
        .map_or("", |i| i.text.as_str())
}

impl View for PanelView {
    fn build(&mut self, ui: &mut Ui) {
        let p = ui.th.p;
        let b = ui.bounds();
        super::dropdown::popup_frame(ui, self.opened, self.above);
        let pad = ui.px(gap::CONTROL_X);
        let mut c = Col::new(b.inset(pad), 0);
        let row = ui.px(size::COMPACT);
        let g = ui.px(gap::TIGHT);
        self.map.clear();
        for (si, s) in self.sections.iter().enumerate() {
            if si > 0 {
                c.skip(ui.px(gap::FIELD));
            }
            let cap = c.next_gap(ui.line(ts::OVERLINE), g);
            ui.text(cap, s.title(), ts::OVERLINE, p.text5, Align::Left);
            match s {
                Section::Seg { items, .. } => {
                    let r = c.next(row);
                    let labels: Vec<&str> = items.iter().map(|i| i.text.as_str()).collect();
                    let sel = items.iter().position(|i| i.checked).unwrap_or(usize::MAX);
                    let en = items.iter().any(|i| i.enabled);
                    ui.segmented(Self::hit_id(si, 0), r, &labels, sel, en);
                    for (k, it) in items.iter().enumerate() {
                        let id = Self::hit_id(si, k);
                        ui.tip(id, &it.text);
                        self.map.push((id, si, k));
                    }
                }
                Section::Pick { items, .. } => {
                    let r = c.next(row);
                    let id = Self::hit_id(si, 0);
                    let en = items.iter().any(|i| i.enabled);
                    ui.select(id, r, current(items), en, true);
                    self.map.push((id, si, usize::MAX));
                }
                Section::Checks { items, .. } => {
                    for (k, it) in items.iter().enumerate() {
                        if k > 0 {
                            c.skip(g);
                        }
                        let r = c.next(row);
                        let id = Self::hit_id(si, k);
                        let cw = ui.checkbox_w(&it.text).min(r.w);
                        ui.checkbox(id, r.with_w(cw), &it.text, it.checked, it.enabled);
                        self.map.push((id, si, k));
                    }
                }
                Section::Actions { items, .. } => {
                    for (ri, chunk) in items.chunks(ACTIONS_PER_ROW).enumerate() {
                        if ri > 0 {
                            c.skip(g);
                        }
                        let r = c.next(row);
                        let u = ui.s.unit();
                        let n = ACTIONS_PER_ROW as i32;
                        let w = (r.w - (n - 1) * g) / n / u * u;
                        let mut rw = Row::new(r, g);
                        for (k, it) in chunk.iter().enumerate() {
                            let k = ri * ACTIONS_PER_ROW + k;
                            let id = Self::hit_id(si, k);
                            let br = rw.left(w);
                            ui.button(
                                id,
                                br,
                                &it.text,
                                Btn::Secondary,
                                None,
                                ts::CAPTION,
                                it.enabled,
                            );
                            self.map.push((id, si, k));
                        }
                    }
                }
            }
        }
        ui.unxform();
        ui.unalpha();
    }

    fn animating(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.opened).as_millis() < u128::from(dur::BASE)
    }

    fn background(&self, th: &Theme) -> Color {
        th.p.surface
    }

    fn event(&mut self, h: &mut Host, ev: Ev) -> bool {
        match ev {
            Ev::Click(id) => {
                let Some(&(_, si, k)) = self.map.iter().find(|m| m.0 == id) else {
                    return false;
                };
                set_last_section(&self.key, si);
                let ev = match &self.sections[si] {
                    Section::Pick { items, .. } => {
                        // Its own short list under the row; Esc / a choice
                        // close only that list, the panel stays.
                        let Some(anchor) = h.screen_rect(id) else {
                            return true;
                        };
                        let items = items.clone();
                        let r = super::dropdown::pick(h.hwnd, anchor, &items, h.s);
                        #[cfg(not(test))]
                        // SAFETY: our window (back from the inner list).
                        unsafe {
                            SetForegroundWindow(h.hwnd)
                        };
                        // Timers that fired during the inner loop were dropped.
                        h.after(T_FOCUS, 150);
                        match r {
                            Some(c) => {
                                self.choose(si, c);
                                PanelEvent::InnerPick
                            }
                            None => PanelEvent::InnerEsc,
                        }
                    }
                    Section::Seg { items, .. }
                    | Section::Checks { items, .. }
                    | Section::Actions { items, .. } => {
                        let Some(c) = items.get(k).filter(|i| i.enabled).map(|i| i.id) else {
                            return true;
                        };
                        PanelEvent::Pick {
                            one_shot: self.choose(si, c),
                        }
                    }
                };
                h.invalidate();
                if closes(ev) {
                    self.finish(h);
                }
            }
            Ev::Key(vk) if vk == u32::from(VK_ESCAPE) => {
                if closes(PanelEvent::Esc) {
                    self.finish(h);
                }
            }
            Ev::Timer(T_FOCUS) => {
                // SAFETY: trivial query.
                let fg = unsafe { GetForegroundWindow() };
                let fg = super::dropdown::test_fg_or(fg);
                self.had_fg |= fg == h.hwnd;
                if focus_lost(fg, self.owner_root, h.hwnd, self.had_fg)
                    && closes(PanelEvent::FocusLost)
                {
                    self.finish(h);
                } else {
                    h.after(T_FOCUS, 100);
                }
            }
            Ev::Close => return true,
            _ => return false,
        }
        true
    }
}

/// What happened to an open panel (see [`closes`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PanelEvent {
    /// An item of the panel itself was chosen / toggled.
    Pick {
        one_shot: bool,
    },
    /// A choice in an inner mini-dropdown (bitrate, fps, resolution).
    InnerPick,
    /// Esc inside an inner mini-dropdown (only that list closes).
    InnerEsc,
    Esc,
    /// Another window (the video, another program) took the foreground.
    FocusLost,
    /// The same toolbar icon was clicked again.
    SameIcon,
    /// Another toolbar icon was clicked (that one opens instead).
    OtherIcon,
}

/// The panel's close rules: it stays open while the user adjusts several
/// settings in a row; only one-shot actions, Esc, focus loss and the
/// toolbar icons close it.
pub fn closes(ev: PanelEvent) -> bool {
    match ev {
        PanelEvent::Pick { one_shot } => one_shot,
        PanelEvent::InnerPick | PanelEvent::InnerEsc => false,
        PanelEvent::Esc | PanelEvent::FocusLost | PanelEvent::SameIcon | PanelEvent::OtherIcon => {
            true
        }
    }
}

/// Applies a picked item (id, its checked state afterwards: a check row's
/// new value); returns whether it was a one-shot action (closes the panel).
pub type OnPick = Box<dyn FnMut(u32, bool) -> bool>;

/// The panel must close: another program has the foreground, or (once the
/// panel had it) the session window was clicked. Windows owned by the panel
/// (its inner lists) keep it open.
pub fn focus_lost(fg: HWND, owner_root: HWND, panel: HWND, had_fg: bool) -> bool {
    if fg == panel {
        return false;
    }
    // SAFETY: plain query (null-safe).
    if !fg.is_null() && unsafe { GetWindow(fg, GW_OWNER) } == panel {
        return false;
    }
    super::dropdown::lost_foreground(fg, owner_root, panel) || had_fg
}

/// Opens the panel under (or above) `anchor` (screen px) and returns at
/// once (not modal): picks go to `on_pick`, the panel stays open per
/// [`closes`]. `key` names the panel (remembered section).
pub fn open(
    owner: HWND,
    key: &str,
    anchor: Rect,
    sections: Vec<Section>,
    s: Scale,
    on_pick: OnPick,
) -> HWND {
    if sections.is_empty() {
        return null_mut();
    }
    let mut view = PanelView::new(key, sections);
    view.on_pick = Some(on_pick);
    // SAFETY: plain query.
    view.owner_root = unsafe { GetAncestor(owner, GA_ROOTOWNER) };
    let Ok(tx) = super::gfx::text() else {
        return null_mut();
    };
    let probe = Ui::new(s, host::current_theme(), 0, 0, &tx);
    let (w, h) = (s.px(W), view.height(&probe));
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
    let x = (anchor.cx() - w / 2).min(work.right - w).max(work.left);
    let focus = view.initial_focus();
    let spec = Spec {
        class: "ArchDeskBarPanel",
        title: "",
        style: WS_POPUP,
        ex: WS_EX_TOOLWINDOW,
        size: (W, s.dip(h)),
        owner,
        drop_shadow: true,
        center: false,
    };
    let popup = host::create(&spec, Box::new(view));
    if popup.is_null() {
        return popup;
    }
    // The panel takes the keyboard (Esc, Tab, Enter) while it is open;
    // the toolbar stays a no-activate window, so clicking its icons keeps
    // the panel in the foreground.
    // SAFETY: our popup.
    unsafe {
        SetWindowPos(popup, HWND_TOP, x, y, w, h, SWP_SHOWWINDOW);
        #[cfg(not(test))]
        SetForegroundWindow(popup);
    }
    host::with(popup, |hh, _| {
        hh.after(T_FOCUS, 150);
        if let Some(f) = focus {
            hh.focus_id(f);
        }
    });
    popup
}

/// New section contents (the model changed: the controls update live).
pub fn update(panel: HWND, sections: Vec<Section>) {
    host::with(panel, |h, v| {
        if let Some(p) = (v as &mut dyn std::any::Any).downcast_mut::<PanelView>() {
            p.sections = sections;
            h.invalidate();
        }
    });
}

/// The panel's current sections (tests).
#[cfg(test)]
pub fn sections_of(panel: HWND) -> Option<Vec<Section>> {
    host::with(panel, |_, v| {
        (v as &mut dyn std::any::Any)
            .downcast_mut::<PanelView>()
            .map(|p| p.sections.clone())
    })
    .flatten()
}

/// Is the panel window still there?
pub fn is_open(panel: HWND) -> bool {
    // SAFETY: plain query.
    !panel.is_null() && unsafe { IsWindow(panel) } != 0
}

/// Closes the panel (toolbar icon clicked again / another icon).
pub fn close(panel: HWND) {
    if is_open(panel) {
        // SAFETY: our window; destroyed by the host on WM_CLOSE.
        unsafe { PostMessageW(panel, WM_CLOSE, 0, 0) };
    }
}
/// Demo panels (snapshots): `quality` | `keys` | `sound`, with the size (DIP).
pub fn demo(which: &str) -> Option<(PanelView, (i32, i32))> {
    let m = super::toolbar::BarModel {
        preset: 4,
        ..Default::default()
    };
    let secs = match which {
        "quality" => super::toolbar::quality_sections(&m),
        "keys" => super::toolbar::keys_sections(&m),
        "sound" => super::toolbar::sound_sections(&m),
        _ => return None,
    };
    let mut v = PanelView::new("demo", secs);
    v.opened = Instant::now() - std::time::Duration::from_secs(5);
    let tx = super::gfx::text().ok()?;
    let probe = Ui::new(Scale::new(96), host::current_theme(), 0, 0, &tx);
    let h = v.height(&probe);
    Some((v, (W, h)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sections_stay_compact_and_remember_focus() {
        let tx = super::super::gfx::text().unwrap();
        let s = Scale::new(96);
        let probe = Ui::new(
            s,
            Theme::new(false, super::super::theme::Accent::Blue),
            0,
            0,
            &tx,
        );
        let m = super::super::toolbar::BarModel::default();
        for secs in [
            super::super::toolbar::quality_sections(&m),
            super::super::toolbar::keys_sections(&m),
            super::super::toolbar::sound_sections(&m),
        ] {
            let v = PanelView::new("t", secs);
            // Short: well under 60 % of a 720 px session window.
            assert!(v.height(&probe) <= 432, "{}", v.height(&probe));
        }
        assert_eq!(PanelView::new("x", Vec::new()).initial_focus(), None);
        set_last_section("x", 1);
        let v = PanelView::new("x", super::super::toolbar::quality_sections(&m));
        assert_eq!(v.initial_focus(), Some(BASE + PER));
    }

    #[test]
    fn close_rules_keep_the_panel_for_several_changes() {
        use PanelEvent::*;
        // Several changes in a row: the panel stays.
        for ev in [
            Pick { one_shot: false },
            InnerPick,
            InnerEsc,
            Pick { one_shot: false },
        ] {
            assert!(!closes(ev), "{ev:?}");
        }
        for ev in [Pick { one_shot: true }, Esc, FocusLost, SameIcon, OtherIcon] {
            assert!(closes(ev), "{ev:?}");
        }
        // Foreground: the panel itself keeps it; another program closes it;
        // the session window closes it only after the panel had the focus.
        let p = 0x10 as HWND;
        assert!(!focus_lost(p, null_mut(), p, true));
        assert!(focus_lost(null_mut(), 0x20 as HWND, p, false));
    }

    #[test]
    fn local_choice_updates_the_shown_state() {
        let m = super::super::toolbar::BarModel::default();
        let mut v = PanelView::new("t2", super::super::toolbar::sound_sections(&m));
        let got = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let g = got.clone();
        v.on_pick = Some(Box::new(move |id, on| {
            g.borrow_mut().push((id, on));
            false
        }));
        let si = v
            .sections
            .iter()
            .position(|s| matches!(s, Section::Checks { .. }))
            .unwrap();
        let Section::Checks { items, .. } = &v.sections[si] else {
            unreachable!()
        };
        let (id, was) = (items[0].id, items[0].checked);
        assert!(!v.choose(si, id));
        assert!(!v.choose(si, id));
        let Section::Checks { items, .. } = &v.sections[si] else {
            unreachable!()
        };
        assert_eq!(items[0].checked, was);
        assert_eq!(*got.borrow(), vec![(id, !was), (id, was)]);
    }
}
