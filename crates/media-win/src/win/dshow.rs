//! DirectShow cameras (calls): virtual cameras such as OBS Virtual Camera
//! are DirectShow filters only on Windows 10 (Media Foundation cannot open
//! them). A tiny graph: capture filter -> Sample Grabber (RGB32, buffered)
//! -> Null Renderer; frames are polled, flipped and converted to NV12.

#![allow(non_snake_case)] // COM method names of ISampleGrabber

use std::time::{Duration, Instant};

use windows::Win32::Media::DirectShow::{
    IBaseFilter, ICaptureGraphBuilder2, IGraphBuilder, IMediaControl,
};
use windows::Win32::Media::MediaFoundation::{
    AM_MEDIA_TYPE, CLSID_CaptureGraphBuilder2, CLSID_FilterGraph, PIN_CATEGORY_CAPTURE,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, IEnumMoniker, IMoniker,
};
use windows::core::{BOOL, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, PCWSTR, interface};

use super::ComGuard;

const CLSID_SYSTEM_DEVICE_ENUM: GUID = GUID::from_u128(0x62be5d10_60eb_11d0_bd3b_00a0c911ce86);
const CLSID_VIDEO_INPUT: GUID = GUID::from_u128(0x860bb310_5d01_11d0_bd3b_00a0c911ce86);
const CLSID_SAMPLE_GRABBER: GUID = GUID::from_u128(0xc1f400a0_3f08_11d3_9f0b_006008039e37);
const CLSID_NULL_RENDERER: GUID = GUID::from_u128(0xc1f400a4_3f08_11d3_9f0b_006008039e37);
const MEDIATYPE_VIDEO: GUID = GUID::from_u128(0x73646976_0000_0010_8000_00aa00389b71);
const MEDIASUBTYPE_RGB32: GUID = GUID::from_u128(0xe436eb7e_524f_11ce_9f53_0020af0ba770);
const MEDIASUBTYPE_YUY2: GUID = GUID::from_u128(0x32595559_0000_0010_8000_00aa00389b71);
const MEDIASUBTYPE_NV12: GUID = GUID::from_u128(0x3231564e_0000_0010_8000_00aa00389b71);
const MEDIASUBTYPE_I420: GUID = GUID::from_u128(0x30323449_0000_0010_8000_00aa00389b71);

/// Pixel layout the grabber delivers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fmt {
    Rgb32,
    Yuy2,
    Nv12,
    I420,
}
const FORMAT_VIDEO_INFO: GUID = GUID::from_u128(0x05589f80_c356_11ce_bf01_00aa0055595a);
/// The grabber has no sample yet.
const VFW_E_WRONG_STATE: i32 = 0x8004_0227_u32 as i32;

/// qedit.h `ISampleGrabber` (not in the Windows metadata any more).
#[interface("6B652FFF-11FE-4fce-92AD-0266B5D7C78F")]
unsafe trait ISampleGrabber: IUnknown {
    fn SetOneShot(&self, oneshot: BOOL) -> HRESULT;
    fn SetMediaType(&self, pmt: *const AM_MEDIA_TYPE) -> HRESULT;
    fn GetConnectedMediaType(&self, pmt: *mut AM_MEDIA_TYPE) -> HRESULT;
    fn SetBufferSamples(&self, buffer: BOOL) -> HRESULT;
    fn GetCurrentBuffer(&self, size: *mut i32, buffer: *mut i32) -> HRESULT;
    fn GetCurrentSample(&self, sample: *mut *mut core::ffi::c_void) -> HRESULT;
    fn SetCallback(&self, cb: *mut core::ffi::c_void, which: i32) -> HRESULT;
}

/// `VIDEOINFOHEADER` (amvideo.h): rects, rates, then BITMAPINFOHEADER.
#[repr(C)]
#[derive(Clone, Copy)]
struct VideoInfoHeader {
    rc_source: [i32; 4],
    rc_target: [i32; 4],
    bit_rate: u32,
    bit_error_rate: u32,
    avg_time_per_frame: i64,
    bi_size: u32,
    bi_width: i32,
    bi_height: i32,
}

