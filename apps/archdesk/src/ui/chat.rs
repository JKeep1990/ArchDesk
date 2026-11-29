//! Chat (E): a live-stream-style panel. Controller: docked inside the
//! session window on the right (the video area shrinks; thin splitter;
//! slide in/out). Host: a compact popup near the tray with the same view.
//! Grouped bubbles (own on the right in the accent colour, remote on the
//! left), timestamps at group edges, day separators, system lines, a "new
//! messages" pill when scrolled up, a growing input (Enter sends,
//! Shift+Enter = new line).

use std::ptr::null_mut;
use std::sync::atomic::{AtomicI32, Ordering};
use std::time::Instant;

use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_RETURN, VK_SHIFT};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::host::{self, Ev, Host, Spec, View};
use super::icons::Icon;
use super::layout::{Col, Rect, Row};
use super::scene::{Align, Btn, HitKind, Id, Ui};
use super::theme::{Color, Theme, dur, ease, gap, radius, size, sp, ts};
use crate::strings::{S, tr, trf};

const CLOSE: Id = 1;
const SEND: Id = 2;
const F_INPUT: Id = 3;
const PILL: Id = 4;
const SPLIT: Id = 5;
const PIN: Id = 6;
/// Unread badge pulse (host popup), ms.
const PULSE_MS: u32 = 1200;

/// Panel width limits (DIP).
pub const MIN_W: i32 = 240;
pub const MAX_W: i32 = 560;
pub const DEFAULT_W: i32 = 320;
/// Messages of one sender closer than this form a group.
const GROUP: u64 = 120_000;
/// Input grows up to this many lines.
const MAX_LINES: usize = 5;

#[derive(Clone, Debug, PartialEq)]
pub struct ChatMsg {
    pub mine: bool,
    pub system: bool,
    pub text: String,
    /// Local time, ms since the epoch (for times / day separators).
    pub at_ms: u64,
}

/// Local wall clock (ms, local time zone) for display.
pub fn local_ms() -> u64 {
    // SAFETY: plain out-param query.
    let st = unsafe {
        let mut st = std::mem::zeroed();
        windows_sys::Win32::System::SystemInformation::GetLocalTime(&mut st);
        st
    };
    let st: windows_sys::Win32::Foundation::SYSTEMTIME = st;
    // Days since 1970-01-01 (civil -> days, H. Hinnant).
    let (y, m, d) = (
        i64::from(st.wYear),
        i64::from(st.wMonth),
        i64::from(st.wDay),
    );
    let y2 = if m <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400
        + i64::from(st.wHour) * 3600
        + i64::from(st.wMinute) * 60
        + i64::from(st.wSecond);
    secs.max(0) as u64 * 1000 + u64::from(st.wMilliseconds)
}

fn hhmm(ms: u64) -> String {
    let s = ms / 1000;
    format!("{:02}:{:02}", s / 3600 % 24, s / 60 % 60)
}

fn day_of(ms: u64) -> u64 {
    ms / 86_400_000
}

pub struct ChatView {
    pub peer: String,
    pub online: bool,
    pub msgs: Vec<ChatMsg>,
    pub draft: String,
    /// Distance from the bottom of the list (px); 0 = following new messages.
    pub scroll: i32,
    /// Messages that arrived while scrolled up.
    pub unseen: u32,
    /// Typed and sent since the last [`take_sent`].
    pub outbox: Vec<String>,
    /// Docked in the session window (has a splitter, no own frame).
    pub docked: bool,
    /// Panel width (DIP) and slide state.
    pub width: i32,
    pub shown: bool,
    pub slide_at: Option<Instant>,
    pub hide_req: bool,
    content_h: i32,
    list_h: i32,
    edit_focus: bool,
    /// Host popup: messages since the user last looked (badge) and its pulse.
    pub badge: u32,
    pub pulse_at: Option<Instant>,
    /// Host popup: stays above other windows (pin toggle in the header).
    pub pinned: bool,
    /// The peer is typing (shown for [`TYPING_MS`] after the last signal).
    pub peer_typing: Option<Instant>,
    /// We typed since the last [`Panel::take_typing`] (sent as a signal).
    pub typing_out: bool,
}

/// "typing..." stays this long after the last signal (signals come every 2 s).
pub const TYPING_MS: u64 = 3200;
const T_TYPING: u32 = 1;

