//! Graphics capability report (`ArchDesk.exe --gpu-report`, Settings >
//! General > Graphics & performance): adapters with vendor, driver version,
//! dedicated memory, the highest Direct3D 11 and Direct3D 12 feature level
//! (D3D12 is loaded at run time, never linked), H.264 D3D11VA decode
//! support, WARP, H.264 encoder MFTs and Vulkan (informational: loader
//! version and physical device names). All probing is read-only.

use std::ffi::c_void;

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter1, IDXGIDevice};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
};
use windows::core::{GUID, Interface, PCSTR, w};

use super::d3d;

/// Facts about one adapter.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AdapterCaps {
    pub name: String,
    pub vendor: String,
    pub vendor_id: u32,
    pub driver: String,
    pub dedicated_mb: u64,
    pub software: bool,
    /// e.g. "11_1"; None = no D3D11 device.
    pub d3d11: Option<String>,
    /// e.g. "12_1"; None = no D3D12 (or d3d12.dll missing).
    pub d3d12: Option<String>,
    /// D3D11VA H.264 (VLD, no film grain) decode profile.
    pub h264_decode: bool,
    /// DXGI enumeration index (device creation).
    pub dxgi_index: u32,
}

/// The whole machine.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GpuReport {
    pub adapters: Vec<AdapterCaps>,
    pub warp: bool,
    /// H.264 encoder MFTs: (name, hardware).
    pub encoders: Vec<(String, bool)>,
    /// Vulkan loader: (instance version, physical devices); None = no loader.
    pub vulkan: Option<(String, Vec<String>)>,
    /// Running in a remote desktop session (no real GPU for the UI).
    pub remote_session: bool,
}

fn level_name(l: D3D_FEATURE_LEVEL) -> String {
    let v = l.0 as u32;
    format!("{}_{}", v >> 12, (v >> 8) & 0xf)
}

const D3D11_LEVELS: [D3D_FEATURE_LEVEL; 9] = [
    D3D_FEATURE_LEVEL_12_1,
    D3D_FEATURE_LEVEL_12_0,
    D3D_FEATURE_LEVEL_11_1,
    D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_10_0,
    D3D_FEATURE_LEVEL_9_3,
    D3D_FEATURE_LEVEL_9_2,
    D3D_FEATURE_LEVEL_9_1,
];

/// Highest D3D11 feature level of `adapter` (or WARP when `None`).
fn d3d11_level(adapter: Option<&IDXGIAdapter1>) -> Option<D3D_FEATURE_LEVEL> {
    let driver = if adapter.is_some() {
        D3D_DRIVER_TYPE_UNKNOWN
    } else {
        D3D_DRIVER_TYPE_WARP
    };
    let base: Option<windows::Win32::Graphics::Dxgi::IDXGIAdapter> =
        adapter.and_then(|a| a.cast().ok());
    for levels in [&D3D11_LEVELS[..], &D3D11_LEVELS[2..]] {
        let mut got = D3D_FEATURE_LEVEL::default();
        // SAFETY: feature-level query only (no device returned).
        let r = unsafe {
            D3D11CreateDevice(
                base.as_ref(),
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_FLAG(0),
                Some(levels),
                D3D11_SDK_VERSION,
                None,
                Some(&mut got),
                None,
            )
        };
        if r.is_ok() {
            return Some(got);
        }
    }
    None
}

/// `ID3D12Device` IID.
const IID_D3D12_DEVICE: GUID = GUID::from_u128(0x189819f1_1db6_4b57_be54_1821339b85f7);

type D3d12CreateDevice =
    unsafe extern "system" fn(*mut c_void, D3D_FEATURE_LEVEL, *const GUID, *mut *mut c_void) -> i32;

