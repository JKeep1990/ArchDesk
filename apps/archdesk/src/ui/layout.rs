//! Tiny layout layer: integer device-pixel rectangles, a DPI scale that keeps
//! every grid token an exact multiple of one grid unit (4 DIP -> 4/5/6/7/8 px
//! at 100/125/150/175/200 %), and row/column cursors with fixed gaps.
//! Pure Rust (no Win32), so it is unit-tested directly.

/// Device-pixel rectangle.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Rect {
        Rect { x, y, w, h }
    }
    pub const fn right(&self) -> i32 {
        self.x + self.w
    }
    pub const fn bottom(&self) -> i32 {
        self.y + self.h
    }
    pub fn cx(&self) -> i32 {
        self.x + self.w / 2
    }
    pub fn cy(&self) -> i32 {
        self.y + self.h / 2
    }
    pub fn is_empty(&self) -> bool {
        self.w <= 0 || self.h <= 0
    }
    pub fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.right() && y < self.bottom()
    }
    pub fn contains_rect(&self, o: &Rect) -> bool {
        o.x >= self.x && o.y >= self.y && o.right() <= self.right() && o.bottom() <= self.bottom()
    }
    #[cfg(test)]
    pub fn intersects(&self, o: &Rect) -> bool {
        self.x < o.right() && o.x < self.right() && self.y < o.bottom() && o.y < self.bottom()
    }
    pub fn intersect(&self, o: &Rect) -> Rect {
        let x = self.x.max(o.x);
        let y = self.y.max(o.y);
        let r = self.right().min(o.right());
        let b = self.bottom().min(o.bottom());
        Rect::new(x, y, (r - x).max(0), (b - y).max(0))
    }
    pub fn offset(&self, dx: i32, dy: i32) -> Rect {
        Rect::new(self.x + dx, self.y + dy, self.w, self.h)
    }
    /// Shrinks by `d` on every side.
    pub fn inset(&self, d: i32) -> Rect {
        self.pad(d, d, d, d)
    }
    pub fn inset_xy(&self, dx: i32, dy: i32) -> Rect {
        self.pad(dx, dy, dx, dy)
    }
    /// Shrinks by left/top/right/bottom.
    pub fn pad(&self, l: i32, t: i32, r: i32, b: i32) -> Rect {
        Rect::new(
            self.x + l,
            self.y + t,
            (self.w - l - r).max(0),
            (self.h - t - b).max(0),
        )
    }
    /// A `w` x `h` rectangle centred in `self` (integer, rounded down).
    pub fn center(&self, w: i32, h: i32) -> Rect {
        Rect::new(self.x + (self.w - w) / 2, self.y + (self.h - h) / 2, w, h)
    }
    /// Same x/width, height `h`, vertically centred.
    pub fn vcenter(&self, h: i32) -> Rect {
        Rect::new(self.x, self.y + (self.h - h) / 2, self.w, h)
    }
    /// Same y/height, width `w`, aligned to the right edge.
    pub fn right_part(&self, w: i32) -> Rect {
        Rect::new(self.right() - w, self.y, w, self.h)
    }
    pub fn left_part(&self, w: i32) -> Rect {
        Rect::new(self.x, self.y, w, self.h)
    }
    pub fn top_part(&self, h: i32) -> Rect {
        Rect::new(self.x, self.y, self.w, h)
    }
    pub fn bottom_part(&self, h: i32) -> Rect {
        Rect::new(self.x, self.bottom() - h, self.w, h)
    }
    pub fn with_h(&self, h: i32) -> Rect {
        Rect::new(self.x, self.y, self.w, h)
    }
    pub fn with_w(&self, w: i32) -> Rect {
        Rect::new(self.x, self.y, w, self.h)
    }
    /// Cuts `h` off the top (and a `gap` below it); returns the cut part.
    pub fn cut_top(&mut self, h: i32, gap: i32) -> Rect {
        let r = self.top_part(h);
        *self = self.pad(0, h + gap, 0, 0);
        r
    }
    pub fn cut_bottom(&mut self, h: i32, gap: i32) -> Rect {
        let r = self.bottom_part(h);
        *self = self.pad(0, 0, 0, h + gap);
        r
    }
    pub fn cut_left(&mut self, w: i32, gap: i32) -> Rect {
        let r = self.left_part(w);
        *self = self.pad(w + gap, 0, 0, 0);
        r
    }
    pub fn cut_right(&mut self, w: i32, gap: i32) -> Rect {
        let r = self.right_part(w);
        *self = self.pad(0, 0, w + gap, 0);
        r
    }
}

/// DPI scale. Multiples of 4 DIP map to exact multiples of the grid unit, so
/// edges that are built from tokens always line up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scale {
    pub dpi: u32,
    unit: i32,
}

