//! Direct-mapped, per-track answers for the lifetime of the vocal index.
//! Concurrent queries never queue behind a shared map or wait for a miss.
use super::Continuation;
use std::sync::{
    atomic::{AtomicU64, Ordering::Relaxed},
    OnceLock,
};

// 256 KiB per queried track. Hash collisions evict a result, never alias
// adjacent source times. A zero word denotes an empty slot.
const BITS: u32 = 15;
#[derive(Default)]
pub(super) struct Replies(OnceLock<Box<[AtomicU64]>>);

impl Replies {
    fn slot(bits: u32) -> usize {
        (bits.wrapping_mul(0x9e37_79b1) >> (32 - BITS)) as usize
    }
    pub(super) fn get(
        &self,
        sec: f32,
        compute: impl FnOnce() -> Option<Continuation>,
    ) -> Option<Continuation> {
        let slots = self
            .0
            .get_or_init(|| (0..1 << BITS).map(|_| AtomicU64::new(0)).collect());
        let key = sec.to_bits();
        let slot = &slots[Self::slot(key)];
        // A single atomic holds both the complete key and the answer.
        // No other memory is published by a hit, so relaxed access suffices.
        let word = slot.load(Relaxed);
        if (word >> 32) as u32 == key {
            match word as u32 {
                1 => return Some(Continuation::Released),
                2 => return Some(Continuation::Uncertain),
                3 => return Some(Continuation::Continuing),
                _ => {}
            }
        }
        let reply = compute()?;
        let code = match reply {
            Continuation::Released => 1,
            Continuation::Uncertain => 2,
            Continuation::Continuing => 3,
        };
        slot.store(((key as u64) << 32) | code, Relaxed);
        Some(reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::level::evidence::{with_vocal_index, Evidence};
    use mixless_protocol::TrackAnalysis;

    fn continuation(
        t: &TrackAnalysis,
        sec: f32,
        compute: impl Fn() -> Continuation,
    ) -> Continuation {
        with_vocal_index(t, |idx| idx.replies.get(sec, || Some(compute()))).unwrap_or_else(compute)
    }

    #[test]
    fn a_collision_can_only_cause_a_miss() {
        let replies = Replies::default();
        let a = 1.0f32;
        let b = (1..200_000)
            .map(|i| f32::from_bits(a.to_bits() + i))
            .find(|&b| Replies::slot(a.to_bits()) == Replies::slot(b.to_bits()))
            .unwrap();
        use Continuation::*;
        for (time, answer) in [(a, Released), (b, Uncertain), (a, Continuing)] {
            assert_eq!(replies.get(time, || Some(answer)), Some(answer));
            assert_eq!(replies.get(time, || panic!("expected a hit")), Some(answer));
        }
        assert_eq!(replies.get(b, || None), None);
        assert_eq!(replies.get(b, || Some(Released)), Some(Released));
    }

    #[test]
    #[cfg(not(feature = "trace"))]
    fn request_evidence_crosses_workers_pairs_and_repeated_preparations() {
        let mut a = crate::tests::track(
            1,
            120.,
            "8A",
            mixless_protocol::SectionLabel::Outro,
            32,
            0.8,
            0.2,
        );
        let b = a.clone();
        let c = a.clone(); // Identical IDs/payloads still have distinct identities.
        fn context<'a>(a: &'a TrackAnalysis, b: &'a TrackAnalysis) -> crate::PlanContext<'a> {
            crate::PlanContext {
                outgoing: a,
                incoming: b,
                cues_out: &[],
                cues_in: &[],
                offset_a: Default::default(),
                offset_b: Default::default(),
            }
        }
        {
            let session = crate::memo::Session::new(&[&a, &b, &c]);
            let _scope = session.enter();
            crate::evidence::Prepared::new(&context(&a, &b), true).run(|| {
                assert_eq!(
                    continuation(&a, 1., || Continuation::Continuing),
                    Continuation::Continuing
                );
            });
            let evidence = crate::evidence::Prepared::new(&context(&a, &c), true);
            let values = crate::order::parallel::map(40, |_| {
                evidence.run(|| {
                    assert_eq!(
                        continuation(&c, 1., || Continuation::Uncertain),
                        Continuation::Uncertain
                    );
                    continuation(&a, 1., || panic!("request evidence lost on a worker"))
                })
            });
            assert_eq!(values, vec![Continuation::Continuing; 40]);
        }
        a.duration_sec = 12.;
        let session = crate::memo::Session::new(&[&a, &b]);
        let _scope = session.enter();
        crate::evidence::Prepared::new(&context(&a, &b), true).run(|| {
            assert_eq!(
                continuation(&a, 1., || Continuation::Released),
                Continuation::Released
            );
        });
    }

    #[test]
    fn exact_times_nested_scopes_and_unborrowed_tracks_are_isolated() {
        let mut a = crate::tests::track(
            1,
            120.,
            "8A",
            mixless_protocol::SectionLabel::Outro,
            32,
            0.8,
            0.2,
        );
        let b = crate::tests::track(
            1,
            120.,
            "8A",
            mixless_protocol::SectionLabel::Outro,
            32,
            0.8,
            0.2,
        );
        let other = crate::tests::track(
            1,
            120.,
            "8A",
            mixless_protocol::SectionLabel::Outro,
            32,
            0.8,
            0.2,
        );
        {
            let _scope = Evidence::new(&a, &b).enter();
            assert_eq!(
                continuation(&a, 1., || Continuation::Continuing),
                Continuation::Continuing
            );
            assert_eq!(
                continuation(&a, 1., || panic!("cache miss")),
                Continuation::Continuing
            );
            assert_eq!(
                continuation(&a, f32::from_bits(1f32.to_bits() + 1), || {
                    Continuation::Released
                }),
                Continuation::Released
            );
            assert_eq!(
                continuation(&b, 1., || Continuation::Released),
                Continuation::Released
            );
            assert_eq!(
                continuation(&other, 1., || Continuation::Uncertain),
                Continuation::Uncertain
            );
            assert_eq!(
                continuation(&other, 1., || Continuation::Released),
                Continuation::Released
            );
            {
                // Evidence for the same immutable track is shared even when
                // changing its partner. The new partner has its own index.
                let _nested = Evidence::new(&a, &other).enter();
                assert_eq!(
                    continuation(&other, 1., || Continuation::Released),
                    Continuation::Released
                );
                assert_eq!(
                    continuation(&a, 1., || panic!("lost shared track")),
                    Continuation::Continuing
                );
            }
            assert_eq!(
                continuation(&a, 1., || panic!("parent lost")),
                Continuation::Continuing
            );
        }
        a.duration_sec = 20.;
        let _scope = Evidence::new(&a, &b).enter();
        assert_eq!(
            continuation(&a, 1., || Continuation::Released),
            Continuation::Released
        );
    }
}
