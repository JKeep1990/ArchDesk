//! Acoustic echo cancellation for calls (fix 2026-11-28: the other side heard
//! itself and this PC's sounds): the built-in Windows Voice Capture DSP
//! (`CLSID_CWMAudioAEC`, `IMediaObject` + `IPropertyStore`) in SOURCE mode.
//! The DSP opens the microphone and the render reference (the call's
//! speakers) itself, cancels what the speakers play, suppresses noise and
//! applies AGC, and hands out 16 kHz mono PCM in 10 ms frames. The capture
//! worker resamples to 48 kHz and keeps the 20 ms Opus framing.
//!
//! Device mapping (`MFPKEY_WMAAECMA_DEVICE_INDEXES`): render index in the
//! high word, capture index in the low word; an index is the position of the
//! endpoint in `IMMDeviceEnumerator::EnumAudioEndpoints(flow,
//! DEVICE_STATE_ACTIVE)` (the order the Windows SDK AEC sample and WebRTC's
//! Windows audio device module use). "" = the Windows default endpoint,
//! looked up in that list.
//!
//! No DSP (N editions, broken audio stack): the caller falls back to the
//! WASAPI communications capture and the call window shows a note.

use std::cell::{Cell, UnsafeCell};
use std::mem::ManuallyDrop;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use archdesk_audio::{Capture, Format, Source};
use windows::Win32::Foundation::{E_INVALIDARG, PROPERTYKEY, VARIANT_BOOL};
use windows::Win32::Media::Audio::{
    DEVICE_STATE_ACTIVE, EDataFlow, IMMDeviceEnumerator, WAVEFORMATEX, eCapture, eRender,
};
use windows::Win32::Media::DxMediaObjects::{
    DMO_MEDIA_TYPE, DMO_OUTPUT_DATA_BUFFER, DMO_OUTPUT_DATA_BUFFERF_INCOMPLETE, IMediaBuffer,
    IMediaBuffer_Impl, IMediaObject,
};
use windows::Win32::Media::MediaFoundation::{
    CWMAudioAEC, FORMAT_WaveFormatEx, MEDIASUBTYPE_PCM, MEDIATYPE_Audio, SINGLE_CHANNEL_AEC,
    WMAAECMA_E_NO_ACTIVE_RENDER_STREAM,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance};
use windows::Win32::System::Variant::{VT_BOOL, VT_I4};
use windows::Win32::UI::Shell::PropertiesSystem::IPropertyStore;
use windows::core::{GUID, Interface};

use super::audio::{WasapiCapture, default_id, device_id, enumerator};
use super::{ComGuard, Ctx, MediaError, Result};

/// Output rate of the DSP (mono 16-bit PCM).
pub const AEC_RATE: u32 = 16_000;
/// The DSP produces 10 ms frames; it has no event in source mode.
const POLL: Duration = Duration::from_millis(10);
/// The default endpoints are re-checked this often.
const RECHECK: Duration = Duration::from_secs(2);

/// `MFPKEY_WMAAECMA_*` (wmcodecdsp.h): fmtid + pid.
const AEC_FMTID: GUID = GUID::from_u128(0x6f52c567_0360_4bd2_9617_ccbf1421c939);
const fn aec_key(pid: u32) -> PROPERTYKEY {
    PROPERTYKEY {
        fmtid: AEC_FMTID,
        pid,
    }
}
const SYSTEM_MODE: PROPERTYKEY = aec_key(2);
const DMO_SOURCE_MODE: PROPERTYKEY = aec_key(3);
const DEVICE_INDEXES: PROPERTYKEY = aec_key(4);
const FEATURE_MODE: PROPERTYKEY = aec_key(5);
const FEATR_NS: PROPERTYKEY = aec_key(8);
const FEATR_AGC: PROPERTYKEY = aec_key(9);

const WAVE_FORMAT_PCM: u16 = 1;

fn variant_i4(v: i32) -> PROPVARIANT {
    let mut p = PROPVARIANT::default();
    // SAFETY: writes the active members of a zeroed PROPVARIANT (no
    // resources owned, nothing to clear).
    unsafe {
        let inner = &mut *p.Anonymous.Anonymous;
        inner.vt = VT_I4;
        inner.Anonymous.lVal = v;
    }
    p
}

