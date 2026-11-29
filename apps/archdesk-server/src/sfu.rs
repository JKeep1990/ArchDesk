//! SFU-lite call forwarding (1.11) on a relay node: each participant binds
//! with a call ticket from the primary, then every media packet it sends is
//! copied to the other members of its call. Payloads stay opaque (E2E
//! sealed by the participants); the node only reads the clear routing
//! header, checks that it matches the sender's bound address, and enforces
//! a per-sender bitrate cap and the node's call limit. State is tiny: a few
//! hundred bytes per member, dropped after 30 s without packets.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use archdesk_proto::calls::{self as wire, CallBind, CallTicket, MediaHeader};

use crate::ratelimit::{Bucket, Rate};

/// A member without packets (media or keepalive) for this long is dropped.
pub const MEMBER_IDLE: Duration = Duration::from_secs(30);

struct Member {
    addr: SocketAddr,
    device: u32,
    key_id: u8,
    rate: Rate,
    bucket: Bucket,
    ctr: u64,
    last: Instant,
}

#[derive(Default)]
struct State {
    calls: HashMap<u32, [Option<Member>; wire::MAX_MEMBERS]>,
    by_addr: HashMap<SocketAddr, (u32, u8)>,
    /// 1.15: (handle, sender) hard-muted by the host: audio dropped here,
    /// also after a re-bind with a fresh ticket.
    hard: std::collections::HashSet<(u32, u8)>,
    /// Unauthenticated bind attempts per source IP: (count, window start).
    binds: HashMap<std::net::IpAddr, (u32, Instant)>,
}

/// Bind attempts (ticket / auth) per source IP per window; more are dropped
/// before any ticket check (no CPU for floods, no state for unbound tickets).
const BINDS_PER_WINDOW: u32 = 20;
const BIND_WINDOW: Duration = Duration::from_secs(10);
/// At most this many sources are tracked (memory cap).
const MAX_BIND_SOURCES: usize = 4096;

/// What to do with a call datagram.
#[derive(Debug, PartialEq, Eq)]
pub enum Out {
    Reply(Vec<u8>),
    Fanout(Vec<SocketAddr>),
    Drop,
}

pub struct Sfu {
    max_calls: usize,
    st: Mutex<State>,
    /// Key of the primary's own node (tickets sealed by its hub).
    own_secret: [u8; 32],
    pub forwarded: AtomicU64,
    pub dropped: AtomicU64,
    pub bytes: AtomicU64,
    pub binds_refused: AtomicU64,
}

fn kbps_rate(kbps: u32) -> Rate {
    let bps = f64::from(kbps.max(16)) * 125.0;
    // One second of burst (a video keyframe must fit).
    Rate {
        per_sec: bps,
        burst: bps,
    }
}

fn slot(sender: u8) -> Option<usize> {
    (1..=wire::MAX_MEMBERS as u8)
        .contains(&sender)
        .then(|| usize::from(sender - 1))
}

impl Sfu {
    pub fn new(max_calls: usize) -> Sfu {
        let mut s = [0u8; 32];
        getrandom::fill(&mut s).expect("OS RNG unavailable");
        Sfu {
            max_calls,
            st: Mutex::new(State::default()),
            own_secret: s,
            forwarded: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            binds_refused: AtomicU64::new(0),
        }
    }

