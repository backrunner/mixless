//! Row-major dense products and contiguous vector kernels. Scratch space
//! belongs to the worker; no provider or device is initialized on playback.

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn cblas_sgemm(
        order: i32,
        ta: i32,
        tb: i32,
        m: i32,
        n: i32,
        k: i32,
        alpha: f32,
        a: *const f32,
        lda: i32,
        b: *const f32,
        ldb: i32,
        beta: f32,
        c: *mut f32,
        ldc: i32,
    );
    fn vvexpf(y: *mut f32, x: *const f32, n: *const i32);
}

/// y = a (m,k) * b (k,n). Stored weights are (n,k); activations
/// passed as values to attention are already (k,n).
pub(super) fn product(a: &[f32], b: &[f32], y: &mut [f32], k: usize, transposed: bool) {
    let m = a.len() / k;
    let n = b.len() / k;
    assert!(
        m > 0
            && n > 0
            && m <= i32::MAX as usize
            && n <= i32::MAX as usize
            && k <= i32::MAX as usize
    );
    assert_eq!(a.len(), m * k);
    assert_eq!(b.len(), k * n);
    assert_eq!(y.len(), m * n);
    // SAFETY: Contiguous, dimension-checked inputs and a disjoint, writable
    // m*n output. In row-major CBLAS 101, 111, 112 denote row order,
    // no-transpose and transpose. All leading dimensions fit the LP64 ABI.
    #[cfg(target_os = "macos")]
    unsafe {
        cblas_sgemm(
            101,
            111,
            if transposed { 112 } else { 111 },
            m as i32,
            n as i32,
            k as i32,
            1.,
            a.as_ptr(),
            k as i32,
            b.as_ptr(),
            if transposed { k } else { n } as i32,
            0.,
            y.as_mut_ptr(),
            n as i32,
        );
    }
    // SAFETY: The same slice bounds hold for the portable implementation.
    // Strides are in elements, transposing B only exchanges its two strides.
    #[cfg(not(target_os = "macos"))]
    unsafe {
        let (rs, cs) = if transposed {
            (1, k as isize)
        } else {
            (n as isize, 1)
        };
        matrixmultiply::sgemm(
            m,
            k,
            n,
            1.,
            a.as_ptr(),
            k as isize,
            1,
            b.as_ptr(),
            rs,
            cs,
            0.,
            y.as_mut_ptr(),
            n as isize,
            1,
        );
    }
}

fn exp(values: &mut [f32]) {
    #[cfg(target_os = "macos")]
    {
        let n = i32::try_from(values.len()).expect("bounded CPU tiles");
        let ptr = values.as_mut_ptr();
        // SAFETY: vForce unary operations support an identical input and output.
        // The pointer stays live for exactly n elements during this call.
        unsafe { vvexpf(ptr, ptr, &n) }
    }
    #[cfg(not(target_os = "macos"))]
    for x in values {
        *x = x.exp();
    }
}

pub(super) fn bias(values: &mut [f32], b: &[f32]) {
    for row in values.chunks_exact_mut(b.len()) {
        for (x, &v) in row.iter_mut().zip(b) {
            *x += v;
        }
    }
}

pub(super) fn gelu(values: &mut [f32]) {
    // Normal CDF, Abramowitz and Stegun 26.2.17. Evaluate the exponential
    // in batches. The approximation error in CDF is below 8e-8 before rounding.
    let mut scratch = [0.; 4096];
    for row in values.chunks_mut(scratch.len()) {
        let e = &mut scratch[..row.len()];
        for (e, &x) in e.iter_mut().zip(row.iter()) {
            *e = -0.5 * x * x;
        }
        exp(e);
        for (x, &e) in row.iter_mut().zip(e.iter()) {
            let t = 1. / (1. + 0.231_641_9 * x.abs());
            let tail = 0.398_942_3
                * e
                * t
                * (0.319_381_54
                    + t * (-0.356_563_78
                        + t * (1.781_477_9 + t * (-1.821_255_9 + 1.330_274_5 * t))));
            *x *= if *x < 0. { tail } else { 1. - tail };
        }
    }
}

#[inline]
pub(super) fn sum(values: &[f32]) -> f32 {
    let mut partial = [0.; 8];
    let (blocks, tail) = values.as_chunks::<8>();
    for block in blocks {
        for j in 0..8 {
            partial[j] += block[j];
        }
    }
    partial.into_iter().sum::<f32>() + tail.iter().sum::<f32>()
}

pub(super) fn softmax(values: &mut [f32], width: usize) {
    for row in values.chunks_exact_mut(width) {
        let mut peak = f32::NEG_INFINITY;
        for &s in row.iter() {
            if s > peak {
                peak = s;
            }
        }
        for x in row {
            *x = (*x - peak) * 0.125;
        }
    }
    exp(values);
    for row in values.chunks_exact_mut(width) {
        let scale = 1. / sum(row);
        for x in row {
            *x *= scale;
        }
    }
}

pub(super) fn normalize(x: &[f32], y: &mut [f32], w: &[f32], b: &[f32]) {
    let mean = x.chunks(512).map(|v| sum(v) as f64).sum::<f64>() / x.len() as f64;
    let mean = mean as f32;
    for (&x, y) in x.iter().zip(y.iter_mut()) {
        *y = x - mean;
    }
    let mut ss = 0f64;
    for chunk in y.chunks(512) {
        let mut partial = [0.; 8];
        for (i, &v) in chunk.iter().enumerate() {
            partial[i & 7] += v * v;
        }
        ss += partial.into_iter().sum::<f32>() as f64;
    }
    let scale = (ss as f32 / x.len() as f32 + 1e-5).sqrt().recip();
    for row in y.chunks_exact_mut(w.len()) {
        for ((v, &w), &b) in row.iter_mut().zip(w).zip(b) {
            *v = *v * scale * w + b;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn attention_uses_stable_exponentials_and_correct_matrix_layout() {
        let mut out = [0.; 4];
        for (b, transpose) in [
            ([5., 6., 7., 8., 9., 10.], false),
            ([5., 7., 9., 6., 8., 10.], true),
        ] {
            product(&[1., 2., 3., 4., 5., 6.], &b, &mut out, 3, transpose);
            assert_eq!(out, [46., 52., 109., 124.]);
        }
        softmax(&mut [1000., -1000.], 2);
        out = [2000., 2000., -4000., -4008.];
        softmax(&mut out, 2);
        assert_eq!(out[0], 0.5);
        assert!((out[3] - 0.26894143).abs() < 1e-6);
    }
    #[test]
    fn cdf_matches_reference_values() {
        let mut x = [-8., -2., -1., 0., 1., 2., 8.];
        gelu(&mut x);
        for (value, expected) in
            x.into_iter()
                .zip([0., -0.04550026, -0.15865526, 0., 0.8413448, 1.9544997, 8.])
        {
            assert!((value - expected).abs() < 1e-6);
        }
    }
}
