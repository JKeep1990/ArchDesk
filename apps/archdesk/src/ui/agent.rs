//! Notifier agent (`ArchDesk.exe --tray-agent`, 1.12): a tiny resident
//! process in the logged-on user's session, started by the unattended
//! service, so call invitations ring while no window runs (the service in
//! session 0 cannot show UI). No window: a tray icon, the companion login
//! (`Hello.ui_role` = agent) and the toast / incoming-call card. Join starts
//! the full window (`--answer-call`), which answers and opens the call.
//! A running main window wins: the agent defers (no duplicate toast); the
//! server closes the other login's toast when one answers (state 6).
//! Exit codes: 0 = service gone / quit, [`EXIT_DISABLED`] = turned off by
//! the user (the service does not restart it until the next logon).

use std::cell::RefCell;
use std::collections::VecDeque;
use std::process::ExitCode;
use std::ptr::{null, null_mut};
use std::sync::{Arc, Mutex};

use archdesk_config::config::ClientConfig;
use windows_sys::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Shell::{NIM_ADD, NIM_DELETE};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::worker::{self, Note};
use super::{Paths, WM_APP_NOTE, wide};
use crate::host_tray::{WM_TRAY, notify};
use crate::strings::{S, tr};

/// The user turned the notifier off (Settings toggle or tray "Stop").
pub const EXIT_DISABLED: u8 = 3;
/// Named object that marks a running agent in this session.
pub const MUTEX_NAME: &str = "Local\\ArchDeskNotifier";
/// Window class of the main window (a running window wins).
const MAIN_CLASS: &str = "ArchDeskMain";
const T_CHECK: usize = 1;
/// Watching a window started for an accepted invitation (1 s ticks).
const T_ANSWER: usize = 2;
/// The window must have joined by then (else an error balloon).
pub const ANSWER_DEADLINE: std::time::Duration = std::time::Duration::from_secs(20);
const CHECK_MS: u32 = 30_000;
const MENU_OPEN: u32 = 1;
const MENU_STOP: u32 = 2;

/// What to do with an invitation in the agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Show {
    /// Toast + card here.
    Here,
    /// The main window runs (maybe hidden in the tray): it shows it.
    Defer,
}

/// Window wins: the agent shows an invitation only without a main window.
pub fn decide(window_running: bool) -> Show {
    if window_running {
        Show::Defer
    } else {
        Show::Here
    }
}

/// A main window runs in this session (visible or in the tray).
pub fn window_running() -> bool {
    // SAFETY: NUL-terminated class name.
    unsafe { !FindWindowW(wide(MAIN_CLASS).as_ptr(), null()).is_null() }
}

/// A notifier agent runs in this session.
pub fn agent_running() -> bool {
    use windows_sys::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};
    // SAFETY: plain open; the handle is closed.
    unsafe {
        let h = OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, 0, wide(MUTEX_NAME).as_ptr());
        if h.is_null() {
            return false;
        }
        windows_sys::Win32::Foundation::CloseHandle(h);
        true
    }
}

fn answer_status_file() -> std::path::PathBuf {
    local_dir().join("answer-status.txt")
}

/// The window started for an invitation reports here: `starting`,
/// `online`, `joined`, `failed: <reason>`.
pub fn write_answer_status(s: &str) {
    let _ = std::fs::create_dir_all(local_dir());
    let _ = std::fs::write(answer_status_file(), s.as_bytes());
}

fn read_answer_status() -> String {
    std::fs::read_to_string(answer_status_file()).unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Wait,
    Joined,
    Failed(String),
}

/// The agent's view of the window it started (`elapsed` since the launch).
pub fn answer_verdict(elapsed: Option<std::time::Duration>, status: &str) -> Verdict {
    let Some(e) = elapsed else {
        return Verdict::Wait;
    };
    let s = status.trim();
    if s == "joined" {
        Verdict::Joined
    } else if let Some(r) = s.strip_prefix("failed:") {
        Verdict::Failed(r.trim().to_owned())
    } else if e >= ANSWER_DEADLINE {
        Verdict::Failed(if s == "online" {
            tr(S::CallJoinNoAnswer).to_owned()
        } else {
            tr(S::CallJoinNotOnline).to_owned()
        })
    } else {
        Verdict::Wait
    }
}

