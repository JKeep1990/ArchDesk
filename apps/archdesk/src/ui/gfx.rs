//! Direct2D / DirectWrite backend: paints a [`Scene`] into a 32-bit DIB
//! (software DC render target: deterministic, no GPU wake-ups, works for
//! layered windows and offscreen snapshots alike), measures text with the
//! same layout settings it paints with, and writes PNG snapshots via WIC.
//! Fonts are system fonts only (Segoe UI Variable -> Segoe UI, Cascadia ->
//! Consolas); icons are path geometry.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ptr::null_mut;

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::core::{BOOL, Interface, PCWSTR};
use windows_numerics::{Matrix3x2, Vector2};
use windows_sys::Win32::Graphics::Gdi as sgdi;

use super::icons::{self, Cmd, Icon};
use super::layout::{Rect, Scale};
use super::scene::{Align, Prim, Scene};
use super::theme::{Color, FONT_MONO, FONT_UI, TextStyle};

fn wz(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn col(c: Color) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: c.r,
        g: c.g,
        b: c.b,
        a: c.a,
    }
}

fn rf(r: Rect) -> D2D_RECT_F {
    D2D_RECT_F {
        left: r.x as f32,
        top: r.y as f32,
        right: r.right() as f32,
        bottom: r.bottom() as f32,
    }
}

fn v2(x: f32, y: f32) -> Vector2 {
    Vector2 { X: x, Y: y }
}

const IDENTITY: Matrix3x2 = Matrix3x2 {
    M11: 1.0,
    M12: 0.0,
    M21: 0.0,
    M22: 1.0,
    M31: 0.0,
    M32: 0.0,
};

fn mul(a: &Matrix3x2, b: &Matrix3x2) -> Matrix3x2 {
    Matrix3x2 {
        M11: a.M11 * b.M11 + a.M12 * b.M21,
        M12: a.M11 * b.M12 + a.M12 * b.M22,
        M21: a.M21 * b.M11 + a.M22 * b.M21,
        M22: a.M21 * b.M12 + a.M22 * b.M22,
        M31: a.M31 * b.M11 + a.M32 * b.M21 + b.M31,
        M32: a.M31 * b.M12 + a.M32 * b.M22 + b.M32,
    }
}

fn scale_about(s: f32, cx: f32, cy: f32, dx: f32, dy: f32) -> Matrix3x2 {
    Matrix3x2 {
        M11: s,
        M12: 0.0,
        M21: 0.0,
        M22: s,
        M31: cx - s * cx + dx,
        M32: cy - s * cy + dy,
    }
}

fn rotate_about(deg: f32, cx: f32, cy: f32) -> Matrix3x2 {
    let (sn, cs) = deg.to_radians().sin_cos();
    Matrix3x2 {
        M11: cs,
        M12: sn,
        M21: -sn,
        M22: cs,
        M31: cx - cs * cx + sn * cy,
        M32: cy - sn * cx - cs * cy,
    }
}

// ------------------------------------------------------------------ text

struct Family {
    name: String,
    /// Cap height / em (for optical vertical centring).
    cap: f32,
}

type FormatKey = (bool, u16, u32);

/// DirectWrite text engine (one per UI thread).
pub struct Text {
    dw: IDWriteFactory,
    ui: Family,
    mono: Family,
    formats: RefCell<HashMap<FormatKey, (IDWriteTextFormat, IDWriteInlineObject)>>,
    /// Layouts and sizes of recent texts: a window paints and measures the
    /// same labels again with every frame.
    layouts: RefCell<HashMap<u64, IDWriteTextLayout>>,
    sizes: RefCell<HashMap<u64, (i32, i32)>>,
}

/// Entries kept in the text caches (then they start over).
const MAX_LAYOUTS: usize = 600;
const MAX_SIZES: usize = 8000;

/// Everything a text layout depends on.
fn text_key(text: &str, st: TextStyle, s: Scale, max_w: f32, wrap: bool, align: Align) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    (st.mono, st.caps, st.weight, st.line, s.dpi, wrap).hash(&mut h);
    (st.size.to_bits(), st.tracking.to_bits(), max_w.to_bits()).hash(&mut h);
    (align as u8).hash(&mut h);
    h.finish()
}

