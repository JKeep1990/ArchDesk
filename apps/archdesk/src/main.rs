//! ArchDesk.exe: the window (no arguments) or CLI commands (`--help`).
//!
//! GUI subsystem build: no console window flashes when started from
//! Explorer. CLI commands attach to the parent console (cmd/PowerShell),
//! write to redirected stdout/stderr when present, or open their own
//! console when started without one.
#![cfg_attr(all(windows, not(test)), windows_subsystem = "windows")]
#[cfg(windows)]
mod autostart;
mod call;
mod call_consent;
mod call_history;
mod call_people;
mod call_stage;
mod call_video;
mod camera_preview;
#[cfg(windows)]
mod chat_win;
mod cli;
#[cfg(windows)]
mod clipboard_win;
#[cfg(windows)]
mod collect;
#[cfg(windows)]
mod crash;
#[cfg(windows)]
mod devices;
mod diag;
#[cfg(windows)]
mod fileman;
#[cfg(windows)]
mod graphics;
#[cfg_attr(not(windows), allow(dead_code))]
mod helper_ipc;
#[cfg(windows)]
mod helper_win;
#[cfg(windows)]
mod host_keys;
#[cfg(windows)]
mod host_tray;
#[cfg(windows)]
mod hw_hint;
#[cfg_attr(not(windows), allow(dead_code))]
mod identity;
#[cfg(windows)]
mod inherit;
mod level_meter;
mod main_tray;
#[cfg(windows)]
mod net_win;
mod ole_drag;
#[cfg(windows)]
mod places;
#[cfg(windows)]
mod relay_nodes;
#[cfg(windows)]
mod service_cli;
#[cfg(windows)]
mod service_host;
#[cfg(windows)]
mod service_win;
#[cfg(windows)]
mod session_ui;
#[cfg(windows)]
mod session_win;
mod share_sources;
#[cfg(windows)]
mod signal;
#[cfg_attr(not(windows), allow(dead_code))]
mod strings;
#[cfg(windows)]
mod svc_stage;
#[cfg(windows)]
mod ui;
#[cfg_attr(not(windows), allow(dead_code))]
mod unattended;
#[cfg(windows)]
mod updates;

use std::process::ExitCode;

fn main() -> ExitCode {
    // M5: DLLs only from System32 (no planting via the exe folder, the
    // current directory or %PATH%), also for the SYSTEM service and helper.
    #[cfg(windows)]
    // SAFETY: process-wide loader setting, called first.
    unsafe {
        windows_sys::Win32::System::LibraryLoader::SetDefaultDllDirectories(
            windows_sys::Win32::System::LibraryLoader::LOAD_LIBRARY_SEARCH_SYSTEM32,
        );
        // An empty card reader is an error result, not a system dialog.
        windows_sys::Win32::System::Diagnostics::Debug::SetErrorMode(
            windows_sys::Win32::System::Diagnostics::Debug::SEM_FAILCRITICALERRORS,
        );
    }
    // Every mode: keep the MTA (and loaded WinRT servers) alive so cached
    // WinRT factories never dangle (share picker crash, 2026-11-28).
    #[cfg(windows)]
    archdesk_media_win::win::keep_mta_alive();
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(windows)]
    setup_console(&args);
    match cli::run(&args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// Console for this launch ([`cli::console_use`]): window and background
/// modes (service, helper, notifier, answer-call, elevated steps) get none.
#[cfg(windows)]
fn setup_console(args: &[String]) {
    match cli::console_use(args) {
        cli::ConsoleUse::None => {}
        cli::ConsoleUse::Parent => attach_console(false),
        cli::ConsoleUse::ParentOrNew => attach_console(true),
    }
}

/// Gives a GUI-subsystem process a console for CLI output, unless stdout is
/// already redirected (pipe/file). `allocate`: open a new console when the
/// parent has none.
#[cfg(windows)]
fn attach_console(allocate: bool) {
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AllocConsole, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
    };
    // SAFETY: plain Win32 calls without pointers.
    unsafe {
        let h = GetStdHandle(STD_OUTPUT_HANDLE);
        if !h.is_null() && h as isize != -1 {
            return;
        }
        cli::INTERACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 && allocate {
            AllocConsole();
        }
    }
}

