//! Transport and session timers, status, the main loop and shutdown.

use super::*;

impl Session {
    /// Path changes, time-to-direct, offers and transport reports.
    pub(super) fn transport_tick(&mut self, now: Instant) {
        if self.phase == Phase::Active && !self.offer_sent && self.allowed(PathKind::Direct) {
            self.offer_sent = true;
            self.send_offer(0, 0, false);
        }
        if self.tunnel.is_none() {
            return;
        }
        if self.allowed(PathKind::Direct) {
            let best = self.verified_direct(now);
            let rtt = best.and_then(|(s, a, _)| self.agent.pair_rtt(s, a));
            let i = crate::pathsel::Inputs {
                direct_alive: best.is_some(),
                direct_srtt: rtt.map(|r| r.0),
                hairpin: best.is_some_and(|b| b.2 == ice::PairKind::Hairpin),
                relay_up: self.relay_up(now),
                relay_srtt: self.relay_srtt,
            };
            let m = self
                .sel
                .tick_pair(now, &i, best.is_some_and(|b| b.2 == ice::PairKind::Lan));
            if let Some(n) = self.sel.note.take() {
                tracing::info!("{n}");
            }
            if m == crate::pathsel::Move::ToRelay && !i.direct_alive {
                self.direct_died(now);
            }
        }
        let path = self.current_path();
        let mut changed = false;
        if path == PathKind::Direct && self.direct_ms.is_none() {
            let t = self.agent.first_verified.unwrap_or(now);
            self.direct_ms = Some(t.saturating_duration_since(self.started).as_millis() as u32);
        }
        if self.last_path != Some(path) {
            // A new path has its own baseline RTT (LAN -> relay is no queue).
            self.base_win.clear();
            if self.last_path.is_some() {
                self.switches += 1;
                tracing::info!(
                    from = self.last_path.map_or("-", PathKind::as_str),
                    to = path.as_str(),
                    "path switch"
                );
            }
            self.last_path = Some(path);
            changed = true;
        }
        if changed || (path != PathKind::Direct && self.agent.fail_reason != self.reported_fail) {
            self.report_transport(now);
        }
        // The UI shows a path change at once, not with the next stats tick.
        if changed
            && self.phase == Phase::Active
            && !self.reconnecting
            && let Some(mut s @ Status::Active { .. }) = self.last_status.clone()
        {
            if let Status::Active { path: p, .. } = &mut s {
                *p = path;
            }
            self.status(s);
        }
    }

    /// Host: the direct pair went silent and the session fell back to the
    /// relay. The video sent into the dead pair since its last answer is
    /// lost for certain: forget it (the in-flight cap would otherwise hold
    /// new frames until it expires, ~2 s) and send a keyframe at once.
    pub(super) fn direct_died(&mut self, now: Instant) {
        if self.cfg.role != Role::Host || self.phase != Phase::Active {
            return;
        }
        self.flight.expire(now, Duration::ZERO);
        self.update_gate(now);
        self.last_key_sent = Some(now);
        self.media(MediaCmd::Key);
    }

