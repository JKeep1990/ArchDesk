//! Control-channel messages from the peer.

use super::*;

impl Session {
    pub(super) fn on_ctrl(&mut self, body: Pb, now: Instant) -> Result<(), String> {
        // H1: until the host proved the password (or, key-only, its pinned
        // key + the key-only PAKE), the controller handles only the handshake.
        if self.cfg.role == Role::Controller
            && !self.host_confirmed
            && !matches!(
                body,
                Pb::PakeMsg(_) | Pb::PakeConfirm(_) | Pb::SessionRejected(_) | Pb::Bye(_)
            )
        {
            if matches!(body, Pb::SessionAccepted(_) | Pb::ConsentPending(_)) {
                self.abort("the remote side did not prove the password (possible impersonation)");
            }
            return Ok(());
        }
        // Chat, clipboard and files: only in an active session.
        let body = match body {
            Pb::Chat(c) => {
                if self.phase == Phase::Active && c.typing && c.text.is_empty() {
                    self.emit(SessionEvent::ChatTyping);
                } else if self.phase == Phase::Active
                    && let Some(text) = self.chat_in.accept(&c.text)
                {
                    self.emit(SessionEvent::Chat {
                        text,
                        ts_ms: c.ts_ms,
                    });
                }
                return Ok(());
            }
            b @ (Pb::ClipOffer(_)
            | Pb::ClipRequest(_)
            | Pb::FsRequest(_)
            | Pb::FsReply(_)
            | Pb::FileAck(_)
            | Pb::FileError(_)) => {
                if self.phase == Phase::Active
                    && let Some(f) = &self.files_tx
                {
                    let _ = f.send(FilesIn::Peer(b));
                }
                return Ok(());
            }
            Pb::PathOffer(o) => {
                // Only after the password and consent: candidates are not revealed earlier.
                if self.phase == Phase::Active {
                    self.on_offer(o, now);
                }
                return Ok(());
            }
            Pb::AudioControl(c) => {
                if self.phase == Phase::Active {
                    self.audio.on_control(c);
                    self.audio_tick();
                }
                return Ok(());
            }
            Pb::AudioState(s) => {
                if self.phase == Phase::Active {
                    self.audio.on_state(s);
                    self.audio_tick();
                }
                return Ok(());
            }
            Pb::Hello(h) if !h.caps.is_empty() => {
                self.audio.set_peer_caps(&h.caps);
                // The peer acknowledges video in its feedback: cap from the start.
                if h.caps.iter().any(|c| c == CAP_FLIGHT) {
                    self.flight.enabled = true;
                }
                self.peer_nack = h.caps.iter().any(|c| c == CAP_NACK);
                self.flow.peer_rich_clip.store(
                    h.caps.iter().any(|c| c == xfer::CAP_CLIP_RICH),
                    Ordering::Relaxed,
                );
                self.emit(SessionEvent::PeerCaps(h.caps.clone()));
                Pb::Hello(h)
            }
            other => other,
        };
        match (self.cfg.role, body) {
            (_, Pb::Bye(_)) => self.end("closed by the remote side"),
            (Role::Host, Pb::Hello(h)) => {
                tracing::info!(caps = ?h.caps, ver = h.client_ver, "peer hello");
                self.peer_key_only = h.caps.iter().any(|c| c == CAP_KEY_ONLY);
            }
            (Role::Host, Pb::PakeMsg(m)) if self.phase == Phase::Pake && self.confirm.is_none() => {
                let (hh, remote) = self
                    .tunnel
                    .as_ref()
                    .map(|t| (t.hh.clone(), t.remote_static.clone()))
                    .unwrap_or_default();
                // M4: trust follows the AUTHENTICATED Noise key; the ID the
                // server reported is only a hint (an unpinned entry needs
                // the consent dialog before its key is pinned).
                let hint = self.cfg.peer_id;
                let trust = self.cfg.trust.clone();
                let by_key = trust.as_ref().and_then(|t| t.find_key(&remote));
                let (trusted, pin_needed, peer) = match (
                    by_key,
                    trust.as_ref().and_then(|t| t.lookup(hint)),
                ) {
                    (Some(id), _) => (true, false, id),
                    (None, Some(k)) if k.is_empty() => (false, true, hint),
                    (None, Some(k)) if ct_eq(&k, &remote) => (true, false, hint),
                    (None, Some(_)) => {
                        tracing::warn!(
                            peer = hint,
                            "trusted device presented a different key: treating it as untrusted (consent dialog)"
                        );
                        (false, false, hint)
                    }
                    (None, None) => (false, false, hint),
                };
                if peer != hint {
                    tracing::info!(hint, peer, "trusted key presented under another ID");
                }
                (self.trusted, self.pin_needed, self.trust_peer) = (trusted, pin_needed, peer);
                if let Some(wait) = locked_out(&remote, trusted, now) {
                    self.send_ctrl(Pb::SessionRejected(peer::SessionRejected {
                        reason: peer::session_rejected::Reason::LockedOut as i32,
                        retry_after_ms: wait.as_millis() as u32,
                    }));
                    self.end("too many wrong passwords");
                    return Ok(());
                }

                // Key-only: a trusted device with a pinned (and matching) key,
                // allowed by the host, that asked for it (empty password).
                self.key_only_auth = self.trusted
                    && !self.pin_needed
                    && self.peer_key_only
                    && self.cfg.trust.as_ref().is_some_and(|t| t.key_only(peer));
                let unattended = trust.as_ref().is_some_and(|t| t.unattended());
                let new_device = unattended && (!self.trusted || self.pin_needed);
                // Read once: what is checked here is what the PAKE uses.
                let permanent =
                    if !self.key_only_auth && (self.trusted || self.pin_needed || unattended) {
                        trust
                            .as_ref()
                            .and_then(|t| t.permanent_password())
                            .filter(|p| !p.is_empty())
                    } else {
                        None
                    };
                if let Some(t) = trust {
                    let declined = |why: String| {
                        let reason = peer::session_rejected::Reason::Declined;
                        Some((reason, why, 0))
                    };
                    let refuse = if new_device {
                        match t.admit_new(peer, permanent.as_deref()) {
                            Err(why) => declined(why),
                            Ok(()) if permanent.is_none() => {
                                declined("permanent password not set (unattended host)".into())
                            }
                            Ok(()) => t.admit(peer).err().map(|(why, ms)| {
                                (peer::session_rejected::Reason::LockedOut, why, ms)
                            }),
                        }
                    } else if unattended && !self.key_only_auth && permanent.is_none() {
                        declined(NOT_PINNED_UNATTENDED.into())
                    } else if self.trusted {
                        t.admit(peer)
                            .err()
                            .map(|(why, ms)| (peer::session_rejected::Reason::LockedOut, why, ms))
                    } else {
                        None
                    };
                    if let Some((reason, why, ms)) = refuse {
                        tracing::warn!(peer, why, "connection refused before PAKE");
                        self.send_ctrl(Pb::SessionRejected(peer::SessionRejected {
                            reason: reason as i32,
                            retry_after_ms: ms,
                        }));
                        self.end(&why);
                        return Ok(());
                    }
                }
                self.new_device = new_device;
                if new_device {
                    // `accept_new` pins (or not) once the password is proven.
                    self.pin_needed = false;
                }
                let password = if self.key_only_auth {
                    tracing::info!(peer, "trusted device, key only (no password)");
                    KEY_ONLY_SECRET.to_owned()
                } else {
                    // Trusted, unpinned and unattended logins: the permanent one.
                    permanent.unwrap_or_else(|| self.cfg.password.clone())
                };
                begin_attempt(&remote, self.trusted, now);
                let pake = Pake::start(&password, &hh);
                let mine = pake.msg.clone();
                match pake.finish(&m.msg) {
                    Ok(c) => self.confirm = Some(c),
                    Err(e) => return Err(format!("PAKE: {e}")),
                }
                self.send_ctrl(Pb::PakeMsg(peer::PakeMsg { msg: mine }));
            }
            (Role::Host, Pb::PakeConfirm(_)) if self.cfg.misbehave == Misbehave::FakeHost => {
                // Test attacker: accept without ever proving the password.
                self.send_ctrl(Pb::SessionAccepted(peer::SessionAccepted::default()));
                self.phase = Phase::Active;
            }
            (Role::Host, Pb::PakeConfirm(c)) if self.phase == Phase::Pake => {
                let ok = self
                    .confirm
                    .as_ref()
                    .is_some_and(|k| ct_eq(&k.controller, &c.mac));
                let key = self
                    .tunnel
                    .as_ref()
                    .map(|t| t.remote_static.clone())
                    .unwrap_or_default();
                note_password(&key, self.trusted, ok);
                let mut refused = None;
                if (self.trusted || self.new_device)
                    && let Some(t) = self.cfg.trust.as_ref()
                {
                    if ok && self.new_device {
                        refused = t.accept_new(self.trust_peer, &key).err();
                    }
                    t.note_auth(self.trust_peer, ok);
                }
                if !ok {
                    self.send_ctrl(Pb::SessionRejected(peer::SessionRejected {
                        reason: peer::session_rejected::Reason::BadPassword as i32,
                        retry_after_ms: 0,
                    }));
                    self.end("wrong password");
                    return Ok(());
                }
                if let Some(why) = refused {
                    self.send_ctrl(Pb::SessionRejected(peer::SessionRejected {
                        reason: peer::session_rejected::Reason::Declined as i32,
                        retry_after_ms: 0,
                    }));
                    self.end(&why);
                    return Ok(());
                }
                let mac = self
                    .confirm
                    .as_ref()
                    .map(|k| k.host.clone())
                    .unwrap_or_default();
                self.send_ctrl(Pb::PakeConfirm(peer::PakeConfirm { mac }));
                if self.trusted || self.new_device {
                    let peer = self.trust_peer;
                    let who = if self.new_device {
                        "new device by the permanent password"
                    } else {
                        "trusted device"
                    };
                    tracing::info!(peer, "auto-accepted {who} {peer} (no consent dialog)");
                    self.status(Status::AutoAccepted);
                    self.phase = Phase::Consent;
                    let _ = self.tx.send(Ev::Consent(ConsentAnswer {
                        accept: true,
                        ..Default::default()
                    }));
                    return Ok(());
                }
                self.send_ctrl(Pb::ConsentPending(peer::ConsentPending {
                    timeout_ms: CONSENT_TIMEOUT.as_millis() as u32,
                }));
                self.phase = Phase::Consent;
                self.status(Status::WaitingConsent);
                if let Some(ask) = self.consent.take() {
                    let tx = self.tx.clone();
                    let peer = self.cfg.peer_id;
                    let _ = std::thread::Builder::new()
                        .name("consent".into())
                        .spawn(move || {
                            let ok = ask(peer, CONSENT_TIMEOUT);
                            if ok.accept && ok.always {
                                tracing::info!(peer, "consent: always allow this device");
                            }
                            let _ = tx.send(Ev::Consent(ok));
                        });
                }
            }
            (Role::Controller, Pb::PakeMsg(m)) if self.phase == Phase::Pake => {
                let Some(pake) = self.pake.take() else {
                    return Ok(());
                };
                let c = pake.finish(&m.msg).map_err(|e| format!("PAKE: {e}"))?;
                let mac = c.controller.clone();
                self.confirm = Some(c);
                self.send_ctrl(Pb::PakeConfirm(peer::PakeConfirm { mac }));
            }
            (Role::Controller, Pb::PakeConfirm(c)) => {
                let ok = self
                    .confirm
                    .as_ref()
                    .is_some_and(|k| ct_eq(&k.host, &c.mac));
                if !ok {
                    self.end(
                        "the remote side could not prove the password (possible interception)",
                    );
                    return Ok(());
                }
                self.host_confirmed = true;
                if self.cfg.host_key.is_empty()
                    && let Some(tn) = self.tunnel.as_ref()
                {
                    let k = tn.remote_static.clone();
                    self.emit(SessionEvent::HostKeyLearned(k));
                }
            }
            (Role::Controller, Pb::ConsentPending(_)) => {
                self.phase = Phase::Consent;
                self.status(Status::WaitingConsent);
            }
            (Role::Controller, Pb::SessionAccepted(acc)) => {
                // The host granted watching only (consent "view only").
                if !acc.granted_caps.is_empty() && !acc.granted_caps.iter().any(|c| c == "input.v1")
                {
                    self.view_only = true;
                    self.emit(SessionEvent::ViewOnlyGranted);
                }
                if self.confirm.is_none() || !self.host_confirmed {
                    self.end("protocol error: accepted without authentication");
                    return Ok(());
                }
                self.phase = Phase::Active;
                self.start_files();
                self.audio.start();
                let (kbps, fps, adaptive) = (self.cfg.max_kbps, self.cfg.fps, self.cfg.adaptive);
                self.send_quality(kbps, fps, adaptive, 100);
            }
            (Role::Controller, Pb::SessionRejected(r)) => {
                let why = match peer::session_rejected::Reason::try_from(r.reason) {
                    Ok(peer::session_rejected::Reason::BadPassword) => "wrong password".to_string(),
                    Ok(peer::session_rejected::Reason::Declined) => {
                        "declined by the remote user".into()
                    }
                    Ok(peer::session_rejected::Reason::Timeout) => {
                        "the remote user did not answer".into()
                    }
                    Ok(peer::session_rejected::Reason::LockedOut) => {
                        format!(
                            "locked out for {} s after wrong passwords",
                            r.retry_after_ms / 1000
                        )
                    }
                    _ => "rejected".into(),
                };
                self.end(&why);
            }
            (Role::Controller, Pb::Hello(h)) => {
                if let Some(v) = &self.viewer_tx {
                    let _ = v.send(ViewerMsg::Screens(h.screens));
                }
            }
            (Role::Controller, Pb::VideoConfig(c)) => {
                if let Some(v) = &self.viewer_tx {
                    let _ = v.send(ViewerMsg::Config(c));
                }
            }
            (Role::Controller, Pb::CaptureState(s)) => {
                tracing::info!(
                    state = s.state,
                    msg = s.message,
                    backend = s.backend,
                    "host capture state"
                );
                if let Some(v) = &self.viewer_tx {
                    let _ = v.send(ViewerMsg::HostState(s));
                }
            }
            (Role::Controller, Pb::CursorPos(c)) => {
                if let Some(v) = &self.viewer_tx {
                    let _ = v.send(ViewerMsg::Cursor(c));
                }
            }
            (Role::Host, msg) if self.phase == Phase::Active => match msg {
                Pb::MouseEvent(m) if self.input_allowed => {
                    if let Some(i) = self.input.as_mut() {
                        i.mouse(&m);
                    }
                }
                Pb::KeyEvent(k) if self.input_allowed => {
                    if let Some(i) = self.input.as_mut() {
                        i.key(&k);
                    }
                }
                Pb::SpecialKey(k) if self.input_allowed => {
                    if let Some(i) = self.input.as_mut() {
                        i.special(k.key);
                    }
                }
                Pb::TextInput(t) if self.input_allowed => {
                    if let Some(i) = self.input.as_mut() {
                        i.text(&t.text);
                    }
                }
                Pb::SelectMonitor(m) => self.media(MediaCmd::Monitor(m.index)),
                Pb::KeyframeRequest(_) => {
                    // Requests crossing a keyframe in flight are coalesced.
                    let min = Duration::from_millis(u64::from(self.srtt_ms).max(500));
                    if self
                        .last_key_sent
                        .is_none_or(|t| now.saturating_duration_since(t) >= min)
                    {
                        self.last_key_sent = Some(now);
                        self.media(MediaCmd::Key);
                    } else {
                        tracing::debug!("keyframe request coalesced (one is in flight)");
                    }
                }
                Pb::QualitySettings(q) => {
                    let adaptive = q.mode != peer::quality_settings::Mode::Manual as i32;
                    self.rate
                        .set_max(q.bitrate_kbps.clamp(100, 100_000), adaptive);
                    let t = self.rate.target;
                    self.media(MediaCmd::Bitrate(t));
                    if q.scale_percent > 0 && q.scale_percent != self.scale {
                        self.scale = q.scale_percent.clamp(25, 100);
                        self.media(MediaCmd::Scale(self.scale));
                    }
                    if q.fps > 0 {
                        // The controller's choice wins over the host default,
                        // within the host's own maximum (`cfg.fps`).
                        self.fps_target = q.fps.clamp(1, self.cfg.fps.clamp(1, MAX_FPS));
                        self.fps_now = self.fps_target;
                        self.media(MediaCmd::Fps(self.fps_now));
                    }
                }
                _ => {}
            },
            _ => {}
        }
        Ok(())
    }
}

