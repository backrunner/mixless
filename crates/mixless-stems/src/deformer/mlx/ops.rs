//! MLX implementations of the DeFormer primitives, backed by custom fused
//! Metal SIMD and Metal 4 NAX kernels where profitable.
use super::super::graph::{Attention, Layer, Rotary};
use super::kernels::TemplateArg;
use super::*;

// SAFETY: MLX handles and pointers referenced by each operation below
// outlive its call. No operation takes ownership of any of these arguments.
macro_rules! op {
    ($x:expr,$name:ident $(,$arg:expr)*) => {{
        let x=$x;
        x.op(|api,out,s|unsafe{(api.$name)(out,x.id,$($arg,)*s)})
    }};
}

impl Array {
    fn nax_linear_impl(
        &self,
        p: &Layer<Self>,
        do_gelu: bool,
        residual: Option<&Self>,
    ) -> Result<Self> {
        if let Some(int8) = self.ctx.fast_int8.borrow().as_ref() {
            if let Some(out) = int8.try_linear(self, p, do_gelu, residual)? {
                return Ok(out);
            }
        }
        let shape = self.shape();
        if shape.len() < 2 {
            return Err(failed());
        }
        let k = *shape.last().unwrap();
        let m: i32 = shape[..shape.len() - 1].iter().product();
        let n = p.b.shape()[0];
        let mut out_shape = shape.to_vec();
        *out_shape.last_mut().unwrap() = n;

        // Metal 4 NAX matmul2d excels on medium/large inner & outer dimensions.
        // Fall back cleanly when disabled or for tiny shapes.
        if self.ctx.use_nax.get() && m >= 16 && k >= 64 && n >= 64 {
            let (num_sg, bm, bn) = if m >= 128 && n >= 128 {
                (4, 64, 128)
            } else {
                (2, 32, 64)
            };
            let nt = num_sg * 32;
            let gx = ((n + bn - 1) / bn) * nt;
            let gy = (m + bm - 1) / bm;
            let a2d = if shape.len() == 2 {
                None
            } else {
                Some(self.reshape(&[m, k])?)
            };
            let a_ref = a2d.as_ref().unwrap_or(self);
            let res2d = match residual {
                Some(r) if r.shape().len() != 2 => Some(r.reshape(&[m, n])?),
                _ => None,
            };
            let res_arg = match (&res2d, residual) {
                (Some(r), _) => r,
                (None, Some(r)) => r,
                (None, None) => a_ref,
            };
            let mut outs = self.ctx.kernels.nax_linear.apply(
                &self.ctx,
                &[a_ref, &p.w, &p.b, res_arg],
                &[(&[m, n], self.ctx.dtype)],
                [gx, gy, 1],
                [nt, 1, 1],
                &[
                    TemplateArg::Dtype(c"T", self.ctx.dtype),
                    TemplateArg::Int(c"NUM_SG", num_sg),
                    TemplateArg::Int(c"BM", bm),
                    TemplateArg::Int(c"BN", bn),
                    TemplateArg::Bool(c"DO_GELU", do_gelu),
                    TemplateArg::Bool(c"USE_RES", residual.is_some()),
                ],
            )?;
            let out2d = outs.pop().unwrap();
            return if out_shape.len() == 2 {
                Ok(out2d)
            } else {
                out2d.reshape(&out_shape)
            };
        }

        // Non-NAX path (M1-M4 / macOS 14-15, or tiny projections like 64->4).
        // When use_nax is true, p.w stays [N, K]; otherwise prepare_linear
        // pre-transposed it once to contiguous [K, N].
        let wt_owned;
        let wt_id = if self.ctx.use_nax.get() {
            wt_owned = p.w.transpose(&[1, 0])?;
            wt_owned.id
        } else {
            p.w.id
        };
        let y =
            self.op(|api, out, s| unsafe { (api.addmm)(out, p.b.id, self.id, wt_id, 1., 1., s) })?;
        let y = if do_gelu { y.gelu()? } else { y };
        if let Some(res) = residual {
            res.add(&y)
        } else {
            Ok(y)
        }
    }

    fn group_norm_impl(&self, p: &Layer<Self>, do_silu: bool) -> Result<Self> {
        let &[n, t_len, c] = self.shape() else {
            return Err(failed());
        };
        let mut outs = self.ctx.kernels.group_norm.apply(
            &self.ctx,
            &[self, &p.w, &p.b],
            &[(&[n, t_len, c], self.ctx.dtype)],
            [256, n, 1],
            [256, 1, 1],
            &[
                TemplateArg::Dtype(c"T", self.ctx.dtype),
                TemplateArg::Bool(c"DO_SILU", do_silu),
            ],
        )?;
        Ok(outs.pop().unwrap())
    }
}

