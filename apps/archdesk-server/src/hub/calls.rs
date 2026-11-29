//! Call control plane at the primary (1.11): create (call id + 6-digit
//! join code), join, roster, leave, mute/camera/screen state, invitations,
//! kick by the creator, pairwise E2E signal relay, media node choice over
//! all participants (RTT sum x load penalty) and failover, limits and idle
//! cleanup. Keys never pass through here: `CallSignal` payloads are sealed
//! between participants.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use archdesk_proto::calls::{self as cw, CallTicket};
use archdesk_proto::codec::encode_signaling;
use archdesk_proto::signaling::{self as sig, envelope::Body, error::Code};

use super::{Hub, NODE_DEAD_FOR, Route, State, err, random_bytes};

pub type CallId = [u8; 16];

/// Calls end after this long regardless (stale state bound).
const MAX_CALL_AGE: Duration = Duration::from_secs(12 * 3600);
/// A member whose signaling stays away this long leaves the call.
const MEMBER_AWAY: Duration = Duration::from_secs(60);
const MAX_NAME: usize = 64;
const MAX_SIGNAL: usize = 4096;
/// A node change mid-call needs this much improvement (hysteresis).
/// Node-down reports count within this window (majority of members needed).
const DOWN_WINDOW: Duration = Duration::from_secs(15);
/// Even a dead node: not more often than this.
const MIN_MOVE_GAP: Duration = Duration::from_secs(10);

/// Why the primary would move a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveTrigger {
    /// A member joined (costs recomputed with its measurements).
    Join,
    /// Members report the current node silent: (distinct reporters, members).
    NodeDown { reporters: usize, members: usize },
}

