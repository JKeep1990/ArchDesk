//! Windows.Graphics.Capture (calls, window sharing; Windows 10 1903+):
//! one window (or monitor) -> BGRA frames (only when the content changed)
//! -> the H.264 encode side of the desktop pipeline. Resizes re-create the
//! frame pool and the encoder at the new size; a closed window ends the
//! capture; protected content (DRM video) arrives black and is reported.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::core::{IInspectable, Interface, factory};

use super::bench::EncodeSide;
use super::encoder::EncoderPref;
use super::live::Encoded;
use super::{ComGuard, Ctx, MediaError, MfGuard, Result, d3d};

/// What to capture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Window(isize),
    Monitor(isize),
}

/// State shown to the sharer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareState {
    Live,
    Minimized,
    Closed,
    /// Frames are black: protected content (or an empty window).
    Black,
}

/// The OS can capture windows (Windows 10 1903+). Asked once per process
/// (the share picker opens often; the answer cannot change).
pub fn supported() -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SUPPORTED.get_or_init(supported_now)
}

/// Asks WinRT every time (through the cached activation factory); the
/// apartment-teardown regression test uses it.
pub fn supported_now() -> bool {
    GraphicsCaptureSession::IsSupported().unwrap_or(false)
}

/// Gets the `GraphicsCaptureItem` interop factory (a second WinRT statics
/// path, used by [`WindowCapture::open`]); for the regression test.
pub fn item_interop_ok() -> bool {
    factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().is_ok()
}

fn even(v: i32) -> u32 {
    (v.max(2) as u32) & !1
}

/// Fit `w`x`h` into at most `max_w`x`max_h` (even sizes).
pub fn fit(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
    let s = (f64::from(max_w) / f64::from(w.max(1)))
        .min(f64::from(max_h) / f64::from(h.max(1)))
        .min(1.0);
    (
        ((f64::from(w) * s) as u32).max(2) & !1,
        ((f64::from(h) * s) as u32).max(2) & !1,
    )
}

pub struct WindowCapture {
    target: Target,
    gpu: d3d::Gpu,
    device: IDirect3DDevice,
    _item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: SizeInt32,
    enc: EncodeSide,
    enc_w: u32,
    enc_h: u32,
    fps: u32,
    kbps: u32,
    max: (u32, u32),
    closed: Arc<AtomicBool>,
    force_key: bool,
    frames: u64,
    next: Instant,
    pub state: ShareState,
    _mf: Option<MfGuard>,
    _com: ComGuard,
}

// SAFETY: created and used on the share thread only (free-threaded pool).
unsafe impl Send for WindowCapture {}

impl Drop for WindowCapture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

