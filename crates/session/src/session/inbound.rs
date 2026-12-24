//! Inbound packets: RTT samples, pacer, outer packets from the network, inner channels.

use super::*;

impl Session {
    /// RTT sample: smoothed RTT and a 30 s minimum (the path's baseline).
    pub(super) fn on_rtt(&mut self, rtt: u32, now: Instant) {
        self.srtt_ms = if self.srtt_ms == 0 {
            rtt
        } else {
            (self.srtt_ms * 7 + rtt) / 8
        };
        self.rtt_win.push_back((now, rtt));
        while self
            .rtt_win
            .front()
            .is_some_and(|(t, _)| now.saturating_duration_since(*t) > Duration::from_secs(30))
        {
            self.rtt_win.pop_front();
        }
        self.base_win.push_back((now, rtt));
        while self
            .base_win
            .front()
            .is_some_and(|(t, _)| now.saturating_duration_since(*t) > BASE_RTT_WINDOW)
        {
            self.base_win.pop_front();
        }
        // Retransmission timers follow the path RTT (a 1 s+ path must not
        // get every control message resent every 2 s into its queue).
        self.arq_s.set_rtt_hint(self.srtt_ms);
        self.arq_bs.set_rtt_hint(self.srtt_ms);
    }

    /// Silence that shows "reconnecting" ([`reconnect_after_rtt`]).
    pub(super) fn reconnect_limit(&self) -> Duration {
        reconnect_after_rtt(self.srtt_ms, self.min_rtt())
    }

    pub(super) fn min_rtt(&self) -> u32 {
        self.rtt_win
            .iter()
            .map(|x| x.1)
            .min()
            .unwrap_or(self.rtt_ms)
    }

    /// Host -> controller, once a second: effective target, measured encoder
    /// output and the reason of the last rate change (`[CH_RATE][target][enc][reason]`).
    pub(super) fn send_rate_report(&mut self) {
        let mut p = vec![CH_RATE];
        p.extend_from_slice(&self.rate.target.to_le_bytes());
        p.extend_from_slice(&self.enc_kbps.to_le_bytes());
        let r = self.rate.reason.as_bytes();
        p.extend_from_slice(&r[..r.len().min(60)]);
        self.send_inner(&p);
    }

    /// Sends queued video fragments within the pacing budget.
    pub(super) fn drain_pacer(&mut self, now: Instant) {
        let rate = pace_bytes_per_ms(self.rate.target);
        let dt = now.saturating_duration_since(self.pace_at).as_secs_f64() * 1000.0;
        self.pace_at = now;
        // Burst allowance: ~16 KB or 10 ms worth, whichever is larger.
        let cap = (rate * 10.0).max(16_000.0);
        self.pace_tokens = (self.pace_tokens + dt * rate).min(cap);
        while let Some(len) = self.pacer.front().map(Vec::len) {
            if self.pace_tokens < len as f64 {
                break;
            }
            let mut p = self.pacer.pop_front().expect("front");
            self.pace_tokens -= len as f64;
            // Stamp the real send time: the receiver's queueing estimate must
            // not count our own pacing.
            if p.len() >= 14 {
                p[10..14].copy_from_slice(&self.now_ms().to_le_bytes());
            }
            self.send_inner(&p);
        }
        if self.pacer.is_empty() {
            // Sent: the media thread may produce the next frame(s).
            for _ in 0..std::mem::take(&mut self.gate_pending) {
                self.gate.done();
            }
        }
    }

    pub(super) fn ping(&mut self) {
        self.last_ping = Instant::now();
        self.ping_wait.get_or_insert(self.last_ping);
        let mut p = vec![CH_PING];
        p.extend_from_slice(&(self.t0.elapsed().as_micros() as u64).to_le_bytes());
        self.send_inner(&p);
    }

    // ------------------------------------------------------------- inbound

