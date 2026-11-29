//! Design tokens, extracted from `design/project/*.dc.html` and regularised:
//! near-duplicate values of the mockups are snapped to one token (paddings
//! 10/12/14 -> 12 or 16, radii 7/8/9 -> 8, 10/12/14 -> 12, control heights
//! 38/42/44 -> 40, 26/28/30/34 -> 32 ...). Layout code uses only these
//! names; every length is in DIPs on a 4 px grid with an 8 px rhythm and is
//! converted to device pixels by [`super::layout::Scale`].

/// Straight-alpha sRGB colour.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

/// `0xRRGGBB`, opaque.
pub const fn hex(v: u32) -> Color {
    hexa(v, 1.0)
}

/// `0xRRGGBB` with alpha.
pub const fn hexa(v: u32, a: f32) -> Color {
    Color {
        r: ((v >> 16) & 0xff) as f32 / 255.0,
        g: ((v >> 8) & 0xff) as f32 / 255.0,
        b: (v & 0xff) as f32 / 255.0,
        a,
    }
}

impl Color {
    pub const TRANSPARENT: Color = hexa(0, 0.0);
    pub const WHITE: Color = hex(0xffffff);

    /// Same colour with the alpha multiplied by `k`.
    pub fn alpha(self, k: f32) -> Color {
        Color {
            a: self.a * k.clamp(0.0, 1.0),
            ..self
        }
    }

    /// Linear blend towards `o` (t = 0 -> self, 1 -> o).
    pub fn mix(self, o: Color, t: f32) -> Color {
        let t = t.clamp(0.0, 1.0);
        let l = |a: f32, b: f32| a + (b - a) * t;
        Color {
            r: l(self.r, o.r),
            g: l(self.g, o.g),
            b: l(self.b, o.b),
            a: l(self.a, o.a),
        }
    }

    /// GDI `COLORREF` (0x00BBGGRR), alpha ignored.
    pub fn colorref(self) -> u32 {
        let c = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
        c(self.r) | (c(self.g) << 8) | (c(self.b) << 16)
    }

