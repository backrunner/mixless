//! Metal 4 MPP (`mpp::tensor_ops::matmul2d`) kernels targeting Apple GPU
//! Neural Accelerators (NAX), auto-probed at runtime with seamless fallback.
use std::ffi::CStr;

/// Header for Metal 4 NAX kernels (includes MPP matmul2d + exact GELU).
pub(super) const MPP_HEADER: &CStr = c"
#if defined(__METAL_VERSION__) && (__METAL_VERSION__ >= 400) && defined(__HAVE_TENSOR__)
#include <metal_tensor>
#include <MetalPerformancePrimitives/MetalPerformancePrimitives.h>
#endif
inline float fast_erff(float a) {
    float r, s, t, u;
    t = metal::abs(a);
    s = a * a;
    if (t > 0.927734375f) {
        r = metal::fma(-1.72853470e-5f, t, 3.83197126e-4f);
        u = metal::fma(-3.88396438e-3f, t, 2.42546219e-2f);
        r = metal::fma(r, s, u);
        r = metal::fma(r, t, -1.06777877e-1f);
        r = metal::fma(r, t, -6.34846687e-1f);
        r = metal::fma(r, t, -1.28717512e-1f);
        r = metal::fma(r, t, -t);
        r = 1.0f - metal::exp(r);
        r = metal::copysign(r, a);
    } else {
        r = -5.96761703e-4f;
        r = metal::fma(r, s, 4.99119423e-3f);
        r = metal::fma(r, s, -2.67681349e-2f);
        r = metal::fma(r, s, 1.12819925e-1f);
        r = metal::fma(r, s, -3.76125336e-1f);
        r = metal::fma(r, s, 1.28379166e-1f);
        r = metal::fma(r, a, a);
    }
    return r;
}

inline float gelu_exact_f32(float x) {
    return 0.5f * x * (1.0f + fast_erff(x * 0.7071067811865475f));
}
";

/// Metal 4 NAX fused linear: out = [res +] [GELU(] a @ w^T + bias [)].
/// a: [M, K], w: [N, K], bias: [N], res: [M, N] (or dummy when !USE_RES), out: [M, N].
/// Preloads tile bias into threadgroup memory, accumulates in FP32 cooperative_tensor,
/// applies bias / GELU / residual in registers, and uses cooperative vector load/store.
pub(super) const NAX_LINEAR_SRC: &CStr = c"
#if defined(__METAL_VERSION__) && (__METAL_VERSION__ >= 400) && defined(__HAVE_TENSOR__)
    using namespace metal;
    using namespace mpp::tensor_ops;
    const int M = a_shape[0];
    const int K = a_shape[1];
    const int N = w_shape[0];
    const uint tid = thread_index_in_threadgroup;
    const int n0 = int(threadgroup_position_in_grid.x) * BN;
    const int m0 = int(threadgroup_position_in_grid.y) * BM;
    if (m0 >= M || n0 >= N) return;

    threadgroup float bias_tg[BN];
    for (uint i = tid; i < uint(BN); i += uint(NUM_SG * 32)) {
        bias_tg[i] = (n0 + int(i) < N) ? float(bias[n0 + int(i)]) : 0.0f;
    }

    constexpr auto desc = matmul2d_descriptor(
        BM, BN, static_cast<int>(dynamic_extent),
        false, true, false,
        matmul2d_descriptor::mode::multiply);
    matmul2d<desc, execution_simdgroups<NUM_SG>> op;

    auto tA = tensor<device T, dextents<int32_t, 2>, tensor_inline>(
        const_cast<device T*>(a), dextents<int32_t, 2>(K, M));
    auto tW = tensor<device T, dextents<int32_t, 2>, tensor_inline>(
        const_cast<device T*>(w), dextents<int32_t, 2>(K, N));
    auto tOut = tensor<device T, dextents<int32_t, 2>, tensor_inline>(
        out, dextents<int32_t, 2>(N, M));

    auto cT = op.template get_destination_cooperative_tensor<
        decltype(tA), decltype(tW), float>();

    const bool full = (m0 + BM <= M && n0 + BN <= N);
    if (full) {
        auto sA = tA.template slice<dynamic_extent, BM>(0, m0);
        auto sW = tW.template slice<dynamic_extent, BN>(0, n0);
        op.run(sA, sW, cT);
    } else {
        auto sA = tA.slice(0, m0);
        auto sW = tW.slice(0, n0);
        op.run(sA, sW, cT);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);

    auto outT = op.template get_destination_cooperative_tensor<
        decltype(tA), decltype(tW), T>();
    if (USE_RES) {
        auto tRes = tensor<device T, dextents<int32_t, 2>, tensor_inline>(
            const_cast<device T*>(res), dextents<int32_t, 2>(N, M));
        if (full) {
            outT.load(tRes.template slice<BN, BM>(n0, m0));
        } else {
            outT.load(tRes.slice(n0, m0));
        }
    }

    #pragma unroll
    for (uint16_t i = 0; i < cT.get_capacity(); ++i) {
        if (cT.is_valid_element(i)) {
            auto idx = cT.get_multidimensional_index(i);
            float v = cT[i] + bias_tg[int(idx[0])];
            if (DO_GELU) {
                v = gelu_exact_f32(v);
            }
            if (USE_RES) {
                v += float(outT[i]);
            }
            outT[i] = T(v);
        }
    }
    if (full) {
        outT.store(tOut.template slice<BN, BM>(n0, m0));
    } else {
        outT.store(tOut.slice(n0, m0));
    }
