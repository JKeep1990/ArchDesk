//! Live session media: [`HostVideo`] (capture -> encode, event driven) and
//! [`LiveViewer`] (decode -> present + input capture). Same pipeline as the
//! loopback benchmark, split across two processes/PCs.

use std::time::{Duration, Instant};

use super::bench::{Codec, DecodeSide, EncodeSide};
use super::capture::{
    Capture, CaptureEvent, CaptureKind, input_desktop_accessible, is_remote_session, session_id,
};
use super::encoder::EncoderPref;
use super::render::{Renderer, ViewerInput};
use super::{ComGuard, MediaError, MfGuard, Result, d3d, fit_even, now_100ns};
use crate::tile::{Rect, TileDecoder};

pub const CODEC_H264: u8 = 1;
pub const CODEC_TILE: u8 = 2;

/// One encoded frame.
pub struct Encoded {
    pub data: Vec<u8>,
    pub key: bool,
}

/// A monitor: (index, device name, desktop rect l/t/r/b, primary).
pub type ScreenInfo = (usize, String, (i32, i32, i32, i32), bool);

/// Capture state reported to the controller (values of `peer::CaptureState.State`).
pub const STATE_OK: u8 = 0;
pub const STATE_STARTING: u8 = 1;
pub const STATE_BLANK: u8 = 2;
pub const STATE_SECURE_DESKTOP: u8 = 3;
pub const STATE_UNAVAILABLE: u8 = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureStatus {
    pub state: u8,
    pub message: String,
    pub backend: &'static str,
}

/// Host side: desktop capture of one monitor + H.264 (or tile fallback).
///
/// Never streams silently black or missing images: an RDP session uses GDI
/// right away (Desktop Duplication delivers nothing there), Desktop
/// Duplication that yields no frame within 2.5 s or only black frames falls
/// back to GDI, a still-black GDI image or an inaccessible input desktop
/// (lock screen, UAC) is reported via [`HostVideo::take_status`] and nothing
/// is sent until the picture is back.
///
/// A display change (resolution, rotation, position, unplugged monitor), a
/// reset graphics driver or a failing encoder does not end the session:
/// capture and encoder are opened again ([`HostVideo::take_reconfigured`]).
pub struct HostVideo {
    output: usize,
    cap: Capture,
    enc: EncodeSide,
    codec: Codec,
    want_codec: Codec,
    pref: EncoderPref,
    fps: u32,
    kbps: u32,
    max_h: Option<u32>,
    enc_w: u32,
    enc_h: u32,
    /// Mode and position of the captured display, checked once a second.
    mode: Option<DisplayMode>,
    mode_checked: Instant,
    lost_since: Option<Instant>,
    /// Capture / encoder must be opened again (at `retry_at`).
    broken: bool,
    retry_at: Instant,
    failures: FailureCount,
    reconfigured: bool,
    force_key: bool,
    pending: bool,
    pending_time: i64,
    hint: Vec<Rect>,
    hint_full: bool,
    next_encode: Instant,
    last_change: Instant,
    refined: bool,
    opened_at: Instant,
    frames: u64,
    gdi_forced: bool,
    /// Tries left to go back from GDI to Desktop Duplication, which could not
    /// be opened (the display was just switching, another session of this
    /// process still held it).
    dxgi_tries: u8,
    /// Desktop Duplication shows black since then.
    black_since: Option<Instant>,
    check_due: bool,
    last_check: Instant,
    locked: bool,
    status: CaptureStatus,
    reported: Option<CaptureStatus>,
    /// Refresh rate of the captured display (Hz): the frame-rate ceiling.
    display_hz: u32,
    /// EWMA of the per-frame encode stage (convert + submit), ms.
    stage_ms: f64,
    _timer: TimerResolution,
    // Drop order: COM objects above must go before MF/COM shutdown.
    _mf: Option<MfGuard>,
    _com: ComGuard,
}

const REFINE_AFTER: Duration = Duration::from_millis(600);
/// Failures closer together than this count as one problem ...
const FAILURE_WINDOW: Duration = Duration::from_secs(60);
/// ... that ends the session after so many attempts to open capture again.
const MAX_REOPEN: u32 = 12;
/// Desktop Duplication that cannot be created for this long although the
/// desktop is accessible: the device is gone (driver reset).
const LOST_LIMIT: Duration = Duration::from_secs(4);

/// Wait before attempt `n` (1, 2, ...) to open the capture again.
/// Failures of the capture within [`FAILURE_WINDOW`] of each other.
#[derive(Default)]
struct FailureCount {
    n: u32,
    last: Option<Instant>,
}

impl FailureCount {
    /// Counts one more failure at `now`; the count starts again after a quiet
    /// [`FAILURE_WINDOW`].
    fn record(&mut self, now: Instant) -> u32 {
        if self
            .last
            .is_none_or(|t| now.saturating_duration_since(t) > FAILURE_WINDOW)
        {
            self.n = 0;
        }
        self.last = Some(now);
        self.n += 1;
        self.n
    }
}

fn reopen_wait(n: u32) -> Duration {
    Duration::from_millis((100u64 << n.min(6)).min(3000))
}

