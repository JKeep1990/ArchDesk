//! Loopback integration tests for registration and signaling (ROADMAP M3):
//! two simulated clients register, log in, see each other's presence,
//! exchange connect request / answer / candidates; rate limits, resume and
//! persistence across a server restart.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use archdesk_proto::auth;
use archdesk_proto::codec::{Decoded, decode_signaling, encode_signaling};
use archdesk_proto::signaling::{
    self as sig, Candidate, Envelope, RegisterParams, RegisterRequest, RegisterResponse, candidate,
    connect_reject, envelope::Body, error::Code,
};
use archdesk_server::{ServerConfig, run};
use ed25519_dalek::{Signer, SigningKey};
use futures_util::{SinkExt, StreamExt};
use prost::Message as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

const T: Duration = Duration::from_secs(5);

fn tmp_db() -> PathBuf {
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    let d = std::env::temp_dir().join(format!("archdesk-sig-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d.join("db.redb")
}

fn test_cfg(db: PathBuf) -> ServerConfig {
    let mut c = ServerConfig {
        listen: "127.0.0.1:0".parse().unwrap(),
        admin_listen: String::new(),
        database: db,
        pow_bits: 8,
        shutdown_grace_secs: 2,
        ..ServerConfig::default()
    };
    c.limits.register_per_ip_per_hour = 100;
    c.limits.register_burst = 100;
    c.relay.udp_listen = String::new();
    // Fixed difficulty (the adaptive PoW has its own tests).
    c.abuse.pow_max_extra_bits = 0;
    // The simulated nginx proves itself with the shared secret (audit #2).
    c.proxy_secret_file = proxy_secret_file();
    c
}

/// Test-only proxy secret (what the simulated nginx sends in `X-ArchDesk-Proxy`).
const TEST_PROXY_SECRET: &str = "test-proxy-secret-0123456789abcdef0123456789abcdef";

/// A temp file holding `TEST_PROXY_SECRET` (same content for every test).
fn proxy_secret_file() -> String {
    let p = std::env::temp_dir().join(format!("archdesk-sig-proxy-{}.secret", std::process::id()));
    std::fs::write(&p, TEST_PROXY_SECRET).unwrap();
    p.to_string_lossy().into_owned()
}

struct TestServer {
    addr: SocketAddr,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<std::io::Result<()>>,
}

async fn start(cfg: ServerConfig) -> TestServer {
    let listener = TcpListener::bind(cfg.listen).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = oneshot::channel::<()>();
    let task = tokio::spawn(run(cfg, listener, async move {
        let _ = rx.await;
    }));
    TestServer {
        addr,
        stop: Some(tx),
        task,
    }
}

impl TestServer {
    async fn stop(mut self) {
        let _ = self.stop.take().unwrap().send(());
        tokio::time::timeout(Duration::from_secs(10), self.task)
            .await
            .expect("server did not stop")
            .unwrap()
            .unwrap();
    }
}

/// Raw HTTP/1.1 request; `xff` simulates nginx's X-Forwarded-For.
async fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    xff: &str,
    body: &[u8],
) -> (u16, Vec<u8>) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nX-ArchDesk-Proxy: {TEST_PROXY_SECRET}\r\nX-Forwarded-For: {xff}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).await.unwrap();
    s.write_all(body).await.unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let split = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let status = std::str::from_utf8(&buf[9..12]).unwrap().parse().unwrap();
    (status, buf[split + 4..].to_vec())
}

struct Ident {
    sk: SigningKey,
    x: [u8; 32],
}

impl Ident {
    fn new() -> Ident {
        let mut s = [0u8; 32];
        let mut x = [0u8; 32];
        getrandom::fill(&mut s).unwrap();
        getrandom::fill(&mut x).unwrap();
        Ident {
            sk: SigningKey::from_bytes(&s),
            x,
        }
    }
    fn ed(&self) -> [u8; 32] {
        self.sk.verifying_key().to_bytes()
    }
}

/// Registers; returns the ID or the HTTP status of the refusal.
async fn register(addr: SocketAddr, id: &Ident, xff: &str) -> Result<(u32, bool), u16> {
    let (st, body) = http(addr, "GET", "/api/v1/register", xff, b"").await;
    assert_eq!(st, 200);
    let bits = RegisterParams::decode(body.as_slice()).unwrap().pow_bits;
    assert_eq!(bits, 8);
    let ed = id.ed();
    let req = RegisterRequest {
        ed25519_pub: ed.to_vec(),
        x25519_pub: id.x.to_vec(),
        sig: id
            .sk
            .sign(&auth::register_payload(&ed, &id.x))
            .to_bytes()
            .to_vec(),
        pow_nonce: auth::pow_solve(&ed, &id.x, bits, 0),
        client_ver: "test".into(),
        hw_hint: Vec::new(),
    };
    let (st, body) = http(addr, "POST", "/api/v1/register", xff, &req.encode_to_vec()).await;
    if st != 200 {
        return Err(st);
    }
    let r = RegisterResponse::decode(body.as_slice()).unwrap();
    Ok((r.device_id, r.existing))
}

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Client {
    ws: Ws,
    next: u64,
}

impl Client {
    async fn open(addr: SocketAddr, xff: &str) -> Result<Client, u16> {
        let mut req = format!("ws://{addr}/ws").into_client_request().unwrap();
        req.headers_mut()
            .insert("x-forwarded-for", xff.parse().unwrap());
        req.headers_mut()
            .insert("x-archdesk-proxy", TEST_PROXY_SECRET.parse().unwrap());
        match tokio_tungstenite::connect_async(req).await {
            Ok((ws, _)) => Ok(Client { ws, next: 1 }),
            Err(tokio_tungstenite::tungstenite::Error::Http(r)) => Err(r.status().as_u16()),
            Err(e) => panic!("ws connect: {e}"),
        }
    }

