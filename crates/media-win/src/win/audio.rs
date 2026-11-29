//! WASAPI backend for [`archdesk_audio::AudioBackend`] (ARCHITECTURE §7.2, M8).
//!
//! * Capture: shared mode, event-driven (`AUDCLNT_STREAMFLAGS_EVENTCALLBACK`),
//!   loopback of the default render device or a microphone; the device's mix
//!   format is converted by `archdesk_audio::resample` (any rate/channels).
//!   Loopback delivers nothing while nothing plays, so the thread sleeps.
//! * Playback: shared mode, event-driven, 50 ms buffer; pulls the jitter
//!   buffer in 10 ms steps and converts 48 kHz stereo to the mix format.
//! * The default device is re-checked every 2 s: a new default (headset
//!   plugged in) or a removed device reopens the stream; no device at all is
//!   reported and retried, never fatal.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use archdesk_audio::resample::{Resampler, expand};
use archdesk_audio::{AudioBackend, Capture, Format, Player, RATE, Source};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance, CoTaskMemFree, STGM_READ};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{HSTRING, Interface, PCWSTR};

use super::{ComGuard, Ctx, Result};

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
const RECHECK: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sample {
    F32,
    I16,
    I24,
    I32,
}

#[derive(Debug, Clone, Copy)]
struct DevFormat {
    rate: u32,
    channels: u16,
    sample: Sample,
    block: usize,
}

pub(super) fn enumerator() -> Result<IMMDeviceEnumerator> {
    // SAFETY: plain COM activation on a thread with COM initialised.
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ctx("MMDeviceEnumerator")
}

pub(super) fn device_id(d: &IMMDevice) -> String {
    // SAFETY: GetId returns a CoTaskMem string that we free after copying.
    unsafe {
        match d.GetId() {
            Ok(p) => {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as _));
                s
            }
            Err(_) => String::new(),
        }
    }
}

pub(super) fn open_device(e: &IMMDeviceEnumerator, flow: EDataFlow, id: &str) -> Result<IMMDevice> {
    // SAFETY: valid enumerator; the id string lives for the call.
    unsafe {
        if id.is_empty() {
            e.GetDefaultAudioEndpoint(flow, eConsole)
                .ctx("no audio device")
        } else {
            let h = HSTRING::from(id);
            e.GetDevice(PCWSTR(h.as_ptr()))
                .ctx("audio device not found")
        }
    }
}

pub(super) fn default_id(e: &IMMDeviceEnumerator, flow: EDataFlow) -> String {
    open_device(e, flow, "")
        .map(|d| device_id(&d))
        .unwrap_or_default()
}

/// Reads the shared-mode mix format (and frees it).
fn mix_format(c: &IAudioClient) -> Result<(DevFormat, Vec<u8>)> {
    // SAFETY: GetMixFormat returns a CoTaskMem WAVEFORMATEX(+extension) we copy and free.
    unsafe {
        let p = c.GetMixFormat().ctx("GetMixFormat")?;
        let w = std::ptr::read_unaligned(p);
        let len = size_of::<WAVEFORMATEX>() + usize::from(w.cbSize);
        let raw = std::slice::from_raw_parts(p as *const u8, len).to_vec();
        let mut tag = w.wFormatTag;
        if tag == WAVE_FORMAT_EXTENSIBLE && len >= size_of::<WAVEFORMATEXTENSIBLE>() {
            let x = std::ptr::read_unaligned(p as *const WAVEFORMATEXTENSIBLE);
            tag = x.SubFormat.data1 as u16;
        }
        CoTaskMemFree(Some(p as _));
        let sample = match (tag, w.wBitsPerSample) {
            (WAVE_FORMAT_IEEE_FLOAT, 32) => Sample::F32,
            (WAVE_FORMAT_PCM, 16) => Sample::I16,
            (WAVE_FORMAT_PCM, 24) => Sample::I24,
            (WAVE_FORMAT_PCM, 32) => Sample::I32,
            _ => {
                return Err(super::MediaError::msg("audio format", {
                    let bits = w.wBitsPerSample;
                    format!("unsupported mix format tag {tag} / {bits} bit")
                }));
            }
        };
        let f = DevFormat {
            rate: w.nSamplesPerSec,
            channels: w.nChannels.max(1),
            sample,
            block: usize::from(w.nBlockAlign.max(1)),
        };
        Ok((f, raw))
    }
}

