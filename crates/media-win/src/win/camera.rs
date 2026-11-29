//! Cameras through Media Foundation (calls, 1.11): enumeration and an
//! `IMFSourceReader` with advanced video processing, which decodes MJPEG /
//! YUY2 sources and scales to the requested NV12 size and rate. Windows
//! camera privacy is respected: a blocked app gets "access denied" from the
//! device activation, reported as [`CameraError::Blocked`].

use windows::Win32::Media::MediaFoundation::*;
use windows::core::{Interface, PWSTR};

use super::{ComGuard, Ctx, MediaError, MfGuard, Result};

/// Where a camera sits (hint for the UI).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CamKind {
    /// Part of the PC (laptop camera): same container as the computer.
    BuiltIn,
    /// USB / external.
    External,
    /// Software camera (OBS, Parsec, ...).
    Virtual,
    #[default]
    Unknown,
}

/// One video capture device.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CameraInfo {
    pub name: String,
    /// Symbolic link (stable id for the config); DirectShow-only devices:
    /// their device path or name.
    pub id: String,
    pub kind: CamKind,
    /// Can be opened (Media Foundation, or DirectShow for `dshow`).
    pub usable: bool,
    /// DirectShow-only (e.g. OBS Virtual Camera on Windows 10): opened by name.
    pub dshow: bool,
}

/// Windows camera privacy for desktop apps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Privacy {
    Allowed,
    /// Settings > Privacy > Camera: "Camera access for this device" off.
    DeviceOff,
    /// "Allow apps to access your camera" off.
    UserDenied,
    /// "Allow desktop apps to access your camera" off.
    DesktopAppsDenied,
    /// Group policy LetAppsAccessCamera = Force Deny.
    Policy,
}

/// Why a camera could not be opened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CameraError {
    /// No camera at all.
    None,
    /// Windows Settings > Privacy > Camera blocks desktop apps.
    Blocked,
    /// Used by another app (or the driver could not start streaming).
    Busy,
    /// In use by another app or another failure.
    Other(String),
}

const E_ACCESSDENIED: i32 = 0x8007_0005_u32 as i32;

fn attr_string(a: &IMFActivate, key: &windows::core::GUID) -> String {
    let mut p = PWSTR::null();
    let mut n = 0u32;
    // SAFETY: GetAllocatedString allocates with CoTaskMemAlloc; freed below.
    unsafe {
        if a.GetAllocatedString(key, &mut p, &mut n).is_err() || p.is_null() {
            return String::new();
        }
        let s = p.to_string().unwrap_or_default();
        windows::Win32::System::Com::CoTaskMemFree(Some(p.0 as *const _));
        s
    }
}

fn activates() -> Result<Vec<IMFActivate>> {
    // SAFETY: MF enumeration; the returned array is freed with CoTaskMemFree.
    unsafe {
        let mut attrs = None;
        MFCreateAttributes(&mut attrs, 1).ctx("MFCreateAttributes")?;
        let attrs = attrs.ok_or_else(|| MediaError::msg("camera", "no attributes"))?;
        attrs
            .SetGUID(
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE,
                &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID,
            )
            .ctx("SetGUID(VIDCAP)")?;
        let mut arr: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut n = 0u32;
        MFEnumDeviceSources(&attrs, &mut arr, &mut n).ctx("MFEnumDeviceSources")?;
        let mut v = Vec::new();
        for i in 0..n as usize {
            if let Some(a) = (*arr.add(i)).take() {
                v.push(a);
            }
        }
        if !arr.is_null() {
            windows::Win32::System::Com::CoTaskMemFree(Some(arr as *const _));
        }
        Ok(v)
    }
}

/// The "internal" container of devices that are part of the computer.
const INTERNAL_CONTAINER: u128 = 0x00000000_0000_0000_ffff_ffffffffffff;

