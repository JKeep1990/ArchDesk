# Security policy

## Reporting a vulnerability

Please do **not** open a public issue for security problems. Use GitHub's
private vulnerability reporting: "Security" tab -> "Report a vulnerability"
(https://github.com/JKeep1990/ArchDesk/security/advisories/new). There is no
e-mail contact; the report stays private between you and the maintainers
until an advisory is published. Include the version (`ArchDesk.exe --version`,
`archdesk-server --version`), what an attacker needs (network position,
registered device, local account) and a reproduction if you have one.

We aim to acknowledge reports within 7 days and to ship a fix or a mitigation
for confirmed High issues within 30 days. Please give us that time before
publishing details.

## Scope

In scope: the client (`ArchDesk.exe`: window, CLI, Windows service, helper),
the server (`archdesk-server`: signaling, registration, relay, relay-only
nodes), the wire protocol (`crates/proto`) and the deploy scripts in `deploy/`.

Out of scope: servers operated by third parties, denial of service by raw
bandwidth floods, and findings that need administrator rights on the machine
being attacked.

## Design notes for reviewers

- Threat model and mechanisms: `docs/kb/security.md`.
- The signaling/relay server is treated as untrusted for session contents:
  sessions are end-to-end encrypted (Noise XX + SPAKE2 password proof bound to
  the handshake, pinned host keys).
- Earlier reviews: `docs/security-review.md` (client, 2026-10; all findings
  fixed or accepted with a reason in `docs/kb/security.md`). Server-side
  hardening is summarised in `docs/kb/security.md` ("Anti-abuse") and
  `docs/kb/relay-nodes.md`.
- There is no covert mode: a controlled PC always shows a notification-area
  indicator (README, "No covert mode"). A way to hide an active session from
  the local user is treated as a vulnerability.

## Supported versions

Only the latest release receives security fixes. Code signing rules and
how to report a misused signature: [CODE_SIGNING_POLICY.md](CODE_SIGNING_POLICY.md).