impl Tensor for Array {
    type Device = Rc<Device>;
    // 186 = 62 * 3 = 31 * 6; 174 = 58 * 3 = 29 * 6 (exact divisors, no tail tile).
    const JOINT_TILE: i32 = 3;
    const FUSION_TILE: i32 = 77;

    fn joint_tile(&self) -> i32 {
        if self.ctx.use_nax.get() {
            3
        } else {
            6
        }
    }

    fn fusion_tile(&self) -> i32 {
        // Keep 2 in-flight FFN intermediates [tile * 348, 4 * C] inside Apple GPU SLC cache:
        // f0 (6 * 186 = 1116 rows): 36 even tiles of 31;
        // f1 (6 * 616 = 3696 rows): 48 even tiles of 77.
        let c = *self.shape().last().unwrap_or(&0);
        if self.ctx.use_nax.get() {
            if c >= 512 {
                31
            } else {
                77
            }
        } else {
            77
        }
    }

    fn upload(device: &Self::Device, data: &[f32], dims: &[i32]) -> Result<Self> {
        Self::new(device, data, dims)?.cast(device.dtype)
    }

    fn prepare_linear(w: Self) -> Result<Self> {
        if w.ctx.use_nax.get() {
            // NAX matmul2d uses transpose_right=true directly on row-major [N, K].
            if let Some(int8) = w.ctx.fast_int8.borrow().as_ref() {
                int8.prepare_weight(&w)?;
            }
            Ok(w)
        } else {
            // Pre-transpose [N, K] -> contiguous [K, N] once at load time for MLX addmm.
            let wt = w.transpose(&[1, 0])?.op_contiguous()?;
            wt.eval(true)?;
            Ok(wt)
        }
    }

    fn prepare_conv1(w: Self) -> Result<Self> {
        let &[o, i, k] = w.shape() else {
            return Err(failed());
        };
        if k == 1 {
            // 1x1 conv1d is an exact linear projection (uses NAX GEMM / addmm!).
            return Self::prepare_linear(w.reshape(&[o, i])?);
        }
        let wt = w.transpose(&[0, 2, 1])?.op_contiguous()?;
        wt.eval(true)?;
        Ok(wt)
    }

    fn prepare_conv2(w: Self, transpose: bool) -> Result<Self> {
        let wt = if transpose {
            w.transpose(&[1, 2, 3, 0])?.op_contiguous()?
        } else {
            w.transpose(&[0, 2, 3, 1])?.op_contiguous()?
        };
        wt.eval(true)?;
        Ok(wt)
    }

    fn shape(&self) -> &[i32] {
        // SAFETY: The immutable MLX shape is valid for the array lifetime.
        unsafe {
            let n = (self.ctx.api.array_ndim)(self.id);
            if n == 0 {
                return &[];
            }
            std::slice::from_raw_parts((self.ctx.api.array_shape)(self.id), n)
        }
    }

    fn eval(&self, wait: bool) -> Result<()> {
        let status = if wait {
            unsafe { (self.ctx.api.array_eval)(self.id) }
        } else {
            self.list(&[self.id], |v| Ok(unsafe { (self.ctx.api.async_eval)(v) }))?
        };
        if status == 0 {
            Ok(())
        } else {
            Err(failed())
        }
    }

    fn download(&self) -> Result<Vec<f32>> {
        self.read()
    }

    fn reshape(&self, dims: &[i32]) -> Result<Self> {
        op!(self, reshape, dims.as_ptr(), dims.len())
    }

    fn transpose(&self, axes: &[i32]) -> Result<Self> {
        op!(self, transpose_axes, axes.as_ptr(), axes.len())
    }

    fn broadcast_to(&self, shape: &[i32]) -> Result<Self> {
        op!(self, broadcast_to, shape.as_ptr(), shape.len())
    }