fn resolve_family(dw: &IDWriteFactory, names: &[&str]) -> Family {
    // SAFETY: plain DirectWrite queries on live objects.
    unsafe {
        let mut coll: Option<IDWriteFontCollection> = None;
        if dw.GetSystemFontCollection(&mut coll, false).is_ok()
            && let Some(coll) = coll
        {
            for n in names {
                let w = wz(n);
                let (mut idx, mut exists) = (0u32, BOOL(0));
                if coll
                    .FindFamilyName(PCWSTR(w.as_ptr()), &mut idx, &mut exists)
                    .is_ok()
                    && exists.as_bool()
                {
                    let mut cap = 0.7;
                    if let Ok(fam) = coll.GetFontFamily(idx)
                        && let Ok(font) = fam.GetFirstMatchingFont(
                            DWRITE_FONT_WEIGHT_NORMAL,
                            DWRITE_FONT_STRETCH_NORMAL,
                            DWRITE_FONT_STYLE_NORMAL,
                        )
                    {
                        let mut m = DWRITE_FONT_METRICS::default();
                        font.GetMetrics(&mut m);
                        if m.designUnitsPerEm > 0 && m.capHeight > 0 {
                            cap = f32::from(m.capHeight) / f32::from(m.designUnitsPerEm);
                        }
                    }
                    return Family {
                        name: (*n).to_owned(),
                        cap,
                    };
                }
            }
        }
    }
    Family {
        name: names.last().copied().unwrap_or("Segoe UI").to_owned(),
        cap: 0.7,
    }
}

impl Text {
    pub fn new() -> Result<Text, String> {
        // SAFETY: creating the shared DirectWrite factory.
        let dw: IDWriteFactory = unsafe { DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED) }
            .map_err(|e| format!("DirectWrite: {e}"))?;
        let ui = resolve_family(&dw, FONT_UI);
        let mono = resolve_family(&dw, FONT_MONO);
        Ok(Text {
            dw,
            ui,
            mono,
            formats: RefCell::new(HashMap::new()),
            layouts: RefCell::new(HashMap::new()),
            sizes: RefCell::new(HashMap::new()),
        })
    }

    /// Resolved family name (also used for GDI fonts of EDIT controls).
    pub fn family(&self, mono: bool) -> &str {
        if mono { &self.mono.name } else { &self.ui.name }
    }

    fn format(&self, st: TextStyle, s: Scale) -> Option<(IDWriteTextFormat, IDWriteInlineObject)> {
        let px = s.fx(st.size);
        let key = (st.mono, st.weight, px.to_bits());
        if let Some(f) = self.formats.borrow().get(&key) {
            return Some(f.clone());
        }
        let fam = wz(self.family(st.mono));
        let loc = wz("");
        // SAFETY: valid strings; the factory is live.
        let f = unsafe {
            let f = self
                .dw
                .CreateTextFormat(
                    PCWSTR(fam.as_ptr()),
                    None,
                    DWRITE_FONT_WEIGHT(i32::from(st.weight)),
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    px,
                    PCWSTR(loc.as_ptr()),
                )
                .ok()?;
            let sign = self.dw.CreateEllipsisTrimmingSign(&f).ok()?;
            (f, sign)
        };
        self.formats.borrow_mut().insert(key, f.clone());
        Some(f)
    }

    /// Baseline offset inside one line box (cap height centred, whole px).
    fn baseline(&self, st: TextStyle, s: Scale) -> f32 {
        let cap = if st.mono { self.mono.cap } else { self.ui.cap };
        let lh = s.px(st.line) as f32;
        (lh / 2.0 + cap * s.fx(st.size) / 2.0).round()
    }

    /// Text layout with the exact settings used for painting (shared: never
    /// change a returned layout).
    pub fn layout(
        &self,
        text: &str,
        st: TextStyle,
        s: Scale,
        max_w: f32,
        wrap: bool,
        align: Align,
    ) -> Option<IDWriteTextLayout> {
        let key = text_key(text, st, s, max_w, wrap, align);
        if let Some(l) = self.layouts.borrow().get(&key) {
            return Some(l.clone());
        }
        let l = self.new_layout(text, st, s, max_w, wrap, align)?;
        let mut c = self.layouts.borrow_mut();
        if c.len() >= MAX_LAYOUTS {
            c.clear();
        }
        c.insert(key, l.clone());
        Some(l)
    }

    fn new_layout(
        &self,
        text: &str,
        st: TextStyle,
        s: Scale,
        max_w: f32,
        wrap: bool,
        align: Align,
    ) -> Option<IDWriteTextLayout> {
        let owned;
        let text = if st.caps {
            owned = text.to_uppercase();
            owned.as_str()
        } else {
            text
        };
        let (fmt, sign) = self.format(st, s)?;
        let w: Vec<u16> = text.encode_utf16().collect();
        let lh = s.px(st.line) as f32;
        // SAFETY: valid format and string.
        unsafe {
            let l = self
                .dw
                .CreateTextLayout(&w, &fmt, max_w.max(1.0), lh * 64.0)
                .ok()?;
            let _ = l.SetWordWrapping(if wrap {
                DWRITE_WORD_WRAPPING_WRAP
            } else {
                DWRITE_WORD_WRAPPING_NO_WRAP
            });
            if !wrap {
                let t = DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    delimiter: 0,
                    delimiterCount: 0,
                };
                let _ = l.SetTrimming(&t, &sign);
            }
            let _ = l.SetTextAlignment(match align {
                Align::Left => DWRITE_TEXT_ALIGNMENT_LEADING,
                Align::Center => DWRITE_TEXT_ALIGNMENT_CENTER,
                Align::Right => DWRITE_TEXT_ALIGNMENT_TRAILING,
            });
            let _ = l.SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, lh, self.baseline(st, s));
            if st.tracking != 0.0
                && let Ok(l1) = l.cast::<IDWriteTextLayout1>()
            {
                let range = DWRITE_TEXT_RANGE {
                    startPosition: 0,
                    length: w.len() as u32,
                };
                let _ = l1.SetCharacterSpacing(0.0, st.tracking * s.fx(st.size), 0.0, range);
            }
            Some(l)
        }
    }

    /// (width, height) in px; `wrap_w` = wrap to this width.
    pub fn measure(&self, text: &str, st: TextStyle, s: Scale, wrap_w: Option<i32>) -> (i32, i32) {
        let lh = s.px(st.line);
        let max_w = wrap_w.map_or(100_000.0, |w| w as f32);
        let key = text_key(text, st, s, max_w, wrap_w.is_some(), Align::Left);
        if let Some(r) = self.sizes.borrow().get(&key) {
            return *r;
        }
        let Some(l) = self.new_layout(text, st, s, max_w, wrap_w.is_some(), Align::Left) else {
            return (0, lh);
        };
        let mut m = DWRITE_TEXT_METRICS::default();
        // SAFETY: valid layout.
        if unsafe { l.GetMetrics(&mut m) }.is_err() {
            return (0, lh);
        }
        // Trailing tracking adds space after the last glyph: drop it.
        let tr = if st.tracking != 0.0 {
            st.tracking * s.fx(st.size)
        } else {
            0.0
        };
        let w = (m.widthIncludingTrailingWhitespace - tr).max(0.0).ceil() as i32;
        let r = (w, lh * m.lineCount.max(1) as i32);
        let mut c = self.sizes.borrow_mut();
        if c.len() >= MAX_SIZES {
            c.clear();
        }
        c.insert(key, r);
        r
    }
}

