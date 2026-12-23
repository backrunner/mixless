use super::{invalid, kernels, Array, Attention, Result, Rotary, Tensor};

const HEAD: usize = 64;
const TILE: usize = 192;

fn rotate(x: &[f32], y: &mut [f32], w: &[f32], cos: &[f32], sin: &[f32]) {
    let mut partial = [0.; 8];
    for row in x.as_chunks::<8>().0 {
        for i in 0..8 {
            partial[i] += row[i] * row[i];
        }
    }
    let rms = (partial.iter().sum::<f32>() / HEAD as f32 + 1e-6)
        .sqrt()
        .recip();
    for i in 0..HEAD / 2 {
        let re = x[2 * i] * rms * w[2 * i];
        let im = x[2 * i + 1] * rms * w[2 * i + 1];
        y[2 * i] = re * cos[i] - im * sin[i];
        y[2 * i + 1] = im * cos[i] + re * sin[i];
    }
}

impl Array {
    pub(super) fn attention(&self, p: &Attention<Self>, rot: &Rotary<Self>) -> Result<Self> {
        let &[batch, tokens, width] = self.shape() else {
            return Err(invalid());
        };
        let n = tokens as usize;
        if width % (HEAD as i32 * 3) != 0
            || p.q_scale.values().len() != HEAD
            || p.k_scale.values().len() != HEAD
            || rot.cos.values().len() != n * (HEAD / 2)
            || rot.sin.values().len() != n * (HEAD / 2)
        {
            return Err(invalid());
        }
        let c = width as usize / 3;
        let mut data = vec![0.; batch as usize * n * c];
        let mut q = vec![0.; n * HEAD];
        let mut k = q.clone();
        let mut v = q.clone();
        let mut scores = vec![0.; TILE * n];
        let mut output = vec![0.; TILE * HEAD];
        for (input, target) in self
            .values()
            .chunks_exact(n * c * 3)
            .zip(data.chunks_exact_mut(n * c))
        {
            for head in (0..c).step_by(HEAD) {
                for (i, row) in input.chunks_exact(3 * c).enumerate() {
                    let from = i * HEAD;
                    let cos = &rot.cos.values()[from / 2..];
                    let sin = &rot.sin.values()[from / 2..];
                    rotate(
                        &row[head..head + HEAD],
                        &mut q[from..from + HEAD],
                        p.q_scale.values(),
                        cos,
                        sin,
                    );
                    rotate(
                        &row[c + head..c + head + HEAD],
                        &mut k[from..from + HEAD],
                        p.k_scale.values(),
                        cos,
                        sin,
                    );
                    v[from..from + HEAD].copy_from_slice(&row[2 * c + head..2 * c + head + HEAD]);
                }
                // Compute complete softmax rows without storing an n by n
                // matrix for every head or truncating the attention context.
                for start in (0..n).step_by(TILE) {
                    let rows = (n - start).min(TILE);
                    let scores = &mut scores[..rows * n];
                    let out = &mut output[..rows * HEAD];
                    kernels::product(
                        &q[start * HEAD..(start + rows) * HEAD],
                        &k,
                        scores,
                        HEAD,
                        true,
                    );
                    kernels::softmax(scores, n);
                    kernels::product(scores, &v, out, n, false);
                    for (y, z) in target[start * c..]
                        .chunks_exact_mut(c)
                        .zip(out.as_chunks::<HEAD>().0)
                    {
                        y[head..head + HEAD].copy_from_slice(z);
                    }
                }
            }
        }
        Ok(Self::new(vec![batch, tokens, c as i32], data))
    }

    pub(super) fn attention_pruned(
        &self,
        kv: &Self,
        p: &Attention<Self>,
        rot_q: &Rotary<Self>,
        rot_kv: &Rotary<Self>,
    ) -> Result<Self> {
        let (&[batch, nq_i, c_i], &[b_kv, nk_i, two_c_i]) = (self.shape(), kv.shape()) else {
            return Err(invalid());
        };
        let (nq, nk, c) = (nq_i as usize, nk_i as usize, c_i as usize);
        if batch != b_kv
            || c_i % HEAD as i32 != 0
            || two_c_i != 2 * c_i
            || p.q_scale.values().len() != HEAD
            || p.k_scale.values().len() != HEAD
            || rot_q.cos.values().len() != nq * (HEAD / 2)
            || rot_q.sin.values().len() != nq * (HEAD / 2)
            || rot_kv.cos.values().len() != nk * (HEAD / 2)
            || rot_kv.sin.values().len() != nk * (HEAD / 2)
        {
            return Err(invalid());
        }
        let mut data = vec![0.; batch as usize * nq * c];
        let mut q = vec![0.; nq * HEAD];
        let mut k = vec![0.; nk * HEAD];
        let mut v = vec![0.; nk * HEAD];
        let mut scores = vec![0.; TILE * nk];
        let mut output = vec![0.; TILE * HEAD];
        for ((q_in, kv_in), target) in self
            .values()
            .chunks_exact(nq * c)
            .zip(kv.values().chunks_exact(nk * 2 * c))
            .zip(data.chunks_exact_mut(nq * c))
        {
            for head in (0..c).step_by(HEAD) {
                for (i, row) in q_in.chunks_exact(c).enumerate() {
                    let from = i * HEAD;
                    rotate(
                        &row[head..head + HEAD],
                        &mut q[from..from + HEAD],
                        p.q_scale.values(),
                        &rot_q.cos.values()[from / 2..],
                        &rot_q.sin.values()[from / 2..],
                    );
                }
                for (i, row) in kv_in.chunks_exact(2 * c).enumerate() {
                    let from = i * HEAD;
                    rotate(
                        &row[head..head + HEAD],
                        &mut k[from..from + HEAD],
                        p.k_scale.values(),
                        &rot_kv.cos.values()[from / 2..],
                        &rot_kv.sin.values()[from / 2..],
                    );
                    v[from..from + HEAD].copy_from_slice(&row[c + head..c + head + HEAD]);
                }
                for start in (0..nq).step_by(TILE) {
                    let rows = (nq - start).min(TILE);
                    let scores = &mut scores[..rows * nk];
                    let out = &mut output[..rows * HEAD];
                    kernels::product(
                        &q[start * HEAD..(start + rows) * HEAD],
                        &k,
                        scores,
                        HEAD,
                        true,
                    );
                    kernels::softmax(scores, nk);
                    kernels::product(scores, &v, out, nk, false);
                    for (y, z) in target[start * c..]
                        .chunks_exact_mut(c)
                        .zip(out.as_chunks::<HEAD>().0)
                    {
                        y[head..head + HEAD].copy_from_slice(z);
                    }
                }
            }
        }
        Ok(Self::new(vec![batch, nq_i, c_i], data))
    }
}
