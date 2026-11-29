//! Handlers of the call loop ([`super::run`]) that act on the joined call
//! ([`Live`]): one method per incoming event kind plus the periodic timers.

use std::ops::ControlFlow;

use super::*;
use crate::call_stage::{Ev, Lifecycle};

impl Live {
    /// State of a call the server just confirmed (`CallJoined`).
    pub(super) fn joined(
        j: &sig::CallJoined,
        sender: u8,
        handle: u32,
        secret: [u8; 32],
        e: [u8; 32],
        now: Instant,
    ) -> Live {
        Live {
            engine: Engine::with_eph(&j.call_id, sender, handle, secret, e),
            media: None,
            mic: None,
            _play: None,
            snap: Snapshot {
                active: true,
                joined: true,
                call_id: j.call_id.clone(),
                code: j.code.clone(),
                me: sender,
                since: Some(now),
                ..Snapshot::default()
            },
            volumes: HashMap::new(),
            personal: HashMap::new(),
            bytes: HashMap::new(),
            keys_state: HashMap::new(),
            last_audio: None,
            cam: None,
            frame_id: 0,
            screen: None,
            share_audio: None,
            sframe_id: 0,
            srate: RateCtl::new(800),
            rasm: HashMap::new(),
            decs: HashMap::new(),
            keyreq_at: HashMap::new(),
            key_sent_at: None,
            rate: RateCtl::new(1000),
            last_report: now,
            media_kbps: j.media.as_ref().map_or(1000, |m| m.max_kbps),
            p2p: None,
            srflx: None,
            bound: false,
            p2p_off_since: None,
            moves: 0,
            direct_used: false,
            peak: 1,
        }
    }

    /// The host moderated us (`CallModerated` for this call).
    pub(super) fn on_moderated(&mut self, m: &sig::CallModerated, me: &Sender<In>) {
        tracing::info!(
            action = m.action,
            hard = m.hard,
            "[calls] host action on me"
        );
        use crate::strings::{S, tr};
        match m.action {
            cw::MOD_MUTE | cw::MOD_MUTE_ALL => {
                self.snap.muted = true;
                self.snap.hard_muted = m.hard;
                self.snap.note = tr(if m.hard {
                    S::CallHardMuted
                } else {
                    S::CallMutedByHost
                })
                .into();
                self.send_state();
            }
            cw::MOD_ALLOW_UNMUTE => {
                self.snap.hard_muted = false;
                self.snap.note = tr(S::CallUnmuteAllowed).into();
            }
            cw::MOD_CAMERA_OFF => {
                let _ = me.send(In::Cmd(Cmd::Camera(false)));
                self.snap.note = tr(S::CallCameraOffByHost).into();
            }
            cw::MOD_STOP_SCREEN => {
                let _ = me.send(In::Cmd(Cmd::Share(None, false)));
                self.snap.note = tr(S::CallShareStoppedByHost).into();
            }
            cw::MOD_MAKE_HOST => self.snap.note = tr(S::CallYouAreHost).into(),
            _ => {}
        }
    }

    /// Start, replace or stop (`None`) the screen / window share; `sound`:
    /// with the PC's sound.
    pub(super) fn on_share(
        &mut self,
        target: Option<cv::ShareTarget>,
        sound: bool,
        me: &Sender<In>,
    ) {
        // A new target replaces the running share.
        self.stop_screen();
        if let Some(t) = target {
            self.snap.share_screen = matches!(t, cv::ShareTarget::Screen(_));
            self.snap.share_title = match &t {
                cv::ShareTarget::Screen(i) => {
                    crate::strings::trf(crate::strings::S::ShareScreenN, &[&(i + 1).to_string()])
                }
                cv::ShareTarget::Window { hwnd, .. } => crate::share_sources::windows()
                    .into_iter()
                    .find(|w| w.0 == *hwnd)
                    .map(|w| w.1)
                    .unwrap_or_default(),
            };
            self.start_screen(t, sound, me);
            self.snap.screen = true;
        } else {
            self.snap.screen = false;
        }
        self.send_state();
    }

