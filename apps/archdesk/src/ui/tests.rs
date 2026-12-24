//! UI tests: real windows build/save/destroy, and layout invariants of every
//! screen at several DPIs and in both languages (bounds, no overlaps, grid
//! snapping, shared edges, text that must fit does fit, idle = no timers).

use super::layout::Scale;
use super::scene::{HitKind, Scene};
use super::snapshot::{SCREENS, scene_of};
use super::theme::{Accent, Theme, gap, size};
use super::*;
use crate::strings::{Lang, set_lang};
use archdesk_proto::DeviceId;

/// The UI language, theme and window classes are process-wide: tests that
/// build windows or change them run one at a time.
pub(crate) fn ui_guard() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Builds every window hidden and tears it down (no message loop): catches
/// control-creation and layout panics without showing anything.
#[test]
fn windows_build_and_destroy() {
    let _g = ui_guard();
    let dir = std::env::temp_dir().join(format!("archdesk-ui-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let paths = Paths {
        data_dir: dir.clone(),
        config: dir.join("ArchDesk.toml"),
        book: dir.join("AddressBook.toml"),
        identity: dir.join("identity.bin"),
    };
    let cfg = ClientConfig::default();
    let hwnd = create_main(paths, cfg.clone());
    assert!(!hwnd.is_null());
    host::with(hwnd, |_, v| {
        let w = (v as &mut dyn std::any::Any)
            .downcast_mut::<main_win::MainWin>()
            .unwrap();
        assert_eq!(w.m.password.len(), 8);
        assert_eq!(w.m.net, worker::NetState::NoServer);
        assert!(w.rt.is_some());
    })
    .unwrap();
    // Paint once (synchronously) and check the idle window has no frame timer.
    host::with(hwnd, |_, v| {
        let w = (v as &mut dyn std::any::Any)
            .downcast_mut::<main_win::MainWin>()
            .unwrap();
        w.m.settle();
    });
    host::render_now(hwnd);
    assert_eq!(
        host::with(hwnd, |h, _| h.frame_timer_running()),
        Some(false),
        "idle = no timer"
    );
    // Click the gear like a user would: settings opens.
    let gear = host::with(hwnd, |h, _| h.scene.hit(main_win::SETTINGS).map(|x| x.r))
        .flatten()
        .expect("gear button in the scene");
    let lp = ((gear.cy() as isize) << 16) | gear.cx() as isize;
    // SAFETY: our window; synchronous mouse messages.
    unsafe {
        SendMessageW(hwnd, WM_LBUTTONDOWN, 1, lp);
        SendMessageW(hwnd, WM_LBUTTONUP, 0, lp);
    }
    assert!(settings::is_open(), "gear click opens the settings");
    let _ = DeviceId::from_payload(1234).unwrap();
    // Save through the settings window and read the file back.
    settings::test_save_with_server("ws://127.0.0.1:1/ws");
    let saved = ClientConfig::load_or_create(&dir.join("ArchDesk.toml")).unwrap();
    assert_eq!(saved.server.url, "ws://127.0.0.1:1/ws");
    assert_eq!(saved.ui.theme, "auto");
    host::with(hwnd, |_, v| {
        let w = (v as &mut dyn std::any::Any)
            .downcast_mut::<main_win::MainWin>()
            .unwrap();
        assert_eq!(w.rt.as_ref().unwrap().cfg.server.url, "ws://127.0.0.1:1/ws");
    })
    .unwrap();
    // Theme and language apply live: no reopen needed.
    let mut c2 = saved.clone();
    c2.ui.theme = "light".into();
    c2.ui.language = "ru".into();
    settings_saved(c2);
    pump();
    assert_eq!(host::with(hwnd, |h, _| h.th.dark), Some(false));
    assert_eq!(crate::strings::lang(), Lang::Ru);
    let mut c3 = saved.clone();
    c3.ui.theme = "dark".into();
    c3.ui.language = "en".into();
    settings_saved(c3);
    pump();
    assert_eq!(host::with(hwnd, |h, _| h.th.dark), Some(true));
    // SAFETY: our window (owned windows are destroyed with it).
    unsafe { DestroyWindow(hwnd) };
    let _ = std::fs::remove_dir_all(&dir);
}

/// Dispatches this thread's pending messages.
fn pump() {
    // SAFETY: standard message pump on the test thread.
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while PeekMessageW(&mut msg, std::ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn themes() -> [Theme; 2] {
    [
        Theme::new(true, Accent::Blue),
        Theme::new(false, Accent::Blue),
    ]
}

const DPIS: [u32; 4] = [96, 120, 144, 192];

fn check_scene(name: &str, sc: &Scene, s: Scale, errs: &mut Vec<String>) {
    let u = s.unit();
    let b = super::layout::Rect::new(0, 0, sc.w, sc.h);
    let tag = format!("{name}@{}dpi", s.dpi);
    let live: Vec<_> = sc
        .hits
        .iter()
        .filter(|h| h.id != 0 && !h.vis.is_empty())
        .collect();
    for h in &live {
        if !b.contains_rect(&h.vis) {
            errs.push(format!(
                "{tag}: hit {} {:?} outside the window",
                h.id, h.vis
            ));
        }
        if h.kind != HitKind::Link && (h.r.x % u != 0 || h.r.w % u != 0 || h.r.h % u != 0) {
            errs.push(format!("{tag}: hit {} {:?} off the {u}px grid", h.id, h.r));
        }
    }
    for (i, a) in live.iter().enumerate() {
        if a.kind == HitKind::Area {
            continue;
        }
        for c in &live[i + 1..] {
            if c.kind != HitKind::Area && a.vis.intersects(&c.vis) {
                errs.push(format!(
                    "{tag}: hits {} {:?} and {} {:?} overlap",
                    a.id, a.vis, c.id, c.vis
                ));
            }
        }
    }
    let tx = gfx::text().unwrap();
    for (r, t, st, wrap, fit) in sc.texts() {
        if !fit || t.is_empty() || r.w <= 0 {
            continue;
        }
        let (w, h) = tx.measure(t, *st, s, wrap.then_some(r.w));
        if (!wrap && w > r.w) || (wrap && h > r.h) {
            errs.push(format!("{tag}: text '{t}' ({w}x{h}) does not fit {:?}", r));
        }
    }
}

/// All screens, both themes, both languages, 100-200 %.
#[test]
fn layout_invariants() {
    let _g = ui_guard();
    let mut errs = Vec::new();
    for lang in [Lang::En, Lang::Ru] {
        set_lang(lang);
        for name in SCREENS {
            if name.starts_with("overlay")
                || *name == "toolbar"
                || name.contains("dropdown")
                || name.starts_with("session")
                || *name == "toasts"
            {
                continue;
            }
            for th in themes() {
                for dpi in DPIS {
                    let sc = scene_of(name, th, dpi, None).unwrap();
                    check_scene(&format!("{name}/{lang:?}"), &sc, Scale::new(dpi), &mut errs);
                }
            }
        }
    }
    set_lang(Lang::En);
    errs.truncate(40);
    assert!(errs.is_empty(), "layout problems:\n{}", errs.join("\n"));
}

/// Main window: form controls share left/right edges; the left column
/// shares its left edge; nothing breaks at the minimum size.
#[test]
fn main_edges_and_min_size() {
    let _g = ui_guard();
    use main_win::*;
    for lang in [Lang::En, Lang::Ru] {
        set_lang(lang);
        for dpi in DPIS {
            for (name, size) in [
                ("main", None),
                ("main-long", None),
                ("main", Some(theme::win::MAIN_MIN)),
            ] {
                let sc = scene_of(name, themes()[0], dpi, size).unwrap();
                let r = |id| {
                    sc.hit(id)
                        .unwrap_or_else(|| panic!("{name}: no hit {id}"))
                        .r
                };
                let c = r(CONNECT);
                for id in [F_REMOTE, F_PW, VIEW_ONLY, TAB_BOOK, CARD] {
                    assert_eq!(r(id).x, c.x, "{name} {dpi}: left edge of {id}");
                }
                for id in [F_REMOTE, F_PW, QUALITY, ADD, CARD] {
                    assert_eq!(r(id).right(), c.right(), "{name} {dpi}: right edge of {id}");
                }
                let s = Scale::new(dpi);
                let left = s.px(gap::WINDOW);
                for id in [COPY, UA_TOGGLE, SETTINGS] {
                    assert_eq!(r(id).x, left, "{name} {dpi}: left column edge of {id}");
                }
                // Same control height for the form.
                for id in [F_REMOTE, F_PW, CONNECT] {
                    assert_eq!(r(id).h, s.px(size::LARGE));
                }
                assert!(
                    r(SETTINGS).bottom() <= sc.h - left + 1,
                    "{name} {dpi}: settings button clipped"
                );
                assert!(
                    r(UA_TOGGLE).bottom() < r(SETTINGS).y,
                    "{name} {dpi}: left column collides"
                );
                // Top navigation bar: one row above both columns.
                let hh = s.px(size::PILL);
                for id in [NAV_REMOTE, NAV_CALLS, NAV_START] {
                    let n = r(id);
                    assert!(
                        n.y >= 0 && n.bottom() <= hh,
                        "{name} {dpi}: nav {id} off the bar"
                    );
                }
                assert_eq!(r(NAV_REMOTE).x, left, "{name} {dpi}: nav left edge");
                assert_eq!(
                    r(NAV_START).right(),
                    sc.w - left,
                    "{name} {dpi}: nav right edge"
                );
                assert!(
                    r(NAV_CALLS).right() < r(NAV_START).x,
                    "{name} {dpi}: nav collides"
                );
                assert!(
                    r(COPY).y >= hh && r(F_REMOTE).y >= hh,
                    "{name} {dpi}: under the bar"
                );
            }
        }
    }
    set_lang(Lang::En);
}

/// Participants panel: host controls for the host, per-person volume and
/// mute-for-me with tooltips, both languages and DPIs; the plain call view
/// (not host) shows no host controls.
#[test]
fn participants_panel_controls() {
    let _g = ui_guard();
    for lang in [Lang::En, Lang::Ru] {
        set_lang(lang);
        for dpi in DPIS {
            let sc = scene_of("call-people", themes()[0], dpi, None).unwrap();
            for id in [16u32, 17, 18, 19, 302, 312, 322, 303, 313] {
                let h = sc
                    .hit(id)
                    .unwrap_or_else(|| panic!("{lang:?} @{dpi}: hit {id}"));
                assert!(h.tip.is_some(), "{lang:?} @{dpi}: {id} has no tooltip");
                assert!(h.r.right() <= sc.w, "{lang:?} @{dpi}: {id} outside");
            }
            let plain = scene_of("call", themes()[0], dpi, None).unwrap();
            assert!(
                plain.hit(18).is_none() && plain.hit(16).is_none(),
                "panel closed / not host"
            );
        }
    }
    set_lang(Lang::En);
}

/// Call windows are captured by default (Snipping Tool, PrintScreen): only
/// a whole-screen share (the call window, while it lasts) or the explicit
/// option excludes them; nothing else in the UI sets a display affinity.
#[test]
fn call_windows_are_not_hidden_from_capture_by_default() {
    let _g = ui_guard();
    use super::call_win::capture_affinity;
    assert_eq!(capture_affinity(false, false), 0);
    assert_eq!(capture_affinity(true, false), 0x11);
    assert_eq!(capture_affinity(false, true), 0x11);
    assert!(
        !archdesk_config::config::ClientConfig::default()
            .security
            .hide_call_windows
    );
    // Source sweep: the only callers of SetWindowDisplayAffinity.
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut users = Vec::new();
    for dir in [root.clone(), root.join("ui")] {
        for e in std::fs::read_dir(&dir).unwrap().flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "rs")
                && p.file_name().is_some_and(|n| n != "tests.rs")
                && std::fs::read_to_string(&p)
                    .unwrap()
                    .contains("SetWindowDisplayAffinity(")
            {
                users.push(p.file_name().unwrap().to_string_lossy().into_owned());
            }
        }
    }
    users.sort();
    assert_eq!(users, vec!["call_win.rs", "helper_win.rs"], "{users:?}");
}

/// Calls > "Call contacts": enabled with contacts and a server connection.
#[test]
fn call_contacts_button_rules() {
    let _g = ui_guard();
    use crate::strings::S;
    assert!(main_win::call_contacts_state(true, true).is_ok());
    assert!(matches!(
        main_win::call_contacts_state(false, true),
        Err(S::TipCallContactsNone)
    ));
    assert!(matches!(
        main_win::call_contacts_state(true, false),
        Err(S::TipCallContactsOffline)
    ));
    assert!(matches!(
        main_win::call_contacts_state(false, false),
        Err(S::TipCallContactsNone)
    ));
    // The demo (book + online, in a call) shows it enabled.
    let sc = scene_of("main-calls", themes()[0], 96, None).unwrap();
    assert!(sc.hit(main_win::NAV_BOOK).is_some_and(|h| h.enabled));
}

/// Settings > Audio camera status: long RU/EN texts never overlap the
/// buttons; buttons that do not fit stack below the text (one per line),
/// stay inside the window, and do not overlap each other (100-200 %).
#[test]
fn camera_status_row_stacks_without_overlap() {
    let _g = ui_guard();
    for lang in [Lang::En, Lang::Ru] {
        set_lang(lang);
        for dpi in DPIS {
            // Tall: every row of the tab is on screen; normal and narrow width.
            for size in [Some((760, 2400)), Some((640, 2400))] {
                let sc = scene_of("settings-audio", themes()[0], dpi, size).unwrap();
                let r = |id: super::scene::Id| sc.hit(id).map(|h| h.r);
                let (Some(link), Some(refresh)) = (r(158), r(159)) else {
                    panic!("camera status buttons missing ({lang:?} @{dpi})")
                };
                assert!(
                    !link.intersects(&refresh),
                    "{lang:?} @{dpi}: buttons overlap"
                );
                assert!(
                    link.x >= 0 && link.right() <= sc.w,
                    "{lang:?} @{dpi}: link outside"
                );
                for a in sc.hits.iter().filter(|h| h.kind == HitKind::Area) {
                    assert!(
                        !a.r.intersects(&link) && !a.r.intersects(&refresh),
                        "{lang:?} @{dpi}: text block {:?} under a button",
                        a.r
                    );
                }
                // Sweep: no control of any device row lies on a text block.
                for c in sc
                    .hits
                    .iter()
                    .filter(|h| h.kind != HitKind::Area && h.id != 0)
                {
                    for a in sc.hits.iter().filter(|h| h.kind == HitKind::Area) {
                        assert!(
                            !a.r.intersects(&c.r),
                            "{lang:?} @{dpi}: control {} over text block {:?}",
                            c.id,
                            a.r
                        );
                    }
                }
                if link.y != refresh.y {
                    assert!(refresh.y >= link.bottom(), "{lang:?} @{dpi}: stacked order");
                }
            }
        }
    }
    set_lang(Lang::En);
}

/// Settings: every row's control ends on the same right edge (one control
/// column), all tabs, both languages.
#[test]
fn settings_controls_share_right_edge() {
    let _g = ui_guard();
    for lang in [Lang::En, Lang::Ru] {
        set_lang(lang);
        for tab in 0..7 {
            for dpi in DPIS {
                let s = Scale::new(dpi);
                let sc = scene_of(&format!("settings-{tab}"), themes()[1], dpi, None).unwrap();
                let nav = s.px(size::NAV_COL);
                let footer_y = sc.h - s.px(size::FOOTER);
                let mut rows: std::collections::BTreeMap<i32, i32> = Default::default();
                for h in sc.hits.iter().filter(|h| {
                    h.id != 0
                        && h.kind != HitKind::Area
                        && h.r.x >= nav
                        && h.r.y < footer_y
                        && !h.vis.is_empty()
                }) {
                    let e = rows.entry(h.r.cy()).or_insert(i32::MIN);
                    *e = (*e).max(h.r.right());
                }
                let rights: std::collections::BTreeSet<i32> = rows.values().copied().collect();
                assert!(
                    rights.len() <= 1,
                    "tab {tab} @{dpi}: control right edges differ: {rights:?}"
                );
                if let Some(rr) = rights.iter().next() {
                    assert_eq!(
                        *rr,
                        sc.w - s.px(gap::WINDOW) - s.px(gap::ROW_X),
                        "tab {tab} @{dpi}"
                    );
                }
            }
        }
    }
    set_lang(Lang::En);
}

/// Live window path of the docked chat: a real panel window is created over
/// the right edge of a session-like window, shown, sized, painted, and the
/// unread counter works while it is hidden.
#[test]
fn chat_panel_live_layout() {
    let _g = ui_guard();
    use windows_sys::Win32::Foundation::RECT;
    // A stand-in session window (any top-level window of this thread).
    let spec = host::Spec {
        class: "ArchDeskTestSession",
        title: "session",
        style: WS_OVERLAPPEDWINDOW,
        ex: 0,
        size: (1120, 700),
        owner: std::ptr::null_mut(),
        drop_shadow: false,
        center: false,
    };
    let owner = host::create(&spec, Box::new(chat::ChatView::new("x", false)));
    assert!(!owner.is_null());
    let mut panel = chat::Panel::new(owner, "541 209 033").expect("panel");
    // Hidden: messages count as unread.
    panel.push(chat::ChatMsg {
        mine: false,
        system: false,
        text: "hi".into(),
        at_ms: chat::local_ms(),
    });
    assert_eq!(panel.unread(), 1);
    panel.set_shown(true);
    host::with(panel.hwnd, |h, _| h.motion = false);
    panel.tick();
    // SAFETY: plain queries on our windows.
    unsafe {
        assert!(IsWindowVisible(panel.hwnd) != 0, "panel shown");
        let (mut pr, mut cr): (RECT, RECT) = (std::mem::zeroed(), std::mem::zeroed());
        GetWindowRect(panel.hwnd, &mut pr);
        GetClientRect(owner, &mut cr);
        let mut o = windows_sys::Win32::Foundation::POINT { x: cr.right, y: 0 };
        windows_sys::Win32::Graphics::Gdi::ClientToScreen(owner, &mut o);
        assert_eq!(
            pr.right, o.x,
            "flush with the right edge of the session client"
        );
        assert!(
            pr.right - pr.left >= 200 && pr.bottom - pr.top > 300,
            "panel size"
        );
    }
    assert_eq!(panel.unread(), 0, "opening clears unread");
    host::render_now(panel.hwnd);
    let ids = host::with(panel.hwnd, |h, _| {
        h.scene.hits.iter().map(|x| x.id).collect::<Vec<_>>()
    })
    .unwrap();
    assert!(
        ids.len() >= 3,
        "header, input and send are painted: {ids:?}"
    );
    // Slide out hides it again.
    panel.set_shown(false);
    panel.tick();
    // SAFETY: plain query.
    assert_eq!(unsafe { IsWindowVisible(panel.hwnd) }, 0);
    drop(panel);
    // SAFETY: our window.
    unsafe { DestroyWindow(owner) };
}

/// Types `text` into the focused EDIT and presses Enter the way a real
/// keyboard does (WM_KEYDOWN to the EDIT; its subclass forwards Enter).
/// Returns false when this thread has no keyboard focus at all (a test run
/// in the background may not activate windows).
fn type_and_enter(text: &str) -> bool {
    use windows_sys::Win32::Foundation::{LPARAM, WPARAM};
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetFocus, VK_RETURN};
    // SAFETY: messages to our own EDIT on this thread.
    unsafe {
        let edit = GetFocus();
        // Only a focused EDIT counts (parallel tests may activate their
        // windows and move this thread's focus away: then skip).
        let mut cls = [0u16; 16];
        let n = GetClassNameW(edit, cls.as_mut_ptr(), 16) as usize;
        if edit.is_null() || !String::from_utf16_lossy(&cls[..n]).eq_ignore_ascii_case("edit") {
            return false;
        }
        for c in text.encode_utf16() {
            SendMessageW(edit, WM_CHAR, c as WPARAM, 1 as LPARAM);
        }
        SendMessageW(edit, WM_KEYDOWN, VK_RETURN as WPARAM, 0x001C_0001);
        SendMessageW(edit, WM_CHAR, 13, 0x001C_0001);
        SendMessageW(edit, WM_KEYUP, VK_RETURN as WPARAM, 0xC01C_0001);
    }
    pump();
    true
}

