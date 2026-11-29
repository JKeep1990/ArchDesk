//! Generic in-window toasts (J): themed cards in the bottom-right corner of
//! the session window (also in full screen), drawn into a per-pixel-alpha
//! layered popup that follows the window. Each lives 3 s with a progress
//! hairline (hover pauses it), at most 3 are visible: extra ones dismiss the
//! oldest (fade + slide out), the rest glide into place, new ones queue and
//! appear with a 120 ms stagger. Reduced motion: no slides or fades.
//! Reusable for any event: screenshot saved, file received, copied, errors.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION, ClientToScreen};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::gfx::{self, Surface};
use super::icons::Icon;
use super::layout::{Rect, Row, Scale};
use super::scene::{Align, Btn, HitKind, Id, Scene, Ui};
use super::theme::{Color, Theme, dur, ease, gap, radius, size, sp, ts};
use super::wide;

/// Visible toasts at once.
pub const MAX_VISIBLE: usize = 3;
/// Default life time.
pub const LIFE: Duration = Duration::from_secs(3);
/// Delay between two toasts appearing.
pub const STAGGER: Duration = Duration::from_millis(120);
/// Position / enter / leave tween.
const MOVE_MS: u32 = 200;

const TOAST_W: i32 = 320;
const TOAST_H: i32 = 64;
const MARGIN: i32 = sp::S16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tone {
    Info,
    Success,
    Error,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// Explorer with the file selected.
    ShowInFolder(PathBuf),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
    pub icon: Icon,
    pub tone: Tone,
    pub title: String,
    pub body: String,
    pub action: Option<(String, Action)>,
    pub life: Duration,
}

/// One toast on screen.
#[derive(Clone, Debug)]
pub struct Item {
    pub id: u32,
    pub spec: Spec,
    pub born: Instant,
    /// Life left (paused while hovered).
    pub left: Duration,
    pub leaving: Option<Instant>,
    /// Slot position tween (slot index from the corner, as f32).
    pub slot_from: f32,
    pub slot_to: f32,
    pub slot_at: Instant,
}

/// The stack logic (pure: unit-tested without windows).
#[derive(Debug, Default)]
pub struct Stack {
    pub items: Vec<Item>,
    pub queue: VecDeque<Spec>,
    pub last_spawn: Option<Instant>,
    next_id: u32,
}

fn tween(t0: Instant, now: Instant, ms: u32, motion: bool) -> f32 {
    if !motion {
        return 1.0;
    }
    ease::out((now.saturating_duration_since(t0).as_secs_f32() * 1000.0 / ms as f32).min(1.0))
}

impl Stack {
    fn live(&self) -> usize {
        self.items.iter().filter(|i| i.leaving.is_none()).count()
    }

    /// Queues a toast; with 3 visible, the oldest starts leaving.
    pub fn push(&mut self, s: Spec, now: Instant) {
        self.queue.push_back(s);
        if self.live() >= MAX_VISIBLE
            && let Some(old) = self.items.iter_mut().find(|i| i.leaving.is_none())
        {
            old.leaving = Some(now);
        }
    }

    /// Advances time: expiries, removals, spawns, slot targets. Returns
    /// whether anything is on screen or pending.
    pub fn step(&mut self, now: Instant, dt: Duration, hovered: Option<u32>, motion: bool) -> bool {
        for i in &mut self.items {
            if i.leaving.is_none() && Some(i.id) != hovered {
                i.left = i.left.saturating_sub(dt);
                if i.left.is_zero() {
                    i.leaving = Some(now);
                }
            }
        }
        let leave = Duration::from_millis(u64::from(if motion { MOVE_MS } else { 0 }));
        self.items.retain(|i| {
            i.leaving
                .is_none_or(|t| now.saturating_duration_since(t) < leave)
        });
        // Spawn from the queue as slots free, staggered.
        if !self.queue.is_empty()
            && self.live() < MAX_VISIBLE
            && self
                .last_spawn
                .is_none_or(|t| now.saturating_duration_since(t) >= STAGGER)
            && let Some(s) = self.queue.pop_front()
        {
            self.next_id += 1;
            let life = s.life;
            self.items.push(Item {
                id: self.next_id,
                spec: s,
                born: now,
                left: life,
                leaving: None,
                slot_from: 0.0,
                slot_to: 0.0,
                slot_at: now,
            });
            self.last_spawn = Some(now);
        }
        // Slots: newest at the corner (0), older ones stacked away from it.
        let n = self.items.len();
        for (k, i) in self.items.iter_mut().enumerate() {
            let target = (n - 1 - k) as f32;
            if (target - i.slot_to).abs() > f32::EPSILON {
                let cur = i.slot_from
                    + (i.slot_to - i.slot_from) * tween(i.slot_at, now, MOVE_MS, motion);
                i.slot_from = if i.born == now { target } else { cur };
                i.slot_to = target;
                i.slot_at = now;
            }
        }
        !self.items.is_empty() || !self.queue.is_empty()
    }

