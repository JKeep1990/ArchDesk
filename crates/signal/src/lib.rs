//! Signaling client (M3), transport-independent: registration (proof of
//! work), login (Ed25519 challenge, companion certificates), heartbeat, the
//! relay-node report loop and the connect-by-ID handshake.
//!
//! The network sits behind [`Transport`] (one HTTP request, one WebSocket):
//! WinHTTP on Windows (`apps/archdesk/src/net_win.rs`), tungstenite + rustls
//! on Android (`crates/mobile`). Platform facts (client version, hardware
//! hint, relay-node measurements, UI role) come from [`Hooks`]; the device
//! keys and their persistence from [`LoginIdentity`].

#![forbid(unsafe_code)]

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use archdesk_proto::auth;
use archdesk_proto::codec::{Decoded, decode_signaling, encode_signaling};
use archdesk_proto::signaling::{
    self as sig, Candidate, Envelope, NodeRtt, RegisterParams, RegisterRequest, RegisterResponse,
    RelayNode, connect_reject, envelope::Body, error::Code,
};
use archdesk_proto::{DeviceId, PROTO_VERSION};
use ed25519_dalek::{Signer, SigningKey};
use prost::Message as _;

// ------------------------------------------------------------------ seams

/// One connected WebSocket (binary messages). `send` and `recv` are called
/// from different threads at the same time; `close` wakes a blocked `recv`.
pub trait WsConn: Send + Sync {
    fn send(&self, data: &[u8]) -> Result<(), String>;
    /// Next message; `Ok(None)` once the connection closed.
    fn recv(&self) -> Result<Option<Vec<u8>>, String>;
    fn close(&self);
}

/// Why a WebSocket connect failed.
#[derive(Debug)]
pub enum WsConnectError {
    /// The server answered the upgrade with HTTP 429.
    RateLimited,
    Other(String),
}

/// HTTP + WebSocket used by signaling.
pub trait Transport: Send + Sync {
    /// One request; `(status, body)` for any HTTP answer, `Err` for transport errors.
    fn http(
        &self,
        url: &str,
        method: &str,
        content_type: &str,
        body: &[u8],
    ) -> Result<(u16, Vec<u8>), String>;
    fn ws_connect(&self, url: &str) -> Result<Box<dyn WsConn>, WsConnectError>;
}

/// Platform facts used while registering and logging in.
pub trait Hooks: Send + Sync {
    /// `client_ver` sent in `RegisterRequest` / `Hello`.
    fn client_ver(&self) -> String;
    /// 1.16 hardware hint for this server (empty = none).
    fn hw_hint(&self, _server: &str) -> Vec<u8> {
        Vec::new()
    }
    /// `Hello.presence_visible`.
    fn presence_visible(&self) -> bool {
        false
    }
    /// `Hello.ui_role` (1.12).
    fn ui_role(&self) -> u32 {
        0
    }
    /// 1.9: the relay nodes from `Welcome`.
    fn set_relay_nodes(&self, _server: &str, _nodes: Vec<RelayNode>) {}
    /// Fresh node measurements to report (`None` = nothing new).
    fn refresh_nodes(&self) -> Option<Vec<NodeRtt>> {
        None
    }
    /// `ConnectRequest.node_rtts`.
    fn connect_node_rtts(&self) -> Vec<NodeRtt> {
        Vec::new()
    }
}

/// A transport and the platform hooks.
#[derive(Clone)]
pub struct Client {
    pub transport: Arc<dyn Transport>,
    pub hooks: Arc<dyn Hooks>,
}

/// Companion login (1.10): the device key's signature admitting this key.
#[derive(Debug, Clone, PartialEq)]
pub struct Companion {
    pub expires: u64,
    pub sig: Vec<u8>,
}

/// The device keys and the persisted ID.
pub trait LoginIdentity {
    fn signing(&self) -> &SigningKey;
    fn x25519_pub(&self) -> [u8; 32];
    fn companion(&self) -> Option<Companion> {
        None
    }
    fn device_id(&self) -> Option<DeviceId>;
    fn set_device_id(&mut self, id: Option<DeviceId>);
    /// Persists the identity (called right after a new ID was issued).
    fn save(&self) -> Result<(), String>;
}

// ----------------------------------------------------------- registration

