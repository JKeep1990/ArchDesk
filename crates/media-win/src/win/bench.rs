//! `ArchDesk --bench-loopback`: capture -> convert -> encode -> decode ->
//! present in one process, with a 1 Hz CSV resource log (ROADMAP M1).
//!
//! Measured latency is "frame acquired from the capture API" -> "Present()
//! returned" (or "decoded" without a window). It excludes display scan-out,
//! so it is a lower bound of glass-to-glass latency (measured in M2).

use std::fmt;
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{D3D11_BOX, ID3D11Texture2D};

use super::capture::{Capture, CaptureEvent, CaptureKind};
use super::convert::{self, FORMAT_BGRA, FORMAT_NV12, TexturePool, VideoConverter};
use super::d3d::{self, Gpu};
use super::decoder::{DecodedImage, H264Decoder};
use super::encoder::{EncInput, EncoderParams, EncoderPref, H264Encoder};
use super::metrics::{Sample, Sampler};
use super::render::Renderer;
use super::synthetic::Synthetic;
use super::{ComGuard, MediaError, MfGuard, Result, fit_even, now_100ns, ticks_to_duration};
use crate::cpuconv;
use crate::stats::{Latency, LatencySummary};
use crate::tile::{Rect, TileDecoder, TileEncoder};

#[derive(Debug, Clone, PartialEq)]
pub enum Source {
    /// Capture monitor `output` (`capture = None`: DXGI, else GDI fallback).
    Desktop {
        output: usize,
        capture: Option<CaptureKind>,
    },
    /// Synthetic scrolling pattern (independent of screen content).
    Synthetic {
        width: u32,
        height: u32,
        /// DXGI adapter index (default 0); lets every GPU's encoder be tested.
        adapter: Option<u32>,
        /// Stop changing after this time (simulates a static screen).
        static_after: Option<Duration>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264,
    Tile,
}

impl Codec {
    pub fn as_str(self) -> &'static str {
        match self {
            Codec::H264 => "h264",
            Codec::Tile => "tile",
        }
    }
}

#[derive(Debug, Clone)]
pub struct BenchOptions {
    pub source: Source,
    pub codec: Codec,
    pub encoder: EncoderPref,
    /// Default: 30 (hardware) / 15 (software, ARCHITECTURE §3.5).
    pub fps: Option<u32>,
    pub bitrate_kbps: u32,
    /// Default: native (hardware) / 720 (software).
    pub max_height: Option<u32>,
    pub duration: Duration,
    pub render: bool,
    pub csv: Option<PathBuf>,
    /// At 1/3 of the run: bitrate / 4 in place; at 2/3: H.264 -> tile -> H.264.
    pub switch_test: bool,
    pub refine_after: Duration,
    pub gpu_metrics: bool,
}

