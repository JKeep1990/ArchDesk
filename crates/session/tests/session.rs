//! Loopback integration tests of the session engine: P2P through a lossy,
//! reordering UDP proxy; UDP relay <-> WebSocket relay through the real
//! server; wrong password; declined consent; relay "full".

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use archdesk_proto::peer::{self, PeerMessage, peer_message::Body as Pb};
use archdesk_session::session::RelayParams;
use archdesk_session::video::Frame;
use archdesk_session::*;

// ------------------------------------------------------------------ fakes

#[derive(Default)]
struct Shared {
    frames: Mutex<Vec<Frame>>,
    mouse: Mutex<Vec<peer::MouseEvent>>,
    keys: Mutex<Vec<peer::KeyEvent>>,
    /// Host: `TextInput` typed (cap `input.text.v1`).
    texts: Mutex<Vec<String>>,
    /// Capabilities the peer announced (`SessionEvent::PeerCaps`).
    peer_caps: Mutex<Vec<String>>,
    released: AtomicU32,
    bitrate: AtomicU32,
    /// Frame sizes follow the encoder bitrate (measured-output test).
    size_by_rate: AtomicBool,
    /// Consent: also grant key-only logins.
    no_password: AtomicBool,
    /// Session grace (s) for this side; 0 = default.
    grace_secs: std::sync::atomic::AtomicU64,
    /// "typing..." signals received.
    typing: AtomicU32,
    keyreq: AtomicU32,
    close_viewer: AtomicBool,
    inputs: Mutex<Vec<PeerMessage>>,
    asked: AtomicBool,
    always: AtomicBool,
    trust: Option<Arc<MemTrust>>,
    chats: Mutex<Vec<String>>,
    fevents: Mutex<Vec<archdesk_session::xfer::FilesEvent>>,
    policy: Option<Arc<archdesk_session::xfer::HostPolicy>>,
    ctrl_secret: Option<[u8; 32]>,
    host_secret: Option<[u8; 32]>,
    transport: Mutex<Vec<archdesk_session::TransportReport>>,
    audio: Option<AudioOpts>,
    audio_policy: Option<Arc<AudioPolicy>>,
    audio_status: Mutex<Vec<AudioStatus>>,
    /// Controller: pinned host key; learned / changed keys reported.
    host_key: Mutex<Vec<u8>>,
    learned: Mutex<Vec<Vec<u8>>>,
    key_changed: AtomicBool,
    /// Host: behave like an impersonator (no password proof).
    fake_host: AtomicBool,
    /// RelayDown events seen.
    relay_down: AtomicU32,
    /// Host consent: allow watching only; controller: the grant was seen.
    consent_view_only: AtomicBool,
    view_only_seen: AtomicBool,
}

#[derive(Default)]
struct MemTrust {
    devices: Mutex<std::collections::HashMap<u32, Vec<u8>>>,
    permanent: String,
    unattended: AtomicBool,
    refuse: Mutex<Option<String>>,
    auth: Mutex<Vec<(u32, bool)>>,
    key_only: AtomicBool,
    /// Unattended: devices without a pinned key may try the permanent password.
    password_only: AtomicBool,
    /// `accept_new` calls (password proven).
    proven: Mutex<Vec<Vec<u8>>>,
}

impl TrustStore for MemTrust {
    fn lookup(&self, peer: u32) -> Option<Vec<u8>> {
        self.devices.lock().unwrap().get(&peer).cloned()
    }
    fn find_key(&self, key: &[u8]) -> Option<u32> {
        self.devices
            .lock()
            .unwrap()
            .iter()
            .find(|(_, k)| !k.is_empty() && k.as_slice() == key)
            .map(|(id, _)| *id)
    }
    fn pin(&self, peer: u32, key: &[u8]) {
        self.devices.lock().unwrap().insert(peer, key.to_vec());
    }
    fn add(&self, peer: u32, key: &[u8]) {
        self.devices.lock().unwrap().insert(peer, key.to_vec());
    }
    fn permanent_password(&self) -> Option<String> {
        Some(self.permanent.clone())
    }
    fn unattended(&self) -> bool {
        self.unattended.load(Ordering::Relaxed)
    }
    fn admit(&self, _peer: u32) -> Result<(), (String, u32)> {
        match self.refuse.lock().unwrap().clone() {
            Some(w) => Err((w, 1000)),
            None => Ok(()),
        }
    }
    fn admit_new(&self, _peer: u32, permanent: Option<&str>) -> Result<(), String> {
        if self.password_only.load(Ordering::Relaxed) {
            assert_eq!(
                permanent,
                Some(self.permanent.as_str()).filter(|p| !p.is_empty())
            );
            Ok(())
        } else {
            Err("not a trusted device with a pinned key (unattended host)".into())
        }
    }
    fn accept_new(&self, peer: u32, key: &[u8]) -> Result<(), String> {
        self.proven.lock().unwrap().push(key.to_vec());
        let mut d = self.devices.lock().unwrap();
        let k = d.entry(peer).or_default();
        if k.is_empty() {
            *k = key.to_vec();
        }
        Ok(())
    }
    fn note_auth(&self, peer: u32, ok: bool) {
        self.auth.lock().unwrap().push((peer, ok));
    }
    fn key_only(&self, _peer: u32) -> bool {
        self.key_only.load(Ordering::Relaxed)
    }
    fn set_key_only(&self, _peer: u32, on: bool) {
        self.key_only.store(on, Ordering::Relaxed);
    }
}

fn frame_bytes(n: u32, len: usize) -> Vec<u8> {
    let mut v: Vec<u8> = (0..len)
        .map(|i| (i as u32).wrapping_mul(31).wrapping_add(n) as u8)
        .collect();
    v[..4].copy_from_slice(&n.to_le_bytes());
    v
}

struct FakeMedia {
    sh: Arc<Shared>,
    n: u32,
    next: Instant,
    key: bool,
}

impl HostMedia for FakeMedia {
    fn config(&self) -> peer::VideoConfig {
        peer::VideoConfig {
            codec: peer::Codec::H264 as i32,
            width: 64,
            height: 48,
            fps: 30,
        }
    }
    fn next(&mut self, wait: Duration) -> Result<Vec<VideoOut>, String> {
        let now = Instant::now();
        if now < self.next {
            std::thread::sleep((self.next - now).min(wait));
            return Ok(vec![]);
        }
        self.next = now + Duration::from_millis(33);
        self.n += 1;
        // A keyframe on request and every 30 frames.
        let key = std::mem::take(&mut self.key) || self.n.is_multiple_of(30);
        let p_size = if self.sh.size_by_rate.load(Ordering::Relaxed) {
            (self.sh.bitrate.load(Ordering::Relaxed) as usize * 1000 / 8 / 30).max(100)
        } else {
            1500
        };
        Ok(vec![VideoOut {
            data: frame_bytes(self.n, if key { 6000.max(p_size) } else { p_size }),
            key,
        }])
    }
    fn set_bitrate(&mut self, kbps: u32) {
        self.sh.bitrate.store(kbps, Ordering::Relaxed);
    }
    fn set_fps(&mut self, _: u32) {}
    fn request_key(&mut self) {
        self.key = true;
        self.sh.keyreq.fetch_add(1, Ordering::Relaxed);
    }
}

struct FakeInput(Arc<Shared>);

impl HostInput for FakeInput {
    fn mouse(&mut self, m: &peer::MouseEvent) {
        self.0.mouse.lock().unwrap().push(*m);
    }
    fn key(&mut self, k: &peer::KeyEvent) {
        self.0.keys.lock().unwrap().push(*k);
    }
    fn special(&mut self, _: i32) {}
    fn text(&mut self, t: &str) {
        self.0.texts.lock().unwrap().push(t.to_string());
    }
    fn release_all(&mut self) {
        self.0.released.fetch_add(1, Ordering::Relaxed);
    }
    fn cursor(&mut self) -> Option<peer::CursorPos> {
        None
    }
}

struct FakeViewer(Arc<Shared>);

impl Viewer for FakeViewer {
    fn configure(&mut self, c: &peer::VideoConfig) -> Result<(), String> {
        assert_eq!(c.width, 64);
        Ok(())
    }
    fn frame(&mut self, f: &Frame) -> Result<(), String> {
        let n = u32::from_le_bytes(f.data[..4].try_into().unwrap());
        assert_eq!(f.data, frame_bytes(n, f.data.len()), "frame {n} corrupted");
        self.0.frames.lock().unwrap().push(f.clone());
        Ok(())
    }
    fn pump(&mut self) -> Option<Vec<PeerMessage>> {
        if self.0.close_viewer.load(Ordering::Relaxed) {
            return None;
        }
        Some(std::mem::take(&mut *self.0.inputs.lock().unwrap()))
    }
    fn set_cursor(&mut self, _: u64) {}
    fn set_status(&mut self, _: &str) {}
    fn event(&mut self, e: &archdesk_session::SessionEvent) {
        if let archdesk_session::SessionEvent::PeerCaps(c) = e {
            *self.0.peer_caps.lock().unwrap() = c.clone();
        }
    }
}

// --------------------------------------------------------------- helpers

fn lo() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

fn key() -> [u8; 32] {
    let mut k = [0u8; 32];
    getrandom::fill(&mut k).unwrap();
    k
}

struct Side {
    status: Receiver<Status>,
    handle: Handle,
    last: Status,
}

impl Side {
    fn wait(&mut self, what: &str, f: impl Fn(&Status) -> bool) -> Status {
        let end = Instant::now() + Duration::from_secs(15);
        loop {
            if f(&self.last) {
                return self.last.clone();
            }
            match self
                .status
                .recv_timeout(end.saturating_duration_since(Instant::now()))
            {
                Ok(s) => self.last = s,
                Err(_) => panic!("timeout waiting for {what}; last status {:?}", self.last),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn side(
    role: Role,
    token: &[u8],
    password: &str,
    remote: Vec<SocketAddr>,
    relay: Option<RelayParams>,
    force: Option<PathKind>,
    sh: Arc<Shared>,
    accept: bool,
    mut ep: Endpoint,
) -> Side {
    // Loopback tests emulate the network with proxies: the path offer must not
    // reveal the real loopback address (that would bypass the proxy).
    if ep.candidates.iter().all(|a| a.ip().is_loopback()) {
        ep.candidates.clear();
    }
    let (tx, rx) = mpsc::channel();
    let tx = Mutex::new(tx);
    let cfg = Config {
        role,
        session_token: token.to_vec(),
        static_secret: match (role, sh.ctrl_secret, sh.host_secret) {
            (Role::Controller, Some(k), _) | (Role::Host, _, Some(k)) => k,
            _ => key(),
        },
        password: password.into(),
        peer_id: 123_456_782,
        remote_candidates: remote,
        relay,
        ws_connect: Some(Arc::new(|url: &str| tws::connect(url))),
        force_path: force,
        start_kbps: 2000,
        max_kbps: 4000,
        fps: 30,
        adaptive: true,
        on_status: Arc::new(move |s| {
            let _ = tx.lock().unwrap().send(s);
        }),
        on_event: {
            let sh = Arc::clone(&sh);
            Some(Arc::new(move |e: archdesk_session::SessionEvent| match e {
                archdesk_session::SessionEvent::Chat { text, .. } => {
                    sh.chats.lock().unwrap().push(text)
                }
                archdesk_session::SessionEvent::ChatTyping => {
                    sh.typing.fetch_add(1, Ordering::Relaxed);
                }
                archdesk_session::SessionEvent::Files(f) => sh.fevents.lock().unwrap().push(f),
                archdesk_session::SessionEvent::Transport(r) => {
                    sh.transport.lock().unwrap().push(r)
                }
                archdesk_session::SessionEvent::Audio(a) => sh.audio_status.lock().unwrap().push(a),
                archdesk_session::SessionEvent::HostKeyLearned(k) => {
                    sh.learned.lock().unwrap().push(k)
                }
                archdesk_session::SessionEvent::HostKeyChanged { .. } => {
                    sh.key_changed.store(true, Ordering::Relaxed)
                }
                archdesk_session::SessionEvent::ViewOnlyGranted => {
                    sh.view_only_seen.store(true, Ordering::Relaxed);
                }
                archdesk_session::SessionEvent::RelayDown { .. } => {
                    sh.relay_down.fetch_add(1, Ordering::Relaxed);
                }
                _ => {}
            }))
        },
        host_policy: sh.policy.clone(),
        clip: Default::default(),
        bulk_kbps: 0,
        resume_grace: match sh.grace_secs.load(Ordering::Relaxed) {
            0 => archdesk_session::RESUME_GRACE,
            s => Duration::from_secs(s),
        },
        host_key: if role == Role::Controller {
            sh.host_key.lock().unwrap().clone()
        } else {
            Vec::new()
        },
        misbehave: if role == Role::Host && sh.fake_host.load(Ordering::Relaxed) {
            archdesk_session::session::Misbehave::FakeHost
        } else {
            Default::default()
        },
        p2p: true,
        audio: sh.audio.clone().unwrap_or_default(),
        audio_policy: if role == Role::Host {
            sh.audio_policy.clone()
        } else {
            None
        },
        trust: if role == Role::Host {
            sh.trust.clone().map(|t| t as Arc<dyn TrustStore>)
        } else {
            None
        },
    };
    let parts = match role {
        Role::Controller => {
            let sh = Arc::clone(&sh);
            RoleParts::Controller {
                viewer: Box::new(move || Ok(Box::new(FakeViewer(sh)) as Box<dyn Viewer>)),
            }
        }
        Role::Host => {
            let shm = Arc::clone(&sh);
            RoleParts::Host {
                media: Box::new(move || {
                    Ok(Box::new(FakeMedia {
                        sh: shm,
                        n: 0,
                        next: Instant::now(),
                        key: true,
                    }) as Box<dyn HostMedia>)
                }),
                input: Box::new(FakeInput(Arc::clone(&sh))),
                consent: {
                    let sh = Arc::clone(&sh);
                    Box::new(move |_, _| {
                        sh.asked.store(true, Ordering::Relaxed);
                        ConsentAnswer {
                            accept,
                            always: sh.always.load(Ordering::Relaxed),
                            no_password: sh.no_password.load(Ordering::Relaxed),
                            view_only: sh.consent_view_only.load(Ordering::Relaxed),
                        }
                    })
                },
            }
        }
    };
    Side {
        handle: start(ep, cfg, parts),
        status: rx,
        last: Status::Connecting,
    }
}

/// UDP proxy between two sockets: drops `loss`% and delays every 7th packet by 15 ms (reordering).
fn lossy_proxy(loss: u32) -> (SocketAddr, SocketAddr, Arc<AtomicBool>) {
    let (a, b, stop, _) = pausable_proxy(loss);
    (a, b, stop)
}

/// Like `lossy_proxy`; the extra flag drops everything while set (network outage).
fn pausable_proxy(loss: u32) -> (SocketAddr, SocketAddr, Arc<AtomicBool>, Arc<AtomicBool>) {
    let pause = Arc::new(AtomicBool::new(false));
    let a = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let b = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let stop = Arc::new(AtomicBool::new(false));
    let (aa, ba) = (a.local_addr().unwrap(), b.local_addr().unwrap());
    let peer_a: Arc<Mutex<Option<SocketAddr>>> = Arc::default();
    let peer_b: Arc<Mutex<Option<SocketAddr>>> = Arc::default();
    for (rx, out, me, other, pause) in [
        (
            Arc::clone(&a),
            Arc::clone(&b),
            Arc::clone(&peer_a),
            Arc::clone(&peer_b),
            Arc::clone(&pause),
        ),
        (
            Arc::clone(&b),
            Arc::clone(&a),
            Arc::clone(&peer_b),
            Arc::clone(&peer_a),
            Arc::clone(&pause),
        ),
    ] {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            rx.set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            let mut buf = vec![0u8; 2048];
            let mut n = 0u64;
            let mut seed = 0x9e37_79b9u32;
            while !stop.load(Ordering::Relaxed) {
                let Ok((len, from)) = rx.recv_from(&mut buf) else {
                    continue;
                };
                *me.lock().unwrap() = Some(from);
                let Some(to) = *other.lock().unwrap() else {
                    continue;
                };
                seed ^= seed << 13;
                seed ^= seed >> 17;
                seed ^= seed << 5;
                if seed % 100 < loss || pause.load(Ordering::Relaxed) {
                    continue;
                }
                n += 1;
                let pkt = buf[..len].to_vec();
                let out = Arc::clone(&out);
                if n.is_multiple_of(7) {
                    std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(15));
                        let _ = out.send_to(&pkt, to);
                    });
                } else {
                    let _ = out.send_to(&pkt, to);
                }
            }
        });
    }
    (aa, ba, stop, pause)
}

/// UDP proxy with a one-way delay (ms) that the test can change live
/// (slow relay, jitter spikes). No loss, FIFO per direction.
fn delay_proxy(
    delay_ms: Arc<std::sync::atomic::AtomicU64>,
) -> (SocketAddr, SocketAddr, Arc<AtomicBool>) {
    let a = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let b = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let stop = Arc::new(AtomicBool::new(false));
    let (aa, ba) = (a.local_addr().unwrap(), b.local_addr().unwrap());
    let peer_a: Arc<Mutex<Option<SocketAddr>>> = Arc::default();
    let peer_b: Arc<Mutex<Option<SocketAddr>>> = Arc::default();
    for (rx, out, me, other) in [
        (
            Arc::clone(&a),
            Arc::clone(&b),
            Arc::clone(&peer_a),
            Arc::clone(&peer_b),
        ),
        (
            Arc::clone(&b),
            Arc::clone(&a),
            Arc::clone(&peer_b),
            Arc::clone(&peer_a),
        ),
    ] {
        let (qtx, qrx) = mpsc::channel::<(Instant, Vec<u8>, SocketAddr)>();
        let stop2 = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                let Ok((due, pkt, to)) = qrx.recv_timeout(Duration::from_millis(100)) else {
                    continue;
                };
                let now = Instant::now();
                if due > now {
                    std::thread::sleep(due - now);
                }
                let _ = out.send_to(&pkt, to);
            }
        });
        let stop = Arc::clone(&stop);
        let delay_ms = Arc::clone(&delay_ms);
        std::thread::spawn(move || {
            rx.set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            let mut buf = vec![0u8; 2048];
            while !stop.load(Ordering::Relaxed) {
                let Ok((len, from)) = rx.recv_from(&mut buf) else {
                    continue;
                };
                *me.lock().unwrap() = Some(from);
                let Some(to) = *other.lock().unwrap() else {
                    continue;
                };
                let d = Duration::from_millis(delay_ms.load(Ordering::Relaxed));
                let _ = qtx.send((Instant::now() + d, buf[..len].to_vec(), to));
            }
        });
    }
    (aa, ba, stop)
}

