# Contributing

Thanks for helping. Small, focused pull requests are easiest to review.

## Before you start
- Look things up in `docs/kb/INDEX.md` (one line per topic) instead of reading
  the whole code base; each topic names the files and functions involved.
- For larger changes open an issue first and describe the design.

## Build and checks (Windows, Rust stable, MSVC)
Every pull request must pass this gate (CI runs the same steps):
```
cargo fmt
cargo clippy --target x86_64-pc-windows-msvc --workspace --all-targets -- -D warnings
cargo test --target x86_64-pc-windows-msvc --workspace -- --test-threads=1
cargo deny check
cargo build --release --target x86_64-pc-windows-msvc -p archdesk   # exe size gate: 10 MB
```
`.\build.ps1` runs all of it (plus the Linux server build). The tests run in one
thread on purpose: several of them are timing-sensitive and need an unloaded CPU,
so do not run other heavy work while they run. Do not weaken or skip an existing
test to make it pass; if a test looks wrong, open an issue describing it. After
changing dependencies run `tools\gen-third-party.ps1` and commit the updated
`THIRD-PARTY-NOTICES.txt`.

## Rules
- Protocol changes are additive only: new protobuf fields / messages and a new
  capability string, minor version bump in `crates/proto/src/version.rs`;
  unknown messages are ignored.
- Network input must never panic: no `unwrap`, `expect`, unchecked indexing or
  unchecked arithmetic on peer or client data (release builds use
  `panic = "abort"`).
- UI: design tokens only (`apps/archdesk/src/ui/theme.rs`), 4 px grid; check
  with `ArchDesk.exe --ui-snapshot all dark target\ui-snapshots`.
- After changing behaviour, update the matching `docs/kb/*.md` topic and its
  `Last verified:` date in the same pull request.
- Never commit secrets, real server addresses, key paths or personal data;
  examples use documentation addresses (`203.0.113.0/24`, `198.51.100.0/24`)
  and `example.org`.
- No covert features: nothing that hides an active session from the local
  user, bypasses the consent dialog, or disables the tray indicator will be
  merged (see README, "No covert mode").

## Sign-off (DCO)
Sign off every commit (`git commit -s`), which adds
`Signed-off-by: Your Name <address>` and certifies the Developer Certificate
of Origin 1.1 (https://developercertificate.org/): you wrote the change or
have the right to submit it under the project's licences. A GitHub noreply
address is fine for the sign-off.

## Licence of contributions
By contributing you agree that your contribution is licensed like the files
you change: AGPL-3.0-only under `apps/archdesk-server/`, Apache-2.0 elsewhere
(see `LICENSE`).

## Conduct
This project follows the Contributor Covenant, see
[CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).
