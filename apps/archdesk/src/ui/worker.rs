//! Background signaling worker for the window: keeps the device online,
//! reconnects with backoff (250 ms → 5 s, then 60 s), accepts incoming
//! sessions (host) and opens sessions by ID (controller). It blocks on one
//! channel (commands + network events), so an idle client costs no CPU
//! besides the 25 s heartbeat.

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use archdesk_proto::DeviceId;
use archdesk_proto::signaling::{self as sig, Envelope, connect_reject, envelope::Body};
use archdesk_session::{Endpoint, Handle, Role, Status};

use super::conn;
use crate::identity::Identity;
use crate::session_win::{self, SessionOpts};
use crate::signal::{self, Signal, Sink};

pub enum Cmd {
    /// Open a session to `id` with the password shown on that PC.
    Connect(DeviceId, String),
    /// New signaling URL (settings changed); empty = disabled.
    Server(String),
    /// New media/quality defaults (settings changed).
    Opts(SessionOpts),
    /// Abandon the pending connect request (Cancel button / overall timeout).
    Cancel,
    /// Log in again now (Retry after automatic retries stopped).
    Reconnect,
    /// The window is closing: cancel everything and end the thread.
    Shutdown,
    /// Something queued for the signaling loop (relay node re-allocation).
    Wake,
    /// Which of these address-book IDs are online (at most 64).
    Presence(Vec<u32>),
    /// 1.11: a Call* message from the call runtime.
    CallSend(Body),
}

#[derive(Debug, Clone, PartialEq)]
pub enum NetState {
    NoServer,
    Connecting,
    Online,
    Offline(String),
}

#[derive(Debug, Clone)]
pub enum Note {
    Net(NetState),
    /// Address-book IDs that are online and visible (presence opt-in).
    Presence(Vec<u32>),
    /// Next automatic login attempt (None = retries stopped, waiting for Retry).
    NetRetry(Option<Instant>),
    MyId(DeviceId),
    /// 1.11: someone invites this PC to a call.
    CallInvited(sig::CallInvited),
    /// The invitation for this call id was withdrawn / expired.
    CallInviteGone(Vec<u8>),
    /// 1.12: answered on another login of this ID (window vs. agent).
    CallInviteSettled(Vec<u8>),
    ConnectFailed {
        id: DeviceId,
        err: String,
    },
    /// A controller session started; the handle drives the toolbar.
    Controller {
        id: DeviceId,
        handle: Handle,
    },
    /// Status of a session (either role).
    Session {
        id: DeviceId,
        role: Role,
        status: Status,
    },
}

enum Ev {
    Cmd(Cmd),
    /// (connection generation, message or `None` = lost)
    Net(u64, Option<Envelope>),
}

#[derive(Clone)]
pub struct Worker {
    tx: Sender<Ev>,
}

impl Worker {
    pub fn send(&self, c: Cmd) {
        let _ = self.tx.send(Ev::Cmd(c));
    }
}

