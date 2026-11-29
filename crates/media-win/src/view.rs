//! Viewer geometry: which part of the remote image is shown where in the
//! window (fit / 100% / fill), and the inverse mapping of window
//! coordinates to the remote image (normalised 0..65535) for input.

/// Integer rectangle (left, top, right, bottom), right/bottom exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct R {
    pub l: i32,
    pub t: i32,
    pub r: i32,
    pub b: i32,
}

impl R {
    pub fn w(&self) -> i32 {
        self.r - self.l
    }
    pub fn h(&self) -> i32 {
        self.b - self.t
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScaleMode {
    /// Whole image, aspect ratio kept, letterboxed.
    #[default]
    Fit,
    /// 1:1 pixels; when the image is larger than the window, the visible part
    /// follows the mouse (move to an edge to see that edge).
    Actual,
    /// Window filled, aspect ratio kept, the image is cropped.
    Fill,
}

impl ScaleMode {
    pub fn as_u8(self) -> u8 {
        self as u8
    }
    pub fn from_u8(v: u8) -> ScaleMode {
        match v {
            1 => ScaleMode::Actual,
            2 => ScaleMode::Fill,
            _ => ScaleMode::Fit,
        }
    }
}

/// Source crop and destination rectangle for an image `src` in a window `dst`.
/// `pan` (0..=65535 each) selects the visible part when the image is cropped.
pub fn layout(mode: ScaleMode, src: (u32, u32), dst: (u32, u32), pan: (u32, u32)) -> (R, R) {
    let (sw, sh) = (i64::from(src.0), i64::from(src.1));
    let (dw, dh) = (i64::from(dst.0), i64::from(dst.1));
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return (R::default(), R::default());
    }
    let full = R {
        l: 0,
        t: 0,
        r: sw as i32,
        b: sh as i32,
    };
    let off = |extra: i64, p: u32| -> i64 { extra * i64::from(p.min(65535)) / 65535 };
    match mode {
        ScaleMode::Fit => {
            let (w, h) = if sw * dh > dw * sh {
                (dw, (sh * dw / sw).max(1))
            } else {
                ((sw * dh / sh).max(1), dh)
            };
            let (x, y) = ((dw - w) / 2, (dh - h) / 2);
            (
                full,
                R {
                    l: x as i32,
                    t: y as i32,
                    r: (x + w) as i32,
                    b: (y + h) as i32,
                },
            )
        }
        ScaleMode::Actual => {
            // Per axis: centre when smaller, crop following `pan` when larger.
            let axis = |s: i64, d: i64, p: u32| -> (i64, i64, i64, i64) {
                if s <= d {
                    let x = (d - s) / 2;
                    (0, s, x, x + s)
                } else {
                    let o = off(s - d, p);
                    (o, o + d, 0, d)
                }
            };
            let (sl, sr, dl, dr) = axis(sw, dw, pan.0);
            let (st, sb, dt, db) = axis(sh, dh, pan.1);
            (
                R {
                    l: sl as i32,
                    t: st as i32,
                    r: sr as i32,
                    b: sb as i32,
                },
                R {
                    l: dl as i32,
                    t: dt as i32,
                    r: dr as i32,
                    b: db as i32,
                },
            )
        }
        ScaleMode::Fill => {
            // Visible source size with the window's aspect ratio.
            let (cw, ch) = if sw * dh > dw * sh {
                ((dw * sh / dh).max(1), sh)
            } else {
                (sw, (dh * sw / dw).max(1))
            };
            let (x, y) = (off(sw - cw, pan.0), off(sh - ch, pan.1));
            (
                R {
                    l: x as i32,
                    t: y as i32,
                    r: (x + cw) as i32,
                    b: (y + ch) as i32,
                },
                R {
                    l: 0,
                    t: 0,
                    r: dw as i32,
                    b: dh as i32,
                },
            )
        }
    }
}

/// Window point -> remote image position normalised to 0..=65535 (clamped to the image).
pub fn to_remote(src_rect: R, dst_rect: R, src: (u32, u32), p: (i32, i32)) -> (u32, u32) {
    let map = |c: i32, dl: i32, dw: i32, sl: i32, sw: i32, total: u32| -> u32 {
        if dw <= 0 || total == 0 {
            return 0;
        }
        // Centre of the destination pixel -> source pixel (sub-pixel precise).
        let s = f64::from(sl) + (f64::from(c - dl) + 0.5) * f64::from(sw) / f64::from(dw);
        let s = s.clamp(0.0, f64::from(total) - 1.0);
        let n = if total > 1 {
            s * 65535.0 / (f64::from(total) - 1.0)
        } else {
            0.0
        };
        n.round().clamp(0.0, 65535.0) as u32
    };
    (
        map(
            p.0,
            dst_rect.l,
            dst_rect.w(),
            src_rect.l,
            src_rect.w(),
            src.0,
        ),
        map(
            p.1,
            dst_rect.t,
            dst_rect.h(),
            src_rect.t,
            src_rect.h(),
            src.1,
        ),
    )
}

/// Initial window client size: the image at 1:1, but at most `max` (work area share), aspect kept.
pub fn initial_size(src: (u32, u32), max: (u32, u32)) -> (u32, u32) {
    if src.0 == 0 || src.1 == 0 {
        return max;
    }
    if src.0 <= max.0 && src.1 <= max.1 {
        return src;
    }
    let (sw, sh, mw, mh) = (
        u64::from(src.0),
        u64::from(src.1),
        u64::from(max.0),
        u64::from(max.1),
    );
    if sw * mh > mw * sh {
        (mw as u32, (sh * mw / sw) as u32)
    } else {
        ((sw * mh / sh) as u32, mh as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_letterboxes() {
        let (s, d) = layout(ScaleMode::Fit, (2560, 1600), (1280, 1000), (0, 0));
        assert_eq!(
            s,
            R {
                l: 0,
                t: 0,
                r: 2560,
                b: 1600
            }
        );
        assert_eq!(
            d,
            R {
                l: 0,
                t: 100,
                r: 1280,
                b: 900
            }
        );
        // Corners map to the image corners; letterbox bars clamp.
        assert_eq!(to_remote(s, d, (2560, 1600), (0, 100)), (26, 41));
        assert_eq!(to_remote(s, d, (2560, 1600), (1279, 899)), (65535, 65535));
        assert_eq!(to_remote(s, d, (2560, 1600), (640, 5)), (32806, 0));
    }

    #[test]
    fn actual_pans_and_centres() {
        // Image larger than the window: crop follows pan.
        let (s, d) = layout(ScaleMode::Actual, (2560, 1600), (1000, 800), (65535, 0));
        assert_eq!(
            s,
            R {
                l: 1560,
                t: 0,
                r: 2560,
                b: 800
            }
        );
        assert_eq!(
            d,
            R {
                l: 0,
                t: 0,
                r: 1000,
                b: 800
            }
        );
        assert_eq!(to_remote(s, d, (2560, 1600), (999, 0)).0, 65535);
        // Smaller image: centred 1:1.
        let (s, d) = layout(ScaleMode::Actual, (800, 600), (1000, 800), (0, 0));
        assert_eq!(
            d,
            R {
                l: 100,
                t: 100,
                r: 900,
                b: 700
            }
        );
        assert_eq!(s.w(), d.w());
        // 1:1 means one window pixel per image pixel.
        let a = to_remote(s, d, (800, 600), (100, 100));
        let b = to_remote(s, d, (800, 600), (101, 100));
        assert_eq!(b.0 - a.0, 82); // 65535 / 799
    }

    #[test]
    fn fill_crops_keeping_aspect() {
        let (s, d) = layout(ScaleMode::Fill, (1920, 1080), (1000, 1000), (32768, 32768));
        assert_eq!(
            d,
            R {
                l: 0,
                t: 0,
                r: 1000,
                b: 1000
            }
        );
        assert_eq!(s.h(), 1080);
        assert_eq!(s.w(), 1080);
        assert_eq!(s.l, 420);
    }

    #[test]
    fn initial_window_size() {
        assert_eq!(initial_size((1280, 720), (1800, 1000)), (1280, 720));
        assert_eq!(initial_size((2560, 1600), (1800, 1000)), (1600, 1000));
        assert_eq!(ScaleMode::from_u8(ScaleMode::Fill.as_u8()), ScaleMode::Fill);
    }
}