impl Default for BenchOptions {
    fn default() -> Self {
        BenchOptions {
            source: Source::Desktop {
                output: 0,
                capture: None,
            },
            codec: Codec::H264,
            encoder: EncoderPref::Auto,
            fps: None,
            bitrate_kbps: 4000,
            max_height: None,
            duration: Duration::from_secs(30),
            render: true,
            csv: None,
            switch_test: false,
            refine_after: Duration::from_millis(300),
            gpu_metrics: true,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct BitrateSwitch {
    pub from_kbps: u32,
    pub to_kbps: u32,
    pub call_us: u128,
    pub measured_before_kbps: f64,
    pub measured_after_kbps: f64,
    pub encoder_recreated: bool,
}

#[derive(Debug, Clone, Default)]
pub struct CodecSwitch {
    pub h264_to_tile_ms: Option<f64>,
    pub tile_to_h264_ms: Option<f64>,
}

#[derive(Debug, Clone, Default)]
pub struct BenchReport {
    pub source: String,
    pub capture_adapter: String,
    pub encoder: String,
    pub encoder_hw: bool,
    pub encoder_d3d: bool,
    pub decoder_dxva: bool,
    pub codec: String,
    pub enc_width: u32,
    pub enc_height: u32,
    pub fps: u32,
    pub seconds: f64,
    pub captured: u64,
    pub pointer_updates: u64,
    pub access_lost: u64,
    pub encoded: u64,
    pub refinements: u64,
    pub decoded: u64,
    pub presented: u64,
    pub bytes: u64,
    pub latency: LatencySummary,
    /// Convert + encode call (H.264: until the encoded frame is returned).
    pub stage_encode: LatencySummary,
    /// Decode + present call.
    pub stage_decode: LatencySummary,
    pub cpu_avg_total_pct: f64,
    pub cpu_max_total_pct: f64,
    pub private_mb_max: f64,
    pub working_set_mb_max: f64,
    pub gpu_avg: Vec<(String, f64)>,
    pub bitrate_switch: Option<BitrateSwitch>,
    pub codec_switch: Option<CodecSwitch>,
    pub warnings: Vec<String>,
}

impl fmt::Display for BenchReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "== ArchDesk loopback benchmark ==")?;
        writeln!(
            f,
            "source        : {} (adapter: {})",
            self.source, self.capture_adapter
        )?;
        writeln!(
            f,
            "codec         : {} {}x{} @{} fps; encoder: {} [{}{}]; decoder: {}",
            self.codec,
            self.enc_width,
            self.enc_height,
            self.fps,
            self.encoder,
            if self.encoder_hw {
                "hardware"
            } else {
                "software"
            },
            if self.encoder_d3d { ", zero-copy" } else { "" },
            if self.decoder_dxva {
                "DXVA"
            } else {
                "software"
            },
        )?;
        writeln!(
            f,
            "frames        : captured {}, pointer-only {}, encoded {}, refinement {}, decoded {}, presented {}, access-lost {}",
            self.captured,
            self.pointer_updates,
            self.encoded,
            self.refinements,
            self.decoded,
            self.presented,
            self.access_lost
        )?;
        let kbps = if self.seconds > 0.0 {
            self.bytes as f64 * 8.0 / 1000.0 / self.seconds
        } else {
            0.0
        };
        writeln!(
            f,
            "bitrate       : {kbps:.0} kbit/s average over {:.1} s",
            self.seconds
        )?;
        writeln!(
            f,
            "latency       : p50 {:.1} ms, p95 {:.1} ms, p99 {:.1} ms, max {:.1} ms ({} frames; capture -> present)",
            self.latency.p50_ms,
            self.latency.p95_ms,
            self.latency.p99_ms,
            self.latency.max_ms,
            self.latency.count
        )?;
        writeln!(
            f,
            "stages        : convert+encode p50 {:.1} / p95 {:.1} ms; decode+present p50 {:.1} / p95 {:.1} ms",
            self.stage_encode.p50_ms,
            self.stage_encode.p95_ms,
            self.stage_decode.p50_ms,
            self.stage_decode.p95_ms
        )?;
        writeln!(
            f,
            "cpu           : avg {:.2}% / max {:.2}% of all cores; private {:.1} MB, working set {:.1} MB (max)",
            self.cpu_avg_total_pct,
            self.cpu_max_total_pct,
            self.private_mb_max,
            self.working_set_mb_max
        )?;
        if !self.gpu_avg.is_empty() {
            let g: Vec<String> = self
                .gpu_avg
                .iter()
                .map(|(k, v)| format!("{k} {v:.1}%"))
                .collect();
            writeln!(f, "gpu (avg)     : {}", g.join(", "))?;
        }
        if let Some(b) = &self.bitrate_switch {
            writeln!(
                f,
                "bitrate switch: {} -> {} kbit/s in {} us (encoder re-created: {}); measured {:.0} -> {:.0} kbit/s",
                b.from_kbps,
                b.to_kbps,
                b.call_us,
                b.encoder_recreated,
                b.measured_before_kbps,
                b.measured_after_kbps
            )?;
        }
        if let Some(c) = &self.codec_switch {
            let ms = |v: Option<f64>| {
                v.map(|x| format!("{x:.1} ms"))
                    .unwrap_or_else(|| "n/a".into())
            };
            writeln!(
                f,
                "codec switch  : h264 -> tile {}, tile -> h264 (encoder re-init + keyframe) {}",
                ms(c.h264_to_tile_ms),
                ms(c.tile_to_h264_ms)
            )?;
        }
        for w in &self.warnings {
            writeln!(f, "warning       : {w}")?;
        }
        Ok(())
    }
}

enum Src {
    Desktop(Capture),
    Synthetic(Synthetic),
}

impl Src {
    fn texture(&self) -> &ID3D11Texture2D {
        match self {
            Src::Desktop(c) => c.texture(),
            Src::Synthetic(s) => s.texture(),
        }
    }

    fn size(&self) -> (u32, u32) {
        match self {
            Src::Desktop(c) => (c.width, c.height),
            Src::Synthetic(s) => (s.width, s.height),
        }
    }
}

/// Encoder side: conversion + H.264 or tile encoder.
/// Rows sampled by [`EncodeSide::lines_black`].
const LINES: u32 = 16;

pub(crate) struct EncodeSide {
    gpu: Gpu,
    src_w: u32,
    src_h: u32,
    w: u32,
    h: u32,
    conv: Option<VideoConverter>,
    pool: Option<TexturePool>,
    staging_nv12: Option<ID3D11Texture2D>,
    staging_bgra: Option<ID3D11Texture2D>,
    lines: Option<(ID3D11Texture2D, ID3D11Texture2D)>,
    pub(crate) h264: Option<H264Encoder>,
    pub(crate) tile: Option<TileEncoder>,
    nv12: Vec<u8>,
    pub(crate) bgra: Vec<u8>,
    tile_out: Vec<u8>,
    /// Number of H.264 encoder instances created (proves in-place bitrate changes).
    creations: u32,
}

/// Memory saver: NV12 pool of two textures instead of four.
pub static LEAN_POOL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn nv12_pool_len() -> usize {
    if LEAN_POOL.load(std::sync::atomic::Ordering::Relaxed) {
        2
    } else {
        4
    }
}

impl EncodeSide {
    pub(crate) fn new(gpu: &Gpu, src: (u32, u32), enc: (u32, u32)) -> Self {
        let conv = match VideoConverter::new(gpu, src, FORMAT_BGRA, enc, FORMAT_NV12) {
            Ok(c) => Some(c),
            Err(e) => {
                tracing::warn!(error = %e, "GPU colour conversion unavailable, using CPU conversion");
                None
            }
        };
        EncodeSide {
            gpu: gpu.clone(),
            src_w: src.0,
            src_h: src.1,
            w: enc.0,
            h: enc.1,
            conv,
            pool: None,
            staging_nv12: None,
            staging_bgra: None,
            lines: None,
            h264: None,
            tile: None,
            nv12: Vec::new(),
            bgra: Vec::new(),
            tile_out: Vec::new(),
            creations: 0,
        }
    }