// The per-thread Direct2D / DirectWrite objects are NEVER released by a
// thread-local destructor: those run during process exit (FLS callbacks)
// after WARP's worker threads were terminated, and releasing the software
// render target there raised STATUS_INVALID_PARAMETER inside D3D10Warp.dll
// ("crash when closing the session / clicking pin"). Threads that end while
// the process lives call [`release_thread`] explicitly.
thread_local! {
    static TEXT: RefCell<std::mem::ManuallyDrop<Option<std::rc::Rc<Text>>>> =
        const { RefCell::new(std::mem::ManuallyDrop::new(None)) };
    static PAINTER: RefCell<std::mem::ManuallyDrop<Option<std::rc::Rc<Painter>>>> =
        const { RefCell::new(std::mem::ManuallyDrop::new(None)) };
}

/// UI render targets on the GPU (`[graphics] ui_renderer = "hardware"`).
static HARDWARE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Switches the UI render target type; this thread's targets are recreated
/// with the next frame (other UI threads with their next painter).
pub fn set_hardware(on: bool) {
    if HARDWARE.swap(on, std::sync::atomic::Ordering::Relaxed) != on {
        PAINTER.with(|p| drop(p.borrow_mut().take()));
    }
}

/// The UI paints on a hardware render target right now.
pub fn hardware() -> bool {
    HARDWARE.load(std::sync::atomic::Ordering::Relaxed)
}

/// Largest surface side we paint (WARP's texture limit is 16384).
pub const MAX_SURFACE: i32 = 16_384;

/// Releases this thread's Direct2D / DirectWrite objects (a UI thread that
/// ends while the process keeps running, e.g. a session viewer).
pub fn release_thread() {
    let p = PAINTER.with(|p| p.borrow_mut().take());
    drop(p);
    let t = TEXT.with(|t| t.borrow_mut().take());
    drop(t);
}

/// The thread's text engine.
pub fn text() -> Result<std::rc::Rc<Text>, String> {
    TEXT.with(|t| {
        let mut t = t.borrow_mut();
        if let Some(x) = t.as_ref() {
            return Ok(x.clone());
        }
        let x = std::rc::Rc::new(Text::new()?);
        **t = Some(x.clone());
        Ok(x)
    })
}

// --------------------------------------------------------------- surface

/// 32-bit top-down DIB section selected into a memory DC.
pub struct Surface {
    pub dc: sgdi::HDC,
    bmp: sgdi::HBITMAP,
    old: sgdi::HGDIOBJ,
    bits: *mut u8,
    pub w: i32,
    pub h: i32,
}

impl Surface {
    pub fn new() -> Surface {
        // SAFETY: memory DC compatible with the screen.
        let dc = unsafe { sgdi::CreateCompatibleDC(null_mut()) };
        Surface {
            dc,
            bmp: null_mut(),
            old: null_mut(),
            bits: null_mut(),
            w: 0,
            h: 0,
        }
    }