    async fn send(&mut self, body: Body) -> u64 {
        let id = self.next;
        self.next += 1;
        self.ws
            .send(Message::Binary(encode_signaling(id, body).into()))
            .await
            .unwrap();
        id
    }

    async fn recv(&mut self) -> Envelope {
        loop {
            let m = tokio::time::timeout(T, self.ws.next())
                .await
                .expect("timed out waiting for a message")
                .expect("stream ended")
                .expect("ws error");
            if let Message::Binary(b) = m {
                match decode_signaling(&b).unwrap() {
                    Decoded::Known(e) => return e,
                    Decoded::Unknown { .. } => panic!("unknown message"),
                }
            }
        }
    }

    /// True when nothing arrives within `d`.
    async fn quiet(&mut self, d: Duration) -> bool {
        tokio::time::timeout(d, self.ws.next()).await.is_err()
    }

    /// Hello -> Challenge -> Auth -> Welcome (or resume). Returns the Welcome.
    async fn login(
        &mut self,
        ident: &Ident,
        device_id: u32,
        resume: &[u8],
    ) -> Result<sig::Welcome, sig::Error> {
        self.send(Body::Hello(sig::Hello {
            client_ver: "test".into(),
            proto_ver: Some(archdesk_proto::PROTO_VERSION.into()),
            device_id,
            resume_token: resume.to_vec(),
            presence_visible: true,
            ..Default::default()
        }))
        .await;
        let mut e = self.recv().await;
        if let Some(Body::Challenge(c)) = &e.body {
            let s = ident.sk.sign(&auth::auth_payload(&c.nonce, device_id));
            self.send(Body::Auth(sig::Auth {
                sig: s.to_bytes().to_vec(),
            }))
            .await;
            e = self.recv().await;
        }
        match e.body {
            Some(Body::Welcome(w)) => Ok(w),
            Some(Body::Error(err)) => Err(err),
            o => panic!("unexpected {o:?}"),
        }
    }
}

async fn online(addr: SocketAddr, xff: &str) -> (Ident, u32, Client, sig::Welcome) {
    let ident = Ident::new();
    let (id, existing) = register(addr, &ident, xff).await.unwrap();
    assert!(!existing);
    let mut c = Client::open(addr, xff).await.unwrap();
    let w = c.login(&ident, id, &[]).await.unwrap();
    (ident, id, c, w)
}

fn cand(addr: &str) -> Candidate {
    Candidate {
        kind: candidate::Kind::Host as i32,
        addr: addr.into(),
        priority: 1,
    }
}

/// 1.16 registration with an optional hardware hint (`?hw=` + field);
/// solves whatever difficulty the server asks. Returns (status, body, bits).
async fn register_hw(
    addr: SocketAddr,
    id: &Ident,
    xff: &str,
    hw: Option<[u8; 32]>,
) -> (u16, Vec<u8>, u32) {
    let q = hw.map_or(String::new(), |h| {
        format!(
            "?hw={}",
            h.iter().map(|b| format!("{b:02x}")).collect::<String>()
        )
    });
    let (st, body) = http(addr, "GET", &format!("/api/v1/register{q}"), xff, b"").await;
    assert_eq!(st, 200);
    let bits = RegisterParams::decode(body.as_slice()).unwrap().pow_bits;
    let ed = id.ed();
    let req = RegisterRequest {
        ed25519_pub: ed.to_vec(),
        x25519_pub: id.x.to_vec(),
        sig: id
            .sk
            .sign(&auth::register_payload(&ed, &id.x))
            .to_bytes()
            .to_vec(),
        pow_nonce: auth::pow_solve(&ed, &id.x, bits, 0),
        client_ver: "test".into(),
        hw_hint: hw.map(|h| h.to_vec()).unwrap_or_default(),
    };
    let (st, body) = http(addr, "POST", "/api/v1/register", xff, &req.encode_to_vec()).await;
    (st, body, bits)
}

