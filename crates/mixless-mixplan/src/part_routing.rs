//! Factor audible part envelopes through the mixer's equal-power crossfader.
//! Channel level is cleared after routing has reached the receiving deck.

use mixless_protocol::Polyline;

// B is still stopped during this release. Give A a raised-cosine amplitude
// with zero slope at the endpoints. Each stage contributes one cosine:
// the mixer takes the square root of the fader power, then applies channel dB.
pub(crate) fn dry_release(end: f32, fade: f32) -> (Polyline, Polyline) {
    let mut xf = vec![(0., -1.), (end - fade, -1.)];
    let mut gain = vec![(0., 0.), (end - fade, 0.)];
    for i in 1..32 {
        let t = i as f32 / 32.;
        let u = end - fade * (1. - t);
        let level = (std::f32::consts::FRAC_PI_2 * t).cos();
        xf.push((u, 1. - 2. * level * level));
        gain.push((u, 20. * level.log10()));
    }
    xf.push((end, 1.));
    gain.push((end, -96.));
    (Polyline { nodes: xf }, Polyline { nodes: gain })
}

#[derive(Clone, Copy)]
pub(crate) struct Routing {
    pub crossfader: f32,
    pub gain_db: f32,
    pub stems: [[f32; 4]; 2],
}

#[inline(always)]
pub(crate) fn gain_db_two() -> f32 {
    static VAL: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *VAL.get_or_init(|| 10. * 2.0f32.log10())
}

#[inline(always)]
pub(crate) fn lin_gain_two() -> f32 {
    static VAL: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *VAL.get_or_init(|| 10f32.powf(gain_db_two() / 20.))
}

#[inline(always)]
pub(crate) fn pow_gain_two() -> f32 {
    static VAL: std::sync::OnceLock<f32> = std::sync::OnceLock::new();
    *VAL.get_or_init(|| 10f32.powf(gain_db_two() / 10.))
}

#[inline(always)]
pub(crate) fn route(parts: [[f32; 4]; 2]) -> Routing {
    // Below -40 dB, finish the routing move instead of holding the fader in
    // the centre for a numerical envelope tail.
    let l0 = parts[0].into_iter().fold(0f32, f32::max);
    let l1 = parts[1].into_iter().fold(0f32, f32::max);
    let l0 = if l0 <= 0.01 { 0. } else { l0 };
    let l1 = if l1 <= 0.01 { 0. } else { l1 };
    if l0 == 1. && l1 == 1. {
        return Routing {
            crossfader: 0.,
            gain_db: gain_db_two(),
            stems: parts,
        };
    }
    if l0 == 1. && l1 == 0. {
        return Routing {
            crossfader: -1.,
            gain_db: 0.,
            stems: [parts[0], [0.; 4]],
        };
    }
    if l0 == 0. && l1 == 1. {
        return Routing {
            crossfader: 1.,
            gain_db: 0.,
            stems: [[0.; 4], parts[1]],
        };
    }
    let p0 = l0 * l0;
    let p1 = l1 * l1;
    let power = p0 + p1;
    if power <= 0. {
        return Routing {
            crossfader: 1.,
            gain_db: 0.,
            stems: [[0.; 4]; 2],
        };
    }
    let gain_power = if (power - 1.).abs() < 1e-6 { 1. } else { power };
    let crossfader = (p1 - p0) / power;
    let gain_db = if gain_power == 1. {
        0.
    } else {
        10. * gain_power.log10()
    };
    let s0 = if l0 == 1. {
        parts[0]
    } else if l0 > 0. {
        parts[0].map(|v| v / l0)
    } else {
        [0.; 4]
    };
    let s1 = if l1 == 1. {
        parts[1]
    } else if l1 > 0. {
        parts[1].map(|v| v / l1)
    } else {
        [0.; 4]
    };
    Routing {
        crossfader,
        gain_db,
        stems: [s0, s1],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routing_preserves_selected_parts_and_moves_before_channel_cleanup() {
        let mut previous = -1.;
        for step in 0..=100 {
            let a = 1. - step as f32 / 100.;
            let b = 1.;
            let parts = [[a, a * 0.5, 0., 0.], [0., b, b * 0.4, b]];
            let r = route(parts);
            assert!(r.crossfader >= previous);
            previous = r.crossfader;
            let cross = [
                ((1. - r.crossfader) / 2.).sqrt(),
                ((1. + r.crossfader) / 2.).sqrt(),
            ];
            for d in 0..2 {
                for s in 0..4 {
                    let heard = cross[d] * 10f32.powf(r.gain_db / 20.) * r.stems[d][s];
                    assert!((heard - parts[d][s]).abs() <= 0.01001);
                }
            }
            // The outgoing channel never has to close while the crossfader
            // still sends it to the master.
            assert!(r.gain_db >= -0.001);
        }
        assert_eq!(previous, 1.);
    }
}
