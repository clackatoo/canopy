# Canopy

A host can account for real resources independently of its prediction quality. Capacity leases release on drop. A rate budget refills with time. `spend_path` checks all levels before spending tokens.

```rust
use canopy::{Capacity, Demand, Step, coordinate};
let memory = Capacity::new(100);
let slice = memory.child(60);
let mut lease = slice.acquire(32).unwrap();
assert!(!lease.resize(61));
assert_eq!(memory.used(), 32);
drop(lease);
let steps = [Step { cost: [32, 1], saved_ms: 5., migration_ms: 1., confidence: 0.8 }];
let demand = Demand { steps: &steps, floor: 0, weight: 1. };
let target = coordinate([100, 2], &[demand]).unwrap();
assert_eq!(target, [1]);
assert_eq!(memory.used(), 0);
```

A target is a count of whole marginal steps. Each step can consume several resources. Floors must be feasible and the number of steps is the ceiling. The coordinator uses a greedy weighted heuristic. Supply savings and migration costs in milliseconds over the same horizon. Keep unrelated scores in a separate policy until calibrated.

A `Policy` can observe local demand and return its own recommendation without any coordinator. `Shadow` accepts paired baseline and candidate wait estimates. Only organic demand advances confidence. Cold, unstable and non-beneficial trials can all decline. `Wait` unions overlapping intervals submitted in start order. `Predictions` counts wasted traffic. Reuse metadata contains keys and costs. Keep payloads and execution with the host.

Run `cargo run --release -p canopy --example replay` to compare independent, coordinated and confidence-gated allocations on the same held-out demand. These are synthetic counterfactuals. The library never starts a thread or launches a speculative request.
