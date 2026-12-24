//! Screen capture (ARCHITECTURE §3.1/§3.2, ROADMAP M1):
//!
//! * DXGI Desktop Duplication: blocking `AcquireNextFrame` (idle ~ 0 CPU),
//!   dirty + move rects, pointer position/shape as separate metadata (cursor
//!   movement never produces an image frame), `DXGI_ERROR_ACCESS_LOST`
//!   recovery (desktop switch, mode change, UAC/secure desktop);
//! * GDI `BitBlt` fallback with its own 64x64 tile diff, for systems where
//!   Desktop Duplication is unavailable (some hybrid GPUs, RDP sessions).
//!
//! Both paths leave the latest desktop image in a BGRA D3D11 texture so the
//! rest of the pipeline is identical.

use std::time::{Duration, Instant};

use windows::Win32::Foundation::{POINT, RECT};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED,
    DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_INVALID_CALL, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT, DXGI_OUTDUPL_POINTER_SHAPE_INFO,
    IDXGIAdapter1, IDXGIOutput, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY,
    SelectObject,
};
use windows::core::Interface;

use super::d3d::{self, Gpu};
use super::{Ctx, MediaError, Result};
use crate::tile::{Rect, TILE};

/// Which capture backend is in use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureKind {
    Dxgi,
    Gdi,
}

impl CaptureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            CaptureKind::Dxgi => "dxgi",
            CaptureKind::Gdi => "gdi",
        }
    }
}

/// A monitor as seen by DXGI.
#[derive(Debug, Clone)]
pub struct OutputInfo {
    pub index: usize,
    pub adapter_index: u32,
    pub adapter_name: String,
    pub device_name: String,
    pub rect: RECT,
    pub attached: bool,
}

/// What `acquire` observed.
#[derive(Debug, Clone, PartialEq)]
pub enum CaptureEvent {
    /// Nothing changed within the timeout.
    Timeout,
    /// Only the mouse pointer moved or changed shape: no image to encode.
    PointerOnly,
    /// The desktop image changed; `dirty` are the changed regions (dirty +
    /// move destination rects), `coalesced` if the OS merged them.
    Frame { dirty: Vec<Rect>, moves: u32 },
    /// Access was lost (desktop switch, mode change); capture will be re-created.
    Lost,
    /// The output resolution changed: downstream must be re-initialised.
    Resized { width: u32, height: u32 },
}

/// Pointer metadata, sent separately from the image (ARCHITECTURE §3.2 p.2).
#[derive(Debug, Clone, Copy, Default)]
pub struct PointerState {
    pub x: i32,
    pub y: i32,
    pub visible: bool,
    pub shape_id: u64,
    pub shape_width: u32,
    pub shape_height: u32,
    pub position_updates: u64,
}

struct DxgiState {
    output: IDXGIOutput1,
    dupl: Option<IDXGIOutputDuplication>,
    dirty_buf: Vec<RECT>,
    move_buf: Vec<DXGI_OUTDUPL_MOVE_RECT>,
    shape_buf: Vec<u8>,
}

struct GdiState {
    origin: POINT,
    screen_dc: HDC,
    mem_dc: HDC,
    bitmap: HBITMAP,
    old: HGDIOBJ,
    bits: *mut u8,
    prev: Vec<u8>,
    interval: Duration,
    next_grab: Instant,
}

impl Drop for GdiState {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.mem_dc, self.old);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.mem_dc);
            ReleaseDC(None, self.screen_dc);
        }
    }
}

enum Backend {
    Dxgi(Box<DxgiState>),
    Gdi(Box<GdiState>),
}

/// Screen capture of one output into a BGRA texture.
pub struct Capture {
    pub gpu: Gpu,
    pub width: u32,
    pub height: u32,
    pub output: OutputInfo,
    backend: Backend,
    frame: ID3D11Texture2D,
    pub pointer: PointerState,
}

fn wide_to_string(w: &[u16]) -> String {
    let len = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..len])
}

/// True inside an RDP (Remote Desktop) session, where Desktop Duplication delivers nothing.
pub fn is_remote_session() -> bool {
    unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
            windows::Win32::UI::WindowsAndMessaging::SM_REMOTESESSION,
        ) != 0
    }
}

/// Windows session of this process (0 = services: no interactive desktop).
pub fn session_id() -> u32 {
    let mut s = 0u32;
    unsafe {
        let _ = windows::Win32::System::RemoteDesktop::ProcessIdToSessionId(
            windows::Win32::System::Threading::GetCurrentProcessId(),
            &mut s,
        );
    }
    s
}

