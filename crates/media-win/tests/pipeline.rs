//! Windows media pipeline integration tests (loopback, no network).
//!
//! They need Media Foundation and a D3D11 adapter (WARP is enough). On
//! machines without them (Server Core, N editions without the Media Feature
//! Pack, headless CI) the tests print "skipped" instead of failing, because
//! the product handles those cases with the tile codec fallback.
#![cfg(windows)]

use std::time::Duration;

use archdesk_media_win::win::bench::{self, BenchOptions, Codec, Source};
use archdesk_media_win::win::convert::{self, FORMAT_BGRA, FORMAT_NV12, VideoConverter};
use archdesk_media_win::win::decoder::{DecodedImage, H264Decoder};
use archdesk_media_win::win::encoder::{EncInput, EncoderParams, EncoderPref, H264Encoder};
use archdesk_media_win::win::{ComGuard, MfGuard, capture, d3d};
use windows::Win32::Foundation::RECT;

fn mf() -> Option<(ComGuard, MfGuard)> {
    let com = ComGuard::init_mta();
    match MfGuard::start() {
        Ok(m) => Some((com, m)),
        Err(e) => {
            eprintln!("skipped: Media Foundation unavailable: {e}");
            None
        }
    }
}

/// Software encoder -> software decoder with a flat grey picture: checks the
/// MF plumbing (types, sample times, Annex B output, NV12 layout) end to end.
#[test]
fn h264_software_roundtrip_preserves_picture_and_time() {
    let Some(_g) = mf() else { return };
    let (w, h) = (320u32, 240u32);
    let params = EncoderParams {
        width: w,
        height: h,
        fps: 30,
        bitrate_kbps: 1000,
    };
    let mut enc = match H264Encoder::create(EncoderPref::Software, None, params) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("skipped: no software H.264 encoder: {e}");
            return;
        }
    };
    let mut dec = H264Decoder::new(None, w, h, 30).expect("software H.264 decoder");
    let mut nv12 = vec![128u8; (w * h * 3 / 2) as usize];
    nv12[..(w * h) as usize].fill(160); // Y = 160, neutral chroma

    let mut decoded = Vec::new();
    for i in 0..15i64 {
        let t = 1_000_000 + i * 333_333;
        for f in enc
            .encode(EncInput::Nv12(&nv12), t, i == 0)
            .expect("encode")
        {
            assert!(
                f.data.windows(4).any(|x| x == [0, 0, 0, 1])
                    || f.data.windows(3).any(|x| x == [0, 0, 1]),
                "Annex B start code expected"
            );
            decoded.extend(dec.decode(&f.data, f.time).expect("decode"));
        }
    }
    assert!(decoded.len() >= 10, "only {} frames decoded", decoded.len());
    let last = decoded.last().unwrap();
    assert!(
        last.time >= 1_000_000,
        "sample time must survive the round trip"
    );
    match &last.image {
        DecodedImage::Memory(bytes) => {
            let cw = last.coded_width as usize;
            let y = bytes[(h as usize / 2) * cw + w as usize / 2];
            assert!((150..=170).contains(&y), "luma {y} far from 160");
        }
        DecodedImage::Texture { .. } => panic!("software decoder returned a texture"),
    }
}

/// P2.11 DXVA2 (D3D9) decode: same picture as software decode, frames come
/// back in system memory. Skipped where no D3D9 H.264 decoder exists.
#[test]
fn h264_dxva2_roundtrip_reads_back_the_picture() {
    let Some(_g) = mf() else { return };
    let (w, h) = (640u32, 368u32);
    let params = EncoderParams {
        width: w,
        height: h,
        fps: 30,
        bitrate_kbps: 1500,
    };
    let Ok(mut enc) = H264Encoder::create(EncoderPref::Software, None, params) else {
        eprintln!("skipped: no software H.264 encoder");
        return;
    };
    let mut dec = match H264Decoder::new_dxva2(w, h, 30) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("skipped: no DXVA2 decode here: {e}");
            return;
        }
    };
    let mut nv12 = vec![128u8; (w * h * 3 / 2) as usize];
    nv12[..(w * h) as usize].fill(160);
    let mut decoded = Vec::new();
    for i in 0..15i64 {
        for f in enc
            .encode(EncInput::Nv12(&nv12), 1_000_000 + i * 333_333, i == 0)
            .expect("encode")
        {
            decoded.extend(dec.decode(&f.data, f.time).expect("DXVA2 decode"));
        }
    }
    assert!(decoded.len() >= 10, "only {} frames decoded", decoded.len());
    let last = decoded.last().unwrap();
    match &last.image {
        DecodedImage::Memory(bytes) => {
            let cw = last.coded_width as usize;
            let y = bytes[(h as usize / 2) * cw + w as usize / 2];
            assert!((150..=170).contains(&y), "luma {y} far from 160");
        }
        DecodedImage::Texture { .. } => panic!("DXVA2 path must read back"),
    }
}

/// The encoder must change its bitrate in place.
#[test]
fn bitrate_changes_without_recreation() {
    let Some(_g) = mf() else { return };
    let params = EncoderParams {
        width: 320,
        height: 240,
        fps: 30,
        bitrate_kbps: 2000,
    };
    let Ok(mut enc) = H264Encoder::create(EncoderPref::Software, None, params) else {
        eprintln!("skipped: no software H.264 encoder");
        return;
    };
    enc.set_bitrate(500).expect("in-place bitrate change");
    assert_eq!(enc.params().bitrate_kbps, 500);
}