fn to_f32(f: &DevFormat, data: &[u8], out: &mut Vec<f32>) {
    let bytes = match f.sample {
        Sample::F32 | Sample::I32 => 4,
        Sample::I16 => 2,
        Sample::I24 => 3,
    };
    let per_frame = usize::from(f.channels);
    for frame in data.chunks_exact(f.block) {
        for c in 0..per_frame {
            let s = &frame[c * bytes..c * bytes + bytes];
            out.push(match f.sample {
                Sample::F32 => f32::from_le_bytes([s[0], s[1], s[2], s[3]]),
                Sample::I16 => f32::from(i16::from_le_bytes([s[0], s[1]])) / 32_768.0,
                Sample::I24 => {
                    (i32::from_le_bytes([0, s[0], s[1], s[2]]) >> 8) as f32 / 8_388_608.0
                }
                Sample::I32 => {
                    i32::from_le_bytes([s[0], s[1], s[2], s[3]]) as f32 / 2_147_483_648.0
                }
            });
        }
    }
}

fn from_f32(f: &DevFormat, input: &[f32], out: &mut [u8]) {
    let bytes = match f.sample {
        Sample::F32 | Sample::I32 => 4,
        Sample::I16 => 2,
        Sample::I24 => 3,
    };
    let ch = usize::from(f.channels);
    for (frame, src) in out.chunks_exact_mut(f.block).zip(input.chunks_exact(ch)) {
        for (c, v) in src.iter().enumerate() {
            let v = v.clamp(-1.0, 1.0);
            let d = &mut frame[c * bytes..c * bytes + bytes];
            match f.sample {
                Sample::F32 => d.copy_from_slice(&v.to_le_bytes()),
                Sample::I16 => d.copy_from_slice(&((v * 32_767.0) as i16).to_le_bytes()),
                Sample::I24 => d.copy_from_slice(&((v * 8_388_607.0) as i32).to_le_bytes()[..3]),
                Sample::I32 => {
                    d.copy_from_slice(&((f64::from(v) * 2_147_483_647.0) as i32).to_le_bytes())
                }
            }
        }
    }
}

struct Event(HANDLE);

impl Event {
    fn new() -> Result<Event> {
        // SAFETY: an unnamed auto-reset event.
        unsafe { CreateEventW(None, false, false, None) }
            .ctx("CreateEvent")
            .map(Event)
    }
    fn wait(&self, d: Duration) -> bool {
        // SAFETY: valid event handle.
        unsafe { WaitForSingleObject(self.0, d.as_millis() as u32) == WAIT_OBJECT_0 }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: our handle.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// One shared-mode, event-driven stream.
struct Stream {
    client: IAudioClient,
    format: DevFormat,
    event: Event,
    enumerator: IMMDeviceEnumerator,
    flow: EDataFlow,
    /// Opened on the default device: follow default changes.
    follows_default: bool,
    id: String,
    last_check: Instant,
}

impl Stream {
    /// `comms`: AudioCategory_Communications (the system applies its voice
    /// processing: echo cancellation / noise suppression when available).
    fn open(
        flow: EDataFlow,
        id: &str,
        loopback: bool,
        buffer: Duration,
        comms: bool,
    ) -> Result<Stream> {
        let e = enumerator()?;
        let dev = open_device(&e, flow, id)?;
        // SAFETY: COM calls on interfaces created on this thread; the format
        // buffer outlives Initialize.
        unsafe {
            let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).ctx("IAudioClient")?;
            if comms && let Ok(c2) = client.cast::<IAudioClient2>() {
                let props = AudioClientProperties {
                    cbSize: size_of::<AudioClientProperties>() as u32,
                    bIsOffload: false.into(),
                    eCategory: AudioCategory_Communications,
                    Options: AUDCLNT_STREAMOPTIONS_NONE,
                };
                let _ = c2.SetClientProperties(&props);
            }
            let (format, raw) = mix_format(&client)?;
            let mut flags = AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
            if loopback {
                flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
            }
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    flags,
                    (buffer.as_micros() * 10) as i64,
                    0,
                    raw.as_ptr() as *const WAVEFORMATEX,
                    None,
                )
                .ctx("IAudioClient::Initialize")?;
            let event = Event::new()?;
            client.SetEventHandle(event.0).ctx("SetEventHandle")?;
            Ok(Stream {
                client,
                format,
                event,
                follows_default: id.is_empty(),
                id: device_id(&dev),
                enumerator: e,
                flow,
                last_check: Instant::now(),
            })
        }
    }