fn variant_bool(v: bool) -> PROPVARIANT {
    let mut p = PROPVARIANT::default();
    // SAFETY: as in `variant_i4`.
    unsafe {
        let inner = &mut *p.Anonymous.Anonymous;
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = VARIANT_BOOL(if v { -1 } else { 0 });
    }
    p
}

fn set(ps: &IPropertyStore, key: &PROPERTYKEY, v: &PROPVARIANT, what: &str) -> Result<()> {
    // SAFETY: valid key and variant for the call.
    unsafe { ps.SetValue(key, v) }.ctx(what)
}

/// Position of endpoint `id` ("" = the default one) among the active
/// endpoints of `flow`: the DSP's device index.
fn endpoint_index(e: &IMMDeviceEnumerator, flow: EDataFlow, id: &str) -> Result<(i32, String)> {
    let want = if id.is_empty() {
        default_id(e, flow)
    } else {
        id.to_owned()
    };
    if want.is_empty() {
        return Err(MediaError::msg("echo canceller", "no audio device"));
    }
    // SAFETY: COM enumeration on this thread.
    unsafe {
        let list = e
            .EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)
            .ctx("EnumAudioEndpoints")?;
        let n = list.GetCount().ctx("GetCount")?;
        for i in 0..n {
            if let Ok(d) = list.Item(i)
                && device_id(&d) == want
            {
                return Ok((i as i32, want));
            }
        }
    }
    Err(MediaError::msg(
        "echo canceller",
        "the chosen audio device is not active",
    ))
}

/// Our `IMediaBuffer` for `ProcessOutput` (one per capture).
#[windows::core::implement(IMediaBuffer)]
struct DmoBuffer {
    data: UnsafeCell<Box<[u8]>>,
    cap: u32,
    len: Cell<u32>,
}

impl IMediaBuffer_Impl for DmoBuffer_Impl {
    fn SetLength(&self, len: u32) -> windows::core::Result<()> {
        if len > self.cap {
            return Err(E_INVALIDARG.into());
        }
        self.len.set(len);
        Ok(())
    }

    fn GetMaxLength(&self) -> windows::core::Result<u32> {
        Ok(self.cap)
    }

    fn GetBufferAndLength(&self, buf: *mut *mut u8, len: *mut u32) -> windows::core::Result<()> {
        // SAFETY: both out pointers are optional (null = not wanted); the
        // boxed storage lives as long as this object and never moves.
        unsafe {
            if !buf.is_null() {
                let storage: &mut Box<[u8]> = &mut *self.data.get();
                *buf = storage.as_mut_ptr();
            }
            if !len.is_null() {
                *len = self.len.get();
            }
        }
        Ok(())
    }
}

/// Call microphone through the Voice Capture DSP (echo cancelled).
pub struct AecCapture {
    dmo: IMediaObject,
    buf: IMediaBuffer,
    enumerator: IMMDeviceEnumerator,
    /// Which endpoints were asked for ("" = default) and what they resolved to.
    asked: (String, String),
    resolved: (String, String),
    last_check: Instant,
    no_render_logged: bool,
    _com: ComGuard,
}

// SAFETY: created and used only on the capture worker thread (the worker
// opens the stream itself); the DSP and our buffer never leave it.
unsafe impl Send for AecCapture {}

