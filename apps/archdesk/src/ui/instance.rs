//! One main window per device ID and Windows session (fix 2026-12-11: a
//! second launch opened a second window; both logged in with the same ID and
//! displaced each other every ~1.5 s).
//!
//! "Same instance" = would log in with the same ID in this session: the same
//! data folder (identity next to the config), or any window while the
//! unattended service runs (every window is then the service ID's companion,
//! whatever folder it starts from). Each window holds named file mappings in
//! the session namespace (`Local\`): one per data folder and, when the service
//! runs at start, a shared companion one; each records the holder's pid and
//! main window. A later launch that finds one hands its intent (show, join an
//! accepted invitation, show how a `--connect` session ended) to that window
//! with WM_COPYDATA and exits; the window restores itself (minimised or hidden
//! to the tray) and comes to the front (the sender grants it the foreground
//! with AllowSetForegroundWindow first). An in-app update restart
//! (`--updated-from` / `--update-ack`) never defers: the old process is
//! exiting. A window that does not answer within [`START_WAIT`] (hung, or a
//! process still starting / exiting) gets a dialog: try again, end it and
//! open, or close.

use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND,
    INVALID_HANDLE_VALUE, LPARAM, LRESULT,
};
use windows_sys::Win32::System::DataExchange::COPYDATASTRUCT;
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, FILE_MAP_READ, MEMORY_MAPPED_VIEW_ADDRESS,
    MapViewOfFile, OpenFileMappingW, PAGE_READWRITE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use super::wide;

/// Window class of the main window (also what the notifier looks for).
pub const MAIN_CLASS: &str = "ArchDeskMain";
/// `COPYDATASTRUCT.dwData` of a hand-over ("ADWI").
const MAGIC: usize = 0x4144_5749;
/// Largest hand-over payload accepted.
const MAX_PAYLOAD: usize = 4096;
/// How long a launch waits for the running window to answer before asking.
pub const START_WAIT: Duration = Duration::from_secs(8);
/// Poll step while waiting.
const POLL: Duration = Duration::from_millis(250);
/// One WM_COPYDATA send (a hung window returns at once: SMTO_ABORTIFHUNG).
const SEND_TIMEOUT_MS: u32 = 2000;
/// Waiting for an ended process to go away.
const KILL_WAIT_MS: u32 = 5000;
/// Size of the shared record: pid (u32), reserved (u32), main window (u64).
const RECORD: usize = 16;

/// What a launch asks the running window to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Intent {
    /// Come to the front.
    Show,
    /// `--answer-call <spec>` from the notifier: join that invitation.
    Answer(String),
    /// After an interactive `--connect`: show how the session ended.
    Ended { peer: String, why: String },
}

impl Intent {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Intent::Show => b"show".to_vec(),
            Intent::Answer(spec) => format!("answer\n{spec}").into_bytes(),
            Intent::Ended { peer, why } => format!("ended\n{peer}\n{why}").into_bytes(),
        }
    }

    pub fn decode(b: &[u8]) -> Option<Intent> {
        if b.len() > MAX_PAYLOAD {
            return None;
        }
        let s = std::str::from_utf8(b).ok()?;
        let mut it = s.splitn(3, '\n');
        match (it.next()?, it.next(), it.next()) {
            ("show", None, None) => Some(Intent::Show),
            ("answer", Some(spec), None) if !spec.is_empty() => {
                Some(Intent::Answer(spec.to_owned()))
            }
            ("ended", Some(peer), Some(why)) => Some(Intent::Ended {
                peer: peer.to_owned(),
                why: why.to_owned(),
            }),
            _ => None,
        }
    }
}

/// The intent of this launch from what the CLI stored for the window.
pub fn intent_of(answer: Option<&str>, ended: Option<(&str, &str)>) -> Intent {
    if let Some(spec) = answer {
        Intent::Answer(spec.to_owned())
    } else if let Some((peer, why)) = ended {
        Intent::Ended {
            peer: peer.to_owned(),
            why: why.to_owned(),
        }
    } else {
        Intent::Show
    }
}