impl ChatView {
    pub fn new(peer: &str, docked: bool) -> ChatView {
        ChatView {
            peer: peer.to_owned(),
            online: true,
            msgs: Vec::new(),
            draft: String::new(),
            scroll: 0,
            unseen: 0,
            outbox: Vec::new(),
            docked,
            width: DEFAULT_W,
            shown: false,
            slide_at: None,
            hide_req: false,
            content_h: 0,
            list_h: 0,
            edit_focus: false,
            badge: 0,
            pulse_at: None,
            pinned: true,
            peer_typing: None,
            typing_out: false,
        }
    }

    pub fn push(&mut self, m: ChatMsg) {
        if !m.mine && self.scroll > 0 {
            self.unseen += 1;
        }
        self.msgs.push(m);
    }

    /// Slide progress 0 (hidden) ..= 1 (shown).
    pub fn slide(&self, now: Instant, motion: bool) -> f32 {
        let k = match self.slide_at {
            Some(t) if motion => (now.saturating_duration_since(t).as_secs_f32() * 1000.0
                / dur::BASE as f32)
                .min(1.0),
            _ => 1.0,
        };
        let k = ease::out(k);
        if self.shown { k } else { 1.0 - k }
    }

    pub fn typing_shown(&self, now: Instant) -> bool {
        self.peer_typing
            .is_some_and(|t| now.saturating_duration_since(t).as_millis() < u128::from(TYPING_MS))
    }

    /// The peer signalled typing: show it, repaint when it expires.
    pub fn on_peer_typing(&mut self, h: &mut Host) {
        self.peer_typing = Some(Instant::now());
        h.after(T_TYPING, TYPING_MS as u32 + 50);
        h.invalidate();
    }

    /// Badge pulse 1 -> 0 (three soft beats), 0 when idle.
    fn pulse(&self, now: Instant, motion: bool) -> f32 {
        let Some(t) = self.pulse_at else { return 0.0 };
        let ms = now.saturating_duration_since(t).as_millis() as f32;
        if !motion || ms >= PULSE_MS as f32 {
            return 0.0;
        }
        let beat = PULSE_MS as f32 / 3.0;
        1.0 - (ms % beat) / beat
    }

    fn send(&mut self, h: &mut Host) {
        self.badge = 0;
        let text = self.draft.trim().to_owned();
        if text.is_empty() {
            return;
        }
        self.outbox.push(text.clone());
        self.msgs.push(ChatMsg {
            mine: true,
            system: false,
            text,
            at_ms: local_ms(),
        });
        self.draft.clear();
        self.scroll = 0;
        h.set_text(F_INPUT, "");
        h.invalidate();
    }

    /// Message layout: bubbles (rect, index, group start, group end), day
    /// separators (y, label) and the content height; y is from the list top.
    #[allow(clippy::type_complexity)]
    fn layout(
        &self,
        ui: &Ui,
        area: Rect,
    ) -> (Vec<(Rect, usize, bool, bool)>, Vec<(i32, String)>, i32) {
        let pad = ui.px(gap::CONTROL_X);
        let inner_w = area.w - 2 * pad;
        let max_w = inner_w * 3 / 4;
        let (bx, by) = (ui.px(gap::CONTROL_X), ui.px(sp::S8));
        let n = self.msgs.len();
        // Pass 1: group boundaries.
        let starts: Vec<bool> = (0..n)
            .map(|i| {
                let m = &self.msgs[i];
                i == 0 || {
                    let p = &self.msgs[i - 1];
                    p.mine != m.mine
                        || p.system
                        || m.system
                        || day_of(p.at_ms) != day_of(m.at_ms)
                        || m.at_ms.saturating_sub(p.at_ms) > GROUP
                }
            })
            .collect();
        // Pass 2: positions.
        let mut out = Vec::new();
        let mut days = Vec::new();
        let mut y = pad;
        for (i, m) in self.msgs.iter().enumerate() {
            let new_day = i == 0 || day_of(self.msgs[i - 1].at_ms) != day_of(m.at_ms);
            if new_day {
                if i > 0 {
                    y += ui.px(gap::INLINE);
                }
                days.push((y, day_label(m.at_ms)));
                y += ui.line(ts::CAPTION) + ui.px(gap::INLINE);
            } else if starts[i] {
                y += ui.px(gap::CONTROL_X);
            } else {
                y += ui.px(gap::TIGHT);
            }
            let end = i + 1 == n || starts[i + 1];
            let st = if m.system { ts::CAPTION } else { ts::SMALL };
            let wrap_w = if m.system { inner_w } else { max_w - 2 * bx };
            let tw = ui.text_w(&m.text, st).min(wrap_w);
            let th = ui.text_h(&m.text, st, wrap_w.max(1));
            let (bw, bh) = if m.system {
                (inner_w, th)
            } else {
                (tw + 2 * bx, th + 2 * by)
            };
            let x = if m.system || !m.mine {
                area.x + pad
            } else {
                area.right() - pad - bw
            };
            out.push((Rect::new(x, y, bw, bh), i, starts[i], end));
            y += bh;
            if end && !m.system {
                y += ui.line(ts::CAPTION);
            }
        }
        (out, days, y + pad)
    }
}
fn day_label(ms: u64) -> String {
    let today = day_of(local_ms());
    let d = day_of(ms);
    if d == today {
        tr(S::ChatToday).into()
    } else if d + 1 == today {
        tr(S::ChatYesterday).into()
    } else {
        crate::fileman::fmt_time(ms).chars().take(10).collect()
    }
}

