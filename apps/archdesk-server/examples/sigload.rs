//! `sigload`: N fake clients against a running archdesk-server (ROADMAP M3
//! "tools/sigload"). Each client registers (own fake X-Forwarded-For IP, so
//! per-IP limits behave as in production), logs in, sends a Ping every
//! `--ping` seconds and, if `--connect-every` is set, connect requests to a
//! random other client which answers them.
//!
//! cargo run --release -p archdesk-server --example sigload -- \
//!     --url http://127.0.0.1:8950 --clients 1000 --seconds 120
//!
//! Only meaningful against a local server (the fake XFF header is trusted
//! from loopback peers only).

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use archdesk_proto::auth;
use archdesk_proto::codec::{Decoded, decode_signaling, encode_signaling};
use archdesk_proto::signaling::{
    self as sig, RegisterParams, RegisterRequest, RegisterResponse, envelope::Body,
};
use ed25519_dalek::{Signer, SigningKey};
use futures_util::{SinkExt, StreamExt};
use prost::Message as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

#[derive(Default)]
struct Stats {
    online: AtomicU64,
    failed: AtomicU64,
    pongs: AtomicU64,
    acks: AtomicU64,
    answers: AtomicU64,
    incoming: AtomicU64,
    errors: AtomicU64,
}

async fn http(
    host: &str,
    method: &str,
    path: &str,
    xff: &str,
    body: &[u8],
) -> std::io::Result<(u16, Vec<u8>)> {
    let mut s = TcpStream::connect(host).await?;
    let head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nX-Forwarded-For: {xff}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).await?;
    s.write_all(body).await?;
    let mut buf = Vec::new();
    s.read_to_end(&mut buf).await?;
    let split = buf
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| std::io::Error::other("bad response"))?;
    let status = std::str::from_utf8(&buf[9..12])
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    Ok((status, buf[split + 4..].to_vec()))
}

struct Opts {
    host: String,
    clients: u32,
    seconds: u64,
    ping: u64,
    connect_every: u64,
}

async fn client(
    n: u32,
    o: Arc<Opts>,
    ids: Arc<Vec<AtomicU64>>,
    st: Arc<Stats>,
) -> Result<(), String> {
    let xff = format!("10.{}.{}.{}", (n >> 16) & 255, (n >> 8) & 255, n & 255);
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|e| e.to_string())?;
    let sk = SigningKey::from_bytes(&seed);
    let ed = sk.verifying_key().to_bytes();
    let x = [n as u8; 32];
    let (s, b) = http(&o.host, "GET", "/api/v1/register", &xff, b"")
        .await
        .map_err(|e| e.to_string())?;
    if s != 200 {
        return Err(format!("params HTTP {s}"));
    }
    let bits = RegisterParams::decode(b.as_slice())
        .map_err(|e| e.to_string())?
        .pow_bits;
    let req = RegisterRequest {
        ed25519_pub: ed.to_vec(),
        x25519_pub: x.to_vec(),
        sig: sk
            .sign(&auth::register_payload(&ed, &x))
            .to_bytes()
            .to_vec(),
        pow_nonce: auth::pow_solve(&ed, &x, bits, 0),
        client_ver: "sigload".into(),
        hw_hint: Vec::new(),
    };
    let (s, b) = http(
        &o.host,
        "POST",
        "/api/v1/register",
        &xff,
        &req.encode_to_vec(),
    )
    .await
    .map_err(|e| e.to_string())?;
    if s != 200 {
        return Err(format!("register HTTP {s}"));
    }
    let id = RegisterResponse::decode(b.as_slice())
        .map_err(|e| e.to_string())?
        .device_id;
    ids[n as usize].store(u64::from(id), Ordering::Relaxed);

    let mut r = format!("ws://{}/ws", o.host)
        .into_client_request()
        .map_err(|e| e.to_string())?;
    r.headers_mut()
        .insert("x-forwarded-for", xff.parse().map_err(|_| "xff")?);
    let (mut ws, _) = tokio_tungstenite::connect_async(r)
        .await
        .map_err(|e| e.to_string())?;
    let send = |id: u64, body: Body| Message::Binary(encode_signaling(id, body).into());
    ws.send(send(
        1,
        Body::Hello(sig::Hello {
            client_ver: "sigload".into(),
            proto_ver: Some(archdesk_proto::PROTO_VERSION.into()),
            device_id: id,
            resume_token: vec![],
            ..Default::default()
        }),
    ))
    .await
    .map_err(|e| e.to_string())?;

    let end = Instant::now() + Duration::from_secs(o.seconds);
    let mut ping = tokio::time::interval(Duration::from_secs(o.ping.max(1)));
    let mut conn = tokio::time::interval(Duration::from_secs(o.connect_every.max(1)));
    ping.tick().await;
    conn.tick().await;
    let mut seq = 2u64;
    let mut logged_in = false;
    while Instant::now() < end {
        tokio::select! {
            m = ws.next() => {
                let Some(Ok(m)) = m else { return Err("disconnected".into()) };
                let Message::Binary(b) = m else { continue };
                let Ok(Decoded::Known(e)) = decode_signaling(&b) else { continue };
                match e.body {
                    Some(Body::Challenge(c)) => {
                        let s = sk.sign(&auth::auth_payload(&c.nonce, id));
                        ws.send(send(2, Body::Auth(sig::Auth { sig: s.to_bytes().to_vec() }))).await.map_err(|e| e.to_string())?;
                    }
                    Some(Body::Welcome(_)) => { logged_in = true; st.online.fetch_add(1, Ordering::Relaxed); }
                    Some(Body::Pong(_)) => { st.pongs.fetch_add(1, Ordering::Relaxed); }
                    Some(Body::ConnectAck(_)) => { st.acks.fetch_add(1, Ordering::Relaxed); }
                    Some(Body::ConnectAnswer(_)) => { st.answers.fetch_add(1, Ordering::Relaxed); }
                    Some(Body::IncomingRequest(i)) => {
                        st.incoming.fetch_add(1, Ordering::Relaxed);
                        seq += 1;
                        ws.send(send(seq, Body::ConnectAnswer(sig::ConnectAnswer { session_token: i.session_token, candidates: vec![] }))).await.map_err(|e| e.to_string())?;
                    }
                    Some(Body::Error(_)) | Some(Body::ConnectReject(_)) => { st.errors.fetch_add(1, Ordering::Relaxed); }
                    _ => {}
                }
            }
            _ = ping.tick(), if logged_in => {
                seq += 1;
                ws.send(send(seq, Body::Ping(sig::Ping { t: seq }))).await.map_err(|e| e.to_string())?;
            }
            _ = conn.tick(), if logged_in && o.connect_every > 0 => {
                let peer = (n as usize + 1 + (seq as usize % (o.clients as usize - 1).max(1))) % o.clients as usize;
                let target = ids[peer].load(Ordering::Relaxed) as u32;
                if target != 0 && target != id {
                    seq += 1;
                    ws.send(send(seq, Body::ConnectRequest(sig::ConnectRequest { target_id: target, ..Default::default() }))).await.map_err(|e| e.to_string())?;
                }
            }
        }
    }
    let _ = ws.close(None).await;
    Ok(())
}