impl WindowCapture {
    /// Starts capturing `target`, encoding at most `max_w`x`max_h`.
    pub fn open(
        target: Target,
        cursor: bool,
        fps: u32,
        kbps: u32,
        max_w: u32,
        max_h: u32,
    ) -> Result<WindowCapture> {
        let com = ComGuard::init_mta();
        let mf = MfGuard::start().ok();
        if !supported() {
            return Err(MediaError::msg(
                "window capture",
                "not supported on this Windows version",
            ));
        }
        let gpu = d3d::create_device(None)?;
        // SAFETY: WinRT interop with the D3D device created above.
        unsafe {
            let dxgi: IDXGIDevice = gpu.device.cast().ctx("IDXGIDevice")?;
            let insp: IInspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)
                .ctx("CreateDirect3D11DeviceFromDXGIDevice")?;
            let device: IDirect3DDevice = insp.cast().ctx("IDirect3DDevice")?;
            let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()
                .ctx("capture interop")?;
            let item: GraphicsCaptureItem = match target {
                Target::Window(h) => interop.CreateForWindow(HWND(h as _)),
                Target::Monitor(m) => interop.CreateForMonitor(HMONITOR(m as _)),
            }
            .ctx("CreateForWindow/Monitor")?;
            let size = item.Size().ctx("item size")?;
            let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
                &device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                size,
            )
            .ctx("frame pool")?;
            let session = pool.CreateCaptureSession(&item).ctx("capture session")?;
            let _ = session.SetIsCursorCaptureEnabled(cursor);
            // Windows 11: no yellow border (not everywhere supported).
            let _ = session.SetIsBorderRequired(false);
            let closed = Arc::new(AtomicBool::new(false));
            let c2 = Arc::clone(&closed);
            let _ = item.Closed(&TypedEventHandler::new(move |_, _| {
                c2.store(true, Ordering::Relaxed);
                Ok(())
            }));
            session.StartCapture().ctx("StartCapture")?;
            let (enc_w, enc_h) = fit(even(size.Width), even(size.Height), max_w, max_h);
            let mut enc =
                EncodeSide::new(&gpu, (even(size.Width), even(size.Height)), (enc_w, enc_h));
            enc.start_h264(EncoderPref::Auto, fps, kbps)?;
            tracing::info!(
                ?target,
                w = size.Width,
                h = size.Height,
                enc_w,
                enc_h,
                "window capture started"
            );
            Ok(WindowCapture {
                target,
                gpu,
                device,
                _item: item,
                pool,
                session,
                size,
                enc,
                enc_w,
                enc_h,
                fps: fps.max(1),
                kbps,
                max: (max_w, max_h),
                closed,
                force_key: true,
                frames: 0,
                next: Instant::now(),
                state: ShareState::Live,
                _mf: mf,
                _com: com,
            })
        }
    }

    pub fn config(&self) -> (u32, u32) {
        (self.enc_w, self.enc_h)
    }

    pub fn request_key(&mut self) {
        self.force_key = true;
    }

    pub fn set_bitrate(&mut self, kbps: u32) {
        self.kbps = kbps.max(100);
        if let Some(e) = self.enc.h264.as_mut() {
            let _ = e.set_bitrate(self.kbps);
        }
    }

    fn resize(&mut self, size: SizeInt32) -> Result<()> {
        self.pool
            .Recreate(
                &self.device,
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                2,
                size,
            )
            .ctx("frame pool Recreate")?;
        self.size = size;
        let (w, h) = fit(even(size.Width), even(size.Height), self.max.0, self.max.1);
        self.enc = EncodeSide::new(&self.gpu, (even(size.Width), even(size.Height)), (w, h));
        self.enc
            .start_h264(EncoderPref::Auto, self.fps, self.kbps)?;
        (self.enc_w, self.enc_h) = (w, h);
        self.force_key = true;
        tracing::info!(
            w = size.Width,
            h = size.Height,
            enc_w = w,
            enc_h = h,
            "window capture resized"
        );
        Ok(())
    }

    /// Encoded frames of what changed (paced to the frame rate; waits at
    /// most `wait`). Also updates [`WindowCapture::state`].
    pub fn next(&mut self, wait: Duration) -> Result<Vec<Encoded>> {
        let mut out: Vec<Encoded> = self
            .enc
            .poll_h264()?
            .into_iter()
            .map(|f| Encoded {
                key: f.keyframe,
                data: f.data,
            })
            .collect();
        if self.closed.load(Ordering::Relaxed) {
            self.state = ShareState::Closed;
            return Ok(out);
        }
        if let Target::Window(h) = self.target {
            // SAFETY: plain queries on a window handle (may be gone).
            let (min, alive) = unsafe {
                (
                    windows::Win32::UI::WindowsAndMessaging::IsIconic(HWND(h as _)).as_bool(),
                    windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(HWND(h as _))).as_bool(),
                )
            };
            if !alive {
                self.state = ShareState::Closed;
                return Ok(out);
            }
            if min {
                self.state = ShareState::Minimized;
            }
        }
        std::thread::sleep(
            self.next
                .saturating_duration_since(Instant::now())
                .min(wait),
        );
        let Ok(frame) = self.pool.TryGetNextFrame() else {
            return Ok(out); // nothing changed
        };
        self.next = Instant::now() + Duration::from_millis(u64::from(1000 / self.fps));
        let cs = frame.ContentSize().ctx("ContentSize")?;
        if cs.Width != self.size.Width || cs.Height != self.size.Height {
            if cs.Width >= 2 && cs.Height >= 2 {
                self.resize(cs)?;
            }
            return Ok(out);
        }
        let surface = frame.Surface().ctx("Surface")?;
        let access: IDirect3DDxgiInterfaceAccess =
            surface.cast().ctx("IDirect3DDxgiInterfaceAccess")?;
        // SAFETY: the frame's texture lives until `frame` is dropped below.
        let tex: ID3D11Texture2D = unsafe { access.GetInterface() }.ctx("frame texture")?;
        if self.state != ShareState::Black {
            self.state = ShareState::Live;
        }
        // Every second (also the sharer's preview): black = protected content.
        if self.frames.is_multiple_of(u64::from(self.fps)) && self.enc.read_bgra(&tex).is_ok() {
            let black = super::live::is_black(&self.enc.bgra);
            self.state = if black {
                ShareState::Black
            } else {
                ShareState::Live
            };
        }
        let t = self.frames as i64 * 10_000_000 / i64::from(self.fps);
        let key = std::mem::take(&mut self.force_key);
        for f in self.enc.encode_h264(&tex, t, key)? {
            out.push(Encoded {
                key: f.keyframe,
                data: f.data,
            });
        }
        self.frames += 1;
        drop(frame);
        Ok(out)
    }

    /// Small BGRA picture of the last frame for the sharer's preview.
    pub fn preview(&self, max_w: usize, max_h: usize) -> Option<(usize, usize, Vec<u8>)> {
        let (w, h) = (
            even(self.size.Width) as usize,
            even(self.size.Height) as usize,
        );
        let b = &self.enc.bgra;
        if b.len() < w * h * 4 {
            return None;
        }
        let nv = super::camera::bgra_to_nv12(b, w, h, false, w, h);
        Some(super::camera::nv12_to_bgra(&nv, w, h, w, h, max_w, max_h))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn fits_even_and_bounded() {
        assert_eq!(super::fit(1920, 1080, 1280, 720), (1280, 720));
        assert_eq!(super::fit(801, 601, 1280, 720), (800, 600));
        assert_eq!(super::fit(3000, 1000, 1280, 720), (1280, 426));
    }
}
