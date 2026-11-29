//! Tile codec (ARCHITECTURE §3.1/§3.3): lossless fallback that works on every
//! Windows edition (including N editions without Media Foundation codecs)
//! and gives pixel-perfect text in LAN.
//!
//! The frame is split into 64x64 tiles; only tiles whose pixels changed since
//! the previous frame are sent. Changed tiles (BGR, alpha dropped) are
//! concatenated and compressed as one zstd frame.
//!
//! Bitstream (little endian):
//! ```text
//! "AT" | version:u8 | flags:u8 (bit0 = full frame) | width:u16 | height:u16
//!      | n:u32 | tile_index:u32 * n (strictly increasing) | zstd(BGR of tiles)
//! ```
//! The decoder treats the input as untrusted: dimensions, indices and the
//! decompressed size are all validated before use.

use std::fmt;

pub const TILE: usize = 64;
const MAGIC: [u8; 2] = *b"AT";
const VERSION: u8 = 1;
const FLAG_FULL: u8 = 1;
const HEADER: usize = 12;
/// Largest frame accepted by the decoder (8K UHD).
pub const MAX_PIXELS: usize = 7680 * 4320;
pub const MAX_DIM: usize = 8192;

#[derive(Debug, PartialEq, Eq)]
pub enum TileError {
    BadInput(&'static str),
    Corrupt(&'static str),
    Zstd(String),
}

impl fmt::Display for TileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TileError::BadInput(s) => write!(f, "tile codec: bad input: {s}"),
            TileError::Corrupt(s) => write!(f, "tile codec: corrupt stream: {s}"),
            TileError::Zstd(s) => write!(f, "tile codec: zstd: {s}"),
        }
    }
}

impl std::error::Error for TileError {}

/// A rectangle in pixels (`x`, `y`, `w`, `h`), used as a change hint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TileStats {
    pub tiles_total: u32,
    pub tiles_changed: u32,
    pub raw_bytes: usize,
    pub out_bytes: usize,
}

fn grid(w: usize, h: usize) -> (usize, usize) {
    (w.div_ceil(TILE), h.div_ceil(TILE))
}

fn tile_rect(idx: usize, cols: usize, w: usize, h: usize) -> (usize, usize, usize, usize) {
    let tx = (idx % cols) * TILE;
    let ty = (idx / cols) * TILE;
    (tx, ty, TILE.min(w - tx), TILE.min(h - ty))
}

fn check_dims(w: usize, h: usize) -> Result<(), TileError> {
    if w == 0 || h == 0 || w > MAX_DIM || h > MAX_DIM || w * h > MAX_PIXELS {
        return Err(TileError::BadInput("unsupported frame size"));
    }
    Ok(())
}

/// Encoder state: keeps a copy of the previous frame for change detection.
pub struct TileEncoder {
    w: usize,
    h: usize,
    prev: Vec<u8>,
    has_prev: bool,
    raw: Vec<u8>,
    level: i32,
}

impl TileEncoder {
    /// `level`: zstd level (1 = fast, recommended for real time).
    pub fn new(w: usize, h: usize, level: i32) -> Result<Self, TileError> {
        check_dims(w, h)?;
        Ok(TileEncoder {
            w,
            h,
            prev: vec![0; w * h * 4],
            has_prev: false,
            raw: Vec::new(),
            level,
        })
    }

    pub fn size(&self) -> (usize, usize) {
        (self.w, self.h)
    }

    /// Forces the next frame to be sent in full (keyframe request).
    pub fn reset(&mut self) {
        self.has_prev = false;
    }