#[tokio::main(flavor = "multi_thread", worker_threads = 4)]
async fn main() {
    let mut o = Opts {
        host: "127.0.0.1:8950".into(),
        clients: 1000,
        seconds: 60,
        ping: 25,
        connect_every: 0,
    };
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        let v = args.next().unwrap_or_default();
        match a.as_str() {
            "--url" => o.host = v.trim_start_matches("http://").trim_end_matches('/').into(),
            "--clients" => o.clients = v.parse().expect("--clients"),
            "--seconds" => o.seconds = v.parse().expect("--seconds"),
            "--ping" => o.ping = v.parse().expect("--ping"),
            "--connect-every" => o.connect_every = v.parse().expect("--connect-every"),
            _ => {
                eprintln!(
                    "usage: sigload --url http://127.0.0.1:8950 --clients N --seconds S [--ping 25] [--connect-every S]"
                );
                std::process::exit(2);
            }
        }
    }
    let o = Arc::new(o);
    let st = Arc::new(Stats::default());
    let ids: Arc<Vec<AtomicU64>> = Arc::new((0..o.clients).map(|_| AtomicU64::new(0)).collect());
    let t0 = Instant::now();
    let mut tasks = Vec::new();
    for n in 0..o.clients {
        let (o, ids, st) = (Arc::clone(&o), Arc::clone(&ids), Arc::clone(&st));
        tasks.push(tokio::spawn(async move {
            if let Err(e) = client(n, o, ids, Arc::clone(&st)).await
                && st.failed.fetch_add(1, Ordering::Relaxed) < 5
            {
                eprintln!("client {n}: {e}");
            }
        }));
        if n % 50 == 49 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    let reporter = {
        let st = Arc::clone(&st);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(5)).await;
                println!(
                    "t={:>4}s online={} failed={} pongs={} acks={} incoming={} answers={} errors={}",
                    t0.elapsed().as_secs(),
                    st.online.load(Ordering::Relaxed),
                    st.failed.load(Ordering::Relaxed),
                    st.pongs.load(Ordering::Relaxed),
                    st.acks.load(Ordering::Relaxed),
                    st.incoming.load(Ordering::Relaxed),
                    st.answers.load(Ordering::Relaxed),
                    st.errors.load(Ordering::Relaxed),
                );
            }
        })
    };
    for t in tasks {
        let _ = t.await;
    }
    reporter.abort();
    println!(
        "done: online={} failed={} answers={}",
        st.online.load(Ordering::Relaxed),
        st.failed.load(Ordering::Relaxed),
        st.answers.load(Ordering::Relaxed)
    );
}