struct Pending {
    req: u64,
    target: DeviceId,
    password: String,
    t0: Instant,
    ack: Option<sig::ConnectAck>,
    ep: Option<Endpoint>,
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

type Notify = Arc<dyn Fn(Note) + Send + Sync>;

/// Starts the worker thread. `notify` is called on worker/session threads;
/// `password` is the host's current one-time password.
pub fn spawn(
    server: String,
    ident_path: PathBuf,
    cfg_path: PathBuf,
    opts: SessionOpts,
    password: Arc<Mutex<String>>,
    notify: impl Fn(Note) + Send + Sync + 'static,
) -> Worker {
    let (tx, rx) = mpsc::channel::<Ev>();
    let me = tx.clone();
    let notify: Notify = Arc::new(notify);
    let _ = std::thread::Builder::new()
        .name("ui-signal".into())
        .spawn(move || run(server, ident_path, cfg_path, opts, password, notify, me, rx));
    Worker { tx }
}

/// The session in which somebody controls this PC from its window.
/// The unattended service of this PC runs. Unit tests never depend on it: a
/// developer PC with the service installed would otherwise send every worker
/// into companion mode.
fn service_running() -> bool {
    !cfg!(test) && crate::service_win::is_running()
}

struct HostSlot {
    peer: DeviceId,
    handle: archdesk_session::Handle,
    link: Arc<session_win::Link>,
}

struct W {
    server: String,
    path: PathBuf,
    opts: SessionOpts,
    password: Arc<Mutex<String>>,
    notify: Notify,
    /// The running host session, if any.
    host: session_win::Slots<HostSlot>,
    trust: Arc<crate::session_win::ConfigTrust>,
    sessions: Vec<Handle>,
    /// Controller sessions: live quality changes from Settings go here.
    controllers: Vec<Handle>,
    /// Session token -> (handle, relay side): relay node moves (1.9).
    by_token: Vec<(Vec<u8>, Handle, u8)>,
    /// Envelope ids of call requests (their errors go to the call runtime).
    call_reqs: std::collections::VecDeque<u64>,
}

#[allow(clippy::too_many_arguments)]
fn run(
    server: String,
    path: PathBuf,
    cfg_path: PathBuf,
    opts: SessionOpts,
    password: Arc<Mutex<String>>,
    notify: Notify,
    me: Sender<Ev>,
    rx: mpsc::Receiver<Ev>,
) {
    let mut w = W {
        server,
        path,
        opts,
        password,
        notify,
        host: session_win::Slots::default(),
        trust: crate::session_win::ConfigTrust::new(cfg_path),
        sessions: Vec::new(),
        controllers: Vec::new(),
        by_token: Vec::new(),
        call_reqs: std::collections::VecDeque::new(),
    };
    {
        let me = me.clone();
        crate::relay_nodes::set_wake(Box::new(move || {
            let _ = me.send(Ev::Cmd(Cmd::Wake));
        }));
    }
    let mut ident = match Identity::load_or_create(&w.path) {
        Ok((i, _)) => Some(i),
        Err(e) => {
            (w.notify)(Note::Net(NetState::Offline(e)));
            None
        }
    };
    if let Some(id) = ident.as_ref().and_then(|i| i.device_id) {
        (w.notify)(Note::MyId(id));
    }
    let mut signal: Option<Signal> = None;
    let mut generation = 0u64;
    let mut failures = 0u32;
    let mut next_try = Some(Instant::now());
    let mut pending: Option<Pending> = None;
    let mut agent_fails = 0u32;
    if w.server.trim().is_empty() {
        (w.notify)(Note::Net(NetState::NoServer));
    }

    loop {
        // The unattended service owns this PC's ID while it runs: the window
        // goes online as its companion (1.10: same ID, outgoing sessions;
        // incoming ones stay with the service), or stays offline without one.
        let svc_on =
            signal.is_none() && next_try.is_some_and(|t| t <= Instant::now()) && service_running();
        let agent = crate::signal::UI_ROLE.load(Ordering::Relaxed) == archdesk_proto::UI_ROLE_AGENT;
        let mut companion = if svc_on {
            match crate::identity::companion_check(
                &crate::service_win::public_dir().join(crate::identity::COMPANION_FILE),
                archdesk_config::now_ms() / 1000,
            ) {
                Ok(c) => {
                    if agent {
                        tracing::info!(id = ?c.device_id, "agent: companion loaded");
                    }
                    Some(c)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "companion credentials unavailable");
                    None
                }
            }
        } else {
            None
        };
        // Retry 1-2-4..30 s for the agent (it starts at logon, maybe before
        // the service wrote the file or the network is up); 15 s for a window.
        let wait_more = |fails: &mut u32| {
            *fails += 1;
            if agent {
                Duration::from_secs((1u64 << (*fails - 1).min(5)).min(30))
            } else {
                Duration::from_secs(15)
            }
        };
        if svc_on && companion.is_none() {
            (w.notify)(Note::Net(NetState::Offline(
                crate::strings::tr(crate::strings::S::ServiceOwnsId).into(),
            )));
            next_try = Some(Instant::now() + wait_more(&mut agent_fails));
        }
        // The notifier agent only ever logs in as the companion (never as
        // the device: that would displace a window of a non-service PC).
        if agent && !svc_on && signal.is_none() && next_try.is_some_and(|t| t <= Instant::now()) {
            tracing::info!("agent: waiting for the service");
            (w.notify)(Note::Net(NetState::Offline(
                "the service is not running".into(),
            )));
            next_try = Some(Instant::now() + wait_more(&mut agent_fails));
        }
        let login_ident = if svc_on {
            companion.as_mut()
        } else if agent {
            None
        } else {
            ident.as_mut()
        };
        // (Re)connect when due.
        if signal.is_none()
            && !w.server.trim().is_empty()
            && next_try.is_some_and(|t| t <= Instant::now())
            && let Some(ident) = login_ident
        {
            (w.notify)(Note::Net(NetState::Connecting));
            tracing::info!(attempt = failures + 1, "signaling login attempt");
            generation += 1;
            let g = generation;
            let tx = me.clone();
            let sink: Sink = Arc::new(move |e| {
                let _ = tx.send(Ev::Net(g, e));
            });
            match signal::login_with(&w.server, ident, &w.path, Some(sink)) {
                Ok(s) => {
                    let me2 = me.clone();
                    crate::call::set_link(
                        Arc::new(move |b| {
                            let _ = me2.send(Ev::Cmd(Cmd::CallSend(b)));
                            None
                        }),
                        ident.x25519_secret(),
                        &w.server,
                    );
                    crate::signal::SERVER_CALL_ACK.store(
                        s.welcome.features.iter().any(|f| f == "calls.ack.v1"),
                        Ordering::Relaxed,
                    );
                    tracing::info!(id = %s.device_id, companion = ident.cert.is_some(), role = crate::signal::UI_ROLE.load(Ordering::Relaxed), "login ok");
                    (w.notify)(Note::MyId(s.device_id));
                    (w.notify)(Note::Net(NetState::Online));
                    failures = 0;
                    next_try = None;
                    signal = Some(s);
                }
                Err(e) => {
                    // Exponential backoff with jitter (rate limits win), then slow tries.
                    let wait = conn::login_delay(failures, &e, conn::jitter());
                    failures += 1;
                    (w.notify)(Note::Net(NetState::Offline(e)));
                    tracing::info!(
                        failures,
                        wait_ms = wait.as_millis() as u64,
                        "signaling: retry scheduled"
                    );
                    next_try = Some(Instant::now() + wait);
                    (w.notify)(Note::NetRetry(next_try));
                }
            }
        }

        // Sleep until a command/network event, the next retry or the connect deadline.
        let mut deadline = if signal.is_none() && !w.server.trim().is_empty() {
            next_try
        } else {
            None
        };
        if let Some(p) = &pending {
            let d = p.t0 + CONNECT_TIMEOUT;
            deadline = Some(deadline.map_or(d, |x| x.min(d)));
        }
        let ev = match deadline {
            Some(d) => match rx.recv_timeout(d.saturating_duration_since(Instant::now())) {
                Ok(e) => Some(e),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            },
            None => match rx.recv() {
                Ok(e) => Some(e),
                Err(_) => return,
            },
        };
        if let Some(p) = &pending
            && p.t0.elapsed() >= CONNECT_TIMEOUT
        {
            (w.notify)(Note::ConnectFailed {
                id: p.target,
                err: "timeout".into(),
            });
            pending = None;
        }
        let Some(ev) = ev else { continue };
        // Relay nodes that died under a running session: ask for another.
        if let Some(s) = &signal {
            for (token, node) in crate::relay_nodes::take_reallocs() {
                let _ = s.send(Body::RelayRealloc(sig::RelayRealloc {
                    session_token: token,
                    exclude_node: node,
                }));
            }
        }

        match ev {
            Ev::Cmd(Cmd::Wake) => {}
            Ev::Cmd(Cmd::CallSend(b)) => match &signal {
                Some(s) => match s.send(b) {
                    Ok(id) => {
                        w.call_reqs.push_back(id);
                        if w.call_reqs.len() > 32 {
                            w.call_reqs.pop_front();
                        }
                    }
                    Err(e) => crate::call::on_error(e),
                },
                None => {
                    crate::call::on_error(crate::strings::tr(crate::strings::S::NotOnline).into())
                }
            },
            Ev::Cmd(Cmd::Presence(mut ids)) => {
                ids.truncate(64);
                if let Some(s) = &signal
                    && !ids.is_empty()
                {
                    let _ = s.send(Body::PresenceQuery(sig::PresenceQuery { ids }));
                }
            }
            Ev::Cmd(Cmd::Opts(o)) => {
                // Bitrate / fps / mode apply to running sessions without reconnecting.
                for c in &w.controllers {
                    c.send(archdesk_session::Command::Quality {
                        kbps: o.kbps,
                        fps: o.fps,
                        adaptive: o.adaptive,
                        scale: 100,
                    });
                }
                w.opts = o;
            }
            Ev::Cmd(Cmd::Cancel) => cancel_pending(&w, signal.as_ref(), &mut pending),
            Ev::Cmd(Cmd::Reconnect) => {
                if signal.is_none() {
                    failures = 0;
                    next_try = Some(Instant::now());
                }
            }
            Ev::Cmd(Cmd::Shutdown) => {
                cancel_pending(&w, signal.as_ref(), &mut pending);
                tracing::info!("signaling worker: shutdown");
                return;
            }
            Ev::Cmd(Cmd::Server(url)) => {
                if url != w.server {
                    w.server = url;
                    signal = None;
                    failures = 0;
                    next_try = Some(Instant::now());
                    if w.server.trim().is_empty() {
                        (w.notify)(Note::Net(NetState::NoServer));
                    }
                }
            }
            Ev::Cmd(Cmd::Connect(target, password)) => {
                let (Some(s), Some(ident)) = (&signal, ident.as_ref()) else {
                    (w.notify)(Note::ConnectFailed {
                        id: target,
                        err: crate::strings::tr(crate::strings::S::NotOnline).into(),
                    });
                    continue;
                };
                let ep = match session_win::endpoint(&w.server, None) {
                    Ok(ep) => ep,
                    Err(e) => {
                        (w.notify)(Note::ConnectFailed { id: target, err: e });
                        continue;
                    }
                };
                match s.send(Body::ConnectRequest(sig::ConnectRequest {
                    target_id: target.get(),
                    noise_pub: ident.x25519_pub().to_vec(),
                    candidates: session_win::advertised(&ep, &w.opts),
                    caps: vec!["session.v1".into()],
                    node_rtts: crate::relay_nodes::for_connect(),
                })) {
                    Ok(req) => {
                        if let Some(old) = pending.replace(Pending {
                            req,
                            target,
                            password,
                            t0: Instant::now(),
                            ack: None,
                            ep: Some(ep),
                        }) {
                            (w.notify)(Note::ConnectFailed {
                                id: old.target,
                                err: "cancelled".into(),
                            });
                        }
                    }
                    Err(e) => (w.notify)(Note::ConnectFailed { id: target, err: e }),
                }
            }
            Ev::Net(g, _) if g != generation => {}
            Ev::Net(_, None) => {
                signal = None;
                failures = 0;
                next_try = Some(Instant::now() + conn::backoff(0, conn::jitter()));
                (w.notify)(Note::Net(NetState::Offline("connection lost".into())));
                (w.notify)(Note::NetRetry(next_try));
                if let Some(p) = pending.take() {
                    (w.notify)(Note::ConnectFailed {
                        id: p.target,
                        err: "connection lost".into(),
                    });
                }
            }
            Ev::Net(_, Some(e)) => {
                let (Some(s), Some(ident)) = (&signal, ident.as_ref()) else {
                    continue;
                };
                w.on_message(s, ident, e, &mut pending);
            }
        }
    }
}