/// Built-in / external / virtual from the device's container and bus.
fn kind_of(symlink: &str) -> CamKind {
    let low = symlink.to_ascii_lowercase();
    if low.starts_with("\\\\?\\root#") || low.starts_with("\\\\?\\swd#") || low.contains("vcam") {
        return CamKind::Virtual;
    }
    use windows::Win32::Devices::DeviceAndDriverInstallation::*;
    use windows::Win32::Devices::Properties::*;
    let wide: Vec<u16> = symlink.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: CfgMgr32 property reads into local buffers of the given size.
    unsafe {
        let mut buf = [0u16; 512];
        let mut size = (buf.len() * 2) as u32;
        let mut ty = DEVPROPTYPE(0);
        if CM_Get_Device_Interface_PropertyW(
            windows::core::PCWSTR(wide.as_ptr()),
            &DEVPKEY_Device_InstanceId,
            &mut ty,
            Some(buf.as_mut_ptr().cast()),
            &mut size,
            0,
        ) != CR_SUCCESS
        {
            return if low.contains("usb#") {
                CamKind::External
            } else {
                CamKind::Unknown
            };
        }
        let mut node = 0u32;
        if CM_Locate_DevNodeW(
            &mut node,
            windows::core::PCWSTR(buf.as_ptr()),
            CM_LOCATE_DEVNODE_NORMAL,
        ) != CR_SUCCESS
        {
            return CamKind::Unknown;
        }
        let mut g = windows::core::GUID::zeroed();
        let mut size = size_of::<windows::core::GUID>() as u32;
        if CM_Get_DevNode_PropertyW(
            node,
            &DEVPKEY_Device_ContainerId,
            &mut ty,
            Some((&raw mut g).cast()),
            &mut size,
            0,
        ) != CR_SUCCESS
        {
            return CamKind::Unknown;
        }
        if g.to_u128() == INTERNAL_CONTAINER {
            CamKind::BuiltIn
        } else {
            CamKind::External
        }
    }
}

/// DirectShow video input devices: (name, device path or "").
fn dshow_devices() -> Vec<(String, String)> {
    use windows::Win32::Media::DirectShow::ICreateDevEnum;
    use windows::Win32::System::Com::StructuredStorage::IPropertyBag;
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, CoCreateInstance, IEnumMoniker, IMoniker,
    };
    use windows::Win32::System::Variant::{VARIANT, VariantClear};
    const CLSID_SYSTEM_DEVICE_ENUM: windows::core::GUID =
        windows::core::GUID::from_u128(0x62be5d10_60eb_11d0_bd3b_00a0c911ce86);
    const CLSID_VIDEO_INPUT: windows::core::GUID =
        windows::core::GUID::from_u128(0x860bb310_5d01_11d0_bd3b_00a0c911ce86);
    let mut out = Vec::new();
    // SAFETY: standard DirectShow enumeration; VARIANTs are cleared.
    unsafe {
        let Ok(de) = CoCreateInstance::<_, ICreateDevEnum>(
            &CLSID_SYSTEM_DEVICE_ENUM,
            None,
            CLSCTX_INPROC_SERVER,
        ) else {
            return out;
        };
        let mut em: Option<IEnumMoniker> = None;
        if de
            .CreateClassEnumerator(&CLSID_VIDEO_INPUT, &mut em, 0)
            .is_err()
        {
            return out;
        }
        let Some(em) = em else { return out };
        loop {
            let mut m: [Option<IMoniker>; 1] = [None];
            let mut got = 0u32;
            if em.Next(&mut m, Some(&mut got)).0 != 0 || got == 0 {
                break;
            }
            let Some(m) = m[0].take() else { break };
            let Ok(bag) = m.BindToStorage::<_, _, IPropertyBag>(None, None) else {
                continue;
            };
            let read = |key: &str| {
                let w: Vec<u16> = key.encode_utf16().chain(std::iter::once(0)).collect();
                let mut v = VARIANT::default();
                let s = if bag
                    .Read(windows::core::PCWSTR(w.as_ptr()), &mut v, None)
                    .is_ok()
                {
                    v.to_string()
                } else {
                    String::new()
                };
                let _ = VariantClear(&mut v);
                s
            };
            let name = read("FriendlyName");
            if !name.is_empty() {
                out.push((name, read("DevicePath")));
            }
        }
    }
    out
}