#endif
";

/// Metal 4 NAX FlashAttention (head_dim=64, scale=0.125) supporting both square
/// and rectangular (NQ != NK) attention with fused [B,H,NQ,64] -> [B,NQ,H*64] store.
/// Uses BQ=64, NUM_SG=4 with 16 KB threadgroup score/probability buffer (BK=128 for
/// T=half, BK=64 for T=float) and optional 8 KB threadgroup Q preload (CACHE_Q=true
/// for T=half, cutting global K/V reads by 50% and Q reads by 18x while staying at
/// 25.3 KB < 32 KB threadgroup memory). Online softmax & output accumulation stay
/// in FP32 with 2-row ILP and skip-rescale when no row max changes in a K-tile.
pub(super) const NAX_FLASH_ATTN_SRC: &CStr = c"
#if defined(__METAL_VERSION__) && (__METAL_VERSION__ >= 400) && defined(__HAVE_TENSOR__)
    using namespace metal;
    using namespace mpp::tensor_ops;
    const int H = q_shape[1];
    const int NQ = q_shape[2];
    const int NK = k_shape[2];
    const uint tid = thread_index_in_threadgroup;
    const uint sg = simdgroup_index_in_threadgroup;
    const uint lane = thread_index_in_simdgroup;
    const int q0 = int(threadgroup_position_in_grid.x) * BQ;
    const int h_idx = int(threadgroup_position_in_grid.y);
    const int b_idx = int(threadgroup_position_in_grid.z);
    if (q0 >= NQ) return;

    const size_t q_off = (size_t(b_idx) * size_t(H) + size_t(h_idx)) * size_t(NQ) * 64;
    const size_t kv_off = (size_t(b_idx) * size_t(H) + size_t(h_idx)) * size_t(NK) * 64;

    auto tQ = tensor<device T, dextents<int32_t, 2>, tensor_inline>(
        const_cast<device T*>(q + q_off), dextents<int32_t, 2>(64, NQ));
    auto tK = tensor<device T, dextents<int32_t, 2>, tensor_inline>(
        const_cast<device T*>(k + kv_off), dextents<int32_t, 2>(64, NK));
    auto tV = tensor<device T, dextents<int32_t, 2>, tensor_inline>(
        const_cast<device T*>(v + kv_off), dextents<int32_t, 2>(64, NK));

    constexpr auto desc_qk = matmul2d_descriptor(
        BQ, BK, 64, false, true, false, matmul2d_descriptor::mode::multiply);
    constexpr auto desc_pv = matmul2d_descriptor(
        BQ, 64, BK, false, false, false, matmul2d_descriptor::mode::multiply_accumulate);

    matmul2d<desc_qk, execution_simdgroups<NUM_SG>> op_qk;
    matmul2d<desc_pv, execution_simdgroups<NUM_SG>> op_pv;

    threadgroup T smem_buf[BQ * BK];
    threadgroup T q_smem[CACHE_Q ? (BQ * 64) : 1];
    threadgroup float row_max[BQ];
    threadgroup float row_sum[BQ];
    threadgroup float row_scale[BQ];
    threadgroup uint tile_changed;

    for (uint r = tid; r < uint(BQ); r += uint(NUM_SG * 32)) {
        row_max[r] = -INFINITY;
        row_sum[r] = 0.0f;
    }
    if constexpr (CACHE_Q) {
        const int q_valid = metal::min(BQ, NQ - q0);
        for (int idx4 = int(tid); idx4 < BQ * 16; idx4 += NUM_SG * 32) {
            int r = idx4 >> 4;
            int c4 = (idx4 & 15) << 2;
            vec<T, 4> val = (r < q_valid)
                ? *reinterpret_cast<const device vec<T, 4>*>(q + q_off + (size_t(q0 + r) << 6) + size_t(c4))
                : vec<T, 4>(T(0));
            *reinterpret_cast<threadgroup vec<T, 4>*>(q_smem + (r << 6) + c4) = val;
        }
    }

    auto tS_smem = tensor<threadgroup T, extents<int32_t, BK, BQ>, tensor_inline>(
        smem_buf, extents<int32_t, BK, BQ>());
    auto oT = op_pv.template get_destination_cooperative_tensor<
        decltype(tS_smem), decltype(tV), float>();
    #pragma unroll
    for (uint16_t i = 0; i < oT.get_capacity(); ++i) {
        if (oT.is_valid_element(i)) oT[i] = 0.0f;
    }

    const bool full_q = (q0 + BQ <= NQ);
    constexpr float SCALE_LOG2E = 0.125f * 1.4426950408889634f;
    constexpr int VPT = BK / 32; // 4 for BK=128 (half), 2 for BK=64 (float)
    threadgroup_barrier(mem_flags::mem_threadgroup);

    for (int k0 = 0; k0 < NK; k0 += BK) {
        const bool full_k = (k0 + BK <= NK);
        if (tid == 0) tile_changed = 0;
        if constexpr (CACHE_Q) {
            auto tQ_smem = tensor<threadgroup T, extents<int32_t, 64, BQ>, tensor_inline>(
                q_smem, extents<int32_t, 64, BQ>());
            if (full_k) {
                auto sK = tK.template slice<64, BK>(0, k0);
                op_qk.run(tQ_smem, sK, tS_smem);
            } else {
                auto sK = tK.slice(0, k0);
                op_qk.run(tQ_smem, sK, tS_smem);
            }
        } else if (full_q && full_k) {
            auto sQ = tQ.template slice<64, BQ>(0, q0);
            auto sK = tK.template slice<64, BK>(0, k0);
            op_qk.run(sQ, sK, tS_smem);
        } else {
            auto sQ = tQ.slice(0, q0);
            auto sK = tK.slice(0, k0);
            op_qk.run(sQ, sK, tS_smem);
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);

        if constexpr (VPT == 4) {
            const int c0 = int(lane) * 4;
            if (full_k) {
                for (int r0 = int(sg) * 2; r0 < BQ; r0 += NUM_SG * 2) {
                    int r1 = r0 + 1;
                    vec<T, 4> sv0 = *reinterpret_cast<threadgroup vec<T, 4>*>(smem_buf + r0 * BK + c0);
                    vec<T, 4> sv1 = *reinterpret_cast<threadgroup vec<T, 4>*>(smem_buf + r1 * BK + c0);
                    float a0 = float(sv0.x), a1 = float(sv0.y), a2 = float(sv0.z), a3 = float(sv0.w);
                    float b0 = float(sv1.x), b1 = float(sv1.y), b2 = float(sv1.z), b3 = float(sv1.w);
                    float mb0 = metal::simd_max(metal::max(metal::max(a0, a1), metal::max(a2, a3)));
                    float mb1 = metal::simd_max(metal::max(metal::max(b0, b1), metal::max(b2, b3)));
                    float mo0 = row_max[r0];
                    float mo1 = row_max[r1];
                    float mn0 = metal::max(mo0, mb0);
                    float mn1 = metal::max(mo1, mb1);
                    float ms0 = mn0 * SCALE_LOG2E;
                    float ms1 = mn1 * SCALE_LOG2E;
                    float p00 = metal::exp2(metal::fma(a0, SCALE_LOG2E, -ms0));
                    float p01 = metal::exp2(metal::fma(a1, SCALE_LOG2E, -ms0));
                    float p02 = metal::exp2(metal::fma(a2, SCALE_LOG2E, -ms0));
                    float p03 = metal::exp2(metal::fma(a3, SCALE_LOG2E, -ms0));
                    float p10 = metal::exp2(metal::fma(b0, SCALE_LOG2E, -ms1));
                    float p11 = metal::exp2(metal::fma(b1, SCALE_LOG2E, -ms1));
                    float p12 = metal::exp2(metal::fma(b2, SCALE_LOG2E, -ms1));
                    float p13 = metal::exp2(metal::fma(b3, SCALE_LOG2E, -ms1));
                    *reinterpret_cast<threadgroup vec<T, 4>*>(smem_buf + r0 * BK + c0) =
                        vec<T, 4>(T(p00), T(p01), T(p02), T(p03));
                    *reinterpret_cast<threadgroup vec<T, 4>*>(smem_buf + r1 * BK + c0) =
                        vec<T, 4>(T(p10), T(p11), T(p12), T(p13));
                    float lb0 = metal::simd_sum((p00 + p01) + (p02 + p03));
                    float lb1 = metal::simd_sum((p10 + p11) + (p12 + p13));
                    if (lane == 0) {
                        bool ch0 = (k0 > 0) && (mn0 > mo0);
                        bool ch1 = (k0 > 0) && (mn1 > mo1);
                        if (ch0 || ch1) tile_changed = 1;
                        float sc0 = ch0 ? metal::exp2((mo0 - mn0) * SCALE_LOG2E) : 1.0f;
                        float sc1 = ch1 ? metal::exp2((mo1 - mn1) * SCALE_LOG2E) : 1.0f;
                        row_scale[r0] = sc0;
                        row_scale[r1] = sc1;
                        row_max[r0] = mn0;
                        row_max[r1] = mn1;
                        row_sum[r0] = (k0 == 0) ? lb0 : (ch0 ? metal::fma(row_sum[r0], sc0, lb0) : (row_sum[r0] + lb0));
                        row_sum[r1] = (k0 == 0) ? lb1 : (ch1 ? metal::fma(row_sum[r1], sc1, lb1) : (row_sum[r1] + lb1));
                    }
                }
            } else {
                const bool v0 = (k0 + c0 < NK);
                const bool v1 = (k0 + c0 + 1 < NK);
                const bool v2 = (k0 + c0 + 2 < NK);
                const bool v3 = (k0 + c0 + 3 < NK);
                for (int r = int(sg); r < BQ; r += NUM_SG) {
                    vec<T, 4> sv = *reinterpret_cast<threadgroup vec<T, 4>*>(smem_buf + r * BK + c0);
                    float x0 = v0 ? float(sv.x) : -INFINITY;
                    float x1 = v1 ? float(sv.y) : -INFINITY;
                    float x2 = v2 ? float(sv.z) : -INFINITY;
                    float x3 = v3 ? float(sv.w) : -INFINITY;
                    float mb = metal::simd_max(metal::max(metal::max(x0, x1), metal::max(x2, x3)));
                    float mo = row_max[r];
                    float mn = metal::max(mo, mb);
                    float ms = mn * SCALE_LOG2E;
                    float p0 = v0 ? metal::exp2(metal::fma(x0, SCALE_LOG2E, -ms)) : 0.0f;
                    float p1 = v1 ? metal::exp2(metal::fma(x1, SCALE_LOG2E, -ms)) : 0.0f;
                    float p2 = v2 ? metal::exp2(metal::fma(x2, SCALE_LOG2E, -ms)) : 0.0f;
                    float p3 = v3 ? metal::exp2(metal::fma(x3, SCALE_LOG2E, -ms)) : 0.0f;
                    *reinterpret_cast<threadgroup vec<T, 4>*>(smem_buf + r * BK + c0) =
                        vec<T, 4>(T(p0), T(p1), T(p2), T(p3));
                    float lb = metal::simd_sum((p0 + p1) + (p2 + p3));
                    if (lane == 0) {
                        bool ch = (k0 > 0) && (mn > mo);
                        if (ch) tile_changed = 1;
                        float sc = ch ? metal::exp2((mo - mn) * SCALE_LOG2E) : 1.0f;
                        row_scale[r] = sc;
                        row_max[r] = mn;
                        row_sum[r] = (k0 == 0) ? lb : (ch ? metal::fma(row_sum[r], sc, lb) : (row_sum[r] + lb));
                    }
                }
            }
        } else {
            const int c0 = int(lane) * 2;
            if (full_k) {
                for (int r0 = int(sg) * 2; r0 < BQ; r0 += NUM_SG * 2) {
                    int r1 = r0 + 1;
                    vec<T, 2> sv0 = *reinterpret_cast<threadgroup vec<T, 2>*>(smem_buf + r0 * BK + c0);
                    vec<T, 2> sv1 = *reinterpret_cast<threadgroup vec<T, 2>*>(smem_buf + r1 * BK + c0);
                    float a0 = float(sv0.x), a1 = float(sv0.y);
                    float b0 = float(sv1.x), b1 = float(sv1.y);
                    float mb0 = metal::simd_max(metal::max(a0, a1));
                    float mb1 = metal::simd_max(metal::max(b0, b1));
                    float mo0 = row_max[r0];
                    float mo1 = row_max[r1];
                    float mn0 = metal::max(mo0, mb0);
                    float mn1 = metal::max(mo1, mb1);
                    float ms0 = mn0 * SCALE_LOG2E;
                    float ms1 = mn1 * SCALE_LOG2E;
                    float p00 = metal::exp2(metal::fma(a0, SCALE_LOG2E, -ms0));
                    float p01 = metal::exp2(metal::fma(a1, SCALE_LOG2E, -ms0));
                    float p10 = metal::exp2(metal::fma(b0, SCALE_LOG2E, -ms1));
                    float p11 = metal::exp2(metal::fma(b1, SCALE_LOG2E, -ms1));
                    *reinterpret_cast<threadgroup vec<T, 2>*>(smem_buf + r0 * BK + c0) = vec<T, 2>(T(p00), T(p01));
                    *reinterpret_cast<threadgroup vec<T, 2>*>(smem_buf + r1 * BK + c0) = vec<T, 2>(T(p10), T(p11));
                    float lb0 = metal::simd_sum(p00 + p01);
                    float lb1 = metal::simd_sum(p10 + p11);
                    if (lane == 0) {
                        bool ch0 = (k0 > 0) && (mn0 > mo0);
                        bool ch1 = (k0 > 0) && (mn1 > mo1);
                        if (ch0 || ch1) tile_changed = 1;
                        float sc0 = ch0 ? metal::exp2((mo0 - mn0) * SCALE_LOG2E) : 1.0f;
                        float sc1 = ch1 ? metal::exp2((mo1 - mn1) * SCALE_LOG2E) : 1.0f;
                        row_scale[r0] = sc0;
                        row_scale[r1] = sc1;
                        row_max[r0] = mn0;
                        row_max[r1] = mn1;
                        row_sum[r0] = (k0 == 0) ? lb0 : (ch0 ? metal::fma(row_sum[r0], sc0, lb0) : (row_sum[r0] + lb0));
                        row_sum[r1] = (k0 == 0) ? lb1 : (ch1 ? metal::fma(row_sum[r1], sc1, lb1) : (row_sum[r1] + lb1));
                    }
                }
            } else {
                const bool v0_ok = (k0 + c0 < NK);
                const bool v1_ok = (k0 + c0 + 1 < NK);
                for (int r = int(sg); r < BQ; r += NUM_SG) {
                    vec<T, 2> sv = *reinterpret_cast<threadgroup vec<T, 2>*>(smem_buf + r * BK + c0);
                    float x0 = v0_ok ? float(sv.x) : -INFINITY;
                    float x1 = v1_ok ? float(sv.y) : -INFINITY;
                    float mb = metal::simd_max(metal::max(x0, x1));
                    float mo = row_max[r];
                    float mn = metal::max(mo, mb);
                    float ms = mn * SCALE_LOG2E;
                    float p0 = v0_ok ? metal::exp2(metal::fma(x0, SCALE_LOG2E, -ms)) : 0.0f;
                    float p1 = v1_ok ? metal::exp2(metal::fma(x1, SCALE_LOG2E, -ms)) : 0.0f;
                    *reinterpret_cast<threadgroup vec<T, 2>*>(smem_buf + r * BK + c0) = vec<T, 2>(T(p0), T(p1));
                    float lb = metal::simd_sum(p0 + p1);
                    if (lane == 0) {
                        bool ch = (k0 > 0) && (mn > mo);
                        if (ch) tile_changed = 1;
                        float sc = ch ? metal::exp2((mo - mn) * SCALE_LOG2E) : 1.0f;
                        row_scale[r] = sc;
                        row_max[r] = mn;
                        row_sum[r] = (k0 == 0) ? lb : (ch ? metal::fma(row_sum[r], sc, lb) : (row_sum[r] + lb));
                    }
                }
            }
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);

        if (k0 > 0 && tile_changed != 0) {
            #pragma unroll
            for (uint16_t i = 0; i < oT.get_capacity(); ++i) {
                if (oT.is_valid_element(i)) {
                    auto idx = oT.get_multidimensional_index(i);
                    oT[i] *= row_scale[int(idx[1])];
                }
            }
        }

        if (full_k) {
            auto sV = tV.template slice<64, BK>(0, k0);
            op_pv.run(tS_smem, sV, oT);
        } else {
            auto sV = tV.slice(0, k0);
            op_pv.run(tS_smem, sV, oT);
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);
    }

    for (uint r = tid; r < uint(BQ); r += uint(NUM_SG * 32)) {
        row_sum[r] = 1.0f / row_sum[r];
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);

    auto outT = op_pv.template get_destination_cooperative_tensor<
        decltype(tS_smem), decltype(tV), T>();
    #pragma unroll
    for (uint16_t i = 0; i < oT.get_capacity(); ++i) {
        if (oT.is_valid_element(i)) {
            auto idx = oT.get_multidimensional_index(i);
            outT[i] = T(oT[i] * row_sum[int(idx[1])]);
        }
    }
    const size_t out_base = (size_t(b_idx) * size_t(NQ) + size_t(q0)) * size_t(H * 64) + size_t(h_idx) * 64;
    int q_rem = metal::min(BQ, NQ - q0);
    auto tOut = tensor<device T, dextents<int32_t, 2>, tensor_inline>(
        out + out_base, dextents<int32_t, 2>(64, q_rem), array<int32_t, 2>{1, H * 64});
    outT.store(tOut);
#endif
";

/// Runtime capability probe that compiles and executes a tiny MPP matmul2d op.
pub(super) const NAX_PROBE_SRC: &CStr = c"
#if defined(__METAL_VERSION__) && (__METAL_VERSION__ >= 400) && defined(__HAVE_TENSOR__)
    using namespace metal;
    using namespace mpp::tensor_ops;
    constexpr auto desc = matmul2d_descriptor(
        16, 16, 16, false, true, false, matmul2d_descriptor::mode::multiply);
    matmul2d<desc, execution_simdgroup> op;
    auto tA = tensor<device float, dextents<int32_t, 2>, tensor_inline>(
        const_cast<device float*>(x), dextents<int32_t, 2>(16, 16));
    auto tOut = tensor<device float, dextents<int32_t, 2>, tensor_inline>(
        out, dextents<int32_t, 2>(16, 16));
    op.run(tA, tA, tOut);
#else
    if (thread_position_in_grid.x == 0) out[0] = 0.0f;
#endif
";