    pub(super) fn timers(&mut self, now: Instant) {
        self.maintain(now);
        self.transport_tick(now);
        // The controller's tunnel (and phase Pake) starts as soon as it sends
        // message 3; until the host answers, message 3 is resent from here
        // (a lost message 3 used to stall the setup: the controller showed
        // "reconnecting", the host gave up after the setup timeout).
        let msg3_unconfirmed = matches!(self.hs_out, Some((3, _))) && !self.got_data;
        if (self.phase == Phase::Handshake || msg3_unconfirmed)
            && let Err(e) = self.handshake_tick(now)
        {
            self.end(&e);
        }
        if self.tunnel.is_some() {
            if now.saturating_duration_since(self.last_ping) >= Duration::from_secs(1) {
                self.ping();
            }
            for p in self.arq_s.due(now) {
                self.send_inner(&p);
            }
            for p in self.arq_bs.due(now) {
                self.send_inner(&p);
            }
            if self.files_tx.is_some() {
                self.adapt_bulk(now);
            }
            if !self.pacer.is_empty() {
                self.drain_pacer(now);
            }
            if self.cfg.role == Role::Host && self.phase == Phase::Active {
                self.update_gate(now);
            }
            let silent = now.saturating_duration_since(self.last_rx);
            let limit = self.reconnect_limit();
            if silent >= limit && !self.reconnecting {
                self.reconnecting = true;
                tracing::warn!(
                    silent_ms = silent.as_millis() as u64,
                    limit_ms = limit.as_millis() as u64,
                    srtt_ms = self.srtt_ms,
                    path = self.current_path().as_str(),
                    "reconnecting: no authenticated packets from the peer"
                );
                if let Some(i) = self.input.as_mut() {
                    i.release_all();
                }
                self.status(Status::Reconnecting);
            }
            if silent >= self.cfg.resume_grace {
                self.end("connection lost");
            }
        } else if now.saturating_duration_since(self.started) >= SETUP_TIMEOUT {
            self.end("no network path to the remote PC (P2P and relay failed)");
        }
        if self.cfg.role == Role::Controller && self.phase == Phase::Active {
            for f in self.reasm.release(now) {
                self.fb_frames += 1;
                self.stat_frames += 1;
                self.show_frame(f);
            }
            self.viewer_catch_up();
            self.request_repairs(now);
            self.maybe_key_request(now);
            if now.saturating_duration_since(self.last_fb) >= Duration::from_millis(250) {
                self.last_fb = now;
                let lost = self.reasm.lost - self.fb_lost;
                self.fb_lost = self.reasm.lost;
                let mut p = vec![CH_FEEDBACK];
                p.extend_from_slice(&self.fb_frames.to_le_bytes());
                p.extend_from_slice(&lost.to_le_bytes());
                self.last_queue_ms = self.delay.take_queue_ms();
                p.extend_from_slice(&self.last_queue_ms.to_le_bytes());
                // 1.17 (`CAP_FLIGHT`): older hosts read only the first 13 bytes.
                if let Some(hi) = self.vid_hi {
                    p.extend_from_slice(&hi.to_le_bytes());
                    p.extend_from_slice(&self.vid_bytes.to_le_bytes());
                    if self.peer_nack {
                        let (gone, got) = self.reasm.take_loss();
                        p.extend_from_slice(&gone.to_le_bytes());
                        p.extend_from_slice(&got.to_le_bytes());
                    }
                }
                self.fb_frames = 0;
                self.send_inner(&p);
            }
        }
        if self.phase == Phase::Active {
            self.audio_tick();
        }
        if self.cfg.role == Role::Host
            && self.phase == Phase::Active
            && now.saturating_duration_since(self.last_cursor_poll) >= Duration::from_millis(50)
        {
            self.last_cursor_poll = now;
            if let Some(c) = self.input.as_mut().and_then(|i| i.cursor()) {
                self.send_ctrl(Pb::CursorPos(c));
            }
        }
        if now.saturating_duration_since(self.last_stat) >= Duration::from_secs(1) {
            let secs = now.saturating_duration_since(self.last_stat).as_secs_f64();
            self.kbps = (self.bytes_sec as f64 * 8.0 / 1000.0 / secs) as u32;
            self.bytes_sec = 0;
            self.last_stat = now;
            self.ws_congested = self.ws_pending.load(Ordering::Relaxed) > WS_QUEUE / 2;
            self.gate
                .set_congested(self.ws_congested || self.flight_blocked);
            if self.cfg.role == Role::Host && self.phase == Phase::Active {
                self.congestion_tick(now);
            }
            self.enc_kbps = (self.video_bytes_sec as f64 * 8.0 / 1000.0 / secs) as u32;
            self.video_bytes_sec = 0;
            let dropped = match self.cfg.role {
                Role::Controller => {
                    let d = self.reasm.lost - self.stat_lost_base;
                    self.stat_lost_base = self.reasm.lost;
                    d
                }
                Role::Host => {
                    let s = self.gate.stale();
                    let d = s - self.stat_stale_base;
                    self.stat_stale_base = s;
                    if self.phase == Phase::Active {
                        self.send_rate_report();
                    }
                    d
                }
            };
            if self.phase == Phase::Active && !self.reconnecting {
                let d = dropped + std::mem::take(&mut self.ws_dropped) as u32;
                let s = self.active_status(self.stat_frames, d);
                self.status(s);
            }
            self.stat_frames = 0;
            self.loop_max_ms = 0;
        } else if self.phase == Phase::Active
            && !self.reconnecting
            && !matches!(self.last_status, Some(Status::Active { .. }))
        {
            // Connected (or restored): shown at once, not with the next
            // stats tick (up to 1 s later); the numbers follow then.
            let s = self.active_status(0, 0);
            self.status(s);
        }
    }

