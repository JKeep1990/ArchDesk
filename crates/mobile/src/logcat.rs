//! `tracing` output to logcat (tag `ArchDesk`); stderr off Android.

use std::io::Write;
use std::sync::Once;

#[cfg(target_os = "android")]
mod sys {
    use std::ffi::{CString, c_char, c_int};

    #[link(name = "log")]
    unsafe extern "C" {
        fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
    }

    /// ANDROID_LOG_INFO.
    const INFO: c_int = 4;

    pub fn write(line: &str) {
        let tag = c"ArchDesk";
        let Ok(text) = CString::new(line.replace('\0', " ")) else {
            return;
        };
        // SAFETY: both pointers are valid NUL-terminated strings for the call.
        unsafe {
            __android_log_write(INFO, tag.as_ptr(), text.as_ptr());
        }
    }
}

#[cfg(not(target_os = "android"))]
mod sys {
    pub fn write(line: &str) {
        eprintln!("{line}");
    }
}

/// Collects one event and writes it as one log line on drop.
#[derive(Default)]
pub struct Line(Vec<u8>);

impl Write for Line {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for Line {
    fn drop(&mut self) {
        let s = String::from_utf8_lossy(&self.0);
        let s = s.trim_end();
        if !s.is_empty() {
            sys::write(s);
        }
    }
}

pub fn init() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let _ = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_target(true)
            .with_max_level(tracing::Level::INFO)
            .with_writer(Line::default)
            .try_init();
    });
}
