//! Opt-in lossy W8A8 INT8 acceleration kernels for Metal 4 NAX GPUs.
//! Fuses per-row symmetric INT8 activation quantization into LayerNorm,
//! Gather-Transpose-LN, Fusion-Pair-LN, and QKV-RoPE-Split (zero extra quant
//! passes), accelerating QKV/FFN-up GEMMs and QK^T attention while keeping
//! Out, FFN-down (GELU), Encoder and Decoder in FP16 (~39.7 dB SNR vs FP32).
use super::super::super::graph::{Attention, Layer, Rotary, Tensor};
use super::super::{failed, Api, Array, Device, Handle, FLOAT, HALF};
use super::{nax::MPP_HEADER, MetalKernel, TemplateArg};
use crate::Result;
use std::{cell::RefCell, collections::HashMap, ffi::CStr, rc::Rc};

const INT8: i32 = 5;

/// One-time per-output-channel symmetric INT8 weight quantizer (compile-time NT, ITERS).
const QUANT_W_I8_SRC: &CStr = c"
    const uint K = uint(x_shape[1]);
    const uint k4 = K / 4;
    const uint nsg = uint(NT) / 32;
    const uint tid = thread_index_in_threadgroup;
    const uint sg = simdgroup_index_in_threadgroup;
    const uint lane = thread_index_in_simdgroup;
    const uint row = threadgroup_position_in_grid.y;
    const size_t base = size_t(row) * size_t(k4);

    vec<half, 4> reg[ITERS];
    float amax = 0.0f;
    #pragma unroll
    for (uint it = 0; it < uint(ITERS); ++it) {
        vec<half, 4> v = reinterpret_cast<const device vec<half, 4>*>(x)[base + it * uint(NT) + tid];
        reg[it] = v;
        amax = metal::max(amax, metal::max(metal::max(metal::abs(float(v.x)), metal::abs(float(v.y))),
                                           metal::max(metal::abs(float(v.z)), metal::abs(float(v.w)))));
    }
    amax = metal::simd_max(amax);
    threadgroup float scratch[8];
    threadgroup float sh_inv;
    if (lane == 0) scratch[sg] = amax;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = metal::simd_max((lane < nsg) ? scratch[lane] : 0.0f);
        if (lane == 0) {
            out_sc[row] = (tot > 1e-8f) ? (tot * (1.0f / 127.0f)) : 1.0f;
            sh_inv = (tot > 1e-8f) ? (127.0f / tot) : 0.0f;
        }
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float inv = sh_inv;
    #pragma unroll
    for (uint it = 0; it < uint(ITERS); ++it) {
        vec<half, 4> v = reg[it];
        reinterpret_cast<device vec<int8_t, 4>*>(out_q)[base + it * uint(NT) + tid] = vec<int8_t, 4>(
            int8_t(metal::clamp(metal::rint(float(v.x) * inv), -127.0f, 127.0f)),
            int8_t(metal::clamp(metal::rint(float(v.y) * inv), -127.0f, 127.0f)),
            int8_t(metal::clamp(metal::rint(float(v.z) * inv), -127.0f, 127.0f)),
            int8_t(metal::clamp(metal::rint(float(v.w) * inv), -127.0f, 127.0f)));
    }
";

/// Fused LayerNorm + per-row symmetric INT8 quantization (half output write BW).
const LN4_I8_SRC: &CStr = c"
    const uint C = uint(x_shape[1]);
    const uint c4 = C / 4;
    const uint nsg = c4 / 32;
    const uint tid = thread_index_in_threadgroup;
    const uint sg = simdgroup_index_in_threadgroup;
    const uint lane = thread_index_in_simdgroup;
    const uint row = threadgroup_position_in_grid.y;
    const size_t off = size_t(row) * size_t(c4) + size_t(tid);

    vec<half, 4> v = reinterpret_cast<const device vec<half, 4>*>(x)[off];
    float f0 = float(v.x), f1 = float(v.y), f2 = float(v.z), f3 = float(v.w);
    threadgroup float scratch[8];
    threadgroup float shared_mean;
    threadgroup float shared_inv;
    threadgroup float shared_qinv;

    float psum = metal::simd_sum(f0 + f1 + f2 + f3);
    if (lane == 0) scratch[sg] = psum;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = metal::simd_sum((lane < nsg) ? scratch[lane] : 0.0f);
        if (lane == 0) shared_mean = tot * (1.0f / float(C));
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float mean = shared_mean;

    float d0 = f0 - mean, d1 = f1 - mean, d2 = f2 - mean, d3 = f3 - mean;
    float pvar = metal::simd_sum(d0 * d0 + d1 * d1 + d2 * d2 + d3 * d3);
    if (lane == 0) scratch[sg] = pvar;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = metal::simd_sum((lane < nsg) ? scratch[lane] : 0.0f);
        if (lane == 0) shared_inv = metal::rsqrt(tot * (1.0f / float(C)) + 1e-5f);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float inv = shared_inv;

    vec<half, 4> w = reinterpret_cast<const device vec<half, 4>*>(weight)[tid];
    vec<half, 4> b = reinterpret_cast<const device vec<half, 4>*>(bias)[tid];
    float y0 = d0 * inv * float(w.x) + float(b.x);
    float y1 = d1 * inv * float(w.y) + float(b.y);
    float y2 = d2 * inv * float(w.z) + float(b.z);
    float y3 = d3 * inv * float(w.w) + float(b.w);

    float amax = metal::simd_max(metal::max(metal::max(metal::abs(y0), metal::abs(y1)),
                                            metal::max(metal::abs(y2), metal::abs(y3))));
    if (lane == 0) scratch[sg] = amax;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = metal::simd_max((lane < nsg) ? scratch[lane] : 0.0f);
        if (lane == 0) {
            out_sc[row] = (tot > 1e-8f) ? (tot * (1.0f / 127.0f)) : 1.0f;
            shared_qinv = (tot > 1e-8f) ? (127.0f / tot) : 0.0f;
        }
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float qinv = shared_qinv;
    reinterpret_cast<device vec<int8_t, 4>*>(out_q)[off] = vec<int8_t, 4>(
        int8_t(metal::clamp(metal::rint(y0 * qinv), -127.0f, 127.0f)),
        int8_t(metal::clamp(metal::rint(y1 * qinv), -127.0f, 127.0f)),
        int8_t(metal::clamp(metal::rint(y2 * qinv), -127.0f, 127.0f)),
        int8_t(metal::clamp(metal::rint(y3 * qinv), -127.0f, 127.0f)));
";

