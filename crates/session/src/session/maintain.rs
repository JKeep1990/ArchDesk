//! Periodic path maintenance: keepalives, direct-path upkeep, NAT mapping changes.

use super::*;

impl Session {
    /// Path maintenance: relay binds, P2P checks, WS relay, keepalives.
    pub(super) fn maintain(&mut self, now: Instant) {
        // UDP relay bind: fast until bound, then every 5 s (NAT keepalive + rebinding).
        if let (Some(r), Some(rp)) = (self.relay_addr, self.cfg.relay.clone())
            && self.allowed(PathKind::RelayUdp)
        {
            // Bound: every 5 s (NAT keepalive). Not bound yet: fast. While
            // reconnecting (peer silent, maybe a new network): 1, 2, 4, 8,
            // 15 s, so a host that comes back on a new IP re-binds and the
            // relay routes to its new address.
            let every = if self.reconnecting {
                rebind_backoff(self.rebind_attempt)
            } else if self.relay_bound {
                Duration::from_secs(5)
            } else {
                Duration::from_millis(300)
            };
            if self
                .last_bind
                .is_none_or(|t| now.saturating_duration_since(t) >= every)
            {
                self.last_bind = Some(now);
                if self.reconnecting {
                    self.rebind_attempt += 1;
                }
                // A relay-only node's allocation is created by the ticket;
                // after that (and on the own relay) binds prove the side's
                // key (BIND_AUTH, growing counter) when the server gave one.
                let ctr = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as u64);
                let b = match (&rp.ticket, rp.bind_key) {
                    (Some(t), _) if !self.relay_bound => {
                        archdesk_proto::nodes::bind_ticket(t, self.side())
                    }
                    (_, Some(k)) => {
                        archdesk_proto::nodes::bind_auth(&k, &rp.token, self.side(), ctr)
                    }
                    (Some(t), None) => archdesk_proto::nodes::bind_ticket(t, self.side()),
                    (None, None) => rw::bind(&rp.token, self.side()),
                };
                self.udp_send(r, &b);
            }
        }
        // The relay node died (bound before, no BIND reply within the relay
        // liveness window, no direct path): report it once so the app re-allocates.
        // Slow paths (VPN, ~1 s RTT) stall for seconds without the node
        // being dead: the window grows with the reconnect limit.
        let relay_dead_after = RELAY_ALIVE.max(self.reconnect_limit() * 2);
        if self.relay_bound
            && !self.relay_down_sent
            && self.verified_direct(now).is_none()
            && self
                .relay_rx
                .is_some_and(|t| now.saturating_duration_since(t) > relay_dead_after)
        {
            self.relay_down_sent = true;
            let node_id = self.cfg.relay.as_ref().map_or(0, |r| r.node_id);
            tracing::warn!(node_id, "relay node not answering: asking for another one");
            self.emit(SessionEvent::RelayDown { node_id });
        }
        if self.allowed(PathKind::Direct) {
            self.maintain_direct(now);
        }
        // WS relay: when forced, or when nothing else confirmed after 1.5 s.
        let udp_ok = self.verified_direct(now).is_some()
            || (self.relay_bound && Self::alive(self.relay_rx, now));
        let want_ws = self.allowed(PathKind::RelayWs)
            && (self.cfg.force_path == Some(PathKind::RelayWs) || !udp_ok || self.reconnecting);
        if want_ws
            && self.ws.is_none()
            && !self.ws_connecting
            && now >= self.ws_next_try
            && let (Some(url), Some(conn)) = (
                self.cfg.relay.as_ref().and_then(|r| r.ws_url.clone()),
                self.cfg.ws_connect.clone(),
            )
        {
            self.ws_connecting = true;
            self.ws_next_try = now + Duration::from_secs(3);
            let tx = self.tx.clone();
            let stop = Arc::clone(&self.stop);
            let _ =
                std::thread::Builder::new()
                    .name("session-ws".into())
                    .spawn(move || match conn(&url) {
                        Ok(link) => {
                            if tx.send(Ev::WsUp(Arc::clone(&link))).is_err() {
                                return;
                            }
                            while !stop.load(Ordering::Relaxed) {
                                match link.recv() {
                                    Ok(Some(b)) => {
                                        let a = SocketAddr::from(([0, 0, 0, 0], 0));
                                        if tx
                                            .send(Ev::Net(
                                                PathKind::RelayWs,
                                                MAIN_SOCK,
                                                a,
                                                b,
                                                Instant::now(),
                                            ))
                                            .is_err()
                                        {
                                            return;
                                        }
                                    }
                                    _ => break,
                                }
                            }
                            link.close();
                            let _ = tx.send(Ev::WsDown);
                        }
                        Err(e) => {
                            tracing::info!(error = %e, "WebSocket relay unavailable");
                            let _ = tx.send(Ev::WsDown);
                        }
                    });
        }
        if self.ws.is_some() && now.saturating_duration_since(self.ws_last_tx) >= WS_KEEPALIVE {
            self.ws_send(&[0]); // ignored by the relay, resets its idle timer
        }
    }

    /// Connectivity checks, agreed rounds, keepalive and mapping re-gathering.
    pub(super) fn maintain_direct(&mut self, now: Instant) {
        let window = self.direct_window();
        for p in self.agent.poll(now, window) {
            let nonce = u64::from_le_bytes(crate::net::rand8());
            self.agent.note_check(p.sock, p.to, nonce);
            let c = wire::check(CHECK, self.conn, nonce, &self.cfg.session_token);
            self.udp_send_on(p.sock, p.to, &c);
        }
        // Prove answered pairs with the session keys: a sealed challenge sent
        // TO the address must come back with its nonce (return routability).
        if self.tunnel.is_some() {
            for (s, a, n) in self.agent.to_challenge(now, window) {
                self.path_challenge(s, a, 0, n);
            }
            // RTT of the best verified pair (confirmation before a switch,
            // and it keeps the pair alive while we use the relay).
            let lan_like = self.verified_direct(now).is_some_and(|(s, a, k)| {
                k == ice::PairKind::Lan
                    && self
                        .agent
                        .pair_rtt(s, a)
                        .is_none_or(|r| r.0 <= crate::pathsel::LAN_RTT_MS)
            });
            let every = if self.sel.on_direct() {
                MEASURE_ON_DIRECT
            } else if lan_like && self.sel.held(now).is_none() {
                MEASURE_LAN_ON_RELAY
            } else {
                MEASURE_ON_RELAY
            };
            if let Some((s, a, n)) = self.agent.measure(now, window, every) {
                self.path_challenge(s, a, 0, n);
            }
        }
        // The controller coordinates rounds (simultaneous open): offer, then both punch.
        if self.cfg.role == Role::Controller
            && self.phase == Phase::Active
            && let Some(round) = self.agent.round_due(now)
        {
            self.send_offer(round, PUNCH_IN_MS, false);
            self.agent
                .start_round(round, now + Duration::from_millis(u64::from(PUNCH_IN_MS)));
        }
        // Keepalive on the direct pair in use: holds the NAT mappings (10 s).
        if let Some((s, a, _)) = self.verified_direct(now)
            && now.saturating_duration_since(self.direct_last_tx) >= UDP_KEEPALIVE
        {
            self.direct_last_tx = now;
            let c = wire::check(CHECK, self.conn, 0, &self.cfg.session_token);
            self.udp_send_on(s, a, &c);
        }
        // Re-learn our mapping (it may change: CGNAT timeout, network switch).
        let every = if self.reconnecting {
            Duration::from_secs(3)
        } else {
            REGATHER
        };
        if let Some(rv) = self.rendezvous
            && now.saturating_duration_since(self.last_regather) >= every
        {
            self.last_regather = now;
            self.regather_nonce = u64::from_le_bytes(crate::net::rand8());
            self.udp_send(rv.main, &rw::probe(self.regather_nonce));
        }
    }

    pub(super) fn on_mapping(&mut self, mapped: SocketAddr, now: Instant) {
        if self.nat.mapped == Some(mapped) {
            return;
        }
        tracing::info!(old = ?self.nat.mapped, new = %mapped, "NAT mapping changed: re-checking");
        if let Some(old) = self.nat.mapped {
            self.local_cands.retain(|a| *a != old);
        }
        self.nat.mapped = Some(mapped);
        self.agent.local.srflx_ip = Some(mapped.ip());
        if !self.local_cands.contains(&mapped) {
            self.local_cands.push(mapped);
        }
        if self.phase == Phase::Active && self.allowed(PathKind::Direct) {
            match self.cfg.role {
                Role::Controller => self.agent.soon(now),
                Role::Host => self.send_offer(0, 0, false),
            }
        }
    }

    // ------------------------------------------------------------ handshake
}