impl View for ChatView {
    fn build(&mut self, ui: &mut Ui) {
        let p = ui.th.p;
        let b = ui.bounds();
        ui.fill(b, p.window, 0);
        if self.docked {
            ui.vline(0, 0, ui.h, p.divider);
            // Thin splitter (drag to resize the panel).
            ui.hit(
                SPLIT,
                Rect::new(0, 0, ui.px(sp::S4), ui.h),
                HitKind::Slider,
                true,
            );
        }
        let mut c = Col::new(b, 0);
        // Header: dot + peer + close.
        let hh = ui.px(size::ROW) - ui.px(sp::S8);
        let head = c.next(hh);
        ui.hline(0, head.bottom() - ui.s.hair(), ui.w, p.divider);
        let mut row = Row::new(
            head.pad(ui.px(gap::ROW_X), 0, ui.px(gap::CONTROL_X), 0),
            ui.px(gap::INLINE),
        );
        let d = ui.px(size::DOT);
        let dr = row.left_item(d, d);
        ui.dot(
            dr.cx(),
            dr.cy(),
            d,
            if self.online { p.success } else { p.text5 },
        );
        let ib = ui.px(size::COMPACT);
        let cr = row.right_item(ib, ib);
        ui.icon_button(
            CLOSE,
            cr,
            Icon::Close,
            Btn::Ghost,
            true,
            Some(tr(S::ChatHide)),
            0.0,
        );
        if !self.docked {
            // Host popup: pin (always on top) and the unread badge.
            let pr = row.right_item(ib, ib);
            ui.icon_button(
                PIN,
                pr,
                Icon::Pin,
                if self.pinned {
                    Btn::Secondary
                } else {
                    Btn::Ghost
                },
                true,
                Some(tr(if self.pinned {
                    S::ChatUnpinTip
                } else {
                    S::ChatPinTip
                })),
                0.0,
            );
            if self.badge > 0 {
                let label = self.badge.min(99).to_string();
                let bh = ui.px(size::DOT) + ui.px(sp::S8) + ui.px(sp::S4);
                let bw = (ui.text_w(&label, ts::CAPTION) + ui.px(sp::S8)).max(bh);
                let br = row.right_item(bw, bh);
                let k = self.pulse(ui.now, ui.motion);
                if k > 0.0 {
                    let g = (k * ui.px(sp::S4) as f32) as i32;
                    ui.fill(br.inset(-g), p.accent.alpha(0.25 * k), radius::FULL);
                }
                ui.fill(br, p.accent, radius::FULL);
                ui.text_mid(br, &label, ts::CAPTION, p.on_accent, Align::Center);
            }
        }
        let mut tc = Col::new(
            row.rest
                .vcenter(ui.line(ts::BODY_STRONG) + ui.line(ts::CAPTION)),
            0,
        );
        let t1 = tc.next(ui.line(ts::BODY_STRONG));
        let t2 = tc.next(ui.line(ts::CAPTION));
        ui.text_clip(t1, tr(S::Chat), ts::BODY_STRONG, p.text, Align::Left);
        if self.typing_shown(ui.now) {
            ui.text_clip(t2, tr(S::ChatTyping), ts::CAPTION, p.accent, Align::Left);
        } else {
            ui.text_clip(t2, &self.peer, ts::CAPTION, p.text5, Align::Left);
        }
        // Input (grows with lines).
        let lines = self.draft.lines().count().clamp(1, MAX_LINES) as i32
            + i32::from(self.draft.ends_with('\n') && self.draft.lines().count() < MAX_LINES);
        let lh = ui.line(ts::SMALL);
        let pad = ui.px(gap::CONTROL_X);
        let field_h = (lines * lh + 2 * ui.px(sp::S8)).max(ui.px(size::DEFAULT));
        let input = c.bottom(field_h + 2 * pad);
        ui.hline(0, input.y, ui.w, p.divider);
        let mut ir = Row::new(input.inset(pad), ui.px(gap::INLINE));
        let sb = ui.px(size::DEFAULT);
        let send_r = ir.right(sb).bottom_part(sb);
        ui.icon_button(
            SEND,
            send_r,
            Icon::Arrow,
            Btn::Primary,
            !self.draft.trim().is_empty(),
            Some(tr(S::ChatSend)),
            0.0,
        );
        ui.field_ml(
            F_INPUT,
            ir.rest,
            &self.draft,
            tr(S::ChatPlaceholder),
            ts::SMALL,
            self.edit_focus,
        );
        ui.tip(F_INPUT, tr(S::TipChatInput));
        // Message list.
        let area = c.rest;
        self.list_h = area.h;
        ui.clip(area);
        let (bubbles, days, total) = self.layout(ui, area);
        self.content_h = total;
        let max = (total - area.h).max(0);
        self.scroll = self.scroll.clamp(0, max);
        if self.scroll == 0 {
            self.unseen = 0;
        }
        let top = area.y - (max - self.scroll);
        let top = if total < area.h {
            area.bottom() - total
        } else {
            top
        };
        if self.msgs.is_empty() {
            ui.text_mid(area, tr(S::ChatEmpty), ts::SMALL, p.text5, Align::Center);
        }
        for (y, label) in &days {
            let r = Rect::new(area.x, top + y, area.w, ui.line(ts::CAPTION));
            ui.text(r, label, ts::CAPTION_STRONG, p.text5, Align::Center);
        }
        for (r, i, _start, end) in &bubbles {
            let m = &self.msgs[*i];
            let r = r.offset(0, top);
            if r.bottom() < area.y || r.y > area.bottom() + ui.line(ts::CAPTION) {
                continue;
            }
            if m.system {
                ui.text_wrap(r, &m.text, ts::CAPTION, p.text5);
                continue;
            }
            let (bg, fg) = if m.mine {
                (p.accent, p.on_accent)
            } else {
                (if ui.th.dark { p.surface } else { p.control }, p.text)
            };
            ui.fill(r, bg, ui.px(radius::LG));
            let tr_ = r.inset_xy(ui.px(gap::CONTROL_X), ui.px(sp::S8));
            ui.text_wrap(tr_, &m.text, ts::SMALL, fg);
            if *end {
                let tr2 = Rect::new(
                    area.x + pad,
                    r.bottom(),
                    area.w - 2 * pad,
                    ui.line(ts::CAPTION),
                );
                let al = if m.mine { Align::Right } else { Align::Left };
                ui.text(tr2, &hhmm(m.at_ms), ts::CAPTION, p.text5, al);
            }
        }
        ui.unclip();
        ui.scrollbar(area, total, max - self.scroll);
        // "New messages" pill while scrolled up.
        if self.unseen > 0 && self.scroll > 0 {
            let label = trf(S::ChatNew, &[&self.unseen.to_string()]);
            let w = ui.grid_up(ui.text_w(&label, ts::SMALL_STRONG) + 2 * ui.px(gap::FIELD));
            let ph = ui.px(size::COMPACT) - ui.px(sp::S4);
            let r = Rect::new(area.cx() - w / 2, area.bottom() - ph - pad, w, ph);
            ui.shadow(r, ph / 2, ui.px(sp::S8), ui.px(sp::S4), p.shadow);
            ui.fill(r, p.accent, radius::FULL);
            ui.text_mid(r, &label, ts::SMALL_STRONG, p.on_accent, Align::Center);
            ui.hit(PILL, r, HitKind::Button, true);
        }
    }