/// Service helper (SYSTEM in the console session): capture and input follow
/// the input desktop (Default <-> Winlogon / UAC secure desktop) instead of
/// reporting it as not capturable.
static FOLLOW_INPUT_DESKTOP: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub fn set_follow_input_desktop(on: bool) {
    FOLLOW_INPUT_DESKTOP.store(on, std::sync::atomic::Ordering::Relaxed);
}

thread_local! {
    /// (desktop handle, name) this thread is attached to.
    static THREAD_DESKTOP: std::cell::RefCell<Option<(isize, String)>> =
        const { std::cell::RefCell::new(None) };
}

/// Name of the current input desktop ("Default", "Winlogon", ...), if it can be opened.
pub fn input_desktop_name() -> Option<String> {
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, OpenInputDesktop,
    };
    let h =
        unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) }.ok()?;
    let n = desktop_name(h);
    unsafe {
        let _ = CloseDesktop(h);
    }
    n
}

fn desktop_name(h: windows::Win32::System::StationsAndDesktops::HDESK) -> Option<String> {
    use windows::Win32::System::StationsAndDesktops::{GetUserObjectInformationW, UOI_NAME};
    let mut buf = [0u16; 128];
    let mut need = 0u32;
    unsafe {
        GetUserObjectInformationW(
            windows::Win32::Foundation::HANDLE(h.0),
            UOI_NAME,
            Some(buf.as_mut_ptr().cast()),
            (buf.len() * 2) as u32,
            Some(&mut need),
        )
    }
    .ok()?;
    Some(wide_to_string(&buf))
}

/// Attaches the calling thread to the current input desktop when it changed
/// (needs SYSTEM for Winlogon; fails on threads that own windows). True when
/// the thread is on the input desktop afterwards.
pub fn attach_input_desktop() -> bool {
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS, HDESK, OpenInputDesktop,
        SetThreadDesktop,
    };
    // GENERIC_ALL: read the screen and inject input on that desktop.
    let Ok(h) = (unsafe {
        OpenInputDesktop(
            DESKTOP_CONTROL_FLAGS(0),
            false,
            DESKTOP_ACCESS_FLAGS(0x1000_0000),
        )
    }) else {
        return false;
    };
    let name = desktop_name(h).unwrap_or_default();
    THREAD_DESKTOP.with(|cur| {
        let mut cur = cur.borrow_mut();
        if cur.as_ref().is_some_and(|(_, n)| *n == name) {
            unsafe {
                let _ = CloseDesktop(h);
            }
            return true;
        }
        if unsafe { SetThreadDesktop(h) }.is_err() {
            tracing::warn!(desktop = name, "SetThreadDesktop failed");
            unsafe {
                let _ = CloseDesktop(h);
            }
            return false;
        }
        tracing::info!(desktop = name, "attached to the input desktop");
        if let Some((old, _)) = cur.replace((h.0 as isize, name)) {
            unsafe {
                let _ = CloseDesktop(HDESK(old as *mut _));
            }
        }
        true
    })
}

/// False while the input desktop is not accessible to this process (secure
/// desktop: lock screen, Ctrl+Alt+Del screen, UAC prompt).
pub fn input_desktop_accessible() -> bool {
    if FOLLOW_INPUT_DESKTOP.load(std::sync::atomic::Ordering::Relaxed) {
        return attach_input_desktop();
    }
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, OpenInputDesktop,
    };
    match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) } {
        Ok(h) => {
            unsafe {
                let _ = CloseDesktop(h);
            }
            true
        }
        Err(_) => false,
    }
}

/// All outputs (monitors) across all adapters, in a stable order.
pub fn outputs() -> Result<Vec<(OutputInfo, IDXGIAdapter1, IDXGIOutput)>> {
    let mut out = Vec::new();
    for (adapter, info) in d3d::adapters()? {
        let mut j = 0;
        while let Ok(o) = unsafe { adapter.EnumOutputs(j) } {
            let desc = unsafe { o.GetDesc() }.ctx("IDXGIOutput::GetDesc")?;
            out.push((
                OutputInfo {
                    index: out.len(),
                    adapter_index: info.index,
                    adapter_name: info.name.clone(),
                    device_name: wide_to_string(&desc.DeviceName),
                    rect: desc.DesktopCoordinates,
                    attached: desc.AttachedToDesktop.as_bool(),
                },
                adapter.clone(),
                o,
            ));
            j += 1;
        }
    }
    Ok(out)
}

fn bgra_texture(gpu: &Gpu, w: u32, h: u32) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut tex = None;
    unsafe { gpu.device.CreateTexture2D(&desc, None, Some(&mut tex)) }
        .ctx("CreateTexture2D(capture BGRA)")?;
    tex.ok_or_else(|| MediaError::msg("CreateTexture2D", "null texture"))
}