/// `wss://host/archdesk/ws` -> `https://host/archdesk/api/v1/register`.
pub fn register_url(ws_url: &str) -> Result<String, String> {
    let (scheme, rest) = ws_url
        .split_once("://")
        .ok_or_else(|| format!("'{ws_url}' is not a URL"))?;
    let scheme = match scheme.to_ascii_lowercase().as_str() {
        "wss" | "https" => "https",
        "ws" | "http" => "http",
        s => return Err(format!("unsupported scheme '{s}'")),
    };
    let base = rest.trim_end_matches('/');
    let base = base.strip_suffix("/ws").unwrap_or(base);
    Ok(format!("{scheme}://{base}/api/v1/register"))
}

fn http_error(status: u16, body: &[u8]) -> String {
    match sig::Error::decode(body) {
        Ok(e) if !e.message.is_empty() => {
            if e.retry_after_ms > 0 {
                format!(
                    "server refused (HTTP {status}): {}; retry in {} s",
                    e.message,
                    e.retry_after_ms.div_ceil(1000)
                )
            } else {
                format!("server refused (HTTP {status}): {}", e.message)
            }
        }
        _ => format!("server refused (HTTP {status})"),
    }
}

/// Lowercase hex (`GET /api/v1/register?hw=`).
pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Registers the identity if it has no ID yet (proof of work, ~1 s) and
/// persists the ID. Idempotent on the server: the same key gets the same ID.
pub fn ensure_registered(
    c: &Client,
    server: &str,
    ident: &mut dyn LoginIdentity,
) -> Result<DeviceId, String> {
    if let Some(id) = ident.device_id() {
        return Ok(id);
    }
    let url = register_url(server)?;
    // 1.16: hardware hint (salted hash; empty for loopback servers) and the
    // adaptive difficulty for it; one retry when the difficulty rose meanwhile.
    let hint = c.hooks.hw_hint(server);
    let params_url = if hint.is_empty() {
        url.clone()
    } else {
        format!("{url}?hw={}", hex(&hint))
    };
    let ed = ident.signing().verifying_key().to_bytes();
    let x = ident.x25519_pub();
    let mut attempt = 0;
    let (st, body) = loop {
        attempt += 1;
        let (st, body) = c.transport.http(&params_url, "GET", "", &[])?;
        if st != 200 {
            return Err(http_error(st, &body));
        }
        let bits = RegisterParams::decode(body.as_slice())
            .map_err(|e| format!("bad register params: {e}"))?
            .pow_bits;
        let t = Instant::now();
        let mut start = [0u8; 8];
        getrandom::fill(&mut start).map_err(|e| e.to_string())?;
        let nonce = auth::pow_solve(&ed, &x, bits, u64::from_le_bytes(start));
        tracing::info!(
            bits,
            ms = t.elapsed().as_millis() as u64,
            "proof of work done"
        );
        let req = RegisterRequest {
            ed25519_pub: ed.to_vec(),
            x25519_pub: x.to_vec(),
            sig: ident
                .signing()
                .sign(&auth::register_payload(&ed, &x))
                .to_bytes()
                .to_vec(),
            pow_nonce: nonce,
            client_ver: c.hooks.client_ver(),
            hw_hint: hint.clone(),
        };
        let (st, body) =
            c.transport
                .http(&url, "POST", "application/x-protobuf", &req.encode_to_vec())?;
        let pow_refused = st == 403
            && sig::Error::decode(body.as_slice()).is_ok_and(|e| e.message == "proof of work");
        if !pow_refused || attempt >= 2 {
            break (st, body);
        }
        tracing::info!("difficulty rose during registration, solving again");
    };
    if st != 200 {
        return Err(http_error(st, &body));
    }
    let r = RegisterResponse::decode(body.as_slice())
        .map_err(|e| format!("bad register response: {e}"))?;
    let id =
        DeviceId::from_u32(r.device_id).map_err(|e| format!("server issued an invalid ID: {e}"))?;
    ident.set_device_id(Some(id));
    ident.save()?;
    tracing::info!(%id, existing = r.existing, "registered");
    Ok(id)
}

// ------------------------------------------------------------------ login

struct Shared {
    ws: Box<dyn WsConn>,
    send_lock: Mutex<()>,
    next_id: AtomicU64,
    /// Messages received so far and when the last one came (any message, the
    /// heartbeat's Pong included).
    heard: Mutex<(u64, Instant)>,
    heard_cv: Condvar,
}

/// No message for this long although a heartbeat every `every` asks for a
/// Pong: the connection is dead (a phone that changed networks, a PC that
/// slept) even if TCP has not noticed.
fn is_silent(since_last: Duration, every: Duration) -> bool {
    since_last > every * 2 + Duration::from_secs(5)
}

