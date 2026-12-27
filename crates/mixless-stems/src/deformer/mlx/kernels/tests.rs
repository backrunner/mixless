use super::*;
use crate::deformer::{
    graph::{Attention, Layer, Rotary, Tensor},
    MlxPrecision,
};

#[test]
#[ignore = "Requires local MLX runtime in MIXLESS_INFERENCE_RUNTIME_DIR"]
fn fused_kernels_match_reference_ops() {
    for precision in [MlxPrecision::Half, MlxPrecision::Float] {
        let dev = Device::open(precision, true).expect("open MLX device");
        let tol = if precision == MlxPrecision::Float {
            1e-5
        } else {
            2e-3
        };

        // 1. GLU4 vs split + sigmoid + mul
        let rows = 32i32;
        let h = 64i32;
        let glu_in: Vec<f32> = (0..(rows * 2 * h) as usize)
            .map(|i| ((i as f32) * 0.031).sin() * 1.5)
            .collect();
        let x = Array::upload(&dev, &glu_in, &[rows, 1, 2 * h]).unwrap();
        let got = x.glu().unwrap().download().unwrap();
        let half_a = x.range(2, 0, h).unwrap();
        let half_b = x.range(2, h, h).unwrap();
        let sig = half_b
            .op(|api, out, s| unsafe { (api.sigmoid)(out, half_b.id, s) })
            .unwrap();
        let expected = half_a.mul(&sig).unwrap().download().unwrap();
        let diff = got
            .iter()
            .zip(&expected)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(diff < tol, "glu4 diff {diff}");

        // 2. GroupNorm + SiLU vs MLX reference
        let (gn_n, gn_t, gn_c) = (4i32, 174i32, 64i32);
        let gn_in: Vec<f32> = (0..(gn_n * gn_t * gn_c) as usize)
            .map(|i| ((i as f32) * 0.017).cos() * 2.0 + 0.3)
            .collect();
        let gw: Vec<f32> = (0..gn_c as usize).map(|i| 0.8 + 0.01 * i as f32).collect();
        let gb: Vec<f32> = (0..gn_c as usize)
            .map(|i| -0.1 + 0.005 * i as f32)
            .collect();
        let gx = Array::upload(&dev, &gn_in, &[gn_n, gn_t, gn_c]).unwrap();
        let gl = Layer {
            w: Array::upload(&dev, &gw, &[gn_c]).unwrap(),
            b: Array::upload(&dev, &gb, &[gn_c]).unwrap(),
        };
        let got_gn = gx.norm_silu(&gl, true).unwrap().download().unwrap();
        let ref_gn = gx
            .norm(&gl, true)
            .unwrap()
            .silu()
            .unwrap()
            .download()
            .unwrap();
        let diff_gn = got_gn
            .iter()
            .zip(&ref_gn)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert!(diff_gn < tol, "group_norm_silu diff {diff_gn}");

        // 3. GatherTranspose + LayerNorm
        let (d0, s, d2, c) = (12i32, 4i32, 10i32, 512i32);
        let src_data: Vec<f32> = (0..(d0 * s * d2 * c) as usize)
            .map(|i| ((i as f32) * 0.007).sin() * 1.2)
            .collect();
        let src = Array::upload(&dev, &src_data, &[d0, s, d2, c]).unwrap();
        let ln = Layer {
            w: Array::upload(&dev, &vec![1.1f32; c as usize], &[c]).unwrap(),
            b: Array::upload(&dev, &vec![-0.05f32; c as usize], &[c]).unwrap(),
        };
        let (x_got, n_got) = src.gather_transpose_norm(2, 3, &ln).unwrap();
        let x_ref = src
            .transpose(&[2, 1, 0, 3])
            .unwrap()
            .range(0, 2, 3)
            .unwrap()
            .reshape(&[3, s * d0, c])
            .unwrap();
        let n_ref = x_ref.norm(&ln, false).unwrap();
        let dx = x_got
            .download()
            .unwrap()
            .iter()
            .zip(x_ref.download().unwrap())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        let dn = n_got
            .download()
            .unwrap()
            .iter()
            .zip(n_ref.download().unwrap())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert_eq!(dx, 0.0, "gather_transpose x_out must be exact");
        assert!(dn < tol, "gather_transpose ln diff {dn}");

        // 4. layer_norm4 (including rows > 65535) vs MLX fast_layer_norm
        for &(rows_ln, c_ln) in &[(64i32, 768i32), (70_000i32, 256i32)] {
            let ln_data: Vec<f32> = (0..(rows_ln * c_ln) as usize)
                .map(|i| ((i % 251) as f32) * 0.015 - 1.8)
                .collect();
            let lnx = Array::upload(&dev, &ln_data, &[rows_ln, c_ln]).unwrap();
            let lnl = Layer {
                w: Array::upload(&dev, &vec![0.9f32; c_ln as usize], &[c_ln]).unwrap(),
                b: Array::upload(&dev, &vec![0.1f32; c_ln as usize], &[c_ln]).unwrap(),
            };
            let got_ln = lnx.norm(&lnl, false).unwrap();
            let ref_ln = lnx
                .op(|api, out, s| unsafe {
                    (api.fast_layer_norm)(out, lnx.id, lnl.w.id, lnl.b.id, 1e-5, s)
                })
                .unwrap();
            let start_r = (rows_ln - 8).max(0);
            let d_ln = got_ln
                .range(0, start_r, 8)
                .unwrap()
                .download()
                .unwrap()
                .iter()
                .zip(ref_ln.range(0, start_r, 8).unwrap().download().unwrap())
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(d_ln < tol, "layer_norm4 ({rows_ln}x{c_ln}) diff {d_ln}");
        }

        // 5. fusion_pair_norm vs broadcast + join + fast_layer_norm
        let (fb, ff, ft, fc) = (2i32, 5i32, 12i32, 256i32);
        let fx_d: Vec<f32> = (0..(fb * ff * ft * fc) as usize)
            .map(|i| ((i as f32) * 0.019).sin())
            .collect();
        let fs_d: Vec<f32> = (0..(ff * ft * fc) as usize)
            .map(|i| ((i as f32) * 0.023).cos())
            .collect();
        let fx = Array::upload(&dev, &fx_d, &[fb, ff, ft, fc]).unwrap();
        let fs = Array::upload(&dev, &fs_d, &[1, ff, ft, fc]).unwrap();
        let fln = Layer {
            w: Array::upload(&dev, &vec![1.05f32; fc as usize], &[fc]).unwrap(),
            b: Array::upload(&dev, &vec![-0.03f32; fc as usize], &[fc]).unwrap(),
        };
        let (fp_x, fp_n) = fx.fusion_pair_norm(&fs, 3, 5, &fln).unwrap();
        let sb = fs.broadcast_to(&[fb, ff, ft, fc]).unwrap();
        let ref_pairs = Array::join(&[fx.range(0, 0, fb).unwrap(), sb], 2)
            .unwrap()
            .reshape(&[fb * ff, ft * 2, fc])
            .unwrap()
            .range(0, 3, 5)
            .unwrap();
        let ref_pn = ref_pairs
            .op(|api, out, s| unsafe {
                (api.fast_layer_norm)(out, ref_pairs.id, fln.w.id, fln.b.id, 1e-5, s)
            })
            .unwrap();
        let dfx = fp_x
            .download()
            .unwrap()
            .iter()
            .zip(ref_pairs.download().unwrap())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        let dfn = fp_n
            .download()
            .unwrap()
            .iter()
            .zip(ref_pn.download().unwrap())
            .map(|(a, b)| (a - b).abs())
            .fold(0.0f32, f32::max);
        assert_eq!(dfx, 0.0, "fusion_pair x_out must be exact");
        assert!(dfn < tol, "fusion_pair ln diff {dfn}");

        // 6. GELU4 vs exact CPU GELU
        let g_in: Vec<f32> = (0..4099).map(|i| (i as f32 - 2048.0) * 0.005).collect();
        let gx = Array::upload(&dev, &g_in, &[4099]).unwrap();
        let g_got = gx.gelu().unwrap().download().unwrap();
        let g_ref = crate::deformer::cpu::Array::upload(&(), &g_in, &[4099])
            .unwrap()
            .gelu()
            .unwrap()
            .download()
            .unwrap();
        let g_max = g_got
            .iter()
            .zip(&g_ref)
            .map(|(&y, &r)| (y - r).abs())
            .fold(0.0f32, f32::max);
        assert!(
            g_max
                < if precision == MlxPrecision::Float {
                    1e-5
                } else {
                    1e-2
                },
            "gelu4 diff {g_max}"
        );

        // 7. nax_linear (plain, GELU, residual; aligned & unaligned) vs MLX addmm
        let lin_tol = if precision == MlxPrecision::Float {
            1e-4
        } else {
            2e-2
        };
        for &(m, k, n) in &[(130i32, 128i32, 192i32), (348, 256, 768), (515, 512, 2048)] {
            let a_v: Vec<f32> = (0..(m * k) as usize)
                .map(|i| ((i as f32) * 0.013).sin() * 0.5)
                .collect();
            let w_v: Vec<f32> = (0..(n * k) as usize)
                .map(|i| ((i as f32) * 0.017).cos() * 0.1)
                .collect();
            let b_v: Vec<f32> = (0..n as usize).map(|i| (i as f32) * 0.001 - 0.1).collect();
            let r_v: Vec<f32> = (0..(m * n) as usize)
                .map(|i| ((i as f32) * 0.019).sin() * 0.3)
                .collect();
            let a = Array::upload(&dev, &a_v, &[m, k]).unwrap();
            let w_nk = Array::upload(&dev, &w_v, &[n, k]).unwrap();
            let w_kn = w_nk.transpose(&[1, 0]).unwrap().op_contiguous().unwrap();
            let b = Array::upload(&dev, &b_v, &[n]).unwrap();
            let r = Array::upload(&dev, &r_v, &[m, n]).unwrap();
            let l = Layer {
                w: Array::prepare_linear(w_nk).unwrap(),
                b,
            };
            let ref_lin = a
                .op(|api, out, s| unsafe { (api.addmm)(out, l.b.id, a.id, w_kn.id, 1., 1., s) })
                .unwrap();
            let d_lin = a
                .linear(&l)
                .unwrap()
                .download()
                .unwrap()
                .iter()
                .zip(ref_lin.download().unwrap())
                .map(|(x, y)| (x - y).abs())
                .fold(0.0f32, f32::max);
            let d_res = a
                .linear_add(&l, &r)
                .unwrap()
                .download()
                .unwrap()
                .iter()
                .zip(r.add(&ref_lin).unwrap().download().unwrap())
                .map(|(x, y)| (x - y).abs())
                .fold(0.0f32, f32::max);
            let d_gelu = a
                .linear_gelu(&l)
                .unwrap()
                .download()
                .unwrap()
                .iter()
                .zip(ref_lin.gelu().unwrap().download().unwrap())
                .map(|(x, y)| (x - y).abs())
                .fold(0.0f32, f32::max);
            assert!(
                d_lin < lin_tol && d_res < lin_tol && d_gelu < lin_tol,
                "nax_linear ({m}x{k}x{n}) lin={d_lin} gelu={d_gelu} res={d_res}"
            );
        }

        // 8. Full attend (qkv_rope_split + nax_flash_attn vs MLX SDPA + CPU)
        for &(b_sz, n_sz, c_sz) in &[(2i32, 348i32, 256i32), (200, 348, 256), (2, 2088, 512)] {
            let h = c_sz / 64;
            let qkv_v: Vec<f32> = (0..(b_sz * n_sz * 3 * c_sz) as usize)
                .map(|i| ((i as f32) * 0.011).sin() * 0.4)
                .collect();
            let qs_v: Vec<f32> = (0..64).map(|i| 0.9 + 0.005 * i as f32).collect();
            let ks_v: Vec<f32> = (0..64).map(|i| 1.1 - 0.004 * i as f32).collect();
            let cos_v: Vec<f32> = (0..(n_sz * 32) as usize)
                .map(|i| ((i as f32) * 0.07).cos())
                .collect();
            let sin_v: Vec<f32> = (0..(n_sz * 32) as usize)
                .map(|i| ((i as f32) * 0.07).sin())
                .collect();
            let qkv = Array::upload(&dev, &qkv_v, &[b_sz, n_sz, 3 * c_sz]).unwrap();
            let rot = Rotary {
                cos: Array::upload(&dev, &cos_v, &[n_sz, 32]).unwrap(),
                sin: Array::upload(&dev, &sin_v, &[n_sz, 32]).unwrap(),
            };
            let dummy = || Array::upload(&dev, &[0.0], &[1]).unwrap();
            let attn = Attention {
                norm: Layer {
                    w: dummy(),
                    b: dummy(),
                },
                qkv: Layer {
                    w: dummy(),
                    b: dummy(),
                },
                out: Layer {
                    w: dummy(),
                    b: dummy(),
                },
                q_scale: Array::upload(&dev, &qs_v, &[64]).unwrap(),
                k_scale: Array::upload(&dev, &ks_v, &[64]).unwrap(),
            };
            let tail_start = (b_sz - 1).max(0);
            let got = qkv
                .attend(&attn, &rot)
                .unwrap()
                .range(0, tail_start, 1)
                .unwrap()
                .download()
                .unwrap();

            let mut qkv_outs = dev
                .kernels
                .qkv_rope_split
                .apply(
                    &dev,
                    &[&qkv, &attn.q_scale, &attn.k_scale, &rot.cos, &rot.sin],
                    &[
                        (&[b_sz, h, n_sz, 64], dev.dtype),
                        (&[b_sz, h, n_sz, 64], dev.dtype),
                        (&[b_sz, h, n_sz, 64], dev.dtype),
                    ],
                    [32, h, b_sz * n_sz],
                    [32, h, 1],
                    &[TemplateArg::Dtype(c"T", dev.dtype)],
                )
                .unwrap();
            let v = qkv_outs.pop().unwrap();
            let k = qkv_outs.pop().unwrap();
            let q = qkv_outs.pop().unwrap();
            let sdpa_raw = q
                .op(|api, out, s| unsafe {
                    (api.fast_scaled_dot_product_attention)(
                        out,
                        q.id,
                        k.id,
                        v.id,
                        0.125,
                        c"".as_ptr(),
                        EMPTY,
                        EMPTY,
                        true,
                        s,
                    )
                })
                .unwrap();
            let sdpa_ref = sdpa_raw
                .transpose(&[0, 2, 1, 3])
                .unwrap()
                .reshape(&[b_sz, n_sz, c_sz])
                .unwrap()
                .range(0, tail_start, 1)
                .unwrap()
                .download()
                .unwrap();
            let d_attn = got
                .iter()
                .zip(&sdpa_ref)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(d_attn < tol, "attend ({b_sz}x{n_sz}x{c_sz}) diff {d_attn}");

            let tr_out = dev
                .kernels
                .attn_out_transpose
                .apply(
                    &dev,
                    &[&sdpa_raw],
                    &[(&[b_sz, n_sz, c_sz], dev.dtype)],
                    [32, h, b_sz * n_sz],
                    [32, h, 1],
                    &[TemplateArg::Dtype(c"T", dev.dtype)],
                )
                .unwrap()
                .pop()
                .unwrap()
                .range(0, tail_start, 1)
                .unwrap()
                .download()
                .unwrap();
            let d_tr = tr_out
                .iter()
                .zip(&sdpa_ref)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert_eq!(d_tr, 0.0, "attn_out_transpose must be exact");
        }

        // 8. Rectangular attend_heads (final-block 6/12 zero-loss pruning: NQ != NK)
        {
            let (b_sz, sources, span, c_sz) = (2i32, 12i32, 13i32, 256i32);
            let n_sz = sources * span;
            let heads = [0usize, 1, 2, 3, 8, 10];
            let qkv_v: Vec<f32> = (0..(b_sz * n_sz * 3 * c_sz) as usize)
                .map(|i| ((i % 79) as f32 - 39.0) * 0.015)
                .collect();
            let qs_v: Vec<f32> = (0..64).map(|i| 0.8 + (i as f32) * 0.004).collect();
            let ks_v: Vec<f32> = (0..64).map(|i| 1.1 - (i as f32) * 0.004).collect();
            let cos_v: Vec<f32> = (0..(n_sz * 32) as usize)
                .map(|i| ((i as f32) * 0.03).cos())
                .collect();
            let sin_v: Vec<f32> = (0..(n_sz * 32) as usize)
                .map(|i| ((i as f32) * 0.03).sin())
                .collect();
            let qkv = Array::upload(&dev, &qkv_v, &[b_sz, n_sz, 3 * c_sz]).unwrap();
            let attn = Attention {
                norm: Layer {
                    w: Array::upload(&dev, &[1.0; 256], &[256]).unwrap(),
                    b: Array::upload(&dev, &[0.0; 256], &[256]).unwrap(),
                },
                qkv: Layer {
                    w: Array::upload(&dev, &[0.0; 16], &[4, 4]).unwrap(),
                    b: Array::upload(&dev, &[0.0; 4], &[4]).unwrap(),
                },
                out: Layer {
                    w: Array::upload(&dev, &[0.0; 16], &[4, 4]).unwrap(),
                    b: Array::upload(&dev, &[0.0; 4], &[4]).unwrap(),
                },
                q_scale: Array::upload(&dev, &qs_v, &[64]).unwrap(),
                k_scale: Array::upload(&dev, &ks_v, &[64]).unwrap(),
            };
            let rot = Rotary {
                cos: Array::upload(&dev, &cos_v, &[n_sz, 32]).unwrap(),
                sin: Array::upload(&dev, &sin_v, &[n_sz, 32]).unwrap(),
            };
            let full = qkv.attend(&attn, &rot).unwrap();
            let full4 = full.reshape(&[b_sz, sources, span, c_sz]).unwrap();
            let expected = Array::join(
                &heads
                    .iter()
                    .map(|&s| full4.range(1, s as i32, 1).unwrap())
                    .collect::<Vec<_>>(),
                1,
            )
            .unwrap()
            .reshape(&[b_sz, heads.len() as i32 * span, c_sz])
            .unwrap()
            .download()
            .unwrap();
            let pruned = qkv
                .attend_heads(&attn, &rot, sources, &heads)
                .unwrap()
                .download()
                .unwrap();
            let d = pruned
                .iter()
                .zip(&expected)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(d < tol, "attend_heads diff {d}");

            // Pre-QKV split attend_pruned + gather_transpose_norm_heads exact equivalence
            let q4 = qkv
                .range(2, 0, c_sz)
                .unwrap()
                .reshape(&[b_sz, sources, span, c_sz])
                .unwrap();
            let q_raw = Array::join(
                &heads
                    .iter()
                    .map(|&s| q4.range(1, s as i32, 1).unwrap())
                    .collect::<Vec<_>>(),
                1,
            )
            .unwrap()
            .reshape(&[b_sz, heads.len() as i32 * span, c_sz])
            .unwrap();
            let kv_raw = qkv.range(2, c_sz, 2 * c_sz).unwrap();
            let rot_c4 = rot.cos.reshape(&[sources, span, 32]).unwrap();
            let rot_s4 = rot.sin.reshape(&[sources, span, 32]).unwrap();
            let rot_q = Rotary {
                cos: Array::join(
                    &heads
                        .iter()
                        .map(|&s| rot_c4.range(0, s as i32, 1).unwrap())
                        .collect::<Vec<_>>(),
                    0,
                )
                .unwrap()
                .reshape(&[heads.len() as i32 * span, 32])
                .unwrap(),
                sin: Array::join(
                    &heads
                        .iter()
                        .map(|&s| rot_s4.range(0, s as i32, 1).unwrap())
                        .collect::<Vec<_>>(),
                    0,
                )
                .unwrap()
                .reshape(&[heads.len() as i32 * span, 32])
                .unwrap(),
            };
            let split_pruned = q_raw
                .attend_pruned(&kv_raw, &attn, &rot_q, &rot)
                .unwrap()
                .download()
                .unwrap();
            let d_split = split_pruned
                .iter()
                .zip(&expected)
                .map(|(a, b)| (a - b).abs())
                .fold(0.0f32, f32::max);
            assert!(d_split < tol, "attend_pruned diff {d_split}");

            let gsrc_v: Vec<f32> = (0..(span * 12 * 5 * c_sz) as usize)
                .map(|i| ((i % 97) as f32 - 48.0) * 0.02)
                .collect();
            let gsrc = Array::upload(&dev, &gsrc_v, &[span, 12, 5, c_sz]).unwrap();
            let (xk, nk, nf) = gsrc
                .gather_transpose_norm_heads(1, b_sz, &attn.norm)
                .unwrap();
            let (xf, nf_ref) = gsrc.gather_transpose_norm(1, b_sz, &attn.norm).unwrap();
            let xf4 = xf.reshape(&[b_sz, 12, span, c_sz]).unwrap();
            let nf4 = nf_ref.reshape(&[b_sz, 12, span, c_sz]).unwrap();
            let xk_ref = Array::join(
                &heads
                    .iter()
                    .map(|&s| xf4.range(1, s as i32, 1).unwrap())
                    .collect::<Vec<_>>(),
                1,
            )
            .unwrap()
            .reshape(&[b_sz, 6 * span, c_sz])
            .unwrap();
            let nk_ref = Array::join(
                &heads
                    .iter()
                    .map(|&s| nf4.range(1, s as i32, 1).unwrap())
                    .collect::<Vec<_>>(),
                1,
            )
            .unwrap()
            .reshape(&[b_sz, 6 * span, c_sz])
            .unwrap();
            assert_eq!(
                xk.download().unwrap(),
                xk_ref.download().unwrap(),
                "gather_transpose_norm_heads x_kept must be exact"
            );
            assert_eq!(
                nk.download().unwrap(),
                nk_ref.download().unwrap(),
                "gather_transpose_norm_heads norm_kept must match"
            );
            assert_eq!(
                nf.download().unwrap(),
                nf_ref.download().unwrap(),
                "gather_transpose_norm_heads norm_full must match"
            );
        }
    }

    // 9. Opt-in FastInt8 fused LayerNorm -> NAX INT8 Linear & INT8-QK FlashAttention
    {
        let dev_f16 = Device::open(MlxPrecision::Half, false).expect("open Half");
        let dev_i8 = Device::open(MlxPrecision::FastInt8, false).expect("open FastInt8");
        if dev_i8.fast_int8_active() {
            let (b_sz, n_sz, c_sz) = (2i32, 320i32, 384i32);
            let x_v: Vec<f32> = (0..(b_sz * n_sz * c_sz) as usize)
                .map(|i| ((i % 151) as f32 - 75.0) * 0.02)
                .collect();
            let w_ln: Vec<f32> = (0..c_sz as usize)
                .map(|i| 0.9 + (i as f32) * 0.0005)
                .collect();
            let b_ln: Vec<f32> = (0..c_sz as usize)
                .map(|i| ((i % 17) as f32 - 8.0) * 0.01)
                .collect();
            let w_qkv: Vec<f32> = (0..(3 * c_sz * c_sz) as usize)
                .map(|i| ((i % 137) as f32 - 68.0) * 0.004)
                .collect();
            let b_qkv: Vec<f32> = (0..(3 * c_sz) as usize)
                .map(|i| ((i % 23) as f32 - 11.0) * 0.01)
                .collect();
            let qs_v: Vec<f32> = (0..64).map(|i| 0.85 + (i as f32) * 0.004).collect();
            let ks_v: Vec<f32> = (0..64).map(|i| 1.15 - (i as f32) * 0.004).collect();
            let cos_v: Vec<f32> = (0..(n_sz * 32) as usize)
                .map(|i| ((i as f32) * 0.03).cos())
                .collect();
            let sin_v: Vec<f32> = (0..(n_sz * 32) as usize)
                .map(|i| ((i as f32) * 0.03).sin())
                .collect();

            let run_block = |dev: &Rc<Device>| -> Vec<f32> {
                let x = Array::upload(dev, &x_v, &[b_sz, n_sz, c_sz]).unwrap();
                let ln = Layer {
                    w: Array::upload(dev, &w_ln, &[c_sz]).unwrap(),
                    b: Array::upload(dev, &b_ln, &[c_sz]).unwrap(),
                };
                let qkv_l = Layer {
                    w: Array::prepare_linear(
                        Array::upload(dev, &w_qkv, &[3 * c_sz, c_sz]).unwrap(),
                    )
                    .unwrap(),
                    b: Array::upload(dev, &b_qkv, &[3 * c_sz]).unwrap(),
                };
                let attn = Attention {
                    norm: ln,
                    qkv: qkv_l,
                    out: Layer {
                        w: Array::upload(dev, &[0.0; 16], &[4, 4]).unwrap(),
                        b: Array::upload(dev, &[0.0; 4], &[4]).unwrap(),
                    },
                    q_scale: Array::upload(dev, &qs_v, &[64]).unwrap(),
                    k_scale: Array::upload(dev, &ks_v, &[64]).unwrap(),
                };
                let rot = Rotary {
                    cos: Array::upload(dev, &cos_v, &[n_sz, 32]).unwrap(),
                    sin: Array::upload(dev, &sin_v, &[n_sz, 32]).unwrap(),
                };
                x.norm(&attn.norm, false)
                    .unwrap()
                    .linear(&attn.qkv)
                    .unwrap()
                    .attend(&attn, &rot)
                    .unwrap()
                    .range(0, 0, 1)
                    .unwrap()
                    .download()
                    .unwrap()
            };
            let ref_out = run_block(&dev_f16);
            let i8_out = run_block(&dev_i8);
            let ref_rms = (ref_out.iter().map(|v| (*v as f64).powi(2)).sum::<f64>()
                / ref_out.len() as f64)
                .sqrt();
            let err_rms = (ref_out
                .iter()
                .zip(&i8_out)
                .map(|(a, b)| (*a as f64 - *b as f64).powi(2))
                .sum::<f64>()
                / ref_out.len() as f64)
                .sqrt();
            let snr = 20.0 * (ref_rms / err_rms.max(1e-12)).log10();
            assert!(
                snr > 35.0,
                "FastInt8 fused LN+QKV+Attn SNR too low: {snr:.1} dB"
            );
        }
    }
}
