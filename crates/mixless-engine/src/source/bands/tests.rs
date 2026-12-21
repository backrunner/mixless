use super::*;

#[test]
fn exact_dc_and_symmetric_random_access_across_page_edges() {
    for rate in [44100, 48000, 96000, 192000] {
        let mut cache = Cache::new();
        cache.reset(rate);
        let mut pcm = vec![0.625; PAGE * 40 * 2];
        let center = PAGE * 19;
        pcm[center * 2 + 1] = 1.;
        for d in 0..1024 {
            let a = cache.get(2, &pcm, center + d);
            let b = cache.get(2, &pcm, center - d);
            assert_eq!(a, b);
            assert_eq!(a[0][0], 0.625);
            assert_eq!(a[1][0], 0.625);
        }
        cache.reset(rate);
        assert_eq!(cache.get(2, &[0.3, 0.2], 0), [[0.3, 0.2]; 2]);
    }
}
#[test]
fn crossovers_split_without_time_shift() {
    let sr = 48000.;
    let mut cache = Cache::new();
    for (lane, hz) in [150., 2000.].into_iter().enumerate() {
        cache.reset(sr as u32);
        let pcm: Vec<_> = (0..4096)
            .flat_map(|i| {
                let x = (std::f32::consts::TAU * hz * (i as f32 - 2048.) / sr).cos();
                [x, -x]
            })
            .collect();
        let f = cache.get(1, &pcm, 2048)[lane];
        assert!((f[0] - 0.5).abs() < 0.05);
        assert_eq!(f[0], -f[1]);
    }
}
#[test]
fn fixed_span_matches_per_lane_filtering_after_gain_and_source_changes() {
    let mut eq = StemEq::new(48000.);
    let mut seed = 1u32;
    for rate in [44100, 48000, 96000, 192000] {
        for frames in [1, PAGE - 1, PAGE * 67 + 3] {
            let lanes: [Vec<f32>; 6] = std::array::from_fn(|_| {
                (0..2 * frames)
                    .map(|_| {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        (seed as i32) as f32 / i32::MAX as f32
                    })
                    .collect()
            });
            let pcm = lanes.each_ref().map(Vec::as_slice);
            eq.invalidate(rate);
            // Vary only the second crossover on the same cached range,
            // then return to the first setting and cross a cache wrap.
            let mut gains = std::array::from_fn(|i| [i as f32 * 0.23 - 0.8, 0.7 - i as f32 * 0.19]);
            for (first, value) in [(0, 0.3), (0, 0.), (0, 0.3), (PAGE - 3, -0.7), (0, 0.3)] {
                if first >= frames {
                    continue;
                }
                gains[4][1] = value;
                let mut span = vec![0.125; 2 * (frames - first)];
                eq.correct_span(&pcm, first, &gains, &mut span);
                for (i, got) in span.as_chunks::<2>().0.iter().enumerate() {
                    let mut sample = [0.125; 2];
                    for lane in [2, 0, 1, 3, 4, 5] {
                        eq.correction(lane, pcm[lane], first + i, gains[lane], &mut sample);
                    }
                    for ch in 0..2 {
                        assert!((got[ch] - sample[ch]).abs() < 1e-6);
                    }
                }
            }
        }
    }
}

#[test]
fn paired_sums_match_four_box_passes_on_short_and_wide_pages() {
    let mut seed = 41_u32;
    for width in [1, 2, 3, 7, 8, 31, 94, 102, 204, 408, MAX_WIDTH] {
        for n in [1, PAGE, MAX_PAGE] {
            let mut work = (0..n + 4 * (width - 1))
                .map(|_| {
                    std::array::from_fn(|_| {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        f64::from(seed as i32) / f64::from(i32::MAX)
                    })
                })
                .collect::<Vec<[f64; 2]>>();
            let mut expected = work.clone();
            for _ in 0..4 {
                let mut sum = [0.; 2];
                let mut next = Vec::new();
                for x in &expected[..width] {
                    sum[0] += x[0];
                    sum[1] += x[1];
                }
                next.push(sum);
                for (a, b) in expected.iter().zip(&expected[width..]) {
                    sum[0] += b[0] - a[0];
                    sum[1] += b[1] - a[1];
                    next.push(sum);
                }
                expected = next;
            }
            let paired = two_boxes(two_boxes(&mut work, width), width);
            assert_eq!(paired, expected.as_slice(), "width {width}, n {n}");
        }
    }
}

#[test]
fn adjacent_mixed_pages_match_fresh_reads_after_edges_gain_changes_and_seeks() {
    let mut cache = Cache::new();
    let mut cold = Cache::new();
    let mut seed = 0x65f5ace7_u32;
    for rate in [44100, 48000, 96000, 176400, 192000, 384000, 768000] {
        cache.reset(rate);
        let n = cache.mixed_size;
        for len in [2 * n + 1, 3 * n - 3] {
            let audio: [Vec<_>; 6] = std::array::from_fn(|_| {
                (0..2 * len)
                    .map(|_| {
                        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                        (seed as i32) as f32 / i32::MAX as f32
                    })
                    .collect()
            });
            let pcm = audio.each_ref().map(Vec::as_slice);
            let mut gains =
                std::array::from_fn(|i| [0.13 * i as f32 - 0.6, 0.19 * i as f32 - 0.17]);
            // Compare the dense pass directly with the original lane order.
            for last in [0.31, 0., -0.31] {
                gains[5][0] = last;
                let mut out = vec![[0.; 2]; len - 2];
                weighted_input(&mut out, &pcm, 1, gains.map(|g| f64::from(g[0])));
                for (i, &value) in out.as_flattened().iter().enumerate() {
                    let mut expected = 0.;
                    for lane in 0..6 {
                        expected += f64::from(pcm[lane][i + 2]) * f64::from(gains[lane][0]);
                    }
                    assert_eq!(value.to_bits(), expected.to_bits());
                }
            }
            cache.reset(rate);
            // A sequential read can reuse the unfiltered overlap. A changed
            // band, a backward seek or a new recording must never reuse it.
            for (page, gain) in [
                (0, 0.5),
                (1, 0.5),
                (2, 0.5),
                (0, 0.2),
                (1, -0.2),
                (2, -0.2),
                (1, 0.),
                (0, 0.5),
            ] {
                gains[0][0] = gain;
                cold.reset(rate);
                let fresh = cold.mixed_page(&pcm, page * n, &gains);
                let reused = cache.mixed_page(&pcm, page * n, &gains);
                for (a, b) in fresh.iter().zip(reused) {
                    assert_eq!(a.map(f32::to_bits), b.map(f32::to_bits));
                }
            }
        }
    }
}