impl Shared {
    fn note_heard(&self) {
        let mut h = self.heard.lock().unwrap_or_else(|e| e.into_inner());
        *h = (h.0 + 1, Instant::now());
        self.heard_cv.notify_all();
    }

    fn since_heard(&self) -> Duration {
        self.heard
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .1
            .elapsed()
    }

    fn send(&self, body: Body) -> Result<u64, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let _g = self.send_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.ws.send(&encode_signaling(id, body))?;
        Ok(id)
    }
}

/// Receives every incoming envelope; None once the connection is lost.
pub type Sink = Arc<dyn Fn(Option<Envelope>) + Send + Sync>;

/// A logged-in signaling connection with a reader thread and a heartbeat.
pub struct Signal {
    shared: Arc<Shared>,
    /// Some when created by [Signal::connect] (pull mode); None with a sink.
    rx: Option<Receiver<Envelope>>,
    /// Dropping it wakes and ends the heartbeat thread (no polling).
    stop_ping: Option<mpsc::Sender<()>>,
    /// Same for the relay-node measurement thread (1.9).
    stop_nodes: Option<mpsc::Sender<()>>,
    /// Reader, heartbeat and node threads: joined (bounded) on drop, so every
    /// transport handle is closed before the process may exit.
    #[doc(hidden)]
    pub threads: Vec<std::thread::JoinHandle<()>>,
    hooks: Arc<dyn Hooks>,
    pub welcome: sig::Welcome,
    pub device_id: DeviceId,
}

/// Login failure; `Unregistered` means the server does not know this ID
/// (e.g. a fresh server database) and the caller should register again.
#[derive(Debug)]
pub enum LoginError {
    Unregistered,
    Other(String),
}

impl std::fmt::Display for LoginError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LoginError::Unregistered => f.write_str("the server does not know this ID"),
            LoginError::Other(e) => f.write_str(e),
        }
    }
}

fn recv_env(ws: &dyn WsConn) -> Result<Envelope, LoginError> {
    loop {
        let m = ws
            .recv()
            .map_err(LoginError::Other)?
            .ok_or_else(|| LoginError::Other("server closed the connection".into()))?;
        match decode_signaling(&m) {
            Ok(Decoded::Known(e)) => return Ok(e),
            Ok(Decoded::Unknown { .. }) => {}
            Err(e) => return Err(LoginError::Other(e.to_string())),
        }
    }
}

/// Wall clock in ms (heartbeat `Ping.t`).
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

impl Signal {
    /// Pull mode: messages are read with [Signal::recv].
    pub fn connect(
        c: &Client,
        server: &str,
        ident: &dyn LoginIdentity,
        device_id: DeviceId,
    ) -> Result<Signal, LoginError> {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let sink: Sink = Arc::new(move |e| {
            if let Some(e) = e {
                let _ = tx.lock().unwrap_or_else(|p| p.into_inner()).send(e);
            }
        });
        let mut s = Self::connect_with_sink(c, server, ident, device_id, sink)?;
        s.rx = Some(rx);
        Ok(s)
    }