/// (x, y, width, height) of a display on the desktop.
pub type DisplayMode = (i32, i32, u32, u32);

/// Highest frame rate offered at all (displays above 60 Hz).
pub const MAX_FPS: u32 = 120;

/// 1 ms timer resolution while capturing: frame pacing at 60+ fps must not
/// round every wait up to the 15.6 ms default tick.
pub(crate) struct TimerResolution;

impl TimerResolution {
    pub(crate) fn new() -> Self {
        // SAFETY: plain call, undone in Drop.
        unsafe { windows::Win32::Media::timeBeginPeriod(1) };
        TimerResolution
    }
}

impl Drop for TimerResolution {
    fn drop(&mut self) {
        // SAFETY: pairs with timeBeginPeriod(1).
        unsafe { windows::Win32::Media::timeEndPeriod(1) };
    }
}

/// Refresh rate of display `device` (e.g. `\\.\DISPLAY1`), 60 if unknown.
pub fn display_hz(device: &str) -> u32 {
    match dev_mode(device).map(|m| m.dmDisplayFrequency) {
        Some(f) if f > 1 => f,
        _ => 60,
    }
}

/// Position and size of display `device`; `None` when it is gone.
pub fn display_mode(device: &str) -> Option<DisplayMode> {
    dev_mode(device).map(|m| {
        // SAFETY: display devices fill the position member of the union.
        let p = unsafe { m.Anonymous1.Anonymous2.dmPosition };
        (p.x, p.y, m.dmPelsWidth, m.dmPelsHeight)
    })
}