    fn range(&self, axis: usize, start: i32, len: i32) -> Result<Self> {
        let mut end = self.shape().to_vec();
        let n = end.len();
        let mut begin = vec![0; n];
        if start < 0 || len <= 0 || axis >= n || len > end[axis] - start {
            return Err(Error::Model("Invalid MLX slice".into()));
        }
        begin[axis] = start;
        end[axis] = start + len;
        let strides = vec![1; n];
        op!(
            self,
            slice,
            begin.as_ptr(),
            n,
            end.as_ptr(),
            n,
            strides.as_ptr(),
            n
        )
    }

    fn join(items: &[Self], axis: i32) -> Result<Self> {
        let x = &items[0];
        let ids: Vec<_> = items.iter().map(|i| i.id).collect();
        x.list(&ids, |v| {
            x.op(|api, out, s| unsafe { (api.concatenate_axis)(out, v, axis, s) })
        })
    }

    fn add(&self, b: &Self) -> Result<Self> {
        op!(self, add, b.id)
    }

    fn mul(&self, b: &Self) -> Result<Self> {
        op!(self, multiply, b.id)
    }

    fn gelu(&self) -> Result<Self> {
        let shape = self.shape();
        let total: i32 = shape.iter().product();
        let flat = if shape.len() == 1 {
            None
        } else {
            Some(self.reshape(&[total])?)
        };
        let x_ref = flat.as_ref().unwrap_or(self);
        let n4 = (total + 3) / 4;
        let gx = n4.min(4096);
        let gy = (n4 + gx - 1) / gx;
        let tg_x = gx.min(256);
        let mut outs = self.ctx.kernels.gelu4.apply(
            &self.ctx,
            &[x_ref],
            &[(&[total], self.ctx.dtype)],
            [gx, gy, 1],
            [tg_x, 1, 1],
            &[TemplateArg::Dtype(c"T", self.ctx.dtype)],
        )?;
        let out = outs.pop().unwrap();
        if shape.len() == 1 {
            Ok(out)
        } else {
            out.reshape(shape)
        }
    }

    fn silu(&self) -> Result<Self> {
        self.mul(&op!(self, sigmoid)?)
    }

    fn glu(&self) -> Result<Self> {
        let &[d0, d1, w2] = self.shape() else {
            return Err(failed());
        };
        let h = w2 / 2;
        let rows = d0 * d1;
        let flat = self.reshape(&[rows, w2])?;
        let h4 = h / 4;
        let tg_x = h4.min(64);
        let mut outs = self.ctx.kernels.glu4.apply(
            &self.ctx,
            &[&flat],
            &[(&[rows, h], self.ctx.dtype)],
            [h4, rows, 1],
            [tg_x, 1, 1],
            &[TemplateArg::Dtype(c"T", self.ctx.dtype)],
        )?;
        outs.pop().unwrap().reshape(&[d0, d1, h])
    }

    fn norm(&self, p: &Layer<Self>, group: bool) -> Result<Self> {
        if !group {
            if let Some(int8) = self.ctx.fast_int8.borrow().as_ref() {
                if let Some(out) = int8.try_layer_norm(self, p)? {
                    return Ok(out);
                }
            }
            let shape = self.shape();
            if shape.len() >= 2 {
                let c = *shape.last().unwrap();
                if c % 128 == 0 && c / 128 <= 8 {
                    let rows: i32 = shape[..shape.len() - 1].iter().product();
                    let flat = if shape.len() == 2 {
                        None
                    } else {
                        Some(self.reshape(&[rows, c])?)
                    };
                    let x_ref = flat.as_ref().unwrap_or(self);
                    let c4 = c / 4;
                    let mut outs = self.ctx.kernels.layer_norm4.apply(
                        &self.ctx,
                        &[x_ref, &p.w, &p.b],
                        &[(&[rows, c], self.ctx.dtype)],
                        [c4, rows, 1],
                        [c4, 1, 1],
                        &[TemplateArg::Dtype(c"T", self.ctx.dtype)],
                    )?;
                    let out = outs.pop().unwrap();
                    return if shape.len() == 2 {
                        Ok(out)
                    } else {
                        out.reshape(shape)
                    };
                }
            }
            return op!(self, fast_layer_norm, p.w.id, p.b.id, 1e-5);
        }
        self.group_norm_impl(p, false)
    }

    fn norm_silu(&self, p: &Layer<Self>, group: bool) -> Result<Self> {
        if group {
            return self.group_norm_impl(p, true);
        }
        self.norm(p, false)?.silu()
    }

    fn linear(&self, p: &Layer<Self>) -> Result<Self> {
        self.nax_linear_impl(p, false, None)
    }

