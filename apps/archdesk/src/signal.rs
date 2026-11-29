//! Minimal signaling client (M3): registration, login, heartbeat, and the
//! connect-by-ID handshake used by the `--my-id`, `--listen` and
//! `--connect` commands. The session UI and transport arrive in M2/M3-P2P.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use archdesk_proto::auth;
use archdesk_proto::codec::{Decoded, decode_signaling, encode_signaling};
use archdesk_proto::signaling::{
    self as sig, Candidate, Envelope, RegisterParams, RegisterRequest, RegisterResponse,
    connect_reject, envelope::Body, error::Code,
};
use archdesk_proto::{DeviceId, PROTO_VERSION};
use ed25519_dalek::Signer;
use prost::Message as _;

use crate::identity::Identity;
use crate::net_win::{self, WebSocket, WsError};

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

/// Registers the identity if it has no ID yet (proof of work, ~1 s) and
/// persists the ID. Idempotent on the server: the same key gets the same ID.
pub fn ensure_registered(
    server: &str,
    ident: &mut Identity,
    path: &Path,
) -> Result<DeviceId, String> {
    if let Some(id) = ident.device_id {
        return Ok(id);
    }
    let url = register_url(server)?;
    // 1.16: hardware hint (salted hash; empty for loopback servers) and the
    // adaptive difficulty for it; one retry when the difficulty rose meanwhile.
    let hint = crate::hw_hint::for_server(server);
    let params_url = if hint.is_empty() {
        url.clone()
    } else {
        format!("{url}?hw={}", crate::hw_hint::hex(&hint))
    };
    let (ed, x) = (ident.ed25519_pub(), ident.x25519_pub());
    let mut attempt = 0;
    let (st, body) = loop {
        attempt += 1;
        let (st, body) = net_win::http(&params_url, "GET", "", &[])?;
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
                .signing
                .sign(&auth::register_payload(&ed, &x))
                .to_bytes()
                .to_vec(),
            pow_nonce: nonce,
            client_ver: env!("CARGO_PKG_VERSION").into(),
            hw_hint: hint.clone(),
        };
        let (st, body) =
            net_win::http(&url, "POST", "application/x-protobuf", &req.encode_to_vec())?;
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
    ident.device_id = Some(id);
    ident.save(path)?;
    tracing::info!(%id, existing = r.existing, "registered");
    Ok(id)
}

struct Shared {
    ws: WebSocket,
    send_lock: Mutex<()>,
    next_id: AtomicU64,
}

impl Shared {
    fn send(&self, body: Body) -> Result<u64, String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let _g = self.send_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.ws.send(&encode_signaling(id, body))?;
        Ok(id)
    }
}

/// Receives every incoming envelope; None once the connection is lost.
pub type Sink = Arc<dyn Fn(Option<Envelope>) + Send + Sync>;

/// `[ui] presence_visible`: show this PC as online to those who look it up
/// (default off). Read at every login.
/// 1.12 `Hello.ui_role` of this process (service: headless, `--tray-agent`:
/// notifier agent, otherwise a window); invitations go to UI logins only.
pub static UI_ROLE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// 1.13: the server forwards `CallInviteAnswer` state 1 (Welcome feature
/// `calls.ack.v1`); older servers would read it as a decline.
pub static SERVER_CALL_ACK: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

