# Self-hosting the ArchDesk server

An ArchDesk server issues device IDs, routes connection requests (signaling)
and relays traffic when no direct path works. It never sees screen, input,
files or passwords (end-to-end encrypted). Official release builds use the
official server while the server field is empty; a client built from source
has **no built-in server** and stays offline until you set one. Either way,
an address you enter points the client at your own server.

Placeholders below: `desk.example.org` = your domain, `203.0.113.10` = your
server's public IP, `198.51.100.20` = an optional second relay node.

## 1. Requirements
- Linux x86_64 (static musl binary, no runtime), systemd, nginx with a TLS
  certificate for `desk.example.org`.
- Inbound TCP 443 (nginx), inbound UDP 8953 (relay) and 8954 (NAT probe).
- About 50 MB RAM idle; relay bandwidth as configured (`[relay] total_mbps`).

## 2. Build
On Windows (see `docs/kb/build-test-deploy.md`) or Linux:
```
rustup target add x86_64-unknown-linux-musl
cargo build --release -p archdesk-server --target x86_64-unknown-linux-musl
```

## 3. Install
Upload into a **private** directory, never `/tmp` (on a shared host another
local user could pre-create or swap files there before root runs them):
```
ssh root@desk.example.org 'umask 077; mkdir -p ~/archdesk-upload && chmod 0700 ~/archdesk-upload'
scp target/x86_64-unknown-linux-musl/release/archdesk-server \
    deploy/archdesk-server.toml.example deploy/install_server.sh \
    root@desk.example.org:archdesk-upload/
sha256sum target/x86_64-unknown-linux-musl/release/archdesk-server   # on the build machine
ssh root@desk.example.org bash archdesk-upload/install_server.sh --sha256 <the hex digest>
```
- Default upload directory: `~/archdesk-upload` of root, or of the calling
  user when run via `sudo` (then the files may belong to that user);
  `--upload-dir DIR` or `ARCHDESK_UPLOAD_DIR` override it. The script refuses
  to run if the directory, any parent of it or any input file is not owned by
  root (or the sudo caller), is group/world-writable or is a symlink, so
  anything under `/tmp` is rejected.
- Hash: the binary is copied to a root-owned staging file and that copy is
  checked against `--sha256 <hex>`, else `ARCHDESK_SERVER_SHA256`, else
  `archdesk-server.sha256` next to the binary (`sha256sum` format; the CI
  artifact `linux-server` ships one: upload it together with the binary).
  Without an expected hash the script stops; `--no-verify-hash` skips the
  check with a warning (not recommended).
- `--check-only` verifies the upload and runs the new binary's
  `--check-config` on the live config without installing anything.

The script creates the `archdesk` user, `/opt/archdesk`, `/etc/archdesk`
(config mode 0640), `/var/lib/archdesk`, a hardened systemd unit and the nginx
snippet `/etc/nginx/snippets/archdesk.conf`. Add `include
/etc/nginx/snippets/archdesk.conf;` to the TLS `server { }` block of your
vhost (or set `ARCHDESK_NGINX_ANCHOR=<an include file already in nginx.conf>`
and the script inserts it next to that include), then `nginx -t && systemctl
reload nginx`. Optional: `deploy/install_server_extras.sh` (daily DB backup,
health check, journald limits).

nginx proves itself to the server with a shared secret: the script creates
`/etc/archdesk/proxy.secret` once (64 hex chars, 0640 root:archdesk; never
printed), sets `proxy_secret_file` in the config and writes the snippet with
`proxy_set_header X-ArchDesk-Proxy <secret>;` in every proxying `location`
(the snippet is therefore 0600 root:root). Only requests from loopback that
carry this header may set the client IP (`X-Real-IP` / `X-Forwarded-For`);
any other local process is counted as 127.0.0.1. With
`trust_proxy_headers = true` and no usable secret file the server refuses to
start (`--check-config` says what is missing).

### Upgrading a server installed before the proxy secret
The new server refuses to start (exit 2, also in `--check-config`) with
`trust_proxy_headers = true` and no `proxy_secret_file`; the old server
rejects the unknown key `proxy_secret_file` but ignores the extra nginx
header. So, with the new files uploaded as above:
1. Back up the pair: `cp -a /opt/archdesk/archdesk-server /opt/archdesk/archdesk-server.prev`
   and `cp -a /etc/archdesk/archdesk-server.toml /etc/archdesk/archdesk-server.toml.prev`.
2. `bash ~/archdesk-upload/install_server.sh --prepare-secret`: creates
   `/etc/archdesk/proxy.secret` once (never printed) and adds
   `proxy_secret_file` at the top of the config. Do not restart the old
   server from here on (it would reject the new key).
3. `bash ~/archdesk-upload/install_server.sh --check-only --sha256 <hex>`:
   hash + the NEW binary's `--check-config` on the live config. If it fails,
   restore the config from `.prev` and stop.
4. `bash ~/archdesk-upload/install_server.sh --sha256 <hex>`: swaps the
   binary, writes the nginx snippet with `X-ArchDesk-Proxy`, runs `nginx -t`
   and reloads nginx, and only then restarts the server (a failing `nginx -t`
   stops before the restart).

