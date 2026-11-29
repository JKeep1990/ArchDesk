//! In-process call simulation: 4 participants, the real SFU-lite forwarder
//! of the server, a lossy/jittery network, real Opus audio. Checks audio
//! continuity, fan-out, end-to-end protection (the forwarder and outsiders
//! cannot read; tampering and replays are refused), key rotation on
//! leave/join and a media node failover mid-call.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use archdesk_audio::codec::Encoder;
use archdesk_audio::worker::Encoded;
use archdesk_calls::engine::KEY_SWITCH;
use archdesk_calls::keys::x25519_pub;
use archdesk_calls::{Engine, Member, Out};
use archdesk_proto::calls::{self as cw, CallTicket};
use archdesk_server::sfu::{Out as SfuOut, Sfu};

const CALL: &[u8; 16] = b"sim-call-0000001";

/// Deterministic xorshift.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn chance(&mut self, p: f64) -> bool {
        (self.next() % 10_000) as f64 / 10_000.0 < p
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

struct Net {
    loss: f64,
    one_way_ms: u64,
    jitter_ms: u64,
}

struct Peer {
    eng: Engine,
    static_secret: [u8; 32],
    enc: Encoder,
    seq: u16,
    ts: u32,
    addr: SocketAddr,
    in_call: bool,
}

fn member(p: &Peer, sender: u8) -> Member {
    Member {
        device_id: 1000 + u32::from(sender),
        sender,
        name: format!("p{sender}"),
        static_pub: x25519_pub(&p.static_secret),
        eph_pub: p.eng.eph_pub(),
        muted: false,
        camera: false,
        screen: false,
        blocked: false,
    }
}

struct Sim {
    peers: BTreeMap<u8, Peer>,
    sfu: Sfu,
    handle: u32,
    t0: Instant,
    now_ms: u64,
    rng: Rng,
    net: Net,
    /// (deliver at ms, to sender, datagram)
    queue: Vec<(u64, u8, Vec<u8>)>,
    signals: Vec<(u64, u8, u8, Vec<u8>)>,
    /// Per (receiver, sender): audible 20 ms pulls / pulls after warm-up.
    heard: BTreeMap<(u8, u8), (u32, u32)>,
    fanout: u64,
}

fn sine(n: u32, hz: f32) -> Vec<f32> {
    (0..archdesk_audio::FRAME)
        .map(|i| {
            let t = (n as usize * archdesk_audio::FRAME + i) as f32 / 48_000.0;
            (t * hz * std::f32::consts::TAU).sin() * 0.3
        })
        .collect()
}

impl Sim {
    fn new(n: u8, net: Net) -> Sim {
        let mut peers = BTreeMap::new();
        for s in 1..=n {
            let secret = [s * 17; 32];
            peers.insert(
                s,
                Peer {
                    eng: Engine::new(CALL, s, 77, secret),
                    static_secret: secret,
                    enc: Encoder::new(1, true, 24).unwrap(),
                    seq: 0,
                    ts: 0,
                    addr: SocketAddr::from(([10, 0, 0, s], 5000)),
                    in_call: true,
                },
            );
        }
        let mut sim = Sim {
            peers,
            sfu: Sfu::new(10),
            handle: 77,
            t0: Instant::now(),
            now_ms: 0,
            rng: Rng(0x1234_5678_9abc_def1),
            net,
            queue: Vec::new(),
            signals: Vec::new(),
            heard: BTreeMap::new(),
            fanout: 0,
        };
        let ids: Vec<u8> = sim.peers.keys().copied().collect();
        for s in ids {
            sim.bind(s);
        }
        sim.roster();
        sim
    }

    fn now(&self) -> Instant {
        self.t0 + Duration::from_millis(self.now_ms)
    }

    fn bind(&mut self, s: u8) {
        let (t, _) = self.sfu.seal_own(CallTicket {
            node_id: 0,
            key_id: 0,
            expiry_s: u32::MAX,
            device_id: 1000 + u32::from(s),
            handle: self.handle,
            sender: s,
            max_kbps: 3000,
        });
        let addr = self.peers[&s].addr;
        let r = self
            .sfu
            .on_udp(&cw::bind_ticket(&t), addr, self.now(), 0, &[]);
        assert!(matches!(r, SfuOut::Reply(_)));
    }

