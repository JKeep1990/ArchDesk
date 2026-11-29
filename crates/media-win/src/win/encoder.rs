//! Media Foundation H.264 encoder (ARCHITECTURE §3.2 p.7, §3.3).
//!
//! Selection order: hardware H.264 MFTs of *any* vendor (NVENC / Quick Sync /
//! AMF / Qualcomm all surface through `MFTEnumEx(MFT_ENUM_FLAG_HARDWARE)`),
//! preferring the vendor of the capture adapter, each validated by a real
//! initialisation -> Microsoft software MFT -> (caller) tile codec.
//!
//! Settings: low-latency mode, no B-frames, CBR, very long GOP, keyframes on
//! request; the bitrate is changed on the fly through `ICodecAPI` without
//! re-creating the encoder.

use std::mem::ManuallyDrop;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::E_NOTIMPL;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::{
    CLSID_MSH264EncoderMFT, CODECAPI_AVEncCommonBufferSize, CODECAPI_AVEncCommonMaxBitRate,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQualityVsSpeed,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncNumWorkerThreads, CODECAPI_AVEncVideoForceKeyFrame,
    CODECAPI_AVEncVideoMaxNumRefFrame, CODECAPI_AVEncVideoTemporalLayerCount,
    CODECAPI_AVLowLatencyMode, ICodecAPI, IMF2DBuffer, IMFActivate, IMFAttributes,
    IMFDXGIDeviceManager, IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFShutdown,
    IMFTransform, MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS, METransformDrainComplete,
    METransformHaveOutput, METransformNeedInput, MF_E_NOTACCEPTING, MF_E_SHUTDOWN,
    MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
    MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE,
    MF_MT_MPEG2_LEVEL, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE,
    MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK, MFCreateDXGIDeviceManager,
    MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFMediaType_Video, MFSampleExtension_CleanPoint, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT,
    MFT_ENUM_HARDWARE_VENDOR_ID_Attribute, MFT_FRIENDLY_NAME_Attribute, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER, MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive, eAVEncCommonRateControlMode_CBR,
    eAVEncH264VProfile_Main,
};
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, HRESULT, Interface};

use super::d3d::Gpu;
use super::{ComGuard, Ctx, MediaError, Result, SendPtr};

/// Which kind of encoder the caller wants.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderPref {
    Auto,
    Hardware,
    Software,
}

/// Description of an encoder MFT.
#[derive(Debug, Clone)]
pub struct EncoderInfo {
    pub name: String,
    pub hardware: bool,
    /// e.g. `VEN_8086` for hardware MFTs; empty for software.
    pub vendor: String,
    pub is_async: bool,
    /// Accepts D3D11 textures directly (zero-copy).
    pub d3d_input: bool,
}

impl EncoderInfo {
    pub fn kind(&self) -> &'static str {
        if self.hardware { "hw" } else { "sw" }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderParams {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
}

/// One compressed access unit (Annex B).
#[derive(Debug, Clone)]
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// Sample time (100 ns) of the input frame.
    pub time: i64,
}

/// Encoder input: a D3D11 NV12 texture (hardware path) or NV12 bytes
/// (`w*h` luma + `w*h/2` interleaved chroma).
pub enum EncInput<'a> {
    Texture(&'a ID3D11Texture2D),
    Nv12(&'a [u8]),
}

/// An enumerated encoder that has not been instantiated yet.
pub struct Candidate {
    activate: Option<IMFActivate>,
    pub info: EncoderInfo,
}

fn attr_string(a: &IMFAttributes, key: &GUID) -> String {
    unsafe {
        let Ok(len) = a.GetStringLength(key) else {
            return String::new();
        };
        let mut buf = vec![0u16; len as usize + 1];
        if a.GetString(key, &mut buf, None).is_err() {
            return String::new();
        }
        String::from_utf16_lossy(&buf[..len as usize])
    }
}

fn enum_mfts(flags: MFT_ENUM_FLAG, hardware: bool) -> Vec<Candidate> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let mut arr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut n = 0u32;
    let mut out = Vec::new();
    unsafe {
        if MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            Some(&input),
            Some(&output),
            &mut arr,
            &mut n,
        )
        .is_err()
            || arr.is_null()
        {
            return out;
        }
        for i in 0..n as usize {
            // Move each activate out of the CoTaskMem array.
            if let Some(a) = std::ptr::read(arr.add(i)) {
                let info = EncoderInfo {
                    name: attr_string(&a, &MFT_FRIENDLY_NAME_Attribute),
                    hardware,
                    vendor: attr_string(&a, &MFT_ENUM_HARDWARE_VENDOR_ID_Attribute),
                    is_async: false,
                    d3d_input: false,
                };
                out.push(Candidate {
                    activate: Some(a),
                    info,
                });
            }
        }
        CoTaskMemFree(Some(arr as *const _));
    }
    out
}

