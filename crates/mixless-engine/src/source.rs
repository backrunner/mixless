//! Source-domain stem mixing shares interpolation, transport and one stretcher.
mod bands;
mod six;

use crate::AudioBuffer;
pub(crate) use bands::StemEq;
use six::SixMix;

/// Aligned, pre-touched PCM. Only independent estimates are stored. At
/// unity the engine reads the original, including with lossy stem caches.
#[derive(Debug)]
pub struct StemBuffer {
    pub(crate) vocals: Vec<f32>,
    pub(crate) drums: Vec<f32>,
    pub(crate) bass: Option<Vec<f32>>,
    pub(crate) detail: Option<[Vec<f32>; 2]>,
    model: Option<mixless_protocol::StemModel>,
    pub(crate) frames: u64,
    pub(crate) sample_rate: u32,
}
#[inline]
fn all_finite(samples: &[f32]) -> bool {
    samples
        .iter()
        .all(|&v| (v.to_bits() & 0x7f80_0000) != 0x7f80_0000)
}

impl StemBuffer {
    pub fn new(sample_rate: u32, vocals: Vec<f32>, drums: Vec<f32>) -> Result<Self, &'static str> {
        if sample_rate == 0
            || vocals.is_empty()
            || vocals.len() % 2 != 0
            || vocals.len() != drums.len()
            || !all_finite(&vocals)
            || !all_finite(&drums)
        {
            return Err("Invalid aligned stem PCM");
        }
        Ok(Self {
            frames: (vocals.len() / 2) as u64,
            sample_rate,
            vocals,
            drums,
            bass: None,
            detail: None,
            model: None,
        })
    }
    pub fn with_bass(
        sample_rate: u32,
        vocals: Vec<f32>,
        drums: Vec<f32>,
        bass: Vec<f32>,
    ) -> Result<Self, &'static str> {
        let mut result = Self::new(sample_rate, vocals, drums)?;
        if bass.len() != result.vocals.len() || !all_finite(&bass) {
            return Err("Invalid aligned bass PCM");
        }
        result.bass = Some(bass);
        Ok(result)
    }
    pub fn six(
        sample_rate: u32,
        vocals: Vec<f32>,
        drums: Vec<f32>,
        bass: Vec<f32>,
        keys: Vec<f32>,
        sfx: Vec<f32>,
    ) -> Result<Self, &'static str> {
        let mut result = Self::with_bass(sample_rate, vocals, drums, bass)?;
        if [&keys, &sfx]
            .into_iter()
            .any(|lane| lane.len() != result.vocals.len() || lane.iter().any(|x| !x.is_finite()))
        {
            return Err("Invalid aligned keys or SFX PCM");
        }
        result.detail = Some([keys, sfx]);
        Ok(result)
    }
    pub fn with_origin(mut self, model: mixless_protocol::StemModel) -> Self {
        if self.has_six() && model.six() {
            self.model = Some(model);
        }
        self
    }
    pub fn six_stem_model(&self) -> Option<mixless_protocol::StemModel> {
        self.model
    }
    pub fn has_six(&self) -> bool {
        self.detail.is_some()
    }
    pub fn lanes(&self) -> usize {
        if self.has_six() {
            6
        } else if self.has_bass() {
            4
        } else {
            3
        }
    }
    pub fn has_bass(&self) -> bool {
        self.bass.is_some()
    }
    pub fn bytes(&self) -> usize {
        self.vocals.len() * (self.lanes() - 1) * 4
    }
}