/// After starting a window for an accepted invitation: watch it (20 s).
pub fn watch_answer() {
    write_answer_status("starting");
    let hwnd = ST.with(|s| {
        s.borrow_mut().as_mut().map(|s| {
            s.answering = Some(std::time::Instant::now());
            s.hwnd
        })
    });
    if let Some(h) = hwnd {
        // SAFETY: our window.
        unsafe { SetTimer(h, T_ANSWER, 1000, None) };
    }
}

fn stop_watch(hwnd: HWND) {
    ST.with(|s| {
        if let Some(s) = s.borrow_mut().as_mut() {
            s.answering = None;
        }
    });
    // SAFETY: our window.
    unsafe { KillTimer(hwnd, T_ANSWER) };
}

/// Who shows call invitations on this PC now (diagnostics).
pub fn notifier_state() -> &'static str {
    if window_running() {
        "window"
    } else if agent_running() {
        "agent"
    } else {
        "none"
    }
}

struct St {
    notes: Arc<Mutex<VecDeque<Note>>>,
    config: std::path::PathBuf,
    exit: u8,
    hwnd: HWND,
    /// A window was started for an accepted invitation at.
    answering: Option<std::time::Instant>,
}

thread_local! {
    static ST: RefCell<Option<St>> = const { RefCell::new(None) };
}

fn quit(hwnd: HWND, code: u8) {
    ST.with(|s| {
        if let Some(s) = s.borrow_mut().as_mut() {
            s.exit = code;
        }
    });
    notify(hwnd, NIM_DELETE, None, None);
    // SAFETY: ends this thread's message loop.
    unsafe { PostQuitMessage(0) };
}

/// The config and server the agent runs with: every window it starts gets
/// the same (`--config`, `--server`), never the installed copy's own config.
static LAUNCH: Mutex<Option<(std::path::PathBuf, String)>> = Mutex::new(None);

/// Arguments for a window started by the agent (`extra` = e.g. `--answer-call x`).
pub fn window_args(config: &std::path::Path, server: &str, extra: &[String]) -> Vec<String> {
    let mut v = vec!["--config".to_owned(), config.display().to_string()];
    if !server.trim().is_empty() {
        v.push("--server".into());
        v.push(server.trim().to_owned());
    }
    v.extend(extra.iter().cloned());
    v
}

/// Starts the full window with the agent's effective config.
pub fn spawn_window(extra: &[String]) -> std::io::Result<std::process::Child> {
    let exe = std::env::current_exe()?;
    let args = match LAUNCH.lock().ok().and_then(|l| l.clone()) {
        Some((c, s)) => window_args(&c, &s, extra),
        None => extra.to_vec(),
    };
    tracing::info!(args = ?args.iter().filter(|a| !a.starts_with("00")).collect::<Vec<_>>(), "agent: starting the window");
    std::process::Command::new(exe).args(args).spawn()
}

/// Tray "Open": starts the window; when one runs already (maybe hidden in
/// its tray), the started process brings it forward and exits (ui/instance.rs).
fn open_window() {
    let _ = spawn_window(&[]);
}

fn on_note(hwnd: HWND, n: Note) {
    match n {
        Note::CallInvited(i) => match decide(window_running()) {
            Show::Defer => tracing::info!("[calls] invite deferred: the main window shows it"),
            Show::Here => {
                tracing::info!(from = i.from_id, "agent: invite received");
                let who = if i.from_name.trim().is_empty() {
                    super::main_win::format_id(&i.from_id.to_string())
                } else {
                    i.from_name.clone()
                };
                super::incoming::show(hwnd, i, who);
            }
        },
        Note::CallInviteGone(id) => super::incoming::withdraw(&id),
        Note::CallInviteSettled(id) => super::incoming::settled(&id),
        Note::Net(s) => {
            let now = crate::unattended::utc(archdesk_config::now_ms());
            match &s {
                worker::NetState::Online => {
                    tracing::info!("agent: login ok (notifier slot)");
                    write_status(&format!("agent login: ok (since {now})"));
                }
                worker::NetState::Offline(e) => {
                    write_status(&format!("agent login: failed: {e} ({now})"));
                }
                worker::NetState::NoServer => {
                    write_status(&format!("agent login: failed: no server URL ({now})"));
                }
                worker::NetState::Connecting => {}
            }
        }
        _ => {}
    }
}

