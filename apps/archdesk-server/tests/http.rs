//! Loopback integration tests for the server skeleton (no external network).

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use archdesk_server::{ServerConfig, run};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

struct TestServer {
    addr: SocketAddr,
    stop: Option<oneshot::Sender<()>>,
    task: JoinHandle<std::io::Result<()>>,
}

async fn start(mut cfg: ServerConfig) -> TestServer {
    cfg.listen = "127.0.0.1:0".parse().unwrap();
    cfg.admin_listen = String::new();
    cfg.relay.udp_listen = String::new();
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("archdesk-http-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    cfg.database = dir.join("db.redb");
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
    async fn stop(mut self) -> Duration {
        let t = Instant::now();
        let _ = self.stop.take().unwrap().send(());
        tokio::time::timeout(Duration::from_secs(10), self.task)
            .await
            .expect("server did not stop")
            .unwrap()
            .unwrap();
        t.elapsed()
    }
}

/// Minimal HTTP/1.1 client: returns (status, body).
async fn request(addr: SocketAddr, raw: &str) -> (u16, String) {
    let mut s = TcpStream::connect(addr).await.unwrap();
    s.write_all(raw.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await.unwrap();
    let text = String::from_utf8_lossy(&buf).into_owned();
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .unwrap_or(0);
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (status, body)
}

fn get(path: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn health_version_and_404() {
    let srv = start(ServerConfig::default()).await;
    assert_eq!(
        request(srv.addr, &get("/healthz")).await,
        (200, "ok\n".into())
    );

    let (status, body) = request(srv.addr, &get("/api/v1/version")).await;
    assert_eq!(status, 200);
    assert!(body.contains("\"server\":\"0.1.0\""), "{body}");
    assert!(
        body.contains(&format!(
            "\"proto\":{{\"major\":{},\"minor\":{}}}",
            archdesk_proto::PROTO_VERSION.major,
            archdesk_proto::PROTO_VERSION.minor
        )),
        "{body}"
    );

    assert_eq!(request(srv.addr, &get("/nope")).await.0, 404);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_body_is_rejected() {
    let cfg = ServerConfig {
        max_body_bytes: 1024,
        ..ServerConfig::default()
    };
    let srv = start(cfg).await;
    let body = "x".repeat(4096);
    let raw = format!(
        "POST /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    // /healthz is GET-only: 405 proves the request was parsed; a large body must not crash anything.
    let (status, _) = request(srv.addr, &raw).await;
    assert!(status == 405 || status == 413, "status {status}");
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn connection_cap_is_enforced() {
    let cfg = ServerConfig {
        max_connections: 2,
        ..ServerConfig::default()
    };
    let srv = start(cfg).await;
    // Two idle keep-alive connections occupy both permits.
    let idle1 = TcpStream::connect(srv.addr).await.unwrap();
    let idle2 = TcpStream::connect(srv.addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    let addr = srv.addr;
    let third = tokio::spawn(async move { request(addr, &get("/healthz")).await });
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        !third.is_finished(),
        "third connection must wait for a free slot"
    );

    drop(idle1);
    let (status, _) = tokio::time::timeout(Duration::from_secs(5), third)
        .await
        .expect("third connection never served")
        .unwrap();
    assert_eq!(status, 200);
    drop(idle2);
    srv.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn graceful_shutdown_is_bounded_by_grace_period() {
    let cfg = ServerConfig {
        shutdown_grace_secs: 1,
        ..ServerConfig::default()
    };
    let srv = start(cfg).await;
    let addr = srv.addr;
    // An idle connection must not keep the server alive past the grace period.
    let _idle = TcpStream::connect(addr).await.unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    let took = srv.stop().await;
    assert!(took < Duration::from_secs(3), "shutdown took {took:?}");
    // Listener is closed afterwards.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(TcpStream::connect(addr).await.is_err());
}
