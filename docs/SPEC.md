# ArchDesk - specification (reconstructed)

Status: reconstructed on 2026-11-16 from the code, `docs/kb/*` and the tests, for the
guarded-build review. This file is the source of truth for acceptance: tests check the
SPEC, not the other way round. Every requirement names the test(s) that cover it, or says
**UNCOVERED** (no automated test found; a manual or live check may still exist).
Test names are Rust test functions (`cargo test <name>`).

Product: a self-hosted remote desktop. One portable Windows client `ArchDesk.exe`
(window, CLI, unattended Windows service, helper in the user session) and a Linux
server `archdesk-server` (device registry, signaling, relay, call SFU), optionally plus
relay-only nodes. Expected scale: about 100 users, one operator.

## 1. Roles and data

| Role | Who | Can |
|---|---|---|
| Controller | any registered device | ask a host for a session, send input/files/clipboard/chat if the host allows |
| Host (attended) | the window or `--listen` CLI on a PC | accept/decline, set permissions, revoke per session |
| Host (unattended) | the `ArchDeskSvc` service (SYSTEM) + helper in the console session | admit only pinned trusted devices, policy from `[unattended]` |
| Server operator | root on the server host | config, `--admin-*` commands, metrics on loopback, Telegram alerts |
| Anonymous internet | anyone | `GET/POST /api/v1/register`, `GET /healthz`, `GET /api/v1/version`, open `/ws` and `/relay/<token>`, UDP relay/probe ports |

Data: device identity keys (Ed25519 + X25519, DPAPI-protected `identity.bin`), optional
permanent password (DPAPI), trusted-device keys and pinned host keys, address book,
session streams (screen, audio, input, files, clipboard, chat; end-to-end encrypted),
server database (redb: device ID -> public keys, client version, hardware hint, bans,
allowlist), relay-node shared secrets and the Telegram bot token (server files).

## 2. Functional requirements

### Identity and registration (server)
- **R1** A device registers with its Ed25519 + X25519 public keys, a signature over both
  and a proof of work; the server returns a 9-digit ID (Luhn check digit). Registering the
  same key again returns the same ID (`existing = true`).
  Tests: `register_is_idempotent_and_persistent`, `registration_quota_pow_and_idempotency`,
  `pow_roundtrip`, `luhn_known_vector`, `ids_survive_restart`.
- **R2** Registration with too little PoW, a bad signature or wrong key lengths is refused
  (403/400) and nothing is stored. Tests: `registration_quota_pow_and_idempotency`,
  `rejects_bad_input`.
- **R3** New IDs are capped per IP (IPv6 per /64), per subnet, per hardware hint and
  globally; PoW difficulty rises with recent registrations; refusals return 429 with
  `Retry-After`. Tests: `registration_caps_by_hw_ip_and_subnet`,
  `adaptive_pow_rises_and_relaxes`, `open_registration_abuse_limits_over_http`.
- **R4** `registration = "closed"`: only already registered keys get their ID back; the
  operator adds devices with `--admin-add-device`. Tests: `registration_can_be_closed`,
  `add_device_registers_once_and_audits`.
- **R5** `GET /api/v1/register` (difficulty query) is rate limited per source (IPv6 per
  /64; `limits.register_params_per_ip_per_min`, 429 + `Retry-After`) and per subnet
  (IPv4 /24, IPv6 /48; `limits.register_params_per_net_per_min`, 120; `POST` likewise
  `register_attempts_per_net_per_min`, 120; 0 = off) and creates no
  anti-abuse entries. The anti-abuse table evicts empty entries, old ban history, then
  low-score / device-tracking noise; it never evicts current registration counters or
  active bans. New registrations from unknown keys get 429 only when the table is full of
  those (fail closed). Tests: `register_params_get_is_rate_limited_per_source`,
  `register_requests_are_rate_limited_per_subnet`, `nested_bounds_sources_per_aggregate`,
  `get_does_not_grow_abuse_table`, `get_flood_cannot_evict_capped_subnet`,
  `full_abuse_table_fails_closed_and_keeps_live_state`,
  `auth_failure_flood_does_not_block_registration`, `high_score_key_survives_noise_eviction`,
  `login_flood_with_fresh_hints_does_not_block_registration`. Live check 2026-11-27 (local
  server): same /64 got 30 x 200 then 429 with `Retry-After`; 60 000 GETs from distinct /64s
  left `archdesk_abuse_tracked_keys` at 0.