fn check(hwnd: HWND) {
    let cfg_path = ST.with(|s| s.borrow().as_ref().map(|s| s.config.clone()));
    let Some(p) = cfg_path else { return };
    let on = ClientConfig::load_or_create(&p).is_ok_and(|c| c.calls.notifier);
    if !on {
        tracing::info!("notifier turned off in Settings: exiting");
        quit(hwnd, EXIT_DISABLED);
    } else if !crate::service_win::is_running() {
        tracing::info!("notifier: the service stopped, exiting");
        quit(hwnd, 0);
    }
}

extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_APP_NOTE => {
            let q = ST.with(|s| s.borrow().as_ref().map(|s| Arc::clone(&s.notes)));
            let notes: Vec<Note> = q
                .and_then(|q| q.lock().ok().map(|mut q| q.drain(..).collect()))
                .unwrap_or_default();
            for n in notes {
                on_note(hwnd, n);
            }
            0
        }
        WM_TIMER if wp == T_ANSWER => {
            let at = ST.with(|s| s.borrow().as_ref().and_then(|s| s.answering));
            let st = read_answer_status();
            match answer_verdict(at.map(|t| t.elapsed()), &st) {
                Verdict::Wait => {}
                Verdict::Joined => {
                    tracing::info!("agent: the window joined the call");
                    stop_watch(hwnd);
                }
                Verdict::Failed(why) => {
                    tracing::warn!(reason = %why, "[calls] agent: the window could not join");
                    let text = crate::strings::trf(S::CallJoinFailedN, &[&why]);
                    notify(
                        hwnd,
                        windows_sys::Win32::UI::Shell::NIM_MODIFY,
                        Some(tr(S::NotifierTip)),
                        Some(("ArchDesk", &text)),
                    );
                    stop_watch(hwnd);
                }
            }
            0
        }
        WM_TIMER if wp == T_CHECK => {
            check(hwnd);
            0
        }
        WM_TRAY => {
            let ev = (lp & 0xffff) as u32;
            match ev {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => open_window(),
                WM_RBUTTONUP | WM_CONTEXTMENU => {
                    use super::host::MenuItem;
                    let items = [
                        MenuItem::new(MENU_OPEN, tr(S::TrayOpenMain).to_owned()),
                        MenuItem::new(MENU_STOP, tr(S::NotifierStop).to_owned()),
                    ];
                    match super::host::tray_menu(hwnd, &items) {
                        Some(MENU_OPEN) => open_window(),
                        Some(MENU_STOP) => quit(hwnd, EXIT_DISABLED),
                        _ => {}
                    }
                }
                _ => {}
            }
            0
        }
        // The service may start the agent before the taskbar exists.
        m if m == crate::main_tray::taskbar_created() => {
            notify(hwnd, NIM_ADD, Some(tr(S::NotifierTip)), None);
            0
        }
        // SAFETY: default processing.
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

fn hidden_window() -> HWND {
    let class = wide("ArchDeskNotifier");
    // SAFETY: a hidden top-level window of this thread (tray + owner of toasts).
    unsafe {
        let inst = GetModuleHandleW(null());
        let wc = WNDCLASSW {
            lpfnWndProc: Some(proc),
            hInstance: inst,
            lpszClassName: class.as_ptr(),
            ..std::mem::zeroed()
        };
        RegisterClassW(&wc);
        CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class.as_ptr(),
            class.as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            inst,
            null(),
        )
    }
}

/// `%LOCALAPPDATA%\ArchDesk`: the agent's log and status (per user).
pub fn local_dir() -> std::path::PathBuf {
    std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("ArchDesk")
}

/// The window records its config here, so the agent (started from the
/// installed exe) uses the same settings and server as the user's window.
pub fn last_config_file() -> std::path::PathBuf {
    local_dir().join("last-config.txt")
}

/// Window start: remember this config path for the agent.
pub fn remember_config(p: &std::path::Path) {
    let _ = std::fs::create_dir_all(local_dir());
    let _ = std::fs::write(last_config_file(), p.to_string_lossy().as_bytes());
}

fn status_file() -> std::path::PathBuf {
    local_dir().join("agent-status.txt")
}

