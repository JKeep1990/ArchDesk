//! Noise/PAKE handshake steps and tunnel setup.

use super::*;

impl Session {
    pub(super) fn handshake_tick(&mut self, now: Instant) -> Result<(), String> {
        if self.cfg.role == Role::Controller && self.hs.is_none() && self.tunnel.is_none() {
            let mut hs = Handshake::new(true, &self.cfg.static_secret, &self.cfg.session_token)?;
            let m1 = hs.write()?;
            self.hs = Some(hs);
            self.hs_out = Some((1, m1));
            self.hs_last = now - Duration::from_secs(1);
        }
        let resend = match (&self.hs_out, self.cfg.role) {
            (Some((1, _)), Role::Controller) => true,
            (Some((3, _)), Role::Controller) => !self.got_data,
            _ => false,
        };
        if resend && now.saturating_duration_since(self.hs_last) >= Duration::from_millis(250) {
            self.hs_last = now;
            if let Some((step, m)) = self.hs_out.clone() {
                let p = wire::hs(self.conn, step, &m);
                self.send_raw(&p);
            }
        }
        Ok(())
    }

    pub(super) fn on_hs(&mut self, step: u8, msg: &[u8]) -> Result<(), String> {
        match (self.cfg.role, step) {
            (Role::Host, 1) => {
                if self.tunnel.is_some() {
                    return Ok(());
                }
                if let Some((_, _, m2)) = self.hs_resp.iter().find(|r| r.0 == msg) {
                    // Our answer was lost: resend it.
                    let p = wire::hs(self.conn, 2, m2);
                    self.send_raw(&p);
                    return Ok(());
                }
                // L2: a malformed message 1 is ignored; a different well-formed
                // one gets its own responder (bounded), so a stray first message
                // can neither block nor replace the real handshake.
                let mut hs =
                    Handshake::new(false, &self.cfg.static_secret, &self.cfg.session_token)?;
                if hs.read(msg).is_err() {
                    tracing::debug!("ignored a malformed handshake message 1");
                    return Ok(());
                }
                let m2 = hs.write()?;
                if self.hs_resp.len() >= HS_RESPONDERS {
                    self.hs_resp.remove(0);
                }
                let p = wire::hs(self.conn, 2, &m2);
                self.hs_resp.push((msg.to_vec(), hs, m2));
                self.send_raw(&p);
            }
            (Role::Controller, 2) => {
                if !matches!(self.hs_out, Some((1, _))) {
                    return Ok(());
                }
                // L2: a forged / garbage message 2 is ignored (the state is
                // kept for the real one).
                let Some(h) = self.hs.as_mut() else {
                    return Ok(());
                };
                if h.read(msg).is_err() {
                    tracing::debug!("ignored a bad handshake message 2");
                    return Ok(());
                }
                let Some(mut hs) = self.hs.take() else {
                    return Ok(());
                };
                let m3 = hs.write()?;
                let p = wire::hs(self.conn, 3, &m3);
                self.hs_out = Some((3, m3));
                self.hs_last = Instant::now();
                self.send_raw(&p);
                self.on_tunnel(hs.finish()?);
            }
            (Role::Host, 3) => {
                if self.tunnel.is_some() {
                    return Ok(());
                }
                // L2: message 3 completes whichever responder it belongs to;
                // bad ones are ignored (the states wait for the real one).
                let Some(k) = self.hs_resp.iter_mut().position(|r| r.1.read(msg).is_ok()) else {
                    tracing::debug!("ignored a bad handshake message 3");
                    return Ok(());
                };
                let (_, hs, _) = self.hs_resp.swap_remove(k);
                self.hs_resp.clear();
                self.hs_out = None;
                self.on_tunnel(hs.finish()?);
                // Tell the controller the handshake completed (stops its msg3 resends).
                self.ping();
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn on_tunnel(&mut self, t: Tunnel) {
        tracing::info!(peer = self.cfg.peer_id, "E2E tunnel established");
        let hh = t.hh.clone();
        let remote = t.remote_static.clone();
        self.tunnel = Some(t);
        self.phase = Phase::Pake;
        self.last_rx = Instant::now();
        self.status(Status::Authenticating);
        if self.cfg.role == Role::Controller {
            // H2: the host is authenticated by its pinned identity key; a
            // different key stops here, before any secret is used.
            let pinned = self.cfg.host_key.clone();
            if !pinned.is_empty() && !ct_eq(&pinned, &remote) {
                tracing::warn!(peer = self.cfg.peer_id, "host key changed: session stopped");
                self.emit(SessionEvent::HostKeyChanged {
                    pinned,
                    presented: remote,
                });
                self.abort("the remote PC's identity key has changed (possible impersonation)");
                return;
            }
            if self.cfg.password.is_empty() && pinned.is_empty() {
                self.abort("connecting without a password needs a known PC: connect once with its password");
                return;
            }
            let secret = if self.cfg.password.is_empty() {
                KEY_ONLY_SECRET
            } else {
                self.cfg.password.as_str()
            };
            let pake = Pake::start(secret, &hh);
            let msg = pake.msg.clone();
            self.pake = Some(pake);
            self.send_ctrl(Pb::Hello(peer::PeerHello {
                proto_ver: Some(peer::ProtoVersion {
                    major: archdesk_proto::PROTO_VERSION.major,
                    minor: archdesk_proto::PROTO_VERSION.minor,
                }),
                caps: CAPS
                    .iter()
                    .map(|c| (*c).to_string())
                    .chain(
                        self.cfg
                            .password
                            .is_empty()
                            .then(|| CAP_KEY_ONLY.to_string()),
                    )
                    .collect(),
                screens: vec![],
                client_ver: env!("CARGO_PKG_VERSION").into(),
                device_salt: vec![],
            }));
            self.send_ctrl(Pb::PakeMsg(peer::PakeMsg { msg }));
        }
    }
}