fn dev_mode(device: &str) -> Option<windows::Win32::Graphics::Gdi::DEVMODEW> {
    use windows::Win32::Graphics::Gdi::{DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW};
    let name: Vec<u16> = device.encode_utf16().chain(std::iter::once(0)).collect();
    let mut dm = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: valid name and DEVMODEW with dmSize set.
    let ok = unsafe {
        EnumDisplaySettingsW(
            windows::core::PCWSTR(name.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut dm,
        )
    };
    ok.as_bool().then_some(dm)
}

/// The frame rate the host actually targets: the requested one, never
/// above the display refresh (no new frames to capture) or [`MAX_FPS`].
pub fn effective_fps(requested: u32, display_hz: u32) -> u32 {
    requested.clamp(1, display_hz.clamp(30, MAX_FPS))
}
const NO_FRAME_FALLBACK: Duration = Duration::from_millis(2500);
/// A black image this long is not just a mode switch (the screen is black for
/// a moment then): Desktop Duplication does not work here.
const BLACK_FALLBACK: Duration = Duration::from_millis(1500);
/// GDI because Desktop Duplication could not be opened: try it again after
/// this long, so many times.
const DXGI_AGAIN: Duration = Duration::from_secs(4);
const DXGI_TRIES: u8 = 3;

/// True when (nearly) every sampled pixel is pure black: what Desktop
/// Duplication returns in RDP / disconnected sessions. Dark desktops still
/// have a taskbar, text or icons, so they do not trip this.
pub fn is_black(bgra: &[u8]) -> bool {
    if bgra.len() < 4 {
        return true;
    }
    let (mut n, mut dark) = (0usize, 0usize);
    for px in bgra.as_chunks::<4>().0.iter().step_by(61) {
        n += 1;
        if px[0] <= 2 && px[1] <= 2 && px[2] <= 2 {
            dark += 1;
        }
    }
    dark * 1000 >= n * 999
}

fn build_encoder(
    cap: &Capture,
    codec: Codec,
    pref: EncoderPref,
    fps: u32,
    kbps: u32,
    max_h: Option<u32>,
    mf: bool,
) -> (EncodeSide, Codec, u32, u32) {
    let (src_w, src_h) = (cap.width, cap.height);
    let sw = pref == EncoderPref::Software;
    let (enc_w, enc_h) = fit_even(src_w, src_h, max_h.or(if sw { Some(720) } else { None }));
    let mut enc = EncodeSide::new(&cap.gpu, (src_w, src_h), (enc_w, enc_h));
    let mut codec = if mf { codec } else { Codec::Tile };
    if codec == Codec::H264
        && let Err(e) = enc.start_h264(pref, fps, kbps.max(100))
    {
        tracing::warn!(error = %e, "no usable H.264 encoder, using the tile codec");
        codec = Codec::Tile;
    }
    if let Some(h) = &enc.h264 {
        tracing::info!(encoder = %h.info.name, hw = h.info.hardware, w = enc_w, h = enc_h, "host video");
    }
    (enc, codec, enc_w, enc_h)
}

impl HostVideo {
    /// Opens monitor `output`; `codec` H.264 falls back to tile when no encoder works.
    pub fn open(
        output: usize,
        codec: Codec,
        pref: EncoderPref,
        fps: u32,
        kbps: u32,
        max_h: Option<u32>,
    ) -> Result<Self> {
        if session_id() == 0 {
            return Err(MediaError::msg(
                "capture",
                "ArchDesk runs in session 0 (service context) without a desktop; start it inside the user's session",
            ));
        }
        let com = ComGuard::init_mta();
        let mf = MfGuard::start().ok();
        let rdp = is_remote_session();
        if rdp {
            tracing::warn!(
                "RDP session detected: Desktop Duplication delivers no image here, using GDI capture"
            );
        }
        let hz = super::capture::outputs()
            .ok()
            .and_then(|v| v.into_iter().find(|(o, _, _)| o.index == output))
            .map_or(60, |(o, _, _)| display_hz(&o.device_name));
        let fps = effective_fps(fps, hz);
        let cap = Capture::open(output, rdp.then_some(CaptureKind::Gdi), fps)?;
        let (enc, codec_used, enc_w, enc_h) =
            build_encoder(&cap, codec, pref, fps, kbps, max_h, mf.is_some());
        let now = Instant::now();
        let backend = cap.kind().as_str();
        Ok(HostVideo {
            output,
            cap,
            enc,
            codec: codec_used,
            want_codec: codec,
            pref,
            fps,
            kbps,
            max_h,
            enc_w,
            enc_h,
            mode: None,
            mode_checked: now,
            lost_since: None,
            broken: false,
            retry_at: now,
            failures: FailureCount::default(),
            reconfigured: false,
            force_key: true,
            pending: true,
            pending_time: now_100ns(),
            hint: Vec::new(),
            hint_full: true,
            next_encode: now,
            last_change: now,
            refined: true,
            opened_at: now,
            frames: 0,
            gdi_forced: rdp,
            black_since: None,
            dxgi_tries: DXGI_TRIES,
            check_due: true,
            last_check: now,
            locked: false,
            status: CaptureStatus {
                state: STATE_STARTING,
                message: "starting screen capture".into(),
                backend,
            },
            reported: None,
            display_hz: hz,
            stage_ms: 0.0,
            _timer: TimerResolution::new(),
            _mf: mf,
            _com: com,
        })
        .map(|mut v| {
            v.set_fps(fps);
            v.mode = display_mode(&v.cap.output.device_name);
            v
        })
    }

    fn set_status(&mut self, state: u8, message: &str) {
        if self.status.state != state || self.status.message != message {
            if state == STATE_OK {
                tracing::info!(backend = self.cap.kind().as_str(), "host capture OK");
            } else {
                tracing::warn!(state, message, "host capture problem");
            }
        }
        self.status = CaptureStatus {
            state,
            message: message.to_owned(),
            backend: self.cap.kind().as_str(),
        };
    }

    /// The capture status when it changed since the last call.
    pub fn take_status(&mut self) -> Option<CaptureStatus> {
        if self.reported.as_ref() == Some(&self.status) {
            return None;
        }
        self.reported = Some(self.status.clone());
        self.reported.clone()
    }

    fn switch_to_gdi(&mut self, why: &str) -> Result<()> {
        tracing::warn!(reason = why, "switching screen capture to GDI");
        self.cap = Capture::open(self.output, Some(CaptureKind::Gdi), self.fps)?;
        let (enc, codec, w, h) = build_encoder(
            &self.cap,
            self.want_codec,
            self.pref,
            self.fps,
            self.kbps,
            self.max_h,
            self._mf.is_some(),
        );
        self.enc = enc;
        self.codec = codec;
        self.enc_w = w;
        self.enc_h = h;
        self.gdi_forced = true;
        self.opened_at = Instant::now();
        self.frames = 0;
        self.check_due = true;
        self.request_key();
        Ok(())
    }

    /// (codec, width, height, fps) as sent to the viewer.
    pub fn config(&self) -> (u8, u32, u32, u32) {
        match self.codec {
            Codec::H264 => (CODEC_H264, self.enc_w, self.enc_h, self.fps),
            Codec::Tile => (CODEC_TILE, self.cap.width, self.cap.height, self.fps),
        }
    }

    /// Desktop rectangle of the captured monitor (left, top, right, bottom).
    pub fn desktop_rect(&self) -> (i32, i32, i32, i32) {
        let r = self.cap.output.rect;
        (r.left, r.top, r.right, r.bottom)
    }

    pub fn set_bitrate(&mut self, kbps: u32) {
        self.kbps = kbps.max(100);
        if let Some(e) = self.enc.h264.as_mut()
            && let Err(err) = e.set_bitrate(self.kbps)
        {
            tracing::warn!(error = %err, "bitrate change failed");
        }
    }

    pub fn set_fps(&mut self, fps: u32) {
        self.fps = effective_fps(fps, self.display_hz);
        // A software encoder cannot sustain more (the governor may go lower).
        if self.enc.h264.as_ref().is_some_and(|e| !e.info.hardware) {
            self.fps = self.fps.min(30);
        }
        if let Some(e) = self.enc.h264.as_mut() {
            e.set_fps(self.fps);
        }
    }

    /// (target fps, sustainable fps from the measured encode stage, display Hz).
    pub fn fps_info(&self) -> (u32, u32, u32) {
        let sustain = if self.stage_ms > 0.0 {
            (1000.0 / self.stage_ms).floor() as u32
        } else {
            self.fps
        };
        (self.fps, sustain.min(self.fps), self.display_hz)
    }

    /// Waits up to `wait` for screen changes and returns encoded frames (often
    /// none); finished frames of a pipelined encoder are collected as well.
    /// An error means the capture could not be brought back.
    pub fn next(&mut self, wait: Duration) -> Result<Vec<Encoded>> {
        if self.broken {
            let left = self.retry_at.saturating_duration_since(Instant::now());
            if !left.is_zero() {
                std::thread::sleep(left.min(wait));
                return Ok(Vec::new());
            }
            if let Err(e) = self.reopen() {
                return self.failed(e);
            }
            self.broken = false;
            self.reconfigured = true;
            tracing::info!(
                backend = self.cap.kind().as_str(),
                w = self.cap.width,
                h = self.cap.height,
                "capture opened again"
            );
            // The caller announces the new size before the first frame.
            return Ok(Vec::new());
        }
        match self.next_encoded(wait) {
            Ok(v) => Ok(v),
            Err(e) => self.failed(e),
        }
    }

    /// Something in the pipeline failed: open it again later, or give up
    /// (`Err`) when that has not helped for long.
    fn failed(&mut self, e: MediaError) -> Result<Vec<Encoded>> {
        let now = Instant::now();
        let n = self.failures.record(now);
        if n > MAX_REOPEN {
            return Err(e);
        }
        tracing::warn!(error = %e, n, "host capture failed: opening it again");
        // Three times: maybe the GPU encoder's driver.
        if n == 3 && self.pref == EncoderPref::Auto {
            tracing::warn!("using the software encoder from now on");
            self.pref = EncoderPref::Software;
        }
        self.broken = true;
        self.retry_at = now + reopen_wait(n);
        self.set_status(STATE_STARTING, "restarting screen capture");
        Ok(Vec::new())
    }

    /// The display changed: open capture and encoder for the new mode.
    fn display_changed(&mut self) {
        tracing::info!(old = ?self.mode, "display mode changed");
        // What did not work in the old mode may work in the new one.
        self.gdi_forced = super::capture::is_remote_session();
        self.dxgi_tries = DXGI_TRIES;
        self.broken = true;
        self.retry_at = Instant::now();
    }

    /// True once after size, codec, position or monitor list changed on
    /// their own ([`HostVideo::config`], [`HostVideo::desktop_rect`]).
    pub fn take_reconfigured(&mut self) -> bool {
        std::mem::take(&mut self.reconfigured)
    }

    fn next_encoded(&mut self, wait: Duration) -> Result<Vec<Encoded>> {
        let mut out: Vec<Encoded> = Vec::new();
        if self.codec == Codec::H264 {
            for f in self.enc.poll_h264()? {
                out.push(Encoded {
                    key: f.keyframe,
                    data: f.data,
                });
            }
        }
        // Frames still encoding: come back soon to collect them.
        let wait = if self.enc.h264_in_flight() {
            wait.min(Duration::from_millis(3))
        } else {
            wait
        };
        out.extend(self.next_frame(wait)?);
        Ok(out)
    }

    pub fn request_key(&mut self) {
        self.force_key = true;
        self.pending = true;
        self.hint_full = true;
        if self.codec == Codec::Tile
            && let Some(t) = self.enc.tile.as_mut()
        {
            t.reset();
        }
    }

    fn next_frame(&mut self, wait: Duration) -> Result<Vec<Encoded>> {
        // Lock screen / UAC prompt: the secure desktop is not capturable from the user session.
        if !input_desktop_accessible() {
            self.locked = true;
            self.set_status(
                STATE_SECURE_DESKTOP,
                "The remote PC shows the lock screen or a UAC prompt (secure desktop); the image returns when it is closed.",
            );
            std::thread::sleep(wait.min(Duration::from_millis(500)));
            return Ok(Vec::new());
        }
        if self.locked {
            self.locked = false;
            self.check_due = true;
            self.request_key();
        }
        if self.status.state == STATE_BLANK && self.last_check.elapsed() >= Duration::from_secs(1) {
            self.pending = true; // re-check a static black screen periodically
        }
        let interval = Duration::from_secs_f64(1.0 / f64::from(self.fps));
        let now = Instant::now();
        if now.saturating_duration_since(self.mode_checked) >= Duration::from_secs(1) {
            self.mode_checked = now;
            if display_mode(&self.cap.output.device_name) != self.mode {
                self.display_changed();
                return Ok(Vec::new());
            }
        }
        if self.cap.kind() == CaptureKind::Gdi
            && !self.gdi_forced
            && self.dxgi_tries > 0
            && self.opened_at.elapsed() >= DXGI_AGAIN
        {
            self.dxgi_tries -= 1;
            self.opened_at = now;
            if Capture::open(self.output, Some(CaptureKind::Dxgi), self.fps).is_ok() {
                tracing::info!("Desktop Duplication works again");
                self.broken = true;
                self.retry_at = now;
                return Ok(Vec::new());
            }
        }
        let mut w = wait;
        if self.pending {
            w = w.min(self.next_encode.saturating_duration_since(now));
        } else if !self.refined && self.codec == Codec::H264 {
            w = w.min((self.last_change + REFINE_AFTER).saturating_duration_since(now));
        }
        match self.cap.acquire(w)? {
            CaptureEvent::Frame { dirty, .. } => {
                self.frames += 1;
                if !self.pending {
                    self.pending_time = now_100ns();
                }
                self.pending = true;
                if self.hint.len() < 256 {
                    self.hint.extend_from_slice(&dirty);
                } else {
                    self.hint_full = true;
                }
                self.last_change = Instant::now();
                self.refined = false;
                self.lost_since = None;
            }
            CaptureEvent::Lost => {
                self.check_due = true;
                self.request_key();
                let since = *self.lost_since.get_or_insert(now);
                if now.saturating_duration_since(since) >= LOST_LIMIT {
                    self.lost_since = None;
                    return Err(MediaError::msg("capture", "the desktop image stays lost"));
                }
            }
            CaptureEvent::Resized { .. } => {
                self.display_changed();
                return Ok(Vec::new());
            }
            CaptureEvent::PointerOnly | CaptureEvent::Timeout => self.lost_since = None,
        }
        if self.frames == 0 && self.opened_at.elapsed() >= NO_FRAME_FALLBACK {
            if self.cap.kind() == CaptureKind::Dxgi && !self.gdi_forced {
                self.switch_to_gdi("Desktop Duplication delivered no image")?;
            } else {
                self.set_status(
                    STATE_UNAVAILABLE,
                    "The host cannot capture its screen (no image from DXGI or GDI).",
                );
            }
            return Ok(Vec::new());
        }
        let now = Instant::now();
        let refinement = !self.pending
            && !self.refined
            && self.codec == Codec::H264
            && now >= self.last_change + REFINE_AFTER;
        if !((self.pending && now >= self.next_encode) || refinement) {
            return Ok(Vec::new());
        }
        let src = self.cap.texture().clone();
        let recheck = if self.status.state == STATE_OK {
            Duration::from_secs(5)
        } else {
            Duration::from_secs(1)
        };
        if self.check_due || self.last_check.elapsed() >= recheck {
            self.check_due = false;
            self.last_check = Instant::now();
            // A picture that was fine: a few lines of it tell enough. The
            // whole frame is read back only when those are black.
            let black = (self.status.state != STATE_OK || self.enc.lines_black(&src)?) && {
                self.enc.read_bgra(&src)?;
                is_black(&self.enc.bgra)
            };
            if black {
                if self.cap.kind() == CaptureKind::Dxgi && !self.gdi_forced {
                    let since = *self.black_since.get_or_insert(now);
                    if now.saturating_duration_since(since) >= BLACK_FALLBACK {
                        self.black_since = None;
                        self.switch_to_gdi("Desktop Duplication returns black frames")?;
                    } else {
                        // Look again soon; the viewer keeps the last picture.
                        self.check_due = true;
                        self.pending = true;
                        self.next_encode = now + Duration::from_millis(100);
                    }
                    return Ok(Vec::new());
                }
                self.set_status(
                    STATE_BLANK,
                    "The remote screen is black: the session is minimised or disconnected (RDP), the display is off, or the PC is locked.",
                );
                self.pending = false;
                return Ok(Vec::new());
            }
            self.black_since = None;
            if self.status.state != STATE_OK {
                self.set_status(STATE_OK, "");
                self.request_key();
            }
        }
        if self.status.state != STATE_OK {
            self.pending = false;
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        match self.codec {
            Codec::H264 => {
                let time = if refinement {
                    now_100ns()
                } else {
                    self.pending_time
                };
                // Keyframes and the static-screen refinement get a bigger
                // budget for this one frame: sharp first image, sharp text.
                let boost = refinement || self.force_key;
                if boost && let Some(e) = self.enc.h264.as_mut() {
                    e.boost(true);
                }
                let t0 = Instant::now();
                let r = self.enc.encode_h264(&src, time, self.force_key);
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                self.stage_ms = if self.stage_ms == 0.0 {
                    ms
                } else {
                    self.stage_ms * 0.9 + ms * 0.1
                };
                if boost && let Some(e) = self.enc.h264.as_mut() {
                    e.boost(false);
                }
                for f in r? {
                    out.push(Encoded {
                        key: f.keyframe,
                        data: f.data,
                    });
                }
                self.force_key = false;
            }
            Codec::Tile => {
                let h = if self.hint_full {
                    None
                } else {
                    Some(self.hint.as_slice())
                };
                let key = self.force_key;
                if let Some(d) = self.enc.encode_tile(&src, h)? {
                    out.push(Encoded {
                        data: d.to_vec(),
                        key,
                    });
                }
                self.force_key = false;
            }
        }
        if refinement {
            self.refined = true;
        } else {
            self.pending = false;
            self.hint.clear();
            self.hint_full = false;
            self.next_encode = now + interval.mul_f64(0.8);
        }
        Ok(out)
    }

    pub fn encoder_name(&self) -> String {
        match (&self.codec, &self.enc.h264) {
            (Codec::H264, Some(h)) => h.info.name.clone(),
            _ => "tile (zstd)".into(),
        }
    }

    pub fn backend(&self) -> &'static str {
        self.cap.kind().as_str()
    }

    /// Monitors of this PC: (index, name, rect, primary).
    pub fn screens() -> Vec<ScreenInfo> {
        super::capture::outputs()
            .map(|v| {
                v.into_iter()
                    .map(|(o, _, _)| {
                        let r = o.rect;
                        (
                            o.index,
                            o.device_name,
                            (r.left, r.top, r.right, r.bottom),
                            r.left == 0 && r.top == 0,
                        )
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn output(&self) -> usize {
        self.output
    }

    fn reopen(&mut self) -> Result<()> {
        // The monitor may have been unplugged.
        if super::capture::outputs().is_ok_and(|v| !v.is_empty() && self.output >= v.len()) {
            tracing::warn!(output = self.output, "the captured monitor is gone");
            self.output = 0;
        }
        self.cap.release();
        let kind = if self.gdi_forced {
            Some(CaptureKind::Gdi)
        } else {
            None
        };
        self.cap = Capture::open(self.output, kind, self.fps)?;
        let (enc, codec, w, h) = build_encoder(
            &self.cap,
            self.want_codec,
            self.pref,
            self.fps,
            self.kbps,
            self.max_h,
            self._mf.is_some(),
        );
        self.enc = enc;
        self.codec = codec;
        self.enc_w = w;
        self.enc_h = h;
        self.mode = display_mode(&self.cap.output.device_name);
        self.display_hz = display_hz(&self.cap.output.device_name);
        self.lost_since = None;
        self.opened_at = Instant::now();
        self.frames = 0;
        self.check_due = true;
        self.request_key();
        Ok(())
    }

    /// Switches capture to another monitor (live).
    pub fn select_output(&mut self, index: usize) -> Result<()> {
        if index == self.output {
            return Ok(());
        }
        let old = self.output;
        self.output = index;
        self.gdi_forced = super::capture::is_remote_session();
        self.dxgi_tries = DXGI_TRIES;
        if let Err(e) = self.reopen() {
            self.output = old;
            self.reopen()?;
            return Err(e);
        }
        tracing::info!(output = index, "capture switched to another monitor");
        Ok(())
    }

    /// Encodes at `percent` of the monitor height (100 = native); returns true if it changed.
    pub fn set_scale(&mut self, percent: u32) -> Result<bool> {
        let p = percent.clamp(25, 100);
        let max_h = (p < 100).then(|| (self.cap.height * p / 100) & !1);
        if max_h == self.max_h {
            return Ok(false);
        }
        self.max_h = max_h;
        let (enc, codec, w, h) = build_encoder(
            &self.cap,
            self.want_codec,
            self.pref,
            self.fps,
            self.kbps,
            self.max_h,
            self._mf.is_some(),
        );
        self.enc = enc;
        self.codec = codec;
        self.enc_w = w;
        self.enc_h = h;
        self.request_key();
        Ok(true)
    }

    pub fn kbps(&self) -> u32 {
        self.kbps
    }
}

/// Renders `text` centred on a dark background (BGRA, `w`x`h`): shown by the
/// viewer instead of a dark window when the host has no image.
pub fn render_message(text: &str, w: u32, h: u32) -> Vec<u8> {
    use windows::Win32::Foundation::{COLORREF, RECT};
    use windows::Win32::Graphics::Gdi::*;
    let (wi, hi) = (w as i32, h as i32);
    let mut out = vec![0u8; (w * h * 4) as usize];
    unsafe {
        let dc = CreateCompatibleDC(None);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: wi,
                biHeight: -hi,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let Ok(bmp) = CreateDIBSection(Some(dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(dc);
            return out;
        };
        let old = SelectObject(dc, bmp.into());
        let px = std::slice::from_raw_parts_mut(bits.cast::<u8>(), out.len());
        for p in px.as_chunks_mut::<4>().0 {
            p.copy_from_slice(&[0x30, 0x2a, 0x26, 0xff]);
        }
        let face: Vec<u16> = "Segoe UI"
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let font = CreateFontW(
            -(hi / 24).max(14),
            0,
            0,
            0,
            400,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            windows::core::PCWSTR(face.as_ptr()),
        );
        let old_font = SelectObject(dc, font.into());
        SetBkMode(dc, TRANSPARENT);
        SetTextColor(dc, COLORREF(0x00e8e8e8));
        let mut s: Vec<u16> = text.encode_utf16().collect();
        let mut r = RECT {
            left: wi / 10,
            top: hi * 2 / 5,
            right: wi * 9 / 10,
            bottom: hi,
        };
        DrawTextW(dc, &mut s, &mut r, DT_CENTER | DT_WORDBREAK | DT_NOPREFIX);
        out.copy_from_slice(px);
        SelectObject(dc, old_font);
        SelectObject(dc, old);
        let _ = DeleteObject(font.into());
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(dc);
    }
    for p in out.as_chunks_mut::<4>().0 {
        p[3] = 0xff;
    }
    out
}

/// Viewer backends chosen from `[graphics]` (see the app's `graphics` module).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ViewerBackend {
    /// Present on WARP (software) instead of the GPU.
    pub warp: bool,
    /// Decode H.264 with D3D11VA.
    pub hw_decode: bool,
    /// Decode through DXVA2 (D3D9, frames read back), P2.11.
    pub dxva2: bool,
    /// DXGI adapter indices for the GPU path, best first: each is tried in
    /// turn, then WARP. Empty = the default adapter, then WARP.
    pub adapters: Vec<u32>,
}

static BACKEND: std::sync::Mutex<Option<ViewerBackend>> = std::sync::Mutex::new(None);
/// The viewer had to fall back to software (hardware init failed or the
/// device kept failing): read once by the UI (toast + persist).
static FELL_BACK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_backend(b: ViewerBackend) {
    super::bench::HW_DECODE.store(b.hw_decode, std::sync::atomic::Ordering::Relaxed);
    super::bench::DXVA2_DECODE.store(b.dxva2, std::sync::atomic::Ordering::Relaxed);
    if let Ok(mut g) = BACKEND.lock() {
        *g = Some(b);
    }
}

/// True once after a fallback to software presentation.
pub fn take_fallback() -> bool {
    FELL_BACK.swap(false, std::sync::atomic::Ordering::Relaxed)
}

/// Consecutive presentation failures before the session reports a fallback.
const FAIL_LIMIT: u32 = 5;

/// Controller side: decoder + window.
pub struct LiveViewer {
    dec: DecodeSide,
    codec: u8,
    configured: bool,
    title: String,
    failures: u32,
    restarted: Option<Instant>,
    restarts: u32,
    _mf: Option<MfGuard>,
    _com: ComGuard,
}

impl LiveViewer {
    pub fn new(title: &str) -> Result<Self> {
        let com = ComGuard::init_mta();
        let mf = MfGuard::start().ok();
        let b = BACKEND
            .lock()
            .ok()
            .and_then(|g| g.clone())
            .unwrap_or(ViewerBackend {
                warp: false,
                hw_decode: true,
                dxva2: false,
                adapters: Vec::new(),
            });
        // The fallback chain: the chosen adapter, the next ones, then WARP.
        let hw = || -> Result<(super::d3d::Gpu, Renderer)> {
            if b.adapters.is_empty() {
                let gpu = d3d::create_device(None)?;
                let r = Renderer::new(&gpu, title, 1280, 760)?;
                return Ok((gpu, r));
            }
            let all = d3d::adapters()?;
            let mut last = None;
            for i in &b.adapters {
                let Some((a, info)) = all.iter().find(|(_, info)| info.index == *i) else {
                    continue;
                };
                let r = d3d::create_device(Some((a, info.index)))
                    .and_then(|gpu| Renderer::new(&gpu, title, 1280, 760).map(|r| (gpu, r)));
                match r {
                    Ok(x) => return Ok(x),
                    Err(e) => {
                        tracing::warn!(adapter = %info.name, error = %e, "adapter failed: trying the next");
                        last = Some(e);
                    }
                }
            }
            Err(last.unwrap_or_else(|| MediaError::msg("viewer", "no listed adapter present")))
        };
        let (gpu, renderer) = if b.warp {
            let g = d3d::create_warp()?;
            let r = Renderer::new(&g, title, 1280, 760)?;
            (g, r)
        } else {
            match hw() {
                Ok(x) => x,
                Err(e) => {
                    tracing::warn!(error = %e, "hardware presentation failed: WARP fallback");
                    FELL_BACK.store(true, std::sync::atomic::Ordering::Relaxed);
                    let g = d3d::create_warp()?;
                    let r = Renderer::new(&g, title, 1280, 760)?;
                    (g, r)
                }
            }
        };
        Renderer::set_keyboard_capture(true);
        Ok(LiveViewer {
            dec: DecodeSide {
                gpu,
                h264: None,
                tile: TileDecoder::new(),
                renderer: Some(renderer),
                w: 0,
                h: 0,
                fps: 30,
            },
            codec: 0,
            configured: false,
            title: title.to_owned(),
            failures: 0,
            restarted: None,
            restarts: 0,
            _mf: mf,
            _com: com,
        })
    }

    pub fn hwnd(&self) -> isize {
        self.dec.renderer.as_ref().map_or(0, Renderer::hwnd_raw)
    }

    pub fn toggle_fullscreen(&self) -> bool {
        self.dec
            .renderer
            .as_ref()
            .is_some_and(Renderer::toggle_fullscreen)
    }

    pub fn screenshot(&mut self, path: std::path::PathBuf) {
        if let Some(r) = self.dec.renderer.as_mut() {
            r.request_screenshot(path);
        }
    }

    pub fn configure(&mut self, codec: u8, w: u32, h: u32, fps: u32) -> Result<()> {
        // First image (or a new monitor/size): size the window for it.
        if (w, h) != (self.dec.w, self.dec.h)
            && let Some(r) = &self.dec.renderer
        {
            r.fit_window(w, h);
        }
        self.codec = codec;
        self.dec.w = w;
        self.dec.h = h;
        self.dec.fps = fps.max(1);
        self.dec.tile = TileDecoder::new();
        if codec == CODEC_H264 {
            self.dec.start_h264()?;
        } else {
            self.dec.h264 = None;
        }
        self.configured = true;
        Ok(())
    }

    pub fn frame(&mut self, data: &[u8]) -> Result<()> {
        if !self.configured {
            return Ok(());
        }
        let mut times = Vec::new();
        let r = match self.codec {
            CODEC_H264 => self.dec.h264_frame(data, now_100ns(), &mut times),
            _ => self.dec.tile_frame(data),
        };
        // Device lost / driver trouble frame after frame: report a fallback
        // (the next session presents on WARP).
        if r.is_err() {
            self.failures += 1;
            self.restart_decoder();
            if self.failures == FAIL_LIMIT {
                tracing::warn!("presentation keeps failing: falling back to software next time");
                FELL_BACK.store(true, std::sync::atomic::Ordering::Relaxed);
            }
        } else {
            self.failures = 0;
            self.restarts = 0;
        }
        r
    }

    /// A frame could not be decoded (or shown): start the decoder over at
    /// most once a second; the next keyframe continues the picture. After
    /// three attempts in a row without the GPU.
    fn restart_decoder(&mut self) {
        let now = Instant::now();
        if self.codec != CODEC_H264
            || self
                .restarted
                .is_some_and(|t| now.saturating_duration_since(t) < Duration::from_secs(1))
        {
            return;
        }
        self.restarted = Some(now);
        self.restarts += 1;
        if self.restarts == 3 {
            tracing::warn!("H.264 decoding keeps failing: software decoder");
            super::bench::HW_DECODE.store(false, std::sync::atomic::Ordering::Relaxed);
            super::bench::DXVA2_DECODE.store(false, std::sync::atomic::Ordering::Relaxed);
        }
        if let Err(e) = self.dec.start_h264() {
            tracing::warn!(error = %e, "decoder restart failed");
        }
    }

    /// Processes window messages: `None` once closed, else captured input.
    pub fn pump(&mut self) -> Option<Vec<ViewerInput>> {
        let open = self.dec.renderer.as_mut().is_some_and(Renderer::pump);
        open.then(Renderer::take_input)
    }

    pub fn set_cursor(&mut self, id: u64) {
        Renderer::set_cursor_id(id);
    }

    /// Shows a text screen (host has no image) instead of the last/dark frame.
    pub fn show_message(&mut self, text: &str) {
        let (w, h) = (960u32, 540u32);
        let img = render_message(text, w, h);
        if let Some(r) = self.dec.renderer.as_mut()
            && let Err(e) = r.present_memory(&img, super::convert::FORMAT_BGRA, w, h)
        {
            tracing::warn!(error = %e, "status screen");
        }
    }

    /// Shows a ready BGRA image (UI overlay card) instead of the video.
    pub fn show_image(&mut self, bgra: &[u8], w: u32, h: u32) {
        if let Some(r) = self.dec.renderer.as_mut()
            && let Err(e) = r.present_memory(bgra, super::convert::FORMAT_BGRA, w, h)
        {
            tracing::warn!(error = %e, "overlay image");
        }
    }

    pub fn set_title(&self, title: &str) {
        if let Some(r) = &self.dec.renderer {
            r.set_title(title);
        }
    }

    pub fn set_status(&mut self, status: &str) {
        if let Some(r) = &self.dec.renderer {
            r.set_title(&format!("{} — {status}", self.title));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        FAILURE_WINDOW, FailureCount, MAX_FPS, MAX_REOPEN, effective_fps, is_black, reopen_wait,
    };
    use std::time::{Duration, Instant};

    /// The requested rate is honoured up to the display refresh: 60 on a
    /// 60 Hz screen, 120 on a 144 Hz one, never above MAX_FPS; a broken
    /// refresh report still allows 30.
    #[test]
    fn fps_follows_request_within_display_refresh() {
        assert_eq!(effective_fps(60, 60), 60);
        assert_eq!(effective_fps(120, 60), 60);
        assert_eq!(effective_fps(120, 144), 120);
        assert_eq!(effective_fps(240, 240), MAX_FPS);
        assert_eq!(effective_fps(48, 60), 48);
        assert_eq!(effective_fps(60, 1), 30);
        assert_eq!(effective_fps(0, 60), 1);
    }

    /// Failures close together are counted up to the limit; a quiet minute
    /// starts the count again. Waits between attempts grow, then stay.
    #[test]
    fn capture_failures_are_counted_in_a_window() {
        let t = Instant::now();
        let mut c = FailureCount::default();
        for i in 1..=MAX_REOPEN + 2 {
            assert_eq!(c.record(t + Duration::from_secs(u64::from(i))), i);
        }
        let later = t + Duration::from_secs(u64::from(MAX_REOPEN) + 2) + FAILURE_WINDOW;
        assert_eq!(c.record(later + Duration::from_secs(1)), 1);
        assert_eq!(c.record(later + Duration::from_secs(2)), 2);
        let w: Vec<_> = (1..=10).map(reopen_wait).collect();
        assert!(w.windows(2).all(|p| p[0] <= p[1]));
        assert_eq!(w[0], Duration::from_millis(200));
        assert_eq!(w[9], Duration::from_secs(3));
    }

    #[test]
    fn black_detection() {
        let black = vec![0u8; 4 * 1000];
        assert!(is_black(&black));
        let mut desk = vec![0u8; 4 * 1000];
        // A dark desktop with some content (taskbar, text) is not "black".
        for (i, p) in desk.chunks_mut(4).enumerate() {
            if i % 5 == 0 {
                p.copy_from_slice(&[40, 40, 40, 255]);
            }
        }
        assert!(!is_black(&desk));
    }
}
