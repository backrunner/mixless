//! Measure the most promising shapes first, while preserving the exact
//! greedy, input-order choice. The tolerance makes ties non-transitive.
use super::Metrics;
const EPSILON: f32 = 1e-4;

#[derive(Clone, Copy)]
pub(super) struct Job {
    pub index: usize,
    pub lower: f32,
    pub solo: f32,
}

type Choice = (usize, f32, Metrics);
pub(super) struct Ranking {
    pub bound: f32,
    by_cost: bool,
    best: Option<Choice>,
    measured: Vec<(f32, Choice)>,
}

impl Ranking {
    pub fn new(bound: f32, by_cost: bool) -> Self {
        Self {
            bound,
            by_cost,
            best: None,
            measured: Vec::new(),
        }
    }

    pub fn record(&mut self, job: Job, merit: f32, cost: f32, metrics: Metrics) {
        // Parallel work may still be using an earlier, looser cutoff.
        if job.lower >= self.bound || merit >= self.bound {
            return;
        }
        let value = (job.index, cost, metrics);
        if self.by_cost {
            // A little slack avoids replay when there are close ties near
            // the minimum. Correctness does not require a particular margin.
            let slack = merit + 5. * EPSILON;
            if slack > merit {
                self.bound = self.bound.min(slack);
            }
            self.measured.push((merit, value));
        } else {
            self.bound = merit - EPSILON;
            self.best = Some(value);
        }
    }

    pub fn finish(mut self, cap: f32) -> Result<Option<Choice>, ()> {
        if !self.by_cost {
            return Ok(self.best);
        }
        self.measured.sort_unstable_by_key(|v| v.1 .0);
        // Every unmeasured but eligible result costs at least 'bound'.
        // Once the first retained result beats even that prefix by the
        // required margin, the prefix can have no effect on later ties.
        // A borderline prefix needs the original ordered pass instead.
        let mut cutoff = self.bound;
        for (merit, choice) in self.measured {
            if merit >= cutoff {
                continue;
            }
            if self.best.is_none() && self.bound < cap && merit >= self.bound - EPSILON {
                return Err(());
            }
            self.best = Some(choice);
            cutoff = merit - EPSILON;
        }
        Ok(self.best)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn select(values: &[(f32, f32)], cap: f32, by_cost: bool) -> Result<Option<usize>, ()> {
        let mut ranking = Ranking::new(cap, by_cost);
        let mut jobs: Vec<_> = values
            .iter()
            .enumerate()
            .map(|(index, &(_, lower))| Job {
                index,
                lower,
                solo: 0.,
            })
            .collect();
        if by_cost {
            jobs.sort_unstable_by(|a, b| a.lower.total_cmp(&b.lower));
        }
        for chunk in jobs.chunks(7) {
            // Simulate workers finishing a whole batch with a stale bound.
            let bound = ranking.bound;
            for &job in chunk {
                let merit = values[job.index].0;
                if job.lower < bound && merit < bound {
                    ranking.record(
                        job,
                        merit,
                        merit,
                        Metrics {
                            uncertainty: 0.,
                            arrival_debt: 0.,
                            loss_cost: None,
                            overlap: 1.,
                        },
                    );
                }
            }
        }
        ranking.finish(cap).map(|v| v.map(|(i, _, _)| i))
    }

    #[test]
    fn a_chain_of_near_ties_requires_original_order() {
        let values = [
            0.10052, 0.10047, 0.10038, 0.10029, 0.1002, 0.10011, 0.10002, 0.1,
        ]
        .map(|v| (v, v));
        assert_eq!(select(&values, 1., true), Err(()));
        assert_eq!(select(&values, 1., false), Ok(Some(6)));
    }

    #[test]
    fn matches_greedy_order_with_and_without_a_budget() {
        let mut seed = 7u32;
        let mut random = || {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            seed >> 16
        };
        for step in [0.00001, EPSILON, 0.002] {
            for cap in [0.1, 0.10031, 0.101, f32::INFINITY] {
                for _ in 0..300 {
                    let values: Vec<_> = (0..64)
                        .map(|_| {
                            let cost = 0.1 + (random() % 128) as f32 * step;
                            (cost, cost - (random() % 200) as f32 * step)
                        })
                        .collect();
                    let mut best = None;
                    let mut limit = cap;
                    for (i, &(merit, _)) in values.iter().enumerate() {
                        if merit < limit {
                            best = Some(i);
                            limit = merit - EPSILON;
                        }
                    }
                    let result =
                        select(&values, cap, true).or_else(|_| select(&values, cap, false));
                    assert_eq!(result, Ok(best));
                }
            }
        }
    }
}
