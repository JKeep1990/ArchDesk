//! Audio inside the session (ARCHITECTURE §7.2, M8).
//!
//! * `audio.out.opus.v1`: host speakers (loopback) -> controller.
//! * `audio.in.opus.v1`: controller microphone -> host speakers.
//!
//! Both sides must announce the capability; the host decides with its
//! [`AudioPolicy`] (tray toggles live) and reports [`peer::AudioState`]; the
//! controller asks with [`peer::AudioControl`]. The microphone is off at
//! session start, sent only after the host allowed it and the controller
//! user switched it on, and dropped by the host unless allowed (strict).
//! Packets go on [`CH_AUDIO`] (unreliable, no retransmission: a late packet
//! is useless), sent as soon as they are encoded, before bulk data and
//! never queued behind it.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use archdesk_audio::{
    AudioBackend, DEFAULT_KBPS, Encoded, Player, Source, Worker, WorkerCfg, clamp_kbps,
};
use archdesk_proto::peer::{self, peer_message::Body as Pb};

pub const CAP_OUT: &str = "audio.out.opus.v1";
pub const CAP_IN: &str = "audio.in.opus.v1";
/// Inner channel of audio packets.
pub const CH_AUDIO: u8 = 9;
pub const STREAM_SPEAKER: u8 = 0;
pub const STREAM_MIC: u8 = 1;
const MARKER: u8 = 0x80;
pub const HDR: usize = 12;
/// Bandwidth guard: Opus bitrate while the path is congested.
const CONGESTED_KBPS: u32 = 24;
/// Microphone: speech needs less.
const MIC_MAX_KBPS: u32 = 32;

/// Local audio options (Settings > Audio).
#[derive(Clone)]
pub struct AudioOpts {
    /// `None` = this build/PC has no audio (everything stays off).
    pub backend: Option<Arc<dyn AudioBackend>>,
    /// Controller: ask for the host's sound when the session starts.
    pub speaker: bool,
    pub kbps: u32,
    /// Controller playback / microphone device ("" = default).
    pub playback_device: String,
    pub mic_device: String,
    /// Host: play the controller's microphone on this device ("" = default).
    pub host_output_device: String,
}

impl Default for AudioOpts {
    fn default() -> Self {
        AudioOpts {
            backend: None,
            speaker: true,
            kbps: DEFAULT_KBPS,
            playback_device: String::new(),
            mic_device: String::new(),
            host_output_device: String::new(),
        }
    }
}

/// Host permissions for audio in one session (the tray toggles them live).
pub struct AudioPolicy {
    pub speaker: AtomicBool,
    /// [`AudioPolicy::MIC_LOCKED`] | [`AudioPolicy::MIC_OFF`] | [`AudioPolicy::MIC_ON`].
    pub mic: AtomicU8,
}

impl AudioPolicy {
    /// `permissions.microphone = deny`: cannot be switched on in the session.
    pub const MIC_LOCKED: u8 = 0;
    pub const MIC_OFF: u8 = 1;
    pub const MIC_ON: u8 = 2;

    /// From `permissions.audio_out` / `permissions.microphone` (`allow|ask|deny`)
    /// and `audio.share_speaker`: `ask` = allowed after the session was accepted
    /// for sound, off-but-switchable for the microphone; `deny` = never.
    pub fn from_config(share_speaker: bool, audio_out: &str, microphone: &str) -> AudioPolicy {
        let speaker = share_speaker && !audio_out.eq_ignore_ascii_case("deny");
        let mic = if microphone.eq_ignore_ascii_case("allow") {
            Self::MIC_ON
        } else if microphone.eq_ignore_ascii_case("ask") {
            Self::MIC_OFF
        } else {
            Self::MIC_LOCKED
        };
        AudioPolicy {
            speaker: AtomicBool::new(speaker),
            mic: AtomicU8::new(mic),
        }
    }

    pub fn mic_on(&self) -> bool {
        self.mic.load(Ordering::Relaxed) == Self::MIC_ON
    }

    pub fn mic_locked(&self) -> bool {
        self.mic.load(Ordering::Relaxed) == Self::MIC_LOCKED
    }