    pub(super) fn on_net(
        &mut self,
        kind: PathKind,
        sock: usize,
        from: SocketAddr,
        p: Vec<u8>,
    ) -> Result<(), String> {
        let now = Instant::now();
        let Some(&t) = p.first() else { return Ok(()) };
        if t == rw::PROBE_REPLY && sock == MAIN_SOCK {
            if let Some(rv) = self.rendezvous
                && from == rv.main
                && let Some((n, mapped, _)) = rw::parse_probe_reply(&p)
                && n == self.regather_nonce
            {
                self.on_mapping(mapped, now);
            }
            return Ok(());
        }
        if kind == PathKind::RelayUdp || kind == PathKind::RelayWs {
            if t == rw::BIND_REPLY {
                if let Some((_, st)) = rw::parse_bind_reply(&p) {
                    match st {
                        rw::BindStatus::Ok => {
                            if kind == PathKind::RelayUdp {
                                self.relay_bound = true;
                                self.relay_rx = Some(now);
                            } else {
                                self.ws_rx = Some(now);
                            }
                        }
                        rw::BindStatus::Full => tracing::warn!("relay is full"),
                        rw::BindStatus::UnknownToken => {
                            tracing::warn!("relay token unknown/expired")
                        }
                    }
                }
                return Ok(());
            }
            if t < rw::FIRST_PEER_TYPE {
                return Ok(());
            }
        }
        if wire::conn_id(&p) != Some(self.conn) {
            return Ok(());
        }
        if kind == PathKind::Direct && !self.allowed(PathKind::Direct) {
            return Ok(());
        }
        // Authenticated traffic keeps a VALIDATED pair alive; from a new
        // address it only triggers a path challenge (M1: no path hijack by
        // a copied packet from a spoofed source).
        let mark = |s: &mut Self| match kind {
            PathKind::Direct => s.agent.on_sealed_rx(sock, from, now),
            PathKind::RelayUdp => s.relay_rx = Some(now),
            PathKind::RelayWs => s.ws_rx = Some(now),
        };
        match t {
            CHECK | CHECK_ACK => {
                if kind != PathKind::Direct {
                    return Ok(());
                }
                if let Some((k, nonce)) = wire::parse_check(&p, self.conn, &self.cfg.session_token)
                {
                    if k == CHECK {
                        let a = wire::check(CHECK_ACK, self.conn, nonce, &self.cfg.session_token);
                        self.udp_send_on(sock, from, &a);
                        self.agent.on_check(sock, from, now);
                    } else if self.agent.on_ack(sock, from, nonce, now) {
                        tracing::debug!(%from, sock, "check answered; proving with session keys");
                        if self.direct.is_none() {
                            self.direct = Some((sock, from));
                        }
                    }
                }
            }
            HS => {
                if let Some((_, step, msg)) = wire::parse_hs(&p) {
                    let msg = msg.to_vec();
                    self.on_hs(step, &msg)?;
                }
            }
            DATA => {
                let Some(plain) = self.tunnel.as_mut().and_then(|tn| tn.open(&p)) else {
                    return Ok(());
                };
                mark(self);
                self.bytes_sec += p.len() as u64;
                self.got_data = true;
                self.last_rx = now;
                if self.reconnecting {
                    self.reconnecting = false;
                    self.rebind_attempt = 0;
                    tracing::info!(path = kind.as_str(), "path restored");
                    // Resume keeps the stream: a keyframe is asked for only if
                    // frames were actually lost (`maybe_key_request`).
                }
                if plain.first() == Some(&CH_PATH) {
                    // Challenge over a direct pair: answer over the same pair.
                    if kind == PathKind::Direct
                        && let Some(n) = u64_at(&plain, 2)
                    {
                        match plain.get(1) {
                            Some(&0) => self.path_challenge(sock, from, 1, n),
                            Some(&1) if self.agent.on_path_response(sock, from, n, now) => {
                                tracing::debug!(%from, sock, "direct path validated");
                                // Only answers on the pair the selector would use count.
                                if let Some((s, a, k, rtt)) = self.agent.take_sample()
                                    && self
                                        .verified_direct(now)
                                        .is_some_and(|b| (b.0, b.1) == (s, a))
                                {
                                    self.sel.on_pair_sample(
                                        rtt,
                                        self.relay_srtt,
                                        k == ice::PairKind::Hairpin,
                                        k == ice::PairKind::Lan,
                                    );
                                }
                            }
                            _ => {}
                        }
                    }
                    return Ok(());
                }
                self.on_inner(&plain, now)?;
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn on_inner(&mut self, b: &[u8], now: Instant) -> Result<(), String> {
        match b.first().copied() {
            Some(CH_CTRL) => {
                let (msgs, ack) = self.arq_r.on_data(&b[1..]);
                self.send_inner(&ack);
                for m in msgs {
                    if let Ok(pm) = PeerMessage::decode(m.as_slice())
                        && let Some(body) = pm.body
                    {
                        self.on_ctrl(body, now)?;
                    }
                }
            }
            Some(CH_BULK) => {
                let (msgs, ack) = self.arq_br.on_data(&b[1..]);
                self.send_inner(&ack);
                for m in msgs {
                    if let Ok(pm) = PeerMessage::decode(m.as_slice())
                        && let Some(body) = pm.body
                        && let Some(f) = &self.files_tx
                    {
                        let _ = f.send(FilesIn::Peer(body));
                    }
                }
            }
            Some(CH_BULK_ACK) => {
                for p in self.arq_bs.on_ack_payload(&b[1..], now) {
                    self.send_inner(&p);
                }
                self.flow
                    .bulk_in_flight
                    .store(self.arq_bs.in_flight(), Ordering::Relaxed);
            }
            Some(CH_ACK) => {
                for p in self.arq_s.on_ack_payload(&b[1..], now) {
                    self.send_inner(&p);
                }
            }
            Some(CH_PING) => {
                let mut p = b.to_vec();
                p[0] = CH_PONG;
                self.send_inner(&p);
            }
            Some(CH_PONG) => {
                if let Some(t) = u64_at(b, 1) {
                    let us = (self.t0.elapsed().as_micros() as u64).saturating_sub(t);
                    self.rtt_ms = (us / 1000) as u32;
                    self.ping_wait = None;
                    self.on_rtt(self.rtt_ms, now);
                    if self.current_path() != PathKind::Direct {
                        let r = self.rtt_ms;
                        self.relay_srtt = Some(self.relay_srtt.map_or(r, |s| (s * 7 + r) / 8));
                    }
                }
            }
            Some(CH_VIDEO) if self.cfg.role == Role::Controller && self.phase == Phase::Active => {
                // Acknowledged to the host in the feedback (in-flight cap):
                // any fragment counts, also of a frame that never completes.
                if let Some(id) = u32_at(b, 1)
                    && self
                        .vid_hi
                        .is_none_or(|h| id != h && id.wrapping_sub(h) < 1 << 31)
                {
                    self.vid_hi = Some(id);
                }
                self.vid_bytes = self.vid_bytes.wrapping_add(b.len() as u32);
                if self.peer_nack {
                    self.reasm
                        .set_repair(Duration::from_millis(u64::from(self.srtt_ms)));
                }
                for f in self.reasm.push(b, now) {
                    // Queueing is measured on ordinary frames: a keyframe's own
                    // transfer time is not congestion.
                    // Nor is the wait for a repair.
                    if !f.key && !self.reasm.late.contains(&f.id) {
                        self.delay
                            .add(now, i64::from(self.now_ms()) - i64::from(f.send_ms));
                    }
                    self.fb_frames += 1;
                    self.stat_frames += 1;
                    self.show_frame(f);
                }
                self.request_repairs(now);
                self.maybe_key_request(now);
            }
            Some(CH_NACK) if self.cfg.role == Role::Host && self.phase == Phase::Active => {
                self.on_nack(b);
            }
            Some(CH_AUDIO) if self.phase == Phase::Active => {
                let at = now.saturating_duration_since(self.t0).as_millis() as u64;
                self.audio.on_packet(b, at);
            }
            Some(CH_FEEDBACK) if self.cfg.role == Role::Host => {
                if let (Some(fr), Some(lost), Some(q)) = (u32_at(b, 1), u32_at(b, 5), u32_at(b, 9))
                {
                    // 1.17: [highest frame id seen][cumulative video bytes].
                    if let (Some(hi), Some(bytes)) = (u32_at(b, 13), u32_at(b, 17)) {
                        self.flight.on_ack(hi, bytes, now);
                        self.update_gate(now);
                    }
                    self.last_queue_ms = q;
                    // Repaired fragments are no lost frames, but a path that
                    // drops many of them is still too full.
                    self.repair_budget = (self.rate.target as usize * 125 / 8).max(REPAIR_MIN);
                    let (rf, rl) = match (u32_at(b, 21), u32_at(b, 25)) {
                        (Some(gone), Some(got)) if lost == 0 && gone > 0 => (got.max(20), gone),
                        _ => (fr, lost),
                    };
                    if let Some(kbps) = self.rate.on_feedback(rf, rl, q, now) {
                        tracing::debug!(kbps, queue_ms = q, lost, "rate change");
                        self.media(MediaCmd::Bitrate(kbps));
                    }
                    self.fps_ladder(q, lost, now);
                }
            }
            Some(CH_RATE) if self.cfg.role == Role::Controller => {
                if let (Some(t), Some(e)) = (u32_at(b, 1), u32_at(b, 5)) {
                    self.remote_target = t;
                    self.remote_enc = e;
                    let r = String::from_utf8_lossy(b.get(9..).unwrap_or_default()).into_owned();
                    if r != self.remote_reason && !r.is_empty() {
                        tracing::info!(target_kbps = t, reason = %r, "host rate change");
                    }
                    self.remote_reason = r;
                }
            }
            _ => {}
        }
        Ok(())
    }
}
