//! Prometheus text metrics served on the loopback admin listener (`127.0.0.1:8951`).

use std::fmt::Write;
use std::sync::atomic::{AtomicU64, Ordering};

use archdesk_proto::signaling::SessionReport;
use archdesk_proto::signaling::session_report::Path;

/// Fixed NAT label set (bounded metric cardinality).
const NATS: [&str; 5] = ["unknown", "open", "eim", "edm", "no-udp"];

fn nat_index(s: &str) -> usize {
    NATS.iter().position(|n| *n == s).unwrap_or(0)
}

#[derive(Default)]
pub struct Metrics {
    pub registrations_new: AtomicU64,
    pub registrations_existing: AtomicU64,
    pub registrations_rejected: AtomicU64,
    pub logins: AtomicU64,
    pub logins_resumed: AtomicU64,
    pub auth_failures: AtomicU64,
    pub connect_requests: AtomicU64,
    pub calls_created: AtomicU64,
    /// Call members removed because they never bound media (half-open).
    pub calls_half_open_removed: AtomicU64,
    /// Create / join refused during a failed-attempt cooldown.
    pub calls_cooldown: AtomicU64,
    /// Call media node moves by reason (`MOVE_REASONS`).
    pub calls_node_moves: [AtomicU64; 2],
    /// Failed call joins / creates by stage (`JOIN_STAGES`).
    pub calls_joins_failed: [AtomicU64; 6],
    /// Invitations: delivered, ringing (confirmed), expired, declined.
    pub invites: [AtomicU64; 4],
    pub connect_answers: AtomicU64,
    pub connect_rejects: AtomicU64,
    pub connect_offline: AtomicU64,
    pub candidates: AtomicU64,
    pub rate_limited: AtomicU64,
    pub slow_disconnects: AtomicU64,
    pub ws_open: AtomicU64,
    reports: [AtomicU64; 5],
    /// Sessions that tried / formed a direct path, by (local, remote) NAT of the reporter.
    p2p_attempts: [[AtomicU64; 5]; 5],
    p2p_success: [[AtomicU64; 5]; 5],
}

pub const MOVE_REASONS: [&str; 2] = ["node_down", "unusable"];
pub const JOIN_STAGES: [&str; 6] = [
    "not_found",
    "full",
    "locked",
    "banned",
    "cooldown",
    "media_not_connected",
];
pub const INVITE_KINDS: [&str; 4] = ["delivered", "ringing", "expired", "declined"];

fn bump(list: &[&str], arr: &[AtomicU64], key: &str) {
    if let Some(i) = list.iter().position(|k| *k == key) {
        arr[i].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Metrics {
    pub fn node_move(&self, reason: &str) {
        bump(&MOVE_REASONS, &self.calls_node_moves, reason);
    }
    pub fn join_failed(&self, stage: &str) {
        bump(&JOIN_STAGES, &self.calls_joins_failed, stage);
    }
    pub fn invite(&self, kind: &str) {
        bump(&INVITE_KINDS, &self.invites, kind);
    }
}

impl Metrics {
    pub fn report(&self, path: Path) {
        let i = (path as usize).min(4);
        self.reports[i].fetch_add(1, Ordering::Relaxed);
    }

    pub fn report_nat(&self, r: &SessionReport) {
        if r.nat_local.is_empty() && r.nat_remote.is_empty() {
            return; // pre-1.5 client
        }
        let (a, b) = (nat_index(&r.nat_local), nat_index(&r.nat_remote));
        self.p2p_attempts[a][b].fetch_add(1, Ordering::Relaxed);
        if r.direct_ms > 0 {
            self.p2p_success[a][b].fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Renders all counters plus the given gauges.
    pub fn render(&self, online: usize, sessions: usize, devices: u64) -> String {
        let c = |a: &AtomicU64| a.load(Ordering::Relaxed);
        let mut s = String::with_capacity(2048);
        let mut line = |name: &str, kind: &str, v: u64| {
            let _ = writeln!(s, "# TYPE archdesk_{name} {kind}\narchdesk_{name} {v}");
        };
        line("online_devices", "gauge", online as u64);
        line("signaling_sessions", "gauge", sessions as u64);
        line("registered_devices", "gauge", devices);
        line("ws_connections", "gauge", c(&self.ws_open));
        line(
            "registrations_new_total",
            "counter",
            c(&self.registrations_new),
        );
        line(
            "registrations_existing_total",
            "counter",
            c(&self.registrations_existing),
        );
        line(
            "registrations_rejected_total",
            "counter",
            c(&self.registrations_rejected),
        );
        line("logins_total", "counter", c(&self.logins));
        line("logins_resumed_total", "counter", c(&self.logins_resumed));
        line("auth_failures_total", "counter", c(&self.auth_failures));
        line(
            "connect_requests_total",
            "counter",
            c(&self.connect_requests),
        );
        line("connect_answers_total", "counter", c(&self.connect_answers));
        line("connect_rejects_total", "counter", c(&self.connect_rejects));
        line("connect_offline_total", "counter", c(&self.connect_offline));
        line(
            "calls_half_open_removed_total",
            "counter",
            c(&self.calls_half_open_removed),
        );
        line("calls_cooldown_total", "counter", c(&self.calls_cooldown));
        line("candidate_updates_total", "counter", c(&self.candidates));
        line("rate_limited_total", "counter", c(&self.rate_limited));
        line(
            "slow_disconnects_total",
            "counter",
            c(&self.slow_disconnects),
        );
        for (name, keys, arr, label) in [
            (
                "calls_node_moves_total",
                &MOVE_REASONS[..],
                &self.calls_node_moves[..],
                "reason",
            ),
            (
                "calls_joins_failed_total",
                &JOIN_STAGES[..],
                &self.calls_joins_failed[..],
                "stage",
            ),
        ] {
            let _ = writeln!(s, "# TYPE archdesk_{name} counter");
            for (k, v) in keys.iter().zip(arr) {
                let _ = writeln!(s, "archdesk_{name}{{{label}=\"{k}\"}} {}", c(v));
            }
        }
        for (k, v) in INVITE_KINDS.iter().zip(&self.invites) {
            let _ = writeln!(
                s,
                "# TYPE archdesk_invites_{k}_total counter\narchdesk_invites_{k}_total {}",
                c(v)
            );
        }
        let _ = writeln!(s, "# TYPE archdesk_session_reports_total counter");
        for (i, p) in ["unknown", "lan", "p2p", "relay_udp", "relay_wss"]
            .iter()
            .enumerate()
        {
            let _ = writeln!(
                s,
                "archdesk_session_reports_total{{path=\"{p}\"}} {}",
                c(&self.reports[i])
            );
        }
        for (name, m) in [
            ("p2p_attempts_total", &self.p2p_attempts),
            ("p2p_success_total", &self.p2p_success),
        ] {
            let _ = writeln!(s, "# TYPE archdesk_{name} counter");
            for (i, a) in NATS.iter().enumerate() {
                for (j, b) in NATS.iter().enumerate() {
                    let v = c(&m[i][j]);
                    if v > 0 {
                        let _ = writeln!(s, "archdesk_{name}{{nat_pair=\"{a}/{b}\"}} {v}");
                    }
                }
            }
        }
        s
    }
}
