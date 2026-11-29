# ArchDesk security review (2026-10-17)

> Status 2026-10-17: H1-H3, M1-M6 and L1-L12 addressed (L3, L7 accepted with justification); see docs/kb/security.md.

Scope: defensive, read-only review of the code paths named below (no build, no network).
Marks: **CONFIRMED** = code path traced; **SUSPECTED** = plausible, not fully traced.
Threat model used: the docs claim E2E security against the signaling/relay server
("server cannot learn or brute-force the password"), so a malicious/compromised server is in scope.

## Summary

| # | Sev | Status | Finding |
|---|-----|--------|---------|
| H1 | High | CONFIRMED | Controller goes Active without verifying the host's PAKE confirmation |
| H2 | High | CONFIRMED | Key-only login: the controller does not authenticate the host at all |
| H3 | High | CONFIRMED | `%ProgramData%\ArchDesk` squatting: a standard user can own the service data dir |
| M1 | Med | CONFIRMED | Path migration without path validation (any source of one decryptable packet wins) |
| M2 | Med | CONFIRMED | Remote panic (= abort) from a clipboard chunk offset overflow |
| M3 | Med | CONFIRMED | Video reassembly memory exhaustion (65535 fragment slots per frame id, unbounded ids) |
| M4 | Med | CONFIRMED | Trust/lockout keyed by the server-asserted peer ID (TOFU auto-accept, lockout bypass) |
| M5 | Med | SUSPECTED | SYSTEM processes load DLLs by bare name (`vulkan-1.dll`, `d3d12.dll`, ...) |
| M6 | Med | CONFIRMED/SUSP | SYSTEM service writes clipboard files into the user's Temp (junction following) |
| L1-L12 | Low | mixed | see below |

Verified OK (no finding): replay window logic (`crypto.rs:100-133`), per-direction keys and
explicit nonce (snow stateless transport), RNG (`getrandom` everywhere, server panics if OS RNG fails),
`ct_eq` constant-time MAC compare, SPAKE2 identity bound to the Noise handshake hash, host verifies
the controller's confirm before revealing its own (no offline oracle), relay token != session token,
real-IP trust only from loopback with nginx overwriting both headers (`install_server.sh:73-74`),
`admin_listen` loopback enforced in `config.rs:218-228`, probe/bind replies never larger than the
request, service<->helper IPC uses inherited anonymous pipes (no named pipe to squat),
IPC length capped (`helper_ipc.rs:415-417`), helper command line quoted, peer uploads only when
`self.host && PURPOSE_FILE` (`xfer.rs:1370`), `safe_join` rejects `..`, `:`, NUL, trailing dot/space.

---

## H1. SessionAccepted accepted without host key confirmation - CONFIRMED
- `crates/session/src/session.rs:2084-2091` controller computes its `Confirm` and stores it in
  `self.confirm` as soon as it gets the host's `PakeMsg`.
- `session.rs:2092-2102` the host's `PakeConfirm` is only checked *if it arrives*; failure ends the
  session, but nothing records success.
- `session.rs:2107-2111` `SessionAccepted` only checks `self.confirm.is_none()`, which is already
  `Some` after the controller's own step.
- Attack: the signaling server (it issues the session token = Noise prologue and brokers the relay)
  answers the controller's Noise XX itself (XX has no pre-known responder key), sends any `PakeMsg`,
  never sends `PakeConfirm`, sends `SessionAccepted`. The controller enters `Phase::Active`, shows a
  fake desktop, and streams keyboard input (typed credentials), clipboard and file uploads to the
  attacker. Breaks the documented "server cannot impersonate" property; no password needed.
- Fix: add `host_confirmed: bool`, set only in the `PakeConfirm` handler on `ct_eq` success; require
  it in `SessionAccepted`, `ConsentPending` and every Active-phase handler (and before
  `start_files()/audio.start()`). Drop any control message other than `PakeMsg/PakeConfirm/
  SessionRejected` while `!host_confirmed`. Add a regression test with a host that skips the confirm.

## H2. Key-only mode has no host authentication - CONFIRMED
- `session.rs:261` `KEY_ONLY_SECRET` is a public constant; `session.rs:1499-1505` an empty password
  makes the controller run PAKE with it. The controller never checks `tunnel.remote_static` against
  anything (grep: `remote_static` is only used on the host side, `session.rs:1943,2049,2429`).
- Attack: even after H1 is fixed, any party that terminates the Noise handshake (malicious server,
  or whoever the server routes the ID to) knows the PAKE secret, produces a valid host confirm and
  impersonates the host for every key-only login (same impact as H1).
