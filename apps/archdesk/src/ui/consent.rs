//! Consent dialog (G) on the host: who connects, what is requested, a 30 s
//! timer ring that shrinks smoothly, "Always allow this device", Decline /
//! Allow. Topmost, caption-less (drag anywhere), appears with fade + scale.
//! No answer before the timeout = decline. Runs its own message loop on the
//! calling (session) thread, like the TaskDialog it replaces.

use std::cell::Cell;
use std::ptr::null_mut;
use std::rc::Rc;
use std::time::{Duration, Instant};

use windows_sys::Win32::UI::Input::KeyboardAndMouse::{SetFocus, VK_ESCAPE, VK_RETURN};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::host::{self, Ev, Host, Spec, View};
use super::icons::Icon;
use super::layout::{Col, Rect, Row};
use super::scene::{Align, Btn, HitKind, Id, Prim, Ui};
use super::theme::{APPEAR_SCALE, Color, Theme, dur, ease, gap, icon, radius, size, ts};
use crate::strings::{S, tr};

const ALWAYS: Id = 1;
const NO_PW: Id = 4;
const DENY: Id = 2;
const ALLOW: Id = 3;
/// The "control" chip: click = view only (the host keeps its input).
const INPUT_CHIP: Id = 5;
const T_TIMEOUT: u32 = 1;
const T_TICK: u32 = 2;

pub struct ConsentWin {
    pub peer: String,
    pub started: Instant,
    pub timeout: Duration,
    pub always: bool,
    /// "...and without password" (only with `always`).
    pub no_password: bool,
    /// Allow watching only: remote input is not granted.
    pub view_only: bool,
    /// The answer once given.
    pub answer: Rc<Cell<Option<archdesk_session::ConsentAnswer>>>,
}

impl ConsentWin {
    fn remaining(&self, now: Instant) -> Duration {
        self.timeout
            .saturating_sub(now.saturating_duration_since(self.started))
    }

    fn done(&mut self, h: &mut Host, accept: bool) {
        self.answer.set(Some(archdesk_session::ConsentAnswer {
            accept,
            always: accept && self.always,
            no_password: accept && self.always && self.no_password,
            view_only: accept && self.view_only,
        }));
        // Close via WM_CLOSE: never destroy the window inside its own handler.
        // SAFETY: our window.
        unsafe { PostMessageW(h.hwnd, WM_CLOSE, 0, 0) };
    }
}