/// Drops the pending connect request and tells the server (best effort).
fn cancel_pending(w: &W, signal: Option<&Signal>, pending: &mut Option<Pending>) {
    let Some(p) = pending.take() else { return };
    if let (Some(s), Some(ack)) = (signal, p.ack.as_ref()) {
        let _ = s.send(Body::ConnectReject(sig::ConnectReject {
            session_token: ack.session_token.clone(),
            reason: connect_reject::Reason::Cancelled as i32,
        }));
    }
    (w.notify)(Note::ConnectFailed {
        id: p.target,
        err: "cancelled".into(),
    });
}

impl W {
    fn on_message(
        &mut self,
        s: &Signal,
        ident: &Identity,
        e: Envelope,
        pending: &mut Option<Pending>,
    ) {
        let notify = Arc::clone(&self.notify);
        let fail = |p: &Pending, err: String| notify(Note::ConnectFailed { id: p.target, err });
        match e.body {
            Some(Body::IncomingRequest(r)) => {
                let Ok(from) = DeviceId::from_u32(r.from_id) else {
                    return;
                };
                self.host.settle(|h| h.link.ended());
                let slot = self.host.now.as_ref();
                let ep = if slot.is_some_and(|h| h.link.busy_for(h.peer == from)) {
                    None
                } else {
                    session_win::endpoint(&self.server, r.relay.as_ref()).ok()
                };
                let Some(ep) = ep else {
                    let _ = s.send(Body::ConnectReject(sig::ConnectReject {
                        session_token: r.session_token,
                        reason: connect_reject::Reason::Busy as i32,
                    }));
                    return;
                };
                let _ = s.send(Body::ConnectAnswer(sig::ConnectAnswer {
                    session_token: r.session_token.clone(),
                    candidates: session_win::advertised(&ep, &self.opts),
                }));
                // The silent session of the same PC is closed once the new one
                // is accepted: a failed login must not cost it its place.
                let replaced = Arc::new(Mutex::new(
                    self.host.now.as_ref().map(|old| old.handle.clone()),
                ));
                let link = Arc::new(session_win::Link::default());
                let l2 = Arc::clone(&link);
                let n = Arc::clone(&self.notify);
                let password = self.password.lock().map(|p| p.clone()).unwrap_or_default();
                let host_token = r.session_token.clone();
                let h = session_win::start_host(
                    &self.server,
                    ident,
                    from,
                    &password,
                    ep,
                    r.session_token,
                    r.relay.as_ref(),
                    &r.candidates,
                    &self.opts,
                    Arc::new(move |st| {
                        l2.on_status(&st);
                        if matches!(st, Status::AutoAccepted | Status::Active { .. })
                            && let Some(old) = replaced.lock().ok().and_then(|mut o| o.take())
                        {
                            tracing::info!(peer = %from, "the same PC is back: old session closed");
                            old.send(archdesk_session::Command::Close);
                        }
                        n(Note::Session {
                            id: from,
                            role: Role::Host,
                            status: st,
                        });
                    }),
                    Some(Arc::clone(&self.trust) as Arc<dyn archdesk_session::TrustStore>),
                );
                self.by_token
                    .push((host_token, h.clone(), archdesk_proto::relay::SIDE_HOST));
                self.host.begin(HostSlot {
                    peer: from,
                    handle: h.clone(),
                    link,
                });
                self.sessions.push(h);
            }
            Some(Body::ConnectAck(a)) => {
                if let Some(p) = pending.as_mut()
                    && p.req == e.id
                {
                    p.ack = Some(a);
                }
            }
            Some(Body::ConnectAnswer(a)) => {
                let matches = pending
                    .as_ref()
                    .and_then(|p| p.ack.as_ref())
                    .is_some_and(|k| k.session_token == a.session_token);
                if !matches {
                    return;
                }
                let Some(mut p) = pending.take() else { return };
                let (Some(ack), Some(ep)) = (p.ack.take(), p.ep.take()) else {
                    return;
                };
                let target = p.target;
                let n = Arc::clone(&self.notify);
                let token = ack.session_token.clone();
                let h = session_win::start_controller(
                    &self.server,
                    ident,
                    target,
                    &p.password,
                    ep,
                    ack.session_token,
                    ack.relay.as_ref(),
                    &a.candidates,
                    &self.opts,
                    Arc::new(move |st| {
                        n(Note::Session {
                            id: target,
                            role: Role::Controller,
                            status: st,
                        })
                    }),
                );
                (self.notify)(Note::Controller {
                    id: target,
                    handle: h.clone(),
                });
                self.controllers.push(h.clone());
                self.by_token
                    .push((token, h.clone(), archdesk_proto::relay::SIDE_CONTROLLER));
                self.sessions.push(h);
            }
            Some(Body::PresenceReply(r)) => (self.notify)(Note::Presence(r.online)),
            Some(Body::CallInvited(i)) => {
                tracing::info!(
                    from = i.from_id,
                    members = i.members,
                    "[calls] invite received"
                );
                (self.notify)(Note::CallInvited(i))
            }
            Some(Body::CallInviteAnswer(a)) if a.state == 6 => {
                tracing::info!("[calls] invite answered on another login");
                (self.notify)(Note::CallInviteSettled(a.call_id))
            }
            Some(Body::CallInviteAnswer(a)) if a.state == 4 => {
                (self.notify)(Note::CallInviteGone(a.call_id))
            }
            Some(Body::CallJoined(j)) => {
                tracing::info!(
                    media = j.media.is_some(),
                    members = j.roster.len(),
                    "[calls] <- CallJoined"
                );
                crate::call::on_signal(Body::CallJoined(j));
            }
            Some(Body::CallEnded(x)) => {
                tracing::info!(reason = %x.reason, "[calls] <- CallEnded");
                crate::call::on_signal(Body::CallEnded(x));
            }
            Some(
                b @ (Body::CallRoster(_)
                | Body::CallModerated(_)
                | Body::CallSignal(_)
                | Body::CallMediaUpdate(_)
                | Body::CallInviteAnswer(_)),
            ) => crate::call::on_signal(b),
            Some(Body::RelayAllocated(m)) => {
                if let Some((_, h, side)) = self.by_token.iter().find(|x| x.0 == m.session_token)
                    && let Some(rp) =
                        session_win::relay_params(&self.server, m.relay.as_ref(), *side)
                {
                    h.send(archdesk_session::Command::Relay(rp));
                }
            }
            Some(Body::ConnectReject(r)) => {
                if let Some(p) = pending.as_ref()
                    && (e.id == p.req
                        || p.ack
                            .as_ref()
                            .is_some_and(|k| k.session_token == r.session_token))
                {
                    fail(p, signal::reject_reason(r.reason).into());
                    *pending = None;
                }
            }
            Some(Body::Error(err)) if self.call_reqs.contains(&e.id) => {
                tracing::warn!(id = e.id, error = %err.message, "[calls] <- error for a call request");
                crate::call::on_error(err.message);
            }
            Some(Body::Error(err)) => {
                if let Some(p) = pending.as_ref()
                    && e.id == p.req
                {
                    fail(p, err.message);
                    *pending = None;
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(rx: &mpsc::Receiver<Note>, what: &str, f: impl Fn(&Note) -> bool) -> Note {
        let end = Instant::now() + Duration::from_secs(15);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match rx.recv_timeout(left) {
                Ok(n) if f(&n) => return n,
                Ok(_) => {}
                Err(_) => panic!("timed out waiting for {what}"),
            }
        }
    }

    /// An unreachable (closed local port) server: the login fails, the next
    /// attempt is scheduled by the backoff (no tight loop), and Shutdown ends
    /// the thread so nothing keeps retrying after the window closes.
    #[test]
    fn unreachable_server_backs_off_and_shutdown_stops() {
        let dir = std::env::temp_dir().join(format!("archdesk-wk-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let opts = SessionOpts::from_config(&archdesk_config::config::ClientConfig::default());
        let w = spawn(
            "ws://127.0.0.1:1/ws".into(),
            dir.join("id.bin"),
            dir.join("ArchDesk.toml"),
            opts,
            Arc::new(Mutex::new("pw".into())),
            move |n| {
                let _ = tx.lock().unwrap().send(n);
            },
        );
        let at = Instant::now();
        let n = wait(&rx, "retry schedule", |n| matches!(n, Note::NetRetry(_)));
        let Note::NetRetry(Some(next)) = n else {
            panic!("first failure must schedule a retry")
        };
        assert!(next.saturating_duration_since(at) >= Duration::from_millis(700));
        assert!(next.saturating_duration_since(at) <= conn::BACKOFF_CAP + Duration::from_secs(5));
        // A connect while offline fails at once (one attempt, no retry).
        w.send(Cmd::Connect(DeviceId::from_payload(1).unwrap(), "x".into()));
        wait(&rx, "connect failure", |n| {
            matches!(n, Note::ConnectFailed { .. })
        });
        w.send(Cmd::Shutdown);
        let end = Instant::now() + Duration::from_secs(5);
        while w.tx.send(Ev::Cmd(Cmd::Cancel)).is_ok() {
            assert!(Instant::now() < end, "worker thread did not stop");
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Two UI workers against an in-process server: both come online; A's
    /// connect request reaches B, B's session asks for consent (auto-declined
    /// via a wrong password here, so no dialog is shown), A gets the result.
    #[test]
    fn workers_connect_by_id_over_loopback() {
        let dir = std::env::temp_dir().join(format!("archdesk-worker-{}", std::process::id()));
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
        let url = format!("ws://{}/ws", listener.local_addr().unwrap());
        let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
        let server = rt.spawn(archdesk_server::run(cfg, listener, async move {
            let _ = stop_rx.await;
        }));

        let opts = SessionOpts::from_config(&archdesk_config::config::ClientConfig::default());
        let start = |name: &str, pw: &str| {
            let (tx, rx) = mpsc::channel();
            let tx = Mutex::new(tx);
            let w = spawn(
                url.clone(),
                dir.join(name),
                dir.join(format!("{name}.toml")),
                opts.clone(),
                Arc::new(Mutex::new(pw.into())),
                move |n| {
                    let _ = tx.lock().unwrap().send(n);
                },
            );
            (w, rx)
        };
        let (wa, ra) = start("a.bin", "unused");
        let (_wb, rb) = start("b.bin", "host-pass");
        wait(&ra, "A online", |n| {
            matches!(n, Note::Net(NetState::Online))
        });
        let Note::MyId(idb) = wait(&rb, "B id", |n| matches!(n, Note::MyId(_))) else {
            unreachable!()
        };
        wait(&rb, "B online", |n| {
            matches!(n, Note::Net(NetState::Online))
        });

        wa.send(Cmd::Connect(idb, "wrong".into()));
        wait(&ra, "controller handle", |n| {
            matches!(n, Note::Controller { .. })
        });
        match wait(&ra, "controller end", |n| {
            matches!(
                n,
                Note::Session {
                    status: Status::Ended(_),
                    ..
                }
            )
        }) {
            Note::Session {
                status: Status::Ended(why),
                ..
            } => assert!(why.contains("wrong password"), "{why}"),
            _ => unreachable!(),
        }
        wait(&rb, "host session end", |n| {
            matches!(
                n,
                Note::Session {
                    role: Role::Host,
                    status: Status::Ended(_),
                    ..
                }
            )
        });

        // Unknown target: failure is reported, worker stays online.
        wa.send(Cmd::Connect(DeviceId::from_payload(1).unwrap(), "x".into()));
        wait(&ra, "offline reject", |n| {
            matches!(n, Note::ConnectFailed { .. })
        });

        let _ = stop_tx.send(());
        rt.block_on(server).unwrap().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