/// Started by an in-app update: the old process is exiting, never defer to it.
pub fn bypass(updated_from: bool, update_ack: bool) -> bool {
    updated_from || update_ack
}

/// Stable key of a data folder: case and trailing separators ignored
/// (FNV-1a 64 over the lower-cased path; no new dependency).
pub fn folder_key(dir: &Path) -> String {
    let full = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    let s = full.to_string_lossy().replace('/', "\\");
    let s = s.trim_end_matches('\\').to_lowercase();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// Session-local objects a window of this folder holds: its folder, plus the
/// shared companion name while the service runs (one ID for every folder).
pub fn claim_names(folder_key: &str, service_running: bool) -> Vec<String> {
    let mut v = vec![format!("Local\\ArchDesk-window-{folder_key}")];
    if service_running {
        v.push("Local\\ArchDesk-window-companion".to_owned());
    }
    v
}

/// Result of offering the intent to the running window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    /// No window found (still starting, or exiting).
    NoWindow,
    /// The window took the intent.
    Delivered,
    /// Hung or busy (timed out).
    Busy,
    /// It cannot take it: an older version (not handled) or an elevated
    /// window (UIPI blocks WM_COPYDATA): bring it forward from here.
    Refused,
}

/// Next step of a launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Next {
    /// No other instance: this one opens its window.
    Run,
    /// Handed over: exit.
    Exit,
    /// Bring the other window forward from this process, then exit.
    ShowDirectly,
    /// Look again shortly.
    Wait,
    /// Waited long enough: ask the user.
    Ask,
}

/// The launch decision (pure).
pub fn next(others: bool, probe: Probe, waited: Duration, limit: Duration) -> Next {
    if !others {
        return Next::Run;
    }
    match probe {
        Probe::Delivered => Next::Exit,
        Probe::Refused => Next::ShowDirectly,
        Probe::NoWindow | Probe::Busy if waited >= limit => Next::Ask,
        Probe::NoWindow | Probe::Busy => Next::Wait,
    }
}

// ------------------------------------------------------------ Win32 side

/// A named session object with its mapped record.
struct Held {
    handle: HANDLE,
    view: *mut u8,
    writable: bool,
}

impl Held {
    /// (pid, main window) recorded by the holder.
    fn read(&self) -> (u32, HWND) {
        if self.view.is_null() {
            return (0, null_mut());
        }
        // SAFETY: a mapped view of RECORD bytes; plain volatile reads.
        unsafe {
            let pid = std::ptr::read_volatile(self.view.cast::<u32>());
            let hwnd = std::ptr::read_volatile(self.view.add(8).cast::<u64>());
            (pid, hwnd as usize as HWND)
        }
    }

    fn write(&self, pid: u32, hwnd: HWND) {
        if self.view.is_null() || !self.writable {
            return;
        }
        // SAFETY: as in read; writable view.
        unsafe {
            std::ptr::write_volatile(self.view.cast::<u32>(), pid);
            std::ptr::write_volatile(self.view.add(8).cast::<u64>(), hwnd as usize as u64);
        }
    }

    fn close(self) {
        // SAFETY: our view and handle, closed once.
        unsafe {
            if !self.view.is_null() {
                windows_sys::Win32::System::Memory::UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS {
                    Value: self.view.cast(),
                });
            }
            CloseHandle(self.handle);
        }
    }
}