#[cfg(all(test, windows))]
mod console_tests {
    use super::*;
    use cli::ConsoleUse;

    fn args(s: &str) -> Vec<String> {
        s.split_whitespace().map(String::from).collect()
    }

    #[test]
    fn only_cli_commands_get_a_console() {
        for none in [
            "",
            "--config C:\\a\\ArchDesk.toml --server wss://x",
            "--service",
            "--helper --ipc pipe",
            "--tray-agent",
            "--tray-agent --server wss://x",
            "--answer-call 00ff:1:0:0 --config c.toml",
            "--install-service --stage C:\\s",
            "--install-service --sas --stage C:\\s --stage-owner S-1-5-21",
            "--uninstall-service --result C:\\r.txt",
            "--revoke-all --result C:\\r.txt",
        ] {
            assert_eq!(cli::console_use(&args(none)), ConsoleUse::None, "{none:?}");
        }
        assert_eq!(
            cli::console_use(&args("--ui-snapshot all dark out")),
            ConsoleUse::Parent
        );
        for cli_cmd in [
            "--help",
            "--version",
            "--set-password -",
            "--install-service",
            "--uninstall-service",
            "--revoke-all",
            "--service-status",
            "--list-devices",
            "--aec-test 5",
            "--my-id",
            "--frobnicate",
            "--tray-agent --help",
        ] {
            assert_eq!(
                cli::console_use(&args(cli_cmd)),
                ConsoleUse::ParentOrNew,
                "{cli_cmd:?}"
            );
        }
    }

    const CHILD: &str = "ARCHDESK_CONSOLE_CHILD";
    const NAME: &str = "console_tests::background_modes_open_no_console_window";

    /// Any console attached: a window, or a windowless one (a parent
    /// started with CREATE_NO_WINDOW has a console without a window).
    fn has_console() -> bool {
        use windows_sys::Win32::System::Console::{GetConsoleCP, GetConsoleWindow};
        // SAFETY: trivial queries.
        unsafe { !GetConsoleWindow().is_null() || GetConsoleCP() != 0 }
    }

    /// Runs in a detached child (no console, no std handles, like the
    /// notifier started by the service): exit 40 = still no console (0
    /// would also mean "no test matched").
    fn child() -> ! {
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Console::{
            STD_ERROR_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle,
        };
        if has_console() {
            std::process::exit(4);
        }
        // SAFETY: plain Win32 calls; "no handle" like a GUI process
        // started without std handles (SetStdHandle refuses NULL).
        unsafe {
            SetStdHandle(STD_OUTPUT_HANDLE, INVALID_HANDLE_VALUE);
            SetStdHandle(STD_ERROR_HANDLE, INVALID_HANDLE_VALUE);
        }
        for a in [
            "--tray-agent --server wss://x",
            "--answer-call 00ff:1:0:0",
            "--install-service --stage C:\\s",
            "--uninstall-service --result C:\\r.txt",
            "--config c.toml",
        ] {
            setup_console(&args(a));
            if has_console() {
                std::process::exit(3);
            }
        }
        std::process::exit(40);
    }

    #[test]
    fn background_modes_open_no_console_window() {
        if std::env::var_os(CHILD).is_some() {
            child();
        }
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([NAME, "--exact", "--test-threads=1"])
            .env(CHILD, "1")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .creation_flags(DETACHED_PROCESS)
            .status()
            .expect("start the child test process");
        assert_eq!(
            status.code(),
            Some(40),
            "40 = ok, 3 = a background mode opened a console, 4 = the child had one already"
        );
    }
}
