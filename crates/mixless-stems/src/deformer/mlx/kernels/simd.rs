//! Metal 3+ SIMD kernels compatible with all Apple Silicon Macs (macOS 14+).
use std::ffi::CStr;

/// Faithfully rounded erff (< 1 ULP max error, matching MLX's internal erf).
pub(super) const ERF_HEADER: &CStr = c"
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

/// Vectorized 4-wide exact GELU: x [N] -> out [N].
pub(super) const GELU4_SRC: &CStr = c"
    const size_t N = size_t(x_shape[0]);
    size_t idx = (size_t(thread_position_in_grid.y) * size_t(threads_per_grid.x)
                  + size_t(thread_position_in_grid.x)) * 4;
    if (idx + 3 < N) {
        vec<T, 4> v = *(const device vec<T, 4>*)(x + idx);
        vec<T, 4> o;
        o.x = T(gelu_exact_f32(float(v.x)));
        o.y = T(gelu_exact_f32(float(v.y)));
        o.z = T(gelu_exact_f32(float(v.z)));
        o.w = T(gelu_exact_f32(float(v.w)));
        *(device vec<T, 4>*)(out + idx) = o;
    } else {
        for (size_t i = idx; i < N; ++i) {
            out[i] = T(gelu_exact_f32(float(x[i])));
        }
    }
";

/// Vectorized 4-wide GLU along the last axis: x [ROWS, 2*H] -> out [ROWS, H].
/// out[r, c] = x[r, c] * sigmoid(x[r, H + c]). H is always a multiple of 4 (64/128/192).
pub(super) const GLU4_SRC: &CStr = c"
    const uint ROWS = uint(x_shape[0]);
    const uint H = uint(x_shape[1]) / 2;
    const uint c4 = thread_position_in_grid.x * 4;
    const uint r = thread_position_in_grid.y;
    if (c4 >= H || r >= ROWS) return;
    const size_t in_base = size_t(r) * size_t(2 * H);
    const size_t out_base = size_t(r) * size_t(H);
    vec<T, 4> a = *(const device vec<T, 4>*)(x + in_base + c4);
    vec<T, 4> g = *(const device vec<T, 4>*)(x + in_base + size_t(H) + c4);
    vec<T, 4> o;
    o.x = T(float(a.x) / (1.0f + metal::exp(-float(g.x))));
    o.y = T(float(a.y) / (1.0f + metal::exp(-float(g.y))));
    o.z = T(float(a.z) / (1.0f + metal::exp(-float(g.z))));
    o.w = T(float(a.w) / (1.0f + metal::exp(-float(g.w))));
    *(device vec<T, 4>*)(out + out_base + c4) = o;
";