### Login and signaling (server)
- **R6** Login on `/ws` is an Ed25519 challenge-response bound to the device key; a
  wrong key or a replayed answer cannot log in as another ID. Tests:
  `login_is_bound_to_the_device_key`, `two_clients_full_signaling_flow`.
- **R7** Before the signature is verified, `Hello` changes no server state (headless
  flag, presence). Test: `unauthenticated_hello_cannot_change_headless`.
- **R8** Unauthenticated WebSockets are bounded server-wide (`max_pending_logins`) and per
  IP (`ws_per_ip`, connect rate); excess gets 429. Tests: `pending_logins_are_capped`,
  `connect_rate_limit_and_ws_per_ip_cap`, `connection_cap_is_enforced`.
- **R9** A signaling message larger than 64 KiB (WS frame or message) or an HTTP body larger
  than `max_body_bytes` is refused without a crash. Tests: `oversized_body_is_rejected`,
  `size_limits_enforced`, `malformed_is_error_not_panic`. WS frame cap: **UNCOVERED** by a
  test (verified live in the audit).
- **R10** Only the host of a session can answer it; only its two parties can reject it,
  send candidates or reports for it (other devices get NotFound). Tests:
  `two_clients_full_signaling_flow` (third device's `CandidateUpdate` -> NotFound, second
  `ConnectAnswer` -> NotFound), `pending_requests_cannot_block_a_target`; a third device's
  `ConnectAnswer` / `ConnectReject` / `SessionReport` / `RelayRealloc` for another pair's
  token is **UNCOVERED** by a test (code check in `hub.rs` `handle`; live check in the audit).
- **R11** Connect requests are rate limited per source and per target; unanswered
  requests per target are capped separately from answered sessions; a repeated request
  from the same controller withdraws the older one. Tests:
  `connect_rate_limit_and_ws_per_ip_cap`, `pending_requests_cannot_block_a_target`,
  `pending_request_times_out_and_away_mailbox_queues`.
- **R12** Presence: only devices that chose to be visible are reported; at most 256 looked-up
  IDs per device per minute. Test: `presence_lookups_are_rate_limited`.
- **R13** Resume tokens restore mailbox/sessions only after a fresh signature, never a
  login. Test: `resume_token_and_away_mailbox`.
- **R14** The real client IP is taken from `X-Real-IP` / last `X-Forwarded-For` only when
  the TCP peer is loopback, `trust_proxy_headers = true` AND the request carries
  `X-ArchDesk-Proxy` equal to the secret in `proxy_secret_file` (constant-time compare);
  otherwise the socket peer is used (HTTP API, `/ws`, WS relay). `trust_proxy_headers = true`
  without a readable secret of 32..256 visible ASCII chars is a config error (exit 2 at
  startup and in `--check-config`). Tests: `real_ip_only_from_loopback_proxy`,
  `proxy_headers_need_the_shared_secret_over_http`, `ws_proxy_headers_need_the_shared_secret`,
  `proxy_secret_file_is_required_and_checked`. Live check 2026-11-27 (local server): spoofed
  `X-Real-IP` without / with a wrong secret shared the 127.0.0.1 bucket; with the secret each
  header IP had its own; config without the secret -> exit 2.
- **R15** No browser credentials exist (no cookies, no bearer tokens), so the WebSocket
  endpoints do not check `Origin`; every request is authenticated by key signatures.
  **UNCOVERED** (design statement; verified live in the audit).

### Anti-abuse and alerts (server)
- **R16** Abuse scoring throttles and then temporarily bans a source (hint / IP / subnet);
  bans persist in the database and block new IDs, connect requests, relay re-allocation
  and calls, never logins. Tests: `scoring_bans_the_source_not_the_subnet_and_expires`,
  `banned_owner_gets_no_sessions`, `hw_hint_bans_and_allowlist_persist`,
  `auth_failures_allowlist_and_admin_bans`.
- **R17** All in-memory abuse tables are bounded (oldest evicted). Test:
  `many_devices_per_hint_and_bounded_tables`, `keyed_is_per_key_and_bounded`.
- **R18** Telegram alerts read the bot token only from a separate file, never log or
  export it, mask IDs and IPs in texts, deduplicate and rate limit. Tests:
  `token_is_checked_and_never_printed`, `masking_and_texts_have_no_full_ids`,
  `gate_deduplicates_and_rate_limits`, `curl_config_and_json_are_escaped`,
  `delivers_to_a_local_mock`.
- **R19** Admin commands (`--admin-ban/unban/allow/rebind-id/add-device`) are local CLI
  only, audited in `admin-audit.log` (0600) and refuse unsafe cases. Tests:
  `rebind_refuses_unsafe_cases_and_audits`, `abuse_commands_direct_queued_and_listed`,
  `admin_rebind_gives_an_id_to_another_key`.