/// Lists encoders: hardware (any vendor) first, then software.
pub fn enumerate(pref: EncoderPref) -> Vec<Candidate> {
    let mut v = Vec::new();
    if pref != EncoderPref::Software {
        v.extend(enum_mfts(
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
            true,
        ));
    }
    if pref != EncoderPref::Hardware {
        let sw = enum_mfts(MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER, false);
        if sw.is_empty() {
            v.push(Candidate {
                activate: None,
                info: EncoderInfo {
                    name: "H264 Encoder MFT (CLSID)".into(),
                    hardware: false,
                    vendor: String::new(),
                    is_async: false,
                    d3d_input: false,
                },
            });
        } else {
            v.extend(sw);
        }
    }
    v
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ev {
    NeedInput,
    HaveOutput,
    Drained,
    Failed(HRESULT),
}

fn video_type(subtype: &GUID, p: &EncoderParams) -> Result<IMFMediaType> {
    unsafe {
        let t = MFCreateMediaType().ctx("MFCreateMediaType")?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .ctx("MF_MT_MAJOR_TYPE")?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype).ctx("MF_MT_SUBTYPE")?;
        t.SetUINT64(
            &MF_MT_FRAME_SIZE,
            (u64::from(p.width) << 32) | u64::from(p.height),
        )
        .ctx("MF_MT_FRAME_SIZE")?;
        t.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(p.fps) << 32) | 1)
            .ctx("MF_MT_FRAME_RATE")?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1u64 << 32) | 1)
            .ctx("MF_MT_PIXEL_ASPECT_RATIO")?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
            .ctx("MF_MT_INTERLACE_MODE")?;
        Ok(t)
    }
}

/// A running H.264 encoder MFT.
pub struct H264Encoder {
    mft: IMFTransform,
    activate: Option<IMFActivate>,
    codec: Option<ICodecAPI>,
    _dxgi_manager: Option<IMFDXGIDeviceManager>,
    pub info: EncoderInfo,
    params: EncoderParams,
    in_id: u32,
    out_id: u32,
    provides_samples: bool,
    out_buf_size: u32,
    events: Option<Receiver<Ev>>,
    pump: Option<JoinHandle<()>>,
    need_input: u32,
    wait_for_output: bool,
    output_timeouts: u32,
    /// Submitted frames without output yet: (time, submitted at).
    in_flight: std::collections::VecDeque<(i64, Instant)>,
    /// EWMA of submit -> output latency (ms).
    lat_ms: f64,
    /// Pipelined: the next frame is fed while the previous one still encodes
    /// (outputs are collected by [`Self::poll`]); chosen when waiting for each
    /// frame would cap the frame rate (encoder latency > ~60 % of a frame).
    pub pipelined: bool,
}

