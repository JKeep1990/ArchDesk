//! "Share screen" picker (calls): tabs Screens / Windows with snapshot
//! thumbnails, app icons and titles, search, refresh, cursor on/off, and
//! "Share computer sound" (`[calls] share_sound`, off by default). Modal
//! like the themed dialogs; returns what to share and whether with sound.

use std::cell::Cell;
use std::rc::Rc;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::host::{self, Ev, Host, Spec, View};
use super::layout::{Rect, Row};
use super::scene::{Align, Btn, HitKind, Id, Ui};
use super::theme::{gap, radius, size, sp, ts};
use crate::call_video::ShareTarget;
use crate::share_sources::{self, Kind, Source};
use crate::strings::{S, tr};

const TAB_SCREENS: Id = 1;
const TAB_WINDOWS: Id = 2;
const F_SEARCH: Id = 3;
const REFRESH: Id = 4;
const CURSOR: Id = 5;
const SHARE: Id = 6;
const CANCEL: Id = 7;
const SOUND: Id = 8;
const CARD: Id = 100;

type Answer = Rc<Cell<Option<Option<Picked>>>>;

/// What the picker returned: the target and "Share computer sound".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Picked {
    pub target: ShareTarget,
    pub sound: bool,
}

pub struct PickerView {
    sources: Vec<Source>,
    windows_tab: bool,
    query: String,
    selected: Option<usize>,
    cursor: bool,
    /// "Share computer sound" checkbox.
    sound: bool,
    scroll: i32,
    content_h: i32,
    /// Windows.Graphics.Capture available (window sharing).
    wgc: bool,
    answer: Answer,
    edit_focus: Option<Id>,
}

impl PickerView {
    pub fn new(sources: Vec<Source>, wgc: bool, sound: bool) -> PickerView {
        PickerView {
            sources,
            windows_tab: false,
            query: String::new(),
            selected: None,
            cursor: true,
            sound,
            scroll: 0,
            content_h: 0,
            wgc,
            answer: Rc::new(Cell::new(None)),
            edit_focus: None,
        }
    }

    /// Indices of the sources on the current tab that match the search.
    fn visible(&self) -> Vec<usize> {
        self.sources
            .iter()
            .enumerate()
            .filter(|(_, s)| matches!(s.kind, Kind::Window(_)) == self.windows_tab)
            .filter(|(_, s)| share_sources::matches(s, &self.query))
            .map(|(i, _)| i)
            .collect()
    }

    fn target(&self) -> Option<ShareTarget> {
        let s = self.sources.get(self.selected?)?;
        Some(match s.kind {
            Kind::Screen(i, _) => ShareTarget::Screen(i),
            Kind::Window(h) => ShareTarget::Window {
                hwnd: h,
                cursor: self.cursor,
            },
        })
    }

    fn close(&self, h: &Host, t: Option<ShareTarget>) {
        self.answer.set(Some(t.map(|target| Picked {
            target,
            sound: self.sound,
        })));
        // SAFETY: our window; closed through WM_CLOSE.
        unsafe { PostMessageW(h.hwnd, WM_CLOSE, 0, 0) };
    }
}

impl View for PickerView {
    fn title(&self) -> Option<String> {
        Some(tr(S::ShareTitle).into())
    }

