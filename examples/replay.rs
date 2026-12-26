//! Held-out, forward-only evaluation. The shadow stack never supplies data
//! to the actual caches. Caches warm and shrink independently for each policy.
use canopy::*;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
const P: usize = 3;
const STEPS: usize = 7;
#[derive(Default)]
struct Cache {
    keys: VecDeque<u32>,
}
impl Cache {
    fn get(&mut self, key: u32, cap: usize) -> bool {
        let hit = self.keys.iter().position(|&k| k == key);
        if let Some(i) = hit {
            self.keys.remove(i);
        }
        self.keys.push_front(key);
        self.keys.truncate(cap);
        hit.is_some()
    }
}
fn replay(kind: &str, mut seed: u64) {
    let start = Instant::now();
    let mut random = |limit: u32| {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        ((seed >> 32) as u32) % limit
    };
    let mut caches: [[Cache; P]; 4] = Default::default();
    let mut shadow = [(); P].map(|_| Reuse::new(28));
    let mut allocations = [[3usize; P]; 4];
    let mut totals = [0u64; 4];
    let mut validated = Shadow::default();
    let mut previous = [3; P];
    let mut moves = 0;
    let mut abstentions = 0;
    let mut predictions = Predictions::new(2);
    let mut rate = Rate::new(20, 2, start);
    for t in 0..72usize {
        let mut curves: [Curve<STEPS>; P] = Default::default();
        let hot = match kind {
            "fast" => t % 3,
            "moving" => (t / 12) % 3,
            _ => 0,
        };
        for n in 0..128 {
            let k = if random(10) < 7 {
                hot
            } else {
                random(3) as usize
            };
            let key = random(if kind == "weak" {
                4096
            } else if k == hot {
                20
            } else {
                8
            });
            let now = start + Duration::from_millis((t * 1000 + n * 7) as u64);
            predictions.demand(&(k, key), now);
            if rate.spend(1, now) {
                predictions.issue((k, key + 1), now + Duration::from_millis(10), 4096);
            }
            let miss = if k == (t / 18) % P { 80 } else { 6 };
            let cost = Duration::from_millis(miss);
            let distance = shadow[k].record(key, 1, Origin::Demand);
            curves[k].observe(distance, 4, cost);
            let wait = |cap: usize| {
                if distance.is_some_and(|d| d <= cap as u64 * 4) {
                    Duration::ZERO
                } else {
                    cost
                }
            };
            validated.observe(Trial {
                baseline: wait(allocations[0][k]),
                candidate: wait(previous[k]),
                origin: Origin::Demand,
            });
            for i in 0..4 {
                if !caches[i][k].get(key, allocations[i][k] * 4) && t >= 12 {
                    totals[i] += miss
                }
            }
        }
        predictions.expire();
        let budget = if kind == "pressure" && (t + 1) % 12 < 6 {
            6
        } else {
            9
        };
        let static_cap = [budget / 3; P];
        let steps: [_; P] = std::array::from_fn(|k| {
            curves[k].steps(Duration::from_secs(1), [1], 1., allocations[2][k])
        });
        let demands: [_; P] = std::array::from_fn(|k| Demand {
            steps: &steps[k],
            floor: 1,
            weight: 1.,
        });
        let joint: [usize; P] = coordinate([budget as u64], &demands)
            .unwrap()
            .try_into()
            .unwrap();
        // Independent 90% target with proportional rationing of extras.
        let desired = curves.each_ref().map(|c| {
            (1..=STEPS)
                .find(|&s| c.benefit(s) >= c.benefit(STEPS) * 0.9)
                .unwrap()
        });
        let mut separate = [1; P];
        for _ in P..budget {
            let Some(k) = (0..P)
                .filter(|&i| separate[i] < desired[i])
                .max_by_key(|&i| desired[i] * 100 / separate[i])
            else {
                break;
            };
            separate[k] += 1;
        }
        let checked = if validated.recommend().decision.is_ok() {
            joint
        } else {
            abstentions += 1;
            static_cap
        };
        previous = joint;
        moves += checked
            .iter()
            .zip(allocations[3])
            .map(|(a, b)| a.abs_diff(b))
            .sum::<usize>();
        allocations = [static_cap, separate, joint, checked];
        for (cache, cap) in caches.iter_mut().zip(allocations) {
            assert!(cap.iter().sum::<usize>() <= budget);
            for (c, n) in cache.iter_mut().zip(cap) {
                c.keys.truncate(n * 4);
            }
        }
    }
    let elapsed = start.elapsed().as_nanos() / 9216;
    for wait in totals {
        print!(",{:.3}", wait as f64 / 7680.)
    }
    let stats = predictions.stats();
    assert_eq!(stats.issued, stats.late + stats.useful + stats.unused);
    println!(
        ",{abstentions},{moves},{},{},{}",
        stats.issued, stats.unused, elapsed
    )
}
fn main() {
    println!(
        "scenario,seed,static_ms,independent_ms,coordinated_ms,validated_ms,abstained,steps_moved,speculative,unused,ns_per_event"
    );
    for kind in ["stable", "moving", "fast", "weak", "pressure"] {
        for seed in 17001..=17012 {
            print!("{kind},{seed}");
            replay(kind, seed);
        }
    }
}