    /// Tray toggle; false (no change) when the policy forbids the microphone.
    pub fn set_mic(&self, on: bool) -> bool {
        if self.mic_locked() {
            return false;
        }
        self.mic.store(
            if on { Self::MIC_ON } else { Self::MIC_OFF },
            Ordering::Relaxed,
        );
        true
    }
}

/// Audio state for the UI (toolbar, tray indicator).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioStatus {
    /// The peer supports host sound / microphone.
    pub speaker_supported: bool,
    pub mic_supported: bool,
    /// Host policy permits sending host sound.
    pub speaker_allowed: bool,
    /// Host sound is flowing (host: captured and sent).
    pub speaker_on: bool,
    /// The host accepts the controller's microphone.
    pub mic_allowed: bool,
    /// Controller: capturing and sending; host: playing the controller's microphone.
    pub mic_on: bool,
    /// Device problem ("" = none).
    pub note: String,
}

/// Toolbar actions (controller).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCmd {
    Speaker(bool),
    Mic(bool),
    /// 0..=100 % for the incoming sound.
    Volume(u32),
    Mute(bool),
    Bitrate(u32),
}

pub(crate) type SendFn = Arc<dyn Fn(u8, Encoded) -> bool + Send + Sync>;

/// Builds a wire packet.
pub fn packet(stream: u8, e: &Encoded, send_ms: u32) -> Vec<u8> {
    let mut p = Vec::with_capacity(HDR + e.data.len());
    p.push(CH_AUDIO);
    p.push(stream | if e.marker { MARKER } else { 0 });
    p.extend_from_slice(&e.seq.to_le_bytes());
    p.extend_from_slice(&e.ts.to_le_bytes());
    p.extend_from_slice(&send_ms.to_le_bytes());
    p.extend_from_slice(&e.data);
    p
}

/// (stream, seq, ts, send_ms, opus)
pub fn parse(b: &[u8]) -> Option<(u8, u16, u32, u32, &[u8])> {
    if b.len() <= HDR || b[0] != CH_AUDIO {
        return None;
    }
    Some((
        b[1] & 0x03,
        u16::from_le_bytes([b[2], b[3]]),
        u32::from_le_bytes(b[4..8].try_into().ok()?),
        u32::from_le_bytes(b[8..12].try_into().ok()?),
        &b[HDR..],
    ))
}

struct Out {
    player: Arc<Player>,
    _guard: Option<Box<dyn std::any::Any + Send>>,
    err: String,
}

pub(crate) struct Audio {
    host: bool,
    opts: AudioOpts,
    policy: Option<Arc<AudioPolicy>>,
    send: SendFn,
    peer_out: bool,
    peer_in: bool,
    active: bool,
    // controller
    want_speaker: bool,
    want_mic: bool,
    kbps: u32,
    volume: u32,
    muted: bool,
    remote: peer::AudioState,
    control_sent: Option<peer::AudioControl>,
    // host
    req: peer::AudioControl,
    state_sent: Option<peer::AudioState>,
    capture: Option<Worker>,
    out: Option<Out>,
    status: AudioStatus,
    status_dirty: bool,
}

impl Audio {
    pub(crate) fn new(
        host: bool,
        opts: AudioOpts,
        policy: Option<Arc<AudioPolicy>>,
        send: SendFn,
    ) -> Audio {
        Audio {
            host,
            want_speaker: opts.speaker,
            kbps: clamp_kbps(opts.kbps),
            opts,
            policy,
            send,
            peer_out: false,
            peer_in: false,
            active: false,
            want_mic: false,
            volume: 100,
            muted: false,
            remote: peer::AudioState::default(),
            control_sent: None,
            req: peer::AudioControl::default(),
            state_sent: None,
            capture: None,
            out: None,
            status: AudioStatus::default(),
            status_dirty: false,
        }
    }

    pub(crate) fn set_peer_caps(&mut self, caps: &[String]) {
        self.peer_out = caps.iter().any(|c| c == CAP_OUT);
        self.peer_in = caps.iter().any(|c| c == CAP_IN);
    }

    pub(crate) fn start(&mut self) {
        self.active = true;
    }

    pub(crate) fn on_control(&mut self, c: peer::AudioControl) {
        if self.host {
            self.req = c;
        }
    }

    pub(crate) fn on_state(&mut self, s: peer::AudioState) {
        if !self.host {
            self.remote = s;
        }
    }