Running only step 4 also works (it does 2 and 3 itself and removes the key it
added if the check fails); steps 1-3 are what `tools/deploy-all.ps1` does.
Rollback: put back BOTH `.prev` files (binary and config), restart. The nginx
snippet and the secret can stay: the old server ignores the header.

## 4. Configure (`/etc/archdesk/archdesk-server.toml`)
- `[relay] public_addr = "203.0.113.10:8953"` if your domain does not resolve
  to the relay's address.
- **Registration `open` (default) is protected by `[abuse]`** (protocol 1.16):
  caps per hardware hint / IP / IPv4 /24 / IPv6 /64+/48 (hourly and daily),
  adaptive proof of work, per-owner relay and call quotas by reputation tier
  (`new` / `normal` / `trusted`: device age and clean history), graduated
  scoring and temporary bans persisted in the database. Clients send a salted
  SHA-256 of the Windows MachineGuid ("hardware hint"; never a MAC or serial;
  salted with the server host, so servers cannot correlate). It is a **soft,
  spoofable signal**: a client can send any value, so it only groups honest
  repeat registrations and lets you ban one machine; IP and subnet caps do
  the real work. Clients without a hint (older versions) are "unverified":
  half the per-IP caps, +1 PoW bit, tiers take 3x as long. Subnet scores are
  divided by `net_score_divisor`, so one bad actor behind CGNAT does not ban
  the whole /24. Every key with its default: `docs/kb/config-cli.md`.
- Registration requests (`GET` and `POST /api/v1/register`) are rate limited
  per address (IPv6: per /64) and per subnet (IPv4 /24, IPv6 /48):
  `[limits] register_params_per_net_per_min = 120` and
  `register_attempts_per_net_per_min = 120` (0 = no subnet limit). Existing
  configs need no change. Raise them if many new devices register at once from
  one network (a large office or shared NAT); already registered devices do
  not use these requests at all. Note: an older server binary does not know
  these keys, so remove them from the config before rolling back to one.
- Abuse admin (works while the server runs: the command is queued next to
  the database and applied within ~5 s; with the server stopped it goes to
  the database directly; audited in `admin-audit.log`):
  ```
  archdesk-server --config <cfg> --admin-abuse-list
  archdesk-server --config <cfg> --admin-ban ip:203.0.113.7 --ttl-secs 86400 --reason spam
  archdesk-server --config <cfg> --admin-ban net:203.0.113.0/24 --ttl-secs 0   # 0 = permanent
  archdesk-server --config <cfg> --admin-unban hw:<64 hex>
  archdesk-server --config <cfg> --admin-allow net:198.51.100.0/24 --reason office
  archdesk-server --config <cfg> --admin-unallow net:198.51.100.0/24
  ```
  A ban blocks new registrations, connect requests, relay allocations and
  call create/join of that owner / IP / subnet (logins and existing IDs keep
  working). The allowlist is never scored or capped.
- **Fully private server: `registration = "closed"`.** With `closed`, add
  each device (server stopped):
  ```
  ArchDesk.exe --show-identity            # on the PC: identity key + static key
  systemctl stop archdesk-server
  archdesk-server --config /etc/archdesk/archdesk-server.toml \
      --admin-add-device --to-key <identity key hex> --to-x25519 <static key hex>
  systemctl start archdesk-server
  ```
- Relay abuse caps: `[relay] max_sessions`, `total_mbps`, `session_mbps`,
  `max_sessions_per_device`, `max_session_secs`. Every key and default:
  `docs/kb/config-cli.md`, `docs/kb/transport-network.md`.
- Recommended nginx hardening in the `http { }` block: `limit_conn_zone
  $binary_remote_addr zone=archdesk:10m;` and `limit_conn archdesk 64;` inside
  `location ^~ /archdesk/`.
- Check a config: `archdesk-server --config <file> --check-config`.

## 5. Point the clients at it
Public default: `[server] url = ""`. What an empty URL means depends on the
build:
- Built from this repository (plain `cargo build`): no built-in server; the
  client makes no network connection and stays offline until a URL is set;
  the update check is off as well (`[updates]` empty).
- Official release builds (downloaded from the releases page): built with
  `ARCHDESK_DEFAULT_SERVER`, so an empty URL means the official server
  (Settings shows "Official server" in the empty field). Entering your URL
  overrides it; clearing the field returns to the official server. The
  built-in address is never written into `ArchDesk.toml`.
- Your own release with your server built in: set
  `ARCHDESK_DEFAULT_SERVER=wss://desk.example.org/archdesk/ws` in the build
  shell, then `tools\package.ps1 -RequireDefaultServer` (fails if the
  variable is empty; prints only whether a server is built in).