    fn background(&self, th: &Theme) -> Color {
        th.p.window
    }

    fn animating(&self, now: Instant) -> bool {
        self.pulse_at
            .is_some_and(|t| now.saturating_duration_since(t).as_millis() < u128::from(PULSE_MS))
    }

    fn min_size(&self) -> (i32, i32) {
        if self.docked { (0, 0) } else { (MIN_W, 320) }
    }

    fn title(&self) -> Option<String> {
        (!self.docked).then(|| trf(S::ChatTitle, &[&self.peer]))
    }

    fn event(&mut self, h: &mut Host, ev: Ev) -> bool {
        match ev {
            Ev::Click(CLOSE) => {
                self.hide_req = true;
                if !self.docked {
                    // SAFETY: our popup.
                    unsafe { ShowWindow(h.hwnd, SW_HIDE) };
                }
            }
            Ev::Click(SEND) => self.send(h),
            Ev::Click(PIN) => {
                self.pinned = !self.pinned;
                set_topmost(h.hwnd, self.pinned);
                h.invalidate();
            }
            Ev::Click(PILL) => {
                self.scroll = 0;
                self.unseen = 0;
                h.invalidate();
            }
            // Enter from the input: also when focus was set programmatically
            // (panel just opened) and no EditFocus event arrived yet.
            Ev::Key(vk)
                if vk == u32::from(VK_RETURN) && (self.edit_focus || h.edit_focused(F_INPUT)) =>
            {
                self.edit_focus = true;
                // Shift+Enter inserts a new line inside the EDIT itself.
                // SAFETY: trivial query.
                if unsafe { GetKeyState(i32::from(VK_SHIFT)) } >= 0 {
                    self.send(h);
                }
            }
            Ev::Timer(T_TYPING) => h.invalidate(),
            Ev::EditChanged(F_INPUT, t) => {
                if !t.trim().is_empty() {
                    self.typing_out = true;
                }
                let grew = t.lines().count() != self.draft.lines().count();
                self.draft = t;
                if grew {
                    h.invalidate();
                } else {
                    // Only the send button changes: still a cheap repaint.
                    h.invalidate();
                }
            }
            Ev::EditFocus(F_INPUT, on) => {
                self.edit_focus = on;
                if on {
                    self.badge = 0;
                }
                h.invalidate();
            }
            Ev::Wheel(delta, _) => {
                let step = h.s.px(size::ROW);
                let max = (self.content_h - self.list_h).max(0);
                self.scroll = (self.scroll + delta * step / 120).clamp(0, max);
                h.invalidate();
            }
            Ev::Drag(SPLIT, x) => {
                // Dragging the left edge: the panel grows to the left.
                let w = (h.s.dip(h.client_size().0 - x)).clamp(MIN_W, MAX_W);
                if w != self.width {
                    self.width = w;
                    PANEL_W.store(w, Ordering::Relaxed);
                    relayout(h.hwnd, self.width, 1.0);
                }
            }
            Ev::Close => {
                self.hide_req = true;
                if !self.docked {
                    save_popup_rect(h.hwnd);
                }
                // SAFETY: our popup.
                unsafe { ShowWindow(h.hwnd, SW_HIDE) };
                return false;
            }
            _ => return false,
        }
        true
    }
}