    /// The server's roster push to everyone in the call.
    fn roster(&mut self) {
        let now = self.now();
        let members: Vec<Member> = self
            .peers
            .iter()
            .filter(|(_, p)| p.in_call)
            .map(|(s, p)| member(p, *s))
            .collect();
        let ids: Vec<u8> = self
            .peers
            .iter()
            .filter(|(_, p)| p.in_call)
            .map(|(s, _)| *s)
            .collect();
        for s in ids {
            let out = self
                .peers
                .get_mut(&s)
                .unwrap()
                .eng
                .on_roster(members.clone(), now);
            self.emit(s, out);
        }
    }

    fn emit(&mut self, from: u8, out: Vec<Out>) {
        for o in out {
            match o {
                // Signaling: ~ one round trip through the primary.
                Out::Signal { to, payload } => {
                    self.signals.push((self.now_ms + 40, from, to, payload))
                }
                Out::Media(p) => self.send(from, p),
            }
        }
    }

    fn send(&mut self, from: u8, p: Vec<u8>) {
        let addr = self.peers[&from].addr;
        // Uplink loss.
        if self.rng.chance(self.net.loss) {
            return;
        }
        let up = self.net.one_way_ms + self.rng.below(self.net.jitter_ms + 1);
        match self.sfu.on_udp(&p, addr, self.now(), 0, &[]) {
            SfuOut::Fanout(dests) => {
                self.fanout += dests.len() as u64;
                for d in dests {
                    let Some((&to, _)) = self.peers.iter().find(|(_, q)| q.addr == d) else {
                        continue;
                    };
                    if self.rng.chance(self.net.loss) {
                        continue;
                    }
                    let down = self.net.one_way_ms + self.rng.below(self.net.jitter_ms + 1);
                    self.queue.push((self.now_ms + up + down, to, p.clone()));
                }
            }
            SfuOut::Reply(_) | SfuOut::Drop => {}
        }
    }

    /// Advances 20 ms: deliveries, one audio frame per talker, one device pull.
    fn step(&mut self, talkers: &[u8], warm_ms: u64) {
        self.now_ms += 20;
        let now = self.now();
        let due: Vec<(u64, u8, u8, Vec<u8>)> = {
            let (d, rest): (Vec<_>, Vec<_>) =
                self.signals.drain(..).partition(|s| s.0 <= self.now_ms);
            self.signals = rest;
            d
        };
        for (_, from, to, p) in due {
            if let Some(peer) = self.peers.get_mut(&to)
                && peer.in_call
            {
                peer.eng.on_signal(from, &p, now);
            }
        }
        let (d, rest): (Vec<_>, Vec<_>) = self.queue.drain(..).partition(|q| q.0 <= self.now_ms);
        self.queue = rest;
        for (at, to, p) in d {
            if let Some(peer) = self.peers.get_mut(&to) {
                peer.eng.on_packet(&p, now, at);
            }
        }
        for s in self.peers.keys().copied().collect::<Vec<_>>() {
            self.peers.get_mut(&s).unwrap().eng.tick(now);
        }
        for &s in talkers {
            let peer = self.peers.get_mut(&s).unwrap();
            if !peer.in_call {
                continue;
            }
            let pcm = sine(u32::from(peer.seq), 300.0 + f32::from(s) * 110.0);
            let data = peer.enc.encode(&pcm).unwrap();
            let e = Encoded {
                seq: peer.seq,
                ts: peer.ts,
                marker: peer.seq == 0,
                data,
            };
            peer.seq = peer.seq.wrapping_add(1);
            peer.ts = peer.ts.wrapping_add(archdesk_audio::FRAME as u32);
            let o = peer.eng.audio(&e);
            self.emit(s, vec![o]);
        }
        // Device pull: 20 ms stereo from each remote participant's player.
        let mut buf = vec![0.0f32; archdesk_audio::jitter::pull_len(20)];
        for (&r, peer) in &self.peers {
            if !peer.in_call {
                continue;
            }
            for &s in talkers {
                if s == r {
                    continue;
                }
                let Some(pl) = peer.eng.player(s) else {
                    continue;
                };
                pl.pull(&mut buf);
                if self.now_ms > warm_ms {
                    let loud = buf.iter().any(|x| x.abs() > 0.02);
                    let e = self.heard.entry((r, s)).or_default();
                    e.0 += u32::from(loud);
                    e.1 += 1;
                }
            }
        }
    }