    /// WCAG relative luminance.
    #[cfg(test)]
    pub fn luminance(self) -> f32 {
        let f = |c: f32| {
            if c <= 0.039_28 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * f(self.r) + 0.7152 * f(self.g) + 0.0722 * f(self.b)
    }

    /// WCAG contrast ratio against `o` (both treated as opaque).
    #[cfg(test)]
    pub fn contrast(self, o: Color) -> f32 {
        let (a, b) = (self.luminance(), o.luminance());
        (a.max(b) + 0.05) / (a.min(b) + 0.05)
    }
}

// ------------------------------------------------------------------ spacing

/// Spacing scale (DIP). 4 px grid, 8 px rhythm: prefer `S8`/`S16`/`S24`.
pub mod sp {
    pub const S4: i32 = 4;
    pub const S8: i32 = 8;
    pub const S12: i32 = 12;
    pub const S16: i32 = 16;
    pub const S24: i32 = 24;
    pub const S48: i32 = 48;
}

/// Semantic spacing (DIP).
pub mod gap {
    use super::sp;
    /// Outer margin of every window and panel.
    pub const WINDOW: i32 = sp::S24;
    /// Between independent blocks of a column.
    pub const BLOCK: i32 = sp::S24;
    /// Between consecutive form fields.
    pub const FIELD: i32 = sp::S16;
    /// Label (caption/overline) to its field.
    pub const LABEL: i32 = sp::S8;
    /// Between inline items (icon-text, button-button, list cards).
    pub const INLINE: i32 = sp::S8;
    /// Tight pairs (icon buttons in a group, title-description).
    pub const TIGHT: i32 = sp::S4;
    /// Horizontal padding inside inputs, cards and list rows.
    pub const CONTROL_X: i32 = sp::S12;
    /// Horizontal padding inside setting rows / dialogs.
    pub const ROW_X: i32 = sp::S16;
    /// Horizontal padding inside text buttons.
    pub const BUTTON_X: i32 = sp::S16;
}

/// Control and component sizes (DIP).
pub mod size {
    /// Primary form controls (ID field, password, Connect).
    pub const LARGE: i32 = 40;
    /// Dialog buttons.
    pub const DEFAULT: i32 = 36;
    /// Compact controls: settings inputs/selects/segments, toolbar buttons.
    pub const COMPACT: i32 = 32;
    /// Inline icon buttons inside cards.
    pub const SMALL: i32 = 24;
    /// Minimum height of a settings row / list card.
    pub const ROW: i32 = 56;
    /// Fixed width of the control column in settings rows.
    pub const CONTROL_COL: i32 = 240;
    pub const TOGGLE_W: i32 = 36;
    pub const TOGGLE_H: i32 = 20;
    pub const KNOB: i32 = 16;
    pub const CHECK: i32 = 16;
    pub const DOT: i32 = 8;
    pub const AVATAR: i32 = 32;
    pub const AVATAR_LG: i32 = 48;
    pub const BADGE_H: i32 = 20;
    pub const SWATCH: i32 = 24;
    pub const SLIDER_TRACK: i32 = 4;
    pub const SCROLLBAR: i32 = 4;
    pub const TIMER_RING: i32 = 40;
    pub const TIMER_STROKE: i32 = 4;
    pub const ACCENT_BAR: i32 = 4;
    pub const TAB_UNDERLINE: i32 = 2;
    /// Main window: "my PC" column width.
    pub const LEFT_COL: i32 = 296;
    /// Settings: navigation column width.
    pub const NAV_COL: i32 = 192;
    pub const NAV_ITEM: i32 = 36;
    /// Settings: bottom bar height.
    pub const FOOTER: i32 = 56;
    /// Session toolbar pill height.
    pub const PILL: i32 = 48;
    pub const TOOLTIP: i32 = 32;
    /// Tooltips wrap beyond this width.
    pub const TOOLTIP_MAX: i32 = 280;
    /// Session overlay card width.
    pub const OVERLAY_W: i32 = 360;
}

/// Icon size grid (DIP); icons are drawn on a 16-unit canvas and scaled.
pub mod icon {
    pub const S: i32 = 16;
    pub const M: i32 = 20;
    pub const L: i32 = 24;
}

/// Corner radii (DIP). `FULL` = half of the smaller side.
pub mod radius {
    pub const SM: i32 = 4;
    pub const MD: i32 = 8;
    pub const LG: i32 = 12;
    pub const FULL: i32 = 9999;
}

/// Keyboard focus ring.
pub const FOCUS_RING: i32 = 2;

/// Window sizes (DIP).
pub mod win {
    pub const MAIN: (i32, i32) = (920, 648);
    pub const MAIN_MIN: (i32, i32) = (720, 528);
    pub const SETTINGS: (i32, i32) = (760, 560);
    pub const CONSENT: (i32, i32) = (424, 272);
}

// ---------------------------------------------------------------- motion

/// Durations (ms). 120-280 ms ease-out per the brief.
pub mod dur {
    pub const FAST: u32 = 120;
    pub const BASE: u32 = 180;
    pub const SLOW: u32 = 280;
    pub const CASCADE_STEP: u32 = 40;
    pub const ROTATE: u32 = 400;
    pub const SHAKE: u32 = 360;
    pub const COPIED: u32 = 1200;
    pub const PULSE: u32 = 1200;
    /// Frame interval of a running animation.
    pub const FRAME: u32 = 16;
}

/// Easing curves, `t` in 0..=1.
pub mod ease {
    pub fn out(t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        1.0 - (1.0 - t).powi(3)
    }
    /// Damped horizontal shake offset in -1..=1 (3 swings).
    pub fn shake(t: f32) -> f32 {
        let t = t.clamp(0.0, 1.0);
        (t * std::f32::consts::PI * 6.0).sin() * (1.0 - t)
    }
}

/// Shake amplitude (DIP).
pub const SHAKE_DX: i32 = 8;
/// Rise distance of appearing cards / panels (DIP).
pub const RISE_DY: i32 = 8;
/// Initial scale of appearing overlays/dialogs.
pub const APPEAR_SCALE: f32 = 0.96;

// ---------------------------------------------------------------- type

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextStyle {
    /// Font size, DIP.
    pub size: f32,
    /// Line height, DIP (multiple of 4).
    pub line: i32,
    pub weight: u16,
    pub mono: bool,
    pub caps: bool,
    /// Letter spacing, em.
    pub tracking: f32,
}

const fn style(size: f32, line: i32, weight: u16) -> TextStyle {
    TextStyle {
        size,
        line,
        weight,
        mono: false,
        caps: false,
        tracking: 0.0,
    }
}

const fn mono(size: f32, line: i32, weight: u16, tracking: f32) -> TextStyle {
    TextStyle {
        size,
        line,
        weight,
        mono: true,
        caps: false,
        tracking,
    }
}

/// Type ramp (mockup sizes 10/11 -> 11, 12, 13, 14/15 -> 15, 16/18 -> 18, 22).
pub mod ts {
    use super::{TextStyle, mono, style};
    pub const CAPTION: TextStyle = style(11.0, 16, 400);
    pub const CAPTION_STRONG: TextStyle = style(11.0, 16, 600);
    pub const OVERLINE: TextStyle = TextStyle {
        caps: true,
        tracking: 0.06,
        ..style(11.0, 16, 600)
    };
    pub const SMALL: TextStyle = style(12.0, 16, 400);
    pub const SMALL_STRONG: TextStyle = style(12.0, 16, 600);
    pub const BODY: TextStyle = style(13.0, 20, 400);
    pub const BODY_STRONG: TextStyle = style(13.0, 20, 600);
    pub const BUTTON_LG: TextStyle = style(15.0, 20, 600);
    pub const SUBTITLE: TextStyle = style(15.0, 20, 700);
    pub const TITLE: TextStyle = style(18.0, 24, 700);
    pub const MONO_SM: TextStyle = mono(11.0, 16, 400, 0.0);
    pub const MONO_MD: TextStyle = mono(15.0, 20, 400, 0.12);
    pub const MONO_LG: TextStyle = mono(18.0, 24, 400, 0.06);
    pub const MONO_STRONG: TextStyle = mono(13.0, 20, 700, 0.0);
    pub const DISPLAY: TextStyle = mono(22.0, 28, 700, 0.06);
}

/// UI font families, first installed one wins.
pub const FONT_UI: &[&str] = &["Segoe UI Variable Text", "Segoe UI"];
pub const FONT_MONO: &[&str] = &["Cascadia Mono", "Cascadia Code", "Consolas"];

// ---------------------------------------------------------------- colour

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Accent {
    #[default]
    Blue,
    Green,
    Amber,
    Pink,
    Violet,
}

impl Accent {
    pub const ALL: [Accent; 5] = [
        Accent::Blue,
        Accent::Green,
        Accent::Amber,
        Accent::Pink,
        Accent::Violet,
    ];

