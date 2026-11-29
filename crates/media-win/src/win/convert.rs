//! GPU colour conversion and scaling with the D3D11 video processor
//! (ARCHITECTURE §3.1: BGRA->NV12 + scale on the GPU, zero copies to system
//! memory). The same object renders decoded NV12 into the swapchain.
//! BT.709, limited range for YCbCr, full range for RGB.

use std::mem::ManuallyDrop;

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA,
    D3D11_VIDEO_COLOR_YCbCrA, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Resource,
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice,
    ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView,
    ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::core::Interface;

use super::d3d::Gpu;
use super::{Ctx, MediaError, Result};

/// Legacy colour-space bitfield: YCbCr_Matrix = BT.709 (bit 2),
/// Nominal_Range = 16-235 (bits 4-5 = 1), RGB_Range = full (bit 1 = 0).
const LEGACY_709: D3D11_VIDEO_PROCESSOR_COLOR_SPACE = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
    _bitfield: (1 << 2) | (1 << 4),
};

pub fn is_ycbcr(fmt: DXGI_FORMAT) -> bool {
    fmt == DXGI_FORMAT_NV12
}

/// Creates a 2D texture (single mip, single slice).
pub fn texture(
    gpu: &Gpu,
    w: u32,
    h: u32,
    format: DXGI_FORMAT,
    staging: bool,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: if staging {
            D3D11_USAGE_STAGING
        } else {
            D3D11_USAGE_DEFAULT
        },
        BindFlags: if staging {
            0
        } else {
            D3D11_BIND_RENDER_TARGET.0 as u32
        },
        CPUAccessFlags: if staging {
            D3D11_CPU_ACCESS_READ.0 as u32
        } else {
            0
        },
        MiscFlags: 0,
    };
    let mut tex = None;
    unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut tex)) }.ctx("CreateTexture2D")?;
    tex.ok_or_else(|| MediaError::msg("CreateTexture2D", "null texture"))
}

/// Copies `src` into `staging` and reads it back. NV12 is returned as a
/// contiguous Y plane (`w*h`) followed by the interleaved UV plane (`w*h/2`);
/// BGRA as `w*4` bytes per row.
pub fn read_back(
    gpu: &Gpu,
    staging: &ID3D11Texture2D,
    src: &ID3D11Texture2D,
    w: u32,
    h: u32,
    format: DXGI_FORMAT,
    out: &mut Vec<u8>,
) -> Result<()> {
    let (w, h) = (w as usize, h as usize);
    unsafe {
        gpu.context.CopyResource(staging, src);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        gpu.context
            .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut m))
            .ctx("Map(staging)")?;
        let pitch = m.RowPitch as usize;
        let base = m.pData as *const u8;
        out.clear();
        if format == DXGI_FORMAT_NV12 {
            out.reserve(w * h * 3 / 2);
            for row in 0..h {
                out.extend_from_slice(std::slice::from_raw_parts(base.add(row * pitch), w));
            }
            let uv = base.add(pitch * h);
            for row in 0..h / 2 {
                out.extend_from_slice(std::slice::from_raw_parts(uv.add(row * pitch), w));
            }
        } else {
            out.reserve(w * h * 4);
            for row in 0..h {
                out.extend_from_slice(std::slice::from_raw_parts(base.add(row * pitch), w * 4));
            }
        }
        gpu.context.Unmap(staging, 0);
    }
    Ok(())
}

/// Letterboxed destination rectangle that fits `src` into `dst` keeping the aspect ratio.
pub fn fit_rect(src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> RECT {
    if src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return RECT::default();
    }
    let (sw, sh, dw, dh) = (
        u64::from(src_w),
        u64::from(src_h),
        u64::from(dst_w),
        u64::from(dst_h),
    );
    let (w, h) = if sw * dh > dw * sh {
        (dw, (sh * dw / sw).max(1))
    } else {
        ((sw * dh / sh).max(1), dh)
    };
    let x = (dw - w) / 2;
    let y = (dh - h) / 2;
    RECT {
        left: x as i32,
        top: y as i32,
        right: (x + w) as i32,
        bottom: (y + h) as i32,
    }
}

struct ViewCache<V> {
    entries: Vec<(usize, u32, V)>,
}

impl<V: Clone> ViewCache<V> {
    fn new() -> Self {
        ViewCache {
            entries: Vec::new(),
        }
    }

