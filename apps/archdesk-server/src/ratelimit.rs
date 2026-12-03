//! Token buckets (ARCHITECTURE §5.4). Hand-written instead of `governor`:
//! a few dozen lines, no extra dependencies, and the keyed map is bounded.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// A single token bucket.
#[derive(Debug, Clone)]
pub struct Bucket {
    tokens: f64,
    last: Instant,
}

/// Rate (tokens per second) and burst (bucket size).
#[derive(Debug, Clone, Copy)]
pub struct Rate {
    pub per_sec: f64,
    pub burst: f64,
}

impl Rate {
    pub fn per_min(n: u32, burst: u32) -> Rate {
        Rate {
            per_sec: f64::from(n) / 60.0,
            burst: f64::from(burst.max(1)),
        }
    }

    pub fn per_hour(n: u32, burst: u32) -> Rate {
        Rate {
            per_sec: f64::from(n) / 3600.0,
            burst: f64::from(burst.max(1)),
        }
    }

    pub fn per_sec(n: u32, burst: u32) -> Rate {
        Rate {
            per_sec: f64::from(n),
            burst: f64::from(burst.max(1)),
        }
    }
}

impl Bucket {
    pub fn new(rate: Rate, now: Instant) -> Bucket {
        Bucket {
            tokens: rate.burst,
            last: now,
        }
    }

    fn refill(&mut self, rate: Rate, now: Instant) {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + dt * rate.per_sec).min(rate.burst);
        self.last = now;
    }

    /// Takes one token, or returns how long until one is available.
    pub fn take(&mut self, rate: Rate, now: Instant) -> Result<(), Duration> {
        self.refill(rate, now);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            Ok(())
        } else if rate.per_sec <= 0.0 {
            Err(Duration::from_secs(3600))
        } else {
            Err(Duration::from_secs_f64((1.0 - self.tokens) / rate.per_sec))
        }
    }

    /// Takes `n` tokens (e.g. bytes) if available; never goes negative.
    pub fn take_n(&mut self, rate: Rate, now: Instant, n: f64) -> bool {
        self.refill(rate, now);
        if self.tokens >= n {
            self.tokens -= n;
            true
        } else {
            false
        }
    }

    /// Returns a token taken by [`Bucket::take`] (e.g. the action turned out to be free).
    pub fn give_back(&mut self, rate: Rate) {
        self.tokens = (self.tokens + 1.0).min(rate.burst);
    }

    fn is_full(&mut self, rate: Rate, now: Instant) -> bool {
        self.refill(rate, now);
        self.tokens >= rate.burst
    }
}

/// Buckets per key (IP, device ID). Memory is bounded by `max_keys`:
/// full (idle) buckets are pruned first; if the table is still full the
/// request is refused, which fails closed under a key-spraying flood.
pub struct KeyedLimiter<K> {
    rate: Rate,
    max_keys: usize,
    map: Mutex<HashMap<K, Bucket>>,
}

impl<K: Hash + Eq + Clone> KeyedLimiter<K> {
    pub fn new(rate: Rate, max_keys: usize) -> Self {
        KeyedLimiter {
            rate,
            max_keys: max_keys.max(1),
            map: Mutex::new(HashMap::new()),
        }
    }

    pub fn check(&self, key: &K, now: Instant) -> Result<(), Duration> {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(b) = map.get_mut(key) {
            return b.take(self.rate, now);
        }
        if map.len() >= self.max_keys {
            Self::prune_locked(&mut map, self.rate, now);
            if map.len() >= self.max_keys {
                return Err(Duration::from_secs(1));
            }
        }
        let mut b = Bucket::new(self.rate, now);
        let r = b.take(self.rate, now);
        map.insert(key.clone(), b);
        r
    }

    pub fn give_back(&self, key: &K) {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(b) = map.get_mut(key) {
            b.give_back(self.rate);
        }
    }

    /// Drops buckets that have refilled completely (they carry no state).
    pub fn prune(&self, now: Instant) {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        Self::prune_locked(&mut map, self.rate, now);
    }