    /// Encodes one BGRA frame. `hint`: if given, only tiles intersecting these
    /// rectangles are examined (e.g. DXGI dirty/move rects). Returns `None` if
    /// nothing changed.
    pub fn encode(
        &mut self,
        bgra: &[u8],
        stride: usize,
        hint: Option<&[Rect]>,
        out: &mut Vec<u8>,
    ) -> Result<Option<TileStats>, TileError> {
        let (w, h) = (self.w, self.h);
        if stride < w * 4 || bgra.len() < stride * (h - 1) + w * 4 {
            return Err(TileError::BadInput("buffer too small"));
        }
        let (cols, rows) = grid(w, h);
        let total = cols * rows;
        let full = !self.has_prev;

        let mut candidate = vec![full; total];
        if !full {
            match hint {
                Some(rects) => {
                    for r in rects {
                        let x0 = (r.x as usize).min(w);
                        let y0 = (r.y as usize).min(h);
                        let x1 = (r.x as usize + r.w as usize).min(w);
                        let y1 = (r.y as usize + r.h as usize).min(h);
                        if x0 >= x1 || y0 >= y1 {
                            continue;
                        }
                        for ty in y0 / TILE..=(y1 - 1) / TILE {
                            for tx in x0 / TILE..=(x1 - 1) / TILE {
                                candidate[ty * cols + tx] = true;
                            }
                        }
                    }
                }
                None => candidate.iter_mut().for_each(|c| *c = true),
            }
        }

        let mut changed: Vec<u32> = Vec::new();
        for (idx, cand) in candidate.iter().enumerate() {
            if !*cand {
                continue;
            }
            let (tx, ty, tw, th) = tile_rect(idx, cols, w, h);
            let differs = full
                || (0..th).any(|row| {
                    let s = (ty + row) * stride + tx * 4;
                    let p = ((ty + row) * w + tx) * 4;
                    bgra[s..s + tw * 4] != self.prev[p..p + tw * 4]
                });
            if differs {
                changed.push(idx as u32);
            }
        }
        if changed.is_empty() {
            return Ok(None);
        }

        self.raw.clear();
        for &idx in &changed {
            let (tx, ty, tw, th) = tile_rect(idx as usize, cols, w, h);
            for row in 0..th {
                let s = (ty + row) * stride + tx * 4;
                let p = ((ty + row) * w + tx) * 4;
                let src = &bgra[s..s + tw * 4];
                self.prev[p..p + tw * 4].copy_from_slice(src);
                for px in src.as_chunks::<4>().0 {
                    self.raw.extend_from_slice(&px[..3]);
                }
            }
        }
        self.has_prev = true;

        let compressed = zstd::bulk::compress(&self.raw, self.level)
            .map_err(|e| TileError::Zstd(e.to_string()))?;
        out.clear();
        out.reserve(HEADER + changed.len() * 4 + compressed.len());
        out.extend_from_slice(&MAGIC);
        out.push(VERSION);
        out.push(if full { FLAG_FULL } else { 0 });
        out.extend_from_slice(&(w as u16).to_le_bytes());
        out.extend_from_slice(&(h as u16).to_le_bytes());
        out.extend_from_slice(&(changed.len() as u32).to_le_bytes());
        for idx in &changed {
            out.extend_from_slice(&idx.to_le_bytes());
        }
        out.extend_from_slice(&compressed);
        Ok(Some(TileStats {
            tiles_total: total as u32,
            tiles_changed: changed.len() as u32,
            raw_bytes: self.raw.len(),
            out_bytes: out.len(),
        }))
    }
}

/// Decoder state: the reconstructed BGRA frame (alpha = 255).
pub struct TileDecoder {
    w: usize,
    h: usize,
    frame: Vec<u8>,
    initialized: bool,
}

impl Default for TileDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl TileDecoder {
    pub fn new() -> Self {
        TileDecoder {
            w: 0,
            h: 0,
            frame: Vec::new(),
            initialized: false,
        }
    }

    pub fn size(&self) -> (usize, usize) {
        (self.w, self.h)
    }

    /// The current frame, BGRA, stride = width * 4.
    pub fn frame(&self) -> &[u8] {
        &self.frame
    }