/// Opens or creates `name`: (object, it existed before).
fn claim(name: &str) -> (Option<Held>, bool) {
    let w = wide(name);
    // SAFETY: page-file backed mapping with a NUL-terminated name; the view
    // covers RECORD bytes; handles are owned by the returned Held.
    unsafe {
        let h = CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            null(),
            PAGE_READWRITE,
            0,
            RECORD as u32,
            w.as_ptr(),
        );
        let err = GetLastError();
        if !h.is_null() {
            let v = MapViewOfFile(h, FILE_MAP_ALL_ACCESS, 0, 0, RECORD);
            let held = Held {
                handle: h,
                view: v.Value.cast(),
                writable: true,
            };
            return (Some(held), err == ERROR_ALREADY_EXISTS);
        }
        if err != ERROR_ACCESS_DENIED {
            return (None, false);
        }
        // Held by an elevated window: it exists; read its record if allowed.
        let h = OpenFileMappingW(FILE_MAP_READ, 0, w.as_ptr());
        if h.is_null() {
            return (None, true);
        }
        let v = MapViewOfFile(h, FILE_MAP_READ, 0, 0, RECORD);
        (
            Some(Held {
                handle: h,
                view: v.Value.cast(),
                writable: false,
            }),
            true,
        )
    }
}

/// A live main window owned by `pid` (0 = any owner).
fn is_main(hwnd: HWND, pid: u32) -> bool {
    if hwnd.is_null() {
        return false;
    }
    let mut buf = [0u16; 32];
    let mut owner = 0u32;
    // SAFETY: plain queries with a sized buffer.
    let (n, _) = unsafe {
        (
            GetClassNameW(hwnd, buf.as_mut_ptr(), buf.len() as i32),
            GetWindowThreadProcessId(hwnd, &mut owner),
        )
    };
    let class = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
    class == MAIN_CLASS && (pid == 0 || owner == pid) && owner != std::process::id()
}

/// Any main window of another process in this session (desktop).
fn any_main() -> Option<HWND> {
    // SAFETY: NUL-terminated class name.
    let h = unsafe { FindWindowW(wide(MAIN_CLASS).as_ptr(), null()) };
    is_main(h, 0).then_some(h)
}

fn pid_of(hwnd: HWND) -> u32 {
    let mut pid = 0u32;
    // SAFETY: plain query.
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    pid
}

/// Offers `intent` to `hwnd`.
fn send(hwnd: HWND, intent: &Intent) -> Probe {
    let data = intent.encode();
    let cds = COPYDATASTRUCT {
        dwData: MAGIC,
        cbData: data.len() as u32,
        lpData: data.as_ptr() as *mut _,
    };
    let mut res = 0usize;
    // SAFETY: the struct and its buffer outlive the synchronous send; the
    // receiver may take the foreground (we got it from the user's launch).
    let (ok, err) = unsafe {
        AllowSetForegroundWindow(pid_of(hwnd));
        let ok = SendMessageTimeoutW(
            hwnd,
            WM_COPYDATA,
            0,
            &raw const cds as LPARAM,
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            SEND_TIMEOUT_MS,
            &mut res,
        );
        (ok, GetLastError())
    };
    match (ok != 0, res) {
        (true, 1) => Probe::Delivered,
        (true, _) => Probe::Refused,
        (false, _) if err == ERROR_ACCESS_DENIED => Probe::Refused,
        (false, _) => Probe::Busy,
    }
}

/// Restores `hwnd` (minimised or hidden) and brings it (or its open dialog)
/// to the front; flashes it when Windows refuses the foreground.
fn bring_forward(hwnd: HWND, same_process: bool) {
    // SAFETY: plain window calls; async across processes (never blocks on a
    // hung window).
    unsafe {
        let show = |cmd| {
            if same_process {
                ShowWindow(hwnd, cmd);
            } else {
                ShowWindowAsync(hwnd, cmd);
            }
        };
        if IsIconic(hwnd) != 0 {
            show(SW_RESTORE);
        }
        if IsWindowVisible(hwnd) == 0 {
            show(SW_SHOW);
        }
        let top = GetLastActivePopup(hwnd);
        let top = if top.is_null() { hwnd } else { top };
        if SetForegroundWindow(top) == 0 {
            let fw = FLASHWINFO {
                cbSize: size_of::<FLASHWINFO>() as u32,
                hwnd,
                dwFlags: FLASHW_ALL | FLASHW_TIMERNOFG,
                uCount: 0,
                dwTimeout: 0,
            };
            FlashWindowEx(&fw);
        }
    }
}