    /// Controller toolbar; returns a control message to send.
    pub(crate) fn command(&mut self, c: AudioCmd) {
        match c {
            AudioCmd::Speaker(on) => self.want_speaker = on,
            AudioCmd::Mic(on) => self.want_mic = on,
            AudioCmd::Volume(v) => self.volume = v.min(100),
            AudioCmd::Mute(m) => self.muted = m,
            AudioCmd::Bitrate(k) => self.kbps = clamp_kbps(k),
        }
        if let Some(o) = &self.out {
            o.player.set_volume(self.volume);
            o.player.set_muted(self.muted);
        }
    }

    /// May a packet of `stream` from our capture go out now?
    pub(crate) fn may_send(&self, stream: u8) -> bool {
        self.active
            && self.capture.is_some()
            && if self.host {
                stream == STREAM_SPEAKER
            } else {
                stream == STREAM_MIC
            }
    }

    /// A packet from the peer; dropped unless we play that stream now.
    pub(crate) fn on_packet(&mut self, b: &[u8], arrival_ms: u64) {
        let Some((stream, seq, ts, _send_ms, data)) = parse(b) else {
            return;
        };
        let expect = if self.host {
            STREAM_MIC
        } else {
            STREAM_SPEAKER
        };
        if stream != expect || !self.active {
            return;
        }
        if let Some(o) = &self.out {
            o.player.push(seq, ts, data, arrival_ms);
        }
    }

    fn start_capture(&mut self, source: Source, kbps: u32) {
        let Some(be) = self.opts.backend.clone() else {
            return;
        };
        let (stream, channels, voice, device) = match source {
            // Sessions send what the speakers play (a process is a call feature).
            Source::Loopback | Source::Process(_) | Source::SystemExcept(_) => {
                (STREAM_SPEAKER, 2, false, String::new())
            }
            Source::Microphone | Source::Voice => {
                (STREAM_MIC, 1, true, self.opts.mic_device.clone())
            }
        };
        let send = Arc::clone(&self.send);
        tracing::info!(?source, kbps, "audio: capture on");
        self.capture = Some(Worker::spawn(
            be,
            WorkerCfg {
                source,
                device,
                channels,
                voice,
            },
            kbps,
            Box::new(move |e| send(stream, e)),
        ));
    }

    fn start_output(&mut self, device: &str) {
        let Some(be) = self.opts.backend.clone() else {
            return;
        };
        let player = Player::new();
        player.set_volume(self.volume);
        player.set_muted(self.muted);
        let (guard, err) = match be.start_playback(Arc::clone(&player), device) {
            Ok(g) => (Some(g), String::new()),
            Err(e) => {
                tracing::warn!(error = %e, "audio: playback unavailable");
                (None, e)
            }
        };
        tracing::info!(host = self.host, "audio: playback on");
        self.out = Some(Out {
            player,
            _guard: guard,
            err,
        });
    }

    fn note(&self) -> String {
        let c = self.capture.as_ref().map(Worker::note).unwrap_or_default();
        if !c.is_empty() {
            return c;
        }
        self.out
            .as_ref()
            .map(|o| {
                if o.err.is_empty() {
                    o.player.note()
                } else {
                    o.err.clone()
                }
            })
            .unwrap_or_default()
    }