/// Fused gather-transpose + LayerNorm + per-row INT8 quantization.
const GATHER_TRANSPOSE_LN_I8_SRC: &CStr = c"
    const uint D0 = uint(src_shape[0]);
    const uint S = uint(src_shape[1]);
    const uint D2 = uint(src_shape[2]);
    const uint C = uint(src_shape[3]);
    const uint START = uint(start_buf[0]);
    const uint tid = thread_index_in_threadgroup;
    const uint sg = simdgroup_index_in_threadgroup;
    const uint lane = thread_index_in_simdgroup;
    const uint sd0 = threadgroup_position_in_grid.y;
    const uint l = threadgroup_position_in_grid.z;
    const uint s = sd0 / D0;
    const uint d0 = sd0 - s * D0;
    const uint d2 = START + l;
    const uint c4 = C / 4;
    const uint nsg = c4 / 32;

    const size_t src_row = ((size_t(d0) * size_t(S) + size_t(s)) * size_t(D2) + size_t(d2)) * size_t(c4);
    const size_t row_idx = size_t(l) * size_t(S * D0) + size_t(sd0);
    const size_t dst_row = row_idx * size_t(c4);

    vec<half, 4> v = reinterpret_cast<const device vec<half, 4>*>(src)[src_row + tid];
    reinterpret_cast<device vec<half, 4>*>(x_out)[dst_row + tid] = v;

    float f0 = float(v.x), f1 = float(v.y), f2 = float(v.z), f3 = float(v.w);
    threadgroup float scratch[8];
    threadgroup float shared_mean;
    threadgroup float shared_inv;
    threadgroup float shared_qinv;

    float psum = metal::simd_sum(f0 + f1 + f2 + f3);
    if (lane == 0) scratch[sg] = psum;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = metal::simd_sum((lane < nsg) ? scratch[lane] : 0.0f);
        if (lane == 0) shared_mean = tot * (1.0f / float(C));
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float mean = shared_mean;

    float d0v = f0 - mean, d1v = f1 - mean, d2v = f2 - mean, d3v = f3 - mean;
    float pvar = metal::simd_sum(d0v * d0v + d1v * d1v + d2v * d2v + d3v * d3v);
    if (lane == 0) scratch[sg] = pvar;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = metal::simd_sum((lane < nsg) ? scratch[lane] : 0.0f);
        if (lane == 0) shared_inv = metal::rsqrt(tot * (1.0f / float(C)) + 1e-5f);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float inv = shared_inv;

    vec<half, 4> w = reinterpret_cast<const device vec<half, 4>*>(weight)[tid];
    vec<half, 4> b = reinterpret_cast<const device vec<half, 4>*>(bias)[tid];
    float y0 = d0v * inv * float(w.x) + float(b.x);
    float y1 = d1v * inv * float(w.y) + float(b.y);
    float y2 = d2v * inv * float(w.z) + float(b.z);
    float y3 = d3v * inv * float(w.w) + float(b.w);

    float amax = metal::simd_max(metal::max(metal::max(metal::abs(y0), metal::abs(y1)),
                                            metal::max(metal::abs(y2), metal::abs(y3))));
    if (lane == 0) scratch[sg] = amax;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = metal::simd_max((lane < nsg) ? scratch[lane] : 0.0f);
        if (lane == 0) {
            norm_sc[row_idx] = (tot > 1e-8f) ? (tot * (1.0f / 127.0f)) : 1.0f;
            shared_qinv = (tot > 1e-8f) ? (127.0f / tot) : 0.0f;
        }
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float qinv = shared_qinv;
    reinterpret_cast<device vec<int8_t, 4>*>(norm_q)[dst_row + tid] = vec<int8_t, 4>(
        int8_t(metal::clamp(metal::rint(y0 * qinv), -127.0f, 127.0f)),
        int8_t(metal::clamp(metal::rint(y1 * qinv), -127.0f, 127.0f)),
        int8_t(metal::clamp(metal::rint(y2 * qinv), -127.0f, 127.0f)),
        int8_t(metal::clamp(metal::rint(y3 * qinv), -127.0f, 127.0f)));
";

/// Fused fusion-pair assembly + LayerNorm + per-row INT8 quantization.
const FUSION_PAIR_LN_I8_SRC: &CStr = c"
    const uint F_ST = uint(x_shape[1]);
    const uint T_LEN = uint(x_shape[2]);
    const uint C = uint(x_shape[3]);
    const uint START = uint(start_buf[0]);
    const uint c4 = C / 4;
    const uint nsg = c4 / 32;
    const uint tid = thread_index_in_threadgroup;
    const uint sg = simdgroup_index_in_threadgroup;
    const uint lane = thread_index_in_simdgroup;
    const uint t2 = threadgroup_position_in_grid.y;
    const uint l = threadgroup_position_in_grid.z;
    const uint row = START + l;
    const uint bh = row / F_ST;
    const uint f = row - bh * F_ST;

    vec<half, 4> v;
    if (t2 < T_LEN) {
        const size_t x_off = ((size_t(bh) * size_t(F_ST) + size_t(f)) * size_t(T_LEN) + size_t(t2)) * size_t(c4) + size_t(tid);
        v = reinterpret_cast<const device vec<half, 4>*>(x)[x_off];
    } else {
        const size_t s_off = (size_t(f) * size_t(T_LEN) + size_t(t2 - T_LEN)) * size_t(c4) + size_t(tid);
        v = reinterpret_cast<const device vec<half, 4>*>(skip)[s_off];
    }
    const size_t row_idx = size_t(l) * size_t(2 * T_LEN) + size_t(t2);
    const size_t dst_off = row_idx * size_t(c4) + size_t(tid);
    reinterpret_cast<device vec<half, 4>*>(x_out)[dst_off] = v;

    float f0 = float(v.x), f1 = float(v.y), f2 = float(v.z), f3 = float(v.w);
    threadgroup float scratch[8];
    threadgroup float shared_mean;
    threadgroup float shared_inv;
    threadgroup float shared_qinv;

    float psum = metal::simd_sum(f0 + f1 + f2 + f3);
    if (lane == 0) scratch[sg] = psum;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = metal::simd_sum((lane < nsg) ? scratch[lane] : 0.0f);
        if (lane == 0) shared_mean = tot * (1.0f / float(C));
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float mean = shared_mean;

    float d0 = f0 - mean, d1 = f1 - mean, d2 = f2 - mean, d3 = f3 - mean;
    float pvar = metal::simd_sum(d0 * d0 + d1 * d1 + d2 * d2 + d3 * d3);
    if (lane == 0) scratch[sg] = pvar;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = metal::simd_sum((lane < nsg) ? scratch[lane] : 0.0f);
        if (lane == 0) shared_inv = metal::rsqrt(tot * (1.0f / float(C)) + 1e-5f);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float inv = shared_inv;

    vec<half, 4> w = reinterpret_cast<const device vec<half, 4>*>(weight)[tid];
    vec<half, 4> b = reinterpret_cast<const device vec<half, 4>*>(bias)[tid];
    float y0 = d0 * inv * float(w.x) + float(b.x);
    float y1 = d1 * inv * float(w.y) + float(b.y);
    float y2 = d2 * inv * float(w.z) + float(b.z);
    float y3 = d3 * inv * float(w.w) + float(b.w);

    float amax = metal::simd_max(metal::max(metal::max(metal::abs(y0), metal::abs(y1)),
                                            metal::max(metal::abs(y2), metal::abs(y3))));
    if (lane == 0) scratch[sg] = amax;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = metal::simd_max((lane < nsg) ? scratch[lane] : 0.0f);
        if (lane == 0) {
            norm_sc[row_idx] = (tot > 1e-8f) ? (tot * (1.0f / 127.0f)) : 1.0f;
            shared_qinv = (tot > 1e-8f) ? (127.0f / tot) : 0.0f;
        }
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float qinv = shared_qinv;
    reinterpret_cast<device vec<int8_t, 4>*>(norm_q)[dst_off] = vec<int8_t, 4>(
        int8_t(metal::clamp(metal::rint(y0 * qinv), -127.0f, 127.0f)),
        int8_t(metal::clamp(metal::rint(y1 * qinv), -127.0f, 127.0f)),
        int8_t(metal::clamp(metal::rint(y2 * qinv), -127.0f, 127.0f)),
        int8_t(metal::clamp(metal::rint(y3 * qinv), -127.0f, 127.0f)));
";