/// `--service-status`: the agent's login state for this user.
pub fn login_status() -> String {
    std::fs::read_to_string(status_file()).map_or_else(
        |_| "no agent status (not started for this user)".into(),
        |s| s.trim().to_owned(),
    )
}

fn write_status(s: &str) {
    let _ = std::fs::create_dir_all(local_dir());
    let _ = std::fs::write(status_file(), s.as_bytes());
}

/// The config the agent uses: the window's (last-config.txt) when it still
/// exists, else the default one; `server` (from the service) wins for the URL.
pub fn pick_config(
    default: (Paths, ClientConfig),
    pointer: Option<String>,
    server: Option<String>,
) -> (Paths, ClientConfig) {
    let (mut paths, mut cfg) = default;
    if let Some(p) = pointer.map(|s| std::path::PathBuf::from(s.trim()))
        && p.is_file()
        && let Ok(c) = ClientConfig::load_or_create(&p)
    {
        let dir = p
            .parent()
            .map(std::path::Path::to_path_buf)
            .unwrap_or_default();
        paths = Paths {
            data_dir: dir.clone(),
            config: p.clone(),
            book: dir.join(archdesk_config::paths::ADDRESS_BOOK_FILE),
            identity: dir.join(crate::cli::IDENTITY_FILE),
        };
        cfg = c;
    }
    crate::cli::apply_server_override(&mut cfg, server.as_deref());
    (paths, cfg)
}

