//! Execution graph for both pinned DeFormer checkpoints. Dimensions are channels last.
//! Each time/frequency attention sees every source. We only prune independent
//! output heads, after the last joint layer. Tiling never splits a sequence.
use crate::{check, Error, Result};

const BANDS: [[i32; 3]; 2] = [[359, 803, 887], [108, 242, 266]];
const STRIDES: [i32; 3] = [1, 4, 16];
pub(super) const HEADS: [usize; 6] = [0, 1, 2, 3, 8, 10]; // drums, bass, vocals, piano, keys, sfx
const F: i32 = 186;
const T: i32 = 174;
const S: i32 = 12;

pub(super) struct Layer<A> {
    pub w: A,
    pub b: A,
}
pub(super) struct Mixer<A> {
    pub norm: Layer<A>,
    pub expand: Layer<A>,
    pub depthwise: Layer<A>,
    pub hidden: Layer<A>,
    pub project: Layer<A>,
}
pub(super) struct Band<A> {
    pub filter: Layer<A>,
    pub mixers: Vec<Mixer<A>>,
}
pub(super) struct Encoder<A> {
    pub bands: Vec<Band<A>>,
    pub merge: Layer<A>,
}
pub(super) struct Rotary<A> {
    pub cos: A,
    pub sin: A,
}
pub(super) struct Attention<A> {
    pub norm: Layer<A>,
    pub qkv: Layer<A>,
    pub out: Layer<A>,
    pub q_scale: A,
    pub k_scale: A,
}
pub(super) struct Feed<A> {
    pub norm: Layer<A>,
    pub up: Layer<A>,
    pub down: Layer<A>,
}
pub(super) struct Block<A> {
    pub time: Attention<A>,
    pub freq: Attention<A>,
    pub feed: Feed<A>,
}
pub(super) struct Fusion<A> {
    pub attention: Attention<A>,
    pub feed: Feed<A>,
    pub merge: Layer<A>,
}

pub(super) struct FinalFreq<A> {
    pub q: Layer<A>,
    pub kv: Layer<A>,
    pub rot_q: Rotary<A>,
}

pub(super) struct Network<A: Tensor> {
    pub encoders: [Encoder<A>; 2],
    pub embed: A,
    pub scale: A,
    pub shift: A,
    pub expand: Layer<A>,
    pub blocks: Vec<Block<A>>,
    pub final_freq: FinalFreq<A>,
    pub contract: Layer<A>,
    pub fusions: [Fusion<A>; 2],
    pub shared: Vec<Layer<A>>,
    pub decoders: Vec<Vec<Layer<A>>>,
    pub time: Rotary<A>,
    pub freq: Rotary<A>,
    pub pair: Rotary<A>,
    pub device: A::Device,
}

