//! Themed modal dialog (confirmations, conflicts, errors) in the app style:
//! icon + title + wrapped text + right-aligned buttons. [`ask`] blocks with a
//! local message loop (owner disabled, like MessageBox) and returns the
//! index of the pressed button (None = closed / Esc).

use std::cell::Cell;
use std::ptr::null_mut;
use std::rc::Rc;
use std::time::Instant;

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, VK_ESCAPE, VK_RETURN};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::host::{self, Ev, Host, Spec, View};
use super::icons::Icon;
use super::layout::{Col, Row};
use super::scene::{Align, Btn, Id, Ui};
use super::theme::{APPEAR_SCALE, Color, Theme, dur, ease, gap, icon, radius, size, ts};

const BTN: Id = 10;
const W: i32 = 400;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Info,
    Question,
    Warning,
    Error,
}

pub struct DialogView {
    pub kind: Kind,
    pub title: String,
    pub text: String,
    /// (label, style); the last one is the default (Enter).
    pub buttons: Vec<(String, Btn)>,
    pub answer: Rc<Cell<Option<Option<usize>>>>,
    opened: Instant,
}

impl DialogView {
    pub fn new(kind: Kind, title: &str, text: &str, buttons: &[(&str, Btn)]) -> DialogView {
        DialogView {
            kind,
            title: title.to_owned(),
            text: text.to_owned(),
            buttons: buttons.iter().map(|(l, b)| ((*l).to_owned(), *b)).collect(),
            answer: Rc::new(Cell::new(None)),
            opened: Instant::now(),
        }
    }

    fn button_w(ui: &Ui, l: &str) -> i32 {
        ui.button_w(l, None, ts::BODY_STRONG)
            .max(ui.px(super::theme::sp::S48 * 2))
    }

    /// Width (DIP): at least [`W`], wide enough for all buttons in one row.
    pub fn width(&self, ui: &Ui) -> i32 {
        let pad = ui.px(gap::WINDOW);
        let n = self.buttons.len() as i32;
        let sum: i32 = self
            .buttons
            .iter()
            .map(|(l, _)| Self::button_w(ui, l))
            .sum();
        let need = sum + (n - 1).max(0) * ui.px(gap::INLINE) + 2 * pad;
        W.max((ui.s.dip(need) + 3) & !3)
    }

    /// Height (DIP) for the content at width `w` (DIP).
    pub fn height(&self, ui: &Ui, w: i32) -> i32 {
        let pad = ui.px(gap::WINDOW);
        let tw = ui.px(w) - 2 * pad - ui.px(size::AVATAR) - ui.px(gap::FIELD);
        let th = ui.line(ts::SUBTITLE) + ui.px(gap::INLINE) + ui.text_h(&self.text, ts::SMALL, tw);
        let body = th.max(ui.px(size::AVATAR));
        ui.s.dip(pad + body + ui.px(gap::BLOCK) + ui.px(size::DEFAULT) + pad)
    }

    fn done(&mut self, h: &mut Host, r: Option<usize>) {
        if self.answer.get().is_none() {
            self.answer.set(Some(r));
        }
        // SAFETY: our window; closed outside this handler.
        unsafe { PostMessageW(h.hwnd, WM_CLOSE, 0, 0) };
    }
}

impl View for DialogView {
    fn build(&mut self, ui: &mut Ui) {
        let p = ui.th.p;
        let b = ui.bounds();
        ui.fill(b, p.surface, 0);
        ui.stroke(b, p.border, 0);
        let t = if ui.motion {
            ease::out((ui.now - self.opened).as_secs_f32() * 1000.0 / dur::BASE as f32)
        } else {
            1.0
        };
        if t < 1.0 {
            ui.alpha(t);
            ui.xform(0.0, 0.0, APPEAR_SCALE + (1.0 - APPEAR_SCALE) * t, b);
        }
        let pad = ui.px(gap::WINDOW);
        let mut c = Col::new(b.inset(pad), 0);
        let bh = ui.px(size::DEFAULT);
        let br = c.bottom(bh);
        let mut row = Row::new(c.rest, ui.px(gap::FIELD));
        let a = ui.px(size::AVATAR);
        let ar = row.left(a).top_part(a);
        let (bg, fg, ic) = match self.kind {
            Kind::Info | Kind::Question => (p.accent_soft, p.accent, Icon::Info),
            Kind::Warning => (p.warning_soft, p.warning, Icon::Alert),
            Kind::Error => (p.danger_soft, p.danger, Icon::Alert),
        };
        ui.fill(ar, bg, ui.px(radius::MD));
        let isz = ui.px(icon::S);
        ui.icon(ar.center(isz, isz), ic, fg);
        let mut tc = Col::new(row.rest, ui.px(gap::INLINE));
        let r1 = tc.next(ui.line(ts::SUBTITLE));
        ui.text_clip(r1, &self.title, ts::SUBTITLE, p.text, Align::Left);
        let th = ui.text_h(&self.text, ts::SMALL, tc.rest.w);
        let r2 = tc.next(th);
        ui.text_wrap(r2, &self.text, ts::SMALL, p.text3);
        let mut brow = Row::new(br, ui.px(gap::INLINE));
        let n = self.buttons.len();
        for (i, (l, k)) in self.buttons.iter().enumerate().rev() {
            let w = Self::button_w(ui, l);

            let r = brow.right(w);
            let kind = if i + 1 == n && *k == Btn::Secondary {
                Btn::Primary
            } else {
                *k
            };
            ui.button(BTN + i as Id, r, l, kind, None, ts::BODY_STRONG, true);
        }
        if t < 1.0 {
            ui.unxform();
            ui.unalpha();
        }
    }

