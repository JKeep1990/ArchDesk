//! Media Foundation H.264 decoder (ARCHITECTURE §3.4): Microsoft H.264
//! decoder MFT, hardware-accelerated through DXVA when it is given a D3D11
//! device (output stays on the GPU as an NV12 texture-array slice); software
//! decode into system memory otherwise; DXVA2 (P2.11, `[graphics]
//! video_decode = "dxva2"`): a D3D9Ex device manager for GPUs / drivers that
//! decode only through D3D9; the frames are read back into system memory
//! (`Lock2D` on the D3D9 surface), presented like software frames.
//! Low-latency mode: one frame in, one frame out (no reordering delay).

use std::mem::ManuallyDrop;

use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264DecoderMFT, IMF2DBuffer, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFSample,
    IMFTransform, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_LOW_LATENCY, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_SUBTYPE, MF_SA_D3D11_AWARE, MFCreateDXGIDeviceManager, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::core::Interface;

use super::d3d::Gpu;
use super::{Ctx, MediaError, Result};

/// Decoded picture.
pub enum DecodedImage {
    /// GPU path: slice `slice` of an NV12 texture array owned by the decoder.
    /// The sample keeps the surface out of the decoder's pool until dropped.
    Texture {
        texture: ID3D11Texture2D,
        slice: u32,
        _sample: IMFSample,
    },
    /// Software path: contiguous NV12 (`width*height` luma + chroma), stride = width.
    Memory(Vec<u8>),
}

pub struct DecodedFrame {
    pub image: DecodedImage,
    pub time: i64,
    /// Coded size (may be larger than the display size, e.g. 1088 rows).
    pub coded_width: u32,
    pub coded_height: u32,
}

pub struct H264Decoder {
    mft: IMFTransform,
    _manager: Option<IMFDXGIDeviceManager>,
    /// DXVA2: the D3D9Ex device and its manager (kept alive with the MFT).
    _d3d9: Option<(
        windows::Win32::Graphics::Direct3D9::IDirect3DDevice9Ex,
        windows::Win32::Media::MediaFoundation::IDirect3DDeviceManager9,
    )>,
    /// DXVA2: a system-memory copy works on this driver (else lock in place).
    rt_copy: std::cell::Cell<bool>,
    pub hardware: bool,
    provides_samples: bool,
    out_size: u32,
    width: u32,
    height: u32,
}

