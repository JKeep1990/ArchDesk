# Relay nodes (two-node deployment)
Keywords: relay node, secondary, relay-only, ticket, HMAC, node list, RTT, load score, selection, failover, RelayRealloc, NodeReport, --nodes, relay_node
Files: apps/archdesk-server/src/nodewatch.rs (`Health`, `NodeWatch`, `probe_cycle`; node-down state machine); crates/proto/src/nodes.rs (`Ticket`, `verify_ticket`, `Load`, `load_penalty`, `cost`, `choose`); crates/proto/src/relay.rs (`probe_load`, `parse_probe_load`); apps/archdesk-server/src/{config.rs (`role`, `NodeConfig`, `RemoteNode`),relay.rs (`Relay::with_node`, `bind_ticket`, `load`),hub.rs (`node_list`, `pick_node`, `relay_info`, `relay_realloc`),lib.rs (`run_relay_node`),main.rs (`--relay-only`, `--gen-node-secret`)}; apps/archdesk/src/relay_nodes.rs; apps/archdesk/src/signal.rs (node thread); crates/session/src/session.rs (`RelayParams.ticket`, `Command::Relay`, `SessionEvent::RelayDown`); deploy/{install_relay_node.sh,relay.toml.example,archdesk-server.toml.example}
Last verified: 2026-11-13

## Roles
- Primary (`role = "primary"`, default): directory + signaling + resume + its own relay = node 0 (`[node] id/name`). `[[nodes]]` lists relay-only nodes (id, name, region, udp_addr, probe_addr, max_sessions, total_mbps, session_mbps, key_id, secret).
- Relay-only (`role = "relay"` or `--relay-only`): UDP relay 8953 + probe 8954, no DB, no HTTP/WS, logs load every minute; MemoryMax 64M unit. Needs `[node] id >= 1` and `secrets = ["<kid>:<hex>"]` (rotation = several keys; revoke = remove).
- 1.16 anti-abuse: tickets carry device IDs only, so nodes enforce `max_sessions_per_device` / `max_session_secs`; owner quotas (security.md "Anti-abuse") are exact on the primary's own relay, and the primary moves an owner over its tier's count of remote-node sessions onto the own relay. Optional `[alerts]` on a node: start, relay > 80 %, daily summary. Node health on the primary: see "Node watch" below.
- Single server without `[[nodes]]`: Welcome has no node list -> clients behave as before.

## Tickets (no open relay, no call-home)
- 48 bytes: ver, node_id, key_id, expiry (unix s, now + 60), controller id, host id, relay token, 16-byte HMAC-SHA256 tag. Node checks key id, MAC, node id, expiry; creates the allocation on the first valid `BIND_TICKET [0x03][ticket][side]`; expired-but-authentic tickets only rebind an existing allocation. Plain BIND refused on relay-only nodes. Replies (18 B) < requests (50 B).
- `archdesk-server --gen-node-secret [kid]` prints the matching lines for both configs.

## Node watch (primary, `lib.rs watch_nodes` + `nodewatch.rs`; 2026-10-28)
- Runs whenever `[[nodes]]` is set (alerts on or off). Every `node_probe_secs` (30) all nodes in parallel: load probe, 2 s timeout, one retry 1.5 s later in the same cycle (late reply to the first attempt counts); cycle answered = any attempt answered.
- Down = consecutive missed cycles with >= 2 misses spanning `node_down_after_secs` (120; first miss -> 5th miss at the 30 s poll). INFO log on each change with misses / outage / loss (`relay node down: ...`, `relay node up: ...`). Reason: the NL<->RU UDP path drops single probes now and then; the old rule (3 misses, "up" on any answer, alerts only with `[alerts]`) was too noisy.
- Telegram (`[alerts]`): `NodeDown` once at the threshold (outage, loss %); `NodeStillDown` every `node_realert_secs` (1800, 0 = off); `NodeUp` only if a down was sent (outage since the first miss, loss %); a new down within `node_flap_cooldown_secs` (600) of the last up is deferred while still down and dropped if the node recovers first.
- Directory (smoothed): `pick_node` (Connect + `RelayRealloc`) and calls `cost_on` skip a node only when its latest cycle missed and the last answer (or first miss if it never answered) is >= `node_down_after_secs` old; never-probed = usable. A dead node leaves new sessions within ~2 min. `node_list` (Welcome) stays complete (clients measure every node themselves). Client reports (`node_dead_until`, A6) work as before.
- `/metrics`: `archdesk_relay_node_probe_loss_ratio{node}` (lost / sent attempts, last 40 attempts ~10 min), `archdesk_relay_node_up{node}` (smoothed view).