    /// Views hold a reference to their texture, so a cached raw pointer
    /// cannot be reused by a different texture while the entry exists.
    fn get_or(
        &mut self,
        tex: &ID3D11Texture2D,
        slice: u32,
        make: impl FnOnce() -> Result<V>,
    ) -> Result<V> {
        let key = tex.as_raw() as usize;
        if let Some(pos) = self
            .entries
            .iter()
            .position(|(k, s, _)| *k == key && *s == slice)
        {
            let e = self.entries.remove(pos);
            let v = e.2.clone();
            self.entries.push(e);
            return Ok(v);
        }
        let v = make()?;
        if self.entries.len() >= 24 {
            self.entries.remove(0);
        }
        self.entries.push((key, slice, v.clone()));
        Ok(v)
    }

    fn clear(&mut self) {
        self.entries.clear();
    }
}

/// D3D11 video processor configured for one input/output format pair.
pub struct VideoConverter {
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
    in_fmt: DXGI_FORMAT,
    out_fmt: DXGI_FORMAT,
    in_views: ViewCache<ID3D11VideoProcessorInputView>,
    out_views: ViewCache<ID3D11VideoProcessorOutputView>,
}

impl VideoConverter {
    /// `in_*`/`out_*` sizes are hints for the driver; any rectangles may be used in [`Self::blt`].
    pub fn new(
        gpu: &Gpu,
        in_size: (u32, u32),
        in_fmt: DXGI_FORMAT,
        out_size: (u32, u32),
        out_fmt: DXGI_FORMAT,
    ) -> Result<Self> {
        if !gpu.video {
            return Err(MediaError::msg(
                "video processor",
                "device has no video support",
            ));
        }
        let vdev: ID3D11VideoDevice = gpu.device.cast().ctx("ID3D11VideoDevice")?;
        let vctx: ID3D11VideoContext = gpu.context.cast().ctx("ID3D11VideoContext")?;
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            InputWidth: in_size.0,
            InputHeight: in_size.1,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: out_size.0,
            OutputHeight: out_size.1,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let enumerator = unsafe { vdev.CreateVideoProcessorEnumerator(&content) }
            .ctx("CreateVideoProcessorEnumerator")?;
        let in_ok = unsafe { enumerator.CheckVideoProcessorFormat(in_fmt) }.unwrap_or(0)
            & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32;
        let out_ok = unsafe { enumerator.CheckVideoProcessorFormat(out_fmt) }.unwrap_or(0)
            & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_OUTPUT.0 as u32;
        if in_ok == 0 || out_ok == 0 {
            return Err(MediaError::msg(
                "video processor",
                format!("format pair {} -> {} not supported", in_fmt.0, out_fmt.0),
            ));
        }
        let vp =
            unsafe { vdev.CreateVideoProcessor(&enumerator, 0) }.ctx("CreateVideoProcessor")?;
        let vctx1 = vctx.cast::<ID3D11VideoContext1>().ok();
        unsafe {
            vctx.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
            match &vctx1 {
                Some(c1) => {
                    let cs = |f| {
                        if is_ycbcr(f) {
                            DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709
                        } else {
                            DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709
                        }
                    };
                    c1.VideoProcessorSetStreamColorSpace1(&vp, 0, cs(in_fmt));
                    c1.VideoProcessorSetOutputColorSpace1(&vp, cs(out_fmt));
                }
                None => {
                    vctx.VideoProcessorSetStreamColorSpace(&vp, 0, &LEGACY_709);
                    vctx.VideoProcessorSetOutputColorSpace(&vp, &LEGACY_709);
                }
            }
            let black = if is_ycbcr(out_fmt) {
                D3D11_VIDEO_COLOR {
                    Anonymous: D3D11_VIDEO_COLOR_0 {
                        YCbCr: D3D11_VIDEO_COLOR_YCbCrA {
                            Y: 16.0 / 255.0,
                            Cb: 0.5,
                            Cr: 0.5,
                            A: 1.0,
                        },
                    },
                }
            } else {
                D3D11_VIDEO_COLOR {
                    Anonymous: D3D11_VIDEO_COLOR_0 {
                        RGBA: D3D11_VIDEO_COLOR_RGBA {
                            R: 0.0,
                            G: 0.0,
                            B: 0.0,
                            A: 1.0,
                        },
                    },
                }
            };
            vctx.VideoProcessorSetOutputBackgroundColor(&vp, is_ycbcr(out_fmt), &black);
        }
        Ok(VideoConverter {
            vdev,
            vctx,
            enumerator,
            vp,
            in_fmt,
            out_fmt,
            in_views: ViewCache::new(),
            out_views: ViewCache::new(),
        })
    }