    /// (Re)allocates the bitmap when the size changes.
    pub fn ensure(&mut self, w: i32, h: i32) -> bool {
        let (w, h) = (w.max(1), h.max(1));
        if (w, h) == (self.w, self.h) && !self.bmp.is_null() {
            return true;
        }
        self.free();
        // SAFETY: a valid BITMAPINFO for a 32-bit top-down DIB.
        unsafe {
            let mut bi: sgdi::BITMAPINFO = std::mem::zeroed();
            bi.bmiHeader.biSize = size_of::<sgdi::BITMAPINFOHEADER>() as u32;
            bi.bmiHeader.biWidth = w;
            bi.bmiHeader.biHeight = -h;
            bi.bmiHeader.biPlanes = 1;
            bi.bmiHeader.biBitCount = 32;
            let mut bits = null_mut();
            let bmp = sgdi::CreateDIBSection(
                self.dc,
                &bi,
                sgdi::DIB_RGB_COLORS,
                &mut bits,
                null_mut(),
                0,
            );
            if bmp.is_null() {
                return false;
            }
            self.old = sgdi::SelectObject(self.dc, bmp);
            self.bmp = bmp;
            self.bits = bits.cast();
        }
        self.w = w;
        self.h = h;
        true
    }

    fn free(&mut self) {
        if !self.bmp.is_null() {
            // SAFETY: our objects.
            unsafe {
                sgdi::SelectObject(self.dc, self.old);
                sgdi::DeleteObject(self.bmp);
            }
            self.bmp = null_mut();
            self.bits = null_mut();
        }
    }

    /// BGRA pixels (premultiplied for alpha targets).
    pub fn pixels(&self) -> &[u8] {
        if self.bits.is_null() {
            return &[];
        }
        // SAFETY: the DIB holds w*h*4 bytes while selected.
        unsafe { std::slice::from_raw_parts(self.bits, (self.w * self.h * 4) as usize) }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        self.free();
        // SAFETY: our DC.
        unsafe { sgdi::DeleteDC(self.dc) };
    }
}

// --------------------------------------------------------------- painter

struct Painter {
    d2d: ID2D1Factory,
    rt_opaque: ID2D1DCRenderTarget,
    rt_alpha: ID2D1DCRenderTarget,
    round: ID2D1StrokeStyle,
    icons: RefCell<HashMap<Icon, Vec<(ID2D1PathGeometry, bool)>>>,
    /// Hardware render targets.
    hw: bool,
}

fn dc_target(d2d: &ID2D1Factory, alpha: bool, hw: bool) -> Result<ID2D1DCRenderTarget, String> {
    let props = D2D1_RENDER_TARGET_PROPERTIES {
        r#type: if hw {
            D2D1_RENDER_TARGET_TYPE_HARDWARE
        } else {
            D2D1_RENDER_TARGET_TYPE_SOFTWARE
        },
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: if alpha {
                D2D1_ALPHA_MODE_PREMULTIPLIED
            } else {
                D2D1_ALPHA_MODE_IGNORE
            },
        },
        dpiX: 96.0,
        dpiY: 96.0,
        usage: D2D1_RENDER_TARGET_USAGE_NONE,
        minLevel: D2D1_FEATURE_LEVEL_DEFAULT,
    };
    // SAFETY: valid properties.
    unsafe { d2d.CreateDCRenderTarget(&props) }.map_err(|e| format!("Direct2D: {e}"))
}