impl H264Encoder {
    /// Creates the best available encoder for `pref`. `gpu` is the device
    /// that owns the input textures (hardware encoders must share its adapter).
    pub fn create(pref: EncoderPref, gpu: Option<&Gpu>, params: EncoderParams) -> Result<Self> {
        let mut cands = enumerate(pref);
        if let Some(g) = gpu {
            // Prefer encoders of the capture adapter's vendor (hybrid GPUs).
            let ven = format!("VEN_{:04X}", g.info.vendor_id);
            cands.sort_by_key(|c| !(c.info.hardware && c.info.vendor.eq_ignore_ascii_case(&ven)));
            cands.sort_by_key(|c| !c.info.hardware);
        }
        let mut last_err = MediaError::msg("H.264 encoder", "no H.264 encoder MFT found");
        for c in cands {
            let name = c.info.name.clone();
            match Self::init(c, gpu, params) {
                Ok(e) => {
                    tracing::info!(
                        encoder = %e.info.name, kind = e.info.kind(), vendor = %e.info.vendor,
                        is_async = e.info.is_async, d3d_input = e.info.d3d_input,
                        width = params.width, height = params.height, fps = params.fps,
                        kbps = params.bitrate_kbps, "H.264 encoder ready"
                    );
                    return Ok(e);
                }
                Err(e) => {
                    tracing::warn!(encoder = %name, error = %e, "encoder rejected");
                    last_err = e;
                }
            }
        }
        Err(last_err)
    }

    fn init(cand: Candidate, gpu: Option<&Gpu>, params: EncoderParams) -> Result<Self> {
        let mut info = cand.info;
        let mft: IMFTransform = unsafe {
            match &cand.activate {
                Some(a) => a.ActivateObject().ctx("IMFActivate::ActivateObject")?,
                None => CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER)
                    .ctx("CoCreateInstance(H264 encoder)")?,
            }
        };
        // From here on, `enc` owns the MFT: Drop cleans up on any error.
        let mut enc = H264Encoder {
            mft: mft.clone(),
            activate: cand.activate,
            codec: None,
            _dxgi_manager: None,
            info: info.clone(),
            params,
            in_id: 0,
            out_id: 0,
            provides_samples: false,
            out_buf_size: 0,
            events: None,
            pump: None,
            need_input: 0,
            wait_for_output: true,
            output_timeouts: 0,
            in_flight: std::collections::VecDeque::new(),
            lat_ms: 0.0,
            pipelined: false,
        };
        unsafe {
            if let Ok(attrs) = mft.GetAttributes() {
                info.is_async = attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0;
                if info.is_async {
                    attrs
                        .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                        .ctx("MF_TRANSFORM_ASYNC_UNLOCK")?;
                }
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
                // Only hardware MFTs get textures; the software MFT is fed NV12 bytes.
                if let Some(g) = gpu
                    && info.hardware
                {
                    let mut token = 0u32;
                    let mut mgr = None;
                    MFCreateDXGIDeviceManager(&mut token, &mut mgr)
                        .ctx("MFCreateDXGIDeviceManager")?;
                    let mgr =
                        mgr.ok_or_else(|| MediaError::msg("MFCreateDXGIDeviceManager", "null"))?;
                    mgr.ResetDevice(&g.device, token)
                        .ctx("IMFDXGIDeviceManager::ResetDevice")?;
                    match mft.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize) {
                        Ok(()) => {
                            info.d3d_input = true;
                            enc._dxgi_manager = Some(mgr);
                        }
                        Err(e) => tracing::debug!(error = %e, "encoder refused the D3D manager"),
                    }
                }
            }

            let mut ins = [0u32];
            let mut outs = [0u32];
            match mft.GetStreamIDs(&mut ins, &mut outs) {
                Ok(()) => {
                    enc.in_id = ins[0];
                    enc.out_id = outs[0];
                }
                Err(e) if e.code() == E_NOTIMPL => {}
                Err(e) => return Err(e).ctx("GetStreamIDs"),
            }

            enc.codec = mft.cast::<ICodecAPI>().ok();
            enc.apply_codec_settings();

