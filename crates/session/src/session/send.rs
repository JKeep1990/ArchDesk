//! Packet sending: path choice, relay/direct transport, inner, control and bulk channels.

use super::*;

impl Session {
    pub(super) fn udp_send(&mut self, to: SocketAddr, p: &[u8]) {
        self.udp_send_on(MAIN_SOCK, to, p);
    }

    pub(super) fn udp_send_on(&mut self, sock: usize, to: SocketAddr, p: &[u8]) {
        if let Some(Some(s)) = self.socks.get(sock) {
            let _ = s.send_to(p, to);
        }
        self.udp_last_tx = Instant::now();
    }

    /// Seals `plain` and sends it over one specific direct pair.
    pub(super) fn send_inner_on(&mut self, sock: usize, to: SocketAddr, plain: &[u8]) {
        let Some(t) = self.tunnel.as_mut() else {
            return;
        };
        let p = t.seal(self.conn, plain);
        self.udp_send_on(sock, to, &p);
    }

    pub(super) fn path_challenge(&mut self, sock: usize, to: SocketAddr, kind: u8, nonce: u64) {
        let mut b = vec![CH_PATH, kind];
        b.extend_from_slice(&nonce.to_le_bytes());
        self.send_inner_on(sock, to, &b);
    }

    pub(super) fn verified_direct(
        &self,
        now: Instant,
    ) -> Option<(usize, SocketAddr, ice::PairKind)> {
        self.agent.best_within(now, self.direct_window())
    }

    /// Silence after which a verified direct pair counts as dead: 1 s, or
    /// 2 x the pair's RTT on slow paths (at most 3 s).
    pub(super) fn direct_window(&self) -> Duration {
        let s = self.agent.best_pair_srtt().unwrap_or(0);
        Duration::from_millis(u64::from(s) * 2).clamp(DIRECT_ALIVE, DIRECT_ALIVE_MAX)
    }

    /// Baseline RTT: minimum over [`BASE_RTT_WINDOW`] on the current path.
    pub(super) fn base_rtt(&self) -> u32 {
        self.base_win
            .iter()
            .map(|x| x.1)
            .min()
            .unwrap_or_else(|| self.min_rtt())
    }

    /// Our candidates + NAT info for the peer; `punch_in_ms` > 0 starts round `round`.
    pub(super) fn send_offer(&mut self, round: u32, punch_in_ms: u32, reply: bool) {
        let offer = peer::PathOffer {
            round,
            candidates: self.local_cands.iter().map(|a| a.to_string()).collect(),
            nat: Some(self.nat.to_proto()),
            punch_in_ms,
            reply,
        };
        self.send_ctrl(Pb::PathOffer(offer));
    }

    pub(super) fn on_offer(&mut self, o: peer::PathOffer, now: Instant) {
        if !self.allowed(PathKind::Direct) {
            return;
        }
        let addrs = crate::net::parse_addrs(o.candidates.iter().map(String::as_str));
        let before = self.agent.pairs().len();
        self.agent.add_remote(&addrs);
        if let Some(n) = &o.nat {
            let s = NatSummary::from_proto(n);
            self.remote_nat_label = crate::net::mapping_label(s.mapping);
            self.agent.set_remote_nat(s);
        }
        tracing::info!(
            round = o.round,
            punch_in_ms = o.punch_in_ms,
            remote_nat = self.remote_nat_label,
            candidates = ?addrs,
            "path offer"
        );
        if self.agent.impossible() {
            tracing::info!("{}", ice::IMPOSSIBLE);
            self.report_transport(now);
            return;
        }
        if o.punch_in_ms > 0 {
            // Start when the peer does: it started counting when it sent the offer.
            let wait =
                u64::from(o.punch_in_ms.min(5000)).saturating_sub(u64::from(self.rtt_ms / 2));
            self.agent
                .start_round(o.round, now + Duration::from_millis(wait));
        } else if self.cfg.role == Role::Controller
            && (self.agent.pairs().len() > before || o.reply)
            && self.verified_direct(now).is_none()
        {
            self.agent.soon(now);
        }
        if !o.reply && o.punch_in_ms == 0 && self.cfg.role == Role::Host {
            self.send_offer(0, 0, true);
        }
    }

