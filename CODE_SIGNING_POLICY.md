# Code signing policy

Free code signing provided by SignPath.io, certificate by SignPath Foundation

This page describes which ArchDesk files are signed, how, and by whose
decision. It applies to every signed file published from this repository
(https://github.com/JKeep1990/ArchDesk).

## Project roles

| Role | Who | Responsibility |
|---|---|---|
| Authors / Committers | the repository owner, GitHub account [`JKeep1990`](https://github.com/JKeep1990) | write code, merge pull requests into `main` |
| Reviewers | the repository owner, GitHub account `JKeep1990` | review every pull request from other contributors before it is merged |
| Approvers | the repository owner, GitHub account `JKeep1990` | approve each signing request in SignPath |

All team members use multi-factor authentication on GitHub and on SignPath.
Contributions from outside the team arrive as pull requests and are reviewed
before merging; nobody outside the team can start a signing request. Changes to
this table are made by pull request and are visible in the history of this file.

## What is signed

- Only `ArchDesk.exe`, the Windows client (Apache-2.0), and only when it was
  - built by the release workflow of this repository (`.github/workflows/`)
    on GitHub-hosted runners,
  - from a commit on `main` that carries a release tag (`v*`),
  - from the locked dependency set (`Cargo.lock`, `--locked`),
  - and the signing request was approved manually by an Approver.
- The signed file is published unchanged on the GitHub Releases page of this
  repository together with its SHA-256 checksum.

## What is never signed

- Builds made on a developer's PC, forks, pull-request builds or any other
  branch than a tagged `main` commit.
- Third-party programs or libraries, scripts, installers or archives from
  anywhere else, and anything not built from this repository's source.
- The server (`archdesk-server`, AGPL-3.0, Linux) and test tools.
- Files whose build log shows a modified workflow, an unlocked dependency
  resolution or an unexpected artifact: the Approver rejects such requests.

Builds without a SignPath signature (for example CI artifacts or test builds
marked "unsigned") carry no signature, or a self-signed test certificate that
is trusted only on PCs where its owner imported it; they are not covered by
this policy.

## What the signed program does

ArchDesk is a remote-desktop client. It never runs hidden: incoming sessions
need the host's password and an on-screen consent, or an administrator's
explicit "unattended access" setting for specific trusted devices; while a PC
is controlled, it shows a notification-area icon naming the controlling
device for the whole session. See [README.md](README.md#legitimate-use-and-consent).
Requests to add covert operation are rejected.

## Reporting problems

- Security vulnerabilities: privately through GitHub's private vulnerability
  reporting, see [SECURITY.md](SECURITY.md).
- A signed file that behaves maliciously, was signed against this policy, or
  is distributed as ArchDesk but does not match a published checksum: report
  it the same way (private vulnerability report), and also to SignPath
  Foundation via https://signpath.org (abuse / support contact listed there).
- Other bugs: GitHub issues.

## Privacy policy

This program will not transfer any information to other networked systems
unless specifically requested by the user or the person installing or
operating it.

In detail:

- An ArchDesk.exe built from source has no built-in server address and makes
  no network connection until the user (or the administrator who ships an
  `ArchDesk.toml` with it) configures an ArchDesk server. Official release
  builds have the official ArchDesk server built in and connect to it while
  no other server is configured; a server entered in Settings (or
  `ArchDesk.toml`) replaces it.
- It talks only to the server in use (configured or built in), to the relay nodes
  that server assigns, and directly to the peers the user connects to or
  accepts. It sends only what is needed to connect peers: device ID, public
  keys, network candidates (IP addresses and ports), connection and call
  signalling, and at registration a salted hash of the Windows MachineGuid
  (abuse protection; never a MAC address or serial number).
- Session and call contents (screen, input, audio, video, chat, clipboard,
  files) are end-to-end encrypted between the participating PCs; servers and
  relays forward ciphertext only.
- Nothing else is transmitted: no telemetry, analytics, advertising or
  automatic crash reports. Logs and crash dumps stay on the PC; a diagnostics
  zip (`--collect-logs`) is created locally and shared only by the user. The
  update check runs only when the user starts it and a manifest URL is
  configured.
- The ArchDesk server is operated by whoever runs it (often the user's own
  organisation), not by the ArchDesk authors or SignPath; that operator's
  privacy policy covers the data the server keeps (device records, IP
  addresses in its logs).