    pub fn parse(s: &str) -> Accent {
        match s.trim().to_ascii_lowercase().as_str() {
            "green" => Accent::Green,
            "amber" => Accent::Amber,
            "pink" => Accent::Pink,
            "violet" => Accent::Violet,
            _ => Accent::Blue,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Accent::Blue => "blue",
            Accent::Green => "green",
            Accent::Amber => "amber",
            Accent::Pink => "pink",
            Accent::Violet => "violet",
        }
    }

    /// (accent, gradient end) for the theme.
    pub fn colors(self, dark: bool) -> (Color, Color) {
        match (self, dark) {
            (Accent::Blue, true) => (hex(0x4F78FF), hex(0x5B4FFF)),
            (Accent::Blue, false) => (hex(0x2563EB), hex(0x4040D4)),
            (Accent::Green, true) => (hex(0x34C77B), hex(0x22A866)),
            (Accent::Green, false) => (hex(0x16A34A), hex(0x15803D)),
            (Accent::Amber, true) => (hex(0xF59E0B), hex(0xE07B0B)),
            (Accent::Amber, false) => (hex(0xD97706), hex(0xB45309)),
            (Accent::Pink, true) => (hex(0xEC4899), hex(0xD9367F)),
            (Accent::Pink, false) => (hex(0xDB2777), hex(0xBE185D)),
            (Accent::Violet, true) => (hex(0x8B5CF6), hex(0x7444E8)),
            (Accent::Violet, false) => (hex(0x7C3AED), hex(0x6D28D9)),
        }
    }
}

/// Avatar backgrounds (white initials).
pub const AVATARS: [Color; 6] = [
    hex(0x3D5AF1),
    hex(0x7C3AED),
    hex(0xBE5032),
    hex(0x0E8A5F),
    hex(0xB4417A),
    hex(0x2F7FA8),
];

/// Semantic palette.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    /// Left column, settings content, title bar.
    pub window: Color,
    /// Right column, settings navigation and footer.
    pub canvas: Color,
    /// Cards and raised surfaces.
    pub surface: Color,
    /// Status pill, list cards.
    pub sunken: Color,
    /// Text input background on `canvas`.
    pub input: Color,
    /// Text input / select background inside a `surface` card.
    pub input_inset: Color,
    /// Secondary button / toggle-off background.
    pub control: Color,
    pub control_hover: Color,
    /// Control and card border.
    pub border: Color,
    /// Dividers between rows and columns.
    pub divider: Color,
    pub text: Color,
    pub text2: Color,
    pub text3: Color,
    pub text4: Color,
    pub text5: Color,
    pub disabled: Color,
    pub accent: Color,
    pub accent_end: Color,
    pub on_accent: Color,
    pub accent_soft: Color,
    pub accent_soft_border: Color,
    pub success: Color,
    pub warning: Color,
    pub warning_soft: Color,
    pub danger: Color,
    pub danger_soft: Color,
    pub danger_soft_border: Color,
    pub knob: Color,
    pub shadow: Color,
    /// Session overlays (always dark: they sit on remote video).
    pub hud: Color,
    pub hud_border: Color,
    pub hud_hover: Color,
    pub hud_text: Color,
    pub hud_muted: Color,
    pub hud_tip: Color,
}

