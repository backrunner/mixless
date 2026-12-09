//! Fractional delay storage and diffused, modulated 8-line Hadamard FDN reverb.

use crate::dsp::{flush_small, SmoothValue};

pub(super) struct DelayLine {
    samples: Vec<[f32; 2]>,
    stamps: Vec<u64>,
    generation: u64,
    write: usize,
}

impl DelayLine {
    pub(super) fn new(frames: usize) -> Self {
        Self {
            samples: vec![[0.0; 2]; frames + 4],
            stamps: vec![0; frames + 4],
            generation: 1,
            write: 0,
        }
    }

    pub(super) fn reset(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.write = 0;
    }

    pub(super) fn max_delay(&self) -> f32 {
        (self.samples.len() - 2) as f32
    }

    pub(super) fn read(&self, delay: f32) -> [f32; 2] {
        let delay = delay.clamp(1.0, self.max_delay());
        let whole = delay as usize;
        let fraction = delay - whole as f32;
        let first = (self.write + self.samples.len() - whole) % self.samples.len();
        let second = (first + self.samples.len() - 1) % self.samples.len();
        let before = if self.stamps[first] == self.generation {
            self.samples[first]
        } else {
            [0.0; 2]
        };
        let after = if self.stamps[second] == self.generation {
            self.samples[second]
        } else {
            [0.0; 2]
        };
        std::array::from_fn(|channel| {
            before[channel] + fraction * (after[channel] - before[channel])
        })
    }

    pub(super) fn push(&mut self, sample: [f32; 2]) {
        self.samples[self.write] = sample;
        self.stamps[self.write] = self.generation;
        self.write = (self.write + 1) % self.samples.len();
    }
}

/// Stereo Schroeder all-pass stage for dense early reflection diffusion.
struct AllPass {
    line: DelayLine,
    delay: f32,
    gain: f32,
}

impl AllPass {
    fn new(sample_rate: f32, seconds: f32, gain: f32) -> Self {
        let delay = (sample_rate * seconds).round().max(4.0);
        Self {
            line: DelayLine::new(delay as usize + 4),
            delay,
            gain,
        }
    }

    fn reset(&mut self) {
        self.line.reset();
    }

    #[inline]
    fn process(&mut self, input: [f32; 2]) -> [f32; 2] {
        let delayed = self.line.read(self.delay);
        let g = self.gain;
        let v = [
            flush_small(input[0] + g * delayed[0]),
            flush_small(input[1] + g * delayed[1]),
        ];
        self.line.push(v);
        [
            flush_small(delayed[0] - g * v[0]),
            flush_small(delayed[1] - g * v[1]),
        ]
    }
}

/// 8-line orthogonal Hadamard FDN with pre-delay, 4-stage all-pass input
/// diffusion, quadrature LFO delay modulation (preventing metallic comb
/// ringing) and a 120 Hz wet high-pass to keep transitions clean in the sub.
pub(super) struct Reverb {
    pre_delay: DelayLine,
    pre_delay_frames: f32,
    diffusers: [AllPass; 4],
    lines: [DelayLine; 8],
    lengths: [f32; 8],
    damping: [f32; 8],
    damping_gain: SmoothValue,
    size: SmoothValue,
    gains: [SmoothValue; 8],
    lfo_phase: f32,
    lfo_step: f32,
    mod_depth: f32,
    hp_state: [f32; 2],
    hp_coeff: f32,
    sample_rate: f32,
}

impl Reverb {
    pub(super) fn new(sample_rate: f32) -> Self {
        let lengths = [
            0.0297, 0.0331, 0.0371, 0.0411, 0.0437, 0.0479, 0.0533, 0.0591,
        ]
        .map(|seconds| (sample_rate * seconds).round());
        let pre_delay_frames = (sample_rate * 0.014).round().max(2.0);
        let mod_depth = (sample_rate * 0.00038).max(1.0); // ±0.38 ms gentle chorus
        let diffusers = [
            AllPass::new(sample_rate, 0.0047, 0.58),
            AllPass::new(sample_rate, 0.0069, 0.58),
            AllPass::new(sample_rate, 0.0103, 0.55),
            AllPass::new(sample_rate, 0.0141, 0.52),
        ];
        let hp_coeff = (-std::f32::consts::TAU * 120.0 / sample_rate).exp();
        Self {
            pre_delay: DelayLine::new(pre_delay_frames as usize + 8),
            pre_delay_frames,
            diffusers,
            lines: std::array::from_fn(|index| {
                DelayLine::new((lengths[index] * 2.1 + mod_depth * 2.0) as usize + 8)
            }),
            lengths,
            damping: [0.0; 8],
            damping_gain: SmoothValue::new(0.5, sample_rate, 0.02),
            size: SmoothValue::new(1.0, sample_rate, 0.04),
            gains: std::array::from_fn(|_| SmoothValue::new(0.8, sample_rate, 0.02)),
            lfo_phase: 0.0,
            lfo_step: std::f32::consts::TAU * 0.43 / sample_rate,
            mod_depth,
            hp_state: [0.0; 2],
            hp_coeff,
            sample_rate,
        }
    }