/// Fused 1-group GroupNorm (+ optional SiLU) over axes [1, 2] of [N, T_LEN, C].
/// Threadgroup = (256, 1, 1) (8 SIMDgroups), Grid = (256, N, 1).
/// Exact two-pass float32 mean & variance to match MLX float32 GroupNorm.
pub(super) const GROUP_NORM_SRC: &CStr = c"
    const uint T_LEN = uint(x_shape[1]);
    const uint C = uint(x_shape[2]);
    const uint n = threadgroup_position_in_grid.y;
    const uint tid = thread_index_in_threadgroup;
    const uint sg = simdgroup_index_in_threadgroup;
    const uint lane = thread_index_in_simdgroup;
    const size_t elems = size_t(T_LEN) * size_t(C);
    const size_t elems4 = elems / 4;
    const device vec<T, 4>* src4 = reinterpret_cast<const device vec<T, 4>*>(x + size_t(n) * elems);
    device vec<T, 4>* dst4 = reinterpret_cast<device vec<T, 4>*>(out + size_t(n) * elems);
    const device vec<T, 4>* w4 = reinterpret_cast<const device vec<T, 4>*>(weight);
    const device vec<T, 4>* b4 = reinterpret_cast<const device vec<T, 4>*>(bias);

    threadgroup float scratch[8];
    threadgroup float shared_mean;
    threadgroup float shared_inv;

    float sum = 0.0f;
    for (size_t i = tid; i < elems4; i += 256) {
        vec<T, 4> v = src4[i];
        sum += float(v.x) + float(v.y) + float(v.z) + float(v.w);
    }
    sum = metal::simd_sum(sum);
    if (lane == 0) scratch[sg] = sum;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = (lane < 8) ? scratch[lane] : 0.0f;
        tot = metal::simd_sum(tot);
        if (lane == 0) shared_mean = tot / float(elems);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float mean = shared_mean;

    float var_sum = 0.0f;
    for (size_t i = tid; i < elems4; i += 256) {
        vec<T, 4> v = src4[i];
        float d0 = float(v.x) - mean;
        float d1 = float(v.y) - mean;
        float d2 = float(v.z) - mean;
        float d3 = float(v.w) - mean;
        var_sum += d0 * d0 + d1 * d1 + d2 * d2 + d3 * d3;
    }
    var_sum = metal::simd_sum(var_sum);
    if (lane == 0) scratch[sg] = var_sum;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = (lane < 8) ? scratch[lane] : 0.0f;
        tot = metal::simd_sum(tot);
        if (lane == 0) shared_inv = metal::rsqrt(tot / float(elems) + 1e-5f);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float inv_std = shared_inv;

    const uint c4 = C / 4;
    for (size_t i = tid; i < elems4; i += 256) {
        vec<T, 4> v = src4[i];
        uint ci = uint(i % c4);
        vec<T, 4> ww = w4[ci];
        vec<T, 4> bb = b4[ci];
        float y0 = (float(v.x) - mean) * inv_std * float(ww.x) + float(bb.x);
        float y1 = (float(v.y) - mean) * inv_std * float(ww.y) + float(bb.y);
        float y2 = (float(v.z) - mean) * inv_std * float(ww.z) + float(bb.z);
        float y3 = (float(v.w) - mean) * inv_std * float(ww.w) + float(bb.w);
        if (DO_SILU) {
            y0 = y0 / (1.0f + metal::exp(-y0));
            y1 = y1 / (1.0f + metal::exp(-y1));
            y2 = y2 / (1.0f + metal::exp(-y2));
            y3 = y3 / (1.0f + metal::exp(-y3));
        }
        dst4[i] = vec<T, 4>(T(y0), T(y1), T(y2), T(y3));
    }
";

/// Single-pass register-resident LayerNorm over last axis of [ROWS, C] (C in {256, 512, 768}).
/// Threadgroup = (C/4, 1, 1), Grid = (C/4, ROWS, 1).
pub(super) const LAYER_NORM4_SRC: &CStr = c"
    const uint C = uint(x_shape[1]);
    const uint c4 = C / 4;
    const uint nsg = c4 / 32;
    const uint tid = thread_index_in_threadgroup;
    const uint sg = simdgroup_index_in_threadgroup;
    const uint lane = thread_index_in_simdgroup;
    const uint row = threadgroup_position_in_grid.y;
    const size_t off = size_t(row) * size_t(c4) + size_t(tid);

    vec<T, 4> v = reinterpret_cast<const device vec<T, 4>*>(x)[off];
    float f0 = float(v.x), f1 = float(v.y), f2 = float(v.z), f3 = float(v.w);

    threadgroup float scratch[8];
    threadgroup float shared_mean;
    threadgroup float shared_inv;

    float psum = metal::simd_sum(f0 + f1 + f2 + f3);
    if (lane == 0) scratch[sg] = psum;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = (lane < nsg) ? scratch[lane] : 0.0f;
        tot = metal::simd_sum(tot);
        if (lane == 0) shared_mean = tot * (1.0f / float(C));
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float mean = shared_mean;

    float d0 = f0 - mean, d1 = f1 - mean, d2 = f2 - mean, d3 = f3 - mean;
    float pvar = metal::simd_sum(d0 * d0 + d1 * d1 + d2 * d2 + d3 * d3);
    if (lane == 0) scratch[sg] = pvar;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = (lane < nsg) ? scratch[lane] : 0.0f;
        tot = metal::simd_sum(tot);
        if (lane == 0) shared_inv = metal::rsqrt(tot * (1.0f / float(C)) + 1e-5f);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float inv = shared_inv;

    vec<T, 4> w = reinterpret_cast<const device vec<T, 4>*>(weight)[tid];
    vec<T, 4> b = reinterpret_cast<const device vec<T, 4>*>(bias)[tid];
    reinterpret_cast<device vec<T, 4>*>(out)[off] = vec<T, 4>(
        T(d0 * inv * float(w.x) + float(b.x)),
        T(d1 * inv * float(w.y) + float(b.y)),
        T(d2 * inv * float(w.z) + float(b.z)),
        T(d3 * inv * float(w.w) + float(b.w))
    );
