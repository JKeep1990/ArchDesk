//! HTTP registration (`/api/v1/register`) and the signaling WebSocket (`/ws`).

use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use archdesk_proto::auth::{self, KEY_LEN, NONCE_LEN};
use archdesk_proto::codec::{Decoded, MAX_SIGNALING_MSG, decode_signaling, encode_signaling};
use archdesk_proto::signaling::{
    self as sig, Challenge, Envelope, RegisterParams, RegisterRequest, RegisterResponse, Welcome,
    envelope::Body, error::Code,
};
use archdesk_proto::version::server_accepts;
use archdesk_proto::{DeviceId, PROTO_VERSION};
use axum::body::Bytes;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use ed25519_dalek::{Signature, VerifyingKey};
use prost::Message as _;
use tokio::sync::mpsc;

use crate::hub::{Hub, OUTBOX, Out, Route, ip_key, random_bytes};

/// Login records are updated at most this often per device (one disk commit each).
const TOUCH_EVERY_MS: u64 = 3600 * 1000;
/// Protocol violations tolerated on one connection before it is closed.
const MAX_VIOLATIONS: u32 = 20;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The client's real address. nginx (on loopback) passes it in `X-Real-IP`
/// or as the last `X-Forwarded-For` entry; anyone else is taken at face value.
/// `trust_proxy`: the request proved to come from the local nginx
/// (`Hub::client_ip` checks the `X-ArchDesk-Proxy` secret).
pub fn client_ip(headers: &HeaderMap, peer: IpAddr, trust_proxy: bool) -> IpAddr {
    if trust_proxy && peer.is_loopback() {
        let parse = |v: &HeaderValue| v.to_str().ok()?.trim().parse::<IpAddr>().ok();
        if let Some(ip) = headers.get("x-real-ip").and_then(parse) {
            return ip;
        }
        if let Some(ip) = headers
            .get_all("x-forwarded-for")
            .iter()
            .next_back()
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.rsplit(',').next())
            .and_then(|s| s.trim().parse().ok())
        {
            return ip;
        }
    }
    peer
}

fn proto_response(status: StatusCode, body: Vec<u8>) -> Response {
    (
        status,
        [(header::CONTENT_TYPE, "application/x-protobuf")],
        body,
    )
        .into_response()
}

fn error_response(status: StatusCode, code: Code, retry: Duration, msg: &str) -> Response {
    let body = sig::Error {
        code: code as i32,
        retry_after_ms: u32::try_from(retry.as_millis()).unwrap_or(u32::MAX),
        message: msg.into(),
    }
    .encode_to_vec();
    let mut r = proto_response(status, body);
    if status == StatusCode::TOO_MANY_REQUESTS {
        let secs = retry.as_secs().max(1).to_string();
        if let Ok(v) = HeaderValue::from_str(&secs) {
            r.headers_mut().insert(header::RETRY_AFTER, v);
        }
    }
    r
}

fn rate_limited(hub: &Hub, wait: Duration) -> Response {
    hub.metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
    error_response(
        StatusCode::TOO_MANY_REQUESTS,
        Code::RateLimited,
        wait,
        "rate limited",
    )
}

/// 1.16 hardware hint: exactly 32 bytes, else none.
fn hint(b: &[u8]) -> Option<crate::abuse::HwHash> {
    <crate::abuse::HwHash>::try_from(b).ok()
}

