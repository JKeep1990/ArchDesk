//! Audio tick, quality reports, viewer/media start and local events.

use super::*;

impl Session {
    /// Audio policy/requests -> devices, control message and UI status.
    pub(super) fn audio_tick(&mut self) {
        // Bandwidth guard: a congested path gets the lowest Opus bitrate.
        let congested =
            self.last_queue_ms > 150 || (self.cfg.role == Role::Host && self.rate.target < 500);
        if let Some(m) = self.audio.tick(congested) {
            self.send_ctrl(m);
        }
        if let Some(s) = self.audio.take_status() {
            tracing::info!(?s, "audio state");
            self.emit(SessionEvent::Audio(s));
        }
    }

    pub(super) fn send_quality(&mut self, kbps: u32, fps: u32, adaptive: bool, scale: u32) {
        let mode = if adaptive {
            peer::quality_settings::Mode::Auto
        } else {
            peer::quality_settings::Mode::Manual
        };
        self.send_ctrl(Pb::QualitySettings(peer::QualitySettings {
            mode: mode as i32,
            bitrate_kbps: kbps,
            fps,
            scale_percent: scale,
            codec: 0,
        }));
    }

    pub(super) fn start_viewer(&mut self) {
        let Some(factory) = self.viewer_factory.take() else {
            return;
        };
        let (vtx, vrx) = mpsc::channel::<ViewerMsg>();
        self.viewer_tx = Some(vtx);
        let tx = self.tx.clone();
        let frames = Arc::clone(&self.viewer_frames);
        let _ = std::thread::Builder::new()
            .name("viewer".into())
            .spawn(move || viewer_thread(factory, vrx, tx, frames));
    }