impl AecCapture {
    /// Opens the DSP on microphone `mic` with speakers `speakers` as the echo
    /// reference ("" = Windows default for either). Fails when the DSP is
    /// missing or cannot open the devices (the caller falls back).
    pub fn open(mic: &str, speakers: &str) -> Result<AecCapture> {
        let com = ComGuard::init_mta();
        let e = enumerator()?;
        let (mic_i, mic_id) = endpoint_index(&e, eCapture, mic)?;
        let (spk_i, spk_id) = endpoint_index(&e, eRender, speakers)?;
        // SAFETY: COM activation and property calls on this thread; the
        // media type's format block outlives SetOutputType (which copies it).
        let dmo = unsafe {
            let dmo: IMediaObject = CoCreateInstance(&CWMAudioAEC, None, CLSCTX_INPROC_SERVER)
                .ctx("Voice Capture DSP (CWMAudioAEC)")?;
            let ps: IPropertyStore = dmo.cast().ctx("DSP property store")?;
            set(
                &ps,
                &SYSTEM_MODE,
                &variant_i4(SINGLE_CHANNEL_AEC.0),
                "AEC system mode",
            )?;
            set(
                &ps,
                &DMO_SOURCE_MODE,
                &variant_bool(true),
                "AEC source mode",
            )?;
            set(
                &ps,
                &DEVICE_INDEXES,
                &variant_i4((spk_i << 16) | (mic_i & 0xffff)),
                "AEC device indexes",
            )?;
            set(&ps, &FEATURE_MODE, &variant_bool(true), "AEC feature mode")?;
            set(&ps, &FEATR_NS, &variant_i4(1), "AEC noise suppression")?;
            set(&ps, &FEATR_AGC, &variant_bool(true), "AEC gain control")?;
            let mut wfx = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM,
                nChannels: 1,
                nSamplesPerSec: AEC_RATE,
                nAvgBytesPerSec: AEC_RATE * 2,
                nBlockAlign: 2,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let mt = DMO_MEDIA_TYPE {
                majortype: MEDIATYPE_Audio,
                subtype: MEDIASUBTYPE_PCM,
                bFixedSizeSamples: true.into(),
                bTemporalCompression: false.into(),
                lSampleSize: 2,
                formattype: FORMAT_WaveFormatEx,
                pUnk: ManuallyDrop::new(None),
                cbFormat: size_of::<WAVEFORMATEX>() as u32,
                pbFormat: (&raw mut wfx).cast(),
            };
            dmo.SetOutputType(0, Some(&mt), 0)
                .ctx("AEC output type (16 kHz mono PCM)")?;
            dmo.AllocateStreamingResources()
                .ctx("AEC AllocateStreamingResources")?;
            dmo
        };
        let buf: IMediaBuffer = DmoBuffer {
            // 1 s of output: far more than one ProcessOutput hands out.
            data: UnsafeCell::new(vec![0u8; AEC_RATE as usize * 2].into_boxed_slice()),
            cap: AEC_RATE * 2,
            len: Cell::new(0),
        }
        .into();
        let mut c = AecCapture {
            dmo,
            buf,
            enumerator: e,
            asked: (mic.to_owned(), speakers.to_owned()),
            resolved: (mic_id, spk_id),
            last_check: Instant::now(),
            no_render_logged: false,
            _com: com,
        };
        // A first pull surfaces device errors now (fallback) instead of in the call.
        let mut probe = Vec::new();
        c.pull(&mut probe)
            .map_err(|m| MediaError::msg("echo canceller", m))?;
        tracing::info!(
            mic_index = mic_i,
            speaker_index = spk_i,
            "[calls] echo cancellation on (Voice Capture DSP)"
        );
        Ok(c)
    }

    /// Takes everything the DSP has ready (appends f32 mono 16 kHz).
    fn pull(&mut self, out: &mut Vec<f32>) -> std::result::Result<(), String> {
        loop {
            let mut odb = [DMO_OUTPUT_DATA_BUFFER {
                pBuffer: ManuallyDrop::new(Some(self.buf.clone())),
                dwStatus: 0,
                rtTimestamp: 0,
                rtTimelength: 0,
            }];
            let mut status = 0u32;
            // SAFETY: our buffer is valid for the call; the length is reset
            // before each ProcessOutput, the data read only up to that length.
            let r = unsafe {
                let _ = self.buf.SetLength(0);
                self.dmo.ProcessOutput(0, &mut odb, &mut status)
            };
            let flags = odb[0].dwStatus;
            // SAFETY: drops the reference added for the call above (once).
            unsafe { ManuallyDrop::drop(&mut odb[0].pBuffer) };
            if let Err(e) = r {
                if e.code().0 as u32 == WMAAECMA_E_NO_ACTIVE_RENDER_STREAM {
                    // Nothing renders on the reference device yet (the call's
                    // playback starts with the microphone): no data this time.
                    if !self.no_render_logged {
                        self.no_render_logged = true;
                        tracing::info!("echo canceller: waiting for an active render stream");
                    }
                    return Ok(());
                }
                return Err(format!("echo canceller: {}", e.message()));
            }
            // SAFETY: the buffer pointer and length come from our own object.
            unsafe {
                let mut p = std::ptr::null_mut();
                let mut n = 0u32;
                if self
                    .buf
                    .GetBufferAndLength(Some(&mut p), Some(&mut n))
                    .is_ok()
                    && !p.is_null()
                {
                    let bytes = std::slice::from_raw_parts(p, n as usize);
                    out.extend(
                        bytes
                            .as_chunks::<2>()
                            .0
                            .iter()
                            .map(|b| f32::from(i16::from_le_bytes(*b)) / 32_768.0),
                    );
                }
            }
            if flags & (DMO_OUTPUT_DATA_BUFFERF_INCOMPLETE.0 as u32) == 0 {
                return Ok(());
            }
        }
    }
}

