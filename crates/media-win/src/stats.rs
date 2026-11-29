//! Latency / counter statistics for the loopback benchmark.

use std::time::Duration;

/// Collects latency samples (microseconds) and reports percentiles.
#[derive(Debug, Default, Clone)]
pub struct Latency {
    samples: Vec<u32>,
}

/// Summary of a latency distribution in milliseconds.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct LatencySummary {
    pub count: usize,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
}

/// Upper bound on stored samples (~10 h at 30 fps); older samples are thinned.
const MAX_SAMPLES: usize = 1 << 20;

impl Latency {
    pub fn push(&mut self, d: Duration) {
        if self.samples.len() >= MAX_SAMPLES {
            // Keep every other sample: preserves the distribution shape.
            let mut i = 0;
            self.samples.retain(|_| {
                i += 1;
                i % 2 == 0
            });
        }
        self.samples
            .push(d.as_micros().min(u128::from(u32::MAX)) as u32);
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    pub fn clear(&mut self) {
        self.samples.clear();
    }

    pub fn summary(&self) -> LatencySummary {
        if self.samples.is_empty() {
            return LatencySummary::default();
        }
        let mut s = self.samples.clone();
        s.sort_unstable();
        let pct = |p: f64| {
            let idx = ((s.len() as f64 - 1.0) * p).round() as usize;
            f64::from(s[idx.min(s.len() - 1)]) / 1000.0
        };
        LatencySummary {
            count: s.len(),
            p50_ms: pct(0.50),
            p95_ms: pct(0.95),
            p99_ms: pct(0.99),
            max_ms: f64::from(*s.last().unwrap_or(&0)) / 1000.0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles() {
        let mut l = Latency::default();
        assert_eq!(l.summary().count, 0);
        for ms in 1..=100 {
            l.push(Duration::from_millis(ms));
        }
        let s = l.summary();
        assert_eq!(s.count, 100);
        assert!((s.p50_ms - 50.0).abs() <= 1.0);
        assert!((s.p95_ms - 95.0).abs() <= 1.0);
        assert_eq!(s.max_ms, 100.0);
    }

    #[test]
    fn bounded_memory() {
        let mut l = Latency::default();
        for _ in 0..(MAX_SAMPLES + 10) {
            l.push(Duration::from_micros(5));
        }
        assert!(l.len() <= MAX_SAMPLES);
        assert_eq!(l.summary().p50_ms, 0.005);
    }
}