";

/// Fused strided-transpose gather + LayerNorm for bottleneck axis transitions.
/// Input:  src [D0, S, D2, C] (contiguous), start_buf [1] (f32 holding exact integer start)
/// Output: x_out    [LEN, S * D0, C] where x_out[l, s*D0 + d0, c] = src[d0, s, start + l, c]
///         norm_out [LEN, S * D0, C] = LayerNorm(x_out, weight, bias, 1e-5)
/// Threadgroup = (C/4, 1, 1), Grid = (C/4, S * D0, LEN).
pub(super) const GATHER_TRANSPOSE_LN_SRC: &CStr = c"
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
    const size_t dst_row = (size_t(l) * size_t(S * D0) + size_t(sd0)) * size_t(c4);

    vec<T, 4> v = reinterpret_cast<const device vec<T, 4>*>(src)[src_row + tid];
    reinterpret_cast<device vec<T, 4>*>(x_out)[dst_row + tid] = v;

    float f0 = float(v.x), f1 = float(v.y), f2 = float(v.z), f3 = float(v.w);
    threadgroup float scratch[8];
    threadgroup float shared_mean;
    threadgroup float shared_inv;

    float psum = metal::simd_sum(f0 + f1 + f2 + f3);
    if (lane == 0) scratch[sg] = psum;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = (lane < nsg) ? scratch[lane] : 0.0f;
        tot = metal::simd_sum(tot);
        if (lane == 0) shared_mean = tot * (1.0f / float(C));
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float mean = shared_mean;

    float d0v = f0 - mean, d1v = f1 - mean, d2v = f2 - mean, d3v = f3 - mean;
    float pvar = metal::simd_sum(d0v * d0v + d1v * d1v + d2v * d2v + d3v * d3v);
    if (lane == 0) scratch[sg] = pvar;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = (lane < nsg) ? scratch[lane] : 0.0f;
        tot = metal::simd_sum(tot);
        if (lane == 0) shared_inv = metal::rsqrt(tot * (1.0f / float(C)) + 1e-5f);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float inv = shared_inv;

    vec<T, 4> w = reinterpret_cast<const device vec<T, 4>*>(weight)[tid];
    vec<T, 4> b = reinterpret_cast<const device vec<T, 4>*>(bias)[tid];
    reinterpret_cast<device vec<T, 4>*>(norm_out)[dst_row + tid] = vec<T, 4>(
        T(d0v * inv * float(w.x) + float(b.x)),
        T(d1v * inv * float(w.y) + float(b.y)),
        T(d2v * inv * float(w.z) + float(b.z)),
        T(d3v * inv * float(w.w) + float(b.w))
    );
";

