//! A keyboard response is local to the sounding clash. The guitar and
//! other residual instruments are never given controls that do not exist.
use super::{timing::*, *};
use mixless_protocol::StemNote;

#[derive(Clone, Copy, Default)]
struct Tone {
    pitch: f32,
    strength: f32,
}

struct Cursor<'a> {
    notes: &'a [StemNote],
    next: usize,
    last: f32,
    active: Vec<&'a StemNote>,
}

impl<'a> Cursor<'a> {
    fn new(s: &'a StemAnalysis) -> Self {
        Self {
            notes: &s.notes,
            next: 0,
            last: f32::NEG_INFINITY,
            active: Vec::new(),
        }
    }

    fn tones(&mut self, s: &Side, lines: &Lines, u: f32, pitch: f32) -> [Tone; 6] {
        if s.sec < self.last {
            self.next = 0;
            self.active.clear();
        }
        self.last = s.sec;
        self.active.retain(|n| n.end_sec > s.sec);
        while let Some(note) = self.notes.get(self.next).filter(|n| n.start_sec <= s.sec) {
            self.next += 1;
            if note.end_sec > s.sec
                && note.confidence >= 0.55
                && note.end_sec - note.start_sec >= 0.20
            {
                self.active.push(note);
            }
        }
        let mut tones = [Tone::default(); 6];
        if s.gain < 0.16 {
            return tones;
        }
        let here = &s.power.rms;
        let floor = here.iter().copied().fold(0., f32::max) * 0.08;
        for &note in &self.active {
            let i = note.stem.index();
            if here[i] < floor.max(0.001) {
                continue;
            }
            let band = if i == BASS { 0 } else { 1 };
            let strength = note.confidence * here[i] * s.band_gain[band] * lines[i].sample(u);
            if strength > tones[i].strength {
                tones[i] = Tone {
                    pitch: note.midi as f32 + pitch,
                    strength,
                };
            }
        }
        tones
    }
}

fn dissonant(a: Tone, b: Tone) -> bool {
    let d = (a.pitch - b.pitch).rem_euclid(12.);
    (d.min(12. - d) - 1.).abs() <= 0.28
}

fn inspect(
    p: &MixPlan,
    pair: [&StemAnalysis; 2],
    grid: &[Row],
    mix: &SixStemMix,
    mut visit: impl FnMut(usize, [[Tone; 6]; 2]),
) {
    let mut cursor = pair.map(Cursor::new);
    for (i, r) in grid.iter().enumerate() {
        let shifts = [p.lanes.pitch_a.sample(r.u), p.incoming_pitch_at(r.u)];
        visit(
            i,
            std::array::from_fn(|d| cursor[d].tones(&r.side[d], lines(mix, d), r.u, shifts[d])),
        );
    }
}

/// Do not prolong the outgoing bass under an already exposed, incompatible
/// incoming vocal or sustained chord.
pub(super) fn bass_guard(
    p: &MixPlan,
    pair: [&StemAnalysis; 2],
    grid: &[Row],
    mix: &SixStemMix,
    from: f32,
    to: f32,
) -> bool {
    let mut run = 0;
    let mut longest = 0;
    inspect(p, pair, grid, mix, |i, [a, b]| {
        let u = grid[i].u;
        if u < from || u >= to {
            return;
        }
        let root = a[BASS];
        let clash = root.strength > 0.001
            && [VOICE, KEYS, OTHER].iter().any(|&lane| {
                let other = b[lane];
                other.strength >= 0.001 && dissonant(root, other)
            });
        run = if clash { run + 1 } else { 0 };
        longest = longest.max(run);
    });
    longest < WINDOW
}

pub(super) fn refine(
    p: &MixPlan,
    pair: [&StemAnalysis; 2],
    grid: &[Row],
    mix: &mut SixStemMix,
) -> bool {
    if !pair
        .iter()
        .any(|s| s.notes.iter().any(|n| n.stem == StemKind::Keys))
    {
        return false;
    }
    let mut flags = [
        vec![(false, false); grid.len()],
        vec![(false, false); grid.len()],
    ];
    inspect(p, pair, grid, mix, |i, tones| {
        for d in 0..2 {
            let key = tones[d][KEYS];
            if key.strength < 0.002 {
                continue;
            }
            let other = tones[1 - d];
            let on = [VOICE, KEYS, OTHER, BASS].iter().any(|&j| {
                let lead = other[j];
                // Give an exposed voice priority. Between two keyboards
                // adjust the quieter one, with a stable tie on the exit.
                let priority = if j == VOICE { 0.4 } else { 1. };
                lead.strength > 0.001
                    && lead.strength >= priority * key.strength
                    && !(j == KEYS && d == 1 && lead.strength == key.strength)
                    && dissonant(key, lead)
            });
            flags[d][i] = (on, on);
        }
    });
    let mut changed = false;
    for (d, side_flags) in flags.iter().enumerate() {
        let mut cuts = regions(side_flags);
        let original = lines(mix, d);
        cuts.retain(|&(start, end)| {
            let (mut before, mut after) = (0., 0.);
            for r in &grid[start..=end] {
                for (j, side) in r.side.iter().enumerate() {
                    let mut amp = amplitudes(lines(mix, j), r.u);
                    let power = |g| {
                        (0..3)
                            .map(|b| side.band_gain[b].powi(2) * side.power.projected(b, g))
                            .sum::<f32>()
                    };
                    before += power(amp);
                    if j == d {
                        amp[KEYS] *= 0.5;
                    }
                    after += power(amp);
                }
            }
            // Keep the original if cutting this lane would open a hole
            // greater than 1.5 dB or undo cancellation by more than 0.5 dB.
            before > 1e-8 && after > before * 0.708 && after < before * 1.122
        });
        if cuts.is_empty() {
            continue;
        }
        let line = blend(p, grid, &cuts, d, &original[KEYS], |_| 0., 0.5);
        if d == 0 {
            mix.outgoing[KEYS] = line;
        } else {
            mix.incoming[KEYS] = line;
        }
        changed = true;
    }
    changed
}
