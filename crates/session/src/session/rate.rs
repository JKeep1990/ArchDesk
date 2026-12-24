//! Frame gate, congestion tick, FPS ladder and key-frame requests.

use super::*;

impl Session {
    /// Host: in-flight cap -> frame gate (no new frame while the path holds
    /// too much unacknowledged video; the next frame has the newest image).
    pub(super) fn update_gate(&mut self, now: Instant) {
        if self.cfg.role != Role::Host {
            return;
        }
        let base = self.base_rtt();
        let lim = flight_limit(
            base,
            self.rate.target,
            self.flight.rates(now, rate_lag(base)),
        );
        let queued = forward_queued(base, self.rtt_ms, self.ping_wait_ms(now));
        let blocked = self.flight.check(now, lim, queued);
        if blocked != self.flight_blocked {
            self.flight_blocked = blocked;
            tracing::debug!(
                blocked,
                in_flight = self.flight.in_flight(),
                oldest_ms = self.flight.oldest_age(now).as_millis() as u64,
                "in-flight cap"
            );
        }
        self.gate.set_congested(self.ws_congested || blocked);
    }

    pub(super) fn ping_wait_ms(&self, now: Instant) -> u32 {
        self.ping_wait
            .map_or(0, |t| now.saturating_duration_since(t).as_millis() as u32)
    }

    /// Host, once a second: delay / stall backoff ([`RateCtl::on_congestion`]).
    pub(super) fn congestion_tick(&mut self, now: Instant) {
        let base = self.base_rtt();
        let (sent, delivered) = self.flight.rates(now, rate_lag(base));
        let c = Congestion {
            blocked_ms: self.flight.blocked_for(now).as_millis() as u32,
            // An unanswered ping is a lower bound of the RTT right now.
            srtt_ms: self.srtt_ms.max(self.ping_wait_ms(now)),
            min_rtt_ms: base,
            sent_kbps: sent,
            delivered_kbps: delivered,
            peer_silent_ms: now.saturating_duration_since(self.last_rx).as_millis() as u32,
        };
        if let Some(kbps) = self.rate.on_congestion(&c, now) {
            if self.rate.reason.starts_with("delay backoff") {
                tracing::info!(
                    target_kbps = kbps,
                    reason = %self.rate.reason,
                    "rate: delay backoff"
                );
                // Fewer, fresher frames too.
                self.fps_ladder(u32::MAX, 0, now);
            }
            self.media(MediaCmd::Bitrate(kbps));
        }
    }

    /// Latency over completeness: a growing network queue halves the frame
    /// rate (fewer, fresher frames); a clean path restores it step by step.
    pub(super) fn fps_ladder(&mut self, queue_ms: u32, lost: u32, now: Instant) {
        if queue_ms > 150 {
            let f = (self.fps_now / 2).max(5);
            if f != self.fps_now
                && now.saturating_duration_since(self.last_clean) > Duration::from_millis(500)
            {
                self.fps_now = f;
                self.last_clean = now;
                tracing::info!(fps = f, queue_ms, "network queue growing: lower frame rate");
                self.media(MediaCmd::Fps(f));
            }
        } else if queue_ms < 30 && lost == 0 {
            if self.fps_now < self.fps_target
                && now.saturating_duration_since(self.last_clean) > Duration::from_secs(3)
            {
                self.fps_now = (self.fps_now * 3 / 2 + 1).min(self.fps_target);
                self.last_clean = now;
                self.media(MediaCmd::Fps(self.fps_now));
            }
        } else {
            self.last_clean = now;
        }
    }

    /// Controller: asks for video fragments that got lost.
    pub(super) fn request_repairs(&mut self, now: Instant) {
        let m = self.reasm.missing(now);
        if !m.is_empty() {
            tracing::debug!(frames = m.len(), "video repair requested");
            self.send_inner(&video::encode_nack(&m));
        }
    }

    /// Host: sends lost fragments again, ahead of new frames, within a
    /// budget (at most half of the target bitrate on top of the video).
    pub(super) fn on_nack(&mut self, b: &[u8]) {
        for m in video::parse_nack(b) {
            for mut p in self.sent_frames.get(&m) {
                if p.len() > self.repair_budget {
                    return;
                }
                self.repair_budget -= p.len();
                p[10..14].copy_from_slice(&self.now_ms().to_le_bytes());
                self.send_inner(&p);
            }
        }
    }

    pub(super) fn maybe_key_request(&mut self, now: Instant) {
        if self.reasm.needs_key()
            && !self.reasm.key_in_progress(now)
            && self.last_key_req.is_none_or(|t| {
                now.saturating_duration_since(t) > key_request_interval(self.srtt_ms)
            })
        {
            self.last_key_req = Some(now);
            self.send_ctrl(Pb::KeyframeRequest(peer::KeyframeRequest {}));
        }
    }
}
