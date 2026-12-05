//! Signaling client for ArchDesk.exe: the shared logic of `archdesk-signal`
//! (registration with proof of work, login, heartbeat, connect by ID) over
//! WinHTTP (`net_win`), with this app's hooks (version, hardware hint,
//! relay-node measurements, UI role) and its DPAPI identity file.

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use archdesk_proto::DeviceId;
use archdesk_proto::signaling::{self as sig, Candidate, NodeRtt, RelayNode};
use archdesk_signal as core;
use ed25519_dalek::SigningKey;

#[cfg(test)]
use archdesk_proto::signaling::envelope::Body;

use crate::identity::Identity;
use crate::net_win::{self, WebSocket, WsError};

#[cfg(test)]
use archdesk_signal::register_url;
pub use archdesk_signal::{ConnectOutcome, Sink, reject_reason};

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

// ------------------------------------------------------ WinHTTP transport

impl core::WsConn for WebSocket {
    fn send(&self, data: &[u8]) -> Result<(), String> {
        WebSocket::send(self, data)
    }
    fn recv(&self) -> Result<Option<Vec<u8>>, String> {
        WebSocket::recv(self)
    }
    fn close(&self) {
        WebSocket::close(self)
    }
}

struct WinHttp;

impl core::Transport for WinHttp {
    fn http(
        &self,
        url: &str,
        method: &str,
        content_type: &str,
        body: &[u8],
    ) -> Result<(u16, Vec<u8>), String> {
        net_win::http(url, method, content_type, body)
    }
    fn ws_connect(&self, url: &str) -> Result<Box<dyn core::WsConn>, core::WsConnectError> {
        match WebSocket::connect(url) {
            Ok(w) => Ok(Box::new(w)),
            Err(WsError::Http(429)) => Err(core::WsConnectError::RateLimited),
            Err(e) => Err(core::WsConnectError::Other(e.to_string())),
        }
    }
}

/// This app's facts for the shared signaling code.
struct WinHooks;

impl core::Hooks for WinHooks {
    fn client_ver(&self) -> String {
        env!("CARGO_PKG_VERSION").into()
    }
    fn hw_hint(&self, server: &str) -> Vec<u8> {
        crate::hw_hint::for_server(server)
    }
    fn presence_visible(&self) -> bool {
        PRESENCE_VISIBLE.load(std::sync::atomic::Ordering::Relaxed)
    }
    fn ui_role(&self) -> u32 {
        UI_ROLE.load(std::sync::atomic::Ordering::Relaxed)
    }
    fn set_relay_nodes(&self, server: &str, nodes: Vec<RelayNode>) {
        crate::relay_nodes::set_nodes(server, nodes);
    }
    fn refresh_nodes(&self) -> Option<Vec<NodeRtt>> {
        crate::relay_nodes::refresh()
    }
    fn connect_node_rtts(&self) -> Vec<NodeRtt> {
        crate::relay_nodes::for_connect()
    }
}

fn client() -> &'static core::Client {
    static C: OnceLock<core::Client> = OnceLock::new();
    C.get_or_init(|| core::Client {
        transport: Arc::new(WinHttp),
        hooks: Arc::new(WinHooks),
    })
}

/// The DPAPI identity and its file, as the shared code sees them.
struct Stored<'a> {
    ident: &'a mut Identity,
    path: &'a Path,
}

impl core::LoginIdentity for Stored<'_> {
    fn signing(&self) -> &SigningKey {
        &self.ident.signing
    }
    fn x25519_pub(&self) -> [u8; 32] {
        self.ident.x25519_pub()
    }
    fn companion(&self) -> Option<core::Companion> {
        self.ident.cert.as_ref().map(|c| core::Companion {
            expires: c.expires,
            sig: c.sig.clone(),
        })
    }
    fn device_id(&self) -> Option<DeviceId> {
        self.ident.device_id
    }
    fn set_device_id(&mut self, id: Option<DeviceId>) {
        self.ident.device_id = id;
    }
    fn save(&self) -> Result<(), String> {
        self.ident.save(self.path)
    }
}

// ------------------------------------------------------------------- API

/// Registers the identity if it has no ID yet (proof of work, ~1 s) and
/// persists the ID. Idempotent on the server: the same key gets the same ID.
pub fn ensure_registered(
    server: &str,
    ident: &mut Identity,
    path: &Path,
) -> Result<DeviceId, String> {
    core::ensure_registered(client(), server, &mut Stored { ident, path })
}

/// A logged-in signaling connection with a reader thread and a heartbeat
/// (`archdesk_signal::Signal` over WinHTTP).
pub struct Signal(core::Signal);

impl std::ops::Deref for Signal {
    type Target = core::Signal;
    fn deref(&self) -> &core::Signal {
        &self.0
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
    core::login_with(
        client(),
        server,
        &mut Stored {
            ident,
            path: ident_path,
        },
        sink,
    )
    .map(Signal)
}

/// Controller side: ConnectRequest -> ConnectAck (token, relay) -> ConnectAnswer (host candidates).
pub fn connect_to(
    s: &Signal,
    target: DeviceId,
    noise_pub: Vec<u8>,
    candidates: Vec<Candidate>,
    timeout: Duration,
) -> Result<ConnectOutcome, String> {
    core::connect_to(&s.0, target, noise_pub, candidates, timeout)
}

/// Host side: `on_request` decides on each IncomingRequest (answer candidates,
/// or `None` = busy) until `until` passes; `on_event` gets one line per event.
pub fn serve_incoming(
    s: &Signal,
    until: Option<Instant>,
    on_request: impl FnMut(&sig::IncomingRequest) -> Option<Vec<Candidate>>,
    on_event: impl FnMut(String),
) -> Result<(), String> {
    core::serve_incoming(&s.0, until, on_request, on_event)
}

/// Threads still running (tests).
#[cfg(test)]
impl Signal {
    fn threads_running(&self) -> usize {
        self.threads.iter().filter(|t| !t.is_finished()).count()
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