    fn linear_gelu(&self, p: &Layer<Self>) -> Result<Self> {
        self.nax_linear_impl(p, true, None)
    }

    fn linear_add(&self, p: &Layer<Self>, residual: &Self) -> Result<Self> {
        self.nax_linear_impl(p, false, Some(residual))
    }

    fn gather_transpose_norm(
        &self,
        start: i32,
        len: i32,
        norm: &Layer<Self>,
    ) -> Result<(Self, Self)> {
        if let Some(int8) = self.ctx.fast_int8.borrow().as_ref() {
            if let Some(out) = int8.try_gather_transpose_norm(self, start, len, norm)? {
                return Ok(out);
            }
        }
        let &[d0, s, _, c] = self.shape() else {
            return Err(failed());
        };
        if c % 128 != 0 || c / 128 > 8 {
            let x = self
                .transpose(&[2, 1, 0, 3])?
                .range(0, start, len)?
                .reshape(&[len, s * d0, c])?;
            let n = x.norm(norm, false)?;
            return Ok((x, n));
        }
        let c4 = c / 4;
        let start_h = self.ctx.start_buf(start)?;
        let mut outs = self.ctx.kernels.gather_transpose_ln.apply_handles(
            &self.ctx,
            &[self.id, norm.w.id, norm.b.id, start_h],
            &[
                (&[len, s * d0, c], self.ctx.dtype),
                (&[len, s * d0, c], self.ctx.dtype),
            ],
            [c4, s * d0, len],
            [c4, 1, 1],
            &[TemplateArg::Dtype(c"T", self.ctx.dtype)],
        )?;
        let norm_out = outs.pop().unwrap();
        let x_out = outs.pop().unwrap();
        Ok((x_out, norm_out))
    }

    fn gather_transpose_norm_heads(
        &self,
        start: i32,
        len: i32,
        norm: &Layer<Self>,
    ) -> Result<(Self, Self, Self)> {
        if let Some(int8) = self.ctx.fast_int8.borrow().as_ref() {
            if let Some(out) = int8.try_gather_transpose_norm_heads(self, start, len, norm)? {
                return Ok(out);
            }
        }
        let &[d0, s, _, c] = self.shape() else {
            return Err(failed());
        };
        if s != 12 || c % 128 != 0 || c / 128 > 8 {
            let (x_full, n_full) = self.gather_transpose_norm(start, len, norm)?;
            let x4 = x_full.reshape(&[len, s, d0, c])?;
            let n4 = n_full.reshape(&[len, s, d0, c])?;
            let heads = super::super::graph::HEADS;
            let x_kept = Self::join(
                &heads
                    .iter()
                    .map(|&h| x4.range(1, h as i32, 1))
                    .collect::<Result<Vec<_>>>()?,
                1,
            )?
            .reshape(&[len, 6 * d0, c])?;
            let n_kept = Self::join(
                &heads
                    .iter()
                    .map(|&h| n4.range(1, h as i32, 1))
                    .collect::<Result<Vec<_>>>()?,
                1,
            )?
            .reshape(&[len, 6 * d0, c])?;
            return Ok((x_kept, n_kept, n_full));
        }
        let c4 = c / 4;
        let start_h = self.ctx.start_buf(start)?;
        let mut outs = self.ctx.kernels.gather_transpose_ln_heads.apply_handles(
            &self.ctx,
            &[self.id, norm.w.id, norm.b.id, start_h],
            &[
                (&[len, 6 * d0, c], self.ctx.dtype),
                (&[len, 6 * d0, c], self.ctx.dtype),
                (&[len, 12 * d0, c], self.ctx.dtype),
            ],
            [c4, 12 * d0, len],
            [c4, 1, 1],
            &[TemplateArg::Dtype(c"T", self.ctx.dtype)],
        )?;
        let norm_full = outs.pop().unwrap();
        let norm_kept = outs.pop().unwrap();
        let x_kept = outs.pop().unwrap();
        Ok((x_kept, norm_kept, norm_full))
    }