    /// Push mode: every message (and the final None) goes to sink on the reader thread.
    pub fn connect_with_sink(
        c: &Client,
        server: &str,
        ident: &dyn LoginIdentity,
        device_id: DeviceId,
        sink: Sink,
    ) -> Result<Signal, LoginError> {
        let ws = c.transport.ws_connect(server).map_err(|e| match e {
            WsConnectError::RateLimited => {
                LoginError::Other("rate limited by the server, try again later".into())
            }
            WsConnectError::Other(e) => LoginError::Other(e),
        })?;
        let shared = Arc::new(Shared {
            ws,
            send_lock: Mutex::new(()),
            next_id: AtomicU64::new(1),
            heard: Mutex::new((0, Instant::now())),
            heard_cv: Condvar::new(),
        });
        let o = |e: String| LoginError::Other(e);
        let comp = ident.companion();
        shared
            .send(Body::Hello(sig::Hello {
                client_ver: c.hooks.client_ver(),
                proto_ver: Some(PROTO_VERSION.into()),
                device_id: device_id.get(),
                resume_token: Vec::new(),
                presence_visible: c.hooks.presence_visible(),
                ui_role: c.hooks.ui_role(),
                companion_pub: comp
                    .as_ref()
                    .map(|_| ident.signing().verifying_key().to_bytes().to_vec())
                    .unwrap_or_default(),
                companion_expires: comp.as_ref().map_or(0, |c| c.expires),
                companion_sig: comp.as_ref().map(|c| c.sig.clone()).unwrap_or_default(),
                hw_hint: c.hooks.hw_hint(server),
            }))
            .map_err(o)?;
        let mut env = recv_env(shared.ws.as_ref())?;
        if let Some(Body::Challenge(ch)) = &env.body {
            let s = ident
                .signing()
                .sign(&auth::auth_payload(&ch.nonce, device_id.get()));
            shared
                .send(Body::Auth(sig::Auth {
                    sig: s.to_bytes().to_vec(),
                }))
                .map_err(o)?;
            env = recv_env(shared.ws.as_ref())?;
        }
        let welcome = match env.body {
            Some(Body::Welcome(w)) => w,
            Some(Body::Error(e)) if e.code == Code::NotFound as i32 => {
                return Err(LoginError::Unregistered);
            }
            Some(Body::Error(e)) => {
                return Err(LoginError::Other(format!("login refused: {}", e.message)));
            }
            other => {
                return Err(LoginError::Other(format!(
                    "unexpected login reply {other:?}"
                )));
            }
        };

        // 1.9: relay nodes to measure; measured in the background and
        // reported (NodeReport) so connects can pick with both sides' RTTs.
        c.hooks.set_relay_nodes(server, welcome.relay_nodes.clone());
        let (nstop_tx, nstop_rx) = mpsc::channel::<()>();
        let nshared = Arc::clone(&shared);
        let nhooks = Arc::clone(&c.hooks);
        let has_nodes = !welcome.relay_nodes.is_empty();
        let nodes_thread = std::thread::Builder::new()
            .name("signal-nodes".into())
            .spawn(move || {
                if !has_nodes {
                    return;
                }
                loop {
                    if let Some(rtts) = nhooks.refresh_nodes()
                        && nshared
                            .send(Body::NodeReport(sig::NodeReport { rtts }))
                            .is_err()
                    {
                        break;
                    }
                    match nstop_rx.recv_timeout(Duration::from_secs(10)) {
                        Err(RecvTimeoutError::Timeout) => {}
                        _ => break,
                    }
                }
            })
            .map_err(|e| LoginError::Other(e.to_string()))?;
        let reader = Arc::clone(&shared);
        let rx_thread = std::thread::Builder::new()
            .name("signal-rx".into())
            .spawn(move || {
                loop {
                    match recv_env(reader.ws.as_ref()) {
                        Ok(e) => {
                            reader.note_heard();
                            if !matches!(e.body, Some(Body::Pong(_))) {
                                sink(Some(e));
                            }
                        }
                        Err(reason) => {
                            tracing::info!(%reason, "signaling connection closed");
                            break;
                        }
                    }
                }
                sink(None);
            })
            .map_err(|e| LoginError::Other(e.to_string()))?;
        let pinger = Arc::clone(&shared);
        let every = Duration::from_secs(u64::from(welcome.heartbeat_s.clamp(5, 60)));
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let ping_thread = std::thread::Builder::new()
            .name("signal-ping".into())
            .spawn(move || {
                // Sleeps until the next heartbeat or until the Signal is dropped.
                while let Err(RecvTimeoutError::Timeout) = stop_rx.recv_timeout(every) {
                    let quiet = pinger.since_heard();
                    if is_silent(quiet, every) {
                        tracing::warn!(
                            quiet_s = quiet.as_secs(),
                            "the server stopped answering: closing the signaling connection"
                        );
                        // Wakes the reader, which reports the loss.
                        pinger.ws.close();
                        break;
                    }
                    if pinger.send(Body::Ping(sig::Ping { t: now_ms() })).is_err() {
                        break;
                    }
                }
            })
            .map_err(|e| LoginError::Other(e.to_string()))?;
        Ok(Signal {
            shared,
            rx: None,
            stop_ping: Some(stop_tx),
            stop_nodes: Some(nstop_tx),
            threads: vec![rx_thread, ping_thread, nodes_thread],
            hooks: Arc::clone(&c.hooks),
            welcome,
            device_id,
        })
    }

    pub fn send(&self, body: Body) -> Result<u64, String> {
        self.shared.send(body)
    }