    pub(crate) fn start_h264(&mut self, pref: EncoderPref, fps: u32, kbps: u32) -> Result<()> {
        self.h264 = None;
        let params = EncoderParams {
            width: self.w,
            height: self.h,
            fps,
            bitrate_kbps: kbps,
        };
        let enc = H264Encoder::create(pref, Some(&self.gpu), params)?;
        if self.conv.is_some() && self.pool.is_none() {
            self.pool = Some(TexturePool::new(
                &self.gpu,
                self.w,
                self.h,
                FORMAT_NV12,
                nv12_pool_len(),
            )?);
        }
        if !enc.info.d3d_input && self.staging_nv12.is_none() && self.conv.is_some() {
            self.staging_nv12 = Some(convert::texture(
                &self.gpu,
                self.w,
                self.h,
                FORMAT_NV12,
                true,
            )?);
        }
        self.h264 = Some(enc);
        self.creations += 1;
        Ok(())
    }

    pub(crate) fn read_bgra(&mut self, src: &ID3D11Texture2D) -> Result<()> {
        if self.staging_bgra.is_none() {
            self.staging_bgra = Some(convert::texture(
                &self.gpu,
                self.src_w,
                self.src_h,
                FORMAT_BGRA,
                true,
            )?);
        }
        let st = self.staging_bgra.clone().unwrap_or_else(|| unreachable!());
        convert::read_back(
            &self.gpu,
            &st,
            src,
            self.src_w,
            self.src_h,
            FORMAT_BGRA,
            &mut self.bgra,
        )
    }

    /// Are a few lines spread over the picture all black? Copies [`LINES`]
    /// rows instead of the whole frame.
    pub(crate) fn lines_black(&mut self, src: &ID3D11Texture2D) -> Result<bool> {
        if self.lines.is_none() {
            let t = |staging| convert::texture(&self.gpu, self.src_w, LINES, FORMAT_BGRA, staging);
            self.lines = Some((t(false)?, t(true)?));
        }
        let (rows, st) = self.lines.clone().unwrap_or_else(|| unreachable!());
        for i in 0..LINES {
            let y = (self.src_h * (2 * i + 1) / (2 * LINES)).min(self.src_h - 1);
            let row = D3D11_BOX {
                left: 0,
                top: y,
                front: 0,
                right: self.src_w,
                bottom: y + 1,
                back: 1,
            };
            // SAFETY: both textures belong to this device; the box is inside
            // the source and row `i` inside the small texture.
            unsafe {
                self.gpu
                    .context
                    .CopySubresourceRegion(&rows, 0, 0, i, 0, src, 0, Some(&row));
            }
        }
        let mut px = Vec::new();
        convert::read_back(
            &self.gpu,
            &st,
            &rows,
            self.src_w,
            LINES,
            FORMAT_BGRA,
            &mut px,
        )?;
        Ok(super::live::is_black(&px))
    }

    /// Finished H.264 frames of a pipelined encoder (no new input).
    pub(crate) fn poll_h264(&mut self) -> Result<Vec<super::encoder::EncodedFrame>> {
        match self.h264.as_mut() {
            Some(e) => e.poll(),
            None => Ok(Vec::new()),
        }
    }

    pub(crate) fn h264_in_flight(&self) -> bool {
        self.h264.as_ref().is_some_and(|e| e.in_flight() > 0)
    }

    /// Encodes the current source frame with H.264.
    pub(crate) fn encode_h264(
        &mut self,
        src: &ID3D11Texture2D,
        time: i64,
        key: bool,
    ) -> Result<Vec<super::encoder::EncodedFrame>> {
        let d3d_input = self.h264.as_ref().is_some_and(|e| e.info.d3d_input);
        let full_src = RECT {
            left: 0,
            top: 0,
            right: self.src_w as i32,
            bottom: self.src_h as i32,
        };
        let full_dst = RECT {
            left: 0,
            top: 0,
            right: self.w as i32,
            bottom: self.h as i32,
        };
        if let (Some(conv), Some(pool)) = (self.conv.as_mut(), self.pool.as_mut()) {
            let tex = pool.next_texture();
            conv.blt(src, 0, full_src, &tex, full_dst)?;
            if d3d_input {
                let enc = self
                    .h264
                    .as_mut()
                    .ok_or_else(|| MediaError::msg("encode", "no encoder"))?;
                return enc.encode(EncInput::Texture(&tex), time, key);
            }
            let st = self
                .staging_nv12
                .clone()
                .ok_or_else(|| MediaError::msg("encode", "no staging"))?;
            convert::read_back(
                &self.gpu,
                &st,
                &tex,
                self.w,
                self.h,
                FORMAT_NV12,
                &mut self.nv12,
            )?;
        } else {
            self.read_bgra(src)?;
            self.nv12.resize((self.w * self.h * 3 / 2) as usize, 0);
            cpuconv::bgra_to_nv12(
                &self.bgra,
                self.src_w as usize * 4,
                self.src_w as usize,
                self.src_h as usize,
                &mut self.nv12,
                self.w as usize,
                self.h as usize,
            );
        }
        let enc = self
            .h264
            .as_mut()
            .ok_or_else(|| MediaError::msg("encode", "no encoder"))?;
        enc.encode(EncInput::Nv12(&self.nv12), time, key)
    }