impl Palette {
    pub fn new(dark: bool, accent: Accent) -> Palette {
        let (a, a_end) = accent.colors(dark);
        // Session HUD (toolbar pill, overlays, tooltips over video): follows
        // the theme like every other window.
        let hud = if dark {
            (
                hexa(0x0D1117, 0.92),
                hexa(0xFFFFFF, 0.12),
                hexa(0xFFFFFF, 0.10),
                hex(0xC2C6D8),
                hex(0x8B90A0),
                hex(0x161B2C),
            )
        } else {
            (
                hexa(0xFFFFFF, 0.95),
                hexa(0x0D1117, 0.10),
                hexa(0x0D1117, 0.06),
                hex(0x2A3048),
                hex(0x6B7088),
                hex(0xFFFFFF),
            )
        };
        if dark {
            Palette {
                window: hex(0x0D1117),
                canvas: hex(0x0B0E18),
                surface: hex(0x161B2C),
                sunken: hex(0x0F1420),
                input: hex(0x161B2C),
                input_inset: hex(0x0D1117),
                control: hex(0x1E2540),
                control_hover: hex(0x283052),
                border: hex(0x1E2540),
                divider: hex(0x1A1E2E),
                text: hex(0xE8EAED),
                text2: hex(0xC2C6D8),
                text3: hex(0xA0A6C0),
                text4: hex(0x8B90A0),
                text5: hex(0x6B7094),
                disabled: hex(0x4A4F66),
                accent: a,
                accent_end: a_end,
                on_accent: Color::WHITE,
                accent_soft: a.mix(hex(0x0D1117), 0.82),
                accent_soft_border: a.mix(hex(0x0D1117), 0.65),
                success: hex(0x34C77B),
                warning: hex(0xF59E0B),
                warning_soft: hex(0xF59E0B).mix(hex(0x0D1117), 0.85),
                danger: hex(0xEF4444),
                danger_soft: hex(0x2D1515),
                danger_soft_border: hex(0x4A1D1D),
                knob: Color::WHITE,
                shadow: hexa(0x000000, 0.45),
                hud: hud.0,
                hud_border: hud.1,
                hud_hover: hud.2,
                hud_text: hud.3,
                hud_muted: hud.4,
                hud_tip: hud.5,
            }
        } else {
            Palette {
                window: hex(0xEEF0F8),
                canvas: hex(0xF7F8FD),
                surface: hex(0xFFFFFF),
                sunken: hex(0xF5F7FF),
                input: hex(0xFFFFFF),
                input_inset: hex(0xF7F8FD),
                control: hex(0xE6E9F4),
                control_hover: hex(0xDCE0EE),
                border: hex(0xD0D5E8),
                divider: hex(0xD5D9E8),
                text: hex(0x1A1D2E),
                text2: hex(0x3A3F5A),
                text3: hex(0x4E5470),
                text4: hex(0x5F647E),
                text5: hex(0x6B7094),
                disabled: hex(0x9298B0),
                accent: a,
                accent_end: a_end,
                on_accent: Color::WHITE,
                accent_soft: a.mix(Color::WHITE, 0.9),
                accent_soft_border: a.mix(Color::WHITE, 0.7),
                success: hex(0x16A34A),
                warning: hex(0xB45309),
                warning_soft: hex(0xFEF3C7),
                danger: hex(0xDC2626),
                danger_soft: hex(0xFEECEC),
                danger_soft_border: hex(0xF8C9C9),
                knob: Color::WHITE,
                shadow: hexa(0x1A1D2E, 0.18),
                hud: hud.0,
                hud_border: hud.1,
                hud_hover: hud.2,
                hud_text: hud.3,
                hud_muted: hud.4,
                hud_tip: hud.5,
            }
        }
    }
}