- **R20** `/metrics` is served only on a loopback `admin_listen`; a non-loopback value is
  refused. Test: `rejects_unknown_keys_and_public_listen`, `defaults_are_valid_and_loopback`.

### Relay and nodes
- **R21** Relay allocations are capped per device, per owner tier, per subnet and in total
  bandwidth; an allocation has a hard lifetime. Tests: `relay_caps_per_device_lifetime_and_reflection`,
  `caps_sessions_and_bandwidth`, `owner_quotas_share_lifetime_and_idle_input`,
  `relay_refuses_sessions_over_the_cap`.
- **R22** A relay-only node accepts only HMAC tickets for its own node id, signed with a
  known key, not expired; an expired ticket only rebinds an existing allocation.
  Tests: `tickets_are_bound_and_checked`, `relay_node_accepts_only_its_tickets`,
  `tickets_bind_and_rebind`.
- **R23** A side that bound with its bind key (BIND_AUTH) cannot be moved by the
  clear-text token; a replayed BIND_AUTH (counter not growing) is refused. Tests:
  `authenticated_binds_cannot_be_hijacked`, `plain_bind_can_be_switched_off`.
- **R24** The WebSocket relay (`/relay/<token>?side=`) requires proof of the side.
  **UNCOVERED / NOT IMPLEMENTED** (known A13: token only).
- **R25** Relay re-allocation: only the session's current node can be reported, one
  re-allocation per 10 s, a node is marked dead for everybody only after 2 reporters.
  Test: `three_nodes_pick_by_rtt_sum_and_load_and_fail_over`.
- **R26** Probe and unknown-token replies are rate limited per source and never larger
  than the request (no amplification). Tests: `probes_are_rate_limited_per_ip`,
  `bind_attempts_are_limited_per_source`, `bind_limiter_fails_open_under_spoofed_flood`.

### Calls (SFU)
- **R27** A call join with an unknown code counts as a failed attempt (cool-down); hosts can
  lock, kick and hard-mute; at most 4 members. Tests: `wrong_join_codes_cool_down`,
  `host_moderation_is_enforced_by_the_server`, `calls_roster_signals_kick_invite_and_nodes`.
- **R28** SFU fan-out goes only to bound members and counts against the relay budget;
  return-routability of a member address is **UNCOVERED / NOT IMPLEMENTED** (known A7).
  Tests: `fans_out_to_the_other_members_only`, `hard_muted_audio_is_not_forwarded`.

### Session security (client, `crates/session`)
- **R29** Every session uses Noise XX + SPAKE2 bound to the handshake hash; a wrong
  password fails, the server cannot learn it. Tests: `pake_right_and_wrong_password`,
  `wrong_password_and_declined_consent`, `handshake_seal_open_replay_tamper`.
- **R30** Replayed or tampered transport packets are dropped (replay window 1024). Tests:
  `replay_window`, `tampered_packet_headers_are_dropped`, `handshake_seal_open_replay_tamper`.
- **R31** The controller accepts nothing from the host before the host's PAKE confirm;
  a changed pinned host key stops the session before any secret is used. Tests:
  `impersonating_host_without_password_proof_is_refused`,
  `controller_pins_host_key_and_refuses_a_changed_one`.
- **R32** Wrong passwords: 5 failures -> exponential back-off per authenticated peer key,
  20 untrusted attempts per hour per host; parallel attempts are counted. Tests:
  `lockout_follows_the_key_and_counts_parallel_attempts`, `lockout_backoff_suspend_persist_and_clear`.
- **R33** Path changes are accepted only after an authenticated packet or a sealed
  challenge from the new address. Test: `spoofed_source_cannot_take_over_the_path`.
- **R34** Hostile video fragments, oversized frames and malformed peer messages stay
  bounded and never crash. Tests: `hostile_fragments_stay_bounded`, `size_limits_enforced`,
  `malformed_is_error`, `unknown_types_and_fields_are_ignored`, `stray_handshake_packets_do_not_break_setup`.

### Host consent, trust and permissions (client)
- **R35** Attended host: consent dialog only after a correct password, 30 s timeout =
  decline; per-feature permissions allow/ask/deny; view-only blocks input. Tests:
  `wrong_password_and_declined_consent`, `consent_view_only_blocks_remote_input`,
  `permissions_and_path_policy`, `audio_microphone_needs_host_permission_and_toggle`.