## Measurement and choice
- Welcome.relay_nodes -> client measures each node with 3 load probes (48-byte PROBE flag 2; reply + 10-byte load: active, max, used/cap Mbit/s, score 0..100, full), parallel, <= ~1 s; cache 90 s; background refresh every 120 s while online; sent as `NodeReport` (hosts) and in `ConnectRequest.node_rtts` (controller).
- Primary: cost = (rtt_ctrl + rtt_host) x penalty(load): < 60 -> 1.0, 60..90 -> linear to 2.5, >= 90 -> 2.5, >= 95 / full / unreachable -> excluded; min cost wins, ties -> lower id. Remote nodes only when both sides sent measurements (1.9); else node 0.
- `[network] relay_node = auto|<id>`: a pinned node is used while healthy (client marks the others unusable).
- RelayInfo: node_id, node_name, ticket; wss_path = the primary's WebSocket relay as TCP fallback.

## Failover
- Session: bound relay, no BIND reply for RELAY_ALIVE (12 s), no direct path -> `SessionEvent::RelayDown{node_id}` once -> controller app queues `RelayRealloc{session_token, exclude}` -> primary picks again without that node, sends `RelayAllocated` to both -> `Command::Relay(params)`: same session, new node (rebind).
- Audit A6 (2026-10-28): `exclude` must be the session's current node (else BadRequest), one re-allocation per session per 10 s (`REALLOC_GAP`, else RateLimited); the node is skipped for EVERY new session (120 s) only after reports from 2 different devices within 60 s (`NODE_DOWN_REPORTERS`, `NODE_DOWN_WINDOW`); one report moves that session only.
- Abuse caps (audit A1, own relay and nodes): `[relay] max_sessions_per_device` (3; active allocations per device as controller or host, from the hub / the ticket's IDs; next bind -> Full, metric `archdesk_relay_device_cap_total`), `max_session_secs` (43200; hard lifetime, the client re-allocates). `require_bind_auth` (false; audit A14: true = the primary's own relay refuses plain token-only BIND, only BIND_AUTH / tickets bind; counted in `binds_refused`; test `plain_bind_can_be_switched_off`).
- No mid-session flips while the node works (hysteresis = only on death).

## UI / diagnostics
- Settings > Quality > Network: "Relay server" select (auto / node with RTT + load). Title "relay <node name> 210 ms"; `--stats` `node=<name>`; `ArchDesk.exe --nodes` prints the table; `/metrics`: `archdesk_relay_load_score`, `archdesk_relay_mbps`, `archdesk_relay_tickets_total{result}`, `archdesk_relay_node_probe_loss_ratio{node}`, `archdesk_relay_node_up{node}` (primary).

## Tests
- proto: `tickets_are_bound_and_checked`, `selection_rules`, `load_roundtrip_and_penalty`, HMAC RFC 4231.
- server: `nodewatch::tests::*` (single loss silent, retry within cycle, threshold alerts once, recovery one message with duration, flapping no spam, re-alert interval, smoothed view); `three_nodes_pick_by_rtt_sum_and_load_and_fail_over` (hub, incl. A6 bounds), `relay_node_accepts_only_its_tickets`, `relay_caps_per_device_lifetime_and_reflection` (relay), `node_configs_validate`.
- session: `relay_node_death_moves_the_session_to_the_other_node` (sim, two relays).
- app: `relay_nodes::measures_rtt_load_and_unreachable` (real UDP).