/// Open registration under the anti-abuse rules: per-machine cap (hint),
/// PoW that rises with repeated registrations and for unverified clients,
/// too little work refused, the capability in Welcome, the hint at login.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn open_registration_abuse_limits_over_http() {
    let mut cfg = test_cfg(tmp_db());
    cfg.abuse.pow_max_extra_bits = 4;
    cfg.abuse.register_per_hw_per_hour = 2;
    let srv = start(cfg).await;
    let hw = [0x5a; 32];
    let first = Ident::new();
    let (st, body, b1) = register_hw(srv.addr, &first, "198.51.100.10", Some(hw)).await;
    assert_eq!((st, b1), (200, 8));
    let id1 = RegisterResponse::decode(body.as_slice()).unwrap().device_id;
    let (st, _, b2) = register_hw(srv.addr, &Ident::new(), "198.51.100.10", Some(hw)).await;
    assert_eq!(st, 200);
    assert!(
        b2 > b1,
        "PoW rises with repeated registrations ({b1} -> {b2})"
    );
    let (st, body, _) = register_hw(srv.addr, &Ident::new(), "198.51.100.10", Some(hw)).await;
    assert_eq!(st, 429);
    let e = sig::Error::decode(body.as_slice()).unwrap();
    assert!(e.message.contains("per-machine"), "{}", e.message);
    assert!(e.retry_after_ms > 0);
    // A known key still gets its ID back.
    let (st, body, _) = register_hw(srv.addr, &first, "198.51.100.10", Some(hw)).await;
    assert_eq!(st, 200);
    assert_eq!(
        RegisterResponse::decode(body.as_slice()).unwrap().device_id,
        id1
    );
    // Unverified (old client, no hint): one extra bit.
    let (st, _, b) = register_hw(srv.addr, &Ident::new(), "192.0.2.77", None).await;
    assert_eq!((st, b), (200, 9));
    // Too little work without a prior GET: refused.
    let i = Ident::new();
    let ed = i.ed();
    let req = RegisterRequest {
        ed25519_pub: ed.to_vec(),
        x25519_pub: i.x.to_vec(),
        sig: i
            .sk
            .sign(&auth::register_payload(&ed, &i.x))
            .to_bytes()
            .to_vec(),
        pow_nonce: (0..)
            .find(|n| auth::pow_zero_bits(&ed, &i.x, *n) == 8)
            .unwrap(),
        client_ver: String::new(),
        hw_hint: Vec::new(),
    };
    let (st, body) = http(
        srv.addr,
        "POST",
        "/api/v1/register",
        "203.0.113.200",
        &req.encode_to_vec(),
    )
    .await;
    assert_eq!(st, 403);
    assert!(
        sig::Error::decode(body.as_slice())
            .unwrap()
            .message
            .contains("proof of work")
    );
    // Login with a hint; the server announces the capability.
    let mut c = Client::open(srv.addr, "198.51.100.10").await.unwrap();
    c.send(Body::Hello(sig::Hello {
        proto_ver: Some(archdesk_proto::PROTO_VERSION.into()),
        device_id: id1,
        hw_hint: hw.to_vec(),
        ..Default::default()
    }))
    .await;
    let Some(Body::Challenge(ch)) = c.recv().await.body else {
        panic!("challenge expected")
    };
    c.send(Body::Auth(sig::Auth {
        sig: first
            .sk
            .sign(&auth::auth_payload(&ch.nonce, id1))
            .to_bytes()
            .to_vec(),
    }))
    .await;
    match c.recv().await.body {
        Some(Body::Welcome(w)) => assert!(w.features.iter().any(|f| f == "abuse.hw.v1")),
        o => panic!("{o:?}"),
    }
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_clients_full_signaling_flow() {
    let srv = start(test_cfg(tmp_db())).await;
    let (_ia, a, mut ca, wa) = online(srv.addr, "203.0.113.1").await;
    let (_ib, b, mut cb, _) = online(srv.addr, "203.0.113.2").await;
    assert_ne!(a, b);
    assert!(archdesk_proto::DeviceId::from_u32(a).is_ok());
    assert_eq!(wa.heartbeat_s, 25);
    assert_eq!(wa.resume_token.len(), 32);

    // Keepalive.
    let pid = ca.send(Body::Ping(sig::Ping { t: 77 })).await;
    let e = ca.recv().await;
    assert_eq!((e.id, e.body), (pid, Some(Body::Pong(sig::Pong { t: 77 }))));

    // Presence.
    let other = archdesk_proto::DeviceId::from_payload(4242).unwrap().get();
    let q = ca
        .send(Body::PresenceQuery(sig::PresenceQuery {
            ids: vec![b, other, a],
        }))
        .await;
    let e = ca.recv().await;
    assert_eq!(e.id, q);
    match e.body {
        Some(Body::PresenceReply(r)) => assert_eq!(r.online, vec![b, a]),
        o => panic!("{o:?}"),
    }

    // Offer: A -> B.
    let rq = ca
        .send(Body::ConnectRequest(sig::ConnectRequest {
            target_id: b,
            noise_pub: vec![5; 32],
            candidates: vec![cand("192.168.1.2:5000")],
            caps: vec!["video.h264".into()],
            ..Default::default()
        }))
        .await;
    let e = ca.recv().await;
    assert_eq!(e.id, rq);
    let token = match e.body {
        Some(Body::ConnectAck(ack)) => {
            assert_eq!(ack.target_id, b);
            ack.session_token
        }
        o => panic!("{o:?}"),
    };
    match cb.recv().await.body {
        Some(Body::IncomingRequest(inc)) => {
            assert_eq!(inc.from_id, a);
            assert_eq!(inc.session_token, token);
            assert_eq!(inc.noise_pub, vec![5; 32]);
            assert_eq!(inc.candidates[0].addr, "192.168.1.2:5000");
        }
        o => panic!("{o:?}"),
    }

    // Trickle from the controller before the answer.
    ca.send(Body::CandidateUpdate(sig::CandidateUpdate {
        session_token: token.clone(),
        candidate: Some(cand("198.51.100.7:6000")),
    }))
    .await;
    match cb.recv().await.body {
        Some(Body::CandidateUpdate(u)) => {
            assert_eq!(u.candidate.unwrap().addr, "198.51.100.7:6000")
        }
        o => panic!("{o:?}"),
    }

    // Answer: B -> A.
    cb.send(Body::ConnectAnswer(sig::ConnectAnswer {
        session_token: token.clone(),
        candidates: vec![cand("10.0.0.9:7000")],
    }))
    .await;
    match ca.recv().await.body {
        Some(Body::ConnectAnswer(ans)) => {
            assert_eq!(ans.session_token, token);
            assert_eq!(ans.candidates[0].addr, "10.0.0.9:7000");
        }
        o => panic!("{o:?}"),
    }
    // A second answer is refused.
    let dup = cb
        .send(Body::ConnectAnswer(sig::ConnectAnswer {
            session_token: token.clone(),
            candidates: vec![],
        }))
        .await;
    let e = cb.recv().await;
    assert_eq!(e.id, dup);
    assert!(matches!(e.body, Some(Body::Error(ref x)) if x.code == Code::NotFound as i32));

    // Trickle host -> controller.
    cb.send(Body::CandidateUpdate(sig::CandidateUpdate {
        session_token: token.clone(),
        candidate: Some(cand("10.0.0.9:7001")),
    }))
    .await;
    assert!(matches!(
        ca.recv().await.body,
        Some(Body::CandidateUpdate(_))
    ));

    // A third party cannot inject into the session.
    let (_ic, _c, mut cc, _) = online(srv.addr, "203.0.113.3").await;
    let inj = cc
        .send(Body::CandidateUpdate(sig::CandidateUpdate {
            session_token: token.clone(),
            candidate: Some(cand("6.6.6.6:1")),
        }))
        .await;
    let e = cc.recv().await;
    assert_eq!(e.id, inj);
    assert!(matches!(e.body, Some(Body::Error(ref x)) if x.code == Code::NotFound as i32));
    assert!(cb.quiet(Duration::from_millis(200)).await);

    // Report ends the session.
    ca.send(Body::SessionReport(sig::SessionReport {
        session_token: token.clone(),
        path: sig::session_report::Path::P2p as i32,
        duration_ms: 1000,
        bytes: 1,
        nat_local: "eim".into(),
        nat_remote: "edm".into(),
        direct_ms: 900,
        ..Default::default()
    }))
    .await;
    // The report and the late update arrive on different connections (separate
    // tasks): a ping round trip on `ca` ensures the report was processed first.
    let pid = ca.send(Body::Ping(sig::Ping { t: 78 })).await;
    let e = ca.recv().await;
    assert_eq!((e.id, e.body), (pid, Some(Body::Pong(sig::Pong { t: 78 }))));
    let late = cb
        .send(Body::CandidateUpdate(sig::CandidateUpdate {
            session_token: token,
            candidate: Some(cand("10.0.0.9:7002")),
        }))
        .await;
    let e = cb.recv().await;
    assert_eq!(e.id, late);
    assert!(matches!(e.body, Some(Body::Error(_))));

    // Connect to an offline (unregistered) ID.
    let off = ca
        .send(Body::ConnectRequest(sig::ConnectRequest {
            target_id: other,
            ..Default::default()
        }))
        .await;
    let e = ca.recv().await;
    assert_eq!(e.id, off);
    assert!(
        matches!(e.body, Some(Body::ConnectReject(ref r)) if r.reason == connect_reject::Reason::Offline as i32)
    );

    // Host declines a second request.
    ca.send(Body::ConnectRequest(sig::ConnectRequest {
        target_id: b,
        ..Default::default()
    }))
    .await;
    let _ack = ca.recv().await;
    let tok = match cb.recv().await.body {
        Some(Body::IncomingRequest(i)) => i.session_token,
        o => panic!("{o:?}"),
    };
    cb.send(Body::ConnectReject(sig::ConnectReject {
        session_token: tok,
        reason: connect_reject::Reason::Declined as i32,
    }))
    .await;
    assert!(
        matches!(ca.recv().await.body, Some(Body::ConnectReject(ref r)) if r.reason == connect_reject::Reason::Declined as i32)
    );

    // B goes offline -> presence reflects it.
    drop(cb);
    tokio::time::sleep(Duration::from_millis(300)).await;
    ca.send(Body::PresenceQuery(sig::PresenceQuery { ids: vec![b] }))
        .await;
    match ca.recv().await.body {
        Some(Body::PresenceReply(r)) => assert!(r.online.is_empty()),
        o => panic!("{o:?}"),
    }
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn login_is_bound_to_the_device_key() {
    let srv = start(test_cfg(tmp_db())).await;
    let (_ia, a, _ca, _) = online(srv.addr, "203.0.113.1").await;
    // Someone else's key cannot log in as `a`.
    let mallory = Ident::new();
    let mut c = Client::open(srv.addr, "203.0.113.9").await.unwrap();
    let e = c.login(&mallory, a, &[]).await.unwrap_err();
    assert_eq!(e.code, Code::Unauthorized as i32);
    // Unknown ID.
    let mut c = Client::open(srv.addr, "203.0.113.9").await.unwrap();
    let ghost = archdesk_proto::DeviceId::from_payload(1).unwrap().get();
    let e = c.login(&mallory, ghost, &[]).await.unwrap_err();
    assert_eq!(e.code, Code::NotFound as i32);
    // Forged resume token.
    let mut c = Client::open(srv.addr, "203.0.113.9").await.unwrap();
    let e = c.login(&mallory, a, &[1; 32]).await.unwrap_err();
    assert_eq!(e.code, Code::Unauthorized as i32);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registration_quota_pow_and_idempotency() {
    let mut cfg = test_cfg(tmp_db());
    cfg.limits.register_per_ip_per_hour = 2;
    cfg.limits.register_burst = 2;
    // The classic per-IP bucket alone (unverified clients get half of it
    // under [abuse]; see open_registration_abuse_limits_over_http).
    cfg.abuse.enabled = false;
    let srv = start(cfg).await;
    let first = Ident::new();
    let (id1, ex) = register(srv.addr, &first, "198.51.100.1").await.unwrap();
    assert!(!ex);
    register(srv.addr, &Ident::new(), "198.51.100.1")
        .await
        .unwrap();
    assert_eq!(
        register(srv.addr, &Ident::new(), "198.51.100.1").await,
        Err(429)
    );
    // Re-registration of a known key is always answered with the same ID.
    assert_eq!(
        register(srv.addr, &first, "198.51.100.1").await,
        Ok((id1, true))
    );
    // Other IPs are unaffected.
    register(srv.addr, &Ident::new(), "198.51.100.2")
        .await
        .unwrap();

    // Missing proof of work / bad signature.
    let i = Ident::new();
    let ed = i.ed();
    let mut req = RegisterRequest {
        ed25519_pub: ed.to_vec(),
        x25519_pub: i.x.to_vec(),
        sig: i
            .sk
            .sign(&auth::register_payload(&ed, &i.x))
            .to_bytes()
            .to_vec(),
        pow_nonce: (0..)
            .find(|n| auth::pow_zero_bits(&ed, &i.x, *n) < 8)
            .unwrap(),
        client_ver: String::new(),
        hw_hint: Vec::new(),
    };
    let (st, _) = http(
        srv.addr,
        "POST",
        "/api/v1/register",
        "198.51.100.3",
        &req.encode_to_vec(),
    )
    .await;
    assert_eq!(st, 403);
    req.pow_nonce = auth::pow_solve(&ed, &i.x, 8, 0);
    req.sig[0] ^= 1;
    let (st, _) = http(
        srv.addr,
        "POST",
        "/api/v1/register",
        "198.51.100.3",
        &req.encode_to_vec(),
    )
    .await;
    assert_eq!(st, 403);
    let (st, _) = http(
        srv.addr,
        "POST",
        "/api/v1/register",
        "198.51.100.3",
        b"\xff\xff",
    )
    .await;
    assert_eq!(st, 400);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connect_rate_limit_and_ws_per_ip_cap() {
    let mut cfg = test_cfg(tmp_db());
    cfg.limits.connect_per_source_per_min = 2;
    cfg.limits.connect_burst = 2;
    cfg.limits.ws_per_ip = 2;
    let srv = start(cfg).await;
    let (_ia, _a, mut ca, _) = online(srv.addr, "192.0.2.1").await;
    let (_ib, b, _cb, _) = online(srv.addr, "192.0.2.2").await;
    for _ in 0..2 {
        ca.send(Body::ConnectRequest(sig::ConnectRequest {
            target_id: b,
            ..Default::default()
        }))
        .await;
        assert!(matches!(ca.recv().await.body, Some(Body::ConnectAck(_))));
    }
    let id = ca
        .send(Body::ConnectRequest(sig::ConnectRequest {
            target_id: b,
            ..Default::default()
        }))
        .await;
    let e = ca.recv().await;
    assert_eq!(e.id, id);
    match e.body {
        Some(Body::Error(x)) => {
            assert_eq!(x.code, Code::RateLimited as i32);
            assert!(x.retry_after_ms > 0);
        }
        o => panic!("{o:?}"),
    }

    // Per-IP WebSocket cap: one slot left for 192.0.2.1, then 429.
    let _second = Client::open(srv.addr, "192.0.2.1").await.unwrap();
    assert_eq!(Client::open(srv.addr, "192.0.2.1").await.err(), Some(429));
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn resume_token_and_away_mailbox() {
    let srv = start(test_cfg(tmp_db())).await;
    let (ia, a, mut ca, wa) = online(srv.addr, "203.0.113.1").await;
    let (_ib, b, mut cb, _) = online(srv.addr, "203.0.113.2").await;
    ca.send(Body::ConnectRequest(sig::ConnectRequest {
        target_id: b,
        ..Default::default()
    }))
    .await;
    let token = match ca.recv().await.body {
        Some(Body::ConnectAck(k)) => k.session_token,
        o => panic!("{o:?}"),
    };
    let _ = cb.recv().await;

    // A's network drops (no close handshake).
    drop(ca);
    tokio::time::sleep(Duration::from_millis(300)).await;
    // B keeps trickling; the server queues for A.
    cb.send(Body::CandidateUpdate(sig::CandidateUpdate {
        session_token: token.clone(),
        candidate: Some(cand("10.1.1.1:1")),
    }))
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    // L10: a resume token alone is not a login: the server still asks for
    // the signature; only after it the queued message is delivered.
    let mut ca = Client::open(srv.addr, "203.0.113.1").await.unwrap();
    ca.send(Body::Hello(sig::Hello {
        client_ver: "test".into(),
        proto_ver: Some(archdesk_proto::PROTO_VERSION.into()),
        device_id: a,
        resume_token: wa.resume_token.clone(),
        ..Default::default()
    }))
    .await;
    assert!(matches!(ca.recv().await.body, Some(Body::Challenge(_))));
    drop(ca);
    let mut ca = Client::open(srv.addr, "203.0.113.1").await.unwrap();
    let w2 = ca.login(&ia, a, &wa.resume_token).await.unwrap();
    assert_ne!(w2.resume_token, wa.resume_token);
    match ca.recv().await.body {
        Some(Body::CandidateUpdate(u)) => assert_eq!(u.candidate.unwrap().addr, "10.1.1.1:1"),
        o => panic!("{o:?}"),
    }

    // Tokens are single-use: the old one falls back to the challenge.
    let mut c2 = Client::open(srv.addr, "203.0.113.1").await.unwrap();
    let w3 = c2.login(&ia, a, &wa.resume_token).await.unwrap();
    assert!(!w3.resume_token.is_empty());
    // The newer login replaced `ca`.
    let closed = tokio::time::timeout(T, async {
        loop {
            match ca.ws.next().await {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                _ => {}
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "replaced connection was not closed");
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ids_survive_restart() {
    let db = tmp_db();
    let srv = start(test_cfg(db.clone())).await;
    let ident = Ident::new();
    let (id, _) = register(srv.addr, &ident, "203.0.113.1").await.unwrap();
    {
        let mut c = Client::open(srv.addr, "203.0.113.1").await.unwrap();
        c.login(&ident, id, &[]).await.unwrap();
    }
    srv.stop().await;

    let srv = start(test_cfg(db)).await;
    let mut c = Client::open(srv.addr, "203.0.113.1").await.unwrap();
    c.login(&ident, id, &[]).await.expect("login after restart");
    assert_eq!(
        register(srv.addr, &ident, "203.0.113.1").await,
        Ok((id, true))
    );
    drop(c);
    srv.stop().await;
}

/// `--admin-rebind-id`: the old ID moves to another (existing) key; the old
/// key, its resume token and the key's previous ID are refused afterwards;
/// the new key logs in as the old ID; it is refused while the server runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn admin_rebind_gives_an_id_to_another_key() {
    let db = tmp_db();
    let srv = start(test_cfg(db.clone())).await;
    let (old_key, old_id, c, w) = online(srv.addr, "203.0.113.1").await;
    drop(c);
    let (new_key, new_id, c2, _) = online(srv.addr, "203.0.113.2").await;
    drop(c2);
    let hexk = |k: &[u8]| k.iter().map(|b| format!("{b:02x}")).collect::<String>();
    let id_s = archdesk_proto::DeviceId::from_u32(old_id)
        .unwrap()
        .to_string();
    let key_s = hexk(&new_key.ed());
    let args = |force: bool| archdesk_server::admin::RebindArgs {
        id: &id_s,
        to_key: &key_s,
        to_x25519: None,
        force,
        yes: true,
        who: "test",
        now_ms: u64::MAX / 2,
    };
    // The running server holds the database: refused.
    let e = archdesk_server::admin::rebind(&db, &args(true)).unwrap_err();
    assert!(e.contains("Stop the server"), "{e}");
    srv.stop().await;
    let out = archdesk_server::admin::rebind(&db, &args(true)).unwrap();
    assert!(out.contains("retired"), "{out}");

    let srv = start(test_cfg(db)).await;
    // Old key: no login as the old ID, its resume token is gone too.
    let mut c = Client::open(srv.addr, "203.0.113.1").await.unwrap();
    let e = c
        .login(&old_key, old_id, &w.resume_token)
        .await
        .unwrap_err();
    assert_eq!(e.code, Code::Unauthorized as i32);
    // New key: logs in as the old ID; its previous ID is retired.
    let mut c = Client::open(srv.addr, "203.0.113.2").await.unwrap();
    c.login(&new_key, old_id, &[]).await.expect("rebound login");
    let mut c3 = Client::open(srv.addr, "203.0.113.2").await.unwrap();
    let e = c3.login(&new_key, new_id, &[]).await.unwrap_err();
    assert_eq!(e.code, Code::Unauthorized as i32);
    // Registering the new key returns the rebound ID.
    assert_eq!(
        register(srv.addr, &new_key, "203.0.113.2").await,
        Ok((old_id, true))
    );
    drop(c);
    srv.stop().await;
}

/// Audit A4: an unauthenticated `Hello` (someone else's ID, headless role)
/// does not change how that device's window rings: the inviter is not told
/// "no app", the invitation is delivered to the window.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unauthenticated_hello_cannot_change_headless() {
    let srv = start(test_cfg(tmp_db())).await;
    let (_ia, a, mut ca, _) = online(srv.addr, "203.0.113.1").await;
    let (ib, _b, mut cb, _) = online(srv.addr, "203.0.113.2").await;
    let mut mallory = Client::open(srv.addr, "203.0.113.66").await.unwrap();
    mallory
        .send(Body::Hello(sig::Hello {
            proto_ver: Some(archdesk_proto::PROTO_VERSION.into()),
            device_id: a,
            ui_role: archdesk_proto::UI_ROLE_HEADLESS,
            ..Default::default()
        }))
        .await;
    assert!(matches!(
        mallory.recv().await.body,
        Some(Body::Challenge(_))
    ));
    drop(mallory);
    cb.send(Body::CallCreate(sig::CallCreate {
        name: "b".into(),
        static_pub: ib.x.to_vec(),
        eph_pub: vec![3; 32],
        ..Default::default()
    }))
    .await;
    loop {
        if let Some(Body::CallJoined(_)) = cb.recv().await.body {
            break;
        }
    }
    cb.send(Body::CallInvite(sig::CallInvite {
        target_id: a,
        ..Default::default()
    }))
    .await;
    loop {
        if let Some(Body::CallInvited(i)) = ca.recv().await.body {
            assert_eq!(i.members, 1);
            break;
        }
    }
    // Nothing on B's socket says "no app" (only roster updates may arrive).
    let deadline = tokio::time::Instant::now() + Duration::from_millis(400);
    while let Ok(Some(Ok(Message::Binary(m)))) =
        tokio::time::timeout_at(deadline, cb.ws.next()).await
    {
        if let Ok(Decoded::Known(e)) = decode_signaling(&m) {
            assert!(
                !matches!(e.body, Some(Body::CallInviteAnswer(ref x)) if x.state == archdesk_server::hub::INVITE_NO_APP),
                "headless flag was changed without a login"
            );
        }
    }
    srv.stop().await;
}

/// Audit A2: `registration = "closed"`: new keys are refused, registered
/// keys get their ID back, the admin adds devices offline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn registration_can_be_closed() {
    let db = tmp_db();
    let srv = start(test_cfg(db.clone())).await;
    let known = Ident::new();
    let (id, _) = register(srv.addr, &known, "203.0.113.1").await.unwrap();
    srv.stop().await;
    let newcomer = Ident::new();
    let hexk = |k: &[u8]| k.iter().map(|b| format!("{b:02x}")).collect::<String>();
    archdesk_server::admin::add_device(&db, &hexk(&newcomer.ed()), &hexk(&newcomer.x), "t", 1)
        .unwrap();
    let mut cfg = test_cfg(db);
    cfg.registration = "closed".into();
    let srv = start(cfg).await;
    assert_eq!(
        register(srv.addr, &Ident::new(), "203.0.113.5").await,
        Err(403)
    );
    assert_eq!(
        register(srv.addr, &known, "203.0.113.5").await,
        Ok((id, true))
    );
    let (nid, existing) = register(srv.addr, &newcomer, "203.0.113.5").await.unwrap();
    assert!(existing);
    let mut c = Client::open(srv.addr, "203.0.113.5").await.unwrap();
    c.login(&newcomer, nid, &[])
        .await
        .expect("admin-added device logs in");
    drop(c);
    srv.stop().await;
}

/// Audit A10: sockets that have not logged in are capped server-wide.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_logins_are_capped() {
    let mut cfg = test_cfg(tmp_db());
    cfg.limits.max_pending_logins = 1;
    let srv = start(cfg).await;
    let idle = Client::open(srv.addr, "203.0.113.1").await.unwrap();
    assert_eq!(Client::open(srv.addr, "203.0.113.2").await.err(), Some(429));
    drop(idle);
    // The slot comes back when that socket goes away.
    let mut ok = false;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(50)).await;
        if let Ok(c) = Client::open(srv.addr, "203.0.113.3").await {
            drop(c);
            ok = true;
            break;
        }
    }
    assert!(ok, "pending-login slot not released");
    tokio::time::sleep(Duration::from_millis(300)).await;
    // A finished login releases its slot as well.
    let (_i, _id, _c, _) = online(srv.addr, "203.0.113.4").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let c = Client::open(srv.addr, "203.0.113.6").await;
    assert!(c.is_ok());
    srv.stop().await;
}

/// Raw HTTP/1.1 request like `http`, returning (status, lowercase header block, body).
async fn http_with_headers(
    addr: SocketAddr,
    method: &str,
    path: &str,
    xff: &str,
) -> (u16, String, Vec<u8>) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nX-ArchDesk-Proxy: {TEST_PROXY_SECRET}\r\nX-Forwarded-For: {xff}\r\nContent-Length: 0\r\n\r\n"
    );
    s.write_all(head.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let split = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let status = std::str::from_utf8(&buf[9..12]).unwrap().parse().unwrap();
    let headers = String::from_utf8_lossy(&buf[..split]).to_ascii_lowercase();
    (status, headers, buf[split + 4..].to_vec())
}

/// Audit finding #1 / SPEC R5: `GET /api/v1/register` (difficulty query) is
/// rate limited per source (IPv6: per /64) with 429 + Retry-After; other
/// sources are unaffected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn register_params_get_is_rate_limited_per_source() {
    let mut cfg = test_cfg(tmp_db());
    cfg.limits.register_params_per_ip_per_min = 3;
    let srv = start(cfg).await;
    for _ in 0..3 {
        let (st, _, body) =
            http_with_headers(srv.addr, "GET", "/api/v1/register", "2001:db8:5:6::1").await;
        assert_eq!(st, 200);
        assert_eq!(RegisterParams::decode(body.as_slice()).unwrap().pow_bits, 8);
    }
    // Another address in the same /64 shares the bucket.
    let (st, headers, body) =
        http_with_headers(srv.addr, "GET", "/api/v1/register", "2001:db8:5:6::abcd").await;
    assert_eq!(st, 429);
    let retry: u64 = headers
        .lines()
        .find_map(|l| l.strip_prefix("retry-after:"))
        .expect("Retry-After header")
        .trim()
        .parse()
        .unwrap();
    assert!(retry >= 1);
    let e = sig::Error::decode(body.as_slice()).unwrap();
    assert_eq!(e.code, Code::RateLimited as i32);
    assert!(e.retry_after_ms > 0);
    // Other sources (another /64, IPv4) still get the difficulty.
    let (st, _, _) =
        http_with_headers(srv.addr, "GET", "/api/v1/register", "2001:db8:5:7::1").await;
    assert_eq!(st, 200);
    let (st, _, _) = http_with_headers(srv.addr, "GET", "/api/v1/register", "198.51.100.77").await;
    assert_eq!(st, 200);
    srv.stop().await;
}

