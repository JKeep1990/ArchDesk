//! Call video (1.11): the camera thread (source -> H.264 -> frames for the
//! call thread, plus a small self preview) and one decoder thread per
//! remote participant (H.264 -> NV12 -> BGRA tile picture). Sources are a
//! trait so tests run with a synthetic camera.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use archdesk_calls::video::Quality;
use archdesk_media_win::win::camera::nv12_to_bgra;

/// A camera (or a test pattern) delivering contiguous NV12 frames.
pub trait VideoSource: Send {
    fn size(&self) -> (u32, u32);
    /// Blocks until the next frame; None = no picture this time.
    fn read(&mut self) -> Result<Option<Vec<u8>>, String>;
}

/// Opens device `id` ("" = default) at about `w`x`h` and `fps`.
pub type SourceFactory =
    Arc<dyn Fn(&str, u32, u32, u32) -> Result<Box<dyn VideoSource>, String> + Send + Sync>;

/// A decoded / preview picture (BGRA, opaque).
#[derive(Debug, Clone, PartialEq)]
pub struct VideoFrame {
    pub w: u32,
    pub h: u32,
    pub px: Arc<Vec<u8>>,
}

struct Cam(archdesk_media_win::win::camera::Camera);

impl VideoSource for Cam {
    fn size(&self) -> (u32, u32) {
        self.0.size()
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>, String> {
        self.0.read().map_err(|e| e.to_string())
    }
}

struct Ds(archdesk_media_win::win::dshow::DsCamera);

impl VideoSource for Ds {
    fn size(&self) -> (u32, u32) {
        self.0.size()
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>, String> {
        self.0.read()
    }
}

/// Real cameras (Media Foundation; DirectShow-only ones by name).
pub fn camera_factory() -> SourceFactory {
    Arc::new(|id, w, h, fps| {
        use archdesk_media_win::win::camera::{Camera, CameraError};
        let list = archdesk_media_win::win::camera::cameras();
        // The chosen camera, else every usable one in order until one opens
        // (inactive virtual cameras fail).
        let first = crate::devices::pick(&list, id).cloned();
        let mut order: Vec<archdesk_media_win::win::camera::CameraInfo> =
            first.into_iter().collect();
        if id.is_empty() {
            let first_id = order.first().map(|f| f.id.clone());
            order.extend(
                list.iter()
                    .filter(|c| c.usable && Some(&c.id) != first_id.as_ref())
                    .cloned(),
            );
        }
        let mut last = None;
        for c in &order {
            if c.dshow {
                match archdesk_media_win::win::dshow::DsCamera::open(&c.name, w, h, fps) {
                    Ok(d) => return Ok(Box::new(Ds(d)) as Box<dyn VideoSource>),
                    Err(e) => last = Some(CameraError::Other(e)),
                }
            } else {
                match Camera::open(&c.id, w, h, fps) {
                    Ok(cam) => return Ok(Box::new(Cam(cam)) as Box<dyn VideoSource>),
                    Err(e) => last = Some(e),
                }
            }
        }
        {
            let e = last.unwrap_or(CameraError::None);
            {
                let st = crate::devices::status(
                    &list,
                    id,
                    archdesk_media_win::win::camera::camera_privacy(),
                    Some(&e),
                );
                let st = if e == CameraError::None {
                    crate::devices::CamStatus::NoDevice
                } else {
                    st
                };
                Err(crate::devices::status_text(&st))
            }
        }
    })
}

/// Moving test pattern at `fps` (tests, demos).
#[cfg_attr(not(test), allow(dead_code))]
pub struct Synthetic {
    w: u32,
    h: u32,
    fps: u32,
    n: u32,
    next: Instant,
}

#[cfg_attr(not(test), allow(dead_code))]
impl Synthetic {
    pub fn new(w: u32, h: u32, fps: u32) -> Synthetic {
        Synthetic {
            w: w & !1,
            h: h & !1,
            fps: fps.max(1),
            n: 0,
            next: Instant::now(),
        }
    }
}

impl VideoSource for Synthetic {
    fn size(&self) -> (u32, u32) {
        (self.w, self.h)
    }
    fn read(&mut self) -> Result<Option<Vec<u8>>, String> {
        std::thread::sleep(self.next.saturating_duration_since(Instant::now()));
        self.next += Duration::from_millis(u64::from(1000 / self.fps));
        let (w, h) = (self.w as usize, self.h as usize);
        let mut f = vec![0u8; w * h * 3 / 2];
        let off = (self.n * 4) as usize;
        for y in 0..h {
            for x in 0..w {
                f[y * w + x] = (16 + ((x + y + off) % 220)) as u8;
            }
        }
        f[w * h..].fill(128);
        self.n += 1;
        Ok(Some(f))
    }
}

/// Shared with the camera thread.
#[derive(Default)]
pub struct CamCtl {
    pub stop: AtomicBool,
    pub force_key: AtomicBool,
    pub kbps: AtomicU32,
}

pub enum CamOut {
    Frame {
        w: u16,
        h: u16,
        data: Vec<u8>,
        key: bool,
    },
    /// Screen share frame (separate stream).
    Screen {
        w: u16,
        h: u16,
        data: Vec<u8>,
        key: bool,
    },
    Preview(VideoFrame),
    /// Small picture of what is being shared (sharer's preview).
    SharePreview(VideoFrame),
    /// Shared window state (minimized / closed / black).
    ShareState(archdesk_media_win::win::wgc::ShareState),
    Error(String),
}

/// What to share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShareTarget {
    /// Desktop-capture monitor index.
    Screen(usize),
    Window {
        hwnd: isize,
        cursor: bool,
    },
}

/// Keyframe at least this often (a late joiner / lost frame recovers).
const KEY_EVERY_S: u32 = 4;

/// Runs the camera until `ctl.stop`; `out` false = receiver gone.
pub fn spawn_camera(
    factory: SourceFactory,
    dev: String,
    q: Quality,
    ctl: Arc<CamCtl>,
    out: Box<dyn Fn(CamOut) -> bool + Send>,
) {
    let _ = std::thread::Builder::new().name("call-camera".into()).spawn(move || {
        use archdesk_media_win::win::encoder::{EncInput, EncoderParams, EncoderPref, H264Encoder};
        let mut src = match factory(&dev, q.w, q.h, q.fps) {
            Ok(s) => s,
            Err(e) => {
                out(CamOut::Error(e));
                return;
            }
        };
        let _com = archdesk_media_win::win::ComGuard::init_mta();
        let _mf = archdesk_media_win::win::MfGuard::start().ok();
        let (w, h) = src.size();
        let mut kbps = ctl.kbps.load(Ordering::Relaxed).max(100);
        let params = EncoderParams {
            width: w,
            height: h,
            fps: q.fps,
            bitrate_kbps: kbps,
        };
        let enc = H264Encoder::create(EncoderPref::Auto, None, params)
            .or_else(|_| H264Encoder::create(EncoderPref::Software, None, params));
        let mut enc = match enc {
            Ok(e) => e,
            Err(e) => {
                out(CamOut::Error(e.to_string()));
                return;
            }
        };
        tracing::info!(w, h, fps = q.fps, kbps, encoder = %enc.info.name, "call camera started");
        let mut n: u32 = 0;
        while !ctl.stop.load(Ordering::Relaxed) {
            let f = match src.read() {
                Ok(Some(f)) => f,
                Ok(None) => continue,
                Err(e) => {
                    out(CamOut::Error(e));
                    return;
                }
            };
            let k = ctl.kbps.load(Ordering::Relaxed);
            if k != kbps && k > 0 {
                kbps = k;
                let _ = enc.set_bitrate(k);
            }
            let key = n == 0 || ctl.force_key.swap(false, Ordering::Relaxed) || n.is_multiple_of(q.fps * KEY_EVERY_S);
            let t = i64::from(n) * 10_000_000 / i64::from(q.fps.max(1));
            let mut frames = enc.encode(EncInput::Nv12(&f), t, key).unwrap_or_default();
            frames.extend(enc.poll().unwrap_or_default());
            for o in frames {
                if !out(CamOut::Frame {
                    w: w as u16,
                    h: h as u16,
                    data: o.data,
                    key: o.keyframe,
                }) {
                    return;
                }
            }
            if n.is_multiple_of(2) {
                let (pw, ph, px) = nv12_to_bgra(&f, w as usize, h as usize, w as usize, h as usize, 320, 180);
                out(CamOut::Preview(VideoFrame {
                    w: pw as u32,
                    h: ph as u32,
                    px: Arc::new(px),
                }));
            }
            n = n.wrapping_add(1);
        }
    });
}

/// Decoder thread for one participant: frame payloads in, pictures out.
pub fn spawn_decoder(on_frame: Box<dyn Fn(VideoFrame) + Send>) -> Sender<Vec<u8>> {
    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    let _ = std::thread::Builder::new()
        .name("call-decode".into())
        .spawn(move || {
            use archdesk_media_win::win::decoder::{DecodedImage, H264Decoder};
            let _com = archdesk_media_win::win::ComGuard::init_mta();
            let _mf = archdesk_media_win::win::MfGuard::start().ok();
            let mut dec: Option<(H264Decoder, u16, u16)> = None;
            let mut t = 0i64;
            while let Ok(p) = rx.recv() {
                let Some((w, h, au)) = archdesk_calls::video::parse_frame(&p) else {
                    continue;
                };
                if dec.as_ref().is_none_or(|d| (d.1, d.2) != (w, h)) {
                    match H264Decoder::new(None, u32::from(w), u32::from(h), 30) {
                        Ok(d) => dec = Some((d, w, h)),
                        Err(e) => {
                            tracing::warn!(error = %e, "call video decoder");
                            continue;
                        }
                    }
                }
                let Some((d, _, _)) = dec.as_mut() else {
                    continue;
                };
                t += 333_333;
                let Ok(frames) = d.decode(au, t) else {
                    dec = None; // corrupt stream: start over at the next keyframe
                    continue;
                };
                for f in frames {
                    if let DecodedImage::Memory(nv12) = f.image {
                        let (ow, oh, px) = nv12_to_bgra(
                            &nv12,
                            f.coded_width as usize,
                            f.coded_height as usize,
                            usize::from(w),
                            usize::from(h),
                            640,
                            360,
                        );
                        if ow > 0 {
                            on_frame(VideoFrame {
                                w: ow as u32,
                                h: oh as u32,
                                px: Arc::new(px),
                            });
                        }
                    }
                }
            }
        });
    tx
}

/// At most one UI poke per `ms` (video frames arrive at 15-30 fps each).
pub struct Throttle {
    last: AtomicU64,
    ms: u64,
}

impl Throttle {
    pub fn new(ms: u64) -> Throttle {
        Throttle {
            last: AtomicU64::new(0),
            ms,
        }
    }

