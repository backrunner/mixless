//! Source-domain stem mixing shares interpolation, transport and one stretcher.
use crate::AudioBuffer;

/// Aligned, pre-touched PCM, prepared on a host worker. Instruments include the
/// separation residual: original - vocals - drums - bass. Unity is the exact original.
#[derive(Debug)]
pub struct StemBuffer {
    pub(crate) vocals: Vec<f32>,
    pub(crate) drums: Vec<f32>,
    pub(crate) bass: Option<Vec<f32>>,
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
    pub fn has_bass(&self) -> bool {
        self.bass.is_some()
    }
    pub fn bytes(&self) -> usize {
        (self.vocals.len() + self.drums.len() + self.bass.as_ref().map_or(0, Vec::len)) * 4
    }
}

pub(crate) trait SampleSource {
    fn frames(&self) -> u64;
    fn sample(&self, index: usize) -> [f32; 2];
    fn contiguous(&self) -> Option<&[f32]> {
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
    fn contiguous(&self) -> Option<&[f32]> {
        (**self).contiguous()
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
    coefficients: [f32; 4],
}
impl<'a> StemSource<'a> {
    pub fn new(original: &'a AudioBuffer, stems: Option<&'a StemBuffer>, gains: [f32; 4]) -> Self {
        let coefficients = if stems.is_some() {
            [
                gains[2],
                gains[0] - gains[2],
                gains[1] - gains[2],
                gains[3] - gains[2],
            ]
        } else {
            [1., 0., 0., 0.]
        };
        Self {
            original,
            stems,
            coefficients,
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
        let [mix, vocal, drum, bass] = self.coefficients;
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
        s
    }
    #[inline]
    fn contiguous(&self) -> Option<&[f32]> {
        if self.coefficients == [1., 0., 0., 0.] {
            return Some(&self.original.samples);
        }
        let stems = self.stems?;
        if self.coefficients == [0., 1., 0., 0.] {
            return Some(&stems.vocals);
        }
        if self.coefficients == [0., 0., 1., 0.] {
            return Some(&stems.drums);
        }
        if self.coefficients == [0., 0., 0., 1.] {
            return stems.bass.as_deref();
        }
        None
    }
    #[inline]
    fn stereo_at(&self, frame: f64) -> (f32, f32) {
        if self.coefficients == [1., 0., 0., 0.] {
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
        if let Some(s) = self.contiguous() {
            let count = dst.len() / 2;
            if count == 0 {
                return cursor;
            }
            let end_cursor = cursor + (count.saturating_sub(1) as f64) * step;
            let lo = cursor.min(end_cursor);
            let hi = cursor.max(end_cursor);
            if self.original.frames >= 4 && lo >= 1.0 && hi + 2.0 < self.original.frames as f64 {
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
        let unity = StemSource::new(&audio, Some(&stems), [1.; 4]);
        assert_eq!(unity.contiguous(), Some(audio.samples.as_slice()));
        for i in 0..2 {
            assert_eq!(unity.sample(i), audio.sample(i));
            let bass = StemSource::new(&audio, Some(&stems), [0., 0., 0., 1.]).sample(i);
            let rest = StemSource::new(&audio, Some(&stems), [1., 1., 1., 0.]).sample(i);
            for ch in 0..2 {
                assert!((bass[ch] - stems.bass.as_ref().unwrap()[i * 2 + ch]).abs() < 1e-7);
                assert!((bass[ch] + rest[ch] - audio.sample(i)[ch]).abs() < 1e-7);
            }
        }
        assert!(StemBuffer::with_bass(48000, vec![0.; 4], vec![0.; 4], vec![f32::NAN; 4]).is_err());
        assert!(StemBuffer::with_bass(48000, vec![0.; 4], vec![0.; 4], vec![0.; 2]).is_err());
    }
}
