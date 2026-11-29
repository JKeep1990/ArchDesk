//! D3D11 device creation on a specific DXGI adapter.
//!
//! The capture device must be created on the adapter that owns the captured
//! output (hybrid laptops: iGPU drives the panel, dGPU is separate), and the
//! hardware encoder must belong to that same adapter. Nothing assumes a
//! vendor; the software adapter (WARP / Basic Render Driver) is accepted too.

use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11VideoDevice,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIAdapter1, IDXGIFactory1,
};
use windows::core::Interface;

use super::{Ctx, Result};

/// Human-readable adapter facts (for logs, CSV and encoder matching).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdapterInfo {
    pub index: u32,
    pub name: String,
    pub vendor_id: u32,
    pub device_id: u32,
    pub luid: i64,
    pub dedicated_vram_mb: u64,
    pub software: bool,
}

impl AdapterInfo {
    pub fn vendor_name(&self) -> &'static str {
        match self.vendor_id {
            0x10DE => "NVIDIA",
            0x8086 => "Intel",
            0x1002 | 0x1022 => "AMD",
            0x1414 => "Microsoft",
            0x5143 => "Qualcomm",
            _ => "other",
        }
    }
}

/// A D3D11 device + immediate context bound to one adapter.
#[derive(Clone)]
pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub adapter: IDXGIAdapter1,
    pub info: AdapterInfo,
    /// The device was created with `VIDEO_SUPPORT` and exposes `ID3D11VideoDevice`.
    pub video: bool,
}

pub fn factory() -> Result<IDXGIFactory1> {
    unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }.ctx("CreateDXGIFactory1")
}

pub fn adapter_info(adapter: &IDXGIAdapter1, index: u32) -> Result<AdapterInfo> {
    let d = unsafe { adapter.GetDesc1() }.ctx("IDXGIAdapter1::GetDesc1")?;
    let len = d
        .Description
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(d.Description.len());
    Ok(AdapterInfo {
        index,
        name: String::from_utf16_lossy(&d.Description[..len]),
        vendor_id: d.VendorId,
        device_id: d.DeviceId,
        luid: (i64::from(d.AdapterLuid.HighPart) << 32) | i64::from(d.AdapterLuid.LowPart),
        dedicated_vram_mb: (d.DedicatedVideoMemory / (1024 * 1024)) as u64,
        software: (d.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0,
    })
}

/// All adapters in DXGI order (index 0 = the one driving the primary display).
pub fn adapters() -> Result<Vec<(IDXGIAdapter1, AdapterInfo)>> {
    let f = factory()?;
    let mut out = Vec::new();
    let mut i = 0;
    while let Ok(a) = unsafe { f.EnumAdapters1(i) } {
        let info = adapter_info(&a, i)?;
        out.push((a, info));
        i += 1;
    }
    Ok(out)
}

const LEVELS: [D3D_FEATURE_LEVEL; 4] = [
    D3D_FEATURE_LEVEL_11_1,
    D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_10_0,
];

fn try_create(
    adapter: &IDXGIAdapter1,
    flags: D3D11_CREATE_DEVICE_FLAG,
) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            Default::default(),
            flags,
            Some(&LEVELS),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    match (device, context) {
        (Some(d), Some(c)) => Ok((d, c)),
        _ => Err(windows::core::Error::from_hresult(
            windows::Win32::Foundation::E_FAIL,
        )),
    }
}

/// Creates a device on `adapter` (or adapter 0). Tries with video support
/// first; falls back to a plain device (then the CPU conversion path is used).
pub fn create_device(adapter: Option<(&IDXGIAdapter1, u32)>) -> Result<Gpu> {
    let (adapter, index) = match adapter {
        Some((a, i)) => (a.clone(), i),
        None => (
            unsafe { factory()?.EnumAdapters1(0) }.ctx("EnumAdapters1(0)")?,
            0,
        ),
    };
    let info = adapter_info(&adapter, index)?;
    let (device, context, video) = match try_create(
        &adapter,
        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT | windows::Win32::Graphics::Direct3D11::D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS,
    ) {
        Ok((d, c)) => {
            let video = d.cast::<ID3D11VideoDevice>().is_ok();
            (d, c, video)
        }
        Err(e) => {
            tracing::warn!(adapter = %info.name, error = %e, "D3D11 device without video support");
            let (d, c) =
                try_create(&adapter, D3D11_CREATE_DEVICE_BGRA_SUPPORT).ctx("D3D11CreateDevice")?;
            (d, c, false)
        }
    };
    // Media Foundation (async hardware MFTs, DXVA decoder) uses the device
    // from its own threads.
    if let Ok(mt) = context.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }
    Ok(Gpu {
        device,
        context,
        adapter,
        info,
        video,
    })
}

/// A D3D11 device on WARP (the software rasterizer): the safe presentation
/// path for odd drivers and remote sessions.
pub fn create_warp() -> Result<Gpu> {
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_WARP;
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_WARP,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&LEVELS),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .ctx("D3D11CreateDevice(WARP)")?;
    }
    let (Some(device), Some(context)) = (device, context) else {
        return Err(super::MediaError::msg("WARP", "no device"));
    };
    let adapter: IDXGIAdapter1 = unsafe {
        device
            .cast::<IDXGIDevice>()
            .ctx("IDXGIDevice")?
            .GetAdapter()
            .ctx("GetAdapter")?
            .cast()
            .ctx("IDXGIAdapter1")?
    };
    let info = adapter_info(&adapter, u32::MAX)?;
    if let Ok(mt) = context.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }
    Ok(Gpu {
        device,
        context,
        adapter,
        info,
        video: false,
    })
}