impl Drop for AecCapture {
    fn drop(&mut self) {
        // SAFETY: valid DSP; stops its device streams.
        let _ = unsafe { self.dmo.FreeStreamingResources() };
    }
}

impl Capture for AecCapture {
    fn format(&self) -> Format {
        Format {
            rate: AEC_RATE,
            channels: 1,
        }
    }

    fn read(&mut self, wait: Duration, out: &mut Vec<f32>) -> std::result::Result<(), String> {
        std::thread::sleep(wait.min(POLL));
        self.pull(out)
    }

    /// A default endpoint ("" asked) moved: reopen on the new pair.
    fn stale(&mut self) -> bool {
        if self.last_check.elapsed() < RECHECK {
            return false;
        }
        self.last_check = Instant::now();
        let moved = |asked: &str, resolved: &str, flow| {
            asked.is_empty() && default_id(&self.enumerator, flow) != resolved
        };
        moved(&self.asked.0, &self.resolved.0, eCapture)
            || moved(&self.asked.1, &self.resolved.1, eRender)
    }

    fn echo_cancel(&self) -> Option<bool> {
        Some(true)
    }
}

/// Levels of one capture path in `--aec-test`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PathLevels {
    /// RMS while nothing plays (room noise), dBFS.
    pub floor_dbfs: f32,
    /// RMS while the test noise plays (after 1 s of convergence), dBFS.
    pub during_dbfs: f32,
}

impl PathLevels {
    /// Echo return loss: played level minus what came back, dB.
    pub fn erl_db(&self, played_dbfs: f32) -> f32 {
        played_dbfs - self.during_dbfs
    }
}

/// Result of [`echo_test`].
#[derive(Debug, Clone)]
pub struct EchoReport {
    pub played_dbfs: f32,
    pub raw: PathLevels,
    /// Err = the DSP did not open (the reason).
    pub aec: std::result::Result<PathLevels, String>,
}

fn dbfs(sum_sq: f64, n: usize) -> f32 {
    if n == 0 {
        return -120.0;
    }
    (10.0 * (sum_sq / n as f64).max(1e-12).log10()) as f32
}

/// Accumulates power per phase for one capture path.
#[derive(Default)]
struct Meter {
    quiet: (f64, usize),
    loud: (f64, usize),
}

impl Meter {
    fn add(&mut self, phase: Option<bool>, v: &[f32]) {
        let slot = match phase {
            Some(false) => &mut self.quiet,
            Some(true) => &mut self.loud,
            None => return,
        };
        slot.0 += v.iter().map(|s| f64::from(*s) * f64::from(*s)).sum::<f64>();
        slot.1 += v.len();
    }
    fn levels(&self) -> PathLevels {
        PathLevels {
            floor_dbfs: dbfs(self.quiet.0, self.quiet.1),
            during_dbfs: dbfs(self.loud.0, self.loud.1),
        }
    }
}

