//! Deterministic synthetic frame source for benchmarks and tests that must
//! not depend on what is on the screen: a high-entropy "text-like" pattern
//! scrolling horizontally (worst case for the encoder, so the bitrate
//! saturates at the target), produced with GPU copies only (~0 CPU).

use windows::Win32::Graphics::Direct3D11::{
    D3D11_BOX, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;

use super::convert::{self, FORMAT_BGRA};
use super::d3d::Gpu;
use super::{Ctx, MediaError, Result};

pub struct Synthetic {
    gpu: Gpu,
    pub width: u32,
    pub height: u32,
    pattern: ID3D11Texture2D,
    frame: ID3D11Texture2D,
    n: u64,
    step: u32,
}

/// CPU pattern: dark background, pseudo-random "glyph" blocks, a few colour bars.
pub fn make_pattern(w: usize, h: usize) -> Vec<u8> {
    let mut v = vec![0u8; w * h * 4];
    let mut x: u32 = 0x9E37_79B9;
    for y in 0..h {
        for col in 0..w {
            let p = (y * w + col) * 4;
            let cell = (col / 8) ^ ((y / 12) * 131);
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            let glyph =
                (cell.wrapping_mul(2_654_435_761) >> 7) % 3 == 0 && (y % 12) < 9 && (col % 8) < 6;
            let (b, g, r) = if glyph && (x & 3) != 0 {
                (220, 220, 220)
            } else if (y / 64) % 5 == 4 {
                ((col * 255 / w) as u8, 80, 200)
            } else {
                (30, 30, 34)
            };
            v[p] = b;
            v[p + 1] = g;
            v[p + 2] = r;
            v[p + 3] = 255;
        }
    }
    v
}

impl Synthetic {
    pub fn new(gpu: &Gpu, width: u32, height: u32) -> Result<Self> {
        let data = make_pattern(width as usize, height as usize);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: FORMAT_BGRA,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: data.as_ptr().cast(),
            SysMemPitch: width * 4,
            SysMemSlicePitch: 0,
        };
        let mut pattern = None;
        unsafe {
            gpu.device
                .CreateTexture2D(&desc, Some(&init), Some(&mut pattern))
        }
        .ctx("CreateTexture2D(pattern)")?;
        let pattern = pattern.ok_or_else(|| MediaError::msg("synthetic", "null texture"))?;
        let frame = convert::texture(gpu, width, height, FORMAT_BGRA, false)?;
        Ok(Synthetic {
            gpu: gpu.clone(),
            width,
            height,
            pattern,
            frame,
            n: 0,
            step: 8,
        })
    }

    /// Produces the next frame (scrolled by a few pixels) into [`Self::texture`].
    pub fn next_frame(&mut self) {
        let (w, h) = (self.width, self.height);
        let off = ((self.n * u64::from(self.step)) % u64::from(w)) as u32;
        self.n += 1;
        unsafe {
            let a = D3D11_BOX {
                left: off,
                top: 0,
                front: 0,
                right: w,
                bottom: h,
                back: 1,
            };
            self.gpu.context.CopySubresourceRegion(
                &self.frame,
                0,
                0,
                0,
                0,
                &self.pattern,
                0,
                Some(&a),
            );
            if off > 0 {
                let b = D3D11_BOX {
                    left: 0,
                    top: 0,
                    front: 0,
                    right: off,
                    bottom: h,
                    back: 1,
                };
                self.gpu.context.CopySubresourceRegion(
                    &self.frame,
                    0,
                    w - off,
                    0,
                    0,
                    &self.pattern,
                    0,
                    Some(&b),
                );
            }
        }
    }

    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.frame
    }

    pub fn gpu(&self) -> Gpu {
        self.gpu.clone()
    }
}