            let ot = video_type(&MFVideoFormat_H264, &params)?;
            ot.SetUINT32(&MF_MT_AVG_BITRATE, params.bitrate_kbps.saturating_mul(1000))
                .ctx("MF_MT_AVG_BITRATE")?;
            ot.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)
                .ctx("MF_MT_MPEG2_PROFILE")?;
            // The lowest level that fits: the decoder sizes its picture
            // buffer from it (level 5.1 = 16 surfaces = ~50 MB at 1080p).
            let _ = ot.SetUINT32(
                &MF_MT_MPEG2_LEVEL,
                h264_level(params.width, params.height, params.fps),
            );
            mft.SetOutputType(enc.out_id, &ot, 0)
                .ctx("SetOutputType(H264)")?;

            let it = video_type(&MFVideoFormat_NV12, &params)?;
            if mft.SetInputType(enc.in_id, &it, 0).is_err() {
                // Some MFTs only accept one of their own advertised types.
                let mut set = false;
                let mut i = 0;
                while let Ok(t) = mft.GetInputAvailableType(enc.in_id, i) {
                    i += 1;
                    if t.GetGUID(&MF_MT_SUBTYPE).ok() != Some(MFVideoFormat_NV12) {
                        continue;
                    }
                    let _ = t.SetUINT64(
                        &MF_MT_FRAME_SIZE,
                        (u64::from(params.width) << 32) | u64::from(params.height),
                    );
                    let _ = t.SetUINT64(&MF_MT_FRAME_RATE, (u64::from(params.fps) << 32) | 1);
                    if mft.SetInputType(enc.in_id, &t, 0).is_ok() {
                        set = true;
                        break;
                    }
                }
                if !set {
                    return Err(MediaError::msg("SetInputType", "NV12 input not accepted"));
                }
            }
            // Some drivers only honour these after the types are set.
            enc.apply_codec_settings();

            let osi = mft
                .GetOutputStreamInfo(enc.out_id)
                .ctx("GetOutputStreamInfo")?;
            enc.provides_samples = osi.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32
                != 0;
            enc.out_buf_size = osi
                .cbSize
                .max(params.width * params.height * 3 / 2)
                .max(65536);

            let _ = mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .ctx("BEGIN_STREAMING")?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .ctx("START_OF_STREAM")?;

            if info.is_async {
                let generator: IMFMediaEventGenerator = mft.cast().ctx("IMFMediaEventGenerator")?;
                let (tx, rx) = channel();
                let g = SendPtr(generator);
                enc.pump = Some(
                    std::thread::Builder::new()
                        .name("mft-events".into())
                        .spawn(move || event_pump(g, tx))
                        .map_err(|e| MediaError::msg("spawn mft-events", e.to_string()))?,
                );
                enc.events = Some(rx);
            }
        }
        enc.info = info;
        // Validate by encoding one black frame end-to-end for memory-input
        // encoders is unnecessary; hardware ones are validated on the first frame.
        Ok(enc)
    }

    fn set_u32(&self, key: &GUID, v: u32) -> bool {
        match &self.codec {
            Some(c) => unsafe { c.SetValue(key, &VARIANT::from(v)).is_ok() },
            None => false,
        }
    }

    fn apply_codec_settings(&self) {
        let Some(c) = &self.codec else { return };
        let p = self.params;
        unsafe {
            let _ = c.SetValue(&CODECAPI_AVLowLatencyMode, &VARIANT::from(true));
        }
        let _ = self.set_u32(
            &CODECAPI_AVEncCommonRateControlMode,
            eAVEncCommonRateControlMode_CBR.0 as u32,
        );
        self.set_rate(p.bitrate_kbps, true);
        let _ = self.set_u32(&CODECAPI_AVEncMPVDefaultBPictureCount, 0);
        // Intel's MFT wants the layer count set explicitly (cf. Chromium's MF encoder).
        let _ = self.set_u32(&CODECAPI_AVEncVideoTemporalLayerCount, 1);
        // One reference frame: lower encoder memory and a smaller decoder DPB on the viewer.
        let _ = self.set_u32(&CODECAPI_AVEncVideoMaxNumRefFrame, 1);
        // "Infinite" GOP: keyframes only on request. Not every driver accepts
        // very large values, so fall back to shorter ones.
        let gop_ok = [p.fps.saturating_mul(3600), 65_535, p.fps.saturating_mul(60)]
            .into_iter()
            .any(|g| self.set_u32(&CODECAPI_AVEncMPVGOPSize, g));
        if !gop_ok {
            tracing::debug!("encoder ignores GOP size");
        }
        if !self.info.hardware {
            // 0 = fastest; weak CPUs (ARCHITECTURE §3.5) need speed over quality.
            let _ = self.set_u32(&CODECAPI_AVEncCommonQualityVsSpeed, 0);
            // The default (one worker per logical CPU) costs ~100+ MB on many-core PCs.
            let workers = std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(2)
                .min(
                    if super::bench::LEAN_POOL.load(std::sync::atomic::Ordering::Relaxed) {
                        // Memory saver: one worker (each costs frame buffers).
                        1
                    } else {
                        4
                    },
                );
            let _ = self.set_u32(&CODECAPI_AVEncNumWorkerThreads, workers as u32);
        }
    }

    fn get_u32(&self, key: &GUID) -> Option<u32> {
        let c = self.codec.as_ref()?;
        let v = unsafe { c.GetValue(key) }.ok()?;
        u32::try_from(&v).ok()
    }

    /// Mean + peak bitrate and the VBV ([`vbv_bits`]).
    fn set_rate(&self, kbps: u32, initial: bool) -> bool {
        let bps = kbps.saturating_mul(1000);
        let ok = self.set_u32(&CODECAPI_AVEncCommonMeanBitRate, bps);
        if initial {
            // Changing peak/VBV while streaming makes some drivers (Intel) fail
            // the next ProcessOutput; only the mean is updated on the fly.
            let _ = self.set_u32(&CODECAPI_AVEncCommonMaxBitRate, bps);
            let _ = self.set_u32(
                &CODECAPI_AVEncCommonBufferSize,
                vbv_bits(bps, self.params.fps),
            );
        }
        tracing::debug!(
            kbps,
            mode = ?self.get_u32(&CODECAPI_AVEncCommonRateControlMode),
            mean = ?self.get_u32(&CODECAPI_AVEncCommonMeanBitRate),
            "rate control"
        );
        ok
    }

    pub fn params(&self) -> EncoderParams {
        self.params
    }

    /// One frame at a higher budget (keyframe / static-screen refinement):
    /// the mean is raised for this frame and restored by the caller.
    pub fn boost(&mut self, on: bool) {
        let k = self.params.bitrate_kbps;
        let v = if on { boosted_kbps(k) } else { k };
        let _ = self.set_rate(v, false);
    }

    /// Changes the target bitrate in place (no re-creation).
    pub fn set_bitrate(&mut self, kbps: u32) -> Result<()> {
        if self.codec.is_none() {
            return Err(MediaError::msg("set_bitrate", "encoder has no ICodecAPI"));
        }
        if !self.set_rate(kbps, false) {
            return Err(MediaError::msg(
                "set_bitrate",
                "encoder rejected CODECAPI_AVEncCommonMeanBitRate",
            ));
        }
        self.params.bitrate_kbps = kbps;
        Ok(())
    }

    fn make_sample(&self, input: EncInput<'_>, time: i64) -> Result<IMFSample> {
        unsafe {
            let buffer = match input {
                EncInput::Texture(tex) => {
                    let b = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, tex, 0, false)
                        .ctx("MFCreateDXGISurfaceBuffer")?;
                    if let Ok(b2) = b.cast::<IMF2DBuffer>()
                        && let Ok(len) = b2.GetContiguousLength()
                    {
                        let _ = b.SetCurrentLength(len);
                    }
                    b
                }
                EncInput::Nv12(bytes) => {
                    let b = MFCreateMemoryBuffer(bytes.len() as u32).ctx("MFCreateMemoryBuffer")?;
                    let mut p = std::ptr::null_mut();
                    b.Lock(&mut p, None, None).ctx("IMFMediaBuffer::Lock")?;
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len());
                    b.Unlock().ctx("IMFMediaBuffer::Unlock")?;
                    b.SetCurrentLength(bytes.len() as u32)
                        .ctx("SetCurrentLength")?;
                    b
                }
            };
            let s = MFCreateSample().ctx("MFCreateSample")?;
            s.AddBuffer(&buffer).ctx("AddBuffer")?;
            s.SetSampleTime(time).ctx("SetSampleTime")?;
            s.SetSampleDuration(10_000_000 / i64::from(self.params.fps.max(1)))
                .ctx("SetSampleDuration")?;
            Ok(s)
        }
    }

    /// Feeds one frame; returns the compressed frames that became available.
    pub fn encode(
        &mut self,
        input: EncInput<'_>,
        time: i64,
        force_keyframe: bool,
    ) -> Result<Vec<EncodedFrame>> {
        if input_is_texture(&input) && !self.info.d3d_input {
            return Err(MediaError::msg(
                "encode",
                "this encoder needs NV12 bytes, not a texture",
            ));
        }
        if force_keyframe {
            let _ = self.set_u32(&CODECAPI_AVEncVideoForceKeyFrame, 1);
        }
        let sample = self.make_sample(input, time)?;
        let mut out = Vec::new();
        if self.events.is_some() {
            self.encode_async(&sample, time, &mut out)?;
        } else {
            self.encode_sync(&sample, &mut out)?;
        }
        Ok(out)
    }

    fn handle_event(&mut self, ev: Ev, out: &mut Vec<EncodedFrame>) -> Result<()> {
        match ev {
            Ev::NeedInput => self.need_input += 1,
            Ev::HaveOutput => {
                if let Some(f) = self.pull_output()? {
                    self.note_output(f.time);
                    out.push(f);
                }
            }
            Ev::Drained => {}
            Ev::Failed(hr) => {
                return Err(MediaError {
                    context: "encoder event".into(),
                    hr: Some(hr),
                    message: "asynchronous encoder reported an error".into(),
                });
            }
        }
        Ok(())
    }

    /// Output for `time` arrived: latency bookkeeping and the pipelining choice.
    fn note_output(&mut self, time: i64) {
        let Some(k) = self.in_flight.iter().position(|(t, _)| *t == time) else {
            return;
        };
        let (_, at) = self.in_flight.remove(k).unwrap_or((0, Instant::now()));
        let ms = at.elapsed().as_secs_f64() * 1000.0;
        self.lat_ms = if self.lat_ms == 0.0 {
            ms
        } else {
            self.lat_ms * 0.9 + ms * 0.1
        };
        let frame_ms = 1000.0 / f64::from(self.params.fps.max(1));
        let was = self.pipelined;
        if self.lat_ms > frame_ms * 0.6 {
            self.pipelined = true;
        } else if self.lat_ms < frame_ms * 0.35 {
            self.pipelined = false;
        }
        if was != self.pipelined {
            tracing::info!(
                latency_ms = format!("{:.1}", self.lat_ms),
                fps = self.params.fps,
                pipelined = self.pipelined,
                "encoder pipelining"
            );
        }
    }

    /// Encoder latency (EWMA, ms) and whether frames are pipelined.
    pub fn latency_ms(&self) -> f64 {
        self.lat_ms
    }

    /// Frames submitted but not output yet.
    pub fn in_flight(&self) -> usize {
        self.in_flight.len()
    }

    /// Target frame rate (pipelining decision; the MFT keeps its type).
    pub fn set_fps(&mut self, fps: u32) {
        self.params.fps = fps.max(1);
    }

    /// Collects finished frames without feeding a new one (pipelined mode).
    pub fn poll(&mut self) -> Result<Vec<EncodedFrame>> {
        let mut out = Vec::new();
        if self.events.is_some() {
            while let Some(ev) = self.next_event(Duration::ZERO) {
                self.handle_event(ev, &mut out)?;
            }
        }
        Ok(out)
    }

    fn next_event(&self, timeout: Duration) -> Option<Ev> {
        let rx = self.events.as_ref()?;
        match rx.recv_timeout(timeout) {
            Ok(e) => Some(e),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => Some(Ev::Failed(MF_E_SHUTDOWN)),
        }
    }

    fn encode_async(
        &mut self,
        sample: &IMFSample,
        time: i64,
        out: &mut Vec<EncodedFrame>,
    ) -> Result<()> {
        // Collect whatever arrived since the last call.
        while let Some(ev) = self.next_event(Duration::ZERO) {
            self.handle_event(ev, out)?;
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.need_input == 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.next_event(left) {
                Some(ev) => self.handle_event(ev, out)?,
                None => {
                    return Err(MediaError::msg(
                        "encode",
                        "hardware encoder stalled (no NeedInput)",
                    ));
                }
            }
        }
        unsafe { self.mft.ProcessInput(self.in_id, sample, 0) }.ctx("ProcessInput")?;
        self.need_input -= 1;
        if self.in_flight.len() >= 8 {
            self.in_flight.pop_front();
        }
        self.in_flight.push_back((time, Instant::now()));

        if self.wait_for_output && !self.pipelined {
            // Low-latency encoders emit the frame within a few ms; wait for it
            // so the caller can ship it immediately.
            let deadline = Instant::now() + Duration::from_millis(50);
            while !out.iter().any(|f| f.time == time) {
                let left = deadline.saturating_duration_since(Instant::now());
                match self.next_event(left) {
                    Some(ev) => self.handle_event(ev, out)?,
                    None => {
                        self.output_timeouts += 1;
                        if self.output_timeouts >= 5 {
                            tracing::warn!(
                                "encoder buffers frames; not waiting for output anymore"
                            );
                            self.wait_for_output = false;
                        }
                        break;
                    }
                }
            }
            if out.iter().any(|f| f.time == time) {
                self.output_timeouts = 0;
            }
        }
        Ok(())
    }

    fn encode_sync(&mut self, sample: &IMFSample, out: &mut Vec<EncodedFrame>) -> Result<()> {
        match unsafe { self.mft.ProcessInput(self.in_id, sample, 0) } {
            Ok(()) => {}
            Err(e) if e.code() == MF_E_NOTACCEPTING => {
                while let Some(f) = self.pull_output()? {
                    out.push(f);
                }
                unsafe { self.mft.ProcessInput(self.in_id, sample, 0) }
                    .ctx("ProcessInput (retry)")?;
            }
            Err(e) => return Err(e).ctx("ProcessInput"),
        }
        while let Some(f) = self.pull_output()? {
            out.push(f);
        }
        Ok(())
    }

    fn pull_output(&mut self) -> Result<Option<EncodedFrame>> {
        for _ in 0..3 {
            let sample = if self.provides_samples {
                None
            } else {
                unsafe {
                    let s = MFCreateSample().ctx("MFCreateSample(out)")?;
                    let b =
                        MFCreateMemoryBuffer(self.out_buf_size).ctx("MFCreateMemoryBuffer(out)")?;
                    s.AddBuffer(&b).ctx("AddBuffer(out)")?;
                    Some(s)
                }
            };
            let mut buf = MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: self.out_id,
                pSample: ManuallyDrop::new(sample),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            };
            let mut status = 0u32;
            let r = unsafe {
                self.mft
                    .ProcessOutput(0, std::slice::from_mut(&mut buf), &mut status)
            };
            let sample = unsafe { ManuallyDrop::take(&mut buf.pSample) };
            drop(unsafe { ManuallyDrop::take(&mut buf.pEvents) });
            match r {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    unsafe {
                        let t = self
                            .mft
                            .GetOutputAvailableType(self.out_id, 0)
                            .ctx("GetOutputAvailableType")?;
                        self.mft
                            .SetOutputType(self.out_id, &t, 0)
                            .ctx("SetOutputType (stream change)")?;
                    }
                    continue;
                }
                Err(e) => return Err(e).ctx("ProcessOutput"),
            }
            let Some(s) = sample else {
                return Err(MediaError::msg("ProcessOutput", "no sample returned"));
            };
            return unsafe { read_sample(&s) }.map(Some);
        }
        Ok(None)
    }
}