/// The objects this window holds (kept open for the process lifetime).
static HELD: Mutex<Vec<HeldPtr>> = Mutex::new(Vec::new());

struct HeldPtr(Held);
// SAFETY: the handle and view are process-wide kernel objects; access is
// serialised by the mutex above.
unsafe impl Send for HeldPtr {}

/// This process's main window (WM_COPYDATA is accepted only there).
static MAIN: AtomicIsize = AtomicIsize::new(0);

/// Outcome of [`acquire`].
pub enum Acquire {
    /// Open the window.
    Run,
    /// Another window took over (or the user closed): exit now.
    Exit,
}

/// Decides whether this launch opens a window (see the module docs).
pub fn acquire(data_dir: &Path, intent: &Intent, skip: bool) -> Acquire {
    let svc = crate::service_win::is_running();
    let names = claim_names(&folder_key(data_dir), svc);
    let mut start = Instant::now();
    loop {
        let mut held = Vec::new();
        let mut others = false;
        for n in &names {
            let (h, existed) = claim(n);
            others |= existed;
            if let Some(h) = h {
                held.push(h);
            }
        }
        // A window from before the service started holds only its folder's
        // name, but it is the service ID's companion now too.
        let fallback = if svc { any_main() } else { None };
        others |= fallback.is_some();
        if skip || !others {
            keep(held);
            return Acquire::Run;
        }
        let target = held
            .iter()
            .map(Held::read)
            .find(|&(pid, h)| is_main(h, pid))
            .map(|(_, h)| h)
            .or(fallback);
        let pid = target.map_or_else(
            || held.iter().map(|h| h.read().0).find(|&p| p != 0),
            |h| Some(pid_of(h)),
        );
        for h in held {
            h.close();
        }
        let probe = target.map_or(Probe::NoWindow, |h| send(h, intent));
        match next(others, probe, start.elapsed(), START_WAIT) {
            // Not reached (others is true here); open the window to be safe.
            Next::Run => return Acquire::Run,
            Next::Exit => {
                tracing::info!(
                    ?intent,
                    "another ArchDesk window runs for this ID: handed over"
                );
                return Acquire::Exit;
            }
            Next::ShowDirectly => {
                if let Some(h) = target {
                    tracing::warn!(
                        ?intent,
                        "the running window cannot take the hand-over: bringing it forward"
                    );
                    bring_forward(h, false);
                }
                return Acquire::Exit;
            }
            Next::Wait => std::thread::sleep(POLL),
            Next::Ask => {
                if !ask_stuck(pid) {
                    return Acquire::Exit;
                }
                start = Instant::now();
            }
        }
    }
}

fn keep(held: Vec<Held>) {
    let pid = std::process::id();
    for h in &held {
        h.write(pid, null_mut());
    }
    if let Ok(mut v) = HELD.lock() {
        v.extend(held.into_iter().map(HeldPtr));
    }
}

/// The main window exists: record it for later launches.
pub fn window_up(hwnd: HWND) {
    MAIN.store(hwnd as isize, Ordering::Relaxed);
    let pid = std::process::id();
    if let Ok(v) = HELD.lock() {
        for h in v.iter() {
            h.0.write(pid, hwnd);
        }
    }
}

/// The other instance did not answer in time: tell the user, offer to end
/// it. `true` = look again (retry, or it was ended), `false` = close.
fn ask_stuck(pid: Option<u32>) -> bool {
    use super::dialog;
    use super::scene::Btn;
    use crate::strings::{S, tr};
    tracing::warn!(?pid, "another ArchDesk window does not respond");
    super::init_thread();
    let can_end = pid.is_some_and(is_archdesk);
    let mut buttons = vec![(tr(S::InstanceRetry), Btn::Primary)];
    if can_end {
        buttons.push((tr(S::InstanceEnd), Btn::Secondary));
    }
    buttons.push((tr(S::Close), Btn::Secondary));
    let c = dialog::ask(
        null_mut(),
        dialog::Kind::Warning,
        "ArchDesk",
        tr(S::InstanceStuck),
        &buttons,
    );
    match (c, can_end) {
        (Some(0), _) => true,
        (Some(1), true) => {
            if let Some(p) = pid {
                end_process(p);
            }
            true
        }
        _ => false,
    }
}

