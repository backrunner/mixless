//! Native FP32 fallback for hosts without Metal. The graph and checkpoint
//! are identical to MLX. Only the operations used by this fixed graph are
//! implemented. Every activation is contiguous, leading slices are views.
mod attention;
mod convolution;
mod kernels;

use super::graph::{Attention, Layer, Rotary, Tensor};
use crate::{Error, Result};
use std::sync::Arc;

#[derive(Clone)]
pub(super) struct Array {
    data: Arc<Vec<f32>>,
    start: usize,
    dims: Vec<i32>,
}

fn invalid() -> Error {
    Error::Model("Invalid DeFormer-M tensor dimensions".into())
}
fn len(shape: &[i32]) -> usize {
    shape.iter().map(|&n| n as usize).product()
}

impl Array {
    fn new(dims: Vec<i32>, data: Vec<f32>) -> Self {
        debug_assert_eq!(data.len(), len(&dims));
        Self {
            data: Arc::new(data),
            start: 0,
            dims,
        }
    }
    fn values(&self) -> &[f32] {
        &self.data[self.start..self.start + len(&self.dims)]
    }

    fn map(&self, f: impl Fn(f32) -> f32) -> Self {
        Self::new(
            self.dims.clone(),
            self.values().iter().map(|&x| f(x)).collect(),
        )
    }

    fn binary(&self, b: &Self, f: impl Fn(f32, f32) -> f32) -> Result<Self> {
        let mut out = Vec::with_capacity(self.values().len());
        if self.shape() == b.shape() {
            out.extend(self.values().iter().zip(b.values()).map(|(&x, &y)| f(x, y)));
        } else {
            // Embeddings ([1, S, 1, C] on [F, S, T, C]), scale and shift ([N, 1, 1, C] on [N, F, T, C]).
            let [d0, d1, d2, c] = self.shape() else {
                return Err(invalid());
            };
            if b.shape() == [*d0, 1, 1, *c] {
                for (batch, row) in self
                    .values()
                    .chunks_exact(len(&self.dims[1..]))
                    .zip(b.values().chunks_exact(*c as usize))
                {
                    for x in batch.chunks_exact(row.len()) {
                        out.extend(x.iter().zip(row).map(|(&x, &y)| f(x, y)));
                    }
                }
            } else if b.shape() == [1, *d1, 1, *c] {
                let st_span = (*d2 * *c) as usize;
                for frame in self.values().chunks_exact(len(&self.dims[1..])) {
                    for (src, row) in frame
                        .chunks_exact(st_span)
                        .zip(b.values().chunks_exact(*c as usize))
                    {
                        for x in src.chunks_exact(row.len()) {
                            out.extend(x.iter().zip(row).map(|(&x, &y)| f(x, y)));
                        }
                    }
                }
            } else {
                return Err(invalid());
            }
        }
        Ok(Self::new(self.dims.clone(), out))
    }
}

impl Tensor for Array {
    type Device = ();
    // Small batches bound both working memory and cancellation latency.
    const JOINT_TILE: i32 = 1;
    const FUSION_TILE: i32 = 4;
    fn upload(_: &(), data: &[f32], shape: &[i32]) -> Result<Self> {
        if data.len() != len(shape) {
            return Err(invalid());
        }
        Ok(Self::new(shape.to_vec(), data.to_vec()))
    }
    fn shape(&self) -> &[i32] {
        &self.dims
    }
    fn eval(&self, _wait: bool) -> Result<()> {
        Ok(())
    }
    fn download(&self) -> Result<Vec<f32>> {
        Ok(self.values().to_owned())
    }