    /// Something moves (fade/slide/tween): render at frame rate.
    pub fn animating(&self, now: Instant, motion: bool) -> bool {
        motion
            && self.items.iter().any(|i| {
                let d = |t: Instant| {
                    now.saturating_duration_since(t) < Duration::from_millis(u64::from(MOVE_MS))
                };
                d(i.born) || d(i.slot_at) || i.leaving.is_some()
            })
    }
}

/// Hit ids: toast `n` -> body `2n`, action button `2n + 1`.
fn body_id(n: u32) -> Id {
    n * 2
}
fn action_id(n: u32) -> Id {
    n * 2 + 1
}

/// Draws the stack into a `w` x `h` window (bottom-right anchored).
pub fn build(ui: &mut Ui, st: &Stack, hovered: Option<u32>) {
    let p = ui.th.p;
    let (tw, th, g, m) = (
        ui.px(TOAST_W),
        ui.px(TOAST_H),
        ui.px(gap::INLINE),
        ui.px(MARGIN),
    );
    for it in &st.items {
        let now = ui.now;
        let slot =
            it.slot_from + (it.slot_to - it.slot_from) * tween(it.slot_at, now, MOVE_MS, ui.motion);
        let enter = tween(it.born, now, MOVE_MS, ui.motion);
        let leave = it
            .leaving
            .map_or(0.0, |t| tween(t, now, MOVE_MS, ui.motion));
        let a = enter * (1.0 - leave);
        let dx = ui.s.fx(sp::S24 as f32) * ((1.0 - enter) + leave);
        let y = ui.h - m - th - (slot * (th + g) as f32).round() as i32;
        let r = Rect::new(ui.w - m - tw, y, tw, th);
        ui.alpha(a);
        ui.xform(dx, 0.0, 1.0, r);
        let rad = ui.px(radius::LG);
        ui.shadow(r, rad, ui.px(sp::S12), ui.px(sp::S4), p.shadow);
        ui.fill(r, p.surface, rad);
        ui.stroke(r, p.border, rad);
        let tone = match it.spec.tone {
            Tone::Info => p.accent,
            Tone::Success => p.success,
            Tone::Error => p.danger,
        };
        let pad = ui.px(gap::CONTROL_X);
        let mut row = Row::new(r.pad(pad, 0, pad, 0), ui.px(gap::CONTROL_X));
        let ic = ui.px(size::AVATAR);
        let ir = row.left_item(ic, ic);
        ui.fill(ir, tone.alpha(0.16), ui.px(radius::MD));
        let isz = ui.px(super::theme::icon::S);
        ui.icon(ir.center(isz, isz), it.spec.icon, tone);
        if let Some((label, _)) = &it.spec.action {
            let bw = ui.button_w(label, None, ts::SMALL_STRONG);
            let br = row.right_item(bw, ui.px(size::SMALL) + ui.px(sp::S4));
            ui.button(
                action_id(it.id),
                br,
                label,
                Btn::Secondary,
                None,
                ts::SMALL_STRONG,
                true,
            );
        }
        let (h1, h2) = (ui.line(ts::SMALL_STRONG), ui.line(ts::CAPTION));
        let tb = row.rest.vcenter(h1 + h2);
        ui.text_clip(
            tb.with_h(h1),
            &it.spec.title,
            ts::SMALL_STRONG,
            p.text,
            Align::Left,
        );
        ui.text_clip(
            Rect::new(tb.x, tb.y + h1, tb.w, h2),
            &it.spec.body,
            ts::CAPTION,
            p.text4,
            Align::Left,
        );
        // Life hairline (pauses while hovered).
        let frac = it.left.as_secs_f32() / it.spec.life.as_secs_f32().max(0.001);
        let hw = ((r.w - 2 * rad) as f32 * frac).round() as i32;
        let hl = ui.s.hair().max(ui.px(2));
        ui.fill(
            Rect::new(r.x + rad, r.bottom() - hl - ui.px(sp::S4), hw.max(0), hl),
            tone.alpha(if hovered == Some(it.id) { 0.35 } else { 0.7 }),
            radius::FULL,
        );
        ui.hit(body_id(it.id), r, HitKind::Area, true);
        ui.unxform();
        ui.unalpha();
    }
}

