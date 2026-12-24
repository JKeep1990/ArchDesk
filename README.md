# ArchDesk

A small, fast, self-hosted remote desktop for Windows: one portable
`ArchDesk.exe` (about 5 MB, no installer, no runtime) and your own Linux
server (`archdesk-server`, a static binary). Official release builds work out
of the box with the official server; enter your own server's address in
Settings to use it instead. A client built from source has no built-in server
and makes no network connection at all until you configure one.

**Status: test builds.** ArchDesk is usable and tested daily on a small
number of PCs, but there is no stable release yet. Expect rough edges; file
bugs as issues and security problems privately (see [SECURITY.md](SECURITY.md)).

## Features

- Connect by a 9-digit ID; peer-to-peer when the network allows it, otherwise
  a UDP relay (one or more relay nodes, chosen per session by ping and load)
  or a WebSocket relay through your server.
- End-to-end encrypted: Noise XX + SPAKE2 password proof, pinned keys of known
  PCs; the server never sees screen, input, files or passwords.
- H.264 with hardware encoders (Quick Sync, NVENC, AMF) up to 60 fps and more,
  hardware decoding, tile codec fallback.
- Chat, clipboard (text, images, files), two-pane file manager with resume,
  sound and microphone, screenshots, address book with favorites.
- Group calls (voice, camera, screen or window sharing) through the same server.
- Unattended access through a Windows service for explicitly trusted devices.

## Legitimate use and consent