/// Panel width (DIP) now and as stored in `[ui] chat_width` (any thread:
/// the session viewer runs on its own).
static PANEL_W: AtomicI32 = AtomicI32::new(DEFAULT_W);
static SAVED_W: AtomicI32 = AtomicI32::new(DEFAULT_W);

/// `[ui] chat_width` from the config (0 / out of range = default).
pub fn set_saved_width(w: u32) {
    let w = i32::try_from(w).unwrap_or(DEFAULT_W);
    let w = if (MIN_W..=MAX_W).contains(&w) {
        w
    } else {
        DEFAULT_W
    };
    SAVED_W.store(w, Ordering::Relaxed);
    PANEL_W.store(w, Ordering::Relaxed);
}

/// The width the user dragged to, when it differs from the stored one.
pub fn unsaved_width() -> Option<u32> {
    let w = PANEL_W.load(Ordering::Relaxed);
    (w != SAVED_W.load(Ordering::Relaxed)).then_some(w as u32)
}

/// Places a docked panel at the right edge of its parent and tells the
/// renderer to keep the video left of it.
/// Session window that owns a docked panel.
pub fn owner_of(panel: HWND) -> HWND {
    // SAFETY: plain query.
    unsafe { GetWindow(panel, GW_OWNER) }
}

/// Screen rectangle the panel covers: the right part of the owner's client
/// area (None when the owner is minimised or the panel is slid out).
pub fn panel_rect(owner: HWND, width_dip: i32, slide: f32) -> Option<Rect> {
    // SAFETY: plain window geometry queries.
    unsafe {
        if IsIconic(owner) != 0 {
            return None;
        }
        let mut r: RECT = std::mem::zeroed();
        GetClientRect(owner, &mut r);
        let mut o = windows_sys::Win32::Foundation::POINT { x: 0, y: 0 };
        windows_sys::Win32::Graphics::Gdi::ClientToScreen(owner, &mut o);
        let dpi = windows_sys::Win32::UI::HiDpi::GetDpiForWindow(owner).max(96);
        let w = (width_dip as f32 * dpi as f32 / 96.0 * slide).round() as i32;
        let (pw, ph) = (r.right - r.left, r.bottom - r.top);
        let w = w.min(pw / 2);
        (w > 0 && ph > 0).then(|| Rect::new(o.x + pw - w, o.y, w, ph))
    }
}

