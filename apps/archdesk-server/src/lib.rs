//! ArchDesk server (M3): device ID registration and WebSocket signaling.
//!
//! * `GET/POST /api/v1/register` — ID issuance bound to an Ed25519 identity
//!   key, with proof of work and per-IP quotas ([`api::register`]).
//! * `GET /ws` — signaling: challenge-response login (or resume token),
//!   presence, `ConnectRequest`/`IncomingRequest`/`ConnectAnswer`/
//!   `ConnectReject`/`CandidateUpdate` routing, `SessionReport` ([`hub`]).
//! * `GET /healthz`, `GET /api/v1/version`; Prometheus `/metrics` on the
//!   loopback admin listener (`127.0.0.1:8951`).
//! * Persistence: [`store`] (redb, see the deviation note there).
//!
//! nginx maps `https://<domain>/archdesk/...` to `http://127.0.0.1:8950/...`
//! (prefix stripped), so routes here have no `/archdesk` prefix.
//! Relay / UDP rendezvous are M4.

pub mod abuse;
pub mod admin;
pub mod alerts;
pub mod api;
pub mod config;
pub mod hub;
pub mod metrics;
pub mod nodewatch;
pub mod ratelimit;
pub mod relay;
pub mod sfu;
pub mod store;

use std::future::{Future, IntoFuture};
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

pub use config::ServerConfig;
pub use hub::Hub;

pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Builds the public HTTP/WS router with limits applied.
pub fn router(hub: Arc<Hub>) -> Router {
    let timeout = Duration::from_secs(hub.cfg.request_timeout_secs.max(1));
    let body_limit = hub.cfg.max_body_bytes;
    // The request timeout must not apply to the long-lived WebSocket.
    let http = Router::new()
        .route("/healthz", get(healthz))
        .route("/api/v1/version", get(version))
        .route(
            "/api/v1/register",
            get(api::register_params).post(api::register),
        )
        .fallback(not_found)
        .layer(DefaultBodyLimit::max(body_limit))
        .layer(middleware::from_fn(
            move |req: Request, next: Next| async move {
                match tokio::time::timeout(timeout, next.run(req)).await {
                    Ok(resp) => resp,
                    Err(_) => (StatusCode::REQUEST_TIMEOUT, "request timeout\n").into_response(),
                }
            },
        ));
    Router::new()
        .route("/ws", get(api::ws_upgrade))
        .route("/relay/{token}", get(api::relay_ws))
        .merge(http)
        .with_state(hub)
}

/// Loopback-only admin router (`/metrics`).
pub fn admin_router(hub: Arc<Hub>) -> Router {
    Router::new()
        .route("/metrics", get(metrics_handler))
        .with_state(hub)
}