    pub(super) fn configure(&mut self, decay: f32, size: f32, damping: f32) {
        let scale = 0.5 + size.clamp(0.0, 1.0) * 1.5;
        self.size.set(scale);
        let cutoff =
            (16_000.0 * 0.05f32.powf(damping.clamp(0.0, 1.0))).min(self.sample_rate * 0.45);
        self.damping_gain
            .set(1.0 - (-std::f32::consts::TAU * cutoff / self.sample_rate).exp());
        for (gain, length) in self.gains.iter_mut().zip(self.lengths) {
            gain.set(
                10.0f32.powf(-3.0 * length * scale / (self.sample_rate * decay.clamp(0.2, 8.0))),
            );
        }
    }

    pub(super) fn reset(&mut self) {
        self.pre_delay.reset();
        for d in &mut self.diffusers {
            d.reset();
        }
        for line in &mut self.lines {
            line.reset();
        }
        self.damping = [0.0; 8];
        self.hp_state = [0.0; 2];
        self.lfo_phase = 0.0;
    }

    pub(super) fn process(&mut self, input: [f32; 2]) -> [f32; 2] {
        self.process_frozen(input, 0.0)
    }

    pub(super) fn process_frozen(&mut self, input: [f32; 2], freeze: f32) -> [f32; 2] {
        let size = self.size.next();
        let damping_gain = self.damping_gain.next() * (1.0 - freeze) + freeze;
        // Pre-delay + 4-stage all-pass diffusion keeps dry vocal/kick clarity
        // separate from a smooth, non-metallic bloom.
        let pre = self.pre_delay.read(self.pre_delay_frames);
        self.pre_delay.push(input);
        let mut diffused = pre;
        for d in &mut self.diffusers {
            diffused = d.process(diffused);
        }
        // Subtle quadrature LFO modulation eliminates metallic ringing while
        // keeping frozen tails steady.
        self.lfo_phase += self.lfo_step;
        if self.lfo_phase >= std::f32::consts::TAU {
            self.lfo_phase -= std::f32::consts::TAU;
        }
        let (s, c) = self.lfo_phase.sin_cos();
        let mod_amt = self.mod_depth * (1.0 - 0.65 * freeze);
        let mods = [
            s,
            c,
            -s,
            -c,
            0.707 * (s + c),
            0.707 * (c - s),
            -0.707 * (s + c),
            0.707 * (s - c),
        ];
        let taps: [f32; 8] = std::array::from_fn(|index| {
            self.lines[index].read(self.lengths[index] * size + mods[index] * mod_amt)[0]
        });
        for (index, &tap) in taps.iter().enumerate() {
            self.damping[index] =
                flush_small(self.damping[index] + damping_gain * (tap - self.damping[index]));
        }
        // 8x8 orthonormal Walsh-Hadamard transform (factor 1/sqrt(8) = 0.35355339).
        let x = self.damping;
        let a = [
            x[0] + x[1],
            x[0] - x[1],
            x[2] + x[3],
            x[2] - x[3],
            x[4] + x[5],
            x[4] - x[5],
            x[6] + x[7],
            x[6] - x[7],
        ];
        let b = [
            a[0] + a[2],
            a[1] + a[3],
            a[0] - a[2],
            a[1] - a[3],
            a[4] + a[6],
            a[5] + a[7],
            a[4] - a[6],
            a[5] - a[7],
        ];
        const INV_SQRT8: f32 = 0.353_553_38;
        let matrix = [
            (b[0] + b[4]) * INV_SQRT8,
            (b[1] + b[5]) * INV_SQRT8,
            (b[2] + b[6]) * INV_SQRT8,
            (b[3] + b[7]) * INV_SQRT8,
            (b[0] - b[4]) * INV_SQRT8,
            (b[1] - b[5]) * INV_SQRT8,
            (b[2] - b[6]) * INV_SQRT8,
            (b[3] - b[7]) * INV_SQRT8,
        ];
        let injection = [
            diffused[0],
            diffused[1],
            -diffused[1],
            diffused[0],
            diffused[1],
            -diffused[0],
            diffused[0],
            -diffused[1],
        ];
        for index in 0..8 {
            let gain = self.gains[index].next();
            let feedback = gain + freeze * (0.99999 - gain);
            self.lines[index].push([
                flush_small(injection[index] * INV_SQRT8 + matrix[index] * feedback),
                0.0,
            ]);
        }
        let raw_l = (taps[0] + taps[2] + taps[4] + taps[6]) * 0.353_553_38;
        let raw_r = (taps[1] + taps[3] + taps[5] + taps[7]) * 0.353_553_38;
        // 120 Hz one-pole HPF on wet return keeps transitions free of low-end mud.
        let mut out = [raw_l, raw_r];
        for ch in 0..2 {
            self.hp_state[ch] =
                flush_small(self.hp_coeff * self.hp_state[ch] + (1.0 - self.hp_coeff) * out[ch]);
            out[ch] -= self.hp_state[ch];
        }
        out
    }
}