    /// Next message other than Pong, or `None` on timeout / disconnect.
    pub fn recv(&self, timeout: Duration) -> Result<Option<Envelope>, String> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let Some(rx) = &self.rx else {
                return Err("signal is in push mode".into());
            };
            match rx.recv_timeout(left) {
                Ok(Envelope {
                    body: Some(Body::Pong(_)),
                    ..
                }) => continue,
                Ok(e) => return Ok(Some(e)),
                Err(RecvTimeoutError::Timeout) => return Ok(None),
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("signaling connection lost".into());
                }
            }
        }
    }

    /// Asks the server for a Pong and waits for any message: `false` = this
    /// connection is dead, log in again. For callers that kept a Signal for a
    /// long time (a phone app back from the background).
    pub fn check_alive(&self, timeout: Duration) -> bool {
        if self.threads.first().is_none_or(|rx| rx.is_finished()) {
            return false;
        }
        let guard = self.shared.heard.lock().unwrap_or_else(|e| e.into_inner());
        let before = guard.0;
        drop(guard);
        if self.send(Body::Ping(sig::Ping { t: now_ms() })).is_err() {
            return false;
        }
        let guard = self.shared.heard.lock().unwrap_or_else(|e| e.into_inner());
        let (guard, _) = self
            .shared
            .heard_cv
            .wait_timeout_while(guard, timeout, |h| h.0 == before)
            .unwrap_or_else(|e| e.into_inner());
        guard.0 != before
    }

    /// Threads still running (diagnostics, tests).
    pub fn threads_running(&self) -> usize {
        self.threads.iter().filter(|t| !t.is_finished()).count()
    }
}

impl Drop for Signal {
    /// Closes the WebSocket and waits (at most 3 s) for the reader and the
    /// heartbeat thread. Returning from `main` while the reader was still
    /// inside the transport (TLS teardown of the closed socket) let process
    /// exit race the transport's own cleanup (WinHTTP: the process died with
    /// 0xC000000D in KERNELBASE right after "connect ... failed").
    fn drop(&mut self) {
        self.shared.ws.close();
        drop(self.stop_ping.take());
        drop(self.stop_nodes.take());
        let deadline = Instant::now() + Duration::from_secs(3);
        for t in std::mem::take(&mut self.threads) {
            while !t.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            if t.is_finished() {
                let _ = t.join();
            }
        }
    }
}

/// Logs in (push mode when `sink` is given), registering first when needed
/// (or again when the server lost the ID).
pub fn login_with(
    c: &Client,
    server: &str,
    ident: &mut dyn LoginIdentity,
    sink: Option<Sink>,
) -> Result<Signal, String> {
    let connect = |ident: &dyn LoginIdentity, id| match &sink {
        Some(s) => Signal::connect_with_sink(c, server, ident, id, Arc::clone(s)),
        None => Signal::connect(c, server, ident, id),
    };
    let id = ensure_registered(c, server, ident)?;
    match connect(ident, id) {
        Ok(s) => Ok(s),
        // A companion never registers: the service owns the ID.
        Err(LoginError::Unregistered) if ident.companion().is_some() => {
            Err("the service's ID is not known to the server".into())
        }
        Err(LoginError::Unregistered) => {
            tracing::warn!(%id, "server does not know this ID; registering again");
            ident.set_device_id(None);
            let id = ensure_registered(c, server, ident)?;
            connect(ident, id).map_err(|e| e.to_string())
        }
        Err(e) => Err(e.to_string()),
    }
}

// ---------------------------------------------------------------- connect

pub fn reject_reason(r: i32) -> &'static str {
    match connect_reject::Reason::try_from(r) {
        Ok(connect_reject::Reason::Offline) => "the remote device is offline",
        Ok(connect_reject::Reason::Declined) => "declined by the remote side",
        Ok(connect_reject::Reason::Busy) => "the remote device is busy",
        Ok(connect_reject::Reason::RateLimited) => "rate limited",
        Ok(connect_reject::Reason::IncompatibleVersion) => "incompatible versions",
        Ok(connect_reject::Reason::Timeout) => "the remote device did not answer",
        Ok(connect_reject::Reason::Cancelled) => "cancelled",
        _ => "rejected",
    }
}

/// A `ConnectReject` for the request `rq` in progress: refused at once (the
/// reply's envelope ID, no token) or later (this session's token). Anything
/// else is left over from an earlier attempt on the same connection.
fn reject_is_ours(
    env_id: u64,
    r: &sig::ConnectReject,
    rq: u64,
    ack: Option<&sig::ConnectAck>,
) -> bool {
    env_id == rq || ack.is_some_and(|a| a.session_token == r.session_token)
}

