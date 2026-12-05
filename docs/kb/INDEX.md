# ArchDesk knowledge base - index
Read this file first, then open only the topic you need. Search: `tools\kb.ps1 <words>`. Rules: docs/kb/README.md.

| Topic file | Summary | Keywords |
|---|---|---|
| docs/kb/architecture-overview.md | Crate/module map, process model (UI, CLI, service, helper), data flow, threads | crates, modules, service, helper, threads |
| docs/kb/protocol.md | Proto versions (1.17; TextInput via cap `input.text.v1` only), capabilities, signaling + peer handshake, wire format, channels, resume | protobuf, caps, PAKE, conn_id, channels |
| docs/kb/security.md | Identity/DPAPI, Noise+SPAKE2, lockouts, trust/key-only, consent, permissions, service ACLs, SAS; server anti-abuse (caps, adaptive PoW, owner tiers, bans) and Telegram alerts | keys, trust, lockout, audit, unattended, abuse, ban, hw hint, telegram, alerts |
| docs/kb/transport-network.md | Path selection + switch hysteresis, host candidate classification (VPN/virtual adapters), NAT/ICE rounds, all timers, CC thresholds, in-flight cap + delay backoff, relay + server limits | UDP, relay, WSS, keepalive, CC, RTT, VPN, hairpin, flapping |
| docs/kb/calls.md | Group calls (1.11): control plane, SFU-lite on relay nodes, E2E frame keys + rotation, audio mixing, Calls tab, call window | calls, SFU, invite, E2E, join code |
| docs/kb/relay-nodes.md | Two-node deployment: relay-only nodes, HMAC tickets, RTT/load node choice, failover, deploy | relay node, ticket, load, failover |
| docs/kb/media-pipeline.md | Capture, encode, decode, presentation, bitrate, graphics backends, adapter ranking + fallback | DXGI, MFT, D3D11VA, WARP, adapter |
| docs/kb/ui-system.md | Theme tokens, 4 px grid, View/host framework, windows, toolbar panel state machine, hotkeys, `--ui-snapshot` | tokens, D2D, dropdown, toast, snapshot |
| docs/kb/features.md | Chat, clipboard, file manager, audio, screenshots, address book/favorites, toolbar controls, in-app updates | chat, clipboard, files, audio, favorites, updates, manifest |
| docs/kb/config-cli.md | Every `ArchDesk.toml` key with default, every CLI flag, server config + env | config, defaults, flags, env |
| docs/kb/build-test-deploy.md | Build/test/lint commands, musl via rust-lld, CI, signing, server deploy script, test PCs (generic) | cargo, build.ps1, deploy, signing |
| docs/kb/android.md | Android client stage 1: shared signaling crate, crates/mobile (UniFFI API), Compose app (home, viewer, touchpad/direct gestures, soft keyboard + TextInput, sticky keys, quality/monitor/clipboard/chat, reconnect), Keystore secrets, release R8/signing config, measurements | android, apk, uniffi, cargo-ndk, mediacodec, keystore, touchpad, gestures, release |
| docs/kb/known-issues-and-lessons.md | Open gaps, Windows quirks (RDP, WARP exit crash, GUI exe output), tooling lessons | bugs, quirks, flaky, PowerShell |
| docs/kb/roadmap-status.md | Done/open per milestone M0-M9 in one screen | milestones, status, open |

Long-form design (Russian): docs/ARCHITECTURE.md, docs/ROADMAP.md, docs/signing.md, docs/M5-manual-test.md.