fn rect_from(r: &RECT) -> Option<Rect> {
    if r.right <= r.left || r.bottom <= r.top || r.left < 0 || r.top < 0 {
        return None;
    }
    Some(Rect {
        x: r.left as u32,
        y: r.top as u32,
        w: (r.right - r.left) as u32,
        h: (r.bottom - r.top) as u32,
    })
}

impl Capture {
    /// Lets go of the output: Windows gives a process one duplication per output
    /// only, so a new capture of it fails while the old one is held.
    pub fn release(&mut self) {
        if let Backend::Dxgi(st) = &mut self.backend {
            st.dupl = None;
        }
    }

    /// Opens output `index`. `kind = None` tries DXGI first, then GDI.
    pub fn open(index: usize, kind: Option<CaptureKind>, gdi_fps: u32) -> Result<Capture> {
        let mut list = outputs()?;
        if list.is_empty() {
            return Err(MediaError::msg("capture", "no display outputs found"));
        }
        if index >= list.len() {
            return Err(MediaError::msg(
                "capture",
                format!("output {index} does not exist ({} outputs)", list.len()),
            ));
        }
        let (info, adapter, output) = list.swap_remove(index);
        let gpu = d3d::create_device(Some((&adapter, info.adapter_index)))?;
        if kind != Some(CaptureKind::Gdi) {
            match Self::open_dxgi(&gpu, &info, &output) {
                Ok(c) => return Ok(c),
                Err(e) if kind == Some(CaptureKind::Dxgi) => return Err(e),
                Err(e) => {
                    tracing::warn!(error = %e, "Desktop Duplication unavailable, using GDI fallback")
                }
            }
        }
        Self::open_gdi(gpu, info, gdi_fps)
    }

    fn open_dxgi(gpu: &Gpu, info: &OutputInfo, output: &IDXGIOutput) -> Result<Capture> {
        let output1: IDXGIOutput1 = output.cast().ctx("IDXGIOutput1")?;
        let dupl = unsafe { output1.DuplicateOutput(&gpu.device) }.ctx("DuplicateOutput")?;
        let desc = unsafe { dupl.GetDesc() };
        if desc.Rotation != DXGI_MODE_ROTATION_IDENTITY
            && desc.Rotation != DXGI_MODE_ROTATION_UNSPECIFIED
        {
            // Desktop Duplication hands out the panel's image, not the turned
            // desktop: GDI captures what the user sees.
            return Err(MediaError::msg("Desktop Duplication", "rotated display"));
        }
        let (w, h) = (desc.ModeDesc.Width, desc.ModeDesc.Height);
        let frame = bgra_texture(gpu, w, h)?;
        tracing::info!(
            output = %info.device_name, adapter = %gpu.info.name, width = w, height = h,
            "capture: DXGI Desktop Duplication"
        );
        Ok(Capture {
            gpu: gpu.clone(),
            width: w,
            height: h,
            output: info.clone(),
            backend: Backend::Dxgi(Box::new(DxgiState {
                output: output1,
                dupl: Some(dupl),
                dirty_buf: Vec::new(),
                move_buf: Vec::new(),
                shape_buf: Vec::new(),
            })),
            frame,
            pointer: PointerState::default(),
        })
    }

