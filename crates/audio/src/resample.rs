//! Streaming downmix + sample-rate conversion (linear interpolation) from a
//! device format to mono/stereo at any rate. Cheap (no allocation per call
//! after warm-up) and good enough for remote-desktop audio: shared-mode
//! devices run at 44.1/48 kHz, so the ratio is close to 1.

use crate::Format;

pub struct Resampler {
    in_ch: usize,
    out_ch: usize,
    /// Input samples per output sample.
    step: f64,
    /// Position in [prev, block...] (index 0 = last frame of the previous block).
    pos: f64,
    prev: [f32; 2],
    tmp: Vec<[f32; 2]>,
}

/// One input frame -> (L, R) (mono: L = R).
fn downmix(s: &[f32]) -> [f32; 2] {
    match s.len() {
        0 => [0.0; 2],
        1 => [s[0], s[0]],
        2 => [s[0], s[1]],
        n => {
            // L, R, C, LFE, then surround pairs (WAVE_FORMAT_EXTENSIBLE order).
            let c = s[2] * 0.707;
            let (mut l, mut r) = (s[0] + c, s[1] + c);
            for (i, v) in s.iter().enumerate().take(n).skip(4) {
                if i % 2 == 0 {
                    l += v * 0.5;
                } else {
                    r += v * 0.5;
                }
            }
            [l.clamp(-1.0, 1.0), r.clamp(-1.0, 1.0)]
        }
    }
}

impl Resampler {
    pub fn new(input: Format, out_rate: u32, out_ch: usize) -> Resampler {
        Resampler {
            in_ch: usize::from(input.channels.max(1)),
            out_ch: out_ch.clamp(1, 2),
            step: f64::from(input.rate.max(1)) / f64::from(out_rate.max(1)),
            pos: 1.0,
            prev: [0.0; 2],
            tmp: Vec::new(),
        }
    }

    /// Converts interleaved `input` and appends to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.tmp.clear();
        self.tmp.extend(input.chunks_exact(self.in_ch).map(downmix));
        let n = self.tmp.len();
        if n == 0 {
            return;
        }
        let push = |out: &mut Vec<f32>, f: [f32; 2], ch: usize| {
            if ch == 1 {
                out.push((f[0] + f[1]) * 0.5);
            } else {
                out.extend_from_slice(&f);
            }
        };
        if (self.step - 1.0).abs() < 1e-9 {
            for f in &self.tmp {
                push(out, *f, self.out_ch);
            }
            self.prev = self.tmp[n - 1];
            return;
        }
        // Combined sequence: [prev, tmp[0], .., tmp[n-1]] (length n + 1).
        let at = |i: usize| if i == 0 { self.prev } else { self.tmp[i - 1] };
        while self.pos < n as f64 {
            let i = self.pos as usize;
            let f = (self.pos - i as f64) as f32;
            let (a, b) = (at(i), at(i + 1));
            push(
                out,
                [a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f],
                self.out_ch,
            );
            self.pos += self.step;
        }
        self.pos -= n as f64;
        self.prev = self.tmp[n - 1];
    }
}

/// Expands mono/stereo to `channels` interleaved channels (extra channels silent).
pub fn expand(stereo: &[f32], channels: usize, out: &mut Vec<f32>) {
    for f in stereo.as_chunks::<2>().0 {
        match channels {
            0 => {}
            1 => out.push((f[0] + f[1]) * 0.5),
            n => {
                out.extend_from_slice(f);
                out.extend(std::iter::repeat_n(0.0, n - 2));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(rate: u32, ch: usize, n: usize, hz: f32) -> Vec<f32> {
        (0..n)
            .flat_map(|i| {
                let v = (i as f32 * hz * std::f32::consts::TAU / rate as f32).sin() * 0.5;
                std::iter::repeat_n(v, ch)
            })
            .collect()
    }

    #[test]
    fn rate_ratio_and_continuity() {
        let mut r = Resampler::new(
            Format {
                rate: 44_100,
                channels: 2,
            },
            48_000,
            2,
        );
        let input = sine(44_100, 2, 44_100, 440.0);
        let mut out = Vec::new();
        // Odd chunk sizes: the stream must not depend on how it was split.
        for c in input.chunks(2 * 441 + 6) {
            r.process(c, &mut out);
        }
        let frames = out.len() / 2;
        assert!((47_990..=48_010).contains(&frames), "{frames}");
        let max_step = out
            .as_chunks::<2>()
            .0
            .iter()
            .zip(out.as_chunks::<2>().0.iter().skip(1))
            .map(|(a, b)| (a[0] - b[0]).abs())
            .fold(0.0f32, f32::max);
        // 440 Hz at 0.5 amplitude changes < 0.03 per 48 kHz sample.
        assert!(max_step < 0.04, "discontinuity {max_step}");
    }

    #[test]
    fn surround_and_mono() {
        let mut r = Resampler::new(
            Format {
                rate: 48_000,
                channels: 6,
            },
            48_000,
            1,
        );
        let mut out = Vec::new();
        r.process(&[0.2, 0.2, 0.0, 0.9, 0.0, 0.0], &mut out);
        assert_eq!(out.len(), 1);
        assert!((out[0] - 0.2).abs() < 1e-6, "LFE is not mixed in");
        let mut x = Vec::new();
        expand(&[0.1, 0.2], 4, &mut x);
        assert_eq!(x, vec![0.1, 0.2, 0.0, 0.0]);
    }
}