pub(super) trait Tensor: Sized {
    type Device;
    const JOINT_TILE: i32;
    const FUSION_TILE: i32;
    fn joint_tile(&self) -> i32 {
        Self::JOINT_TILE
    }
    fn fusion_tile(&self) -> i32 {
        Self::FUSION_TILE
    }
    fn upload(device: &Self::Device, data: &[f32], shape: &[i32]) -> Result<Self>;
    fn prepare_linear(w: Self) -> Result<Self> {
        Ok(w)
    }
    fn prepare_conv1(w: Self) -> Result<Self> {
        Ok(w)
    }
    fn prepare_conv2(w: Self, _transpose: bool) -> Result<Self> {
        Ok(w)
    }
    fn shape(&self) -> &[i32];
    fn eval(&self, wait: bool) -> Result<()>;
    fn download(&self) -> Result<Vec<f32>>;
    fn reshape(&self, shape: &[i32]) -> Result<Self>;
    fn transpose(&self, axes: &[i32]) -> Result<Self>;
    fn broadcast_to(&self, shape: &[i32]) -> Result<Self> {
        let mut items = Vec::with_capacity(shape[0] as usize);
        for _ in 0..shape[0] {
            items.push(self.reshape(self.shape())?);
        }
        Self::join(&items, 0)
    }
    fn range(&self, axis: usize, start: i32, len: i32) -> Result<Self>;
    fn join(items: &[Self], axis: i32) -> Result<Self>;
    fn add(&self, b: &Self) -> Result<Self>;
    fn mul(&self, b: &Self) -> Result<Self>;
    fn gelu(&self) -> Result<Self>;
    fn silu(&self) -> Result<Self>;
    fn glu(&self) -> Result<Self>;
    fn norm(&self, weights: &Layer<Self>, group: bool) -> Result<Self>;
    fn norm_silu(&self, weights: &Layer<Self>, group: bool) -> Result<Self> {
        self.norm(weights, group)?.silu()
    }
    fn linear(&self, weights: &Layer<Self>) -> Result<Self>;
    fn linear_gelu(&self, weights: &Layer<Self>) -> Result<Self> {
        self.linear(weights)?.gelu()
    }
    fn linear_add(&self, weights: &Layer<Self>, residual: &Self) -> Result<Self> {
        residual.add(&self.linear(weights)?)
    }
    /// Gather slice `start..start+len` along axis 2 of `[D0, S, D2, C]`, transpose
    /// to `[len, S*D0, C]`, and return both `(x_tile, LayerNorm(x_tile))`.
    fn gather_transpose_norm(
        &self,
        start: i32,
        len: i32,
        norm: &Layer<Self>,
    ) -> Result<(Self, Self)> {
        let &[d0, s, _, c] = self.shape() else {
            return Err(Error::Model("Invalid tensor shape for transpose".into()));
        };
        let x = self
            .transpose(&[2, 1, 0, 3])?
            .range(0, start, len)?
            .reshape(&[len, s * d0, c])?;
        let n = x.norm(norm, false)?;
        Ok((x, n))
    }
    /// Gather slice `start..start+len` along axis 2 of `[D0, 12, D2, C]` for
    /// final-block 6/12 pre-QKV pruning, returning `(x_kept, norm_kept, norm_full)`.
    fn gather_transpose_norm_heads(
        &self,
        start: i32,
        len: i32,
        norm: &Layer<Self>,
    ) -> Result<(Self, Self, Self)> {
        let &[d0, s, _, c] = self.shape() else {
            return Err(Error::Model("Invalid tensor shape for transpose".into()));
        };
        let (x_full, n_full) = self.gather_transpose_norm(start, len, norm)?;
        let x4 = x_full.reshape(&[len, s, d0, c])?;
        let n4 = n_full.reshape(&[len, s, d0, c])?;
        let x_kept = Self::join(
            &HEADS
                .iter()
                .map(|&h| x4.range(1, h as i32, 1))
                .collect::<Result<Vec<_>>>()?,
            1,
        )?
        .reshape(&[len, HEADS.len() as i32 * d0, c])?;
        let n_kept = Self::join(
            &HEADS
                .iter()
                .map(|&h| n4.range(1, h as i32, 1))
                .collect::<Result<Vec<_>>>()?,
            1,
        )?
        .reshape(&[len, HEADS.len() as i32 * d0, c])?;
        Ok((x_kept, n_kept, n_full))
    }
    /// Assemble slice `start..start+len` of paired `[x, skip]` along axis 2 of
    /// `x: [B, F_stage, T, C]` and `skip: [1, F_stage, T, C]` into
    /// `(x_tile [len, 2*T, C], LayerNorm(x_tile))`.
    fn fusion_pair_norm(
        &self,
        skip: &Self,
        start: i32,
        len: i32,
        norm: &Layer<Self>,
    ) -> Result<(Self, Self)> {
        let &[b, f_st, t, c] = self.shape() else {
            return Err(Error::Model("Invalid fusion shape".into()));
        };
        let skip_b = skip.broadcast_to(&[b, f_st, t, c])?;
        let pairs = Self::join(&[self.range(0, 0, b)?, skip_b], 2)?.reshape(&[-1, t * 2, c])?;
        let x = pairs.range(0, start, len)?;
        let n = x.norm(norm, false)?;
        Ok((x, n))
    }
    fn conv1(&self, weights: &Layer<Self>, pad: i32, groups: i32) -> Result<Self>;
    fn conv1_add(&self, weights: &Layer<Self>, residual: &Self) -> Result<Self> {
        residual.add(&self.conv1(weights, 0, 1)?)
    }
    fn conv2(
        &self,
        weights: &Layer<Self>,
        stride: i32,
        padding: [i32; 3],
        transpose: bool,
    ) -> Result<Self>;
    fn attend(&self, weights: &Attention<Self>, rot: &Rotary<Self>) -> Result<Self>;
    /// Rectangular final-block attention: K/V span all `sources`, while Q and output
    /// keep only `heads` (mathematically identical to running full attention and slicing).
    #[cfg(test)]
    fn attend_heads(
        &self,
        weights: &Attention<Self>,
        rot: &Rotary<Self>,
        sources: i32,
        heads: &[usize],
    ) -> Result<Self> {
        let y = self.attend(weights, rot)?;
        let &[b, n, c] = y.shape() else {
            return Err(Error::Model("Invalid attention output shape".into()));
        };
        let span = n / sources;
        let y4 = y.reshape(&[b, sources, span, c])?;
        let parts = heads
            .iter()
            .map(|&h| y4.range(1, h as i32, 1))
            .collect::<Result<Vec<_>>>()?;
        Self::join(&parts, 1)?.reshape(&[b, heads.len() as i32 * span, c])
    }
    /// Pre-pruned rectangular attention: `self` is `q_raw [B, NQ, C]` for kept
    /// heads only, and `kv` is `kv_raw [B, NK, 2*C]` across all 12 sources.
    fn attend_pruned(
        &self,
        kv: &Self,
        weights: &Attention<Self>,
        rot_q: &Rotary<Self>,
        rot_kv: &Rotary<Self>,
    ) -> Result<Self>;
}