/// Fused Fusion pair assembly + LayerNorm without materializing broadcast/join buffers.
/// Inputs:  x [B_H, F_ST, T_LEN, C], skip [1, F_ST, T_LEN, C], weight [C], bias [C], start_buf [1]
/// Outputs: x_out [LEN, 2*T_LEN, C], norm_out [LEN, 2*T_LEN, C]
/// Threadgroup = (C/4, 1, 1), Grid = (C/4, 2*T_LEN, LEN).
pub(super) const FUSION_PAIR_LN_SRC: &CStr = c"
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

    vec<T, 4> v;
    if (t2 < T_LEN) {
        const size_t x_off = ((size_t(bh) * size_t(F_ST) + size_t(f)) * size_t(T_LEN) + size_t(t2)) * size_t(c4) + size_t(tid);
        v = reinterpret_cast<const device vec<T, 4>*>(x)[x_off];
    } else {
        const size_t s_off = (size_t(f) * size_t(T_LEN) + size_t(t2 - T_LEN)) * size_t(c4) + size_t(tid);
        v = reinterpret_cast<const device vec<T, 4>*>(skip)[s_off];
    }
    const size_t dst_off = (size_t(l) * size_t(2 * T_LEN) + size_t(t2)) * size_t(c4) + size_t(tid);
    reinterpret_cast<device vec<T, 4>*>(x_out)[dst_off] = v;

    float f0 = float(v.x), f1 = float(v.y), f2 = float(v.z), f3 = float(v.w);
    threadgroup float scratch[8];
    threadgroup float shared_mean;
    threadgroup float shared_inv;

    float psum = metal::simd_sum(f0 + f1 + f2 + f3);
    if (lane == 0) scratch[sg] = psum;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = (lane < nsg) ? scratch[lane] : 0.0f;
        tot = metal::simd_sum(tot);
        if (lane == 0) shared_mean = tot * (1.0f / float(C));
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float mean = shared_mean;

    float d0 = f0 - mean, d1 = f1 - mean, d2 = f2 - mean, d3 = f3 - mean;
    float pvar = metal::simd_sum(d0 * d0 + d1 * d1 + d2 * d2 + d3 * d3);
    if (lane == 0) scratch[sg] = pvar;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = (lane < nsg) ? scratch[lane] : 0.0f;
        tot = metal::simd_sum(tot);
        if (lane == 0) shared_inv = metal::rsqrt(tot * (1.0f / float(C)) + 1e-5f);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float inv = shared_inv;

    vec<T, 4> w = reinterpret_cast<const device vec<T, 4>*>(weight)[tid];
    vec<T, 4> b = reinterpret_cast<const device vec<T, 4>*>(bias)[tid];
    reinterpret_cast<device vec<T, 4>*>(norm_out)[dst_off] = vec<T, 4>(
        T(d0 * inv * float(w.x) + float(b.x)),
        T(d1 * inv * float(w.y) + float(b.y)),
        T(d2 * inv * float(w.z) + float(b.z)),
        T(d3 * inv * float(w.w) + float(b.w))
    );
";

/// Fused QKV split + per-head RMSNorm (dim=64) + interleaved RoPE + [B, N, H, 64] -> [B, H, N, 64].
/// One SIMDgroup (32 threads) processes one (b, n, h) head of 64 elements (2 elements/lane).
/// Threadgroup = (32, H, 1), Grid = (32, H, B * N).
pub(super) const QKV_ROPE_SPLIT_SRC: &CStr = c"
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
    const size_t out_off = ((size_t(b) * size_t(H) + size_t(h)) * size_t(N) + size_t(n)) * 64 + i0;

    const float c_val = float(cos_tab[size_t(n) * 32 + lane]);
    const float s_val = float(sin_tab[size_t(n) * 32 + lane]);

    vec<T, 2> qv = *(const device vec<T, 2>*)(qkv + base + i0);
    float q0 = float(qv.x);
    float q1 = float(qv.y);
    float q_ss = metal::simd_sum(q0 * q0 + q1 * q1);
    float q_inv = metal::rsqrt(q_ss * (1.0f / 64.0f) + 1e-6f);
    vec<T, 2> qs = *(const device vec<T, 2>*)(q_scale + i0);
    q0 = q0 * q_inv * float(qs.x);
    q1 = q1 * q_inv * float(qs.y);
    *(device vec<T, 2>*)(q_out + out_off) = vec<T, 2>(T(q0 * c_val - q1 * s_val), T(q1 * c_val + q0 * s_val));

    vec<T, 2> kv = *(const device vec<T, 2>*)(qkv + base + C + i0);
    float k0 = float(kv.x);
    float k1 = float(kv.y);
    float k_ss = metal::simd_sum(k0 * k0 + k1 * k1);
    float k_inv = metal::rsqrt(k_ss * (1.0f / 64.0f) + 1e-6f);
    vec<T, 2> ks = *(const device vec<T, 2>*)(k_scale + i0);
    k0 = k0 * k_inv * float(ks.x);
    k1 = k1 * k_inv * float(ks.y);
    *(device vec<T, 2>*)(k_out + out_off) = vec<T, 2>(T(k0 * c_val - k1 * s_val), T(k1 * c_val + k0 * s_val));

    *(device vec<T, 2>*)(v_out + out_off) = *(const device vec<T, 2>*)(qkv + base + 2 * C + i0);