    fn run(&mut self, ms: u64, talkers: &[u8]) {
        let warm = self.now_ms + 300;
        for _ in 0..ms / 20 {
            self.step(talkers, warm);
        }
    }

    fn continuity(&self) -> f64 {
        let (a, n) = self
            .heard
            .values()
            .fold((0u32, 0u32), |(a, n), (x, y)| (a + x, n + y));
        f64::from(a) / f64::from(n.max(1))
    }
}

#[test]
fn four_people_hear_each_other_through_loss_and_jitter() {
    let mut sim = Sim::new(
        4,
        Net {
            loss: 0.05,
            one_way_ms: 30,
            jitter_ms: 30,
        },
    );
    sim.run(4000, &[1, 2, 3, 4]);
    let c = sim.continuity();
    assert!(c > 0.9, "continuity {c:.3}");
    // Every pair heard each other.
    assert_eq!(sim.heard.len(), 12);
    assert!(
        sim.heard
            .values()
            .all(|(a, n)| f64::from(*a) / f64::from(*n) > 0.8),
        "{:?}",
        sim.heard
    );
    // Fan-out: each sent packet went to the 3 others (minus uplink loss).
    let sent: u64 = sim.peers.values().map(|p| p.eng.stats.sealed).sum();
    assert!(sim.fanout <= sent * 3 && sim.fanout as f64 > sent as f64 * 3.0 * 0.9);
    for p in sim.peers.values() {
        assert!(p.eng.stats.opened > 0);
    }
}

#[test]
fn forwarder_and_outsiders_cannot_read_tampering_and_replays_fail() {
    let mut sim = Sim::new(
        3,
        Net {
            loss: 0.0,
            one_way_ms: 10,
            jitter_ms: 0,
        },
    );
    sim.run(600, &[]);
    let now = sim.now();
    let pkt = sim.peers.get_mut(&1).unwrap().eng.seal(
        cw::KIND_AUDIO,
        0,
        0,
        0,
        1,
        b"\0\0\0\0\0\0secret words",
    );
    // The node sees only the clear header: the payload is not in the packet.
    assert!(!pkt.windows(12).any(|w| w == b"secret words"));
    // An outsider with its own keys (even with the call id) cannot open it.
    let mut outsider = Engine::new(CALL, 9, 77, [99; 32]);
    let roster: Vec<Member> = sim.peers.iter().map(|(s, p)| member(p, *s)).collect();
    outsider.on_roster(roster, now);
    assert!(outsider.open(&pkt).is_none());
    // A member opens it once; a replay and a tampered copy are refused.
    let b = &mut sim.peers.get_mut(&2).unwrap().eng;
    assert_eq!(b.open(&pkt).map(|m| m.payload.len()), Some(18));
    assert!(b.open(&pkt).is_none());
    assert_eq!(b.stats.replays, 1);
    let mut t = pkt.clone();
    let last = t.len() - 1;
    t[last] ^= 1;
    assert!(b.open(&t).is_none());
    // Header tampering (e.g. claiming another sender) fails authentication.
    let mut h = pkt.clone();
    h[1] = 3;
    assert!(b.open(&h).is_none());
}