pub(crate) trait SampleSource {
    fn frames(&self) -> u64;
    fn sample(&self, index: usize) -> [f32; 2];
    /// Optional contiguous input for one anti-aliasing kernel. The caller
    /// checks the edges before asking for a span under these exact gains.
    fn tap_window<const N: usize>(&self, _first: usize) -> Option<[[f32; 2]; N]> {
        None
    }
    fn contiguous(&self) -> Option<&[f32]> {
        None
    }
    fn six_mix(&self) -> Option<SixMix<'_>> {
        None
    }
    fn stereo_at(&self, frame: f64) -> (f32, f32) {
        if !frame.is_finite()
            || self.frames() == 0
            || frame < 0.
            || frame > self.frames().saturating_sub(1) as f64
        {
            return (0., 0.);
        }
        let i = frame.floor() as usize;
        let t = (frame - i as f64) as f32;
        if t == 0. {
            let s = self.sample(i);
            return (s[0], s[1]);
        }
        let last = self.frames() as usize - 1;
        let a = self.sample(i.saturating_sub(1));
        let b = self.sample(i);
        let c = self.sample((i + 1).min(last));
        let d = self.sample((i + 2).min(last));
        let interpolate = |ch: usize| {
            let slope = (c[ch] - a[ch]) * 0.5;
            let quadratic = a[ch] - b[ch] * 2.5 + c[ch] * 2. - d[ch] * 0.5;
            let cubic = (d[ch] - a[ch]) * 0.5 + (b[ch] - c[ch]) * 1.5;
            ((cubic * t + quadratic) * t + slope) * t + b[ch]
        };
        (interpolate(0), interpolate(1))
    }
    /// Batch interior Catmull-Rom cubic interpolation for non-looping `|step| <= 1.0` spans.
    fn fill_cubic(&self, dst: &mut [f32], mut cursor: f64, step: f64) -> f64 {
        let count = dst.len() / 2;
        for out in dst.chunks_exact_mut(2) {
            let (l, r) = self.stereo_at(cursor);
            out[0] = l;
            out[1] = r;
            cursor += step;
        }
        let _ = count;
        cursor
    }
}
impl SampleSource for AudioBuffer {
    #[inline]
    fn frames(&self) -> u64 {
        self.frames
    }
    #[inline]
    fn sample(&self, i: usize) -> [f32; 2] {
        [self.samples[i * 2], self.samples[i * 2 + 1]]
    }
    fn contiguous(&self) -> Option<&[f32]> {
        Some(&self.samples)
    }
    #[inline]
    fn stereo_at(&self, frame: f64) -> (f32, f32) {
        AudioBuffer::stereo_at(self, frame)
    }
    fn fill_cubic(&self, dst: &mut [f32], mut cursor: f64, step: f64) -> f64 {
        let count = dst.len() / 2;
        if count == 0 {
            return cursor;
        }
        let end_cursor = cursor + (count.saturating_sub(1) as f64) * step;
        let lo = cursor.min(end_cursor);
        let hi = cursor.max(end_cursor);
        if self.frames >= 4 && lo >= 1.0 && hi + 2.0 < self.frames as f64 {
            let s = &self.samples;
            for out in dst.chunks_exact_mut(2) {
                let i0 = cursor as usize;
                let t = (cursor - i0 as f64) as f32;
                if t == 0.0 {
                    let ip0 = i0 * 2;
                    out[0] = s[ip0];
                    out[1] = s[ip0 + 1];
                } else {
                    let base = (i0 - 1) * 2;
                    let win = &s[base..base + 8];
                    for ch in 0..2 {
                        let before = win[ch];
                        let current = win[2 + ch];
                        let after = win[4 + ch];
                        let following = win[6 + ch];
                        let slope = (after - before) * 0.5;
                        let quadratic = before - current * 2.5 + after * 2.0 - following * 0.5;
                        let cubic = (following - before) * 0.5 + (current - after) * 1.5;
                        out[ch] = ((cubic * t + quadratic) * t + slope) * t + current;
                    }
                }
                cursor += step;
            }
            return cursor;
        }
        for out in dst.chunks_exact_mut(2) {
            let (l, r) = AudioBuffer::stereo_at(self, cursor);
            out[0] = l;
            out[1] = r;
            cursor += step;
        }
        cursor
    }
}
impl<T: SampleSource> SampleSource for std::sync::Arc<T> {
    fn frames(&self) -> u64 {
        (**self).frames()
    }
    fn sample(&self, i: usize) -> [f32; 2] {
        (**self).sample(i)
    }
    fn tap_window<const N: usize>(&self, first: usize) -> Option<[[f32; 2]; N]> {
        (**self).tap_window(first)
    }
    fn contiguous(&self) -> Option<&[f32]> {
        (**self).contiguous()
    }
    fn six_mix(&self) -> Option<SixMix<'_>> {
        (**self).six_mix()
    }
    fn stereo_at(&self, f: f64) -> (f32, f32) {
        (**self).stereo_at(f)
    }
    fn fill_cubic(&self, dst: &mut [f32], cursor: f64, step: f64) -> f64 {
        (**self).fill_cubic(dst, cursor, step)
    }
}