/// Outcome of a connect-by-ID signaling handshake.
#[derive(Debug)]
pub struct ConnectOutcome {
    pub setup: Duration,
    pub remote_candidates: Vec<Candidate>,
    pub session_token: Vec<u8>,
    pub relay: Option<sig::RelayInfo>,
}

/// Controller side: ConnectRequest -> ConnectAck (token, relay) -> ConnectAnswer (host candidates).
pub fn connect_to(
    s: &Signal,
    target: DeviceId,
    noise_pub: Vec<u8>,
    candidates: Vec<Candidate>,
    timeout: Duration,
) -> Result<ConnectOutcome, String> {
    let t0 = Instant::now();
    let rq = s.send(Body::ConnectRequest(sig::ConnectRequest {
        target_id: target.get(),
        noise_pub,
        candidates,
        caps: vec!["session.v1".into()],
        node_rtts: s.hooks.connect_node_rtts(),
    }))?;
    let mut ack: Option<sig::ConnectAck> = None;
    let mut remote = Vec::new();
    loop {
        let left = timeout.saturating_sub(t0.elapsed());
        let Some(e) = s.recv(left)? else {
            return Err("timed out waiting for the remote side".into());
        };
        match e.body {
            Some(Body::ConnectAck(a)) if e.id == rq => ack = Some(a),
            Some(Body::Error(err)) if e.id == rq => {
                return Err(if err.retry_after_ms > 0 {
                    format!(
                        "{} (retry in {} s)",
                        err.message,
                        err.retry_after_ms.div_ceil(1000)
                    )
                } else {
                    err.message
                });
            }
            Some(Body::ConnectReject(r)) if reject_is_ours(e.id, &r, rq, ack.as_ref()) => {
                return Err(reject_reason(r.reason).into());
            }
            Some(Body::CandidateUpdate(c))
                if ack
                    .as_ref()
                    .is_some_and(|a| a.session_token == c.session_token) =>
            {
                remote.extend(c.candidate);
            }
            Some(Body::ConnectAnswer(a))
                if ack.as_ref().map(|k| k.session_token.as_slice())
                    == Some(a.session_token.as_slice()) =>
            {
                remote.extend(a.candidates);
                let ack = ack.take().unwrap_or_default();
                return Ok(ConnectOutcome {
                    setup: t0.elapsed(),
                    remote_candidates: remote,
                    session_token: ack.session_token,
                    relay: ack.relay,
                });
            }
            _ => {}
        }
    }
}