- Fix: pin the host's Noise static key on the controller (address book / trusted-host entry, learned
  on the first password-authenticated session) and require `ct_eq(pinned_host_key, remote_static)`
  before sending anything in key-only mode; refuse key-only if no host key is pinned. Better: replace
  the fixed secret with a per-pair secret derived at pairing time (e.g. HKDF of the password-PAKE key,
  stored DPAPI-protected on both sides), so key-only also gives mutual authentication.

## H3. ProgramData directory squatting -> control of the SYSTEM service - CONFIRMED
- `apps/archdesk/src/service_win.rs:187-196` `prepare_data_dir` does `create_dir_all` (succeeds on
  an existing dir) then `SetFileSecurityW(DACL|PROTECTED_DACL)` (`:158-183`). Owner is never changed,
  existing children are not re-ACLed (SetFileSecurityW does not propagate), reparse points not checked.
- Attack: by default `BUILTIN\Users` may create folders in `C:\ProgramData`. A standard user creates
  `C:\ProgramData\ArchDesk` (and `public`) before the admin enables unattended access. After install
  the user is still the owner, so has implicit WRITE_DAC: re-grants itself full control, then edits
  `ArchDesk.toml` (adds a `[[security.trusted]]` with their own key + `no_password`, `allow_sas`),
  replaces/reads `identity.bin` and the permanent password (machine-scope DPAPI is decryptable by
  any local user, so the ACL is the only protection), or truncates `lockout.txt`/`audit.log`.
  Result: unattended SYSTEM-level remote control and service identity theft by a standard user.
- Fix: in the elevated installer, if the dir exists and its owner is not SYSTEM/Administrators, or
  it is a reparse point, rename it aside (or delete) and recreate. Set owner explicitly
  (`SetNamedSecurityInfoW(..., OWNER_SECURITY_INFORMATION | DACL | PROTECTED_DACL)` with owner
  `BA`/`SY`) and use `SetNamedSecurityInfoW`/`TreeSetNamedSecurityInfoW` so children inherit.
  Service should verify the owner/DACL of the config at start and refuse to run if weak.

## M1. Path migration without validation - CONFIRMED
- `session.rs:1653-1658,1683-1688` any DATA packet that decrypts calls `mark()`, which for a direct
  socket calls `agent.on_verified(sock, from)`; `ice.rs:397-411` adds an unknown `from` as a
  peer-reflexive pair in state `Succeeded`. KB says path changes need a sealed `CH_PATH`
  challenge; the code does not require it. `session.rs:1673-1675` also sets `self.direct` from an
  (unreplay-protected) `CHECK_ACK`.
- Attack: an on-path attacker or the relay operator forwards a copy of a not-yet-delivered DATA packet
  to the host's direct socket from a spoofed source (first copy wins the replay window). The pair
  becomes the best alive path (prflx > relay), so the host sends its video stream (Mbit/s) to that
  address: blackhole DoS or traffic reflection at a third-party victim.
- Fix: QUIC-style validation: data from a new address is processed but the pair becomes
  `Succeeded` only after a fresh random `CH_PATH` challenge sent *to that address* is echoed
  inside the tunnel; limit bytes sent to an unvalidated address to 3x bytes received from it.
  Add a timestamp/nonce freshness check to CHECK_ACK (track outstanding nonces).

## M2. Remote panic: clipboard chunk offset overflow - CONFIRMED
- `crates/session/src/xfer.rs:1512-1517`: `let end = c.offset as usize + c.data.len();` wraps in
  release for `offset` near `u64::MAX`; `end <= max_bytes` passes; `inn.mem[c.offset as usize..end]`
  panics (start > end). `Cargo.toml:62` `panic = "abort"` -> the whole process (or the service host)
  dies.
- Attack: a malicious peer (or the fake host of H1/H2) answers a `ClipRequest` with a crafted
  `FileChunk`; triggered when the victim pastes.
- Fix: `let Some(end) = c.offset.checked_add(c.data.len() as u64).filter(|e| *e <= inn.total.min(max))
  else { drop/abort transfer };`. Same review for `xfer.rs:1518-1522` (disk writes: also reject
  `offset + len > declared size`, which today lets a peer extend files arbitrarily / fill the disk).
  Consider `overflow-checks = true` in release for `archdesk-session` (cheap here) and a
  `catch_unwind` boundary is not possible with abort, so all network parsing must be checked.