impl Scale {
    pub const fn new(dpi: u32) -> Scale {
        let dpi = if dpi < 96 { 96 } else { dpi };
        // round(4 * dpi / 96)
        let unit = ((4 * dpi + 48) / 96) as i32;
        Scale { dpi, unit }
    }
    /// DIP -> px. On-grid values (multiples of 4) are exact unit multiples.
    pub fn px(&self, dip: i32) -> i32 {
        if dip % 4 == 0 {
            dip / 4 * self.unit
        } else {
            (dip as f32 * self.f()).round() as i32
        }
    }
    /// Scale factor (1.0 = 96 DPI).
    pub fn f(&self) -> f32 {
        self.dpi as f32 / 96.0
    }
    /// DIP (fractional) -> px float, for font sizes and strokes.
    pub fn fx(&self, dip: f32) -> f32 {
        dip * self.f()
    }
    /// Grid unit in px (4 DIP).
    pub fn unit(&self) -> i32 {
        self.unit
    }
    /// px -> DIP (rounded).
    pub fn dip(&self, px: i32) -> i32 {
        (px as f32 / self.f()).round() as i32
    }
    /// Hairline: 1 px up to 175 %, 2 px from 200 %.
    pub fn hair(&self) -> i32 {
        (self.dpi as i32 / 96).max(1)
    }
}

/// Vertical stack cursor: hands out full-width slices top to bottom.
#[derive(Clone, Copy, Debug)]
pub struct Col {
    pub rest: Rect,
    gap: i32,
}

impl Col {
    pub fn new(r: Rect, gap: i32) -> Col {
        Col { rest: r, gap }
    }
    /// Next slice of height `h`, followed by the column gap.
    pub fn next(&mut self, h: i32) -> Rect {
        self.rest.cut_top(h, self.gap)
    }
    /// Next slice followed by a custom gap instead of the column gap.
    pub fn next_gap(&mut self, h: i32, gap: i32) -> Rect {
        self.rest.cut_top(h, gap)
    }
    /// Extra space.
    pub fn skip(&mut self, h: i32) {
        self.rest = self.rest.pad(0, h, 0, 0);
    }
    /// Slice anchored to the bottom.
    pub fn bottom(&mut self, h: i32) -> Rect {
        self.rest.cut_bottom(h, self.gap)
    }
    pub fn y(&self) -> i32 {
        self.rest.y
    }
}

/// Horizontal cursor: items from the left and from the right, vertically
/// centred in the row.
#[derive(Clone, Copy, Debug)]
pub struct Row {
    pub rest: Rect,
    gap: i32,
}

impl Row {
    pub fn new(r: Rect, gap: i32) -> Row {
        Row { rest: r, gap }
    }
    /// Full-height slot of width `w` from the left.
    pub fn left(&mut self, w: i32) -> Rect {
        self.rest.cut_left(w, self.gap)
    }
    /// `w` x `h` item from the left, vertically centred.
    pub fn left_item(&mut self, w: i32, h: i32) -> Rect {
        self.left(w).vcenter(h)
    }
    pub fn right(&mut self, w: i32) -> Rect {
        self.rest.cut_right(w, self.gap)
    }
    pub fn right_item(&mut self, w: i32, h: i32) -> Rect {
        self.right(w).vcenter(h)
    }
    pub fn skip_left(&mut self, w: i32) {
        self.rest = self.rest.pad(w, 0, 0, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_scale() {
        for (dpi, unit) in [(96, 4), (120, 5), (144, 6), (168, 7), (192, 8)] {
            let s = Scale::new(dpi);
            assert_eq!(s.unit(), unit);
            for dip in (0..400).step_by(4) {
                assert_eq!(s.px(dip) % unit, 0, "dpi {dpi} dip {dip}");
            }
        }
        assert_eq!(Scale::new(144).px(36), 54);
        assert_eq!(Scale::new(144).hair(), 1);
        assert_eq!(Scale::new(192).hair(), 2);
        assert_eq!(Scale::new(144).px(1), 2);
    }

    #[test]
    fn cursors() {
        let mut c = Col::new(Rect::new(0, 0, 100, 100), 8);
        assert_eq!(c.next(20), Rect::new(0, 0, 100, 20));
        assert_eq!(c.next(20), Rect::new(0, 28, 100, 20));
        assert_eq!(c.bottom(10), Rect::new(0, 90, 100, 10));
        assert_eq!(c.rest, Rect::new(0, 56, 100, 26));
        let mut r = Row::new(Rect::new(0, 0, 100, 40), 4);
        assert_eq!(r.left_item(20, 20), Rect::new(0, 10, 20, 20));
        assert_eq!(r.right_item(30, 10), Rect::new(70, 15, 30, 10));
        assert_eq!(r.rest, Rect::new(24, 0, 42, 40));
        assert_eq!(Rect::new(0, 0, 10, 10).center(4, 4), Rect::new(3, 3, 4, 4));
    }
}