/// Places the docked panel over the right edge of the session window's
/// client area (an owned popup: always composited above the video swap
/// chain) and keeps the video left of it.
pub fn relayout(panel: HWND, width_dip: i32, slide: f32) {
    let owner = owner_of(panel);
    let r = panel_rect(owner, width_dip, slide);
    // SAFETY: plain window geometry on our windows.
    unsafe {
        match r {
            Some(r) => {
                SetWindowPos(
                    panel,
                    null_mut(),
                    r.x,
                    r.y,
                    r.w,
                    r.h,
                    SWP_NOZORDER | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
                windows_sys::Win32::Graphics::Gdi::InvalidateRect(panel, std::ptr::null(), 0);
            }
            None => {
                ShowWindow(panel, SW_HIDE);
            }
        }
    }
    let inset = r.map_or(0, |r| r.w);
    archdesk_media_win::win::render::Renderer::set_right_inset(inset.max(0) as u32);
}

/// Docked panel (owned popup over the session window's right edge).
pub struct Panel {
    pub hwnd: HWND,
    last: (f32, i32, (i32, i32, i32, i32)),
    /// Put the caret into the input as soon as the panel is on screen (it
    /// slides in from zero width: focusing while hidden does nothing).
    want_focus: bool,
}

impl Panel {
    pub fn new(parent: HWND, peer: &str) -> Option<Panel> {
        let mut v = ChatView::new(peer, true);
        v.width = PANEL_W.load(Ordering::Relaxed);
        let spec = Spec {
            class: "ArchDeskChatPanel",
            title: "",
            // An owned popup, not a child: child windows are not reliably
            // composited over a flip-model swap chain (the panel stayed blank).
            style: WS_POPUP,
            ex: WS_EX_TOOLWINDOW,
            size: (v.width, 400),
            owner: parent,
            drop_shadow: false,
            center: false,
        };
        let hwnd = host::create(&spec, Box::new(v));
        (!hwnd.is_null()).then_some(Panel {
            hwnd,
            last: (-1.0, 0, (0, 0, 0, 0)),
            want_focus: false,
        })
    }

    fn with<R>(&self, f: impl FnOnce(&mut Host, &mut ChatView) -> R) -> Option<R> {
        host::with(self.hwnd, |h, v| {
            (v as &mut dyn std::any::Any)
                .downcast_mut::<ChatView>()
                .map(|c| f(h, c))
        })
        .flatten()
    }

    pub fn visible(&self) -> bool {
        self.with(|_, c| c.shown).unwrap_or(false)
    }

    /// Toolbar toggle: slide in / out.
    pub fn toggle(&mut self) {
        let shown = !self.visible();
        self.set_shown(shown);
    }

    pub fn set_shown(&mut self, on: bool) {
        let opened = self
            .with(|h, c| {
                if c.shown != on {
                    c.shown = on;
                    c.slide_at = Some(Instant::now());
                    if on {
                        c.unseen = 0;
                        h.focus_id(F_INPUT);
                    }
                    on
                } else {
                    false
                }
            })
            .unwrap_or(false);
        self.want_focus = opened || (self.want_focus && on);
    }

    pub fn push(&mut self, m: ChatMsg) {
        self.with(|h, c| {
            if !c.shown && !m.mine && !m.system {
                c.unseen += 1;
            }
            c.push(m);
            h.invalidate();
        });
    }

    /// Unread messages while the panel is hidden or scrolled up.
    pub fn unread(&self) -> u32 {
        self.with(|_, c| c.unseen).unwrap_or(0)
    }

    pub fn take_sent(&mut self) -> Vec<String> {
        self.with(|_, c| std::mem::take(&mut c.outbox))
            .unwrap_or_default()
    }

    /// We typed since the last call (send a typing signal).
    pub fn take_typing(&mut self) -> bool {
        self.with(|_, c| std::mem::take(&mut c.typing_out))
            .unwrap_or(false)
    }

    pub fn peer_typing(&mut self) {
        self.with(|h, c| c.on_peer_typing(h));
    }

    /// Called from the viewer loop: slide animation, parent resizes, close
    /// button. Cheap when nothing changes.
    pub fn tick(&mut self) {
        let Some((slide, w, close)) = self.with(|h, c| {
            let s = c.slide(Instant::now(), h.motion);
            (s, c.width, std::mem::take(&mut c.hide_req))
        }) else {
            return;
        };
        if close {
            self.set_shown(false);
        }
        // Follows the session window (move, resize, fullscreen, minimise).
        let size =
            panel_rect(owner_of(self.hwnd), w, 1.0).map_or((0, 0, 0, 0), |r| (r.x, r.y, r.w, r.h));
        let key = (slide, w, size);
        if key != self.last {
            self.last = key;
            relayout(self.hwnd, w, slide);
        }
        // SAFETY: plain query.
        if self.want_focus && unsafe { IsWindowVisible(self.hwnd) } != 0 {
            let done = self
                .with(|h, _| {
                    if !h.edit_focused(F_INPUT) {
                        h.focus_id(F_INPUT);
                    }
                    h.edit_focused(F_INPUT)
                })
                .unwrap_or(true);
            // Until the EDIT exists (first paint) and really has the focus.
            if done {
                self.want_focus = false;
            }
        }
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        archdesk_media_win::win::render::Renderer::set_right_inset(0);
        if unsaved_width().is_some() {
            // The main window stores it in [ui] chat_width.
            super::post_main(super::WM_APP_CHAT_WIDTH);
        }
        // SAFETY: our window.
        unsafe { DestroyWindow(self.hwnd) };
    }
}

/// Where the host popup remembers its last position/size (`x y w h`, px).
static POPUP_STATE: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);