ArchDesk is for accessing computers you own or administer, or for helping
someone who asked for it and is present. Every attended session needs the
host's password **and** an on-screen consent on the host (with a "view only"
choice); unattended access must be switched on by an administrator of that PC
for specific trusted devices, identified by their keys. An administrator can additionally allow new devices to sign in with the permanent password alone (off by default; the device's key is then pinned after the first login).

Do not use ArchDesk to access a computer without its owner's informed consent:
that is illegal in most countries. Scammers often pose as "support" and ask
victims to install remote-access tools: never give your ID and password to
someone who called you unexpectedly.

### No covert mode

There is no hidden or stealth mode, and none will be accepted into this
repository. While anyone controls a PC (attended, command-line `--listen`, or
unattended through the service), the controlled PC shows a notification-area
icon "ArchDesk: &lt;ID&gt; is controlling this PC" for the whole session, with
a menu to stop the session (and, in attended sessions, to block input,
clipboard and files). Attended sessions also show a start notification; for
unattended sessions the administrator can turn only that start notification
off, never the icon. The optional unattended "privacy curtain" (off by
default) blacks out the local monitors and states on them which device is
controlling the PC. Windows may move tray icons into the overflow area
(the `^` button) depending on the user's taskbar settings.

## Privacy

- The client talks only to the ArchDesk server in use (`[server] url`, empty
  by default; empty = the official server in official release builds, none in
  source builds), to the relay nodes that server assigns, and directly to
  the peer you connect to. It sends what is needed to connect peers: device
  ID, public keys, network candidates (IP addresses and ports), connection
  requests, call signalling and, at registration, a salted hash of the Windows
  MachineGuid used against abuse (never a MAC address or serial number).
- Screen, input, audio, chat, clipboard and files are end-to-end encrypted
  between the two PCs (calls: between the participants); relays and the
  server forward ciphertext only.
- No telemetry, no analytics, no advertising, no crash upload. Logs and crash
  dumps stay on the PC; `--collect-logs` creates a redacted zip that is only
  shared if you send it yourself. The manual update check is off unless you
  configure a manifest URL.
- The server stores per device: ID, public keys, client version, the hashed
  hardware hint, creation and last-seen times; plus temporary abuse bans (by
  IP / subnet / hint). It logs client IP addresses (registration, rate limits)
  and keeps signaling messages in memory only while it routes them. If you use someone else's
  server, its operator's privacy policy applies to that data.
- Full statement: [CODE_SIGNING_POLICY.md, "Privacy policy"](CODE_SIGNING_POLICY.md#privacy-policy).

## Quick start

1. Official release: download `ArchDesk.exe` and run it (it uses the official
   server). Own server: run it (see [Self-hosting](docs/self-hosting.md)).
2. Own server or a source build: set the server in Settings >
   Quality > Network: `wss://<your domain>/archdesk/ws` (or put an
   `ArchDesk.toml` with `[server] url = "..."` next to the exe).
3. Give your ID and the one-time password to the person you allow to connect,
   or enter the other PC's ID + password and press Connect. The host confirms
   the connection on screen.
4. A PC you connected to once with its password can allow your device later
   without it ("known PC"), if its owner enables that.

## Downloads and verification

Every CI run uploads the unsigned `ArchDesk.exe` with its SHA-256 as a build
artifact; releases are published on the GitHub Releases page of this
repository with a `checksums.txt`. Download only from there (or from a server
operator you trust who passes on the same files). To verify a download in
PowerShell:

```powershell
# 1. Checksum: must equal the line for ArchDesk.exe in checksums.txt
(Get-FileHash .\ArchDesk.exe -Algorithm SHA256).Hash.ToLower()

# 2. Signature (signed releases): Status must be Valid
Get-AuthenticodeSignature .\ArchDesk.exe | Format-List Status, SignerCertificate
```

Signed releases are built by the release workflow of this repository from a
tagged commit on GitHub-hosted runners and signed through SignPath; the
certificate is issued to "SignPath Foundation". Builds marked "unsigned" are
test builds that have no signature yet. Rules: [CODE_SIGNING_POLICY.md](CODE_SIGNING_POLICY.md).

Free code signing provided by SignPath.io, certificate by SignPath Foundation

## Architecture

```
 ArchDesk.exe (controller) --wss--> nginx --> archdesk-server <--wss-- ArchDesk.exe (host)
        |                                   (IDs, signaling,                 |
        |                                    relay 8953/udp)                 |
        +-------- E2E session: direct UDP, or UDP / WebSocket relay ---------+
```

- `apps/archdesk`: Win32 + Direct2D UI, CLI, Windows service and helper.
- `apps/archdesk-server`: registration, signaling, presence, relay, SFU for calls.
- `crates/proto` (wire format), `session` (transport, crypto, channels),
  `media-win` (capture, encode, decode, render), `audio`, `calls`, `config`.
- Overview: [docs/kb/architecture-overview.md](docs/kb/architecture-overview.md);
  topic index: [docs/kb/INDEX.md](docs/kb/INDEX.md); long-form design (Russian):
  [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md).

## Security model (short)

- Device identity: Ed25519 + X25519 keys, DPAPI-protected; the ID is bound to the key.
- Every session: Noise XX handshake, then SPAKE2 with the password bound to the
  handshake hash; the controller verifies the host's proof and its pinned key;
  the host shows a consent dialog (or admits a trusted device).
- Lockouts per device key and host-wide; relay allocations by HMAC tickets and
  authenticated binds; plain-text signaling only to localhost.
- Details: [docs/kb/security.md](docs/kb/security.md). Reporting vulnerabilities:
  [SECURITY.md](SECURITY.md).

## Build

Windows 10/11, MSVC build tools, Rust stable >= 1.99 (`rust-toolchain.toml`):

```
cargo build --release --target x86_64-pc-windows-msvc -p archdesk
.\build.ps1              # fmt, clippy, tests, release, size gate, deny, Linux server
.\tools\package.ps1      # portable zip in dist\ (exe, default config, licences, checksums)
```

Server (static musl binary): [docs/self-hosting.md](docs/self-hosting.md),
[docs/kb/build-test-deploy.md](docs/kb/build-test-deploy.md).

## Configuration

`ArchDesk.toml` next to the exe (portable) or in `%APPDATA%\ArchDesk`. The
public default server URL is empty (official release builds then use their
built-in official server; source builds stay offline). Every key with its default:
[docs/kb/config-cli.md](docs/kb/config-cli.md). CLI: `ArchDesk.exe --help`.

## Troubleshooting

- Session stays on "relay": `ArchDesk.exe --p2p-diag --connect <ID> --password -`
  and [docs/kb/transport-network.md](docs/kb/transport-network.md);
  `ArchDesk.exe --nodes` lists relay nodes.
- Black screen from an RDP session: the host must be on the console (Settings >
  Security, "move a disconnected RDP session to the console").
- Graphics problems: Settings > General > Graphics, "Reset"; `--gpu-report`.
- Bug reports: Settings > About > Diagnostics > "Copy report" (secrets removed),
  or `ArchDesk.exe --collect-logs`.

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) and [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).

## Licence

- Client, libraries, tools and docs: [Apache-2.0](LICENSE-APACHE).
- Server (`apps/archdesk-server`): [AGPL-3.0-only](apps/archdesk-server/LICENSE).
  The client does not link the server code, so client binaries are Apache-2.0 only.
- Overview: [LICENSE](LICENSE); notices: [NOTICE](NOTICE); third-party crates:
  [THIRD-PARTY-NOTICES.txt](THIRD-PARTY-NOTICES.txt).

## Кратко по-русски

ArchDesk — лёгкий удалённый рабочий стол для Windows с собственным сервером:
один portable `ArchDesk.exe` и сервер `archdesk-server` для Linux. Статус:
тестовые сборки. Официальные релизные сборки сразу работают с официальным
сервером; адрес своего сервера можно ввести в Настройки > Качество > Сеть
(или `[server] url` в `ArchDesk.toml`). В сборке из исходников встроенного
сервера нет: пока адрес не задан, клиент никуда не подключается. Сеанс зашифрован сквозным шифрованием; сервер видит
только ID, ключи и сетевые адреса, нужные для соединения. Телеметрии нет.

Используйте ArchDesk только для своих компьютеров или с явного согласия
владельца: каждый сеанс с присутствием требует пароля и подтверждения на
экране, а доступ без присутствия включает администратор ПК для конкретных
доверенных устройств. Скрытого режима нет: пока ПК управляют, в области
уведомлений виден значок «ArchDesk: <ID> управляет этим ПК» с меню
завершения сеанса. Если вам неожиданно позвонили и просят ID и пароль — это
мошенники.

Лицензии: клиент — Apache-2.0, сервер — AGPL-3.0-only. Проверка загрузок:
SHA-256 (`Get-FileHash`) и подпись (`Get-AuthenticodeSignature`), см. выше.
