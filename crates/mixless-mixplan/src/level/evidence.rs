//! Convert immutable stem meters to linear power once, shared by worker scopes.
//! Keep the original frame selection and floating-point accumulation order.
use mixless_protocol::{StemFrame, TrackAnalysis};
use std::{
    cell::RefCell,
    marker::PhantomData,
    rc::Rc,
    sync::{Arc, OnceLock},
};

type Power = [[f32; 3]; 3];
mod index;
pub(crate) struct TrackPower {
    index: index::Index,
    frames: Vec<Power>,
    bass_frames: Vec<Option<[f32; 3]>>,
    parts: Vec<[[f32; 3]; 4]>,
    six_powers: Option<Box<[mixless_protocol::StemPower]>>,
    six_dry_roles: Option<Box<[[f32; 4]]>>,
    six_dry_bands: Option<Box<[[f32; 3]]>>,
    reference: OnceLock<Option<f32>>,
    vocal: OnceLock<crate::vocals::VocalIndex>,
}

fn split_parts(f: &Power, bass: &Option<[f32; 3]>) -> [[f32; 3]; 4] {
    if let Some(bp) = bass {
        [
            f[0],
            f[1],
            [
                (f[2][0] - bp[0]).max(0.),
                (f[2][1] - bp[1]).max(0.),
                (f[2][2] - bp[2]).max(0.),
            ],
            *bp,
        ]
    } else {
        [f[0], f[1], [0., f[2][1], f[2][2]], [f[2][0], 0., 0.]]
    }
}

/// Keep the track lookup outside the loop over a whole source window.
pub(crate) fn with_part_frames<T>(
    t: &TrackAnalysis,
    f: impl FnOnce(PartFrames<'_>) -> Option<T>,
) -> Option<T> {
    let frames = &t.stems.as_ref()?.frames;
    with_track(t, |power| f(PartFrames { frames, power }))
}

pub(crate) struct PartFrames<'a> {
    frames: &'a [StemFrame],
    power: Option<&'a TrackPower>,
}

impl PartFrames<'_> {
    #[inline]
    pub(crate) fn at(&self, sec: f32) -> Option<(f32, [[f32; 3]; 4])> {
        let i = self.power.map_or_else(
            || self.frames.partition_point(|f| f.end_sec <= sec),
            |v| v.index.at(sec),
        );
        let frame = self.frames.get(i).filter(|f| f.start_sec <= sec)?;
        let parts = self.power.map_or_else(
            || split_parts(&measure(frame), &measure_bass(frame)),
            |v| v.parts[i],
        );
        Some((frame.vocal_activity, parts))
    }
}

impl TrackPower {
    pub(crate) fn new(t: &TrackAnalysis) -> Arc<Self> {
        let frames: Vec<Power> = t
            .stems
            .iter()
            .flat_map(|s| &s.frames)
            .map(measure)
            .collect();
        let bass_frames: Vec<Option<[f32; 3]>> = t
            .stems
            .iter()
            .flat_map(|s| &s.frames)
            .map(measure_bass)
            .collect();
        let parts: Vec<[[f32; 3]; 4]> = frames
            .iter()
            .zip(&bass_frames)
            .map(|(f, bass)| split_parts(f, bass))
            .collect();
        let (six_powers, six_dry_roles, six_dry_bands) = match t.stems.as_ref().filter(|s| {
            s.six_lanes() && !s.frames.is_empty() && s.frames.iter().all(|f| f.power.is_some())
        }) {
            Some(stems) => {
                let mut powers = Vec::with_capacity(stems.frames.len());
                let mut dry_roles = Vec::with_capacity(stems.frames.len());
                let mut dry_bands = Vec::with_capacity(stems.frames.len());
                for f in &stems.frames {
                    let p = f.power.as_deref().unwrap().clone();
                    let mut dry = [0.0f32; 4];
                    for band in 0..3 {
                        for lane in [0usize, 1, 3] {
                            dry[lane] += p.bands[band][lane];
                        }
                        dry[2] += p.backing_power(band, 1., 1.);
                    }
                    let bands = [
                        p.projected(0, [1.; 6]),
                        p.projected(1, [1.; 6]),
                        p.projected(2, [1.; 6]),
                    ];
                    powers.push(p);
                    dry_roles.push(dry);
                    dry_bands.push(bands);
                }
                (
                    Some(powers.into_boxed_slice()),
                    Some(dry_roles.into_boxed_slice()),
                    Some(dry_bands.into_boxed_slice()),
                )
            }
            None => (None, None, None),
        };
        Arc::new(Self {
            index: index::Index::new(t.stems.as_ref().map_or(&[], |s| &s.frames)),
            frames,
            bass_frames,
            parts,
            six_powers,
            six_dry_roles,
            six_dry_bands,
            reference: OnceLock::new(),
            vocal: OnceLock::new(),
        })
    }