    /// Output of the camera / screen capture workers.
    pub(super) fn on_cam(&mut self, o: CamOut) {
        match o {
            CamOut::Screen { w, h, data, key } if self.screen.is_some() => {
                let payload = vid::frame_payload(w, h, &data);
                let id = self.sframe_id;
                self.sframe_id = self.sframe_id.wrapping_add(1);
                let outs = self.engine.video(cw::KIND_SCREEN, id, key, &payload);
                self.emit(outs);
            }
            CamOut::Screen { .. } => {}
            CamOut::Frame { w, h, data, key } if self.cam.is_some() => {
                let payload = vid::frame_payload(w, h, &data);
                let id = self.frame_id;
                self.frame_id = self.frame_id.wrapping_add(1);
                let outs = self.engine.video(cw::KIND_VIDEO, id, key, &payload);
                self.emit(outs);
            }
            CamOut::Frame { .. } => {}
            CamOut::SharePreview(f) => {
                if let Some(c) = ctx() {
                    if let Ok(mut p) = c.share_preview.lock() {
                        *p = Some(f);
                    }
                    (c.on_change)();
                }
            }
            CamOut::ShareState(s) => {
                use archdesk_media_win::win::wgc::ShareState;
                self.snap.share_note = match s {
                    ShareState::Live => String::new(),
                    ShareState::Minimized => {
                        crate::strings::tr(crate::strings::S::ShareMinimized).into()
                    }
                    ShareState::Black => crate::strings::tr(crate::strings::S::ShareBlack).into(),
                    ShareState::Closed => crate::strings::tr(crate::strings::S::ShareClosed).into(),
                };
                if s == ShareState::Closed {
                    // The window is gone: sharing stops by itself.
                    let note = std::mem::take(&mut self.snap.share_note);
                    self.stop_screen();
                    self.snap.screen = false;
                    self.snap.note = note;
                    self.send_state();
                }
            }
            CamOut::Preview(f) => {
                if let Some(c) = ctx() {
                    if let Ok(mut p) = c.preview.lock() {
                        *p = Some(f);
                    }
                    if c.throttle.due() {
                        (c.on_change)();
                    }
                }
            }
            CamOut::Error(e) => {
                // Which stream failed is not known: stop both.
                self.stop_camera();
                self.stop_screen();
                self.snap.camera = false;
                self.snap.screen = false;
                self.snap.note = e;
                self.send_state();
            }
        }
    }

    /// Invite up to 8 devices that are not in the call yet.
    pub(super) fn invite_many(&mut self, list: Vec<(DeviceId, String)>) {
        for (id, name) in list.into_iter().take(8) {
            let d = id.get();
            if self.snap.tiles.iter().any(|t| t.device_id == d) {
                continue; // already in the call
            }
            self.snap.invites.retain(|r| r.device_id != d);
            self.snap.invites.push(InviteRow {
                device_id: d,
                name,
                state: InviteState::Invited,
            });
            send(Body::CallInvite(sig::CallInvite {
                call_id: self.snap.call_id.clone(),
                target_id: d,
            }));
        }
    }

    /// State of one of our invitations (`CallInviteAnswer` from the server).
    pub(super) fn on_invite_answer(&mut self, a: &sig::CallInviteAnswer) {
        if let Some(r) = self
            .snap
            .invites
            .iter_mut()
            .find(|r| r.device_id == a.from_id)
        {
            tracing::info!(state = a.state, "[calls] invite state from the server");
            r.state = match a.state {
                1 => InviteState::Ringing,
                2 => InviteState::Offline,
                3 => InviteState::Missed,
                5 => InviteState::NoApp,
                _ if a.accept => InviteState::Ringing,
                _ => InviteState::Declined,
            };
        }
        if a.state == 0 && !a.accept {
            self.snap.note = crate::strings::trf(
                crate::strings::S::CallDeclined,
                &[&DeviceId::from_u32(a.from_id)
                    .map_or_else(|_| a.from_id.to_string(), |d| d.to_string())],
            );
        }
    }