    /// Encodes the current source frame with the tile codec (native resolution).
    pub(crate) fn encode_tile(
        &mut self,
        src: &ID3D11Texture2D,
        hint: Option<&[Rect]>,
    ) -> Result<Option<&[u8]>> {
        self.read_bgra(src)?;
        if self.tile.is_none() {
            self.tile = Some(
                TileEncoder::new(self.src_w as usize, self.src_h as usize, 1)
                    .map_err(|e| MediaError::msg("tile encoder", e.to_string()))?,
            );
        }
        let Some(t) = self.tile.as_mut() else {
            unreachable!()
        };
        let r = t
            .encode(
                &self.bgra,
                self.src_w as usize * 4,
                hint,
                &mut self.tile_out,
            )
            .map_err(|e| MediaError::msg("tile encode", e.to_string()))?;
        Ok(r.map(|_| self.tile_out.as_slice()))
    }
}

pub(crate) struct DecodeSide {
    pub(crate) gpu: Gpu,
    pub(crate) h264: Option<H264Decoder>,
    pub(crate) tile: TileDecoder,
    pub(crate) renderer: Option<Renderer>,
    pub(crate) w: u32,
    pub(crate) h: u32,
    pub(crate) fps: u32,
}

/// P2.11: decode through DXVA2 (D3D9, read back) instead (live::set_backend).
pub(crate) static DXVA2_DECODE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Decode with D3D11VA when possible (live::set_backend).
pub(crate) static HW_DECODE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(true);

impl DecodeSide {
    pub(crate) fn start_h264(&mut self) -> Result<()> {
        self.h264 = None;
        // DXVA (D3D11VA) unless the graphics settings ask for software decode.
        if DXVA2_DECODE.load(std::sync::atomic::Ordering::Relaxed) {
            match H264Decoder::new_dxva2(self.w, self.h, self.fps) {
                Ok(d) => {
                    self.h264 = Some(d);
                    return Ok(());
                }
                Err(e) => {
                    tracing::warn!(error = %e, "DXVA2 decode unavailable, using D3D11VA/software")
                }
            }
        }
        let gpu = HW_DECODE
            .load(std::sync::atomic::Ordering::Relaxed)
            .then_some(&self.gpu);
        self.h264 = Some(H264Decoder::new(gpu, self.w, self.h, self.fps)?);
        Ok(())
    }

    /// Decodes and presents; returns how many frames were shown (or decoded without a window)
    /// and the sample times of those frames.
    pub(crate) fn h264_frame(
        &mut self,
        data: &[u8],
        time: i64,
        out_times: &mut Vec<i64>,
    ) -> Result<()> {
        let Some(dec) = self.h264.as_mut() else {
            return Err(MediaError::msg("decode", "no decoder"));
        };
        for f in dec.decode(data, time)? {
            if let Some(r) = self.renderer.as_mut() {
                match &f.image {
                    DecodedImage::Texture { texture, slice, .. } => {
                        r.present_texture(texture, *slice, FORMAT_NV12, self.w, self.h)?;
                    }
                    DecodedImage::Memory(bytes) => {
                        // Software decode: coded size may exceed the display size.
                        let (cw, ch) = (f.coded_width as usize, f.coded_height as usize);
                        let (w, h) = (self.w as usize, self.h as usize);
                        if cw == w && ch == h {
                            r.present_memory(bytes, FORMAT_NV12, self.w, self.h)?;
                        } else {
                            let mut crop = Vec::with_capacity(w * h * 3 / 2);
                            for row in 0..h {
                                crop.extend_from_slice(&bytes[row * cw..row * cw + w]);
                            }
                            for row in 0..h / 2 {
                                let o = cw * ch + row * cw;
                                crop.extend_from_slice(&bytes[o..o + w]);
                            }
                            r.present_memory(&crop, FORMAT_NV12, self.w, self.h)?;
                        }
                    }
                }
            }
            out_times.push(f.time);
        }
        Ok(())
    }