/// Runs the agent until the service stops, the user turns it off, or logoff.
pub fn run(server: Option<String>, paths: Paths, cfg: ClientConfig) -> Result<ExitCode, String> {
    let (paths, cfg) = pick_config(
        (paths, cfg),
        std::fs::read_to_string(last_config_file()).ok(),
        server,
    );
    tracing::info!(
        config = %paths.config.display(),
        server = if cfg.server.uses_built_in() {
            "built-in"
        } else if cfg.server.effective_url().is_empty() {
            "(none)"
        } else {
            "set"
        },
        "agent: starting"
    );
    if cfg.server.effective_url().is_empty() {
        write_status(
            "agent login: failed: no server URL (start the window once, or reinstall the service)",
        );
    }
    crate::signal::UI_ROLE.store(
        archdesk_proto::UI_ROLE_AGENT,
        std::sync::atomic::Ordering::Relaxed,
    );
    // One per session.
    // SAFETY: named mutex, kept for the process lifetime.
    let _mutex = unsafe { CreateMutexW(null(), 0, wide(MUTEX_NAME).as_ptr()) };
    // SAFETY: trivial.
    if unsafe { GetLastError() } == 183 {
        tracing::info!("notifier already running in this session");
        return Ok(ExitCode::SUCCESS);
    }
    if !cfg.calls.notifier {
        tracing::info!("notifier is turned off ([calls] notifier = false)");
        return Ok(ExitCode::from(EXIT_DISABLED));
    }
    super::set_config_path(&paths.config);
    // The configured URL only (windows are the same exe and resolve the
    // built-in server themselves; it never reaches a config file).
    if let Ok(mut l) = LAUNCH.lock() {
        *l = Some((paths.config.clone(), cfg.server.url.clone()));
    }
    super::incoming::set_agent_mode();
    super::init_prefs(&cfg);
    super::init_thread();
    let hwnd = hidden_window();
    if hwnd.is_null() {
        return Err("notifier: no window".into());
    }
    let notes = Arc::new(Mutex::new(VecDeque::new()));
    ST.with(|s| {
        *s.borrow_mut() = Some(St {
            notes: Arc::clone(&notes),
            config: paths.config.clone(),
            exit: 0,
            hwnd,
            answering: None,
        });
    });
    let target = hwnd as isize;
    let _worker = worker::spawn(
        cfg.server.effective_url(),
        paths.identity.clone(),
        paths.config.clone(),
        crate::session_win::SessionOpts::from_config(&cfg),
        Arc::new(Mutex::new(String::new())),
        move |n| {
            if let Ok(mut q) = notes.lock() {
                q.push_back(n);
            }
            // SAFETY: posting to a window handle is safe even if it was destroyed.
            unsafe { PostMessageW(target as HWND, WM_APP_NOTE, 0, 0) };
        },
    );
    notify(hwnd, NIM_ADD, Some(tr(S::NotifierTip)), None);
    // SAFETY: our window; standard message loop.
    unsafe {
        SetTimer(hwnd, T_CHECK, CHECK_MS, None);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    notify(hwnd, NIM_DELETE, None, None);
    let code = ST.with(|s| s.borrow().as_ref().map_or(0, |s| s.exit));
    tracing::info!(code, "notifier exits");
    Ok(ExitCode::from(code))
}

#[cfg(test)]
mod tests {
    /// P0.1 root cause: the agent (installed exe) read another config with
    /// no server URL; it now follows the window's config, the service's URL wins.
    #[test]
    fn agent_uses_the_windows_config_and_the_services_server() {
        use archdesk_config::config::ClientConfig;
        let dir = std::env::temp_dir().join(format!("archdesk-agentcfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let win = dir.join("ArchDesk.toml");
        let mut c = ClientConfig::default();
        c.server.url = "wss://example.org/archdesk/ws".into();
        c.calls.ring = false;
        c.save(&win).unwrap();
        let def = || {
            (
                super::Paths {
                    data_dir: dir.join("appdata"),
                    config: dir.join("appdata").join("ArchDesk.toml"),
                    book: dir.join("appdata").join("AddressBook.toml"),
                    identity: dir.join("appdata").join("identity.bin"),
                },
                ClientConfig::default(),
            )
        };
        let (p, c) = super::pick_config(def(), Some(win.display().to_string()), None);
        assert_eq!(p.config, win);
        assert_eq!(c.server.url, "wss://example.org/archdesk/ws");
        assert!(!c.calls.ring, "the window's settings");
        let (_, c) = super::pick_config(
            def(),
            Some(win.display().to_string()),
            Some("wss://svc.example/ws".into()),
        );
        assert_eq!(c.server.url, "wss://svc.example/ws");
        let (p, _) = super::pick_config(def(), Some("C:\\nope\\x.toml".into()), None);
        assert_eq!(p.config, dir.join("appdata").join("ArchDesk.toml"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Windows the agent starts get its config and server (the installed
    /// copy's own config may have no server URL).
    #[test]
    fn agent_started_windows_get_config_and_server() {
        let a = super::window_args(
            std::path::Path::new("C:\\AD\\ArchDesk.toml"),
            "wss://nl.example/archdesk/ws",
            &["--answer-call".into(), "ab:1:0:0".into()],
        );
        assert_eq!(
            a,
            vec![
                "--config",
                "C:\\AD\\ArchDesk.toml",
                "--server",
                "wss://nl.example/archdesk/ws",
                "--answer-call",
                "ab:1:0:0"
            ]
        );
        let b = super::window_args(std::path::Path::new("x.toml"), " ", &[]);
        assert_eq!(b, vec!["--config", "x.toml"], "no empty --server");
        // And the parser takes them together.
        let p = crate::cli::parse(&a).unwrap();
        assert_eq!(p.server.as_deref(), Some("wss://nl.example/archdesk/ws"));
        assert!(matches!(p.command, crate::cli::Command::AnswerCall(_)));
    }

    /// The agent's watch over the window it started for an invitation.
    #[test]
    fn answer_watch_verdicts() {
        use super::{ANSWER_DEADLINE, Verdict, answer_verdict};
        use std::time::Duration;
        let s = Duration::from_secs;
        assert_eq!(
            answer_verdict(None, "failed: x"),
            Verdict::Wait,
            "not watching"
        );
        assert_eq!(answer_verdict(Some(s(3)), "starting"), Verdict::Wait);
        assert_eq!(answer_verdict(Some(s(3)), "joined\n"), Verdict::Joined);
        assert_eq!(
            answer_verdict(Some(s(4)), "failed: no server URL"),
            Verdict::Failed("no server URL".into())
        );
        assert!(matches!(
            answer_verdict(Some(ANSWER_DEADLINE), "starting"),
            Verdict::Failed(_)
        ));
        assert!(matches!(
            answer_verdict(Some(ANSWER_DEADLINE), "online"),
            Verdict::Failed(_)
        ));
    }

    #[test]
    fn window_wins_over_the_agent() {
        assert_eq!(super::decide(true), super::Show::Defer);
        assert_eq!(super::decide(false), super::Show::Here);
    }
}