impl Painter {
    fn new(hw: bool) -> Result<Painter, String> {
        // SAFETY: factory creation.
        let d2d: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }
                .map_err(|e| format!("Direct2D: {e}"))?;
        let sp = D2D1_STROKE_STYLE_PROPERTIES {
            startCap: D2D1_CAP_STYLE_ROUND,
            endCap: D2D1_CAP_STYLE_ROUND,
            dashCap: D2D1_CAP_STYLE_ROUND,
            lineJoin: D2D1_LINE_JOIN_ROUND,
            miterLimit: 10.0,
            dashStyle: D2D1_DASH_STYLE_SOLID,
            dashOffset: 0.0,
        };
        // SAFETY: valid properties.
        let round =
            unsafe { d2d.CreateStrokeStyle(&sp, None) }.map_err(|e| format!("Direct2D: {e}"))?;
        Ok(Painter {
            rt_opaque: dc_target(&d2d, false, hw)?,
            rt_alpha: dc_target(&d2d, true, hw)?,
            d2d,
            round,
            icons: RefCell::new(HashMap::new()),
            hw,
        })
    }

    fn icon_geoms(&self, i: Icon) -> Vec<(ID2D1PathGeometry, bool)> {
        if let Some(g) = self.icons.borrow().get(&i) {
            return g.clone();
        }
        let mut out = Vec::new();
        if i == Icon::Gear
            && let Some(g) = self.path(&icons::gear_outline(), false)
        {
            out.push((g, false));
        }
        for (cmds, filled) in icons::paths(i) {
            if let Some(g) = self.path(cmds, *filled) {
                out.push((g, *filled));
            }
        }
        self.icons.borrow_mut().insert(i, out.clone());
        out
    }

    fn path(&self, cmds: &[Cmd], filled: bool) -> Option<ID2D1PathGeometry> {
        let begin = if filled {
            D2D1_FIGURE_BEGIN_FILLED
        } else {
            D2D1_FIGURE_BEGIN_HOLLOW
        };
        let arc =
            |sink: &ID2D1GeometrySink, x: f32, y: f32, rx: f32, ry: f32, large: bool, cw: bool| {
                let seg = D2D1_ARC_SEGMENT {
                    point: v2(x, y),
                    size: D2D_SIZE_F {
                        width: rx,
                        height: ry,
                    },
                    rotationAngle: 0.0,
                    sweepDirection: if cw {
                        D2D1_SWEEP_DIRECTION_CLOCKWISE
                    } else {
                        D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE
                    },
                    arcSize: if large {
                        D2D1_ARC_SIZE_LARGE
                    } else {
                        D2D1_ARC_SIZE_SMALL
                    },
                };
                // SAFETY: open sink.
                unsafe { sink.AddArc(&seg) };
            };
        // SAFETY: building a path geometry through its sink.
        unsafe {
            let g = self.d2d.CreatePathGeometry().ok()?;
            let sink = g.Open().ok()?;
            let mut open = false;
            let end = |sink: &ID2D1GeometrySink, open: &mut bool, closed: bool| {
                if *open {
                    sink.EndFigure(if closed {
                        D2D1_FIGURE_END_CLOSED
                    } else {
                        D2D1_FIGURE_END_OPEN
                    });
                    *open = false;
                }
            };
            for c in cmds {
                match *c {
                    Cmd::M(x, y) => {
                        end(&sink, &mut open, false);
                        sink.BeginFigure(v2(x, y), begin);
                        open = true;
                    }
                    Cmd::L(x, y) => sink.AddLine(v2(x, y)),
                    Cmd::C(a, b, c2, d, x, y) => sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                        point1: v2(a, b),
                        point2: v2(c2, d),
                        point3: v2(x, y),
                    }),
                    Cmd::A(rx, ry, large, cw, x, y) => arc(&sink, x, y, rx, ry, large, cw),
                    Cmd::Z => end(&sink, &mut open, true),
                    Cmd::R(x, y, w, h, r) => {
                        end(&sink, &mut open, false);
                        sink.BeginFigure(v2(x + r, y), begin);
                        sink.AddLine(v2(x + w - r, y));
                        arc(&sink, x + w, y + r, r, r, false, true);
                        sink.AddLine(v2(x + w, y + h - r));
                        arc(&sink, x + w - r, y + h, r, r, false, true);
                        sink.AddLine(v2(x + r, y + h));
                        arc(&sink, x, y + h - r, r, r, false, true);
                        sink.AddLine(v2(x, y + r));
                        arc(&sink, x + r, y, r, r, false, true);
                        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                    }
                    Cmd::O(cx, cy, r) => {
                        end(&sink, &mut open, false);
                        sink.BeginFigure(v2(cx, cy - r), begin);
                        arc(&sink, cx, cy + r, r, r, false, true);
                        arc(&sink, cx, cy - r, r, r, false, true);
                        sink.EndFigure(D2D1_FIGURE_END_CLOSED);
                    }
                }
            }
            end(&sink, &mut open, false);
            sink.Close().ok()?;
            Some(g)
        }
    }
}

fn painter() -> Result<std::rc::Rc<Painter>, String> {
    PAINTER.with(|p| {
        let mut p = p.borrow_mut();
        let want = hardware();
        if let Some(x) = p.as_ref()
            && x.hw == want
        {
            return Ok(x.clone());
        }
        let x = match Painter::new(want) {
            Ok(x) => x,
            Err(e) if want => {
                // Hardware UI rendering unavailable: software, and say so once.
                tracing::warn!(error = %e, "hardware UI rendering failed: software fallback");
                HARDWARE.store(false, std::sync::atomic::Ordering::Relaxed);
                UI_FELL_BACK.store(true, std::sync::atomic::Ordering::Relaxed);
                Painter::new(false)?
            }
            Err(e) => return Err(e),
        };
        let x = std::rc::Rc::new(x);
        **p = Some(x.clone());
        Ok(x)
    })
}