    fn prune_locked(map: &mut HashMap<K, Bucket>, rate: Rate, now: Instant) {
        map.retain(|_, b| !b.is_full(rate, now));
        if map.capacity() > 64 && map.capacity() > map.len() * 4 {
            map.shrink_to_fit();
        }
    }

    pub fn len(&self) -> usize {
        self.map.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Two-level check: a shared aggregate bucket (e.g. a subnet; `None` = no
/// aggregate limit) and the source's own bucket. The aggregate is taken
/// first, so a source gets a bucket of its own (memory) only within its
/// aggregate's budget; when the source's own bucket refuses, the aggregate
/// token is given back, so one source never uses more of the shared budget
/// than its own rate.
pub fn check_nested<A, B>(
    outer: Option<(&KeyedLimiter<A>, &A)>,
    inner: &KeyedLimiter<B>,
    key: &B,
    now: Instant,
) -> Result<(), Duration>
where
    A: Hash + Eq + Clone,
    B: Hash + Eq + Clone,
{
    if let Some((lim, a)) = outer {
        lim.check(a, now)?;
        if let Err(wait) = inner.check(key, now) {
            lim.give_back(a);
            return Err(wait);
        }
        return Ok(());
    }
    inner.check(key, now)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The aggregate bounds how many per-source buckets one aggregate can
    /// create, and one throttled source cannot drain its neighbours' budget.
    #[test]
    fn nested_bounds_sources_per_aggregate() {
        let t0 = Instant::now();
        let net = KeyedLimiter::new(Rate::per_min(5, 5), 100);
        let ip = KeyedLimiter::new(Rate::per_min(2, 2), 100);
        // One source: 2 accepted, the rest refused by its own bucket.
        for i in 0..10 {
            let r = check_nested(Some((&net, &'a')), &ip, &1u32, t0);
            assert_eq!(r.is_ok(), i < 2, "request {i}");
        }
        // Its neighbours still have the remaining 3 of the shared 5.
        for k in 2..5u32 {
            check_nested(Some((&net, &'a')), &ip, &k, t0).unwrap();
        }
        // Budget used: new sources of this aggregate get no bucket at all.
        for k in 5..1000u32 {
            assert!(check_nested(Some((&net, &'a')), &ip, &k, t0).is_err());
        }
        assert_eq!(ip.len(), 4);
        // Another aggregate is independent; no aggregate = per-source only.
        check_nested(Some((&net, &'b')), &ip, &1000, t0).unwrap();
        check_nested::<char, u32>(None, &ip, &1001, t0).unwrap();
        // The aggregate refills with time.
        check_nested(Some((&net, &'a')), &ip, &5, t0 + Duration::from_secs(12)).unwrap();
    }

    #[test]
    fn bucket_burst_then_rate() {
        let t0 = Instant::now();
        let r = Rate::per_sec(2, 3);
        let mut b = Bucket::new(r, t0);
        for _ in 0..3 {
            b.take(r, t0).unwrap();
        }
        let wait = b.take(r, t0).unwrap_err();
        assert!((wait.as_millis() as i64 - 500).abs() < 5, "{wait:?}");
        b.take(r, t0 + Duration::from_millis(500)).unwrap();
        assert!(b.take(r, t0 + Duration::from_millis(500)).is_err());
    }

    #[test]
    fn keyed_is_per_key_and_bounded() {
        let t0 = Instant::now();
        let l = KeyedLimiter::new(Rate::per_hour(5, 2), 3);
        l.check(&1, t0).unwrap();
        l.check(&1, t0).unwrap();
        assert!(l.check(&1, t0).is_err());
        l.give_back(&1);
        l.check(&1, t0).unwrap();
        l.check(&2, t0).unwrap();
        l.check(&3, t0).unwrap();
        // Table full of non-idle buckets: new keys are refused (fail closed).
        assert!(l.check(&4, t0).is_err());
        // After a full refill everything is pruned.
        l.prune(t0 + Duration::from_secs(3600));
        assert!(l.is_empty());
        l.check(&4, t0 + Duration::from_secs(3600)).unwrap();
    }
}
