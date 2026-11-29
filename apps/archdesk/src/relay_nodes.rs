//! Relay nodes (protocol 1.9): the list from the server's `Welcome`, RTT
//! and load measurements with the UDP load probe (a few samples per node,
//! all nodes in parallel, ~1 s), cached and refreshed in the background
//! while the app is online (reported to the server as `NodeReport`, so a
//! connect can choose with both sides' numbers), the `[network] relay_node`
//! preference, and the "relay node died" re-allocation requests of running
//! sessions.

use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use archdesk_proto::nodes::{Load, median};
use archdesk_proto::relay as rw;
use archdesk_proto::signaling::{NodeRtt, RelayNode};

/// Measurements younger than this are reused.
pub const FRESH: Duration = Duration::from_secs(90);
/// Background refresh interval while online.
pub const REFRESH: Duration = Duration::from_secs(120);
const SAMPLES: usize = 3;
const WAIT: Duration = Duration::from_millis(900);

#[derive(Default)]
struct St {
    server: String,
    nodes: Vec<RelayNode>,
    rtts: Vec<NodeRtt>,
    at: Option<Instant>,
    /// `[network] relay_node`: 0 = auto, else a node id (+1 so 0 can be pinned).
    pinned: Option<u32>,
    realloc: Vec<(Vec<u8>, u32)>,
    wake: Option<Box<dyn Fn() + Send>>,
}

static ST: Mutex<Option<St>> = Mutex::new(None);

fn with<R>(f: impl FnOnce(&mut St) -> R) -> R {
    let mut g = ST.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(St::default))
}

/// The list from `Welcome` (an empty list = single-server setup).
pub fn set_nodes(server: &str, nodes: Vec<RelayNode>) {
    with(|s| {
        if s.nodes != nodes {
            s.rtts.clear();
            s.at = None;
        }
        s.server = server.to_owned();
        s.nodes = nodes;
    });
}

pub fn nodes() -> Vec<RelayNode> {
    with(|s| s.nodes.clone())
}

/// The latest measurements (may be empty / stale).
pub fn last() -> Vec<NodeRtt> {
    with(|s| s.rtts.clone())
}

/// `[network] relay_node`: "auto" / "" or a node id.
pub fn set_preference(v: &str) {
    let p = v.trim().parse::<u32>().ok();
    with(|s| s.pinned = p);
}

fn resolve(addr: &str, server: &str) -> Option<SocketAddr> {
    if addr.trim().is_empty() {
        // The signaling host's own relay (port 8953).
        let host = archdesk_session::net::relay_udp_addr("", server)?;
        return Some(host);
    }
    addr.to_socket_addrs().ok()?.next()
}

/// Probes every node `SAMPLES` times (in parallel); unreachable nodes are
/// reported as such. At most ~1 s.
pub fn measure(nodes: &[RelayNode], server: &str) -> Vec<NodeRtt> {
    std::thread::scope(|sc| {
        let hs: Vec<_> = nodes
            .iter()
            .map(|n| sc.spawn(move || measure_one(n, server)))
            .collect();
        hs.into_iter().filter_map(|h| h.join().ok()).collect()
    })
}

fn measure_one(n: &RelayNode, server: &str) -> NodeRtt {
    let dead = NodeRtt {
        node_id: n.id,
        unreachable: true,
        ..Default::default()
    };
    let Some(to) = resolve(&n.udp_addr, server) else {
        return dead;
    };
    let bind = if to.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" };
    let Ok(s) = UdpSocket::bind(bind) else {
        return dead;
    };
    let _ = s.set_read_timeout(Some(Duration::from_millis(50)));
    let t0 = Instant::now();
    let mut sent: Vec<(u64, Instant)> = Vec::new();
    let mut rtts = Vec::new();
    let mut load = Load::default();
    let mut buf = [0u8; 128];
    while t0.elapsed() < WAIT && rtts.len() < SAMPLES {
        if sent.len() < SAMPLES
            && sent
                .last()
                .is_none_or(|x| x.1.elapsed() >= Duration::from_millis(40))
        {
            let nonce = u64::from_le_bytes(archdesk_session::net::rand8());
            if s.send_to(&rw::probe_load(nonce), to).is_ok() {
                sent.push((nonce, Instant::now()));
            }
        }
        if let Ok((len, from)) = s.recv_from(&mut buf)
            && from == to
            && let Some((nonce, _, _)) = rw::parse_probe_reply(&buf[..len])
            && let Some(at) = sent.iter().find(|x| x.0 == nonce).map(|x| x.1)
        {
            rtts.push(at.elapsed().as_millis() as u32);
            if let Some(l) = rw::parse_probe_load(&buf[..len]) {
                load = l;
            }
        }
    }
    match median(&mut rtts) {
        Some(rtt) => NodeRtt {
            node_id: n.id,
            rtt_ms: rtt.max(1),
            load_score: u32::from(load.score),
            full: load.full,
            unreachable: false,
        },
        None => dead,
    }
}