impl<A: Tensor> Encoder<A> {
    fn run(&self, x: &A, stage: usize, active: &dyn Fn() -> bool) -> Result<(A, A)> {
        let mut branches = Vec::with_capacity(self.bands.len());
        let mut start = 0;
        const KERNELS: [i32; 3] = [3, 4, 16];
        for (i, band) in self.bands.iter().enumerate() {
            check(&active)?;
            let width = BANDS[stage][i];
            let stride = STRIDES[i];
            let kernel = KERNELS[i];
            let n = width.div_euclid(stride) + i32::from(width % stride != 0);
            let pad = (n - 1) * stride + kernel - width;
            let c = band.filter.b.shape()[0];
            let mut h = x
                .range(1, start, width)?
                .conv2(&band.filter, stride, [pad / 2, pad - pad / 2, 0], false)?
                .reshape(&[n, T, c])?;
            start += width;
            for mixer in &band.mixers {
                h = h
                    .norm(&mixer.norm, true)?
                    .conv1(&mixer.expand, 1, 1)?
                    .glu()?
                    .conv1(&mixer.depthwise, 1, c / 4)?
                    .norm_silu(&mixer.hidden, true)?
                    .conv1_add(&mixer.project, &h)?;
            }
            let y = h.gelu()?.reshape(&[1, n, T, c])?;
            branches.push(y);
        }
        let skip = A::join(&branches, 1)?;
        let out = skip.conv2(&self.merge, 1, [1, 1, 1], false)?;
        out.eval(false)?;
        Ok((out, skip))
    }
}

impl<A: Tensor> Attention<A> {
    fn run(&self, x: &A, rot: &Rotary<A>) -> Result<A> {
        let x_norm = x.norm(&self.norm, false)?;
        self.run_normed(x, &x_norm, rot)
    }

    fn run_normed(&self, x: &A, x_norm: &A, rot: &Rotary<A>) -> Result<A> {
        x_norm
            .linear(&self.qkv)?
            .attend(self, rot)?
            .linear_add(&self.out, x)
    }

    fn run_pruned(
        &self,
        final_freq: &FinalFreq<A>,
        x_kept: &A,
        n_kept: &A,
        n_full: &A,
        rot_kv: &Rotary<A>,
    ) -> Result<A> {
        let q = n_kept.linear(&final_freq.q)?;
        let kv = n_full.linear(&final_freq.kv)?;
        q.attend_pruned(&kv, self, &final_freq.rot_q, rot_kv)?
            .linear_add(&self.out, x_kept)
    }
}
impl<A: Tensor> Feed<A> {
    fn run(&self, x: &A) -> Result<A> {
        x.norm(&self.norm, false)?
            .linear_gelu(&self.up)?
            .linear_add(&self.down, x)
    }
}

fn finish_tiles<A: Tensor>(x: Option<A>, mut out: Vec<A>) -> Result<A> {
    // Wait for the trailing tile before releasing `x` so `x`'s 569 MiB Metal
    // buffer returns to MLX's pool immediately before `A::join` allocates `y`.
    if let Some(last) = out.last() {
        last.eval(true)?;
    }
    drop(x);
    if out.len() == 1 {
        Ok(out.pop().unwrap())
    } else {
        let y = A::join(&out, 0)?;
        drop(out);
        // Submit concat asynchronously so the GPU copies while the CPU
        // immediately encodes the first tiles of the next layer.
        y.eval(false)?;
        Ok(y)
    }
}