async fn metrics_handler(State(hub): State<Arc<Hub>>) -> Response {
    let devices = hub.store.count().unwrap_or(0);
    let mut body = hub
        .metrics
        .render(hub.online_count(), hub.session_count(), devices);
    body.push_str(&format!(
        "# TYPE archdesk_calls_active gauge\narchdesk_calls_active {}\n",
        hub.calls_active()
    ));
    let r = &hub.relay;
    body.push_str(&format!(
        "# TYPE archdesk_relay_sessions gauge\narchdesk_relay_sessions {}\n# TYPE archdesk_relay_bytes_total counter\narchdesk_relay_bytes_total {}\n# TYPE archdesk_relay_dropped_total counter\narchdesk_relay_dropped_total {}\n# TYPE archdesk_relay_full_total counter\narchdesk_relay_full_total {}\n",
        r.active(),
        r.bytes.load(std::sync::atomic::Ordering::Relaxed),
        r.dropped.load(std::sync::atomic::Ordering::Relaxed),
        r.refused_full.load(std::sync::atomic::Ordering::Relaxed)
    ));
    let ld = |a: &std::sync::atomic::AtomicU64| a.load(std::sync::atomic::Ordering::Relaxed);
    let n = ld(&r.fwd_count).max(1);
    body.push_str(&format!(
        "# TYPE archdesk_relay_forward_us_avg gauge\narchdesk_relay_forward_us_avg {}\n# TYPE archdesk_relay_forward_us_max gauge\narchdesk_relay_forward_us_max {}\n# TYPE archdesk_relay_ws_queue_wait_us_max gauge\narchdesk_relay_ws_queue_wait_us_max {}\n",
        ld(&r.fwd_us_sum) / n,
        r.fwd_us_max.swap(0, std::sync::atomic::Ordering::Relaxed),
        r.ws_wait_us_max.swap(0, std::sync::atomic::Ordering::Relaxed)
    ));
    body.push_str(&format!(
        "# TYPE archdesk_binding_requests_total counter\narchdesk_binding_requests_total {}\n# TYPE archdesk_binding_limited_total counter\narchdesk_binding_limited_total {}\n",
        ld(&r.probes),
        ld(&r.probes_limited)
    ));
    body.push_str(&format!(
        "# TYPE archdesk_relay_device_cap_total counter\narchdesk_relay_device_cap_total {}\n# TYPE archdesk_pending_logins gauge\narchdesk_pending_logins {}\n",
        ld(&r.refused_device),
        hub.pending_logins.load(std::sync::atomic::Ordering::Relaxed)
    ));
    let l = r.load();
    body.push_str(&format!(
        "# TYPE archdesk_relay_load_score gauge\narchdesk_relay_load_score {}\n# TYPE archdesk_relay_mbps gauge\narchdesk_relay_mbps {}\n# TYPE archdesk_relay_tickets_total counter\narchdesk_relay_tickets_total{{result=\"ok\"}} {}\narchdesk_relay_tickets_total{{result=\"rejected\"}} {}\n",
        l.score,
        l.used_mbps,
        ld(&r.tickets_ok),
        ld(&r.tickets_rejected)
    ));
    let a = &hub.abuse;
    let s = a.snapshot(Instant::now());
    body.push_str(&format!(
        "# TYPE archdesk_abuse_bans gauge\narchdesk_abuse_bans {}\n# TYPE archdesk_abuse_throttled gauge\narchdesk_abuse_throttled {}\n# TYPE archdesk_abuse_tracked_keys gauge\narchdesk_abuse_tracked_keys {}\n# TYPE archdesk_abuse_bans_applied_total counter\narchdesk_abuse_bans_applied_total {}\n# TYPE archdesk_abuse_refused_total counter\narchdesk_abuse_refused_total{{reason=\"cap\"}} {}\narchdesk_abuse_refused_total{{reason=\"banned\"}} {}\narchdesk_abuse_refused_total{{reason=\"pow\"}} {}\narchdesk_abuse_refused_total{{reason=\"blocked_action\"}} {}\narchdesk_abuse_refused_total{{reason=\"relay_owner\"}} {}\narchdesk_abuse_refused_total{{reason=\"table_full\"}} {}\n# TYPE archdesk_abuse_table_full_skipped_total counter\narchdesk_abuse_table_full_skipped_total {}\n# TYPE archdesk_relay_owner_dropped_total counter\narchdesk_relay_owner_dropped_total {}\n# TYPE archdesk_abuse_ban_delete_failed_total counter\narchdesk_abuse_ban_delete_failed_total {}\n",
        s.bans,
        s.throttled,
        s.tracked,
        ld(&a.bans_applied),
        ld(&a.registrations_capped),
        ld(&a.registrations_banned),
        ld(&a.pow_refused),
        ld(&a.blocked_actions),
        ld(&r.refused_owner),
        ld(&a.table_full_refused),
        ld(&a.table_full_skipped),
        ld(&r.dropped_owner),
        ld(&a.ban_delete_failed)
    ));
    body.push_str(&hub.node_watch.render_metrics(Instant::now()));
    if let Some(al) = hub.alerts() {
        body.push_str(&al.render_metrics());
    }
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], body).into_response()
}

async fn healthz() -> &'static str {
    "ok\n"
}