/// `?hw=<64 hex>` of `GET /api/v1/register`.
fn query_hint(q: Option<&str>) -> Option<crate::abuse::HwHash> {
    let v = q?.split('&').find_map(|kv| kv.strip_prefix("hw="))?;
    if v.len() != 64 || !v.is_ascii() {
        return None;
    }
    let mut h = [0u8; 32];
    for (i, b) in h.iter_mut().enumerate() {
        *b = u8::from_str_radix(&v[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(h)
}

pub async fn register_params(
    State(hub): State<Arc<Hub>>,
    ConnectInfo(crate::PeerAddr(peer)): ConnectInfo<crate::PeerAddr>,
    headers: HeaderMap,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
) -> Response {
    let ip = ip_key(hub.client_ip(&headers, peer.ip()));
    let now = Instant::now();
    // Per subnet, then per source; nothing is written to the abuse tables.
    if let Err(wait) = hub.check_register_params(ip, now) {
        tracing::debug!(%ip, "register params: rate limited");
        return rate_limited(&hub, wait);
    }
    let hw = query_hint(query.as_deref());
    proto_response(
        StatusCode::OK,
        RegisterParams {
            pow_bits: hub.abuse.pow_bits(ip, hw.as_ref(), now),
        }
        .encode_to_vec(),
    )
}

fn verify(pubkey: &[u8; KEY_LEN], msg: &[u8], sig: &[u8]) -> bool {
    let Ok(sig) = <[u8; 64]>::try_from(sig) else {
        return false;
    };
    let Ok(vk) = VerifyingKey::from_bytes(pubkey) else {
        return false;
    };
    vk.verify_strict(msg, &Signature::from_bytes(&sig)).is_ok()
}

pub async fn register(
    State(hub): State<Arc<Hub>>,
    ConnectInfo(crate::PeerAddr(peer)): ConnectInfo<crate::PeerAddr>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let ip = ip_key(hub.client_ip(&headers, peer.ip()));
    let now = Instant::now();
    if let Err(wait) = hub.check_register_any(ip, now) {
        return rate_limited(&hub, wait);
    }
    let bad = |hub: &Hub, status, code, msg| {
        hub.metrics
            .registrations_rejected
            .fetch_add(1, Ordering::Relaxed);
        error_response(status, code, Duration::ZERO, msg)
    };
    let Ok(req) = RegisterRequest::decode(body) else {
        return bad(&hub, StatusCode::BAD_REQUEST, Code::BadRequest, "malformed");
    };
    let (Ok(ed), Ok(x)) = (
        <[u8; KEY_LEN]>::try_from(req.ed25519_pub.as_slice()),
        <[u8; KEY_LEN]>::try_from(req.x25519_pub.as_slice()),
    ) else {
        return bad(
            &hub,
            StatusCode::BAD_REQUEST,
            Code::BadRequest,
            "key length",
        );
    };
    let hw = hint(&req.hw_hint);
    // 1.16: adaptive difficulty (the value given in GET is honoured once).
    let bits = auth::pow_zero_bits(&ed, &x, req.pow_nonce);
    if hub.abuse.check_pow(ip, hw.as_ref(), bits, now).is_err() {
        return bad(
            &hub,
            StatusCode::FORBIDDEN,
            Code::Unauthorized,
            "proof of work",
        );
    }
    if !verify(&ed, &auth::register_payload(&ed, &x), &req.sig) {
        return bad(&hub, StatusCode::FORBIDDEN, Code::Unauthorized, "signature");
    }
    // Audit A2: a closed server only gives registered keys their ID back.
    let closed = hub.cfg.registration_closed();
    // Only *new* IDs count against the registration quotas (classic per-IP
    // bucket, then the anti-abuse caps / bans).
    let quota = if closed {
        Ok(())
    } else {
        hub.lim_register_new.check(&ip, now)
    };
    let refusal = if closed || quota.is_err() {
        None
    } else {
        hub.abuse.check_register(ip, hw.as_ref(), now).err()
    };
    let ver: String = req.client_ver.chars().take(32).collect();
    let h = Arc::clone(&hub);
    let over_quota = quota.is_err() || refusal.is_some();
    let res = tokio::task::spawn_blocking(move || {
        if over_quota || closed {
            // Over quota / closed: only an already registered key may get its ID back.
            return Ok(h.store.lookup_key(&ed)?.map(|id| (id, true)));
        }
        h.store
            .register_with(&ed, &x, &ver, now_ms(), hw, || {
                u32::from_le_bytes(random_bytes())
            })
            .map(Some)
    })
    .await;
    match res {
        Ok(Ok(None)) if closed => bad(
            &hub,
            StatusCode::FORBIDDEN,
            Code::Unauthorized,
            "registration closed: ask the server admin to add this device",
        ),
        Ok(Ok(None)) => match refusal {
            Some(crate::abuse::Refusal::Banned { retry }) => {
                hub.metrics
                    .registrations_rejected
                    .fetch_add(1, Ordering::Relaxed);
                error_response(
                    StatusCode::FORBIDDEN,
                    Code::RateLimited,
                    retry,
                    "temporarily blocked (abuse protection)",
                )
            }
            Some(crate::abuse::Refusal::Capped { retry, why }) => {
                hub.abuse.note_refused(ip, hw.as_ref(), now);
                if quota.is_ok() {
                    hub.lim_register_new.give_back(&ip);
                }
                hub.metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
                error_response(StatusCode::TOO_MANY_REQUESTS, Code::RateLimited, retry, why)
            }
            None => {
                hub.abuse.note_refused(ip, hw.as_ref(), now);
                rate_limited(&hub, quota.err().unwrap_or(Duration::from_secs(60)))
            }
        },
        Ok(Ok(Some((id, true)))) => {
            if quota.is_ok() && !closed {
                hub.lim_register_new.give_back(&ip);
            }
            hub.metrics
                .registrations_existing
                .fetch_add(1, Ordering::Relaxed);
            ok_registered(id, true)
        }
        Ok(Ok(Some((id, false)))) => {
            hub.metrics
                .registrations_new
                .fetch_add(1, Ordering::Relaxed);
            hub.abuse.note_registered(ip, hw.as_ref(), now);
            tracing::info!(%id, %ip, verified = hw.is_some(), "device registered");
            ok_registered(id, false)
        }
        Ok(Err(e)) => {
            tracing::error!(error = %e, "register: database error");
            hub.alert(crate::alerts::Event::Error {
                what: "база данных: регистрация".into(),
            });
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                Code::Internal,
                Duration::ZERO,
                "database",
            )
        }
        Err(e) => {
            tracing::error!(error = %e, "register: task failed");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                Code::Internal,
                Duration::ZERO,
                "internal",
            )
        }
    }
}

fn ok_registered(id: DeviceId, existing: bool) -> Response {
    proto_response(
        StatusCode::OK,
        RegisterResponse {
            device_id: id.get(),
            existing,
        }
        .encode_to_vec(),
    )
}

/// Holds one per-IP WebSocket slot; released on drop.
pub struct IpSlot {
    hub: Arc<Hub>,
    ip: IpAddr,
}

impl Drop for IpSlot {
    fn drop(&mut self) {
        self.hub.ip_release(self.ip);
        self.hub.metrics.ws_open.fetch_sub(1, Ordering::Relaxed);
    }
}

/// One of `limits.max_pending_logins` slots: held from the upgrade until the
/// login finished (or failed / timed out); released on drop.
pub struct LoginSlot(Arc<Hub>);

impl LoginSlot {
    pub fn acquire(hub: &Arc<Hub>) -> Option<LoginSlot> {
        let max = hub.cfg.limits.max_pending_logins;
        hub.pending_logins
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < max).then_some(n + 1)
            })
            .ok()
            .map(|_| LoginSlot(Arc::clone(hub)))
    }
}