/// The very first message is sent with Enter right after the chat opens
/// (focus set programmatically, no click into the input): docked panel and
/// host popup.
#[test]
fn chat_enter_sends_first_message_after_open() {
    let _g = ui_guard();
    let spec = host::Spec {
        class: "ArchDeskTestSession2",
        title: "session",
        style: WS_OVERLAPPEDWINDOW,
        ex: 0,
        size: (1120, 700),
        owner: std::ptr::null_mut(),
        drop_shadow: false,
        center: false,
    };
    let owner = host::create(&spec, Box::new(chat::ChatView::new("x", false)));
    // SAFETY: our window. (No activation: a late WM_ACTIVATE of the stand-in
    // would move the focus to it, which the real session window does not do.)
    unsafe { ShowWindow(owner, SW_SHOWNOACTIVATE) };
    let mut panel = chat::Panel::new(owner, "541 209 033").expect("panel");
    panel.set_shown(true);
    // The real viewer loop: ticks while the panel slides in (from zero width).
    for _ in 0..40 {
        panel.tick();
        host::render_now(panel.hwnd);
        pump();
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let focused = type_and_enter("first");
    if focused {
        assert_eq!(panel.take_sent(), vec!["first".to_string()], "docked panel");
        type_and_enter("second");
        assert_eq!(panel.take_sent(), vec!["second".to_string()]);
    }
    drop(panel);

    let pop = chat::popup("Office PC");
    chat::show_popup(pop, true);
    host::render_now(pop);
    pump();
    if type_and_enter("hello") {
        let sent = chat::with_view(pop, |_, v| std::mem::take(&mut v.outbox)).unwrap();
        assert_eq!(sent, vec!["hello".to_string()], "host popup");
    } else if !focused {
        eprintln!("chat Enter test: no keyboard focus in this (background) run");
    }
    // SAFETY: our windows.
    unsafe {
        DestroyWindow(pop);
        DestroyWindow(owner);
    }
}

/// Every settings control and every main-window control has a tooltip.
#[test]
fn tooltips_everywhere() {
    let _g = ui_guard();
    for lang in [Lang::En, Lang::Ru] {
        set_lang(lang);
        for tab in 0..6 {
            let sc = scene_of(&format!("settings-{tab}"), themes()[0], 96, None).unwrap();
            let nav = Scale::new(96).px(size::NAV_COL);
            let footer = sc.h - Scale::new(96).px(size::FOOTER);
            for h in sc
                .hits
                .iter()
                .filter(|h| h.id != 0 && h.r.x >= nav && h.r.y < footer)
            {
                assert!(
                    h.tip.is_some(),
                    "settings tab {tab}: hit {} has no tooltip",
                    h.id
                );
            }
        }
        let sc = scene_of("main", themes()[0], 96, None).unwrap();
        for h in &sc.hits {
            let tabs = [main_win::TAB_BOOK, main_win::TAB_BOOK + 1];
            if !tabs.contains(&h.id) && !(h.kind == HitKind::Field && h.id > 17) {
                assert!(h.tip.is_some(), "main: hit {} has no tooltip", h.id);
            }
        }
    }
    set_lang(Lang::En);
}

/// Settings that have no effect in the current mode are disabled, live.
#[test]
fn dependent_settings_disable() {
    let _g = ui_guard();
    use super::host::View;
    let tx = gfx::text().unwrap();
    let enabled = |w: &mut settings::SettingsWin, id: u32| {
        // Tall: every row of the tab is on screen.
        let mut ui = super::scene::Ui::new(Scale::new(96), themes()[0], 760, 2400, &tx);
        w.build(&mut ui);
        ui.scene.hit(id).map(|h| h.enabled)
    };
    let mut w = settings::demo(1);
    w.m.cfg.media.quality_mode = "auto".into();
    assert_eq!(
        enabled(&mut w, settings::FPS_ID),
        Some(false),
        "fps follows the mode"
    );
    assert_eq!(enabled(&mut w, settings::BITRATE), Some(false));
    w.m.cfg.media.quality_mode = "manual".into();
    assert_eq!(
        enabled(&mut w, settings::FPS_ID),
        Some(true),
        "manual unlocks"
    );
    assert_eq!(enabled(&mut w, settings::BITRATE), Some(true));
    let mut w = settings::demo(2);
    w.m.cfg.audio.share_speaker = false;
    assert_eq!(enabled(&mut w, settings::A_KBPS), Some(false));
    w.m.cfg.audio.share_speaker = true;
    assert_eq!(enabled(&mut w, settings::A_KBPS), Some(true));
    let mut w = settings::demo(4);
    w.m.cfg.unattended.allow = false;
    assert_eq!(enabled(&mut w, settings::UA_CURTAIN), Some(false));
}

/// Idle views report no animation (so the host runs no timer); connecting
/// pulses; reduced motion is honoured by the host (frame timer needs motion).
#[test]
fn idle_means_no_animation() {
    let _g = ui_guard();
    use super::host::View;
    let later = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let w = main_win::demo("");
    assert!(!w.animating(later));
    let w = main_win::demo("connecting");
    assert!(w.animating(later), "pulse while connecting");
    let s = settings::demo(0);
    assert!(!s.animating(later));
    assert_eq!(main_win::format_id("123-456 7890"), "123 456 789");
    assert_eq!(main_win::format_id(" 77 "), "77");
}

/// Snapshot rendering works end to end (offscreen D2D + WIC PNG).
#[test]
fn snapshot_png() {
    let _g = ui_guard();
    let dir = std::env::temp_dir().join(format!("archdesk-snap-{}", std::process::id()));
    let out = dir.join("consent.png");
    let files = super::snapshot::run(&["consent".into(), "dark".into(), out.display().to_string()])
        .unwrap();
    assert_eq!(files.len(), 2);
    for f in &files {
        let b = std::fs::read(f).unwrap();
        assert_eq!(&b[1..4], b"PNG");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// Theme sweep: every screen (main, settings tabs, consent, file manager
/// and its dialogs, host chat, toasts, toolbar, dropdowns, session chat,
/// overlays) rendered in LIGHT and DARK; the mean luminance of its opaque
/// pixels must match the requested theme (no hard-coded dark surfaces).
#[test]
fn theme_sweep_every_screen() {
    let _g = ui_guard();
    use super::theme::{Accent, Theme};
    fn luma(px: &[u8]) -> Option<f32> {
        let (mut sum, mut n) = (0.0f64, 0u64);
        for p in px.as_chunks::<4>().0 {
            let a = f64::from(p[3]);
            if a < 200.0 {
                continue;
            }
            // Premultiplied BGRA: un-premultiply, Rec. 709 luma.
            let c = |v: u8| f64::from(v) * 255.0 / a / 255.0;
            sum += 0.0722 * c(p[0]) + 0.7152 * c(p[1]) + 0.2126 * c(p[2]);
            n += 1;
        }
        (n > 0).then(|| (sum / n as f64) as f32)
    }
    let mut bad = Vec::new();
    for name in super::snapshot::SCREENS {
        for dark in [false, true] {
            let th = Theme::new(dark, Accent::Blue);
            let s = super::snapshot::render(name, th, 96).unwrap_or_else(|e| panic!("{name}: {e}"));
            let Some(l) = luma(s.pixels()) else {
                bad.push(format!("{name}: nothing opaque"));
                continue;
            };
            let ok = if dark { l < 0.35 } else { l > 0.65 };
            if !ok {
                bad.push(format!(
                    "{name} ({}): mean luminance {l:.2}",
                    if dark { "dark" } else { "light" }
                ));
            }
        }
    }
    assert!(bad.is_empty(), "screens not following the theme: {bad:#?}");
}

/// `auto` resolves to the Windows app theme; explicit choices win.
#[test]
fn auto_theme_follows_system() {
    let _g = ui_guard();
    use super::theme::resolve_dark;
    assert!(resolve_dark("auto", true));
    assert!(!resolve_dark("auto", false));
    assert!(resolve_dark("dark", false));
    assert!(!resolve_dark("light", true));
}

static LIST_SEEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// 400 ms after a list opened: is it still shown? Then Enter / Esc.
unsafe extern "system" fn list_probe(_: HWND, _: u32, id: usize, _: u32) {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::VK_RETURN;
    // SAFETY: thread timer callback; our own windows.
    unsafe {
        KillTimer(std::ptr::null_mut(), id);
        // This thread's list only: other tests open lists in parallel (a
        // global FindWindow posted Enter to their list and this one hung).
        unsafe extern "system" fn find(
            h: HWND,
            out: windows_sys::Win32::Foundation::LPARAM,
        ) -> i32 {
            let mut buf = [0u16; 32];
            // SAFETY: valid window and buffer.
            let n = unsafe { GetClassNameW(h, buf.as_mut_ptr(), 32) } as usize;
            if String::from_utf16_lossy(&buf[..n]) == "ArchDeskDropdown" {
                // SAFETY: `out` points to the caller's HWND slot.
                unsafe { *(out as *mut HWND) = h };
                return 0;
            }
            1
        }
        let mut p: HWND = std::ptr::null_mut();
        EnumThreadWindows(
            windows_sys::Win32::System::Threading::GetCurrentThreadId(),
            Some(find),
            (&raw mut p) as windows_sys::Win32::Foundation::LPARAM,
        );
        let shown = !p.is_null() && IsWindowVisible(p) != 0;
        LIST_SEEN.store(shown, std::sync::atomic::Ordering::SeqCst);
        if shown {
            PostMessageW(p, WM_KEYDOWN, VK_RETURN as usize, 0);
        }
    }
}

/// Session toolbar lists (owned, never-activated popup over the session
/// window): a click opens the list and it STAYS open (it closed after
/// 100 ms because the toolbar itself is never the foreground window);
/// Enter applies the item; another program taking the foreground closes it.
#[test]
fn toolbar_list_stays_open_until_chosen() {
    let _g = ui_guard();
    use super::dropdown;
    let mk = |class: &'static str, style: u32, ex: u32, owner: HWND| {
        let spec = host::Spec {
            class,
            title: "t",
            style,
            ex,
            size: (400, 300),
            owner,
            drop_shadow: false,
            center: false,
        };
        host::create(&spec, Box::new(chat::ChatView::new("x", false)))
    };
    let session = mk(
        "ArchDeskTestSess3",
        WS_OVERLAPPEDWINDOW,
        0,
        std::ptr::null_mut(),
    );
    let bar = mk(
        "ArchDeskTestBar3",
        WS_POPUP,
        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
        session,
    );
    let other = mk(
        "ArchDeskTestOther3",
        WS_OVERLAPPEDWINDOW,
        0,
        std::ptr::null_mut(),
    );
    // SAFETY: our windows.
    let root = unsafe {
        ShowWindow(session, SW_SHOW);
        ShowWindow(bar, SW_SHOWNOACTIVATE);
        GetAncestor(bar, GA_ROOTOWNER)
    };
    assert_eq!(root, session);
    assert!(!dropdown::lost_foreground(
        session,
        root,
        std::ptr::null_mut()
    ));
    assert!(dropdown::lost_foreground(other, root, std::ptr::null_mut()));
    let items = [
        host::MenuItem::new(7, "Auto"),
        host::MenuItem::new(8, "Speed"),
    ];
    let s = super::layout::Scale::new(96);
    let anchor = super::layout::Rect::new(200, 200, 32, 32);
    // The session window keeps the foreground while the list is open.
    dropdown::TEST_FG.with(|f| f.set(session));
    // SAFETY: thread timer on this thread's queue.
    unsafe { SetTimer(std::ptr::null_mut(), 0, 400, Some(list_probe)) };
    let r = dropdown::pick(bar, anchor, &items, s);
    assert!(
        LIST_SEEN.load(std::sync::atomic::Ordering::SeqCst),
        "still open 400 ms after the click"
    );
    assert_eq!(r, Some(7), "Enter applies the item");
    // Another program in the foreground: the list closes by itself.
    // (No probe: pick returns on its own, without any key.)
    dropdown::TEST_FG.with(|f| f.set(other));
    let t0 = std::time::Instant::now();
    let r = dropdown::pick(bar, anchor, &items, s);
    assert_eq!(r, None);
    assert!(t0.elapsed() < std::time::Duration::from_secs(2));
    dropdown::TEST_FG.with(|f| f.set(std::ptr::null_mut()));
    // SAFETY: our windows.
    unsafe {
        DestroyWindow(other);
        DestroyWindow(bar);
        DestroyWindow(session);
    }
}

/// Session screenshots: PNG named `ArchDesk-<ID>-<date>-<time>.png`.
#[test]
fn screenshot_png_and_name() {
    let _g = ui_guard();
    let dir = std::env::temp_dir().join(format!("archdesk-shot-{}", std::process::id()));
    crate::session_ui::set_screenshot_prefs(&dir.display().to_string(), "Ctrl+Shift+S", false);
    let p = crate::session_ui::screenshot_path("541 209 033");
    let name = p.file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        name.starts_with("ArchDesk-541209033-") && name.ends_with(".png"),
        "{name}"
    );
    assert_eq!(
        name.len(),
        "ArchDesk-541209033-20261015-153012.png".len(),
        "{name}"
    );
    let px: Vec<u8> = (0..4 * 4 * 3).map(|i| (i * 7) as u8).collect();
    super::gfx::write_png(&p, 4, 3, &px).unwrap();
    let b = std::fs::read(&p).unwrap();
    assert_eq!(&b[..8], b"\x89PNG\r\n\x1a\n");
    let _ = std::fs::remove_dir_all(&dir);
    crate::session_ui::set_screenshot_prefs("", "F12", false);
}

/// The chat panel width survives restarts: dragging marks it unsaved until
/// the main window stores it in [ui] chat_width; bad values fall back.
#[test]
fn chat_width_is_remembered() {
    let _g = ui_guard();
    chat::set_saved_width(400);
    assert_eq!(chat::unsaved_width(), None);
    chat::set_saved_width(9999);
    assert_eq!(chat::unsaved_width(), None, "out of range: default");
    chat::set_saved_width(chat::DEFAULT_W as u32);
}

/// Context / tray / toolbar menus use the themed list: submenus are
/// flattened into a caption plus indented, still selectable items.
#[test]
fn menus_flatten_for_the_themed_list() {
    let _g = ui_guard();
    let items = vec![
        host::MenuItem::new(1, "Auto").check(true),
        host::MenuItem::sep(),
        host::MenuItem::submenu("Bitrate", vec![host::MenuItem::new(20, "2 Mbit/s")]),
    ];
    let f = host::flatten_menu(&items);
    assert_eq!(f.len(), 4);
    assert!(f[0].checked && f[0].id == 1);
    assert_eq!(f[1].id, 0, "separator kept (the list skips it)");
    assert!(!f[2].enabled && f[2].text == "Bitrate" && f[2].id >= 0xFFFF_0000);
    assert!(f[3].enabled && f[3].id == 20 && f[3].text.ends_with("2 Mbit/s"));
}

/// The toolbar's quality colour ignores a steady high relay RTT and reacts
/// to queueing delay and loss.
#[test]
fn quality_colour_from_queue_and_loss() {
    let _g = ui_guard();
    use super::toolbar::quality_level;
    assert_eq!(quality_level(None, None), 0);
    assert_eq!(
        quality_level(Some(500), Some((5, 0))),
        3,
        "steady relay = good"
    );
    assert_eq!(quality_level(Some(40), Some((120, 0))), 2);
    assert_eq!(quality_level(Some(40), Some((10, 15))), 1);
    assert_eq!(quality_level(Some(600), None), 2, "before the first stats");
}

/// Drives the real session toolbar window (layered popup over a stand-in
/// session window) with mouse messages, as a real click produces them.
struct BarRig {
    session: HWND,
    other: HWND,
    bar: super::toolbar::Toolbar,
}

impl BarRig {
    fn new() -> BarRig {
        let mk = |class: &'static str| {
            let spec = host::Spec {
                class,
                title: "t",
                style: WS_OVERLAPPEDWINDOW,
                ex: 0,
                size: (1000, 640),
                owner: std::ptr::null_mut(),
                drop_shadow: false,
                center: false,
            };
            host::create(&spec, Box::new(chat::ChatView::new("x", false)))
        };
        let session = mk("ArchDeskTestSessBar");
        let other = mk("ArchDeskTestOtherBar");
        // SAFETY: our window.
        unsafe { ShowWindow(session, SW_SHOWNOACTIVATE) };
        let m = super::toolbar::BarModel {
            rtt: Some(480),
            stats: "RTT 480 ms (base 470 ms) · target 4.0 Mbit/s · encoder 3.8 Mbit/s · 30 fps"
                .into(),
            shot_key: "F12".into(),
            monitors: vec!["1".into(), "2".into()],
            speaker_ok: true,
            mic_ok: true,
            unread: 3,
            ..Default::default()
        };
        let bar = super::toolbar::Toolbar::create(session, m).expect("toolbar");
        // Lists opened from the toolbar close by themselves (another program
        // "takes the foreground"), so the modal loops return.
        super::dropdown::TEST_FG.with(|f| f.set(other));
        let r = BarRig {
            session,
            other,
            bar,
        };
        r.tick();
        r
    }

    fn tick(&self) {
        let now = std::time::Instant::now();
        self.bar.activity(now);
        self.bar.update(now);
        pump();
        self.bar.update(now + std::time::Duration::from_millis(400));
        // Apply what the session would apply.
        for a in super::toolbar::take_actions() {
            use super::toolbar::BarAction as A;
            self.bar.model(|m| match a {
                A::Pin(on) => m.pinned = on,
                A::ViewOnly(on) => m.view_only = on,
                A::Capture(on) => m.capture = on,
                A::ShotKeys(on) => m.shot_keys = on,
                A::Dot(on) => m.dot = on,
                A::Sound(on) => m.sound_on = on,
                A::Mic(on) => m.mic_on = on,
                A::Chat => m.chat_open = !m.chat_open,
                A::Files => m.files_open = !m.files_open,
                A::Preset(i) => m.preset = i,
                _ => {}
            });
        }
    }

    fn send(&self, msg: u32, id: u32) {
        let Some((hwnd, r)) = super::toolbar::test_hit(id) else {
            return;
        };
        let lp = (((r.cy() as u16) as isize) << 16) | (r.cx() as u16 as isize);
        // SAFETY: messages to our own window on this thread.
        unsafe { SendMessageW(hwnd, msg, if msg == WM_LBUTTONDOWN { 1 } else { 0 }, lp) };
    }

    fn click(&self, id: u32) {
        self.send(WM_MOUSEMOVE, id);
        self.send(WM_LBUTTONDOWN, id);
        self.send(WM_LBUTTONUP, id);
        self.tick();
    }
}