async fn version() -> Response {
    let p = archdesk_proto::PROTO_VERSION;
    let body = format!(
        "{{\"server\":\"{SERVER_VERSION}\",\"proto\":{{\"major\":{},\"minor\":{}}},\"min_proto_major\":{}}}",
        p.major,
        p.minor,
        p.major.saturating_sub(1)
    );
    ([(header::CONTENT_TYPE, "application/json")], body).into_response()
}

async fn not_found() -> (StatusCode, &'static str) {
    (StatusCode::NOT_FOUND, "not found\n")
}

/// A TCP listener that never holds more than `max` open connections:
/// a permit is acquired *before* `accept`, so excess clients wait in the
/// kernel backlog instead of consuming memory.
pub struct LimitedListener {
    inner: TcpListener,
    sem: Arc<Semaphore>,
}

impl LimitedListener {
    pub fn new(inner: TcpListener, max: usize) -> Self {
        LimitedListener {
            inner,
            sem: Arc::new(Semaphore::new(max)),
        }
    }
}

/// A connection that releases its permit on drop.
pub struct LimitedStream {
    stream: TcpStream,
    _permit: OwnedSemaphorePermit,
}

impl AsyncRead for LimitedStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for LimitedStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
}

/// TCP peer address of a connection (axum `ConnectInfo` for [`LimitedListener`]).
#[derive(Debug, Clone, Copy)]
pub struct PeerAddr(pub SocketAddr);

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, LimitedListener>>
    for PeerAddr
{
    fn connect_info(stream: axum::serve::IncomingStream<'_, LimitedListener>) -> Self {
        PeerAddr(*stream.remote_addr())
    }
}

