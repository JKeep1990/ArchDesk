//! Process resource sampling for the 1 Hz CSV logger (ROADMAP M1, test plan
//! "Замер бюджетов ресурсов"): CPU via `GetProcessTimes`, private bytes and
//! working set via `GetProcessMemoryInfo`, GPU engine utilisation of this
//! process via the PDH `GPU Engine` counter set (vendor-neutral: WDDM
//! reports it for every GPU, including Intel UHD 600).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Performance::{
    PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA,
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhOpenQueryW,
};
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, GetProcessTimes};
use windows::core::w;

/// One resource sample.
#[derive(Debug, Clone, Default)]
pub struct Sample {
    /// CPU of this process as % of the whole machine (all cores = 100%).
    pub cpu_total_pct: f64,
    /// CPU as % of one core.
    pub cpu_core_pct: f64,
    pub private_mb: f64,
    pub working_set_mb: f64,
    /// Utilisation per GPU engine type (`3D`, `VideoEncode`, `VideoDecode`,
    /// `VideoProcessing`, `Copy`, ...), percent, summed over this process' contexts.
    pub gpu: BTreeMap<String, f64>,
}

impl Sample {
    pub fn gpu_engine(&self, name: &str) -> f64 {
        self.gpu.get(name).copied().unwrap_or(0.0)
    }

    /// Highest utilisation of an engine type not covered by the fixed CSV columns.
    pub fn gpu_other_max(&self) -> f64 {
        self.gpu
            .iter()
            .filter(|(k, _)| {
                !matches!(
                    k.as_str(),
                    "3D" | "VideoEncode" | "VideoDecode" | "VideoProcessing" | "Copy"
                )
            })
            .map(|(_, v)| *v)
            .fold(0.0, f64::max)
    }
}

struct GpuCounters {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
    prefix: String,
    buf: Vec<u8>,
}

impl GpuCounters {
    fn open() -> Option<Self> {
        unsafe {
            let mut query = PDH_HQUERY::default();
            if PdhOpenQueryW(None, 0, &mut query) != 0 {
                return None;
            }
            let mut counter = PDH_HCOUNTER::default();
            if PdhAddEnglishCounterW(
                query,
                w!("\\GPU Engine(*)\\Utilization Percentage"),
                0,
                &mut counter,
            ) != 0
            {
                PdhCloseQuery(query);
                return None;
            }
            PdhCollectQueryData(query);
            Some(GpuCounters {
                query,
                counter,
                prefix: format!("pid_{}_", GetCurrentProcessId()),
                buf: Vec::new(),
            })
        }
    }

    fn sample(&mut self) -> BTreeMap<String, f64> {
        let mut out = BTreeMap::new();
        unsafe {
            if PdhCollectQueryData(self.query) != 0 {
                return out;
            }
            let mut size = 0u32;
            let mut count = 0u32;
            let r = PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut size,
                &mut count,
                None,
            );
            if r != PDH_MORE_DATA || size == 0 {
                return out;
            }
            // u64-aligned buffer for the item array + strings.
            self.buf.resize(size as usize + 16, 0);
            let base = self.buf.as_mut_ptr();
            let aligned = base.add(base.align_offset(8)) as *mut PDH_FMT_COUNTERVALUE_ITEM_W;
            if PdhGetFormattedCounterArrayW(
                self.counter,
                PDH_FMT_DOUBLE,
                &mut size,
                &mut count,
                Some(aligned),
            ) != 0
            {
                return out;
            }
            for i in 0..count as usize {
                let item = &*aligned.add(i);
                if item.FmtValue.CStatus > 1 {
                    continue; // not valid / not new data
                }
                let Ok(name) = item.szName.to_string() else {
                    continue;
                };
                if !name.starts_with(&self.prefix) {
                    continue;
                }
                let Some(pos) = name.find("engtype_") else {
                    continue;
                };
                let engine = name[pos + 8..].to_string();
                let v = item.FmtValue.Anonymous.doubleValue;
                *out.entry(engine).or_insert(0.0) += v;
            }
        }
        for v in out.values_mut() {
            *v = v.min(100.0);
        }
        out
    }
}

impl Drop for GpuCounters {
    fn drop(&mut self) {
        unsafe {
            PdhCloseQuery(self.query);
        }
    }
}

fn filetime_100ns(f: FILETIME) -> u64 {
    (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime)
}