// Rolling 2-tile async window keeps the GPU continuously fed without gaps
// while bounding transient activation memory and cancellation latency.
fn tiled<A: Tensor>(
    x: A,
    rows: i32,
    active: &dyn Fn() -> bool,
    run: impl Fn(A) -> Result<A>,
) -> Result<A> {
    let n = x.shape()[0];
    let mut out: Vec<A> = Vec::with_capacity(((n + rows - 1) / rows) as usize);
    for i in (0..n).step_by(rows as usize) {
        if !active() {
            if let Some(prev) = out.last() {
                prev.eval(true)?;
            }
            return Err(Error::Cancelled);
        }
        let tile = run(x.range(0, i, rows.min(n - i))?)?;
        tile.eval(false)?;
        if out.len() >= 2 {
            out[out.len() - 2].eval(true)?;
        }
        out.push(tile);
    }
    finish_tiles(Some(x), out)
}

/// Tiled pass directly over axis 2 of contiguous `[D0, S, D2, C]` using fused
/// gather-transpose + LayerNorm, avoiding full-tensor transpose copies.
fn tiled_transposed<A: Tensor>(
    x: A,
    rows: i32,
    norm: &Layer<A>,
    active: &dyn Fn() -> bool,
    run: impl Fn(A, A) -> Result<A>,
) -> Result<A> {
    let n = x.shape()[2];
    let mut out: Vec<A> = Vec::with_capacity(((n + rows - 1) / rows) as usize);
    for i in (0..n).step_by(rows as usize) {
        if !active() {
            if let Some(prev) = out.last() {
                prev.eval(true)?;
            }
            return Err(Error::Cancelled);
        }
        let (x_tile, x_norm) = x.gather_transpose_norm(i, rows.min(n - i), norm)?;
        let tile = run(x_tile, x_norm)?;
        tile.eval(false)?;
        if out.len() >= 2 {
            out[out.len() - 2].eval(true)?;
        }
        out.push(tile);
    }
    finish_tiles(Some(x), out)
}

fn tiled_final_freq<A: Tensor>(
    x: A,
    rows: i32,
    norm: &Layer<A>,
    active: &dyn Fn() -> bool,
    run: impl Fn(A, A, A) -> Result<A>,
) -> Result<A> {
    let n = x.shape()[2];
    let mut out: Vec<A> = Vec::with_capacity(((n + rows - 1) / rows) as usize);
    for i in (0..n).step_by(rows as usize) {
        if !active() {
            if let Some(prev) = out.last() {
                prev.eval(true)?;
            }
            return Err(Error::Cancelled);
        }
        let (x_kept, n_kept, n_full) = x.gather_transpose_norm_heads(i, rows.min(n - i), norm)?;
        let tile = run(x_kept, n_kept, n_full)?;
        tile.eval(false)?;
        if out.len() >= 2 {
            out[out.len() - 2].eval(true)?;
        }
        out.push(tile);
    }
    finish_tiles(Some(x), out)
}

fn upsample<A: Tensor>(x: &A, layers: &[Layer<A>], stage: usize) -> Result<A> {
    let mut start = 0;
    let mut parts = Vec::with_capacity(layers.len());
    for (i, layer) in layers.iter().enumerate() {
        let width = BANDS[stage][i];
        let stride = STRIDES[i];
        let n = (width + stride - 1) / stride;
        let y = x.range(1, start, n)?.conv2(layer, stride, [0; 3], true)?;
        parts.push(y.range(1, (y.shape()[1] - width) / 2, width)?);
        start += n;
    }
    A::join(&parts, 1)
}

impl<A: Tensor> Fusion<A> {
    fn run(&self, x: A, skip: &A, rot: &Rotary<A>, active: &dyn Fn() -> bool) -> Result<A> {
        let shape = x.shape().to_vec();
        let n = shape[0] * shape[1];
        let c = shape[3];
        let tile_rows = x.fusion_tile();
        let mut out: Vec<A> = Vec::with_capacity(((n + tile_rows - 1) / tile_rows) as usize);
        for i in (0..n).step_by(tile_rows as usize) {
            if !active() {
                if let Some(prev) = out.last() {
                    prev.eval(true)?;
                }
                return Err(Error::Cancelled);
            }
            let (x_tile, x_norm) =
                x.fusion_pair_norm(skip, i, tile_rows.min(n - i), &self.attention.norm)?;
            let tile = self
                .feed
                .run(&self.attention.run_normed(&x_tile, &x_norm, rot)?)?
                .reshape(&[-1, 2, T, c])?
                .transpose(&[0, 2, 1, 3])?
                .reshape(&[-1, T, 2 * c])?
                .linear(&self.merge)?;
            tile.eval(false)?;
            if out.len() >= 2 {
                out[out.len() - 2].eval(true)?;
            }
            out.push(tile);
        }
        finish_tiles(Some(x), out)?.reshape(&shape)
    }
}