impl View for ConsentWin {
    fn build(&mut self, ui: &mut Ui) {
        let p = ui.th.p;
        let b = ui.bounds();
        let appear = if ui.motion {
            ease::out((ui.now - self.started).as_secs_f32() * 1000.0 / dur::BASE as f32)
        } else {
            1.0
        };
        ui.fill(b, p.surface, 0);
        ui.push(Prim::Grad {
            r: b.top_part(ui.px(size::ACCENT_BAR)),
            a: p.accent,
            b: p.accent_end,
            rad: 0,
        });
        ui.stroke(b, p.border, 0);
        if appear < 1.0 {
            ui.alpha(appear);
            ui.xform(0.0, 0.0, APPEAR_SCALE + (1.0 - APPEAR_SCALE) * appear, b);
            ui.scene.hide_edits = true;
        }
        let mut c = Col::new(b.inset(ui.px(gap::WINDOW)), 0);
        // Caller row: avatar, ID + what it wants, timer ring.
        let a = ui.px(size::AVATAR_LG);
        let r1 = c.next_gap(a, ui.px(gap::FIELD));
        let mut row = Row::new(r1, ui.px(gap::FIELD));
        let av = row.left_item(a, a);
        ui.push(Prim::Grad {
            r: av,
            a: p.accent,
            b: p.accent_end,
            rad: ui.px(radius::LG),
        });
        let isz = ui.px(icon::L);
        ui.icon(av.center(isz, isz), Icon::Monitor, Color::WHITE);
        let ring = ui.px(size::TIMER_RING);
        let rr = row.right_item(ring, ring);
        let left = self.remaining(ui.now);
        let frac = left.as_secs_f32() / self.timeout.as_secs_f32().max(1.0);
        let w = ui.px(size::TIMER_STROKE) as f32;
        let (cx, cy) = (
            rr.x as f32 + ring as f32 / 2.0,
            rr.y as f32 + ring as f32 / 2.0,
        );
        let rad = ring as f32 / 2.0 - w / 2.0;
        ui.push(Prim::Arc {
            cx,
            cy,
            rad,
            w,
            c: p.control,
            start: 0.0,
            frac: 1.0,
        });
        let rc = if left.as_secs() < 10 {
            p.warning
        } else {
            p.accent
        };
        ui.push(Prim::Arc {
            cx,
            cy,
            rad,
            w,
            c: rc,
            start: 1.0 - frac,
            frac,
        });
        let secs = left.as_secs() + u64::from(left.subsec_millis() > 0);
        ui.text_mid(rr, &secs.to_string(), ts::MONO_STRONG, rc, Align::Center);
        let mut tc = Col::new(
            row.rest.vcenter(ui.line(ts::SUBTITLE) + ui.line(ts::SMALL)),
            0,
        );
        let t1 = tc.next(ui.line(ts::SUBTITLE));
        let t2 = tc.next(ui.line(ts::SMALL));
        ui.text(t1, &self.peer, ts::SUBTITLE, p.text, Align::Left);
        ui.text(t2, tr(S::ConsentWants), ts::SMALL, p.text4, Align::Left);
        // What is requested.
        let chip_h = ui.px(size::SMALL);
        let r2 = c.next_gap(chip_h, ui.px(gap::FIELD));
        let mut chips = Row::new(r2, ui.px(gap::INLINE));
        let input_chip = if self.view_only {
            (Icon::Eye, S::ViewOnly)
        } else {
            (Icon::Input, S::PermInput)
        };
        for (k, (ic, s)) in [(Icon::Monitor, S::ChipScreen), input_chip]
            .into_iter()
            .enumerate()
        {
            let label = tr(s);
            let cs = ui.px(icon::S);
            let cw = ui.grid_up(
                cs + ui.px(gap::TIGHT) + ui.text_w(label, ts::CAPTION) + 2 * ui.px(gap::INLINE),
            );
            let r = chips.left(cw);
            ui.fill(r, p.sunken, radius::FULL);
            ui.stroke(r, p.border, radius::FULL);
            let mut cr = Row::new(
                r.pad(ui.px(gap::INLINE), 0, ui.px(gap::INLINE), 0),
                ui.px(gap::TIGHT),
            );
            let ir = cr.left_item(cs, cs);
            let col = if k == 1 && self.view_only {
                p.warning
            } else {
                p.text4
            };
            ui.icon(ir, ic, col);
            ui.text_mid(cr.rest, label, ts::CAPTION, col, Align::Left);
            if k == 1 {
                // Click: allow watching only (no remote mouse/keyboard).
                ui.hit(INPUT_CHIP, r, HitKind::Area, true);
                ui.tip(INPUT_CHIP, tr(S::TipConsentViewOnly));
            }
        }
        // Trust checkbox.
        let r3 = c.next(ui.px(size::SMALL));
        let label = tr(S::ConsentAlwaysShort);
        let cw = ui.checkbox_w(label).min(r3.w);
        ui.checkbox(ALWAYS, r3.with_w(cw), label, self.always, true);
        ui.tip(ALWAYS, tr(S::TipConsentAlways));
        // ...and without password (the device key replaces it next time).
        let r4 = c.next_gap(ui.px(size::SMALL), 0);
        let r4 = r4.pad(ui.px(size::SMALL), ui.px(gap::TIGHT), 0, 0);
        let label = tr(S::ConsentNoPassword);
        let cw = ui.checkbox_w(label).min(r4.w);
        ui.checkbox(NO_PW, r4.with_w(cw), label, self.no_password, self.always);
        ui.tip(NO_PW, tr(S::TipNoPassword));
        // Actions at the bottom.
        let bh = ui.px(size::DEFAULT);
        let rb = Rect::new(c.rest.x, b.bottom() - ui.px(gap::WINDOW) - bh, c.rest.w, bh);
        // Two equal buttons on the grid; the window width keeps the gap at 8.
        let u = ui.s.unit();
        let half = (rb.w - ui.px(gap::INLINE)) / 2 / u * u;
        let r_deny = Rect::new(rb.x, rb.y, half, bh);
        let r_allow = Rect::new(rb.right() - half, rb.y, half, bh);
        ui.button(
            DENY,
            r_deny,
            tr(S::DenyBtn),
            Btn::DangerSoft,
            None,
            ts::BODY_STRONG,
            true,
        );
        ui.button(
            ALLOW,
            r_allow,
            tr(S::AllowShort),
            Btn::Primary,
            None,
            ts::BODY_STRONG,
            true,
        );
        if appear < 1.0 {
            ui.unxform();
            ui.unalpha();
        }
    }