fn synthetic_opts(codec: Codec, secs: u64) -> BenchOptions {
    BenchOptions {
        source: Source::Synthetic {
            width: 640,
            height: 360,
            adapter: None,
            static_after: None,
        },
        codec,
        encoder: EncoderPref::Auto,
        fps: Some(30),
        bitrate_kbps: 2000,
        max_height: None,
        duration: Duration::from_secs(secs),
        render: false,
        csv: None,
        switch_test: false,
        refine_after: Duration::from_millis(300),
        gpu_metrics: false,
    }
}

#[test]
fn loopback_h264_synthetic() {
    let Some(_g) = mf() else { return };
    if d3d::create_device(None).is_err() {
        eprintln!("skipped: no D3D11 device");
        return;
    }
    let r = bench::run(&synthetic_opts(Codec::H264, 2)).expect("bench");
    eprintln!("{r}");
    assert!(r.decoded >= 20, "decoded {}", r.decoded);
    assert!(r.latency.count > 0 && r.latency.p50_ms < 500.0);
    assert!(r.bytes > 0);
}

#[test]
fn loopback_tile_is_lossless_path() {
    let Some(_g) = mf() else { return };
    if d3d::create_device(None).is_err() {
        eprintln!("skipped: no D3D11 device");
        return;
    }
    let r = bench::run(&synthetic_opts(Codec::Tile, 2)).expect("bench");
    assert_eq!(r.codec, "tile");
    assert!(r.decoded >= 20, "decoded {}", r.decoded);
}

/// Static screen: after the single refinement frame nothing is encoded.
#[test]
fn static_source_stops_encoding_after_refinement() {
    let Some(_g) = mf() else { return };
    if d3d::create_device(None).is_err() {
        eprintln!("skipped: no D3D11 device");
        return;
    }
    let mut o = synthetic_opts(Codec::H264, 3);
    o.source = Source::Synthetic {
        width: 640,
        height: 360,
        adapter: None,
        static_after: Some(Duration::from_secs(1)),
    };
    let r = bench::run(&o).expect("bench");
    assert_eq!(r.refinements, 1, "{r}");
    assert_eq!(
        r.encoded,
        r.captured + 1,
        "only changes + one refinement are encoded: {r}"
    );
}

/// Capture smoke test: only meaningful in an interactive desktop session.
#[test]
fn desktop_capture_opens_or_skips() {
    let _com = ComGuard::init_mta();
    match capture::Capture::open(0, None, 30) {
        Ok(mut c) => {
            assert!(c.width > 0 && c.height > 0);
            // A first acquire must not fail (timeout or a frame are both fine).
            c.acquire(Duration::from_millis(100)).expect("acquire");
        }
        Err(e) => eprintln!("skipped: no capturable desktop: {e}"),
    }
}

/// GPU colour path used by the encoder (BGRA -> NV12) and by the viewer
/// (NV12 -> BGRA): a solid colour must survive both conversions.
#[test]
fn gpu_colour_conversion_roundtrip() {
    let _com = ComGuard::init_mta();
    let Ok(gpu) = d3d::create_device(None) else {
        eprintln!("skipped: no D3D11 device");
        return;
    };
    let (w, h) = (64u32, 32u32);
    let colour = [40u8, 120, 200, 255]; // B, G, R, A
    let pixels: Vec<u8> = colour
        .iter()
        .copied()
        .cycle()
        .take((w * h * 4) as usize)
        .collect();
    let src = convert::texture(&gpu, w, h, FORMAT_BGRA, false).unwrap();
    unsafe {
        gpu.context
            .UpdateSubresource(&src, 0, None, pixels.as_ptr().cast(), w * 4, 0);
    }
    let full = RECT {
        left: 0,
        top: 0,
        right: w as i32,
        bottom: h as i32,
    };
    let Ok(mut to_nv12) = VideoConverter::new(&gpu, (w, h), FORMAT_BGRA, (w, h), FORMAT_NV12)
    else {
        eprintln!("skipped: no video processor on this adapter");
        return;
    };
    let nv12 = convert::texture(&gpu, w, h, FORMAT_NV12, false).unwrap();
    to_nv12.blt(&src, 0, full, &nv12, full).unwrap();

    let mut back = VideoConverter::new(&gpu, (w, h), FORMAT_NV12, (w, h), FORMAT_BGRA).unwrap();
    let out = convert::texture(&gpu, w, h, FORMAT_BGRA, false).unwrap();
    back.blt(&nv12, 0, full, &out, full).unwrap();

    let staging = convert::texture(&gpu, w, h, FORMAT_BGRA, true).unwrap();
    let mut buf = Vec::new();
    convert::read_back(&gpu, &staging, &out, w, h, FORMAT_BGRA, &mut buf).unwrap();
    let mid = ((h / 2 * w + w / 2) * 4) as usize;
    for c in 0..3 {
        let d = (i32::from(buf[mid + c]) - i32::from(colour[c])).abs();
        assert!(
            d <= 8,
            "channel {c}: got {:?}, want {:?}",
            &buf[mid..mid + 4],
            colour
        );
    }

    // The NV12 itself must use limited-range BT.709 (same as the CPU fallback).
    let staging_nv12 = convert::texture(&gpu, w, h, FORMAT_NV12, true).unwrap();
    convert::read_back(&gpu, &staging_nv12, &nv12, w, h, FORMAT_NV12, &mut buf).unwrap();
    let mut cpu = vec![0u8; (w * h * 3 / 2) as usize];
    archdesk_media_win::cpuconv::bgra_to_nv12(
        &pixels,
        (w * 4) as usize,
        w as usize,
        h as usize,
        &mut cpu,
        w as usize,
        h as usize,
    );
    let y_gpu = i32::from(buf[(h / 2 * w + w / 2) as usize]);
    let y_cpu = i32::from(cpu[(h / 2 * w + w / 2) as usize]);
    assert!(
        (y_gpu - y_cpu).abs() <= 3,
        "GPU luma {y_gpu} vs CPU luma {y_cpu}"
    );
}