fn moniker_by_name(name: &str) -> Option<IMoniker> {
    use windows::Win32::Media::DirectShow::ICreateDevEnum;
    use windows::Win32::System::Com::StructuredStorage::IPropertyBag;
    use windows::Win32::System::Variant::{VARIANT, VariantClear};
    // SAFETY: standard DirectShow enumeration.
    unsafe {
        let de: ICreateDevEnum =
            CoCreateInstance(&CLSID_SYSTEM_DEVICE_ENUM, None, CLSCTX_INPROC_SERVER).ok()?;
        let mut em: Option<IEnumMoniker> = None;
        de.CreateClassEnumerator(&CLSID_VIDEO_INPUT, &mut em, 0)
            .ok()?;
        let em = em?;
        loop {
            let mut m: [Option<IMoniker>; 1] = [None];
            let mut got = 0u32;
            if em.Next(&mut m, Some(&mut got)).0 != 0 || got == 0 {
                return None;
            }
            let m = m[0].take()?;
            let Ok(bag) = m.BindToStorage::<_, _, IPropertyBag>(None, None) else {
                continue;
            };
            let key: Vec<u16> = "FriendlyName\0".encode_utf16().collect();
            let mut v = VARIANT::default();
            let n = if bag.Read(PCWSTR(key.as_ptr()), &mut v, None).is_ok() {
                v.to_string()
            } else {
                String::new()
            };
            let _ = VariantClear(&mut v);
            if n == name {
                return Some(m);
            }
        }
    }
}

/// An open DirectShow camera delivering NV12 at `size()`.
pub struct DsCamera {
    control: IMediaControl,
    grabber: ISampleGrabber,
    _graph: IGraphBuilder,
    src_w: usize,
    src_h: usize,
    bottom_up: bool,
    fmt: Fmt,
    w: u32,
    h: u32,
    fps: u32,
    next: Instant,
    buf: Vec<u8>,
    _com: ComGuard,
}

// SAFETY: created and used on one capture thread (MTA objects).
unsafe impl Send for DsCamera {}

impl Drop for DsCamera {
    fn drop(&mut self) {
        // SAFETY: stops the graph (the device is released with it).
        unsafe {
            let _ = self.control.Stop();
        }
    }
}

