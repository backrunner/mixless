//! Camelot compatibility depends only on the interval between the decks.
//! Keep the wheel distance in the inner loop instead of allocating key names.
use super::MAX_KEY_SHIFT;

#[derive(Clone, Copy)]
pub(super) struct KeyInterval {
    distance: i32,
    same_mode: bool,
}

impl KeyInterval {
    pub(super) fn new(a: &str, b: &str) -> Option<Self> {
        fn parse(s: &str) -> Option<(i32, &str)> {
            let (number, mode) = s.split_at_checked(s.len().checked_sub(1)?)?;
            let number = number.parse::<u8>().ok()?;
            ((1..=12).contains(&number) && matches!(mode, "A" | "B"))
                .then_some((number as i32, mode))
        }
        let (a, ma) = parse(a)?;
        let (b, mb) = parse(b)?;
        Some(Self {
            distance: b - a,
            same_mode: ma == mb,
        })
    }

    pub(super) fn compatibility(self, semitones: i32) -> f32 {
        // Seven fifths move one semitone modulo the octave.
        match (self.distance + 7 * semitones).rem_euclid(12) {
            0 if self.same_mode => 1.,
            0 => 0.85,
            1 | 11 if self.same_mode => 0.85,
            _ => 0.,
        }
    }
}

// Round the difference once. At +50 and -50 cents the decks are exactly
// one semitone apart, even though their individually rounded offsets differ by two.
pub(super) fn relative(pa: f32, pb: f32) -> i32 {
    ((pb - pa).round() as i32).rem_euclid(12)
}

pub(super) fn targets(pa: f32) -> impl Iterator<Item = f32> {
    let detune = pa - pa.round();
    let limit = MAX_KEY_SHIFT.ceil() as i32;
    (-limit..=limit)
        .map(move |n| n as f32 + detune)
        .filter(|target| target.abs() <= MAX_KEY_SHIFT)
}

/// Rank the sounding relationship before the amount of movement. Only
/// compare chroma for multiple compatible directions (e.g. a tritone).
/// A stays put and B inherits its fine tuning inside the absolute limit.
pub(super) fn correction(
    pa: f32,
    pb: f32,
    fit: impl Fn(i32) -> f32,
    collision: impl Fn(f32) -> Option<f32>,
) -> (f32, f32) {
    let delta = pb - pa;
    let native = if (delta - delta.round()).abs() <= 0.005 {
        fit(relative(pa, pb))
    } else {
        0.
    };
    if native == 1. {
        return (1., 0.);
    }
    let mut compatible = (native >= 0.85).then_some(pb);
    for target in targets(pa) {
        let score = fit(relative(pa, target));
        if score == 1. {
            return (score, target - pb);
        }
        if score < 0.85 || native >= 0.85 {
            continue;
        }
        let replace = compatible.is_none_or(|old| {
            if let Some((new, prior)) = collision(target).zip(collision(old)) {
                if new != prior {
                    return new < prior;
                }
            }
            (target - pb).abs() < (old - pb).abs()
        });
        if replace {
            compatible = Some(target);
        }
    }
    compatible.map_or((0., 0.), |target| (0.85, target - pb))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wheel_agrees_with_the_protocol_for_every_mode_and_pitch() {
        for mode in ["A", "B"] {
            for number in 1..=12 {
                let b = format!("{number}{mode}");
                for semitones in -24..=24 {
                    let a = mixless_protocol::transpose_camelot(&b, semitones as f32).unwrap();
                    assert_eq!(
                        KeyInterval::new(&a, &b).unwrap().compatibility(semitones),
                        1.
                    );
                }
            }
        }
        for invalid in ["", "0A", "13B", "1C", "音"] {
            assert!(KeyInterval::new(invalid, "8A").is_none());
        }
    }

    #[test]
    fn compatible_targets_compare_simultaneous_chords_before_movement() {
        let interval = KeyInterval::new("8B", "2B").unwrap();
        let choose = |positive, negative| {
            correction(
                0.,
                -0.1,
                |n| interval.compatibility(n),
                |target| if target > 0. { positive } else { negative },
            )
        };
        assert_eq!(choose(Some(0.08), Some(0.19)), (0.85, 1.1));
        assert_eq!(choose(Some(0.19), Some(0.08)), (0.85, -0.9));
        assert_eq!(choose(None, None), (0.85, -0.9));
        // A tuned deck outside the automatic search already sounds in G.
        // C is reachable, so the existing neighbour must not short-circuit it.
        assert_eq!(
            correction(
                0.,
                -5.,
                |n| KeyInterval::new("8B", "8B").unwrap().compatibility(n),
                |_| None
            ),
            (1., 5.)
        );
    }
}