    /// Emits the transport report (logs + UI/CLI event).
    pub(super) fn report_transport(&mut self, now: Instant) {
        let path = self.current_path();
        let direct = self.verified_direct(now).map(|(_, a, k)| (a, k.as_str()));
        let fail = if direct.is_some() {
            String::new()
        } else if !self.allowed(PathKind::Direct) {
            if self.cfg.p2p {
                format!("direct path disabled (--force-path {})", path.as_str())
            } else {
                "direct path disabled ([network] p2p = off)".into()
            }
        } else {
            self.agent.fail_reason.clone()
        };
        let r = TransportReport {
            path,
            direct,
            nat_local: self.nat.label(),
            nat_remote: self.remote_nat_label,
            direct_ms: self.direct_ms,
            fail,
            switches: self.switches,
            probes: self.agent.probes_total,
            round: self.agent.round(),
            table: self.agent.table(now),
        };
        tracing::info!(
            path = path.as_str(),
            direct = ?r.direct,
            nat_local = r.nat_local,
            nat_remote = r.nat_remote,
            direct_ms = ?r.direct_ms,
            fail = %r.fail,
            switches = r.switches,
            probes = r.probes,
            round = r.round,
            "transport"
        );
        self.reported_fail.clone_from(&r.fail);
        self.emit(SessionEvent::Transport(r));
    }

    /// Non-blocking: a writer thread owns the (blocking) WebSocket send; a full
    /// queue drops the packet (video recovers via keyframe, control via ARQ).
    pub(super) fn ws_send(&mut self, p: &[u8]) {
        if let Some(tx) = &self.ws_tx {
            if self.ws_pending.load(Ordering::Relaxed) >= WS_QUEUE {
                self.ws_dropped += 1;
            } else {
                self.ws_pending.fetch_add(1, Ordering::Relaxed);
                if tx.try_send(p.to_vec()).is_err() {
                    self.ws_pending.fetch_sub(1, Ordering::Relaxed);
                    self.ws_dropped += 1;
                }
            }
        }
        self.ws_last_tx = Instant::now();
    }

    pub(super) fn path_up(&self, k: PathKind, now: Instant) -> bool {
        match k {
            PathKind::Direct => self.verified_direct(now).is_some(),
            // Bind replies arrive every 5 s even when the peer sends on another path.
            PathKind::RelayUdp => {
                self.relay_bound
                    && self
                        .relay_rx
                        .is_some_and(|t| now.saturating_duration_since(t) < RELAY_ALIVE)
            }
            PathKind::RelayWs => self.ws.is_some(),
        }
    }

    /// Best usable path: P2P (once [`crate::pathsel`] chose it) > UDP relay >
    /// WebSocket relay > P2P (nothing else up). Only the forced one if set.
    pub(super) fn best_path(&self, now: Instant) -> Option<PathKind> {
        let direct = self.allowed(PathKind::Direct) && self.path_up(PathKind::Direct, now);
        if direct && self.sel.on_direct() {
            return Some(PathKind::Direct);
        }
        [PathKind::RelayUdp, PathKind::RelayWs]
            .into_iter()
            .find(|k| self.allowed(*k) && self.path_up(*k, now))
            .or(direct.then_some(PathKind::Direct))
    }

    pub(super) fn relay_up(&self, now: Instant) -> bool {
        [PathKind::RelayUdp, PathKind::RelayWs]
            .into_iter()
            .any(|k| self.allowed(k) && self.path_up(k, now))
    }

    pub(super) fn send_via(&mut self, k: PathKind, p: &[u8]) {
        match k {
            PathKind::Direct => {
                let target = self
                    .verified_direct(Instant::now())
                    .map(|(s, a, _)| (s, a))
                    .or(self.direct)
                    .or_else(|| self.agent.best_succeeded());
                if let Some((s, a)) = target {
                    self.direct = Some((s, a));
                    self.udp_send_on(s, a, p);
                    self.direct_last_tx = Instant::now();
                }
            }
            PathKind::RelayUdp => {
                if let Some(r) = self.relay_addr {
                    self.udp_send(r, p);
                }
            }
            PathKind::RelayWs => {
                if self.ws.is_some() {
                    self.ws_send(p);
                }
            }
        }
    }

    /// Sends an outer packet on the best live path, or on every allowed path when none is confirmed.
    pub(super) fn send_raw(&mut self, p: &[u8]) {
        if let Some(k) = self.best_path(Instant::now()) {
            return self.send_via(k, p);
        }
        for k in [PathKind::Direct, PathKind::RelayUdp, PathKind::RelayWs] {
            if self.allowed(k) {
                self.send_via(k, p);
            }
        }
    }

