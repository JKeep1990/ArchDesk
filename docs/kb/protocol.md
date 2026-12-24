# Protocol
Keywords: protobuf, peer.proto, signaling.proto, version, capabilities, handshake, PAKE, resume, channels, wire format, packet
Files: crates/proto/proto/{signaling,peer}.proto; crates/proto/src/version.rs (`PROTO_VERSION`, negotiation); crates/session/src/{wire.rs,session.rs (`CAPS`, `CAP_KEY_ONLY`, `CAP_TEXT`, `TEXT_CHUNK`), session/ctrl.rs (`split_text`),video.rs,audio.rs,xfer.rs,crypto.rs}; crates/proto/src/relay.rs
Last verified: 2026-12-24 (CH_NACK, ACK bitmap); before: 2026-11-30

## Versions
- `PROTO_VERSION = 1.17` (no bump for `TextInput`, owner decision 2026-11-30: peer message `TextInput { string text }` (PeerMessage field 26) gated by cap `input.text.v1` only: text in any language from the controller (Android soft keyboard), sent only to hosts listing the cap; the controller splits it into <= `TEXT_CHUNK` (1024 B) pieces on character boundaries (a control message must fit `MAX_INNER`); the host types it under the same input permission as keys (`HostInput::text`; dropped in view-only); older hosts ignore it. 1.17: peer cap `net.flight.v1`, no new messages: the controller appends `[highest video frame id seen u32][cumulative video bytes u32]` to channel 5 feedback (older hosts read the first 13 bytes); the host caps video in flight, see transport-network.md. 1.16: anti-abuse hardware hint `RegisterRequest.hw_hint` (6) / `Hello.hw_hint` (10) = `auth::hw_hint(server host, MachineGuid)`, `GET /api/v1/register?hw=<hex>` gives the adaptive `pow_bits`, a POST with too little work gets 403 "proof of work" and the client re-fetches once; Welcome feature `abuse.hw.v1`; old clients = unverified tier, see security.md. 1.15: CallModerate/CallModerated, CallMember.hard_muted, CallRoster.locked, feature `calls.moderate.v1`. 1.14: CallCreate/CallJoin.reports_bound, CallState.media_bound, half-open sweep; see calls.md. 1.13: invitee confirms a shown invitation with `CallInviteAnswer` state 1, Welcome feature `calls.ack.v1`; ringing only then. 1.12: `Hello.ui_role` 0 window / 1 headless service / 2 notifier agent, invitations only to UI logins, `CallInviteAnswer.state` 5 no app / 6 answered elsewhere, Welcome feature `calls.notify.v1`; see calls.md. 1.11: group calls. 1.10: 1.10: `ClipKind` RTF=4/HTML=5, cap `clipboard.rich.v1`; offered only to peers with the cap; `Hello.companion_*` companion logins, see architecture-overview. 1.9: relay nodes, see relay-nodes.md: Welcome.relay_nodes, NodeRtt/NodeReport, RelayRealloc, RelayInfo.node_id/node_name/ticket, BIND_TICKET 0x03, load probes; older peers/servers fall back to the primary relay. 1.8: no wire change; hardened semantics: host must prove the password, pinned host key, nonce-validated paths; fully compatible with 1.7 peers and the current server). Peers: same major required, speak `min(minor)`; different major -> "please update". Server accepts majors N and N-1.
- Minor bumps only add fields/messages/capabilities; unknown messages ignored.
- History (from ROADMAP): 1.1 presence/ConnectAck/resume_token; 1.4 chat/clipboard/files caps; 1.5 PathOffer + SessionReport NAT fields; 1.6 audio; 1.7 `FsRequest.PLACES`, drive label/type/free space.

## Capabilities (`session::CAPS`)
- `video.h264`, `video.tile`, `input.v1`, `monitors.v1`, `chat.v1`, `clipboard.v1`, `files.v1`, `clipboard.rich.v1`, `audio.out.opus.v1`, `audio.in.opus.v1`, `net.flight.v1` (1.17, feedback acks video), `input.text.v1` (host types `TextInput`; no version bump), `video.nack.v1` (host resends lost video fragments; no version bump); plus `auth.keyonly` when a controller tries a key-only login.

## Signaling (WSS, `Envelope`)
- Login: `Hello` -> `Challenge{nonce}` -> `Auth{sig}` -> `Welcome` (carries `resume_token`, `heartbeat_s`); resume token = login without challenge.
- `Ping/Pong` heartbeat 25 s (server closes after 65 s silence, the client after 55 s). `ConnectReject` / `CandidateUpdate` are matched to the request (envelope ID or session token): late ones of an earlier attempt are ignored.
- Session setup: `ConnectRequest` -> `ConnectAck{session_token}`; host gets `IncomingRequest` (+`RelayInfo`) -> `ConnectAnswer` / `ConnectReject{reason incl. TIMEOUT, CANCELLED}`; `CandidateUpdate` trickle; `RelayAllocated`, `RelayBudget`; `SessionReport` (path, NAT pair, direct_ms, switches); `PresenceQuery/Reply`; `Error{code}`.
- HTTP: `GET/POST /api/v1/register` (`RegisterParams{pow_bits}` / `RegisterRequest/Response`, protobuf body), `GET /api/v1/version`, `GET /healthz`.