/// Metal 4 NAX W8A8 INT8 Linear (int8 x int8 -> int32) with threadgroup-cached
/// scales/bias and fused GELU/residual epilogue.
const NAX_LIN_I8_SRC: &CStr = c"
#if defined(__METAL_VERSION__) && (__METAL_VERSION__ >= 400) && defined(__HAVE_TENSOR__)
    using namespace metal;
    using namespace mpp::tensor_ops;
    const int M = a_q_shape[0];
    const int K = a_q_shape[1];
    const int N = w_q_shape[0];
    const uint tid = thread_index_in_threadgroup;
    const int n0 = int(threadgroup_position_in_grid.x) * BN;
    const int m0 = int(threadgroup_position_in_grid.y) * BM;
    if (m0 >= M || n0 >= N) return;

    threadgroup float a_sc_tg[BM];
    threadgroup float w_sc_tg[BN];
    threadgroup float bias_tg[BN];
    for (uint i = tid; i < uint(BM); i += uint(NUM_SG * 32)) {
        a_sc_tg[i] = (m0 + int(i) < M) ? a_sc[m0 + int(i)] : 0.0f;
    }
    for (uint i = tid; i < uint(BN); i += uint(NUM_SG * 32)) {
        w_sc_tg[i] = (n0 + int(i) < N) ? w_sc[n0 + int(i)] : 0.0f;
        bias_tg[i] = (n0 + int(i) < N) ? float(bias[n0 + int(i)]) : 0.0f;
    }

    constexpr auto desc = matmul2d_descriptor(
        BM, BN, static_cast<int>(dynamic_extent),
        false, true, false, matmul2d_descriptor::mode::multiply);
    matmul2d<desc, execution_simdgroups<NUM_SG>> op;

    auto tA = tensor<device int8_t, dextents<int32_t, 2>, tensor_inline>(
        const_cast<device int8_t*>(a_q), dextents<int32_t, 2>(K, M));
    auto tW = tensor<device int8_t, dextents<int32_t, 2>, tensor_inline>(
        const_cast<device int8_t*>(w_q), dextents<int32_t, 2>(K, N));
    auto tOut = tensor<device half, dextents<int32_t, 2>, tensor_inline>(
        out, dextents<int32_t, 2>(N, M));
    auto cT = op.template get_destination_cooperative_tensor<decltype(tA), decltype(tW), int32_t>();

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

    auto outT = op.template get_destination_cooperative_tensor<decltype(tA), decltype(tW), half>();
    if (USE_RES) {
        auto tRes = tensor<device half, dextents<int32_t, 2>, tensor_inline>(
            const_cast<device half*>(res), dextents<int32_t, 2>(N, M));
        if (full) outT.load(tRes.template slice<BN, BM>(n0, m0));
        else outT.load(tRes.slice(n0, m0));
    }
    #pragma unroll
    for (uint16_t i = 0; i < cT.get_capacity(); ++i) {
        if (cT.is_valid_element(i)) {
            auto idx = cT.get_multidimensional_index(i);
            int c = int(idx[0]);
            int r = int(idx[1]);
            float v = metal::fma(float(cT[i]), a_sc_tg[r] * w_sc_tg[c], bias_tg[c]);
            if (DO_GELU) v = gelu_exact_f32(v);
            if (USE_RES) v += float(outT[i]);
            outT[i] = half(v);
        }
    }
    if (full) outT.store(tOut.template slice<BN, BM>(n0, m0));
    else outT.store(tOut.slice(n0, m0));
#endif
";

/// Fused QKV split + RMSNorm + RoPE + per-token symmetric INT8 quantization for Q and K.
const QKV_ROPE_SPLIT_I8_SRC: &CStr = c"
    const uint N = uint(qkv_shape[1]);
    const uint H = uint(qkv_shape[2]) / 192;
    const uint lane = thread_index_in_simdgroup;
    const uint h = thread_position_in_threadgroup.y;
    const uint bn = threadgroup_position_in_grid.z;
    const uint b = bn / N;
    const uint n = bn - b * N;
    const size_t C = size_t(H) * 64;
    const size_t base = size_t(bn) * (3 * C) + size_t(h) * 64;
    const uint i0 = lane * 2;
    const size_t tok_idx = (size_t(b) * size_t(H) + size_t(h)) * size_t(N) + size_t(n);
    const size_t out_off = tok_idx * 64 + i0;

    const float c_val = float(cos_tab[size_t(n) * 32 + lane]);
    const float s_val = float(sin_tab[size_t(n) * 32 + lane]);

    vec<half, 2> qv = *(const device vec<half, 2>*)(qkv + base + i0);
    float q0 = float(qv.x), q1 = float(qv.y);
    float q_inv = metal::rsqrt(metal::simd_sum(q0 * q0 + q1 * q1) * (1.0f / 64.0f) + 1e-6f);
    vec<half, 2> qs = *(const device vec<half, 2>*)(q_scale + i0);
    q0 = q0 * q_inv * float(qs.x);
    q1 = q1 * q_inv * float(qs.y);
    float rq0 = q0 * c_val - q1 * s_val;
    float rq1 = q1 * c_val + q0 * s_val;
    float qmax = metal::simd_max(metal::max(metal::abs(rq0), metal::abs(rq1)));
    float q_sc_val = (qmax > 1e-8f) ? (qmax * (1.0f / 127.0f)) : 1.0f;
    float q_qi = (qmax > 1e-8f) ? (127.0f / qmax) : 0.0f;
    *(device vec<int8_t, 2>*)(q_i8 + out_off) = vec<int8_t, 2>(
        int8_t(metal::clamp(metal::rint(rq0 * q_qi), -127.0f, 127.0f)),
        int8_t(metal::clamp(metal::rint(rq1 * q_qi), -127.0f, 127.0f)));
    if (lane == 0) q_sc[tok_idx] = q_sc_val;

    vec<half, 2> kv = *(const device vec<half, 2>*)(qkv + base + C + i0);
    float k0 = float(kv.x), k1 = float(kv.y);
    float k_inv = metal::rsqrt(metal::simd_sum(k0 * k0 + k1 * k1) * (1.0f / 64.0f) + 1e-6f);
    vec<half, 2> ks = *(const device vec<half, 2>*)(k_scale + i0);
    k0 = k0 * k_inv * float(ks.x);
    k1 = k1 * k_inv * float(ks.y);
    float rk0 = k0 * c_val - k1 * s_val;
    float rk1 = k1 * c_val + k0 * s_val;
    float kmax = metal::simd_max(metal::max(metal::abs(rk0), metal::abs(rk1)));
    float k_sc_val = (kmax > 1e-8f) ? (kmax * (1.0f / 127.0f)) : 1.0f;
    float k_qi = (kmax > 1e-8f) ? (127.0f / kmax) : 0.0f;
    *(device vec<int8_t, 2>*)(k_i8 + out_off) = vec<int8_t, 2>(
        int8_t(metal::clamp(metal::rint(rk0 * k_qi), -127.0f, 127.0f)),
        int8_t(metal::clamp(metal::rint(rk1 * k_qi), -127.0f, 127.0f)));
    if (lane == 0) k_sc[tok_idx] = k_sc_val;

    *(device vec<half, 2>*)(v_out + out_off) = *(const device vec<half, 2>*)(qkv + base + 2 * C + i0);
";

