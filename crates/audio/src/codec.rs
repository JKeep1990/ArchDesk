//! Opus wrappers: fixed 20 ms frames at 48 kHz, VBR, in-band FEC, DTX.
//! The decoder always produces stereo (mono packets are upmixed by Opus).

use rusty_opus::{Application, OpusDecoder, OpusEncoder};

use crate::{FRAME, RATE, clamp_kbps};

/// Largest Opus packet for one frame.
pub const MAX_PACKET: usize = 1275;

pub struct Encoder {
    enc: OpusEncoder,
    channels: usize,
    kbps: u32,
    out: Vec<u8>,
}

impl Encoder {
    /// `voice`: speech tuning (microphone); otherwise general audio (speakers).
    pub fn new(channels: usize, voice: bool, kbps: u32) -> Result<Encoder, String> {
        let app = if voice {
            Application::Voip
        } else {
            Application::Audio
        };
        let mut enc =
            OpusEncoder::new(RATE as i32, channels, app).map_err(|e| format!("opus: {e}"))?;
        // Moderate complexity: a few % of one core at most for 48 kHz stereo.
        enc.complexity = 5;
        enc.use_inband_fec = true;
        enc.packet_loss_perc = 5;
        enc.use_dtx = true;
        let mut e = Encoder {
            enc,
            channels,
            kbps: 0,
            out: vec![0; MAX_PACKET],
        };
        e.set_kbps(kbps);
        Ok(e)
    }

    pub fn set_kbps(&mut self, kbps: u32) {
        let k = clamp_kbps(kbps);
        if k != self.kbps {
            self.kbps = k;
            self.enc.bitrate_bps = (k * 1000) as i32;
        }
    }

    pub fn kbps(&self) -> u32 {
        self.kbps
    }

    /// One frame ([`FRAME`] samples per channel, interleaved) -> one packet.
    /// A packet of <= 2 bytes is a DTX "nothing to code" frame.
    pub fn encode(&mut self, pcm: &[f32]) -> Result<Vec<u8>, String> {
        if pcm.len() != FRAME * self.channels {
            return Err("opus: bad frame length".into());
        }
        let n = self
            .enc
            .encode(pcm, FRAME, &mut self.out)
            .map_err(|e| format!("opus: {e}"))?;
        Ok(self.out[..n].to_vec())
    }
}

pub struct Decoder {
    dec: OpusDecoder,
    buf: Vec<f32>,
}

impl Default for Decoder {
    fn default() -> Self {
        Decoder::new()
    }
}

impl Decoder {
    pub fn new() -> Decoder {
        Decoder {
            // 48 kHz stereo is always valid.
            dec: OpusDecoder::new(RATE as i32, 2).unwrap_or_else(|_| unreachable!()),
            // Up to 120 ms per packet.
            buf: vec![0.0; FRAME * 6 * 2],
        }
    }

    /// Decodes a packet (stereo interleaved). A malformed packet = concealment.
    pub fn decode(&mut self, data: &[u8]) -> &[f32] {
        match self.dec.decode(data, FRAME * 6, &mut self.buf) {
            Ok(n) => &self.buf[..n * 2],
            Err(_) => self.conceal(),
        }
    }

    /// Packet-loss concealment for one frame.
    pub fn conceal(&mut self) -> &[f32] {
        match self.dec.decode(&[], FRAME, &mut self.buf) {
            Ok(n) => &self.buf[..n * 2],
            Err(_) => {
                self.buf[..FRAME * 2].fill(0.0);
                &self.buf[..FRAME * 2]
            }
        }
    }

    /// Recovers the lost frame before `next` from its in-band FEC (or conceals).
    pub fn recover(&mut self, next: &[u8]) -> &[f32] {
        match self.dec.decode_fec(next, FRAME, &mut self.buf) {
            Ok(n) => &self.buf[..n * 2],
            Err(_) => self.conceal(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn tone(frame_no: usize, ch: usize) -> Vec<f32> {
        (0..FRAME)
            .flat_map(|i| {
                let t = (frame_no * FRAME + i) as f32 / RATE as f32;
                let v = (t * 440.0 * std::f32::consts::TAU).sin() * 0.4;
                std::iter::repeat_n(v, ch)
            })
            .collect()
    }

    fn rms(x: &[f32]) -> f32 {
        (x.iter().map(|v| v * v).sum::<f32>() / x.len().max(1) as f32).sqrt()
    }

    #[test]
    fn round_trip_and_bitrate() {
        for (ch, voice) in [(2, false), (1, true)] {
            let mut e = Encoder::new(ch, voice, 40).unwrap();
            let mut d = Decoder::new();
            let mut bytes = 0;
            let mut out_rms = 0.0;
            for f in 0..50 {
                let p = e.encode(&tone(f, ch)).unwrap();
                assert!(p.len() > 2 && p.len() <= MAX_PACKET);
                bytes += p.len();
                let pcm = d.decode(&p);
                assert_eq!(pcm.len(), FRAME * 2);
                if f > 5 {
                    out_rms += rms(pcm);
                }
            }
            // 1 s of audio: average close to the target (VBR), well under 64 kbit/s.
            let kbps = bytes * 8 / 1000;
            assert!((20..=60).contains(&kbps), "{kbps} kbit/s");
            let avg = out_rms / 44.0;
            assert!((0.2..0.4).contains(&avg), "decoded level {avg}");
        }
    }

    #[test]
    fn silence_is_tiny_and_garbage_is_concealed() {
        let mut e = Encoder::new(2, false, 64).unwrap();
        let silent = vec![0.0; FRAME * 2];
        let sizes: Vec<usize> = (0..30).map(|_| e.encode(&silent).unwrap().len()).collect();
        assert!(sizes[20..].iter().all(|s| *s <= 3), "DTX: {sizes:?}");
        let mut d = Decoder::new();
        assert_eq!(d.decode(&[0xff, 0xff, 0xff, 0x01]).len() % 2, 0);
        assert_eq!(d.conceal().len(), FRAME * 2);
        assert!(e.encode(&silent[..10]).is_err());
    }
}
