# UI system
Keywords: theme, tokens, grid, layout, Direct2D, host, View, scene, dropdown, menu, toast, dialog, toolbar, barpanel, state machine, hotkeys, snapshot, DPI
Files: apps/archdesk/src/ui/{theme.rs,theme_mgr.rs,layout.rs,scene.rs,host.rs (`View`, `Ev`, `create`, `with`, `Host::after`),gfx.rs,dropdown.rs (`pick`, `lost_foreground`, `TEST_FG`, `popup_frame`),dialog.rs (`ask`, `run_modal`, `pump_until`),toast.rs,toolbar.rs (`BarModel`, `BarAction`, `take_actions`, `PopupToggle`),barpanel.rs (`open`, `update`, `close`, `closes`, `PanelEvent`),snapshot.rs (`SCREENS`),tests.rs}; apps/archdesk/src/strings.rs
Last verified: 2026-11-29

## Tokens (`theme.rs`, single source; mockups in design/ are DATA only)
- Spacing `sp`: 4/8/12/16/24/48; `gap`: WINDOW 24, BLOCK 24, FIELD 16, LABEL 8, INLINE 8, TIGHT 4, CONTROL_X 12, ROW_X 16, BUTTON_X 16.
- Heights `size`: LARGE 40, DEFAULT 36, COMPACT 32, SMALL 24, ROW 56; CONTROL_COL 240; PILL 48; TOOLTIP_MAX 280.
- Icons 16/20/24; radius SM 4, MD 8, LG 12, FULL; focus ring 2.
- Text `ts`: CAPTION 11/16, SMALL 12/16, BODY 13/20, BUTTON_LG/SUBTITLE 15/20, TITLE 18/24, DISPLAY 22/28; fonts Segoe UI Variable Text / Segoe UI, mono Cascadia Mono / Consolas.
- Motion `dur`: FAST 120, BASE 180, SLOW 280 ms; ease-out; RISE_DY 8; system "reduce animation" respected.
- Window sizes: MAIN 920x648 (min 720x528; +48 for the top navigation bar, size::PILL), SETTINGS 760x560, CONSENT 424x272.
- Rule: no magic numbers in layout code; everything on the 4 px grid; `Scale` keeps 4 DIP an exact pixel multiple at 100-200 %.

## Framework
- `View::build(&mut Ui)` -> scene prims + hit regions; `View::event(&mut Host, Ev)`; host does double buffering, hover/press/focus, native EDIT overlays, per-monitor DPI; frame timer only while animating (idle = 0 timers).
- `host::with(hwnd, |h, v| ...)` (downcast `v` via `&mut dyn Any`); `h.after(token, ms)` timers; never DestroyWindow inside a handler: PostMessage WM_CLOSE.
- `Ev::Activated` (2026-11-28): WM_ACTIVATE (not WA_INACTIVE) / WM_SHOWWINDOW(shown), then default processing. Main window: re-reads the service state (`refresh_service`) and polls it every 3 s (`T_SVC`) only while visible and not minimised (hidden = no timer). Unattended toggle = installed AND running AND `[unattended] allow` of the SERVICE's config (`%ProgramData%\ArchDesk\ArchDesk.toml`, read-only; unreadable = installed + running): `main_win::svc_of` / `ua_toggle_on`; start/stop pending shows "Service: starting…"; Settings install / uninstall / revoke results refresh it at once (`settings::refreshes_service` -> `ui::refresh_main_service`). Tests `unattended_toggle_follows_installed_running_and_allowed`, `unattended_results_refresh_the_main_window`. The main-window toggle itself changes nothing: a click (either direction) opens Settings > Security.
- Settings > Security, "Unattended access" (2026-11-29): the service row is a toggle (`Ctl::Toggle(UA_ENABLE, ..)`) with the same rule (`settings::ua_row` -> `ua_toggle_on`); short status text only ("Running · <install folder>", "Stopped", "Not installed", "Starting…" / "Stopping…" while pending, "Running, unattended sessions are off in its settings"); the full SCM command line is only in the row tooltip (`service_tip`). Click (`ua_toggle_action`): off -> on = the install / update wizard (`enable_service` -> `service_cli::install_run`, UAC); on -> off = confirmation `S::UaStopAsk`, then `service_cli::stop_run` (`--stop-service`, UAC: stop + manual start, stays installed; NOT an uninstall); pending = ignored. "Remove the service" button = "Remove" (`UA_DISABLE` -> `uninstall_run`, UAC is the only confirmation), row disabled (`.dep`, tooltip "The service is not installed.") unless installed. Settings re-reads the state (`refresh_status`: SCM + `main_win::service_allows`) on `Ev::Activated` and every 3 s (`T_SVC`, `SVC_POLL_MS`) only while visible and not minimised (live window only); results refresh Settings and the main window. Snapshot `settings-security` shows an installed, running service. Tests `service_row_follows_the_real_state`, `service_toggle_issues_the_right_action`, `service_status_is_short`, `security_tab_service_rows`.
- Theme: `theme_mgr` (`[ui] theme auto|dark|light`, `[ui] accent blue|green|amber|pink|violet`), `broadcast()` repaints all windows.
- Painter: software D2D DC target by default; D2D thread-locals in ManuallyDrop, threads call `gfx::release_thread` (WARP crash at exit otherwise).

