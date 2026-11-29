**What and why**

**Checks**
- [ ] `cargo fmt`, `cargo clippy --target x86_64-pc-windows-msvc --workspace --all-targets -- -D warnings`
- [ ] `cargo test --target x86_64-pc-windows-msvc --workspace`, `cargo deny check`
- [ ] Commits signed off (`git commit -s`, DCO, see CONTRIBUTING.md)
- [ ] Protocol change? Additive only, minor bump + capability string
- [ ] Behaviour change? Matching `docs/kb/*.md` topic updated (`Last verified:`)
- [ ] Dependencies changed? `tools\gen-third-party.ps1` run, `THIRD-PARTY-NOTICES.txt` updated
- [ ] Nothing hides an active session from the local user (no covert mode, see README)
- [ ] No secrets, real server addresses, key paths or personal data in code, docs or tests