    pub(crate) fn tile_frame(&mut self, data: &[u8]) -> Result<()> {
        self.tile
            .decode(data)
            .map_err(|e| MediaError::msg("tile decode", e.to_string()))?;
        if let Some(r) = self.renderer.as_mut() {
            let (w, h) = self.tile.size();
            r.present_memory(self.tile.frame(), FORMAT_BGRA, w as u32, h as u32)?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct Second {
    captured: u64,
    pointer: u64,
    encoded: u64,
    refinements: u64,
    bytes: u64,
    decoded: u64,
    latency: Latency,
}

const CSV_HEADER: &str = "t_s,cpu_total_pct,cpu_core_pct,private_mb,working_set_mb,gpu_3d_pct,gpu_videoencode_pct,gpu_videodecode_pct,gpu_videoprocessing_pct,gpu_copy_pct,gpu_other_max_pct,captured,pointer_updates,encoded,refinements,kbps,decoded,lat_p50_ms,lat_p95_ms,lat_max_ms,codec,encoder,target_kbps";

fn csv_row(t: f64, s: &Sample, sec: &Second, codec: Codec, encoder: &str, target: u32) -> String {
    let l = sec.latency.summary();
    format!(
        "{t:.1},{:.3},{:.2},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{:.1},{},{},{},{},{:.0},{},{:.2},{:.2},{:.2},{},{},{}",
        s.cpu_total_pct,
        s.cpu_core_pct,
        s.private_mb,
        s.working_set_mb,
        s.gpu_engine("3D"),
        s.gpu_engine("VideoEncode"),
        s.gpu_engine("VideoDecode"),
        s.gpu_engine("VideoProcessing"),
        s.gpu_engine("Copy"),
        s.gpu_other_max(),
        sec.captured,
        sec.pointer,
        sec.encoded,
        sec.refinements,
        sec.bytes as f64 * 8.0 / 1000.0,
        sec.decoded,
        l.p50_ms,
        l.p95_ms,
        l.max_ms,
        codec.as_str(),
        encoder.replace(',', " "),
        target
    )
}

/// `--mem-report` host half: private bytes (MB) after each subsystem of a
/// `w`x`h` host session (D3D device, source, encoder, frames); the encoded
/// frames go to `frames_out` for [`mem_report_viewer`].
pub fn mem_report_host(
    w: u32,
    h: u32,
    pref: EncoderPref,
    frames_out: &std::path::Path,
) -> Result<Vec<(String, f64)>> {
    let mb = || super::metrics::memory().0 as f64 / (1024.0 * 1024.0);
    let _com = ComGuard::init_mta();
    let _mf = super::MfGuard::start()?;
    let mut out = vec![("baseline (process + Media Foundation)".to_owned(), mb())];
    let gpu = d3d::create_device(None)?;
    out.push((format!("D3D11 device ({})", gpu.info.name), mb()));
    let mut src = Synthetic::new(&gpu, w, h)?;
    out.push(("source texture (stands in for capture)".into(), mb()));
    let mut enc = EncodeSide::new(&gpu, (w, h), (w, h));
    out.push(("colour converter (video processor)".into(), mb()));
    enc.start_h264(pref, 30, 4000)?;
    let name = enc
        .h264
        .as_ref()
        .map(|e| e.info.name.clone())
        .unwrap_or_default();
    out.push((format!("encoder + NV12 pool ({name})"), mb()));
    let mut file = Vec::new();
    for i in 0..60 {
        src.next_frame();
        let tex = src.texture().clone();
        let mut got = enc.encode_h264(&tex, i64::from(i) * 333_333, i == 0)?;
        if i == 0 {
            out.push(("first frame encoded".into(), mb()));
        }
        got.extend(enc.poll_h264()?);
        for f in got {
            file.extend_from_slice(&f.time.to_le_bytes());
            file.extend_from_slice(&(f.data.len() as u32).to_le_bytes());
            file.extend_from_slice(&f.data);
        }
    }
    out.push(("60 frames encoded".into(), mb()));
    std::fs::write(frames_out, file).map_err(|e| MediaError::msg("mem report", e.to_string()))?;
    Ok(out)
}

/// The controller half of `--mem-report`: decodes and presents the frames of
/// [`mem_report_host`] in a viewer window (separate process, like a session).
pub fn mem_report_viewer(
    w: u32,
    h: u32,
    frames_in: &std::path::Path,
) -> Result<Vec<(String, f64)>> {
    let mb = || super::metrics::memory().0 as f64 / (1024.0 * 1024.0);
    let data =
        std::fs::read(frames_in).map_err(|e| MediaError::msg("mem report", e.to_string()))?;
    let _com = ComGuard::init_mta();
    let _mf = super::MfGuard::start()?;
    let mut out = vec![("baseline (process + Media Foundation)".to_owned(), mb())];
    let gpu = d3d::create_device(None)?;
    out.push((format!("D3D11 device ({})", gpu.info.name), mb()));
    let renderer = Renderer::new(&gpu, "ArchDesk memory report", w.min(1280), h.min(720))?;
    out.push(("viewer window + swap chain".into(), mb()));
    let mut dec = DecodeSide {
        gpu: gpu.clone(),
        h264: None,
        tile: TileDecoder::new(),
        renderer: Some(renderer),
        w,
        h,
        fps: 30,
    };
    dec.start_h264()?;
    out.push(("H.264 decoder".into(), mb()));
    let mut times = Vec::new();
    let mut at = 0;
    while at + 12 <= data.len() {
        let time = i64::from_le_bytes(data[at..at + 8].try_into().unwrap_or_default());
        let len = u32::from_le_bytes(data[at + 8..at + 12].try_into().unwrap_or_default()) as usize;
        at += 12;
        let Some(f) = data.get(at..at + len) else {
            break;
        };
        at += len;
        dec.h264_frame(f, time, &mut times)?;
        if times.len() == 1 && out.len() == 4 {
            out.push(("first frame decoded/presented".into(), mb()));
        }
    }
    out.push((format!("{} frames decoded/presented", times.len()), mb()));
    drop(dec);
    drop(gpu);
    out.push(("after release (leak check)".into(), mb()));
    Ok(out)
}
/// Runs the loopback benchmark.
pub fn run(opts: &BenchOptions) -> Result<BenchReport> {
    let _com = ComGuard::init_mta();
    let mut report = BenchReport::default();
    let mf = MfGuard::start();
    if let Err(e) = &mf {
        report.warnings.push(format!("{e}; using the tile codec"));
    }

    let mut src = match &opts.source {
        Source::Desktop { output, capture } => {
            let fps_hint = opts.fps.unwrap_or(30);
            let c = Capture::open(*output, *capture, fps_hint)?;
            report.source = format!(
                "desktop output {} '{}' via {}",
                output,
                c.output.device_name,
                c.kind().as_str()
            );
            Src::Desktop(c)
        }
        Source::Synthetic {
            width,
            height,
            adapter,
            ..
        } => {
            let gpu = match adapter {
                Some(i) => {
                    let list = d3d::adapters()?;
                    let (a, info) =
                        list.iter()
                            .find(|(_, info)| info.index == *i)
                            .ok_or_else(|| {
                                MediaError::msg("synthetic", format!("adapter {i} does not exist"))
                            })?;
                    d3d::create_device(Some((a, info.index)))?
                }
                None => d3d::create_device(None)?,
            };
            report.source = format!("synthetic {width}x{height}");
            Src::Synthetic(Synthetic::new(&gpu, *width, *height)?)
        }
    };
    let gpu = match &src {
        Src::Desktop(c) => c.gpu.clone(),
        Src::Synthetic(s) => s.gpu(),
    };
    report.capture_adapter = format!(
        "{} [{} {:04X}:{:04X}]",
        gpu.info.name,
        gpu.info.vendor_name(),
        gpu.info.vendor_id,
        gpu.info.device_id
    );

    let sw = opts.encoder == EncoderPref::Software;
    let fps = opts.fps.unwrap_or(if sw { 15 } else { 30 }).clamp(1, 240);
    let max_h = opts.max_height.or(if sw { Some(720) } else { None });
    let (src_w, src_h) = src.size();
    let (enc_w, enc_h) = fit_even(src_w, src_h, max_h);
    let mut codec = if mf.is_ok() { opts.codec } else { Codec::Tile };
    let mut target_kbps = opts.bitrate_kbps.max(100);

    log_mem("source ready");
    let mut enc = EncodeSide::new(&gpu, (src_w, src_h), (enc_w, enc_h));
    if codec == Codec::H264
        && let Err(e) = enc.start_h264(opts.encoder, fps, target_kbps)
    {
        report.warnings.push(format!(
            "no usable H.264 encoder ({e}); falling back to the tile codec"
        ));
        codec = Codec::Tile;
    }

    log_mem("encoder ready");
    let dec_gpu = d3d::create_device(None)?;
    let renderer = if opts.render {
        Some(Renderer::new(
            &dec_gpu,
            "ArchDesk loopback (excluded from capture)",
            1280,
            760,
        )?)
    } else {
        None
    };
    let mut dec = DecodeSide {
        gpu: dec_gpu,
        h264: None,
        tile: TileDecoder::new(),
        renderer,
        w: enc_w,
        h: enc_h,
        fps,
    };
    if codec == Codec::H264 {
        dec.start_h264()?;
    }
    report.decoder_dxva = dec.h264.as_ref().is_some_and(|d| d.hardware);
    log_mem("decoder ready");
    let enc_name = |e: &EncodeSide, c: Codec| match (c, &e.h264) {
        (Codec::H264, Some(h)) => h.info.name.clone(),
        _ => "tile (zstd)".to_string(),
    };
    if let Some(h) = &enc.h264 {
        report.encoder_hw = h.info.hardware;
        report.encoder_d3d = h.info.d3d_input;
    }
    report.encoder = enc_name(&enc, codec);
    report.codec = codec.as_str().into();
    report.enc_width = if codec == Codec::H264 { enc_w } else { src_w };
    report.enc_height = if codec == Codec::H264 { enc_h } else { src_h };
    report.fps = fps;

    let mut csv = match &opts.csv {
        Some(p) => {
            let mut f = std::io::BufWriter::new(
                std::fs::File::create(p)
                    .map_err(|e| MediaError::msg("metrics csv", e.to_string()))?,
            );
            let _ = writeln!(f, "{CSV_HEADER}");
            let _ = f.flush();
            Some(f)
        }
        None => None,
    };
    let sampler = Sampler::start(opts.gpu_metrics, Duration::from_secs(1));
    let mut last_sample = Sample::default();
    let mut samples: Vec<Sample> = Vec::new();
    let mut per_second_kbps: Vec<(f64, f64)> = Vec::new();

    let interval = Duration::from_secs_f64(1.0 / f64::from(fps));
    let start = Instant::now();
    let mut next_tick = start + Duration::from_secs(1);
    let mut next_encode = start;
    let mut next_synth = start;
    let mut pending = false;
    let mut pending_time = 0i64;
    let mut hint: Vec<Rect> = Vec::new();
    let mut hint_full = false;
    let mut last_change = start;
    let mut refined = true;
    let mut force_key = true;
    let mut sec = Second::default();
    let mut total_latency = Latency::default();
    let mut stage_encode = Latency::default();
    // Same 1 ms timer resolution as a live host session (frame pacing).
    let _timer = super::live::TimerResolution::new();
    let mut stage_decode = Latency::default();
    let mut decoded_times = Vec::new();

    // Switch test state.
    let mut bitrate_switch_done = !opts.switch_test || codec != Codec::H264;
    let mut codec_switch_stage = if opts.switch_test && codec == Codec::H264 {
        0
    } else {
        3
    };
    let mut switch_started: Option<Instant> = None;
    let mut codec_switch = CodecSwitch::default();
    let mut bitrate_switch = BitrateSwitch::default();
    let mut creations_at_switch = 0u32;
    let switch1_at = start + opts.duration / 3;
    let switch2_at = start + opts.duration * 2 / 3;

    loop {
        if let Some(r) = dec.renderer.as_mut()
            && !r.pump()
        {
            break;
        }
        let now = Instant::now();
        if now.duration_since(start) >= opts.duration {
            break;
        }

        // --- switch test -------------------------------------------------
        if !bitrate_switch_done && now >= switch1_at {
            bitrate_switch_done = true;
            let to = (target_kbps / 4).max(100);
            let t0 = Instant::now();
            creations_at_switch = enc.creations;
            if let Some(e) = enc.h264.as_mut() {
                match e.set_bitrate(to) {
                    Ok(()) => {
                        bitrate_switch = BitrateSwitch {
                            from_kbps: target_kbps,
                            to_kbps: to,
                            call_us: t0.elapsed().as_micros(),
                            ..Default::default()
                        };
                        tracing::info!(from = target_kbps, to, "bitrate changed in place");
                        target_kbps = to;
                    }
                    Err(e) => report.warnings.push(format!("bitrate change failed: {e}")),
                }
            }
        }
        if codec_switch_stage == 0 && now >= switch2_at {
            bitrate_switch.encoder_recreated = enc.creations != creations_at_switch;
            codec_switch_stage = 1;
            switch_started = Some(Instant::now());
            codec = Codec::Tile;
            if let Some(t) = enc.tile.as_mut() {
                t.reset();
            }
            pending = true;
            pending_time = now_100ns();
            hint_full = true;
        }

        // --- source --------------------------------------------------------
        let mut wait = Duration::from_millis(250);
        if pending {
            wait = wait.min(next_encode.saturating_duration_since(now));
        } else if !refined && codec == Codec::H264 {
            wait = wait.min((last_change + opts.refine_after).saturating_duration_since(now));
        }
        wait = wait.min(next_tick.saturating_duration_since(now));
        if enc.h264_in_flight() {
            wait = wait.min(Duration::from_millis(2)); // pipelined frames to collect
        }
        match &mut src {
            Src::Desktop(cap) => match cap.acquire(wait)? {
                CaptureEvent::Frame { dirty, .. } => {
                    sec.captured += 1;
                    report.captured += 1;
                    if !pending {
                        pending_time = now_100ns();
                    }
                    pending = true;
                    if hint.len() < 256 {
                        hint.extend_from_slice(&dirty);
                    } else {
                        hint_full = true;
                    }
                    last_change = Instant::now();
                    refined = false;
                }
                CaptureEvent::PointerOnly => {
                    sec.pointer += 1;
                    report.pointer_updates += 1;
                }
                CaptureEvent::Lost => {
                    report.access_lost += 1;
                    force_key = true;
                }
                CaptureEvent::Resized { .. } => {
                    report
                        .warnings
                        .push("output resolution changed during the run; benchmark stopped".into());
                    break;
                }
                CaptureEvent::Timeout => {}
            },
            Src::Synthetic(s) => {
                let frozen = match &opts.source {
                    Source::Synthetic {
                        static_after: Some(d),
                        ..
                    } => start.elapsed() >= *d,
                    _ => false,
                };
                let t = Instant::now();
                if frozen {
                    // Static screen: the loop just idles (like a blocked AcquireNextFrame).
                    std::thread::sleep(wait);
                } else if t < next_synth {
                    std::thread::sleep((next_synth - t).min(wait));
                }
                if !frozen && Instant::now() >= next_synth {
                    next_synth += interval;
                    if next_synth < Instant::now() {
                        next_synth = Instant::now() + interval;
                    }
                    s.next_frame();
                    sec.captured += 1;
                    report.captured += 1;
                    pending = true;
                    pending_time = now_100ns();
                    hint_full = true;
                    last_change = Instant::now();
                    refined = false;
                }
            }
        }

        // --- pipelined encoder: frames that finished meanwhile ----------------
        if codec == Codec::H264 && enc.h264_in_flight() {
            decoded_times.clear();
            for f in enc.poll_h264()? {
                sec.bytes += f.data.len() as u64;
                report.bytes += f.data.len() as u64;
                let t1 = Instant::now();
                dec.h264_frame(&f.data, f.time, &mut decoded_times)?;
                stage_decode.push(t1.elapsed());
            }
            let t_done = now_100ns();
            for &t in &decoded_times {
                let lat = ticks_to_duration(t_done.saturating_sub(t));
                sec.latency.push(lat);
                total_latency.push(lat);
                sec.decoded += 1;
                report.decoded += 1;
            }
        }

        // --- encode / decode / present --------------------------------------
        let now = Instant::now();
        let refinement =
            !pending && !refined && codec == Codec::H264 && now >= last_change + opts.refine_after;
        if (pending && now >= next_encode) || refinement {
            let time = if refinement {
                now_100ns()
            } else {
                pending_time
            };
            let src_tex = src.texture().clone();
            decoded_times.clear();
            match codec {
                Codec::H264 => {
                    let t0 = Instant::now();
                    let frames = enc.encode_h264(&src_tex, time, force_key)?;
                    stage_encode.push(t0.elapsed());
                    force_key = false;
                    for f in &frames {
                        sec.bytes += f.data.len() as u64;
                        report.bytes += f.data.len() as u64;
                        let t1 = Instant::now();
                        dec.h264_frame(&f.data, f.time, &mut decoded_times)?;
                        stage_decode.push(t1.elapsed());
                    }
                }
                Codec::Tile => {
                    let h = if hint_full {
                        None
                    } else {
                        Some(hint.as_slice())
                    };
                    let t0 = Instant::now();
                    let encoded = enc.encode_tile(&src_tex, h)?.map(<[u8]>::to_vec);
                    stage_encode.push(t0.elapsed());
                    if let Some(data) = encoded {
                        sec.bytes += data.len() as u64;
                        report.bytes += data.len() as u64;
                        let t1 = Instant::now();
                        dec.tile_frame(&data)?;
                        stage_decode.push(t1.elapsed());
                        decoded_times.push(time);
                    }
                }
            }
            sec.encoded += 1;
            report.encoded += 1;
            if refinement {
                refined = true;
                sec.refinements += 1;
                report.refinements += 1;
            } else {
                pending = false;
                hint.clear();
                hint_full = false;
                // Minimum spacing of 0.8 interval: caps the rate without making a frame that
                // arrives slightly early wait for a fixed grid (phase-locked waiting would add
                // up to one frame interval of latency).
                next_encode = now + interval.mul_f64(0.8);
            }
            let t_done = now_100ns();
            for &t in &decoded_times {
                // Refinement frames re-encode an old image: not a latency sample.
                if !refinement {
                    let lat = ticks_to_duration(t_done.saturating_sub(t));
                    sec.latency.push(lat);
                    total_latency.push(lat);
                }
                sec.decoded += 1;
                report.decoded += 1;
            }

            // Codec switch bookkeeping.
            if !decoded_times.is_empty() {
                if codec_switch_stage == 1 && codec == Codec::Tile {
                    codec_switch.h264_to_tile_ms =
                        switch_started.map(|s| s.elapsed().as_secs_f64() * 1000.0);
                    // Immediately switch back: re-create encoder + decoder, keyframe.
                    codec_switch_stage = 2;
                    switch_started = Some(Instant::now());
                    codec = Codec::H264;
                    enc.start_h264(opts.encoder, fps, target_kbps)?;
                    dec.start_h264()?;
                    force_key = true;
                    pending = true;
                    pending_time = now_100ns();
                    next_encode = Instant::now();
                } else if codec_switch_stage == 2 && codec == Codec::H264 {
                    codec_switch.tile_to_h264_ms =
                        switch_started.map(|s| s.elapsed().as_secs_f64() * 1000.0);
                    codec_switch_stage = 3;
                }
            }
        }

        // --- 1 Hz metrics ----------------------------------------------------
        if Instant::now() >= next_tick {
            next_tick += Duration::from_secs(1);
            if next_tick < Instant::now() {
                next_tick = Instant::now() + Duration::from_secs(1);
            }
            if let Some(s) = sampler.latest() {
                last_sample = s;
            }
            let s = last_sample.clone();
            let t = start.elapsed().as_secs_f64();
            let kbps = sec.bytes as f64 * 8.0 / 1000.0;
            per_second_kbps.push((t, kbps));
            if let Some(f) = csv.as_mut() {
                let _ = writeln!(
                    f,
                    "{}",
                    csv_row(t, &s, &sec, codec, &enc_name(&enc, codec), target_kbps)
                );
                let _ = f.flush();
            }
            if let Some(r) = dec.renderer.as_ref() {
                let l = sec.latency.summary();
                r.set_title(&format!(
                    "ArchDesk loopback - {} {:.0} kbit/s, {} fps, p95 {:.1} ms, CPU {:.1}%",
                    codec.as_str(),
                    kbps,
                    sec.decoded,
                    l.p95_ms,
                    s.cpu_total_pct
                ));
            }
            tracing::debug!(
                t,
                cpu = s.cpu_total_pct,
                kbps,
                encoded = sec.encoded,
                "tick"
            );
            samples.push(s);
            sec = Second::default();
        }
    }

    report.seconds = start.elapsed().as_secs_f64();
    report.presented = dec.renderer.as_ref().map(|r| r.presented).unwrap_or(0);
    report.latency = total_latency.summary();
    report.stage_encode = stage_encode.summary();
    report.stage_decode = stage_decode.summary();
    // Skip the first second (start-up allocations) for CPU statistics.
    let steady: Vec<&Sample> = samples.iter().skip(1).collect();
    if !steady.is_empty() {
        report.cpu_avg_total_pct =
            steady.iter().map(|s| s.cpu_total_pct).sum::<f64>() / steady.len() as f64;
        report.cpu_max_total_pct = steady.iter().map(|s| s.cpu_total_pct).fold(0.0, f64::max);
        let mut engines: std::collections::BTreeMap<String, f64> = Default::default();
        for s in &steady {
            for (k, v) in &s.gpu {
                *engines.entry(k.clone()).or_default() += v;
            }
        }
        report.gpu_avg = engines
            .into_iter()
            .map(|(k, v)| (k, v / steady.len() as f64))
            .filter(|(_, v)| *v >= 0.05)
            .collect();
    }
    report.private_mb_max = samples.iter().map(|s| s.private_mb).fold(0.0, f64::max);
    report.working_set_mb_max = samples.iter().map(|s| s.working_set_mb).fold(0.0, f64::max);

    if opts.switch_test && bitrate_switch.to_kbps > 0 {
        let sw_t = opts.duration.as_secs_f64() / 3.0;
        let avg = |a: f64, b: f64| {
            let v: Vec<f64> = per_second_kbps
                .iter()
                .filter(|(t, _)| *t > a && *t <= b)
                .map(|(_, k)| *k)
                .collect();
            if v.is_empty() {
                0.0
            } else {
                v.iter().sum::<f64>() / v.len() as f64
            }
        };
        bitrate_switch.measured_before_kbps = avg(2.0, sw_t);
        bitrate_switch.measured_after_kbps = avg(sw_t + 1.5, 2.0 * sw_t);
        report.bitrate_switch = Some(bitrate_switch);
    }
    if opts.switch_test {
        report.codec_switch = Some(codec_switch);
    }
    Ok(report)
}

fn log_mem(stage: &str) {
    let (private, ws) = super::metrics::memory();
    tracing::info!(
        stage,
        private_mb = private / (1024 * 1024),
        working_set_mb = ws / (1024 * 1024),
        "memory"
    );
}