/// Splits text into pieces of at most `max` UTF-8 bytes on character
/// boundaries (a `TextInput` must fit one control message).
pub(super) fn split_text(s: &str, max: usize) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = s;
    while !rest.is_empty() {
        let mut end = rest.len().min(max.max(4));
        while !rest.is_char_boundary(end) {
            end -= 1;
        }
        out.push(&rest[..end]);
        rest = &rest[end..];
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_input_splits_on_char_boundaries() {
        assert_eq!(split_text("abc", TEXT_CHUNK), vec!["abc"]);
        assert!(split_text("", TEXT_CHUNK).is_empty());
        let long = "я👋a".repeat(1000);
        let parts = split_text(&long, TEXT_CHUNK);
        assert!(parts.len() > 1);
        assert!(parts.iter().all(|p| !p.is_empty() && p.len() <= TEXT_CHUNK));
        assert_eq!(parts.concat(), long);
        // Every piece encodes within one control message.
        for p in parts {
            let m = PeerMessage {
                body: Some(Pb::TextInput(peer::TextInput { text: p.into() })),
            };
            assert!(m.encode_to_vec().len() <= MAX_INNER - 5);
        }
    }

    #[test]
    fn hosts_advertise_text_input() {
        assert!(CAPS.contains(&CAP_TEXT));
        assert_eq!(CAP_TEXT, "input.text.v1");
    }
}
