#![doc = include_str!("../README.md")]
//! Runtime-independent accounting and policy evaluation. Targets are advisory.
//! Permits enforce real limits independently of estimator quality.
#![forbid(unsafe_code)]
mod policy;
pub use policy::*;
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
pub struct Capacity(Arc<Pool>);
#[derive(Debug)]
struct Pool {
    limit: usize,
    used: AtomicUsize,
    parent: Option<Capacity>,
}
#[derive(Debug)]
#[must_use = "dropping the permit returns its reservation"]
pub struct Permit {
    pool: Capacity,
    amount: usize,
}
impl Capacity {
    pub fn new(limit: usize) -> Self {
        Self(Arc::new(Pool {
            limit,
            used: 0.into(),
            parent: None,
        }))
    }
    pub fn child(&self, limit: usize) -> Self {
        Self(Arc::new(Pool {
            limit,
            used: 0.into(),
            parent: Some(self.clone()),
        }))
    }
    pub fn used(&self) -> usize {
        self.0.used.load(Relaxed)
    }
    pub fn limit(&self) -> usize {
        self.0.limit
    }
    fn reserve(&self, n: usize) -> bool {
        if self
            .0
            .used
            .try_update(Relaxed, Relaxed, |old| {
                old.checked_add(n).filter(|v| *v <= self.0.limit)
            })
            .is_err()
        {
            return false;
        }
        if let Some(parent) = &self.0.parent
            && !parent.reserve(n)
        {
            self.0.used.fetch_sub(n, Relaxed);
            return false;
        }
        true
    }
    fn release(&self, n: usize) {
        self.0.used.fetch_sub(n, Relaxed);
        if let Some(parent) = &self.0.parent {
            parent.release(n)
        }
    }
    pub fn acquire(&self, n: usize) -> Option<Permit> {
        self.reserve(n).then(|| Permit {
            pool: self.clone(),
            amount: n,
        })
    }
}
impl Permit {
    pub fn amount(&self) -> usize {
        self.amount
    }
    pub fn resize(&mut self, target: usize) -> bool {
        if target < self.amount {
            self.pool.release(self.amount - target)
        } else if target > self.amount && !self.pool.reserve(target - self.amount) {
            return false;
        }
        self.amount = target;
        true
    }
}
impl Drop for Permit {
    fn drop(&mut self) {
        self.pool.release(self.amount)
    }
}