/// `--aec-test [seconds]`: plays white noise on `speakers` and records it
/// through the raw microphone and the echo-cancelled path at the same time:
/// 2 s of silence (room noise), then `seconds` of noise (measured after
/// 1 s, the DSP's convergence). Needs speakers and a microphone.
pub fn echo_test(seconds: u32, mic: &str, speakers: &str) -> Result<EchoReport> {
    const LEVEL: f32 = 0.25;
    let _com = ComGuard::init_mta();
    let (loud, stop) = (
        Arc::new(AtomicBool::new(false)),
        Arc::new(AtomicBool::new(false)),
    );
    let player = {
        let (l, s, dev) = (Arc::clone(&loud), Arc::clone(&stop), speakers.to_owned());
        std::thread::Builder::new()
            .name("aec-test-play".into())
            .spawn(move || super::audio::play_test_noise(&dev, LEVEL, &l, &s))
            .map_err(|e| MediaError::msg("aec test", e.to_string()))?
    };
    struct Stop(Arc<AtomicBool>);
    impl Drop for Stop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let guard = Stop(Arc::clone(&stop));
    // The render stream is active (silence) before the DSP opens.
    std::thread::sleep(Duration::from_millis(300));
    let mut raw = WasapiCapture::open(Source::Microphone, mic)?;
    let raw_ch = usize::from(raw.format().channels);
    let mut aec = AecCapture::open(mic, speakers).map_err(|e| e.to_string());
    let (mut m_raw, mut m_aec) = (Meter::default(), Meter::default());
    let t0 = Instant::now();
    let quiet = Duration::from_secs(2);
    let total = quiet + Duration::from_secs(u64::from(seconds.max(2)));
    let (mut a, mut b) = (Vec::new(), Vec::new());
    while t0.elapsed() < total {
        let t = t0.elapsed();
        loud.store(t >= quiet, Ordering::Relaxed);
        // Skip the edges (latency, convergence).
        let phase = if t >= Duration::from_millis(300) && t < quiet - Duration::from_millis(200) {
            Some(false)
        } else if t >= quiet + Duration::from_secs(1) {
            Some(true)
        } else {
            None
        };
        a.clear();
        raw.read(Duration::from_millis(5), &mut a)
            .map_err(|m| MediaError::msg("raw microphone", m))?;
        // Mono mixdown of the raw path (level comparable to the DSP's mono).
        let mono: Vec<f32> = a
            .chunks_exact(raw_ch.max(1))
            .map(|f| f.iter().sum::<f32>() / f.len() as f32)
            .collect();
        m_raw.add(phase, &mono);
        if let Ok(c) = aec.as_mut() {
            b.clear();
            if let Err(e) = c.read(Duration::from_millis(5), &mut b) {
                aec = Err(e);
            } else {
                m_aec.add(phase, &b);
            }
        }
    }
    drop(guard);
    let played = player
        .join()
        .map_err(|_| MediaError::msg("aec test", "player thread panicked"))?;
    played?;
    Ok(EchoReport {
        played_dbfs: 20.0 * (LEVEL / 3f32.sqrt()).log10(),
        raw: m_raw.levels(),
        aec: aec.map(|_| m_aec.levels()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meter_levels_and_echo_return_loss() {
        let mut m = Meter::default();
        m.add(Some(false), &[0.001; 1600]);
        m.add(Some(true), &[0.1; 1600]);
        m.add(None, &[1.0; 1600]);
        let l = m.levels();
        assert!((l.floor_dbfs + 60.0).abs() < 0.01, "{l:?}");
        assert!((l.during_dbfs + 20.0).abs() < 0.01, "{l:?}");
        assert!((l.erl_db(-10.0) - 10.0).abs() < 0.01);
        assert_eq!(dbfs(0.0, 0), -120.0);
    }

    /// The DSP path opens on this machine and delivers 16 kHz mono frames
    /// (a render stream plays silence on the default speakers meanwhile).
    /// Skipped (printed) on a machine without a microphone or speakers.
    #[test]
    fn voice_capture_dsp_delivers_16k_mono_frames() {
        if super::super::audio::devices(true).is_empty()
            || super::super::audio::devices(false).is_empty()
        {
            eprintln!("skipped: no microphone or no speakers");
            return;
        }
        let (loud, stop) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicBool::new(false)),
        );
        let (l, s) = (Arc::clone(&loud), Arc::clone(&stop));
        let player =
            std::thread::spawn(move || super::super::audio::play_test_noise("", 0.0, &l, &s));
        std::thread::sleep(Duration::from_millis(300));
        let mut c = match AecCapture::open("", "") {
            Ok(c) => c,
            Err(e) => {
                stop.store(true, Ordering::Relaxed);
                panic!("Voice Capture DSP did not open: {e}");
            }
        };
        assert_eq!(
            c.format(),
            Format {
                rate: AEC_RATE,
                channels: 1
            }
        );
        assert_eq!(c.echo_cancel(), Some(true));
        let mut got = Vec::new();
        let t = Instant::now();
        while t.elapsed() < Duration::from_secs(2) {
            c.read(Duration::from_millis(100), &mut got).unwrap();
        }
        stop.store(true, Ordering::Relaxed);
        player.join().unwrap().unwrap();
        // 2 s at 16 kHz, minus start-up: at least 1 s of samples, in range.
        assert!(got.len() >= AEC_RATE as usize, "only {} samples", got.len());
        assert!(got.iter().all(|v| (-1.0..=1.0).contains(v)));
    }
}
