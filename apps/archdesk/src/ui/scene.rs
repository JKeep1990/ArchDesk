//! Retained draw list + hit regions produced by a view's `build` pass, and
//! the shared widget vocabulary (buttons, fields, toggles, selects, segments,
//! sliders, tabs, cards). Everything is positioned in integer device pixels
//! from [`super::layout`] and coloured from [`super::theme`]; the scene is
//! plain data, so layout tests inspect it without a window.

use std::time::Instant;

use super::gfx::Text;
use super::icons::Icon;
use super::layout::{Rect, Scale};
use super::theme::{Color, TextStyle, Theme, gap, radius, size, ts};

pub type Id = u32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    Left,
    Center,
    Right,
}

/// Shared pixels of an [`Prim::Image`] (not printed by Debug).
#[derive(Clone)]
pub struct Pixels(pub std::sync::Arc<Vec<u8>>);

impl std::fmt::Debug for Pixels {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Pixels({} bytes)", self.0.len())
    }
}
#[derive(Clone, Debug)]
pub enum Prim {
    Fill {
        r: Rect,
        c: Color,
        rad: i32,
    },
    /// Diagonal (135 deg) gradient.
    Grad {
        r: Rect,
        a: Color,
        b: Color,
        rad: i32,
    },
    /// Border drawn inside `r`.
    Stroke {
        r: Rect,
        c: Color,
        rad: i32,
        w: i32,
    },
    /// Soft drop shadow (a few translucent rounded rects).
    Shadow {
        r: Rect,
        rad: i32,
        blur: i32,
        dy: i32,
        c: Color,
    },
    Circle {
        cx: f32,
        cy: f32,
        rad: f32,
        c: Color,
    },
    /// Circular arc stroke starting `start` turns after 12 o'clock, clockwise, `frac` of a turn.
    Arc {
        cx: f32,
        cy: f32,
        rad: f32,
        w: f32,
        c: Color,
        start: f32,
        frac: f32,
    },
    Text {
        r: Rect,
        s: String,
        st: TextStyle,
        c: Color,
        align: Align,
        wrap: bool,
        /// Must fit its box (false: may be trimmed with an ellipsis).
        #[cfg_attr(not(test), allow(dead_code))]
        fit: bool,
    },
    Icon {
        r: Rect,
        i: Icon,
        c: Color,
        rot: f32,
    },
    /// A BGRA picture filling `r` (cropped to its aspect: call video).
    Image {
        r: Rect,
        w: u32,
        h: u32,
        px: Pixels,
    },
    /// Text input area; an EDIT child covers it while `live`.
    Field {
        id: Id,
        r: Rect,
        value: String,
        placeholder: String,
        st: TextStyle,
        c: Color,
        ph: Color,
        bg: Color,
        password: bool,
        enabled: bool,
        live: bool,
        /// Multi-line EDIT (chat input).
        multi: bool,
    },
    Clip(Rect),
    Unclip,
    Alpha(f32),
    UnAlpha,
    /// Translate + scale around (cx, cy).
    Xform {
        dx: f32,
        dy: f32,
        s: f32,
        cx: f32,
        cy: f32,
    },
    UnXform,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitKind {
    Button,
    Field,
    Link,
    Slider,
    /// Clickable area (list card); not part of the keyboard order.
    Area,
}

#[derive(Clone, Debug)]
pub struct Hit {
    pub id: Id,
    /// Full control rectangle.
    pub r: Rect,
    /// Visible part (after scroll clipping).
    pub vis: Rect,
    pub kind: HitKind,
    pub enabled: bool,
    pub tip: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct Scene {
    pub prims: Vec<Prim>,
    pub hits: Vec<Hit>,
    clips: Vec<Rect>,
    pub w: i32,
    pub h: i32,
    /// Paint field text instead of showing EDIT children (entry animations).
    pub hide_edits: bool,
}

impl Scene {
    /// Topmost enabled-or-not hit under the point.
    pub fn hit_at(&self, x: i32, y: i32) -> Option<&Hit> {
        self.hits.iter().rev().find(|h| h.vis.contains(x, y))
    }
    pub fn hit(&self, id: Id) -> Option<&Hit> {
        self.hits.iter().find(|h| h.id == id)
    }
    /// Keyboard order: enabled, visible, non-area hits in build order.
    pub fn focus_order(&self) -> Vec<Id> {
        self.hits
            .iter()
            .filter(|h| h.enabled && h.kind != HitKind::Area && !h.vis.is_empty())
            .map(|h| h.id)
            .collect()
    }
    /// (rect, text, style, wrap, must fit)
    #[cfg(test)]
    pub fn texts(&self) -> impl Iterator<Item = (&Rect, &str, &TextStyle, bool, bool)> {
        self.prims.iter().filter_map(|p| match p {
            Prim::Text {
                r,
                s,
                st,
                wrap,
                fit,
                ..
            } => Some((r, s.as_str(), st, *wrap, *fit)),
            _ => None,
        })
    }
}

/// Visual kind of a button.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Btn {
    Primary,
    Secondary,
    Ghost,
    Danger,
    DangerSoft,
    /// Toolbar (always dark HUD).
    Hud,
    HudActive,
    HudDanger,
}

/// Build context of one frame.
pub struct Ui<'a> {
    pub s: Scale,
    pub th: Theme,
    pub w: i32,
    pub h: i32,
    pub hover: Option<Id>,
    pub pressed: Option<Id>,
    /// Keyboard focus (drawn as a ring only after keyboard navigation).
    pub focus: Option<Id>,
    pub ring: bool,
    pub now: Instant,
    /// Animations enabled (system "show animations").
    pub motion: bool,
    pub text: &'a Text,
    pub scene: Scene,
}