    /// The `Active` status with the current numbers.
    pub(super) fn active_status(&self, fps: u32, dropped: u32) -> Status {
        let (target, enc, reason) = match self.cfg.role {
            // The host's real target (0 = not reported yet: the cap).
            Role::Controller => (
                if self.remote_target > 0 {
                    self.remote_target
                } else {
                    self.cfg.max_kbps
                },
                self.remote_enc,
                self.remote_reason.clone(),
            ),
            Role::Host => (self.rate.target, self.enc_kbps, self.rate.reason.clone()),
        };
        Status::Active {
            path: self.current_path(),
            rtt_ms: self.rtt_ms,
            kbps: self.kbps,
            fps,
            dropped,
            queue_ms: self.last_queue_ms,
            loop_ms: self.loop_max_ms,
            target_kbps: target,
            net: NetStats {
                srtt_ms: self.srtt_ms,
                min_rtt_ms: self.min_rtt(),
                enc_kbps: enc,
                rate_reason: reason,
                alive_ms: self.reconnect_limit().as_millis() as u32,
                fps_target: self.fps_target,
                relay_node: self
                    .cfg
                    .relay
                    .as_ref()
                    .map(|r| r.node_name.clone())
                    .unwrap_or_default(),
            },
        }
    }

    pub(super) fn next_wake(&self, now: Instant) -> Duration {
        let mut d = Duration::from_millis(if self.phase == Phase::Active { 50 } else { 100 });
        if let Some(t) = self.arq_s.next_deadline() {
            d = d.min(t.saturating_duration_since(now));
        }
        if let Some(t) = self.arq_bs.next_deadline() {
            d = d.min(t.saturating_duration_since(now));
        }
        if self.tunnel.is_none() {
            d = d.min(Duration::from_millis(50));
        }
        if !self.pacer.is_empty() {
            d = d.min(Duration::from_millis(2));
        }
        if self.reasm.repairing() {
            d = d.min(Duration::from_millis(5));
        }
        if let Some(t) = self.agent.next_wake(now) {
            d = d.min(t);
        }
        d.max(Duration::from_millis(1))
    }

    pub(super) fn run(&mut self, rx: Receiver<Ev>) {
        // The controller window opens right away and shows the connection state.
        self.start_viewer();
        self.status(Status::Connecting);
        let mut next_timer = Instant::now();
        loop {
            let now = Instant::now();
            if now >= next_timer {
                self.timers(now);
                next_timer = now + self.next_wake(now);
            }
            // Ending: wait (bounded) until the peer acknowledged our last
            // reliable messages (the Bye). Ending after a fixed 300 ms lost
            // the Bye on lossy paths and left the peer waiting for 30 s.
            let linger = Duration::from_millis((u64::from(self.srtt_ms) * 4).clamp(1000, 3000));
            if let Some((at, why)) = &self.end_at
                && Instant::now() >= *at
                && (self.tunnel.is_none()
                    || self.arq_s.in_flight() == 0
                    || Instant::now() >= *at + linger)
            {
                let why = why.clone();
                self.shutdown(&why);
                return;
            }
            let wait = next_timer.saturating_duration_since(Instant::now());
            match rx.recv_timeout(wait) {
                Ok(ev) => {
                    if let Err(e) = self.on_event(ev) {
                        tracing::warn!(error = %e, "session error");
                        self.end(&e);
                    }
                    // Drain without starving timers.
                    while let Ok(ev) = rx.try_recv() {
                        if let Err(e) = self.on_event(ev) {
                            self.end(&e);
                        }
                        if Instant::now() >= next_timer {
                            break;
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    self.shutdown("internal error");
                    return;
                }
            }
        }
    }

    pub(super) fn shutdown(&mut self, why: &str) {
        if let Some(i) = self.input.as_mut() {
            i.release_all();
        }
        self.media_tx = None; // media thread exits on disconnect
        self.files_tx = None; // files worker exits too
        self.audio.stop();
        self.ws_tx = None;
        self.stop.store(true, Ordering::Relaxed);
        if let Some(ws) = self.ws.take() {
            ws.close();
        }
        if self.tunnel.is_some() {
            self.report_transport(Instant::now());
        }
        self.status(Status::Ended(why.to_string()));
        self.viewer_tx = None;
    }
}