    /// Process loopback (Windows 10 2004+): what `pid` and its children
    /// play (`exclude`: everything EXCEPT them), 48 kHz stereo float (the
    /// audio engine converts).
    fn open_process(pid: u32, exclude: bool, buffer: Duration) -> Result<Stream> {
        let e = enumerator()?;
        let client = activate_process_loopback(pid, exclude)?;
        let format = DevFormat {
            rate: RATE,
            channels: 2,
            sample: Sample::F32,
            block: 8,
        };
        let wfx = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
            nChannels: 2,
            nSamplesPerSec: RATE,
            nAvgBytesPerSec: RATE * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        // SAFETY: COM calls on the activated client; the format outlives Initialize.
        unsafe {
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK
                        | AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
                    (buffer.as_micros() * 10) as i64,
                    0,
                    &wfx,
                    None,
                )
                .ctx("process loopback Initialize")?;
            let event = Event::new()?;
            client.SetEventHandle(event.0).ctx("SetEventHandle")?;
            Ok(Stream {
                client,
                format,
                event,
                follows_default: false,
                id: format!(
                    "process:{pid}:{}",
                    if exclude { "exclude" } else { "include" }
                ),
                enumerator: e,
                flow: eRender,
                last_check: Instant::now(),
            })
        }
    }

    /// The default device moved elsewhere (checked every 2 s).
    fn stale(&mut self) -> bool {
        if !self.follows_default || self.last_check.elapsed() < RECHECK {
            return false;
        }
        self.last_check = Instant::now();
        default_id(&self.enumerator, self.flow) != self.id
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // SAFETY: valid client.
        let _ = unsafe { self.client.Stop() };
    }
}

#[windows::core::implement(
    IActivateAudioInterfaceCompletionHandler,
    windows::Win32::System::Com::IAgileObject
)]
struct Activated(std::sync::mpsc::Sender<()>);

impl windows::Win32::System::Com::IAgileObject_Impl for Activated_Impl {}

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(
        &self,
        _: windows::core::Ref<IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        let _ = self.0.send(());
        Ok(())
    }
}

/// `PROPVARIANT` with `VT_BLOB` (x64 layout: vt + 3 reserved, then the blob).
#[repr(C)]
struct BlobVariant {
    vt: u16,
    r: [u16; 3],
    size: u32,
    data: *const u8,
}

/// Activates `VAD\Process_Loopback` for `pid` (and its child processes);
/// `exclude`: the whole system mix except that process tree.
fn activate_process_loopback(pid: u32, exclude: bool) -> Result<IAudioClient> {
    let params = AUDIOCLIENT_ACTIVATION_PARAMS {
        ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
            ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                TargetProcessId: pid,
                ProcessLoopbackMode: if exclude {
                    PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
                } else {
                    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
                },
            },
        },
    };
    let pv = BlobVariant {
        vt: 65, // VT_BLOB
        r: [0; 3],
        size: size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
        data: (&raw const params).cast(),
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let handler: IActivateAudioInterfaceCompletionHandler = Activated(tx).into();
    // SAFETY: the params and the variant live until the completion below.
    let op = unsafe {
        ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some((&raw const pv).cast()),
            &handler,
        )
    }
    .ctx("ActivateAudioInterfaceAsync (needs Windows 10 2004+)")?;
    rx.recv_timeout(Duration::from_secs(5)).map_err(|_| {
        super::MediaError::msg("process loopback", "activation timed out".to_string())
    })?;
    let mut hr = windows::core::HRESULT(0);
    let mut unk: Option<windows::core::IUnknown> = None;
    // SAFETY: the operation completed (handler fired).
    unsafe { op.GetActivateResult(&mut hr, &mut unk) }.ctx("GetActivateResult")?;
    hr.ok().ctx("process loopback activation")?;
    unk.ok_or_else(|| super::MediaError::msg("process loopback", "no interface".to_string()))?
        .cast::<IAudioClient>()
        .ctx("IAudioClient")
}

pub struct WasapiCapture {
    stream: Stream,
    cap: IAudioCaptureClient,
    /// Some(false): the voice fallback (no DSP echo cancellation).
    echo_cancel: Option<bool>,
    _com: ComGuard,
}