impl Drop for LoginSlot {
    fn drop(&mut self) {
        self.0.pending_logins.fetch_sub(1, Ordering::AcqRel);
    }
}

pub async fn ws_upgrade(
    State(hub): State<Arc<Hub>>,
    ConnectInfo(crate::PeerAddr(peer)): ConnectInfo<crate::PeerAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let ip = ip_key(hub.client_ip(&headers, peer.ip()));
    if let Err(wait) = hub.lim_ws.check(&ip, Instant::now()) {
        return rate_limited(&hub, wait);
    }
    // Audit A10: unauthenticated sockets are bounded server-wide.
    let Some(login_slot) = LoginSlot::acquire(&hub) else {
        return rate_limited(&hub, Duration::from_secs(5));
    };
    if !hub.ip_acquire(ip) {
        return rate_limited(&hub, Duration::from_secs(10));
    }
    hub.metrics.ws_open.fetch_add(1, Ordering::Relaxed);
    let slot = IpSlot {
        hub: Arc::clone(&hub),
        ip,
    };
    ws.max_message_size(MAX_SIGNALING_MSG)
        .max_frame_size(MAX_SIGNALING_MSG)
        // Small per-connection buffers: thousands of idle sockets must stay cheap.
        .read_buffer_size(4 * 1024)
        .write_buffer_size(0)
        .max_write_buffer_size(256 * 1024)
        .on_upgrade(move |socket| connection(hub, socket, ip, slot, login_slot))
}