## M3. Video reassembly memory DoS - CONFIRMED
- `crates/session/src/video.rs:111-129`: `cnt` is a peer-chosen u16; each new frame id allocates
  `vec![None; cnt]` (~1.5 MB for 65535) and stores fragments; `partial` has no entry/byte cap
  (only a 500 ms TTL, `release`).
- Attack: a malicious host (or H1 fake host) sends one fragment per distinct id with `cnt=65535`;
  at ~1000 pkt/s that is ~1.5 GB/s of allocation -> OOM/abort of the controller.
- Fix: cap `cnt` to `max_frame_bytes / FRAG` (e.g. 8 MB / 1136 = ~7400), cap `partial.len()`
  (e.g. 64) and total buffered bytes; drop ids far ahead of `last`.

## M4. Trust and lockouts keyed by the server-asserted peer ID - CONFIRMED
- `session.rs:1946-1953` empty pinned key (`--trust add <ID>` without key) => `trusted, pin_needed`;
  `session.rs:2044-2061` on a correct password the host pins *whatever key connected* and
  auto-accepts **without the consent dialog**. `cfg.peer_id` is whatever the server put in
  `IncomingRequest`; it is not bound to the Noise key.
- Attack: a malicious server labels the attacker's connection with the trusted ID; with the
  (displayed) session password or the permanent password it bypasses consent and permanently pins
  the attacker's key (later key-only if `no_password` was set). The legit device then hits the
  "different key" path.
- Lockout: `session.rs:507-526` is per peer ID, in memory. A guesser rotates IDs (registration =
  20-bit PoW, 5/h per IP or per /64, `Limits`) and opens up to 4 pending sessions in parallel: the
  check is at `PakeMsg` (`:1932`), the count at `PakeConfirm` (`:2024`), so parallel attempts race
  past the 5-failure limit. 40-bit session passwords keep this Low in practice, but permanent
  passwords may be weak (only length >= 10 enforced, `cli.rs:750`, and case is folded,
  `crypto.rs:182-184`).
- Fix: never auto-accept/pin on TOFU without the consent dialog (show "pin new key for <ID>?");
  add a host-global failure budget (e.g. 20/h across all IDs, then require consent/notify) and count
  the attempt at `PakeMsg` (increment, then clear on success). Optionally bind device IDs to
  the Noise key: have the server sign `(id, noise_pub)` at registration, or include the Ed25519
  identity signature over the Noise static key in `PeerHello`.

## M5. DLL search order in SYSTEM processes - SUSPECTED
- `crates/media-win/src/win/gpuinfo.rs:110,190` `LoadLibraryW("d3d12.dll")`, `LoadLibraryW("vulkan-1.dll")`;
  `service_win.rs:300` `sas.dll`; `ui/host.rs:136` `uxtheme.dll`. No `SetDefaultDllDirectories`
  found (only `win/mod.rs:106` uses `LOAD_LIBRARY_SEARCH_SYSTEM32`).
- Attack: `vulkan-1.dll` is not a KnownDLL and is absent on many machines/VMs; the search then falls
  through to `%PATH%`. Any user-writable directory in the system PATH => code execution as SYSTEM
  if `graphics::probe` (`apps/archdesk/src/graphics.rs:255`) runs in the service/helper (not traced).
  For the portable exe in `Downloads`, the app-dir lookup also enables classic DLL planting.
- Fix: call `SetDefaultDllDirectories(LOAD_LIBRARY_SEARCH_SYSTEM32)` first thing in `main`, use
  `LoadLibraryExW(..., LOAD_LIBRARY_SEARCH_SYSTEM32)` everywhere; link with
  `/DEPENDENTLOADFLAG:0x800` so delay/implicit imports also use System32.

## M6. SYSTEM writes clipboard files into a user-controlled folder - CONFIRMED path, SUSPECTED impact
- `apps/archdesk/src/service_host.rs:806-811` temp = `<console user>\AppData\Local\Temp\ArchDesk\clip-<seq>-<ms>`;
  `xfer.rs:864` `create_dir_all`, `xfer.rs:1433-1436` clipboard purpose forces `Overwrite`,
  `xfer.rs:1460-1472` opens `<fin>.part` (create, no truncate) as SYSTEM, then renames to `fin`.
- Attack: the standard user replaces `...\Temp\ArchDesk` with a junction (or an object-manager
  symlink for the `clip-*` dir) pointing to e.g. `C:\Windows\System32`; SYSTEM then creates dirs and
  files there with names/content from the controller's clipboard. Arbitrary-location write as
  SYSTEM (content controlled by the remote side; directory creation/overwrite by the local user).