/// Fused gather-transpose + LayerNorm + per-row INT8 quantization for final-block 6/12 pruning.
const GATHER_TRANSPOSE_LN_HEADS_I8_SRC: &CStr = c"
    const uint D0 = uint(src_shape[0]);
    const uint S = uint(src_shape[1]);
    const uint D2 = uint(src_shape[2]);
    const uint C = uint(src_shape[3]);
    const uint START = uint(start_buf[0]);
    const uint tid = thread_index_in_threadgroup;
    const uint sg = simdgroup_index_in_threadgroup;
    const uint lane = thread_index_in_simdgroup;
    const uint sd0 = threadgroup_position_in_grid.y;
    const uint l = threadgroup_position_in_grid.z;
    const uint s = sd0 / D0;
    const uint d0 = sd0 - s * D0;
    const uint d2 = START + l;
    const uint c4 = C / 4;
    const uint nsg = c4 / 32;
    const int kept_s = (s < 4) ? int(s) : ((s == 8) ? 4 : ((s == 10) ? 5 : -1));

    const size_t src_row = ((size_t(d0) * size_t(S) + size_t(s)) * size_t(D2) + size_t(d2)) * size_t(c4);
    const size_t full_idx = size_t(l) * size_t(S * D0) + size_t(sd0);
    const size_t full_row = full_idx * size_t(c4);

    vec<half, 4> v = reinterpret_cast<const device vec<half, 4>*>(src)[src_row + tid];
    size_t kept_idx = 0;
    size_t kept_row = 0;
    if (kept_s >= 0) {
        kept_idx = size_t(l) * size_t(6 * D0) + size_t(uint(kept_s) * D0 + d0);
        kept_row = kept_idx * size_t(c4);
        reinterpret_cast<device vec<half, 4>*>(x_kept)[kept_row + tid] = v;
    }

    float f0 = float(v.x), f1 = float(v.y), f2 = float(v.z), f3 = float(v.w);
    threadgroup float scratch[8];
    threadgroup float shared_mean;
    threadgroup float shared_inv;
    threadgroup float shared_qinv;

    float psum = metal::simd_sum(f0 + f1 + f2 + f3);
    if (lane == 0) scratch[sg] = psum;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = metal::simd_sum((lane < nsg) ? scratch[lane] : 0.0f);
        if (lane == 0) shared_mean = tot * (1.0f / float(C));
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float mean = shared_mean;

    float d0v = f0 - mean, d1v = f1 - mean, d2v = f2 - mean, d3v = f3 - mean;
    float pvar = metal::simd_sum(d0v * d0v + d1v * d1v + d2v * d2v + d3v * d3v);
    if (lane == 0) scratch[sg] = pvar;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = metal::simd_sum((lane < nsg) ? scratch[lane] : 0.0f);
        if (lane == 0) shared_inv = metal::rsqrt(tot * (1.0f / float(C)) + 1e-5f);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float inv = shared_inv;

    vec<half, 4> w = reinterpret_cast<const device vec<half, 4>*>(weight)[tid];
    vec<half, 4> b = reinterpret_cast<const device vec<half, 4>*>(bias)[tid];
    float y0 = d0v * inv * float(w.x) + float(b.x);
    float y1 = d1v * inv * float(w.y) + float(b.y);
    float y2 = d2v * inv * float(w.z) + float(b.z);
    float y3 = d3v * inv * float(w.w) + float(b.w);

    float amax = metal::simd_max(metal::max(metal::max(metal::abs(y0), metal::abs(y1)),
                                            metal::max(metal::abs(y2), metal::abs(y3))));
    if (lane == 0) scratch[sg] = amax;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = metal::simd_max((lane < nsg) ? scratch[lane] : 0.0f);
        if (lane == 0) {
            float sc = (tot > 1e-8f) ? (tot * (1.0f / 127.0f)) : 1.0f;
            norm_full_sc[full_idx] = sc;
            if (kept_s >= 0) norm_kept_sc[kept_idx] = sc;
            shared_qinv = (tot > 1e-8f) ? (127.0f / tot) : 0.0f;
        }
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    float qinv = shared_qinv;
    vec<int8_t, 4> qv = vec<int8_t, 4>(
        int8_t(metal::clamp(metal::rint(y0 * qinv), -127.0f, 127.0f)),
        int8_t(metal::clamp(metal::rint(y1 * qinv), -127.0f, 127.0f)),
        int8_t(metal::clamp(metal::rint(y2 * qinv), -127.0f, 127.0f)),
        int8_t(metal::clamp(metal::rint(y3 * qinv), -127.0f, 127.0f)));
    reinterpret_cast<device vec<int8_t, 4>*>(norm_full_q)[full_row + tid] = qv;
    if (kept_s >= 0) {
        reinterpret_cast<device vec<int8_t, 4>*>(norm_kept_q)[kept_row + tid] = qv;
    }
";

/// Fused Q-only RMSNorm + RoPE + per-token symmetric INT8 quantization.
const Q_ROPE_I8_SRC: &CStr = c"
    const uint N = uint(q_in_shape[1]);
    const uint H = uint(q_in_shape[2]) / 64;
    const uint lane = thread_index_in_simdgroup;
    const uint h = thread_position_in_threadgroup.y;
    const uint bn = threadgroup_position_in_grid.z;
    const uint b = bn / N;
    const uint n = bn - b * N;
    const size_t C = size_t(H) * 64;
    const size_t base = size_t(bn) * C + size_t(h) * 64;
    const uint i0 = lane * 2;
    const size_t tok_idx = (size_t(b) * size_t(H) + size_t(h)) * size_t(N) + size_t(n);
    const size_t out_off = tok_idx * 64 + i0;

    const float c_val = float(cos_tab[size_t(n) * 32 + lane]);
    const float s_val = float(sin_tab[size_t(n) * 32 + lane]);

    vec<half, 2> qv = *(const device vec<half, 2>*)(q_in + base + i0);
    float q0 = float(qv.x), q1 = float(qv.y);
    float q_inv = metal::rsqrt(metal::simd_sum(q0 * q0 + q1 * q1) * (1.0f / 64.0f) + 1e-6f);
    vec<half, 2> qs = *(const device vec<half, 2>*)(q_scale + i0);
    q0 = q0 * q_inv * float(qs.x);
    q1 = q1 * q_inv * float(qs.y);
    float rq0 = q0 * c_val - q1 * s_val;
    float rq1 = q1 * c_val + q0 * s_val;
    float qmax = metal::simd_max(metal::max(metal::abs(rq0), metal::abs(rq1)));
    float q_sc_val = (qmax > 1e-8f) ? (qmax * (1.0f / 127.0f)) : 1.0f;
    float q_qi = (qmax > 1e-8f) ? (127.0f / qmax) : 0.0f;
    *(device vec<int8_t, 2>*)(q_i8 + out_off) = vec<int8_t, 2>(
        int8_t(metal::clamp(metal::rint(rq0 * q_qi), -127.0f, 127.0f)),
        int8_t(metal::clamp(metal::rint(rq1 * q_qi), -127.0f, 127.0f)));
    if (lane == 0) q_sc[tok_idx] = q_sc_val;
";

/// Fused KV split + K RMSNorm + RoPE + per-token symmetric INT8 quantization.
const KV_ROPE_SPLIT_I8_SRC: &CStr = c"
    const uint N = uint(kv_in_shape[1]);
    const uint H = uint(kv_in_shape[2]) / 128;
    const uint lane = thread_index_in_simdgroup;
    const uint h = thread_position_in_threadgroup.y;
    const uint bn = threadgroup_position_in_grid.z;
    const uint b = bn / N;
    const uint n = bn - b * N;
    const size_t C = size_t(H) * 64;
    const size_t base = size_t(bn) * (2 * C) + size_t(h) * 64;
    const uint i0 = lane * 2;
    const size_t tok_idx = (size_t(b) * size_t(H) + size_t(h)) * size_t(N) + size_t(n);
    const size_t out_off = tok_idx * 64 + i0;

    const float c_val = float(cos_tab[size_t(n) * 32 + lane]);
    const float s_val = float(sin_tab[size_t(n) * 32 + lane]);

    vec<half, 2> kv = *(const device vec<half, 2>*)(kv_in + base + i0);
    float k0 = float(kv.x), k1 = float(kv.y);
    float k_inv = metal::rsqrt(metal::simd_sum(k0 * k0 + k1 * k1) * (1.0f / 64.0f) + 1e-6f);
    vec<half, 2> ks = *(const device vec<half, 2>*)(k_scale + i0);
    k0 = k0 * k_inv * float(ks.x);
    k1 = k1 * k_inv * float(ks.y);
    float rk0 = k0 * c_val - k1 * s_val;
    float rk1 = k1 * c_val + k0 * s_val;
    float kmax = metal::simd_max(metal::max(metal::abs(rk0), metal::abs(rk1)));
    float k_sc_val = (kmax > 1e-8f) ? (kmax * (1.0f / 127.0f)) : 1.0f;
    float k_qi = (kmax > 1e-8f) ? (127.0f / kmax) : 0.0f;
    *(device vec<int8_t, 2>*)(k_i8 + out_off) = vec<int8_t, 2>(
        int8_t(metal::clamp(metal::rint(rk0 * k_qi), -127.0f, 127.0f)),
        int8_t(metal::clamp(metal::rint(rk1 * k_qi), -127.0f, 127.0f)));
    if (lane == 0) k_sc[tok_idx] = k_sc_val;

    *(device vec<half, 2>*)(v_out + out_off) = *(const device vec<half, 2>*)(kv_in + base + C + i0);
";