## Windows
- main_win (A): full-width top navigation bar (height size::PILL; sections Remote desktop / Calls, Start a call, in-call pill) above the left column and the section page, settings (B, 7 tabs, one row template), overlay (C, session state card), toolbar (D, layered no-activate pill), chat (E), fileman (F), consent (G, 30 s ring), host chat (chat_win), toasts (J, <= 3, 3 s, stagger 120 ms, 320x64), dialog (themed modal), dropdown (themed list for every select and menu).

- Settings rows with buttons (`Ctl::Buttons`): when the buttons do not fit the control column (long RU labels such as the camera status "Open camera privacy settings" + Refresh), they stack below the full-width text, one per line, right-aligned (`settings::stacked`, `row_h`); the label hit area is the text block. Test `camera_status_row_stacks_without_overlap` (RU/EN, 100-200 %, normal + narrow).

## Toolbar state machine
- Auto-hide 1.5 s unless pinned; open panel keeps it visible.
- Section panels (QUALITY/KEYS/SOUND) are NON-modal (`barpanel::open`): stay open across choices; close on: same icon again, other icon (switches), Esc (inner list first), focus loss / click outside (click passes through), one-shot action (key combos). Toggles/volume/segments keep it open; inner Pick lists return to the panel; model changes refresh it live (`barpanel::update`).
- Pure rules: `barpanel::closes(PanelEvent)`; tests: `close_rules_keep_the_panel_for_several_choices`, `toolbar_panel_stays_open_for_several_choices` (synthetic mouse input).
- MONITOR uses a modal `dropdown::pick` with `PopupToggle` (reopen guard 400 ms).

## Hotkeys
- Main window: Ctrl+1..9 connect to favorite N; Ctrl+Shift+1 Remote desktop, Ctrl+Shift+2 Calls, Ctrl+Shift+N start a call / return to it (Shift keeps them apart from favorites; test `main_edges_and_min_size` checks the bar).
- Session: F11 fullscreen (local), screenshot `[files] screenshot_hotkey` (default F12, never sent remote), Win/Alt+Tab/Alt+Esc go remote while key capture is on; PrtScr / Win+Shift+S local by option.
- File manager: Del delete, F2 rename, F5 refresh, Backspace / Alt+Left back, Ctrl+D drive pick, Ctrl+Shift+N new folder.
- Panels/dropdowns: Tab/Shift+Tab, Enter/Space, arrows, Esc.

## Update banner (2026-11-29, `ui/update_banner.rs`)
- Model `update_banner::banner(&updates::State, busy)` (pure, tested): tone Info (accent soft, download icon) / Warn / Error (danger soft) / Success (success at 0.18 alpha, check icon), optional action (UPD_GO 40 Primary "Update" / "Restart" / "Retry", UPD_SETTINGS 42 Secondary "Settings"), "Hide" (UPD_CLOSE 41, Ghost), progress bar (`size::SLIDER_TRACK`, inset `radius::MD`) while downloading. Drawn in the Remote desktop column right under the connection banner, `size::LARGE` high; a text that does not fit wraps and the banner grows on the grid. Disabled action while busy shows the hint as tooltip and in the text.
- Steps run on threads (`start_check`, `start_download`, `start_install`) and post `WM_APP_UPDATE` (WM_APP + 63) to the main window (`MainWin::on_update`: copies the state, starts the install after a clicked download, closes the process on `Restarting`, repaints Settings via `settings::refresh_updates`).
- Settings > About: Version, "Updates" row (button "Check for updates", status line = `update_banner::about_status` or the built-in key state), "Check automatically" toggle (`[updates] auto_check`), "Update the service" row only while the service still runs an old exe. The old General > Updates row is gone.

## Snapshot tooling
- `ArchDesk.exe --ui-snapshot <screen|all> <dark|light|auto> <out.png|dir> [en|ru] [scale % ...]` (default 100 % and 150 %; explicit scales 50..400 replace them, file suffix `@<scale>`, e.g. `ru 250` for sharp video/marketing shots), e.g. `--ui-snapshot all dark target\ui-snapshots`.
- Screens (`snapshot::SCREENS`): main*, main-update{,-busy,-download,-verify,-install,-error,-readonly,-done,-service} (update banner states, `main_win::demo("update...")`), call*, call-devices (device popup over the call window), share-{screens,windows}, invite, incoming*, settings-{general,quality,audio,permissions,security,files,about}, consent, files, files-state, dialog, host-chat, bar-{quality,keys,sound}, toasts, toolbar, session-chat, overlay-*.
- Layout tests in `ui/tests.rs`: bounds, overlaps, grid snap, shared edges, RU/EN fit, 720x480, no idle animation.