- Fix: write clipboard files under `%ProgramData%\ArchDesk\clip` (SYSTEM-only) and grant the user
  read access per file, or impersonate the user token (`WTSQueryUserToken` + `ImpersonateLoggedOnUser`)
  for all user-session file I/O; open with `FILE_FLAG_OPEN_REPARSE_POINT` and reject reparse points.
- Related (SUSPECTED): user clipboard file lists (`CF_HDROP` read by the SYSTEM helper,
  `helper_ipc.rs:126-142`) are read by the service as SYSTEM (`xfer.rs:976` `clip_local`) without
  impersonation, so a standard user can push SYSTEM-only files (e.g. `%ProgramData%\ArchDesk\identity.bin`)
  to the controller. Same fix: impersonate the session user for reads.

## Low
- **L1 deny_write is a string prefix check** - CONFIRMED. `xfer.rs:111-121,168-174`; bypass with
  8.3 names (`C:\PROGRA~1\`), trailing dots (`C:\Windows.\System32`), junctions,
  `\\localhost\C$\Windows`, other volume mounts. Fix: open the target dir and compare
  `GetFinalPathNameByHandleW` results; reject UNC; reject DOS device names (`CON`, `NUL`, `COM1`,
  `AUX.txt`, ...) in `safe_join` (`xfer.rs:180-200`).
- **L2 Unauthenticated HS packets kill setup** - CONFIRMED. `session.rs:1452,1466,1480` `hs.read(msg)?`
  propagates errors (and `hs.take()` already consumed the state); first msg1 wins. Needs the 4-byte
  conn_id (visible in every packet). Fix: ignore bad HS messages, keep state, only accept HS from the
  path the first valid msg came from.
- **L3 Header not authenticated** - CONFIRMED. `crypto.rs:152,170` AEAD has no associated data;
  `[type][conn_id][pn]` can be rewritten (pn is implicitly bound as nonce, conn_id/type are not).
  Fix: use snow's AD-capable API or prepend the header to the plaintext and verify.
- **L4 Relay UDP bind hijack** - CONFIRMED. `relay.rs:184-208` + `proto/src/relay.rs:109-121`: the
  16-byte relay token is sent in clear in every BIND; anyone who sees it can rebind a side to any
  (spoofed) address, redirecting up to `session_mbps` of relay traffic. The WSS relay token is in the
  URL path (`hub.rs:560`) => nginx access logs. Fix: bind = token + HMAC(relay_key_side, nonce) with
  a per-side key given only to that side over signaling; strip/redact the path in nginx logs.
- **L5 Presence enumeration** - CONFIRMED. `hub.rs:43,356-375`: 64 IDs/query at 20 msg/s, any ID,
  up to 64 WS per IP => ~80k IDs/s per IP over a 10^8 space; gives a target list for M4 guessing.
  Fix: restrict to IDs in the caller's address book (send a hash list) or rate-limit presence
  separately (e.g. 256 IDs/min).
- **L6 temp password on RNG failure** - CONFIRMED. `apps/archdesk/src/strings.rs:571-572` ignores `getrandom`
  errors -> `"aaaaaaaa"`. Fix: propagate the error / abort.
- **L7 Permanent password at rest** - CONFIRMED by design. DPAPI is reversible; machine scope
  (`identity.rs:124-151`) is decryptable by any local user, so only the ACL protects it (see H3);
  the constant DPAPI entropy adds nothing. Case folding (`crypto.rs:183`) cuts entropy. Consider an
  augmented PAKE (host stores a verifier, e.g. SPAKE2+/OPAQUE) so a stolen config does not reveal
  the password; at least zeroize password strings after use.
- **L8 Secrets on command lines** - CONFIRMED. `--set-password <pw>` (`cli.rs:749`) is visible to
  all local users (process list/WMI) and shell history; `--listen` prints the session password
  (`cli.rs:903`). Fix: read from stdin/console without echo.
- **L9 Elevated paths from environment** - SUSPECTED. `service_win.rs:72-93` takes `%ProgramFiles%`
  / `%ProgramData%` from the environment of the elevated process; `stage` is a user-writable dir read
  by the elevated process (`service_cli.rs:107-114`), i.e. TOCTOU between UAC approval and read.
  Fix: `SHGetKnownFolderPath`; copy the stage into a SYSTEM-only temp before validating, show the
  trusted-device list in the elevated confirmation.
- **L10 Resume path** - CONFIRMED. `api.rs:422`, `hub.rs:227-238,272`: a resume token logs in without
  a signature and has no expiry while the device is online; the client never uses it
  (`signal.rs:216`). Dead attack surface: remove it or bind it to a fresh Ed25519 signature.
- **L11 Minidumps** - `crash.rs:278-290` `MiniDumpNormal|WithThreadInfo` includes thread stacks,
  which can hold session keys, PAKE secrets or password copies. Keep dumps in ACLed dirs (service:
  ProgramData, OK), never upload automatically, zeroize secrets (`zeroize` crate) and keep them off
  the stack where practical; document that dumps are sensitive.
- **L12 Plain `ws://` accepted** for any host (`net_win.rs:120`). Allow only for loopback, or
  require an explicit `--insecure` flag; the E2E layer does not protect signaling metadata.

## unsafe review (about 600 `unsafe` sites, almost all Win32/COM FFI)
Per-file counts: ui/host.rs 70, service_win.rs 48, capture.rs 30, render.rs 28, encoder.rs 24,
gfx.rs 23, crash.rs 19, audio.rs 17, net_win.rs 17, others < 16. A per-site list does not fit the
budget; the sites that touch memory directly were checked:
- `decoder.rs:255-272` Lock2D/Lock copy of `w*h*3/2` with MF pitch: sound if the MFT output
  type matches `self.width/height` (set from the MF output type, `decoder.rs:145`, not from the
  network). OK, but add `pitch >= w` and buffer-length checks (`GetContiguousLength`).
- `convert.rs:108-117`, `capture.rs:663`, `gfx.rs:427`, `live.rs:574`: rows from mapped textures/DIBs
  of the size we created. OK.
- `media-win/win/audio.rs:95,326,409` WASAPI buffers sized by the API. OK.
- `clipboard_win.rs:107,119` `GlobalLock` + `GlobalSize`: OK; this runs as SYSTEM on user-supplied
  clipboard data, so keep the length from `GlobalSize`, never from the content.
- `identity.rs:173` DPAPI output copied then `LocalFree`. OK.
- `transmute` of `GetProcAddress` (`service_win.rs:305`, `ui/host.rs:141,145`, `gpuinfo.rs:112-247`):
  OK if signatures match; uxtheme ordinals are undocumented and can change (UB risk on new builds).
- `unsafe impl Send` (`net_win.rs:28-29`, `service_win.rs:727`, `win/audio.rs:269`, `win/mod.rs:143`):
  SUSPECTED OK; requires that WinHTTP handles/COM objects are only used from one thread at a time or
  are free-threaded (WASAPI capture client in an STA would be unsound across threads).
Network-reachable panics found: M2 (confirmed). Others checked OK: `wire.rs` parsers use `get`/
length checks, `video.rs:105-120` bounds, `audio.rs:161`.

## Supply chain
- Locked: snow 0.9.6 (RUSTSEC-2024-0011 fixed in 0.9.5), curve25519-dalek 4.1.3 (RUSTSEC-2024-0344
  fixed), spake2 0.4.0 (RustCrypto PAKEs, never independently audited), ed25519-dalek 2.2.0,
  x25519-dalek 2.0.1, chacha20poly1305 0.10.1, tokio 1.53.2, hyper 1.12, axum 0.8.9,
  tungstenite 0.29, prost 0.14.4, redb 2.6.4, zstd 0.13.3. No TLS crate: the client uses WinHTTP
  (Schannel, OS certificate validation); server TLS is nginx.
- `deny.toml`: licenses/bans/sources fine (`unknown-git = deny`, wildcards denied, openssl banned).
  `[advisories]` sets only `yanked = "deny"`; add explicit `unmaintained = "all"`, `unsound = "all"`,
  and run `cargo deny check advisories` + `cargo audit` in CI (`.github/`) on every PR, not only
  release; `multiple-versions = "warn"` is fine.
- Build: `panic = "abort"` turns every reachable panic into remote DoS (see M2); consider
  `overflow-checks = true` for `archdesk-session`/`archdesk-proto`. Static CRT is fine; enable
  `/guard:cf` and `/CETCOMPAT` link flags for the Windows exe; signing via `tools/sign.ps1`
  (not reviewed).

## Suggested order of fixes
1. H1 + H2 (one change in `session.rs` controller state machine + host-key pinning) with tests.
2. H3 + M6 + M5 (installer ownership/ACL, user-token impersonation, DLL search flags).
3. M2 + M3 (bounds), then M1 (path validation), M4 (consent on TOFU, global failure budget).
4. Lows as hardening.