    fn open_gdi(gpu: Gpu, info: OutputInfo, fps: u32) -> Result<Capture> {
        let r = info.rect;
        let (w, h) = ((r.right - r.left) as u32, (r.bottom - r.top) as u32);
        if w == 0 || h == 0 {
            return Err(MediaError::msg("GDI capture", "output has zero size"));
        }
        unsafe {
            let screen_dc = GetDC(None);
            let mem_dc = CreateCompatibleDC(Some(screen_dc));
            let bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    biHeight: -(h as i32), // top-down
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bitmap =
                match CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
                    Ok(b) => b,
                    Err(e) => {
                        let _ = DeleteDC(mem_dc);
                        ReleaseDC(None, screen_dc);
                        return Err(e).ctx("CreateDIBSection");
                    }
                };
            let old = SelectObject(mem_dc, bitmap.into());
            let frame = bgra_texture(&gpu, w, h)?;
            tracing::info!(output = %info.device_name, width = w, height = h, "capture: GDI BitBlt fallback");
            Ok(Capture {
                gpu,
                width: w,
                height: h,
                output: info.clone(),
                backend: Backend::Gdi(Box::new(GdiState {
                    origin: POINT {
                        x: r.left,
                        y: r.top,
                    },
                    screen_dc,
                    mem_dc,
                    bitmap,
                    old,
                    bits: bits.cast(),
                    prev: Vec::new(),
                    interval: Duration::from_millis(u64::from(1000 / fps.clamp(1, 120))),
                    next_grab: Instant::now(),
                })),
                frame,
                pointer: PointerState::default(),
            })
        }
    }

    pub fn kind(&self) -> CaptureKind {
        match self.backend {
            Backend::Dxgi(_) => CaptureKind::Dxgi,
            Backend::Gdi(_) => CaptureKind::Gdi,
        }
    }

    /// The latest captured desktop image (BGRA, `width` x `height`).
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.frame
    }

    /// Waits up to `timeout` for a change.
    pub fn acquire(&mut self, timeout: Duration) -> Result<CaptureEvent> {
        let timeout_ms = timeout.as_millis().min(u128::from(u32::MAX)) as u32;
        match &mut self.backend {
            Backend::Dxgi(_) => self.acquire_dxgi(timeout_ms),
            Backend::Gdi(_) => self.acquire_gdi(timeout),
        }
    }

    fn acquire_dxgi(&mut self, timeout_ms: u32) -> Result<CaptureEvent> {
        let Backend::Dxgi(st) = &mut self.backend else {
            unreachable!()
        };
        let dupl = match &st.dupl {
            Some(d) => d.clone(),
            None => {
                // Re-create after ACCESS_LOST; fails while e.g. the secure desktop is active.
                match unsafe { st.output.DuplicateOutput(&self.gpu.device) } {
                    Ok(d) => {
                        let desc = unsafe { d.GetDesc() };
                        st.dupl = Some(d.clone());
                        let (w, h) = (desc.ModeDesc.Width, desc.ModeDesc.Height);
                        tracing::info!(width = w, height = h, "Desktop Duplication re-created");
                        if (w, h) != (self.width, self.height) {
                            self.width = w;
                            self.height = h;
                            self.frame = bgra_texture(&self.gpu, w, h)?;
                            return Ok(CaptureEvent::Resized {
                                width: w,
                                height: h,
                            });
                        }
                        d
                    }
                    Err(e) => {
                        tracing::debug!(error = %e, "DuplicateOutput not available yet");
                        std::thread::sleep(Duration::from_millis(u64::from(
                            timeout_ms.clamp(50, 500),
                        )));
                        return Ok(CaptureEvent::Lost);
                    }
                }
            }
        };

        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        if let Err(e) = unsafe { dupl.AcquireNextFrame(timeout_ms, &mut info, &mut resource) } {
            let code = e.code();
            if code == DXGI_ERROR_WAIT_TIMEOUT {
                return Ok(CaptureEvent::Timeout);
            }
            if code == DXGI_ERROR_ACCESS_LOST || code == DXGI_ERROR_INVALID_CALL {
                tracing::info!(
                    hr = format!("0x{:08X}", code.0 as u32),
                    "Desktop Duplication access lost"
                );
                st.dupl = None;
                return Ok(CaptureEvent::Lost);
            }
            return Err(e).ctx("AcquireNextFrame");
        }

        let result = (|| -> Result<CaptureEvent> {
            if info.LastMouseUpdateTime != 0 {
                self.pointer.x = info.PointerPosition.Position.x;
                self.pointer.y = info.PointerPosition.Position.y;
                self.pointer.visible = info.PointerPosition.Visible.as_bool();
                self.pointer.position_updates += 1;
            }
            if info.PointerShapeBufferSize > 0 {
                st.shape_buf.resize(info.PointerShapeBufferSize as usize, 0);
                let mut required = 0;
                let mut shape = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
                unsafe {
                    dupl.GetFramePointerShape(
                        st.shape_buf.len() as u32,
                        st.shape_buf.as_mut_ptr().cast(),
                        &mut required,
                        &mut shape,
                    )
                }
                .ctx("GetFramePointerShape")?;
                self.pointer.shape_id += 1;
                self.pointer.shape_width = shape.Width;
                self.pointer.shape_height = shape.Height;
            }
            if info.LastPresentTime == 0 {
                return Ok(CaptureEvent::PointerOnly);
            }

            let mut dirty = Vec::new();
            let mut moves = 0;
            if info.TotalMetadataBufferSize > 0 {
                let total = info.TotalMetadataBufferSize as usize;
                st.move_buf.resize(
                    total / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>() + 1,
                    DXGI_OUTDUPL_MOVE_RECT::default(),
                );
                let mut required = 0;
                unsafe {
                    dupl.GetFrameMoveRects(
                        (st.move_buf.len() * std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>()) as u32,
                        st.move_buf.as_mut_ptr(),
                        &mut required,
                    )
                }
                .ctx("GetFrameMoveRects")?;
                let n = required as usize / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
                moves = n as u32;
                dirty.extend(
                    st.move_buf[..n]
                        .iter()
                        .filter_map(|m| rect_from(&m.DestinationRect)),
                );

                st.dirty_buf
                    .resize(total / std::mem::size_of::<RECT>() + 1, RECT::default());
                let mut required = 0;
                unsafe {
                    dupl.GetFrameDirtyRects(
                        (st.dirty_buf.len() * std::mem::size_of::<RECT>()) as u32,
                        st.dirty_buf.as_mut_ptr(),
                        &mut required,
                    )
                }
                .ctx("GetFrameDirtyRects")?;
                let n = required as usize / std::mem::size_of::<RECT>();
                dirty.extend(st.dirty_buf[..n].iter().filter_map(rect_from));
            }
            let Some(res) = resource.as_ref() else {
                return Err(MediaError::msg("AcquireNextFrame", "no desktop resource"));
            };
            let tex: ID3D11Texture2D = res.cast().ctx("desktop texture")?;
            unsafe { self.gpu.context.CopyResource(&self.frame, &tex) };
            if dirty.is_empty() {
                // No metadata (can happen on the first frame): treat as full change.
                dirty.push(Rect {
                    x: 0,
                    y: 0,
                    w: self.width,
                    h: self.height,
                });
            }
            Ok(CaptureEvent::Frame { dirty, moves })
        })();
        drop(resource);
        let release = unsafe { dupl.ReleaseFrame() };
        if let Err(e) = release
            && e.code() == DXGI_ERROR_ACCESS_LOST
            && let Backend::Dxgi(st) = &mut self.backend
        {
            st.dupl = None;
        }
        result
    }

    fn acquire_gdi(&mut self, timeout: Duration) -> Result<CaptureEvent> {
        let Backend::Gdi(st) = &mut self.backend else {
            unreachable!()
        };
        let now = Instant::now();
        if st.next_grab > now {
            let wait = st.next_grab - now;
            if wait > timeout {
                std::thread::sleep(timeout);
                return Ok(CaptureEvent::Timeout);
            }
            std::thread::sleep(wait);
        }
        st.next_grab = Instant::now() + st.interval;
        let (w, h) = (self.width as usize, self.height as usize);
        // BitBlt fails while another desktop (lock screen, UAC) is the input desktop:
        // report it as a lost frame source instead of ending the session.
        if let Err(e) = unsafe {
            BitBlt(
                st.mem_dc,
                0,
                0,
                w as i32,
                h as i32,
                Some(st.screen_dc),
                st.origin.x,
                st.origin.y,
                SRCCOPY,
            )
        } {
            tracing::debug!(error = %e, "BitBlt failed");
            std::thread::sleep(timeout.min(Duration::from_millis(500)));
            return Ok(CaptureEvent::Lost);
        }
        // SAFETY: the DIB section is w*h*4 bytes, top-down, owned by `st`.
        let cur = unsafe { std::slice::from_raw_parts(st.bits, w * h * 4) };
        let mut dirty = Vec::new();
        if st.prev.len() != cur.len() {
            st.prev = cur.to_vec();
            dirty.push(Rect {
                x: 0,
                y: 0,
                w: w as u32,
                h: h as u32,
            });
        } else {
            for ty in (0..h).step_by(TILE) {
                for tx in (0..w).step_by(TILE) {
                    let tw = TILE.min(w - tx);
                    let th = TILE.min(h - ty);
                    let changed = (ty..ty + th).any(|y| {
                        let p = (y * w + tx) * 4;
                        cur[p..p + tw * 4] != st.prev[p..p + tw * 4]
                    });
                    if changed {
                        for y in ty..ty + th {
                            let p = (y * w + tx) * 4;
                            st.prev[p..p + tw * 4].copy_from_slice(&cur[p..p + tw * 4]);
                        }
                        dirty.push(Rect {
                            x: tx as u32,
                            y: ty as u32,
                            w: tw as u32,
                            h: th as u32,
                        });
                    }
                }
            }
        }
        if dirty.is_empty() {
            return Ok(CaptureEvent::Timeout);
        }
        unsafe {
            self.gpu.context.UpdateSubresource(
                &self.frame,
                0,
                None,
                cur.as_ptr().cast(),
                (w * 4) as u32,
                0,
            )
        };
        Ok(CaptureEvent::Frame { dirty, moves: 0 })
    }
}