/// Slow relay: a constant 500 ms RTT with no loss never lowers the host's
/// target and never shows "reconnecting"; a jitter spike to 1.5 s RTT for
/// 3 s does not show "reconnecting" either and video keeps flowing.
#[test]
fn high_rtt_and_jitter_spikes_stay_connected() {
    let delay = Arc::new(std::sync::atomic::AtomicU64::new(250));
    let (pa, pb, stop) = delay_proxy(Arc::clone(&delay));
    let token = key().to_vec();
    let (ec, eh) = (
        Endpoint::bind_at(lo(), None).unwrap(),
        Endpoint::bind_at(lo(), None).unwrap(),
    );
    prime(&ec, pa);
    prime(&eh, pb);
    std::thread::sleep(Duration::from_millis(50));
    let (shc, shh) = (Arc::new(Shared::default()), Arc::new(Shared::default()));
    let mut h = side(
        Role::Host,
        &token,
        "pw-2",
        vec![pb],
        None,
        Some(PathKind::Direct),
        Arc::clone(&shh),
        true,
        eh,
    );
    let mut c = side(
        Role::Controller,
        &token,
        "pw-2",
        vec![pa],
        None,
        Some(PathKind::Direct),
        Arc::clone(&shc),
        true,
        ec,
    );
    c.wait("active", |s| matches!(s, Status::Active { .. }));
    h.wait("host active", |s| matches!(s, Status::Active { .. }));
    // Phase 1: 8 s at a constant 500 ms RTT.
    let watch = |side: &mut Side, secs: u64, targets: &mut Vec<u32>| {
        let end = Instant::now() + Duration::from_secs(secs);
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            if let Ok(s) = side.status.recv_timeout(left) {
                assert!(
                    !matches!(s, Status::Reconnecting | Status::Ended(_)),
                    "{s:?}"
                );
                if let Status::Active { target_kbps, .. } = &s {
                    targets.push(*target_kbps);
                }
                side.last = s;
            }
        }
    };
    let mut ht = Vec::new();
    let mut ct = Vec::new();
    let f0 = shc.frames.lock().unwrap().len();
    std::thread::scope(|sc| {
        sc.spawn(|| watch(&mut h, 8, &mut ht));
        watch(&mut c, 8, &mut ct);
    });
    assert!(
        ht.windows(2).all(|w| w[1] >= w[0]),
        "target never lowered: {ht:?}"
    );
    assert!(
        ht.last().copied().unwrap_or(0) > 2000,
        "target climbs: {ht:?}"
    );
    assert!(shc.frames.lock().unwrap().len() > f0 + 50, "video flows");
    if let Status::Active { net, .. } = &c.last {
        assert!(net.srtt_ms >= 400 && net.min_rtt_ms >= 400, "{net:?}");
        assert!(net.alive_ms >= 3000, "{net:?}");
    }
    // Phase 2: a 3 s spike to 1.5 s RTT, then normal again.
    delay.store(750, Ordering::Relaxed);
    let mut sink = Vec::new();
    std::thread::scope(|sc| {
        sc.spawn(|| watch(&mut h, 3, &mut Vec::new()));
        watch(&mut c, 3, &mut sink);
    });
    delay.store(250, Ordering::Relaxed);
    let f1 = shc.frames.lock().unwrap().len();
    std::thread::scope(|sc| {
        sc.spawn(|| watch(&mut h, 4, &mut Vec::new()));
        watch(&mut c, 4, &mut sink);
    });
    assert!(
        shc.frames.lock().unwrap().len() > f1 + 20,
        "video after the spike"
    );
    // Phase 3: a Wi-Fi stall: nothing arrives for ~2 s, then a burst
    // (FIFO: everything queues behind the held packet). This used to flip
    // the session to "reconnecting" (fixed 1.5 s silence limit).
    delay.store(2100, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(100));
    delay.store(250, Ordering::Relaxed);
    std::thread::scope(|sc| {
        sc.spawn(|| watch(&mut h, 5, &mut Vec::new()));
        watch(&mut c, 5, &mut sink);
    });
    c.handle.send(Command::Close);
    h.wait("host ended", |s| matches!(s, Status::Ended(_)));
    stop.store(true, Ordering::Relaxed);
}

/// Closing on a lossy path: the Bye is delivered (the closing side waits for
/// its acknowledgement) instead of the peer timing out after 30 s. This was
/// the race behind the occasional `p2p_with_loss_and_reordering` timeout.
#[test]
fn close_on_lossy_path_reaches_the_peer() {
    let (pa, pb, stop) = lossy_proxy(25);
    let token = key().to_vec();
    let (ec, eh) = (
        Endpoint::bind_at(lo(), None).unwrap(),
        Endpoint::bind_at(lo(), None).unwrap(),
    );
    prime(&ec, pa);
    prime(&eh, pb);
    std::thread::sleep(Duration::from_millis(50));
    let (shc, shh) = (Arc::new(Shared::default()), Arc::new(Shared::default()));
    let mut h = side(
        Role::Host,
        &token,
        "pw-4",
        vec![pb],
        None,
        Some(PathKind::Direct),
        Arc::clone(&shh),
        true,
        eh,
    );
    let mut c = side(
        Role::Controller,
        &token,
        "pw-4",
        vec![pa],
        None,
        Some(PathKind::Direct),
        Arc::clone(&shc),
        true,
        ec,
    );
    c.wait("active", |s| matches!(s, Status::Active { .. }));
    h.wait("host active", |s| matches!(s, Status::Active { .. }));
    let t0 = Instant::now();
    c.handle.send(Command::Close);
    h.wait("host ended", |s| matches!(s, Status::Ended(_)));
    assert!(
        t0.elapsed() < Duration::from_secs(5),
        "peer learned of the close in {:?}",
        t0.elapsed()
    );
    c.wait("controller ended", |s| matches!(s, Status::Ended(_)));
    stop.store(true, Ordering::Relaxed);
}

/// Decides per packet whether to drop it: (from the first proxy socket
/// towards the second, packet).
type DropRule = Arc<dyn Fn(bool, &[u8]) -> bool + Send + Sync>;

/// UDP proxy that forwards everything except the packets `drop` picks.
fn filter_proxy(drop: DropRule) -> (SocketAddr, SocketAddr, Arc<AtomicBool>) {
    let a = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let b = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let stop = Arc::new(AtomicBool::new(false));
    let (aa, ba) = (a.local_addr().unwrap(), b.local_addr().unwrap());
    let peer_a: Arc<Mutex<Option<SocketAddr>>> = Arc::default();
    let peer_b: Arc<Mutex<Option<SocketAddr>>> = Arc::default();
    for (dir, rx, out, me, other) in [
        (
            true,
            Arc::clone(&a),
            Arc::clone(&b),
            Arc::clone(&peer_a),
            Arc::clone(&peer_b),
        ),
        (
            false,
            Arc::clone(&b),
            Arc::clone(&a),
            Arc::clone(&peer_b),
            Arc::clone(&peer_a),
        ),
    ] {
        let (stop, drop) = (Arc::clone(&stop), Arc::clone(&drop));
        std::thread::spawn(move || {
            rx.set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            let mut buf = vec![0u8; 2048];
            while !stop.load(Ordering::Relaxed) {
                let Ok((len, from)) = rx.recv_from(&mut buf) else {
                    continue;
                };
                *me.lock().unwrap() = Some(from);
                let Some(to) = *other.lock().unwrap() else {
                    continue;
                };
                if !drop(dir, &buf[..len]) {
                    let _ = out.send_to(&buf[..len], to);
                }
            }
        });
    }
    (aa, ba, stop)
}

/// A lost Noise message 3 (controller -> host) is resent: the controller's
/// tunnel starts when it sends message 3, so the resend must not stop with
/// the handshake phase. Before the fix the setup stalled ("reconnecting" on
/// the controller, "no network path" on the host after 20 s); it showed up
/// as rare timeouts of lossy tests on a loaded CI runner.
#[test]
fn lost_handshake_message_3_is_resent() {
    let seen = Arc::new(AtomicU32::new(0));
    let d = Arc::clone(&seen);
    // The first two copies of message 3 from the controller are lost.
    let (pa, pb, stop) = filter_proxy(Arc::new(move |to_host, p| {
        let msg3 = to_host && archdesk_session::wire::parse_hs(p).is_some_and(|h| h.1 == 3);
        msg3 && d.fetch_add(1, Ordering::Relaxed) < 2
    }));
    let token = key().to_vec();
    let (ec, eh) = (
        Endpoint::bind_at(lo(), None).unwrap(),
        Endpoint::bind_at(lo(), None).unwrap(),
    );
    prime(&ec, pa);
    prime(&eh, pb);
    std::thread::sleep(Duration::from_millis(50));
    let (shc, shh) = (Arc::new(Shared::default()), Arc::new(Shared::default()));
    let mut h = side(
        Role::Host,
        &token,
        "pw-m3",
        vec![pb],
        None,
        Some(PathKind::Direct),
        Arc::clone(&shh),
        true,
        eh,
    );
    let mut c = side(
        Role::Controller,
        &token,
        "pw-m3",
        vec![pa],
        None,
        Some(PathKind::Direct),
        Arc::clone(&shc),
        true,
        ec,
    );
    c.wait("active", |s| matches!(s, Status::Active { .. }));
    h.wait("host active", |s| matches!(s, Status::Active { .. }));
    // Two copies dropped, a later resend got through.
    assert!(seen.load(Ordering::Relaxed) >= 3, "message 3 was resent");
    c.handle.send(Command::Close);
    h.wait("host ended", |s| matches!(s, Status::Ended(_)));
    stop.store(true, Ordering::Relaxed);
}

/// Manual bitrate mid-session: the controller's status shows the host's new
/// target within 2 s and the measured encoder output follows.
#[test]
fn manual_bitrate_reaches_encoder_and_stats() {
    let delay = Arc::new(std::sync::atomic::AtomicU64::new(10));
    let (pa, pb, stop) = delay_proxy(Arc::clone(&delay));
    let token = key().to_vec();
    let (ec, eh) = (
        Endpoint::bind_at(lo(), None).unwrap(),
        Endpoint::bind_at(lo(), None).unwrap(),
    );
    prime(&ec, pa);
    prime(&eh, pb);
    std::thread::sleep(Duration::from_millis(50));
    let (shc, shh) = (Arc::new(Shared::default()), Arc::new(Shared::default()));
    shh.size_by_rate.store(true, Ordering::Relaxed);
    let mut h = side(
        Role::Host,
        &token,
        "pw-3",
        vec![pb],
        None,
        Some(PathKind::Direct),
        Arc::clone(&shh),
        true,
        eh,
    );
    let mut c = side(
        Role::Controller,
        &token,
        "pw-3",
        vec![pa],
        None,
        Some(PathKind::Direct),
        Arc::clone(&shc),
        true,
        ec,
    );
    c.wait("active", |s| matches!(s, Status::Active { .. }));
    h.wait("host active", |s| matches!(s, Status::Active { .. }));
    for kbps in [3000u32, 1000] {
        c.handle.send(Command::Quality {
            kbps,
            fps: 30,
            adaptive: false,
            scale: 100,
        });
        let t0 = Instant::now();
        c.wait(
            "target shown",
            |s| matches!(s, Status::Active { target_kbps, .. } if *target_kbps == kbps),
        );
        assert!(
            t0.elapsed() <= Duration::from_millis(2500),
            "target in {:?}",
            t0.elapsed()
        );
        assert_eq!(shh.bitrate.load(Ordering::Relaxed), kbps, "encoder bitrate");
        let lo_ = kbps * 7 / 10;
        let hi = kbps * 16 / 10;
        let s = c.wait("measured output", |s| {
            matches!(s, Status::Active { net, .. } if net.enc_kbps >= lo_ && net.enc_kbps <= hi)
        });
        assert!(
            t0.elapsed() <= Duration::from_secs(4),
            "output in {:?}: {s:?}",
            t0.elapsed()
        );
    }
    c.handle.send(Command::Close);
    h.wait("host ended", |s| matches!(s, Status::Ended(_)));
    stop.store(true, Ordering::Relaxed);
}

/// Both endpoints must talk to the proxy first so it learns their addresses.
fn prime(ep: &Endpoint, proxy: SocketAddr) {
    let _ = ep.sock.send_to(&[0x7f], proxy);
}

// ------------------------------------------------------------------ tests

#[test]
fn p2p_with_loss_and_reordering() {
    let (pa, pb, stop) = lossy_proxy(5);
    let token = key().to_vec();
    let (ec, eh) = (
        Endpoint::bind_at(lo(), None).unwrap(),
        Endpoint::bind_at(lo(), None).unwrap(),
    );
    prime(&ec, pa);
    prime(&eh, pb);
    std::thread::sleep(Duration::from_millis(50));
    let (shc, shh) = (Arc::new(Shared::default()), Arc::new(Shared::default()));
    let mut h = side(
        Role::Host,
        &token,
        "Code-42",
        vec![pb],
        None,
        Some(PathKind::Direct),
        Arc::clone(&shh),
        true,
        eh,
    );
    let mut c = side(
        Role::Controller,
        &token,
        " code-42",
        vec![pa],
        None,
        Some(PathKind::Direct),
        Arc::clone(&shc),
        true,
        ec,
    );
    c.wait("controller active", |s| matches!(s, Status::Active { .. }));
    h.wait("host active", |s| matches!(s, Status::Active { .. }));

    // Video arrives intact despite 5 % loss (keyframe recovery).
    let end = Instant::now() + Duration::from_secs(10);
    while shc.frames.lock().unwrap().len() < 40 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    let n = shc.frames.lock().unwrap().len();
    assert!(n >= 40, "only {n} frames shown");
    assert!(shh.keyreq.load(Ordering::Relaxed) >= 1);

    // Input is reliable and ordered.
    for i in 0..50u32 {
        shc.inputs.lock().unwrap().push(PeerMessage {
            body: Some(Pb::MouseEvent(peer::MouseEvent {
                x: i,
                ..Default::default()
            })),
        });
    }
    shc.inputs.lock().unwrap().push(PeerMessage {
        body: Some(Pb::KeyEvent(peer::KeyEvent {
            scancode: 30,
            flags: 0,
        })),
    });
    let end = Instant::now() + Duration::from_secs(10);
    while shh.keys.lock().unwrap().is_empty() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    let xs: Vec<u32> = shh.mouse.lock().unwrap().iter().map(|m| m.x).collect();
    assert_eq!(xs, (0..50).collect::<Vec<_>>());

    // View-only: input is no longer sent.
    c.handle.send(Command::ViewOnly(true));
    std::thread::sleep(Duration::from_millis(100));
    shc.inputs.lock().unwrap().push(PeerMessage {
        body: Some(Pb::MouseEvent(peer::MouseEvent {
            x: 999,
            ..Default::default()
        })),
    });
    std::thread::sleep(Duration::from_millis(500));
    assert!(shh.mouse.lock().unwrap().iter().all(|m| m.x != 999));

    // Toolbar bitrate (manual) reaches the host encoder.
    c.handle.send(Command::Quality {
        kbps: 1234,
        fps: 15,
        adaptive: false,
        scale: 100,
    });
    let end = Instant::now() + Duration::from_secs(5);
    while shh.bitrate.load(Ordering::Relaxed) != 1234 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(shh.bitrate.load(Ordering::Relaxed), 1234);

    // Closing the viewer ends both sides; the host releases all keys.
    shc.close_viewer.store(true, Ordering::Relaxed);
    c.wait("controller ended", |s| matches!(s, Status::Ended(_)));
    h.wait("host ended", |s| matches!(s, Status::Ended(_)));
    assert!(shh.released.load(Ordering::Relaxed) >= 1);
    stop.store(true, Ordering::Relaxed);
}

#[test]
fn wrong_password_and_declined_consent() {
    for (pw_ok, accept, expect) in [(false, true, "wrong password"), (true, false, "declined")] {
        let (pa, pb, stop) = lossy_proxy(0);
        let token = key().to_vec();
        let (ec, eh) = (
            Endpoint::bind_at(lo(), None).unwrap(),
            Endpoint::bind_at(lo(), None).unwrap(),
        );
        prime(&ec, pa);
        prime(&eh, pb);
        std::thread::sleep(Duration::from_millis(50));
        let shh = Arc::new(Shared::default());
        let mut h = side(
            Role::Host,
            &token,
            "secret",
            vec![pb],
            None,
            None,
            Arc::clone(&shh),
            accept,
            eh,
        );
        let pw = if pw_ok { "secret" } else { "guess" };
        let mut c = side(
            Role::Controller,
            &token,
            pw,
            vec![pa],
            None,
            None,
            Arc::default(),
            true,
            ec,
        );
        match c.wait("controller end", |s| matches!(s, Status::Ended(_))) {
            Status::Ended(why) => assert!(why.contains(expect), "{why}"),
            _ => unreachable!(),
        }
        h.wait("host end", |s| matches!(s, Status::Ended(_)));
        assert!(shh.frames.lock().unwrap().is_empty());
        stop.store(true, Ordering::Relaxed);
    }
}

// ------------------------------------------------- relay through the real server

mod tws {
    use super::*;
    use tungstenite::stream::MaybeTlsStream;
    use tungstenite::{Message, WebSocket};

    pub struct Link(Mutex<WebSocket<MaybeTlsStream<TcpStream>>>);

    pub fn connect(url: &str) -> Result<Arc<dyn WsLink>, String> {
        let (ws, _) = tungstenite::connect(url).map_err(|e| e.to_string())?;
        if let MaybeTlsStream::Plain(s) = ws.get_ref() {
            s.set_read_timeout(Some(Duration::from_millis(5)))
                .map_err(|e| e.to_string())?;
        }
        Ok(Arc::new(Link(Mutex::new(ws))))
    }

    impl WsLink for Link {
        fn send(&self, b: &[u8]) -> Result<(), String> {
            let mut ws = self.0.lock().unwrap();
            ws.send(Message::Binary(b.to_vec().into()))
                .map_err(|e| e.to_string())
        }
        fn recv(&self) -> Result<Option<Vec<u8>>, String> {
            loop {
                let r = self.0.lock().unwrap().read();
                match r {
                    Ok(Message::Binary(b)) => return Ok(Some(b.to_vec())),
                    Ok(Message::Close(_)) => return Ok(None),
                    Ok(_) => {}
                    Err(tungstenite::Error::Io(e))
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) =>
                    {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(e) => return Err(e.to_string()),
                }
            }
        }
        fn close(&self) {
            let _ = self.0.lock().unwrap().close(None);
        }
    }

    /// Minimal signaling client: register + login.
    pub struct Sig(pub WebSocket<MaybeTlsStream<TcpStream>>, pub u32);

