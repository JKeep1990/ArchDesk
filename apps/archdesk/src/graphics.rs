//! Graphics backend selection: `[graphics]` settings + the machine's
//! capability report -> the backends actually used. Pure logic (tested with
//! mocked reports); the Win32 side applies it ([`apply`]).
//!
//! Renderer extension point: the UI paints through `ui::gfx` (Direct2D on a
//! software or hardware DC render target). A Vulkan renderer is planned
//! behind the same interface (`Renderer` = paint(scene) -> surface); it is
//! listed as "planned" in Settings and not selectable yet.

use archdesk_config::config::GraphicsConfig;
use archdesk_media_win::win::gpuinfo::{AdapterCaps, GpuReport};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decode {
    Software,
    D3d11va,
    /// DXVA2 / D3D9 with read back (explicit `video_decode = "dxva2"` only).
    Dxva2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Present {
    /// D3D11 on WARP (software), still a flip swap chain: works everywhere.
    Software,
    /// Flip swap chain on the GPU.
    Hardware,
}

/// What is used, and why something was not.
#[derive(Debug, Clone, PartialEq)]
pub struct Effective {
    pub ui_hardware: bool,
    /// Adapter index for the hardware UI renderer (and the best adapter).
    pub adapter: Option<usize>,
    /// Adapter for video decode + presentation; `chain` = the fallback
    /// order after it (then software / WARP).
    pub video: Option<usize>,
    pub chain: Vec<usize>,
    pub decode: Decode,
    pub present: Present,
    pub notes: Vec<String>,
}

fn level(l: Option<&str>) -> u32 {
    let Some(l) = l else { return 0 };
    let mut it = l.split('_').filter_map(|x| x.parse::<u32>().ok());
    it.next().unwrap_or(0) * 10 + it.next().unwrap_or(0)
}

fn usable(a: &AdapterCaps) -> bool {
    !a.software && level(a.d3d11.as_deref()) >= 100
}

/// A discrete GPU (own video memory); integrated GPUs and APUs report at
/// most 512 MB of dedicated memory (usually 128).
pub fn is_discrete(a: &AdapterCaps) -> bool {
    !a.software && a.dedicated_mb > 512
}

/// Usable adapters, best first: discrete before integrated, then more
/// dedicated memory, then the higher feature level (ties: DXGI order).
pub fn ranked(r: &GpuReport) -> Vec<usize> {
    let mut v: Vec<usize> = (0..r.adapters.len())
        .filter(|i| usable(&r.adapters[*i]))
        .collect();
    v.sort_by_key(|i| {
        let a = &r.adapters[*i];
        std::cmp::Reverse((is_discrete(a), a.dedicated_mb, level(a.d3d11.as_deref())))
    });
    v
}

/// The adapter for hardware paths: the configured one by name if usable,
/// else the best one ([`ranked`]).
pub fn pick_adapter(r: &GpuReport, wanted: &str) -> Option<usize> {
    if !wanted.trim().is_empty()
        && let Some(i) = r
            .adapters
            .iter()
            .position(|a| a.name.eq_ignore_ascii_case(wanted.trim()) && usable(a))
    {
        return Some(i);
    }
    ranked(r).first().copied()
}

/// Content up to this many pixels counts as "1080p or less".
pub const SMALL_VIDEO_PX: u64 = 1920 * 1080;

/// The video (decode + presentation) adapter. Hybrid laptops: with the
/// software UI, automatic adapter choice and video of 1080p or less, the
/// integrated GPU decodes (it can, at a fraction of the power; the discrete
/// GPU stays idle). Otherwise the best adapter.
pub fn video_adapter(
    r: &GpuReport,
    cfg: &GraphicsConfig,
    best: Option<usize>,
    ui_hardware: bool,
    video_px: u64,
) -> Option<usize> {
    let b = best?;
    if ui_hardware
        || !cfg.adapter.trim().is_empty()
        || video_px > SMALL_VIDEO_PX
        || !is_discrete(&r.adapters[b])
    {
        return best;
    }
    ranked(r)
        .into_iter()
        .find(|i| !is_discrete(&r.adapters[*i]) && r.adapters[*i].h264_decode)
        .or(best)
}

/// Chooses the backends. `recent_crash`: the last run crashed (or the
/// renderer fell back): everything optional goes to software.
pub fn choose(r: &GpuReport, cfg: &GraphicsConfig, recent_crash: bool) -> Effective {
    choose_for(r, cfg, recent_crash, SMALL_VIDEO_PX)
}

/// [`choose`] for video of `video_px` pixels (the hybrid decode rule).
pub fn choose_for(
    r: &GpuReport,
    cfg: &GraphicsConfig,
    recent_crash: bool,
    video_px: u64,
) -> Effective {
    let mut notes = Vec::new();
    let best = pick_adapter(r, &cfg.adapter);
    let ui_wants_hw = cfg.ui_renderer.eq_ignore_ascii_case("hardware");
    let video = video_adapter(r, cfg, best, ui_wants_hw, video_px);
    // Decode and presentation share one device: its decode support counts.
    let adapter = best;
    if adapter.is_none() {
        notes.push("no hardware Direct3D 10+ adapter: software rendering".into());
    }
    if r.remote_session {
        notes.push("remote desktop session: software rendering".into());
    }
    let hw_ok = adapter.is_some() && !r.remote_session && !recent_crash;
    if recent_crash {
        notes.push("the last run crashed: hardware paths disabled".into());
    }
    let ui_hardware = cfg.ui_renderer.eq_ignore_ascii_case("hardware") && hw_ok;
    let present = match cfg.presentation.as_str() {
        "software" => Present::Software,
        "hardware" if hw_ok => Present::Hardware,
        "hardware" => {
            notes.push("hardware presentation not possible: software".into());
            Present::Software
        }
        _ if hw_ok => Present::Hardware,
        _ => Present::Software,
    };
    let can_va =
        hw_ok && present == Present::Hardware && video.is_some_and(|i| r.adapters[i].h264_decode);
    let decode = match cfg.video_decode.as_str() {
        "software" => Decode::Software,
        // P2.11: explicit only; frames come back to system memory, so any
        // presentation works (falls back to D3D11VA/software at runtime).
        "dxva2" if hw_ok && r.adapters.iter().any(|a| a.h264_decode) => Decode::Dxva2,
        "dxva2" => {
            notes.push("DXVA2 decode needs a GPU with H.264 decode: software".into());
            Decode::Software
        }
        "d3d11va" if !can_va => {
            notes.push("D3D11VA decode not available here: software".into());
            Decode::Software
        }
        _ if can_va => Decode::D3d11va,
        _ => Decode::Software,
    };
    let hw_video = present == Present::Hardware;
    let mut chain = Vec::new();
    if hw_video {
        chain.extend(video);
        chain.extend(ranked(r).into_iter().filter(|i| Some(*i) != video));
    }
    Effective {
        ui_hardware,
        adapter: if ui_hardware || hw_video {
            adapter
        } else {
            None
        },
        video: if hw_video { video } else { None },
        chain,
        decode,
        present,
        notes,
    }
}

impl Effective {
    /// The effective adapter in words: "NVIDIA GTX 1650 (discrete, 4096 MB)",
    /// plus the video adapter when the hybrid rule picked another one.
    pub fn adapter_text(&self, r: &GpuReport) -> String {
        let name = |i: Option<usize>| {
            i.and_then(|i| r.adapters.get(i))
                .map_or("WARP (software)".to_owned(), |a| {
                    format!(
                        "{} ({}, {} MB)",
                        a.name,
                        if is_discrete(a) {
                            "discrete"
                        } else {
                            "integrated"
                        },
                        a.dedicated_mb
                    )
                })
        };
        let main = if self.ui_hardware {
            self.adapter
        } else {
            self.video
        };
        let mut s = name(main);
        if self.ui_hardware && self.video.is_some() && self.video != self.adapter {
            s.push_str(&format!("; video: {}", name(self.video)));
        }
        s
    }

    /// One line for About / `--stats`.
    pub fn summary(&self, r: &GpuReport) -> String {
        let name = self
            .video
            .or(self.adapter)
            .and_then(|i| r.adapters.get(i))
            .map_or("WARP".to_owned(), |a| a.name.clone());
        format!(
            "ui={} present={} decode={} adapter={name}",
            if self.ui_hardware {
                "hardware"
            } else {
                "software"
            },
            match self.present {
                Present::Software => "software(WARP)",
                Present::Hardware => "flip",
            },
            match self.decode {
                Decode::Software => "software",
                Decode::D3d11va => "D3D11VA",
                Decode::Dxva2 => "DXVA2",
            }
        )
    }
}

static REPORT: std::sync::OnceLock<GpuReport> = std::sync::OnceLock::new();
static SUMMARY: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

/// The machine's report (probed once per process, in a child process so the
/// UI never maps the user-mode drivers of every GPU: ~100 MB on hybrid laptops).
pub fn report() -> &'static GpuReport {
    REPORT.get_or_init(|| probe_isolated().unwrap_or_else(archdesk_media_win::win::gpuinfo::probe))
}