/// Resolved theme for painting.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Theme {
    pub dark: bool,
    pub accent: Accent,
    pub p: Palette,
}

impl Theme {
    pub fn new(dark: bool, accent: Accent) -> Theme {
        Theme {
            dark,
            accent,
            p: Palette::new(dark, accent),
        }
    }
}

/// `[ui] theme` value -> dark?, given whether the system uses dark apps.
pub fn resolve_dark(config: &str, system_dark: bool) -> bool {
    match config.trim().to_ascii_lowercase().as_str() {
        "dark" => true,
        "light" => false,
        _ => system_dark,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every spacing/size token is on the 4 px grid.
    #[test]
    fn tokens_on_grid() {
        for v in [
            sp::S4,
            sp::S8,
            sp::S12,
            sp::S16,
            sp::S24,
            sp::S48,
            gap::WINDOW,
            gap::BLOCK,
            gap::FIELD,
            gap::LABEL,
            gap::INLINE,
            gap::TIGHT,
            gap::CONTROL_X,
            gap::ROW_X,
            gap::BUTTON_X,
            size::LARGE,
            size::DEFAULT,
            size::COMPACT,
            size::SMALL,
            size::ROW,
            size::CONTROL_COL,
            size::TOGGLE_W,
            size::TOGGLE_H,
            size::KNOB,
            size::CHECK,
            size::DOT,
            size::AVATAR,
            size::AVATAR_LG,
            size::BADGE_H,
            size::SWATCH,
            size::SLIDER_TRACK,
            size::SCROLLBAR,
            size::TIMER_RING,
            size::TIMER_STROKE,
            size::ACCENT_BAR,
            size::LEFT_COL,
            size::NAV_COL,
            size::NAV_ITEM,
            size::FOOTER,
            size::PILL,
            size::TOOLTIP,
            size::TOOLTIP_MAX,
            size::OVERLAY_W,
            icon::S,
            icon::M,
            icon::L,
            radius::SM,
            radius::MD,
            radius::LG,
            win::MAIN.0,
            win::MAIN.1,
            win::MAIN_MIN.0,
            win::MAIN_MIN.1,
            win::SETTINGS.0,
            win::SETTINGS.1,
            win::CONSENT.0,
            win::CONSENT.1,
        ] {
            assert_eq!(v % 4, 0, "{v} is off the 4 px grid");
        }
        for s in [
            ts::CAPTION,
            ts::OVERLINE,
            ts::SMALL,
            ts::BODY,
            ts::BUTTON_LG,
            ts::TITLE,
            ts::MONO_MD,
            ts::MONO_LG,
            ts::DISPLAY,
        ] {
            assert_eq!(s.line % 4, 0);
        }
    }

    /// Body text keeps AA contrast (4.5:1) on its backgrounds in both themes.
    #[test]
    fn text_contrast_aa() {
        for dark in [true, false] {
            for a in Accent::ALL {
                let p = Palette::new(dark, a);
                for bg in [p.window, p.canvas, p.surface, p.sunken, p.input] {
                    assert!(p.text.contrast(bg) >= 7.0, "dark={dark}");
                    assert!(p.text2.contrast(bg) >= 4.5, "dark={dark}");
                    assert!(p.text4.contrast(bg) >= 4.5, "dark={dark}");
                }
                for bg in [p.window, p.canvas, p.surface] {
                    assert!(p.text5.contrast(bg) >= 3.0, "dark={dark}");
                }
            }
        }
    }

    #[test]
    fn theme_resolution() {
        assert!(resolve_dark("dark", false));
        assert!(!resolve_dark("LIGHT", true));
        assert!(resolve_dark("auto", true));
        assert!(!resolve_dark("", false));
        assert_eq!(Accent::parse("Pink"), Accent::Pink);
        assert_eq!(Accent::parse("?"), Accent::Blue);
        for a in Accent::ALL {
            assert_eq!(Accent::parse(a.as_str()), a);
        }
        assert_eq!(hex(0x102030).colorref(), 0x302010);
    }
}