fn input_is_texture(i: &EncInput<'_>) -> bool {
    matches!(i, EncInput::Texture(_))
}

unsafe fn read_sample(s: &IMFSample) -> Result<EncodedFrame> {
    unsafe {
        let b = s
            .ConvertToContiguousBuffer()
            .ctx("ConvertToContiguousBuffer")?;
        let mut p = std::ptr::null_mut();
        let mut len = 0u32;
        b.Lock(&mut p, None, Some(&mut len)).ctx("Lock(out)")?;
        let data = std::slice::from_raw_parts(p, len as usize).to_vec();
        let _ = b.Unlock();
        Ok(EncodedFrame {
            data,
            keyframe: s.GetUINT32(&MFSampleExtension_CleanPoint).unwrap_or(0) != 0,
            time: s.GetSampleTime().unwrap_or(0),
        })
    }
}

fn event_pump(generator: SendPtr<IMFMediaEventGenerator>, tx: Sender<Ev>) {
    let _com = ComGuard::init_mta();
    let generator = generator.0;
    loop {
        let ev = unsafe { generator.GetEvent(MEDIA_EVENT_GENERATOR_GET_EVENT_FLAGS(0)) };
        let ev = match ev {
            Ok(e) => e,
            Err(e) => {
                if e.code() != MF_E_SHUTDOWN {
                    let _ = tx.send(Ev::Failed(e.code()));
                }
                return;
            }
        };
        let ty = unsafe { ev.GetType() }.unwrap_or(0);
        if let Ok(status) = unsafe { ev.GetStatus() }
            && status.is_err()
        {
            let _ = tx.send(Ev::Failed(status));
            return;
        }
        let msg = if ty == METransformNeedInput.0 as u32 {
            Ev::NeedInput
        } else if ty == METransformHaveOutput.0 as u32 {
            Ev::HaveOutput
        } else if ty == METransformDrainComplete.0 as u32 {
            Ev::Drained
        } else {
            continue;
        };
        if tx.send(msg).is_err() {
            return;
        }
    }
}