/// Metal 4 NAX INT8-QK FlashAttention (BQ=64, BK=128, NUM_SG=4, 4 KB q_smem, 16 KB half smem, FP32 oT),
/// supporting both square and rectangular (NQ != NK) attention with skip-rescale.
const NAX_FA_I8_BK128_SRC: &CStr = c"
#if defined(__METAL_VERSION__) && (__METAL_VERSION__ >= 400) && defined(__HAVE_TENSOR__)
    using namespace metal;
    using namespace mpp::tensor_ops;
    const int H = q_i8_shape[1];
    const int NQ = q_i8_shape[2];
    const int NK = k_i8_shape[2];
    const uint tid = thread_index_in_threadgroup;
    const uint sg = simdgroup_index_in_threadgroup;
    const uint lane = thread_index_in_simdgroup;
    const int q0 = int(threadgroup_position_in_grid.x) * BQ;
    const int h_idx = int(threadgroup_position_in_grid.y);
    const int b_idx = int(threadgroup_position_in_grid.z);
    if (q0 >= NQ) return;

    const size_t q_sc_off = (size_t(b_idx) * size_t(H) + size_t(h_idx)) * size_t(NQ);
    const size_t kv_sc_off = (size_t(b_idx) * size_t(H) + size_t(h_idx)) * size_t(NK);
    const size_t q_off = q_sc_off * 64;
    const size_t kv_off = kv_sc_off * 64;

    auto tKi = tensor<device int8_t, dextents<int32_t, 2>, tensor_inline>(
        const_cast<device int8_t*>(k_i8 + kv_off), dextents<int32_t, 2>(64, NK));
    auto tV = tensor<device half, dextents<int32_t, 2>, tensor_inline>(
        const_cast<device half*>(v + kv_off), dextents<int32_t, 2>(64, NK));

    constexpr auto desc_qk = matmul2d_descriptor(
        BQ, BK, 64, false, true, false, matmul2d_descriptor::mode::multiply);
    constexpr auto desc_pv = matmul2d_descriptor(
        BQ, 64, BK, false, false, false, matmul2d_descriptor::mode::multiply_accumulate);
    matmul2d<desc_qk, execution_simdgroups<NUM_SG>> op_qk;
    matmul2d<desc_pv, execution_simdgroups<NUM_SG>> op_pv;

    threadgroup half smem_buf[BQ * BK];
    threadgroup int8_t q_smem[BQ * 64];
    threadgroup float row_max[BQ];
    threadgroup float row_sum[BQ];
    threadgroup float row_scale[BQ];
    threadgroup float q_sc_tg[BQ];
    threadgroup float k_sc_tg[BK];
    threadgroup uint tile_changed;

    for (uint r = tid; r < uint(BQ); r += uint(NUM_SG * 32)) {
        row_max[r] = -INFINITY;
        row_sum[r] = 0.0f;
        q_sc_tg[r] = (q0 + int(r) < NQ) ? q_sc[q_sc_off + q0 + r] : 0.0f;
    }
    const int q_valid = metal::min(BQ, NQ - q0);
    for (int idx4 = int(tid); idx4 < BQ * 16; idx4 += NUM_SG * 32) {
        int r = idx4 >> 4;
        int c4 = (idx4 & 15) << 2;
        vec<int8_t, 4> val = (r < q_valid)
            ? *reinterpret_cast<const device vec<int8_t, 4>*>(q_i8 + q_off + (size_t(q0 + r) << 6) + size_t(c4))
            : vec<int8_t, 4>(int8_t(0));
        *reinterpret_cast<threadgroup vec<int8_t, 4>*>(q_smem + (r << 6) + c4) = val;
    }
    auto tQi_smem = tensor<threadgroup int8_t, extents<int32_t, 64, BQ>, tensor_inline>(
        q_smem, extents<int32_t, 64, BQ>());

    auto tS_smem = tensor<threadgroup half, extents<int32_t, BK, BQ>, tensor_inline>(
        smem_buf, extents<int32_t, BK, BQ>());
    auto oT = op_pv.template get_destination_cooperative_tensor<decltype(tS_smem), decltype(tV), float>();
    #pragma unroll
    for (uint16_t i = 0; i < oT.get_capacity(); ++i) if (oT.is_valid_element(i)) oT[i] = 0.0f;

    constexpr float SCALE_LOG2E = 0.125f * 1.4426950408889634f;
    const int c0 = int(lane) * 4;
    threadgroup_barrier(mem_flags::mem_threadgroup);

    for (int k0 = 0; k0 < NK; k0 += BK) {
        const bool full_k = (k0 + BK <= NK);
        if (tid == 0) tile_changed = 0;
        for (uint c = tid; c < uint(BK); c += uint(NUM_SG * 32)) {
            k_sc_tg[c] = (k0 + int(c) < NK) ? k_sc[kv_sc_off + k0 + c] : 0.0f;
        }
        auto sT = op_qk.template get_destination_cooperative_tensor<decltype(tQi_smem), decltype(tKi), int32_t>();
        if (full_k) {
            auto sK = tKi.template slice<64, BK>(0, k0);
            op_qk.run(tQi_smem, sK, sT);
        } else {
            auto sK = tKi.slice(0, k0);
            op_qk.run(tQi_smem, sK, sT);
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);

        auto shT = op_qk.template get_destination_cooperative_tensor<decltype(tQi_smem), decltype(tKi), half>();
        #pragma unroll
        for (uint16_t i = 0; i < sT.get_capacity(); ++i) {
            if (sT.is_valid_element(i)) {
                auto idx = sT.get_multidimensional_index(i);
                shT[i] = half(float(sT[i]) * q_sc_tg[int(idx[1])] * k_sc_tg[int(idx[0])]);
            }
        }
        shT.store(tS_smem);
        threadgroup_barrier(mem_flags::mem_threadgroup);

        if (full_k) {
            for (int r0 = int(sg) * 2; r0 < BQ; r0 += NUM_SG * 2) {
                int r1 = r0 + 1;
                half4 sv0 = *reinterpret_cast<threadgroup half4*>(smem_buf + r0 * BK + c0);
                half4 sv1 = *reinterpret_cast<threadgroup half4*>(smem_buf + r1 * BK + c0);
                float a0 = float(sv0.x), a1 = float(sv0.y), a2 = float(sv0.z), a3 = float(sv0.w);
                float b0 = float(sv1.x), b1 = float(sv1.y), b2 = float(sv1.z), b3 = float(sv1.w);
                float mb0 = metal::simd_max(metal::max(metal::max(a0, a1), metal::max(a2, a3)));
                float mb1 = metal::simd_max(metal::max(metal::max(b0, b1), metal::max(b2, b3)));
                float mo0 = row_max[r0], mo1 = row_max[r1];
                float mn0 = metal::max(mo0, mb0), mn1 = metal::max(mo1, mb1);
                float ms0 = mn0 * SCALE_LOG2E, ms1 = mn1 * SCALE_LOG2E;
                float p00 = metal::exp2(metal::fma(a0, SCALE_LOG2E, -ms0));
                float p01 = metal::exp2(metal::fma(a1, SCALE_LOG2E, -ms0));
                float p02 = metal::exp2(metal::fma(a2, SCALE_LOG2E, -ms0));
                float p03 = metal::exp2(metal::fma(a3, SCALE_LOG2E, -ms0));
                float p10 = metal::exp2(metal::fma(b0, SCALE_LOG2E, -ms1));
                float p11 = metal::exp2(metal::fma(b1, SCALE_LOG2E, -ms1));
                float p12 = metal::exp2(metal::fma(b2, SCALE_LOG2E, -ms1));
                float p13 = metal::exp2(metal::fma(b3, SCALE_LOG2E, -ms1));
                *reinterpret_cast<threadgroup half4*>(smem_buf + r0 * BK + c0) = half4(half(p00), half(p01), half(p02), half(p03));
                *reinterpret_cast<threadgroup half4*>(smem_buf + r1 * BK + c0) = half4(half(p10), half(p11), half(p12), half(p13));
                float lb0 = metal::simd_sum((p00 + p01) + (p02 + p03));
                float lb1 = metal::simd_sum((p10 + p11) + (p12 + p13));
                if (lane == 0) {
                    bool ch0 = (k0 > 0) && (mn0 > mo0);
                    bool ch1 = (k0 > 0) && (mn1 > mo1);
                    if (ch0 || ch1) tile_changed = 1;
                    float sc0 = ch0 ? metal::exp2((mo0 - mn0) * SCALE_LOG2E) : 1.0f;
                    float sc1 = ch1 ? metal::exp2((mo1 - mn1) * SCALE_LOG2E) : 1.0f;
                    row_scale[r0] = sc0; row_scale[r1] = sc1;
                    row_max[r0] = mn0; row_max[r1] = mn1;
                    row_sum[r0] = (k0 == 0) ? lb0 : (ch0 ? metal::fma(row_sum[r0], sc0, lb0) : (row_sum[r0] + lb0));
                    row_sum[r1] = (k0 == 0) ? lb1 : (ch1 ? metal::fma(row_sum[r1], sc1, lb1) : (row_sum[r1] + lb1));
                }
            }
        } else {
            const bool v0 = (k0 + c0 < NK), v1 = (k0 + c0 + 1 < NK), v2 = (k0 + c0 + 2 < NK), v3 = (k0 + c0 + 3 < NK);
            for (int r = int(sg); r < BQ; r += NUM_SG) {
                half4 sv = *reinterpret_cast<threadgroup half4*>(smem_buf + r * BK + c0);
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
                *reinterpret_cast<threadgroup half4*>(smem_buf + r * BK + c0) = half4(half(p0), half(p1), half(p2), half(p3));
                float lb = metal::simd_sum((p0 + p1) + (p2 + p3));
                if (lane == 0) {
                    bool ch = (k0 > 0) && (mn > mo);
                    if (ch) tile_changed = 1;
                    float sc = ch ? metal::exp2((mo - mn) * SCALE_LOG2E) : 1.0f;
                    row_scale[r] = sc; row_max[r] = mn;
                    row_sum[r] = (k0 == 0) ? lb : (ch ? metal::fma(row_sum[r], sc, lb) : (row_sum[r] + lb));
                }
            }
        }
        threadgroup_barrier(mem_flags::mem_threadgroup);

        if (k0 > 0 && tile_changed != 0) {
            #pragma unroll
            for (uint16_t i = 0; i < oT.get_capacity(); ++i) {
                if (oT.is_valid_element(i)) oT[i] *= row_scale[int(oT.get_multidimensional_index(i)[1])];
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

    for (uint r = tid; r < uint(BQ); r += uint(NUM_SG * 32)) row_sum[r] = 1.0f / row_sum[r];
    threadgroup_barrier(mem_flags::mem_threadgroup);

    auto outT = op_pv.template get_destination_cooperative_tensor<decltype(tS_smem), decltype(tV), half>();
    #pragma unroll
    for (uint16_t i = 0; i < oT.get_capacity(); ++i) {
        if (oT.is_valid_element(i)) outT[i] = half(oT[i] * row_sum[int(oT.get_multidimensional_index(i)[1])]);
    }
    const size_t out_base = (size_t(b_idx) * size_t(NQ) + size_t(q0)) * size_t(H * 64) + size_t(h_idx) * 64;
    auto tOut = tensor<device half, dextents<int32_t, 2>, tensor_inline>(
        out + out_base, dextents<int32_t, 2>(64, metal::min(BQ, NQ - q0)), array<int32_t, 2>{1, H * 64});
    outT.store(tOut);
#endif
";

pub(in super::super) struct FastInt8 {
    api: &'static Api,
    quant_w: MetalKernel,
    ln4: MetalKernel,
    gather_ln: MetalKernel,
    gather_ln_heads: MetalKernel,
    fusion_ln: MetalKernel,
    lin: MetalKernel,
    qkv_rope: MetalKernel,
    q_rope: MetalKernel,
    kv_rope: MetalKernel,
    fa_bk128: MetalKernel,
    /// Pre-quantized (w_i8, w_sc) handles keyed by the FP16 weight's raw MLX Handle.
    weights: RefCell<HashMap<usize, (Handle, Handle)>>,
    /// Per-row activation scale handles for INT8 tensors emitted by fused LayerNorm.
    act_scales: RefCell<HashMap<usize, Handle>>,
}

impl FastInt8 {
    pub(in super::super) fn new(api: &'static Api) -> Result<Self> {
        Ok(Self {
            api,
            quant_w: MetalKernel::new(
                api,
                c"deformer_quant_w_i8",
                &[c"x"],
                &[c"out_q", c"out_sc"],
                QUANT_W_I8_SRC,
                c"",
                true,
            )?,
            ln4: MetalKernel::new(
                api,
                c"deformer_ln4_i8",
                &[c"x", c"weight", c"bias"],
                &[c"out_q", c"out_sc"],
                LN4_I8_SRC,
                c"",
                true,
            )?,
            gather_ln: MetalKernel::new(
                api,
                c"deformer_gather_ln_i8",
                &[c"src", c"weight", c"bias", c"start_buf"],
                &[c"x_out", c"norm_q", c"norm_sc"],
                GATHER_TRANSPOSE_LN_I8_SRC,
                c"",
                true,
            )?,
            gather_ln_heads: MetalKernel::new(
                api,
                c"deformer_gather_ln_heads_i8",
                &[c"src", c"weight", c"bias", c"start_buf"],
                &[
                    c"x_kept",
                    c"norm_kept_q",
                    c"norm_kept_sc",
                    c"norm_full_q",
                    c"norm_full_sc",
                ],
                GATHER_TRANSPOSE_LN_HEADS_I8_SRC,
                c"",
                true,
            )?,
            fusion_ln: MetalKernel::new(
                api,
                c"deformer_fusion_ln_i8",
                &[c"x", c"skip", c"weight", c"bias", c"start_buf"],
                &[c"x_out", c"norm_q", c"norm_sc"],
                FUSION_PAIR_LN_I8_SRC,
                c"",
                true,
            )?,
            lin: MetalKernel::new(
                api,
                c"deformer_nax_lin_i8",
                &[c"a_q", c"w_q", c"a_sc", c"w_sc", c"bias", c"res"],
                &[c"out"],
                NAX_LIN_I8_SRC,
                MPP_HEADER,
                true,
            )?,
            qkv_rope: MetalKernel::new(
                api,
                c"deformer_qkv_rope_i8",
                &[c"qkv", c"q_scale", c"k_scale", c"cos_tab", c"sin_tab"],
                &[c"q_i8", c"q_sc", c"k_i8", c"k_sc", c"v_out"],
                QKV_ROPE_SPLIT_I8_SRC,
                c"",
                true,
            )?,
            q_rope: MetalKernel::new(
                api,
                c"deformer_q_rope_i8",
                &[c"q_in", c"q_scale", c"cos_tab", c"sin_tab"],
                &[c"q_i8", c"q_sc"],
                Q_ROPE_I8_SRC,
                c"",
                true,
            )?,
            kv_rope: MetalKernel::new(
                api,
                c"deformer_kv_rope_i8",
                &[c"kv_in", c"k_scale", c"cos_tab", c"sin_tab"],
                &[c"k_i8", c"k_sc", c"v_out"],
                KV_ROPE_SPLIT_I8_SRC,
                c"",
                true,
            )?,
            fa_bk128: MetalKernel::new(
                api,
                c"deformer_nax_fa_i8_bk128",
                &[c"q_i8", c"q_sc", c"k_i8", c"k_sc", c"v"],
                &[c"out"],
                NAX_FA_I8_BK128_SRC,
                MPP_HEADER,
                true,
            )?,
            weights: RefCell::new(HashMap::new()),
            act_scales: RefCell::new(HashMap::new()),
        })
    }

    pub(in super::super) fn clear(&self) {
        for (_, (q, sc)) in self.weights.borrow_mut().drain() {
            unsafe {
                if !q.0.is_null() {
                    (self.api.array_free)(q);
                }
                if !sc.0.is_null() {
                    (self.api.array_free)(sc);
                }
            }
        }
        for (_, sc) in self.act_scales.borrow_mut().drain() {
            unsafe {
                if !sc.0.is_null() {
                    (self.api.array_free)(sc);
                }
            }
        }
    }

    fn quant_row_params(k: i32) -> Option<(i32, i32)> {
        if k % 128 != 0 {
            return None;
        }
        let k4 = k / 4;
        for iters in 1..=4 {
            if k4 % iters == 0 {
                let nt = k4 / iters;
                if nt <= 256 && nt % 32 == 0 {
                    return Some((nt, iters));
                }
            }
        }
        None
    }

    fn take_handle(a: Array) -> Handle {
        let h = a.id;
        std::mem::forget(a);
        h
    }

    /// Pre-quantize eligible Q/KV/QKV (`C..3C x C`) and FFN-up (`4C x C`) linear weights at load time.
    pub(in super::super) fn prepare_weight(&self, w: &Array) -> Result<()> {
        let &[n, k] = w.shape() else {
            return Ok(());
        };
        if k < 384 || (n != k && n != 2 * k && n != 3 * k && n != 4 * k) {
            return Ok(());
        }
        let _ = self.get_or_quant_weight(&w.ctx, w)?;
        Ok(())
    }

    fn get_or_quant_weight(&self, ctx: &Rc<Device>, w: &Array) -> Result<(Handle, Handle)> {
        let key = w.id.0 as usize;
        if let Some(&pair) = self.weights.borrow().get(&key) {
            return Ok(pair);
        }
        let &[n, k] = w.shape() else {
            return Err(failed());
        };
        let (nt, iters) = Self::quant_row_params(k).ok_or_else(failed)?;
        let mut outs = self.quant_w.apply(
            ctx,
            &[w],
            &[(&[n, k], INT8), (&[n], FLOAT)],
            [nt, n, 1],
            [nt, 1, 1],
            &[
                TemplateArg::Int(c"NT", nt),
                TemplateArg::Int(c"ITERS", iters),
            ],
        )?;
        let sc = outs.pop().unwrap();
        let q = outs.pop().unwrap();
        q.eval(true)?;
        sc.eval(true)?;
        let pair = (Self::take_handle(q), Self::take_handle(sc));
        self.weights.borrow_mut().insert(key, pair);
        Ok(pair)
    }

    pub(in super::super) fn try_layer_norm(
        &self,
        x: &Array,
        p: &Layer<Array>,
    ) -> Result<Option<Array>> {
        let shape = x.shape();
        if shape.len() < 2 {
            return Ok(None);
        }
        let c = *shape.last().unwrap();
        if c < 384 || c % 128 != 0 || c / 128 > 8 {
            return Ok(None);
        }
        let rows: i32 = shape[..shape.len() - 1].iter().product();
        if rows < 512 {
            return Ok(None);
        }
        let flat = if shape.len() == 2 {
            None
        } else {
            Some(x.reshape(&[rows, c])?)
        };
        let x_ref = flat.as_ref().unwrap_or(x);
        let c4 = c / 4;
        let mut outs = self.ln4.apply(
            &x.ctx,
            &[x_ref, &p.w, &p.b],
            &[(&[rows, c], INT8), (&[rows], FLOAT)],
            [c4, rows, 1],
            [c4, 1, 1],
            &[],
        )?;
        let sc = outs.pop().unwrap();
        let q = outs.pop().unwrap();
        let out = if shape.len() == 2 {
            q
        } else {
            q.reshape(shape)?
        };
        self.act_scales
            .borrow_mut()
            .insert(out.id.0 as usize, Self::take_handle(sc));
        Ok(Some(out))
    }

    pub(in super::super) fn try_gather_transpose_norm(
        &self,
        src: &Array,
        start: i32,
        len: i32,
        norm: &Layer<Array>,
    ) -> Result<Option<(Array, Array)>> {
        let &[d0, s, _, c] = src.shape() else {
            return Ok(None);
        };
        if c < 384 || c % 128 != 0 || c / 128 > 8 {
            return Ok(None);
        }
        let c4 = c / 4;
        let start_h = src.ctx.start_buf(start)?;
        let mut outs = self.gather_ln.apply_handles(
            &src.ctx,
            &[src.id, norm.w.id, norm.b.id, start_h],
            &[
                (&[len, s * d0, c], HALF),
                (&[len, s * d0, c], INT8),
                (&[len * s * d0], FLOAT),
            ],
            [c4, s * d0, len],
            [c4, 1, 1],
            &[],
        )?;
        let sc = outs.pop().unwrap();
        let norm_q = outs.pop().unwrap();
        let x_out = outs.pop().unwrap();
        self.act_scales
            .borrow_mut()
            .insert(norm_q.id.0 as usize, Self::take_handle(sc));
        Ok(Some((x_out, norm_q)))
    }

    pub(in super::super) fn try_gather_transpose_norm_heads(
        &self,
        src: &Array,
        start: i32,
        len: i32,
        norm: &Layer<Array>,
    ) -> Result<Option<(Array, Array, Array)>> {
        let &[d0, s, _, c] = src.shape() else {
            return Ok(None);
        };
        if s != 12 || c < 384 || c % 128 != 0 || c / 128 > 8 {
            return Ok(None);
        }
        let c4 = c / 4;
        let start_h = src.ctx.start_buf(start)?;
        let mut outs = self.gather_ln_heads.apply_handles(
            &src.ctx,
            &[src.id, norm.w.id, norm.b.id, start_h],
            &[
                (&[len, 6 * d0, c], HALF),
                (&[len, 6 * d0, c], INT8),
                (&[len * 6 * d0], FLOAT),
                (&[len, 12 * d0, c], INT8),
                (&[len * 12 * d0], FLOAT),
            ],
            [c4, 12 * d0, len],
            [c4, 1, 1],
            &[],
        )?;
        let full_sc = outs.pop().unwrap();
        let full_q = outs.pop().unwrap();
        let kept_sc = outs.pop().unwrap();
        let kept_q = outs.pop().unwrap();
        let x_kept = outs.pop().unwrap();
        let mut scales = self.act_scales.borrow_mut();
        scales.insert(kept_q.id.0 as usize, Self::take_handle(kept_sc));
        scales.insert(full_q.id.0 as usize, Self::take_handle(full_sc));
        Ok(Some((x_kept, kept_q, full_q)))
    }

    pub(in super::super) fn try_fusion_pair_norm(
        &self,
        x: &Array,
        skip: &Array,
        start: i32,
        len: i32,
        norm: &Layer<Array>,
    ) -> Result<Option<(Array, Array)>> {
        let &[_, _, t, c] = x.shape() else {
            return Ok(None);
        };
        if c < 384 || c % 128 != 0 || c / 128 > 8 {
            return Ok(None);
        }
        let c4 = c / 4;
        let start_h = x.ctx.start_buf(start)?;
        let mut outs = self.fusion_ln.apply_handles(
            &x.ctx,
            &[x.id, skip.id, norm.w.id, norm.b.id, start_h],
            &[
                (&[len, 2 * t, c], HALF),
                (&[len, 2 * t, c], INT8),
                (&[len * 2 * t], FLOAT),
            ],
            [c4, 2 * t, len],
            [c4, 1, 1],
            &[],
        )?;
        let sc = outs.pop().unwrap();
        let norm_q = outs.pop().unwrap();
        let x_out = outs.pop().unwrap();
        self.act_scales
            .borrow_mut()
            .insert(norm_q.id.0 as usize, Self::take_handle(sc));
        Ok(Some((x_out, norm_q)))
    }

    /// Consume pre-quantized INT8 activations emitted by fused LayerNorm -> NAX INT8 Linear.
    pub(in super::super) fn try_linear(
        &self,
        x: &Array,
        p: &Layer<Array>,
        do_gelu: bool,
        residual: Option<&Array>,
    ) -> Result<Option<Array>> {
        let Some(a_sc_h) = self.act_scales.borrow_mut().remove(&(x.id.0 as usize)) else {
            return Ok(None);
        };
        struct ScaleGuard<'a>(&'a Api, Handle);
        impl Drop for ScaleGuard<'_> {
            fn drop(&mut self) {
                if !self.1 .0.is_null() {
                    unsafe { (self.0.array_free)(self.1) };
                }
            }
        }
        let _guard = ScaleGuard(self.api, a_sc_h);

        let shape = x.shape();
        if shape.len() < 2 {
            return Err(failed());
        }
        let k = *shape.last().unwrap();
        let m: i32 = shape[..shape.len() - 1].iter().product();
        let n = p.b.shape()[0];
        let mut out_shape = shape.to_vec();
        *out_shape.last_mut().unwrap() = n;

        let a2d = if shape.len() == 2 {
            None
        } else {
            Some(x.reshape(&[m, k])?)
        };
        let a_ref = a2d.as_ref().unwrap_or(x);
        let res2d = match residual {
            Some(r) if r.shape().len() != 2 => Some(r.reshape(&[m, n])?),
            _ => None,
        };
        let res_h = match (&res2d, residual) {
            (Some(r), _) => r.id,
            (None, Some(r)) => r.id,
            (None, None) => p.b.id,
        };

        let (wq, wsc) = self.get_or_quant_weight(&x.ctx, &p.w)?;
        let (num_sg, bm, bn) = if m >= 128 && n >= 128 {
            (4, 64, 128)
        } else {
            (2, 32, 64)
        };
        let nt = num_sg * 32;
        let gx = ((n + bn - 1) / bn) * nt;
        let gy = (m + bm - 1) / bm;
        let mut outs = self.lin.apply_handles(
            &x.ctx,
            &[a_ref.id, wq, a_sc_h, wsc, p.b.id, res_h],
            &[(&[m, n], HALF)],
            [gx, gy, 1],
            [nt, 1, 1],
            &[
                TemplateArg::Int(c"NUM_SG", num_sg),
                TemplateArg::Int(c"BM", bm),
                TemplateArg::Int(c"BN", bn),
                TemplateArg::Bool(c"DO_GELU", do_gelu),
                TemplateArg::Bool(c"USE_RES", residual.is_some()),
            ],
        )?;
        let out2d = outs.pop().unwrap();
        Ok(Some(if out_shape.len() == 2 {
            out2d
        } else {
            out2d.reshape(&out_shape)?
        }))
    }

    /// Fused QKV-RoPE-INT8 split + Metal 4 NAX INT8-QK FlashAttention (BK=128)
    /// for bottleneck / f0 attention (`C >= 384`). Keeps `fusions[1]` (`C = 256`)
    /// directly preceding the audio decoders in FP16.
    pub(in super::super) fn try_attend(
        &self,
        qkv: &Array,
        p: &Attention<Array>,
        rot: &Rotary<Array>,
        prune_q: Option<(i32, &[usize])>,
    ) -> Result<Option<Array>> {
        let &[b, n, three_c] = qkv.shape() else {
            return Err(failed());
        };
        let c = three_c / 3;
        if c < 384 {
            return Ok(None);
        }
        let h = c / 64;
        let mut split = self.qkv_rope.apply(
            &qkv.ctx,
            &[qkv, &p.q_scale, &p.k_scale, &rot.cos, &rot.sin],
            &[
                (&[b, h, n, 64], INT8),
                (&[b, h, n], FLOAT),
                (&[b, h, n, 64], INT8),
                (&[b, h, n], FLOAT),
                (&[b, h, n, 64], HALF),
            ],
            [32, h, b * n],
            [32, h, 1],
            &[],
        )?;
        let v = split.pop().unwrap();
        let k_sc = split.pop().unwrap();
        let k_i8 = split.pop().unwrap();
        let q_sc_full = split.pop().unwrap();
        let q_i8_full = split.pop().unwrap();

        let (q_i8, q_sc, nq) = if let Some((sources, heads)) = prune_q {
            let span = n / sources;
            let nq = heads.len() as i32 * span;
            let q5 = q_i8_full.reshape(&[b, h, sources, span, 64])?;
            let q_parts = heads
                .iter()
                .map(|&s| q5.range(2, s as i32, 1))
                .collect::<Result<Vec<_>>>()?;
            let q_sub = Array::join(&q_parts, 2)?.reshape(&[b, h, nq, 64])?;
            let sc4 = q_sc_full.reshape(&[b, h, sources, span])?;
            let sc_parts = heads
                .iter()
                .map(|&s| sc4.range(2, s as i32, 1))
                .collect::<Result<Vec<_>>>()?;
            let sc_sub = Array::join(&sc_parts, 2)?.reshape(&[b, h, nq])?;
            (q_sub, sc_sub, nq)
        } else {
            (q_i8_full, q_sc_full, n)
        };

        let (num_sg, bq, bk) = (4i32, 64i32, 128i32);
        let nt = num_sg * 32;
        let gx = ((nq + bq - 1) / bq) * nt;
        let mut outs = self.fa_bk128.apply(
            &qkv.ctx,
            &[&q_i8, &q_sc, &k_i8, &k_sc, &v],
            &[(&[b, nq, c], HALF)],
            [gx, h, b],
            [nt, 1, 1],
            &[
                TemplateArg::Int(c"NUM_SG", num_sg),
                TemplateArg::Int(c"BQ", bq),
                TemplateArg::Int(c"BK", bk),
            ],
        )?;
        Ok(Some(outs.pop().unwrap()))
    }

    pub(in super::super) fn try_attend_pruned(
        &self,
        q_raw: &Array,
        kv_raw: &Array,
        p: &Attention<Array>,
        rot_q: &Rotary<Array>,
        rot_kv: &Rotary<Array>,
    ) -> Result<Option<Array>> {
        let (&[b, nq, c], &[b_kv, nk, two_c]) = (q_raw.shape(), kv_raw.shape()) else {
            return Err(failed());
        };
        if b != b_kv || two_c != 2 * c || c < 384 {
            return Ok(None);
        }
        let h = c / 64;
        let mut q_outs = self.q_rope.apply(
            &q_raw.ctx,
            &[q_raw, &p.q_scale, &rot_q.cos, &rot_q.sin],
            &[(&[b, h, nq, 64], INT8), (&[b, h, nq], FLOAT)],
            [32, h, b * nq],
            [32, h, 1],
            &[],
        )?;
        let q_sc = q_outs.pop().unwrap();
        let q_i8 = q_outs.pop().unwrap();

        let mut kv_outs = self.kv_rope.apply(
            &kv_raw.ctx,
            &[kv_raw, &p.k_scale, &rot_kv.cos, &rot_kv.sin],
            &[
                (&[b, h, nk, 64], INT8),
                (&[b, h, nk], FLOAT),
                (&[b, h, nk, 64], HALF),
            ],
            [32, h, b * nk],
            [32, h, 1],
            &[],
        )?;
        let v = kv_outs.pop().unwrap();
        let k_sc = kv_outs.pop().unwrap();
        let k_i8 = kv_outs.pop().unwrap();

        let (num_sg, bq, bk) = (4i32, 64i32, 128i32);
        let nt = num_sg * 32;
        let gx = ((nq + bq - 1) / bq) * nt;
        let mut outs = self.fa_bk128.apply(
            &q_raw.ctx,
            &[&q_i8, &q_sc, &k_i8, &k_sc, &v],
            &[(&[b, nq, c], HALF)],
            [gx, h, b],
            [nt, 1, 1],
            &[
                TemplateArg::Int(c"NUM_SG", num_sg),
                TemplateArg::Int(c"BQ", bq),
                TemplateArg::Int(c"BK", bk),
            ],
        )?;
        Ok(Some(outs.pop().unwrap()))
    }
}