/// Highest D3D12 feature level (d3d12.dll loaded at run time).
fn d3d12_level(adapter: &IDXGIAdapter1) -> Option<D3D_FEATURE_LEVEL> {
    // SAFETY: optional system DLL; the function pointer has the documented signature.
    unsafe {
        let lib = LoadLibraryExW(w!("d3d12.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        let f = GetProcAddress(lib, PCSTR(c"D3D12CreateDevice".as_ptr().cast()))?;
        let create: D3d12CreateDevice = std::mem::transmute(f);
        for l in [
            D3D_FEATURE_LEVEL_12_2,
            D3D_FEATURE_LEVEL_12_1,
            D3D_FEATURE_LEVEL_12_0,
            D3D_FEATURE_LEVEL_11_1,
            D3D_FEATURE_LEVEL_11_0,
        ] {
            // ppDevice = null: only asks whether a device could be created (S_FALSE).
            let hr = create(adapter.as_raw(), l, &IID_D3D12_DEVICE, std::ptr::null_mut());
            if hr >= 0 {
                return Some(l);
            }
        }
        None
    }
}

fn driver_version(adapter: &IDXGIAdapter1) -> String {
    // SAFETY: plain query.
    match unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID) } {
        Ok(v) => {
            let v = v as u64;
            format!(
                "{}.{}.{}.{}",
                v >> 48,
                (v >> 32) & 0xffff,
                (v >> 16) & 0xffff,
                v & 0xffff
            )
        }
        Err(_) => String::new(),
    }
}

fn h264_decode(adapter: &IDXGIAdapter1) -> bool {
    let mut dev = None;
    // SAFETY: a device with video support, released at the end.
    let ok = unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            None,
        )
    };
    let Some(dev) = dev.filter(|_| ok.is_ok()) else {
        return false;
    };
    let Ok(vd) = dev.cast::<ID3D11VideoDevice>() else {
        return false;
    };
    // SAFETY: profile enumeration on a live video device.
    unsafe {
        (0..vd.GetVideoDecoderProfileCount()).any(|i| {
            vd.GetVideoDecoderProfile(i)
                .is_ok_and(|g| g == D3D11_DECODER_PROFILE_H264_VLD_NOFGT)
        })
    }
}