pub(crate) struct StemSource<'a> {
    original: &'a AudioBuffer,
    stems: Option<&'a StemBuffer>,
    // In source order: vocal, drums, dry (Other), bass, keys, effects.
    full: [f32; 6],
    diff: [[f32; 2]; 6],
    eq: Option<&'a StemEq>,
    varying: bool,
}

fn residual(mut coefficients: [f32; 6]) -> [f32; 6] {
    let other = coefficients[2];
    for i in [0, 1, 3, 4, 5] {
        coefficients[i] -= other;
    }
    coefficients
}

impl<'a> StemSource<'a> {
    #[inline]
    pub(crate) fn new(
        original: &'a AudioBuffer,
        stems: Option<&'a StemBuffer>,
        gains: [f32; 6],
        eq: Option<&'a StemEq>,
    ) -> Self {
        let eq = eq.filter(|e| !e.flat && stems.is_some_and(StemBuffer::has_six));
        let mut diff = [[0.; 2]; 6];
        let mut full = if stems.is_some() { gains } else { [1.; 6] };
        if let Some(e) = eq {
            // L*low + M*(belowHigh-low) + H*(full-belowHigh).
            // Convert each basis separately so an edit on Other includes
            // every cancellation term exactly once.
            for (lane, [lo, mid, hi]) in e.values.iter().copied().enumerate() {
                full[lane] *= hi;
                diff[lane] = [gains[lane] * (lo - mid), gains[lane] * (mid - hi)];
            }
            for i in [0, 1, 3, 4, 5] {
                diff[i][0] -= diff[2][0];
                diff[i][1] -= diff[2][1];
            }
        }
        Self {
            original,
            stems,
            full: residual(full),
            diff,
            eq,
            varying: false,
        }
    }

    /// Direct playback and scratching may use different gains on every
    /// frame. Reuse the filtered lanes, independent of those gains.
    #[inline]
    pub(crate) fn varying(mut self) -> Self {
        self.varying = true;
        self
    }