// SAFETY: created and used only on the capture worker thread (the worker
// opens the stream itself); WASAPI objects are free-threaded (MTA).
unsafe impl Send for WasapiCapture {}

impl WasapiCapture {
    pub fn open(src: Source, device: &str) -> Result<WasapiCapture> {
        let com = ComGuard::init_mta();
        if let Source::Process(pid) | Source::SystemExcept(pid) = src {
            let exclude = matches!(src, Source::SystemExcept(_));
            let stream = Stream::open_process(pid, exclude, Duration::from_millis(200))?;
            // SAFETY: initialised client.
            let cap: IAudioCaptureClient =
                unsafe { stream.client.GetService() }.ctx("IAudioCaptureClient")?;
            // SAFETY: initialised client.
            unsafe { stream.client.Start() }.ctx("IAudioClient::Start")?;
            return Ok(WasapiCapture {
                stream,
                cap,
                echo_cancel: None,
                _com: com,
            });
        }
        let (flow, id, loopback) = match src {
            Source::Loopback => (eRender, device, true),
            Source::Voice => (
                eCapture,
                archdesk_audio::split_voice_device(device).0,
                false,
            ),
            Source::Microphone | Source::Process(_) | Source::SystemExcept(_) => {
                (eCapture, device, false)
            }
        };
        let stream = Stream::open(
            flow,
            id,
            loopback,
            Duration::from_millis(200),
            src == Source::Voice,
        )?;
        // SAFETY: initialised client.
        let cap: IAudioCaptureClient =
            unsafe { stream.client.GetService() }.ctx("IAudioCaptureClient")?;
        // SAFETY: initialised client.
        unsafe { stream.client.Start() }.ctx("IAudioClient::Start")?;
        Ok(WasapiCapture {
            stream,
            cap,
            echo_cancel: (src == Source::Voice).then_some(false),
            _com: com,
        })
    }
}

impl Capture for WasapiCapture {
    fn format(&self) -> Format {
        Format {
            rate: self.stream.format.rate,
            channels: self.stream.format.channels,
        }
    }

    fn read(&mut self, wait: Duration, out: &mut Vec<f32>) -> std::result::Result<(), String> {
        // Event-driven; the timeout also covers loopback streams whose event
        // stays quiet while nothing is rendered.
        self.stream.event.wait(wait.min(Duration::from_millis(100)));
        let f = self.stream.format;
        // SAFETY: GetBuffer/ReleaseBuffer pairs on our capture client; the
        // buffer is valid for `frames * block` bytes until ReleaseBuffer.
        unsafe {
            loop {
                let n = self.cap.GetNextPacketSize().map_err(|e| e.message())?;
                if n == 0 {
                    return Ok(());
                }
                let mut data = std::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                self.cap
                    .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                    .map_err(|e| e.message())?;
                let len = frames as usize * f.block;
                if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                    out.extend(std::iter::repeat_n(
                        0.0,
                        frames as usize * usize::from(f.channels),
                    ));
                } else {
                    to_f32(&f, std::slice::from_raw_parts(data, len), out);
                }
                self.cap.ReleaseBuffer(frames).map_err(|e| e.message())?;
            }
        }
    }

    fn stale(&mut self) -> bool {
        self.stream.stale()
    }

    fn echo_cancel(&self) -> Option<bool> {
        self.echo_cancel
    }
}

/// Plays `player` on `device` until `stop`; reopens on device loss/change.
fn playback_thread(player: Arc<Player>, device: String, stop: Arc<AtomicBool>) {
    let _com = ComGuard::init_mta();
    let mut backoff = Duration::from_millis(500);
    while !stop.load(Ordering::Relaxed) {
        match play(&player, &device, &stop) {
            Ok(()) => backoff = Duration::from_millis(500),
            Err(e) => {
                tracing::warn!(error = %e, "audio playback");
                player.set_note(&e.to_string());
                let t = Instant::now();
                while t.elapsed() < backoff && !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(50));
                }
                backoff = (backoff * 2).min(Duration::from_secs(5));
            }
        }
    }
}