impl<'a> Ui<'a> {
    pub fn new(s: Scale, th: Theme, w: i32, h: i32, text: &'a Text) -> Ui<'a> {
        Ui {
            s,
            th,
            w,
            h,
            hover: None,
            pressed: None,
            focus: None,
            ring: false,
            now: Instant::now(),
            motion: true,
            text,
            scene: Scene {
                w,
                h,
                ..Scene::default()
            },
        }
    }

    pub fn px(&self, dip: i32) -> i32 {
        self.s.px(dip)
    }
    pub fn bounds(&self) -> Rect {
        Rect::new(0, 0, self.w, self.h)
    }
    pub fn hovered(&self, id: Id) -> bool {
        self.hover == Some(id)
    }
    pub fn is_pressed(&self, id: Id) -> bool {
        self.pressed == Some(id) && self.hover == Some(id)
    }
    pub fn focused(&self, id: Id) -> bool {
        self.ring && self.focus == Some(id)
    }

    /// Text width in px (single line, ceil).
    pub fn text_w(&self, s: &str, st: TextStyle) -> i32 {
        self.text.measure(s, st, self.s, None).0
    }
    /// Height in px of `s` wrapped to `w` (multiple of the line height).
    pub fn text_h(&self, s: &str, st: TextStyle, w: i32) -> i32 {
        self.text.measure(s, st, self.s, Some(w)).1
    }
    /// Line height in px.
    pub fn line(&self, st: TextStyle) -> i32 {
        self.px(st.line)
    }
    /// Rounds a width up to the grid unit.
    pub fn grid_up(&self, v: i32) -> i32 {
        let u = self.s.unit();
        (v + u - 1) / u * u
    }

    // -------------------------------------------------------- primitives

    pub fn push(&mut self, p: Prim) {
        self.scene.prims.push(p);
    }
    pub fn fill(&mut self, r: Rect, c: Color, rad: i32) {
        self.push(Prim::Fill { r, c, rad });
    }
    pub fn stroke(&mut self, r: Rect, c: Color, rad: i32) {
        let w = self.s.hair();
        self.push(Prim::Stroke { r, c, rad, w });
    }
    /// Horizontal hairline at the top of `r`.
    pub fn hline(&mut self, x: i32, y: i32, w: i32, c: Color) {
        let h = self.s.hair();
        self.fill(Rect::new(x, y, w, h), c, 0);
    }
    pub fn vline(&mut self, x: i32, y: i32, h: i32, c: Color) {
        let w = self.s.hair();
        self.fill(Rect::new(x, y, w, h), c, 0);
    }
    pub fn text(&mut self, r: Rect, s: &str, st: TextStyle, c: Color, align: Align) {
        self.push(Prim::Text {
            r,
            s: s.to_owned(),
            st,
            c,
            align,
            wrap: false,
            fit: true,
        });
    }
    /// Single line that may be trimmed with an ellipsis (names, paths, errors).
    pub fn text_clip(&mut self, r: Rect, s: &str, st: TextStyle, c: Color, align: Align) {
        self.push(Prim::Text {
            r,
            s: s.to_owned(),
            st,
            c,
            align,
            wrap: false,
            fit: false,
        });
    }
    pub fn text_mid_clip(&mut self, r: Rect, s: &str, st: TextStyle, c: Color, align: Align) {
        let lh = self.line(st);
        self.text_clip(r.vcenter(lh), s, st, c, align);
    }
    pub fn text_wrap(&mut self, r: Rect, s: &str, st: TextStyle, c: Color) {
        self.push(Prim::Text {
            r,
            s: s.to_owned(),
            st,
            c,
            align: Align::Left,
            wrap: true,
            fit: true,
        });
    }
    /// Single line of text vertically centred in `r` (line-height box).
    pub fn text_mid(&mut self, r: Rect, s: &str, st: TextStyle, c: Color, align: Align) {
        let lh = self.line(st);
        self.text(r.vcenter(lh), s, st, c, align);
    }
    /// Picture `w`x`h` (BGRA) covering `r`.
    pub fn image(&mut self, r: Rect, w: u32, h: u32, px: std::sync::Arc<Vec<u8>>) {
        if w > 0 && h > 0 && px.len() >= (w * h * 4) as usize {
            self.push(Prim::Image {
                r,
                w,
                h,
                px: Pixels(px),
            });
        }
    }

    pub fn icon(&mut self, r: Rect, i: Icon, c: Color) {
        self.push(Prim::Icon { r, i, c, rot: 0.0 });
    }
    pub fn icon_rot(&mut self, r: Rect, i: Icon, c: Color, rot: f32) {
        self.push(Prim::Icon { r, i, c, rot });
    }
    pub fn dot(&mut self, cx: i32, cy: i32, d: i32, c: Color) {
        let rad = d as f32 / 2.0;
        self.push(Prim::Circle {
            cx: cx as f32,
            cy: cy as f32,
            rad,
            c,
        });
    }
    pub fn clip(&mut self, r: Rect) {
        let r = match self.scene.clips.last() {
            Some(c) => c.intersect(&r),
            None => r,
        };
        self.scene.clips.push(r);
        self.push(Prim::Clip(r));
    }
    pub fn unclip(&mut self) {
        self.scene.clips.pop();
        self.push(Prim::Unclip);
    }
    pub fn alpha(&mut self, a: f32) {
        self.push(Prim::Alpha(a));
    }
    pub fn unalpha(&mut self) {
        self.push(Prim::UnAlpha);
    }
    pub fn xform(&mut self, dx: f32, dy: f32, s: f32, about: Rect) {
        self.push(Prim::Xform {
            dx,
            dy,
            s,
            cx: about.x as f32 + about.w as f32 / 2.0,
            cy: about.y as f32 + about.h as f32 / 2.0,
        });
    }
    pub fn unxform(&mut self) {
        self.push(Prim::UnXform);
    }
    pub fn shadow(&mut self, r: Rect, rad: i32, blur: i32, dy: i32, c: Color) {
        self.push(Prim::Shadow {
            r,
            rad,
            blur,
            dy,
            c,
        });
    }

    pub fn hit(&mut self, id: Id, r: Rect, kind: HitKind, enabled: bool) {
        self.hit_tip(id, r, kind, enabled, None);
    }
    pub fn hit_tip(&mut self, id: Id, r: Rect, kind: HitKind, enabled: bool, tip: Option<&str>) {
        let vis = match self.scene.clips.last() {
            Some(c) => c.intersect(&r),
            None => r,
        };
        self.scene.hits.push(Hit {
            id,
            r,
            vis,
            kind,
            enabled,
            tip: tip.map(str::to_owned),
        });
    }

    /// Attaches a hover/focus tooltip to the last hit with `id`.
    pub fn tip(&mut self, id: Id, text: &str) {
        if let Some(h) = self.scene.hits.iter_mut().rev().find(|h| h.id == id) {
            h.tip = Some(text.to_owned());
        }
    }

    fn focus_ring(&mut self, id: Id, r: Rect, rad: i32) {
        if self.focused(id) {
            let d = self.px(super::theme::FOCUS_RING);
            let w = d;
            self.push(Prim::Stroke {
                r: Rect::new(r.x - d, r.y - d, r.w + 2 * d, r.h + 2 * d),
                c: self.th.p.accent,
                rad: rad + d,
                w,
            });
        }
    }

    // ------------------------------------------------------------ widgets

    /// Width of a text button (padding + optional icon), on the grid.
    pub fn button_w(&self, label: &str, icon: Option<Icon>, st: TextStyle) -> i32 {
        let mut w = self.text_w(label, st) + 2 * self.px(gap::BUTTON_X);
        if icon.is_some() {
            w += self.px(super::theme::icon::S) + self.px(gap::INLINE);
        }
        self.grid_up(w)
    }

    fn button_colors(&self, id: Id, kind: Btn) -> (Option<(Color, Color)>, Color, Option<Color>) {
        let p = &self.th.p;
        let hov = self.hovered(id);
        let lift = |c: Color| if hov { c.mix(Color::WHITE, 0.08) } else { c };
        match kind {
            Btn::Primary => (
                Some((lift(p.accent), lift(p.accent_end))),
                p.on_accent,
                None,
            ),
            Btn::Secondary => {
                let bg = if hov { p.control_hover } else { p.control };
                (Some((bg, bg)), p.text3, None)
            }
            Btn::Ghost => (
                hov.then_some((p.control, p.control)),
                if hov { p.text2 } else { p.text4 },
                None,
            ),
            Btn::Danger => (Some((lift(p.danger), lift(p.danger))), Color::WHITE, None),
            Btn::DangerSoft => {
                let bg = if hov {
                    p.danger_soft.mix(p.danger, 0.12)
                } else {
                    p.danger_soft
                };
                (Some((bg, bg)), p.danger, Some(p.danger_soft_border))
            }
            Btn::Hud => (hov.then_some((p.hud_hover, p.hud_hover)), p.hud_text, None),
            Btn::HudActive => {
                let bg = p.accent.alpha(if hov { 0.32 } else { 0.22 });
                let fg = if self.th.dark { Color::WHITE } else { p.accent };
                (Some((bg, bg)), fg, None)
            }
            Btn::HudDanger => {
                let bg = p.danger.alpha(if hov { 0.28 } else { 0.18 });
                let fg = if self.th.dark {
                    hexd(p.danger)
                } else {
                    p.danger
                };
                (Some((bg, bg)), fg, None)
            }
        }
    }

    /// Text (+ icon) button.
    #[allow(clippy::too_many_arguments)]
    pub fn button(
        &mut self,
        id: Id,
        r: Rect,
        label: &str,
        kind: Btn,
        icon: Option<Icon>,
        st: TextStyle,
        enabled: bool,
    ) {
        let rad = self.px(radius::MD);
        let (bg, fg, border) = self.button_colors(id, kind);
        let pressed = enabled && self.is_pressed(id);
        if !enabled {
            self.alpha(0.45);
        }
        if pressed {
            self.xform(0.0, 0.0, 0.97, r);
        }
        if kind == Btn::Primary && enabled {
            let sh = self.th.p.accent.alpha(0.28);
            self.shadow(r, rad, self.px(sp4()), self.px(sp4()), sh);
        }
        if let Some((a, b)) = bg {
            if a == b {
                self.fill(r, a, rad);
            } else {
                self.push(Prim::Grad { r, a, b, rad });
            }
        }
        if let Some(bc) = border {
            self.stroke(r, bc, rad);
        }
        let isz = self.px(super::theme::icon::S);
        let tw = self.text_w(label, st);
        let g = self.px(gap::INLINE);
        let content = if icon.is_some() { isz + g + tw } else { tw };
        let x0 = r.x + (r.w - content).max(0) / 2;
        if let Some(i) = icon {
            self.icon(Rect::new(x0, r.y, isz, r.h).vcenter(isz), i, fg);
            let tx = x0 + isz + g;
            let tr = Rect::new(tx, r.y, (r.right() - tx).max(0), r.h);
            self.text_mid(tr, label, st, fg, Align::Left);
        } else {
            self.text_mid(r, label, st, fg, Align::Center);
        }
        if pressed {
            self.unxform();
        }
        if !enabled {
            self.unalpha();
        }
        self.focus_ring(id, r, rad);
        self.hit(id, r, HitKind::Button, enabled);
    }

    /// Square icon-only button.
    #[allow(clippy::too_many_arguments)]
    pub fn icon_button(
        &mut self,
        id: Id,
        r: Rect,
        icon: Icon,
        kind: Btn,
        enabled: bool,
        tip: Option<&str>,
        rot: f32,
    ) {
        let rad = self.px(radius::MD);
        let (bg, fg, border) = self.button_colors(id, kind);
        let pressed = enabled && self.is_pressed(id);
        if !enabled {
            self.alpha(0.4);
        }
        if pressed {
            self.xform(0.0, 0.0, 0.92, r);
        }
        if let Some((a, _)) = bg {
            self.fill(r, a, rad);
        }
        if let Some(bc) = border {
            self.stroke(r, bc, rad);
        }
        let isz = self.px(super::theme::icon::S);
        self.icon_rot(r.center(isz, isz), icon, fg, rot);
        if pressed {
            self.unxform();
        }
        if !enabled {
            self.unalpha();
        }
        self.focus_ring(id, r, rad);
        self.hit_tip(id, r, HitKind::Button, enabled, tip);
    }

    /// Input box (background, border, focus/error state) + text area.
    #[allow(clippy::too_many_arguments)]
    pub fn field(
        &mut self,
        id: Id,
        r: Rect,
        value: &str,
        placeholder: &str,
        st: TextStyle,
        password: bool,
        error: bool,
        inset: bool,
        enabled: bool,
        edit_focus: bool,
        right_pad: i32,
    ) {
        let p = self.th.p;
        let rad = self.px(radius::MD);
        let bg = if inset { p.input_inset } else { p.input };
        self.fill(r, bg, rad);
        let bc = if error {
            p.danger
        } else if edit_focus {
            p.accent
        } else if self.hovered(id) && enabled {
            p.border.mix(p.text5, 0.35)
        } else {
            p.border
        };
        self.stroke(r, bc, rad);
        if edit_focus || error {
            let d = self.px(super::theme::FOCUS_RING);
            let ring = if error { p.danger } else { p.accent }.alpha(0.25);
            self.push(Prim::Stroke {
                r: Rect::new(r.x - d, r.y - d, r.w + 2 * d, r.h + 2 * d),
                c: ring,
                rad: rad + d,
                w: d,
            });
        }
        let pad = self.px(gap::CONTROL_X);
        let tr = r.pad(pad, 0, pad + right_pad, 0).vcenter(self.line(st));
        self.push(Prim::Field {
            id,
            r: tr,
            value: value.to_owned(),
            placeholder: placeholder.to_owned(),
            st,
            c: if enabled { p.text } else { p.disabled },
            ph: p.text5,
            bg,
            password,
            enabled,
            live: false,
            multi: false,
        });
        self.hit(id, r, HitKind::Field, enabled);
    }

    /// Multi-line input that fills `r` (text from the top).
    pub fn field_ml(
        &mut self,
        id: Id,
        r: Rect,
        value: &str,
        placeholder: &str,
        st: TextStyle,
        edit_focus: bool,
    ) {
        let p = self.th.p;
        let rad = self.px(radius::MD);
        self.fill(r, p.input, rad);
        self.stroke(r, if edit_focus { p.accent } else { p.border }, rad);
        let tr = r.inset_xy(self.px(gap::CONTROL_X), self.px(super::theme::sp::S8));
        self.push(Prim::Field {
            id,
            r: tr,
            value: value.to_owned(),
            placeholder: placeholder.to_owned(),
            st,
            c: p.text,
            ph: p.text5,
            bg: p.input,
            password: false,
            enabled: true,
            live: false,
            multi: true,
        });
        self.hit(id, r, HitKind::Field, true);
    }

    /// iOS-style switch; `t` = knob position 0 (off) ..= 1 (on).
    pub fn toggle(&mut self, id: Id, r: Rect, t: f32, enabled: bool) {
        let p = self.th.p;
        let t = t.clamp(0.0, 1.0);
        if !enabled {
            self.alpha(0.45);
        }
        let mut bg = p.border.mix(p.accent, t);
        if self.hovered(id) && enabled {
            bg = bg.mix(Color::WHITE, 0.06);
        }
        self.fill(r, bg, radius::FULL);
        let k = self.px(size::KNOB);
        let inset = (r.h - k) / 2;
        let travel = (r.w - k - 2 * inset) as f32;
        let kx = r.x as f32 + inset as f32 + travel * t + k as f32 / 2.0;
        let ky = r.y as f32 + r.h as f32 / 2.0;
        self.push(Prim::Circle {
            cx: kx,
            cy: ky + self.s.fx(1.0),
            rad: k as f32 / 2.0,
            c: p.shadow.alpha(0.6),
        });
        self.push(Prim::Circle {
            cx: kx,
            cy: ky,
            rad: k as f32 / 2.0,
            c: p.knob,
        });
        if !enabled {
            self.unalpha();
        }
        self.focus_ring(id, r, r.h / 2);
        self.hit(id, r, HitKind::Button, enabled);
    }

    /// Checkbox + label; `r` is the whole clickable row.
    pub fn checkbox(&mut self, id: Id, r: Rect, label: &str, on: bool, enabled: bool) {
        let p = self.th.p;
        let b = self.px(size::CHECK);
        let bx = r.left_part(b).vcenter(b);
        if !enabled {
            self.alpha(0.45);
        }
        if on {
            self.fill(bx, p.accent, self.px(radius::SM));
            self.icon(bx, Icon::Check, p.on_accent);
        } else {
            self.fill(bx, p.input, self.px(radius::SM));
            let c = if self.hovered(id) {
                p.text5
            } else {
                p.border.mix(p.text5, 0.4)
            };
            self.stroke(bx, c, self.px(radius::SM));
        }
        let tx = bx.right() + self.px(gap::INLINE);
        let tr = Rect::new(tx, r.y, (r.right() - tx).max(0), r.h);
        self.text_mid(tr, label, ts::SMALL, p.text4, Align::Left);
        if !enabled {
            self.unalpha();
        }
        self.focus_ring(id, bx, self.px(radius::SM));
        self.hit(id, r, HitKind::Button, enabled);
    }

    /// Width of a checkbox row for `label`.
    pub fn checkbox_w(&self, label: &str) -> i32 {
        self.grid_up(self.px(size::CHECK) + self.px(gap::INLINE) + self.text_w(label, ts::SMALL))
    }

    /// Dropdown button (opens a menu on click).
    pub fn select(&mut self, id: Id, r: Rect, text: &str, enabled: bool, inset: bool) {
        let p = self.th.p;
        let rad = self.px(radius::MD);
        if !enabled {
            self.alpha(0.45);
        }
        let mut bg = if inset { p.input_inset } else { p.input };
        if self.hovered(id) && enabled {
            bg = bg.mix(p.control, 0.6);
        }
        self.fill(r, bg, rad);
        self.stroke(r, p.border, rad);
        let pad = self.px(gap::CONTROL_X);
        let isz = self.px(super::theme::icon::S);
        let ir = Rect::new(r.right() - pad - isz, r.y, isz, r.h).vcenter(isz);
        self.icon(ir, Icon::Chevron, p.text5);
        let tr = r.pad(pad, 0, pad + isz + self.px(gap::TIGHT), 0);
        self.text_mid_clip(tr, text, ts::SMALL, p.text, Align::Left);
        if !enabled {
            self.unalpha();
        }
        self.focus_ring(id, r, rad);
        self.hit(id, r, HitKind::Button, enabled);
    }

    /// Segment width so that `n` segments + gaps fit `w`, on the grid.
    pub fn seg_w(&self, w: i32, n: i32) -> i32 {
        let g = self.px(gap::TIGHT);
        let u = self.s.unit();
        ((w - g * (n - 1)) / n.max(1)) / u * u
    }

    /// Segmented choice: ids `base + i`, right-aligned in `r`.
    pub fn segmented(&mut self, base: Id, r: Rect, labels: &[&str], sel: usize, enabled: bool) {
        let p = self.th.p;
        let n = labels.len() as i32;
        let g = self.px(gap::TIGHT);
        let sw = self.seg_w(r.w, n);
        let total = sw * n + g * (n - 1);
        let mut x = r.right() - total;
        let rad = self.px(radius::MD);
        if !enabled {
            self.alpha(0.45);
        }
        for (i, l) in labels.iter().enumerate() {
            let id = base + i as Id;
            let sr = Rect::new(x, r.y, sw, r.h);
            let on = i == sel;
            let hov = self.hovered(id) && enabled;
            let (bg, bc, fg, st) = if on {
                (
                    p.accent_soft,
                    p.accent_soft_border,
                    p.accent,
                    ts::SMALL_STRONG,
                )
            } else {
                (
                    if hov { p.control } else { Color::TRANSPARENT },
                    p.border,
                    if hov { p.text2 } else { p.text4 },
                    ts::SMALL,
                )
            };
            self.fill(sr, bg, rad);
            self.stroke(sr, bc, rad);
            self.text_mid(
                sr.inset_xy(self.px(gap::TIGHT), 0),
                l,
                st,
                fg,
                Align::Center,
            );
            self.focus_ring(id, sr, rad);
            self.hit(id, sr, HitKind::Button, enabled);
            x += sw + g;
        }
        if !enabled {
            self.unalpha();
        }
    }

    /// Horizontal slider, `frac` 0..=1.
    pub fn slider(&mut self, id: Id, r: Rect, frac: f32, enabled: bool) {
        let p = self.th.p;
        let k = self.px(size::KNOB);
        let th = self.px(size::SLIDER_TRACK);
        let track = Rect::new(r.x + k / 2, r.cy() - th / 2, r.w - k, th);
        let frac = frac.clamp(0.0, 1.0);
        if !enabled {
            self.alpha(0.45);
        }
        self.fill(track, p.control, radius::FULL);
        let fw = (track.w as f32 * frac).round() as i32;
        self.fill(track.with_w(fw), p.accent, radius::FULL);
        let cx = (track.x + fw) as f32;
        let cy = r.y as f32 + r.h as f32 / 2.0;
        self.push(Prim::Circle {
            cx,
            cy: cy + self.s.fx(1.0),
            rad: k as f32 / 2.0,
            c: p.shadow.alpha(0.6),
        });
        self.push(Prim::Circle {
            cx,
            cy,
            rad: k as f32 / 2.0,
            c: if self.hovered(id) {
                p.knob.mix(p.accent, 0.12)
            } else {
                p.knob
            },
        });
        let kr = Rect::new(cx.round() as i32 - k / 2, r.cy() - k / 2, k, k);
        self.stroke(kr, p.border, radius::FULL);
        if !enabled {
            self.unalpha();
        }
        self.focus_ring(id, track, th);
        self.hit(id, r, HitKind::Slider, enabled);
    }

    /// Raised card.
    pub fn card(&mut self, r: Rect) {
        let p = self.th.p;
        let rad = self.px(radius::LG);
        if !self.th.dark {
            self.shadow(r, rad, self.px(sp4()), self.s.hair(), p.shadow.alpha(0.25));
        }
        self.fill(r, p.surface, rad);
        self.stroke(r, p.border, rad);
    }

    /// Chip with a caption ("soon").
    pub fn badge(&mut self, r: Rect, text: &str) {
        let p = self.th.p;
        self.fill(r, p.control, self.px(radius::SM));
        self.text_mid(r, text, ts::CAPTION, p.text4, Align::Center);
    }
    pub fn badge_w(&self, text: &str) -> i32 {
        self.grid_up(self.text_w(text, ts::CAPTION) + 2 * self.px(gap::INLINE))
    }

    /// Rounded-square avatar with initials.
    pub fn avatar(&mut self, r: Rect, initials: &str, c: Color) {
        self.fill(r, c, self.px(radius::MD));
        let st = TextStyle {
            weight: 700,
            ..ts::SMALL_STRONG
        };
        self.text_mid(r, initials, st, Color::WHITE, Align::Center);
    }

    /// Thin overlay scrollbar for a viewport.
    pub fn scrollbar(&mut self, view: Rect, content_h: i32, offset: i32) {
        if content_h <= view.h || view.h <= 0 {
            return;
        }
        let w = self.px(size::SCROLLBAR);
        let m = self.px(gap::TIGHT);
        let track_h = view.h - 2 * m;
        let th = (track_h as i64 * view.h as i64 / content_h as i64) as i32;
        let th = th.max(self.px(sp24()));
        let max_off = content_h - view.h;
        let y = view.y + m + ((track_h - th) as i64 * offset as i64 / max_off.max(1) as i64) as i32;
        let r = Rect::new(view.right() - w - m, y, w, th);
        let c = self.th.p.text5.alpha(0.5);
        self.fill(r, c, radius::FULL);
    }
}

const fn sp4() -> i32 {
    super::theme::sp::S4
}
const fn sp24() -> i32 {
    super::theme::sp::S24
}

/// Danger text on the HUD (slightly lighter for contrast on dark video).
fn hexd(c: Color) -> Color {
    c.mix(Color::WHITE, 0.1)
}

/// Initials for an avatar ("Office PC" -> "OP", "541 209 033" -> "54").
pub fn initials(name: &str) -> String {
    let words: Vec<&str> = name.split_whitespace().collect();
    let mut out = String::new();
    match words.as_slice() {
        [] => {}
        [one] => out.extend(one.chars().take(2)),
        [a, b, ..] => {
            out.extend(a.chars().take(1));
            out.extend(b.chars().take(1));
        }
    }
    out.to_uppercase()
}

/// Stable avatar colour for a key.
pub fn avatar_color(key: &str) -> Color {
    let h = key.bytes().fold(2_166_136_261u32, |h, b| {
        (h ^ u32::from(b)).wrapping_mul(16_777_619)
    });
    super::theme::AVATARS[(h as usize) % super::theme::AVATARS.len()]
}