/// `GET /api/v1/register` with a spoofable `X-Real-IP` and an optional
/// `X-ArchDesk-Proxy` value; returns the status.
async fn params_as(addr: SocketAddr, real_ip: &str, proxy: Option<&str>) -> u16 {
    let mut s = TcpStream::connect(addr).await.unwrap();
    let proxy = proxy.map_or(String::new(), |p| format!("X-ArchDesk-Proxy: {p}\r\n"));
    let head = format!(
        "GET /api/v1/register HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n{proxy}X-Real-IP: {real_ip}\r\nContent-Length: 0\r\n\r\n"
    );
    s.write_all(head.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    std::str::from_utf8(&buf[9..12]).unwrap().parse().unwrap()
}

/// A `/ws` upgrade with `X-Forwarded-For` and an optional `X-ArchDesk-Proxy`.
async fn ws_as(addr: SocketAddr, xff: &str, proxy: Option<&str>) -> Result<Ws, u16> {
    let mut req = format!("ws://{addr}/ws").into_client_request().unwrap();
    req.headers_mut()
        .insert("x-forwarded-for", xff.parse().unwrap());
    if let Some(p) = proxy {
        req.headers_mut()
            .insert("x-archdesk-proxy", p.parse().unwrap());
    }
    match tokio_tungstenite::connect_async(req).await {
        Ok((ws, _)) => Ok(ws),
        Err(tokio_tungstenite::tungstenite::Error::Http(r)) => Err(r.status().as_u16()),
        Err(e) => panic!("ws connect: {e}"),
    }
}

/// Audit finding #2: a local process cannot pick its client IP. Without the
/// proxy secret, or with a wrong one, a spoofed `X-Real-IP` from loopback is
/// ignored and the limits hit the socket peer (127.0.0.1); with the right
/// secret the header address is used.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn proxy_headers_need_the_shared_secret_over_http() {
    let mut cfg = test_cfg(tmp_db());
    cfg.limits.register_params_per_ip_per_min = 2;
    let srv = start(cfg).await;
    // No secret: three different "client IPs" share 127.0.0.1's bucket of 2.
    assert_eq!(params_as(srv.addr, "198.51.100.1", None).await, 200);
    assert_eq!(params_as(srv.addr, "198.51.100.2", None).await, 200);
    assert_eq!(params_as(srv.addr, "198.51.100.3", None).await, 429);
    // Wrong secret (same length, and a prefix): still the peer address.
    let wrong = "x".repeat(TEST_PROXY_SECRET.len());
    assert_eq!(params_as(srv.addr, "198.51.100.4", Some(&wrong)).await, 429);
    let prefix = &TEST_PROXY_SECRET[..TEST_PROXY_SECRET.len() - 1];
    assert_eq!(params_as(srv.addr, "198.51.100.5", Some(prefix)).await, 429);
    // Right secret: the header address has its own bucket.
    let ok = Some(TEST_PROXY_SECRET);
    assert_eq!(params_as(srv.addr, "198.51.100.6", ok).await, 200);
    assert_eq!(params_as(srv.addr, "198.51.100.6", ok).await, 200);
    assert_eq!(params_as(srv.addr, "198.51.100.6", ok).await, 429);
    assert_eq!(params_as(srv.addr, "198.51.100.7", ok).await, 200);
    srv.stop().await;
}