impl Drop for H264Encoder {
    fn drop(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
            let shut = self
                .mft
                .cast::<IMFShutdown>()
                .map(|s| s.Shutdown().is_ok())
                .unwrap_or(false);
            if let Some(a) = &self.activate {
                let _ = a.ShutdownObject();
            }
            self.events = None;
            if let Some(h) = self.pump.take() {
                if shut {
                    // GetEvent returns MF_E_SHUTDOWN once the MFT is shut down.
                    let _ = h.join();
                } else {
                    // Cannot unblock GetEvent: let the thread end with the process.
                    drop(h);
                }
            }
        }
    }
}

/// VBV (bits): half a second of the target, at least two frames. A buffer of
/// only two frames starved keyframes at low bitrates (blurry first image and
/// blurry refinement); the session paces the bigger frames on the wire.
pub fn vbv_bits(bps: u32, fps: u32) -> u32 {
    (bps / 2).max(bps / fps.max(1) * 2)
}

/// Mean bitrate for one keyframe / refinement frame.
pub fn boosted_kbps(kbps: u32) -> u32 {
    kbps.saturating_mul(3).min(50_000).max(kbps)
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    #[test]
    fn keyframes_get_a_real_budget() {
        // 2 Mbit/s at 30 fps: half a second (125 KB), not two frames (16 KB).
        assert_eq!(vbv_bits(2_000_000, 30), 1_000_000);
        assert_eq!(vbv_bits(2_000_000, 1), 4_000_000);
        assert_eq!(boosted_kbps(2000), 6000);
        assert_eq!(boosted_kbps(40_000), 50_000);
    }
}

