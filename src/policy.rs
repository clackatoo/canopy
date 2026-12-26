//! Metadata-only controls. A recommendation never performs speculative I/O.
use super::*;
use std::collections::VecDeque;

/// Bounded shadow recency stack. The returned cost is the minimum capacity
/// which would have retained the key, including intervening distinct keys.
/// Supply fixed weights per key. Missing means cold or outside the sample.
pub struct Reuse<K> {
    keys: VecDeque<(K, u64)>,
    limit: usize,
}
impl<K: Eq> Reuse<K> {
    pub fn new(limit: usize) -> Self {
        Self {
            keys: VecDeque::with_capacity(limit),
            limit,
        }
    }
    pub fn record(&mut self, key: K, cost: u64, origin: Origin) -> Option<u64> {
        if origin != Origin::Demand || self.limit == 0 {
            return None;
        }
        let mut bytes = 0u64;
        let hit = self.keys.iter().position(|(k, w)| {
            bytes = bytes.saturating_add(*w);
            *k == key
        });
        if let Some(index) = hit {
            self.keys.remove(index);
        } else if self.keys.len() == self.limit {
            self.keys.pop_back();
        }
        self.keys.push_front((key, cost));
        hit.map(|_| bytes)
    }
}

/// Predictions are separate from ordinary demand. A useful prediction only
/// earns credit if it was ready on time. Expiry counts its unused cost.
#[derive(Default, Clone, Copy, Debug)]
pub struct Speculation {
    pub issued: u64,
    pub useful: u64,
    pub late: u64,
    pub unused: u64,
    pub spent_bytes: u64,
    pub wasted_bytes: u64,
}
pub struct Predictions<K> {
    pending: VecDeque<(K, Instant, u64)>,
    limit: usize,
    stats: Speculation,
}
impl<K: Eq> Predictions<K> {
    pub fn new(limit: usize) -> Self {
        Self {
            pending: VecDeque::with_capacity(limit),
            limit,
            stats: Speculation::default(),
        }
    }
    pub fn stats(&self) -> Speculation {
        self.stats
    }
    fn discard(&mut self) {
        if let Some((_, _, bytes)) = self.pending.pop_front() {
            self.stats.unused += 1;
            self.stats.wasted_bytes = self.stats.wasted_bytes.saturating_add(bytes)
        }
    }
    pub fn expire(&mut self) {
        while !self.pending.is_empty() {
            self.discard()
        }
    }
    pub fn issue(&mut self, key: K, ready: Instant, bytes: u64) -> bool {
        if self.limit == 0 || self.pending.iter().any(|(k, _, _)| *k == key) {
            return false;
        }
        if self.pending.len() == self.limit {
            self.discard()
        }
        self.pending.push_back((key, ready, bytes));
        self.stats.issued += 1;
        self.stats.spent_bytes = self.stats.spent_bytes.saturating_add(bytes);
        true
    }
    pub fn demand(&mut self, key: &K, at: Instant) -> bool {
        let Some(index) = self.pending.iter().position(|(k, _, _)| k == key) else {
            return false;
        };
        let (_, ready, _) = self.pending.remove(index).unwrap();
        if ready <= at {
            self.stats.useful += 1;
            true
        } else {
            self.stats.late += 1;
            false
        }
    }
}

/// Marginal waiting saved per second for each additional allocation unit.
/// Training and evaluation windows remain distinct. Never credit a request
/// more than once on the same curve. The unit is a host-chosen page or bundle.
pub struct Curve<const N: usize> {
    hits: [f64; N],
    samples: u64,
}
impl<const N: usize> Default for Curve<N> {
    fn default() -> Self {
        Self {
            hits: [0.; N],
            samples: 0,
        }
    }
}
impl<const N: usize> Curve<N> {
    pub fn observe(&mut self, distance: Option<u64>, unit: u64, miss: Duration) {
        assert!(unit > 0);
        self.samples += 1;
        if let Some(bytes) = distance
            && let Ok(index) = usize::try_from(bytes.saturating_sub(1) / unit)
            && let Some(slot) = self.hits.get_mut(index)
        {
            *slot += miss.as_secs_f64() * 1000.;
        }
    }
    pub fn benefit(&self, units: usize) -> f64 {
        self.hits[..units.min(N)].iter().sum()
    }
    pub fn steps<const R: usize>(
        &self,
        period: Duration,
        cost: [u64; R],
        migration_ms: f64,
        current: usize,
    ) -> [Step<R>; N] {
        assert!(!period.is_zero());
        std::array::from_fn(|i| Step {
            cost,
            saved_ms: self.hits[i] / period.as_secs_f64(),
            confidence: self.samples.min(32) as f64 / 32.,
            migration_ms: if i < current {
                0.
            } else {
                migration_ms / period.as_secs_f64()
            },
        })
    }
}

/// A rate hierarchy is a path of buckets (for example machine, link, flow).
/// Check all buckets before deducting any tokens. The owner serializes spend.
pub fn spend_path(path: &mut [&mut Rate], n: u64, now: Instant) -> bool {
    let cost = n as u128 * Rate::UNIT;
    for b in path.iter_mut() {
        b.refill(now);
        if b.scaled < cost {
            return false;
        }
    }
    for b in path.iter_mut() {
        b.scaled -= cost
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn weighted_reuse_credits_once() {
        let mut stack = Reuse::new(2);
        let mut c = Curve::<4>::default();
        for (k, n) in [(1, 4), (2, 5), (1, 4)] {
            c.observe(
                stack.record(k, n, Origin::Demand),
                4,
                Duration::from_millis(10),
            )
        }
        assert_eq!(c.benefit(2), 0.);
        assert_eq!(c.benefit(4), 10.);
        assert_eq!(stack.record(3, 5, Origin::Prefetch), None);
        assert_eq!(stack.record(2, 5, Origin::Demand), Some(9));
        let steps = c.steps(Duration::from_millis(500), [4], 2., 2);
        assert_eq!((steps[2].saved_ms, steps[2].migration_ms), (20., 4.));
    }
    #[test]
    fn shared_parent_is_only_charged_for_accepted_spend() {
        let t = Instant::now();
        let mut a = Rate::new(1, 4, t);
        let mut b = Rate::new(2, 2, t);
        assert!(!spend_path(&mut [&mut a, &mut b], 3, t));
        assert!(spend_path(&mut [&mut a, &mut b], 2, t));
        assert!(a.spend(2, t));
        assert!(!a.spend(1, t));
    }
    #[test]
    fn predictions_are_charged_when_late_or_unused() {
        let t = Instant::now();
        let mut p = Predictions::new(2);
        for k in 1..=3 {
            assert!(p.issue(k, t + Duration::from_secs(k), 100))
        }
        assert!(!p.demand(&3, t));
        assert!(p.demand(&2, t + Duration::from_secs(5)));
        assert_eq!(p.stats().wasted_bytes, 100);
        assert_eq!(p.stats().useful, 1);
        assert_eq!(p.stats().late, 1);
    }
}