    #[inline]
    pub(crate) fn six_power(&self, idx: usize) -> Option<&mixless_protocol::StemPower> {
        self.six_powers.as_deref()?.get(idx)
    }

    #[inline]
    pub(crate) fn six_dry_roles(&self, idx: usize) -> Option<[f32; 4]> {
        self.six_dry_roles.as_deref()?.get(idx).copied()
    }

    #[inline]
    pub(crate) fn six_dry_bands_slice(&self) -> Option<&[[f32; 3]]> {
        self.six_dry_bands.as_deref()
    }

    #[inline]
    pub(crate) fn frame_index_at(&self, sec: f32) -> usize {
        self.index.at(sec)
    }

    #[inline]
    pub(super) fn bands_from_indices_raw(
        &self,
        indices: &[u32; 4],
        count: u8,
        g: [f32; 4],
    ) -> [f32; 3] {
        let mut power = [0f32; 3];
        let g0 = g[0];
        let g1 = g[1];
        let g2 = g[2];
        let g3 = g[3];
        let slice = &indices[..count as usize];
        if g0 == 1. && g1 == 1. && g2 == 1. && g3 == 1. {
            for &idx in slice {
                let p = &self.parts[idx as usize];
                power[0] = (((power[0] + p[0][0]) + p[1][0]) + p[2][0]) + p[3][0];
                power[1] = (((power[1] + p[0][1]) + p[1][1]) + p[2][1]) + p[3][1];
                power[2] = (((power[2] + p[0][2]) + p[1][2]) + p[2][2]) + p[3][2];
            }
        } else if g0 == 1. && g1 == 0. && g2 == 1. && g3 == 0. {
            for &idx in slice {
                let p = &self.parts[idx as usize];
                power[0] = (power[0] + p[0][0]) + p[2][0];
                power[1] = (power[1] + p[0][1]) + p[2][1];
                power[2] = (power[2] + p[0][2]) + p[2][2];
            }
        } else {
            for &idx in slice {
                let p = &self.parts[idx as usize];
                if g0 != 0. {
                    power[0] += p[0][0] * g0 * g0;
                    power[1] += p[0][1] * g0 * g0;
                    power[2] += p[0][2] * g0 * g0;
                }
                if g1 != 0. {
                    power[0] += p[1][0] * g1 * g1;
                    power[1] += p[1][1] * g1 * g1;
                    power[2] += p[1][2] * g1 * g1;
                }
                if g2 != 0. {
                    power[0] += p[2][0] * g2 * g2;
                    power[1] += p[2][1] * g2 * g2;
                    power[2] += p[2][2] * g2 * g2;
                }
                if g3 != 0. {
                    power[0] += p[3][0] * g3 * g3;
                    power[1] += p[3][1] * g3 * g3;
                    power[2] += p[3][2] * g3 * g3;
                }
            }
        }
        let inv = count as f32;
        [power[0] / inv, power[1] / inv, power[2] / inv]
    }

    /// Exact unmixed (`stems = None`) accumulation order matching `level::bands`.
    #[inline]
    pub(super) fn bands_unmixed_exact(&self, indices: &[u32; 4], count: u8) -> [f32; 3] {
        let mut power = [0f32; 3];
        for &idx in &indices[..count as usize] {
            let i = idx as usize;
            let p = &self.parts[i];
            if self.bass_frames[i].is_some() {
                for band in 0..3 {
                    power[band] += p[0][band] + p[1][band] + p[2][band] + p[3][band];
                }
            } else {
                let f = &self.frames[i];
                for stem in f {
                    for band in 0..3 {
                        power[band] += stem[band];
                    }
                }
            }
        }
        let inv = count as f32;
        [power[0] / inv, power[1] / inv, power[2] / inv]
    }
}
type Values = [(usize, Arc<TrackPower>); 2];
thread_local! { static VALUES: RefCell<Option<Values>> = const { RefCell::new(None) }; }