impl H264Decoder {
    /// `gpu`: decode with DXVA on this device (needs video support); `None` = software.
    pub fn new(gpu: Option<&Gpu>, width: u32, height: u32, fps: u32) -> Result<Self> {
        unsafe {
            let mft: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                    .ctx("CoCreateInstance(H264 decoder)")?;
            let mut manager = None;
            let mut hardware = false;
            if let Ok(attrs) = mft.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
                let aware = attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) != 0;
                if let Some(g) = gpu
                    && g.video
                    && aware
                {
                    let mut token = 0u32;
                    let mut mgr = None;
                    MFCreateDXGIDeviceManager(&mut token, &mut mgr)
                        .ctx("MFCreateDXGIDeviceManager")?;
                    let mgr =
                        mgr.ok_or_else(|| MediaError::msg("MFCreateDXGIDeviceManager", "null"))?;
                    mgr.ResetDevice(&g.device, token).ctx("ResetDevice")?;
                    match mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize) {
                        Ok(()) => {
                            hardware = true;
                            manager = Some(mgr);
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "DXVA decode unavailable, using software decode")
                        }
                    }
                }
            }

            let it = MFCreateMediaType().ctx("MFCreateMediaType")?;
            it.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .ctx("major")?;
            it.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .ctx("subtype")?;
            it.SetUINT64(
                &MF_MT_FRAME_SIZE,
                (u64::from(width) << 32) | u64::from(height),
            )
            .ctx("frame size")?;
            it.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(fps.max(1)) << 32) | 1)
                .ctx("frame rate")?;
            it.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .ctx("interlace")?;
            mft.SetInputType(0, &it, 0).ctx("SetInputType(H264)")?;

            let mut dec = H264Decoder {
                mft,
                _manager: manager,
                _d3d9: None,
                rt_copy: std::cell::Cell::new(false),
                hardware,
                provides_samples: false,
                out_size: 0,
                width,
                height,
            };
            dec.set_output_nv12()?;
            let _ = dec.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            dec.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .ctx("BEGIN_STREAMING")?;
            dec.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .ctx("START_OF_STREAM")?;
            tracing::info!(dxva = hardware, "H.264 decoder ready");
            Ok(dec)
        }
    }

    /// DXVA2 (D3D9) decode: hardware decode through a D3D9Ex device manager,
    /// frames read back into system memory. Errors = no DXVA2 here (callers
    /// fall back to [`H264Decoder::new`]).
    pub fn new_dxva2(width: u32, height: u32, fps: u32) -> Result<Self> {
        use windows::Win32::Graphics::Direct3D9::*;
        use windows::Win32::Media::MediaFoundation::DXVA2CreateDirect3DDeviceManager9;
        unsafe {
            let d3d = Direct3DCreate9Ex(D3D_SDK_VERSION).ctx("Direct3DCreate9Ex")?;
            let wnd = windows::Win32::UI::WindowsAndMessaging::GetDesktopWindow();
            let mut pp = D3DPRESENT_PARAMETERS {
                BackBufferWidth: 1,
                BackBufferHeight: 1,
                BackBufferFormat: D3DFMT_UNKNOWN,
                BackBufferCount: 1,
                SwapEffect: D3DSWAPEFFECT_DISCARD,
                hDeviceWindow: wnd,
                Windowed: true.into(),
                ..Default::default()
            };
            let mut dev = None;
            d3d.CreateDeviceEx(
                D3DADAPTER_DEFAULT,
                D3DDEVTYPE_HAL,
                wnd,
                (D3DCREATE_HARDWARE_VERTEXPROCESSING
                    | D3DCREATE_MULTITHREADED
                    | D3DCREATE_FPU_PRESERVE) as u32,
                &mut pp,
                std::ptr::null_mut(),
                &mut dev,
            )
            .ctx("IDirect3D9Ex::CreateDeviceEx")?;
            let dev: IDirect3DDevice9Ex =
                dev.ok_or_else(|| MediaError::msg("CreateDeviceEx", "null"))?;
            let mut token = 0u32;
            let mut mgr = None;
            DXVA2CreateDirect3DDeviceManager9(&mut token, &mut mgr)
                .ctx("DXVA2CreateDirect3DDeviceManager9")?;
            let mgr = mgr.ok_or_else(|| MediaError::msg("DXVA2 manager", "null"))?;
            mgr.ResetDevice(&dev, token).ctx("ResetDevice(D3D9)")?;
            let mft: IMFTransform =
                CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)
                    .ctx("CoCreateInstance(H264 decoder)")?;
            if let Ok(attrs) = mft.GetAttributes() {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
            mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize)
                .ctx("SET_D3D_MANAGER (DXVA2)")?;
            let it = MFCreateMediaType().ctx("MFCreateMediaType")?;
            it.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .ctx("major")?;
            it.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .ctx("subtype")?;
            it.SetUINT64(
                &MF_MT_FRAME_SIZE,
                (u64::from(width) << 32) | u64::from(height),
            )
            .ctx("frame size")?;
            it.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(fps.max(1)) << 32) | 1)
                .ctx("frame rate")?;
            it.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
                .ctx("interlace")?;
            mft.SetInputType(0, &it, 0).ctx("SetInputType(H264)")?;
            let mut dec = H264Decoder {
                mft,
                _manager: None,
                _d3d9: Some((dev, mgr)),
                rt_copy: std::cell::Cell::new(true),
                hardware: true,
                provides_samples: false,
                out_size: 0,
                width,
                height,
            };
            dec.set_output_nv12()?;
            let _ = dec.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            dec.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .ctx("BEGIN_STREAMING")?;
            dec.mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .ctx("START_OF_STREAM")?;
            tracing::info!("H.264 decoder ready (DXVA2 / D3D9, read back)");
            Ok(dec)
        }
    }

    fn set_output_nv12(&mut self) -> Result<()> {
        unsafe {
            let mut i = 0;
            loop {
                let t = self
                    .mft
                    .GetOutputAvailableType(0, i)
                    .ctx("decoder has no NV12 output type")?;
                i += 1;
                if t.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFVideoFormat_NV12) {
                    self.mft
                        .SetOutputType(0, &t, 0)
                        .ctx("SetOutputType(NV12)")?;
                    if let Ok(sz) = t.GetUINT64(&MF_MT_FRAME_SIZE) {
                        self.width = (sz >> 32) as u32;
                        self.height = sz as u32;
                    }
                    break;
                }
            }
            let osi = self.mft.GetOutputStreamInfo(0).ctx("GetOutputStreamInfo")?;
            self.provides_samples = osi.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32
                != 0;
            self.out_size = osi.cbSize.max(self.width * self.height * 3 / 2);
        }
        Ok(())
    }

    /// Feeds one access unit; returns decoded frames (normally exactly one).
    pub fn decode(&mut self, data: &[u8], time: i64) -> Result<Vec<DecodedFrame>> {
        let sample = unsafe {
            let b = MFCreateMemoryBuffer(data.len() as u32).ctx("MFCreateMemoryBuffer")?;
            let mut p = std::ptr::null_mut();
            b.Lock(&mut p, None, None).ctx("Lock")?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
            b.Unlock().ctx("Unlock")?;
            b.SetCurrentLength(data.len() as u32)
                .ctx("SetCurrentLength")?;
            let s = MFCreateSample().ctx("MFCreateSample")?;
            s.AddBuffer(&b).ctx("AddBuffer")?;
            s.SetSampleTime(time).ctx("SetSampleTime")?;
            s
        };
        let mut out = Vec::new();
        match unsafe { self.mft.ProcessInput(0, &sample, 0) } {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_NOTACCEPTING => {
                self.drain(&mut out)?;
                unsafe { self.mft.ProcessInput(0, &sample, 0) }.ctx("ProcessInput (retry)")?;
            }
            Err(e) => return Err(e).ctx("decoder ProcessInput"),
        }
        self.drain(&mut out)?;
        Ok(out)
    }

    fn drain(&mut self, out: &mut Vec<DecodedFrame>) -> Result<()> {
        let mut guard = 0;
        while guard < 16 {
            guard += 1;
            let sample = if self.provides_samples {
                None
            } else {
                unsafe {
                    let s = MFCreateSample().ctx("MFCreateSample(out)")?;
                    let b = MFCreateMemoryBuffer(self.out_size).ctx("MFCreateMemoryBuffer(out)")?;
                    s.AddBuffer(&b).ctx("AddBuffer(out)")?;
                    Some(s)
                }
            };
            let mut buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0u32;
            let r = unsafe {
                self.mft
                    .ProcessOutput(0, std::slice::from_mut(&mut buf), &mut status)
            };
            let sample = unsafe { ManuallyDrop::take(&mut buf.pSample) };
            drop(unsafe { ManuallyDrop::take(&mut buf.pEvents) });
            match r {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.set_output_nv12()?;
                    continue;
                }
                Err(e) => return Err(e).ctx("decoder ProcessOutput"),
            }
            let Some(s) = sample else { continue };
            out.push(self.wrap(s)?);
        }
        Ok(())
    }

    fn wrap(&self, s: IMFSample) -> Result<DecodedFrame> {
        unsafe {
            let time = s.GetSampleTime().unwrap_or(0);
            let b = s.GetBufferByIndex(0).ctx("GetBufferByIndex")?;
            if let Ok(dx) = b.cast::<IMFDXGIBuffer>() {
                let mut raw = std::ptr::null_mut();
                dx.GetResource(&ID3D11Texture2D::IID, &mut raw)
                    .ctx("IMFDXGIBuffer::GetResource")?;
                let texture = ID3D11Texture2D::from_raw(raw);
                let slice = dx.GetSubresourceIndex().ctx("GetSubresourceIndex")?;
                return Ok(DecodedFrame {
                    image: DecodedImage::Texture {
                        texture,
                        slice,
                        _sample: s,
                    },
                    time,
                    coded_width: self.width,
                    coded_height: self.height,
                });
            }
            let (w, h) = (self.width as usize, self.height as usize);
            let mut data = Vec::with_capacity(w * h * 3 / 2);
            // DXVA2: copy the decoder's D3D9 surface into system memory (a
            // 2D lock of the decoder surface itself blocks in MF).
            if let Some((dev, _)) = &self._d3d9 {
                use windows::Win32::Graphics::Direct3D9::{
                    D3DLOCK_READONLY, D3DLOCKED_RECT, D3DPOOL_SYSTEMMEM, D3DSURFACE_DESC,
                    IDirect3DSurface9,
                };
                use windows::Win32::Media::MediaFoundation::{MFGetService, MR_BUFFER_SERVICE};
                let mut raw = std::ptr::null_mut();
                MFGetService(&b, &MR_BUFFER_SERVICE, &IDirect3DSurface9::IID, &mut raw)
                    .ctx("MFGetService(IDirect3DSurface9)")?;
                let src = IDirect3DSurface9::from_raw(raw);
                let mut desc = D3DSURFACE_DESC::default();
                src.GetDesc(&mut desc).ctx("surface GetDesc")?;
                // A system-memory copy when the driver allows it, else a
                // read-only lock of the decoder surface itself.
                let mut sys = None;
                let copied = self.rt_copy.get()
                    && dev
                        .CreateOffscreenPlainSurface(
                            desc.Width,
                            desc.Height,
                            desc.Format,
                            D3DPOOL_SYSTEMMEM,
                            &mut sys,
                            std::ptr::null_mut(),
                        )
                        .is_ok()
                    && sys
                        .as_ref()
                        .is_some_and(|s| dev.GetRenderTargetData(&src, s).is_ok());
                if !copied && self.rt_copy.replace(false) {
                    tracing::debug!("DXVA2: no render-target copy, locking the decoder surface");
                }
                let sys = if copied { sys.unwrap_or(src) } else { src };
                let mut lr = D3DLOCKED_RECT::default();
                sys.LockRect(&mut lr, std::ptr::null(), D3DLOCK_READONLY as u32)
                    .ctx("LockRect")?;
                let pitch = lr.Pitch.unsigned_abs() as usize;
                let base = lr.pBits.cast::<u8>();
                let rows = (desc.Height as usize).max(h);
                for row in 0..h {
                    data.extend_from_slice(std::slice::from_raw_parts(base.add(row * pitch), w));
                }
                let uv = base.add(pitch * rows);
                for row in 0..h / 2 {
                    data.extend_from_slice(std::slice::from_raw_parts(uv.add(row * pitch), w));
                }
                let _ = sys.UnlockRect();
                return Ok(DecodedFrame {
                    image: DecodedImage::Memory(data),
                    time,
                    coded_width: self.width,
                    coded_height: self.height,
                });
            }
            if let Ok(b2) = b.cast::<IMF2DBuffer>() {
                let mut scan0 = std::ptr::null_mut();
                let mut pitch = 0i32;
                b2.Lock2D(&mut scan0, &mut pitch).ctx("Lock2D")?;
                let pitch = pitch.unsigned_abs() as usize;
                for row in 0..h {
                    data.extend_from_slice(std::slice::from_raw_parts(scan0.add(row * pitch), w));
                }
                let uv = scan0.add(pitch * h);
                for row in 0..h / 2 {
                    data.extend_from_slice(std::slice::from_raw_parts(uv.add(row * pitch), w));
                }
                let _ = b2.Unlock2D();
            } else {
                let mut p = std::ptr::null_mut();
                let mut len = 0u32;
                b.Lock(&mut p, None, Some(&mut len)).ctx("Lock(out)")?;
                let n = (len as usize).min(w * h * 3 / 2);
                data.extend_from_slice(std::slice::from_raw_parts(p, n));
                let _ = b.Unlock();
            }
            Ok(DecodedFrame {
                image: DecodedImage::Memory(data),
                time,
                coded_width: self.width,
                coded_height: self.height,
            })
        }
    }
}