impl Drop for BarRig {
    fn drop(&mut self) {
        super::dropdown::TEST_FG.with(|f| f.set(std::ptr::null_mut()));
        // SAFETY: our windows.
        unsafe {
            DestroyWindow(self.other);
            DestroyWindow(self.session);
        }
    }
}

/// Pin / unpin through the real window path, also while hovering, after a
/// list was open, after resizing the session window and with chat open.
#[test]
fn toolbar_pin_path() {
    let _g = ui_guard();
    use super::toolbar::ALL_IDS;
    let pin = ALL_IDS[10];
    let r = BarRig::new();
    r.click(pin);
    r.click(pin);
    r.click(ALL_IDS[0]); // quality list (closes by itself)
    r.click(pin);
    // SAFETY: our window: resize, tiny, minimise, restore.
    unsafe {
        for (w, h) in [(300, 200), (40, 30), (1600, 900)] {
            SetWindowPos(
                r.session,
                std::ptr::null_mut(),
                0,
                0,
                w,
                h,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            r.tick();
        }
        ShowWindow(r.session, SW_MINIMIZE);
        r.tick();
        ShowWindow(r.session, SW_RESTORE);
    }
    r.click(ALL_IDS[6]); // chat
    r.click(pin);
    r.send(WM_MOUSEMOVE, ALL_IDS[12]); // stats tooltip (long text)
    r.tick();
    r.click(pin);
}

/// Random clicks / hovers / Esc / resizes on every toolbar item: no panic,
/// no abort (deterministic seed, bounded).
#[test]
fn toolbar_fuzz() {
    let _g = ui_guard();
    use super::toolbar::ALL_IDS;
    let r = BarRig::new();
    let mut seed = 0x2545_f491_u32;
    let mut next = || {
        seed ^= seed << 13;
        seed ^= seed >> 17;
        seed ^= seed << 5;
        seed
    };
    for _ in 0..120 {
        let id = ALL_IDS[(next() as usize) % ALL_IDS.len()];
        // Disconnect only ends the (absent) session: harmless here.
        match next() % 6 {
            0 | 1 => r.click(id),
            2 => {
                r.send(WM_MOUSEMOVE, id);
                r.tick();
            }
            3 => {
                r.send(WM_MOUSEMOVE, id);
                // SAFETY: our window.
                unsafe { SendMessageW(r.session, WM_KEYDOWN, 0x1B, 0) };
                r.tick();
            }
            4 => {
                let w = 200 + (next() % 1400) as i32;
                let h = 100 + (next() % 900) as i32;
                // SAFETY: our window.
                unsafe {
                    SetWindowPos(
                        r.session,
                        std::ptr::null_mut(),
                        0,
                        0,
                        w,
                        h,
                        SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
                    )
                };
                r.tick();
            }
            _ => {
                // SAFETY: our toolbar window.
                if let Some((hwnd, _)) = super::toolbar::test_hit(id) {
                    unsafe { SendMessageW(hwnd, WM_MOUSELEAVE, 0, 0) };
                }
                r.tick();
            }
        }
    }
}

/// Clicks a control of an open barpanel through real mouse messages.
fn panel_click(panel: HWND, id: u32) {
    let r = host::with(panel, |h, _| h.screen_rect(id))
        .flatten()
        .unwrap_or_else(|| panic!("panel control {id}"));
    let mut p = windows_sys::Win32::Foundation::POINT {
        x: r.cx(),
        y: r.cy(),
    };
    // SAFETY: our window on this thread.
    unsafe {
        windows_sys::Win32::Graphics::Gdi::ScreenToClient(panel, &mut p);
        let lp = ((p.y as u16 as isize) << 16) | (p.x as u16 as isize);
        SendMessageW(panel, WM_MOUSEMOVE, 0, lp);
        SendMessageW(panel, WM_LBUTTONDOWN, 1, lp);
        SendMessageW(panel, WM_LBUTTONUP, 0, lp);
    }
    pump();
}

/// Several choices in a row in a toolbar panel (synthetic mouse input):
/// the panel stays open, every change is applied, an inner mini-dropdown
/// returns to the still-open panel, the controls follow the model; Esc
/// closes it, the icon again closes it, a one-shot key combo closes it.
#[test]
fn toolbar_panel_stays_open_for_several_choices() {
    let _g = ui_guard();
    use super::barpanel::{Section, is_open, sections_of};
    use super::toolbar::{ALL_IDS, BarAction as A, take_actions, test_panel};
    let r = BarRig::new();
    let (quality, keys) = (ALL_IDS[0], ALL_IDS[3]);
    let open = |id: u32| {
        r.send(WM_MOUSEMOVE, id);
        r.send(WM_LBUTTONDOWN, id);
        r.send(WM_LBUTTONUP, id);
        let p = test_panel().expect("panel open");
        super::dropdown::TEST_FG.with(|f| f.set(p));
        // SAFETY: our window: paint now (builds the hit map).
        unsafe { windows_sys::Win32::Graphics::Gdi::UpdateWindow(p) };
        pump();
        p
    };
    let p = open(quality);
    let _ = take_actions();
    // Mode Speed, Quality, view Fill: three changes, still open.
    for id in [1001, 1003, 1402] {
        panel_click(p, id);
        assert!(is_open(p), "closed after {id}");
    }
    // The FPS row's own list: Enter picks, only the list closes.
    LIST_SEEN.store(false, std::sync::atomic::Ordering::SeqCst);
    // SAFETY: thread timer on this thread's queue.
    unsafe { SetTimer(std::ptr::null_mut(), 0, 400, Some(list_probe)) };
    panel_click(p, 1200);
    assert!(LIST_SEEN.load(std::sync::atomic::Ordering::SeqCst));
    assert!(is_open(p), "inner list returns to the panel");
    let got = take_actions();
    assert_eq!(
        &got[..3],
        &[A::Preset(1), A::Preset(3), A::View(2)],
        "{got:?}"
    );
    assert!(matches!(got.get(3), Some(A::Fps(_))), "{got:?}");
    // The model changes: the controls update live.
    r.bar.model(|m| m.preset = 2);
    let secs = sections_of(p).unwrap();
    let Section::Seg { items, .. } = &secs[0] else {
        panic!()
    };
    assert!(items[2].checked && !items[3].checked);
    // Esc closes the panel.
    // SAFETY: our window.
    unsafe { SendMessageW(p, WM_KEYDOWN, 0x1B, 0) };
    pump();
    assert!(!is_open(p));
    r.tick();
    // The same icon again closes it; another icon switches.
    let p = open(quality);
    r.send(WM_LBUTTONDOWN, quality);
    r.send(WM_LBUTTONUP, quality);
    pump();
    assert!(!is_open(p) && test_panel().is_none());
    r.tick();
    let p = open(quality);
    let k = open(keys);
    assert!(!is_open(p) && is_open(k));
    // Capture toggles keep it open; Ctrl+Alt+Del (one-shot) closes it.
    panel_click(k, 1200);
    panel_click(k, 1200);
    assert!(is_open(k));
    panel_click(k, 1000);
    assert!(!is_open(k));
    let got = take_actions();
    let was = super::toolbar::keys_sections(&Default::default()).iter().any(
        |s| matches!(s, Section::Checks { items, .. } if items.iter().any(|i| i.id == 50 && i.checked)),
    );
    assert_eq!(
        got,
        vec![A::Capture(!was), A::Capture(was), A::Key(1)],
        "{got:?}"
    );
}

/// Connect without a password to a PC whose key is not pinned: the "first
/// connection, enter its password once" card with the password field
/// focused, and no network attempt; a key-only refusal of a known PC shows
/// "password required" (field focused), not a dead end.
#[test]
fn connect_without_password_to_unknown_pc_asks_for_it_once() {
    let _g = ui_guard();
    let dir = std::env::temp_dir().join(format!("archdesk-ui-first-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let paths = Paths {
        data_dir: dir.clone(),
        config: dir.join("ArchDesk.toml"),
        book: dir.join("AddressBook.toml"),
        identity: dir.join("identity.bin"),
    };
    let hwnd = create_main(paths, ClientConfig::default());
    let mw = |f: &mut dyn FnMut(&mut main_win::MainWin, &mut host::Host)| {
        host::with(hwnd, |h, v| {
            let w = (v as &mut dyn std::any::Any)
                .downcast_mut::<main_win::MainWin>()
                .unwrap();
            f(w, h);
        })
        .unwrap();
    };
    mw(&mut |w, h| {
        w.m.remote = "123 456 782".into();
        w.m.remote_pw.clear();
        host::View::event(w, h, host::Ev::Click(main_win::CONNECT));
        assert!(
            matches!(&w.m.flow.phase, conn::Phase::Failed { err, .. } if *err == conn::ConnErr::FirstConnection),
            "{:?}",
            w.m.flow.phase
        );
        assert_eq!(w.m.flow.attempts, 0, "no failing attempt started");
        assert!(w.m.pw_error.is_some());
        let (title, hint) = conn::ConnErr::FirstConnection.texts(None);
        assert!(!title.is_empty() && !hint.is_empty());
        // Typing the password starts a normal attempt.
        w.m.remote_pw = "pw-123456".into();
        host::View::event(w, h, host::Ev::Click(main_win::CONNECT));
        assert!(w.m.flow.connecting() && w.m.tried_pw);
    });
    // SAFETY: our window.
    unsafe { DestroyWindow(hwnd) };
    let _ = std::fs::remove_dir_all(&dir);
}

/// A session that ended (closed, connection lost, host gone) brings the
/// main window back with the reason and the ID ready to reconnect; the
/// session window lingers only briefly (never a dead window).
#[test]
fn session_end_returns_to_main_window() {
    let _g = ui_guard();
    use std::time::{Duration, Instant};
    let t0 = Instant::now();
    assert!(crate::session_ui::keep_after_end(None, t0));
    assert!(crate::session_ui::keep_after_end(
        Some(t0),
        t0 + Duration::from_secs(1)
    ));
    assert!(!crate::session_ui::keep_after_end(
        Some(t0),
        t0 + Duration::from_secs(3)
    ));

    let dir = std::env::temp_dir().join(format!("archdesk-ui-end-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let paths = Paths {
        data_dir: dir.clone(),
        config: dir.join("ArchDesk.toml"),
        book: dir.join("AddressBook.toml"),
        identity: dir.join("identity.bin"),
    };
    let hwnd = create_main(paths, ClientConfig::default());
    for why in ["connection lost", "closed by the remote side", "closed"] {
        crate::session_ui::remember_end("123456782", why);
        // SAFETY: our window on this thread.
        unsafe { SendMessageW(hwnd, WM_APP_SESSION_ENDED, 0, 0) };
        let (remote, event) = host::with(hwnd, |_, v| {
            let w = (v as &mut dyn std::any::Any)
                .downcast_mut::<main_win::MainWin>()
                .unwrap();
            (w.m.remote.clone(), w.m.event.clone())
        })
        .unwrap();
        assert_eq!(remote, "123 456 782", "Connect = reconnect to the same PC");
        let (text, err) = event.expect("reason shown");
        // The reason is shown in the UI language (a Russian PC translates it).
        assert!(text.contains(&crate::strings::end_reason(why)), "{text}");
        assert_eq!(err, why != "closed");
    }
    // SAFETY: our window.
    unsafe { DestroyWindow(hwnd) };
    let _ = std::fs::remove_dir_all(&dir);
}

/// Toolbar through every state (pinned / unpinned, hover on each item,
/// appear animation steps) at small and huge DPIs, on the software (WARP)
/// render target; empty / oversized surfaces are refused instead of being
/// handed to the rasterizer. A thread that painted and ends releases its
/// D2D objects explicitly (never in a TLS destructor at process exit).
#[test]
fn toolbar_renders_all_states_on_warp() {
    let _g = ui_guard();
    use super::toolbar::{ALL_IDS, BarModel, build, window_size};
    let tx = super::gfx::text().unwrap();
    for dpi in [96, 120, 144, 192, 288] {
        let s = super::layout::Scale::new(dpi);
        for dark in [false, true] {
            let th = Theme::new(dark, Accent::Blue);
            for pinned in [false, true] {
                let m = BarModel {
                    pinned,
                    rtt: Some(500),
                    stats: "x".repeat(400),
                    unread: 7,
                    ..Default::default()
                };
                let probe = super::scene::Ui::new(s, th, 0, 0, &tx);
                let (w, h) = window_size(&probe, &m);
                for hover in ALL_IDS.iter().map(|i| Some(*i)).chain([None]) {
                    for t in [0.01f32, 0.5, 1.0] {
                        let mut ui = super::scene::Ui::new(s, th, w, h, &tx);
                        ui.hover = hover;
                        ui.pressed = hover;
                        build(&mut ui, &m, t);
                        let mut surf = super::gfx::Surface::new();
                        super::gfx::paint(
                            &mut surf,
                            &ui.scene,
                            s,
                            super::theme::Color::TRANSPARENT,
                            true,
                        )
                        .unwrap();
                    }
                }
            }
        }
    }
    let mut surf = super::gfx::Surface::new();
    let empty = super::scene::Ui::new(
        super::layout::Scale::new(96),
        Theme::new(true, Accent::Blue),
        0,
        0,
        &tx,
    );
    assert!(
        super::gfx::paint(
            &mut surf,
            &empty.scene,
            super::layout::Scale::new(96),
            super::theme::Color::TRANSPARENT,
            true
        )
        .is_err()
    );
    std::thread::spawn(|| {
        let tx = super::gfx::text().unwrap();
        let mut ui = super::scene::Ui::new(
            super::layout::Scale::new(96),
            Theme::new(true, Accent::Blue),
            32,
            32,
            &tx,
        );
        ui.fill(ui.bounds(), ui.th.p.window, 0);
        let mut surf = super::gfx::Surface::new();
        super::gfx::paint(
            &mut surf,
            &ui.scene,
            super::layout::Scale::new(96),
            super::theme::Color::TRANSPARENT,
            true,
        )
        .unwrap();
        drop(tx);
        super::gfx::release_thread();
    })
    .join()
    .unwrap();
}

/// Favorites: pinned on top with captions, Ctrl+1..9 order, one-time
/// "Mini PC" migration that only sets the flag.
#[test]
fn favorites_section_and_migration() {
    let _g = ui_guard();
    let w = main_win::demo("");
    assert_eq!(w.m.favorites(), vec![0]);
    let caps = w.m.captions();
    assert_eq!(caps.len(), 2);
    assert_eq!(caps[0].0, 0);
    assert_eq!(caps[1].0, 1);

    let dir = std::env::temp_dir().join(format!("archdesk-fav-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let paths = Paths {
        data_dir: dir.clone(),
        config: dir.join("ArchDesk.toml"),
        book: dir.join("AddressBook.toml"),
        identity: dir.join("identity.bin"),
    };
    let mut book = archdesk_config::addressbook::AddressBook::default();
    let mini = "123456782".parse::<DeviceId>().unwrap();
    book.add(mini, "Mini PC", "notes stay", 1).unwrap();
    book.add(DeviceId::from_payload(1).unwrap(), "Other", "", 1)
        .unwrap();
    migrate_favorites(&mut book, &paths);
    let e = book.find_by_device(mini).unwrap();
    assert!(e.favorite);
    assert_eq!(
        (e.name.as_str(), e.notes.as_str()),
        ("Mini PC", "notes stay")
    );
    // Once only: un-starring sticks.
    let uid = e.uid.clone();
    book.edit(
        &uid,
        archdesk_config::addressbook::EntryEdit {
            favorite: Some(false),
            ..Default::default()
        },
        2,
    )
    .unwrap();
    migrate_favorites(&mut book, &paths);
    assert!(!book.find_by_device(mini).unwrap().favorite);
    let _ = std::fs::remove_dir_all(&dir);
}