    fn http(addr: SocketAddr, method: &str, path: &str, body: &[u8]) -> Vec<u8> {
        let mut s = TcpStream::connect(addr).unwrap();
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        s.write_all(head.as_bytes()).unwrap();
        s.write_all(body).unwrap();
        let mut buf = Vec::new();
        s.read_to_end(&mut buf).unwrap();
        let split = buf.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        buf[split + 4..].to_vec()
    }

    pub fn login(addr: SocketAddr) -> Sig {
        use archdesk_proto::codec::{Decoded, decode_signaling, encode_signaling};
        use archdesk_proto::signaling::{self as sg, envelope::Body};
        use ed25519_dalek::{Signer, SigningKey};
        use prost::Message as _;
        let sk = SigningKey::from_bytes(&key());
        let (ed, x) = (sk.verifying_key().to_bytes(), key());
        let req = sg::RegisterRequest {
            ed25519_pub: ed.to_vec(),
            x25519_pub: x.to_vec(),
            sig: sk
                .sign(&archdesk_proto::auth::register_payload(&ed, &x))
                .to_bytes()
                .to_vec(),
            pow_nonce: archdesk_proto::auth::pow_solve(&ed, &x, 4, 0),
            client_ver: "t".into(),
            hw_hint: Vec::new(),
        };
        let id = sg::RegisterResponse::decode(
            http(addr, "POST", "/api/v1/register", &req.encode_to_vec()).as_slice(),
        )
        .unwrap()
        .device_id;
        let (mut ws, _) = tungstenite::connect(format!("ws://{addr}/ws")).unwrap();
        let recv = |ws: &mut WebSocket<_>| loop {
            if let Message::Binary(b) = ws.read().unwrap()
                && let Decoded::Known(e) = decode_signaling(&b).unwrap()
            {
                return e;
            }
        };
        let send = |ws: &mut WebSocket<MaybeTlsStream<TcpStream>>, b: Body| {
            ws.send(Message::Binary(encode_signaling(1, b).into()))
                .unwrap()
        };
        send(
            &mut ws,
            Body::Hello(sg::Hello {
                device_id: id,
                ..Default::default()
            }),
        );
        let Some(Body::Challenge(c)) = recv(&mut ws).body else {
            panic!()
        };
        let s = sk.sign(&archdesk_proto::auth::auth_payload(&c.nonce, id));
        send(
            &mut ws,
            Body::Auth(sg::Auth {
                sig: s.to_bytes().to_vec(),
            }),
        );
        assert!(matches!(recv(&mut ws).body, Some(Body::Welcome(_))));
        Sig(ws, id)
    }

    /// A connect request from `a` to `b`: (session token, relay info for a, relay info for b).
    pub fn connect_pair(a: &mut Sig, b: &mut Sig) -> (Vec<u8>, sg_relay::Info) {
        use archdesk_proto::codec::{Decoded, decode_signaling, encode_signaling};
        use archdesk_proto::signaling::{self as sg, envelope::Body};
        a.0.send(Message::Binary(
            encode_signaling(
                9,
                Body::ConnectRequest(sg::ConnectRequest {
                    target_id: b.1,
                    ..Default::default()
                }),
            )
            .into(),
        ))
        .unwrap();
        let ack = loop {
            if let Message::Binary(m) = a.0.read().unwrap()
                && let Decoded::Known(e) = decode_signaling(&m).unwrap()
                && let Some(Body::ConnectAck(k)) = e.body
            {
                break k;
            }
        };
        let inc = loop {
            if let Message::Binary(m) = b.0.read().unwrap()
                && let Decoded::Known(e) = decode_signaling(&m).unwrap()
                && let Some(Body::IncomingRequest(i)) = e.body
            {
                break i;
            }
        };
        assert_eq!(ack.session_token, inc.session_token);
        let r = ack.relay.unwrap();
        let mut hr = inc.relay.unwrap();
        // Same allocation; each side has its own BIND_AUTH key (L4).
        assert_eq!(r.bind_key.len(), 16);
        assert_ne!(r.bind_key, hr.bind_key);
        hr.bind_key.clone_from(&r.bind_key);
        assert_eq!(r, hr);
        (ack.session_token, r)
    }

    pub mod sg_relay {
        pub type Info = archdesk_proto::signaling::RelayInfo;
    }
}

struct Server {
    addr: SocketAddr,
    udp: SocketAddr,
    _rt: tokio::runtime::Runtime,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
}