impl<A: Tensor> Network<A> {
    fn joint(&self, x: A, active: &dyn Fn() -> bool) -> Result<A> {
        let c = self.embed.shape()[3];
        // Materialize directly in [F, S, T, c] so block 0 skips a full 569 MiB transpose.
        let mut h = x
            .linear(&self.expand)?
            .reshape(&[F, T, S, c])?
            .transpose(&[0, 2, 1, 3])?
            .add(&self.embed)?;
        drop(x);
        h.eval(false)?;
        let last_block = self.blocks.len() - 1;
        for (idx, block) in self.blocks.iter().enumerate() {
            let tile_rows = h.joint_tile();
            if idx == 0 {
                // First block starts directly in contiguous [F, S, T, c].
                h = tiled(h, tile_rows, active, |tile| {
                    let sequence = tile.reshape(&[-1, S * T, c])?;
                    block.time.run(&sequence, &self.time)
                })?;
            } else {
                // Subsequent blocks receive contiguous [T, S, F, c] from previous freq+feed.
                h = tiled_transposed(h, tile_rows, &block.time.norm, active, |x_t, x_n| {
                    block.time.run_normed(&x_t, &x_n, &self.time)
                })?;
            }
            // h is contiguous [F, S*T, c]; view as [F, S, T, c] for fused gather-transpose + LN.
            h = h.reshape(&[F, S, T, c])?;
            if idx == last_block {
                // Exact zero-loss final-block pre-QKV pruning: K/V project all 12 sources,
                // while Q, freq.out and feed only compute the 6 kept output heads.
                h = tiled_final_freq(h, tile_rows, &block.freq.norm, active, |x_k, n_k, n_all| {
                    block.feed.run(&block.freq.run_pruned(
                        &self.final_freq,
                        &x_k,
                        &n_k,
                        &n_all,
                        &self.freq,
                    )?)
                })?
                .reshape(&[T, HEADS.len() as i32, F, c])?;
            } else {
                h = tiled_transposed(h, tile_rows, &block.freq.norm, active, |x_t, x_n| {
                    block
                        .feed
                        .run(&block.freq.run_normed(&x_t, &x_n, &self.freq)?)
                })?
                .reshape(&[T, S, F, c])?;
            }
        }
        // h is already [T, 6, F, c] in HEADS order; restore [6, F, T, c].
        let h = h.transpose(&[1, 2, 0, 3])?.linear(&self.contract)?;
        let z = h.mul(&self.scale)?.add(&self.shift)?;
        z.eval(false)?;
        Ok(z)
    }

    pub(super) fn predict(&self, spectrum: &[f32], active: &dyn Fn() -> bool) -> Result<Vec<f32>> {
        let x = A::upload(&self.device, spectrum, &[1, 2049, T, 4])?;
        let (lo, skip0) = self.encoders[0].run(&x, 0, active)?;
        drop(x);
        let (hi, skip1) = self.encoders[1].run(&lo, 1, active)?;
        drop(lo);
        let latent = self.joint(hi, active)?;
        let h = self.fusions[0].run(latent, &skip1, &self.pair, active)?;
        drop(skip1);
        let h = upsample(&h, &self.shared, 1)?;
        h.eval(false)?;
        let h = self.fusions[1].run(h, &skip0, &self.pair, active)?;
        drop(skip0);
        let mut heads = Vec::with_capacity(HEADS.len());
        for i in 0..HEADS.len() {
            let y = upsample(&h.range(0, i as i32, 1)?, &self.decoders[i], 0)?;
            if y.shape() != [1, 2049, T, 4] {
                return Err(Error::Model("Invalid DeFormer output dimensions".into()));
            }
            heads.push(y);
        }
        drop(h);
        let all = A::join(&heads, 0)?;
        drop(heads);
        let result = all.download()?;
        if result.len() != HEADS.len() * spectrum.len() || !crate::spectral::all_finite(&result) {
            return Err(Error::Model("Invalid DeFormer output spectrum".into()));
        }
        Ok(result)
    }
}
