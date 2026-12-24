# Known issues and lessons
Keywords: bugs, quirks, Windows, DXGI, RDP, WARP crash, TLS destructor, console, redirect, PowerShell, mojibake, flaky tests, rate limit, NVIDIA MFT, QSV
Files: apps/archdesk/src/ui/gfx.rs (`release_thread`); apps/archdesk/src/crash.rs; apps/archdesk/src/main.rs (`attach_console`); crates/media-win/src/win/{capture.rs,encoder.rs}; apps/archdesk/src/ui/tests.rs; apps/archdesk/src/signal.rs
Last verified: 2026-12-24 (flaky close test, lessons); before: 2026-12-06

## Open (see also roadmap-status)
- Security review (docs/security-review.md): High H1-H3 and Medium M1-M6 fixed 2026-10-17 (tests: `impersonating_host_without_password_proof_is_refused`, `controller_pins_host_key_and_refuses_a_changed_one`, `trust_is_keyed_on_the_authenticated_device_key`, `lockout_follows_the_key_and_counts_parallel_attempts`, `spoofed_source_cannot_take_over_the_path`, `chunk_range_is_checked`, `hostile_fragments_stay_bounded`, `user_created_directory_is_not_trusted`, `service_clipboard_files_use_the_user_identity`, `dlls_load_from_system32_only`, `minidumps_do_not_carry_memory`, `cli_passwords_are_redacted`). Lows L1-L12 open (deny_write prefix check, HS/AD hardening, relay bind HMAC, presence rate, RNG fallback, augmented PAKE, secrets on command line, resume token, ws://).
- After updating, existing service installs keep working only if `%ProgramData%\ArchDesk` is admin-owned (it is, when created by the installer); otherwise the service refuses to start: rerun `--install-service`.
- M1: no 3x anti-amplification byte budget for unvalidated addresses (validation alone gates traffic).
- Clipboard: no RTF/HTML; file manager: no drag to Explorer; cursor: non-standard bitmap cursors shown as arrow.
- Relay: no control reserve / fair share / `RelayBudget`; CC has no trendline or fps->resolution->QP ladder; no FEC (lost video is repaired by NACK since 2026-12-24).
- No `TextInput` (IME), no Event Log, no service<->UI pipe (UI reads `public\status.txt`).
- Hardware D2D UI renderer uses the default adapter (only video uses the ranked adapter chain).
- Hybrid decode rule uses the primary screen size as the video-size estimate (the viewer device is created before the first `VideoConfig`).

## Windows quirks learned
- RDP session: DXGI duplication gives no/black frames -> capture switches to GDI (`SM_REMOTESESSION`). A disconnected RDP session cannot be captured; option `reconnect_rdp_to_console` (`WTSConnectSession`) moves it to the console.
- Process exit crash: D2D/WARP objects released in a TLS destructor raised 0xC000000D -> keep D2D thread-locals in ManuallyDrop, call `gfx::release_thread` on threads that end early.
- Signal client: Drop closes the WebSocket and joins threads (bounded 3 s), else exit crashed.
- GUI-subsystem exe: PowerShell does not wait for it and shows no output; use `cmd /c ArchDesk.exe ...` or `| Out-Host`; CLI commands attach to the parent console or allocate one; window / background modes never get one (config-cli "Console").
- WinRT factories dangle when the last COM apartment ends (windows-rs caches agile factories; COM unloads the server DLL): every process holds `CoIncrementMTAUsage` from `main` (`win::keep_mta_alive`). A test checking "no console" must also look at `GetConsoleCP` (a parent started with CREATE_NO_WINDOW has a console without a window) and `SetStdHandle` refuses NULL (use INVALID_HANDLE_VALUE).
- Hybrid laptop: NVIDIA H.264 MFT fails `ActivateObject` when the panel is on the iGPU -> QSV/SW chosen automatically. QSV ignores bitrate changes without `TemporalLayerCount = 1` and breaks on live VBV changes.
- Owned no-activate popups (toolbar) never become foreground: focus-loss checks must use the root owner (`dropdown::lost_foreground`), not the immediate owner.
- Child windows over a flip swap chain stay blank: chat is an owned popup.
- Never DestroyWindow inside a view handler; PostMessage WM_CLOSE.

## Tooling lessons
- Mojibake: files must stay UTF-8; PowerShell `Get-Content` without `-Encoding UTF8` shows UTF-8 as cp1251 (display only). Write files with UTF-8 (no BOM).
- PowerShell 5.1: no `&&`; `$args` is reserved; curly quotes break parsing; use single-quoted here-strings for code.
- Over SSH to Windows hosts, quoting goes through cmd: prefer simple commands or scripts copied over (operational note).
- UI tests that look for windows must enumerate this thread's windows only (`EnumThreadWindows`); a global FindWindow raced with parallel tests.
- Tests must not call SetForegroundWindow (cfg(not(test))); use `dropdown::TEST_FG` to fake the foreground window.
- Long sessions of agents hit API rate limits: keep KB lookups targeted, avoid reading whole large files (session.rs ~1.4k lines + session/*.rs, xfer.rs ~2.1k, fileman.rs ~2.3k).
- Server rate limits: login retry after 429 >= 60 s; tests against a real server must respect `Limits`.
- Lesson (2026-10-21): never derive the service identity from the installing account. An in-place update run as SYSTEM staged a fresh SYSTEM identity (the portable folder's identity was the user's CurrentUser DPAPI blob) and overwrote the service's: the ID changed. Now: existing service identity kept, unreadable identity = error, never a silent new one (security.md).
- Fixed 2026-12-24: `close_on_lossy_path_reaches_the_peer` was flaky because the Bye backed off like any retransmission (`arq::set_urgent`; 24/24 since).
- `workers_connect_by_id_over_loopback` fails on a PC where `ArchDeskSvc` runs ("timed out waiting for A online"): environment, not code.
- Lesson (2026-12-24): a window must not save an old in-memory copy of a file other threads write: Settings undid a device just allowed or revoked. Use `ClientConfig::edit` / `merge`.
- Lesson (2026-12-24): messages posted while a modal loop runs (list, dialog) were dropped by the busy view: `ui/host.rs` keeps and re-delivers WM_APP messages and WM_CLOSE (`MISSED_TIMER`).
- Fixed 2026-10-22: Settings toggles TRAY, PRESENCE, AUTOSTART and the [calls] ones (ring, do not disturb, join muted, notifier) were drawn but a click did nothing (`settings::click` lists toggle ids explicitly; new toggles must be added there too).
- CI uses `stable` (rust-toolchain.toml), so a new Rust release can fail CI while the local toolchain is older (2026-11-30: Rust 1.100 added clippy `needless_bool`, hit in `unattended.rs`). Check with a side-by-side toolchain: `rustup toolchain install <ver> --profile minimal -c clippy -c rustfmt`, then `cargo +<ver> clippy --workspace --all-targets -- -D warnings`.
- `deny.toml` ignores RUSTSEC-2026-0620 (curve25519-dalek 4.1.3, AVX-512 backend only, nightly-only in 4.x; we build on stable). Remove the ignore when ed25519-dalek / x25519-dalek / snow / spake2 move to curve25519-dalek >= 5.1.0.
- Fixed 2026-12-06: every client IP was 127.0.0.1 in the server log (`device registered ... ip=`), so per-IP / per-subnet registration limits and IP bans treated all users as one address. Cause: the official server shares its host with an xray Reality VPN in front of nginx; Reality forwards non-VPN traffic (our HTTPS) to its `dest` landing without PROXY protocol (`xver 0`), so nginx saw 127.0.0.1 and passed that as X-Real-IP. Fix: `xver 1` on the Reality inbounds whose dest is the landing (in the x-ui database, not in the generated config.json, which x-ui rewrites) + `proxy_protocol` / `set_real_ip_from 127.0.0.1` / `real_ip_header proxy_protocol` on that nginx listener. Check after any proxy change: a fresh registration must log the real address.