Set the URL in one of these ways (first one that is non-empty wins:
`--server`, then the config file, then the build's built-in server):

- Settings > Quality > Network > Server: `wss://desk.example.org/archdesk/ws`.
- `ArchDesk.toml` next to the exe (portable) or in `%APPDATA%\ArchDesk`:
  ```toml
  [server]
  url = "wss://desk.example.org/archdesk/ws"
  ```
  Ship this file next to `ArchDesk.exe` to preconfigure your users' copies
  (that is how prefilled test builds are made; the exe itself is unchanged).
- Command line: `ArchDesk.exe --server wss://desk.example.org/archdesk/ws ...`.
- Unattended service: `--install-service` copies the exe to
  `%ProgramFiles%\ArchDesk`; an existing config there with an empty URL gets
  the URL used for the install (a configured one only: with the built-in
  server it stays empty and the installed copy resolves it itself);
  `--service-status` shows the state.

Switching servers keeps the device keys (`identity.bin`); the ID shown is the
one the current server issued. A server that does not know the stored ID
makes the client register again (proof of work, a few seconds) and the new
ID replaces the stored one; going back re-registers there and gets the old ID
back, because a server always returns the same ID for the same key.

Plain `ws://` is accepted only for loopback (development); use `wss://`.

## 6. Optional relay-only nodes
A second machine that only relays (no database, no HTTP): on the primary run
`archdesk-server --gen-node-secret 1`, put the printed lines into the primary's
`[[nodes]]` entry (`udp_addr = "198.51.100.20:8953"`) and the node's
`/etc/archdesk/relay.toml` (from `deploy/relay.toml.example`), then upload
the binary, `install_relay_node.sh` and (first install only) the filled
`relay.toml` to the node's private `~/archdesk-upload` as in section 3 and run
`bash ~/archdesk-upload/install_relay_node.sh --sha256 <hex>` (same upload
and hash checks; no proxy secret on a relay-only node). Details:
`docs/kb/relay-nodes.md`.
Keep both config files mode 0640: anyone who reads a node secret can mint
relay tickets for that node.

## 7. Telegram alerts (primary and relay nodes)
1. Create a bot with @BotFather, add it to your chat, note the chat id.
2. Put **only the token** into its own file, never into the config:
   `install -m 0640 -o root -g archdesk /dev/null /etc/archdesk/telegram-token`,
   then write the token into it with an editor.
3. Add to the config (placeholders):
   ```
   [alerts]
   telegram_chat_id = "<chat id>"
   telegram_bot_token_file = "/etc/archdesk/telegram-token"
   # max_per_min = 6, dedup_secs = 600, daily_summary_hour_utc = 6 (24 = off), label = ""
   # node_realert_secs = 1800 (0 = once), node_flap_cooldown_secs = 600
   ```
4. `apt install curl` (HTTPS goes through the system curl: the server has no
   TLS stack of its own; the token is passed on curl's stdin, not on its
   command line). Test: `archdesk-server --config <cfg> --alerts-test`
   (relay node: add `--relay-only`).

With `telegram_chat_id` set, a missing, empty or invalid token file is a
configuration error: the server refuses to start and `--check-config` fails
with a message naming `alerts.telegram_bot_token_file` (the path is shown,
never the file's contents). `api_base` (default `https://api.telegram.org`)
accepts `https://` to any host; `http://` (no TLS) only to a loopback host
(127.0.0.0/8, `[::1]` or `localhost`, e.g. a local TLS proxy).

Events (Russian, IDs / IPs / hints masked, no secrets): server start /
restart, registration spike, ban applied / lifted, relay over 80% (slots or
Mbit/s), relay node down / up, database / config / admin-queue errors, repeated failed logins,
daily summary. Sending is asynchronous with a bounded queue, deduplicated
(repeats inside `dedup_secs` become one digest line) and rate-limited
(`max_per_min`); failures are logged at debug only. The token never appears
in logs or `/metrics` (`archdesk_alerts_total{result}` counts messages).

Relay node down / up: the primary sends a UDP load probe to every `[[nodes]]`
entry each `node_probe_secs` (30) and retries a miss once within the cycle.
International UDP paths lose a probe now and then, so a node counts as down
only after missed cycles covering `node_down_after_secs` (top-level key, 120
s). Then one "down" message; while it stays down a reminder every
`node_realert_secs` (1800); "up again" (with the outage length and the probe
loss of the last ~10 min) only if a "down" was sent. A new "down" within
`node_flap_cooldown_secs` (600) of an "up" waits, so a flapping node does not
spam. New sessions, re-allocations and calls skip a node only when its last
probe answer is older than `node_down_after_secs`. State changes are logged at
INFO (`relay node down: ...` / `relay node up: ...`); `/metrics` has
`archdesk_relay_node_probe_loss_ratio{node}` and `archdesk_relay_node_up{node}`.

## 8. Operations
- Metrics (loopback only): `curl -s http://127.0.0.1:8951/metrics`;
  summary: `tools/health-report.ps1`. Anti-abuse: `archdesk_abuse_*`.
- Logs go to journald (`journalctl -u archdesk-server`). They contain client
  IP addresses (registration, rate limits): set a journald retention that fits
  your privacy policy.
- Never expose `127.0.0.1:8950` directly; nginx provides TLS and slow-client
  protection.