/// Fresh measurements (cached, or measured now); empty without nodes.
/// With a pinned node, the others are reported unusable so the server
/// picks the pinned one while it is healthy.
pub fn for_connect() -> Vec<NodeRtt> {
    let (nodes, server, cached, pinned) = with(|s| {
        let fresh = s.at.is_some_and(|t| t.elapsed() < FRESH);
        (
            s.nodes.clone(),
            s.server.clone(),
            fresh.then(|| s.rtts.clone()),
            s.pinned,
        )
    });
    if nodes.is_empty() {
        return Vec::new();
    }
    let mut v = match cached {
        Some(v) => v,
        None => {
            let v = measure(&nodes, &server);
            with(|s| {
                s.rtts.clone_from(&v);
                s.at = Some(Instant::now());
            });
            v
        }
    };
    if let Some(p) = pinned
        && v.iter().any(|r| r.node_id == p && !r.unreachable)
    {
        for r in &mut v {
            if r.node_id != p {
                r.unreachable = true;
            }
        }
    }
    v
}

/// Re-measures when due (background thread after login); returns the new
/// values, or `None` when nothing was due.
pub fn refresh() -> Option<Vec<NodeRtt>> {
    let (nodes, server) = with(|s| {
        let due = s.at.is_none_or(|t| t.elapsed() >= REFRESH);
        (due.then(|| s.nodes.clone()), s.server.clone())
    });
    let nodes = nodes.filter(|n| !n.is_empty())?;
    let v = measure(&nodes, &server);
    with(|s| {
        s.rtts.clone_from(&v);
        s.at = Some(Instant::now());
    });
    Some(v)
}

/// `--nodes` / Settings: one line per node with RTT and load.
pub fn table() -> String {
    let (nodes, rtts) = with(|s| (s.nodes.clone(), s.rtts.clone()));
    if nodes.is_empty() {
        return "single server (no relay nodes announced)\n".into();
    }
    let mut out = format!(
        "{:<4} {:<8} {:<8} {:<24} {:>8} {:>5}\n",
        "id", "name", "region", "udp", "rtt", "load"
    );
    for n in &nodes {
        let r = rtts.iter().find(|r| r.node_id == n.id);
        let rtt = match r {
            Some(r) if r.unreachable => "down".to_owned(),
            Some(r) => format!("{} ms", r.rtt_ms),
            None => "-".into(),
        };
        let load = r.map_or("-".into(), |r| {
            if r.full {
                "full".into()
            } else {
                format!("{}%", r.load_score)
            }
        });
        out.push_str(&format!(
            "{:<4} {:<8} {:<8} {:<24} {:>8} {:>5}\n",
            n.id,
            n.name,
            n.region,
            if n.udp_addr.is_empty() {
                "(server)"
            } else {
                &n.udp_addr
            },
            rtt,
            load
        ));
    }
    out
}

/// A session's relay node died: queued for the signaling loop.
pub fn request_realloc(session_token: Vec<u8>, node_id: u32) {
    with(|s| {
        if !s.realloc.iter().any(|r| r.0 == session_token) {
            s.realloc.push((session_token, node_id));
        }
        if let Some(w) = &s.wake {
            w();
        }
    });
}

pub fn take_reallocs() -> Vec<(Vec<u8>, u32)> {
    with(|s| std::mem::take(&mut s.realloc))
}

/// Wakes the signaling loop when a re-allocation is queued.
pub fn set_wake(f: Box<dyn Fn() + Send>) {
    with(|s| s.wake = Some(f));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real UDP: a local "node" answering load probes; another address
    /// nobody answers. Median RTT, load and "unreachable" come out right.
    #[test]
    fn measures_rtt_load_and_unreachable() {
        let srv = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = srv.local_addr().unwrap();
        let t = std::thread::spawn(move || {
            let mut b = [0u8; 64];
            for _ in 0..SAMPLES {
                let Ok((n, from)) = srv.recv_from(&mut b) else {
                    break;
                };
                let (nonce, flags) = rw::parse_probe(&b[..n]).unwrap();
                assert_ne!(flags & archdesk_proto::nodes::PROBE_LOAD, 0);
                let mut r = rw::probe_reply(nonce, from, addr.port());
                r.extend_from_slice(&Load::compute(9, 10, 1.0, 50).encode());
                assert!(r.len() <= n, "no amplification");
                srv.send_to(&r, from).unwrap();
            }
        });
        let dead = UdpSocket::bind("127.0.0.1:0").unwrap();
        let nodes = vec![
            RelayNode {
                id: 1,
                name: "A".into(),
                udp_addr: addr.to_string(),
                ..Default::default()
            },
            RelayNode {
                id: 2,
                name: "B".into(),
                udp_addr: dead.local_addr().unwrap().to_string(),
                ..Default::default()
            },
        ];
        let t0 = Instant::now();
        let v = measure(&nodes, "");
        assert!(t0.elapsed() < Duration::from_millis(1500));
        let a = v.iter().find(|r| r.node_id == 1).unwrap();
        assert!(
            !a.unreachable && a.rtt_ms < 200 && a.load_score == 90,
            "{a:?}"
        );
        assert!(v.iter().find(|r| r.node_id == 2).unwrap().unreachable);
        t.join().unwrap();
        // Pinning: the others are reported unusable.
        set_nodes("", nodes);
        with(|s| {
            s.rtts.clone_from(&v);
            s.at = Some(Instant::now());
        });
        set_preference("1");
        let p = for_connect();
        assert!(p.iter().all(|r| r.node_id == 1 || r.unreachable));
        set_preference("auto");
        assert!(table().contains("down"));
        request_realloc(vec![1, 2], 1);
        request_realloc(vec![1, 2], 1);
        assert_eq!(take_reallocs().len(), 1);
    }
}
