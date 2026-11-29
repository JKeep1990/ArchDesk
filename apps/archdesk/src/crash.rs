//! Crash reporting that works with `panic = "abort"`.
//!
//! * Panic hook: message, location, backtrace, version and a config summary
//!   go to `ArchDesk-crash.log` and the session log, written and flushed
//!   synchronously before the process aborts.
//! * Unhandled SEH exceptions (`SetUnhandledExceptionFilter`): code,
//!   address, module + offset and a short stack (module + offset per frame)
//!   are appended to `ArchDesk-crash.log`, and a small minidump
//!   (`ArchDesk-<time>.dmp`, normal + thread info) is written next to it.
//!   Only the last 3 dumps are kept.
//! * A `crash-pending` marker makes the next start offer the folder
//!   ([`take_pending`]).
//!
//! Fail-fast terminations (`__fastfail`, e.g. a Rust abort) skip the SEH
//! filter; the panic hook covers the Rust side of those.

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use windows_sys::Win32::Foundation::HMODULE;
/// Let the default handling (WER) continue after we logged.
const EXCEPTION_CONTINUE_SEARCH: i32 = 0;
use windows_sys::Win32::System::Diagnostics::Debug::{
    EXCEPTION_POINTERS, RtlCaptureStackBackTrace, SetUnhandledExceptionFilter,
};
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleFileNameW, GetModuleHandleExW,
};

struct Ctx {
    dir: PathBuf,
    log: Option<PathBuf>,
    summary: String,
}

static CTX: OnceLock<Ctx> = OnceLock::new();

const LOG_NAME: &str = "ArchDesk-crash.log";
const MARKER: &str = "crash-pending";
const KEEP_DUMPS: usize = 3;
/// Minidump contents: modules, threads, filtered stacks (no heap, no secrets).
#[cfg(windows)]
const DUMP_FLAGS: windows_sys::Win32::System::Diagnostics::Debug::MINIDUMP_TYPE = {
    use windows_sys::Win32::System::Diagnostics::Debug::{
        MiniDumpFilterMemory, MiniDumpNormal, MiniDumpWithThreadInfo,
    };
    MiniDumpNormal | MiniDumpWithThreadInfo | MiniDumpFilterMemory
};

/// Folder with crash logs and dumps.
pub fn dir_of(data_dir: &Path) -> PathBuf {
    data_dir.join("crash")
}

/// Installs the panic hook and the exception filter (once per process).
pub fn install(data_dir: &Path, log_file: Option<&Path>, summary: String) {
    let dir = dir_of(data_dir);
    let _ = CTX.set(Ctx {
        dir,
        log: log_file.map(Path::to_path_buf),
        summary,
    });
    std::panic::set_hook(Box::new(|info| {
        let loc = info.location().map_or_else(
            || "?".into(),
            |l| format!("{}:{}:{}", l.file(), l.line(), l.column()),
        );
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_owned())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "(non-string panic payload)".into());
        let thread = std::thread::current();
        let bt = std::backtrace::Backtrace::force_capture();
        let text = format!(
            "PANIC in thread '{}' at {loc}: {msg}\nbacktrace:\n{bt}\n",
            thread.name().unwrap_or("?")
        );
        report(&text, true);
    }));
    // SAFETY: plain function pointers that live for the whole process.
    unsafe {
        SetUnhandledExceptionFilter(Some(filter));
        // First chance: fatal codes are logged (with a dump) even when a
        // handler further up swallows them or the process is torn down.
        windows_sys::Win32::System::Diagnostics::Debug::AddVectoredExceptionHandler(
            1,
            Some(vectored),
        );
        // CRT invalid parameters are logged instead of fail-fast; the CRT
        // function then returns its error code to the caller.
        _set_invalid_parameter_handler(Some(invalid_parameter));
    }
}

unsafe extern "C" {
    fn _set_invalid_parameter_handler(
        h: Option<unsafe extern "C" fn(*const u16, *const u16, *const u16, u32, usize)>,
    ) -> Option<unsafe extern "C" fn(*const u16, *const u16, *const u16, u32, usize)>;
}

unsafe extern "C" fn invalid_parameter(
    _expr: *const u16,
    _func: *const u16,
    _file: *const u16,
    _line: u32,
    _reserved: usize,
) {
    let mut frames = [std::ptr::null_mut(); 32];
    // SAFETY: valid buffer.
    let n = unsafe {
        RtlCaptureStackBackTrace(
            1,
            frames.len() as u32,
            frames.as_mut_ptr(),
            std::ptr::null_mut(),
        )
    };
    let mut text = String::from(
        "CRT INVALID PARAMETER (call returned an error instead of fail-fast)\nstack:\n",
    );
    for f in &frames[..n as usize] {
        let (m, o) = module_of(*f as usize);
        let _ = writeln!(text, "  {m}+0x{o:X}");
    }
    report_with(&text, true, false);
}

/// Codes that end the process when unhandled; logged at first chance.
fn fatal_code(code: u32) -> bool {
    matches!(
        code,
        0xC000_000D | 0xC000_0374 | 0xC000_00FD | 0xC000_0409 | 0xC000_0008
    )
}