/// Runs `ArchDesk.exe --gpu-probe-wire` without a window and parses its output.
fn probe_isolated() -> Option<GpuReport> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let exe = std::env::current_exe().ok()?;
    let out = std::process::Command::new(exe)
        .arg("--gpu-probe-wire")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    GpuReport::from_wire(&String::from_utf8_lossy(&out.stdout))
}

/// The effective backends in one line ("" before [`apply`]).
pub fn summary() -> String {
    SUMMARY.lock().map(|s| s.clone()).unwrap_or_default()
}

/// [`summary`], or `fallback` before the first [`apply`].
pub fn summary_or(fallback: &str) -> String {
    let s = summary();
    if s.is_empty() {
        fallback.to_owned()
    } else {
        format!("In use: {s}")
    }
}

static PROBING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The report when it is ready; starts probing in the background otherwise
/// (Settings opens without waiting for device creation / Vulkan).
pub fn report_if_ready() -> Option<&'static GpuReport> {
    if let Some(r) = REPORT.get() {
        return Some(r);
    }
    if !PROBING.swap(true, std::sync::atomic::Ordering::SeqCst) {
        let _ = std::thread::Builder::new()
            .name("gpu-probe".into())
            .spawn(|| {
                let _com = archdesk_media_win::win::ComGuard::init_mta();
                let _ = report();
                // A start-up with the default settings: the best adapter now.
                let pending = PENDING.lock().ok().and_then(|mut p| p.take());
                if let Some((cfg, crash)) = pending {
                    apply(&cfg, crash);
                }
                // Repaint the settings window with the results.
                crate::ui::theme_mgr::broadcast();
            });
    }
    None
}