- **R36** Trust follows the authenticated key, not the ID; key-only login only for a pinned
  key with `no_password`; an empty-key entry is pinned only after consent. Tests:
  `trust_is_keyed_on_the_authenticated_device_key`, `key_only_login_for_trusted_devices`,
  `trusted_device_skips_consent_and_pins_key`.
- **R37** Unattended service admits only pinned trusted devices, checked before the PAKE;
  others are refused without a dialog. Tests: `unattended_host_needs_pinned_key_and_policy`,
  `policy_and_revoke`.
- **R38** Every host session shows a visible indicator naming the controller (no covert
  mode); the privacy curtain names the controller. Test: `curtain_text_names_the_controller`;
  tray indicator itself: **UNCOVERED** (manual).
- **R39** File manager / transfer: peer paths must be absolute, without `..`, UNC, device
  namespace, DOS device names or trailing dot/space; writes to system folders are refused
  lexically and on the OS-resolved path; relative names are joined only as plain names.
  Tests: `path_rules`, `deny_write_bypasses_are_refused`, `permissions_and_path_policy`,
  `folder_upload_and_download_with_loss_and_conflicts`. NTFS alternate data streams
  (`file:stream`) in absolute paths: **UNCOVERED**.
- **R40** In service sessions all file and clipboard-file operations run as the logged-on
  console user; with no user nothing is written. Tests:
  `service_clipboard_files_use_the_user_identity`, `service_style_roots_folders_home_and_transfer`,
  `service_style_without_user_and_access_denied`.
- **R41** Rich clipboard content (HTML/RTF) is sanitised (no scripts, objects, fields).
  Tests: `html_loses_active_content`, `rtf_keeps_text_and_drops_objects_and_fields`.

### Local secrets and the Windows service (client)
- **R42** `identity.bin` is DPAPI-protected (user or machine scope), never replaced
  silently; install/update keeps an existing service identity. Tests:
  `save_load_and_tamper`, `format_versions_and_machine_scope`, `service_identity_survives_updates`.
- **R43** `%ProgramData%\ArchDesk` is SYSTEM/Administrators only (repaired in place,
  squatted folders moved aside); the service refuses to run otherwise. Tests:
  `data_dir_is_repaired_in_place_and_squatters_move_aside`, `user_created_directory_is_not_trusted`.
- **R44** Service <-> helper IPC uses anonymous inherited pipes (no named pipe); the helper
  never runs in session 0. Tests: `supervisor_never_uses_session_zero_and_follows_console`,
  `round_trips`, `rejects_garbage` (helper_ipc.rs); handle-inheritance scope (only the two
  pipe ends, `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`): `child_inherits_only_the_listed_handle`,
  `list_rejects_bad_handles` (inherit.rs); the real SYSTEM launch is not covered by tests.
- **R45** DLLs load from System32 only. Test: `dlls_load_from_system32_only`.
- **R46** Passwords never appear in logs, `Debug` output or minidumps; `--collect-logs`
  redacts keys, tokens, tickets and passwords. Tests: `cli_passwords_are_redacted`,
  `secret_line_reading`, `minidumps_do_not_carry_memory`, `collected_logs_hide_secrets`,
  `secrets_are_redacted`, `every_occurrence_of_a_key_is_masked`,
  `every_sensitive_value_is_redacted` (every occurrence in a line is masked).
- **R47** Temporary passwords come from the OS RNG; generation aborts if it fails. Tests:
  `temp_passwords_are_random`, `password_alphabet`.
- **R48** Plain `ws://` / `http://` only to loopback (or `ARCHDESK_ALLOW_INSECURE=1`).
  Test: `plain_urls_only_for_loopback`.
- **R49** Updates: nothing is fetched unless `[updates] manifest_url` and `public_key` are
  set; a manifest is offered only if its Ed25519 signature verifies and the URL is https.
  Test: `manifests_are_verified_before_anything_is_offered`.
- **R50** Public defaults contact nothing (empty server URL). Test:
  `public_defaults_contact_nothing`, `installer_fills_only_an_empty_server_url`.
  Official release builds (`ARCHDESK_DEFAULT_SERVER` at build time) use their built-in
  server when the URL is empty; it is never written to the config. Tests:
  `server_url_resolution_rule`, `built_in_server_is_never_written_to_the_config`,
  `empty_server_field_saves_empty`.

### Protocol evolution
- **R51** Protocol changes are additive; unknown messages and fields are ignored; peers
  with a different major version are refused with an update hint. Tests:
  `unknown_types_and_fields_are_ignored`, `peer_different_major_is_rejected_with_update_hint`,
  `server_supports_n_and_n_minus_1`.

