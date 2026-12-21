//! One mixer snapshot covers either one resampling kernel or the entire
//! input span for a stretcher. In both cases mix before resampling.
use super::{SampleSource, StemSource};

pub(crate) struct SixMix<'a> {
    source: &'a StemSource<'a>,
    lanes: [&'a [f32]; 6],
}
impl<'a> SixMix<'a> {
    pub(super) fn new(source: &'a StemSource<'a>) -> Option<Self> {
        let stems = source.stems?;
        let [keys, sfx] = stems.detail.as_ref()?;
        if source.contiguous().is_some() {
            return None;
        }
        Some(Self {
            source,
            lanes: [
                &stems.vocals,
                &stems.drums,
                &source.original.samples,
                stems.bass.as_ref()?,
                keys,
                sfx,
            ],
        })
    }

    pub(crate) fn render(&self, first: usize, dst: &mut [f32]) {
        debug_assert_eq!(dst.len() % 2, 0);
        dst.fill(0.);
        for lane in [2, 0, 1, 3, 4, 5] {
            let pcm = self.lanes[lane];
            let full = self.source.full[lane];
            if full != 0. {
                let src = &pcm[first * 2..first * 2 + dst.len()];
                for (y, x) in dst.iter_mut().zip(src) {
                    *y += x * full;
                }
            }
            // The gains can change on the very next output sample.
            // Match sample() by adding each lane's correction in order.
            if let Some(eq) = self.source.eq.filter(|_| self.source.varying) {
                let delta = self.source.diff[lane];
                if delta != [0.; 2] {
                    eq.correct_lane(lane, pcm, first, delta, dst.as_chunks_mut::<2>().0);
                }
            }
        }
        if let Some(eq) = self.source.eq.filter(|_| !self.source.varying) {
            if self.source.diff != [[0.; 2]; 6] {
                eq.correct_span(&self.lanes, first, &self.source.diff, dst);
            }
        }
    }

    pub(crate) fn buffered(self) -> impl SampleSource + 'a {
        BufferedMix {
            mix: self,
            pages: std::cell::RefCell::new([(usize::MAX, [0.; BLOCK * 2]); 2]),
        }
    }
}

// Two neighboring blocks cover the interpolation kernel in both directions.
// Scope them to one input fill so neither a ramp nor a new track can reuse
// samples mixed with stale gains. No heap allocation on the audio thread.
const BLOCK: usize = 256;
struct BufferedMix<'a> {
    mix: SixMix<'a>,
    pages: std::cell::RefCell<[Block; 2]>,
}
type Block = (usize, [f32; BLOCK * 2]);

impl BufferedMix<'_> {
    #[inline]
    fn page<'b>(&self, pages: &'b mut [Block; 2], i: usize) -> &'b [f32] {
        let page = i / BLOCK;
        let (index, samples) = &mut pages[page % 2];
        if *index != page {
            let first = page * BLOCK;
            let n = BLOCK.min(self.frames() as usize - first);
            self.mix.render(first, &mut samples[..2 * n]);
            *index = page;
        }
        &samples[2 * (i % BLOCK)..]
    }
}
impl SampleSource for BufferedMix<'_> {
    fn frames(&self) -> u64 {
        self.mix.source.frames()
    }
    #[inline]
    fn sample(&self, i: usize) -> [f32; 2] {
        let mut pages = self.pages.borrow_mut();
        let x = self.page(&mut pages, i);
        [x[0], x[1]]
    }
    fn tap_window<const N: usize>(&self, mut first: usize) -> Option<[[f32; 2]; N]> {
        let mut pages = self.pages.borrow_mut();
        let mut out = [[0.; 2]; N];
        let mut dst = out.as_flattened_mut();
        while !dst.is_empty() {
            let pcm = self.page(&mut pages, first);
            let n = dst.len().min(pcm.len());
            dst[..n].copy_from_slice(&pcm[..n]);
            dst = &mut dst[n..];
            first += n / 2;
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::{AudioBuffer, StemBuffer, StemEq};

    #[test]
    fn six_rate_conversion_matches_scalar_reads_at_cues_and_across_pages() {
        use crate::resample::Resampler;

        struct Scalar<'a>(&'a StemSource<'a>);
        impl SampleSource for Scalar<'_> {
            fn frames(&self) -> u64 {
                self.0.frames()
            }
            fn sample(&self, frame: usize) -> [f32; 2] {
                self.0.sample(frame)
            }
        }

        let converter = Resampler::new();
        const N: usize = 3079;
        let mut eq = StemEq::new(48000.);
        let signal = |pitch: f32| {
            (0..N * 2)
                .map(|i| ((i + 1) as f32 * pitch).sin() * (if i % 2 == 0 { 0.17 } else { -0.09 }))
                .collect()
        };
        for rate in [44100, 48000, 96000, 192000] {
            let dry = AudioBuffer {
                samples: signal(0.076),
                frames: N as u64,
                sample_rate: rate,
                loudness: Default::default(),
            };
            let stems = StemBuffer::six(
                rate,
                signal(0.034),
                signal(0.45),
                signal(0.002),
                signal(0.078),
                signal(1.2),
            )
            .unwrap();
            eq.reset(48000.);
            eq.invalidate(rate);
            for lane in 0..6 {
                eq.set(
                    lane,
                    [0.33 + lane as f32 * 0.1, 0.9, 1.25 - lane as f32 * 0.15],
                );
            }
            for ticks in [0, 129, 1000] {
                for _ in 0..ticks {
                    eq.advance();
                }
                for gains in [[1.; 6], [0.6, 0.9, 0.1, 0., 0.3, 1.], [0.; 6]] {
                    let base = || StemSource::new(&dry, Some(&stems), gains, Some(&eq));
                    for source in [base(), base().varying()] {
                        let buffered = source.six_mix().map(SixMix::buffered);
                        let scalar = Scalar(&source);
                        for step in [1.02, 48000. / 44100., -2., 4., -192000. / 44100.] {
                            for frame in [
                                0.125,
                                22.,
                                23.,
                                245.375,
                                255.97,
                                256.,
                                509.3,
                                1002.,
                                1024.7,
                                2049.,
                                N as f64 - 25.,
                                N as f64 - 1.2,
                            ] {
                                let bits = |(l, r): (f32, f32)| [l.to_bits(), r.to_bits()];
                                let reference = bits(converter.stereo_at(&scalar, frame, step));
                                assert_eq!(
                                    bits(converter.stereo_at(&source, frame, step)),
                                    reference
                                );
                                if let Some(pages) = &buffered {
                                    assert_eq!(
                                        bits(converter.stereo_at(pages, frame, step)),
                                        reference
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