pub(crate) struct Evidence<'a>(Values, PhantomData<&'a TrackAnalysis>);
pub(crate) struct Scope<'a>(Option<Values>, PhantomData<(&'a TrackAnalysis, Rc<()>)>);

fn measure(f: &StemFrame) -> Power {
    f.band_db.map(|bands| bands.map(|db| 10f32.powf(db / 10.)))
}

pub(super) fn measure_bass(f: &StemFrame) -> Option<[f32; 3]> {
    f.bass_band_db
        .map(|bands| bands.map(|db| 10f32.powf(db / 10.)))
}

impl<'a> Evidence<'a> {
    pub(crate) fn new(a: &'a TrackAnalysis, b: &'a TrackAnalysis) -> Self {
        Self(
            [a, b].map(|t| {
                let key = t as *const _ as usize;
                let existing = VALUES
                    .with(|v| {
                        v.borrow().as_ref().and_then(|v| {
                            v.iter()
                                .find(|(k, _)| *k == key)
                                .map(|(_, v)| Arc::clone(v))
                        })
                    })
                    .or_else(|| crate::memo::track_power(t));
                (key, existing.unwrap_or_else(|| TrackPower::new(t)))
            }),
            PhantomData,
        )
    }

    pub(crate) fn enter(&self) -> Scope<'a> {
        Scope(
            VALUES.with(|v| v.replace(Some(self.0.clone()))),
            PhantomData,
        )
    }
}

impl Drop for Scope<'_> {
    fn drop(&mut self) {
        VALUES.with(|v| v.replace(self.0.take()));
    }
}

#[cfg(test)]
pub(crate) fn frame(t: &TrackAnalysis, sec: f32) -> Option<(&StemFrame, Power)> {
    with_track(t, |values| {
        let mut hint = 0;
        frame_with_power_hint(t, sec, values, &mut hint)
    })
}

/// Resolve frame, precomputed 3-stem linear power, and precomputed 4-stem bass
/// power in a single index lookup (avoiding repeated `10f32.powf` calls).
pub(crate) fn frame_with_bass(
    t: &TrackAnalysis,
    sec: f32,
) -> Option<(&StemFrame, Power, Option<[f32; 3]>)> {
    let stems = t.stems.as_ref()?;
    with_track(t, |values| sample_with_bass(&stems.frames, sec, values))
}

/// Read precomputed linear powers for a slice of stem frames `[first..last]`
/// without repeating `10f32.powf(db / 10.)`.
pub(crate) fn with_frame_powers<T>(
    t: &TrackAnalysis,
    first: usize,
    last: usize,
    f: impl FnOnce(&[Power]) -> T,
) -> Option<T> {
    with_track(t, |values| {
        values.and_then(|v| v.frames.get(first..last)).map(f)
    })
}

pub(crate) fn frame_index(t: &TrackAnalysis, sec: f32) -> Option<usize> {
    with_track(t, |values| values.map(|v| v.index.at(sec)))
}

pub(crate) fn with_vocal_index<T>(
    t: &TrackAnalysis,
    f: impl FnOnce(&crate::vocals::VocalIndex) -> Option<T>,
) -> Option<T> {
    with_track(t, |values| {
        let v = values?;
        let idx = v.vocal.get_or_init(|| crate::vocals::VocalIndex::new(t));
        f(idx)
    })
}

pub(crate) fn with_track_vocal<T>(
    t: &TrackAnalysis,
    f: impl FnOnce(&TrackPower, &crate::vocals::VocalIndex) -> Option<T>,
) -> Option<T> {
    with_track(t, |values| {
        let v = values?;
        let idx = v.vocal.get_or_init(|| crate::vocals::VocalIndex::new(t));
        f(v, idx)
    })
}