/// Hardware UI rendering failed and fell back to software (read once).
pub static UI_FELL_BACK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Paints `scene` into `surf` (sized to the scene). `alpha`: premultiplied
/// transparent target (layered windows), else opaque over `bg`.
pub fn paint(
    surf: &mut Surface,
    scene: &Scene,
    s: Scale,
    bg: Color,
    alpha: bool,
) -> Result<(), String> {
    // Never hand the software rasterizer an empty or absurd target.
    if scene.w <= 0 || scene.h <= 0 || scene.w > MAX_SURFACE || scene.h > MAX_SURFACE {
        return Err(format!("refusing a {}x{} surface", scene.w, scene.h));
    }
    if !surf.ensure(scene.w, scene.h) {
        return Err("could not allocate the window bitmap".into());
    }
    let p = painter()?;
    let tx = text()?;
    let rt: &ID2D1DCRenderTarget = if alpha { &p.rt_alpha } else { &p.rt_opaque };
    let rect = RECT {
        left: 0,
        top: 0,
        right: surf.w,
        bottom: surf.h,
    };
    // SAFETY: D2D drawing on a render target bound to our live DIB DC; all
    // resources are created from the same factory.
    unsafe {
        rt.BindDC(windows::Win32::Graphics::Gdi::HDC(surf.dc), &rect)
            .map_err(|e| format!("Direct2D BindDC: {e}"))?;
        rt.BeginDraw();
        rt.SetTransform(&IDENTITY);
        rt.SetTextAntialiasMode(if alpha {
            D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE
        } else {
            D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE
        });
        rt.Clear(Some(&col(if alpha { Color::TRANSPARENT } else { bg })));
        let brush = rt
            .CreateSolidColorBrush(&col(Color::WHITE), None)
            .map_err(|e| format!("Direct2D brush: {e}"))?;
        let bb: ID2D1Brush = brush.cast().map_err(|e| e.to_string())?;
        let mut alphas: Vec<f32> = vec![1.0];
        let mut xforms: Vec<Matrix3x2> = vec![IDENTITY];
        let set = |c: Color, k: f32| brush.SetColor(&col(c.alpha(k)));
        for prim in &scene.prims {
            let k = *alphas.last().unwrap_or(&1.0);
            match prim {
                Prim::Fill { r, c, rad } => {
                    if r.is_empty() || c.a <= 0.0 {
                        continue;
                    }
                    set(*c, k);
                    fill_rr(rt, *r, *rad, &bb);
                }
                Prim::Grad { r, a, b, rad } => {
                    let stops = [
                        D2D1_GRADIENT_STOP {
                            position: 0.0,
                            color: col(a.alpha(k)),
                        },
                        D2D1_GRADIENT_STOP {
                            position: 1.0,
                            color: col(b.alpha(k)),
                        },
                    ];
                    if let Ok(sc) = rt.CreateGradientStopCollection(
                        &stops,
                        D2D1_GAMMA_2_2,
                        D2D1_EXTEND_MODE_CLAMP,
                    ) {
                        let lp = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                            startPoint: v2(r.x as f32, r.y as f32),
                            endPoint: v2(r.right() as f32, r.bottom() as f32),
                        };
                        if let Ok(gb) = rt.CreateLinearGradientBrush(&lp, None, &sc)
                            && let Ok(gb) = gb.cast::<ID2D1Brush>()
                        {
                            fill_rr(rt, *r, *rad, &gb);
                        }
                    }
                }
                Prim::Stroke { r, c, rad, w } => {
                    if r.is_empty() || c.a <= 0.0 {
                        continue;
                    }
                    set(*c, k);
                    let hw = *w as f32 / 2.0;
                    let rr = D2D_RECT_F {
                        left: r.x as f32 + hw,
                        top: r.y as f32 + hw,
                        right: r.right() as f32 - hw,
                        bottom: r.bottom() as f32 - hw,
                    };
                    let rad = (*rad as f32 - hw)
                        .min((r.w.min(r.h)) as f32 / 2.0 - hw)
                        .max(0.0);
                    rt.DrawRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: rr,
                            radiusX: rad,
                            radiusY: rad,
                        },
                        &brush,
                        *w as f32,
                        None,
                    );
                }
                Prim::Shadow {
                    r,
                    rad,
                    blur,
                    dy,
                    c,
                } => {
                    let steps = 4;
                    for i in 0..steps {
                        let e = *blur * (i + 1) / steps;
                        let a = c.a * k * (1.0 - i as f32 / steps as f32) / steps as f32;
                        brush.SetColor(&col(Color { a, ..*c }));
                        let rr = Rect::new(r.x - e, r.y - e + dy, r.w + 2 * e, r.h + 2 * e);
                        fill_rr(rt, rr, rad + e, &bb);
                    }
                }
                Prim::Circle { cx, cy, rad, c } => {
                    set(*c, k);
                    rt.FillEllipse(
                        &D2D1_ELLIPSE {
                            point: v2(*cx, *cy),
                            radiusX: *rad,
                            radiusY: *rad,
                        },
                        &brush,
                    );
                }
                Prim::Arc {
                    cx,
                    cy,
                    rad,
                    w,
                    c,
                    start,
                    frac,
                } => {
                    set(*c, k);
                    draw_arc(&p, rt, &brush, *cx, *cy, *rad, *w, *start, *frac);
                }
                Prim::Text {
                    r,
                    s: t,
                    st,
                    c,
                    align,
                    wrap,
                    ..
                } => {
                    if t.is_empty() || r.w <= 0 {
                        continue;
                    }
                    set(*c, k);
                    draw_text(rt, &tx, &brush, *r, t, *st, s, *align, *wrap);
                }
                Prim::Icon { r, i, c, rot } => {
                    set(*c, k);
                    let base = xforms.last().copied().unwrap_or(IDENTITY);
                    let sc = r.w as f32 / 16.0;
                    let mut m = scale_about(sc, 0.0, 0.0, r.x as f32, r.y as f32);
                    if *rot != 0.0 {
                        m = mul(&rotate_about(*rot, 8.0, 8.0), &m);
                    }
                    rt.SetTransform(&mul(&m, &base));
                    for (g, filled) in p.icon_geoms(*i) {
                        if filled {
                            rt.FillGeometry(&g, &brush, None);
                        } else {
                            rt.DrawGeometry(&g, &brush, icons::STROKE, &p.round);
                        }
                    }
                    rt.SetTransform(&base);
                }
                Prim::Image { r, w, h, px } => {
                    let props = D2D1_BITMAP_PROPERTIES {
                        pixelFormat: D2D1_PIXEL_FORMAT {
                            format: DXGI_FORMAT_B8G8R8A8_UNORM,
                            alphaMode: D2D1_ALPHA_MODE_IGNORE,
                        },
                        dpiX: 96.0,
                        dpiY: 96.0,
                    };
                    if let Ok(bmp) = rt.CreateBitmap(
                        D2D_SIZE_U {
                            width: *w,
                            height: *h,
                        },
                        Some(px.0.as_ptr().cast()),
                        *w * 4,
                        &props,
                    ) {
                        // Cover: crop the source to the target's aspect.
                        let (tw, th) = (r.w.max(1) as f32, r.h.max(1) as f32);
                        let (sw, sh) = (*w as f32, *h as f32);
                        let s = (tw / sw).max(th / sh);
                        let (cw, ch) = (tw / s, th / s);
                        let src = D2D_RECT_F {
                            left: (sw - cw) / 2.0,
                            top: (sh - ch) / 2.0,
                            right: (sw + cw) / 2.0,
                            bottom: (sh + ch) / 2.0,
                        };
                        rt.DrawBitmap(
                            &bmp,
                            Some(&rf(*r)),
                            k,
                            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                            Some(&src),
                        );
                    }
                }
                Prim::Field {
                    r,
                    value,
                    placeholder,
                    st,
                    c,
                    ph,
                    password,
                    live,
                    ..
                } => {
                    if *live || r.w <= 0 {
                        continue;
                    }
                    let (t, color) = if value.is_empty() {
                        (placeholder.clone(), *ph)
                    } else if *password {
                        ("\u{2022}".repeat(value.chars().count()), *c)
                    } else {
                        (value.clone(), *c)
                    };
                    set(color, k);
                    draw_text(rt, &tx, &brush, *r, &t, *st, s, Align::Left, false);
                }
                Prim::Clip(r) => rt.PushAxisAlignedClip(&rf(*r), D2D1_ANTIALIAS_MODE_ALIASED),
                Prim::Unclip => rt.PopAxisAlignedClip(),
                Prim::Alpha(a) => alphas.push(k * a.clamp(0.0, 1.0)),
                Prim::UnAlpha => {
                    if alphas.len() > 1 {
                        alphas.pop();
                    }
                }
                Prim::Xform {
                    dx,
                    dy,
                    s: sc,
                    cx,
                    cy,
                } => {
                    let base = xforms.last().copied().unwrap_or(IDENTITY);
                    let m = mul(&scale_about(*sc, *cx, *cy, *dx, *dy), &base);
                    xforms.push(m);
                    rt.SetTransform(&m);
                }
                Prim::UnXform => {
                    if xforms.len() > 1 {
                        xforms.pop();
                    }
                    rt.SetTransform(xforms.last().unwrap_or(&IDENTITY));
                }
            }
        }
        if let Err(e) = rt.EndDraw(None, None) {
            // D2DERR_RECREATE_TARGET / device trouble: drop the render
            // targets so the next frame starts from fresh ones.
            drop(p);
            PAINTER.with(|x| drop(x.borrow_mut().take()));
            return Err(format!("Direct2D EndDraw: {e}"));
        }
    }
    Ok(())
}