";

/// Coalesced [B, H, N, 64] -> [B, N, H * 64] transpose (fallback when NAX FlashAttention is unavailable).
/// Threadgroup = (32, H, 1), Grid = (32, H, B * N).
pub(super) const ATTN_OUT_TRANSPOSE_SRC: &CStr = c"
    const uint H = uint(x_shape[1]);
    const uint N = uint(x_shape[2]);
    const uint lane = thread_index_in_simdgroup;
    const uint h = thread_position_in_threadgroup.y;
    const uint bn = threadgroup_position_in_grid.z;
    const uint b = bn / N;
    const uint n = bn - b * N;
    const uint i0 = lane * 2;
    const size_t in_off = ((size_t(b) * size_t(H) + size_t(h)) * size_t(N) + size_t(n)) * 64 + i0;
    const size_t out_off = size_t(bn) * (size_t(H) * 64) + size_t(h) * 64 + i0;
    *(device vec<T, 2>*)(out + out_off) = *(const device vec<T, 2>*)(x + in_off);
";

/// Final-block 6/12 pre-QKV gather-transpose + LayerNorm: emits full 12-source
/// LayerNorm (`norm_full [LEN, 12*D0, C]`) for K/V while writing un-normalized
/// residual (`x_kept`) and LayerNorm (`norm_kept`) ONLY for the 6 kept output
/// sources `HEADS = [0, 1, 2, 3, 8, 10]` (`[LEN, 6*D0, C]`).
/// Threadgroup = (C/4, 1, 1), Grid = (C/4, 12 * D0, LEN).
pub(super) const GATHER_TRANSPOSE_LN_HEADS_SRC: &CStr = c"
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
    const size_t full_row = (size_t(l) * size_t(S * D0) + size_t(sd0)) * size_t(c4);

    vec<T, 4> v = reinterpret_cast<const device vec<T, 4>*>(src)[src_row + tid];
    size_t kept_row = 0;
    if (kept_s >= 0) {
        kept_row = (size_t(l) * size_t(6 * D0) + size_t(uint(kept_s) * D0 + d0)) * size_t(c4);
        reinterpret_cast<device vec<T, 4>*>(x_kept)[kept_row + tid] = v;
    }

    float f0 = float(v.x), f1 = float(v.y), f2 = float(v.z), f3 = float(v.w);
    threadgroup float scratch[8];
    threadgroup float shared_mean;
    threadgroup float shared_inv;

    float psum = metal::simd_sum(f0 + f1 + f2 + f3);
    if (lane == 0) scratch[sg] = psum;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = (lane < nsg) ? scratch[lane] : 0.0f;
        tot = metal::simd_sum(tot);
        if (lane == 0) shared_mean = tot * (1.0f / float(C));
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float mean = shared_mean;

    float d0v = f0 - mean, d1v = f1 - mean, d2v = f2 - mean, d3v = f3 - mean;
    float pvar = metal::simd_sum(d0v * d0v + d1v * d1v + d2v * d2v + d3v * d3v);
    if (lane == 0) scratch[sg] = pvar;
    threadgroup_barrier(mem_flags::mem_threadgroup);
    if (sg == 0) {
        float tot = (lane < nsg) ? scratch[lane] : 0.0f;
        tot = metal::simd_sum(tot);
        if (lane == 0) shared_inv = metal::rsqrt(tot * (1.0f / float(C)) + 1e-5f);
    }
    threadgroup_barrier(mem_flags::mem_threadgroup);
    const float inv = shared_inv;

    vec<T, 4> w = reinterpret_cast<const device vec<T, 4>*>(weight)[tid];
    vec<T, 4> b = reinterpret_cast<const device vec<T, 4>*>(bias)[tid];
    vec<T, 4> norm_v = vec<T, 4>(
        T(d0v * inv * float(w.x) + float(b.x)),
        T(d1v * inv * float(w.y) + float(b.y)),
        T(d2v * inv * float(w.z) + float(b.z)),
        T(d3v * inv * float(w.w) + float(b.w))
    );
    reinterpret_cast<device vec<T, 4>*>(norm_full)[full_row + tid] = norm_v;
    if (kept_s >= 0) {
        reinterpret_cast<device vec<T, 4>*>(norm_kept)[kept_row + tid] = norm_v;
    }