static VEH_DONE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

unsafe extern "system" fn vectored(ep: *mut EXCEPTION_POINTERS) -> i32 {
    // SAFETY: the system passes valid exception pointers.
    let code = unsafe {
        let r = (*ep).ExceptionRecord;
        if r.is_null() {
            0
        } else {
            (*r).ExceptionCode as u32
        }
    };
    if fatal_code(code) && !VEH_DONE.swap(true, std::sync::atomic::Ordering::SeqCst) {
        describe(ep, "FIRST-CHANCE");
    }
    EXCEPTION_CONTINUE_SEARCH
}

fn header() -> String {
    let summary = CTX.get().map_or("", |c| c.summary.as_str());
    format!(
        "==== {} ArchDesk {} (protocol {}) pid {} ====\n{summary}\n",
        archdesk_config::now_ms() / 1000,
        env!("CARGO_PKG_VERSION"),
        archdesk_proto::PROTO_VERSION,
        std::process::id(),
    )
}

/// Appends `text` to the crash log (and the session log), flushed to disk.
fn report(text: &str, to_session_log: bool) {
    report_with(text, to_session_log, true);
}

/// `pending`: the next start shows the "closed unexpectedly" notice.
fn report_with(text: &str, to_session_log: bool, pending: bool) {
    let Some(c) = CTX.get() else {
        let _ = writeln!(std::io::stderr(), "{text}");
        return;
    };
    let _ = std::fs::create_dir_all(&c.dir);
    let full = format!("{}{text}\n", header());
    let append = |p: &Path| {
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
        {
            let _ = f.write_all(full.as_bytes());
            let _ = f.sync_all();
        }
    };
    append(&c.dir.join(LOG_NAME));
    if to_session_log && let Some(l) = &c.log {
        append(l);
    }
    if pending {
        let _ = std::fs::write(c.dir.join(MARKER), b"1");
    }
}

/// (module file name, offset) of a code address.
fn module_of(addr: usize) -> (String, usize) {
    let mut m: HMODULE = std::ptr::null_mut();
    // SAFETY: address lookup without changing the module's reference count.
    let ok = unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            addr as *const u16,
            &mut m,
        )
    };
    if ok == 0 || m.is_null() {
        return ("?".into(), addr);
    }
    let mut buf = [0u16; 260];
    // SAFETY: valid module and buffer.
    let n = unsafe { GetModuleFileNameW(m, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    let path = String::from_utf16_lossy(&buf[..n]);
    let name = path.rsplit('\\').next().unwrap_or(&path).to_owned();
    (name, addr.wrapping_sub(m as usize))
}

/// Exception code names for the log.
pub fn code_name(code: u32) -> &'static str {
    match code {
        0xC000_0005 => "ACCESS_VIOLATION",
        0xC000_000D => "INVALID_PARAMETER",
        0xC000_0008 => "INVALID_HANDLE",
        0xC000_0374 => "HEAP_CORRUPTION",
        0xC000_0409 => "STACK_BUFFER_OVERRUN (fail-fast)",
        0xC000_00FD => "STACK_OVERFLOW",
        0xC000_001D => "ILLEGAL_INSTRUCTION",
        0xC000_0094 => "INTEGER_DIVIDE_BY_ZERO",
        0x8000_0003 => "BREAKPOINT",
        _ => "",
    }
}

unsafe extern "system" fn filter(ep: *const EXCEPTION_POINTERS) -> i32 {
    // Already written at first chance (same exception): just let it go.
    if !VEH_DONE.swap(true, std::sync::atomic::Ordering::SeqCst) {
        describe(ep, "UNHANDLED");
    }
    EXCEPTION_CONTINUE_SEARCH
}

/// Logs code, address, module + offset, a short stack and writes a dump.
fn describe(ep: *const EXCEPTION_POINTERS, kind: &str) {
    // SAFETY: the system passes valid exception pointers to the filter.
    let (code, addr) = unsafe {
        let r = (*ep).ExceptionRecord;
        if r.is_null() {
            (0, 0)
        } else {
            ((*r).ExceptionCode as u32, (*r).ExceptionAddress as usize)
        }
    };
    let (module, off) = module_of(addr);
    let mut text = format!(
        "{kind} EXCEPTION 0x{code:08X} {} at {module}+0x{off:X} (0x{addr:X}) in thread '{}'\nstack:\n",
        code_name(code),
        std::thread::current().name().unwrap_or("?")
    );
    let mut frames = [std::ptr::null_mut(); 48];
    // SAFETY: valid buffer; walks this thread's stack (through the dispatcher).
    let n = unsafe {
        RtlCaptureStackBackTrace(
            0,
            frames.len() as u32,
            frames.as_mut_ptr(),
            std::ptr::null_mut(),
        )
    };
    for f in &frames[..n as usize] {
        let (m, o) = module_of(*f as usize);
        let _ = writeln!(text, "  {m}+0x{o:X}");
    }
    let dump = write_dump(ep);
    if let Some(d) = &dump {
        let _ = writeln!(text, "minidump: {}", d.display());
    }
    report(&text, true);
}