## Peer handshake (inside the tunnel)
- Noise `Noise_XX_25519_ChaChaPoly_BLAKE2s`, prologue = signaling session token.
- Retransmission: the controller resends msg 1 every 250 ms until msg 2; the host answers a repeated msg 1 with its stored msg 2; the controller resends msg 3 every 250 ms until the first authenticated packet from the host (the host pings right after its tunnel is up), also after its own phase moved to PAKE (fix 2026-11-13: the resend was gated on the handshake phase, so a lost msg 3 stalled the setup; test `lost_handshake_message_3_is_resent`). No wire change.
- `PeerHello{caps, screens}` -> SPAKE2 (`PakeMsg`, `PakeConfirm`, handshake hash as identity) -> `ConsentPending` -> `SessionAccepted` / `SessionRejected{reason, retry_after_ms}`.
- Key-only login: empty password + pinned key -> fixed non-typeable PAKE secret (`KEY_ONLY_SECRET`), accepted only if the host matched the pinned Noise key and the device has `no_password`.
- Controller ignores everything except PakeMsg/PakeConfirm/SessionRejected/Bye until the host's PakeConfirm verified (H1); host key checked against the pin right after the handshake (H2).
- Then: `VideoConfig`, `KeyframeRequest`, `Feedback`, `QualitySettings{mode}`, `StreamPause/Resume`, `CursorShape/Pos`, `MouseEvent`, `KeyEvent`, `SpecialKey`, `TextInput` (cap `input.text.v1`), `SelectMonitor`, `CaptureState`, `ChatMessage`, `ClipOffer/Request`, `FsRequest/Reply`, `FileOpen/Chunk/Done/Ack/Error`, `AudioControl/State`, `PathOffer` (NAT info + candidates), `Bye`.

## Wire (`wire.rs`)
- Outer types: `0x10` HS, `0x11` DATA `[type][conn_id u32][pn u64][AEAD]` (DATA_HDR 13), `0x12/0x13` CHECK/CHECK_ACK (MAC by session token).
- `conn_id` = first 4 bytes of the session token: path/address changes need no new handshake. Explicit nonce = pn; anti-replay window 1024.
- Inner payload max `MAX_INNER = 1150` B.
- Channels: 0 control (ARQ, window 256, RTO 150 ms..2 s), 1 ack, 2 video (fragments, header 14 B), 3 ping, 4 pong, 5 feedback (`[frames][lost][queue_ms]`, 1.17 + `[highest id][video bytes]`), 6 bulk, 7 bulk ack, 8 path challenge (`CH_PATH`), 9 audio (`[stream|flags][seq u16][ts@48k][send_ms][opus]`, HDR 12), 10 host rate report (`CH_RATE`), 11 repair request (`CH_NACK`: `([frame u32][n u8][idx u16 * n])*`, n = 0: the whole frame; sent only to hosts listing `video.nack.v1`). An ACK (1) may carry a bitmap after the first 5 bytes (older peers ignore it), see transport-network.md.
- Direct paths (M1): CHECK_ACK must echo one of our last 16 CHECK nonces for that address; a sealed packet from a new address only triggers a `CH_PATH` challenge (kind 0, random nonce); the pair carries traffic only after the kind-1 answer echoes that nonce (`ice::on_path_response`).
- Limits: clipboard/file chunks bounds-checked with checked arithmetic (`xfer::chunk_range`, beyond declared size = error); video reassembly <= 16 MB/frame, 32 partial frames, 64 MB buffered (`video::MAX_*`).
- Priority: input/control first, audio sent at once, video paced, bulk only within its budget (`BULK_WINDOW = 192`, `CHUNK = 1000`).
- Video: incomplete frame lives 500 ms after its last fragment (`PARTIAL_TTL`), hold 60 ms for reorder.

## Resume
- Session keys + `conn_id` survive silence; "reconnecting" after `reconnect_after(srtt) = clamp(4 x sRTT, 3 s, 15 s)`; session ends after `resume_grace_secs` (default 180 s, `RESUME_GRACE`). No new PAKE/consent.
- Relay re-bind backoff while reconnecting: 1, 2, 4, 8, then 15 s (`rebind_backoff`).
- Server keeps a signaling session/mailbox (<= 32 msgs) `resume_ttl_secs = 60` after WS loss.