    fn fusion_pair_norm(
        &self,
        skip: &Self,
        start: i32,
        len: i32,
        norm: &Layer<Self>,
    ) -> Result<(Self, Self)> {
        if let Some(int8) = self.ctx.fast_int8.borrow().as_ref() {
            if let Some(out) = int8.try_fusion_pair_norm(self, skip, start, len, norm)? {
                return Ok(out);
            }
        }
        let &[b, f_st, t, c] = self.shape() else {
            return Err(failed());
        };
        if c % 128 != 0 || c / 128 > 8 {
            let skip_b = skip.broadcast_to(&[b, f_st, t, c])?;
            let pairs = Self::join(&[self.range(0, 0, b)?, skip_b], 2)?.reshape(&[-1, t * 2, c])?;
            let x = pairs.range(0, start, len)?;
            let n = x.norm(norm, false)?;
            return Ok((x, n));
        }
        let c4 = c / 4;
        let start_h = self.ctx.start_buf(start)?;
        let mut outs = self.ctx.kernels.fusion_pair_ln.apply_handles(
            &self.ctx,
            &[self.id, skip.id, norm.w.id, norm.b.id, start_h],
            &[
                (&[len, 2 * t, c], self.ctx.dtype),
                (&[len, 2 * t, c], self.ctx.dtype),
            ],
            [c4, 2 * t, len],
            [c4, 1, 1],
            &[TemplateArg::Dtype(c"T", self.ctx.dtype)],
        )?;
        let norm_out = outs.pop().unwrap();
        let x_out = outs.pop().unwrap();
        Ok((x_out, norm_out))
    }

    fn conv1(&self, p: &Layer<Self>, pad: i32, groups: i32) -> Result<Self> {
        if p.w.shape().len() == 2 && pad == 0 && groups == 1 {
            return self.linear(p);
        }
        op!(self, conv1d, p.w.id, 1, pad, 1, groups)?.add(&p.b)
    }

    fn conv1_add(&self, p: &Layer<Self>, residual: &Self) -> Result<Self> {
        if p.w.shape().len() == 2 {
            return self.linear_add(p, residual);
        }
        residual.add(&self.conv1(p, 0, 1)?)
    }

    fn conv2(
        &self,
        p: &Layer<Self>,
        stride: i32,
        [left, right, time]: [i32; 3],
        transpose: bool,
    ) -> Result<Self> {
        let out = if transpose {
            op!(
                self,
                conv_transpose2d,
                p.w.id,
                stride,
                1,
                0,
                0,
                1,
                1,
                0,
                0,
                1
            )?
        } else if left != right {
            let zero = self.scalar(0.)?;
            let pad = op!(
                self,
                pad,
                [1].as_ptr(),
                1,
                &left,
                1,
                &right,
                1,
                zero.id,
                c"constant".as_ptr()
            )?;
            op!(&pad, conv2d, p.w.id, stride, 1, 0, time, 1, 1, 1)?
        } else {
            op!(self, conv2d, p.w.id, stride, 1, left, time, 1, 1, 1)?
        };
        out.add(&p.b)
    }

    fn attend(&self, p: &Attention<Self>, rot: &Rotary<Self>) -> Result<Self> {
        self.attend_impl(p, rot, None)
    }

    #[cfg(test)]
    fn attend_heads(
        &self,
        p: &Attention<Self>,
        rot: &Rotary<Self>,
        sources: i32,
        heads: &[usize],
    ) -> Result<Self> {
        self.attend_impl(p, rot, Some((sources, heads)))
    }

    fn attend_pruned(
        &self,
        kv: &Self,
        p: &Attention<Self>,
        rot_q: &Rotary<Self>,
        rot_kv: &Rotary<Self>,
    ) -> Result<Self> {
        if let Some(int8) = self.ctx.fast_int8.borrow().as_ref() {
            if let Some(out) = int8.try_attend_pruned(self, kv, p, rot_q, rot_kv)? {
                return Ok(out);
            }
        }
        let (&[b, nq, c], &[b_kv, nk, two_c]) = (self.shape(), kv.shape()) else {
            return Err(failed());
        };
        if b != b_kv || two_c != 2 * c {
            return Err(failed());
        }
        let h = c / 64;
        let q = self
            .ctx
            .kernels
            .q_rope
            .apply(
                &self.ctx,
                &[self, &p.q_scale, &rot_q.cos, &rot_q.sin],
                &[(&[b, h, nq, 64], self.ctx.dtype)],
                [32, h, b * nq],
                [32, h, 1],
                &[TemplateArg::Dtype(c"T", self.ctx.dtype)],
            )?
            .pop()
            .unwrap();
        let mut kv_outs = self.ctx.kernels.kv_rope_split.apply(
            &self.ctx,
            &[kv, &p.k_scale, &rot_kv.cos, &rot_kv.sin],
            &[
                (&[b, h, nk, 64], self.ctx.dtype),
                (&[b, h, nk, 64], self.ctx.dtype),
            ],
            [32, h, b * nk],
            [32, h, 1],
            &[TemplateArg::Dtype(c"T", self.ctx.dtype)],
        )?;
        let v = kv_outs.pop().unwrap();
        let k = kv_outs.pop().unwrap();
        Self::flash_attend_qkv(&q, &k, &v, b, h, nq, c)
    }
}