/// One playback stream; Ok(()) = stopped or the default device changed.
fn play(player: &Player, device: &str, stop: &AtomicBool) -> Result<()> {
    let mut s = Stream::open(eRender, device, false, Duration::from_millis(50), false)?;
    let f = s.format;
    // SAFETY: COM calls on interfaces of this thread.
    let (render, size): (IAudioRenderClient, u32) = unsafe {
        (
            s.client.GetService().ctx("IAudioRenderClient")?,
            s.client.GetBufferSize().ctx("GetBufferSize")?,
        )
    };
    // SAFETY: initialised client.
    unsafe { s.client.Start() }.ctx("IAudioClient::Start")?;
    player.set_note("");
    tracing::info!(
        rate = f.rate,
        channels = f.channels,
        "audio playback opened"
    );
    let mut rs = Resampler::new(
        Format {
            rate: RATE,
            channels: 2,
        },
        f.rate,
        2,
    );
    let mut chunk = vec![0.0f32; archdesk_audio::jitter::pull_len(10)];
    let (mut pending, mut dev) = (Vec::<f32>::new(), Vec::<f32>::new());
    while !stop.load(Ordering::Relaxed) {
        s.event.wait(Duration::from_millis(200));
        if s.stale() {
            tracing::info!("default playback device changed; reopening");
            return Ok(());
        }
        // SAFETY: GetBuffer(n)/ReleaseBuffer(n) on our render client; the
        // buffer holds `n * block` bytes.
        unsafe {
            let padding = s.client.GetCurrentPadding().ctx("GetCurrentPadding")?;
            let avail = size.saturating_sub(padding) as usize;
            if avail == 0 {
                continue;
            }
            while pending.len() / 2 < avail {
                player.pull(&mut chunk);
                rs.process(&chunk, &mut pending);
            }
            dev.clear();
            expand(&pending[..avail * 2], usize::from(f.channels), &mut dev);
            pending.drain(..avail * 2);
            let p = render.GetBuffer(avail as u32).ctx("GetBuffer")?;
            from_f32(&f, &dev, std::slice::from_raw_parts_mut(p, avail * f.block));
            render.ReleaseBuffer(avail as u32, 0).ctx("ReleaseBuffer")?;
        }
    }
    Ok(())
}

/// `--aec-test`: plays white noise (uniform, peak `level`) on `device` while
/// `loud`, silence otherwise (the render stream stays active), until `stop`.
pub(super) fn play_test_noise(
    device: &str,
    level: f32,
    loud: &AtomicBool,
    stop: &AtomicBool,
) -> Result<()> {
    let _com = ComGuard::init_mta();
    let s = Stream::open(eRender, device, false, Duration::from_millis(50), false)?;
    let f = s.format;
    // SAFETY: COM calls on interfaces of this thread.
    let (render, size): (IAudioRenderClient, u32) = unsafe {
        (
            s.client.GetService().ctx("IAudioRenderClient")?,
            s.client.GetBufferSize().ctx("GetBufferSize")?,
        )
    };
    // SAFETY: initialised client.
    unsafe { s.client.Start() }.ctx("IAudioClient::Start")?;
    let mut rng = 0x2545_f491_u32;
    let mut dev = Vec::<f32>::new();
    while !stop.load(Ordering::Relaxed) {
        s.event.wait(Duration::from_millis(200));
        // SAFETY: GetBuffer(n)/ReleaseBuffer(n) on our render client; the
        // buffer holds `n * block` bytes.
        unsafe {
            let padding = s.client.GetCurrentPadding().ctx("GetCurrentPadding")?;
            let avail = size.saturating_sub(padding) as usize;
            if avail == 0 {
                continue;
            }
            let on = loud.load(Ordering::Relaxed);
            dev.clear();
            for _ in 0..avail {
                rng ^= rng << 13;
                rng ^= rng >> 17;
                rng ^= rng << 5;
                let v = if on {
                    (rng as f32 / u32::MAX as f32 * 2.0 - 1.0) * level
                } else {
                    0.0
                };
                dev.extend(std::iter::repeat_n(v, usize::from(f.channels)));
            }
            let p = render.GetBuffer(avail as u32).ctx("GetBuffer")?;
            from_f32(&f, &dev, std::slice::from_raw_parts_mut(p, avail * f.block));
            render.ReleaseBuffer(avail as u32, 0).ctx("ReleaseBuffer")?;
        }
    }
    Ok(())
}

struct PlaybackGuard {
    stop: Arc<AtomicBool>,
}

impl Drop for PlaybackGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// WASAPI devices of this PC.
pub struct WasapiBackend;