    fn build(&mut self, ui: &mut Ui) {
        let p = ui.th.p;
        let pad = ui.px(gap::WINDOW);
        let inner = Rect::new(0, 0, ui.w, ui.h).inset(pad);
        // Tabs + search + refresh.
        let hh = ui.px(size::DEFAULT);
        let mut row = Row::new(inner.with_h(hh), ui.px(gap::INLINE));
        for (id, label, on, en) in [
            (TAB_SCREENS, tr(S::ShareScreens), !self.windows_tab, true),
            (TAB_WINDOWS, tr(S::ShareWindows), self.windows_tab, self.wgc),
        ] {
            let w = ui.button_w(label, None, ts::SMALL_STRONG);
            ui.button(
                id,
                row.left(w),
                label,
                if on { Btn::Primary } else { Btn::Secondary },
                None,
                ts::SMALL_STRONG,
                en,
            );
        }
        let rb = ui.px(size::DEFAULT);
        ui.icon_button(
            REFRESH,
            row.right_item(rb, rb),
            super::icons::Icon::Refresh,
            Btn::Ghost,
            true,
            Some(tr(S::TipShareRefresh)),
            0.0,
        );
        let fw = ui.px(sp::S48) * 5;
        let fr = row.right(fw.min(row.rest.w));
        ui.field(
            F_SEARCH,
            fr,
            &self.query,
            tr(S::ShareSearch),
            ts::SMALL,
            false,
            false,
            false,
            true,
            self.edit_focus == Some(F_SEARCH),
            0,
        );
        let mut top = inner.y + hh + ui.px(gap::FIELD);
        if !self.wgc && self.windows_tab {
            let r = Rect::new(inner.x, top, inner.w, ui.line(ts::SMALL));
            ui.text_clip(r, tr(S::ShareNoWgc), ts::SMALL, p.warning, Align::Left);
            top = r.bottom() + ui.px(gap::INLINE);
        }
        // Footer: cursor toggle, Cancel, Share.
        let fh = ui.px(size::DEFAULT);
        let foot = Rect::new(inner.x, inner.bottom() - fh, inner.w, fh);
        let mut frow = Row::new(foot, ui.px(gap::INLINE));
        let sl = tr(S::ShareGo);
        let sw = ui.button_w(sl, None, ts::SMALL_STRONG);
        ui.button(
            SHARE,
            frow.right(sw),
            sl,
            Btn::Primary,
            None,
            ts::SMALL_STRONG,
            self.selected.is_some(),
        );
        let cl = tr(S::Cancel);
        let cw = ui.button_w(cl, None, ts::SMALL_STRONG);
        ui.button(
            CANCEL,
            frow.right(cw),
            cl,
            Btn::Secondary,
            None,
            ts::SMALL_STRONG,
            true,
        );
        if self.windows_tab {
            let tw = ui.px(size::TOGGLE_W);
            let tr_ = frow.left(tw).vcenter(ui.px(size::TOGGLE_H));
            ui.toggle(CURSOR, tr_, if self.cursor { 1.0 } else { 0.0 }, true);
            let lw = ui.text_w(tr(S::ShareCursor), ts::SMALL);
            ui.text_mid(
                frow.left(lw),
                tr(S::ShareCursor),
                ts::SMALL,
                p.text3,
                Align::Left,
            );
            ui.tip(CURSOR, tr(S::TipShareCursor));
        }
        // "Share computer sound" below the list.
        let sh = ui.px(size::SMALL);
        let sr = Rect::new(inner.x, foot.y - ui.px(gap::FIELD) - sh, inner.w, sh);
        let sl = tr(S::ShareSound);
        let cw_ = ui.checkbox_w(sl).min(sr.w);
        ui.checkbox(SOUND, sr.with_w(cw_), sl, self.sound, true);
        ui.tip(SOUND, tr(S::TipShareSound));
        // Grid of cards.
        let area = Rect::new(inner.x, top, inner.w, sr.y - ui.px(gap::FIELD) - top);
        let g = ui.px(gap::INLINE);
        let cols = 3;
        let cw = (area.w - (cols - 1) * g) / cols / ui.px(4) * ui.px(4);
        let th = cw * 9 / 16 / ui.px(4) * ui.px(4);
        let ch = th + ui.line(ts::SMALL) + 2 * ui.px(gap::INLINE);
        ui.clip(area);
        let vis = self.visible();
        if vis.is_empty() {
            ui.text(
                area.with_h(ui.line(ts::SMALL)),
                tr(S::ShareNothing),
                ts::SMALL,
                p.text5,
                Align::Center,
            );
        }
        for (k, &i) in vis.iter().enumerate() {
            let (cx, cy) = ((k as i32 % cols) * (cw + g), (k as i32 / cols) * (ch + g));
            let r = Rect::new(area.x + cx, area.y + cy - self.scroll, cw, ch);
            if r.bottom() < area.y || r.y > area.bottom() {
                continue;
            }
            let s = &self.sources[i];
            let id = CARD + i as Id;
            let sel = self.selected == Some(i);
            let rad = ui.px(radius::MD);
            ui.fill(r, if sel { p.accent_soft } else { p.surface }, rad);
            ui.stroke(
                r,
                if sel {
                    p.accent
                } else if ui.hovered(id) {
                    p.border.mix(p.text5, 0.3)
                } else {
                    p.border
                },
                rad,
            );
            let tr_ = Rect::new(
                r.x + ui.px(gap::INLINE),
                r.y + ui.px(gap::INLINE),
                r.w - 2 * ui.px(gap::INLINE),
                th - ui.px(gap::INLINE),
            );
            ui.fill(tr_, p.sunken, ui.px(radius::SM));
            if let Some(t) = &s.thumb {
                let sc = (tr_.w as f32 / t.w as f32).min(tr_.h as f32 / t.h as f32);
                let ir = tr_.center((t.w as f32 * sc) as i32, (t.h as f32 * sc) as i32);
                ui.image(ir, t.w, t.h, std::sync::Arc::clone(&t.px));
            }
            let lr = Rect::new(
                r.x + ui.px(gap::INLINE),
                tr_.bottom() + ui.px(gap::INLINE),
                r.w - 2 * ui.px(gap::INLINE),
                ui.line(ts::SMALL),
            );
            let mut lrow = Row::new(lr, ui.px(gap::TIGHT));
            if let Some(ic) = &s.icon {
                let isz = ui.line(ts::SMALL);
                ui.image(
                    lrow.left_item(isz, isz),
                    ic.w,
                    ic.h,
                    std::sync::Arc::clone(&ic.px),
                );
            }
            ui.text_clip(lrow.rest, &s.title, ts::SMALL, p.text, Align::Left);
            ui.hit_tip(
                id,
                r,
                HitKind::Button,
                true,
                Some(&if s.app.is_empty() {
                    s.title.clone()
                } else {
                    format!("{} \u{00b7} {}", s.title, s.app)
                }),
            );
        }
        self.content_h = vis.len().div_ceil(cols as usize) as i32 * (ch + g);
        ui.unclip();
        ui.tip(F_SEARCH, tr(S::TipShareSearch));
        let _ = Rect::default();
    }