fn write_dump(ep: *const EXCEPTION_POINTERS) -> Option<PathBuf> {
    use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_WRITE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_ALWAYS, CreateFileW, FILE_ATTRIBUTE_NORMAL,
    };
    use windows_sys::Win32::System::Diagnostics::Debug::{
        MINIDUMP_EXCEPTION_INFORMATION, MiniDumpWriteDump,
    };
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId,
    };
    let c = CTX.get()?;
    let _ = std::fs::create_dir_all(&c.dir);
    rotate_dumps(&c.dir, KEEP_DUMPS - 1);
    let path = c
        .dir
        .join(format!("ArchDesk-{}.dmp", archdesk_config::now_ms() / 1000));
    let w = crate::ui::wide(&path.display().to_string());
    // SAFETY: plain file creation; the handle is closed below.
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            GENERIC_WRITE,
            0,
            std::ptr::null(),
            CREATE_ALWAYS,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return None;
    }
    let info = MINIDUMP_EXCEPTION_INFORMATION {
        // SAFETY: trivial.
        ThreadId: unsafe { GetCurrentThreadId() },
        ExceptionPointers: ep.cast_mut(),
        ClientPointers: 0,
    };
    // SAFETY: valid process, file and exception information.
    let ok = unsafe {
        let ok = MiniDumpWriteDump(
            GetCurrentProcess(),
            GetCurrentProcessId(),
            h,
            // Small dump: stacks are FILTERED (only the pointers needed for a stack trace),
            // so session keys / passwords on the stack are not written; no heap.
            DUMP_FLAGS,
            &info,
            std::ptr::null(),
            std::ptr::null(),
        );
        CloseHandle(h);
        ok
    };
    (ok != 0).then_some(path)
}

/// Keeps the newest `keep` dumps.
fn rotate_dumps(dir: &Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut dumps: Vec<PathBuf> = rd
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x.eq_ignore_ascii_case("dmp")))
        .collect();
    dumps.sort();
    while dumps.len() > keep {
        let _ = std::fs::remove_file(dumps.remove(0));
    }
}

/// Self-test of the reporting (hidden `--crash-test panic|seh|crt`): crashes on purpose.
pub fn self_test(kind: &str) {
    match kind {
        "panic" => panic!("--crash-test: deliberate panic"),
        // A CRT invalid parameter: logged by our handler, the call fails.
        "crt" => {
            unsafe extern "C" {
                fn _get_osfhandle(fd: i32) -> isize;
            }
            // SAFETY: deliberately invalid descriptor.
            let h = unsafe { _get_osfhandle(-7) };
            eprintln!("_get_osfhandle(-7) = {h}");
        }
        // Handled first-chance STATUS_INVALID_PARAMETER is still reported.
        "seh" => {
            // SAFETY: deliberately raises STATUS_INVALID_PARAMETER (unhandled).
            unsafe {
                windows_sys::Win32::System::Diagnostics::Debug::RaiseException(
                    0xC000_000D,
                    0,
                    0,
                    std::ptr::null(),
                )
            }
        }
        _ => {}
    }
}

/// True once if the previous run crashed (the marker is removed).
pub fn take_pending(data_dir: &Path) -> bool {
    let m = dir_of(data_dir).join(MARKER);
    m.exists() && std::fs::remove_file(m).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn module_and_rotation() {
        let (m, off) = module_of(module_and_rotation as *const () as usize);
        assert!(m.to_ascii_lowercase().ends_with(".exe"), "{m}");
        assert!(off > 0);
        assert_eq!(code_name(0xC000_000D), "INVALID_PARAMETER");
        let d = std::env::temp_dir().join(format!("archdesk-crash-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        for i in 0..5 {
            std::fs::write(d.join(format!("ArchDesk-{i}.dmp")), b"x").unwrap();
        }
        rotate_dumps(&d, 2);
        let left: Vec<_> = std::fs::read_dir(&d)
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert_eq!(left.len(), 2);
        assert!(d.join("ArchDesk-4.dmp").exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}

#[cfg(all(test, windows))]
mod dump_tests {
    /// Minidumps stay small and filtered: no heap / full memory (keys,
    /// passwords), stacks reduced to what a stack trace needs.
    #[test]
    fn minidumps_do_not_carry_memory() {
        use windows_sys::Win32::System::Diagnostics::Debug::{
            MiniDumpFilterMemory, MiniDumpWithFullMemory, MiniDumpWithIndirectlyReferencedMemory,
            MiniDumpWithPrivateReadWriteMemory,
        };
        let f = super::DUMP_FLAGS;
        assert_ne!(f & MiniDumpFilterMemory, 0);
        for bad in [
            MiniDumpWithFullMemory,
            MiniDumpWithPrivateReadWriteMemory,
            MiniDumpWithIndirectlyReferencedMemory,
        ] {
            assert_eq!(f & bad, 0);
        }
    }
}