    /// Periodic: applies policy/requests (starts/stops devices), returns a
    /// control message to send. `congested` = the path is overloaded.
    pub(crate) fn tick(&mut self, congested: bool) -> Option<Pb> {
        if !self.active {
            return None;
        }
        let has = self.opts.backend.is_some();
        if self.host {
            let pol = self.policy.clone();
            let speaker_allowed = has
                && self.peer_out
                && pol
                    .as_ref()
                    .is_some_and(|p| p.speaker.load(Ordering::Relaxed));
            let want = speaker_allowed && self.req.speaker;
            if want && self.capture.is_none() {
                self.start_capture(Source::Loopback, clamp_kbps(self.req.bitrate_kbps));
            } else if !want && self.capture.is_some() {
                tracing::info!("audio: host sound off");
                self.capture = None;
            }
            if let Some(w) = &self.capture {
                let k = clamp_kbps(self.req.bitrate_kbps);
                w.set_kbps(if congested { k.min(CONGESTED_KBPS) } else { k });
            }
            let mic_allowed = has && self.peer_in && pol.as_ref().is_some_and(|p| p.mic_on());
            let mic = mic_allowed && self.req.mic;
            if mic && self.out.is_none() {
                let dev = self.opts.host_output_device.clone();
                self.start_output(&dev);
            } else if !mic && self.out.is_some() {
                tracing::info!("audio: controller microphone off");
                self.out = None;
            }
            let st = peer::AudioState {
                speaker: want,
                speaker_allowed,
                mic_allowed,
                mic_playing: mic,
                note: self.note(),
            };
            self.set_status(AudioStatus {
                speaker_supported: self.peer_out && has,
                mic_supported: self.peer_in && has,
                speaker_allowed,
                speaker_on: want,
                mic_allowed,
                mic_on: mic,
                note: st.note.clone(),
            });
            (self.state_sent.as_ref() != Some(&st)).then(|| {
                self.state_sent = Some(st.clone());
                Pb::AudioState(st)
            })
        } else {
            let speaker = self.remote.speaker && self.want_speaker && has;
            if speaker && self.out.is_none() {
                let dev = self.opts.playback_device.clone();
                self.start_output(&dev);
            } else if !speaker && self.out.is_some() {
                self.out = None;
            }
            let mic = has && self.peer_in && self.want_mic && self.remote.mic_allowed;
            if mic && self.capture.is_none() {
                self.start_capture(Source::Microphone, self.kbps.min(MIC_MAX_KBPS));
            } else if !mic && self.capture.is_some() {
                tracing::info!("audio: microphone off");
                self.capture = None;
            }
            self.set_status(AudioStatus {
                speaker_supported: self.peer_out && has,
                mic_supported: self.peer_in && has,
                speaker_allowed: self.remote.speaker_allowed,
                speaker_on: speaker,
                mic_allowed: self.remote.mic_allowed,
                mic_on: mic,
                note: if self.remote.note.is_empty() {
                    self.note()
                } else {
                    self.remote.note.clone()
                },
            });
            let c = peer::AudioControl {
                speaker: self.want_speaker && has,
                mic,
                bitrate_kbps: self.kbps,
            };
            ((self.peer_out || self.peer_in) && self.control_sent.as_ref() != Some(&c)).then(|| {
                self.control_sent = Some(c);
                Pb::AudioControl(c)
            })
        }
    }

    fn set_status(&mut self, s: AudioStatus) {
        if s != self.status {
            self.status = s;
            self.status_dirty = true;
        }
    }

    pub(crate) fn take_status(&mut self) -> Option<AudioStatus> {
        std::mem::take(&mut self.status_dirty).then(|| self.status.clone())
    }

    pub(crate) fn stats(&self) -> Option<archdesk_audio::PlayerStats> {
        self.out.as_ref().map(|o| o.player.stats())
    }

    pub(crate) fn stop(&mut self) {
        if let Some(s) = self.stats() {
            tracing::info!(?s, "audio: playback stats");
        }
        self.active = false;
        self.capture = None;
        self.out = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_round_trip() {
        let e = Encoded {
            seq: 65_535,
            ts: 123_456,
            marker: true,
            data: vec![1, 2, 3],
        };
        let p = packet(STREAM_MIC, &e, 777);
        assert_eq!(p.len(), HDR + 3);
        assert_eq!(
            parse(&p),
            Some((STREAM_MIC, 65_535, 123_456, 777, &[1u8, 2, 3][..]))
        );
        assert!(parse(&p[..HDR]).is_none());
    }

    #[test]
    fn policy_from_config() {
        let p = AudioPolicy::from_config(true, "ask", "deny");
        assert!(p.speaker.load(Ordering::Relaxed));
        assert!(!p.set_mic(true) && !p.mic_on());
        let p = AudioPolicy::from_config(true, "deny", "ask");
        assert!(!p.speaker.load(Ordering::Relaxed) && !p.mic_on());
        assert!(p.set_mic(true) && p.mic_on());
        assert!(AudioPolicy::from_config(false, "allow", "allow").mic_on());
        assert!(
            !AudioPolicy::from_config(false, "allow", "allow")
                .speaker
                .load(Ordering::Relaxed)
        );
    }
}