/// Cameras of this PC: Media Foundation first, DirectShow-only devices
/// (some virtual cameras) added as not usable.
pub fn cameras() -> Vec<CameraInfo> {
    let _com = ComGuard::init_mta();
    let mut v: Vec<CameraInfo> = match MfGuard::start() {
        Ok(_mf) => activates()
            .unwrap_or_default()
            .iter()
            .map(|a| {
                let id = attr_string(a, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK);
                CameraInfo {
                    name: attr_string(a, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME),
                    kind: kind_of(&id),
                    id,
                    usable: true,
                    dshow: false,
                }
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    for (name, path) in dshow_devices() {
        let same = |c: &CameraInfo| {
            c.name == name || (!path.is_empty() && c.id.eq_ignore_ascii_case(&path))
        };
        if !v.iter().any(same) {
            v.push(CameraInfo {
                kind: if path.is_empty() {
                    CamKind::Virtual
                } else {
                    kind_of(&path)
                },
                id: if path.is_empty() { name.clone() } else { path },
                name,
                usable: true,
                dshow: true,
            });
        }
    }
    v
}

/// Reads one REG_SZ value ("" when missing).
fn reg_sz(root: windows::Win32::System::Registry::HKEY, path: &str, name: &str) -> String {
    use windows::Win32::System::Registry::{RRF_RT_REG_SZ, RegGetValueW};
    let p: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let n: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut buf = [0u16; 64];
    let mut size = (buf.len() * 2) as u32;
    // SAFETY: bounded read into a local buffer.
    let ok = unsafe {
        RegGetValueW(
            root,
            windows::core::PCWSTR(p.as_ptr()),
            windows::core::PCWSTR(n.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
    }
    .is_ok();
    if !ok {
        return String::new();
    }
    let end = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn reg_dword(root: windows::Win32::System::Registry::HKEY, path: &str, name: &str) -> Option<u32> {
    use windows::Win32::System::Registry::{RRF_RT_REG_DWORD, RegGetValueW};
    let p: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
    let n: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let mut v = 0u32;
    let mut size = 4u32;
    // SAFETY: bounded read into a local u32.
    unsafe {
        RegGetValueW(
            root,
            windows::core::PCWSTR(p.as_ptr()),
            windows::core::PCWSTR(n.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut v).cast()),
            Some(&mut size),
        )
    }
    .is_ok()
    .then_some(v)
}

/// Camera privacy as configured (consent store and policy).
pub fn camera_privacy() -> Privacy {
    use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
    const STORE: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\CapabilityAccessManager\\ConsentStore\\webcam";
    if reg_dword(
        HKEY_LOCAL_MACHINE,
        "Software\\Policies\\Microsoft\\Windows\\AppPrivacy",
        "LetAppsAccessCamera",
    ) == Some(2)
    {
        return Privacy::Policy;
    }
    let deny = |root, path: &str| reg_sz(root, path, "Value").eq_ignore_ascii_case("Deny");
    if deny(HKEY_LOCAL_MACHINE, STORE) {
        Privacy::DeviceOff
    } else if deny(HKEY_CURRENT_USER, STORE) {
        Privacy::UserDenied
    } else if deny(HKEY_CURRENT_USER, &format!("{STORE}\\NonPackaged")) {
        Privacy::DesktopAppsDenied
    } else {
        Privacy::Allowed
    }
}

/// HRESULTs meaning "in use by another app / cannot start streaming".
pub fn is_busy(hr: i32) -> bool {
    matches!(
        hr as u32,
        0xC00D_3704 // MF_E_HW_MFT_FAILED_START_STREAMING
            | 0xC00D_3EA2 // MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED
            | 0xC00D_3EA3 // MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED
            | 0x8007_0020 // ERROR_SHARING_VIOLATION
            | 0x8007_00AA // ERROR_BUSY
    )
}

fn open_error(e: &windows::core::Error) -> CameraError {
    let hr = e.code().0;
    if hr == E_ACCESSDENIED {
        CameraError::Blocked
    } else if is_busy(hr) {
        CameraError::Busy
    } else {
        CameraError::Other(e.message())
    }
}

/// An open camera delivering NV12 frames of `size()`.
pub struct Camera {
    reader: IMFSourceReader,
    source: IMFMediaSource,
    w: u32,
    h: u32,
    pub name: String,
    _mf: MfGuard,
    _com: ComGuard,
}

// SAFETY: created and used on the camera thread only (MTA objects).
unsafe impl Send for Camera {}

impl Drop for Camera {
    fn drop(&mut self) {
        // SAFETY: releases the device (the camera light goes off).
        unsafe {
            let _ = self.source.Shutdown();
        }
    }
}

fn frame_size(t: &IMFMediaType) -> (u32, u32) {
    // SAFETY: plain attribute read.
    let v = unsafe { t.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
    ((v >> 32) as u32, v as u32)
}

impl Camera {
    /// Opens `id` ("" = the first camera) asking for `w`x`h` NV12 at `fps`;
    /// falls back to the camera's own size when it cannot be scaled.
    pub fn open(id: &str, w: u32, h: u32, fps: u32) -> std::result::Result<Camera, CameraError> {
        let com = ComGuard::init_mta();
        let mf = MfGuard::start().map_err(|e| CameraError::Other(e.to_string()))?;
        let list = activates().map_err(|e| CameraError::Other(e.to_string()))?;
        let pick = list
            .iter()
            .find(|a| {
                !id.is_empty()
                    && attr_string(a, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK)
                        == id
            })
            .or_else(|| list.first())
            .ok_or(CameraError::None)?;
        let name = attr_string(pick, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME);
        // SAFETY: MF object creation and configuration on this thread.
        unsafe {
            let source: IMFMediaSource = pick.ActivateObject().map_err(|e| open_error(&e))?;
            let mut attrs = None;
            MFCreateAttributes(&mut attrs, 2).map_err(|e| CameraError::Other(e.message()))?;
            let attrs = attrs.ok_or_else(|| CameraError::Other("attributes".into()))?;
            let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1);
            let _ = attrs.SetUINT32(&MF_READWRITE_DISABLE_CONVERTERS, 0);
            let reader =
                MFCreateSourceReaderFromMediaSource(&source, &attrs).map_err(|e| open_error(&e))?;
            let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let mt = MFCreateMediaType().map_err(|e| CameraError::Other(e.message()))?;
            let _ = mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
            let _ = mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12);
            let _ = mt.SetUINT64(&MF_MT_FRAME_SIZE, (u64::from(w) << 32) | u64::from(h));
            let _ = mt.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(fps.max(1)) << 32) | 1);
            if reader.SetCurrentMediaType(stream, None, &mt).is_err() {
                // Native size, NV12 only.
                let mt = MFCreateMediaType().map_err(|e| CameraError::Other(e.message()))?;
                let _ = mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
                let _ = mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12);
                reader
                    .SetCurrentMediaType(stream, None, &mt)
                    .map_err(|e| CameraError::Other(format!("camera format: {}", e.message())))?;
            }
            let cur = reader
                .GetCurrentMediaType(stream)
                .map_err(|e| CameraError::Other(e.message()))?;
            let (cw, ch) = frame_size(&cur);
            if cw == 0 || ch == 0 {
                return Err(CameraError::Other("camera size".into()));
            }
            tracing::info!(camera = %name, w = cw, h = ch, "camera opened");
            Ok(Camera {
                reader,
                source,
                w: cw,
                h: ch,
                name,
                _mf: mf,
                _com: com,
            })
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.w, self.h)
    }

    /// Next frame (blocking until the camera delivers): contiguous NV12
    /// `w*h*3/2` bytes. None = a gap (stream tick) without a picture.
    pub fn read(&mut self) -> Result<Option<Vec<u8>>> {
        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let mut flags = 0u32;
        let mut sample = None;
        // SAFETY: synchronous ReadSample; buffers are locked/unlocked in pairs.
        unsafe {
            self.reader
                .ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample))
                .ctx("ReadSample")?;
            if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
                return Err(MediaError::msg("camera", "stream ended"));
            }
            if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0
                && let Ok(t) = self.reader.GetCurrentMediaType(stream)
            {
                (self.w, self.h) = frame_size(&t);
            }
            let Some(s) = sample else { return Ok(None) };
            let b = s
                .ConvertToContiguousBuffer()
                .ctx("ConvertToContiguousBuffer")?;
            let (w, h) = (self.w as usize, self.h as usize);
            let want = w * h * 3 / 2;
            let mut out = Vec::with_capacity(want);
            if let Ok(b2) = b.cast::<IMF2DBuffer>() {
                let mut scan0 = std::ptr::null_mut();
                let mut pitch = 0i32;
                b2.Lock2D(&mut scan0, &mut pitch).ctx("Lock2D")?;
                let pitch = pitch.unsigned_abs() as usize;
                for row in 0..h {
                    out.extend_from_slice(std::slice::from_raw_parts(scan0.add(row * pitch), w));
                }
                let uv = scan0.add(pitch * h);
                for row in 0..h / 2 {
                    out.extend_from_slice(std::slice::from_raw_parts(uv.add(row * pitch), w));
                }
                let _ = b2.Unlock2D();
            } else {
                let mut p = std::ptr::null_mut();
                let mut len = 0u32;
                b.Lock(&mut p, None, Some(&mut len)).ctx("Lock")?;
                out.extend_from_slice(std::slice::from_raw_parts(p, (len as usize).min(want)));
                let _ = b.Unlock();
            }
            out.resize(want, 128);
            Ok(Some(out))
        }
    }
}