/// Vulkan loader version and physical device names (vulkan-1.dll at run time).
fn vulkan() -> Option<(String, Vec<String>)> {
    type GetProc = unsafe extern "system" fn(*mut c_void, *const u8) -> *const c_void;
    type EnumVer = unsafe extern "system" fn(*mut u32) -> i32;
    type CreateInst =
        unsafe extern "system" fn(*const c_void, *const c_void, *mut *mut c_void) -> i32;
    type EnumDev = unsafe extern "system" fn(*mut c_void, *mut u32, *mut *mut c_void) -> i32;
    type DevProps = unsafe extern "system" fn(*mut c_void, *mut u8);
    type Destroy = unsafe extern "system" fn(*mut c_void, *const c_void);
    // SAFETY: optional loader; every function pointer has the Vulkan 1.0
    // signature; structures are laid out per the specification (x64).
    unsafe {
        let lib = LoadLibraryExW(w!("vulkan-1.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
        let gp: GetProc = std::mem::transmute(GetProcAddress(
            lib,
            PCSTR(c"vkGetInstanceProcAddr".as_ptr().cast()),
        )?);
        let ver = gp(
            std::ptr::null_mut(),
            c"vkEnumerateInstanceVersion".as_ptr().cast(),
        );
        let api = if ver.is_null() {
            0x0040_0000 // 1.0
        } else {
            let f: EnumVer = std::mem::transmute(ver);
            let mut v = 0u32;
            f(&mut v);
            v
        };
        let version = format!(
            "{}.{}.{}",
            (api >> 22) & 0x7f,
            (api >> 12) & 0x3ff,
            api & 0xfff
        );
        let create = gp(std::ptr::null_mut(), c"vkCreateInstance".as_ptr().cast());
        if create.is_null() {
            return Some((version, Vec::new()));
        }
        let create: CreateInst = std::mem::transmute(create);
        // VkInstanceCreateInfo: sType(=1) at 0, everything else zero.
        let mut info = [0u8; 64];
        info[0] = 1;
        let mut inst: *mut c_void = std::ptr::null_mut();
        if create(info.as_ptr().cast(), std::ptr::null(), &mut inst) != 0 || inst.is_null() {
            return Some((version, Vec::new()));
        }
        let mut names = Vec::new();
        let ed = gp(inst, c"vkEnumeratePhysicalDevices".as_ptr().cast());
        let pr = gp(inst, c"vkGetPhysicalDeviceProperties".as_ptr().cast());
        if !ed.is_null() && !pr.is_null() {
            let ed: EnumDev = std::mem::transmute(ed);
            let pr: DevProps = std::mem::transmute(pr);
            let mut n = 0u32;
            ed(inst, &mut n, std::ptr::null_mut());
            let mut devs = vec![std::ptr::null_mut(); n.min(16) as usize];
            let mut n2 = devs.len() as u32;
            ed(inst, &mut n2, devs.as_mut_ptr());
            for d in devs.iter().take(n2 as usize) {
                // VkPhysicalDeviceProperties (~824 bytes): deviceName[256] at 20.
                let mut buf = vec![0u8; 2048];
                pr(*d, buf.as_mut_ptr());
                let name = &buf[20..276];
                let end = name.iter().position(|b| *b == 0).unwrap_or(name.len());
                names.push(String::from_utf8_lossy(&name[..end]).into_owned());
            }
        }
        let de = gp(inst, c"vkDestroyInstance".as_ptr().cast());
        if !de.is_null() {
            let de: Destroy = std::mem::transmute(de);
            de(inst, std::ptr::null());
        }
        Some((version, names))
    }
}

/// Probes the machine (takes ~0.1-0.5 s: devices are created and released).
pub fn probe() -> GpuReport {
    let mut r = GpuReport::default();
    for (a, info) in d3d::adapters().unwrap_or_default() {
        r.adapters.push(AdapterCaps {
            vendor: info.vendor_name().to_owned(),
            vendor_id: info.vendor_id,
            dxgi_index: info.index,
            name: info.name.clone(),
            driver: driver_version(&a),
            dedicated_mb: info.dedicated_vram_mb,
            software: info.software,
            d3d11: d3d11_level(Some(&a)).map(level_name),
            d3d12: d3d12_level(&a).map(level_name),
            h264_decode: !info.software && h264_decode(&a),
        });
    }
    r.warp = d3d11_level(None).is_some();
    r.encoders = super::encoder::enumerate(super::encoder::EncoderPref::Auto)
        .into_iter()
        .map(|c| (c.info.name, c.info.hardware))
        .collect();
    r.vulkan = vulkan();
    // SAFETY: trivial query (SM_REMOTESESSION).
    r.remote_session = unsafe {
        windows::Win32::UI::WindowsAndMessaging::GetSystemMetrics(
            windows::Win32::UI::WindowsAndMessaging::SM_REMOTESESSION,
        )
    } != 0;
    r
}

fn clean(s: &str) -> String {
    s.replace(['\t', '\n', '\r'], " ")
}

impl GpuReport {
    /// Line-based form for the out-of-process probe (`--gpu-probe-wire`):
    /// the UI process never loads the user-mode GPU drivers just to list them.
    pub fn to_wire(&self) -> String {
        let o = |v: &Option<String>| v.as_deref().map(clean).unwrap_or_default();
        let b = |v: bool| if v { "1" } else { "0" };
        let mut s = format!(
            "archdesk-gpu 1\nwarp\t{}\nremote\t{}\n",
            b(self.warp),
            b(self.remote_session)
        );
        for a in &self.adapters {
            s.push_str(&format!(
                "adapter\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
                clean(&a.name),
                clean(&a.vendor),
                a.vendor_id,
                clean(&a.driver),
                a.dedicated_mb,
                b(a.software),
                o(&a.d3d11),
                o(&a.d3d12),
                b(a.h264_decode),
                a.dxgi_index
            ));
        }
        for (n, hw) in &self.encoders {
            s.push_str(&format!("encoder\t{}\t{}\n", clean(n), b(*hw)));
        }
        if let Some((v, devs)) = &self.vulkan {
            s.push_str(&format!("vulkan\t{}", clean(v)));
            for d in devs {
                s.push_str(&format!("\t{}", clean(d)));
            }
            s.push('\n');
        }
        s
    }

    /// Parses [`GpuReport::to_wire`]; None when the header is missing.
    pub fn from_wire(text: &str) -> Option<GpuReport> {
        let mut lines = text.lines();
        if lines.next()?.trim() != "archdesk-gpu 1" {
            return None;
        }
        let mut r = GpuReport::default();
        let opt = |s: &str| (!s.is_empty()).then(|| s.to_owned());
        for line in lines {
            let f: Vec<&str> = line.trim_end_matches('\r').split('\t').collect();
            match (f[0], f.len()) {
                ("warp", 2) => r.warp = f[1] == "1",
                ("remote", 2) => r.remote_session = f[1] == "1",
                ("adapter", 11) => r.adapters.push(AdapterCaps {
                    name: f[1].to_owned(),
                    vendor: f[2].to_owned(),
                    vendor_id: f[3].parse().ok()?,
                    driver: f[4].to_owned(),
                    dedicated_mb: f[5].parse().ok()?,
                    software: f[6] == "1",
                    d3d11: opt(f[7]),
                    d3d12: opt(f[8]),
                    h264_decode: f[9] == "1",
                    dxgi_index: f[10].parse().ok()?,
                }),
                ("encoder", 3) => r.encoders.push((f[1].to_owned(), f[2] == "1")),
                ("vulkan", n) if n >= 2 => {
                    r.vulkan = Some((
                        f[1].to_owned(),
                        f[2..].iter().map(|s| (*s).to_owned()).collect(),
                    ))
                }
                _ => {}
            }
        }
        Some(r)
    }

    /// Plain-text report (Copy report / `--gpu-report`).
    pub fn text(&self) -> String {
        let mut s = String::new();
        let yes = |b: bool| if b { "yes" } else { "no" };
        for (i, a) in self.adapters.iter().enumerate() {
            s.push_str(&format!(
                "adapter {i}: {} ({}, 0x{:04X}){}\n  driver {} | dedicated {} MB | D3D11 {} | D3D12 {} | H.264 D3D11VA decode {}\n",
                a.name,
                a.vendor,
                a.vendor_id,
                if a.software { " [software]" } else { "" },
                if a.driver.is_empty() { "?" } else { &a.driver },
                a.dedicated_mb,
                a.d3d11.as_deref().unwrap_or("-"),
                a.d3d12.as_deref().unwrap_or("-"),
                yes(a.h264_decode),
            ));
        }
        s.push_str(&format!("WARP (software D3D11): {}\n", yes(self.warp)));
        s.push_str("DXVA2 (D3D9) decode: not used by this build\n");
        for (n, hw) in &self.encoders {
            s.push_str(&format!(
                "H.264 encoder: {n} ({})\n",
                if *hw { "hardware" } else { "software" }
            ));
        }
        match &self.vulkan {
            Some((v, d)) => s.push_str(&format!(
                "Vulkan {v}: {}\n",
                if d.is_empty() {
                    "no devices".into()
                } else {
                    d.join(", ")
                }
            )),
            None => s.push_str("Vulkan: no loader\n"),
        }
        s.push_str(&format!(
            "remote desktop session: {}\n",
            yes(self.remote_session)
        ));
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_round_trip() {
        let r = GpuReport {
            adapters: vec![AdapterCaps {
                name: "GPU\tone".into(),
                vendor: "NVIDIA".into(),
                vendor_id: 0x10de,
                driver: "31.0".into(),
                dedicated_mb: 8192,
                software: false,
                d3d11: Some("11_1".into()),
                d3d12: None,
                h264_decode: true,
                dxgi_index: 1,
            }],
            warp: true,
            encoders: vec![("NVENC".into(), true), ("MS".into(), false)],
            vulkan: Some(("1.3".into(), vec!["a".into(), "b".into()])),
            remote_session: true,
        };
        let back = GpuReport::from_wire(&r.to_wire()).unwrap();
        assert_eq!(back.adapters[0].name, "GPU one");
        let mut want = r.clone();
        want.adapters[0].name = "GPU one".into();
        assert_eq!(back, want);
        assert_eq!(
            GpuReport::from_wire(&GpuReport::default().to_wire()),
            Some(GpuReport::default())
        );
        assert!(GpuReport::from_wire("junk").is_none());
    }
}