#[test]
fn keys_rotate_on_leave_and_join() {
    let mut sim = Sim::new(
        4,
        Net {
            loss: 0.0,
            one_way_ms: 10,
            jitter_ms: 5,
        },
    );
    sim.run(600, &[1, 2, 3, 4]);
    let e0 = sim.peers[&1].eng.epoch();
    // 4 leaves: the others rotate; 4 cannot read what 1 sends afterwards.
    sim.peers.get_mut(&4).unwrap().in_call = false;
    sim.roster();
    sim.run(KEY_SWITCH.as_millis() as u64 + 200, &[1, 2, 3]);
    assert_ne!(sim.peers[&1].eng.epoch(), e0);
    let after =
        sim.peers
            .get_mut(&1)
            .unwrap()
            .eng
            .seal(cw::KIND_AUDIO, 0, 0, 0, 1, b"after leave!");
    assert!(
        sim.peers.get_mut(&4).unwrap().eng.open(&after).is_none(),
        "left member reads new media"
    );
    assert!(sim.peers.get_mut(&2).unwrap().eng.open(&after).is_some());
    // A packet from before a join stays unreadable for the newcomer.
    let before_join =
        sim.peers
            .get_mut(&1)
            .unwrap()
            .eng
            .seal(cw::KIND_AUDIO, 0, 0, 0, 1, b"before join!");
    let fresh = [123u8; 32];
    sim.peers.insert(
        4,
        Peer {
            eng: Engine::new(CALL, 4, 77, fresh),
            static_secret: fresh,
            enc: Encoder::new(1, true, 24).unwrap(),
            seq: 0,
            ts: 0,
            addr: SocketAddr::from(([10, 0, 0, 44], 5000)),
            in_call: true,
        },
    );
    sim.bind(4);
    sim.roster();
    sim.run(KEY_SWITCH.as_millis() as u64 + 300, &[1, 2, 3, 4]);
    assert!(
        sim.peers
            .get_mut(&4)
            .unwrap()
            .eng
            .open(&before_join)
            .is_none(),
        "newcomer reads old media"
    );
    let after_join =
        sim.peers
            .get_mut(&1)
            .unwrap()
            .eng
            .seal(cw::KIND_AUDIO, 0, 0, 0, 1, b"after join!!");
    assert!(
        sim.peers
            .get_mut(&4)
            .unwrap()
            .eng
            .open(&after_join)
            .is_some()
    );
    sim.heard.clear();
    sim.run(2000, &[1, 2, 3, 4]);
    assert!(sim.continuity() > 0.9, "{:.3}", sim.continuity());
}

#[test]
fn media_node_failover_mid_call_keeps_audio() {
    let mut sim = Sim::new(
        4,
        Net {
            loss: 0.02,
            one_way_ms: 25,
            jitter_ms: 20,
        },
    );
    sim.run(1500, &[1, 2, 3]);
    // The node dies: everything in flight is lost; the primary moves the
    // call (new node, new handle) and everyone rebinds there.
    sim.queue.clear();
    sim.sfu = Sfu::new(10);
    sim.handle = 99;
    for s in 1..=4u8 {
        sim.peers.get_mut(&s).unwrap().eng.set_handle(99);
        sim.bind(s);
    }
    sim.run(3000, &[1, 2, 3]);
    assert!(sim.continuity() > 0.85, "{:.3}", sim.continuity());
    // A packet with the old handle is not forwarded by the new node.
    let old = {
        let e = &mut sim.peers.get_mut(&1).unwrap().eng;
        e.set_handle(77);
        let p = e.seal(cw::KIND_AUDIO, 0, 0, 0, 1, b"x");
        e.set_handle(99);
        p
    };
    let addr = sim.peers[&1].addr;
    assert_eq!(sim.sfu.on_udp(&old, addr, sim.now(), 0, &[]), SfuOut::Drop);
}