/// Sets the file that keeps the host popup's rectangle between sessions.
pub fn set_popup_state_file(p: std::path::PathBuf) {
    if let Ok(mut g) = POPUP_STATE.lock() {
        *g = Some(p);
    }
}

fn popup_state_file() -> Option<std::path::PathBuf> {
    POPUP_STATE.lock().ok().and_then(|g| g.clone())
}

/// Parses `x y w h` (px); None when malformed or too small.
pub fn parse_rect(s: &str) -> Option<(i32, i32, i32, i32)> {
    let v: Vec<i32> = s
        .split_whitespace()
        .filter_map(|x| x.parse().ok())
        .collect();
    match v[..] {
        [x, y, w, h] if w >= 100 && h >= 100 => Some((x, y, w, h)),
        _ => None,
    }
}

fn save_popup_rect(hwnd: HWND) {
    let Some(p) = popup_state_file() else { return };
    // SAFETY: plain query on our window.
    let r = unsafe {
        let mut r: RECT = std::mem::zeroed();
        GetWindowRect(hwnd, &mut r);
        r
    };
    let _ = std::fs::write(
        p,
        format!(
            "{} {} {} {}",
            r.left,
            r.top,
            r.right - r.left,
            r.bottom - r.top
        ),
    );
}

fn set_topmost(hwnd: HWND, on: bool) {
    // SAFETY: z-order change of our window, no activation.
    unsafe {
        SetWindowPos(
            hwnd,
            if on { HWND_TOPMOST } else { HWND_NOTOPMOST },
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

/// Host-side chat window: the same themed view as the controller's docked
/// panel in a small resizable window (themed caption), bottom-right of the
/// work area or where the user left it; topmost while the session runs
/// (pin toggle). Created hidden: show it with [`show_popup`].
pub fn popup(peer: &str) -> HWND {
    let mut v = ChatView::new(peer, false);
    v.shown = true;
    let spec = Spec {
        class: "ArchDeskChatPopup",
        title: &trf(S::ChatTitle, &[peer]),
        style: WS_POPUP | WS_CAPTION | WS_SYSMENU | WS_THICKFRAME | WS_MINIMIZEBOX,
        ex: WS_EX_TOPMOST,
        size: (DEFAULT_W, 440),
        owner: null_mut(),
        drop_shadow: false,
        center: false,
    };
    let hwnd = host::create(&spec, Box::new(v));
    if hwnd.is_null() {
        return hwnd;
    }
    let saved = popup_state_file()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| parse_rect(&s));
    // SAFETY: plain geometry calls on our window.
    unsafe {
        let mut wa: RECT = std::mem::zeroed();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, (&raw mut wa).cast(), 0);
        match saved {
            Some((x, y, w, h)) => {
                // Keep it reachable if the monitor layout changed.
                let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
                let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
                let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
                let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
                let x = x.clamp(vx, (vx + vw - w).max(vx));
                let y = y.clamp(vy, (vy + vh - h).max(vy));
                SetWindowPos(hwnd, null_mut(), x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE);
            }
            None => {
                let mut r: RECT = std::mem::zeroed();
                GetWindowRect(hwnd, &mut r);
                let (w, hgt) = (r.right - r.left, r.bottom - r.top);
                let m = 16;
                SetWindowPos(
                    hwnd,
                    null_mut(),
                    wa.right - w - m,
                    wa.bottom - hgt - m,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
    }
    hwnd
}

/// Shows the host popup. `activate`: the user asked for it (tray menu);
/// otherwise (a message arrived) it appears without taking the focus and
/// the unread badge pulses instead.
pub fn show_popup(hwnd: HWND, activate: bool) {
    // SAFETY: our window.
    unsafe {
        if activate {
            ShowWindow(
                hwnd,
                if IsIconic(hwnd) != 0 {
                    SW_RESTORE
                } else {
                    SW_SHOW
                },
            );
            SetForegroundWindow(hwnd);
        } else if IsWindowVisible(hwnd) == 0 {
            ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
    }
    with_view(hwnd, |h, v| {
        if activate {
            v.badge = 0;
            v.pulse_at = None;
            // Ready to type: caret in the input right away.
            h.focus_id(F_INPUT);
        }
        if v.pinned {
            set_topmost(h.hwnd, true);
        }
        h.invalidate();
    });
}

/// A message arrived in the host popup: badge + pulse unless the user is
/// typing in it right now (foreground).
pub fn notify_popup(hwnd: HWND) {
    // SAFETY: plain query.
    let fg = unsafe { GetForegroundWindow() } == hwnd;
    with_view(hwnd, |h, v| {
        if !fg {
            v.badge += 1;
            v.pulse_at = Some(Instant::now());
            h.animate();
        }
        h.invalidate();
    });
    if !fg {
        // Taskbar attention without activation (stops when focused).
        let fi = FLASHWINFO {
            cbSize: size_of::<FLASHWINFO>() as u32,
            hwnd,
            dwFlags: FLASHW_TRAY | FLASHW_TIMERNOFG,
            uCount: 3,
            dwTimeout: 0,
        };
        // SAFETY: valid struct for our window.
        unsafe { FlashWindowEx(&fi) };
    }
}

/// Saves the popup rectangle (called before it is destroyed).
pub fn remember_popup(hwnd: HWND) {
    save_popup_rect(hwnd);
}
/// Runs `f` on the chat view of a popup/panel window.
pub fn with_view<R>(hwnd: HWND, f: impl FnOnce(&mut Host, &mut ChatView) -> R) -> Option<R> {
    host::with(hwnd, |h, v| {
        (v as &mut dyn std::any::Any)
            .downcast_mut::<ChatView>()
            .map(|c| f(h, c))
    })
    .flatten()
}

/// Host popup demo (badge shown) for snapshots.
pub fn demo_host(peer: &str) -> ChatView {
    let mut v = demo(peer);
    v.docked = false;
    v.shown = true;
    v.badge = 2;
    v
}

/// Demo view for snapshots.
pub fn demo(peer: &str) -> ChatView {
    let mut v = ChatView::new(peer, true);
    let now = local_ms();
    // Demo messages follow the UI language (no Russian text in English snapshots).
    let ru = crate::strings::lang() == crate::strings::Lang::Ru;
    let pick = |r: &'static str, e: &'static str| if ru { r } else { e };
    let m = |mine: bool, text: &str, ago_s: u64| ChatMsg {
        mine,
        system: false,
        text: text.into(),
        at_ms: now - ago_s * 1000,
    };
    v.msgs = vec![
        ChatMsg {
            mine: false,
            system: true,
            text: trf(S::ChatConnected, &[peer]),
            at_ms: now - 900_000,
        },
        m(
            false,
            pick(
                "Привет! Можешь показать папку с логами?",
                "Hi! Can you show me the logs folder?",
            ),
            600,
        ),
        m(
            false,
            pick(
                "Она где-то в C:\\ProgramData",
                "It's somewhere in C:\\ProgramData",
            ),
            590,
        ),
        m(
            true,
            pick("Да, открываю сейчас", "Sure, opening it now"),
            540,
        ),
        m(
            true,
            pick(
                "Вот она — смотри файл archdesk.log, там видно ошибку подключения.",
                "Here it is: look at archdesk.log, the connection error is there.",
            ),
            530,
        ),
        m(false, pick("Спасибо 👍", "Thanks 👍"), 60),
    ];
    v.shown = true;
    v.draft = String::new();
    v
}