/// Size (px) of the toast area.
pub fn area(s: Scale) -> (i32, i32) {
    (
        s.px(TOAST_W + 2 * MARGIN),
        s.px(MAX_VISIBLE as i32 * (TOAST_H + sp::S8) + 2 * MARGIN),
    )
}

/// Demo stack (settled, 3 visible) for snapshots.
pub fn demo(now: Instant) -> Stack {
    let mut st = Stack::default();
    let t0 = now - Duration::from_secs(5);
    let mk = |title: &str, body: &str, tone: Tone, icon: Icon, action: bool| Spec {
        icon,
        tone,
        title: title.into(),
        body: body.into(),
        action: action.then(|| {
            (
                crate::strings::tr(crate::strings::S::OpenFolder).into(),
                Action::ShowInFolder(PathBuf::new()),
            )
        }),
        life: LIFE,
    };
    use crate::strings::{S, tr};
    st.push(
        mk(
            tr(S::FmFailedT),
            "report.pdf: access denied",
            Tone::Error,
            Icon::Alert,
            false,
        ),
        t0,
    );
    st.push(
        mk(
            tr(S::FmReceivedT),
            "archdesk.log",
            Tone::Info,
            Icon::Folder,
            false,
        ),
        t0,
    );
    st.push(
        mk(
            tr(S::ShotSaved),
            "ArchDesk-541209033-20261015-153012.bmp",
            Tone::Success,
            Icon::Camera,
            true,
        ),
        t0,
    );
    let mut t = t0;
    for _ in 0..4 {
        st.step(t, Duration::ZERO, None, true);
        t += Duration::from_millis(150);
    }
    if let Some(i) = st.items.last_mut() {
        i.left = LIFE * 3 / 5;
    }
    st
}

// ------------------------------------------------------------- window

thread_local! {
    static TOASTS: RefCell<Option<Win>> = const { RefCell::new(None) };
}

struct Win {
    hwnd: HWND,
    owner: HWND,
    surf: Surface,
    scene: Scene,
    stack: Stack,
    hover: Option<Id>,
    tracking: bool,
    last: Instant,
    last_render: Instant,
    shown: bool,
    right_inset: i32,
}

/// Handle owned by the session viewer.
pub struct Toasts;

impl Toasts {
    pub fn create(owner: HWND) -> Option<Toasts> {
        let class = "ArchDeskToasts";
        super::register_class(class, Some(proc_));
        let c = wide(class);
        // SAFETY: valid class/owner; owned layered popup.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                c.as_ptr(),
                null(),
                WS_POPUP,
                0,
                0,
                1,
                1,
                owner,
                null_mut(),
                GetModuleHandleW(null()),
                null(),
            )
        };
        if hwnd.is_null() {
            return None;
        }
        let now = Instant::now();
        TOASTS.with(|t| {
            *t.borrow_mut() = Some(Win {
                hwnd,
                owner,
                surf: Surface::new(),
                scene: Scene::default(),
                stack: Stack::default(),
                hover: None,
                tracking: false,
                last: now,
                last_render: now - Duration::from_secs(1),
                shown: false,
                right_inset: 0,
            });
        });
        Some(Toasts)
    }

    pub fn push(&self, s: Spec) {
        TOASTS.with(|t| {
            if let Ok(mut t) = t.try_borrow_mut()
                && let Some(w) = t.as_mut()
            {
                w.stack.push(s, Instant::now());
            }
        });
    }

    /// Viewer loop tick; `right_inset` = px covered by the chat panel.
    pub fn update(&self, right_inset: i32) {
        TOASTS.with(|t| {
            let Ok(mut t) = t.try_borrow_mut() else {
                return;
            };
            let Some(w) = t.as_mut() else { return };
            w.right_inset = right_inset;
            w.tick();
        });
    }
}

