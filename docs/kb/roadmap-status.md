# Roadmap status
Keywords: milestones, M0-M9, done, open, PC2, SRV, status
Files: docs/ROADMAP.md (full detail, Russian); docs/ARCHITECTURE.md
Last verified: 2026-12-22

- M0 toolchain/CI: done. Open: self-signed cert creation + import on test PCs (owner).
- M1 local media pipeline: done (`--bench-loopback`). Open: [PC2] measurements on the UHD 600 mini PC.
- M2 session by IP: done (Noise+SPAKE2, consent, input, cursor, view-only, UI v1-v5). Partial: pacer/jitter buffer, `TextInput`, cargo fuzz, clumsy profiles.
- M3 server + connect by ID: done and deployed (primary + RU relay node).
- M4 relay + adaptive quality: UDP/WSS relay, budgets 50/8 Mbit/s, 10 sessions done; basic CC. Open: control reserve, fair share, RelayBudget, trendline, degradation ladder, NACK/FEC, intra-refresh.
- M4N real network: resume without PAKE, rebinding, P2P<->relay switch, `--stats`, slow-relay tuning done. Open: NotifyIpInterfaceChange, CSV summaries, adapter-reset tests [PC2].
- M5 unattended: service, helper, trust/lockout, SAS, audit, curtain, wizard done. Open: runas for attended, Event Log, service<->UI pipe, per-device removal in UI, [PC2].
- M6 MVP 0.1: open (threat model, fuzz >= 1 h, AV hygiene, prod deploy, soak).
- M7 monitors/clipboard/files/chat: done (incl. PNG screenshots, typing, places, free space). Open: "all monitors", 1 GB / 10k files [PC2].
- M8 audio: done; favorites/address book local. In-app updates: done (signed manifest). Open: accounts/sync, admin console, public signing (SignPath).
- M9 scaling: open.
- 2026-12: public repo and releases (0.2.3), landing page, Android client stages 0-1 + part of 2 (android.md, docs/ANDROID-PLAN.md). Open: Android calls, sound, files, APK updates.
- 2026-10-16: sectioned non-modal toolbar panels; Graphics & performance settings with ranked adapter auto-pick, hybrid iGPU decode rule, adapter fallback chain; crash reports/minidumps; key-only trusted login; favorites.
- 2026-10-17: security review High/Medium fixed (protocol 1.8, client-only; server unchanged). Lows open.