    pub fn decode(&mut self, data: &[u8]) -> Result<TileStats, TileError> {
        if data.len() < HEADER {
            return Err(TileError::Corrupt("short header"));
        }
        if data[0..2] != MAGIC {
            return Err(TileError::Corrupt("bad magic"));
        }
        if data[2] != VERSION {
            return Err(TileError::Corrupt("unsupported version"));
        }
        let full = data[3] & FLAG_FULL != 0;
        let w = u16::from_le_bytes([data[4], data[5]]) as usize;
        let h = u16::from_le_bytes([data[6], data[7]]) as usize;
        let n = u32::from_le_bytes([data[8], data[9], data[10], data[11]]) as usize;
        check_dims(w, h).map_err(|_| TileError::Corrupt("bad dimensions"))?;
        if full {
            if (w, h) != (self.w, self.h) || !self.initialized {
                self.w = w;
                self.h = h;
                self.frame = vec![0; w * h * 4];
            }
            self.initialized = true;
        } else if !self.initialized || (w, h) != (self.w, self.h) {
            return Err(TileError::Corrupt("delta frame without matching keyframe"));
        }
        let (cols, rows) = grid(w, h);
        let total = cols * rows;
        if n == 0 || n > total {
            return Err(TileError::Corrupt("bad tile count"));
        }
        let idx_end = HEADER + n * 4;
        if data.len() < idx_end {
            return Err(TileError::Corrupt("truncated tile index"));
        }
        let mut indices = Vec::with_capacity(n);
        let mut expected = 0usize;
        let mut last: Option<usize> = None;
        for c in data[HEADER..idx_end].as_chunks::<4>().0 {
            let idx = u32::from_le_bytes([c[0], c[1], c[2], c[3]]) as usize;
            if idx >= total || last.is_some_and(|l| idx <= l) {
                return Err(TileError::Corrupt("bad tile index"));
            }
            last = Some(idx);
            let (_, _, tw, th) = tile_rect(idx, cols, w, h);
            expected += tw * th * 3;
            indices.push(idx);
        }
        let raw = zstd::bulk::decompress(&data[idx_end..], expected)
            .map_err(|e| TileError::Zstd(e.to_string()))?;
        if raw.len() != expected {
            return Err(TileError::Corrupt("tile payload size mismatch"));
        }
        let mut off = 0;
        for &idx in &indices {
            let (tx, ty, tw, th) = tile_rect(idx, cols, w, h);
            for row in 0..th {
                let p = ((ty + row) * w + tx) * 4;
                let dst = &mut self.frame[p..p + tw * 4];
                for (d, s) in dst
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(raw[off..off + tw * 3].as_chunks::<3>().0)
                {
                    d[0] = s[0];
                    d[1] = s[1];
                    d[2] = s[2];
                    d[3] = 255;
                }
                off += tw * 3;
            }
        }
        Ok(TileStats {
            tiles_total: total as u32,
            tiles_changed: n as u32,
            raw_bytes: expected,
            out_bytes: data.len(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pattern(w: usize, h: usize, seed: u32) -> Vec<u8> {
        let mut v = vec![0u8; w * h * 4];
        let mut x = seed.wrapping_mul(2_654_435_761) | 1;
        for px in v.as_chunks_mut::<4>().0 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            px[0] = x as u8;
            px[1] = (x >> 8) as u8;
            px[2] = (x >> 16) as u8;
            px[3] = 255;
        }
        v
    }

    #[test]
    fn roundtrip_full_then_delta_is_lossless() {
        let (w, h) = (200, 130); // non-multiples of 64 exercise edge tiles
        let mut enc = TileEncoder::new(w, h, 1).unwrap();
        let mut dec = TileDecoder::new();
        let mut buf = Vec::new();

        let f1 = pattern(w, h, 1);
        let st = enc.encode(&f1, w * 4, None, &mut buf).unwrap().unwrap();
        assert_eq!(st.tiles_changed, st.tiles_total);
        dec.decode(&buf).unwrap();
        assert_eq!(dec.frame(), &f1[..]);

        // No change -> no output.
        assert!(enc.encode(&f1, w * 4, None, &mut buf).unwrap().is_none());

        // Change a single pixel in the last (edge) tile.
        let mut f2 = f1.clone();
        let p = ((h - 1) * w + (w - 1)) * 4;
        f2[p] ^= 0xFF;
        let st = enc.encode(&f2, w * 4, None, &mut buf).unwrap().unwrap();
        assert_eq!(st.tiles_changed, 1);
        dec.decode(&buf).unwrap();
        assert_eq!(dec.frame(), &f2[..]);
    }

    #[test]
    fn padded_stride_and_hints() {
        let (w, h) = (130, 70);
        let stride = w * 4 + 24;
        let mut frame = vec![0u8; stride * h];
        for y in 0..h {
            for x in 0..w {
                let p = y * stride + x * 4;
                frame[p..p + 4].copy_from_slice(&[x as u8, y as u8, 7, 255]);
            }
        }
        let mut enc = TileEncoder::new(w, h, 1).unwrap();
        let mut dec = TileDecoder::new();
        let mut buf = Vec::new();
        enc.encode(&frame, stride, None, &mut buf).unwrap().unwrap();
        dec.decode(&buf).unwrap();

        // Change pixels in tile (0,0) and (2,1); hint only covers (0,0).
        frame[0] = 99;
        let p = 66 * stride + 129 * 4;
        frame[p] = 99;
        let hint = [Rect {
            x: 0,
            y: 0,
            w: 10,
            h: 10,
        }];
        let st = enc
            .encode(&frame, stride, Some(&hint), &mut buf)
            .unwrap()
            .unwrap();
        assert_eq!(
            st.tiles_changed, 1,
            "tiles outside the hint are not examined"
        );
        dec.decode(&buf).unwrap();
        // Without hint the second tile is found as well.
        frame[1] = 98;
        let st = enc.encode(&frame, stride, None, &mut buf).unwrap().unwrap();
        assert_eq!(st.tiles_changed, 2);
        dec.decode(&buf).unwrap();
        for y in 0..h {
            for x in 0..w {
                let s = y * stride + x * 4;
                let d = (y * w + x) * 4;
                assert_eq!(&frame[s..s + 3], &dec.frame()[d..d + 3]);
            }
        }
    }

    #[test]
    fn reset_forces_full_frame() {
        let (w, h) = (64, 64);
        let f = pattern(w, h, 3);
        let mut enc = TileEncoder::new(w, h, 1).unwrap();
        let mut buf = Vec::new();
        enc.encode(&f, w * 4, None, &mut buf).unwrap();
        enc.reset();
        let st = enc.encode(&f, w * 4, None, &mut buf).unwrap().unwrap();
        assert_eq!(st.tiles_changed, 1);
        assert_eq!(buf[3] & FLAG_FULL, FLAG_FULL);
    }

    #[test]
    fn decoder_rejects_corrupt_streams() {
        let (w, h) = (128, 128);
        let mut enc = TileEncoder::new(w, h, 1).unwrap();
        let mut buf = Vec::new();
        enc.encode(&pattern(w, h, 5), w * 4, None, &mut buf)
            .unwrap();

        let mut dec = TileDecoder::new();
        // Delta before keyframe.
        let mut delta = buf.clone();
        delta[3] = 0;
        assert!(dec.decode(&delta).is_err());
        // Bad magic / version / short.
        assert!(dec.decode(&buf[..5]).is_err());
        let mut b = buf.clone();
        b[0] = b'X';
        assert!(dec.decode(&b).is_err());
        let mut b = buf.clone();
        b[2] = 9;
        assert!(dec.decode(&b).is_err());
        // Out-of-range tile index.
        let mut b = buf.clone();
        b[HEADER..HEADER + 4].copy_from_slice(&1000u32.to_le_bytes());
        assert!(dec.decode(&b).is_err());
        // Huge dimensions.
        let mut b = buf.clone();
        b[4..6].copy_from_slice(&u16::MAX.to_le_bytes());
        b[6..8].copy_from_slice(&u16::MAX.to_le_bytes());
        assert!(dec.decode(&b).is_err());
        // Truncated payload.
        assert!(dec.decode(&buf[..buf.len() - 10]).is_err());
        // Random garbage never panics.
        let mut x = 7u32;
        for len in 0..300 {
            let g: Vec<u8> = (0..len)
                .map(|i| {
                    x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    if i < 2 { MAGIC[i] } else { (x >> 16) as u8 }
                })
                .collect();
            let _ = dec.decode(&g);
        }
        // A valid stream still decodes afterwards.
        dec.decode(&buf).unwrap();
    }

    #[test]
    fn rejects_bad_encoder_input() {
        assert!(TileEncoder::new(0, 10, 1).is_err());
        assert!(TileEncoder::new(9000, 10, 1).is_err());
        let mut enc = TileEncoder::new(10, 10, 1).unwrap();
        let mut out = Vec::new();
        assert!(enc.encode(&[0; 10], 40, None, &mut out).is_err());
    }
}