    pub fn due(&self) -> bool {
        let now = crate::call_history::mono_ms(Instant::now());
        let last = self.last.load(Ordering::Relaxed);
        if now >= last + self.ms || last == 0 {
            self.last.store(now.max(1), Ordering::Relaxed);
            true
        } else {
            false
        }
    }
}

/// Screen share: largest height, frame rate.
pub const SCREEN_MAX_H: u32 = 720;
pub const SCREEN_FPS: u32 = 8;

/// Shares `target` (a monitor through the remote-desktop capture pipeline,
/// a window through Windows.Graphics.Capture) until `ctl.stop`.
pub fn spawn_screen(
    target: ShareTarget,
    ctl: Arc<CamCtl>,
    out: Box<dyn Fn(CamOut) -> bool + Send>,
) {
    let _ = std::thread::Builder::new()
        .name("call-screen".into())
        .spawn(move || match target {
            ShareTarget::Screen(output) => share_monitor(output, &ctl, &*out),
            ShareTarget::Window { hwnd, cursor } => share_window(hwnd, cursor, &ctl, &*out),
        });
}

fn share_window(hwnd: isize, cursor: bool, ctl: &CamCtl, out: &dyn Fn(CamOut) -> bool) {
    use archdesk_media_win::win::wgc::{ShareState, Target, WindowCapture};
    let kbps = ctl.kbps.load(Ordering::Relaxed).max(200);
    let mut wc = match WindowCapture::open(
        Target::Window(hwnd),
        cursor,
        SCREEN_FPS,
        kbps,
        1280,
        SCREEN_MAX_H,
    ) {
        Ok(w) => w,
        Err(e) => {
            out(CamOut::Error(e.to_string()));
            return;
        }
    };
    let (mut cur, mut state, mut last_preview) = (kbps, ShareState::Live, Instant::now());
    while !ctl.stop.load(Ordering::Relaxed) {
        if ctl.force_key.swap(false, Ordering::Relaxed) {
            wc.request_key();
        }
        let k = ctl.kbps.load(Ordering::Relaxed);
        if k != cur && k > 0 {
            cur = k;
            wc.set_bitrate(k);
        }
        let frames = match wc.next(Duration::from_millis(100)) {
            Ok(f) => f,
            Err(e) => {
                out(CamOut::Error(e.to_string()));
                return;
            }
        };
        let (w, h) = wc.config();
        for f in frames {
            if !out(CamOut::Screen {
                w: w as u16,
                h: h as u16,
                data: f.data,
                key: f.key,
            }) {
                return;
            }
        }
        if wc.state != state {
            state = wc.state;
            out(CamOut::ShareState(state));
            if state == ShareState::Closed {
                return;
            }
        }
        if last_preview.elapsed() >= Duration::from_secs(1)
            && let Some((pw, ph, px)) = wc.preview(320, 180)
        {
            last_preview = Instant::now();
            out(CamOut::SharePreview(VideoFrame {
                w: pw as u32,
                h: ph as u32,
                px: Arc::new(px),
            }));
        }
    }
}

fn share_monitor(output: usize, ctl: &CamCtl, out: &dyn Fn(CamOut) -> bool) {
    use archdesk_media_win::win::live::{CODEC_H264, HostVideo};
    let kbps = ctl.kbps.load(Ordering::Relaxed).max(200);
    let mut hv = match HostVideo::open(
        output,
        archdesk_media_win::win::bench::Codec::H264,
        archdesk_media_win::win::encoder::EncoderPref::Auto,
        SCREEN_FPS,
        kbps,
        Some(SCREEN_MAX_H),
    ) {
        Ok(h) => h,
        Err(e) => {
            out(CamOut::Error(e.to_string()));
            return;
        }
    };
    let (codec, w, h, _) = hv.config();
    if codec != CODEC_H264 {
        out(CamOut::Error(
            crate::strings::tr(crate::strings::S::ScreenNoEncoder).into(),
        ));
        return;
    }
    tracing::info!(w, h, kbps, "call screen share started");
    let (mut cur, mut last_preview) = (kbps, Instant::now());
    let rect = hv.desktop_rect();
    while !ctl.stop.load(Ordering::Relaxed) {
        if ctl.force_key.swap(false, Ordering::Relaxed) {
            hv.request_key();
        }
        let k = ctl.kbps.load(Ordering::Relaxed);
        if k != cur && k > 0 {
            cur = k;
            hv.set_bitrate(k);
        }
        match hv.next(Duration::from_millis(100)) {
            Ok(frames) => {
                let (_, w, h, _) = hv.config();
                for f in frames {
                    if !out(CamOut::Screen {
                        w: w as u16,
                        h: h as u16,
                        data: f.data,
                        key: f.key,
                    }) {
                        return;
                    }
                }
            }
            Err(e) => {
                out(CamOut::Error(e.to_string()));
                return;
            }
        }
        if last_preview.elapsed() >= Duration::from_secs(1)
            && let Some(f) = crate::share_sources::screen_thumb(rect, 320, 180)
        {
            last_preview = Instant::now();
            out(CamOut::SharePreview(f));
        }
    }
}