impl DsCamera {
    /// Opens the DirectShow camera `name`, scaled to fit `w`x`h`.
    pub fn open(name: &str, w: u32, h: u32, fps: u32) -> Result<DsCamera, String> {
        let com = ComGuard::init_mta();
        let m = moniker_by_name(name).ok_or("no camera")?;
        let e = |c: &str, e: windows::core::Error| format!("{c}: {}", e.message());
        // SAFETY: DirectShow graph building on this thread; media types are freed.
        unsafe {
            let n = |s: &str| {
                s.encode_utf16()
                    .chain(std::iter::once(0))
                    .collect::<Vec<u16>>()
            };
            // Virtual cameras often offer only YUV: try RGB32 (converter
            // inserted by DirectShow), then the YUV layouts we convert
            // ourselves; capture pin first, then any output pin. Each try
            // gets a fresh graph (a failed render leaves filters behind).
            let mut found = None;
            'outer: for (sub, fmt) in [
                (MEDIASUBTYPE_RGB32, Fmt::Rgb32),
                (MEDIASUBTYPE_NV12, Fmt::Nv12),
                (MEDIASUBTYPE_YUY2, Fmt::Yuy2),
                (MEDIASUBTYPE_I420, Fmt::I420),
            ] {
                for cat in [Some(&PIN_CATEGORY_CAPTURE as *const GUID), None] {
                    let src: IBaseFilter = m
                        .BindToObject(None, None)
                        .map_err(|x| e("camera filter", x))?;
                    let graph: IGraphBuilder =
                        CoCreateInstance(&CLSID_FilterGraph, None, CLSCTX_INPROC_SERVER)
                            .map_err(|x| e("graph", x))?;
                    let builder: ICaptureGraphBuilder2 =
                        CoCreateInstance(&CLSID_CaptureGraphBuilder2, None, CLSCTX_INPROC_SERVER)
                            .map_err(|x| e("builder", x))?;
                    builder
                        .SetFiltergraph(&graph)
                        .map_err(|x| e("SetFiltergraph", x))?;
                    graph
                        .AddFilter(&src, PCWSTR(n("camera").as_ptr()))
                        .map_err(|x| e("AddFilter", x))?;
                    let gf: IBaseFilter =
                        CoCreateInstance(&CLSID_SAMPLE_GRABBER, None, CLSCTX_INPROC_SERVER)
                            .map_err(|x| e("sample grabber", x))?;
                    let grabber: ISampleGrabber = gf.cast().map_err(|x| e("ISampleGrabber", x))?;
                    let null: IBaseFilter =
                        CoCreateInstance(&CLSID_NULL_RENDERER, None, CLSCTX_INPROC_SERVER)
                            .map_err(|x| e("null renderer", x))?;
                    let mt = AM_MEDIA_TYPE {
                        majortype: MEDIATYPE_VIDEO,
                        subtype: sub,
                        ..Default::default()
                    };
                    let _ = grabber.SetMediaType(&mt);
                    let _ = grabber.SetBufferSamples(true.into());
                    let _ = graph.AddFilter(&gf, PCWSTR(n("grabber").as_ptr()));
                    let _ = graph.AddFilter(&null, PCWSTR(n("null").as_ptr()));
                    if builder
                        .RenderStream(cat, &MEDIATYPE_VIDEO, &src, &gf, &null)
                        .is_err()
                    {
                        continue;
                    }
                    let mut cmt = AM_MEDIA_TYPE::default();
                    if grabber.GetConnectedMediaType(&mut cmt).is_ok() {
                        found = Some((grabber, fmt, graph, cmt));
                        break 'outer;
                    }
                }
            }
            let (grabber, fmt, graph, mut cmt) =
                found.ok_or("camera format not supported (is the virtual camera started?)")?;
            let (sw, sh, mut up) = if cmt.formattype == FORMAT_VIDEO_INFO
                && cmt.cbFormat as usize >= size_of::<VideoInfoHeader>()
                && !cmt.pbFormat.is_null()
            {
                let vi = std::ptr::read_unaligned(cmt.pbFormat.cast::<VideoInfoHeader>());
                (
                    vi.bi_width.unsigned_abs() as usize,
                    vi.bi_height.unsigned_abs() as usize,
                    vi.bi_height > 0,
                )
            } else {
                (0, 0, true)
            };
            if !cmt.pbFormat.is_null() {
                CoTaskMemFree(Some(cmt.pbFormat as *const _));
            }
            drop(std::mem::ManuallyDrop::take(&mut cmt.pUnk));
            if sw < 2 || sh < 2 {
                return Err("camera format".into());
            }
            if fmt != Fmt::Rgb32 {
                up = false; // YUV is top-down
            }
            let control: IMediaControl = graph.cast().map_err(|x| e("IMediaControl", x))?;
            control.Run().map_err(|x| e("Run", x))?;
            let s = (f64::from(w) / sw as f64)
                .min(f64::from(h) / sh as f64)
                .min(1.0);
            let (ow, oh) = (((sw as f64 * s) as u32) & !1, ((sh as f64 * s) as u32) & !1);
            tracing::info!(
                camera = name,
                sw,
                sh,
                w = ow,
                h = oh,
                "DirectShow camera opened"
            );
            Ok(DsCamera {
                control,
                grabber,
                _graph: graph,
                src_w: sw,
                src_h: sh,
                bottom_up: up,
                fmt,
                w: ow.max(2),
                h: oh.max(2),
                fps: fps.max(1),
                next: Instant::now(),
                buf: vec![0; sw * sh * 4 + 16],
                _com: com,
            })
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.w, self.h)
    }

    /// Latest frame as NV12 (paced at the frame rate).
    pub fn read(&mut self) -> Result<Option<Vec<u8>>, String> {
        std::thread::sleep(self.next.saturating_duration_since(Instant::now()));
        self.next = Instant::now() + Duration::from_millis(u64::from(1000 / self.fps));
        let mut size = self.buf.len() as i32;
        // SAFETY: the grabber copies at most `size` bytes into our buffer.
        let hr = unsafe {
            self.grabber
                .GetCurrentBuffer(&mut size, self.buf.as_mut_ptr().cast())
        };
        if hr.0 == VFW_E_WRONG_STATE {
            return Ok(None);
        }
        hr.ok().map_err(|e| e.message())?;
        let (sw, sh) = (self.src_w, self.src_h);
        let need = match self.fmt {
            Fmt::Rgb32 => sw * sh * 4,
            Fmt::Yuy2 => sw * sh * 2,
            Fmt::Nv12 | Fmt::I420 => sw * sh * 3 / 2,
        };
        if (size as usize) < need {
            return Ok(None);
        }
        let bgra = match self.fmt {
            Fmt::Rgb32 => {
                return Ok(Some(super::camera::bgra_to_nv12(
                    &self.buf,
                    sw,
                    sh,
                    self.bottom_up,
                    self.w as usize,
                    self.h as usize,
                )));
            }
            Fmt::Nv12 => super::camera::nv12_to_bgra(&self.buf, sw, sh, sw, sh, sw, sh).2,
            Fmt::I420 => {
                // Interleave U and V into NV12, then convert.
                let (y, rest) = self.buf.split_at(sw * sh);
                let (u, v) = rest.split_at(sw * sh / 4);
                let mut nv = y.to_vec();
                for i in 0..sw * sh / 4 {
                    nv.push(u[i]);
                    nv.push(v[i]);
                }
                super::camera::nv12_to_bgra(&nv, sw, sh, sw, sh, sw, sh).2
            }
            Fmt::Yuy2 => super::camera::yuy2_to_bgra(&self.buf, sw, sh),
        };
        Ok(Some(super::camera::bgra_to_nv12(
            &bgra,
            sw,
            sh,
            false,
            self.w as usize,
            self.h as usize,
        )))
    }
}