    #[inline]
    fn add(&self, pcm: &[f32], i: usize, lane: usize, y: &mut [f32; 2]) {
        let g = self.full[lane];
        if g != 0. {
            y[0] += pcm[2 * i] * g;
            y[1] += pcm[2 * i + 1] * g;
        }
        if let Some(eq) = self.eq {
            let delta = self.diff[lane];
            if delta != [0.; 2] {
                eq.correction(lane, pcm, i, delta, y);
            }
        }
    }
}
impl SampleSource for StemSource<'_> {
    #[inline]
    fn frames(&self) -> u64 {
        self.original.frames
    }
    #[inline]
    fn sample(&self, i: usize) -> [f32; 2] {
        // Freeze the original mixer, including its floating point summation
        // order and the three-source compatibility path.
        if !self.stems.is_some_and(StemBuffer::has_six) {
            let [vocal, drum, mix, bass, _, _] = self.full;
            let mut s = [
                self.original.samples[i * 2] * mix,
                self.original.samples[i * 2 + 1] * mix,
            ];
            if let Some(stems) = self.stems {
                if vocal != 0. {
                    s[0] += stems.vocals[i * 2] * vocal;
                    s[1] += stems.vocals[i * 2 + 1] * vocal;
                }
                if bass != 0. {
                    if let Some(samples) = &stems.bass {
                        s[0] += samples[i * 2] * bass;
                        s[1] += samples[i * 2 + 1] * bass;
                    }
                }
                if drum != 0. {
                    s[0] += stems.drums[i * 2] * drum;
                    s[1] += stems.drums[i * 2 + 1] * drum;
                }
            }
            return s;
        }
        if self.contiguous().is_some() {
            return self.original.sample(i);
        }
        let mut y = [0.; 2];
        if !self.varying && self.eq.is_some() {
            if let Some(mix) = self.six_mix() {
                mix.render(i, &mut y);
                return y;
            }
        }
        self.add(&self.original.samples, i, 2, &mut y);
        if let Some(stems) = self.stems {
            self.add(&stems.vocals, i, 0, &mut y);
            self.add(&stems.drums, i, 1, &mut y);
            if let Some(bass) = &stems.bass {
                self.add(bass, i, 3, &mut y);
            }
            if let Some([keys, sfx]) = &stems.detail {
                self.add(keys, i, 4, &mut y);
                self.add(sfx, i, 5, &mut y);
            }
        }
        y
    }
    fn tap_window<const N: usize>(&self, first: usize) -> Option<[[f32; 2]; N]> {
        if !self.stems?.has_six() {
            return None;
        }
        if let Some(pcm) = self.contiguous() {
            return pcm.as_chunks::<2>().0[first..].first_chunk().copied();
        }
        let mix = self.six_mix()?;
        let mut out = [[0.; 2]; N];
        mix.render(first, out.as_flattened_mut());
        Some(out)
    }
    fn six_mix(&self) -> Option<SixMix<'_>> {
        SixMix::new(self)
    }
    #[inline]
    fn contiguous(&self) -> Option<&[f32]> {
        (self.eq.is_none() && self.full == [0., 0., 1., 0., 0., 0.])
            .then_some(&self.original.samples)
    }
    #[inline]
    fn stereo_at(&self, frame: f64) -> (f32, f32) {
        if self.contiguous().is_some() {
            return self.original.stereo_at(frame);
        }
        if !frame.is_finite()
            || self.original.frames == 0
            || frame < 0.
            || frame > self.original.frames.saturating_sub(1) as f64
        {
            return (0., 0.);
        }
        let i = frame.floor() as usize;
        let t = (frame - i as f64) as f32;
        if t == 0. {
            let s = self.sample(i);
            return (s[0], s[1]);
        }
        let last = self.original.frames as usize - 1;
        let a = self.sample(i.saturating_sub(1));
        let b = self.sample(i);
        let c = self.sample((i + 1).min(last));
        let d = self.sample((i + 2).min(last));
        let interpolate = |ch: usize| {
            let slope = (c[ch] - a[ch]) * 0.5;
            let quadratic = a[ch] - b[ch] * 2.5 + c[ch] * 2. - d[ch] * 0.5;
            let cubic = (d[ch] - a[ch]) * 0.5 + (b[ch] - c[ch]) * 1.5;
            ((cubic * t + quadratic) * t + slope) * t + b[ch]
        };
        (interpolate(0), interpolate(1))
    }
    fn fill_cubic(&self, dst: &mut [f32], mut cursor: f64, step: f64) -> f64 {
        if self.contiguous().is_some() {
            return self.original.fill_cubic(dst, cursor, step);
        }
        let count = dst.len() / 2;
        if count == 0 {
            return cursor;
        }
        let end_cursor = cursor + (count.saturating_sub(1) as f64) * step;
        let lo = cursor.min(end_cursor);
        let hi = cursor.max(end_cursor);
        if self.original.frames >= 4 && lo >= 1.0 && hi + 2.0 < self.original.frames as f64 {
            for out in dst.chunks_exact_mut(2) {
                let i = cursor as usize;
                let t = (cursor - i as f64) as f32;
                if t == 0. {
                    let s = self.sample(i);
                    out[0] = s[0];
                    out[1] = s[1];
                } else {
                    let a = self.sample(i - 1);
                    let b = self.sample(i);
                    let c = self.sample(i + 1);
                    let d = self.sample(i + 2);
                    for ch in 0..2 {
                        let slope = (c[ch] - a[ch]) * 0.5;
                        let quadratic = a[ch] - b[ch] * 2.5 + c[ch] * 2. - d[ch] * 0.5;
                        let cubic = (d[ch] - a[ch]) * 0.5 + (b[ch] - c[ch]) * 1.5;
                        out[ch] = ((cubic * t + quadratic) * t + slope) * t + b[ch];
                    }
                }
                cursor += step;
            }
            return cursor;
        }
        for out in dst.chunks_exact_mut(2) {
            let (l, r) = self.stereo_at(cursor);
            out[0] = l;
            out[1] = r;
            cursor += step;
        }
        cursor
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn four_stems_reconstruct_exactly_and_bass_is_independent() {
        let audio = AudioBuffer {
            samples: vec![0.7, -0.7, 0.6, -0.6],
            frames: 2,
            sample_rate: 48000,
            loudness: Default::default(),
        };
        let stems = StemBuffer::with_bass(
            48000,
            vec![0.1, -0.1, 0.1, -0.1],
            vec![0.2, -0.2, 0.2, -0.2],
            vec![0.3, -0.3, 0.2, -0.2],
        )
        .unwrap();
        let unity = StemSource::new(&audio, Some(&stems), [1.; 6], None);
        assert_eq!(unity.contiguous(), Some(audio.samples.as_slice()));
        for i in 0..2 {
            assert_eq!(unity.sample(i), audio.sample(i));
            let bass =
                StemSource::new(&audio, Some(&stems), [0., 0., 0., 1., 0., 0.], None).sample(i);
            let rest =
                StemSource::new(&audio, Some(&stems), [1., 1., 1., 0., 1., 1.], None).sample(i);
            for ch in 0..2 {
                assert!((bass[ch] - stems.bass.as_ref().unwrap()[i * 2 + ch]).abs() < 1e-7);
                assert!((bass[ch] + rest[ch] - audio.sample(i)[ch]).abs() < 1e-7);
            }
        }
        assert!(StemBuffer::with_bass(48000, vec![0.; 4], vec![0.; 4], vec![f32::NAN; 4]).is_err());
        assert!(StemBuffer::with_bass(48000, vec![0.; 4], vec![0.; 4], vec![0.; 2]).is_err());
    }

    #[test]
    fn six_independent_mixes_and_eq_include_the_dry_residual_without_bleed() {
        const N: usize = 4800;
        // Orthogonal tones spanning the three bands. A different polarity
        // on the right channel catches accidental mono summing.
        let lanes: [Vec<f32>; 6] = std::array::from_fn(|i| {
            let hz = [30., 600., 6000., 40., 800., 8000.][i];
            (0..N)
                .flat_map(|n| {
                    let a = 0.1 * (std::f32::consts::TAU * hz * n as f32 / 48000.).cos();
                    [a, -0.5 * a]
                })
                .collect()
        });
        let dry = AudioBuffer {
            samples: (0..2 * N)
                .map(|i| lanes.iter().map(|v| v[i]).sum::<f32>())
                .collect(),
            frames: N as u64,
            sample_rate: 48000,
            loudness: Default::default(),
        };
        let stems = StemBuffer::six(
            48000,
            lanes[0].clone(),
            lanes[1].clone(),
            lanes[3].clone(),
            lanes[4].clone(),
            lanes[5].clone(),
        )
        .unwrap();
        let mut eq = StemEq::new(48000.);
        eq.invalidate(48000);
        for lane in 0..6 {
            let mut mix = [0.; 6];
            mix[lane] = 1.;
            let full = StemSource::new(&dry, Some(&stems), mix, Some(&eq));
            for n in [0, 1, 32, 255, 1024, N - 1] {
                for ch in 0..2 {
                    assert!((full.sample(n)[ch] - lanes[lane][2 * n + ch]).abs() < 1e-6);
                }
            }
            let mut bands = [1.; 3];
            bands[lane % 3] = 0.25;
            eq.set(lane, bands);
            for _ in 0..2000 {
                eq.advance();
            }
            let filtered = StemSource::new(&dry, Some(&stems), [1.; 6], Some(&eq));
            let live = StemSource::new(&dry, Some(&stems), [1.; 6], Some(&eq)).varying();
            let mut muted = [1.; 6];
            muted[lane] = 0.;
            let rest = StemSource::new(&dry, Some(&stems), muted, Some(&eq));
            for n in (500..4300).rev() {
                let y = filtered.sample(n);
                let sample = live.sample(n);
                let r = rest.sample(n);
                for ch in 0..2 {
                    assert!((sample[ch] - y[ch]).abs() < 1e-6);
                    let i = 2 * n + ch;
                    let target = dry.samples[i] - lanes[lane][i];
                    assert!((r[ch] - target).abs() < 1e-6);
                    assert!(
                        (y[ch] - target - 0.25 * lanes[lane][i]).abs() < 0.012,
                        "lane {lane}"
                    );
                }
            }
            eq.set(lane, [1.; 3]);
            for _ in 0..2000 {
                eq.advance();
            }
            assert_eq!(
                StemSource::new(&dry, Some(&stems), [1.; 6], Some(&eq)).contiguous(),
                Some(dry.samples.as_slice())
            );
        }
    }
}