/// Host side: `on_request` decides on each IncomingRequest (answer candidates,
/// or `None` = busy) until `until` passes; `on_event` gets one line per event.
pub fn serve_incoming(
    s: &Signal,
    until: Option<Instant>,
    mut on_request: impl FnMut(&sig::IncomingRequest) -> Option<Vec<Candidate>>,
    mut on_event: impl FnMut(String),
) -> Result<(), String> {
    loop {
        let wait = match until {
            Some(u) => {
                let left = u.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    return Ok(());
                }
                left.min(Duration::from_secs(1))
            }
            None => Duration::from_secs(1),
        };
        let Some(e) = s.recv(wait)? else { continue };
        match e.body {
            Some(Body::IncomingRequest(r)) => {
                let from = DeviceId::from_u32(r.from_id)
                    .map_or_else(|_| r.from_id.to_string(), |d| d.to_string());
                match on_request(&r) {
                    Some(candidates) => {
                        on_event(format!("incoming request from {from}"));
                        s.send(Body::ConnectAnswer(sig::ConnectAnswer {
                            session_token: r.session_token,
                            candidates,
                        }))?;
                    }
                    None => {
                        on_event(format!("busy: rejected a request from {from}"));
                        s.send(Body::ConnectReject(sig::ConnectReject {
                            session_token: r.session_token,
                            reason: connect_reject::Reason::Busy as i32,
                        }))?;
                    }
                }
            }
            Some(Body::ConnectReject(r)) => {
                on_event(format!("request ended: {}", reject_reason(r.reason)))
            }
            Some(Body::Error(err)) => on_event(format!("server error: {}", err.message)),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Condvar;

    #[test]
    fn register_url_mapping() {
        assert_eq!(
            register_url("wss://example.org/archdesk/ws").unwrap(),
            "https://example.org/archdesk/api/v1/register"
        );
        assert!(register_url("ftp://x/ws").is_err());
    }

    /// A scripted server: answers Hello with a Challenge and a correct Auth
    /// with Welcome; records what the client sent.
    #[derive(Default)]
    struct Fake {
        inbox: Mutex<(VecDeque<Vec<u8>>, bool)>,
        cv: Condvar,
        sent: Mutex<Vec<Envelope>>,
        key: Mutex<Option<ed25519_dalek::VerifyingKey>>,
        id: Mutex<u32>,
        /// Answers Ping with Pong (false = a dead network: nothing comes back).
        pongs: std::sync::atomic::AtomicBool,
    }

    impl Fake {
        fn push(&self, id: u64, b: Body) {
            let mut g = self.inbox.lock().unwrap();
            g.0.push_back(encode_signaling(id, b));
            self.cv.notify_all();
        }
    }

    struct Conn(Arc<Fake>);

    impl WsConn for Conn {
        fn send(&self, data: &[u8]) -> Result<(), String> {
            // A closed connection takes nothing (it used to answer a Ping).
            if self.0.inbox.lock().unwrap().1 {
                return Err("closed".into());
            }
            let Ok(Decoded::Known(e)) = decode_signaling(data) else {
                return Err("bad envelope".into());
            };
            match &e.body {
                Some(Body::Hello(_)) => self
                    .0
                    .push(1, Body::Challenge(sig::Challenge { nonce: vec![7; 32] })),
                Some(Body::Auth(a)) => {
                    let k = self.0.key.lock().unwrap().unwrap();
                    let s = ed25519_dalek::Signature::from_slice(&a.sig).unwrap();
                    let ok = k
                        .verify_strict(
                            &auth::auth_payload(&[7; 32], *self.0.id.lock().unwrap()),
                            &s,
                        )
                        .is_ok();
                    self.0.push(
                        2,
                        if ok {
                            Body::Welcome(sig::Welcome {
                                heartbeat_s: 25,
                                ..Default::default()
                            })
                        } else {
                            Body::Error(sig::Error {
                                message: "bad signature".into(),
                                ..Default::default()
                            })
                        },
                    );
                }
                Some(Body::Ping(p)) if self.0.pongs.load(Ordering::Relaxed) => {
                    self.0.push(e.id, Body::Pong(sig::Pong { t: p.t }));
                }
                // A late reject of an earlier attempt, then this one succeeds.
                Some(Body::ConnectRequest(_)) => {
                    let late = |token: Vec<u8>| {
                        Body::ConnectReject(sig::ConnectReject {
                            session_token: token,
                            reason: connect_reject::Reason::Timeout as i32,
                        })
                    };
                    self.0.push(0, late(vec![1; 16]));
                    self.0.push(
                        e.id,
                        Body::ConnectAck(sig::ConnectAck {
                            session_token: vec![2; 16],
                            ..Default::default()
                        }),
                    );
                    self.0.push(0, late(vec![1; 16]));
                    self.0.push(
                        0,
                        Body::ConnectAnswer(sig::ConnectAnswer {
                            session_token: vec![2; 16],
                            candidates: vec![],
                        }),
                    );
                }
                _ => {}
            }
            self.0.sent.lock().unwrap().push(e);
            Ok(())
        }
        fn recv(&self) -> Result<Option<Vec<u8>>, String> {
            let mut g = self.0.inbox.lock().unwrap();
            loop {
                if let Some(m) = g.0.pop_front() {
                    return Ok(Some(m));
                }
                if g.1 {
                    return Ok(None);
                }
                g = self.0.cv.wait(g).unwrap();
            }
        }
        fn close(&self) {
            self.0.inbox.lock().unwrap().1 = true;
            self.0.cv.notify_all();
        }
    }

    struct FakeTransport(Arc<Fake>);

    impl Transport for FakeTransport {
        fn http(&self, _: &str, _: &str, _: &str, _: &[u8]) -> Result<(u16, Vec<u8>), String> {
            Err("no http".into())
        }
        fn ws_connect(&self, _url: &str) -> Result<Box<dyn WsConn>, WsConnectError> {
            Ok(Box::new(Conn(Arc::clone(&self.0))))
        }
    }

    struct H;
    impl Hooks for H {
        fn client_ver(&self) -> String {
            "9.9.9".into()
        }
    }

    struct Id(SigningKey, Option<DeviceId>);
    impl LoginIdentity for Id {
        fn signing(&self) -> &SigningKey {
            &self.0
        }
        fn x25519_pub(&self) -> [u8; 32] {
            [2; 32]
        }
        fn device_id(&self) -> Option<DeviceId> {
            self.1
        }
        fn set_device_id(&mut self, id: Option<DeviceId>) {
            self.1 = id;
        }
        fn save(&self) -> Result<(), String> {
            Ok(())
        }
    }

    /// Logged in to a [`Fake`] server.
    fn logged_in() -> (Arc<Fake>, Signal, DeviceId) {
        let fake = Arc::new(Fake::default());
        let key = SigningKey::from_bytes(&[5; 32]);
        *fake.key.lock().unwrap() = Some(key.verifying_key());
        let c = Client {
            transport: Arc::new(FakeTransport(Arc::clone(&fake))),
            hooks: Arc::new(H),
        };
        let id = DeviceId::from_payload(12_345_678).unwrap();
        *fake.id.lock().unwrap() = id.get();
        let mut ident = Id(key, Some(id));
        let s = login_with(&c, "ws://127.0.0.1:1/ws", &mut ident, None).unwrap();
        (fake, s, id)
    }

    /// A kept connection is checked before it is reused: answered = alive,
    /// silent (network changed) or closed = dead.
    #[test]
    fn check_alive_needs_an_answer() {
        let (fake, s, _) = logged_in();
        fake.pongs.store(true, Ordering::Relaxed);
        assert!(s.check_alive(Duration::from_secs(5)));
        fake.pongs.store(false, Ordering::Relaxed);
        assert!(!s.check_alive(Duration::from_millis(100)));
        fake.pongs.store(true, Ordering::Relaxed);
        assert!(s.check_alive(Duration::from_secs(5)), "answers again");
        Conn(Arc::clone(&fake)).close();
        assert!(!s.check_alive(Duration::from_millis(200)));
    }

    #[test]
    fn silence_limit_leaves_room_for_a_lost_heartbeat() {
        let every = Duration::from_secs(25);
        assert!(!is_silent(Duration::from_secs(26), every));
        assert!(!is_silent(Duration::from_secs(51), every));
        assert!(is_silent(Duration::from_secs(56), every));
    }

    /// The reject of an earlier attempt must not fail the current one.
    #[test]
    fn late_reject_of_an_earlier_attempt_is_ignored() {
        let (_fake, s, _) = logged_in();
        let target = DeviceId::from_payload(23_456_789).unwrap();
        let out = connect_to(&s, target, vec![], vec![], Duration::from_secs(5)).unwrap();
        assert_eq!(out.session_token, vec![2; 16]);
        // Ours: the reply's own envelope ID, or this session's token.
        let r = |t: Vec<u8>| sig::ConnectReject {
            session_token: t,
            reason: 0,
        };
        let ack = sig::ConnectAck {
            session_token: vec![2; 16],
            ..Default::default()
        };
        assert!(reject_is_ours(7, &r(vec![]), 7, None));
        assert!(reject_is_ours(0, &r(vec![2; 16]), 7, Some(&ack)));
        assert!(!reject_is_ours(0, &r(vec![1; 16]), 7, Some(&ack)));
        assert!(!reject_is_ours(0, &r(vec![1; 16]), 7, None));
    }

    /// The login handshake over any transport: Hello with the hooks' facts,
    /// the challenge signed by the device key, Welcome, then a clean drop.
    #[test]
    fn login_over_a_custom_transport() {
        let fake = Arc::new(Fake::default());
        let key = SigningKey::from_bytes(&[5; 32]);
        *fake.key.lock().unwrap() = Some(key.verifying_key());
        let c = Client {
            transport: Arc::new(FakeTransport(Arc::clone(&fake))),
            hooks: Arc::new(H),
        };
        let id = DeviceId::from_payload(12_345_678).unwrap();
        *fake.id.lock().unwrap() = id.get();
        let mut ident = Id(key, Some(id));
        let s = login_with(&c, "ws://127.0.0.1:1/ws", &mut ident, None).unwrap();
        assert_eq!(s.device_id, id);
        assert_eq!(s.welcome.heartbeat_s, 25);
        let sent = fake.sent.lock().unwrap().clone();
        assert!(
            matches!(&sent[0].body, Some(Body::Hello(h)) if h.client_ver == "9.9.9" && h.device_id == id.get()),
            "{sent:?}"
        );
        assert!(matches!(&sent[1].body, Some(Body::Auth(_))));
        let t0 = Instant::now();
        drop(s);
        assert!(t0.elapsed() < Duration::from_secs(2));
    }
}