impl axum::serve::Listener for LimitedListener {
    type Io = LimitedStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let permit = Arc::clone(&self.sem)
            .acquire_owned()
            .await
            .expect("connection semaphore is never closed");
        loop {
            match self.inner.accept().await {
                Ok((stream, addr)) => {
                    let _ = stream.set_nodelay(true);
                    return (
                        LimitedStream {
                            stream,
                            _permit: permit,
                        },
                        addr,
                    );
                }
                Err(e) => {
                    // e.g. EMFILE: back off instead of spinning.
                    tracing::warn!(error = %e, "accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// Runs the server on an already bound listener until `shutdown` resolves,
/// then lets in-flight requests finish for up to `shutdown_grace_secs`.
pub async fn run(
    cfg: ServerConfig,
    listener: TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    let udp = match cfg.relay.udp_listen.trim() {
        "" => None,
        a => match tokio::net::UdpSocket::bind(a).await {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::warn!(addr = a, error = %e, "UDP relay unavailable (WebSocket relay still works)");
                None
            }
        },
    };
    let probe = match cfg.relay.probe_listen.trim() {
        _ if udp.is_none() => None,
        "" => None,
        a => match tokio::net::UdpSocket::bind(a).await {
            Ok(s) => Some(s),
            Err(e) => {
                tracing::warn!(addr = a, error = %e, "second binding port unavailable (NAT type detection limited)");
                None
            }
        },
    };
    run_with_sockets(cfg, listener, udp, probe, shutdown).await
}

/// Same as `run`, with an already bound UDP relay socket (tests bind port 0).
pub async fn run_with_udp(
    cfg: ServerConfig,
    listener: TcpListener,
    udp: Option<tokio::net::UdpSocket>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    run_with_sockets(cfg, listener, udp, None, shutdown).await
}

/// Same as `run`, with already bound relay and binding-only (`probe_listen`) sockets.
pub async fn run_with_sockets(
    cfg: ServerConfig,
    listener: TcpListener,
    udp: Option<tokio::net::UdpSocket>,
    probe: Option<tokio::net::UdpSocket>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    let addr = listener.local_addr()?;
    // Audit finding #2: a configured proxy secret must be usable; without one
    // the proxy headers are never trusted (`main` refuses that config).
    match cfg.proxy_secret() {
        Ok(_) => {}
        Err(e) if !cfg.proxy_secret_file.trim().is_empty() => {
            return Err(io::Error::other(format!("configuration error: {e}")));
        }
        Err(e) => tracing::error!(
            error = %e,
            "X-Real-IP / X-Forwarded-For are ignored: every client is counted as its socket peer"
        ),
    }
    // Before the database opens: a broken `[alerts]` refuses the start.
    let alerts = start_alerts(&cfg, "main")?;
    let grace = Duration::from_secs(cfg.shutdown_grace_secs);
    let admin = cfg.admin_addr().map_err(io::Error::other)?;
    let store = {
        let path = cfg.database.clone();
        tokio::task::spawn_blocking(move || store::Store::open(&path))
            .await
            .map_err(io::Error::other)?
            .map_err(|e| io::Error::other(format!("database {}: {e}", cfg.database.display())))?
    };
    tracing::info!(database = %cfg.database.display(), devices = store.count().unwrap_or(0), "database open");
    let max_connections = cfg.max_connections;
    let hub = Arc::new(Hub::new(cfg, Arc::new(store)));
    let udp_relay = udp.map(|s| {
        if let Ok(a) = s.local_addr() {
            tracing::info!(%a, "UDP relay/rendezvous listening");
        }
        let s = Arc::new(s);
        *hub.relay_socket.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&s));
        let probe = probe.map(|p| {
            if let Ok(a) = p.local_addr() {
                tracing::info!(%a, "UDP binding port (NAT discovery) listening");
            }
            Arc::new(p)
        });
        tokio::spawn(Arc::clone(&hub.relay).run_udp(s, probe))
    });
    let app = router(Arc::clone(&hub));
    let (tx, rx) = tokio::sync::watch::channel(false);

    match hub.abuse.load_persisted() {
        Ok((bans, allow)) => tracing::info!(bans, allow, "abuse state loaded"),
        Err(e) => tracing::error!(error = %e, "abuse state not loaded"),
    }
    hub.set_alerts(alerts.clone());
    for w in hub.cfg.warnings() {
        tracing::warn!("config: {w}");
        alerts.send(alerts::Event::Error {
            what: format!("конфиг: {w}"),
        });
    }
    if alerts.enabled() {
        let s = Arc::clone(&hub.store);
        let prev = tokio::task::spawn_blocking(move || s.swap_meta("last_start_unix", unix_now()))
            .await
            .ok()
            .and_then(Result::ok)
            .flatten();
        alerts.send(alerts::Event::Started {
            restart: prev.is_some(),
            version: SERVER_VERSION.into(),
            role: "основной сервер".into(),
        });
    }
    // Always with `[[nodes]]`: the directory uses the probe view too.
    let node_watch =
        (!hub.cfg.nodes.is_empty()).then(|| tokio::spawn(watch_nodes(Arc::clone(&hub))));
    let janitor = {
        let hub = Arc::clone(&hub);
        tokio::spawn(async move {
            let mut t = tokio::time::interval(Duration::from_secs(5));
            let mut n = 0u64;
            let mut last_day = unix_now() / 86_400;
            let mut bans_prev = 0u64;
            loop {
                t.tick().await;
                hub.sweep(Instant::now());
                n += 1;
                // Admin commands queued while the database is locked by us.
                let h = Arc::clone(&hub);
                let done = tokio::task::spawn_blocking(move || {
                    let out = admin::apply_queue(&h.cfg.database, &h.abuse, Instant::now());
                    if n.is_multiple_of(12) {
                        let text = h.abuse.state_text(Instant::now());
                        if let Err(e) = admin::write_state_file(&h.cfg.database, &text) {
                            tracing::debug!(error = %e, "abuse state file not written");
                        }
                    }
                    out
                })
                .await
                .unwrap_or_default();
                for d in done {
                    tracing::warn!("{d}");
                    if d.contains("bad command") || d.contains("unreadable") {
                        hub.alert(alerts::Event::Error {
                            what: "очередь админ-команд: неверная команда".into(),
                        });
                    }
                }
                if summary_due(
                    unix_now(),
                    hub.cfg.alerts.daily_summary_hour_utc,
                    &mut last_day,
                ) && hub.alerts().is_some_and(alerts::Alerts::enabled)
                {
                    let s = primary_summary(&hub, &mut bans_prev).await;
                    hub.alert(alerts::Event::DailySummary(s));
                }
            }
        })
    };
    let admin_task = match admin {
        Some(a) => match TcpListener::bind(a).await {
            Ok(l) => {
                tracing::info!(addr = %a, "admin/metrics listening");
                let mut rx = rx.clone();
                let app = admin_router(Arc::clone(&hub));
                Some(tokio::spawn(async move {
                    let _ = axum::serve(l, app)
                        .with_graceful_shutdown(async move {
                            let _ = rx.wait_for(|stop| *stop).await;
                        })
                        .await;
                }))
            }
            Err(e) => {
                tracing::warn!(addr = %a, error = %e, "admin listener unavailable, metrics disabled");
                None
            }
        },
        None => None,
    };

    let mut rx_main = rx.clone();
    let serve = axum::serve(
        LimitedListener::new(listener, max_connections),
        app.into_make_service_with_connect_info::<PeerAddr>(),
    )
    .with_graceful_shutdown(async move {
        let _ = rx_main.wait_for(|stop| *stop).await;
    });
    let mut serve = std::pin::pin!(serve.into_future());
    tracing::info!(%addr, max_connections, "listening");

    let stop_aux = || {
        janitor.abort();
        if let Some(t) = &node_watch {
            t.abort();
        }
        if let Some(t) = &udp_relay {
            t.abort();
        }
        if let Some(t) = &admin_task {
            t.abort();
        }
    };
    tokio::select! {
        r = &mut serve => { stop_aux(); return r }
        () = shutdown => {}
    }
    tracing::info!(grace_secs = grace.as_secs(), "shutdown requested, draining");
    let _ = tx.send(true);
    // WebSockets are long-lived: ask them to close so draining can finish.
    hub.close_all();
    let res = tokio::time::timeout(grace, serve).await;
    stop_aux();
    // Let aborted/closing tasks release the hub so the database file is closed on return.
    for _ in 0..100 {
        if Arc::strong_count(&hub) == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    match res {
        Ok(r) => {
            tracing::info!("shutdown complete");
            r
        }
        Err(_) => {
            tracing::warn!("grace period expired, closing remaining connections");
            Ok(())
        }
    }
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Starts Telegram alerts. A configured but unusable `[alerts]` (token file
/// missing, empty or invalid) is a configuration error: the server refuses
/// to start rather than run without the alerts the owner asked for.
fn start_alerts(cfg: &ServerConfig, default_label: &str) -> io::Result<alerts::Alerts> {
    let label = if cfg.node.name.trim().is_empty() {
        default_label
    } else {
        cfg.node.name.as_str()
    };
    let a = alerts::Alerts::start(&cfg.alerts, label)
        .map_err(|e| io::Error::other(format!("configuration error: {e}")))?;
    if a.enabled() {
        tracing::info!("Telegram alerts enabled");
    }
    Ok(a)
}

/// Once per UTC day at `hour` (24 = never).
fn summary_due(unix: u64, hour: u32, last_day: &mut u64) -> bool {
    let day = unix / 86_400;
    if hour >= 24 || day == *last_day || (unix % 86_400) / 3600 < u64::from(hour) {
        return false;
    }
    *last_day = day;
    true
}

async fn primary_summary(hub: &Arc<Hub>, bans_prev: &mut u64) -> alerts::Summary {
    let s = Arc::clone(&hub.store);
    let since = unix_now().saturating_sub(86_400) * 1000;
    let new_ids = tokio::task::spawn_blocking(move || s.count_created_since(since))
        .await
        .ok()
        .and_then(Result::ok)
        .or(Some(0));
    let ab = hub.abuse.snapshot(Instant::now());
    let applied = hub
        .abuse
        .bans_applied
        .load(std::sync::atomic::Ordering::Relaxed);
    let bans_24h = applied.saturating_sub(*bans_prev);
    *bans_prev = applied;
    alerts::Summary {
        new_ids,
        online: hub.online_count(),
        calls: hub.calls_active(),
        relay_sessions: hub.relay.active(),
        relay_peak: hub
            .relay_peak
            .swap(hub.relay.active(), std::sync::atomic::Ordering::Relaxed),
        relay_mbps: hub.relay.mbps_now(),
        bans_active: ab.bans,
        bans_24h,
        throttled: ab.throttled,
    }
}

/// Attempts per probe cycle (the first one plus one retry).
const PROBE_TRIES: u32 = 2;
/// Wait for a probe reply.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
/// Pause before the retry within the same cycle.
const PROBE_RETRY_AFTER: Duration = Duration::from_millis(1500);

/// Primary with `[[nodes]]`: a load probe to every node each
/// `node_probe_secs` (retried once within the cycle). The state machine in
/// `nodewatch.rs` decides when a node is down (log at INFO, Telegram alert
/// after `node_down_after_secs`, "up again" only after a sent "down") and
/// feeds the smoothed view the directory uses.
async fn watch_nodes(hub: Arc<Hub>) {
    let nodes = hub.cfg.nodes.clone();
    let mut t = tokio::time::interval(hub.node_watch.params.poll);
    t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut nonce = u64::from_le_bytes(hub::random_bytes());
    loop {
        t.tick().await;
        // All nodes in parallel: a dead one does not delay the others.
        let mut set = tokio::task::JoinSet::new();
        for (i, n) in nodes.iter().enumerate() {
            nonce = nonce.wrapping_add(u64::from(PROBE_TRIES));
            let base = nonce;
            let addr = n.udp_addr.parse::<SocketAddr>().ok();
            set.spawn(async move {
                let attempts = match addr {
                    Some(a) => probe_node(a, base).await,
                    None => vec![false],
                };
                (i, attempts)
            });
        }
        while let Some(r) = set.join_next().await {
            let Ok((i, attempts)) = r else { continue };
            let n = &nodes[i];
            let out = hub
                .node_watch
                .record(u32::from(n.id), Instant::now(), &attempts);
            node_outcome(&hub, n, out);
        }
    }
}

/// Log line and Telegram notice for one cycle's outcome.
fn node_outcome(hub: &Hub, n: &config::RemoteNode, out: nodewatch::Outcome) {
    let name = if n.name.is_empty() {
        format!("#{}", n.id)
    } else {
        n.name.clone()
    };
    match out.change {
        Some(nodewatch::Change::Down {
            misses,
            outage,
            loss_pct,
        }) => tracing::info!(
            node = n.id,
            name = %name,
            misses,
            outage_secs = outage.as_secs(),
            loss_pct,
            "relay node down: no answer to load probes (retried) for the threshold"
        ),
        Some(nodewatch::Change::Up { outage, loss_pct }) => tracing::info!(
            node = n.id,
            name = %name,
            outage_secs = outage.as_secs(),
            loss_pct,
            "relay node up: answers load probes again"
        ),
        None => {}
    }
    let ev = match out.notice {
        Some(nodewatch::Notice::Down { outage, loss_pct }) => alerts::Event::NodeDown {
            name,
            outage_secs: outage.as_secs(),
            loss_pct,
        },
        Some(nodewatch::Notice::StillDown { outage, .. }) => alerts::Event::NodeStillDown {
            name,
            outage_secs: outage.as_secs(),
        },
        Some(nodewatch::Notice::Up { outage, loss_pct }) => alerts::Event::NodeUp {
            name,
            outage_secs: outage.as_secs(),
            loss_pct,
        },
        None => return,
    };
    hub.alert(ev);
}

/// One probe cycle to `addr`: up to [`PROBE_TRIES`] attempts with nonces
/// `base`, `base + 1`, ...; a late reply to an earlier attempt counts too.
async fn probe_node(addr: SocketAddr, base: u64) -> Vec<bool> {
    let bind: SocketAddr = if addr.is_ipv4() {
        ([0, 0, 0, 0], 0).into()
    } else {
        (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let Ok(s) = tokio::net::UdpSocket::bind(bind).await else {
        return vec![false];
    };
    let s = &s;
    nodewatch::probe_cycle(
        |i| async move {
            let nonce = base.wrapping_add(u64::from(i));
            if s.send_to(&archdesk_proto::relay::probe_load(nonce), addr)
                .await
                .is_err()
            {
                return false;
            }
            let deadline = tokio::time::Instant::now() + PROBE_TIMEOUT;
            let mut buf = [0u8; 256];
            while let Ok(Ok((n, from))) =
                tokio::time::timeout_at(deadline, s.recv_from(&mut buf)).await
            {
                if from == addr
                    && archdesk_proto::relay::parse_probe_reply(&buf[..n])
                        .is_some_and(|r| r.0.wrapping_sub(base) <= u64::from(i))
                {
                    return true;
                }
            }
            false
        },
        PROBE_TRIES,
        PROBE_RETRY_AFTER,
    )
    .await
}

/// Relay-only node (`role = "relay"`): the UDP relay and probe ports, tickets
/// validated by HMAC, no database, no HTTP. Logs its load once a minute.
pub async fn run_relay_node(
    cfg: ServerConfig,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    let keys = cfg.node.keys().map_err(io::Error::other)?;
    let alerts = start_alerts(&cfg, "relay")?;
    let udp = tokio::net::UdpSocket::bind(cfg.relay.udp_listen.trim()).await?;
    let probe = match cfg.relay.probe_listen.trim() {
        "" => None,
        a => match tokio::net::UdpSocket::bind(a).await {
            Ok(s) => Some(Arc::new(s)),
            Err(e) => {
                tracing::warn!(addr = a, error = %e, "probe port unavailable");
                None
            }
        },
    };
    let relay = Arc::new(relay::Relay::with_node(
        cfg.relay.clone(),
        cfg.node.id,
        keys,
    ));
    tracing::info!(
        node = cfg.node.id,
        name = %cfg.node.name,
        addr = %udp.local_addr()?,
        "relay node listening (relay-only: no database, no HTTP)"
    );
    let serve = tokio::spawn(Arc::clone(&relay).run_udp(Arc::new(udp), probe));
    let r2 = Arc::clone(&relay);
    alerts.send(alerts::Event::Started {
        restart: false,
        version: SERVER_VERSION.into(),
        role: format!("релей-узел {}", cfg.node.id),
    });
    let summary_hour = cfg.alerts.daily_summary_hour_utc;
    let janitor = tokio::spawn(async move {
        let mut t = tokio::time::interval(Duration::from_secs(5));
        let mut n = 0u32;
        let mut last_day = unix_now() / 86_400;
        let mut peak = 0usize;
        loop {
            t.tick().await;
            r2.sweep(Instant::now());
            peak = peak.max(r2.active());
            if let Some((sessions, max, mbps, total_mbps)) = r2.saturation() {
                alerts.send(alerts::Event::RelaySaturation {
                    sessions,
                    max,
                    mbps,
                    total_mbps,
                });
            }
            if summary_due(unix_now(), summary_hour, &mut last_day) {
                alerts.send(alerts::Event::DailySummary(alerts::Summary {
                    relay_sessions: r2.active(),
                    relay_peak: std::mem::replace(&mut peak, r2.active()),
                    relay_mbps: r2.mbps_now(),
                    ..alerts::Summary::default()
                }));
            }
            n += 1;
            if n.is_multiple_of(12) {
                let l = r2.load();
                tracing::info!(
                    sessions = l.active,
                    max = l.max,
                    mbps = l.used_mbps,
                    load = l.score,
                    tickets_ok = r2.tickets_ok.load(std::sync::atomic::Ordering::Relaxed),
                    tickets_rejected = r2
                        .tickets_rejected
                        .load(std::sync::atomic::Ordering::Relaxed),
                    "relay node load"
                );
            }
        }
    });
    shutdown.await;
    serve.abort();
    janitor.abort();
    tracing::info!("relay node stopped");
    Ok(())
}

/// Resolves on Ctrl+C, and on SIGTERM on Unix (systemd stop).
pub async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    {
        let term = async {
            match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
                Ok(mut s) => {
                    s.recv().await;
                }
                Err(_) => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            () = ctrl_c => {}
            () = term => {}
        }
    }
    #[cfg(not(unix))]
    ctrl_c.await;
}