/// # Safety
/// `rt` must be inside BeginDraw.
unsafe fn fill_rr(rt: &ID2D1DCRenderTarget, r: Rect, rad: i32, b: &ID2D1Brush) {
    let rad = rad.min(r.w.min(r.h) / 2).max(0) as f32;
    // SAFETY: per the caller.
    unsafe {
        if rad <= 0.0 {
            rt.FillRectangle(&rf(r), b);
        } else {
            rt.FillRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect: rf(r),
                    radiusX: rad,
                    radiusY: rad,
                },
                b,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_arc(
    p: &Painter,
    rt: &ID2D1DCRenderTarget,
    brush: &ID2D1SolidColorBrush,
    cx: f32,
    cy: f32,
    rad: f32,
    w: f32,
    start: f32,
    frac: f32,
) {
    let frac = frac.clamp(0.0, 1.0);
    if frac <= 0.001 {
        return;
    }
    // SAFETY: inside BeginDraw (caller).
    unsafe {
        if frac >= 0.999 {
            rt.DrawEllipse(
                &D2D1_ELLIPSE {
                    point: v2(cx, cy),
                    radiusX: rad,
                    radiusY: rad,
                },
                brush,
                w,
                &p.round,
            );
            return;
        }
        let a0 = start * std::f32::consts::TAU;
        let a = a0 + frac * std::f32::consts::TAU;
        let begin = v2(cx + rad * a0.sin(), cy - rad * a0.cos());
        let end = v2(cx + rad * a.sin(), cy - rad * a.cos());
        let Ok(g) = p.d2d.CreatePathGeometry() else {
            return;
        };
        let Ok(sink) = g.Open() else { return };
        sink.BeginFigure(begin, D2D1_FIGURE_BEGIN_HOLLOW);
        sink.AddArc(&D2D1_ARC_SEGMENT {
            point: end,
            size: D2D_SIZE_F {
                width: rad,
                height: rad,
            },
            rotationAngle: 0.0,
            sweepDirection: D2D1_SWEEP_DIRECTION_CLOCKWISE,
            arcSize: if frac > 0.5 {
                D2D1_ARC_SIZE_LARGE
            } else {
                D2D1_ARC_SIZE_SMALL
            },
        });
        sink.EndFigure(D2D1_FIGURE_END_OPEN);
        if sink.Close().is_ok() {
            rt.DrawGeometry(&g, brush, w, &p.round);
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn draw_text(
    rt: &ID2D1DCRenderTarget,
    tx: &Text,
    brush: &ID2D1SolidColorBrush,
    r: Rect,
    t: &str,
    st: TextStyle,
    s: Scale,
    align: Align,
    wrap: bool,
) {
    let Some(l) = tx.layout(t, st, s, r.w as f32, wrap, align) else {
        return;
    };
    let lh = s.px(st.line);
    let y = if wrap { r.y } else { r.y + (r.h - lh) / 2 };
    // SAFETY: inside BeginDraw (caller); valid layout and brush.
    unsafe {
        rt.PushAxisAlignedClip(
            &rf(r.pad(0, 0, 0, 0).with_h(r.h.max(lh))),
            D2D1_ANTIALIAS_MODE_ALIASED,
        );
        rt.DrawTextLayout(
            v2(r.x as f32, y as f32),
            &l,
            brush,
            D2D1_DRAW_TEXT_OPTIONS_NONE,
        );
        rt.PopAxisAlignedClip();
    }
}

// ------------------------------------------------------------------- png

/// Writes the surface as PNG (opaque or straight alpha).
pub fn save_png(surf: &Surface, path: &std::path::Path, alpha: bool) -> Result<(), String> {
    let mut px = surf.pixels().to_vec();
    for p in px.as_chunks_mut::<4>().0 {
        if alpha {
            let a = u32::from(p[3]);
            if a > 0 && a < 255 {
                for c in &mut p[..3] {
                    *c = ((u32::from(*c) * 255 + a / 2) / a).min(255) as u8;
                }
            }
        } else {
            p[3] = 255;
        }
    }
    write_png(path, surf.w as u32, surf.h as u32, &px)
}

/// Writes top-down straight-alpha BGRA pixels as a PNG (WIC).
pub fn write_png(path: &std::path::Path, w: u32, h: u32, px: &[u8]) -> Result<(), String> {
    use windows::Win32::Graphics::Imaging::*;
    use windows::Win32::System::Com::*;
    if let Some(d) = path.parent() {
        let _ = std::fs::create_dir_all(d);
    }
    let name = wz(&path.display().to_string());
    // SAFETY: COM/WIC calls with valid arguments; objects are released on drop.
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let f: IWICImagingFactory =
            CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("WIC: {e}"))?;
        let stream = f.CreateStream().map_err(|e| e.to_string())?;
        stream
            .InitializeFromFilename(PCWSTR(name.as_ptr()), 0x4000_0000)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        let enc = f
            .CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())
            .map_err(|e| e.to_string())?;
        enc.Initialize(&stream, WICBitmapEncoderNoCache)
            .map_err(|e| e.to_string())?;
        let mut frame = None;
        let mut bag = None;
        enc.CreateNewFrame(&mut frame, &mut bag)
            .map_err(|e| e.to_string())?;
        let frame = frame.ok_or("WIC frame")?;
        frame.Initialize(bag.as_ref()).map_err(|e| e.to_string())?;
        frame.SetSize(w, h).map_err(|e| e.to_string())?;
        let mut fmt = GUID_WICPixelFormat32bppBGRA;
        frame.SetPixelFormat(&mut fmt).map_err(|e| e.to_string())?;
        frame.WritePixels(h, w * 4, px).map_err(|e| e.to_string())?;
        frame.Commit().map_err(|e| e.to_string())?;
        enc.Commit().map_err(|e| e.to_string())?;
    }
    Ok(())
}