pub static PRESENCE_VISIBLE: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// A logged-in signaling connection with a reader thread and a heartbeat.
pub struct Signal {
    shared: Arc<Shared>,
    /// Some when created by [Signal::connect] (pull mode); None with a sink.
    rx: Option<Receiver<Envelope>>,
    /// Dropping it wakes and ends the heartbeat thread (no polling).
    stop_ping: Option<mpsc::Sender<()>>,
    /// Same for the relay-node measurement thread (1.9).
    stop_nodes: Option<mpsc::Sender<()>>,
    /// Reader and heartbeat threads: joined (bounded) on drop, so every
    /// WinHTTP handle is closed before the process may exit.
    threads: Vec<std::thread::JoinHandle<()>>,
    #[allow(dead_code)] // heartbeat/resume info, used by M4N resume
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

fn recv_env(ws: &WebSocket) -> Result<Envelope, LoginError> {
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

impl Signal {
    /// Pull mode: messages are read with [Signal::recv].
    pub fn connect(
        server: &str,
        ident: &Identity,
        device_id: DeviceId,
    ) -> Result<Signal, LoginError> {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let sink: Sink = Arc::new(move |e| {
            if let Some(e) = e {
                let _ = tx.lock().unwrap_or_else(|p| p.into_inner()).send(e);
            }
        });
        let mut s = Self::connect_with_sink(server, ident, device_id, sink)?;
        s.rx = Some(rx);
        Ok(s)
    }

    /// Push mode: every message (and the final None) goes to sink on the reader thread.
    pub fn connect_with_sink(
        server: &str,
        ident: &Identity,
        device_id: DeviceId,
        sink: Sink,
    ) -> Result<Signal, LoginError> {
        let ws = WebSocket::connect(server).map_err(|e| match e {
            WsError::Http(429) => {
                LoginError::Other("rate limited by the server, try again later".into())
            }
            e => LoginError::Other(e.to_string()),
        })?;
        let shared = Arc::new(Shared {
            ws,
            send_lock: Mutex::new(()),
            next_id: AtomicU64::new(1),
        });
        let o = |e: String| LoginError::Other(e);
        shared
            .send(Body::Hello(sig::Hello {
                client_ver: env!("CARGO_PKG_VERSION").into(),
                proto_ver: Some(PROTO_VERSION.into()),
                device_id: device_id.get(),
                resume_token: Vec::new(),
                presence_visible: PRESENCE_VISIBLE.load(std::sync::atomic::Ordering::Relaxed),
                ui_role: UI_ROLE.load(std::sync::atomic::Ordering::Relaxed),
                companion_pub: ident
                    .cert
                    .as_ref()
                    .map(|_| ident.ed25519_pub().to_vec())
                    .unwrap_or_default(),
                companion_expires: ident.cert.as_ref().map_or(0, |c| c.expires),
                companion_sig: ident
                    .cert
                    .as_ref()
                    .map(|c| c.sig.clone())
                    .unwrap_or_default(),
                hw_hint: crate::hw_hint::for_server(server),
            }))
            .map_err(o)?;
        let mut env = recv_env(&shared.ws)?;
        if let Some(Body::Challenge(c)) = &env.body {
            let s = ident
                .signing
                .sign(&auth::auth_payload(&c.nonce, device_id.get()));
            shared
                .send(Body::Auth(sig::Auth {
                    sig: s.to_bytes().to_vec(),
                }))
                .map_err(o)?;
            env = recv_env(&shared.ws)?;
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
        crate::relay_nodes::set_nodes(server, welcome.relay_nodes.clone());
        let (nstop_tx, nstop_rx) = mpsc::channel::<()>();
        let nshared = Arc::clone(&shared);
        let has_nodes = !welcome.relay_nodes.is_empty();
        let nodes_thread = std::thread::Builder::new()
            .name("signal-nodes".into())
            .spawn(move || {
                if !has_nodes {
                    return;
                }
                loop {
                    if let Some(rtts) = crate::relay_nodes::refresh()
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
                while let Ok(e) = recv_env(&reader.ws) {
                    if !matches!(e.body, Some(Body::Pong(_))) {
                        sink(Some(e));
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
                    let t = archdesk_config::now_ms();
                    if pinger.send(Body::Ping(sig::Ping { t })).is_err() {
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
}

impl Drop for Signal {
    /// Closes the WebSocket and waits (at most 3 s) for the reader and the
    /// heartbeat thread. Returning from `main` while the reader was still
    /// inside WinHTTP (TLS teardown of the closed socket) let process exit
    /// race WinHTTP's own cleanup: the process died with 0xC000000D in
    /// KERNELBASE (RaiseException) right after "connect ... failed".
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

/// Threads still running (tests).
#[cfg(test)]
impl Signal {
    fn threads_running(&self) -> usize {
        self.threads.iter().filter(|t| !t.is_finished()).count()
    }
}

/// Logs in, registering first when needed (or again when the server lost the ID).
pub fn login(server: &str, ident: &mut Identity, ident_path: &Path) -> Result<Signal, String> {
    login_with(server, ident, ident_path, None)
}

/// [login] in push mode when sink is given.
pub fn login_with(
    server: &str,
    ident: &mut Identity,
    ident_path: &Path,
    sink: Option<Sink>,
) -> Result<Signal, String> {
    let connect = |ident: &Identity, id| match &sink {
        Some(s) => Signal::connect_with_sink(server, ident, id, Arc::clone(s)),
        None => Signal::connect(server, ident, id),
    };
    let id = ensure_registered(server, ident, ident_path)?;
    match connect(ident, id) {
        Ok(s) => Ok(s),
        // A companion never registers: the service owns the ID.
        Err(LoginError::Unregistered) if ident.cert.is_some() => {
            Err("the service's ID is not known to the server".into())
        }
        Err(LoginError::Unregistered) => {
            tracing::warn!(%id, "server does not know this ID; registering again");
            ident.device_id = None;
            let id = ensure_registered(server, ident, ident_path)?;
            connect(ident, id).map_err(|e| e.to_string())
        }
        Err(e) => Err(e.to_string()),
    }
}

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
        node_rtts: crate::relay_nodes::for_connect(),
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
            Some(Body::ConnectReject(r)) => return Err(reject_reason(r.reason).into()),
            Some(Body::CandidateUpdate(c)) => remote.extend(c.candidate),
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

    #[test]
    fn register_url_mapping() {
        assert_eq!(
            register_url("wss://example.org/archdesk/ws").unwrap(),
            "https://example.org/archdesk/api/v1/register"
        );
        assert_eq!(
            register_url("ws://127.0.0.1:8950/ws/").unwrap(),
            "http://127.0.0.1:8950/api/v1/register"
        );
        assert!(register_url("ftp://x/ws").is_err());
    }

    /// The real client (WinHTTP, DPAPI) against an in-process server on loopback:
    /// register two devices, log in, connect by ID, exchange answer/candidates.
    #[test]
    fn client_against_loopback_server() {
        let dir = std::env::temp_dir().join(format!("archdesk-client-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = archdesk_server::ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            admin_listen: String::new(),
            database: dir.join("server.redb"),
            pow_bits: 8,
            ..Default::default()
        };
        cfg.limits.register_per_ip_per_hour = 100;
        cfg.relay.udp_listen = String::new();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = rt
            .block_on(tokio::net::TcpListener::bind(cfg.listen))
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server = rt.spawn(archdesk_server::run(cfg, listener, async move {
            let _ = stop_rx.await;
        }));
        let url = format!("ws://{addr}/ws");

        let (pa, pb) = (dir.join("a.bin"), dir.join("b.bin"));
        let (mut a, _) = Identity::load_or_create(&pa).unwrap();
        let (mut b, _) = Identity::load_or_create(&pb).unwrap();
        let sa = login(&url, &mut a, &pa).unwrap();
        let sb = login(&url, &mut b, &pb).unwrap();
        let (ida, idb) = (sa.device_id, sb.device_id);
        assert_ne!(ida, idb);
        assert_eq!(sa.welcome.heartbeat_s, 25);
        // The ID survives a reload of the identity file.
        let (a2, created) = Identity::load_or_create(&pa).unwrap();
        assert!(!created);
        assert_eq!(a2.device_id, Some(ida));

        let host = std::thread::spawn(move || {
            let mut events = Vec::new();
            serve_incoming(
                &sb,
                Some(Instant::now() + Duration::from_secs(3)),
                |_| Some(vec![]),
                |e| events.push(e),
            )
            .unwrap();
            events
        });
        let out = connect_to(&sa, idb, vec![], vec![], Duration::from_secs(5)).unwrap();
        assert!(out.setup < Duration::from_secs(3), "{:?}", out.setup);
        let events = host.join().unwrap();
        assert!(
            events
                .iter()
                .any(|e| e.starts_with("incoming request from")),
            "{events:?}"
        );

        // Unknown target -> offline.
        let ghost = DeviceId::from_payload(1).unwrap();
        let err = connect_to(&sa, ghost, vec![], vec![], Duration::from_secs(5)).unwrap_err();
        assert!(err.contains("offline"), "{err}");

        // The failed connect leaves a clean shutdown: dropping the Signal
        // closes the socket and joins both threads (no WinHTTP work left
        // running while the process exits).
        assert_eq!(sa.threads_running(), 2);
        let t0 = Instant::now();
        drop(sa);
        assert!(
            t0.elapsed() < Duration::from_millis(2500),
            "joined in {:?}",
            t0.elapsed()
        );
        let _ = stop_tx.send(());
        rt.block_on(server).unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// P0.1: a service (headless) and its notifier agent (companion login,
    /// `Hello.ui_role` = agent, the real client code) next to an in-process
    /// server: an invitation reaches the agent, not the service; the inviter
    /// sees "ringing" only after the agent confirms it shows it.
    #[test]
    fn agent_companion_login_gets_invitations() {
        use std::sync::atomic::Ordering::Relaxed;
        let dir = std::env::temp_dir().join(format!("archdesk-agent-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = archdesk_server::ServerConfig {
            listen: "127.0.0.1:0".parse().unwrap(),
            admin_listen: String::new(),
            database: dir.join("server.redb"),
            pow_bits: 8,
            ..Default::default()
        };
        cfg.limits.register_per_ip_per_hour = 100;
        cfg.relay.udp_listen = String::new();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = rt
            .block_on(tokio::net::TcpListener::bind(cfg.listen))
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server = rt.spawn(archdesk_server::run(cfg, listener, async move {
            let _ = stop_rx.await;
        }));
        let url = format!("ws://{addr}/ws");
        let wait = |s: &Signal, what: &str, f: &dyn Fn(&Body) -> bool| -> Body {
            let end = std::time::Instant::now() + Duration::from_secs(5);
            while std::time::Instant::now() < end {
                if let Ok(Some(e)) = s.recv(Duration::from_millis(200))
                    && let Some(b) = e.body
                    && f(&b)
                {
                    return b;
                }
            }
            panic!("timed out waiting for {what}");
        };
        // The service: headless login with its own identity.
        let (ps, pi) = (dir.join("svc.bin"), dir.join("inviter.bin"));
        let (mut svc_id, _) = Identity::load_or_create(&ps).unwrap();
        UI_ROLE.store(archdesk_proto::UI_ROLE_HEADLESS, Relaxed);
        let svc = login(&url, &mut svc_id, &ps).unwrap();
        // Its agent: companion certificate issued by the service key.
        let now_s = archdesk_config::now_ms() / 1000;
        let mut comp = crate::identity::companion_issue(&svc_id, None, now_s).unwrap();
        UI_ROLE.store(archdesk_proto::UI_ROLE_AGENT, Relaxed);
        let agent = login(&url, &mut comp, &dir.join("unused.bin")).unwrap();
        assert_eq!(agent.device_id, svc.device_id);
        assert!(agent.welcome.features.iter().any(|f| f == "calls.ack.v1"));
        // The inviter (a window elsewhere) creates a call and invites.
        UI_ROLE.store(archdesk_proto::UI_ROLE_WINDOW, Relaxed);
        let (mut inv_id, _) = Identity::load_or_create(&pi).unwrap();
        let inviter = login(&url, &mut inv_id, &pi).unwrap();
        inviter
            .send(Body::CallCreate(sig::CallCreate {
                name: "Anna".into(),
                static_pub: inv_id.x25519_pub().to_vec(),
                eph_pub: vec![1; 32],
                ..Default::default()
            }))
            .unwrap();
        wait(&inviter, "CallJoined", &|b| {
            matches!(b, Body::CallJoined(_))
        });
        inviter
            .send(Body::CallInvite(sig::CallInvite {
                target_id: svc.device_id.get(),
                ..Default::default()
            }))
            .unwrap();
        let Body::CallInvited(i) = wait(&agent, "the invitation at the agent", &|b| {
            matches!(b, Body::CallInvited(_))
        }) else {
            unreachable!()
        };
        // Not ringing until the agent confirms; then ringing.
        agent
            .send(Body::CallInviteAnswer(sig::CallInviteAnswer {
                call_id: i.call_id.clone(),
                inviter_id: i.from_id,
                state: 1,
                ..Default::default()
            }))
            .unwrap();
        let b = wait(&inviter, "ringing", &|b| {
            matches!(b, Body::CallInviteAnswer(_))
        });
        assert!(
            matches!(&b, Body::CallInviteAnswer(a) if a.state == 1 && a.from_id == svc.device_id.get()),
            "{b:?}"
        );
        // The headless service never got the invitation.
        let mut got = false;
        while let Ok(Some(e)) = svc.recv(Duration::from_millis(100)) {
            got |= matches!(e.body, Some(Body::CallInvited(_)));
        }
        assert!(!got, "the service is not a UI");
        let _ = stop_tx.send(());
        let _ = rt.block_on(server);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