pub(crate) fn track_power_arc(t: &TrackAnalysis) -> Option<Arc<TrackPower>> {
    VALUES.with(|v| {
        v.borrow().as_ref().and_then(|v| {
            v.iter()
                .find(|(key, _)| *key == t as *const _ as usize)
                .map(|(_, values)| Arc::clone(values))
        })
    })
}

#[inline]
pub(crate) fn resolve_frame_index(
    frames: &[StemFrame],
    sec: f32,
    values: Option<&TrackPower>,
    hint: &mut usize,
) -> Option<usize> {
    let len = frames.len();
    let h = *hint;
    let i = if h < len && (h == 0 || frames[h - 1].end_sec <= sec) && sec < frames[h].end_sec {
        h
    } else if h + 1 < len && frames[h].end_sec <= sec && sec < frames[h + 1].end_sec {
        h + 1
    } else if h + 2 < len && frames[h + 1].end_sec <= sec && sec < frames[h + 2].end_sec {
        h + 2
    } else if h > 0 && sec < frames[h - 1].end_sec && (h == 1 || frames[h - 2].end_sec <= sec) {
        h - 1
    } else {
        values.map_or_else(
            || frames.partition_point(|f| f.end_sec <= sec),
            |v| v.index.at(sec),
        )
    };
    *hint = i;
    (i < len && frames[i].start_sec <= sec).then_some(i)
}

#[inline]
pub(crate) fn frame_with_power_hint<'a>(
    t: &'a TrackAnalysis,
    sec: f32,
    values: Option<&TrackPower>,
    hint: &mut usize,
) -> Option<(&'a StemFrame, Power)> {
    let frames = &t.stems.as_ref()?.frames;
    let i = resolve_frame_index(frames, sec, values, hint)?;
    let f = &frames[i];
    Some((f, values.map_or_else(|| measure(f), |v| v.frames[i])))
}

fn with_track<T>(t: &TrackAnalysis, f: impl FnOnce(Option<&TrackPower>) -> T) -> T {
    VALUES.with(|v| {
        let borrowed = v.borrow();
        f(borrowed.as_ref().and_then(|v| {
            v.iter()
                .find(|(key, _)| *key == t as *const _ as usize)
                .map(|(_, values)| values.as_ref())
        }))
    })
}

fn sample_with_bass<'a>(
    frames: &'a [StemFrame],
    sec: f32,
    values: Option<&TrackPower>,
) -> Option<(&'a StemFrame, Power, Option<[f32; 3]>)> {
    let i = values.map_or_else(
        || frames.partition_point(|f| f.end_sec <= sec),
        |v| v.index.at(sec),
    );
    let f = frames.get(i).filter(|f| f.start_sec <= sec)?;
    match values {
        Some(v) => Some((f, v.frames[i], v.bass_frames[i])),
        None => Some((f, measure(f), measure_bass(f))),
    }
}

/// Resolve up to four nearby frame indices inside the scoped `TrackPower`.
/// Returns `None` if stems are absent or no `TrackPower` scope matches `t`.
pub(super) fn nearby_indices(t: &TrackAnalysis, sec: f32) -> Option<([u32; 4], u8)> {
    let stems = t.stems.as_ref()?;
    with_track(t, |values| {
        let v = values?;
        let mut indices = [0u32; 4];
        let mut count = 0usize;
        for i in 0..4 {
            let s = sec - 0.15 + 0.1 * i as f32;
            let idx = v.index.at(s);
            if stems.frames.get(idx).is_some_and(|f| f.start_sec <= s) {
                indices[count] = idx as u32;
                count += 1;
            }
        }
        Some((indices, count as u8))
    })
}

/// Accumulate band powers directly from pre-resolved `TrackPower` frame indices,
/// preserving the exact `(frame, stem, band)` multiplication and addition order.
pub(super) fn bands_from_indices(
    t: &TrackAnalysis,
    indices: &[u32; 4],
    count: u8,
    stems: Option<[f32; 4]>,
) -> Option<[f32; 3]> {
    if count == 0 {
        return None;
    }
    with_track(t, |values| {
        let v = values?;
        Some(v.bands_from_indices_raw(indices, count, stems.unwrap_or([1.; 4])))
    })
}