/// The smallest H.264 level (eAVEncH264VLevel: level x 10) for the frame
/// size and rate (Table A-1: max frame size and macroblock rate).
pub fn h264_level(width: u32, height: u32, fps: u32) -> u32 {
    const LEVELS: [(u32, u64, u64); 7] = [
        (31, 3600, 108_000),
        (32, 5120, 216_000),
        (41, 8192, 245_760),
        (42, 8704, 522_240),
        (50, 22_080, 589_824),
        (51, 36_864, 983_040),
        (52, 36_864, 2_073_600),
    ];
    let fs = u64::from(width.div_ceil(16)) * u64::from(height.div_ceil(16));
    let mbps = fs * u64::from(fps.max(1));
    LEVELS
        .iter()
        .find(|(_, max_fs, max_mbps)| fs <= *max_fs && mbps <= *max_mbps)
        .map_or(52, |l| l.0)
}

#[cfg(test)]
mod level_tests {
    #[test]
    fn levels_fit_the_frame() {
        assert_eq!(super::h264_level(1280, 720, 30), 31);
        assert_eq!(super::h264_level(1920, 1080, 30), 41);
        assert_eq!(super::h264_level(1920, 1080, 60), 42);
        assert_eq!(super::h264_level(2560, 1440, 60), 51);
        assert_eq!(super::h264_level(3840, 2160, 60), 52);
        assert_eq!(super::h264_level(7680, 4320, 60), 52);
    }
}