impl AudioBackend for WasapiBackend {
    fn open_capture(
        &self,
        src: Source,
        device: &str,
    ) -> std::result::Result<Box<dyn Capture>, String> {
        // Calls: the Voice Capture DSP (echo cancellation against the call's
        // speakers); without it the plain communications microphone, which
        // reports `echo_cancel() == Some(false)` (the call window says so).
        if src == Source::Voice {
            let (mic, speakers) = archdesk_audio::split_voice_device(device);
            match super::aec::AecCapture::open(mic, speakers) {
                Ok(c) => return Ok(Box::new(c)),
                Err(e) => tracing::warn!(
                    error = %e,
                    "echo cancellation (Voice Capture DSP) unavailable: using the plain microphone"
                ),
            }
        }
        WasapiCapture::open(src, device)
            .map(|c| Box::new(c) as Box<dyn Capture>)
            .map_err(|e| no_device(&e))
    }

    fn start_playback(
        &self,
        player: Arc<Player>,
        device: &str,
    ) -> std::result::Result<Box<dyn std::any::Any + Send>, String> {
        let stop = Arc::new(AtomicBool::new(false));
        let (s2, dev) = (Arc::clone(&stop), device.to_owned());
        std::thread::Builder::new()
            .name("audio-playback".into())
            .spawn(move || playback_thread(player, dev, s2))
            .map_err(|e| e.to_string())?;
        Ok(Box::new(PlaybackGuard { stop }))
    }
}

/// "no audio device" for the UI instead of an HRESULT when nothing is there.
fn no_device(e: &super::MediaError) -> String {
    const E_NOTFOUND: i32 = 0x8007_0490_u32 as i32;
    if e.hr.is_some_and(|h| h.0 == E_NOTFOUND) || e.context == "no audio device" {
        "no audio device".into()
    } else {
        e.to_string()
    }
}

/// Active devices: (id, friendly name). `capture` = microphones, else speakers.
/// Active endpoints with the system default marked: (id, name, default).
pub fn devices_info(capture: bool) -> Vec<(String, String, bool)> {
    let def = {
        let _com = ComGuard::init_mta();
        enumerator()
            .map(|e| default_id(&e, if capture { eCapture } else { eRender }))
            .unwrap_or_default()
    };
    devices(capture)
        .into_iter()
        .map(|(id, name)| {
            let d = !def.is_empty() && id == def;
            (id, name, d)
        })
        .collect()
}

pub fn devices(capture: bool) -> Vec<(String, String)> {
    let _com = ComGuard::init_mta();
    let Ok(e) = enumerator() else {
        return Vec::new();
    };
    let flow = if capture { eCapture } else { eRender };
    let mut out = Vec::new();
    // SAFETY: COM enumeration on this thread; PROPVARIANT is cleared on drop.
    unsafe {
        let Ok(list) = e.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) else {
            return out;
        };
        let n = list.GetCount().unwrap_or(0);
        for i in 0..n {
            let Ok(d) = list.Item(i) else { continue };
            let name = d
                .OpenPropertyStore(STGM_READ)
                .and_then(|p| p.GetValue(&PKEY_Device_FriendlyName))
                .map(|v| v.to_string())
                .unwrap_or_default();
            let id = device_id(&d);
            if !id.is_empty() {
                out.push((id.clone(), if name.is_empty() { id } else { name }));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_conversion_round_trip() {
        for (sample, bytes) in [
            (Sample::F32, 4),
            (Sample::I16, 2),
            (Sample::I24, 3),
            (Sample::I32, 4),
        ] {
            let f = DevFormat {
                rate: 48_000,
                channels: 2,
                sample,
                block: bytes * 2,
            };
            let input = [0.5f32, -0.25, 0.0, 0.999];
            let mut raw = vec![0u8; 2 * f.block];
            from_f32(&f, &input, &mut raw);
            let mut back = Vec::new();
            to_f32(&f, &raw, &mut back);
            for (a, b) in input.iter().zip(&back) {
                assert!((a - b).abs() < 1e-3, "{sample:?}: {a} vs {b}");
            }
        }
    }

    /// Opens the real devices if there are any; must never panic without them.
    #[test]
    fn devices_or_graceful_error() {
        let _ = devices(false);
        let _ = devices(true);
        match WasapiBackend.open_capture(Source::Loopback, "") {
            Ok(mut c) => {
                let mut v = Vec::new();
                c.read(Duration::from_millis(30), &mut v).unwrap();
                assert!(c.format().rate >= 8000);
            }
            Err(e) => assert!(!e.is_empty()),
        }
    }
}