/// `GET /relay/<hex token>?side=0|1`: WebSocket relay for TCP-only networks.
/// One binary WS message = one E2E datagram.
pub async fn relay_ws(
    State(hub): State<Arc<Hub>>,
    axum::extract::Path(token): axum::extract::Path<String>,
    axum::extract::RawQuery(query): axum::extract::RawQuery,
    ConnectInfo(crate::PeerAddr(peer)): ConnectInfo<crate::PeerAddr>,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let ip = ip_key(hub.client_ip(&headers, peer.ip()));
    if let Err(wait) = hub.lim_ws.check(&ip, Instant::now()) {
        return rate_limited(&hub, wait);
    }
    let Some(token) = archdesk_proto::relay::parse_token_hex(&token) else {
        return error_response(
            StatusCode::NOT_FOUND,
            Code::NotFound,
            Duration::ZERO,
            "no such relay",
        );
    };
    if !hub.relay.exists(&token) {
        return error_response(
            StatusCode::NOT_FOUND,
            Code::NotFound,
            Duration::ZERO,
            "no such relay",
        );
    }
    let side = u8::from(
        query
            .as_deref()
            .is_some_and(|q| q.split('&').any(|kv| kv == "side=1")),
    );
    if !hub.ip_acquire(ip) {
        return rate_limited(&hub, Duration::from_secs(10));
    }
    hub.metrics.ws_open.fetch_add(1, Ordering::Relaxed);
    let slot = IpSlot {
        hub: Arc::clone(&hub),
        ip,
    };
    ws.max_message_size(4096)
        .max_frame_size(4096)
        .read_buffer_size(4 * 1024)
        .write_buffer_size(0)
        .max_write_buffer_size(512 * 1024)
        .on_upgrade(move |socket| relay_conn(hub, socket, token, side, slot))
}

async fn relay_conn(hub: Arc<Hub>, mut ws: WebSocket, token: [u8; 16], side: u8, _slot: IpSlot) {
    let (tx, mut rx) = mpsc::channel::<crate::relay::WsItem>(256);
    let st = hub.relay.bind_ws(token, side, tx.clone(), Instant::now());
    if st != archdesk_proto::relay::BindStatus::Ok {
        let _ = ws
            .send(Message::Binary(
                archdesk_proto::relay::bind_reply(&token, st).into(),
            ))
            .await;
        let _ = ws.send(Message::Close(None)).await;
        return;
    }
    let _ = ws
        .send(Message::Binary(
            archdesk_proto::relay::bind_reply(&token, st).into(),
        ))
        .await;
    let idle = Duration::from_secs(hub.cfg.idle_timeout_secs);
    let deadline = tokio::time::sleep(idle);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            m = ws.recv() => match m {
                Some(Ok(Message::Binary(b))) => {
                    deadline.as_mut().reset(tokio::time::Instant::now() + idle);
                    if b.first().is_none_or(|t| *t < archdesk_proto::relay::FIRST_PEER_TYPE) {
                        continue;
                    }
                    match hub.relay.route_ws(&token, side, b.len(), Instant::now()) {
                        Some(crate::relay::Dest::Ws(peer)) => { let _ = peer.try_send((Instant::now(), b.to_vec())); }
                        Some(crate::relay::Dest::Udp(addr)) => {
                            let sock = hub.relay_socket.lock().unwrap_or_else(|e| e.into_inner()).clone();
                            if let Some(s) = sock { let _ = s.send_to(&b, addr).await; }
                        }
                        None => {}
                    }
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {
                    deadline.as_mut().reset(tokio::time::Instant::now() + idle);
                }
                Some(Ok(Message::Text(_))) => {}
                Some(Ok(Message::Close(_)) | Err(_)) | None => break,
            },
            o = rx.recv() => match o {
                Some((at, b)) => {
                    hub.relay.note_ws_wait(at.elapsed().as_micros() as u64);
                    if ws.send(Message::Binary(b.into())).await.is_err() { break }
                }
                None => break,
            },
            () = &mut deadline => break,
        }
    }
    hub.relay.unbind_ws(&token, side, &tx);
}

