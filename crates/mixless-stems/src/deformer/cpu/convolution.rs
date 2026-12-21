use super::{invalid, kernels, len, Array, Layer, Result, Tensor};

// Materialize only a small panel of patches. The decoder's largest activation
// would otherwise have to coexist with a full im2col copy of the input.
const PANEL: usize = 256;

impl Array {
    pub(super) fn temporal(&self, p: &Layer<Self>, pad: i32, groups: i32) -> Result<Self> {
        let &[n, t, c] = self.shape() else {
            return Err(invalid());
        };
        let &[out, input, k] = p.w.shape() else {
            return Err(invalid());
        };
        if groups == 1 {
            if k == 1 && pad == 0 {
                return self.linear(&Layer {
                    w: p.w.reshape(&[out, input])?,
                    b: p.b.clone(),
                });
            }
            let layer = Layer {
                w: p.w.reshape(&[out, input, 1, k])?,
                b: p.b.clone(),
            };
            return self
                .reshape(&[n, 1, t, c])?
                .spatial(&layer, 1, [0, 0, pad])?
                .reshape(&[n, t + pad * 2 - k + 1, out]);
        }
        if (groups, out, input, k, pad) != (c, c, 1, 3, 1) || p.b.values().len() != c as usize {
            return Err(invalid());
        }
        let weights = p.w.transpose(&[2, 1, 0])?;
        let c = c as usize;
        let size = t as usize * c;
        let mut data = vec![0.; self.values().len()];
        for (x, y) in self
            .values()
            .chunks_exact(size)
            .zip(data.chunks_exact_mut(size))
        {
            for (i, row) in y.chunks_exact_mut(c).enumerate() {
                row.copy_from_slice(p.b.values());
                for (j, w) in weights.values().chunks_exact(c).enumerate() {
                    if i + j == 0 || i + j > t as usize {
                        continue;
                    }
                    let start = (i + j - 1) * c;
                    for ((v, &a), &b) in row.iter_mut().zip(&x[start..start + c]).zip(w) {
                        *v += a * b;
                    }
                }
            }
        }
        Ok(Self::new(self.dims.clone(), data))
    }

    pub(super) fn spatial(
        &self,
        p: &Layer<Self>,
        stride: i32,
        [left, right, time]: [i32; 3],
    ) -> Result<Self> {
        let &[batch, f, t, c] = self.shape() else {
            return Err(invalid());
        };
        let &[out, input, k, r] = p.w.shape() else {
            return Err(invalid());
        };
        if input != c
            || p.b.values().len() != out as usize
            || stride < 1
            || left < 0
            || right < 0
            || time < 0
            || f + left + right < k
            || t + 2 * time < r
        {
            return Err(invalid());
        }
        let height = (f + left + right - k) / stride + 1;
        let width = t + 2 * time - r + 1;
        let dims = vec![batch, height, width, out];
        let mut data = vec![0.; len(&dims)];
        let weights = p.w.transpose(&[0, 2, 3, 1])?;
        let depth = (k * r * c) as usize;
        let mut panel = vec![0.; PANEL * depth];
        let x = self.values();
        for (block, y) in data.chunks_mut(PANEL * out as usize).enumerate() {
            let count = y.len() / out as usize;
            let panel = &mut panel[..count * depth];
            for (i, patch) in panel.chunks_exact_mut(depth).enumerate() {
                let row = (block * PANEL + i) as i32;
                let n = row / (width * height);
                let freq = (row / width % height) * stride - left;
                let start = row % width - time;
                // A whole time interval is contiguous including all channels.
                for (j, dst) in patch.chunks_exact_mut((r * c) as usize).enumerate() {
                    let bin = freq + j as i32;
                    if !(0..f).contains(&bin) {
                        dst.fill(0.);
                        continue;
                    }
                    let first = start.max(0);
                    let last = (start + r).min(t);
                    if first != start || last != start + r {
                        dst.fill(0.);
                    }
                    if last <= first {
                        continue;
                    }
                    let offset = (((n * f + bin) * t + first) * c) as usize;
                    let count = ((last - first) * c) as usize;
                    let from = ((first - start) * c) as usize;
                    dst[from..from + count].copy_from_slice(&x[offset..offset + count]);
                }
            }
            kernels::product(panel, weights.values(), y, depth, true);
        }
        kernels::bias(&mut data, p.b.values());
        Ok(Self::new(dims, data))
    }

    pub(super) fn deconvolve(&self, p: &Layer<Self>, stride: i32) -> Result<Self> {
        let &[batch, f, t, c] = self.shape() else {
            return Err(invalid());
        };
        let &[input, out, k, 1] = p.w.shape() else {
            return Err(invalid());
        };
        if input != c || p.b.values().len() != out as usize || stride < 1 {
            return Err(invalid());
        }
        let height = (f - 1) * stride + k;
        let dims = vec![batch, height, t, out];
        let mut data = vec![0.; len(&dims)];
        let weights = p.w.transpose(&[2, 1, 0, 3])?;
        let size = (t * out) as usize;
        let mut panel = vec![0.; size * k as usize];
        for (i, x) in self.values().chunks_exact((t * c) as usize).enumerate() {
            kernels::product(x, weights.values(), &mut panel, c as usize, true);
            let first =
                (i / f as usize * height as usize + i % f as usize * stride as usize) * size;
            let target = &mut data[first..first + k as usize * size];
            for (j, row) in panel.chunks_exact((k * out) as usize).enumerate() {
                for (dst, src) in target
                    .chunks_exact_mut(size)
                    .zip(row.chunks_exact(out as usize))
                {
                    for (y, &v) in dst[j * out as usize..(j + 1) * out as usize]
                        .iter_mut()
                        .zip(src)
                    {
                        *y += v;
                    }
                }
            }
        }
        kernels::bias(&mut data, p.b.values());
        Ok(Self::new(dims, data))
    }
}