    fn animating(&self, _now: Instant) -> bool {
        // The ring shrinks continuously while the dialog is open (short-lived).
        true
    }

    fn background(&self, th: &Theme) -> Color {
        th.p.surface
    }

    fn draggable(&self) -> bool {
        true
    }

    fn event(&mut self, h: &mut Host, ev: Ev) -> bool {
        match ev {
            Ev::Click(ALWAYS) => {
                self.always = !self.always;
                if !self.always {
                    self.no_password = false;
                }
                h.invalidate();
            }
            Ev::Click(INPUT_CHIP) => {
                self.view_only = !self.view_only;
                h.invalidate();
            }
            Ev::Click(NO_PW) => {
                self.no_password = !self.no_password;
                h.invalidate();
            }
            Ev::Click(DENY) => self.done(h, false),
            Ev::Click(ALLOW) => self.done(h, true),
            Ev::Key(vk) if vk == u32::from(VK_ESCAPE) => self.done(h, false),
            Ev::Key(vk) if vk == u32::from(VK_RETURN) && h.focus.is_none() => self.done(h, false),
            Ev::Timer(T_TIMEOUT) => self.done(h, false),
            Ev::Timer(T_TICK) => {
                h.invalidate();
                h.after(T_TICK, 1000);
            }
            Ev::Close => {
                if self.answer.get().is_none() {
                    self.answer
                        .set(Some(archdesk_session::ConsentAnswer::default()));
                }
                return true;
            }
            _ => return false,
        }
        true
    }
}

/// Shows the dialog and blocks until answered.
pub fn ask(peer: &str, timeout: Duration) -> archdesk_session::ConsentAnswer {
    let answer = Rc::new(Cell::new(None));
    let view = ConsentWin {
        peer: peer.to_owned(),
        started: Instant::now(),
        timeout,
        always: false,
        no_password: false,
        view_only: false,
        answer: Rc::clone(&answer),
    };
    let spec = Spec {
        class: "ArchDeskConsent",
        title: tr(S::ConsentTitle),
        style: WS_POPUP,
        ex: WS_EX_TOPMOST,
        size: super::theme::win::CONSENT,
        owner: null_mut(),
        drop_shadow: true,
        center: false,
    };
    let hwnd = host::create(&spec, Box::new(view));
    if hwnd.is_null() {
        return archdesk_session::ConsentAnswer::default();
    }
    host::with(hwnd, |h, _| {
        h.after(
            T_TIMEOUT,
            timeout.as_millis().min(u128::from(u32::MAX)) as u32,
        );
        h.after(T_TICK, 1000);
    });
    // Rounded corners on Windows 11 (ignored elsewhere).
    let pref: i32 = 2;
    // SAFETY: documented DWM attribute; our window; standard message loop.
    unsafe {
        windows_sys::Win32::Graphics::Dwm::DwmSetWindowAttribute(
            hwnd,
            33,
            (&raw const pref).cast(),
            4,
        );
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        SetFocus(hwnd);
    }
    super::dialog::pump_until(hwnd, || answer.get().is_some());
    // SAFETY: our window; the loop has ended.
    unsafe {
        if IsWindow(hwnd) != 0 {
            DestroyWindow(hwnd);
        }
    }
    answer.get().unwrap_or_default()
}

/// Demo dialog for snapshots (`secs_left` on the ring).
pub fn demo(secs_left: u64) -> ConsentWin {
    let timeout = Duration::from_secs(30);
    ConsentWin {
        peer: "541 209 033".into(),
        started: Instant::now() - (timeout - Duration::from_secs(secs_left)),
        timeout,
        always: false,
        no_password: false,
        view_only: false,
        answer: Rc::new(Cell::new(None)),
    }
}