    fn event(&mut self, h: &mut Host, ev: Ev) -> bool {
        match ev {
            Ev::Click(TAB_SCREENS) => {
                self.windows_tab = false;
                self.selected = None;
                self.scroll = 0;
            }
            Ev::Click(TAB_WINDOWS) => {
                self.windows_tab = true;
                self.selected = None;
                self.scroll = 0;
            }
            Ev::Click(REFRESH) => {
                self.sources = share_sources::list(true);
                self.selected = None;
            }
            Ev::Click(CURSOR) => self.cursor = !self.cursor,
            Ev::Click(SOUND) => self.sound = !self.sound,
            Ev::Click(SHARE) => self.close(h, self.target()),
            Ev::Click(CANCEL) => self.close(h, None),
            Ev::Click(id) if id >= CARD => self.selected = Some((id - CARD) as usize),
            Ev::DoubleClick(id) if id >= CARD => {
                self.selected = Some((id - CARD) as usize);
                self.close(h, self.target());
            }
            Ev::EditChanged(F_SEARCH, t) => {
                self.query = t;
                self.selected = None;
                self.scroll = 0;
            }
            Ev::EditFocus(id, on) => self.edit_focus = on.then_some(id),
            Ev::Wheel(delta, _) => {
                let max = (self.content_h - h.client_size().1 / 2).max(0);
                let step = h.s.px(size::ROW) * 2;
                self.scroll = (self.scroll - delta * step / 120).clamp(0, max);
            }
            Ev::Key(k)
                if k == u32::from(windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE) =>
            {
                self.close(h, None)
            }
            Ev::Close => {
                if self.answer.get().is_none() {
                    self.answer.set(Some(None));
                }
                return true;
            }
            _ => return false,
        }
        h.invalidate();
        true
    }
}

/// Shows the picker over `owner`; None = cancelled. The sound checkbox
/// starts from `[calls] share_sound` and is remembered there.
pub fn pick(owner: HWND) -> Option<Picked> {
    let path = super::config_path();
    let mut cfg = archdesk_config::config::ClientConfig::load_or_create(&path).unwrap_or_default();
    let view = PickerView::new(
        share_sources::list(true),
        archdesk_media_win::win::wgc::supported(),
        cfg.calls.share_sound,
    );
    let answer = Rc::clone(&view.answer);
    let spec = Spec {
        class: "ArchDeskSharePicker",
        title: tr(S::ShareTitle),
        style: WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME,
        ex: 0,
        size: (840, 600),
        owner,
        drop_shadow: false,
        center: true,
    };
    let hwnd = host::create(&spec, Box::new(view));
    super::call_win::apply_capture_policy(hwnd);
    if hwnd.is_null() {
        return None;
    }
    // Modal loop like the themed dialogs; owner re-enabled after.
    super::dialog::run_modal(hwnd, owner, || answer.get().is_some());
    let picked = answer.take().flatten()?;
    if cfg.calls.share_sound != picked.sound && !path.as_os_str().is_empty() {
        cfg.calls.share_sound = picked.sound;
        if let Err(e) = cfg.save(&path) {
            tracing::warn!(error = %e, "[calls] share sound choice not saved");
        }
    }
    Some(picked)
}

/// Demo for snapshots (no live thumbnails).
pub fn demo(windows: bool) -> PickerView {
    let mk = |kind, title: &str, app: &str| Source {
        kind,
        title: title.into(),
        app: app.into(),
        thumb: None,
        icon: None,
    };
    let mut v = PickerView::new(
        vec![
            mk(Kind::Screen(0, 0), "\\\\.\\DISPLAY1 \u{2605}", ""),
            mk(Kind::Screen(1, 0), "\\\\.\\DISPLAY2", ""),
            mk(Kind::Window(1), "Report.docx - Word", "WINWORD.EXE"),
            mk(Kind::Window(2), "Inbox - Outlook", "OUTLOOK.EXE"),
            mk(Kind::Window(3), "ArchDesk build log", "cmd.exe"),
        ],
        true,
        windows,
    );
    v.windows_tab = windows;
    v.selected = Some(if windows { 2 } else { 0 });
    v
}