/// Resolve the scoped evidence once for the original four source observations.
/// Visit each valid frame in the original order, including repeated frames.
#[cfg(test)]
pub(super) fn nearby(t: &TrackAnalysis, sec: f32, mut visit: impl FnMut(Power)) {
    nearby_with_bass(t, sec, |power, _| visit(power));
}

pub(super) fn nearby_with_bass(
    t: &TrackAnalysis,
    sec: f32,
    mut visit: impl FnMut(Power, Option<[f32; 3]>),
) {
    let Some(stems) = &t.stems else { return };
    with_track(t, |values| {
        for i in 0..4 {
            let s = sec - 0.15 + 0.1 * i as f32;
            if let Some((_, power, bass)) = sample_with_bass(&stems.frames, s, values) {
                visit(power, bass);
            }
        }
    });
}

/// The reference depends on the immutable recording, never on candidate lanes.
/// Initialization only samples frames; it cannot launch or wait for nested jobs.
pub(super) fn reference(t: &TrackAnalysis) -> Option<f32> {
    VALUES
        .with(|v| {
            v.borrow().as_ref().and_then(|v| {
                v.iter()
                    .find(|(key, _)| *key == t as *const _ as usize)
                    .map(|(_, values)| {
                        *values.reference.get_or_init(|| super::measure_reference(t))
                    })
            })
        })
        .unwrap_or_else(|| super::measure_reference(t))
}

#[cfg(test)]
mod tests {
    use super::*;
    use mixless_protocol::SectionLabel;

    fn track(id: i64, gain: f32) -> TrackAnalysis {
        let mut t = crate::tests::track(id, 120., "8A", SectionLabel::Intro, 32, 0.8, 0.2);
        t = crate::stem_regressions::with_stems(t);
        for f in &mut t.stems.as_mut().unwrap().frames {
            for db in f.band_db.iter_mut().flatten() {
                *db += gain;
            }
        }
        t
    }

