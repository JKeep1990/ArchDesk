//! CPU colour conversion, BT.709 limited range (same matrix the GPU path
//! uses). Only used when the D3D11 video processor is unavailable on the
//! device (e.g. some virtual/basic display adapters) — never on the normal
//! GPU path.

/// Converts BGRA (`src_stride` bytes per row) to NV12 at `dw`x`dh`
/// (nearest-neighbour scaling, 2x2 averaged chroma). `dst` must hold
/// `dw*dh*3/2` bytes; `dw` and `dh` must be even.
pub fn bgra_to_nv12(
    src: &[u8],
    src_stride: usize,
    sw: usize,
    sh: usize,
    dst: &mut [u8],
    dw: usize,
    dh: usize,
) {
    assert!(dw.is_multiple_of(2) && dh.is_multiple_of(2) && dw > 0 && dh > 0);
    assert!(dst.len() >= dw * dh * 3 / 2);
    assert!(src.len() >= src_stride * (sh - 1) + sw * 4);
    let (y_plane, uv_plane) = dst.split_at_mut(dw * dh);
    let sx = |x: usize| (x * sw / dw).min(sw - 1);
    let sy = |y: usize| (y * sh / dh).min(sh - 1);
    for y in (0..dh).step_by(2) {
        for x in (0..dw).step_by(2) {
            let mut su = 0i32;
            let mut sv = 0i32;
            for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                let p = sy(y + dy) * src_stride + sx(x + dx) * 4;
                let (b, g, r) = (
                    i32::from(src[p]),
                    i32::from(src[p + 1]),
                    i32::from(src[p + 2]),
                );
                let yy = ((47 * r + 157 * g + 16 * b + 128) >> 8) + 16;
                y_plane[(y + dy) * dw + x + dx] = yy.clamp(0, 255) as u8;
                su += (-26 * r - 87 * g + 112 * b + 128) >> 8;
                sv += (112 * r - 102 * g - 10 * b + 128) >> 8;
            }
            let uv = (y / 2) * dw + x;
            uv_plane[uv] = (128 + su / 4).clamp(0, 255) as u8;
            uv_plane[uv + 1] = (128 + sv / 4).clamp(0, 255) as u8;
        }
    }
}

/// Converts NV12 (separate plane pointers/strides) to BGRA with alpha 255.
#[allow(clippy::too_many_arguments)]
pub fn nv12_to_bgra(
    y_plane: &[u8],
    y_stride: usize,
    uv_plane: &[u8],
    uv_stride: usize,
    w: usize,
    h: usize,
    dst: &mut [u8],
    dst_stride: usize,
) {
    for y in 0..h {
        for x in 0..w {
            let yy = i32::from(y_plane[y * y_stride + x]) - 16;
            let uvp = (y / 2) * uv_stride + (x & !1);
            let u = i32::from(uv_plane[uvp]) - 128;
            let v = i32::from(uv_plane[uvp + 1]) - 128;
            let c = 298 * yy + 128;
            let r = (c + 459 * v) >> 8;
            let g = (c - 55 * u - 136 * v) >> 8;
            let b = (c + 541 * u) >> 8;
            let p = y * dst_stride + x * 4;
            dst[p] = b.clamp(0, 255) as u8;
            dst[p + 1] = g.clamp(0, 255) as u8;
            dst[p + 2] = r.clamp(0, 255) as u8;
            dst[p + 3] = 255;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn solid(w: usize, h: usize, bgr: [u8; 3]) -> Vec<u8> {
        let mut v = vec![0; w * h * 4];
        for px in v.as_chunks_mut::<4>().0 {
            px.copy_from_slice(&[bgr[0], bgr[1], bgr[2], 255]);
        }
        v
    }

    #[test]
    fn limited_range_extremes() {
        let mut nv12 = vec![0; 4 * 4 * 3 / 2];
        bgra_to_nv12(&solid(4, 4, [255, 255, 255]), 16, 4, 4, &mut nv12, 4, 4);
        assert!(
            nv12[..16].iter().all(|&y| (234..=236).contains(&y)),
            "{:?}",
            &nv12[..16]
        );
        assert!(nv12[16..].iter().all(|&c| (127..=129).contains(&c)));
        bgra_to_nv12(&solid(4, 4, [0, 0, 0]), 16, 4, 4, &mut nv12, 4, 4);
        assert!(nv12[..16].iter().all(|&y| y == 16));
    }

    #[test]
    fn roundtrip_colours_within_tolerance() {
        for bgr in [
            [0, 0, 255],
            [0, 255, 0],
            [255, 0, 0],
            [40, 120, 200],
            [128, 128, 128],
        ] {
            let src = solid(8, 8, bgr);
            let mut nv12 = vec![0; 8 * 8 * 3 / 2];
            bgra_to_nv12(&src, 32, 8, 8, &mut nv12, 8, 8);
            let mut back = vec![0; 8 * 8 * 4];
            nv12_to_bgra(&nv12[..64], 8, &nv12[64..], 8, 8, 8, &mut back, 32);
            for (a, b) in src.as_chunks::<4>().0.iter().zip(back.as_chunks::<4>().0) {
                for c in 0..3 {
                    assert!(
                        (i32::from(a[c]) - i32::from(b[c])).abs() <= 6,
                        "{bgr:?}: {a:?} vs {b:?}"
                    );
                }
                assert_eq!(b[3], 255);
            }
        }
    }

    #[test]
    fn scaling_down_keeps_bounds() {
        let src = solid(1920, 1080, [10, 20, 30]);
        let mut nv12 = vec![0; 1280 * 720 * 3 / 2];
        bgra_to_nv12(&src, 1920 * 4, 1920, 1080, &mut nv12, 1280, 720);
        let y = nv12[0];
        assert!(nv12[..1280 * 720].iter().all(|&v| v == y));
    }
}