    /// Hands a frame to the viewer. Its thread stands still while the user
    /// moves the window or has a list open, and a weak PC may decode slower
    /// than frames come: then the queue must not grow (memory, and minutes of
    /// lag afterwards). Frames are dropped instead, and the picture continues
    /// with a new keyframe as soon as the viewer is free.
    pub(super) fn show_frame(&mut self, f: video::Frame) {
        let Some(v) = &self.viewer_tx else {
            return;
        };
        let waiting = self.viewer_frames.load(Ordering::Relaxed);
        let was_behind = self.viewer_gate.behind;
        if !self.viewer_gate.admit(waiting, f.key) {
            if !was_behind {
                tracing::info!(waiting, "the viewer fell behind: dropping frames");
            }
            return;
        }
        self.viewer_frames.fetch_add(1, Ordering::Relaxed);
        if v.send(ViewerMsg::Frame(f)).is_err() {
            self.viewer_frames.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// A viewer that has caught up after dropping frames needs a keyframe.
    pub(super) fn viewer_catch_up(&mut self) {
        let waiting = self.viewer_frames.load(Ordering::Relaxed);
        if self.viewer_gate.wants_key(waiting, self.reasm.needs_key()) {
            self.reasm.require_key();
        }
    }

    pub(super) fn start_media(&mut self) {
        let Some(factory) = self.media_factory.take() else {
            return;
        };
        let (mtx, mrx) = mpsc::channel::<MediaCmd>();
        self.media_tx = Some(mtx);
        let tx = self.tx.clone();
        let (kbps, fps) = (self.rate.target, self.cfg.fps);
        let gate = Arc::clone(&self.gate);
        let _ = std::thread::Builder::new()
            .name("media".into())
            .spawn(move || media_thread(factory, mrx, tx, kbps, fps, gate));
    }

    pub(super) fn on_event(&mut self, ev: Ev) -> Result<(), String> {
        let now = Instant::now();
        match ev {
            Ev::Net(k, s, a, p, at) => {
                let waited = now.saturating_duration_since(at).as_millis() as u32;
                self.loop_max_ms = self.loop_max_ms.max(waited);
                self.on_net(k, s, a, p)?;
            }
            Ev::CaptureState(s) => {
                tracing::info!(
                    state = s.state,
                    msg = s.message,
                    backend = s.backend,
                    "capture state"
                );
                self.send_ctrl(Pb::CaptureState(s));
            }
            Ev::WsUp(link) => {
                self.ws_connecting = false;
                self.ws = Some(Arc::clone(&link));
                self.ws_rx = Some(now);
                let (wtx, wrx) = mpsc::sync_channel::<Vec<u8>>(WS_QUEUE * 2);
                self.ws_tx = Some(wtx);
                self.ws_pending.store(0, Ordering::Relaxed);
                let pending = Arc::clone(&self.ws_pending);
                let tx = self.tx.clone();
                let _ = std::thread::Builder::new()
                    .name("session-ws-tx".into())
                    .spawn(move || {
                        while let Ok(b) = wrx.recv() {
                            pending.fetch_sub(1, Ordering::Relaxed);
                            if link.send(&b).is_err() {
                                let _ = tx.send(Ev::WsDown);
                                break;
                            }
                        }
                    });
            }
            Ev::WsDown => {
                self.ws_connecting = false;
                self.ws = None;
                self.ws_tx = None;
            }
            Ev::Cmd(Command::Close) => {
                self.send_ctrl(Pb::Bye(peer::Bye {
                    reason: peer::bye::Reason::User as i32,
                }));
                self.end("closed");
            }
            Ev::Cmd(Command::Relay(rp)) => {
                tracing::info!(node = rp.node_id, name = %rp.node_name, "relay moved to another node");
                self.relay_addr = rp.udp;
                if let Some(a) = rp.udp
                    && !self.agent.local.relay_ips.contains(&a.ip())
                {
                    self.agent.local.relay_ips.push(a.ip());
                }
                *self.relay_shared.lock().unwrap_or_else(|e| e.into_inner()) = rp.udp;
                self.relay_bound = false;
                self.relay_rx = None;
                self.last_bind = None;
                self.relay_down_sent = false;
                self.cfg.relay = Some(rp);
            }
            Ev::Cmd(Command::ViewOnly(v)) => self.view_only = v,
            Ev::Cmd(Command::SpecialKey(k)) => {
                if self.cfg.role == Role::Controller
                    && !self.view_only
                    && self.phase == Phase::Active
                {
                    self.send_ctrl(Pb::SpecialKey(peer::SpecialKey { key: k }));
                }
            }
            Ev::Cmd(Command::Quality {
                kbps,
                fps,
                adaptive,
                scale,
            }) => {
                if self.cfg.role == Role::Controller && self.tunnel.is_some() {
                    self.send_quality(kbps, fps, adaptive, scale);
                }
            }
            Ev::Cmd(Command::SelectMonitor(i)) => {
                if self.cfg.role == Role::Controller && self.phase == Phase::Active {
                    self.send_ctrl(Pb::SelectMonitor(peer::SelectMonitor { index: i }));
                }
            }
            Ev::Cmd(Command::RequestKeyframe) => {
                if self.cfg.role == Role::Controller && self.phase == Phase::Active {
                    self.reasm.require_key();
                    self.maybe_key_request(Instant::now());
                }
            }
            Ev::Cmd(Command::AllowInput(on)) => {
                self.input_allowed = on;
                if !on && let Some(i) = self.input.as_mut() {
                    i.release_all();
                }
                tracing::info!(allowed = on, "remote input");
            }
            Ev::FilesOut(o) => match o {
                Outbound::Ctrl(b) => self.send_ctrl(b),
                Outbound::Bulk(b) => self.send_bulk(b),
            },
            Ev::FilesEvent(e) => self.emit(SessionEvent::Files(e)),
            Ev::AudioOut(stream, e) => {
                // Sent at once: small, unreliable, ahead of bulk data; dropped when revoked.
                if self.phase == Phase::Active && self.audio.may_send(stream) {
                    let p = audio::packet(stream, &e, self.now_ms());
                    self.send_inner(&p);
                }
            }
            Ev::Cmd(Command::Audio(c)) => {
                if self.cfg.role == Role::Controller {
                    self.audio.command(c);
                    if self.phase == Phase::Active {
                        self.audio_tick();
                    }
                }
            }
            Ev::Cmd(Command::ChatTyping) => {
                let now = Instant::now();
                if self.phase == Phase::Active
                    && self
                        .last_typing
                        .is_none_or(|t| now.saturating_duration_since(t) >= Duration::from_secs(2))
                {
                    self.last_typing = Some(now);
                    self.send_ctrl(Pb::Chat(peer::ChatMessage {
                        typing: true,
                        ..Default::default()
                    }));
                }
            }
            Ev::Cmd(Command::Chat(text)) => {
                if self.phase == Phase::Active
                    && let Some(text) = self.chat_out.accept(&text)
                {
                    self.chat_id += 1;
                    let ts_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis() as u64)
                        .unwrap_or(0);
                    self.send_ctrl(Pb::Chat(peer::ChatMessage {
                        id: self.chat_id,
                        ts_ms,
                        text,
                        typing: false,
                    }));
                }
            }
            Ev::Cmd(Command::Files(c)) => {
                if let Some(f) = &self.files_tx {
                    let _ = f.send(FilesIn::Local(c));
                } else if let FilesCmd::ClipPaste { reply, .. } = c {
                    let _ = reply.send(None);
                }
            }
            Ev::Screens(screens) => {
                self.send_ctrl(Pb::Hello(peer::PeerHello {
                    proto_ver: Some(peer::ProtoVersion {
                        major: archdesk_proto::PROTO_VERSION.major,
                        minor: archdesk_proto::PROTO_VERSION.minor,
                    }),
                    caps: CAPS.iter().map(|c| (*c).to_string()).collect(),
                    screens,
                    client_ver: env!("CARGO_PKG_VERSION").into(),
                    device_salt: vec![],
                }));
            }
            Ev::Consent(ans) => {
                if self.phase != Phase::Consent {
                    return Ok(());
                }
                if ans.accept {
                    if self.pin_needed
                        && let (Some(t), Some(tn)) = (self.cfg.trust.as_ref(), self.tunnel.as_ref())
                    {
                        // The user saw the dialog for this ID: pin the key now.
                        t.pin(self.cfg.peer_id, &tn.remote_static);
                        tracing::info!(
                            peer = self.cfg.peer_id,
                            "pinned the key of trusted device (consented)"
                        );
                    }
                    if ans.always
                        && let (Some(t), Some(tn)) = (self.cfg.trust.as_ref(), self.tunnel.as_ref())
                    {
                        t.add(self.cfg.peer_id, &tn.remote_static);
                        if ans.no_password {
                            t.set_key_only(self.cfg.peer_id, true);
                        }
                        tracing::info!(
                            peer = self.cfg.peer_id,
                            key_only = ans.no_password,
                            "device added to trusted devices"
                        );
                    }
                    if ans.view_only {
                        // The host keeps its input: not granted, and dropped
                        // here even if a controller sends it anyway.
                        self.input_allowed = false;
                    }
                    let mut granted = vec!["video".to_owned(), "cursor.v1".to_owned()];
                    if !ans.view_only {
                        granted.push("input.v1".into());
                    }
                    self.send_ctrl(Pb::SessionAccepted(peer::SessionAccepted {
                        granted_caps: granted,
                    }));
                    self.phase = Phase::Active;
                    self.start_media();
                    self.start_files();
                    self.audio.start();
                } else {
                    self.send_ctrl(Pb::SessionRejected(peer::SessionRejected {
                        reason: peer::session_rejected::Reason::Declined as i32,
                        retry_after_ms: 0,
                    }));
                    self.end("declined");
                }
            }
            Ev::MediaConfig(c) => {
                tracing::info!(
                    w = c.width,
                    h = c.height,
                    codec = c.codec,
                    fps = c.fps,
                    "video config"
                );
                self.codec = u8::try_from(c.codec).unwrap_or(video::CODEC_H264);
                self.send_ctrl(Pb::VideoConfig(c));
            }
            Ev::Video(frames) => {
                for f in frames {
                    let fr = Frame {
                        id: self.frame_id,
                        key: f.key,
                        codec: self.codec,
                        send_ms: self.now_ms(),
                        data: f.data,
                    };
                    self.frame_id = self.frame_id.wrapping_add(1);
                    self.stat_frames += 1;
                    self.video_bytes_sec += fr.data.len() as u64;
                    if f.key {
                        self.last_key_sent = Some(Instant::now());
                    }
                    // Paced: a keyframe leaves over several ms, not as one burst.
                    let frags = video::fragment(&fr);
                    self.flight
                        .on_sent(fr.id, frags.iter().map(Vec::len).sum(), Instant::now());
                    if self.peer_nack {
                        self.sent_frames.push(fr.id, &frags);
                    }
                    self.pacer.extend(frags);
                }
                self.gate_pending += 1;
                self.drain_pacer(Instant::now());
                self.update_gate(Instant::now());
            }
            Ev::MediaErr(e) => {
                tracing::error!(error = %e, "host media failed");
                self.send_ctrl(Pb::Bye(peer::Bye {
                    reason: peer::bye::Reason::Error as i32,
                }));
                self.end(&format!("screen capture failed: {e}"));
            }
            Ev::Input(m) => {
                if !self.view_only
                    && self.phase == Phase::Active
                    && let Some(b) = m.body
                {
                    match b {
                        // `input.text.v1`: long text goes as several messages.
                        Pb::TextInput(t) => {
                            for part in ctrl::split_text(&t.text, TEXT_CHUNK) {
                                self.send_ctrl(Pb::TextInput(peer::TextInput {
                                    text: part.into(),
                                }));
                            }
                        }
                        b => self.send_ctrl(b),
                    }
                }
            }
            Ev::ViewerClosed(err) => {
                self.send_ctrl(Pb::Bye(peer::Bye {
                    reason: peer::bye::Reason::User as i32,
                }));
                self.end(&err.unwrap_or_else(|| "closed".into()));
            }
        }
        Ok(())
    }
}

/// Back-pressure of the viewer queue: while the viewer is too far behind,
/// frames are dropped; the picture goes on with a keyframe, once the queue is
/// empty (a decoder must never see a frame whose reference was dropped).
#[derive(Default)]
pub(super) struct ViewerGate {
    pub(super) behind: bool,
}

impl ViewerGate {
    /// May a frame (`key`: a keyframe) join the `waiting` ones?
    pub(super) fn admit(&mut self, waiting: usize, key: bool) -> bool {
        if self.behind {
            if waiting > 0 || !key {
                return false;
            }
            self.behind = false;
        } else if waiting >= VIEWER_QUEUE {
            self.behind = true;
            return false;
        }
        true
    }

    /// Ask the sender for a keyframe now? (`needs_key`: already asked for.)
    pub(super) fn wants_key(&self, waiting: usize, needs_key: bool) -> bool {
        self.behind && waiting == 0 && !needs_key
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_slow_viewer_drops_frames_until_a_keyframe_arrives_on_an_empty_queue() {
        let mut g = ViewerGate::default();
        for waiting in 0..VIEWER_QUEUE {
            assert!(g.admit(waiting, false), "room for {waiting}");
        }
        assert!(!g.wants_key(0, false), "not behind yet");
        assert!(!g.admit(VIEWER_QUEUE, true), "full: even a keyframe waits");
        assert!(g.behind);
        // Behind: nothing is taken while frames wait, and only keyframes after.
        assert!(!g.admit(3, true));
        assert!(!g.admit(0, false));
        assert!(!g.wants_key(3, false), "frames still wait");
        assert!(g.wants_key(0, false), "drained: a keyframe is needed");
        assert!(!g.wants_key(0, true), "already asked for");
        assert!(g.admit(0, true));
        assert!(!g.behind);
        assert!(g.admit(1, false), "normal again");
    }
}
