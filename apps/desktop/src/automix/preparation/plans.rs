//! Reusable base plans. Published sequences own their own Arc, so dropping
//! a cache entry cannot invalidate the next transition on a playing deck.
use mixless_protocol::MixPlan;
use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
};

const MAX_ENTRIES: usize = 256;
const MAX_BYTES: usize = 32 * 1024 * 1024;

#[derive(Default)]
pub(in crate::automix) struct Plans {
    entries: HashMap<Arc<str>, Arc<MixPlan>>,
    order: VecDeque<(Arc<str>, usize)>,
    bytes: usize,
}

impl Plans {
    pub(in crate::automix) fn get(&self, key: &str) -> Option<Arc<MixPlan>> {
        self.entries.get(key).cloned()
    }

    pub(in crate::automix) fn insert(&mut self, key: &str, plan: MixPlan) -> Arc<MixPlan> {
        self.store(key, plan, MAX_BYTES)
    }

    fn store(&mut self, key: &str, plan: MixPlan, limit: usize) -> Arc<MixPlan> {
        // A parallel request can finish the same immutable input first.
        if let Some(hit) = self.get(key) {
            return hit;
        }
        let size =
            std::mem::size_of::<MixPlan>() + mixless_mixplan::plan_buffer_bytes(&plan) + key.len();
        let plan = Arc::new(plan);
        if size > limit {
            return plan;
        }
        while self.order.len() >= MAX_ENTRIES || self.bytes > limit - size {
            let (old, bytes) = self.order.pop_front().unwrap();
            self.entries.remove(&old);
            self.bytes -= bytes;
        }
        let key = Arc::<str>::from(key);
        self.order.push_back((key.clone(), size));
        self.entries.insert(key, Arc::clone(&plan));
        self.bytes += size;
        plan
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn curve(nodes: usize) -> MixPlan {
        let mut p = MixPlan::default();
        p.clock.nodes = vec![(0., 1.); nodes];
        p
    }

    #[test]
    fn published_curves_are_shared_and_survive_eviction() {
        let mut cache = Plans::default();
        let limit = 2
            * (std::mem::size_of::<MixPlan>()
                + mixless_mixplan::plan_buffer_bytes(&curve(256))
                + 1);
        let plan = cache.store("a", curve(256), limit);
        assert!(Arc::ptr_eq(&plan, &cache.get("a").unwrap()));
        assert!(Arc::ptr_eq(&plan, &cache.store("a", curve(256), limit)));
        cache.store("b", curve(256), limit);
        assert_eq!(cache.order.len(), 2);
        let large = cache.store("c", curve(400), limit);
        assert_eq!(cache.order.len(), 1);
        assert!(cache.bytes <= limit && cache.get("a").is_none());
        assert_eq!(plan.clock.nodes.len(), 256);
        let oversized = cache.store("d", curve(limit), limit);
        assert_eq!(oversized.clock.nodes.len(), limit);
        assert!(cache.get("d").is_none());
        assert!(Arc::ptr_eq(&large, &cache.get("c").unwrap()));
    }

    #[test]
    fn small_plans_still_obey_the_entry_limit() {
        let mut cache = Plans::default();
        for i in 0..=MAX_ENTRIES {
            cache.insert(&i.to_string(), MixPlan::default());
        }
        assert_eq!(cache.entries.len(), MAX_ENTRIES);
        assert!(cache.get("0").is_none());
        assert_eq!(cache.bytes, cache.order.iter().map(|e| e.1).sum::<usize>());
    }
}