    fn reshape(&self, shape: &[i32]) -> Result<Self> {
        let mut dims = shape.to_vec();
        let mut missing = None;
        let mut n = 1usize;
        for (i, &v) in shape.iter().enumerate() {
            match v {
                -1 if missing.is_none() => missing = Some(i),
                1.. => n = n.checked_mul(v as usize).ok_or_else(invalid)?,
                _ => return Err(invalid()),
            }
        }
        if let Some(i) = missing {
            dims[i] = (self.values().len() / n) as i32;
        }
        if len(&dims) != self.values().len() {
            return Err(invalid());
        }
        Ok(Self {
            dims,
            ..self.clone()
        })
    }
    fn transpose(&self, axes: &[i32]) -> Result<Self> {
        if axes.len() != self.dims.len() {
            return Err(invalid());
        }
        let mut strides = Vec::new();
        let mut dims = Vec::new();
        for (i, &axis) in axes.iter().enumerate() {
            let j = axis as usize;
            if j >= self.dims.len() || axes[..i].contains(&axis) {
                return Err(invalid());
            }
            dims.push(self.dims[j]);
            strides.push(len(&self.dims[j + 1..]));
        }
        let rank = axes
            .iter()
            .enumerate()
            .rfind(|&(i, &a)| i != a as usize)
            .map_or(0, |(i, _)| i + 1);
        if rank == 0 {
            return Ok(self.clone());
        }
        let block = len(&dims[rank..]);
        let values = self.values();
        let mut out = Vec::with_capacity(values.len());
        for i in 0..values.len() / block {
            let mut n = i;
            let mut from = 0;
            for k in (0..rank).rev() {
                let d = dims[k] as usize;
                from += n % d * strides[k];
                n /= d;
            }
            out.extend_from_slice(&values[from..from + block]);
        }
        Ok(Self::new(dims, out))
    }
    fn range(&self, axis: usize, start: i32, count: i32) -> Result<Self> {
        if axis >= self.dims.len() || count < 1 || start < 0 || count > self.dims[axis] - start {
            return Err(invalid());
        }
        let mut dims = self.dims.clone();
        dims[axis] = count;
        let width = len(&dims[axis + 1..]);
        let offset = start as usize * width;
        if axis == 0 {
            return Ok(Self {
                dims,
                start: self.start + offset,
                data: self.data.clone(),
            });
        }
        let mut out = Vec::with_capacity(len(&dims));
        for chunk in self.values().chunks_exact(len(&self.dims[axis..])) {
            out.extend_from_slice(&chunk[offset..offset + count as usize * width]);
        }
        Ok(Self::new(dims, out))
    }
    fn join(items: &[Self], axis: i32) -> Result<Self> {
        let axis = axis as usize;
        let first = items.first().ok_or_else(invalid)?;
        if axis >= first.dims.len() {
            return Err(invalid());
        }
        if items.len() == 1 {
            return Ok(first.clone());
        }
        let mut dims = first.dims.clone();
        dims[axis] = 0;
        for x in items {
            if x.dims.len() != dims.len()
                || x.dims[..axis] != dims[..axis]
                || x.dims[axis + 1..] != dims[axis + 1..]
            {
                return Err(invalid());
            }
            dims[axis] += x.dims[axis];
        }
        let mut out = Vec::with_capacity(len(&dims));
        for i in 0..len(&dims[..axis]) {
            for x in items {
                let n = len(&x.dims[axis..]);
                out.extend_from_slice(&x.values()[i * n..(i + 1) * n]);
            }
        }
        Ok(Self::new(dims, out))
    }
    fn add(&self, b: &Self) -> Result<Self> {
        self.binary(b, |x, y| x + y)
    }
    fn mul(&self, b: &Self) -> Result<Self> {
        self.binary(b, |x, y| x * y)
    }
    fn silu(&self) -> Result<Self> {
        Ok(self.map(|x| x / (1. + (-x).exp())))
    }
    fn gelu(&self) -> Result<Self> {
        let mut out = self.values().to_vec();
        kernels::gelu(&mut out);
        Ok(Self::new(self.dims.clone(), out))
    }
    fn glu(&self) -> Result<Self> {
        let [n, t, width] = self.shape() else {
            return Err(invalid());
        };
        if width % 2 != 0 {
            return Err(invalid());
        }
        let c = width / 2;
        let mut out = Vec::with_capacity(self.values().len() / 2);
        for row in self.values().chunks_exact(*width as usize) {
            let (x, g) = row.split_at(c as usize);
            out.extend(x.iter().zip(g).map(|(&x, &g)| x / (1. + (-g).exp())));
        }
        Ok(Self::new(vec![*n, *t, c], out))
    }
    fn norm(&self, p: &Layer<Self>, group: bool) -> Result<Self> {
        let c = *self.dims.last().ok_or_else(invalid)? as usize;
        if p.w.values().len() != c || p.b.values().len() != c {
            return Err(invalid());
        }
        let width = if group { len(&self.dims[1..]) } else { c };
        let mut out = vec![0.; self.values().len()];
        for (x, y) in self
            .values()
            .chunks_exact(width)
            .zip(out.chunks_exact_mut(width))
        {
            kernels::normalize(x, y, p.w.values(), p.b.values());
        }
        Ok(Self::new(self.dims.clone(), out))
    }
    fn linear(&self, p: &Layer<Self>) -> Result<Self> {
        let [out, input] = p.w.shape() else {
            return Err(invalid());
        };
        let mut dims = self.dims.clone();
        let width = dims.last_mut().ok_or_else(invalid)?;
        if *width != *input || p.b.values().len() != *out as usize {
            return Err(invalid());
        }
        *width = *out;
        let mut y = vec![0.; len(&dims)];
        kernels::product(self.values(), p.w.values(), &mut y, *input as usize, true);
        kernels::bias(&mut y, p.b.values());
        Ok(Self::new(dims, y))
    }
    fn conv1(&self, p: &Layer<Self>, pad: i32, groups: i32) -> Result<Self> {
        self.temporal(p, pad, groups)
    }
    fn conv2(&self, p: &Layer<Self>, stride: i32, pad: [i32; 3], transpose: bool) -> Result<Self> {
        if transpose {
            self.deconvolve(p, stride)
        } else {
            self.spatial(p, stride, pad)
        }
    }
    fn attend(&self, p: &Attention<Self>, rot: &Rotary<Self>) -> Result<Self> {
        self.attention(p, rot)
    }
    fn attend_pruned(
        &self,
        kv: &Self,
        p: &Attention<Self>,
        rot_q: &Rotary<Self>,
        rot_kv: &Rotary<Self>,
    ) -> Result<Self> {
        self.attention_pruned(kv, p, rot_q, rot_kv)
    }
}