/// The same rule on the signaling WebSocket (per-IP connect limit).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ws_proxy_headers_need_the_shared_secret() {
    let mut cfg = test_cfg(tmp_db());
    cfg.limits.ws_connects_per_ip_per_min = 1;
    cfg.limits.ws_connects_burst = 1;
    let srv = start(cfg).await;
    let a = ws_as(srv.addr, "203.0.113.1", None).await;
    assert!(a.is_ok());
    assert_eq!(ws_as(srv.addr, "203.0.113.2", None).await.err(), Some(429));
    assert_eq!(
        ws_as(
            srv.addr,
            "203.0.113.3",
            Some("wrong-secret-wrong-secret-wrong-secret")
        )
        .await
        .err(),
        Some(429)
    );
    let b = ws_as(srv.addr, "203.0.113.4", Some(TEST_PROXY_SECRET)).await;
    assert!(b.is_ok(), "the proven proxy's client IP has its own bucket");
    drop((a, b));
    srv.stop().await;
}

/// Unauthenticated registration requests are also limited per subnet
/// (IPv4 /24, IPv6 /48), not only per source: spreading `GET` / `POST
/// /api/v1/register` over many addresses of one subnet is refused with 429 +
/// Retry-After once the subnet budget (default 120 / min) is used, while
/// other subnets are unaffected. Default config (no subnet keys set).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn register_requests_are_rate_limited_per_subnet() {
    let srv = start(test_cfg(tmp_db())).await;
    let path = "/api/v1/register";
    // GET from 200 different /64s of one /48.
    let mut first_refused = None;
    for i in 0..200u32 {
        let src = format!("2001:db8:77:{i:x}::1");
        let (st, headers, body) = http_with_headers(srv.addr, "GET", path, &src).await;
        if st == 429 {
            assert!(headers.contains("retry-after:"), "{headers}");
            let e = sig::Error::decode(body.as_slice()).unwrap();
            assert_eq!(e.code, Code::RateLimited as i32);
            assert!(e.retry_after_ms > 0);
            first_refused.get_or_insert(i);
        } else {
            assert_eq!(st, 200);
        }
    }
    let n = first_refused.expect("GETs spread over one /48 must hit the subnet limit");
    assert!(
        n >= 100,
        "normal use is not limited early (first 429 at #{n})"
    );
    // A fresh /64 of the same /48 is refused; another /48 and IPv4 are not.
    let (st, _, _) = http_with_headers(srv.addr, "GET", path, "2001:db8:77:ffff::9").await;
    assert_eq!(st, 429);
    let (st, _, _) = http_with_headers(srv.addr, "GET", path, "2001:db8:78::1").await;
    assert_eq!(st, 200);
    // IPv4: 200 addresses of one /24.
    let mut refused_v4 = 0;
    for i in 1..=200u32 {
        let src = format!("203.0.113.{i}");
        let (st, _, _) = http_with_headers(srv.addr, "GET", path, &src).await;
        refused_v4 += u32::from(st == 429);
    }
    assert!(
        refused_v4 > 0,
        "GETs spread over one /24 must hit the subnet limit"
    );
    let (st, _, _) = http_with_headers(srv.addr, "GET", path, "198.51.100.9").await;
    assert_eq!(st, 200);
    // POST (any attempt, here malformed bodies) from 200 /64s of another /48.
    let mut post_refused = 0;
    for i in 0..200u32 {
        let src = format!("2001:db8:79:{i:x}::1");
        let (st, _) = http(srv.addr, "POST", path, &src, b"\x01").await;
        assert!(st == 400 || st == 429, "{st}");
        post_refused += u32::from(st == 429);
    }
    assert!(
        post_refused > 0,
        "POSTs spread over one /48 must hit the subnet limit"
    );
    let (st, _) = http(srv.addr, "POST", path, "2001:db8:80::1", b"\x01").await;
    assert_eq!(st, 400, "another subnet is not limited");
    srv.stop().await;
}