impl Drop for Toasts {
    fn drop(&mut self) {
        if let Some(w) = TOASTS.with(|t| t.borrow_mut().take()) {
            // SAFETY: our window.
            unsafe { DestroyWindow(w.hwnd) };
        }
    }
}

fn hovered_toast(hover: Option<Id>) -> Option<u32> {
    hover.map(|h| h / 2)
}

impl Win {
    fn scale(&self) -> Scale {
        // SAFETY: plain query.
        let dpi = unsafe { GetDpiForWindow(self.owner) };
        Scale::new(if dpi == 0 { 96 } else { dpi })
    }

    fn tick(&mut self) {
        let now = Instant::now();
        let dt = now.saturating_duration_since(self.last);
        self.last = now;
        let motion = super::host::system_motion();
        let any = self.stack.step(now, dt, hovered_toast(self.hover), motion);
        if !any {
            if self.shown {
                self.shown = false;
                // SAFETY: our window.
                unsafe { ShowWindow(self.hwnd, SW_HIDE) };
            }
            return;
        }
        // Frame rate while moving, a few fps for the hairline otherwise.
        let every = if self.stack.animating(now, motion) {
            dur::FRAME
        } else {
            50
        };
        if now.saturating_duration_since(self.last_render)
            >= Duration::from_millis(u64::from(every))
        {
            self.render(now);
        }
    }

    fn render(&mut self, now: Instant) {
        self.last_render = now;
        let Ok(tx) = gfx::text() else { return };
        let s = self.scale();
        let th = super::host::current_theme();
        let w = s.px(TOAST_W + 2 * MARGIN);
        let h = s.px(MAX_VISIBLE as i32 * (TOAST_H + sp::S8) + 2 * MARGIN);
        let mut ui = Ui::new(s, Theme { ..th }, w, h, &tx);
        ui.now = now;
        ui.motion = super::host::system_motion();
        ui.hover = self.hover;
        build(&mut ui, &self.stack, hovered_toast(self.hover));
        self.scene = ui.scene;
        if gfx::paint(&mut self.surf, &self.scene, s, Color::TRANSPARENT, true).is_err() {
            return;
        }
        // SAFETY: plain geometry on the owner; our layered window and DIB DC.
        unsafe {
            let mut c: RECT = std::mem::zeroed();
            GetClientRect(self.owner, &mut c);
            let mut o = POINT { x: 0, y: 0 };
            ClientToScreen(self.owner, &mut o);
            let x = o.x + (c.right - self.right_inset - w).max(0);
            let y = o.y + (c.bottom - h).max(0);
            let pt = POINT { x, y };
            let sz = SIZE { cx: w, cy: h };
            let src = POINT { x: 0, y: 0 };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                BlendFlags: 0,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
            };
            UpdateLayeredWindow(
                self.hwnd,
                null_mut(),
                &pt,
                &sz,
                self.surf.dc,
                &src,
                0,
                &blend,
                ULW_ALPHA,
            );
            if !self.shown {
                self.shown = true;
                ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
        }
    }

    fn click(&mut self, id: Id) {
        let tid = id / 2;
        if let Some(it) = self.stack.items.iter_mut().find(|i| i.id == tid) {
            if id % 2 == 1
                && let Some((_, Action::ShowInFolder(p))) = &it.spec.action
            {
                show_in_folder(p);
            }
            it.leaving = Some(Instant::now());
        }
    }
}