    /// One UDP datagram (media node or direct path). `Break` = the packet
    /// was consumed early and the loop skips this round's stage/timer work.
    pub(super) fn on_udp(
        &mut self,
        life: &mut Lifecycle,
        p: &[u8],
        at: Instant,
        from: SocketAddr,
    ) -> ControlFlow<()> {
        let node = self.media.as_ref().map(|m| m.node);
        if Some(from) != node {
            // Direct path: only authentic packets of the peer count.
            let peer = self.p2p.as_ref().map(|d| d.peer);
            let ms = crate::call_history::mono_ms(at);
            let Some(h) = cw::MediaHeader::parse(p) else {
                return ControlFlow::Break(());
            };
            if Some(h.sender) != peer {
                return ControlFlow::Break(());
            }
            if h.kind == cw::KIND_PING {
                if self.engine.open(p).is_some()
                    && let Some(d) = self.p2p.as_mut()
                {
                    if d.direct != Some(from) {
                        tracing::info!(%from, "call: direct path verified");
                    }
                    self.direct_used = true;
                    d.direct = Some(from);
                    d.last_rx = Some(at);
                }
            } else if let Some(m) = self.engine.on_packet(p, at, ms) {
                if let Some(d) = self.p2p.as_mut() {
                    d.direct = Some(from);
                    d.last_rx = Some(at);
                }
                self.on_media(m, at);
            } else if self.engine.speaking(h.sender, at)
                && let Some(d) = self.p2p.as_mut()
            {
                // Audio opened inside on_packet (no Media returned).
                d.direct = Some(from);
                d.last_rx = Some(at);
            }
            return ControlFlow::Break(());
        }
        if let Some(m) = self.media.as_mut() {
            m.last_rx = at;
        }
        if let Some((_, mapped, _)) = archdesk_proto::relay::parse_probe_reply(p) {
            self.srflx = Some(mapped);
            return ControlFlow::Break(());
        }
        match p.first().copied() {
            Some(cw::CALL_BIND_REPLY) => {
                if let Some((_, _, st)) = cw::parse_bind_reply(p) {
                    // Re-binds every 15 s: debug; the first, slow or failed ones: visible.
                    let ms = self.media.as_ref().map_or(0, |m| {
                        at.saturating_duration_since(m.last_bind).as_millis() as u64
                    });
                    if st != cw::CallBind::Ok || ms > 2000 {
                        tracing::warn!(status = ?st, ms, "[calls] media node bind reply");
                    } else if !self.bound {
                        tracing::info!(status = ?st, ms, "[calls] media node bind reply");
                    } else {
                        tracing::debug!(status = ?st, ms, "[calls] media node bind reply");
                    }
                    life.step(
                        Ev::BindReply {
                            ok: st == cw::CallBind::Ok,
                            full: st == cw::CallBind::Full,
                        },
                        at,
                    );
                    if st == cw::CallBind::Ok && !self.bound {
                        self.bound = true;
                        self.send_state();
                    }
                    if st != cw::CallBind::Ok {
                        self.snap.note = crate::strings::tr(if st == cw::CallBind::Full {
                            crate::strings::S::CallNodeFull
                        } else {
                            crate::strings::S::CallFailNodeRefused
                        })
                        .into();
                    }
                }
            }
            Some(cw::CALL_MEDIA) => {
                let h = cw::MediaHeader::parse(p);
                if h.is_some_and(|h| h.kind == cw::KIND_PING && h.sender == self.engine.me()) {
                    if let Some(m) = self.media.as_mut()
                        && let Some(t) = m.ping_at.take()
                    {
                        m.rtt = Some(at.saturating_duration_since(t).as_millis() as u32);
                    }
                } else if let Some(h) = h {
                    let e = self.bytes.entry(h.sender).or_insert((0, at, 0));
                    e.0 += p.len() as u64;
                    if at.saturating_duration_since(e.1) >= Duration::from_secs(2) {
                        e.2 = (e.0 * 8 / 2 / 1000) as u32;
                        *e = (0, at, e.2);
                    }
                    let ms = crate::call_history::mono_ms(at);
                    if let Some(m) = self.engine.on_packet(p, at, ms) {
                        self.on_media(m, at);
                    }
                }
            }
            _ => {}
        }
        ControlFlow::Continue(())
    }