fn server(max_sessions: usize) -> Server {
    let dir = std::env::temp_dir().join(format!(
        "archdesk-sess-{}-{max_sessions}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let mut cfg = archdesk_server::ServerConfig {
        admin_listen: String::new(),
        database: dir.join("db.redb"),
        pow_bits: 4,
        ..Default::default()
    };
    cfg.limits.register_per_ip_per_hour = 100;
    cfg.limits.register_burst = 100;
    // Many registrations from loopback with a fixed 4-bit PoW (no GET of
    // the params): the anti-abuse rules have their own tests.
    cfg.abuse.enabled = false;
    cfg.relay.max_sessions = max_sessions;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let addr = l.local_addr().unwrap();
    let u = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    u.set_nonblocking(true).unwrap();
    let udp = u.local_addr().unwrap();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    rt.spawn(async move {
        let l = tokio::net::TcpListener::from_std(l).unwrap();
        let u = tokio::net::UdpSocket::from_std(u).unwrap();
        archdesk_server::run_with_udp(cfg, l, Some(u), async move {
            let _ = rx.await;
        })
        .await
    });
    Server {
        addr,
        udp,
        _rt: rt,
        stop: Some(tx),
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
    }
}

fn relay_params(
    srv: &Server,
    info: &archdesk_proto::signaling::RelayInfo,
    side: u8,
) -> RelayParams {
    let base = format!("ws://{}/ws", srv.addr);
    RelayParams {
        token: info.relay_token.as_slice().try_into().unwrap(),
        udp: Some(srv.udp),
        ws_url: archdesk_session::net::relay_ws_url(&base, &info.wss_path, side),
        ..Default::default()
    }
}

#[test]
fn relay_udp_to_websocket_through_server() {
    let srv = server(10);
    let (mut a, mut b) = (tws::login(srv.addr), tws::login(srv.addr));
    let (token, info) = tws::connect_pair(&mut a, &mut b);
    assert_eq!(info.max_kbps, 8000);
    // Rendezvous: the srflx candidate is reflected by the server.
    let ec = Endpoint::bind_at(lo(), Some(srv.udp)).unwrap();
    assert!(ec.srflx.is_some_and(|a| a.ip().is_loopback()));
    let eh = Endpoint::bind_at(lo(), None).unwrap();
    let (shc, shh) = (Arc::new(Shared::default()), Arc::new(Shared::default()));
    // Controller on the UDP relay, host on the WebSocket relay; no P2P candidates.
    let mut h = side(
        Role::Host,
        &token,
        "pw",
        vec![],
        Some(relay_params(&srv, &info, 1)),
        Some(PathKind::RelayWs),
        Arc::clone(&shh),
        true,
        eh,
    );
    let mut c = side(
        Role::Controller,
        &token,
        "pw",
        vec![],
        Some(relay_params(&srv, &info, 0)),
        Some(PathKind::RelayUdp),
        Arc::clone(&shc),
        true,
        ec,
    );
    match c.wait("controller active", |s| matches!(s, Status::Active { .. })) {
        Status::Active { path, .. } => assert_eq!(path, PathKind::RelayUdp),
        _ => unreachable!(),
    }
    match h.wait("host active", |s| matches!(s, Status::Active { .. })) {
        Status::Active { path, .. } => assert_eq!(path, PathKind::RelayWs),
        _ => unreachable!(),
    }
    let end = Instant::now() + Duration::from_secs(10);
    while shc.frames.lock().unwrap().len() < 20 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(shc.frames.lock().unwrap().len() >= 20);
    c.handle.send(Command::Close);
    h.wait("host ended", |s| matches!(s, Status::Ended(_)));
}

#[test]
fn relay_refuses_sessions_over_the_cap() {
    let srv = server(1);
    let (mut a, mut b) = (tws::login(srv.addr), tws::login(srv.addr));
    let (_, i1) = tws::connect_pair(&mut a, &mut b);
    let (_, i2) = tws::connect_pair(&mut a, &mut b);
    let s = UdpSocket::bind("127.0.0.1:0").unwrap();
    s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut buf = [0u8; 64];
    let mut bind = |t: &[u8]| {
        let t: [u8; 16] = t.try_into().unwrap();
        s.send_to(&archdesk_proto::relay::bind(&t, 0), srv.udp)
            .unwrap();
        let (n, _) = s.recv_from(&mut buf).unwrap();
        archdesk_proto::relay::parse_bind_reply(&buf[..n])
            .unwrap()
            .1
    };
    assert_eq!(bind(&i1.relay_token), archdesk_proto::relay::BindStatus::Ok);
    assert_eq!(
        bind(&i2.relay_token),
        archdesk_proto::relay::BindStatus::Full
    );
}

/// Trusted devices: permanent password + no consent dialog; key pinned on the
/// first connection; another key with the same ID gets the dialog; "always
/// allow" adds a device.
#[test]
fn trusted_device_skips_consent_and_pins_key() {
    let trust = Arc::new(MemTrust {
        permanent: "Permanent-Pass-1".into(),
        ..Default::default()
    });
    let peer = 123_456_782u32; // the peer_id `side` uses
    trust.devices.lock().unwrap().insert(peer, Vec::new());
    let run = |ctrl_pw: &str, accept: bool, always: bool| -> (Status, bool) {
        let (pa, pb, stop) = lossy_proxy(0);
        let token = key().to_vec();
        let (ec, eh) = (
            Endpoint::bind_at(lo(), None).unwrap(),
            Endpoint::bind_at(lo(), None).unwrap(),
        );
        prime(&ec, pa);
        prime(&eh, pb);
        std::thread::sleep(Duration::from_millis(50));
        let shh = Arc::new(Shared {
            trust: Some(Arc::clone(&trust)),
            always: AtomicBool::new(always),
            ..Default::default()
        });
        let mut h = side(
            Role::Host,
            &token,
            "one-time",
            vec![pb],
            None,
            None,
            Arc::clone(&shh),
            accept,
            eh,
        );
        let mut c = side(
            Role::Controller,
            &token,
            ctrl_pw,
            vec![pa],
            None,
            None,
            Arc::default(),
            true,
            ec,
        );
        let end = c.wait("controller result", |s| {
            matches!(s, Status::Active { .. } | Status::Ended(_))
        });
        c.handle.send(Command::Close);
        h.wait("host end", |s| matches!(s, Status::Ended(_)));
        stop.store(true, Ordering::Relaxed);
        (end, shh.asked.load(Ordering::Relaxed))
    };
    // 1. Trusted ID, key not pinned yet (the ID is only the server's word):
    //    the consent dialog decides (M4); declined -> nothing pinned.
    let (st, asked) = run("permanent-pass-1", false, false);
    assert!(matches!(st, Status::Ended(_)) && asked, "{st:?}");
    assert!(
        trust.lookup(peer).unwrap().is_empty(),
        "no TOFU pin without consent"
    );
    // Accepted -> the key gets pinned.
    let (st, asked) = run("permanent-pass-1", true, false);
    assert!(matches!(st, Status::Active { .. }) && asked, "{st:?}");
    let pinned = trust.lookup(peer).unwrap();
    assert_eq!(pinned.len(), 32);
    // 2. Same ID, different device key (each run has a new controller key): dialog, declined.
    let (st, asked) = run("one-time", false, false);
    assert!(
        matches!(st, Status::Ended(ref w) if w.contains("declined")),
        "{st:?}"
    );
    assert!(asked);
    assert_eq!(trust.lookup(peer).unwrap(), pinned, "pinned key unchanged");
    // 3. Untrusted device accepted with "always allow": it becomes trusted with its key.
    trust.devices.lock().unwrap().clear();
    let (st, asked) = run("one-time", true, true);
    assert!(matches!(st, Status::Active { .. }) && asked, "{st:?}");
    assert_eq!(trust.lookup(peer).map(|k| k.len()), Some(32));
}

/// "Connect without password": a trusted device with its pinned key gets
/// in with an empty password (no dialog) only when the host allows it; with
/// the flag off, or with another key (re-paired / impostor), the empty
/// password is refused as a wrong password. Also on an unattended host.
#[test]
fn key_only_login_for_trusted_devices() {
    let trust = Arc::new(MemTrust {
        permanent: "Permanent-Pass-1".into(),
        ..Default::default()
    });
    let peer = 123_456_782u32;
    trust.devices.lock().unwrap().insert(peer, Vec::new());
    let my_key = key();
    let host_secret = key();
    let host_pub = archdesk_session::crypto::x25519_public(&host_secret).to_vec();
    let run = |ctrl_pw: &str, secret: [u8; 32]| -> (Status, bool) {
        let (pa, pb, stop) = lossy_proxy(0);
        let token = key().to_vec();
        let (ec, eh) = (
            Endpoint::bind_at(lo(), None).unwrap(),
            Endpoint::bind_at(lo(), None).unwrap(),
        );
        prime(&ec, pa);
        prime(&eh, pb);
        std::thread::sleep(Duration::from_millis(50));
        let shh = Arc::new(Shared {
            trust: Some(Arc::clone(&trust)),
            host_secret: Some(host_secret),
            ..Default::default()
        });
        let shc = Arc::new(Shared {
            ctrl_secret: Some(secret),
            host_key: Mutex::new(host_pub.clone()),
            ..Default::default()
        });
        let mut h = side(
            Role::Host,
            &token,
            "one-time",
            vec![pb],
            None,
            None,
            Arc::clone(&shh),
            true,
            eh,
        );
        let mut c = side(
            Role::Controller,
            &token,
            ctrl_pw,
            vec![pa],
            None,
            None,
            shc,
            true,
            ec,
        );
        let end = c.wait("controller result", |s| {
            matches!(s, Status::Active { .. } | Status::Ended(_))
        });
        c.handle.send(Command::Close);
        h.wait("host end", |s| matches!(s, Status::Ended(_)));
        stop.store(true, Ordering::Relaxed);
        (end, shh.asked.load(Ordering::Relaxed))
    };
    // Pairing: the permanent password pins this controller's key.
    let (st, _) = run("permanent-pass-1", my_key);
    assert!(matches!(st, Status::Active { .. }), "{st:?}");
    // Flag off: an empty password is just a wrong password.
    let (st, _) = run("", my_key);
    assert!(
        matches!(&st, Status::Ended(w) if w.contains("wrong password")),
        "{st:?}"
    );
    // Flag on: key only, no dialog.
    trust.key_only.store(true, Ordering::Relaxed);
    let (st, asked) = run("", my_key);
    assert!(matches!(st, Status::Active { .. }), "{st:?}");
    assert!(!asked, "no consent dialog for a key-only trusted device");
    // A typed password still works for a key-only device.
    let (st, _) = run("permanent-pass-1", my_key);
    assert!(matches!(st, Status::Active { .. }), "{st:?}");
    // Another key (re-paired PC / impostor with the same ID): refused.
    let (st, _) = run("", key());
    assert!(
        matches!(&st, Status::Ended(w) if w.contains("wrong password")),
        "{st:?}"
    );
    // Unattended host (service): key-only for a pinned trusted device.
    trust.unattended.store(true, Ordering::Relaxed);
    let (st, _) = run("", my_key);
    trust.unattended.store(false, Ordering::Relaxed);
    assert!(
        matches!(st, Status::Active { .. }),
        "unattended key-only: {st:?}"
    );
}

/// Consent "view only": the controller learns it (toolbar), and input it
/// sends anyway never reaches the host's input injector.
#[test]
fn consent_view_only_blocks_remote_input() {
    let shh = Arc::new(Shared::default());
    shh.consent_view_only.store(true, Ordering::Relaxed);
    let shc = Arc::new(Shared::default());
    let (pa, pb, stop) = lossy_proxy(0);
    let token = key().to_vec();
    let (ec, eh) = (
        Endpoint::bind_at(lo(), None).unwrap(),
        Endpoint::bind_at(lo(), None).unwrap(),
    );
    prime(&ec, pa);
    prime(&eh, pb);
    std::thread::sleep(Duration::from_millis(50));
    let mut h = side(
        Role::Host,
        &token,
        "pw-123456",
        vec![pb],
        None,
        None,
        Arc::clone(&shh),
        true,
        eh,
    );
    let mut c = side(
        Role::Controller,
        &token,
        "pw-123456",
        vec![pa],
        None,
        None,
        Arc::clone(&shc),
        true,
        ec,
    );
    c.wait("active", |s| matches!(s, Status::Active { .. }));
    assert!(
        shc.view_only_seen.load(Ordering::Relaxed),
        "controller told"
    );
    // A modified controller that sends input anyway: the host drops it.
    shc.inputs.lock().unwrap().push(PeerMessage {
        body: Some(Pb::KeyEvent(peer::KeyEvent {
            scancode: 30,
            ..Default::default()
        })),
    });
    std::thread::sleep(Duration::from_millis(800));
    assert!(
        shh.keys.lock().unwrap().is_empty(),
        "input reached the host"
    );
    c.handle.send(Command::Close);
    h.wait("host end", |s| matches!(s, Status::Ended(_)));
    stop.store(true, Ordering::Relaxed);
}

/// A viewer whose decoder lost its reference (phone app back from the
/// background) asks for a keyframe: the host makes one although nothing was
/// lost on the network, and the picture goes on from it.
#[test]
fn viewer_gets_a_keyframe_on_request() {
    let p = pair(0, files(0));
    let end = Instant::now() + Duration::from_secs(20);
    let since_key = || {
        let f = p.shc.frames.lock().unwrap();
        f.iter().rev().take_while(|f| !f.key).count()
    };
    // The host answers a request with the keyframe it sent less than 500 ms
    // ago, and the fake one makes a keyframe every 30 frames (1 s): ask in the
    // second half of such a run.
    loop {
        assert!(
            Instant::now() < end,
            "the host was not asked for a keyframe"
        );
        while !(18..24).contains(&since_key()) {
            assert!(Instant::now() < end, "no video");
            std::thread::sleep(Duration::from_millis(5));
        }
        let before = p.shh.keyreq.load(Ordering::Relaxed);
        p.c.handle.send(Command::RequestKeyframe);
        std::thread::sleep(Duration::from_millis(200));
        if p.shh.keyreq.load(Ordering::Relaxed) > before {
            break;
        }
    }
    assert!(since_key() < 18, "the viewer got a new keyframe");
    let shown = p.shc.frames.lock().unwrap().len();
    while p.shc.frames.lock().unwrap().len() < shown + 5 {
        assert!(Instant::now() < end, "video did not continue");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// L2: garbage handshake messages (anyone who saw the 4-byte conn id can
/// send them) sprayed at both sides during setup do not break it.
#[test]
fn stray_handshake_packets_do_not_break_setup() {
    let (pa, pb, stop) = lossy_proxy(0);
    let token = key().to_vec();
    let conn = u32::from_le_bytes(token[..4].try_into().unwrap());
    let (ec, eh) = (
        Endpoint::bind_at(lo(), None).unwrap(),
        Endpoint::bind_at(lo(), None).unwrap(),
    );
    let (ca, ha) = (ec.sock.local_addr().unwrap(), eh.sock.local_addr().unwrap());
    prime(&ec, pa);
    prime(&eh, pb);
    std::thread::sleep(Duration::from_millis(50));
    let stray = UdpSocket::bind(lo()).unwrap();
    let spray = move |n: usize| {
        for i in 0..n {
            for step in [1u8, 2, 3] {
                let junk = vec![(i as u8).wrapping_mul(37) ^ step; 16 + (i % 40)];
                let _ = stray.send_to(&archdesk_session::wire::hs(conn, step, &junk), ha);
                let _ = stray.send_to(&archdesk_session::wire::hs(conn, step, &junk), ca);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    let mut h = side(
        Role::Host,
        &token,
        "pw-123456",
        vec![pb],
        None,
        None,
        Arc::default(),
        true,
        eh,
    );
    let sprayer = std::thread::spawn(move || spray(60));
    let mut c = side(
        Role::Controller,
        &token,
        "pw-123456",
        vec![pa],
        None,
        None,
        Arc::default(),
        true,
        ec,
    );
    let st = c.wait("controller active", |s| {
        matches!(s, Status::Active { .. } | Status::Ended(_))
    });
    assert!(matches!(st, Status::Active { .. }), "{st:?}");
    sprayer.join().unwrap();
    c.handle.send(Command::Close);
    h.wait("host end", |s| matches!(s, Status::Ended(_)));
    stop.store(true, Ordering::Relaxed);
}

/// L3: the packet header ([type][conn id], pn = AEAD nonce) is not covered
/// as associated data; tampering with it can only make a packet undecryptable
/// or route it nowhere, never change what is processed.
#[test]
fn tampered_packet_headers_are_dropped() {
    use archdesk_session::crypto::Handshake;
    let prologue = key();
    let (ka, kb) = (key(), key());
    let mut i = Handshake::new(true, &ka, &prologue).unwrap();
    let mut r = Handshake::new(false, &kb, &prologue).unwrap();
    let m1 = i.write().unwrap();
    r.read(&m1).unwrap();
    let m2 = r.write().unwrap();
    i.read(&m2).unwrap();
    let m3 = i.write().unwrap();
    r.read(&m3).unwrap();
    let (mut ti, mut tr) = (i.finish().unwrap(), r.finish().unwrap());
    let p = ti.seal(7, b"hello");
    assert_eq!(tr.open(&p).as_deref(), Some(&b"hello"[..]));
    for byte in 0..13 {
        let mut q = ti.seal(7, b"payload");
        q[byte] ^= 0x40;
        let out = tr.open(&q);
        // conn id bytes (1..5) are not authenticated but only select the session.
        if (1..5).contains(&byte) {
            assert!(out.is_none() || out.as_deref() == Some(&b"payload"[..]));
        } else {
            assert!(out.is_none(), "byte {byte} tampered but accepted");
        }
    }
}

/// One controller/host pair over a clean proxy; returns the controller's
/// first terminal status and both shared states.
fn pair_run(shh: Arc<Shared>, shc: Arc<Shared>, host_pw: &str, ctrl_pw: &str) -> Status {
    let (pa, pb, stop) = lossy_proxy(0);
    let token = key().to_vec();
    let (ec, eh) = (
        Endpoint::bind_at(lo(), None).unwrap(),
        Endpoint::bind_at(lo(), None).unwrap(),
    );
    prime(&ec, pa);
    prime(&eh, pb);
    std::thread::sleep(Duration::from_millis(50));
    let mut h = side(
        Role::Host,
        &token,
        host_pw,
        vec![pb],
        None,
        None,
        shh,
        true,
        eh,
    );
    let mut c = side(
        Role::Controller,
        &token,
        ctrl_pw,
        vec![pa],
        None,
        None,
        shc,
        true,
        ec,
    );
    let end = c.wait("controller result", |s| {
        matches!(s, Status::Active { .. } | Status::Ended(_))
    });
    c.handle.send(Command::Close);
    h.wait("host end", |s| matches!(s, Status::Ended(_)));
    stop.store(true, Ordering::Relaxed);
    end
}

/// H1 (security review): an impersonator that terminates the Noise
/// handshake (malicious signaling server / relay) but cannot prove the
/// password must never get the controller into an active session.
#[test]
fn impersonating_host_without_password_proof_is_refused() {
    let shh = Arc::new(Shared::default());
    shh.fake_host.store(true, Ordering::Relaxed);
    let shc = Arc::new(Shared::default());
    let st = pair_run(shh, Arc::clone(&shc), "attacker-guess", "real-pass-1");
    assert!(
        matches!(&st, Status::Ended(w) if w.contains("did not prove")),
        "{st:?}"
    );
    assert!(
        shc.frames.lock().unwrap().is_empty(),
        "no fake desktop shown"
    );
    assert!(shc.learned.lock().unwrap().is_empty(), "nothing pinned");
}

/// H2: the controller pins the host key after the first password-proven
/// session; a different key later stops the session (no secret used) and
/// is reported; key-only login without a pinned host key is refused.
#[test]
fn controller_pins_host_key_and_refuses_a_changed_one() {
    let host_secret = key();
    let shh = || {
        Arc::new(Shared {
            host_secret: Some(host_secret),
            ..Default::default()
        })
    };
    // First contact with the password: learned.
    let shc = Arc::new(Shared::default());
    let st = pair_run(shh(), Arc::clone(&shc), "pw-123456", "pw-123456");
    assert!(matches!(st, Status::Active { .. }), "{st:?}");
    let learned = shc.learned.lock().unwrap().clone();
    assert_eq!(learned.len(), 1);
    assert_eq!(
        learned[0],
        archdesk_session::crypto::x25519_public(&host_secret).to_vec()
    );
    // Pinned and matching: fine, nothing new learned.
    let shc = Arc::new(Shared {
        host_key: Mutex::new(learned[0].clone()),
        ..Default::default()
    });
    let st = pair_run(shh(), Arc::clone(&shc), "pw-123456", "pw-123456");
    assert!(matches!(st, Status::Active { .. }), "{st:?}");
    assert!(shc.learned.lock().unwrap().is_empty());
    // Another host key (impersonator, even one knowing the password): stopped.
    let shc = Arc::new(Shared {
        host_key: Mutex::new(learned[0].clone()),
        ..Default::default()
    });
    let st = pair_run(
        Arc::new(Shared::default()),
        Arc::clone(&shc),
        "pw-123456",
        "pw-123456",
    );
    assert!(
        matches!(&st, Status::Ended(w) if w.contains("identity key")),
        "{st:?}"
    );
    assert!(shc.key_changed.load(Ordering::Relaxed));
    // Key-only (empty password) without a pinned host key: refused locally.
    let st = pair_run(shh(), Arc::new(Shared::default()), "pw-123456", "");
    assert!(
        matches!(&st, Status::Ended(w) if w.contains("known PC")),
        "{st:?}"
    );
}

/// M4: trust follows the authenticated key, not the server-reported ID: a
/// pinned key is recognised under any ID (its own entry is charged), and an
/// attacker's key under a trusted ID gets the consent dialog, never a pin.
#[test]
fn trust_is_keyed_on_the_authenticated_device_key() {
    let ctrl = key();
    let trust = Arc::new(MemTrust {
        permanent: "Permanent-Pass-1".into(),
        ..Default::default()
    });
    let real_id = 555_000_000u32;
    trust.devices.lock().unwrap().insert(
        real_id,
        archdesk_session::crypto::x25519_public(&ctrl).to_vec(),
    );
    let host = || {
        Arc::new(Shared {
            trust: Some(Arc::clone(&trust)),
            ..Default::default()
        })
    };
    // The server labels the trusted device with another ID (123 456 782).
    let shh = host();
    let shc = Arc::new(Shared {
        ctrl_secret: Some(ctrl),
        ..Default::default()
    });
    let st = pair_run(Arc::clone(&shh), shc, "one-time", "permanent-pass-1");
    assert!(matches!(st, Status::Active { .. }), "{st:?}");
    assert!(!shh.asked.load(Ordering::Relaxed), "recognised by key");
    assert!(trust.auth.lock().unwrap().contains(&(real_id, true)));
    // An attacker labelled with the trusted ID: dialog (declined here).
    trust
        .devices
        .lock()
        .unwrap()
        .insert(123_456_782, Vec::new());
    let shh = Arc::new(Shared {
        trust: Some(Arc::clone(&trust)),
        ..Default::default()
    });
    let (pa, pb, stop) = lossy_proxy(0);
    let token = key().to_vec();
    let (ec, eh) = (
        Endpoint::bind_at(lo(), None).unwrap(),
        Endpoint::bind_at(lo(), None).unwrap(),
    );
    prime(&ec, pa);
    prime(&eh, pb);
    std::thread::sleep(Duration::from_millis(50));
    let mut h = side(
        Role::Host,
        &token,
        "one-time",
        vec![pb],
        None,
        None,
        Arc::clone(&shh),
        false,
        eh,
    );
    let mut c = side(
        Role::Controller,
        &token,
        "permanent-pass-1",
        vec![pa],
        None,
        None,
        Arc::default(),
        true,
        ec,
    );
    let st = c.wait("controller result", |s| {
        matches!(s, Status::Active { .. } | Status::Ended(_))
    });
    h.wait("host end", |s| matches!(s, Status::Ended(_)));
    stop.store(true, Ordering::Relaxed);
    assert!(
        matches!(st, Status::Ended(_)) && shh.asked.load(Ordering::Relaxed),
        "{st:?}"
    );
    assert!(
        trust.lookup(123_456_782).unwrap().is_empty(),
        "attacker key not pinned"
    );
}

/// Unattended host (service): untrusted or unpinned devices are refused before
/// PAKE without a dialog; a pinned device with the permanent password gets in;
/// host policy (`admit`) and password results (`note_auth`) are honoured.
#[test]
fn unattended_host_needs_pinned_key_and_policy() {
    let trust = Arc::new(MemTrust {
        permanent: "Permanent-Pass-1".into(),
        unattended: AtomicBool::new(true),
        ..Default::default()
    });
    let peer = 123_456_782u32;
    let secret = key();
    let run = |ctrl_pw: &str| -> (Status, bool) {
        let (pa, pb, stop) = lossy_proxy(0);
        let token = key().to_vec();
        let (ec, eh) = (
            Endpoint::bind_at(lo(), None).unwrap(),
            Endpoint::bind_at(lo(), None).unwrap(),
        );
        prime(&ec, pa);
        prime(&eh, pb);
        std::thread::sleep(Duration::from_millis(50));
        let shh = Arc::new(Shared {
            trust: Some(Arc::clone(&trust)),
            ..Default::default()
        });
        let shc = Arc::new(Shared {
            ctrl_secret: Some(secret),
            ..Default::default()
        });
        let mut h = side(
            Role::Host,
            &token,
            "one-time",
            vec![pb],
            None,
            None,
            Arc::clone(&shh),
            true,
            eh,
        );
        let mut c = side(
            Role::Controller,
            &token,
            ctrl_pw,
            vec![pa],
            None,
            None,
            shc,
            true,
            ec,
        );
        let end = c.wait("controller result", |s| {
            matches!(s, Status::Active { .. } | Status::Ended(_))
        });
        c.handle.send(Command::Close);
        let hend = h.wait("host end", |s| matches!(s, Status::Ended(_)));
        stop.store(true, Ordering::Relaxed);
        let st = if matches!(end, Status::Active { .. }) {
            end
        } else {
            hend
        };
        (st, shh.asked.load(Ordering::Relaxed))
    };
    let ended = |st: &Status, what: &str| matches!(st, Status::Ended(w) if w.contains(what));
    // 1. Unknown device with the right password: refused, no dialog.
    let (st, asked) = run("permanent-pass-1");
    assert!(ended(&st, "unattended"), "{st:?}");
    assert!(!asked);
    // 2. Trusted but key not pinned: refused (no TOFU in unattended mode).
    trust.devices.lock().unwrap().insert(peer, Vec::new());
    let (st, _) = run("permanent-pass-1");
    assert!(ended(&st, "unattended"), "{st:?}");
    assert!(trust.lookup(peer).unwrap().is_empty(), "not pinned");
    // 3. Pin the key in attended mode, then unattended works without a dialog.
    trust.unattended.store(false, Ordering::Relaxed);
    let (st, _) = run("permanent-pass-1");
    assert!(matches!(st, Status::Active { .. }), "{st:?}");
    trust.unattended.store(true, Ordering::Relaxed);
    let (st, asked) = run("permanent-pass-1");
    assert!(matches!(st, Status::Active { .. }) && !asked, "{st:?}");
    // 4. Wrong password is reported to the store.
    let (st, _) = run("wrong-password-x");
    assert!(ended(&st, "wrong password"), "{st:?}");
    assert!(trust.auth.lock().unwrap().contains(&(peer, false)));
    // 5. Host policy refuses (suspended / unattended disabled).
    *trust.refuse.lock().unwrap() = Some("device suspended".into());
    let (st, _) = run("permanent-pass-1");
    assert!(ended(&st, "suspended"), "{st:?}");
}

/// Unattended host with password-only logins (opt-in): a device without a
/// pinned key gets in by proving the permanent password, without a dialog,
/// and is handed to `accept_new` only then; a wrong password is
/// counted; another key under a pinned ID does not replace it; a lockout and
/// a missing password refuse it before PAKE.
#[test]
fn unattended_password_only_login_needs_the_permanent_password() {
    let trust = Arc::new(MemTrust {
        permanent: "Permanent-Pass-1".into(),
        unattended: AtomicBool::new(true),
        password_only: AtomicBool::new(true),
        ..Default::default()
    });
    let peer = 123_456_782u32;
    let run = |trust: &Arc<MemTrust>, secret: [u8; 32], pw: &str| -> Status {
        let shh = Arc::new(Shared {
            trust: Some(Arc::clone(trust)),
            ..Default::default()
        });
        let shc = Arc::new(Shared {
            ctrl_secret: Some(secret),
            ..Default::default()
        });
        let st = pair_run(Arc::clone(&shh), shc, "one-time", pw);
        assert!(!shh.asked.load(Ordering::Relaxed), "nobody to ask");
        st
    };
    let ended = |st: &Status, what: &str| matches!(st, Status::Ended(w) if w.contains(what));
    let public = |s: &[u8; 32]| archdesk_session::crypto::x25519_public(s).to_vec();
    let phone = key();
    // 1. Wrong password (the one-time one too): counted, nothing pinned.
    for pw in ["wrong-password-x", "one-time"] {
        let st = run(&trust, phone, pw);
        assert!(ended(&st, "wrong password"), "{st:?}");
    }
    assert_eq!(*trust.auth.lock().unwrap(), [(peer, false), (peer, false)]);
    assert!(trust.proven.lock().unwrap().is_empty());
    assert!(trust.lookup(peer).is_none());
    // 2. The permanent password: in, with its own key pinned.
    let st = run(&trust, phone, "permanent-pass-1");
    assert!(matches!(st, Status::Active { .. }), "{st:?}");
    assert_eq!(*trust.proven.lock().unwrap(), [public(&phone)]);
    assert_eq!(trust.lookup(peer), Some(public(&phone)));
    assert_eq!(trust.auth.lock().unwrap().last(), Some(&(peer, true)));
    // 3. From now on it is an ordinary trusted device, also with the switch off.
    trust.password_only.store(false, Ordering::Relaxed);
    let st = run(&trust, phone, "permanent-pass-1");
    assert!(matches!(st, Status::Active { .. }), "{st:?}");
    assert_eq!(trust.proven.lock().unwrap().len(), 1);
    // 4. Another key under the same ID: refused while off; on = let in by the
    //    password, the pinned key stays.
    let other = key();
    let st = run(&trust, other, "permanent-pass-1");
    assert!(ended(&st, "declined"), "{st:?}");
    trust.password_only.store(true, Ordering::Relaxed);
    let st = run(&trust, other, "permanent-pass-1");
    assert!(matches!(st, Status::Active { .. }), "{st:?}");
    assert_eq!(trust.lookup(peer), Some(public(&phone)));
    // 5. The lockout of the host applies to new devices.
    *trust.refuse.lock().unwrap() = Some("device suspended".into());
    let st = run(&trust, other, "permanent-pass-1");
    assert!(ended(&st, "locked out"), "{st:?}");
    // 6. No permanent password: never the session's own (one-time) password.
    let none = Arc::new(MemTrust {
        unattended: AtomicBool::new(true),
        password_only: AtomicBool::new(true),
        ..Default::default()
    });
    let st = run(&none, key(), "one-time");
    assert!(ended(&st, "declined"), "{st:?}");
    assert!(none.auth.lock().unwrap().is_empty());
}

#[test]
fn frame_gate_skips_stale_frames() {
    let g = FrameGate::default();
    assert!(g.ready());
    g.begin();
    // While a frame is in flight, the producer is held back; one blocked episode = one stale frame.
    assert!(!g.ready());
    assert!(!g.ready());
    assert_eq!(g.stale(), 1);
    g.done();
    assert!(g.ready());
    g.set_congested(true);
    assert!(!g.ready());
    assert_eq!(g.stale(), 2);
    g.set_congested(false);
    assert!(g.ready());
    g.done(); // never underflows
    assert!(g.ready());
}

/// M4N resume: a 3 s outage -> "reconnecting" on both sides (host releases keys),
/// then the same session continues (no new handshake/password) and video flows again.
#[test]
fn session_resumes_after_network_drop() {
    let (pa, pb, stop, pause) = pausable_proxy(0);
    let token = key().to_vec();
    let (ec, eh) = (
        Endpoint::bind_at(lo(), None).unwrap(),
        Endpoint::bind_at(lo(), None).unwrap(),
    );
    prime(&ec, pa);
    prime(&eh, pb);
    std::thread::sleep(Duration::from_millis(50));
    let (shc, shh) = (Arc::new(Shared::default()), Arc::new(Shared::default()));
    let mut h = side(
        Role::Host,
        &token,
        "pw-1",
        vec![pb],
        None,
        Some(PathKind::Direct),
        Arc::clone(&shh),
        true,
        eh,
    );
    let mut c = side(
        Role::Controller,
        &token,
        "pw-1",
        vec![pa],
        None,
        Some(PathKind::Direct),
        Arc::clone(&shc),
        true,
        ec,
    );
    c.wait("active", |s| matches!(s, Status::Active { .. }));
    h.wait("host active", |s| matches!(s, Status::Active { .. }));
    let end = Instant::now() + Duration::from_secs(10);
    while shc.frames.lock().unwrap().len() < 10 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    pause.store(true, Ordering::Relaxed);
    c.wait("controller reconnecting", |s| {
        matches!(s, Status::Reconnecting)
    });
    h.wait("host reconnecting", |s| matches!(s, Status::Reconnecting));
    assert!(
        shh.released.load(Ordering::Relaxed) >= 1,
        "keys released during the outage"
    );
    // A real outage of ~5 s (reconnecting shows after >= 3 s).
    std::thread::sleep(Duration::from_millis(2000));
    let before = shc.frames.lock().unwrap().len();
    pause.store(false, Ordering::Relaxed);
    c.wait("controller resumed", |s| matches!(s, Status::Active { .. }));
    h.wait("host resumed", |s| matches!(s, Status::Active { .. }));
    let end = Instant::now() + Duration::from_secs(10);
    while shc.frames.lock().unwrap().len() < before + 10 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        shc.frames.lock().unwrap().len() >= before + 10,
        "video continues after resume"
    );
    c.handle.send(Command::Close);
    h.wait("host ended", |s| matches!(s, Status::Ended(_)));
    stop.store(true, Ordering::Relaxed);
}

// ------------------------------------------------------------- M7: chat, clipboard, files

use archdesk_proto::peer::{ClipKind, Conflict};
use archdesk_session::xfer::{
    ClipData, ClipSnapshot, FilesCmd, FilesEvent, HostPolicy, PathPolicy, XferState,
};

struct Pair {
    c: Side,
    h: Side,
    shc: Arc<Shared>,
    shh: Arc<Shared>,
    stop: Arc<AtomicBool>,
    pause: Arc<AtomicBool>,
}

fn pair(loss: u32, policy: HostPolicy) -> Pair {
    pair_with(loss, policy, 0)
}

/// [`pair`] with a session grace (s) on both sides (0 = default).
fn pair_with(loss: u32, policy: HostPolicy, grace_secs: u64) -> Pair {
    let (pa, pb, stop, pause) = pausable_proxy(loss);
    let token = key().to_vec();
    let (ec, eh) = (
        Endpoint::bind_at(lo(), None).unwrap(),
        Endpoint::bind_at(lo(), None).unwrap(),
    );
    prime(&ec, pa);
    prime(&eh, pb);
    std::thread::sleep(Duration::from_millis(50));
    let shc = Arc::new(Shared::default());
    let shh = Arc::new(Shared {
        policy: Some(Arc::new(policy)),
        ..Default::default()
    });
    shc.grace_secs.store(grace_secs, Ordering::Relaxed);
    shh.grace_secs.store(grace_secs, Ordering::Relaxed);
    let mut h = side(
        Role::Host,
        &token,
        "pw-1",
        vec![pb],
        None,
        Some(PathKind::Direct),
        Arc::clone(&shh),
        true,
        eh,
    );
    let mut c = side(
        Role::Controller,
        &token,
        "pw-1",
        vec![pa],
        None,
        Some(PathKind::Direct),
        Arc::clone(&shc),
        true,
        ec,
    );
    c.wait("active", |s| matches!(s, Status::Active { .. }));
    h.wait("host active", |s| matches!(s, Status::Active { .. }));
    Pair {
        c,
        h,
        shc,
        shh,
        stop,
        pause,
    }
}

impl Drop for Pair {
    fn drop(&mut self) {
        self.c.handle.send(Command::Close);
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("archdesk-m7-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn bytes(n: usize, seed: u8) -> Vec<u8> {
    (0..n)
        .map(|i| {
            (i as u32)
                .wrapping_mul(2_654_435_761)
                .wrapping_add(u32::from(seed)) as u8
                ^ (i >> 7) as u8
        })
        .collect()
}

/// Waits for an event on `sh` matching `f`; returns it.
fn wait_event(sh: &Shared, what: &str, secs: u64, f: impl Fn(&FilesEvent) -> bool) -> FilesEvent {
    let end = Instant::now() + Duration::from_secs(secs);
    loop {
        if let Some(e) = sh.fevents.lock().unwrap().iter().find(|e| f(e)).cloned() {
            return e;
        }
        assert!(
            Instant::now() < end,
            "timeout waiting for {what}: {:?}",
            sh.fevents.lock().unwrap().last()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn done(upload: bool) -> impl Fn(&FilesEvent) -> bool {
    move |e| matches!(e, FilesEvent::Progress { state, upload: u, .. } if *u == upload && matches!(state, XferState::Done | XferState::Failed | XferState::Cancelled))
}

fn files(policy_files: u8) -> HostPolicy {
    let p = HostPolicy::new(false, PathPolicy::default());
    p.files.store(policy_files, Ordering::Relaxed);
    p
}

fn same_tree(a: &std::path::Path, b: &std::path::Path) {
    for e in std::fs::read_dir(a).unwrap() {
        let e = e.unwrap();
        let other = b.join(e.file_name());
        if e.path().is_dir() {
            same_tree(&e.path(), &other);
        } else {
            assert_eq!(
                std::fs::read(e.path()).unwrap(),
                std::fs::read(&other).unwrap(),
                "{}",
                other.display()
            );
        }
    }
}

#[test]
fn chat_both_ways_with_limits() {
    let p = pair(0, files(2));
    p.c.handle.send(Command::Chat("hello host".into()));
    p.h.handle.send(Command::Chat("привет 👋".into()));
    let end = Instant::now() + Duration::from_secs(5);
    while (p.shh.chats.lock().unwrap().is_empty() || p.shc.chats.lock().unwrap().is_empty())
        && Instant::now() < end
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        p.shh.chats.lock().unwrap().first().map(String::as_str),
        Some("hello host")
    );
    assert_eq!(
        p.shc.chats.lock().unwrap().first().map(String::as_str),
        Some("привет 👋")
    );
    // Flood: the sender's limiter drops most of 50 messages.
    for i in 0..50 {
        p.c.handle.send(Command::Chat(format!("spam {i}")));
    }
    std::thread::sleep(Duration::from_millis(500));
    assert!(p.shh.chats.lock().unwrap().len() <= 12);
    // "typing...": a signal reaches the peer, repeats within 2 s are dropped,
    // and it never shows up as a message.
    let before = p.shh.chats.lock().unwrap().len();
    for _ in 0..5 {
        p.c.handle.send(Command::ChatTyping);
    }
    let end = Instant::now() + Duration::from_secs(5);
    while p.shh.typing.load(Ordering::Relaxed) == 0 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(p.shh.typing.load(Ordering::Relaxed), 1);
    assert_eq!(p.shh.chats.lock().unwrap().len(), before);
}

#[test]
fn folder_upload_and_download_with_loss_and_conflicts() {
    let p = pair(5, files(2));
    let (src, dst, back) = (tmp("src"), tmp("dst"), tmp("back"));
    let root = src.join("Проект ✓");
    std::fs::create_dir_all(root.join("sub/deeper")).unwrap();
    std::fs::create_dir_all(root.join("empty")).unwrap();
    std::fs::write(root.join("a.bin"), bytes(300_000, 1)).unwrap();
    std::fs::write(root.join("sub/b.txt"), b"hello").unwrap();
    std::fs::write(root.join("sub/deeper/zero"), b"").unwrap();
    std::fs::write(root.join("sub/deeper/c.dat"), bytes(70_001, 2)).unwrap();
    p.c.handle.send(Command::Files(FilesCmd::Upload {
        local: vec![root.clone()],
        remote_dir: dst.display().to_string(),
        conflict: Conflict::Rename as i32,
    }));
    let e = wait_event(&p.shc, "upload done", 30, done(true));
    assert!(
        matches!(
            e,
            FilesEvent::Progress {
                state: XferState::Done,
                total: 370_006,
                ..
            }
        ),
        "{e:?}"
    );
    same_tree(&root, &dst.join("Проект ✓"));
    assert!(dst.join("Проект ✓/empty").is_dir());
    assert!(!dst.join("Проект ✓/a.bin.archdesk-part").exists());

    // Download one file back.
    p.c.handle.send(Command::Files(FilesCmd::Download {
        remote: vec![dst.join("Проект ✓/a.bin").display().to_string()],
        local_dir: back.clone(),
        conflict: Conflict::Rename as i32,
    }));
    wait_event(&p.shc, "download done", 30, done(false));
    assert_eq!(
        std::fs::read(back.join("a.bin")).unwrap(),
        bytes(300_000, 1)
    );

    // Conflicts on the host: skip keeps, rename adds "(2)", overwrite replaces.
    let one = src.join("one.txt");
    for (i, (pol, content)) in [
        (Conflict::Skip, "v1"),
        (Conflict::Skip, "v2"),
        (Conflict::Rename, "v3"),
        (Conflict::Overwrite, "v4"),
    ]
    .iter()
    .enumerate()
    {
        std::fs::write(&one, content).unwrap();
        p.shc.fevents.lock().unwrap().clear();
        p.c.handle.send(Command::Files(FilesCmd::Upload {
            local: vec![one.clone()],
            remote_dir: dst.display().to_string(),
            conflict: *pol as i32,
        }));
        wait_event(&p.shc, &format!("conflict upload {i}"), 20, done(true));
    }
    assert_eq!(std::fs::read_to_string(dst.join("one.txt")).unwrap(), "v4");
    assert_eq!(
        std::fs::read_to_string(dst.join("one (2).txt")).unwrap(),
        "v3"
    );
}

#[test]
fn transfer_survives_network_drop_and_resumes_partial_file() {
    let p = pair(0, files(2));
    let (src, dst) = (tmp("rsrc"), tmp("rdst"));
    let big = src.join("big.bin");
    let data = bytes(3_000_000, 7);
    std::fs::write(&big, &data).unwrap();
    // A previous attempt left the first half: it is not sent again.
    std::fs::write(dst.join("big.bin.archdesk-part"), &data[..1_500_000]).unwrap();
    p.c.handle.send(Command::Files(FilesCmd::Upload {
        local: vec![big.clone()],
        remote_dir: dst.display().to_string(),
        conflict: Conflict::Overwrite as i32,
    }));
    // Mid-transfer outage of 2.5 s.
    std::thread::sleep(Duration::from_millis(150));
    p.pause.store(true, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(2500));
    p.pause.store(false, Ordering::Relaxed);
    let e = wait_event(&p.shc, "upload done", 60, done(true));
    match e {
        FilesEvent::Progress { state, resumed, .. } => {
            assert_eq!(state, XferState::Done);
            // Chunks already in flight before the receiver's offset arrived are not counted.
            assert!(
                resumed > 1_000_000 && resumed <= 1_500_000,
                "resumed {resumed}"
            );
        }
        _ => unreachable!(),
    }
    assert_eq!(std::fs::read(dst.join("big.bin")).unwrap(), data);
}

#[test]
fn permissions_and_path_policy() {
    // Denied: listing and upload refused.
    let p = pair(0, files(0));
    let dir = tmp("deny");
    p.c.handle.send(Command::Files(FilesCmd::List {
        path: dir.display().to_string(),
    }));
    let e = wait_event(&p.shc, "listing", 10, |e| {
        matches!(e, FilesEvent::Listing { .. })
    });
    assert!(
        matches!(e, FilesEvent::Listing { ref error, .. } if error.contains("not allowed")),
        "{e:?}"
    );
    std::fs::write(dir.join("x.txt"), b"x").unwrap();
    p.c.handle.send(Command::Files(FilesCmd::Upload {
        local: vec![dir.join("x.txt")],
        remote_dir: dir.join("in").display().to_string(),
        conflict: 0,
    }));
    let e = wait_event(&p.shc, "upload refused", 10, done(true));
    assert!(
        matches!(
            e,
            FilesEvent::Progress {
                state: XferState::Cancelled,
                ..
            }
        ),
        "{e:?}"
    );
    assert!(!dir.join("in/x.txt").exists());
    drop(p);

    // Allowed, but no traversal and no writes into protected folders.
    let sys = tmp("sys");
    let pol = HostPolicy::new(
        true,
        PathPolicy {
            deny_write: vec![sys.clone()],
            ..Default::default()
        },
    );
    let p = pair(0, pol);
    let sep = std::path::MAIN_SEPARATOR;
    p.c.handle.send(Command::Files(FilesCmd::List {
        path: format!("{}{sep}..{sep}", dir.display()),
    }));
    let e = wait_event(&p.shc, "traversal", 10, |e| {
        matches!(e, FilesEvent::Listing { .. })
    });
    assert!(
        matches!(e, FilesEvent::Listing { ref error, .. } if error.contains("..")),
        "{e:?}"
    );
    p.c.handle.send(Command::Files(FilesCmd::Mkdir {
        path: sys.join("evil").display().to_string(),
    }));
    let e = wait_event(&p.shc, "mkdir refused", 10, |e| {
        matches!(e, FilesEvent::OpDone { .. })
    });
    assert!(
        matches!(e, FilesEvent::OpDone { ref error, .. } if error.contains("system")),
        "{e:?}"
    );
    assert!(!sys.join("evil").exists());
    // A normal listing works (and is chunked into several replies when long).
    for i in 0..60 {
        std::fs::write(
            dir.join(format!("file-with-a-longer-name-{i:03}.txt")),
            b"1",
        )
        .unwrap();
    }
    p.shc.fevents.lock().unwrap().clear();
    p.c.handle.send(Command::Files(FilesCmd::List {
        path: dir.display().to_string(),
    }));
    let e = wait_event(&p.shc, "listing ok", 10, |e| {
        matches!(e, FilesEvent::Listing { .. })
    });
    assert!(
        matches!(e, FilesEvent::Listing { ref entries, ref error, .. } if error.is_empty() && entries.len() >= 61),
        "{e:?}"
    );
}

fn paste(sh: &Shared, handle: &Handle, kind: ClipKind) -> Option<ClipData> {
    let e = wait_event(sh, "clip offer", 10, |e| {
        matches!(e, FilesEvent::ClipOffered { .. })
    });
    let FilesEvent::ClipOffered { seq, kinds, .. } = e else {
        unreachable!()
    };
    if !kinds.contains(&(kind as i32)) {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    handle.send(Command::Files(FilesCmd::ClipPaste {
        seq,
        kind: kind as i32,
        temp_dir: tmp(&format!("clip-{}", PASTES.fetch_add(1, Ordering::Relaxed))),
        reply: tx,
    }));
    rx.recv_timeout(Duration::from_secs(20)).unwrap()
}

static PASTES: AtomicU32 = AtomicU32::new(0);

#[test]
fn clipboard_text_image_and_permissions() {
    let p = pair(5, files(1));
    let image = bytes(200_000, 9);
    p.c.handle
        .send(Command::Files(FilesCmd::ClipLocal(ClipSnapshot {
            text: Some("ОєОµОЇОјОµОЅОї рџ“‹\r\nline 2".into()),
            image: Some(image.clone()),
            files: vec![],
            ..Default::default()
        })));
    // Untrusted host: text allowed, images not offered.
    assert_eq!(paste(&p.shh, &p.h.handle, ClipKind::ClipImage), None);
    p.shh.fevents.lock().unwrap().clear();
    p.c.handle
        .send(Command::Files(FilesCmd::ClipLocal(ClipSnapshot {
            text: Some("ОєОµОЇОјОµОЅОї рџ“‹\r\nline 2".into()),
            image: Some(image.clone()),
            files: vec![],
            ..Default::default()
        })));
    assert_eq!(
        paste(&p.shh, &p.h.handle, ClipKind::ClipText),
        Some(ClipData::Text("ОєОµОЇОјОµОЅОї рџ“‹\r\nline 2".into()))
    );
    // Host allows rich clipboard: the image (DIB bytes) arrives intact.
    p.shh
        .policy
        .as_ref()
        .unwrap()
        .clipboard_rich
        .store(true, Ordering::Relaxed);
    p.shh.fevents.lock().unwrap().clear();
    p.c.handle
        .send(Command::Files(FilesCmd::ClipLocal(ClipSnapshot {
            text: None,
            image: Some(image.clone()),
            files: vec![],
            ..Default::default()
        })));
    assert_eq!(
        paste(&p.shh, &p.h.handle, ClipKind::ClipImage),
        Some(ClipData::Image(image))
    );
    // Host -> controller text.
    p.h.handle
        .send(Command::Files(FilesCmd::ClipLocal(ClipSnapshot {
            text: Some("from host".into()),
            ..Default::default()
        })));
    assert_eq!(
        paste(&p.shc, &p.c.handle, ClipKind::ClipText),
        Some(ClipData::Text("from host".into()))
    );
    // Files via clipboard: streamed into the paste side's temp folder.
    let src = tmp("clipfiles");
    std::fs::write(src.join("doc.txt"), b"clip file").unwrap();
    p.shh.fevents.lock().unwrap().clear();
    p.c.handle
        .send(Command::Files(FilesCmd::ClipLocal(ClipSnapshot {
            files: vec![src.join("doc.txt")],
            ..Default::default()
        })));
    match paste(&p.shh, &p.h.handle, ClipKind::ClipFiles) {
        Some(ClipData::Files(v)) => assert_eq!(std::fs::read(&v[0]).unwrap(), b"clip file"),
        o => panic!("{o:?}"),
    }
    // RTF and HTML (text permission): sanitized on the receiving side.
    let rtf = br"{\rtf1 safe {\object\objdata 00}}".to_vec();
    let html = archdesk_session::richclip::cf_html("<b>ok</b><script>x()</script>");
    for (kind, want) in [
        (ClipKind::ClipRtf, ClipData::Rtf(br"{\rtf1 safe }".to_vec())),
        (
            ClipKind::ClipHtml,
            ClipData::Html(archdesk_session::richclip::cf_html("<b>ok</b>").into_bytes()),
        ),
    ] {
        p.shh.fevents.lock().unwrap().clear();
        p.c.handle
            .send(Command::Files(FilesCmd::ClipLocal(ClipSnapshot {
                text: Some("plain".into()),
                rtf: Some(rtf.clone()),
                html: Some(html.clone().into_bytes()),
                ..Default::default()
            })));
        assert_eq!(paste(&p.shh, &p.h.handle, kind), Some(want));
    }
}

// ------------------------------------------------------------- simulated NAT (M3 P2P / M4N)

/// In-memory network: hosts behind NAT boxes of a given kind plus a public
/// rendezvous/relay server (the real `archdesk_server::relay::Relay` logic on
/// two binding ports). No hairpinning; private addresses of other NATs are unreachable.
mod sim {
    use super::*;
    use archdesk_server::relay::{Dest, Relay, Via};
    use archdesk_session::net::{Datagram, Rendezvous, Sock};
    use std::collections::{HashMap, HashSet};
    use std::net::{IpAddr, Ipv4Addr};

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum NatKind {
        FullCone,
        Restricted,
        PortRestricted,
        Symmetric,
    }

    struct Nat {
        public: Ipv4Addr,
        inner: Ipv4Addr,
        kind: NatKind,
        out: HashMap<(SocketAddr, Option<SocketAddr>), u16>,
        back: HashMap<u16, (SocketAddr, HashSet<SocketAddr>)>,
        next: u16,
    }

    type Inbox = mpsc::Sender<(Vec<u8>, SocketAddr)>;

    #[derive(Default)]
    struct St {
        inbox: HashMap<SocketAddr, Inbox>,
        nats: Vec<Nat>,
        next_port: u16,
        /// (time, private source IP) of every CHECK sent.
        checks: Vec<(Instant, IpAddr)>,
        /// Private IPs on one LAN (they reach each other without NAT).
        lan: Vec<Ipv4Addr>,
        /// Servers that are down (all their traffic is dropped).
        dead: Vec<IpAddr>,
    }

    pub const SERVER: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 1);
    /// A second relay node.
    pub const SERVER2: Ipv4Addr = Ipv4Addr::new(203, 0, 113, 2);

    pub struct Net {
        st: Mutex<St>,
        /// Drop everything that does not involve the server (direct path blocked).
        pub cut: AtomicBool,
        /// LAN packets from the host arrive from source port + 1 (a host /
        /// router answering from another port than it received on).
        pub shift_host_port: AtomicBool,
        pub stop: AtomicBool,
    }

    impl Net {
        pub fn new() -> Arc<Net> {
            Arc::new(Net {
                st: Mutex::new(St {
                    next_port: 40_000,
                    ..St::default()
                }),
                cut: AtomicBool::new(false),
                shift_host_port: AtomicBool::new(false),
                stop: AtomicBool::new(false),
            })
        }

        pub fn add_nat(&self, public: Ipv4Addr, inner: Ipv4Addr, kind: NatKind) {
            self.st.lock().unwrap().nats.push(Nat {
                public,
                inner,
                kind,
                out: HashMap::new(),
                back: HashMap::new(),
                next: 20_000,
            });
        }

        /// Puts `ips` on one LAN behind one router with one public IP
        /// (`public`), no hairpinning: they reach each other directly.
        pub fn add_lan(&self, public: Ipv4Addr, ips: &[Ipv4Addr], kind: NatKind) {
            let mut st = self.st.lock().unwrap();
            st.lan.extend_from_slice(ips);
            for (k, ip) in ips.iter().enumerate() {
                st.nats.push(Nat {
                    public,
                    inner: *ip,
                    kind,
                    out: HashMap::new(),
                    back: HashMap::new(),
                    next: 20_000 + 5_000 * k as u16,
                });
            }
        }

        pub fn socket(self: &Arc<Self>, ip: Ipv4Addr, port: u16) -> Arc<SimSock> {
            let (tx, rx) = mpsc::channel();
            let mut st = self.st.lock().unwrap();
            let port = if port == 0 {
                st.next_port += 1;
                st.next_port
            } else {
                port
            };
            let addr = SocketAddr::new(IpAddr::V4(ip), port);
            st.inbox.insert(addr, tx);
            Arc::new(SimSock {
                net: Arc::clone(self),
                addr,
                rx: Mutex::new(rx),
                timeout: Mutex::new(Duration::from_millis(500)),
            })
        }

        /// CHECK packets sent from a private IP: (total, worst count in any 1 s window).
        pub fn checks_from(&self, ip: Ipv4Addr) -> (usize, usize) {
            let st = self.st.lock().unwrap();
            let v: Vec<Instant> = st
                .checks
                .iter()
                .filter(|c| c.1 == IpAddr::V4(ip))
                .map(|c| c.0)
                .collect();
            let worst = v
                .iter()
                .map(|t| {
                    v.iter()
                        .filter(|u| **u >= *t && u.duration_since(*t) < Duration::from_secs(1))
                        .count()
                })
                .max()
                .unwrap_or(0);
            (v.len(), worst)
        }

        fn route(&self, src: SocketAddr, dst: SocketAddr, b: &[u8]) {
            let mut st = self.st.lock().unwrap();
            if st.dead.contains(&dst.ip()) || st.dead.contains(&src.ip()) {
                return;
            }
            if b.first() == Some(&archdesk_session::wire::CHECK) {
                st.checks.push((Instant::now(), src.ip()));
            }
            // Same LAN: delivered as is (no translation).
            if let (IpAddr::V4(s), IpAddr::V4(d)) = (src.ip(), dst.ip())
                && st.lan.contains(&s)
                && st.lan.contains(&d)
            {
                let mut from = src;
                if s == LAN_HOST && self.shift_host_port.load(Ordering::Relaxed) {
                    from.set_port(src.port() + 1);
                }
                if !self.cut.load(Ordering::Relaxed)
                    && let Some(tx) = st.inbox.get(&dst)
                {
                    let _ = tx.send((b.to_vec(), from));
                }
                return;
            }
            // Private addresses behind another NAT are unreachable.
            if st
                .nats
                .iter()
                .any(|n| IpAddr::V4(n.inner) == dst.ip() && IpAddr::V4(n.inner) != src.ip())
            {
                return;
            }
            let mut from = src;
            if let Some(n) = st.nats.iter_mut().find(|n| IpAddr::V4(n.inner) == src.ip()) {
                if dst.ip() == IpAddr::V4(n.public) {
                    return; // no hairpinning
                }
                let key = (src, (n.kind == NatKind::Symmetric).then_some(dst));
                let port = match n.out.get(&key) {
                    Some(p) => *p,
                    None => {
                        n.next += 1;
                        n.out.insert(key, n.next);
                        n.next
                    }
                };
                n.back
                    .entry(port)
                    .or_insert_with(|| (src, HashSet::new()))
                    .1
                    .insert(dst);
                from = SocketAddr::new(IpAddr::V4(n.public), port);
            }
            let is_server = |ip: IpAddr| ip == IpAddr::V4(SERVER) || ip == IpAddr::V4(SERVER2);
            if self.cut.load(Ordering::Relaxed) && !is_server(from.ip()) && !is_server(dst.ip()) {
                return;
            }
            let mut to = dst;
            if let Some(n) = st
                .nats
                .iter()
                .find(|n| IpAddr::V4(n.public) == dst.ip() && n.back.contains_key(&dst.port()))
            {
                let Some((inner, sent)) = n.back.get(&dst.port()) else {
                    return;
                };
                let ok = match n.kind {
                    NatKind::FullCone => true,
                    NatKind::Restricted => sent.iter().any(|a| a.ip() == from.ip()),
                    NatKind::PortRestricted | NatKind::Symmetric => sent.contains(&from),
                };
                if !ok {
                    return;
                }
                to = *inner;
            }
            if let Some(tx) = st.inbox.get(&to) {
                let _ = tx.send((b.to_vec(), from));
            }
        }

        /// The rendezvous/relay server on SERVER:8953 (+ binding port 8954).
        pub fn server(self: &Arc<Self>, token: [u8; 16]) -> Rendezvous {
            self.server_at(SERVER, token)
        }

        /// Takes a server down (node death).
        pub fn kill(&self, ip: Ipv4Addr) {
            self.st.lock().unwrap().dead.push(IpAddr::V4(ip));
        }

        pub fn server_at(self: &Arc<Self>, ip: Ipv4Addr, token: [u8; 16]) -> Rendezvous {
            let relay = Arc::new(Relay::new(archdesk_server::config::RelayConfig::default()));
            relay.main_port.store(8953, Ordering::Relaxed);
            relay.alt_port.store(8954, Ordering::Relaxed);
            assert!(relay.allocate(token, Instant::now()));
            let main = self.socket(ip, 8953);
            let alt = self.socket(ip, 8954);
            for (me, via) in [(Arc::clone(&main), Via::Main), (Arc::clone(&alt), Via::Alt)] {
                let (relay, net, main, alt) = (
                    Arc::clone(&relay),
                    Arc::clone(self),
                    Arc::clone(&main),
                    Arc::clone(&alt),
                );
                std::thread::spawn(move || {
                    let mut buf = [0u8; 2048];
                    me.set_read_timeout(Some(Duration::from_millis(100)))
                        .unwrap();
                    while !net.stop.load(Ordering::Relaxed) {
                        let Ok((n, from)) = me.recv_from(&mut buf) else {
                            continue;
                        };
                        if let Some((out, Dest::Udp(a), v)) =
                            relay.on_udp(from, &buf[..n], Instant::now(), via)
                        {
                            let s = if v == Via::Main { &main } else { &alt };
                            let _ = s.send_to(&out, a);
                        }
                    }
                });
            }
            Rendezvous {
                main: SocketAddr::new(IpAddr::V4(ip), 8953),
                alt: Some(SocketAddr::new(IpAddr::V4(ip), 8954)),
            }
        }
    }
    pub struct SimSock {
        net: Arc<Net>,
        addr: SocketAddr,
        rx: Mutex<mpsc::Receiver<(Vec<u8>, SocketAddr)>>,
        timeout: Mutex<Duration>,
    }

    impl Datagram for SimSock {
        fn send_to(&self, b: &[u8], to: SocketAddr) -> std::io::Result<usize> {
            self.net.route(self.addr, to, b);
            Ok(b.len())
        }
        fn recv_from(&self, b: &mut [u8]) -> std::io::Result<(usize, SocketAddr)> {
            let t = *self.timeout.lock().unwrap();
            match self.rx.lock().unwrap().recv_timeout(t) {
                Ok((p, from)) => {
                    let n = p.len().min(b.len());
                    b[..n].copy_from_slice(&p[..n]);
                    Ok((n, from))
                }
                Err(_) => Err(std::io::ErrorKind::TimedOut.into()),
            }
        }
        fn local_addr(&self) -> std::io::Result<SocketAddr> {
            Ok(self.addr)
        }
        fn set_read_timeout(&self, d: Option<Duration>) -> std::io::Result<()> {
            *self.timeout.lock().unwrap() = d.unwrap_or(Duration::from_secs(3600));
            Ok(())
        }
    }

    pub const CTRL_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 1, 2);
    pub const HOST_IP: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);

    pub struct World {
        pub net: Arc<Net>,
        pub c: Side,
        pub h: Side,
        pub shc: Arc<Shared>,
    }

    /// Controller behind NAT `kc`, host behind NAT `kh`, relay on the server.
    pub fn world(kc: NatKind, kh: NatKind, cut: bool) -> World {
        let net = Net::new();
        net.cut.store(cut, Ordering::Relaxed);
        net.add_nat(Ipv4Addr::new(198, 51, 100, 1), CTRL_IP, kc);
        net.add_nat(Ipv4Addr::new(198, 51, 100, 2), HOST_IP, kh);
        world_on(net, CTRL_IP, HOST_IP)
    }

    pub const LAN_CTRL: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 137);
    pub const LAN_HOST: Ipv4Addr = Ipv4Addr::new(192, 168, 1, 157);

    /// Both on one Wi-Fi LAN behind one router (one public IP, symmetric
    /// mapping, no hairpin): only the LAN candidates can work.
    pub fn lan_world(cut: bool) -> World {
        lan_world_with(cut, false)
    }

    pub fn lan_world_with(cut: bool, shift: bool) -> World {
        let net = Net::new();
        net.cut.store(cut, Ordering::Relaxed);
        net.shift_host_port.store(shift, Ordering::Relaxed);
        net.add_lan(
            Ipv4Addr::new(198, 51, 100, 7),
            &[LAN_CTRL, LAN_HOST],
            NatKind::Symmetric,
        );
        world_on(net, LAN_CTRL, LAN_HOST)
    }

    pub fn world_on(net: Arc<Net>, c_ip: Ipv4Addr, h_ip: Ipv4Addr) -> World {
        let token = key().to_vec();
        let relay_token: [u8; 16] = token[..16].try_into().unwrap();
        let rv = net.server(relay_token);
        let ep = |ip| {
            let s: Sock = net.socket(ip, 0);
            Endpoint::gather(s, Some(IpAddr::V4(ip)), None, Some(rv), None)
        };
        let (ec, eh) = (ep(c_ip), ep(h_ip));
        let relay = || RelayParams {
            token: relay_token,
            udp: Some(rv.main),
            ws_url: None,
            ..Default::default()
        };
        let (cc, hc) = (ec.candidates.clone(), eh.candidates.clone());
        let (shc, shh) = (Arc::new(Shared::default()), Arc::new(Shared::default()));
        let h = side(
            Role::Host,
            &token,
            "pw-1",
            cc,
            Some(relay()),
            None,
            Arc::clone(&shh),
            true,
            eh,
        );
        let c = side(
            Role::Controller,
            &token,
            "pw-1",
            hc,
            Some(relay()),
            None,
            Arc::clone(&shc),
            true,
            ec,
        );
        World { net, c, h, shc }
    }

    impl World {
        pub fn path_is(&mut self, what: &str, p: PathKind, secs: u64) {
            let end = Instant::now() + Duration::from_secs(secs);
            loop {
                if matches!(self.c.last, Status::Active { path, .. } if path == p) {
                    return;
                }
                assert!(
                    !matches!(self.c.last, Status::Ended(_)),
                    "session ended while waiting for {what}"
                );
                match self
                    .c
                    .status
                    .recv_timeout(end.saturating_duration_since(Instant::now()))
                {
                    Ok(s) => self.c.last = s,
                    Err(_) => panic!("timeout waiting for {what}; last {:?}", self.c.last),
                }
            }
        }

        /// Frames keep arriving (the session never dropped).
        pub fn frames_flow(&self, what: &str) {
            let before = self.shc.frames.lock().unwrap().len();
            let end = Instant::now() + Duration::from_secs(5);
            while self.shc.frames.lock().unwrap().len() < before + 10 && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(20));
            }
            assert!(
                self.shc.frames.lock().unwrap().len() >= before + 10,
                "video stalled: {what}"
            );
        }

        pub fn close(mut self) {
            self.c.handle.send(Command::Close);
            self.h.wait("host ended", |s| matches!(s, Status::Ended(_)));
            self.net.stop.store(true, Ordering::Relaxed);
        }

        pub fn last_transport(&self) -> Option<archdesk_session::TransportReport> {
            self.shc.transport.lock().unwrap().last().cloned()
        }

        /// The politeness cap holds for both sides.
        pub fn probe_caps_hold(&self) {
            for ip in [CTRL_IP, HOST_IP] {
                let (total, per_sec) = self.net.checks_from(ip);
                assert!(per_sec <= 60, "{ip}: {per_sec} checks in 1 s");
                assert!(total <= 600, "{ip}: {total} checks");
            }
        }
    }
}

#[test]
fn nat_discovery_against_two_server_ports() {
    use archdesk_session::net::{Filtering, Mapping};
    use sim::*;
    for (kind, mapping, filtering) in [
        (NatKind::FullCone, Mapping::Independent, Filtering::Open),
        (NatKind::Restricted, Mapping::Independent, Filtering::Open),
        (
            NatKind::PortRestricted,
            Mapping::Independent,
            Filtering::PortDependent,
        ),
        (
            NatKind::Symmetric,
            Mapping::Dependent,
            Filtering::PortDependent,
        ),
    ] {
        let net = Net::new();
        net.add_nat("198.51.100.1".parse().unwrap(), CTRL_IP, kind);
        let rv = net.server([1; 16]);
        let s: archdesk_session::net::Sock = net.socket(CTRL_IP, 0);
        let ep = Endpoint::gather(s, Some(CTRL_IP.into()), None, Some(rv), None);
        assert_eq!(ep.nat.mapping, mapping, "{kind:?}");
        assert_eq!(ep.nat.filtering, filtering, "{kind:?}");
        assert_eq!(
            ep.srflx.unwrap().ip(),
            "198.51.100.1".parse::<std::net::IpAddr>().unwrap()
        );
        assert_eq!(ep.candidates.len(), 2, "host + srflx");
        net.stop.store(true, Ordering::Relaxed);
    }
}

#[test]
fn direct_path_forms_through_cone_nats() {
    use sim::*;
    for (kc, kh) in [
        (NatKind::FullCone, NatKind::PortRestricted),
        (NatKind::Restricted, NatKind::Restricted),
        (NatKind::PortRestricted, NatKind::PortRestricted),
        // Symmetric towards a full cone: the peer-reflexive pair works.
        (NatKind::Symmetric, NatKind::FullCone),
    ] {
        let mut w = world(kc, kh, false);
        w.path_is(&format!("direct {kc:?}/{kh:?}"), PathKind::Direct, 12);
        w.frames_flow("direct");
        let r = w.last_transport().expect("transport report");
        assert!(r.direct.is_some() && r.direct_ms.is_some(), "{r:?}");
        w.probe_caps_hold();
        w.close();
    }
}

/// Same Wi-Fi LAN, one public IP, symmetric router, no hairpin: the LAN
/// pair is verified (nonce challenge), the session moves relay -> direct
/// within seconds, RTT is the LAN one, and falls back to relay when the LAN
/// path dies.
#[test]
fn same_lan_peers_verify_the_lan_pair() {
    use sim::*;
    let mut w = lan_world(false);
    let t = Instant::now();
    w.path_is("direct on the LAN", PathKind::Direct, 10);
    assert!(t.elapsed() < Duration::from_secs(6), "{:?}", t.elapsed());
    w.frames_flow("direct");
    let r = w.last_transport().expect("report");
    let (addr, kind) = r.direct.expect("verified direct pair");
    assert_eq!(
        (addr.ip(), kind),
        (std::net::IpAddr::V4(LAN_HOST), "lan"),
        "{r:?}"
    );
    assert!(r.table.contains("lan"), "{}", r.table);
    if let Status::Active { rtt_ms, .. } = w.c.last {
        assert!(rtt_ms < 100, "RTT of the direct path: {rtt_ms}");
    }
    // The LAN path dies: back to the relay, video continues.
    w.net.cut.store(true, Ordering::Relaxed);
    w.path_is("fallback to relay", PathKind::RelayUdp, 5);
    w.frames_flow("after LAN -> relay");
    w.close();
}

/// Same LAN, but the host's packets arrive from another source port than
/// the one it was probed on: the nonce identifies the probed pair, the LAN
/// path is still verified and used (it failed with strict source matching).
#[test]
fn lan_pair_verified_when_answers_come_from_another_port() {
    use sim::*;
    let mut w = lan_world_with(false, true);
    w.path_is("direct despite the port change", PathKind::Direct, 10);
    w.frames_flow("direct");
    w.close();
}

/// Starts on relay (LAN blocked), the LAN opens: migrates relay -> direct
/// within ~2 s of the next check round, without dropping video.
#[test]
fn same_lan_migrates_from_relay_quickly() {
    use sim::*;
    let mut w = lan_world(true);
    w.path_is("relay first", PathKind::RelayUdp, 10);
    w.frames_flow("relay");
    w.net.cut.store(false, Ordering::Relaxed);
    let t = Instant::now();
    w.path_is("LAN direct", PathKind::Direct, 15);
    w.frames_flow("after relay -> LAN");
    let r = w.last_transport().unwrap();
    assert!(
        r.switches >= 1 && r.direct.is_some(),
        "{r:?} after {:?}",
        t.elapsed()
    );
    w.close();
}

/// Relay node death mid-session (1.9): with no direct path, the session's
/// relay node goes down; the controller reports `RelayDown`; both sides get
/// the other node (`Command::Relay`, as the app does on `RelayAllocated`)
/// and the same session continues there (no new handshake).
#[test]
fn relay_node_death_moves_the_session_to_the_other_node() {
    use sim::*;
    let mut w = world(NatKind::Symmetric, NatKind::Symmetric, true);
    w.path_is("on relay A", PathKind::RelayUdp, 10);
    w.frames_flow("relay A");
    let token_b = [0x42u8; 16];
    let rv_b = w.net.server_at(SERVER2, token_b);
    w.net.kill(SERVER);
    let end = Instant::now() + Duration::from_secs(25);
    while w.shc.relay_down.load(Ordering::Relaxed) == 0 {
        assert!(Instant::now() < end, "no RelayDown");
        std::thread::sleep(Duration::from_millis(100));
    }
    let b = |_: ()| RelayParams {
        token: token_b,
        udp: Some(rv_b.main),
        node_id: 2,
        node_name: "B".into(),
        ..Default::default()
    };
    w.c.handle.send(Command::Relay(b(())));
    w.h.handle.send(Command::Relay(b(())));
    // Wait for an Active status reported on node B.
    w.c.wait("active on relay B", |s| {
        matches!(s, Status::Active { path: PathKind::RelayUdp, net, .. } if net.relay_node == "B")
    });
    let before = w.shc.frames.lock().unwrap().len();
    w.frames_flow("relay B");
    assert!(w.shc.frames.lock().unwrap().len() > before);
    assert!(!matches!(w.h.last, Status::Ended(_)), "same session");
    w.close();
}

#[test]
fn both_symmetric_stays_on_relay_and_says_why() {
    use sim::*;
    let mut w = world(NatKind::Symmetric, NatKind::Symmetric, false);
    w.path_is("relay", PathKind::RelayUdp, 10);
    w.frames_flow("relay");
    let end = Instant::now() + Duration::from_secs(8);
    loop {
        let r = w.last_transport();
        if r.as_ref()
            .is_some_and(|r| r.fail == archdesk_session::ice::IMPOSSIBLE)
        {
            let r = r.unwrap();
            assert_eq!((r.nat_local, r.nat_remote), ("edm", "edm"));
            assert_eq!(r.path, PathKind::RelayUdp);
            break;
        }
        assert!(Instant::now() < end, "no 'not possible' report: {r:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
    // No further check rounds: the probe count stays put.
    let before = w.net.checks_from(CTRL_IP).0;
    std::thread::sleep(Duration::from_secs(6));
    assert!(w.net.checks_from(CTRL_IP).0 <= before + 2);
    w.frames_flow("still on relay");
    w.probe_caps_hold();
    w.close();
}

#[test]
fn migrates_relay_to_direct_and_back_without_drop() {
    use sim::*;
    // Port-restricted cones, direct traffic blocked at first.
    let mut w = world(NatKind::PortRestricted, NatKind::PortRestricted, true);
    w.path_is("start on relay", PathKind::RelayUdp, 10);
    w.frames_flow("relay");
    let shown = w.shc.frames.lock().unwrap().len();
    // The network now allows the direct path: the next check round finds it.
    w.net.cut.store(false, Ordering::Relaxed);
    w.path_is("migrated to direct", PathKind::Direct, 15);
    w.frames_flow("after relay -> direct");
    // Direct path dies: back to the warm relay within ~1 s, video continues.
    w.net.cut.store(true, Ordering::Relaxed);
    let t = Instant::now();
    w.path_is("fallback to relay", PathKind::RelayUdp, 5);
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    w.frames_flow("after direct -> relay");
    assert!(w.shc.frames.lock().unwrap().len() > shown);
    let r = w.last_transport().unwrap();
    assert!(r.switches >= 2, "{r:?}");
    assert!(
        !matches!(w.h.last, Status::Ended(_)),
        "host never ended: {:?}",
        w.h.last
    );
    w.probe_caps_hold();
    w.close();
}

/// Both PCs on one LAN behind one public IP (same NAT; the 2026-10-28 VPN
/// case has the same shape): the peer's srflx has our public IP, so it is
/// only a hairpin pair (last resort), and the LAN pair carries the session.
#[test]
fn same_nat_srflx_is_only_a_hairpin() {
    use sim::*;
    let mut w = lan_world(false);
    w.path_is("direct on the LAN", PathKind::Direct, 10);
    let r = w.last_transport().expect("report");
    assert_eq!(r.direct.map(|d| d.1), Some("lan"), "{r:?}");
    assert!(r.table.contains("hairpin"), "{}", r.table);
    assert!(!r.table.contains(" srflx "), "{}", r.table);
    w.close();
}

/// Bug 2026-10-28: a direct path that answers only now and then (1.5 s up,
/// 1 s down). It used to flip p2p <-> relay on every change (8 switches in
/// 12 s, media stalled each time); now the hysteresis caps the switches,
/// the session sticks to the relay and video keeps flowing.
#[test]
fn intermittent_direct_path_does_not_flap() {
    use sim::*;
    let mut w = lan_world(false);
    w.path_is("direct on the LAN", PathKind::Direct, 10);
    let net = Arc::clone(&w.net);
    let done = Arc::new(AtomicBool::new(false));
    let d2 = Arc::clone(&done);
    let flap = std::thread::spawn(move || {
        let end = Instant::now() + Duration::from_secs(30);
        while Instant::now() < end && !d2.load(Ordering::Relaxed) {
            net.cut.store(true, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(1000));
            net.cut.store(false, Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(1500));
        }
    });
    let end = Instant::now() + Duration::from_secs(30);
    while Instant::now() < end {
        if let Ok(s) = w.c.status.recv_timeout(Duration::from_millis(200)) {
            assert!(!matches!(s, Status::Ended(_)), "{s:?}");
            w.c.last = s;
        }
    }
    done.store(true, Ordering::Relaxed);
    flap.join().unwrap();
    w.frames_flow("after the flapping");
    let r = w.last_transport().expect("report");
    assert!(r.switches <= 6, "{} switches: {r:?}", r.switches);
    w.close();
}

/// UDP proxy with a bottleneck (kbit/s, live) in front of a deep FIFO and a
/// fixed one-way delay: UDP carried inside a TCP-like VPN tunnel.
fn bottleneck_proxy(
    kbps: Arc<std::sync::atomic::AtomicU64>,
    one_way_ms: u64,
) -> (SocketAddr, SocketAddr, Arc<AtomicBool>) {
    let a = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let b = Arc::new(UdpSocket::bind("127.0.0.1:0").unwrap());
    let stop = Arc::new(AtomicBool::new(false));
    let (aa, ba) = (a.local_addr().unwrap(), b.local_addr().unwrap());
    let peer_a: Arc<Mutex<Option<SocketAddr>>> = Arc::default();
    let peer_b: Arc<Mutex<Option<SocketAddr>>> = Arc::default();
    for (rx, out, me, other) in [
        (
            Arc::clone(&a),
            Arc::clone(&b),
            Arc::clone(&peer_a),
            Arc::clone(&peer_b),
        ),
        (
            Arc::clone(&b),
            Arc::clone(&a),
            Arc::clone(&peer_b),
            Arc::clone(&peer_a),
        ),
    ] {
        let (qtx, qrx) = mpsc::channel::<(Instant, Vec<u8>, SocketAddr)>();
        let stop2 = Arc::clone(&stop);
        std::thread::spawn(move || {
            while !stop2.load(Ordering::Relaxed) {
                let Ok((due, pkt, to)) = qrx.recv_timeout(Duration::from_millis(100)) else {
                    continue;
                };
                let now = Instant::now();
                if due > now {
                    std::thread::sleep(due - now);
                }
                let _ = out.send_to(&pkt, to);
            }
        });
        let stop = Arc::clone(&stop);
        let kbps = Arc::clone(&kbps);
        std::thread::spawn(move || {
            rx.set_read_timeout(Some(Duration::from_millis(100)))
                .unwrap();
            let mut buf = vec![0u8; 2048];
            let mut free = Instant::now();
            while !stop.load(Ordering::Relaxed) {
                let Ok((len, from)) = rx.recv_from(&mut buf) else {
                    continue;
                };
                *me.lock().unwrap() = Some(from);
                let Some(to) = *other.lock().unwrap() else {
                    continue;
                };
                let k = kbps.load(Ordering::Relaxed).max(1);
                let ser = Duration::from_micros(len as u64 * 8 * 1000 / k);
                free = free.max(Instant::now()) + ser;
                let _ = qtx.send((
                    free + Duration::from_millis(one_way_ms),
                    buf[..len].to_vec(),
                    to,
                ));
            }
        });
    }
    (aa, ba, stop)
}

/// The 2026-10-28 log end to end: manual 3000 kbit/s through a ~250 kbit/s
/// tunnel, 250 ms each way. Before: the target stayed at the manual value
/// and the RTT grew to tens of seconds. Now the host backs off (reason
/// "delay backoff"), the RTT stays bounded, and when the tunnel recovers
/// the manual bitrate comes back step by step.
#[test]
fn stalled_tunnel_backs_off_and_recovers() {
    let kbps = Arc::new(std::sync::atomic::AtomicU64::new(50_000));
    let (pa, pb, stop) = bottleneck_proxy(Arc::clone(&kbps), 250);
    let token = key().to_vec();
    let (ec, eh) = (
        Endpoint::bind_at(lo(), None).unwrap(),
        Endpoint::bind_at(lo(), None).unwrap(),
    );
    prime(&ec, pa);
    prime(&eh, pb);
    std::thread::sleep(Duration::from_millis(50));
    let (shc, shh) = (Arc::new(Shared::default()), Arc::new(Shared::default()));
    shh.size_by_rate.store(true, Ordering::Relaxed);
    let mut h = side(
        Role::Host,
        &token,
        "pw-9",
        vec![pb],
        None,
        Some(PathKind::Direct),
        Arc::clone(&shh),
        true,
        eh,
    );
    let mut c = side(
        Role::Controller,
        &token,
        "pw-9",
        vec![pa],
        None,
        Some(PathKind::Direct),
        Arc::clone(&shc),
        true,
        ec,
    );
    c.wait("active", |s| matches!(s, Status::Active { .. }));
    h.wait("host active", |s| matches!(s, Status::Active { .. }));
    c.handle.send(Command::Quality {
        kbps: 3000,
        fps: 30,
        adaptive: false,
        scale: 100,
    });
    std::thread::sleep(Duration::from_secs(3));
    kbps.store(250, Ordering::Relaxed);
    // (target, rtt, reason) as the controller sees them, for `secs`.
    let watch = |c: &mut Side, h: &mut Side, secs: u64| {
        let mut v: Vec<(u32, u32, String)> = Vec::new();
        let end = Instant::now() + Duration::from_secs(secs);
        while let Some(left) = end.checked_duration_since(Instant::now()) {
            while let Ok(s) = h.status.try_recv() {
                assert!(!matches!(s, Status::Ended(_)), "host {s:?}");
            }
            if let Ok(s) = c.status.recv_timeout(left.min(Duration::from_millis(200))) {
                assert!(!matches!(s, Status::Ended(_)), "{s:?}");
                if let Status::Active {
                    target_kbps,
                    rtt_ms,
                    net,
                    ..
                } = &s
                {
                    v.push((*target_kbps, *rtt_ms, net.rate_reason.clone()));
                }
                c.last = s;
            }
        }
        v
    };
    let slow = watch(&mut c, &mut h, 25);
    let low = slow.iter().map(|x| x.0).min().unwrap_or(u32::MAX);
    assert!(low <= 600, "target never backed off: {slow:?}");
    assert!(
        slow.iter().any(|x| x.2.starts_with("delay backoff")),
        "{slow:?}"
    );
    let late_rtt = slow.iter().rev().take(8).map(|x| x.1).max().unwrap_or(0);
    assert!(late_rtt < 8000, "RTT not bounded: {slow:?}");
    // The tunnel recovers: back up towards the manual 3000 kbit/s.
    kbps.store(50_000, Ordering::Relaxed);
    let fast = watch(&mut c, &mut h, 30);
    let back = fast.iter().map(|x| x.0).max().unwrap_or(0);
    assert!(back >= 1000 && back > low * 2, "no recovery: {fast:?}");
    c.handle.send(Command::Close);
    h.wait("host ended", |s| matches!(s, Status::Ended(_)));
    stop.store(true, Ordering::Relaxed);
}

// ------------------------------------------------------------------ audio (M8)

use archdesk_audio::fake::{NoDevices, SynthBackend};
use archdesk_audio::{AudioBackend, Source};

fn opts(be: Arc<dyn AudioBackend>) -> AudioOpts {
    AudioOpts {
        backend: Some(be),
        ..AudioOpts::default()
    }
}

/// Statuses of `side` for `secs`; panics on an end.
fn stay_alive(side: &mut Side, secs: u64) {
    let end = Instant::now() + Duration::from_secs(secs);
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        if let Ok(s) = side.status.recv_timeout(left) {
            assert!(
                !matches!(s, Status::Ended(_)),
                "ended during the outage: {s:?}"
            );
            side.last = s;
        }
    }
}

/// The host loses its network for 40 s (Wi-Fi switch, hotspot drop): both
/// sides show "reconnecting", nobody ends, and when packets flow again the
/// same session continues (no new handshake or password): video, chat and
/// files work.
#[test]
fn session_survives_a_40_s_outage() {
    let mut p = pair(0, files(2));
    let end = Instant::now() + Duration::from_secs(10);
    while p.shc.frames.lock().unwrap().len() < 10 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    p.pause.store(true, Ordering::Relaxed);
    p.c.wait("controller reconnecting", |s| {
        matches!(s, Status::Reconnecting)
    });
    p.h.wait("host reconnecting", |s| matches!(s, Status::Reconnecting));
    std::thread::scope(|sc| {
        let h = &mut p.h;
        sc.spawn(move || stay_alive(h, 37));
        stay_alive(&mut p.c, 37);
    });
    let before = p.shc.frames.lock().unwrap().len();
    p.pause.store(false, Ordering::Relaxed);
    p.c.wait("controller resumed", |s| matches!(s, Status::Active { .. }));
    p.h.wait("host resumed", |s| matches!(s, Status::Active { .. }));
    let end = Instant::now() + Duration::from_secs(10);
    while p.shc.frames.lock().unwrap().len() < before + 10 && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        p.shc.frames.lock().unwrap().len() >= before + 10,
        "video after resume"
    );
    p.c.handle.send(Command::Chat("after resume".into()));
    let end = Instant::now() + Duration::from_secs(5);
    while p.shh.chats.lock().unwrap().is_empty() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        p.shh.chats.lock().unwrap().last().map(String::as_str),
        Some("after resume")
    );
    p.c.handle.send(Command::Files(FilesCmd::Drives));
    wait_event(
        &p.shc,
        "drives after resume",
        10,
        |e| matches!(e, FilesEvent::Listing { path, .. } if path.is_empty()),
    );
}

/// After the grace period without any packet, both sides end.
#[test]
fn grace_expiry_ends_the_session() {
    let mut p = pair_with(0, files(2), 6);
    p.pause.store(true, Ordering::Relaxed);
    let t0 = Instant::now();
    p.c.wait("controller ended", |s| matches!(s, Status::Ended(_)));
    p.h.wait("host ended", |s| matches!(s, Status::Ended(_)));
    let e = t0.elapsed();
    assert!(
        e >= Duration::from_secs(5) && e < Duration::from_secs(14),
        "{e:?}"
    );
    assert!(matches!(&p.c.last, Status::Ended(w) if w.contains("connection lost")));
}

/// P2P pair through a lossy, reordering proxy with audio backends on both sides.
fn audio_pair(loss: u32, ctl: AudioOpts, host: AudioOpts, policy: Arc<AudioPolicy>) -> Pair {
    let (pa, pb, stop, pause) = pausable_proxy(loss);
    let token = key().to_vec();
    let (ec, eh) = (
        Endpoint::bind_at(lo(), None).unwrap(),
        Endpoint::bind_at(lo(), None).unwrap(),
    );
    prime(&ec, pa);
    prime(&eh, pb);
    std::thread::sleep(Duration::from_millis(50));
    let shc = Arc::new(Shared {
        audio: Some(ctl),
        ..Default::default()
    });
    let shh = Arc::new(Shared {
        audio: Some(host),
        audio_policy: Some(policy),
        ..Default::default()
    });
    let mut h = side(
        Role::Host,
        &token,
        "pw-1",
        vec![pb],
        None,
        Some(PathKind::Direct),
        Arc::clone(&shh),
        true,
        eh,
    );
    let mut c = side(
        Role::Controller,
        &token,
        "pw-1",
        vec![pa],
        None,
        Some(PathKind::Direct),
        Arc::clone(&shc),
        true,
        ec,
    );
    c.wait("active", |s| matches!(s, Status::Active { .. }));
    h.wait("host active", |s| matches!(s, Status::Active { .. }));
    Pair {
        c,
        h,
        shc,
        shh,
        stop,
        pause,
    }
}

fn wait_until(what: &str, secs: u64, f: impl Fn() -> bool) {
    let end = Instant::now() + Duration::from_secs(secs);
    while !f() {
        assert!(Instant::now() < end, "timeout waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn last_audio(sh: &Shared) -> AudioStatus {
    sh.audio_status
        .lock()
        .unwrap()
        .last()
        .cloned()
        .unwrap_or_default()
}

#[test]
fn audio_host_sound_to_controller_with_loss() {
    let (hb, cb) = (
        SynthBackend::new(48_000, 2, 440.0),
        SynthBackend::new(48_000, 2, 0.0),
    );
    let policy = Arc::new(AudioPolicy::from_config(true, "ask", "deny"));
    let p = audio_pair(
        5,
        opts(Arc::new(Arc::clone(&cb))),
        opts(Arc::new(Arc::clone(&hb))),
        policy,
    );
    // Host sound is on by default; the controller plays it despite 5% loss + reordering.
    wait_until("host sound on the controller", 10, || {
        cb.c.loud.load(Ordering::Relaxed) > 48_000
    });
    assert_eq!(*hb.c.last_source.lock().unwrap(), Some(Source::Loopback));
    let st = last_audio(&p.shc);
    assert!(
        st.speaker_on && st.speaker_allowed && !st.mic_allowed && !st.mic_on,
        "{st:?}"
    );
    let played = cb.c.played.load(Ordering::Relaxed).max(1);
    let loud = cb.c.loud.load(Ordering::Relaxed);
    assert!(loud * 10 > played * 6, "too many holes: {loud}/{played}");
    // The microphone is refused by host policy ("deny"): never captured, never played.
    p.c.handle.send(Command::Audio(AudioCmd::Mic(true)));
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(cb.c.capture_opens.load(Ordering::Relaxed), 0);
    assert_eq!(hb.c.playing.load(Ordering::Relaxed), 0);
    assert!(!last_audio(&p.shh).mic_on);
    // Speaker off on the toolbar: the host stops capturing, playback ends.
    p.c.handle.send(Command::Audio(AudioCmd::Speaker(false)));
    wait_until("controller playback stopped", 5, || {
        cb.c.playing.load(Ordering::Relaxed) == 0
    });
    wait_until("host reports sound off", 5, || {
        !last_audio(&p.shh).speaker_on
    });
}

#[test]
fn audio_microphone_needs_host_permission_and_toggle() {
    let (hb, cb) = (
        SynthBackend::new(48_000, 2, 0.0),
        SynthBackend::new(44_100, 1, 300.0),
    );
    // Host sound denied, microphone "ask" = off until the host user switches it on.
    let policy = Arc::new(AudioPolicy::from_config(true, "deny", "ask"));
    let p = audio_pair(
        0,
        opts(Arc::new(Arc::clone(&cb))),
        opts(Arc::new(Arc::clone(&hb))),
        Arc::clone(&policy),
    );
    p.c.handle.send(Command::Audio(AudioCmd::Mic(true)));
    std::thread::sleep(Duration::from_millis(700));
    assert_eq!(
        cb.c.capture_opens.load(Ordering::Relaxed),
        0,
        "mic must stay closed"
    );
    assert_eq!(
        hb.c.capture_opens.load(Ordering::Relaxed),
        0,
        "host sound is denied"
    );
    let st = last_audio(&p.shc);
    assert!(
        !st.mic_allowed && !st.speaker_allowed && !st.mic_on,
        "{st:?}"
    );
    // Host tray: allow the microphone for this session.
    assert!(policy.set_mic(true));
    wait_until("controller mic on the host speakers", 10, || {
        hb.c.loud.load(Ordering::Relaxed) > 24_000
    });
    assert_eq!(*cb.c.last_source.lock().unwrap(), Some(Source::Microphone));
    assert!(last_audio(&p.shh).mic_on && last_audio(&p.shc).mic_on);
    // Revoked by the host: playback stops at once, the controller closes its mic.
    policy.set_mic(false);
    wait_until("host playback stopped", 5, || {
        hb.c.playing.load(Ordering::Relaxed) == 0
    });
    wait_until("controller mic off", 5, || !last_audio(&p.shc).mic_on);
}

#[test]
fn audio_device_less_host_and_old_peer() {
    // A host without audio devices: the session works, the controller learns why.
    let cb = SynthBackend::new(48_000, 2, 0.0);
    let policy = Arc::new(AudioPolicy::from_config(true, "allow", "allow"));
    let mut p = audio_pair(
        0,
        opts(Arc::new(Arc::clone(&cb))),
        opts(Arc::new(NoDevices)),
        policy,
    );
    wait_until("no-device note", 10, || {
        last_audio(&p.shc).note == "no audio device"
    });
    p.c.wait(
        "video still flows",
        |s| matches!(s, Status::Active { fps, .. } if *fps > 0),
    );
    drop(p);
    // A peer without audio support (no backend = no capability use): nothing starts.
    let hb = SynthBackend::new(48_000, 2, 440.0);
    let policy = Arc::new(AudioPolicy::from_config(true, "allow", "allow"));
    let p = audio_pair(
        0,
        AudioOpts::default(),
        opts(Arc::new(Arc::clone(&hb))),
        policy,
    );
    std::thread::sleep(Duration::from_millis(800));
    assert_eq!(hb.c.capture_opens.load(Ordering::Relaxed), 0);
    assert!(!last_audio(&p.shh).speaker_on);
}

// ------------------------------------------- unattended (service-style) files

/// Host policy as the unattended service builds it: file operations switch
/// identity through `enter_user` (counted here), home comes from the policy.
fn service_style(
    home: &std::path::Path,
    user: bool,
) -> (HostPolicy, Arc<std::sync::atomic::AtomicUsize>) {
    let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let n2 = Arc::clone(&n);
    let mut p = HostPolicy::new(true, PathPolicy::default());
    p.files.store(2, Ordering::Relaxed);
    p.home = Some(home.to_path_buf());
    p.enter_user = Some(Box::new(move || {
        if !user {
            return Err("no user is logged on".into());
        }
        n2.fetch_add(1, Ordering::Relaxed);
        Ok(Box::new(()) as Box<dyn std::any::Any>)
    }));
    (p, n)
}

/// M6: on a service host, clipboard files are written into the user's temp
/// folder WITH the user's identity (so a planted junction gains nothing),
/// (without a logged-on user `enter_user` fails and nothing is written).
#[test]
fn service_clipboard_files_use_the_user_identity() {
    let home = tmp("svc-clip-u");
    let (pol, entered) = service_style(&home, true);
    pol.clipboard_rich.store(true, Ordering::Relaxed);
    let p = pair(0, pol);
    let src = tmp("svc-clip-src-u");
    std::fs::write(src.join("doc.txt"), b"clip file").unwrap();
    p.c.handle
        .send(Command::Files(FilesCmd::ClipLocal(ClipSnapshot {
            files: vec![src.join("doc.txt")],
            ..Default::default()
        })));
    let before = entered.load(Ordering::Relaxed);
    let got = paste(&p.shh, &p.h.handle, ClipKind::ClipFiles);
    assert!(
        matches!(got, Some(ClipData::Files(ref v)) if !v.is_empty()),
        "{got:?}"
    );
    assert!(
        entered.load(Ordering::Relaxed) > before,
        "file I/O as the user"
    );
}
#[test]
fn service_style_roots_folders_home_and_transfer() {
    let home = tmp("svc-home");
    std::fs::create_dir_all(home.join("Документы ✓")).unwrap();
    std::fs::write(home.join("note.txt"), b"unattended").unwrap();
    let (mut pol, entered) = service_style(&home, true);
    pol.drive_info = Some(Box::new(|_| Some(("Data".into(), 3, 1000, 250))));
    let p = pair(0, pol);
    // Roots: drives (Windows) / "/" elsewhere, with label and usage (1.7).
    p.c.handle.send(Command::Files(FilesCmd::Drives));
    let e = wait_event(
        &p.shc,
        "drives",
        10,
        |e| matches!(e, FilesEvent::Listing { path, .. } if path.is_empty()),
    );
    assert!(
        matches!(e, FilesEvent::Listing { ref entries, ref error, .. } if error.is_empty() && !entries.is_empty()),
        "{e:?}"
    );
    if cfg!(windows)
        && let FilesEvent::Listing { entries, .. } = &e
    {
        assert!(
            entries
                .iter()
                .all(|d| d.label == "Data" && d.size == 1000 && d.free == 250 && d.kind == 3),
            "{entries:?}"
        );
    }
    // Known folders of the user (derived from the policy's home here).
    p.c.handle.send(Command::Files(FilesCmd::Places));
    let e = wait_event(&p.shc, "places", 10, |e| {
        matches!(e, FilesEvent::Places { .. })
    });
    assert!(
        matches!(&e, FilesEvent::Places { entries, error } if error.is_empty()
            && entries.iter().any(|x| x.kind == archdesk_session::xfer::place::HOME
                && x.path == home.display().to_string())),
        "{e:?}"
    );
    // Home is the user's, not the service's.
    p.c.handle.send(Command::Files(FilesCmd::Home));
    wait_event(
        &p.shc,
        "home",
        10,
        |e| matches!(e, FilesEvent::Listing { path, .. } if *path == home.display().to_string()),
    );
    // Folder listing with Unicode names, sizes.
    p.c.handle.send(Command::Files(FilesCmd::List {
        path: home.display().to_string(),
    }));
    let hp = home.display().to_string();
    let e = wait_event(
        &p.shc,
        "listing",
        10,
        |e| matches!(e, FilesEvent::Listing { path, entries, .. } if *path == hp && !entries.is_empty()),
    );
    let FilesEvent::Listing { entries, .. } = e else {
        unreachable!()
    };
    assert!(entries.iter().any(|x| x.dir && x.name == "Документы ✓"));
    assert!(
        entries
            .iter()
            .any(|x| !x.dir && x.name == "note.txt" && x.size == 10)
    );
    // Download + upload end to end.
    let back = tmp("svc-back");
    p.c.handle.send(Command::Files(FilesCmd::Download {
        remote: vec![home.join("note.txt").display().to_string()],
        local_dir: back.clone(),
        conflict: Conflict::Rename as i32,
    }));
    wait_event(&p.shc, "download", 20, done(false));
    assert_eq!(std::fs::read(back.join("note.txt")).unwrap(), b"unattended");
    let up = tmp("svc-up");
    std::fs::write(up.join("up.bin"), bytes(4096, 9)).unwrap();
    p.c.handle.send(Command::Files(FilesCmd::Upload {
        local: vec![up.join("up.bin")],
        remote_dir: home.display().to_string(),
        conflict: Conflict::Rename as i32,
    }));
    wait_event(&p.shc, "upload", 20, done(true));
    assert_eq!(std::fs::read(home.join("up.bin")).unwrap(), bytes(4096, 9));
    assert!(
        entered.load(Ordering::Relaxed) >= 4,
        "operations ran as the user"
    );
}

#[test]
fn service_style_without_user_and_access_denied() {
    let home = tmp("svc-nouser");
    let (pol, _) = service_style(&home, false);
    let p = pair(0, pol);
    p.c.handle.send(Command::Files(FilesCmd::List {
        path: home.display().to_string(),
    }));
    let e = wait_event(&p.shc, "refusal", 10, |e| {
        matches!(e, FilesEvent::Listing { .. })
    });
    assert!(
        matches!(e, FilesEvent::Listing { ref error, .. } if error.contains("no user")),
        "{e:?}"
    );
    drop(p);
    // Attended mode: a folder the account may not read is reported as such.
    let p = pair(0, files(2));
    let svi = "C:\\System Volume Information";
    if cfg!(windows) && std::path::Path::new(svi).exists() {
        p.c.handle
            .send(Command::Files(FilesCmd::List { path: svi.into() }));
        let e = wait_event(&p.shc, "denied", 10, |e| {
            matches!(e, FilesEvent::Listing { .. })
        });
        assert!(
            matches!(e, FilesEvent::Listing { ref error, .. } if error.contains("access denied") || error.is_empty()),
            "{e:?}"
        );
    }
    let miss = home.join("missing").display().to_string();
    p.c.handle
        .send(Command::Files(FilesCmd::List { path: miss.clone() }));
    let e = wait_event(
        &p.shc,
        "missing",
        10,
        |e| matches!(e, FilesEvent::Listing { path, error, .. } if *path == miss && !error.is_empty()),
    );
    assert!(
        matches!(e, FilesEvent::Listing { ref error, .. } if error.contains("not found")),
        "{e:?}"
    );
}

/// `TextInput` (cap `input.text.v1`): the controller learns the host's `input.text.v1`, text
/// in any script reaches the host's injector in order, long text arrives
/// whole (split into control-sized pieces), and a view-only grant drops it
/// like any other input.
#[test]
fn text_input_reaches_the_host_and_respects_view_only() {
    let p = pair(0, files(1));
    let end = Instant::now() + Duration::from_secs(5);
    while p.shc.peer_caps.lock().unwrap().is_empty() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        p.shc
            .peer_caps
            .lock()
            .unwrap()
            .iter()
            .any(|c| c == archdesk_session::CAP_TEXT),
        "host advertises input.text.v1"
    );
    let long = "ж👋".repeat(1500);
    for t in ["Привет, мир", "👋 ok", long.as_str()] {
        p.shc.inputs.lock().unwrap().push(PeerMessage {
            body: Some(Pb::TextInput(peer::TextInput { text: t.into() })),
        });
    }
    let end = Instant::now() + Duration::from_secs(5);
    let want = format!("Привет, мир👋 ok{long}");
    while p.shh.texts.lock().unwrap().concat().len() < want.len() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(20));
    }
    let got = p.shh.texts.lock().unwrap().clone();
    assert_eq!(got[0], "Привет, мир");
    assert_eq!(got[1], "👋 ok");
    assert!(got.len() > 3, "long text split: {}", got.len());
    assert!(got.iter().all(|t| t.len() <= archdesk_session::TEXT_CHUNK));
    assert_eq!(got.concat(), want);
    drop(p);

    // View only: text never reaches the injector.
    let shh = Arc::new(Shared::default());
    shh.consent_view_only.store(true, Ordering::Relaxed);
    let shc = Arc::new(Shared::default());
    let (pa, pb, stop) = lossy_proxy(0);
    let token = key().to_vec();
    let (ec, eh) = (
        Endpoint::bind_at(lo(), None).unwrap(),
        Endpoint::bind_at(lo(), None).unwrap(),
    );
    prime(&ec, pa);
    prime(&eh, pb);
    std::thread::sleep(Duration::from_millis(50));
    let mut h = side(
        Role::Host,
        &token,
        "pw-123456",
        vec![pb],
        None,
        None,
        Arc::clone(&shh),
        true,
        eh,
    );
    let mut c = side(
        Role::Controller,
        &token,
        "pw-123456",
        vec![pa],
        None,
        None,
        Arc::clone(&shc),
        true,
        ec,
    );
    c.wait("active", |s| matches!(s, Status::Active { .. }));
    shc.inputs.lock().unwrap().push(PeerMessage {
        body: Some(Pb::TextInput(peer::TextInput { text: "x".into() })),
    });
    std::thread::sleep(Duration::from_millis(800));
    assert!(
        shh.texts.lock().unwrap().is_empty(),
        "text reached the host"
    );
    c.handle.send(Command::Close);
    h.wait("host end", |s| matches!(s, Status::Ended(_)));
    stop.store(true, Ordering::Relaxed);
}

/// 2 % packet loss: lost fragments are sent again (`video.nack.v1`), so
/// nearly every frame is shown and no new keyframe is needed.
#[test]
fn lost_video_fragments_are_repaired() {
    let (pa, pb, stop) = lossy_proxy(2);
    let token = key().to_vec();
    let (ec, eh) = (
        Endpoint::bind_at(lo(), None).unwrap(),
        Endpoint::bind_at(lo(), None).unwrap(),
    );
    prime(&ec, pa);
    prime(&eh, pb);
    std::thread::sleep(Duration::from_millis(50));
    let (shc, shh) = (Arc::new(Shared::default()), Arc::new(Shared::default()));
    shh.size_by_rate.store(true, Ordering::Relaxed);
    let direct = Some(PathKind::Direct);
    #[rustfmt::skip]
    let mut h = side(Role::Host, &token, "pw-5", vec![pb], None, direct, Arc::clone(&shh), true, eh);
    #[rustfmt::skip]
    let mut c = side(Role::Controller, &token, "pw-5", vec![pa], None, direct, Arc::clone(&shc), true, ec);
    c.wait("active", |s| matches!(s, Status::Active { .. }));
    h.wait("host active", |s| matches!(s, Status::Active { .. }));
    std::thread::sleep(Duration::from_secs(6));
    let ids: Vec<u32> = shc.frames.lock().unwrap().iter().map(|f| f.id).collect();
    let (first, last) = (ids[0], ids[ids.len() - 1]);
    let share = ids.len() as f64 / f64::from(last - first + 1);
    let keys = shh.keyreq.load(Ordering::Relaxed);
    let kbps = shh.bitrate.load(Ordering::Relaxed);
    println!(
        "shown {:.1} % of {} frames, {keys} keyframe requests, {kbps} kbit/s",
        share * 100.0,
        last - first + 1
    );
    assert!(ids.len() >= 60, "{} frames", ids.len());
    assert!(share >= 0.97, "shown {share}");
    // One at the start of the capture.
    assert!(keys <= 3, "{keys} keyframe requests");
    c.handle.send(Command::Close);
    h.wait("host ended", |s| matches!(s, Status::Ended(_)));
    stop.store(true, Ordering::Relaxed);
}

/// The viewer thread stands still for a while (the user moves the window, a
/// list is open): the frames of that time are dropped, not queued, and the
/// picture goes on with a keyframe.
#[test]
fn a_stuck_viewer_skips_ahead_with_a_keyframe() {
    let token = key().to_vec();
    let (ec, eh) = (
        Endpoint::bind_at(lo(), None).unwrap(),
        Endpoint::bind_at(lo(), None).unwrap(),
    );
    let (ac, ah) = (ec.sock.local_addr().unwrap(), eh.sock.local_addr().unwrap());
    let (shc, shh) = (Arc::new(Shared::default()), Arc::new(Shared::default()));
    let direct = Some(PathKind::Direct);
    #[rustfmt::skip]
    let mut h = side(Role::Host, &token, "pw-6", vec![ac], None, direct, Arc::clone(&shh), true, eh);
    #[rustfmt::skip]
    let mut c = side(Role::Controller, &token, "pw-6", vec![ah], None, direct, Arc::clone(&shc), true, ec);
    c.wait("active", |s| matches!(s, Status::Active { .. }));
    h.wait("host active", |s| matches!(s, Status::Active { .. }));
    std::thread::sleep(Duration::from_secs(1));
    let before = {
        // The fake viewer waits for this lock in `frame`.
        let held = shc.frames.lock().unwrap();
        std::thread::sleep(Duration::from_secs(5));
        held.last().map(|f| f.id).unwrap()
    };
    std::thread::sleep(Duration::from_secs(2));
    let frames = shc.frames.lock().unwrap().clone();
    let at = frames
        .windows(2)
        .position(|w| w[1].id > w[0].id + 1 && w[0].id >= before)
        .expect("frames were skipped");
    println!(
        "{} queued frames shown, then from {} to {}",
        frames[at].id - before,
        frames[at].id,
        frames[at + 1].id
    );
    assert!(frames[at + 1].key, "goes on with a keyframe");
    assert!(frames[at].id - before <= 64, "the queue is bounded");
    c.handle.send(Command::Close);
    h.wait("host ended", |s| matches!(s, Status::Ended(_)));
}