    fn animating(&self, now: Instant) -> bool {
        (now - self.opened).as_millis() < u128::from(dur::BASE)
    }

    fn background(&self, th: &Theme) -> Color {
        th.p.surface
    }

    fn draggable(&self) -> bool {
        true
    }

    fn event(&mut self, h: &mut Host, ev: Ev) -> bool {
        match ev {
            Ev::Click(id) if id >= BTN => self.done(h, Some((id - BTN) as usize)),
            Ev::Key(vk) if vk == u32::from(VK_ESCAPE) => self.done(h, None),
            Ev::Key(vk) if vk == u32::from(VK_RETURN) && h.focus.is_none() => {
                let n = self.buttons.len();
                self.done(h, n.checked_sub(1));
            }
            Ev::Close => {
                if self.answer.get().is_none() {
                    self.answer.set(Some(None));
                }
                return true;
            }
            _ => return false,
        }
        true
    }
}

/// Shows the dialog over `owner` and waits for the answer.
pub fn ask(
    owner: HWND,
    kind: Kind,
    title: &str,
    text: &str,
    buttons: &[(&str, Btn)],
) -> Option<usize> {
    let view = DialogView::new(kind, title, text, buttons);
    let answer = Rc::clone(&view.answer);
    let tx = super::gfx::text().ok()?;
    // SAFETY: plain query.
    let dpi = if owner.is_null() {
        96
    } else {
        unsafe { windows_sys::Win32::UI::HiDpi::GetDpiForWindow(owner) }.max(96)
    };
    let probe = Ui::new(
        super::layout::Scale::new(dpi),
        host::current_theme(),
        0,
        0,
        &tx,
    );
    let wid = view.width(&probe);
    let hgt = view.height(&probe, wid);
    let spec = Spec {
        class: "ArchDeskDialog",
        title,
        style: WS_POPUP,
        // Without an owner (host-side questions) stay above other windows.
        ex: if owner.is_null() { WS_EX_TOPMOST } else { 0 },
        size: (wid, hgt),
        owner,
        drop_shadow: true,
        center: true,
    };
    let hwnd = host::create(&spec, Box::new(view));
    if hwnd.is_null() {
        return None;
    }
    let pref: i32 = 2;
    // SAFETY: our dialog; documented DWM attribute.
    unsafe {
        windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute(
            hwnd,
            33,
            (&raw const pref).cast(),
            4,
        );
    }
    run_modal(hwnd, owner, || answer.get().is_some());
    answer.get().flatten()
}

/// Local message loop for our window `hwnd` until `done()` or the window is
/// gone; a WM_QUIT seen here is re-posted for the outer loop.
pub(super) fn pump_until(hwnd: HWND, done: impl Fn() -> bool) {
    // SAFETY: standard message loop on this thread; `hwnd` is only queried.
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while !done() && IsWindow(hwnd) != 0 {
            let r = GetMessageW(&mut msg, null_mut(), 0, 0);
            if r <= 0 {
                if r == 0 {
                    PostQuitMessage(msg.wParam as i32);
                }
                break;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Shows our window `hwnd` modally over `owner` (null = none; disabled while
/// it runs), pumps messages until `done()`, re-enables and activates the
/// owner, then destroys `hwnd` if it still exists.
pub(super) fn run_modal(hwnd: HWND, owner: HWND, done: impl Fn() -> bool) {
    // SAFETY: our window; owner disabled while it runs (re-enabled below).
    unsafe {
        if !owner.is_null() {
            EnableWindow(owner, 0);
        }
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
    }
    pump_until(hwnd, done);
    // SAFETY: as above; the modal loop has ended.
    unsafe {
        if !owner.is_null() {
            EnableWindow(owner, 1);
            SetForegroundWindow(owner);
        }
        if IsWindow(hwnd) != 0 {
            DestroyWindow(hwnd);
        }
    }
}

/// Yes / No question (default: No unless yes_default).
pub fn confirm(owner: HWND, text: &str) -> bool {
    use crate::strings::{S, tr};
    ask(
        owner,
        Kind::Question,
        "ArchDesk",
        text,
        &[(tr(S::No), Btn::Secondary), (tr(S::Yes), Btn::Primary)],
    ) == Some(1)
}

/// Error / information with a single OK.
pub fn info(owner: HWND, kind: Kind, title: &str, text: &str) {
    let ok = crate::strings::tr(crate::strings::S::Close);
    let _ = ask(owner, kind, title, text, &[(ok, Btn::Primary)]);
}

/// Demo dialog for snapshots.
pub fn demo() -> DialogView {
    let mut v = DialogView::new(
        Kind::Warning,
        crate::strings::tr(crate::strings::S::FmConflictTitle),
        &crate::strings::trf(crate::strings::S::FmExistsShort, &["3"]),
        &[
            (crate::strings::tr(crate::strings::S::Cancel), Btn::Ghost),
            (
                crate::strings::tr(crate::strings::S::ConflictSkip),
                Btn::Secondary,
            ),
            (
                crate::strings::tr(crate::strings::S::FmKeepBothShort),
                Btn::Secondary,
            ),
            (
                crate::strings::tr(crate::strings::S::ConflictOverwrite),
                Btn::Primary,
            ),
        ],
    );
    v.opened = Instant::now() - std::time::Duration::from_secs(5);
    v
}
