# Architecture overview
Keywords: crates, modules, process model, threads, service, helper, data flow, controller, host, server
Files: Cargo.toml (workspace); apps/archdesk/src/main.rs (`main`, `setup_console`, `attach_console`); apps/archdesk/src/cli.rs (`parse`, `run`, `Command`), apps/archdesk/src/cli/platform.rs (Windows command bodies); crates/*; apps/archdesk-server/src/*
Last verified: 2026-12-11

## Workspace map
- `crates/proto` - `proto/signaling.proto`, `proto/peer.proto` (prost + protox, no protoc); `version.rs` (`PROTO_VERSION`), `device_id.rs` (9 digits + Luhn), `relay.rs` (UDP relay wire), `auth.rs`, `codec.rs`.
- `crates/config` - `config.rs` (`ClientConfig`, every `[section]`), `paths.rs` (portable/APPDATA), `addressbook.rs` (LWW-merge, tombstones), `logging.rs` (rotation).
- `crates/session` - platform-independent session core: `session.rs` (state machine, `start`, `Config`, `CAPS`, `Session` struct + `new`; the `impl Session` methods are split by concern into `session/{send,maintain,handshake,inbound,rate,ctrl,events,timers}.rs`: sending/path choice, path upkeep, Noise/PAKE handshake, inbound packets + `on_net`/`on_inner`, frame gate/CC tick/FPS ladder, `on_ctrl`, `on_event`, timers + `run`/`shutdown`), `crypto.rs` (Noise XX, SPAKE2, replay window), `wire.rs` (packet types, channels), `arq.rs`, `cc.rs`, `ice.rs`, `net.rs` (NAT probe), `video.rs` (fragments), `xfer.rs` (files/chat/clipboard bulk), `audio.rs`.
- `crates/media-win` - Windows media: `win/capture.rs` (DXGI DDA, GDI fallback), `convert.rs` (VideoProcessor BGRA->NV12), `encoder.rs` / `decoder.rs` (Media Foundation), `render.rs` (viewer window, flip swap chain), `live.rs` (`LiveViewer`, `ViewerBackend`), `d3d.rs`, `gpuinfo.rs` (`probe`), `audio.rs` (WASAPI), `bench.rs`; `tile.rs` (zstd tile codec), `view.rs` (coordinate mapping).
- `crates/audio` - Opus (pure Rust), resampler, jitter buffer, worker.
- `crates/signal` - signaling client logic (register + PoW, login, heartbeat, node reports, connect by ID) behind `Transport` / `Hooks` / `LoginIdentity`; used by `apps/archdesk/src/signal.rs` (WinHTTP) and crates/mobile. See android.md.
- `crates/mobile` - Android core (cdylib, UniFFI -> Kotlin), own cargo workspace (excluded from the root one): rustls/tungstenite transport, controller session, Keystore-wrapped identity seam. App: `apps/android` (Gradle, Compose). See android.md.
- `apps/archdesk` - `ArchDesk.exe` (GUI subsystem; also the CLI): UI (`src/ui/*`), session glue (`session_ui.rs` controller, `session_win.rs` host capture/input + viewer), `signal.rs` (WinHTTP transport + hooks for `archdesk-signal`) + `net_win.rs` (WinHTTP WS), `identity.rs` (DPAPI), service (`service_win.rs`, `service_host.rs`, `service_cli.rs`, `helper_win.rs`, `helper_ipc.rs`, `unattended.rs`), features (`clipboard_win.rs`, `fileman.rs`, `chat_win.rs`, `places.rs`, `host_tray.rs`), `graphics.rs`, `crash.rs`, `strings.rs` (EN/RU table).
- `apps/archdesk-server` - axum server: `api.rs` (register, WS), `hub.rs` (presence, routing, resume), `relay.rs` (UDP 8953/8954), `store.rs` (redb), `ratelimit.rs`, `metrics.rs`, `config.rs`; `examples/sigload.rs` (load tool).

## Process model (one exe, role by arguments)
- No args -> main window (`ui::run`; one per ID and session since 2026-12-11: a second launch hands over to the running window and exits, ui-system.md "Windows", `ui/instance.rs`); CLI flags -> console command (attaches to parent console; window / background modes get none: config-cli "Console"). Every mode first calls `keep_mta_alive` (CoIncrementMTAUsage: WinRT factories never dangle).
- `--service` -> `ArchDeskSvc` (LocalSystem, session 0): ID, signaling, transport, PAKE, trust; online before logon.
- `--tray-agent` -> call notifier (1.12) as the logged-on user, started and supervised by the service (`unattended::AgentSup`); tray icon + invitation toasts, companion login with `Hello.ui_role` = agent (own route slot `AGENT_BIT`). See calls.md.
- `--helper --ipc <in>,<out>` -> SYSTEM process in the console session, started by the service only for a session: capture/encode, input, clipboard bridge, loopback audio. No network; anonymous inherited pipes (`helper_ipc.rs`, length-prefixed prost frames); the helper inherits only those two pipe ends (handle list, `inherit.rs`, security.md audit #13).
- While the service runs, the main window logs in as the ID's companion (proto 1.10): the service writes `public\companion.bin` (`identity::companion_refresh`: own Ed25519 + X25519 keys, certificate = service key's signature over `auth::companion_payload(id, pub, expires)`, 30 days, renewed 7 days before expiry, machine-scope DPAPI), the window loads it (`companion_load`) and sends `Hello.companion_pub/expires/sig`, signing the challenge with the companion key. Server: `api::companion_key` checks the certificate against the device's registered key; the connection routes as `id | COMPANION_BIT` (`hub::Route`): outgoing sessions only (host sees the real ID), never a target, no presence change, does not displace the service. Incoming (attended with consent, or unattended) stay with the service. Without a certificate (older service) the window stays offline as before. P4.20 (2026-10-22): companion.bin has an explicit DACL: SYSTEM + Administrators full, the CONSOLE user read only (`service_win::companion_sddl`/`restrict_companion`, re-applied on every status write and session change); a user in another (RDP) session cannot read it. Test `companion_acl_names_only_the_console_user`. Test `companion_connects_out_and_is_never_a_target`, `companion_certificate_is_checked`, `companion_is_signed_by_the_service_and_renewed`.

## Data flow
- Controller <-> server: WSS signaling (`/archdesk/ws`), login by Ed25519 challenge or resume token, `ConnectRequest` -> host gets `IncomingRequest` (+ `RelayInfo`).
- Controller <-> host: one UDP socket per session; packets on P2P pair and/or relay (UDP 8953 or WSS `/archdesk/relay/<token>`), all E2E (Noise). Server relays opaque bytes.
- Host: capture -> NV12 -> H.264 MFT (or tile codec) -> `video.rs` fragments -> pacer -> wire. Controller: reassemble -> MF decoder (D3D11VA or SW) -> flip swap chain.

## Threads (controller)
- UI thread: main window message loop; session window + toolbar run on the viewer thread pump (`session_ui.rs`).
- Session thread (`session::start`) owns the socket, crypto, ARQ, CC; bulk I/O in a separate `xfer` thread; WS relay sender has its own thread (queue <= 64).
- Background: signaling worker (`ui/worker.rs`), GPU probe thread (`graphics::report_if_ready`), audio workers.

## Code layout notes (2026-11-27 refactor, behaviour unchanged)
- Call loop: `call.rs::run` dispatches; per-event handlers on `Live` live in `apps/archdesk/src/call/events.rs` (`joined`, `on_moderated`, `on_share`, `on_cam`, `invite_many`, `on_invite_answer`, `on_udp` -> `ControlFlow::Break` skips the round's stage/timer work, `tick` = per-round timers + publish).
- Modal windows: `ui/dialog.rs::run_modal(hwnd, owner, done)` (disable owner, show, pump, re-enable, destroy) used by `dialog::ask`, `share_picker::pick`, `invite_picker`; `dialog::pump_until` also by `consent.rs`. Dropdown keeps its own loop (keyboard routing).
- Popups: `ui/dropdown.rs::popup_frame` (surface, border, open fade/rise) shared by `DropView` and `barpanel::PanelView`.