/// Short capability line for Settings ("" while probing).
pub fn report_brief() -> String {
    let Some(r) = report_if_ready() else {
        return String::new();
    };
    let gpus: Vec<String> = r
        .adapters
        .iter()
        .filter(|a| !a.software)
        .map(|a| {
            format!(
                "{} (D3D11 {}, D3D12 {}{})",
                a.name,
                a.d3d11.as_deref().unwrap_or("-"),
                a.d3d12.as_deref().unwrap_or("-"),
                if a.h264_decode { ", H.264 decode" } else { "" }
            )
        })
        .collect();
    let hw_enc = r.encoders.iter().filter(|e| e.1).count();
    format!(
        "{} \u{00b7} WARP {} \u{00b7} {hw_enc} hardware H.264 encoder(s) \u{00b7} Vulkan {}",
        if gpus.is_empty() {
            "no GPU".into()
        } else {
            gpus.join("; ")
        },
        if r.warp { "yes" } else { "no" },
        r.vulkan.as_ref().map_or("no".into(), |v| v.0.clone()),
    )
}

/// Applied once the background probe finishes ([`apply_fast`]).
static PENDING: std::sync::Mutex<Option<(GraphicsConfig, bool)>> = std::sync::Mutex::new(None);

/// Applies `[graphics]` without waiting for the probe when it is the
/// default (start-up stays fast: the default GPU with WARP fallback, software
/// UI); the best adapter replaces it as soon as the background probe is done.
pub fn apply_fast(cfg: &GraphicsConfig, recent_crash: bool) {
    if *cfg == GraphicsConfig::default() && !recent_crash && REPORT.get().is_none() {
        crate::ui::gfx::set_hardware(false);
        archdesk_media_win::win::live::set_backend(archdesk_media_win::win::live::ViewerBackend {
            warp: false,
            hw_decode: true,
            dxva2: false,
            adapters: Vec::new(),
        });
        if let Ok(mut g) = SUMMARY.lock() {
            *g = "ui=software present=auto(default GPU, WARP fallback) decode=auto".into();
        }
        if let Ok(mut p) = PENDING.lock() {
            *p = Some((cfg.clone(), recent_crash));
        }
        let _ = report_if_ready();
    } else {
        apply(cfg, recent_crash);
    }
}