";

/// Fused Q-only RMSNorm (dim=64) + interleaved RoPE + [B, NQ, H, 64] -> [B, H, NQ, 64].
/// Threadgroup = (32, H, 1), Grid = (32, H, B * NQ).
pub(super) const Q_ROPE_SRC: &CStr = c"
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
    const size_t out_off = ((size_t(b) * size_t(H) + size_t(h)) * size_t(N) + size_t(n)) * 64 + i0;

    const float c_val = float(cos_tab[size_t(n) * 32 + lane]);
    const float s_val = float(sin_tab[size_t(n) * 32 + lane]);

    vec<T, 2> qv = *(const device vec<T, 2>*)(q_in + base + i0);
    float q0 = float(qv.x);
    float q1 = float(qv.y);
    float q_ss = metal::simd_sum(q0 * q0 + q1 * q1);
    float q_inv = metal::rsqrt(q_ss * (1.0f / 64.0f) + 1e-6f);
    vec<T, 2> qs = *(const device vec<T, 2>*)(q_scale + i0);
    q0 = q0 * q_inv * float(qs.x);
    q1 = q1 * q_inv * float(qs.y);
    *(device vec<T, 2>*)(q_out + out_off) = vec<T, 2>(T(q0 * c_val - q1 * s_val), T(q1 * c_val + q0 * s_val));
";

/// Fused KV split + K RMSNorm (dim=64) + interleaved RoPE + [B, NK, 2*H*64] -> [B, H, NK, 64].
/// Threadgroup = (32, H, 1), Grid = (32, H, B * NK).
pub(super) const KV_ROPE_SPLIT_SRC: &CStr = c"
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
    const size_t out_off = ((size_t(b) * size_t(H) + size_t(h)) * size_t(N) + size_t(n)) * 64 + i0;

    const float c_val = float(cos_tab[size_t(n) * 32 + lane]);
    const float s_val = float(sin_tab[size_t(n) * 32 + lane]);

    vec<T, 2> kv = *(const device vec<T, 2>*)(kv_in + base + i0);
    float k0 = float(kv.x);
    float k1 = float(kv.y);
    float k_ss = metal::simd_sum(k0 * k0 + k1 * k1);
    float k_inv = metal::rsqrt(k_ss * (1.0f / 64.0f) + 1e-6f);
    vec<T, 2> ks = *(const device vec<T, 2>*)(k_scale + i0);
    k0 = k0 * k_inv * float(ks.x);
    k1 = k1 * k_inv * float(ks.y);
    *(device vec<T, 2>*)(k_out + out_off) = vec<T, 2>(T(k0 * c_val - k1 * s_val), T(k1 * c_val + k0 * s_val));

    *(device vec<T, 2>*)(v_out + out_off) = *(const device vec<T, 2>*)(kv_in + base + C + i0);
";