/// The move decision, deterministic: `cur` = cost of the current node
/// (None = dead / full), `best` = the best other usable node, `since` = time
/// since the call started or last moved. Ok = (target, reason), Err = why not.
/// A healthy current node is never left for cost alone; a node is left as
/// dead only when most members report it (one member's bad link is not the
/// node's fault); no ping-pong (hold times).
pub fn move_decision(
    trigger: MoveTrigger,
    cur_node: u32,
    cur: Option<f64>,
    best: Option<(u32, f64)>,
    since: Duration,
) -> Result<(u32, &'static str), &'static str> {
    let Some((to, _)) = best.filter(|b| b.0 != cur_node) else {
        return Err("no other usable node");
    };
    match trigger {
        MoveTrigger::Join => match cur {
            None if since >= MIN_MOVE_GAP => Ok((to, "current node unusable (dead or full)")),
            None => Err("current node unusable but moved just now"),
            Some(_) => Err("current node healthy"),
        },
        MoveTrigger::NodeDown { reporters, members } => {
            // More than half of the members (or the only one).
            if !(reporters * 2 > members || members <= 1 && reporters >= 1) {
                Err("node-down report of a minority (that member's link)")
            } else if since < MIN_MOVE_GAP {
                Err("moved just now")
            } else {
                Ok((to, "node down (reported by most members)"))
            }
        }
    }
}
/// Call operations (create/join/invite/kick/node-down) per device per minute.
pub const CALL_OPS_PER_MIN: u32 = 20;

struct Member {
    route: u32,
    device: u32,
    sender: u8,
    name: String,
    static_pub: Vec<u8>,
    eph_pub: Vec<u8>,
    muted: bool,
    camera: bool,
    screen: bool,
    companion: bool,
    rtts: Vec<sig::NodeRtt>,
    away_since: Option<Instant>,
    /// 1.14: joined at; the client reports binding; it did bind.
    joined_at: Instant,
    reports_bound: bool,
    bound: bool,
    /// 1.15: muted by the host, may not unmute (its audio is dropped at the
    /// host's own node).
    hard_muted: bool,
}

struct Call {
    code: u32,
    creator: u8,
    members: Vec<Member>,
    node: u32,
    handle: u32,
    created: Instant,
    last_move: Option<Instant>,
    /// Pending invitations: (invitee device, inviter route, sent).
    invites: Vec<(u32, u32, Instant)>,
    /// Node-down reports: (reporting sender, node, at).
    down: Vec<(u8, u32, Instant)>,
    /// Moves of this call and most members at once (for the call summary).
    moves: u32,
    peak: usize,
    /// 1.15: no new joins; devices banned from this call.
    locked: bool,
    banned: Vec<u32>,
}

/// An unanswered invitation expires after this.
pub const INVITE_TTL: Duration = Duration::from_secs(30);
/// 1.14: a member that reports binding but has not bound in this is removed.
pub const HALF_OPEN: Duration = Duration::from_secs(30);
const FAIL_WINDOW: Duration = Duration::from_secs(300);
const FAILS_BEFORE_COOLDOWN: u32 = 3;
const FAIL_COOLDOWN: Duration = Duration::from_secs(60);

pub const INVITE_ANSWER: u32 = 0;
pub const INVITE_RINGING: u32 = 1;
pub const INVITE_OFFLINE: u32 = 2;
pub const INVITE_EXPIRED: u32 = 3;
pub const INVITE_WITHDRAWN: u32 = 4;
/// 1.12: only a headless service is online (nobody can ring there).
pub const INVITE_NO_APP: u32 = 5;
/// 1.12: answered on another login of the same ID (close, not missed).
pub const INVITE_ELSEWHERE: u32 = 6;

impl Hub {
    /// Calls on this server now (`/metrics`).
    pub fn calls_active(&self) -> usize {
        self.st().calls.by_id.len()
    }

    /// The invitation for `device` was answered (or joined) on login `by`:
    /// its other UI logins close their notification without a missed entry.
    fn settled_elsewhere(&self, st: &mut State, id: &CallId, device: u32, by: u32) {
        let msg = encode_signaling(
            0,
            Body::CallInviteAnswer(sig::CallInviteAnswer {
                call_id: id.to_vec(),
                state: INVITE_ELSEWHERE,
                ..Default::default()
            }),
        );
        let (ui, _) = Hub::ui_routes(st, device);
        for r in ui.into_iter().filter(|r| *r != by) {
            self.deliver(st, r, msg.clone());
        }
    }
}

fn invite_state(id: &CallId, target: u32, state: u32) -> Vec<u8> {
    encode_signaling(
        0,
        Body::CallInviteAnswer(sig::CallInviteAnswer {
            call_id: id.to_vec(),
            from_id: target,
            state,
            ..Default::default()
        }),
    )
}

#[derive(Default)]
pub(super) struct Calls {
    by_id: HashMap<CallId, Call>,
    by_code: HashMap<u32, CallId>,
    by_route: HashMap<u32, CallId>,
    /// Failed (half-open) attempts per device: (count, first, cooldown until).
    fails: HashMap<u32, (u32, Instant, Option<Instant>)>,
}

impl Calls {
    pub(super) fn len(&self) -> usize {
        self.by_id.len()
    }
}

/// "482 913", "482-913" -> 482913.
pub fn parse_code(s: &str) -> Option<u32> {
    let d: String = s.chars().filter(char::is_ascii_digit).collect();
    if d.len() != 6
        || s.chars()
            .any(|c| !(c.is_ascii_digit() || c == ' ' || c == '-'))
    {
        return None;
    }
    d.parse().ok()
}

pub fn format_code(c: u32) -> String {
    format!("{:03} {:03}", c / 1000, c % 1000)
}

fn roster(c: &Call) -> Vec<sig::CallMember> {
    c.members
        .iter()
        .map(|m| sig::CallMember {
            device_id: m.device,
            sender_id: u32::from(m.sender),
            name: m.name.clone(),
            static_pub: m.static_pub.clone(),
            eph_pub: m.eph_pub.clone(),
            muted: m.muted,
            camera: m.camera,
            screen: m.screen,
            companion: m.companion,
            hard_muted: m.hard_muted,
        })
        .collect()
}

fn ended(id: &CallId, reason: &str) -> Vec<u8> {
    encode_signaling(
        0,
        Body::CallEnded(sig::CallEnded {
            call_id: id.to_vec(),
            reason: reason.into(),
        }),
    )
}

impl Hub {
    /// Create / join refused while the device is in its failed-attempt
    /// cooldown (3 half-open attempts in 5 min -> 60 s).
    fn cooldown(
        &self,
        st: &mut State,
        device: u32,
        env_id: u64,
        now: Instant,
    ) -> Option<Vec<Vec<u8>>> {
        let until = st.calls.fails.get(&device).and_then(|f| f.2)?;
        if now >= until {
            st.calls.fails.remove(&device);
            return None;
        }
        self.metrics
            .calls_cooldown
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.metrics.join_failed("cooldown");
        Some(vec![err(
            env_id,
            Code::RateLimited,
            until.saturating_duration_since(now),
            "too many failed call attempts, try again later",
        )])
    }

    /// Anti-abuse for create / join: banned owners are refused; one owner
    /// cluster is in at most `abuse.calls_per_owner[tier]` calls at once.
    fn call_abuse(&self, me: Route, env_id: u64, now: Instant) -> Option<Vec<Vec<u8>>> {
        let o = self.abuse.owner(me.id.get(), now)?;
        if o.blocked {
            return Some(self.blocked(env_id));
        }
        let cap = self.abuse.calls_cap(&o);
        if cap == 0 {
            return None;
        }
        let devices: Vec<u32> = self
            .st()
            .calls
            .by_route
            .keys()
            .filter(|r| **r != me.key())
            .map(|r| r & !super::ROUTE_FLAGS)
            .collect();
        if self.abuse.count_owned(&devices, o.owner) >= cap {
            self.metrics
                .rate_limited
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return Some(vec![err(
                env_id,
                Code::RateLimited,
                Duration::from_secs(60),
                "too many calls at once for this PC",
            )]);
        }
        None
    }

    fn note_failure(st: &mut State, device: u32, now: Instant) {
        let f = st.calls.fails.entry(device).or_insert((0, now, None));
        if now.saturating_duration_since(f.1) > FAIL_WINDOW {
            *f = (0, now, None);
        }
        f.0 += 1;
        if f.0 >= FAILS_BEFORE_COOLDOWN {
            f.2 = Some(now + FAIL_COOLDOWN);
        }
    }

    fn call_ok(&self, me: u32, env_id: u64, now: Instant) -> Result<(), Vec<Vec<u8>>> {
        self.lim_calls.check(&me, now).map_err(|wait| {
            self.metrics
                .rate_limited
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            vec![err(
                env_id,
                Code::RateLimited,
                wait,
                "too many call operations",
            )]
        })
    }

    /// Node ids able to host calls (per-sender cap > 0).
    fn call_nodes(&self) -> Vec<u32> {
        let mut v = Vec::new();
        if self.cfg.relay.max_calls > 0 {
            v.push(u32::from(self.cfg.node.id));
        }
        v.extend(
            self.cfg
                .nodes
                .iter()
                .filter(|n| n.call_kbps > 0)
                .map(|n| u32::from(n.id)),
        );
        v
    }

    /// Best node for these participants' measurements (RTT sum x load
    /// penalty); the own relay when nothing better is usable.
    fn pick_call_node(
        &self,
        st: &State,
        rtts: &[&[sig::NodeRtt]],
        exclude: Option<u32>,
        now: Instant,
    ) -> Option<(u32, f64)> {
        let own = u32::from(self.cfg.node.id);
        self.call_nodes()
            .into_iter()
            .filter(|id| Some(*id) != exclude)
            .filter_map(|id| self.cost_on(st, rtts, id, now).map(|c| (id, c)))
            .min_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)))
            .or_else(|| {
                (exclude != Some(own) && self.cfg.relay.max_calls > 0).then_some((own, f64::MAX))
            })
    }

    /// Cost of `node` for these participants' measurements; None = unusable.
    fn cost_on(
        &self,
        st: &State,
        rtts: &[&[sig::NodeRtt]],
        node: u32,
        now: Instant,
    ) -> Option<f64> {
        if st.node_dead_until.get(&node).is_some_and(|t| now < *t)
            || !self.node_watch.usable(node, now)
        {
            return None;
        }
        let per: Vec<Option<&sig::NodeRtt>> = rtts
            .iter()
            .map(|v| v.iter().find(|r| r.node_id == node))
            .collect();
        let (load, full) = if node == u32::from(self.cfg.node.id) {
            let l = self.relay.load();
            (u32::from(l.score), l.full)
        } else {
            (
                per.iter()
                    .flatten()
                    .map(|r| r.load_score)
                    .max()
                    .unwrap_or(0),
                per.iter().flatten().any(|r| r.full),
            )
        };
        let ms: Vec<Option<u32>> = per
            .iter()
            .map(|r| r.filter(|r| !r.unreachable).map(|r| r.rtt_ms))
            .collect();
        cw::call_cost(&ms, load, full, per.iter().flatten().any(|r| r.unreachable))
    }
    /// Ticket + bind key for `sender` of the call on `node`.
    fn call_media(
        &self,
        node: u32,
        handle: u32,
        device: u32,
        sender: u8,
    ) -> Option<sig::CallMedia> {
        let expiry =
            u32::try_from(super::now_unix() + u64::from(cw::TICKET_TTL_S)).unwrap_or(u32::MAX);
        if node == u32::from(self.cfg.node.id) {
            let kbps = self.cfg.relay.call_kbps;
            let (ticket, key) = self.relay.sfu.seal_own(CallTicket {
                node_id: self.relay.node_id(),
                key_id: 0,
                expiry_s: expiry,
                device_id: device,
                handle,
                sender,
                max_kbps: kbps,
            });
            return Some(sig::CallMedia {
                node_id: node,
                node_name: self.cfg.node.name.clone(),
                udp_addr: self.cfg.relay.public_addr.clone(),
                ticket,
                bind_key: key.to_vec(),
                handle,
                max_kbps: kbps,
            });
        }
        let n = self.cfg.nodes.iter().find(|n| u32::from(n.id) == node)?;
        let secret = archdesk_proto::nodes::parse_secret(&n.secret)?;
        let ticket = CallTicket {
            node_id: n.id,
            key_id: n.key_id,
            expiry_s: expiry,
            device_id: device,
            handle,
            sender,
            max_kbps: n.call_kbps,
        }
        .seal(&secret);
        Some(sig::CallMedia {
            node_id: node,
            node_name: n.name.clone(),
            udp_addr: n.udp_addr.clone(),
            ticket,
            bind_key: cw::bind_key(&secret, handle, sender).to_vec(),
            handle,
            max_kbps: n.call_kbps,
        })
    }

    /// Pushes the roster to every member.
    fn push_roster(&self, st: &mut State, id: &CallId) {
        let Some(c) = st.calls.by_id.get(id) else {
            return;
        };
        let msg = encode_signaling(
            0,
            Body::CallRoster(sig::CallRoster {
                call_id: id.to_vec(),
                members: roster(c),
                creator_sender: u32::from(c.creator),
                locked: c.locked,
            }),
        );
        let routes: Vec<u32> = c.members.iter().map(|m| m.route).collect();
        for r in routes {
            self.deliver(st, r, msg.clone());
        }
    }

    /// 1.15: one host action (the caller must be the host of its call).
    fn moderate(
        &self,
        st: &mut State,
        key: u32,
        md: &sig::CallModerate,
    ) -> Result<(), &'static str> {
        let id = *st.calls.by_route.get(&key).ok_or("not in a call")?;
        let own_node = u32::from(self.cfg.node.id);
        let c = st.calls.by_id.get_mut(&id).ok_or("not in a call")?;
        let me = c
            .members
            .iter()
            .find(|m| m.route == key)
            .map(|m| m.sender)
            .ok_or("not in a call")?;
        if me != c.creator {
            return Err("only the host can do that");
        }
        let target = c
            .members
            .iter()
            .find(|m| u32::from(m.sender) == md.target_sender && m.sender != me)
            .map(|m| (m.route, m.sender, m.device));
        let on_own_node = c.node == own_node;
        let handle = c.handle;
        let tell = |action: u32, hard: bool| {
            encode_signaling(
                0,
                Body::CallModerated(sig::CallModerated {
                    call_id: id.to_vec(),
                    action,
                    by_sender: u32::from(me),
                    hard,
                }),
            )
        };
        let mut notify: Vec<(u32, Vec<u8>)> = Vec::new();
        let mut leave: Option<(u32, &'static str)> = None;
        match md.action {
            cw::MOD_MUTE
            | cw::MOD_ALLOW_UNMUTE
            | cw::MOD_CAMERA_OFF
            | cw::MOD_STOP_SCREEN
            | cw::MOD_KICK
            | cw::MOD_BAN
            | cw::MOD_MAKE_HOST => {
                let (route, sender, device) = target.ok_or("no such participant")?;
                let m = c
                    .members
                    .iter_mut()
                    .find(|m| m.route == route)
                    .ok_or("no such participant")?;
                match md.action {
                    cw::MOD_MUTE => {
                        m.muted = true;
                        m.hard_muted = md.hard;
                        notify.push((route, tell(md.action, md.hard)));
                        if on_own_node {
                            self.relay.sfu.set_hard_muted(handle, sender, md.hard);
                        }
                    }
                    cw::MOD_ALLOW_UNMUTE => {
                        m.hard_muted = false;
                        notify.push((route, tell(md.action, false)));
                        if on_own_node {
                            self.relay.sfu.set_hard_muted(handle, sender, false);
                        }
                    }
                    cw::MOD_CAMERA_OFF => {
                        m.camera = false;
                        notify.push((route, tell(md.action, false)));
                    }
                    cw::MOD_STOP_SCREEN => {
                        m.screen = false;
                        notify.push((route, tell(md.action, false)));
                    }
                    cw::MOD_KICK => leave = Some((route, "kicked")),
                    cw::MOD_BAN => {
                        c.banned.push(device);
                        leave = Some((route, "banned"));
                    }
                    _ => {
                        c.creator = sender;
                        notify.push((route, tell(md.action, false)));
                    }
                }
            }
            cw::MOD_MUTE_ALL => {
                for m in c.members.iter_mut().filter(|m| m.sender != me) {
                    m.muted = true;
                    m.hard_muted = md.hard;
                    notify.push((m.route, tell(md.action, md.hard)));
                    if on_own_node {
                        self.relay.sfu.set_hard_muted(handle, m.sender, md.hard);
                    }
                }
            }
            cw::MOD_LOCK => c.locked = true,
            cw::MOD_UNLOCK => c.locked = false,
            _ => return Err("unknown action"),
        }
        tracing::info!(
            action = md.action,
            target = md.target_sender,
            hard = md.hard,
            "[calls] host action"
        );
        for (r, msg) in notify {
            self.deliver(st, r, msg);
        }
        if let Some((r, why)) = leave {
            self.leave_call(st, r, Some(why));
        }
        self.push_roster(st, &id);
        Ok(())
    }

    /// Moves the call to `node`: every member gets new media (rebind there).
    fn move_call(&self, st: &mut State, id: &CallId, node: u32, now: Instant, reason: &str) {
        let Some(c) = st.calls.by_id.get_mut(id) else {
            return;
        };
        let old = c.node;
        c.node = node;
        c.last_move = Some(now);
        c.moves += 1;
        c.down.clear();
        self.metrics.node_move(if reason.starts_with("node down") {
            "node_down"
        } else {
            "unusable"
        });
        let handle = c.handle;
        let out: Vec<(u32, Option<sig::CallMedia>)> = c
            .members
            .iter()
            .map(|m| (m.route, self.call_media(node, handle, m.device, m.sender)))
            .collect();
        if old == u32::from(self.cfg.node.id)
            && let Some(c) = st.calls.by_id.get(id)
        {
            for m in &c.members {
                self.relay.sfu.remove(handle, m.sender);
            }
        }
        tracing::info!(from = old, to = node, reason, "call media node moved");
        for (route, media) in out {
            let msg = encode_signaling(
                0,
                Body::CallMediaUpdate(sig::CallMediaUpdate {
                    call_id: id.to_vec(),
                    media,
                }),
            );
            self.deliver(st, route, msg);
        }
    }

    /// Removes `route` from its call (leave, kick, gone); the call ends when empty.
    fn leave_call(&self, st: &mut State, route: u32, reason: Option<&str>) {
        let Some(id) = st.calls.by_route.remove(&route) else {
            return;
        };
        let Some(c) = st.calls.by_id.get_mut(&id) else {
            return;
        };
        let Some(i) = c.members.iter().position(|m| m.route == route) else {
            return;
        };
        let m = c.members.remove(i);
        if c.node == u32::from(self.cfg.node.id) {
            self.relay.sfu.remove(c.handle, m.sender);
        }
        if let Some(r) = reason {
            self.deliver(st, route, ended(&id, r));
        }
        let Some(c) = st.calls.by_id.get_mut(&id) else {
            return;
        };
        if c.members.is_empty() {
            let code = c.code;
            tracing::info!(
                duration_s = c.created.elapsed().as_secs(),
                node = c.node,
                moves = c.moves,
                participants = c.peak,
                reason = reason.unwrap_or("left"),
                "[calls] call summary"
            );
            st.calls.by_id.remove(&id);
            st.calls.by_code.remove(&code);
            return;
        }
        if c.creator == m.sender {
            c.creator = c.members.iter().map(|m| m.sender).min().unwrap_or(1);
        }
        self.push_roster(st, &id);
    }

    #[allow(clippy::too_many_arguments)]
    fn add_member(
        &self,
        st: &mut State,
        id: CallId,
        route: Route,
        name: &str,
        static_pub: Vec<u8>,
        eph_pub: Vec<u8>,
        rtts: Vec<sig::NodeRtt>,
        reports_bound: bool,
        env_id: u64,
        now: Instant,
    ) -> Vec<Vec<u8>> {
        let key = route.key();
        // One call at a time per login.
        if st.calls.by_route.get(&key).is_some_and(|c| *c != id) {
            self.leave_call(st, key, None);
        }
        let Some(c) = st.calls.by_id.get_mut(&id) else {
            return vec![encode_signaling(
                env_id,
                Body::CallEnded(sig::CallEnded {
                    call_id: id.to_vec(),
                    reason: "not found".into(),
                }),
            )];
        };
        // 1.15: banned devices never come back; a locked call takes no one new.
        let rejoin = c.members.iter().any(|m| m.route == key);
        let refuse = if c.banned.contains(&route.id.get()) {
            Some("banned")
        } else if c.locked && !rejoin {
            Some("locked")
        } else {
            None
        };
        if let Some(reason) = refuse {
            self.metrics.join_failed(reason);
            return vec![encode_signaling(
                env_id,
                Body::CallEnded(sig::CallEnded {
                    call_id: id.to_vec(),
                    reason: reason.into(),
                }),
            )];
        }
        if let Some(m) = c.members.iter_mut().find(|m| m.route == key) {
            // Re-join after a network change: same slot, fresh keys.
            m.eph_pub = eph_pub;
            m.static_pub = static_pub;
            m.away_since = None;
            m.joined_at = now;
            m.reports_bound = reports_bound;
            m.bound = false;
        } else {
            if c.members.len() >= cw::MAX_MEMBERS {
                self.metrics.join_failed("full");
                return vec![encode_signaling(
                    env_id,
                    Body::CallEnded(sig::CallEnded {
                        call_id: id.to_vec(),
                        reason: "full".into(),
                    }),
                )];
            }
            let sender = (1..=cw::MAX_MEMBERS as u8)
                .find(|s| c.members.iter().all(|m| m.sender != *s))
                .unwrap_or(1);
            c.members.push(Member {
                route: key,
                device: route.id.get(),
                sender,
                name: name.chars().take(MAX_NAME).collect(),
                static_pub,
                eph_pub,
                muted: false,
                camera: false,
                screen: false,
                companion: route.companion,
                rtts,
                away_since: None,
                joined_at: now,
                reports_bound,
                bound: false,
                hard_muted: false,
            });
        }
        st.calls.by_route.insert(key, id);
        c.peak = c.peak.max(c.members.len());
        let had = c.invites.len();
        c.invites.retain(|(t, _, _)| *t != route.id.get());
        let settled = c.invites.len() != had;
        // The best node over everyone now present (with hysteresis).
        let cur = c.node;
        let all: Vec<Vec<sig::NodeRtt>> = c.members.iter().map(|m| m.rtts.clone()).collect();
        let refs: Vec<&[sig::NodeRtt]> = all.iter().map(Vec::as_slice).collect();
        let since = now.saturating_duration_since(c.last_move.unwrap_or(c.created));
        let cur_cost = self.cost_on(st, &refs, cur, now);
        let best = self.pick_call_node(st, &refs, Some(cur), now);
        match move_decision(MoveTrigger::Join, cur, cur_cost, best, since) {
            Ok((node, why)) => {
                tracing::info!(?cur_cost, best = ?best, "[calls] node change on join");
                self.move_call(st, &id, node, now, why);
            }
            Err(why) => tracing::debug!(node = cur, ?cur_cost, ?best, why, "call node kept"),
        }
        let Some(c) = st.calls.by_id.get(&id) else {
            return vec![];
        };
        let me = c
            .members
            .iter()
            .find(|m| m.route == key)
            .map(|m| (m.device, m.sender));
        let Some((device, sender)) = me else {
            return vec![];
        };
        let reply = encode_signaling(
            env_id,
            Body::CallJoined(sig::CallJoined {
                call_id: id.to_vec(),
                code: format_code(c.code),
                sender_id: u32::from(sender),
                roster: roster(c),
                media: self.call_media(c.node, c.handle, device, sender),
                creator_sender: u32::from(c.creator),
            }),
        );
        self.push_roster(st, &id);
        if settled {
            self.settled_elsewhere(st, &id, route.id.get(), key);
        }
        vec![reply]
    }

    /// The static key a member uses must be its registered device key
    /// (a companion login brings its own).
    fn static_ok(&self, route: Route, static_pub: &[u8]) -> bool {
        if static_pub.len() != 32 {
            return false;
        }
        if route.companion {
            return true;
        }
        matches!(self.store.get(route.id), Ok(Some(d)) if d.x25519_pub.as_slice() == static_pub)
    }

    pub(super) fn on_call(&self, me: Route, env_id: u64, body: Body, now: Instant) -> Vec<Vec<u8>> {
        let key = me.key();
        let bad = |m: &str| vec![err(env_id, Code::BadRequest, Duration::ZERO, m)];
        match body {
            Body::CallCreate(c) => {
                if let Err(e) = self.call_ok(key, env_id, now) {
                    return e;
                }
                if let Some(e) = self.cooldown(&mut self.st(), me.id.get(), env_id, now) {
                    return e;
                }
                if let Some(e) = self.call_abuse(me, env_id, now) {
                    return e;
                }
                if !self.static_ok(me, &c.static_pub) || c.eph_pub.len() != 32 {
                    return bad("call keys");
                }
                let mut st = self.st();
                if st.calls.len() >= self.cfg.limits.max_calls {
                    return vec![err(
                        env_id,
                        Code::RateLimited,
                        Duration::from_secs(30),
                        "server call limit",
                    )];
                }
                let id: CallId = random_bytes();
                let code = loop {
                    let r = u32::from_le_bytes(random_bytes()) % 900_000 + 100_000;
                    if !st.calls.by_code.contains_key(&r) {
                        break r;
                    }
                };
                let rtts: Vec<sig::NodeRtt> = c.node_rtts.into_iter().take(16).collect();
                let node = self
                    .pick_call_node(&st, &[&rtts], None, now)
                    .map_or(u32::from(self.cfg.node.id), |x| x.0);
                st.calls.by_id.insert(
                    id,
                    Call {
                        code,
                        creator: 1,
                        members: Vec::new(),
                        node,
                        handle: u32::from_le_bytes(random_bytes()),
                        created: now,
                        last_move: None,
                        down: Vec::new(),
                        moves: 0,
                        peak: 0,
                        invites: Vec::new(),
                        locked: false,
                        banned: Vec::new(),
                    },
                );
                st.calls.by_code.insert(code, id);
                self.metrics
                    .calls_created
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.add_member(
                    &mut st,
                    id,
                    me,
                    &c.name,
                    c.static_pub,
                    c.eph_pub,
                    rtts,
                    c.reports_bound,
                    env_id,
                    now,
                )
            }
            Body::CallJoin(j) => {
                if let Err(e) = self.call_ok(key, env_id, now) {
                    return e;
                }
                if let Some(e) = self.cooldown(&mut self.st(), me.id.get(), env_id, now) {
                    return e;
                }
                if let Some(e) = self.call_abuse(me, env_id, now) {
                    return e;
                }
                if !self.static_ok(me, &j.static_pub) || j.eph_pub.len() != 32 {
                    return bad("call keys");
                }
                let mut st = self.st();
                let id = match CallId::try_from(j.call_id.as_slice()) {
                    Ok(id) if st.calls.by_id.contains_key(&id) => Some(id),
                    _ => parse_code(&j.code).and_then(|c| st.calls.by_code.get(&c).copied()),
                };
                let Some(id) = id else {
                    // Audit A8: a wrong code is a failed attempt (3 in 5 min ->
                    // cooldown), so codes cannot be guessed at the ops rate.
                    Hub::note_failure(&mut st, me.id.get(), now);
                    self.abuse.note_call_failure(me.id.get(), now);
                    self.metrics.join_failed("not_found");
                    return vec![encode_signaling(
                        env_id,
                        Body::CallEnded(sig::CallEnded {
                            call_id: j.call_id,
                            reason: "not found".into(),
                        }),
                    )];
                };
                let rtts: Vec<sig::NodeRtt> = j.node_rtts.into_iter().take(16).collect();
                self.add_member(
                    &mut st,
                    id,
                    me,
                    &j.name,
                    j.static_pub,
                    j.eph_pub,
                    rtts,
                    j.reports_bound,
                    env_id,
                    now,
                )
            }
            Body::CallLeave(_) => {
                let mut st = self.st();
                self.leave_call(&mut st, key, None);
                vec![]
            }
            Body::CallState(s) => {
                let mut st = self.st();
                let Some(id) = st.calls.by_route.get(&key).copied() else {
                    return vec![];
                };
                if let Some(m) = st
                    .calls
                    .by_id
                    .get_mut(&id)
                    .and_then(|c| c.members.iter_mut().find(|m| m.route == key))
                {
                    (m.muted, m.camera, m.screen) = (s.muted || m.hard_muted, s.camera, s.screen);
                    m.bound |= s.media_bound;
                }
                self.push_roster(&mut st, &id);
                vec![]
            }
            Body::CallInvite(i) => {
                if let Err(e) = self.call_ok(key, env_id, now) {
                    return e;
                }
                let Ok(target) = archdesk_proto::DeviceId::from_u32(i.target_id) else {
                    return bad("invalid target id");
                };
                let mut st = self.st();
                let Some(id) = st.calls.by_route.get(&key).copied() else {
                    return bad("not in a call");
                };
                let Some(c) = st.calls.by_id.get(&id) else {
                    return vec![];
                };
                let from_name = c
                    .members
                    .iter()
                    .find(|m| m.route == key)
                    .map(|m| m.name.clone())
                    .unwrap_or_default();
                let msg = encode_signaling(
                    0,
                    Body::CallInvited(sig::CallInvited {
                        call_id: id.to_vec(),
                        code: format_code(c.code),
                        from_id: me.id.get(),
                        from_name,
                        members: c.members.len() as u32,
                        names: c.members.iter().map(|m| m.name.clone()).collect(),
                    }),
                );
                // Only to live logins that can ring (window, its companion,
                // the notifier agent); never only to a headless service.
                let (ui, any) = Hub::ui_routes(&st, target.get());
                if !any {
                    tracing::info!(
                        target = target.get(),
                        "[calls] invite dropped (target offline)"
                    );
                    return vec![invite_state(&id, target.get(), INVITE_OFFLINE)];
                }
                if ui.is_empty() {
                    // The service still hears it (it logs it); nobody rings.
                    self.deliver(&mut st, target.get(), msg);
                    tracing::info!(
                        target = target.get(),
                        "[calls] invite dropped (no app: only a headless service is online)"
                    );
                    return vec![invite_state(&id, target.get(), INVITE_NO_APP)];
                }
                if let Some(c) = st.calls.by_id.get_mut(&id) {
                    c.invites.retain(|(t, _, _)| *t != target.get());
                    c.invites.push((target.get(), key, now));
                }
                let n = ui
                    .iter()
                    .filter(|r| self.deliver(&mut st, **r, msg.clone()))
                    .count();
                tracing::info!(
                    target = target.get(),
                    logins = n,
                    "[calls] invite delivered"
                );
                // 1.13: "ringing" only when a window / agent confirms it shows
                // the invitation (its CallInviteAnswer state 1); queued is not
                // ringing. Nothing delivered at all: no app.
                if n > 0 {
                    self.metrics.invite("delivered");
                    vec![]
                } else {
                    vec![invite_state(&id, target.get(), INVITE_NO_APP)]
                }
            }
            // 1.13: the invitee's window / agent shows it: tell the inviter.
            Body::CallInviteAnswer(a) if a.state == INVITE_RINGING => {
                let mut st = self.st();
                let Ok(cid) = CallId::try_from(a.call_id.as_slice()) else {
                    return vec![];
                };
                let inviter = st
                    .calls
                    .by_id
                    .get(&cid)
                    .and_then(|c| c.invites.iter().find(|(t, _, _)| *t == me.id.get()))
                    .map(|(_, r, _)| *r);
                if let Some(r) = inviter {
                    self.metrics.invite("ringing");
                    tracing::info!(target = me.id.get(), by = %me, "[calls] invite ringing (confirmed)");
                    self.deliver(&mut st, r, invite_state(&cid, me.id.get(), INVITE_RINGING));
                }
                vec![]
            }
            Body::CallInviteAnswer(a) => {
                let mut st = self.st();
                let msg = encode_signaling(
                    0,
                    Body::CallInviteAnswer(sig::CallInviteAnswer {
                        from_id: me.id.get(),
                        state: INVITE_ANSWER,
                        ..a.clone()
                    }),
                );
                if !a.accept {
                    self.metrics.invite("declined");
                }
                // Only to a member of that call; the invitation is settled.
                let cid = CallId::try_from(a.call_id.as_slice()).ok();
                if let Some(cid) = cid
                    && let Some(c) = st.calls.by_id.get_mut(&cid)
                {
                    let had = c.invites.len();
                    c.invites.retain(|(t, _, _)| *t != me.id.get());
                    if c.invites.len() != had {
                        self.settled_elsewhere(&mut st, &cid, me.id.get(), key);
                    }
                }
                let inviter = cid
                    .and_then(|id| st.calls.by_id.get(&id))
                    .and_then(|c| c.members.iter().find(|m| m.device == a.inviter_id))
                    .map(|m| m.route);
                if let Some(r) = inviter {
                    self.deliver(&mut st, r, msg);
                }
                vec![]
            }
            Body::CallKick(k) => {
                if let Err(e) = self.call_ok(key, env_id, now) {
                    return e;
                }
                let mut st = self.st();
                let Some(id) = st.calls.by_route.get(&key).copied() else {
                    return bad("not in a call");
                };
                let target = st.calls.by_id.get(&id).and_then(|c| {
                    let me_sender = c.members.iter().find(|m| m.route == key)?.sender;
                    (me_sender == c.creator)
                        .then(|| {
                            c.members
                                .iter()
                                .find(|m| u32::from(m.sender) == k.sender_id && m.route != key)
                        })
                        .flatten()
                        .map(|m| m.route)
                });
                match target {
                    Some(r) => {
                        self.leave_call(&mut st, r, Some("kicked"));
                        vec![]
                    }
                    None => vec![err(
                        env_id,
                        Code::Unauthorized,
                        Duration::ZERO,
                        "only the creator can remove",
                    )],
                }
            }
            Body::CallModerate(md) => {
                if let Err(e) = self.call_ok(key, env_id, now) {
                    return e;
                }
                let mut st = self.st();
                match self.moderate(&mut st, key, &md) {
                    Ok(()) => vec![],
                    Err(why) => vec![err(env_id, Code::Unauthorized, Duration::ZERO, why)],
                }
            }
            Body::CallSignal(s) => {
                if s.payload.len() > MAX_SIGNAL {
                    return bad("signal too large");
                }
                let mut st = self.st();
                let Some(id) = st.calls.by_route.get(&key).copied() else {
                    return vec![];
                };
                let Some(c) = st.calls.by_id.get(&id) else {
                    return vec![];
                };
                let from = c.members.iter().find(|m| m.route == key).map(|m| m.sender);
                let to = c
                    .members
                    .iter()
                    .find(|m| u32::from(m.sender) == s.to_sender)
                    .map(|m| m.route);
                if let (Some(from), Some(to)) = (from, to) {
                    let msg = encode_signaling(
                        0,
                        Body::CallSignal(sig::CallSignal {
                            call_id: id.to_vec(),
                            from_sender: u32::from(from),
                            to_sender: s.to_sender,
                            payload: s.payload,
                        }),
                    );
                    self.deliver(&mut st, to, msg);
                }
                vec![]
            }
            Body::CallNodeDown(d) => {
                if let Err(e) = self.call_ok(key, env_id, now) {
                    return e;
                }
                let mut st = self.st();
                let Some(id) = st.calls.by_route.get(&key).copied() else {
                    return vec![];
                };
                let Some(c) = st.calls.by_id.get(&id) else {
                    return vec![];
                };
                if c.node != d.node_id {
                    return vec![];
                }
                let me_sender = c.members.iter().find(|m| m.route == key).map(|m| m.sender);
                let members = c.members.len();
                let since = now.saturating_duration_since(c.last_move.unwrap_or(c.created));
                let all: Vec<Vec<sig::NodeRtt>> =
                    c.members.iter().map(|m| m.rtts.clone()).collect();
                let Some(c) = st.calls.by_id.get_mut(&id) else {
                    return vec![];
                };
                c.down.retain(|(_, n, t)| {
                    *n == d.node_id && now.saturating_duration_since(*t) < DOWN_WINDOW
                });
                if let Some(s) = me_sender
                    && !c.down.iter().any(|(x, _, _)| *x == s)
                {
                    c.down.push((s, d.node_id, now));
                }
                let reporters = c.down.len();
                let refs: Vec<&[sig::NodeRtt]> = all.iter().map(Vec::as_slice).collect();
                let best = self.pick_call_node(&st, &refs, Some(d.node_id), now);
                match move_decision(
                    MoveTrigger::NodeDown { reporters, members },
                    d.node_id,
                    None,
                    best,
                    since,
                ) {
                    Ok((node, why)) => {
                        st.node_dead_until.insert(d.node_id, now + NODE_DEAD_FOR);
                        self.move_call(&mut st, &id, node, now, why);
                    }
                    Err(why) => tracing::info!(
                        node = d.node_id,
                        reporters,
                        members,
                        why,
                        "[calls] node-down report: call stays"
                    ),
                }
                vec![]
            }
            _ => vec![],
        }
    }

    /// Members whose login is gone for good leave; old calls end.
    pub(super) fn sweep_calls(&self, st: &mut State, now: Instant) {
        let mut gone = Vec::new();
        let mut old = Vec::new();
        let mut half = Vec::new();
        let present = |st: &State, r: u32| st.online.contains_key(&r);
        let routes: Vec<(CallId, u32)> = st
            .calls
            .by_id
            .iter()
            .flat_map(|(id, c)| c.members.iter().map(move |m| (*id, m.route)))
            .collect();
        for (id, r) in routes {
            let here = present(st, r);
            if let Some(m) = st
                .calls
                .by_id
                .get_mut(&id)
                .and_then(|c| c.members.iter_mut().find(|m| m.route == r))
            {
                if m.reports_bound
                    && !m.bound
                    && now.saturating_duration_since(m.joined_at) >= HALF_OPEN
                {
                    half.push((r, m.device));
                } else if here {
                    m.away_since = None;
                } else {
                    let since = *m.away_since.get_or_insert(now);
                    if now.saturating_duration_since(since) >= MEMBER_AWAY {
                        gone.push(r);
                    }
                }
            }
        }
        // Half-open members (never bound media): removed, counted as a failed
        // attempt of that device (cooldown after repeated ones).
        for (r, device) in half {
            tracing::info!(
                device,
                "[calls] half-open member removed (no media bound in 30 s)"
            );
            self.metrics
                .calls_half_open_removed
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Hub::note_failure(st, device, now);
            self.metrics.join_failed("media_not_connected");
            self.leave_call(st, r, Some("media not connected"));
        }
        // Unanswered invitations expire: the inviter hears "missed", the
        // invitee's notification closes.
        let mut expired = Vec::new();
        for (id, c) in st.calls.by_id.iter_mut() {
            c.invites.retain(|(t, r, at)| {
                let keep = now.saturating_duration_since(*at) < INVITE_TTL;
                if !keep {
                    expired.push((*id, *t, *r));
                }
                keep
            });
        }
        for (id, t, r) in expired {
            self.metrics.invite("expired");
            self.deliver(st, r, invite_state(&id, t, INVITE_EXPIRED));
            let w = encode_signaling(
                0,
                Body::CallInviteAnswer(sig::CallInviteAnswer {
                    call_id: id.to_vec(),
                    state: INVITE_WITHDRAWN,
                    ..Default::default()
                }),
            );
            let (ui, _) = Hub::ui_routes(st, t);
            for r in ui {
                self.deliver(st, r, w.clone());
            }
        }
        for c in st.calls.by_id.values() {
            if now.saturating_duration_since(c.created) >= MAX_CALL_AGE {
                old.extend(c.members.iter().map(|m| m.route));
            }
        }
        for r in gone {
            self.leave_call(st, r, None);
        }
        for r in old {
            self.leave_call(st, r, Some("ended"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No flapping: a healthy node is kept on joins; a dead one is left only
    /// on a majority report; never right after a move; no other node = stay.
    #[test]
    fn node_move_policy_is_stable() {
        let s = Duration::from_secs;
        let best = Some((1, 50.0));
        // Both healthy (cheaper elsewhere or not): stays.
        assert!(move_decision(MoveTrigger::Join, 0, Some(400.0), best, s(600)).is_err());
        assert!(move_decision(MoveTrigger::Join, 0, Some(40.0), best, s(600)).is_err());
        // Current unusable on a join: moves (not right after a move).
        assert_eq!(
            move_decision(MoveTrigger::Join, 0, None, best, s(30)).map(|x| x.0),
            Ok(1)
        );
        assert!(move_decision(MoveTrigger::Join, 0, None, best, s(2)).is_err());
        // Node down: more than half of the members must report it.
        let nd = |r, m| MoveTrigger::NodeDown {
            reporters: r,
            members: m,
        };
        assert!(
            move_decision(nd(1, 3), 0, None, best, s(30)).is_err(),
            "minority"
        );
        assert_eq!(
            move_decision(nd(2, 3), 0, None, best, s(30)).map(|x| x.0),
            Ok(1)
        );
        assert_eq!(
            move_decision(nd(1, 1), 0, None, best, s(30)).map(|x| x.0),
            Ok(1)
        );
        assert!(
            move_decision(nd(2, 2), 0, None, best, s(5)).is_err(),
            "just moved"
        );
        // Nowhere to go.
        assert!(move_decision(nd(2, 2), 0, None, None, s(30)).is_err());
        assert!(move_decision(nd(2, 2), 1, None, Some((1, 9.0)), s(30)).is_err());
    }
    #[test]
    fn codes() {
        assert_eq!(parse_code("482 913"), Some(482_913));
        assert_eq!(parse_code("482-913"), Some(482_913));
        assert_eq!(parse_code("48291"), None);
        assert_eq!(parse_code("48a913"), None);
        assert_eq!(format_code(482_913), "482 913");
        assert_eq!(format_code(100_001), "100 001");
    }
}