/// Pixels of the primary screen (the video is shown at most this large).
fn screen_px() -> u64 {
    use windows_sys::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
    // SAFETY: plain queries.
    let (w, h) = unsafe { (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN)) };
    if w <= 0 || h <= 0 {
        SMALL_VIDEO_PX
    } else {
        w as u64 * h as u64
    }
}

/// The effective choice for `cfg` on this machine (Settings), or None
/// while probing.
pub fn effective_for(cfg: &GraphicsConfig) -> Option<(Effective, &'static GpuReport)> {
    let r = report_if_ready()?;
    Some((choose_for(r, cfg, false, screen_px()), r))
}

/// Applies `[graphics]`: UI render target type, viewer presentation and decode.
pub fn apply(cfg: &GraphicsConfig, recent_crash: bool) -> Effective {
    if let Ok(mut p) = PENDING.lock() {
        *p = None;
    }
    let r = report();
    let e = choose_for(r, cfg, recent_crash, screen_px());
    crate::ui::gfx::set_hardware(e.ui_hardware);
    archdesk_media_win::win::live::set_backend(archdesk_media_win::win::live::ViewerBackend {
        warp: e.present == Present::Software,
        hw_decode: e.decode == Decode::D3d11va,
        dxva2: e.decode == Decode::Dxva2,
        adapters: e
            .chain
            .iter()
            .filter_map(|i| r.adapters.get(*i).map(|a| a.dxgi_index))
            .collect(),
    });
    let s = format!("{} [{}]", e.summary(r), e.adapter_text(r));
    tracing::info!(graphics = %s, notes = ?e.notes, "graphics backends");
    if let Ok(mut g) = SUMMARY.lock() {
        *g = s;
    }
    e
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu(name: &str, sw: bool, fl: &str, mb: u64, va: bool) -> AdapterCaps {
        AdapterCaps {
            name: name.into(),
            software: sw,
            d3d11: (!fl.is_empty()).then(|| fl.into()),
            dedicated_mb: mb,
            h264_decode: va,
            ..Default::default()
        }
    }

    fn report(adapters: Vec<AdapterCaps>, remote: bool) -> GpuReport {
        GpuReport {
            adapters,
            warp: true,
            remote_session: remote,
            ..Default::default()
        }
    }

    #[test]
    fn default_is_software_ui() {
        let r = report(vec![gpu("RTX", false, "12_1", 8192, true)], false);
        let e = choose(&r, &GraphicsConfig::default(), false);
        assert!(!e.ui_hardware, "UI renders in software by default");
        assert_eq!(e.present, Present::Hardware);
        assert_eq!(e.decode, Decode::D3d11va);
    }

    #[test]
    fn no_gpu_old_gpu_and_rdp_fall_back() {
        let hw = GraphicsConfig {
            ui_renderer: "hardware".into(),
            presentation: "hardware".into(),
            video_decode: "d3d11va".into(),
            ..Default::default()
        };
        for r in [
            report(
                vec![gpu("Microsoft Basic Render Driver", true, "11_1", 0, false)],
                false,
            ),
            report(vec![gpu("Old", false, "9_3", 128, false)], false),
            report(vec![gpu("Intel UHD", false, "12_1", 128, true)], true),
            report(Vec::new(), false),
        ] {
            let e = choose(&r, &hw, false);
            assert!(!e.ui_hardware, "{r:?}");
            assert_eq!(e.present, Present::Software);
            assert_eq!(e.decode, Decode::Software);
            assert!(!e.notes.is_empty());
        }
    }

    #[test]
    fn hybrid_picks_the_dedicated_gpu_and_honours_a_name() {
        let r = report(
            vec![
                gpu("Intel UHD 630", false, "12_1", 128, true),
                gpu("NVIDIA GTX 1650", false, "12_1", 4096, true),
            ],
            false,
        );
        let mut c = GraphicsConfig {
            ui_renderer: "hardware".into(),
            ..Default::default()
        };
        let e = choose(&r, &c, false);
        assert!(e.ui_hardware);
        assert_eq!(e.adapter, Some(1));
        c.adapter = "intel uhd 630".into();
        assert_eq!(choose(&r, &c, false).adapter, Some(0));
        // iGPU only.
        let r = report(vec![gpu("Intel UHD", false, "12_1", 128, true)], false);
        assert_eq!(choose(&r, &c, false).adapter, Some(0));
    }

    #[test]
    fn auto_ranks_discrete_memory_then_level() {
        // DXGI order puts the iGPU first (as on most laptops).
        let r = report(
            vec![
                gpu("Intel UHD 630", false, "12_1", 128, true),
                gpu("AMD APU", false, "12_1", 512, true),
                gpu("GTX 1050", false, "12_1", 2048, true),
                gpu("RTX 3060", false, "11_0", 6144, true),
                gpu("Basic Render", true, "12_1", 0, false),
            ],
            false,
        );
        assert_eq!(ranked(&r), vec![3, 2, 1, 0], "discrete, memory, level");
        let r2 = report(
            vec![
                gpu("A", false, "11_0", 4096, true),
                gpu("B", false, "12_1", 4096, true),
            ],
            false,
        );
        assert_eq!(pick_adapter(&r2, ""), Some(1), "same memory: newer level");
        // Hardware UI: everything on the best GPU; the chain falls back
        // through the others (WARP after them).
        let c = GraphicsConfig {
            ui_renderer: "hardware".into(),
            ..Default::default()
        };
        let e = choose(&r, &c, false);
        assert_eq!((e.adapter, e.video), (Some(3), Some(3)));
        assert_eq!(e.chain, vec![3, 2, 1, 0]);
        assert!(e.adapter_text(&r).starts_with("RTX 3060 (discrete"));
    }

    #[test]
    fn hybrid_decodes_small_video_on_the_igpu() {
        let r = report(
            vec![
                gpu("Intel UHD 630", false, "12_1", 128, true),
                gpu("NVIDIA GTX 1650", false, "12_1", 4096, true),
            ],
            false,
        );
        let c = GraphicsConfig::default();
        let e = choose_for(&r, &c, false, SMALL_VIDEO_PX);
        assert_eq!(e.video, Some(0), "1080p, software UI: iGPU");
        assert_eq!(e.chain, vec![0, 1], "then the dGPU, then WARP");
        assert_eq!(e.decode, Decode::D3d11va);
        assert!(e.summary(&r).ends_with("adapter=Intel UHD 630"));
        // 4K, a named adapter or the hardware UI: the best GPU.
        assert_eq!(choose_for(&r, &c, false, 3840 * 2160).video, Some(1));
        let named = GraphicsConfig {
            adapter: "NVIDIA GTX 1650".into(),
            ..Default::default()
        };
        assert_eq!(choose_for(&r, &named, false, SMALL_VIDEO_PX).video, Some(1));
        // An iGPU without H.264 decode does not take the video.
        let mut r2 = r.clone();
        r2.adapters[0].h264_decode = false;
        assert_eq!(choose_for(&r2, &c, false, SMALL_VIDEO_PX).video, Some(1));
        // Software presentation: no adapter, empty chain.
        let sw = GraphicsConfig {
            presentation: "software".into(),
            ..Default::default()
        };
        let e = choose(&r, &sw, false);
        assert!(e.video.is_none() && e.chain.is_empty());
        assert!(e.adapter_text(&r).starts_with("WARP"));
    }

    #[test]
    fn crash_or_forced_software_wins() {
        let r = report(vec![gpu("RTX", false, "12_1", 8192, true)], false);
        let c = GraphicsConfig {
            ui_renderer: "hardware".into(),
            ..Default::default()
        };
        let e = choose(&r, &c, true);
        assert!(!e.ui_hardware);
        assert_eq!(e.present, Present::Software);
        let c = GraphicsConfig {
            presentation: "software".into(),
            video_decode: "dxva2".into(),
            ..Default::default()
        };
        let e = choose(&r, &c, false);
        assert_eq!(e.present, Present::Software);
        assert_eq!(
            e.decode,
            Decode::Dxva2,
            "DXVA2 reads back: fine with software presentation"
        );
    }

    #[test]
    fn graphics_config_persists() {
        let mut cfg = archdesk_config::config::ClientConfig::default();
        assert_eq!(cfg.graphics.ui_renderer, "software");
        cfg.graphics.ui_renderer = "hardware".into();
        cfg.graphics.adapter = "NVIDIA GTX 1650".into();
        cfg.graphics.video_decode = "d3d11va".into();
        let p = std::env::temp_dir().join(format!("archdesk-gfx-{}.toml", std::process::id()));
        cfg.save(&p).unwrap();
        let back = archdesk_config::config::ClientConfig::load_or_create(&p).unwrap();
        assert_eq!(back.graphics, cfg.graphics);
        let _ = std::fs::remove_file(p);
    }
}
