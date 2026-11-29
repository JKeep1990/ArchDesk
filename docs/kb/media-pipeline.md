# Media pipeline
Keywords: capture, DXGI, GDI, encoder, MFT, QSV, NVENC, tile codec, decoder, D3D11VA, presentation, WARP, flip, bitrate, refinement, graphics backends, adapter, fallback
Files: crates/media-win/src/win/{capture.rs,convert.rs,encoder.rs,decoder.rs,render.rs,live.rs (`LiveViewer::new`, `ViewerBackend`, `set_backend`, `take_fallback`),d3d.rs,gpuinfo.rs (`probe`, `AdapterCaps`),bench.rs}; crates/media-win/src/tile.rs; apps/archdesk/src/graphics.rs (`ranked`, `pick_adapter`, `video_adapter`, `choose_for`, `apply_fast`, `apply`); apps/archdesk/src/session_win.rs
Last verified: 2026-11-28

## Host
- Capture: DXGI Desktop Duplication on the adapter that owns the monitor; blocking `AcquireNextFrame`; cursor-only frames not encoded (cursor = metadata).
- Fallbacks: RDP session (`SM_REMOTESESSION`) -> GDI at once; DDA with no/black frames -> GDI; GDI black -> `CaptureState{BLANK}`; secure desktop -> `CaptureState{SECURE_DESKTOP}` and re-init. `ACCESS_LOST` -> recreate duplicator.
- Convert: D3D11 VideoProcessor BGRA->NV12 (BT.709 limited), pool of 4 textures; CPU path `cpuconv.rs`.
- Encoder (`[media] encoder = auto|hw|sw`): HW H.264 MFTs of any vendor (capture adapter's vendor first, each test-initialised) -> MS SW MFT -> tile codec (zstd 64x64). Low latency, CBR, no B-frames, 1 ref, long GOP, keyframe on request.
- Bitrate on the fly: only `CODECAPI_AVEncCommonMeanBitRate`; Intel QSV needs `TemporalLayerCount = 1`; changing VBV live breaks QSV.
- Back-pressure (session side, see transport-network "In-flight cap" / "Delay / stall backoff"): the host media thread captures/encodes only while `FrameGate` is free: one frame in the session, the WebSocket queue not half full, and (1.17 controllers) the in-flight cap not exceeded. Skipped frames are never encoded (no reference gap, no keyframe needed); frames lost in the network make the controller ask for a keyframe as before. A delay backoff also lowers the encoder bitrate (down to 100 kbit/s, manual mode included) and halves the frame rate; both climb back afterwards.
- Keyframe / static-screen refinement: one frame with a bigger budget (VBV 0.5 s, x3 once).
- `mfplat.dll` is delay-loaded: Windows N without Media Feature Pack runs on the tile codec.
- Frame rate: `timeBeginPeriod(1)` while capturing/benchmarking (`live::TimerResolution`): the Intel QSV MFT polls with Sleep, at the default 15.6 ms tick it needed ~30 ms/frame (cap ~30 fps); with 1 ms: ~8 ms p50, 60 fps (dev PC, 1080p synthetic: before 32 fps / p50 31 ms, after 60 fps / p50 8.5-10 ms). Async MFT pipelining (`H264Encoder::pipelined`, `poll`) turns on by itself when encoder latency > 60 % of a frame. Host fps = `effective_fps(requested, display Hz)` (<= 120), software encoder <= 30; options `toolbar::fps_steps()` 15/24/30/48/60 (+90/120 on 90+ Hz displays); `--stats` `fps=target/actual`, title `target/actual fps`.
- Defaults `[media]`: quality_mode auto, codec auto, encoder auto, fps_max 60, bitrate_kbps 4000, max_height 0, SW limits 720p / 15 fps.

## Controller
- Decoder: MS H.264 MFT with D3D11 (DXVA) or software; `STREAM_CHANGE` handled.
- Renderer (`render.rs`): own window, `FLIP_DISCARD` + waitable, max latency 1, present only on a new frame; fit / 100 % (pan) / fill; F11 fullscreen; `WDA_EXCLUDEFROMCAPTURE` only if `[security] hide_from_capture`.
- Presentation failures: 5 in a row (`FAIL_LIMIT`) -> fallback flag -> toast + persisted software mode.

## Graphics backends (`[graphics]`)
- UI: Direct2D DC render target, software by default (`ui_renderer = software|hardware`).
- Video: `presentation = auto|software(WARP)|hardware(flip)`, `video_decode = auto|software|dxva2|d3d11va`. DXVA2 (P2.11, 2026-10-22; explicit only, never chosen by auto): `H264Decoder::new_dxva2` = D3D9Ex device (desktop window, windowed 1x1) + `DXVA2CreateDirect3DDeviceManager9` handed to the MS H.264 MFT; each frame is read back (system-memory copy via `GetRenderTargetData` when the driver allows it, else a read-only `LockRect` of the decoder surface: on Intel UHD the copy is refused and the lock works; MF's own `Lock2D` of the D3D9 buffer hangs, never used) and presented like a software frame, so it works with software presentation too. No DXVA2 at runtime -> D3D11VA/software (`DecodeSide::start_h264`). Test `h264_dxva2_roundtrip_reads_back_the_picture` (pipeline, skips without DXVA2).
- Auto adapter ranking (`graphics::ranked`): usable = not software, D3D11 FL >= 10_0; discrete (`dedicated_mb > 512`) before integrated, then dedicated memory, then feature level; ties keep DXGI order. A named `adapter` wins if usable.
- Hybrid rule (`video_adapter`): software UI + automatic adapter + video <= 1920x1080 (estimated from the primary screen) + best is discrete -> integrated GPU with H.264 decode does decode+present (dGPU idle). Otherwise the best adapter.
- Fallback chain (`Effective.chain` -> `ViewerBackend.adapters` DXGI indices): chosen adapter, then the other ranked ones, then WARP (`LiveViewer::new`).
- Start-up: `apply_fast` sets the default backend without waiting, starts the background probe, then `apply` re-applies with the best adapter.
- Effective adapter: Settings > General > Graphics adapter row (description), `--stats` line `gfx=[... [adapter text]]`, `--gpu-report`.
- Crash or remote session -> hardware paths off; "Reset graphics settings" button; after a crash `ui::run` resets graphics to defaults.

## Bench
- Memory (`--mem-report`: host half and viewer half in two child processes, private MB per stage, 1080p):
  - The GPU probe runs out of process (`graphics::probe_isolated` -> `ArchDesk.exe --gpu-probe-wire`, `GpuReport::to_wire/from_wire`); the UI process never maps the GPU user-mode drivers. Idle main window: 68 -> 13 MB private.
  - Devices are created with `D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS` (driver worker threads/heaps: -19 MB per device on Intel UHD; our few draws per frame do not need them).
  - The encoder sets the lowest fitting H.264 level (`encoder::h264_level`; 1080p30 = 4.1) so decoders size their picture buffer from it.
  - Remaining floor (Intel UHD, 1080p): device ~28, video processor ~22, DXVA decode pool ~36 (first frame), Quick Sync MFT ~90 (+24 on the first frame). On integrated GPUs textures count as process private bytes; on discrete GPUs they live in VRAM.
  - Memory saver (P2.10, `[media] memory_saver = false`; host side, the service reads its own config): software H.264 MFT (`EncoderPref::Software`, 1 worker), `sw_max_height`/`sw_fps_max` (720p / 15 fps), NV12 pool 2 instead of 4 (`bench::LEAN_POOL`). Measured 2026-10-22 on the dev PC (Intel UHD), `--mem-report` vs `--mem-report --memory-saver`: host peak 163.6 -> 153.5 MB private (-10 MB: Quick Sync ~66+24 MB is replaced by ~5+83 MB of the MS software encoder's buffers), host after the encoder is released 96.4 -> 43.6 MB (the Intel driver heap stays otherwise), viewer peak 87.8 -> 83.7 MB. Verdict: little gain while encoding (the MS encoder buffers about as much as Quick Sync); worth it only with a much leaner codec (tile codec, no MFT), not done. No Settings toggle (config only).
  - The main window trims its working set after a session ends and on the 60 s timer when no viewer is open and it is not in front (`metrics::trim_working_set`).
- `--bench-loopback` (capture->encode->decode->present in one process, CSV via `--metrics-csv`), `--list-devices`, `--gpu-report`. Options: see config-cli.
- COM / WinRT lifetime (2026-11-28): `win::keep_mta_alive` (CoIncrementMTAUsage once per process, from `main`) keeps the MTA and loaded in-proc servers; `wgc::supported` is cached. Calls audio: Voice Capture DSP echo cancellation (`win/aec.rs`, calls.md "Audio"); process loopback include (window share) / exclude (screen share without ArchDesk) in `audio.rs` `activate_process_loopback`.