    /// Timers of a joined call (key switch, keepalive, re-bind, node
    /// liveness, video reports), then the snapshot goes to the UI.
    pub(super) fn tick(&mut self, life: &Lifecycle, now: Instant) {
        self.snap.stage = life.stage.clone();
        self.engine.tick(now);
        if now.saturating_duration_since(self.last_report) >= REPORT_EVERY {
            self.last_report = now;
            for r in self.rasm.values_mut() {
                r.expire(now);
            }
            let v: Vec<(u8, u8)> = self
                .rasm
                .iter_mut()
                .map(|(s, r)| (*s, r.take_loss()))
                .collect();
            if !v.is_empty() {
                let o = self.engine.ctrl(&Ctrl::Report(v));
                self.emit(vec![o]);
            }
        }
        let ping = self
            .media
            .as_ref()
            .is_some_and(|m| now.saturating_duration_since(m.last_ping) >= PING_EVERY);
        if ping {
            let p = self.engine.ping();
            if let Some(m) = self.media.as_mut() {
                m.last_ping = now;
                m.ping_at = Some(now);
                let _ = m.sock.send_to(&p, m.node);
            }
        }
        if let Some(m) = self.media.as_mut()
            && now.saturating_duration_since(m.last_bind) >= REBIND_EVERY
            && let Some(k) = m.bind_key
        {
            m.last_bind = now;
            let ctr = archdesk_config::now_ms();
            let _ = m.sock.send_to(
                &cw::bind_auth(&k, self.engine.handle(), self.engine.me(), ctr),
                m.node,
            );
        }
        // A verified direct path carries the call: the node's silence then
        // is no failure worth moving everyone for.
        let direct_fresh = self.p2p.as_ref().is_some_and(|d| {
            d.direct.is_some()
                && d.last_rx
                    .is_some_and(|t| now.saturating_duration_since(t) < DIRECT_FRESH)
        });
        if let Some(m) = self.media.as_mut()
            && !direct_fresh
            && now.saturating_duration_since(m.last_rx) >= NODE_DEAD
        {
            tracing::warn!(
                node = m.node_id,
                silent_s = now.saturating_duration_since(m.last_rx).as_secs(),
                "[calls] media node silent: asking for another node"
            );
            m.last_rx = now; // once per period
            send(Body::CallNodeDown(sig::CallNodeDown {
                call_id: self.snap.call_id.clone(),
                node_id: m.node_id,
            }));
        }
        self.snap.aec_off = self.mic.as_ref().and_then(Worker::echo_cancel) == Some(false);
        if self.mic.as_ref().is_some_and(|w| !w.note().is_empty()) {
            self.snap.note = self.mic.as_ref().map(Worker::note).unwrap_or_default();
        }
        // Frames flow while there is sound (the encoder stops in silence).
        self.snap.speaking = !self.snap.muted
            && self.last_audio.is_some_and(|t| {
                now.saturating_duration_since(t) < archdesk_calls::engine::SPEAKING
            });
        self.p2p_tick(now);
        self.snap.direct = self.p2p.as_ref().is_some_and(|d| {
            d.direct.is_some()
                && d.last_rx
                    .is_some_and(|t| now.saturating_duration_since(t) < DIRECT_FRESH)
        });
        self.refresh(now);
        publish(self.snap.clone());
    }
}