    fn st(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Ticket keys this node accepts: a relay-only node's configured keys,
    /// or (the primary's own relay) its per-process key 0.
    fn keys(&self, node_keys: &[(u8, Vec<u8>)]) -> Vec<(u8, Vec<u8>)> {
        if node_keys.is_empty() {
            vec![(0, self.own_secret.to_vec())]
        } else {
            node_keys.to_vec()
        }
    }

    /// The hub's ticket + bind key for its own node.
    pub fn seal_own(&self, mut t: CallTicket) -> (Vec<u8>, [u8; 16]) {
        t.key_id = 0;
        (
            t.seal(&self.own_secret),
            wire::bind_key(&self.own_secret, t.handle, t.sender),
        )
    }

    /// (members, calls) for the load report.
    pub fn counts(&self) -> (usize, usize) {
        let st = self.st();
        let members = st.calls.values().flatten().flatten().count();
        (members, st.calls.len())
    }

    /// 1.15 hard mute by the host: this member's audio is no longer forwarded
    /// (the node cannot read it; it drops it by the header's kind).
    pub fn set_hard_muted(&self, handle: u32, sender: u8, on: bool) {
        let mut st = self.st();
        if on {
            st.hard.insert((handle, sender));
        } else {
            st.hard.remove(&(handle, sender));
        }
    }

    /// Removes a participant (the primary's own node; remote nodes time out).
    pub fn remove(&self, handle: u32, sender: u8) {
        let mut st = self.st();
        let Some(i) = slot(sender) else { return };
        let addr = st
            .calls
            .get_mut(&handle)
            .and_then(|c| c[i].take())
            .map(|m| m.addr);
        if let Some(a) = addr {
            st.by_addr.remove(&a);
        }
        if st
            .calls
            .get(&handle)
            .is_some_and(|c| c.iter().all(Option::is_none))
        {
            st.calls.remove(&handle);
        }
    }

    fn place(&self, st: &mut State, handle: u32, sender: u8, m: Member) {
        let Some(i) = slot(sender) else { return };
        let addr = m.addr;
        if let Some(prev) = st.by_addr.insert(addr, (handle, sender))
            && prev != (handle, sender)
            && let Some(c) = st.calls.get_mut(&prev.0)
            && let Some(j) = slot(prev.1)
        {
            c[j] = None; // that address now belongs to another member
        }
        let call = st.calls.entry(handle).or_default();
        if let Some(old) = call[i].replace(m)
            && old.addr != addr
        {
            st.by_addr.remove(&old.addr);
        }
    }

    fn bind_ticket(
        &self,
        p: &[u8],
        from: SocketAddr,
        now: Instant,
        node_id: u16,
        node_keys: &[(u8, Vec<u8>)],
        unix: u64,
    ) -> Out {
        let keys = self.keys(node_keys);
        let Some(t) = CallTicket::verify(&p[1..], node_id, &keys, unix) else {
            self.binds_refused.fetch_add(1, Ordering::Relaxed);
            return Out::Drop;
        };
        let mut st = self.st();
        if !st.calls.contains_key(&t.handle) && st.calls.len() >= self.max_calls {
            return Out::Reply(wire::bind_reply(t.handle, t.sender, CallBind::Full));
        }
        let rate = kbps_rate(t.max_kbps);
        self.place(
            &mut st,
            t.handle,
            t.sender,
            Member {
                addr: from,
                device: t.device_id,
                key_id: t.key_id,
                rate,
                bucket: Bucket::new(rate, now),
                ctr: 0,
                last: now,
            },
        );
        Out::Reply(wire::bind_reply(t.handle, t.sender, CallBind::Ok))
    }

    fn bind_auth(
        &self,
        p: &[u8],
        from: SocketAddr,
        now: Instant,
        node_keys: &[(u8, Vec<u8>)],
    ) -> Out {
        let keys = self.keys(node_keys);
        let mut st = self.st();
        let key_of = |h: u32, s: u8| {
            let m = st.calls.get(&h)?.get(slot(s)?)?.as_ref()?;
            let secret = keys.iter().find(|(k, _)| *k == m.key_id).map(|(_, s)| s)?;
            Some(wire::bind_key(secret, h, s))
        };
        let Some((handle, sender, ctr)) = wire::verify_bind_auth(p, key_of) else {
            self.binds_refused.fetch_add(1, Ordering::Relaxed);
            return Out::Drop;
        };
        let Some(i) = slot(sender) else {
            return Out::Drop;
        };
        let Some(m) = st.calls.get_mut(&handle).and_then(|c| c[i].take()) else {
            return Out::Drop;
        };
        if ctr <= m.ctr {
            // Replayed (possibly from a spoofed address): unchanged.
            if let Some(c) = st.calls.get_mut(&handle) {
                c[i] = Some(m);
            }
            self.binds_refused.fetch_add(1, Ordering::Relaxed);
            return Out::Drop;
        }
        let old = m.addr;
        st.by_addr.remove(&old);
        self.place(
            &mut st,
            handle,
            sender,
            Member {
                addr: from,
                ctr,
                last: now,
                ..m
            },
        );
        Out::Reply(wire::bind_reply(handle, sender, CallBind::Ok))
    }

    fn forward(&self, p: &[u8], from: SocketAddr, now: Instant) -> Out {
        let Some(h) = MediaHeader::parse(p) else {
            return Out::Drop;
        };
        let mut st = self.st();
        // The header must name the member bound at this address (no
        // spoofed sender ids / calls).
        if st.by_addr.get(&from) != Some(&(h.handle, h.sender)) || p.len() > wire::MAX_PACKET {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return Out::Drop;
        }
        let muted = st.hard.contains(&(h.handle, h.sender));
        let Some(call) = st.calls.get_mut(&h.handle) else {
            return Out::Drop;
        };
        let Some(i) = slot(h.sender) else {
            return Out::Drop;
        };
        let Some(me) = call[i].as_mut() else {
            return Out::Drop;
        };
        me.last = now;
        let rate = me.rate;
        if h.kind != wire::KIND_PING && !me.bucket.take_n(rate, now, p.len() as f64) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return Out::Drop;
        }
        if muted && (h.kind == wire::KIND_AUDIO || h.kind == wire::KIND_SHARE_AUDIO) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return Out::Drop;
        }
        if h.kind == wire::KIND_PING {
            // Keepalive: answered to the sender (NAT), not forwarded.
            return Out::Reply(p[..wire::HEADER_LEN].to_vec());
        }
        let dests: Vec<SocketAddr> = call
            .iter()
            .enumerate()
            .filter(|(j, _)| *j != i)
            .filter_map(|(_, m)| m.as_ref().map(|m| m.addr))
            .collect();
        self.forwarded
            .fetch_add(dests.len() as u64, Ordering::Relaxed);
        self.bytes
            .fetch_add((p.len() * dests.len()) as u64, Ordering::Relaxed);
        Out::Fanout(dests)
    }

    /// Per-source limit of unauthenticated bind packets.
    fn bind_allowed(&self, from: SocketAddr, now: Instant) -> bool {
        let mut st = self.st();
        if st.binds.len() >= MAX_BIND_SOURCES && !st.binds.contains_key(&from.ip()) {
            st.binds
                .retain(|_, (_, t)| now.saturating_duration_since(*t) < BIND_WINDOW);
            if st.binds.len() >= MAX_BIND_SOURCES {
                // Audit A9: a spoofed-source flood fills the table; failing
                // closed would drop every real bind. Untracked sources are
                // still checked (one HMAC), so the flood only costs CPU.
                return true;
            }
        }
        let e = st.binds.entry(from.ip()).or_insert((0, now));
        if now.saturating_duration_since(e.1) >= BIND_WINDOW {
            *e = (0, now);
        }
        e.0 += 1;
        e.0 <= BINDS_PER_WINDOW
    }

    /// Handles a call datagram (`p[0]` is a call type).
    pub fn on_udp(
        &self,
        p: &[u8],
        from: SocketAddr,
        now: Instant,
        node_id: u16,
        node_keys: &[(u8, Vec<u8>)],
    ) -> Out {
        let unix = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let first = p.first().copied();
        if matches!(first, Some(wire::CALL_BIND_TICKET | wire::CALL_BIND_AUTH))
            && !self.bind_allowed(from, now)
        {
            self.binds_refused.fetch_add(1, Ordering::Relaxed);
            return Out::Drop;
        }
        match first {
            Some(wire::CALL_BIND_TICKET) if p.len() == 1 + wire::TICKET_LEN => {
                self.bind_ticket(p, from, now, node_id, node_keys, unix)
            }
            Some(wire::CALL_BIND_AUTH) => self.bind_auth(p, from, now, node_keys),
            Some(wire::CALL_MEDIA) => self.forward(p, from, now),
            _ => Out::Drop,
        }
    }

    /// Drops idle members and empty calls.
    pub fn sweep(&self, now: Instant) {
        let mut st = self.st();
        let State {
            calls,
            by_addr,
            binds,
            hard,
        } = &mut *st;
        binds.retain(|_, (_, t)| now.saturating_duration_since(*t) < BIND_WINDOW);
        for c in calls.values_mut() {
            for m in c.iter_mut() {
                if m.as_ref()
                    .is_some_and(|m| now.saturating_duration_since(m.last) >= MEMBER_IDLE)
                {
                    *m = None;
                }
            }
        }
        calls.retain(|_, c| c.iter().any(Option::is_some));
        hard.retain(|(h, _)| calls.contains_key(h));
        by_addr.retain(|_, (h, s)| {
            calls
                .get(h)
                .and_then(|c| slot(*s).and_then(|i| c[i].as_ref()))
                .is_some()
        });
    }

    /// Device bound as `sender` in call `handle` (tests, metrics).
    pub fn device_of(&self, handle: u32, sender: u8) -> Option<u32> {
        let st = self.st();
        st.calls
            .get(&handle)?
            .get(slot(sender)?)?
            .as_ref()
            .map(|m| m.device)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(n: u16) -> SocketAddr {
        SocketAddr::from(([10, 0, 0, 1], 4000 + n))
    }

    fn ticket(sfu: &Sfu, handle: u32, sender: u8, kbps: u32) -> (Vec<u8>, [u8; 16]) {
        sfu.seal_own(CallTicket {
            node_id: 0,
            key_id: 0,
            expiry_s: u32::MAX,
            device_id: 100 + u32::from(sender),
            handle,
            sender,
            max_kbps: kbps,
        })
    }

    /// 1.15 hard mute at the node: audio (and shared app audio) of that
    /// sender is dropped, video still flows; lifted again.
    #[test]
    fn hard_muted_audio_is_not_forwarded() {
        let sfu = Sfu::new(10);
        let now = Instant::now();
        for s in [1u8, 2] {
            let (t, _) = ticket(&sfu, 9, s, 2000);
            assert!(matches!(
                sfu.on_udp(&wire::bind_ticket(&t), addr(u16::from(s)), now, 0, &[]),
                Out::Reply(_)
            ));
        }
        let audio = media(9, 1, wire::KIND_AUDIO, 100);
        assert!(matches!(
            sfu.on_udp(&audio, addr(1), now, 0, &[]),
            Out::Fanout(_)
        ));
        sfu.set_hard_muted(9, 1, true);
        assert_eq!(sfu.on_udp(&audio, addr(1), now, 0, &[]), Out::Drop);
        let share = media(9, 1, wire::KIND_SHARE_AUDIO, 100);
        assert_eq!(sfu.on_udp(&share, addr(1), now, 0, &[]), Out::Drop);
        let video = media(9, 1, wire::KIND_VIDEO, 100);
        assert!(matches!(
            sfu.on_udp(&video, addr(1), now, 0, &[]),
            Out::Fanout(_)
        ));
        sfu.set_hard_muted(9, 1, false);
        assert!(matches!(
            sfu.on_udp(&audio, addr(1), now, 0, &[]),
            Out::Fanout(_)
        ));
    }

    /// Unauthenticated bind floods from one source are cut before any ticket
    /// check; the window resets; other sources are unaffected.
    #[test]
    fn bind_attempts_are_limited_per_source() {
        let sfu = Sfu::new(10);
        let now = Instant::now();
        let junk = wire::bind_ticket(&[0u8; wire::TICKET_LEN]);
        for _ in 0..BINDS_PER_WINDOW {
            assert_eq!(sfu.on_udp(&junk, addr(1), now, 0, &[]), Out::Drop);
        }
        let refused = sfu.binds_refused.load(Ordering::Relaxed);
        assert!(!sfu.bind_allowed(addr(2), now), "same IP, over the limit");
        let other = SocketAddr::from(([10, 0, 0, 9], 4000));
        let (t, _) = ticket(&sfu, 7, 1, 500);
        assert!(matches!(
            sfu.on_udp(&wire::bind_ticket(&t), other, now, 0, &[]),
            Out::Reply(_)
        ));
        assert!(sfu.bind_allowed(addr(1), now + BIND_WINDOW), "window over");
        assert!(refused >= u64::from(BINDS_PER_WINDOW));
    }

    /// Audit A9: junk binds from more spoofed sources than the table holds do
    /// not lock out a real member (its valid ticket still binds).
    #[test]
    fn bind_limiter_fails_open_under_spoofed_flood() {
        let sfu = Sfu::new(10);
        let now = Instant::now();
        let junk = wire::bind_ticket(&[0u8; wire::TICKET_LEN]);
        for i in 0..(MAX_BIND_SOURCES as u32 + 100) {
            let from = SocketAddr::new(std::net::Ipv4Addr::from(0x0b00_0000 + i).into(), 1);
            assert_eq!(sfu.on_udp(&junk, from, now, 0, &[]), Out::Drop);
        }
        let real = SocketAddr::from(([192, 0, 2, 50], 4000));
        let (t, _) = ticket(&sfu, 3, 1, 500);
        assert_eq!(
            sfu.on_udp(&wire::bind_ticket(&t), real, now, 0, &[]),
            Out::Reply(wire::bind_reply(3, 1, CallBind::Ok))
        );
        assert!(sfu.st().binds.len() <= MAX_BIND_SOURCES);
    }

    fn media(handle: u32, sender: u8, kind: u8, len: usize) -> Vec<u8> {
        let mut p = MediaHeader {
            sender,
            handle,
            kind,
            ..Default::default()
        }
        .encode()
        .to_vec();
        p.resize(len.max(wire::HEADER_LEN), 0xab);
        p
    }

    #[test]
    fn fans_out_to_the_other_members_only() {
        let sfu = Sfu::new(10);
        let now = Instant::now();
        for s in 1..=4u8 {
            let (t, _) = ticket(&sfu, 7, s, 2000);
            let r = sfu.on_udp(&wire::bind_ticket(&t), addr(u16::from(s)), now, 0, &[]);
            assert_eq!(r, Out::Reply(wire::bind_reply(7, s, CallBind::Ok)));
        }
        // Another call on the same node stays separate.
        let (t, _) = ticket(&sfu, 8, 1, 2000);
        sfu.on_udp(&wire::bind_ticket(&t), addr(9), now, 0, &[]);
        let Out::Fanout(mut d) =
            sfu.on_udp(&media(7, 2, wire::KIND_AUDIO, 100), addr(2), now, 0, &[])
        else {
            panic!()
        };
        d.sort();
        assert_eq!(d, vec![addr(1), addr(3), addr(4)]);
        // Spoofed sender id / call from a bound address: dropped.
        assert_eq!(
            sfu.on_udp(&media(7, 3, 0, 100), addr(2), now, 0, &[]),
            Out::Drop
        );
        assert_eq!(
            sfu.on_udp(&media(8, 1, 0, 100), addr(2), now, 0, &[]),
            Out::Drop
        );
        // Unbound address: dropped.
        assert_eq!(
            sfu.on_udp(&media(7, 2, 0, 100), addr(50), now, 0, &[]),
            Out::Drop
        );
        // Keepalives are answered, not forwarded.
        let ping = media(7, 1, wire::KIND_PING, wire::HEADER_LEN);
        assert!(matches!(
            sfu.on_udp(&ping, addr(1), now, 0, &[]),
            Out::Reply(_)
        ));
        assert_eq!(sfu.counts(), (5, 2));
        sfu.remove(7, 4);
        let Out::Fanout(d) = sfu.on_udp(&media(7, 1, 0, 100), addr(1), now, 0, &[]) else {
            panic!()
        };
        assert_eq!(d.len(), 2);
    }

    #[test]
    fn limits_rebinds_and_idle() {
        let sfu = Sfu::new(1);
        let t0 = Instant::now();
        let (t, key) = ticket(&sfu, 1, 1, 64);
        sfu.on_udp(&wire::bind_ticket(&t), addr(1), t0, 0, &[]);
        let (t2, _) = ticket(&sfu, 2, 1, 64);
        assert_eq!(
            sfu.on_udp(&wire::bind_ticket(&t2), addr(2), t0, 0, &[]),
            Out::Reply(wire::bind_reply(2, 1, CallBind::Full)),
            "node call limit"
        );
        // Per-sender cap: 64 kbit/s = 8000 bytes in the first second.
        let (tb, _) = ticket(&sfu, 1, 2, 64);
        sfu.on_udp(&wire::bind_ticket(&tb), addr(3), t0, 0, &[]);
        let sent = (0..20)
            .filter(|_| {
                matches!(
                    sfu.on_udp(&media(1, 1, wire::KIND_VIDEO, 1000), addr(1), t0, 0, &[]),
                    Out::Fanout(_)
                )
            })
            .count();
        assert_eq!(sent, 8);
        // NAT change: the authenticated re-bind moves the member; a replay does not.
        let rb = wire::bind_auth(&key, 1, 1, 5);
        assert!(matches!(
            sfu.on_udp(&rb, addr(11), t0, 0, &[]),
            Out::Reply(_)
        ));
        assert_eq!(sfu.on_udp(&rb, addr(12), t0, 0, &[]), Out::Drop);
        assert_eq!(
            sfu.on_udp(&wire::bind_auth(&[0; 16], 1, 1, 9), addr(12), t0, 0, &[]),
            Out::Drop
        );
        let ping = media(1, 1, wire::KIND_PING, wire::HEADER_LEN);
        assert!(matches!(
            sfu.on_udp(&ping, addr(11), t0, 0, &[]),
            Out::Reply(_)
        ));
        assert_eq!(sfu.on_udp(&ping, addr(1), t0, 0, &[]), Out::Drop);
        // A ticket of another node / key is refused.
        let foreign = CallTicket {
            node_id: 0,
            key_id: 0,
            expiry_s: u32::MAX,
            device_id: 1,
            handle: 1,
            sender: 3,
            max_kbps: 64,
        }
        .seal(&[9; 32]);
        assert_eq!(
            sfu.on_udp(&wire::bind_ticket(&foreign), addr(20), t0, 0, &[]),
            Out::Drop
        );
        sfu.sweep(t0 + MEMBER_IDLE + Duration::from_secs(1));
        assert_eq!(sfu.counts(), (0, 0));
    }
}