/// Samples this process' resource usage; call `sample()` about once a second.
pub struct ProcessMetrics {
    last_cpu: u64,
    last_wall: Instant,
    cores: f64,
    gpu: Option<GpuCounters>,
}

impl ProcessMetrics {
    /// `gpu`: also sample GPU engine utilisation (PDH; costs a little CPU itself).
    pub fn new(gpu: bool) -> Self {
        ProcessMetrics {
            last_cpu: cpu_time(),
            last_wall: Instant::now(),
            cores: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1) as f64,
            gpu: if gpu { GpuCounters::open() } else { None },
        }
    }

    pub fn sample(&mut self) -> Sample {
        let cpu = cpu_time();
        let now = Instant::now();
        let wall = now.duration_since(self.last_wall).as_secs_f64().max(1e-6);
        let used = (cpu.saturating_sub(self.last_cpu)) as f64 / 1e7;
        self.last_cpu = cpu;
        self.last_wall = now;
        let core_pct = used / wall * 100.0;
        let (private, ws) = memory();
        Sample {
            cpu_total_pct: core_pct / self.cores,
            cpu_core_pct: core_pct,
            private_mb: private as f64 / (1024.0 * 1024.0),
            working_set_mb: ws as f64 / (1024.0 * 1024.0),
            gpu: self
                .gpu
                .as_mut()
                .map(GpuCounters::sample)
                .unwrap_or_default(),
        }
    }
}

/// Samples [ProcessMetrics] on its own thread: PDH collection of the
/// GPU Engine set can take hundreds of milliseconds on busy systems and
/// must never stall the media pipeline.
pub struct Sampler {
    rx: Receiver<Sample>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Sampler {
    pub fn start(gpu: bool, period: Duration) -> Self {
        let (tx, rx) = channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("metrics".into())
            .spawn(move || {
                let mut m = ProcessMetrics::new(gpu);
                let mut next = Instant::now() + period;
                while !stop2.load(Ordering::Relaxed) {
                    let now = Instant::now();
                    if now < next {
                        std::thread::sleep((next - now).min(Duration::from_millis(50)));
                        continue;
                    }
                    next += period;
                    if next < now {
                        next = now + period;
                    }
                    if tx.send(m.sample()).is_err() {
                        return;
                    }
                }
            })
            .ok();
        Sampler { rx, stop, handle }
    }

    /// The most recent sample produced since the last call, if any.
    pub fn latest(&self) -> Option<Sample> {
        self.rx.try_iter().last()
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn cpu_time() -> u64 {
    let mut c = FILETIME::default();
    let mut e = FILETIME::default();
    let mut k = FILETIME::default();
    let mut u = FILETIME::default();
    unsafe {
        if GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u).is_err() {
            return 0;
        }
    }
    filetime_100ns(k) + filetime_100ns(u)
}

/// (private bytes, working set) of this process.
pub fn memory() -> (usize, usize) {
    let mut m = PROCESS_MEMORY_COUNTERS_EX {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
        ..Default::default()
    };
    unsafe {
        if GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut m as *mut PROCESS_MEMORY_COUNTERS_EX as *mut PROCESS_MEMORY_COUNTERS,
            m.cb,
        )
        .is_err()
        {
            return (0, 0);
        }
    }
    (m.PrivateUsage, m.WorkingSetSize)
}

/// Returns idle pages to the OS (after a session ends / while the main
/// window idles): empties the working set; pages fault back in on use.
pub fn trim_working_set() {
    use windows::Win32::System::Threading::SetProcessWorkingSetSize;
    // SAFETY: our own process; (-1, -1) = trim.
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_metrics_are_sane() {
        let mut m = ProcessMetrics::new(false);
        // Burn a little CPU so the delta is non-zero.
        let t = Instant::now();
        let mut x = 0u64;
        while t.elapsed().as_millis() < 50 {
            x = x.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        }
        std::hint::black_box(x);
        let s = m.sample();
        // Process-wide: other tests run in parallel, so up to all cores.
        let cores = std::thread::available_parallelism().map_or(64, |n| n.get()) as f64;
        assert!(
            s.cpu_core_pct > 1.0 && s.cpu_core_pct <= 100.0 * cores + 1.0,
            "{s:?}"
        );
        assert!(s.private_mb > 0.1 && s.working_set_mb > 0.1, "{s:?}");
    }
}