/// Integer token bucket. Sub-token fractions survive frequent observations.
pub struct Rate {
    per_second: u64,
    burst: u64,
    scaled: u128,
    last: Instant,
}
impl Rate {
    const UNIT: u128 = 1_000_000_000;
    pub fn new(per_second: u64, burst: u64, now: Instant) -> Self {
        Self {
            per_second,
            burst,
            scaled: burst as u128 * Self::UNIT,
            last: now,
        }
    }
    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.last).as_nanos();
        self.last = self.last.max(now);
        self.scaled = self
            .scaled
            .saturating_add(elapsed.saturating_mul(self.per_second as u128))
            .min(self.burst as u128 * Self::UNIT);
    }
    pub fn spend(&mut self, n: u64, now: Instant) -> bool {
        self.refill(now);
        let charge = n as u128 * Self::UNIT;
        if charge > self.scaled {
            return false;
        }
        self.scaled -= charge;
        true
    }
}
#[derive(Clone, Copy, Debug)]
pub struct Step<const N: usize> {
    pub cost: [u64; N],
    pub saved_ms: f64,
    pub confidence: f64,
    pub migration_ms: f64,
}
pub struct Demand<'a, const N: usize> {
    pub steps: &'a [Step<N>],
    pub floor: usize,
    pub weight: f64,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    Infeasible,
    Invalid,
}
/// Allocate whole marginal steps. No credit for a partial bundle. Greedy
/// utility per share of original capacity is a heuristic, not an optimiser.
pub fn coordinate<const N: usize>(
    budget: [u64; N],
    requests: &[Demand<'_, N>],
) -> Result<Vec<usize>, Refusal> {
    let mut left = budget;
    let mut choices = vec![0; requests.len()];
    for (i, d) in requests.iter().enumerate() {
        if d.floor > d.steps.len()
            || !d.weight.is_finite()
            || d.weight < 0.
            || d.steps.iter().any(|s| {
                !(0.0..=1.0).contains(&s.confidence)
                    || !s.saved_ms.is_finite()
                    || !s.migration_ms.is_finite()
                    || s.migration_ms < 0.
            })
        {
            return Err(Refusal::Invalid);
        }
        for s in &d.steps[..d.floor] {
            for (l, c) in left.iter_mut().zip(s.cost) {
                *l = l.checked_sub(c).ok_or(Refusal::Infeasible)?
            }
            choices[i] += 1;
        }
    }
    // A reuse curve can start with empty buckets. Charge through the
    // first net-positive prefix as a single bid. Recompute only the
    // winning demand, since reducing capacity cannot revive a losing bid.
    let bid = |i: usize, start: usize| {
        let d = &requests[i];
        let mut cost = [0u64; N];
        let mut net = 0.;
        for (n, step) in d.steps[start..].iter().enumerate() {
            for (c, add) in cost.iter_mut().zip(step.cost) {
                *c = c.checked_add(add)?;
            }
            net += step.saved_ms * step.confidence - step.migration_ms;
            if net > 0. {
                let share = cost
                    .iter()
                    .zip(budget)
                    .map(|(c, b)| *c as f64 / b.max(1) as f64)
                    .sum::<f64>()
                    .max(f64::EPSILON);
                let score = net * d.weight / share;
                return (score > 0.).then_some((score, cost, n + 1));
            }
        }
        None
    };
    let mut bids: Vec<_> = choices
        .iter()
        .enumerate()
        .map(|(i, &c)| bid(i, c))
        .collect();
    loop {
        let mut best = None;
        let mut score = 0.;
        let mut grants = usize::MAX;
        for (i, entry) in bids.iter().enumerate() {
            let Some((candidate, cost, n)) = *entry else {
                continue;
            };
            if cost.iter().zip(left).any(|(c, l)| *c > l) {
                continue;
            }
            let granted = choices[i] - requests[i].floor;
            if candidate > score || (candidate == score && granted < grants) {
                score = candidate;
                grants = granted;
                best = Some((i, cost, n));
            }
        }
        let Some((i, cost, n)) = best else { break };
        for (l, c) in left.iter_mut().zip(cost) {
            *l -= c
        }
        choices[i] += n;
        bids[i] = bid(i, choices[i]);
    }
    Ok(choices)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Demand,
    Prefetch,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Abstain {
    Cold,
    Unstable,
    NoBenefit,
}
#[derive(Debug, Clone, Copy)]
pub struct Estimate {
    pub samples: u64,
    pub saved_ms: f64,
    pub confidence: f64,
    pub migration_ms: f64,
    pub decision: Result<(), Abstain>,
}
pub trait Policy {
    type Observation;
    type Recommendation;
    fn observe(&mut self, input: Self::Observation);
    fn recommend(&self) -> Self::Recommendation;
}
/// A pair of counterfactual waits for one organic interaction. The caller
/// supplies the alternative estimate. Shadow never fetches or reserves.
pub struct Trial {
    pub origin: Origin,
    pub baseline: Duration,
    pub candidate: Duration,
}
#[derive(Default)]
pub struct Shadow {
    n: u64,
    fast: f64,
    slow: f64,
    variance: f64,
    migration_ms: f64,
}
impl Shadow {
    pub fn new(migration: Duration) -> Self {
        Self {
            migration_ms: migration.as_secs_f64() * 1000.,
            ..Default::default()
        }
    }
}
impl Policy for Shadow {
    type Observation = Trial;
    type Recommendation = Estimate;
    fn observe(&mut self, input: Trial) {
        if input.origin != Origin::Demand {
            return;
        }
        let x = (input.baseline.as_secs_f64() - input.candidate.as_secs_f64()) * 1000.;
        self.n = self.n.saturating_add(1);
        self.fast += (x - self.fast) / (self.n.min(8) as f64);
        let delta = x - self.slow;
        let alpha = 1. / self.n.min(128) as f64;
        self.slow += alpha * delta;
        self.variance = (1. - alpha) * (self.variance + alpha * delta * delta);
    }
    fn recommend(&self) -> Estimate {
        let noise = (self.variance / self.n.clamp(1, 128) as f64).sqrt();
        let drift = (self.fast - self.slow).abs();
        let confidence = (self.n.min(32) as f64 / 32.)
            * (self.slow.abs() / (self.slow.abs() + 2. * noise + drift + 1e-9));
        let decision = if self.n < 32 {
            Err(Abstain::Cold)
        } else if self.fast.min(self.slow) <= self.migration_ms {
            Err(Abstain::NoBenefit)
        } else if confidence < 0.7 {
            Err(Abstain::Unstable)
        } else {
            Ok(())
        };
        Estimate {
            samples: self.n,
            saved_ms: self.slow,
            confidence,
            migration_ms: self.migration_ms,
            decision,
        }
    }
}
/// Count the union of waits within an interaction, submitted in start order.
#[derive(Default)]
pub struct Wait {
    last: Option<Instant>,
    elapsed: Duration,
}
impl Wait {
    pub fn add(&mut self, from: Instant, to: Instant) {
        self.elapsed += to.saturating_duration_since(self.last.unwrap_or(from).max(from));
        self.last = Some(self.last.unwrap_or(to).max(to));
    }
    pub fn elapsed(&self) -> Duration {
        self.elapsed
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rollback_and_refill() {
        let pool = Capacity::new(8);
        let a = pool.child(6);
        let b = pool.child(6);
        let mut permit = a.acquire(5).unwrap();
        assert!(b.acquire(4).is_none());
        assert_eq!(b.used(), 0);
        assert!(permit.resize(2));
        let other = b.acquire(6).unwrap();
        assert!(!permit.resize(3));
        assert_eq!(pool.used(), 8);
        drop((permit, other));
        assert_eq!(pool.used(), 0);
        let t = Instant::now();
        let mut rate = Rate::new(10, 2, t);
        assert!(rate.spend(2, t));
        for i in 1..=100 {
            assert_eq!(rate.spend(1, t + Duration::from_millis(i)), i == 100)
        }
    }
    #[test]
    fn sparse_curves_and_equal_bids() {
        let step = Step {
            cost: [1],
            saved_ms: 1.,
            migration_ms: 0.,
            confidence: 1.,
        };
        let sparse = [0., 0., 10., 0.].map(|saved_ms| Step { saved_ms, ..step });
        let request = [Demand {
            steps: &sparse,
            floor: 0,
            weight: 1.,
        }];
        assert_eq!(coordinate([4], &request), Ok(vec![3]));
        assert_eq!(coordinate([2], &request), Ok(vec![0]));
        let steps = [step; 4];
        let ties = [(); 2].map(|_| Demand {
            steps: &steps,
            floor: 0,
            weight: 1.,
        });
        assert_eq!(coordinate([4], &ties), Ok(vec![2, 2]));
    }
    #[test]
    fn competing_windows() {
        let step = Step {
            cost: [4, 2],
            saved_ms: 4.,
            migration_ms: 0.,
            confidence: 1.,
        };
        let curve = [step, step];
        let requests = [
            Demand {
                steps: &curve,
                floor: 1,
                weight: 1.,
            },
            Demand {
                steps: &curve,
                floor: 1,
                weight: 2.,
            },
        ];
        assert_eq!(coordinate([100, 6], &requests), Ok(vec![1, 2]));
        assert_eq!(coordinate([7, 100], &requests), Err(Refusal::Infeasible));
    }
    #[test]
    fn ignores_prefetch_and_abstains_after_regime_change() {
        let mut s = Shadow::default();
        let ms = Duration::from_millis;
        for _ in 0..64 {
            s.observe(Trial {
                origin: Origin::Prefetch,
                baseline: ms(100),
                candidate: ms(0),
            });
            s.observe(Trial {
                origin: Origin::Demand,
                baseline: ms(5),
                candidate: ms(2),
            });
        }
        assert!(s.recommend().decision.is_ok());
        assert_eq!(s.recommend().samples, 64);
        for _ in 0..8 {
            s.observe(Trial {
                origin: Origin::Demand,
                baseline: ms(2),
                candidate: ms(15),
            })
        }
        assert!(s.recommend().decision.is_err());
        let start = Instant::now();
        let mut w = Wait::default();
        w.add(start, start + ms(16));
        w.add(start + ms(5), start + ms(20));
        assert_eq!(w.elapsed(), ms(20));
    }
}
