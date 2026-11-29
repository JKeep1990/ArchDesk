//! Regression guard for the share-picker crash (2026-11-28): windows-rs
//! caches agile WinRT activation factories process-wide; when the last COM
//! apartment went away, COM unloaded the in-proc server and the cached
//! factory dangled (ACCESS_VIOLATION in `GraphicsCaptureSession::IsSupported`).
//! `keep_mta_alive` keeps the MTA (and the loaded servers) for the process.
//!
//! The scenario runs in a CHILD process (this test exe re-started with an
//! environment variable), so a crash fails the test instead of killing the
//! test runner.
#![cfg(windows)]

use std::process::Command;

use archdesk_media_win::win::{ComGuard, keep_mta_alive, wgc};

const CHILD: &str = "ARCHDESK_WINRT_FACTORY_CHILD";
const NAME: &str = "winrt_factory_survives_the_last_apartment_going_away";

/// Thread A: MTA -> WinRT statics -> CoUninitialize -> exit; unused DLLs
/// freed; thread B: MTA -> the same statics again (+ the interop factory).
fn scenario() {
    assert!(keep_mta_alive(), "CoIncrementMTAUsage failed");
    let a = std::thread::spawn(|| {
        let com = ComGuard::init_mta();
        let s = wgc::supported_now();
        drop(com);
        s
    })
    .join()
    .expect("thread A");
    // SAFETY: plain COM housekeeping call without pointers.
    unsafe { windows::Win32::System::Com::CoFreeUnusedLibrariesEx(0, None) };
    let (b, interop, cached) = std::thread::spawn(|| {
        let _com = ComGuard::init_mta();
        (
            wgc::supported_now(),
            wgc::item_interop_ok(),
            wgc::supported(),
        )
    })
    .join()
    .expect("thread B");
    assert_eq!(a, b, "the answer changed between apartments");
    assert_eq!(b, cached);
    if b {
        assert!(interop, "GraphicsCaptureItem interop factory unavailable");
    }
    println!("winrt child ok: supported={b} interop={interop}");
}

#[test]
fn winrt_factory_survives_the_last_apartment_going_away() {
    if std::env::var_os(CHILD).is_some() {
        scenario();
        return;
    }
    let exe = std::env::current_exe().expect("test exe");
    let out = Command::new(exe)
        .args([NAME, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD, "1")
        .output()
        .expect("start the child test process");
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "child process failed ({:?}; 0xC0000005 = access violation)\nstdout:\n{stdout}\nstderr:\n{stderr}",
        out.status.code().map(|c| format!("0x{:08X}", c as u32)),
    );
    assert!(
        stdout.contains("winrt child ok"),
        "the child did not run the scenario:\n{stdout}"
    );
}