    pub fn formats(&self) -> (DXGI_FORMAT, DXGI_FORMAT) {
        (self.in_fmt, self.out_fmt)
    }

    /// Drops cached views (call before resizing/releasing swapchain buffers).
    pub fn forget_views(&mut self) {
        self.in_views.clear();
        self.out_views.clear();
    }

    /// Converts `src_rect` of `input` (array slice `in_slice`) into `dst_rect`
    /// of `output`; the rest of the output is filled with black.
    pub fn blt(
        &mut self,
        input: &ID3D11Texture2D,
        in_slice: u32,
        src_rect: RECT,
        output: &ID3D11Texture2D,
        dst_rect: RECT,
    ) -> Result<()> {
        let vdev = &self.vdev;
        let enumerator = &self.enumerator;
        let in_view = self.in_views.get_or(input, in_slice, || {
            let desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: in_slice,
                    },
                },
            };
            let res: ID3D11Resource = input.cast().ctx("input resource")?;
            let mut view = None;
            unsafe { vdev.CreateVideoProcessorInputView(&res, enumerator, &desc, Some(&mut view)) }
                .ctx("CreateVideoProcessorInputView")?;
            view.ok_or_else(|| MediaError::msg("CreateVideoProcessorInputView", "null view"))
        })?;
        let out_view = self.out_views.get_or(output, 0, || {
            let desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let res: ID3D11Resource = output.cast().ctx("output resource")?;
            let mut view = None;
            unsafe {
                vdev.CreateVideoProcessorOutputView(&res, enumerator, &desc, Some(&mut view))
            }
            .ctx("CreateVideoProcessorOutputView")?;
            view.ok_or_else(|| MediaError::msg("CreateVideoProcessorOutputView", "null view"))
        })?;

        let mut out_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { output.GetDesc(&mut out_desc) };
        let target = RECT {
            left: 0,
            top: 0,
            right: out_desc.Width as i32,
            bottom: out_desc.Height as i32,
        };
        unsafe {
            self.vctx
                .VideoProcessorSetStreamSourceRect(&self.vp, 0, true, Some(&src_rect));
            self.vctx
                .VideoProcessorSetStreamDestRect(&self.vp, 0, true, Some(&dst_rect));
            self.vctx
                .VideoProcessorSetOutputTargetRect(&self.vp, true, Some(&target));
        }
        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(in_view)),
            ..Default::default()
        };
        let r = unsafe {
            self.vctx
                .VideoProcessorBlt(&self.vp, &out_view, 0, std::slice::from_ref(&stream))
        };
        unsafe { ManuallyDrop::drop(&mut stream.pInputSurface) };
        r.ctx("VideoProcessorBlt")
    }
}

/// NV12 pool used as encoder input: a hardware encoder may still be reading
/// frame N while frame N+1 is converted, so textures are used round-robin.
pub struct TexturePool {
    textures: Vec<ID3D11Texture2D>,
    next: usize,
}

impl TexturePool {
    pub fn new(gpu: &Gpu, w: u32, h: u32, fmt: DXGI_FORMAT, count: usize) -> Result<Self> {
        let textures = (0..count.max(1))
            .map(|_| texture(gpu, w, h, fmt, false))
            .collect::<Result<Vec<_>>>()?;
        Ok(TexturePool { textures, next: 0 })
    }

    pub fn next_texture(&mut self) -> ID3D11Texture2D {
        let t = self.textures[self.next].clone();
        self.next = (self.next + 1) % self.textures.len();
        t
    }
}

pub const FORMAT_BGRA: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;
pub const FORMAT_NV12: DXGI_FORMAT = DXGI_FORMAT_NV12;

#[cfg(test)]
mod tests {
    use super::fit_rect;

    #[test]
    fn letterbox() {
        let r = fit_rect(1920, 1080, 1000, 1000);
        assert_eq!((r.left, r.right), (0, 1000));
        assert_eq!(r.bottom - r.top, 562);
        let r = fit_rect(1080, 1920, 1000, 1000);
        assert_eq!((r.top, r.bottom), (0, 1000));
        let r = fit_rect(1280, 720, 1280, 720);
        assert_eq!((r.left, r.top, r.right, r.bottom), (0, 0, 1280, 720));
    }
}