/// Video through the SFU with 3 % loss per hop: fragments reassemble, a
/// lost frame makes the receiver ask for a keyframe (sealed control
/// packet) and decoding resumes at the next keyframe.
#[test]
fn video_frames_survive_loss_with_keyframe_requests() {
    use archdesk_calls::video::{Ctrl, Reassembler, frame_payload};
    let mut sim = Sim::new(
        3,
        Net {
            loss: 0.03,
            one_way_ms: 20,
            jitter_ms: 10,
        },
    );
    sim.run(500, &[]);
    let mut rx: BTreeMap<(u8, u8), Reassembler> = BTreeMap::new();
    let mut force: BTreeMap<u8, bool> = BTreeMap::new();
    let (mut sent, mut good, mut requests) = (0u32, 0u32, 0u32);
    for step in 0..300u32 {
        sim.now_ms += 33;
        let now = sim.now();
        // Deliver what is due; collect video / control at the receivers.
        let (d, rest): (Vec<_>, Vec<_>) = sim.queue.drain(..).partition(|q| q.0 <= sim.now_ms);
        sim.queue = rest;
        let mut ctrl_out = Vec::new();
        for (at, to, p) in d {
            let Some(peer) = sim.peers.get_mut(&to) else {
                continue;
            };
            let Some(m) = peer.eng.on_packet(&p, now, at) else {
                continue;
            };
            match m.header.kind {
                cw::KIND_VIDEO => {
                    let h = m.header;
                    let r = rx.entry((to, h.sender)).or_default();
                    if r.push(
                        h.frame,
                        h.frag,
                        h.frags,
                        h.flags & cw::FLAG_KEY != 0,
                        &m.payload,
                        now,
                    )
                    .is_some()
                    {
                        good += 1;
                    } else if r.need_key {
                        r.need_key = false; // one request per loss
                        ctrl_out.push((to, Ctrl::KeyRequest { target: h.sender }));
                    }
                }
                cw::KIND_CTRL => {
                    if let Some(Ctrl::KeyRequest { target }) = Ctrl::decode(&m.payload)
                        && target == to
                    {
                        force.insert(to, true);
                    }
                }
                _ => {}
            }
        }
        for (from, c) in ctrl_out {
            requests += 1;
            let o = sim.peers.get_mut(&from).unwrap().eng.ctrl(&c);
            sim.emit(from, vec![o]);
        }
        for s in 1..=3u8 {
            let key = step % 60 == 0 || force.remove(&s).unwrap_or(false);
            let body = vec![(step % 251) as u8; if key { 6000 } else { 2500 }];
            let p = frame_payload(640, 360, &body);
            let outs =
                sim.peers
                    .get_mut(&s)
                    .unwrap()
                    .eng
                    .video(cw::KIND_VIDEO, step as u16, key, &p);
            sent += 1;
            sim.emit(s, outs);
        }
        let _ = now;
    }
    // Each frame goes to 2 receivers.
    let ratio = f64::from(good) / f64::from(sent * 2);
    assert!(requests > 0, "loss must trigger keyframe requests");
    assert!(ratio > 0.6, "decodable frames {ratio:.3}");
}

/// 1.13: a shared window's application sound travels as its own stream
/// (KIND_SHARE_AUDIO): it reaches the other side's share player, not the
/// voice player, and does not count as speaking.
#[test]
fn shared_application_audio_has_its_own_stream() {
    let mut sim = Sim::new(
        2,
        Net {
            loss: 0.0,
            one_way_ms: 20,
            jitter_ms: 5,
        },
    );
    let mut enc = Encoder::new(2, false, 64).unwrap();
    let (mut seq, mut ts) = (0u16, 0u32);
    let (mut loud, mut voice_loud, mut n) = (0u32, 0u32, 0u32);
    let mut buf = vec![0.0f32; archdesk_audio::jitter::pull_len(20)];
    for i in 0..150u32 {
        let mono = sine(i, 440.0);
        let stereo: Vec<f32> = mono.iter().flat_map(|v| [*v, *v]).collect();
        let e = Encoded {
            seq,
            ts,
            marker: seq == 0,
            data: enc.encode(&stereo).unwrap(),
        };
        seq = seq.wrapping_add(1);
        ts = ts.wrapping_add(archdesk_audio::FRAME as u32);
        let o = sim.peers.get_mut(&1).unwrap().eng.share_audio(&e);
        sim.emit(1, vec![o]);
        sim.step(&[], u64::MAX);
        if i > 30 {
            let p2 = &sim.peers[&2].eng;
            p2.share_player(1).unwrap().pull(&mut buf);
            loud += u32::from(buf.iter().any(|x| x.abs() > 0.02));
            p2.player(1).unwrap().pull(&mut buf);
            voice_loud += u32::from(buf.iter().any(|x| x.abs() > 0.02));
            n += 1;
        }
    }
    assert!(
        f64::from(loud) / f64::from(n) > 0.9,
        "share audio {loud}/{n}"
    );
    assert_eq!(voice_loud, 0, "not in the voice player");
    assert!(!sim.peers[&2].eng.speaking(1, sim.now()), "not speaking");
}
