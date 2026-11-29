//! Windows media pipeline. All COM objects here live on the thread that
//! created them (MTA); async hardware MFTs additionally use an event thread.

pub mod aec;
pub mod audio;
pub mod bench;
pub mod camera;
pub mod capture;
pub mod convert;
pub mod d3d;
pub mod decoder;
pub mod dshow;
pub mod encoder;
pub mod gpuinfo;
pub mod live;
pub mod metrics;
pub mod render;
pub mod synthetic;
pub mod wgc;

use std::fmt;
use std::sync::OnceLock;
use std::time::Instant;

use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_LITE, MFShutdown, MFStartup};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoIncrementMTAUsage, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::core::{HRESULT, w};

/// Error with a human-readable context ("what were we doing").
#[derive(Debug, Clone)]
pub struct MediaError {
    pub context: String,
    pub hr: Option<HRESULT>,
    pub message: String,
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.hr {
            Some(hr) => write!(
                f,
                "{}: {} (0x{:08X})",
                self.context, self.message, hr.0 as u32
            ),
            None => write!(f, "{}: {}", self.context, self.message),
        }
    }
}

impl std::error::Error for MediaError {}

impl MediaError {
    pub fn msg(context: impl Into<String>, message: impl Into<String>) -> Self {
        MediaError {
            context: context.into(),
            hr: None,
            message: message.into(),
        }
    }
}

pub type Result<T> = std::result::Result<T, MediaError>;

/// Adds context to `windows::core::Result`.
pub trait Ctx<T> {
    fn ctx(self, context: &str) -> Result<T>;
}

impl<T> Ctx<T> for windows::core::Result<T> {
    fn ctx(self, context: &str) -> Result<T> {
        self.map_err(|e| MediaError {
            context: context.to_string(),
            hr: Some(e.code()),
            message: e.message().trim().to_string(),
        })
    }
}

/// Keeps the process-wide MTA alive for the whole process lifetime (call it
/// once, early, in every process mode; later calls do nothing).
///
/// windows-rs caches agile WinRT activation factories process-wide (e.g.
/// `GraphicsCaptureSession::IsSupported`). When the last apartment goes
/// away (an MTA thread calls CoUninitialize / exits), COM unloads the
/// in-proc server DLL and the cached factory dangles: the next call reads
/// the vtable of an unloaded DLL (ACCESS_VIOLATION, seen in the share
/// picker). An MTA usage count that is never released keeps COM and the
/// loaded servers alive. Returns false when COM refused (logged).
pub fn keep_mta_alive() -> bool {
    static KEPT: OnceLock<bool> = OnceLock::new();
    *KEPT.get_or_init(|| {
        // SAFETY: no arguments besides the cookie, which is deliberately
        // never passed to CoDecrementMTAUsage (process lifetime).
        match unsafe { CoIncrementMTAUsage() } {
            Ok(_cookie) => true,
            Err(e) => {
                tracing::warn!(error = %e, "CoIncrementMTAUsage failed; WinRT factories may dangle");
                false
            }
        }
    })
}

/// COM (MTA) initialisation for the current thread; uninitialises on drop.
pub struct ComGuard {
    owns: bool,
}

impl ComGuard {
    pub fn init_mta() -> Self {
        // S_FALSE (already initialised) also needs a matching CoUninitialize;
        // RPC_E_CHANGED_MODE (STA thread) must not be balanced.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        ComGuard { owns: hr.is_ok() }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.owns {
            unsafe { CoUninitialize() };
        }
    }
}

/// Media Foundation startup; shuts MF down on drop.
pub struct MfGuard(());

impl MfGuard {
    pub fn start() -> Result<Self> {
        // ArchDesk.exe delay-loads mfplat.dll so that it still starts on Windows
        // N/KN editions without the Media Feature Pack (tile codec only). A
        // delay-load failure would be an SEH crash, so probe for the DLL first.
        if unsafe { LoadLibraryExW(w!("mfplat.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }.is_err()
        {
            return Err(MediaError::msg(
                "Media Foundation",
                "mfplat.dll is missing (Windows N edition without the Media Feature Pack?); H.264 is unavailable",
            ));
        }
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.ctx("MFStartup")?;
        Ok(MfGuard(()))
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        let _ = unsafe { MFShutdown() };
    }
}

fn epoch() -> Instant {
    static START: OnceLock<Instant> = OnceLock::new();
    *START.get_or_init(Instant::now)
}

/// Monotonic time in 100 ns units (Media Foundation sample time base).
pub fn now_100ns() -> i64 {
    (epoch().elapsed().as_nanos() / 100) as i64
}

/// Converts a 100 ns timestamp back to a `Duration` since the epoch.
pub fn ticks_to_duration(t: i64) -> std::time::Duration {
    std::time::Duration::from_nanos((t.max(0) as u64) * 100)
}

/// Wrapper to move COM pointers to another thread when the object is known
/// to be free-threaded (e.g. async MFT event generators).
pub(crate) struct SendPtr<T>(pub T);
// SAFETY: only used for objects documented as free-threaded (MTA), see call sites.
unsafe impl<T> Send for SendPtr<T> {}

/// Even dimensions that fit `max_h` while keeping the aspect ratio.
pub fn fit_even(w: u32, h: u32, max_h: Option<u32>) -> (u32, u32) {
    let (mut ow, mut oh) = (w, h);
    if let Some(m) = max_h
        && h > m
        && m > 0
    {
        oh = m;
        ow = ((u64::from(w) * u64::from(m)) / u64::from(h)) as u32;
    }
    ((ow & !1).max(2), (oh & !1).max(2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_even_keeps_aspect() {
        assert_eq!(fit_even(1920, 1080, Some(720)), (1280, 720));
        assert_eq!(fit_even(1921, 1081, None), (1920, 1080));
        assert_eq!(fit_even(2560, 1440, Some(1440)), (2560, 1440));
        assert_eq!(fit_even(1366, 768, Some(720)), (1280, 720));
    }
}