/// NV12 to BGRA scaled to fit inside `max_w`x`max_h` (nearest neighbour,
/// BT.601 limited range): previews and call tiles. `stride`x`rows` is the
/// buffer (decoders pad to 16), `w`x`h` the visible picture.
pub fn nv12_to_bgra(
    nv12: &[u8],
    stride: usize,
    rows: usize,
    w: usize,
    h: usize,
    max_w: usize,
    max_h: usize,
) -> (usize, usize, Vec<u8>) {
    let (w, h) = (w.min(stride), h.min(rows));
    if w < 2 || h < 2 || nv12.len() < stride * rows * 3 / 2 {
        return (0, 0, Vec::new());
    }
    let scale = (max_w as f64 / w as f64)
        .min(max_h as f64 / h as f64)
        .min(1.0);
    let (ow, oh) = (
        ((w as f64 * scale) as usize).max(2),
        ((h as f64 * scale) as usize).max(2),
    );
    let mut out = vec![0u8; ow * oh * 4];
    let uv = &nv12[stride * rows..];
    for y in 0..oh {
        let sy = y * h / oh;
        let row = &nv12[sy * stride..sy * stride + w];
        let crow = &uv[(sy / 2) * stride..(sy / 2) * stride + w];
        for x in 0..ow {
            let sx = x * w / ow;
            let yv = i32::from(row[sx]) - 16;
            let cx = (sx & !1).min(w.saturating_sub(2));
            let (u, v) = (i32::from(crow[cx]) - 128, i32::from(crow[cx + 1]) - 128);
            let c = 298 * yv;
            let r = (c + 409 * v + 128) >> 8;
            let g = (c - 100 * u - 208 * v + 128) >> 8;
            let b = (c + 516 * u + 128) >> 8;
            let o = (y * ow + x) * 4;
            out[o] = b.clamp(0, 255) as u8;
            out[o + 1] = g.clamp(0, 255) as u8;
            out[o + 2] = r.clamp(0, 255) as u8;
            out[o + 3] = 255;
        }
    }
    (ow, oh, out)
}
/// YUY2 (packed 4:2:2) to BGRA, same size.
pub fn yuy2_to_bgra(src: &[u8], w: usize, h: usize) -> Vec<u8> {
    let mut out = vec![0u8; w * h * 4];
    for i in 0..(w * h / 2).min(src.len() / 4) {
        let (y0, u, y1, v) = (src[i * 4], src[i * 4 + 1], src[i * 4 + 2], src[i * 4 + 3]);
        for (k, y) in [y0, y1].into_iter().enumerate() {
            let c = 298 * (i32::from(y) - 16);
            let (d, e) = (i32::from(u) - 128, i32::from(v) - 128);
            let o = (i * 2 + k) * 4;
            out[o] = ((c + 516 * d + 128) >> 8).clamp(0, 255) as u8;
            out[o + 1] = ((c - 100 * d - 208 * e + 128) >> 8).clamp(0, 255) as u8;
            out[o + 2] = ((c + 409 * e + 128) >> 8).clamp(0, 255) as u8;
            out[o + 3] = 255;
        }
    }
    out
}
/// BGRA (`sw`x`sh`, optionally bottom-up) to NV12 `dw`x`dh` (nearest
/// neighbour, BT.601 limited range): DirectShow cameras, window capture.
pub fn bgra_to_nv12(
    src: &[u8],
    sw: usize,
    sh: usize,
    bottom_up: bool,
    dw: usize,
    dh: usize,
) -> Vec<u8> {
    let (dw, dh) = (dw & !1, dh & !1);
    let mut out = vec![0u8; dw * dh * 3 / 2];
    if sw == 0 || sh == 0 || src.len() < sw * sh * 4 || dw == 0 || dh == 0 {
        return out;
    }
    let px = |x: usize, y: usize| {
        let sy = if bottom_up { sh - 1 - y } else { y };
        let o = (sy * sw + x) * 4;
        (
            i32::from(src[o + 2]),
            i32::from(src[o + 1]),
            i32::from(src[o]),
        )
    };
    for y in 0..dh {
        let sy = y * sh / dh;
        for x in 0..dw {
            let (r, g, b) = px(x * sw / dw, sy);
            out[y * dw + x] = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(0, 255) as u8;
        }
    }
    let uv = dw * dh;
    for y in 0..dh / 2 {
        let sy = (y * 2) * sh / dh;
        for x in 0..dw / 2 {
            let (r, g, b) = px((x * 2) * sw / dw, sy);
            let o = uv + y * dw + x * 2;
            out[o] = (((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
            out[o + 1] = (((112 * r - 94 * g - 18 * b + 128) >> 8) + 128).clamp(0, 255) as u8;
        }
    }
    out
}
#[cfg(test)]
mod tests {
    #[test]
    fn nv12_converts_and_scales() {
        // 4x2 grey-ish frame: Y=126 (mid), U=V=128 (no colour).
        let mut f = vec![126u8; 4 * 2];
        f.extend_from_slice(&[128; 4]);
        let (w, h, px) = super::nv12_to_bgra(&f, 4, 2, 4, 2, 2, 2);
        assert_eq!((w, h), (2, 2));
        assert_eq!(px.len(), 16);
        assert!(
            px.chunks(4).all(|p| p[0] == p[1]
                && p[1] == p[2]
                && p[3] == 255
                && (120..=130).contains(&p[0]))
        );
        assert_eq!(super::nv12_to_bgra(&f[..5], 4, 2, 4, 2, 2, 2).0, 0);
        // Padded buffer (4x4 rows, 4x2 visible).
        let mut p = vec![126u8; 16];
        p.extend_from_slice(&[128; 8]);
        assert_eq!(super::nv12_to_bgra(&p, 4, 4, 4, 2, 8, 8).1, 2);
        // BGRA -> NV12 -> BGRA keeps a grey (bottom-up source flips).
        let grey = [128u8, 128, 128, 255].repeat(16);
        let nv = super::bgra_to_nv12(&grey, 4, 4, true, 4, 4);
        assert_eq!(nv.len(), 24);
        let (_, _, back) = super::nv12_to_bgra(&nv, 4, 4, 4, 4, 4, 4);
        assert!(
            back.chunks(4)
                .all(|p| (120..=136).contains(&p[0]) && p[0] == p[1])
        );
    }
}