    fn check(t: &TrackAnalysis) {
        assert_eq!(
            reference(t).map(f32::to_bits),
            super::super::measure_reference(t).map(f32::to_bits),
        );
        for sec in [
            -1.,
            0.,
            0.125,
            2.,
            t.duration_sec - 0.001,
            t.duration_sec,
            f32::NAN,
        ] {
            let expected = t.stems.as_ref().and_then(|s| s.frame_at(sec)).map(measure);
            assert_eq!(frame(t, sec).map(|(_, p)| p), expected);
            let foreground = t.stems.as_ref().and_then(|stems| {
                if sec >= t.duration_sec {
                    return Some(0f32);
                }
                let f = stems.frame_at(sec)?;
                Some(
                    f.band_db[0]
                        .iter()
                        .chain(&f.band_db[2][1..])
                        .map(|db| 10f32.powf(*db / 10.))
                        .sum::<f32>(),
                )
            });
            assert_eq!(
                super::super::unmixed_foreground(t, sec).map(f32::to_bits),
                foreground.map(f32::to_bits)
            );
            let expected: Vec<_> = (0..4)
                .filter_map(|i| t.stems.as_ref()?.frame_at(sec - 0.15 + 0.1 * i as f32))
                .map(measure)
                .collect();
            let mut actual = Vec::new();
            nearby(t, sec, |power| actual.push(power));
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn shared_power_keeps_exact_frames_and_restores_nested_scopes() {
        let a = track(1, 0.);
        let mut b = track(1, 6.); // Same library ID, different immutable evidence.
                                  // Gaps must remain missing observations, not borrow an adjacent frame.
        b.stems.as_mut().unwrap().frames.remove(0);
        let missing = crate::tests::track(2, 120., "8A", SectionLabel::Intro, 32, 0.8, 0.2);
        let evidence = Evidence::new(&a, &missing);
        std::thread::scope(|threads| {
            for _ in 0..4 {
                threads.spawn(|| {
                    let _scope = evidence.enter();
                    check(&a);
                    check(&b);
                    check(&missing);
                    let reused = Evidence::new(&a, &b);
                    assert!(Arc::ptr_eq(&evidence.0[0].1, &reused.0[0].1));
                    {
                        let _nested = reused.enter();
                        check(&a);
                        check(&b);
                    }
                    check(&a);
                    check(&b);
                });
            }
        });
        assert!(VALUES.with(|v| v.borrow().is_none()));
        assert!(evidence.0.iter().all(|(_, p)| p.reference.get().is_some()));
    }

    #[test]
    fn edited_analysis_cannot_reuse_a_finished_scope() {
        let mut a = track(1, 0.);
        let old = frame(&a, 0.).unwrap().1;
        let old_reference = reference(&a);
        {
            let _scope = Evidence::new(&a, &a).enter();
            check(&a);
        }
        for frame in &mut a.stems.as_mut().unwrap().frames {
            for db in frame.band_db.iter_mut().flatten() {
                *db += 6.;
            }
        }
        let _scope = Evidence::new(&a, &a).enter();
        check(&a);
        assert_ne!(frame(&a, 0.).unwrap().1, old);
        assert_ne!(reference(&a), old_reference);
    }

    #[test]
    fn missing_reference_is_cached_without_borrowing_foreign_evidence() {
        let mut a = track(1, 0.);
        a.bars.clear();
        let mut b = track(1, 0.);
        let evidence = Evidence::new(&a, &a);
        {
            let _scope = evidence.enter();
            assert_eq!(reference(&a), None);
            assert_eq!(evidence.0[0].1.reference.get(), Some(&None));
            assert!(reference(&b).is_some());
            // A same-ID foreign track is not retained by this immutable scope.
            b.bars.clear();
            assert_eq!(reference(&b), None);
        }
        assert!(VALUES.with(|v| v.borrow().is_none()));
    }

    #[test]
    fn nearby_samples_preserve_order_repetitions_gaps_and_exact_powers() {
        let mut a = track(1, 0.);
        let b = track(1, 6.);
        let frames = &mut a.stems.as_mut().unwrap().frames;
        for (i, f) in frames.iter_mut().enumerate() {
            for (j, db) in f.band_db.iter_mut().flatten().enumerate() {
                *db = -90. + ((i * 17 + j * 23) % 900) as f32 / 10.;
            }
        }
        frames.remove(17);
        for scoped in [false, true] {
            let evidence = Evidence::new(&a, &a);
            let _scope = scoped.then(|| evidence.enter());
            for t in [&a, &b] {
                for i in -32..4096 {
                    let sec = i as f32 / 64.;
                    let expected: Vec<_> = (0..4)
                        .filter_map(|j| t.stems.as_ref()?.frame_at(sec - 0.15 + 0.1 * j as f32))
                        .map(|f| measure(f).map(|row| row.map(f32::to_bits)))
                        .collect();
                    let mut actual = Vec::new();
                    nearby(t, sec, |power| {
                        actual.push(power.map(|row| row.map(f32::to_bits)))
                    });
                    assert_eq!(actual, expected, "scoped={scoped}, time={sec}");
                }
            }
        }
    }

    #[test]
    fn four_stem_bass_band_db_separates_mid_synth_bass_from_instruments_consistently() {
        let mut a = track(1, 0.);
        for f in &mut a.stems.as_mut().unwrap().frames {
            // Combined instrument group carries 1.0 linear power (0 dB) in low and mid,
            // of which 75% of the mid band is distorted synth bass growl (-1.25 dB).
            f.band_db[2] = [0.0, 0.0, -12.0];
            f.bass_band_db = Some([0.0, 10.0 * 0.75f32.log10(), -30.0]);
        }
        let evidence = Evidence::new(&a, &a);
        let _scope = evidence.enter();
        let (idx, count) = nearby_indices(&a, 2.0).unwrap();
        let full = bands_from_indices(&a, &idx, count, Some([1., 1., 1., 1.])).unwrap();
        let bass_muted = bands_from_indices(&a, &idx, count, Some([1., 1., 1., 0.])).unwrap();
        assert!(
            (full[1] - bass_muted[1] - 0.75).abs() < 1e-4,
            "muting 4-stem bass must remove its mid-band harmonics from level prediction: full={full:?}, muted={bass_muted:?}"
        );
        let parts = super::super::unmixed_parts(&a, 2.0).unwrap();
        assert!(
            parts[3] > 1.7 && parts[2] < 0.35,
            "4-stem unmixed_parts must assign mid bass energy to stem 3 instead of stem 2: {parts:?}"
        );
    }
}