/// Full image path of `pid`, if it may be queried.
fn image_of(pid: u32) -> Option<std::path::PathBuf> {
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
        QueryFullProcessImageNameW,
    };
    // SAFETY: query-only handle, sized buffer, handle closed.
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let mut buf = vec![0u16; 1024];
        let mut n = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, buf.as_mut_ptr(), &mut n);
        CloseHandle(h);
        (ok != 0).then(|| std::path::PathBuf::from(String::from_utf16_lossy(&buf[..n as usize])))
    }
}

/// `pid` runs an exe with this exe's file name (never end a stranger).
fn is_archdesk(pid: u32) -> bool {
    let mine = std::env::current_exe().ok();
    let name = |p: &Path| p.file_name().map(|n| n.to_string_lossy().to_lowercase());
    match (image_of(pid), mine) {
        (Some(a), Some(b)) => pid != std::process::id() && name(&a) == name(&b),
        _ => false,
    }
}

/// Ends the stuck instance on the user's request and waits for it to go.
fn end_process(pid: u32) {
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, TerminateProcess, WaitForSingleObject,
    };
    tracing::warn!(
        pid,
        "ending the ArchDesk window that does not respond (user choice)"
    );
    // SAFETY: handle closed below.
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid);
        if h.is_null() {
            return;
        }
        if TerminateProcess(h, 1) != 0 {
            WaitForSingleObject(h, KILL_WAIT_MS);
        }
        CloseHandle(h);
    }
}

// ------------------------------------------------------- receiving side

/// Intents handed over and not yet handled by the main window.
static INBOX: Mutex<Vec<Intent>> = Mutex::new(Vec::new());

/// Takes the queued intents (main window, on [`super::main_win`]'s timer).
pub fn take_inbox() -> Vec<Intent> {
    INBOX
        .lock()
        .map(|mut v| std::mem::take(&mut *v))
        .unwrap_or_default()
}