impl Array {
    fn flash_attend_qkv(
        q: &Self,
        k: &Self,
        v: &Self,
        b: i32,
        h: i32,
        nq: i32,
        c: i32,
    ) -> Result<Self> {
        if q.ctx.use_nax.get() {
            let (num_sg, bq) = (4i32, 64i32);
            let cache_q = q.ctx.dtype == HALF;
            let bk = if cache_q { 128i32 } else { 64i32 };
            let nt = num_sg * 32;
            let gx = ((nq + bq - 1) / bq) * nt;
            let mut outs = q.ctx.kernels.nax_flash_attn.apply(
                &q.ctx,
                &[q, k, v],
                &[(&[b, nq, c], q.ctx.dtype)],
                [gx, h, b],
                [nt, 1, 1],
                &[
                    TemplateArg::Dtype(c"T", q.ctx.dtype),
                    TemplateArg::Int(c"NUM_SG", num_sg),
                    TemplateArg::Int(c"BQ", bq),
                    TemplateArg::Int(c"BK", bk),
                    TemplateArg::Bool(c"CACHE_Q", cache_q),
                ],
            )?;
            return Ok(outs.pop().unwrap());
        }
        let attn = op!(
            q,
            fast_scaled_dot_product_attention,
            k.id,
            v.id,
            0.125,
            c"".as_ptr(),
            EMPTY,
            EMPTY,
            true
        )?;
        let mut outs = q.ctx.kernels.attn_out_transpose.apply(
            &q.ctx,
            &[&attn],
            &[(&[b, nq, c], q.ctx.dtype)],
            [32, h, b * nq],
            [32, h, 1],
            &[TemplateArg::Dtype(c"T", q.ctx.dtype)],
        )?;
        Ok(outs.pop().unwrap())
    }

    fn attend_impl(
        &self,
        p: &Attention<Self>,
        rot: &Rotary<Self>,
        prune_q: Option<(i32, &[usize])>,
    ) -> Result<Self> {
        if let Some(int8) = self.ctx.fast_int8.borrow().as_ref() {
            if let Some(out) = int8.try_attend(self, p, rot, prune_q)? {
                return Ok(out);
            }
        }
        let &[b, n, three_c] = self.shape() else {
            return Err(failed());
        };
        let c = three_c / 3;
        let h = c / 64;

        // 1. Single fused SIMD kernel: QKV split + RMSNorm + RoPE + contiguous [B, H, N, 64]
        let mut qkv_outs = self.ctx.kernels.qkv_rope_split.apply(
            &self.ctx,
            &[self, &p.q_scale, &p.k_scale, &rot.cos, &rot.sin],
            &[
                (&[b, h, n, 64], self.ctx.dtype),
                (&[b, h, n, 64], self.ctx.dtype),
                (&[b, h, n, 64], self.ctx.dtype),
            ],
            [32, h, b * n],
            [32, h, 1],
            &[TemplateArg::Dtype(c"T", self.ctx.dtype)],
        )?;
        let v = qkv_outs.pop().unwrap();
        let k = qkv_outs.pop().unwrap();
        let q_full = qkv_outs.pop().unwrap();

        // Exact final-block query pruning: K/V keep all 12 sources for identical
        // cross-source context while Q runs only on the 6 kept output sources.
        let (q, nq) = if let Some((sources, heads)) = prune_q {
            let span = n / sources;
            let q5 = q_full.reshape(&[b, h, sources, span, 64])?;
            let parts = heads
                .iter()
                .map(|&s| q5.range(2, s as i32, 1))
                .collect::<Result<Vec<_>>>()?;
            let nq = heads.len() as i32 * span;
            (Self::join(&parts, 2)?.reshape(&[b, h, nq, 64])?, nq)
        } else {
            (q_full, n)
        };

        // 2. Metal 4 NAX FlashAttention (or Metal 3 SDPA fallback) with fused output store.
        Self::flash_attend_qkv(&q, &k, &v, b, h, nq, c)
    }
}