## 3. Acceptance scenarios (input -> expected result)

Positive
- A1 Two registered clients on a local server: controller connects to host with the right
  password -> host consents -> session active, frames flow (`two_clients_full_signaling_flow`,
  session tests, live CLI run).
- A2 Trusted device with `no_password` connects to the unattended service -> no dialog,
  indicator shown (`key_only_login_for_trusted_devices`, manual on a test PC).

Negative
- N1 Wrong password -> `SessionRejected`, no consent dialog; the 6th wrong attempt from the
  same key waits (back-off) (`wrong_password_and_declined_consent`, `lockout_*`).
- N2 Untrusted key against the unattended service -> refused before PAKE, no dialog
  (`unattended_host_needs_pinned_key_and_policy`).
- N3 Host key changed for a pinned ID -> session stopped, warning dialog
  (`controller_pins_host_key_and_refuses_a_changed_one`).
- N4 Replayed handshake / transport packet -> dropped (`handshake_seal_open_replay_tamper`, `replay_window`).
- N5 Forged relay ticket (wrong MAC / wrong node / unknown key id) -> no allocation
  (`tickets_are_bound_and_checked`, `relay_node_accepts_only_its_tickets`).
- N6 Expired ticket for a token that has no allocation -> refused (`tickets_bind_and_rebind`).
- N7 Replayed BIND_AUTH -> refused; clear-text token cannot move an authenticated side
  (`authenticated_binds_cannot_be_hijacked`).
- N8 Signaling message > 64 KiB or HTTP body > 64 KiB -> rejected, server alive
  (`oversized_body_is_rejected`, live WS check).
- N9 Registration flood from one IP / subnet / hint -> 429 with `Retry-After`, PoW rises,
  repeated refusals ban the source (`open_registration_abuse_limits_over_http`).
- N10 Device B sends `ConnectAnswer` / `CandidateUpdate` / `ConnectReject` with A's session
  token -> `NotFound`, A's session unchanged (`CandidateUpdate`: `two_clients_full_signaling_flow`;
  the other messages: UNCOVERED by a test).
- N11 Unsigned `Hello` with a victim's ID -> no state change (`unauthenticated_hello_cannot_change_headless`).
- N12 `X-Forwarded-For` from a non-loopback peer -> ignored (`real_ip_only_from_loopback_proxy`).
- N13 Peer path `C:\Windows\System32\x.dll`, `\\?\C:\...`, `C:\a\..\b`, `aux.txt`,
  `C:\PROGRA~1\x` -> refused (`path_rules`, `deny_write_bypasses_are_refused`).
- N14 Unsigned or http update manifest -> not offered (`manifests_are_verified_before_anything_is_offered`).
- N15 Wrong call join codes -> cool-down, owner scored (`wrong_join_codes_cool_down`).
- N16 Server start with a non-loopback `admin_listen` or public `listen` without
  `allow_non_loopback` -> refuses to start (`rejects_unknown_keys_and_public_listen`).

## 4. Threat model (short)

Assets: device identity private keys (who can log in as a device ID), permanent passwords
and trusted-device lists (who can control a PC without a human), live session content
(screen, keyboard, files, clipboard, audio), the server registry (ID -> key mapping),
relay-node secrets (minting relay tickets), the Telegram bot token, server availability
and relay bandwidth.

Entry points: public HTTPS/WSS behind nginx (`/archdesk/ws`, `/archdesk/api/v1/register`,
`/archdesk/relay/<token>`), UDP relay + probe ports on the primary and relay-only nodes,
peer-to-peer UDP to every client (session handshake), the local Windows surface of the
unattended service (data dir ACLs, helper process in the user session, service command
line), files on disk (`ArchDesk.toml`, `identity.bin`, logs), the operator's server
(config, database dir, admin CLI, `/metrics` on loopback), CI and the public repository.

What a leak / failure means:
- Identity key + permanent password or trust entry of an unattended host -> full remote
  control of that PC as SYSTEM-backed session (highest impact).
- Server compromise -> the attacker can route sessions and see metadata (who connects to
  whom, IPs), refuse service, and register keys, but cannot read E2E content or learn
  passwords (SPAKE2); controllers that pinned host keys detect a key swap.
- Relay-node secret leak -> free relay bandwidth for anyone (abuse, cost), no content access.
- Telegram token leak -> spam / fake alerts to the operator.
- Abuse without a leak: open registration + relay = free proxy bandwidth, call SFU
  amplification, ID enumeration; contained by caps, PoW, bans (R3, R16, R21, R26-R28).