/// Explorer window with the file selected.
pub fn show_in_folder(p: &std::path::Path) {
    let args = format!("/select,\"{}\"", p.display());
    crate::places::open_explorer([args]);
}

fn xy(lp: LPARAM) -> (i32, i32) {
    (
        i32::from((lp & 0xffff) as u16 as i16),
        i32::from(((lp >> 16) & 0xffff) as u16 as i16),
    )
}

extern "system" fn proc_(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if msg == WM_MOUSEACTIVATE {
        return MA_NOACTIVATE as LRESULT;
    }
    let handled = TOASTS.with(|t| {
        let Ok(mut t) = t.try_borrow_mut() else {
            return false;
        };
        let Some(w) = t.as_mut().filter(|w| w.hwnd == hwnd) else {
            return false;
        };
        match msg {
            WM_MOUSEMOVE => {
                let (x, y) = xy(lp);
                let h = w.scene.hit_at(x, y).map(|h| h.id);
                if h != w.hover {
                    w.hover = h;
                    w.render(Instant::now());
                }
                if !w.tracking {
                    w.tracking = true;
                    let mut tm = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    // SAFETY: valid struct.
                    unsafe { TrackMouseEvent(&mut tm) };
                }
                true
            }
            WM_MOUSELEAVE => {
                w.tracking = false;
                w.hover = None;
                true
            }
            WM_LBUTTONUP => {
                let (x, y) = xy(lp);
                if let Some(id) = w.scene.hit_at(x, y).map(|h| h.id) {
                    w.click(id);
                }
                true
            }
            _ => false,
        }
    });
    if handled {
        return 0;
    }
    // SAFETY: default processing.
    unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(n: u32) -> Spec {
        Spec {
            icon: Icon::Camera,
            tone: Tone::Success,
            title: format!("t{n}"),
            body: String::new(),
            action: None,
            life: LIFE,
        }
    }

    #[test]
    fn stack_limits_stagger_shift_and_pause() {
        let t0 = Instant::now();
        let mut s = Stack::default();
        let ms = |m: u64| t0 + Duration::from_millis(m);
        // Five arrive at once: three appear, 120 ms apart; the rest queue.
        for n in 0..5 {
            s.push(spec(n), t0);
        }
        s.step(ms(0), Duration::ZERO, None, true);
        assert_eq!(s.items.len(), 1, "stagger");
        s.step(ms(60), Duration::from_millis(60), None, true);
        assert_eq!(s.items.len(), 1);
        s.step(ms(130), Duration::from_millis(70), None, true);
        s.step(ms(260), Duration::from_millis(130), None, true);
        assert_eq!(s.items.iter().filter(|i| i.leaving.is_none()).count(), 3);
        assert_eq!(s.queue.len(), 2);
        // Newest sits at the corner slot 0, the oldest farthest away.
        assert_eq!(s.items.last().unwrap().slot_to, 0.0);
        assert_eq!(s.items[0].slot_to, 2.0);
        // A new one while 3 are visible: the oldest leaves.
        s.push(spec(9), ms(300));
        assert!(s.items[0].leaving.is_some());
        // Hover pauses the life of that toast.
        let hov = s.items[1].id;
        let before = s.items[1].left;
        s.step(ms(1300), Duration::from_secs(1), Some(hov), true);
        assert_eq!(s.items.iter().find(|i| i.id == hov).unwrap().left, before);
        // Everything ends eventually, nothing spins forever.
        let mut t = ms(1300);
        for _ in 0..200 {
            t += Duration::from_millis(100);
            if !s.step(t, Duration::from_millis(100), None, true) {
                break;
            }
        }
        assert!(s.items.is_empty() && s.queue.is_empty());
    }

    #[test]
    fn reduced_motion_is_instant() {
        let t0 = Instant::now();
        let mut s = Stack::default();
        s.push(spec(1), t0);
        s.step(t0, Duration::ZERO, None, false);
        assert!(!s.animating(t0, false));
        s.items[0].leaving = Some(t0);
        s.step(t0, Duration::ZERO, None, false);
        assert!(s.items.is_empty(), "leaves at once without motion");
    }
}