    pub(super) fn current_path(&self) -> PathKind {
        self.best_path(Instant::now())
            .or(self.cfg.force_path)
            .unwrap_or(PathKind::RelayWs)
    }
    pub(super) fn send_inner(&mut self, plain: &[u8]) {
        let Some(t) = self.tunnel.as_mut() else {
            return;
        };
        let p = t.seal(self.conn, plain);
        self.bytes_sec += p.len() as u64;
        self.send_raw(&p);
    }

    pub(super) fn emit(&self, e: SessionEvent) {
        if let Some(cb) = &self.cfg.on_event {
            cb(e.clone());
        }
        if let Some(v) = &self.viewer_tx {
            let _ = v.send(ViewerMsg::Event(e));
        }
    }

    pub(super) fn send_bulk(&mut self, body: Pb) {
        let msg = PeerMessage { body: Some(body) }.encode_to_vec();
        if msg.len() > MAX_INNER - 5 {
            tracing::warn!(len = msg.len(), "bulk message too large, dropped");
            return;
        }
        for p in self.arq_bs.push(&msg, Instant::now()) {
            self.send_inner(&p);
        }
        self.flow
            .bulk_in_flight
            .store(self.arq_bs.in_flight(), Ordering::Relaxed);
    }

    /// Starts the files/clipboard worker once the session is active.
    pub(super) fn start_files(&mut self) {
        if self.files_tx.is_some() {
            return;
        }
        let cap = self.bulk_cap();
        self.flow.rate_kbps.store(cap.min(2000), Ordering::Relaxed);
        let tx = self.tx.clone();
        let tx2 = self.tx.clone();
        let host = self.cfg.role == Role::Host;
        self.files_tx = Some(xfer::spawn(
            host,
            if host {
                self.cfg.host_policy.clone()
            } else {
                None
            },
            self.cfg.clip,
            Arc::clone(&self.flow),
            Box::new(move |o| tx.send(Ev::FilesOut(o)).is_ok()),
            Arc::new(move |e| {
                let _ = tx2.send(Ev::FilesEvent(e));
            }),
        ));
    }

    /// Bulk limit: the configured one, else by path (a relay is shared with
    /// other sessions; a direct path may use a LAN fully, the budget still
    /// follows its RTT and loss).
    fn bulk_cap(&self) -> u32 {
        match (self.cfg.bulk_kbps, self.current_path()) {
            (0, PathKind::Direct) => 300_000,
            (0, _) => 20_000,
            (k, _) => k,
        }
    }

    /// Bulk budget: grows while the bulk round trip stays near its minimum,
    /// shrinks fast when it grows (queueing) or video reports congestion.
    pub(super) fn adapt_bulk(&mut self, now: Instant) {
        if now.saturating_duration_since(self.last_bulk_adapt) < Duration::from_millis(250) {
            return;
        }
        self.last_bulk_adapt = now;
        let cap = self.bulk_cap();
        let rate = self.flow.rate_kbps.load(Ordering::Relaxed).min(cap);
        let (fresh, resent) = self.arq_bs.take_loss();
        let Some(rtt) = self.arq_bs.rtt() else { return };
        let min = self.bulk_rtt_min.map_or(rtt, |m| m.min(rtt));
        self.bulk_rtt_min = Some(min);
        // A path with small buffers drops instead of queueing: > 5 % resent.
        let congested = rtt > min + Duration::from_millis(60)
            || self.last_queue_ms > 60
            || (resent > 3 && resent * 20 > fresh + resent);
        let next = if congested {
            (rate * 7 / 10).max(200)
        } else if self.arq_bs.in_flight() > 0 {
            (rate + rate / 10 + 50).min(cap)
        } else {
            rate
        };
        self.flow.rate_kbps.store(next, Ordering::Relaxed);
    }

    pub(super) fn send_ctrl(&mut self, body: Pb) {
        let msg = PeerMessage { body: Some(body) }.encode_to_vec();
        if msg.len() > MAX_INNER - 5 {
            tracing::warn!(len = msg.len(), "control message too large, dropped");
            return;
        }
        for p in self.arq_s.push(&msg, Instant::now()) {
            self.send_inner(&p);
        }
    }
}
