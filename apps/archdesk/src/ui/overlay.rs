//! Session state overlay (C): a centred card on the dark session canvas
//! ("Connecting…", "Waiting for consent", "Reconnecting… 5 s", host capture
//! problems, "Session ended"). Rendered with Direct2D to a BGRA image that
//! the viewer presents instead of video; appears with fade + scale
//! 0.96 -> 1 (180 ms), the busy spinner turns only while connecting.

use super::gfx::{self, Surface};
use super::icons::Icon;
use super::layout::{Col, Scale};
use super::scene::{Align, Prim, Ui};
use super::theme::{APPEAR_SCALE, Theme, gap, icon, radius, size, sp, ts};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OvKind {
    /// Connecting / authenticating / waiting: spinner.
    Busy,
    /// Host cannot capture: warning.
    Problem,
    /// Session ended.
    Ended,
}

#[derive(Clone, Debug, PartialEq)]
pub struct OverlayModel {
    pub peer: String,
    pub title: String,
    pub detail: Option<String>,
    pub kind: OvKind,
}

/// Builds the overlay (`appear` 0..1, `spin` = spinner phase in turns).
pub fn build(ui: &mut Ui, m: &OverlayModel, appear: f32, spin: f32) {
    let p = ui.th.p;
    ui.fill(ui.bounds(), p.canvas, 0);
    let pad = ui.px(gap::WINDOW);
    let cw = ui
        .px(size::OVERLAY_W)
        .min(ui.w - 2 * pad)
        .max(ui.px(sp::S48 * 4));
    let inner_w = cw - 2 * pad;
    let a = ui.px(size::AVATAR_LG);
    let peer_h = ui.line(ts::MONO_SM);
    let title_h = ui.text_h(&m.title, ts::SUBTITLE, inner_w);
    let detail_h = m
        .detail
        .as_ref()
        .map_or(0, |d| ui.px(gap::INLINE) + ui.text_h(d, ts::SMALL, inner_w));
    let ch = pad + peer_h + ui.px(gap::FIELD) + a + ui.px(gap::FIELD) + title_h + detail_h + pad;
    let card = ui.bounds().center(cw, ch);
    let k = appear.clamp(0.0, 1.0);
    ui.alpha(k);
    ui.xform(0.0, 0.0, APPEAR_SCALE + (1.0 - APPEAR_SCALE) * k, card);
    ui.shadow(
        card,
        ui.px(radius::LG),
        ui.px(sp::S24),
        ui.px(sp::S8),
        p.shadow,
    );
    ui.fill(card, p.surface, ui.px(radius::LG));
    ui.stroke(card, p.border, ui.px(radius::LG));
    let mut c = Col::new(card.inset(pad), 0);
    let r_peer = c.next_gap(peer_h, ui.px(gap::FIELD));
    ui.text(r_peer, &m.peer, ts::MONO_SM, p.text5, Align::Center);
    let r_icon = c.next_gap(a, ui.px(gap::FIELD)).center(a, a);
    let (cx, cy) = (
        r_icon.x as f32 + a as f32 / 2.0,
        r_icon.y as f32 + a as f32 / 2.0,
    );
    match m.kind {
        OvKind::Busy => {
            let w = ui.px(size::TIMER_STROKE) as f32;
            let rad = a as f32 / 2.0 - w / 2.0;
            ui.push(Prim::Arc {
                cx,
                cy,
                rad,
                w,
                c: p.control,
                start: 0.0,
                frac: 1.0,
            });
            ui.push(Prim::Arc {
                cx,
                cy,
                rad,
                w,
                c: p.accent,
                start: spin,
                frac: 0.28,
            });
        }
        OvKind::Problem | OvKind::Ended => {
            let (bg, fg, ic) = if m.kind == OvKind::Problem {
                (p.warning_soft, p.warning, Icon::Alert)
            } else {
                (p.danger_soft, p.danger, Icon::Disconnect)
            };
            ui.dot(r_icon.cx(), r_icon.cy(), a, bg);
            let isz = ui.px(icon::L);
            ui.icon(r_icon.center(isz, isz), ic, fg);
        }
    }
    let r_title = c.next_gap(title_h, ui.px(gap::INLINE));
    ui.push(Prim::Text {
        r: r_title,
        s: m.title.clone(),
        st: ts::SUBTITLE,
        c: p.text,
        align: Align::Center,
        wrap: true,
        fit: true,
    });
    if let Some(d) = &m.detail {
        let r = c.next(detail_h - ui.px(gap::INLINE));
        ui.push(Prim::Text {
            r,
            s: d.clone(),
            st: ts::SMALL,
            c: p.text4,
            align: Align::Center,
            wrap: true,
            fit: true,
        });
    }
    ui.unxform();
    ui.unalpha();
}

/// Session overlays follow the app theme like every other surface.
pub fn theme() -> Theme {
    super::host::current_theme()
}

/// Renders the overlay at `w` x `h` px.
pub fn render(
    m: &OverlayModel,
    w: i32,
    h: i32,
    dpi: u32,
    appear: f32,
    spin: f32,
    forced: Option<Theme>,
) -> Option<Surface> {
    let tx = gfx::text().ok()?;
    let s = Scale::new(dpi);
    let th = forced.unwrap_or_else(theme);
    let mut ui = Ui::new(s, th, w.max(1), h.max(1), &tx);
    build(&mut ui, m, appear, spin);
    let mut surf = Surface::new();
    gfx::paint(&mut surf, &ui.scene, s, th.p.canvas, false).ok()?;
    Some(surf)
}

/// BGRA bytes with opaque alpha.
pub fn pixels(s: &Surface) -> Vec<u8> {
    let mut v = s.pixels().to_vec();
    for p in v.as_chunks_mut::<4>().0 {
        p[3] = 255;
    }
    v
}