/// WM_COPYDATA for a host window; `None` = not ours (default processing).
/// Runs before the view is borrowed, so it works while a modal dialog of the
/// window is open: the window comes forward at once, other intents wait for
/// the main window's timer.
pub fn on_copydata(hwnd: HWND, lp: LPARAM) -> Option<LRESULT> {
    if hwnd as isize != MAIN.load(Ordering::Relaxed) || lp == 0 {
        return None;
    }
    // SAFETY: lParam of WM_COPYDATA is a COPYDATASTRUCT valid for this call;
    // the size is checked before the bytes are copied.
    let bytes = unsafe {
        let cds = &*(lp as *const COPYDATASTRUCT);
        if cds.dwData != MAGIC || cds.cbData as usize > MAX_PAYLOAD || cds.lpData.is_null() {
            return Some(0);
        }
        std::slice::from_raw_parts(cds.lpData.cast::<u8>(), cds.cbData as usize).to_vec()
    };
    let Some(intent) = Intent::decode(&bytes) else {
        return Some(0);
    };
    tracing::info!(?intent, "another launch handed over to this window");
    crate::main_tray::remove_icon();
    bring_forward(hwnd, true);
    if intent != Intent::Show {
        if let Ok(mut v) = INBOX.lock() {
            v.push(intent);
        }
        super::host::after_hwnd(hwnd, super::main_win::T_HANDOFF, 1);
    }
    Some(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intents_round_trip_and_reject_garbage() {
        for i in [
            Intent::Show,
            Intent::Answer("00ff:12:0:1".into()),
            Intent::Ended {
                peer: "123 456 789".into(),
                why: "line one\nline two".into(),
            },
        ] {
            assert_eq!(Intent::decode(&i.encode()), Some(i));
        }
        for bad in [
            &b""[..],
            b"shows",
            b"show\nx",
            b"answer",
            b"answer\n",
            b"ended\nonly-peer",
            b"\xff\xfe",
        ] {
            assert_eq!(Intent::decode(bad), None, "{bad:?}");
        }
        assert_eq!(Intent::decode(&vec![b'a'; MAX_PAYLOAD + 1]), None);
    }

    #[test]
    fn launch_intent_keeps_what_the_cli_stored() {
        assert_eq!(intent_of(None, None), Intent::Show);
        assert_eq!(
            intent_of(Some("ab:1:0:0"), Some(("1", "x"))),
            Intent::Answer("ab:1:0:0".into())
        );
        assert_eq!(
            intent_of(None, Some(("1", "x"))),
            Intent::Ended {
                peer: "1".into(),
                why: "x".into()
            }
        );
    }

    #[test]
    fn update_restart_never_defers() {
        assert!(bypass(true, true));
        assert!(bypass(true, false));
        assert!(bypass(false, true));
        assert!(!bypass(false, false));
    }

    #[test]
    fn same_folder_same_key_other_folder_other_key() {
        let a = folder_key(Path::new("C:\\Tools\\ArchDesk"));
        assert_eq!(a, folder_key(Path::new("c:\\tools\\archdesk\\")));
        assert_eq!(a, folder_key(Path::new("C:/Tools/ArchDesk")));
        assert_ne!(a, folder_key(Path::new("C:\\Tools\\ArchDesk2")));
        assert_eq!(a.len(), 16);
    }

    #[test]
    fn the_service_adds_one_shared_name() {
        let k = "0123456789abcdef";
        assert_eq!(
            claim_names(k, false),
            vec!["Local\\ArchDesk-window-0123456789abcdef".to_owned()]
        );
        let with = claim_names(k, true);
        assert_eq!(with.len(), 2);
        assert_eq!(with[0], claim_names(k, false)[0]);
        // Two folders share the companion name only.
        let other = claim_names("fedcba9876543210", true);
        assert_ne!(other[0], with[0]);
        assert_eq!(other[1], with[1]);
    }

    #[test]
    fn launch_decision() {
        let (t0, lim) = (Duration::ZERO, START_WAIT);
        for p in [
            Probe::NoWindow,
            Probe::Delivered,
            Probe::Busy,
            Probe::Refused,
        ] {
            assert_eq!(next(false, p, lim, lim), Next::Run, "alone always runs");
        }
        assert_eq!(next(true, Probe::Delivered, t0, lim), Next::Exit);
        assert_eq!(next(true, Probe::Refused, t0, lim), Next::ShowDirectly);
        assert_eq!(next(true, Probe::NoWindow, t0, lim), Next::Wait);
        assert_eq!(next(true, Probe::Busy, t0, lim), Next::Wait);
        assert_eq!(next(true, Probe::NoWindow, lim, lim), Next::Ask);
        assert_eq!(next(true, Probe::Busy, lim, lim), Next::Ask);
        // A window that answers late is still used.
        assert_eq!(next(true, Probe::Delivered, lim * 2, lim), Next::Exit);
    }

    /// Real session objects under a test-only name (never the app's).
    #[test]
    fn a_second_claim_sees_the_holder_and_its_record() {
        let name = format!("Local\\ArchDesk-test-instance-{}", std::process::id());
        let (first, existed) = claim(&name);
        let first = first.expect("create the mapping");
        assert!(!existed);
        first.write(4242, 0x1234 as HWND);
        let (second, existed) = claim(&name);
        let second = second.expect("open the mapping");
        assert!(existed);
        assert_eq!(second.read(), (4242, 0x1234 as HWND));
        second.close();
        first.close();
        let (again, existed) = claim(&name);
        assert!(!existed, "gone with the last handle");
        again.unwrap().close();
    }
}