enum Fail {
    /// Send this error (envelope id, code, text) and close.
    Reply(u64, Code, &'static str),
    /// Close silently (peer gone / timeout).
    Gone,
}

async fn recv_env(ws: &mut WebSocket) -> Result<Envelope, Fail> {
    loop {
        match ws.recv().await {
            Some(Ok(Message::Binary(b))) => {
                return match decode_signaling(&b) {
                    Ok(Decoded::Known(e)) => Ok(e),
                    Ok(Decoded::Unknown { id }) => {
                        Err(Fail::Reply(id, Code::BadRequest, "expected login"))
                    }
                    Err(_) => Err(Fail::Reply(0, Code::BadRequest, "malformed")),
                };
            }
            Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
            Some(Ok(Message::Text(_))) => {
                return Err(Fail::Reply(0, Code::BadRequest, "binary only"));
            }
            Some(Ok(Message::Close(_)) | Err(_)) | None => return Err(Fail::Gone),
        }
    }
}

/// Hello -> (resume | Challenge -> Auth). Returns the device and whether it resumed.
async fn login(hub: &Hub, ws: &mut WebSocket, ip: IpAddr) -> Result<(Route, u64, bool), Fail> {
    let env = recv_env(ws).await?;
    let Some(Body::Hello(hello)) = env.body else {
        return Err(Fail::Reply(env.id, Code::BadRequest, "expected Hello"));
    };
    let client_v = hello
        .proto_ver
        .or(env.v)
        .map(Into::into)
        .unwrap_or(PROTO_VERSION);
    if server_accepts(PROTO_VERSION, client_v).is_err() {
        return Err(Fail::Reply(
            env.id,
            Code::IncompatibleVersion,
            "incompatible protocol",
        ));
    }
    let Ok(id) = DeviceId::from_u32(hello.device_id) else {
        return Err(Fail::Reply(env.id, Code::BadRequest, "invalid device id"));
    };
    // L10: a resume token never replaces the signature; it only restores the
    // routed sessions / mailbox AFTER a fresh challenge-response.
    let dev = match hub.store.get(id) {
        // Given to another key by `--admin-rebind-id`: no key logs in here.
        Ok(Some(d)) if d.flags & crate::store::FLAG_RETIRED != 0 => {
            hub.metrics.auth_failures.fetch_add(1, Ordering::Relaxed);
            return Err(Fail::Reply(
                env.id,
                Code::Unauthorized,
                "this ID was retired (moved to another key)",
            ));
        }
        Ok(Some(d)) => d,
        Ok(None) => {
            return Err(Fail::Reply(
                env.id,
                Code::NotFound,
                "unknown device, register again",
            ));
        }
        Err(e) => {
            tracing::error!(error = %e, "login: database error");
            hub.alert(crate::alerts::Event::Error {
                what: "база данных: вход".into(),
            });
            return Err(Fail::Reply(env.id, Code::Internal, "database"));
        }
    };
    // 1.10 companion: the device key admits a second key (outgoing only).
    let companion = !hello.companion_pub.is_empty();
    let login_key = if companion {
        match companion_key(&dev.ed25519_pub, id.get(), &hello, now_ms() / 1000) {
            Some(k) => k,
            None => {
                hub.metrics.auth_failures.fetch_add(1, Ordering::Relaxed);
                hub.abuse.note_auth_failure(ip, Instant::now());
                return Err(Fail::Reply(
                    env.id,
                    Code::Unauthorized,
                    "bad companion certificate",
                ));
            }
        }
    } else {
        dev.ed25519_pub
    };
    let route = Route {
        id,
        companion,
        agent: companion && hello.ui_role == archdesk_proto::UI_ROLE_AGENT,
    };
    let nonce: [u8; NONCE_LEN] = random_bytes();
    let ch = encode_signaling(
        env.id,
        Body::Challenge(Challenge {
            nonce: nonce.to_vec(),
        }),
    );
    if ws.send(Message::Binary(ch.into())).await.is_err() {
        return Err(Fail::Gone);
    }
    let env2 = recv_env(ws).await?;
    let Some(Body::Auth(a)) = env2.body else {
        return Err(Fail::Reply(env2.id, Code::BadRequest, "expected Auth"));
    };
    if !verify(&login_key, &auth::auth_payload(&nonce, id.get()), &a.sig) {
        hub.metrics.auth_failures.fetch_add(1, Ordering::Relaxed);
        hub.abuse.note_auth_failure(ip, Instant::now());
        return Err(Fail::Reply(env2.id, Code::Unauthorized, "bad signature"));
    }
    // Audit A4: only an authenticated login may change how its route rings.
    hub.set_headless(route, hello.ui_role == archdesk_proto::UI_ROLE_HEADLESS);
    // 1.16 anti-abuse: owner facts (hint of this login, else the stored one).
    let sent_hint = hint(&hello.hw_hint);
    hub.abuse.note_login(
        id.get(),
        sent_hint.or(dev.hw_hash),
        dev.created_at,
        ip,
        Instant::now(),
    );
    if companion {
        // The service owns presence and the device record.
        return Ok((route, env2.id, false));
    }
    hub.set_visible(id, hello.presence_visible);
    if !hello.resume_token.is_empty() && hub.take_resume(&hello.resume_token, id, Instant::now()) {
        hub.metrics.logins_resumed.fetch_add(1, Ordering::Relaxed);
        return Ok((route, env2.id, true));
    }
    let now = now_ms();
    let ver = hello.client_ver.chars().take(32).collect::<String>();
    let new_hint = sent_hint.filter(|h| dev.hw_hash.as_ref() != Some(h));
    if now.saturating_sub(dev.last_seen_at) > TOUCH_EVERY_MS
        || (ver != dev.client_ver && !ver.is_empty())
        || new_hint.is_some()
    {
        let store = Arc::clone(&hub.store);
        // Best effort, off the async workers.
        tokio::task::spawn_blocking(move || {
            if let Err(e) = store.touch_with(id, now, &ver, new_hint) {
                tracing::warn!(error = %e, "touch failed");
            }
        });
    }
    Ok((route, env2.id, false))
}

/// The companion key admitted by the device key `device_pub` (valid, unexpired).
pub fn companion_key(
    device_pub: &[u8; KEY_LEN],
    device_id: u32,
    h: &sig::Hello,
    now_s: u64,
) -> Option<[u8; KEY_LEN]> {
    let key = <[u8; KEY_LEN]>::try_from(h.companion_pub.as_slice()).ok()?;
    if h.companion_expires <= now_s || key == *device_pub {
        return None;
    }
    verify(
        device_pub,
        &auth::companion_payload(device_id, &key, h.companion_expires),
        &h.companion_sig,
    )
    .then_some(key)
}

async fn send_bin(ws: &mut WebSocket, b: Vec<u8>) -> bool {
    ws.send(Message::Binary(b.into())).await.is_ok()
}

async fn connection(
    hub: Arc<Hub>,
    mut ws: WebSocket,
    ip: IpAddr,
    _slot: IpSlot,
    login_slot: LoginSlot,
) {
    let auth_timeout = Duration::from_secs(hub.cfg.auth_timeout_secs);
    let logged_in = tokio::time::timeout(auth_timeout, login(&hub, &mut ws, ip)).await;
    drop(login_slot);
    let (device, env_id, resumed) = match logged_in {
        Ok(Ok(x)) => x,
        Ok(Err(Fail::Reply(id, code, msg))) => {
            tracing::debug!(%ip, ?code, msg, "login refused");
            let e = encode_signaling(
                id,
                Body::Error(sig::Error {
                    code: code as i32,
                    retry_after_ms: 0,
                    message: msg.into(),
                }),
            );
            let _ = send_bin(&mut ws, e).await;
            let _ = ws.send(Message::Close(None)).await;
            return;
        }
        Ok(Err(Fail::Gone)) | Err(_) => return,
    };

    let (tx, mut rx) = mpsc::channel::<Out>(OUTBOX);
    let conn = hub.next_conn_id();
    let resume = random_bytes::<32>();
    let Some(queued) = hub.go_online(device, conn, tx, resume, Instant::now()) else {
        let e = encode_signaling(
            env_id,
            Body::Error(sig::Error {
                code: Code::RateLimited as i32,
                retry_after_ms: 30_000,
                message: "server full".into(),
            }),
        );
        let _ = send_bin(&mut ws, e).await;
        return;
    };
    hub.metrics.logins.fetch_add(1, Ordering::Relaxed);
    tracing::debug!(%device, %ip, resumed, "online");
    let welcome = encode_signaling(
        env_id,
        Body::Welcome(Welcome {
            server_time_ms: now_ms(),
            features: vec![
                "presence.v1".into(),
                "resume.v1".into(),
                "calls.v1".into(),
                "calls.notify.v1".into(),
                "calls.ack.v1".into(),
                "calls.moderate.v1".into(),
                "abuse.hw.v1".into(),
            ],
            resume_token: resume.to_vec(),
            resume_ttl_s: u32::try_from(hub.cfg.resume_ttl_secs).unwrap_or(u32::MAX),
            heartbeat_s: u32::try_from(hub.cfg.heartbeat_secs).unwrap_or(u32::MAX),
            server_proto: Some(PROTO_VERSION.into()),
            relay_nodes: hub.node_list(),
        }),
    );
    let mut alive = send_bin(&mut ws, welcome).await;
    for m in queued {
        if !alive {
            break;
        }
        alive = send_bin(&mut ws, m).await;
    }

    let idle = Duration::from_secs(hub.cfg.idle_timeout_secs);
    let rate =
        crate::ratelimit::Rate::per_sec(hub.cfg.limits.msgs_per_sec, hub.cfg.limits.msgs_burst);
    let mut bucket = crate::ratelimit::Bucket::new(rate, Instant::now());
    let mut violations = 0u32;
    let deadline = tokio::time::sleep(idle);
    tokio::pin!(deadline);
    while alive {
        tokio::select! {
            m = ws.recv() => {
                let b = match m {
                    Some(Ok(Message::Binary(b))) => b,
                    Some(Ok(Message::Ping(_) | Message::Pong(_))) => {
                        deadline.as_mut().reset(tokio::time::Instant::now() + idle);
                        continue;
                    }
                    Some(Ok(Message::Text(_))) => {
                        violations += 1;
                        if violations > MAX_VIOLATIONS { break; }
                        continue;
                    }
                    Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                };
                let now = Instant::now();
                deadline.as_mut().reset(tokio::time::Instant::from_std(now + idle));
                if let Err(wait) = bucket.take(rate, now) {
                    hub.metrics.rate_limited.fetch_add(1, Ordering::Relaxed);
                    violations += 1;
                    if violations > MAX_VIOLATIONS { break; }
                    let id = match decode_signaling(&b) { Ok(Decoded::Known(e)) => e.id, _ => 0 };
                    let e = encode_signaling(id, Body::Error(sig::Error {
                        code: Code::RateLimited as i32,
                        retry_after_ms: u32::try_from(wait.as_millis()).unwrap_or(u32::MAX),
                        message: "slow down".into(),
                    }));
                    alive = send_bin(&mut ws, e).await;
                    continue;
                }
                let replies = match decode_signaling(&b) {
                    Ok(Decoded::Known(Envelope { id, body: Some(body), .. })) => hub.handle(device, id, body, now),
                    // Unknown message types from newer clients are ignored (ARCHITECTURE В§7).
                    Ok(_) => Vec::new(),
                    Err(_) => {
                        violations += 1;
                        if violations > MAX_VIOLATIONS { break; }
                        vec![encode_signaling(0, Body::Error(sig::Error {
                            code: Code::BadRequest as i32, retry_after_ms: 0, message: "malformed".into(),
                        }))]
                    }
                };
                for r in replies {
                    if !send_bin(&mut ws, r).await { alive = false; break; }
                }
            }
            o = rx.recv() => match o {
                Some(Out::Msg(b)) => alive = send_bin(&mut ws, b).await,
                Some(Out::Close(reason)) => {
                    tracing::debug!(%device, reason, "closing");
                    break;
                }
                None => break,
            },
            () = &mut deadline => {
                tracing::debug!(%device, "idle timeout");
                break;
            }
        }
    }
    let _ = ws.send(Message::Close(None)).await;
    hub.go_offline(device, conn, Instant::now());
    tracing::debug!(%device, "offline");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn companion_certificate_is_checked() {
        use ed25519_dalek::{Signer, SigningKey};
        let dev = SigningKey::from_bytes(&[7; 32]);
        let comp = SigningKey::from_bytes(&[9; 32]);
        let dev_pub = dev.verifying_key().to_bytes();
        let cpub = comp.verifying_key().to_bytes();
        let hello = |id: u32, exp: u64, key: &SigningKey| sig::Hello {
            device_id: id,
            companion_pub: cpub.to_vec(),
            companion_expires: exp,
            companion_sig: key
                .sign(&auth::companion_payload(id, &cpub, exp))
                .to_bytes()
                .to_vec(),
            ..Default::default()
        };
        assert_eq!(
            companion_key(&dev_pub, 5, &hello(5, 100, &dev), 50),
            Some(cpub)
        );
        assert_eq!(
            companion_key(&dev_pub, 5, &hello(5, 100, &dev), 100),
            None,
            "expired"
        );
        assert_eq!(
            companion_key(&dev_pub, 6, &hello(5, 100, &dev), 50),
            None,
            "other ID"
        );
        assert_eq!(
            companion_key(&dev_pub, 5, &hello(5, 100, &comp), 50),
            None,
            "self-signed"
        );
    }

    #[test]
    fn real_ip_only_from_loopback_proxy() {
        let mut h = HeaderMap::new();
        h.insert(
            "x-forwarded-for",
            HeaderValue::from_static("10.0.0.1, 203.0.113.7"),
        );
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        let other: IpAddr = "198.51.100.1".parse().unwrap();
        assert_eq!(
            client_ip(&h, lo, true),
            "203.0.113.7".parse::<IpAddr>().unwrap()
        );
        assert_eq!(client_ip(&h, other, true), other);
        assert_eq!(client_ip(&h, lo, false), lo);
        h.insert("x-real-ip", HeaderValue::from_static("192.0.2.9"));
        assert_eq!(
            client_ip(&h, lo, true),
            "192.0.2.9".parse::<IpAddr>().unwrap()
        );
        h.insert("x-real-ip", HeaderValue::from_static("garbage"));
        assert_eq!(
            client_ip(&h, lo, true),
            "203.0.113.7".parse::<IpAddr>().unwrap()
        );
    }
}
