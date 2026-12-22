//! Cleanroom 32-bit Byte-Renormalized Multi-Context rANS & Golomb-Rice Bitplane Splitter.
//!
//! Optimized with:
//! - Division-free Granlund-Montgomery reciprocal multiplication in the rANS encoder (8-byte `EncSym`)
//! - Backward scratch emission (eliminates `Vec::push` and `Vec::reverse` overhead)
//! - Single-lookup packed 32-bit `slot_table` in the rANS decoder (`sym | freq<<8 | bias<<20`)
//! - Fast Shannon entropy estimator for candidate model selection without redundant encoding
//! - Compile-time LUTs for `mag_ctx8`, Base-3 quintets, and Base-5 triplets

use std::cell::RefCell;
use std::sync::OnceLock;

use crate::format::{read_varint, write_varint, BitReader, BitWriter, QuaAudioError};

pub const PROB_BITS: u32 = 12;
pub const PROB_SCALE: u32 = 1 << PROB_BITS; // 4096
const RANS_L: u32 = 1 << 23;
const PROB_MASK: u32 = PROB_SCALE - 1;
/// `(RANS_L >> PROB_BITS) << 8 = 1 << 19`
const X_MAX_SHIFT: u32 = 19;

/// Compile-time 256-byte LUT for `mag_ctx8(b)`.
const MAG_CTX8_LUT: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 0usize;
    while i < 256 {
        t[i] = match i {
            0 => 0,
            1 => 1,
            2..=3 => 2,
            4..=7 => 3,
            8..=15 => 4,
            16..=63 => 5,
            64..=191 => 6,
            _ => 7,
        };
        i += 1;
    }
    t
};

/// Compile-time Base-3 quintet unpack LUT (`0..=242` -> 5 digits in `0..=2`).
const BASE3_UNPACK_LUT: [[u8; 5]; 256] = {
    let mut t = [[0u8; 5]; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut v = i;
        let mut k = 0;
        while k < 5 {
            t[i][k] = (v % 3) as u8;
            v /= 3;
            k += 1;
        }
        i += 1;
    }
    t
};

/// Compile-time Base-5 triplet unpack LUT (`0..=124` -> 3 digits in `0..=4`).
const BASE5_UNPACK_LUT: [[u8; 3]; 256] = {
    let mut t = [[0u8; 3]; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut v = i;
        let mut k = 0;
        while k < 3 {
            t[i][k] = (v % 5) as u8;
            v /= 5;
            k += 1;
        }
        i += 1;
    }
    t
};

/// Precomputed bit cost `round((12 - log2(freq)) * 4096)` for fast rANS size estimation.
fn bits_cost_q12_lut() -> &'static [u32; 4097] {
    static LUT: OnceLock<[u32; 4097]> = OnceLock::new();
    LUT.get_or_init(|| {
        let mut t = [0u32; 4097];
        for f in 1..=4096 {
            let bits = (PROB_BITS as f64) - (f as f64).log2();
            t[f] = (bits * 4096.0).round() as u32;
        }
        t
    })
}

thread_local! {
    static RANS_REV_SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    /// Reusable per-thread flat 8x4096 decode slot table (128 KiB, zero per-call heap alloc/memset).
    static RANS_DEC_SLOTS: RefCell<Vec<u32>> = const { RefCell::new(Vec::new()) };
}

#[inline]
fn fill_slot_table_from_freq(
    freq: &[u16; 256],
    dst: &mut [u32; PROB_SCALE as usize],
) -> Option<u8> {
    for s in 0..256 {
        if freq[s] as u32 == PROB_SCALE {
            return Some(s as u8);
        }
    }
    let mut acc = 0usize;
    let dst_ptr = dst.as_mut_ptr();
    for s in 0..256 {
        let f = freq[s] as usize;
        if f > 0 {
            let mut val = (s as u32) | ((f as u32) << 8);
            const STEP: u32 = 1u32 << 20;
            unsafe {
                let mut p = dst_ptr.add(acc);
                let end = p.add(f);
                while p < end {
                    *p = val;
                    val += STEP;
                    p = p.add(1);
                }
            }
            acc += f;
        }
    }
    debug_assert_eq!(acc, PROB_SCALE as usize);
    None
}

/// Compact 8-byte encoder symbol entry with Granlund-Montgomery reciprocal multiplier.
/// For every `freq in 1..=4095` and `state < (freq << 19)`:
/// `q = ((state as u64 * ((1u64 << 32) | rcp_lo as u64)) >> (32 + sh_extra)) as u32 == state / freq`.
#[derive(Clone, Copy, Default)]
struct EncSym {
    /// `freq (bits 0..12) | (cum << 12) (bits 12..24) | (sh_extra << 24) (bits 24..28)`
    meta: u32,
    /// `ceil(2^(32 + sh_extra) / freq) - 2^32`
    rcp_lo: u32,
}

impl EncSym {
    #[inline]
    fn from_freq_cum(freq: u16, cum: u16) -> Self {
        if freq == 0 || freq as u32 >= PROB_SCALE {
            return Self::default();
        }
        let f = freq as u32;
        let sh_extra = if f <= 1 {
            0u32
        } else {
            32 - (f - 1).leading_zeros()
        };
        let shift = 32 + sh_extra;
        let rcp = ((1u64 << shift) + (f as u64) - 1) / (f as u64);
        let rcp_lo = (rcp - (1u64 << 32)) as u32;
        let meta = (f & 0xFFF) | (((cum as u32) & 0xFFF) << 12) | (sh_extra << 24);
        Self { meta, rcp_lo }
    }
}

/// Lightweight encoder-only rANS model (no 4 KiB decode lookup table!).
#[derive(Clone)]
pub(crate) struct RansEncModel {
    pub(crate) freq: [u16; 256],
    syms: [EncSym; 256],
    pub(crate) single_sym: Option<u8>,
}

impl RansEncModel {
    pub(crate) fn from_counts(counts: &[u32; 256]) -> Self {
        let freq = normalize_counts(counts);
        Self::from_normalized_freq(freq)
    }

    fn from_normalized_freq(freq: [u16; 256]) -> Self {
        let mut syms = [EncSym::default(); 256];
        let mut acc = 0u16;
        let mut single_sym = None;
        for s in 0..256 {
            let f = freq[s];
            if f > 0 {
                if f as u32 == PROB_SCALE {
                    single_sym = Some(s as u8);
                } else {
                    syms[s] = EncSym::from_freq_cum(f, acc);
                }
                acc += f;
            }
        }
        debug_assert_eq!(acc as u32, PROB_SCALE);
        Self {
            freq,
            syms,
            single_sym,
        }
    }

    pub(crate) fn write_table(&self, out: &mut Vec<u8>) {
        if let Some(s) = self.single_sym {
            out.push(0);
            out.push(s);
            return;
        }
        let mut active_syms = [0u8; 256];
        let mut active_len = 0usize;
        for s in 0..256 {
            if self.freq[s] > 0 {
                active_syms[active_len] = s as u8;
                active_len += 1;
            }
        }
        if active_len <= 32 {
            out.push(1);
            out.push(active_len as u8);
            out.extend_from_slice(&active_syms[..active_len]);
            for &s in &active_syms[..active_len - 1] {
                write_varint(out, self.freq[s as usize] as u64);
            }
        } else {
            out.push(2);
            let mut bitmap = [0u8; 32];
            for &s in &active_syms[..active_len] {
                bitmap[(s as usize) >> 3] |= 1 << (s & 7);
            }
            out.extend_from_slice(&bitmap);
            for &s in &active_syms[..active_len - 1] {
                write_varint(out, self.freq[s as usize] as u64);
            }
        }
    }

    #[inline(always)]
    fn encode_sym(&self, sym: u8, state: &mut u32, rev_buf: &mut [u8], out_ptr: &mut usize) {
        let e = self.syms[sym as usize];
        let freq = e.meta & 0xFFF;
        let start = (e.meta >> 12) & 0xFFF;
        let sh = 32 + (e.meta >> 24);
        let x_max = freq << X_MAX_SHIFT;
        let mut st = *state;
        if st >= x_max {
            *out_ptr -= 1;
            rev_buf[*out_ptr] = st as u8;
            st >>= 8;
            if st >= x_max {
                *out_ptr -= 1;
                rev_buf[*out_ptr] = st as u8;
                st >>= 8;
            }
        }
        let rcp = (1u64 << 32) | (e.rcp_lo as u64);
        let q = ((st as u64 * rcp) >> sh) as u32;
        let rem = st - q * freq;
        *state = (q << PROB_BITS) + rem + start;
    }
}

/// Generic single-lookup decoder rANS model (used by `rans_decode_multi_context`).
struct RansDecModel {
    single_sym: Option<u8>,
    slot_table: Vec<u32>,
}

impl RansDecModel {
    fn read_table(bytes: &[u8], pos: &mut usize) -> Result<Self, QuaAudioError> {
        let freq = read_freq_table(bytes, pos)?;
        for s in 0..256 {
            if freq[s] as u32 == PROB_SCALE {
                return Ok(Self {
                    single_sym: Some(s as u8),
                    slot_table: Vec::new(),
                });
            }
        }
        let mut slot_table = vec![0u32; PROB_SCALE as usize];
        let mut acc = 0usize;
        for s in 0..256 {
            let f = freq[s] as usize;
            if f > 0 {
                let base = (s as u32) | ((f as u32) << 8);
                for bias in 0..f {
                    slot_table[acc + bias] = base | ((bias as u32) << 20);
                }
                acc += f;
            }
        }
        Ok(Self {
            single_sym: None,
            slot_table,
        })
    }
}

fn normalize_counts(counts: &[u32; 256]) -> [u16; 256] {
    let mut total = 0u64;
    let mut active = 0usize;
    let mut last_sym = 0usize;
    for i in 0..256 {
        let c = counts[i];
        if c > 0 {
            total += c as u64;
            active += 1;
            last_sym = i;
        }
    }
    let mut freq = [0u16; 256];
    if total == 0 {
        freq[0] = PROB_SCALE as u16;
        return freq;
    }
    if active == 1 {
        freq[last_sym] = PROB_SCALE as u16;
        return freq;
    }

    let mut assigned: i32 = 0;
    let half_total = total / 2;
    let mut best_cnt_idx = last_sym;
    let mut best_cnt = 0u32;
    for i in 0..256 {
        let c = counts[i];
        if c > 0 {
            if c > best_cnt {
                best_cnt = c;
                best_cnt_idx = i;
            }
            let scaled = (((c as u64) << PROB_BITS) + half_total) / total;
            let f = (scaled as u16).max(1);
            freq[i] = f;
            assigned += f as i32;
        }
    }

    let mut diff = PROB_SCALE as i32 - assigned;
    if diff > 0 {
        freq[best_cnt_idx] += diff as u16;
    } else {
        while diff < 0 {
            let mut best = None;
            let mut best_f = 1u16;
            for (i, &f) in freq.iter().enumerate() {
                if f > best_f {
                    best_f = f;
                    best = Some(i);
                }
            }
            let idx = best.expect("PROB_SCALE >= 256 guarantees reducible symbol");
            freq[idx] -= 1;
            diff += 1;
        }
    }
    freq
}

fn read_freq_table(bytes: &[u8], pos: &mut usize) -> Result<[u16; 256], QuaAudioError> {
    if *pos >= bytes.len() {
        return Err(QuaAudioError::CorruptedStream(
            "EOF reading rANS table".into(),
        ));
    }
    let mode = bytes[*pos];
    *pos += 1;
    let mut freq = [0u16; 256];
    match mode {
        0 => {
            if *pos >= bytes.len() {
                return Err(QuaAudioError::CorruptedStream(
                    "EOF reading constant rANS symbol".into(),
                ));
            }
            let sym = bytes[*pos] as usize;
            *pos += 1;
            freq[sym] = PROB_SCALE as u16;
        }
        1 => {
            if *pos >= bytes.len() {
                return Err(QuaAudioError::CorruptedStream(
                    "EOF reading sparse rANS count".into(),
                ));
            }
            let count = bytes[*pos] as usize;
            *pos += 1;
            if count < 2 || count > 256 || *pos + count > bytes.len() {
                return Err(QuaAudioError::CorruptedStream(
                    "invalid sparse rANS symbol list".into(),
                ));
            }
            let syms_start = *pos;
            *pos += count;
            let mut sum = 0u32;
            for i in 0..(count - 1) {
                let s = bytes[syms_start + i] as usize;
                let f = read_varint(bytes, pos)? as u32;
                if f == 0 || sum + f >= PROB_SCALE {
                    return Err(QuaAudioError::CorruptedStream(
                        "invalid sparse rANS frequency".into(),
                    ));
                }
                freq[s] = f as u16;
                sum += f;
            }
            let last_s = bytes[syms_start + count - 1] as usize;
            freq[last_s] = (PROB_SCALE - sum) as u16;
        }
        2 => {
            if *pos + 32 > bytes.len() {
                return Err(QuaAudioError::CorruptedStream(
                    "EOF reading rANS bitmap".into(),
                ));
            }
            let mut syms = [0u8; 256];
            let mut sym_len = 0usize;
            for byte_idx in 0..32usize {
                let mut mask = bytes[*pos + byte_idx];
                while mask != 0 {
                    let bit = mask.trailing_zeros() as usize;
                    syms[sym_len] = ((byte_idx << 3) | bit) as u8;
                    sym_len += 1;
                    mask &= mask - 1;
                }
            }
            *pos += 32;
            if sym_len < 2 {
                return Err(QuaAudioError::CorruptedStream(
                    "invalid rANS bitmap count".into(),
                ));
            }
            let mut sum = 0u32;
            for &s in &syms[..sym_len - 1] {
                let f = read_varint(bytes, pos)? as u32;
                if f == 0 || sum + f >= PROB_SCALE {
                    return Err(QuaAudioError::CorruptedStream(
                        "invalid rANS frequency".into(),
                    ));
                }
                freq[s as usize] = f as u16;
                sum += f;
            }
            freq[syms[sym_len - 1] as usize] = (PROB_SCALE - sum) as u16;
        }
        _ => {
            return Err(QuaAudioError::CorruptedStream(format!(
                "unknown rANS table mode {mode}"
            )));
        }
    }
    Ok(freq)
}

#[derive(Clone, Debug)]
pub struct RansModel {
    pub freq: [u16; 256],
    pub cum: [u16; 257],
}

impl RansModel {
    pub fn from_counts(counts: &[u32; 256]) -> Self {
        Self::from_normalized_freq(normalize_counts(counts))
    }

    pub fn from_normalized_freq(freq: [u16; 256]) -> Self {
        let mut cum = [0u16; 257];
        let mut acc = 0u16;
        for s in 0..256 {
            cum[s] = acc;
            acc += freq[s];
        }
        cum[256] = acc;
        debug_assert_eq!(acc as u32, PROB_SCALE);
        Self { freq, cum }
    }

    pub fn write_table(&self, out: &mut Vec<u8>) {
        RansEncModel::from_normalized_freq(self.freq).write_table(out);
    }

    pub fn read_table(bytes: &[u8], pos: &mut usize) -> Result<Self, QuaAudioError> {
        let freq = read_freq_table(bytes, pos)?;
        Ok(Self::from_normalized_freq(freq))
    }
}

#[inline]
fn freq_table_encoded_bytes(freq: &[u16; 256]) -> (usize, bool) {
    let mut active = 0usize;
    let mut varint_bytes = 0usize;
    let mut last_varint = 0usize;
    for &f in freq {
        if f > 0 {
            if f as u32 == PROB_SCALE {
                return (2, true);
            }
            active += 1;
            let vb = if f < 0x80 { 1 } else { 2 };
            varint_bytes += vb;
            last_varint = vb;
        }
    }
    let freq_part = varint_bytes.saturating_sub(last_varint);
    let sz = if active <= 32 {
        2 + active + freq_part
    } else {
        33 + freq_part
    };
    (sz, false)
}

/// Estimate total encoded rANS size directly from counts & normalized frequencies
/// WITHOUT computing any Granlund-Montgomery reciprocal divisions!
#[inline]
pub(crate) fn estimate_rans_bytes_from_freqs(
    sym_len: usize,
    counts: &[[u32; 256]],
    freqs: &[[u16; 256]],
) -> usize {
    if sym_len == 0 {
        return 1;
    }
    let lut = bits_cost_q12_lut();
    let mut header_bytes = varint_len(sym_len as u64);
    let mut all_const = true;
    let mut bits_q12 = 0u64;
    for (c, f_arr) in counts.iter().zip(freqs.iter()) {
        let (tbytes, is_const) = freq_table_encoded_bytes(f_arr);
        header_bytes += tbytes;
        if !is_const {
            all_const = false;
            for s in 0..256 {
                let cnt = c[s];
                if cnt > 0 {
                    bits_q12 += (cnt as u64) * (lut[f_arr[s] as usize] as u64);
                }
            }
        }
    }
    if all_const {
        return header_bytes;
    }
    let payload_bytes = ((bits_q12 + 32_767) >> 15) as usize;
    header_bytes + 4 + varint_len(payload_bytes as u64) + payload_bytes
}

#[inline]
pub(crate) fn varint_len(mut v: u64) -> usize {
    let mut n = 1;
    while v >= 0x80 {
        v >>= 7;
        n += 1;
    }
    n
}

/// Encode `symbols` with per-position context indices (`contexts[i] < num_contexts`)
/// into a single shared 32-bit rANS stream.
pub fn rans_encode_contextual(symbols: &[u8], contexts: &[u8], num_contexts: usize) -> Vec<u8> {
    debug_assert_eq!(symbols.len(), contexts.len());
    let mut out = Vec::new();
    write_varint(&mut out, symbols.len() as u64);
    if symbols.is_empty() {
        return out;
    }

    let mut counts = vec![[0u32; 256]; num_contexts];
    for (&s, &c) in symbols.iter().zip(contexts.iter()) {
        counts[c as usize][s as usize] += 1;
    }
    let models: Vec<RansEncModel> = counts.iter().map(RansEncModel::from_counts).collect();
    for model in &models {
        model.write_table(&mut out);
    }

    if models.iter().all(|m| m.single_sym.is_some()) {
        return out;
    }

    RANS_REV_SCRATCH.with(|cell| {
        let mut scratch = cell.borrow_mut();
        let cap_need = symbols.len() + (symbols.len() >> 1) + 16;
        if scratch.len() < cap_need {
            scratch.resize(cap_need, 0);
        }
        let mut out_ptr = scratch.len();
        let mut state: u32 = RANS_L;

        for (&sym, &ctx) in symbols.iter().zip(contexts.iter()).rev() {
            models[ctx as usize].encode_sym(sym, &mut state, &mut scratch, &mut out_ptr);
        }

        let payload = &scratch[out_ptr..];
        out.reserve(4 + 5 + payload.len());
        out.extend_from_slice(&state.to_le_bytes());
        write_varint(&mut out, payload.len() as u64);
        out.extend_from_slice(payload);
    });
    out
}

/// Decode a contextual rANS stream where the caller supplies `ctx_fn(index, decoded_so_far)`.
pub fn rans_decode_contextual<F>(
    bytes: &[u8],
    pos: &mut usize,
    num_contexts: usize,
    mut ctx_fn: F,
) -> Result<Vec<u8>, QuaAudioError>
where
    F: FnMut(usize, &[u8]) -> usize,
{
    let len = read_varint(bytes, pos)? as usize;
    if len == 0 {
        return Ok(Vec::new());
    }
    if len > 256 * 1024 * 1024 {
        return Err(QuaAudioError::CorruptedStream(
            "rANS length exceeds safety limit".into(),
        ));
    }

    let mut models = Vec::with_capacity(num_contexts);
    for _ in 0..num_contexts {
        models.push(RansDecModel::read_table(bytes, pos)?);
    }

    let mut out = Vec::with_capacity(len);
    if models.iter().all(|m| m.single_sym.is_some()) {
        for i in 0..len {
            let ctx = ctx_fn(i, &out);
            out.push(models[ctx].single_sym.unwrap());
        }
        return Ok(out);
    }

    if *pos + 4 > bytes.len() {
        return Err(QuaAudioError::CorruptedStream(
            "EOF reading rANS initial state".into(),
        ));
    }
    let mut state = u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().unwrap());
    *pos += 4;
    let payload_len = read_varint(bytes, pos)? as usize;
    if *pos + payload_len > bytes.len() {
        return Err(QuaAudioError::CorruptedStream(
            "truncated rANS payload".into(),
        ));
    }
    let payload = &bytes[*pos..*pos + payload_len];
    *pos += payload_len;
    let mut p_idx = 0usize;

    for i in 0..len {
        let ctx = ctx_fn(i, &out);
        let model = &models[ctx];
        let sym = if let Some(cs) = model.single_sym {
            cs
        } else {
            let entry = model.slot_table[(state & PROB_MASK) as usize];
            let s = (entry & 0xFF) as u8;
            let freq = (entry >> 8) & 0xFFF;
            let bias = entry >> 20;
            state = freq * (state >> PROB_BITS) + bias;
            if state < RANS_L {
                if p_idx + 2 <= payload_len {
                    state = (state << 8) | (payload[p_idx] as u32);
                    p_idx += 1;
                    if state < RANS_L {
                        state = (state << 8) | (payload[p_idx] as u32);
                        p_idx += 1;
                    }
                } else {
                    while state < RANS_L {
                        if p_idx >= payload_len {
                            return Err(QuaAudioError::CorruptedStream(
                                "rANS renormalization underrun".into(),
                            ));
                        }
                        state = (state << 8) | (payload[p_idx] as u32);
                        p_idx += 1;
                    }
                }
            }
            s
        };
        out.push(sym);
    }

    Ok(out)
}

/// Fast specialized Order-0 rANS encoder (zero context allocation, division-free).
pub fn rans_encode_order0(symbols: &[u8]) -> Vec<u8> {
    if symbols.is_empty() {
        return vec![0];
    }
    let mut counts = [0u32; 256];
    for &s in symbols {
        counts[s as usize] += 1;
    }
    let model = RansEncModel::from_counts(&counts);
    rans_encode_order0_with_model(symbols, &model)
}

pub(crate) fn rans_encode_order0_with_model(symbols: &[u8], model: &RansEncModel) -> Vec<u8> {
    let mut out = Vec::new();
    write_varint(&mut out, symbols.len() as u64);
    if symbols.is_empty() {
        return out;
    }
    model.write_table(&mut out);
    if model.single_sym.is_some() {
        return out;
    }

    RANS_REV_SCRATCH.with(|cell| {
        let mut scratch = cell.borrow_mut();
        let cap_need = symbols.len() + (symbols.len() >> 1) + 16;
        if scratch.len() < cap_need {
            scratch.resize(cap_need, 0);
        }
        let mut out_ptr = scratch.len();
        let mut state: u32 = RANS_L;

        for &sym in symbols.iter().rev() {
            model.encode_sym(sym, &mut state, &mut scratch, &mut out_ptr);
        }

        let payload = &scratch[out_ptr..];
        out.reserve(4 + 5 + payload.len());
        out.extend_from_slice(&state.to_le_bytes());
        write_varint(&mut out, payload.len() as u64);
        out.extend_from_slice(payload);
    });
    out
}

/// Fast specialized Order-0 rANS decoder (reusable slot table, uninitialized output buffer,
/// bounds-free inner renorm loop).
pub fn rans_decode_order0(bytes: &[u8], pos: &mut usize) -> Result<Vec<u8>, QuaAudioError> {
    let len = read_varint(bytes, pos)? as usize;
    if len == 0 {
        return Ok(Vec::new());
    }
    if len > 256 * 1024 * 1024 {
        return Err(QuaAudioError::CorruptedStream(
            "rANS length exceeds safety limit".into(),
        ));
    }
    let freq = read_freq_table(bytes, pos)?;
    RANS_DEC_SLOTS.with(|cell| {
        let mut slots = cell.borrow_mut();
        if slots.len() < PROB_SCALE as usize {
            slots.resize(PROB_SCALE as usize, 0);
        }
        let table: &mut [u32; PROB_SCALE as usize] =
            (&mut slots[..PROB_SCALE as usize]).try_into().unwrap();
        if let Some(cs) = fill_slot_table_from_freq(&freq, table) {
            return Ok(vec![cs; len]);
        }

        if *pos + 4 > bytes.len() {
            return Err(QuaAudioError::CorruptedStream(
                "EOF reading rANS initial state".into(),
            ));
        }
        let mut state = u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().unwrap());
        *pos += 4;
        let payload_len = read_varint(bytes, pos)? as usize;
        if *pos + payload_len > bytes.len() {
            return Err(QuaAudioError::CorruptedStream(
                "truncated rANS payload".into(),
            ));
        }
        let payload = &bytes[*pos..*pos + payload_len];
        *pos += payload_len;
        let mut p_idx = 0usize;
        let mut out = Vec::<u8>::with_capacity(len);
        let safe_limit = payload_len.saturating_sub(2);
        let t_ptr = table.as_ptr();
        let p_ptr = payload.as_ptr();
        let o_ptr = out.as_mut_ptr();

        let mut i = 0;
        unsafe {
            while i < len && p_idx <= safe_limit {
                let entry = *t_ptr.add((state & PROB_MASK) as usize);
                *o_ptr.add(i) = entry as u8;
                let freq = (entry >> 8) & 0xFFF;
                let bias = entry >> 20;
                state = freq * (state >> PROB_BITS) + bias;
                if state < RANS_L {
                    state = (state << 8) | (*p_ptr.add(p_idx) as u32);
                    p_idx += 1;
                    if state < RANS_L {
                        state = (state << 8) | (*p_ptr.add(p_idx) as u32);
                        p_idx += 1;
                    }
                }
                i += 1;
            }
            while i < len {
                let entry = *t_ptr.add((state & PROB_MASK) as usize);
                *o_ptr.add(i) = entry as u8;
                let freq = (entry >> 8) & 0xFFF;
                let bias = entry >> 20;
                state = freq * (state >> PROB_BITS) + bias;
                while state < RANS_L {
                    if p_idx >= payload_len {
                        return Err(QuaAudioError::CorruptedStream(
                            "rANS renormalization underrun".into(),
                        ));
                    }
                    state = (state << 8) | (*p_ptr.add(p_idx) as u32);
                    p_idx += 1;
                }
                i += 1;
            }
            out.set_len(len);
        }
        Ok(out)
    })
}

/// Fast specialized Order-1 4-bucket magnitude context rANS encoder (`prev_byte >> 6`, zero ctx alloc).
pub fn rans_encode_order1_bucketed(symbols: &[u8]) -> Vec<u8> {
    if symbols.is_empty() {
        return vec![0];
    }
    let mut counts = [[0u32; 256]; 4];
    let mut prev = 0u8;
    for &s in symbols {
        counts[(prev >> 6) as usize][s as usize] += 1;
        prev = s;
    }
    let models = [
        RansEncModel::from_counts(&counts[0]),
        RansEncModel::from_counts(&counts[1]),
        RansEncModel::from_counts(&counts[2]),
        RansEncModel::from_counts(&counts[3]),
    ];
    rans_encode_order1_bucketed_with_models(symbols, &models)
}

pub(crate) fn rans_encode_order1_bucketed_with_models(
    symbols: &[u8],
    models: &[RansEncModel; 4],
) -> Vec<u8> {
    let mut out = Vec::new();
    write_varint(&mut out, symbols.len() as u64);
    if symbols.is_empty() {
        return out;
    }
    for m in models {
        m.write_table(&mut out);
    }
    if models.iter().all(|m| m.single_sym.is_some()) {
        return out;
    }

    RANS_REV_SCRATCH.with(|cell| {
        let mut scratch = cell.borrow_mut();
        let cap_need = symbols.len() + (symbols.len() >> 1) + 16;
        if scratch.len() < cap_need {
            scratch.resize(cap_need, 0);
        }
        let mut out_ptr = scratch.len();
        let mut state: u32 = RANS_L;

        for i in (1..symbols.len()).rev() {
            let ctx = (symbols[i - 1] >> 6) as usize;
            let m = &models[ctx];
            if m.single_sym.is_none() {
                m.encode_sym(symbols[i], &mut state, &mut scratch, &mut out_ptr);
            }
        }
        if models[0].single_sym.is_none() {
            models[0].encode_sym(symbols[0], &mut state, &mut scratch, &mut out_ptr);
        }

        let payload = &scratch[out_ptr..];
        out.reserve(4 + 5 + payload.len());
        out.extend_from_slice(&state.to_le_bytes());
        write_varint(&mut out, payload.len() as u64);
        out.extend_from_slice(payload);
    });
    out
}

pub fn rans_decode_order1_bucketed(
    bytes: &[u8],
    pos: &mut usize,
) -> Result<Vec<u8>, QuaAudioError> {
    let len = read_varint(bytes, pos)? as usize;
    if len == 0 {
        return Ok(Vec::new());
    }
    if len > 256 * 1024 * 1024 {
        return Err(QuaAudioError::CorruptedStream(
            "rANS length exceeds safety limit".into(),
        ));
    }
    let freqs = [
        read_freq_table(bytes, pos)?,
        read_freq_table(bytes, pos)?,
        read_freq_table(bytes, pos)?,
        read_freq_table(bytes, pos)?,
    ];
    RANS_DEC_SLOTS.with(|cell| {
        let mut slots = cell.borrow_mut();
        let need = 4 * (PROB_SCALE as usize);
        if slots.len() < need {
            slots.resize(need, 0);
        }
        let mut singles = [None; 4];
        for c in 0..4 {
            let dst: &mut [u32; PROB_SCALE as usize] =
                (&mut slots[c * 4096..(c + 1) * 4096]).try_into().unwrap();
            singles[c] = fill_slot_table_from_freq(&freqs[c], dst);
        }

        let mut out = Vec::<u8>::with_capacity(len);
        if singles.iter().all(|s| s.is_some()) {
            let mut ctx = 0usize;
            for _ in 0..len {
                let sym = singles[ctx].unwrap();
                out.push(sym);
                ctx = (sym >> 6) as usize;
            }
            return Ok(out);
        }

        if *pos + 4 > bytes.len() {
            return Err(QuaAudioError::CorruptedStream(
                "EOF reading rANS initial state".into(),
            ));
        }
        let mut state = u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().unwrap());
        *pos += 4;
        let payload_len = read_varint(bytes, pos)? as usize;
        if *pos + payload_len > bytes.len() {
            return Err(QuaAudioError::CorruptedStream(
                "truncated rANS payload".into(),
            ));
        }
        let payload = &bytes[*pos..*pos + payload_len];
        *pos += payload_len;
        let mut p_idx = 0usize;
        let mut ctx = 0usize;
        let safe_limit = payload_len.saturating_sub(2);
        let t_ptr = slots.as_ptr();
        let p_ptr = payload.as_ptr();
        let o_ptr = out.as_mut_ptr();

        if singles.iter().all(|s| s.is_none()) {
            let mut i = 0;
            unsafe {
                while i < len && p_idx <= safe_limit {
                    let entry = *t_ptr.add((ctx << 12) | ((state & PROB_MASK) as usize));
                    let sym = entry as u8;
                    *o_ptr.add(i) = sym;
                    let freq = (entry >> 8) & 0xFFF;
                    let bias = entry >> 20;
                    state = freq * (state >> PROB_BITS) + bias;
                    if state < RANS_L {
                        state = (state << 8) | (*p_ptr.add(p_idx) as u32);
                        p_idx += 1;
                        if state < RANS_L {
                            state = (state << 8) | (*p_ptr.add(p_idx) as u32);
                            p_idx += 1;
                        }
                    }
                    ctx = (sym >> 6) as usize;
                    i += 1;
                }
                while i < len {
                    let entry = *t_ptr.add((ctx << 12) | ((state & PROB_MASK) as usize));
                    let sym = entry as u8;
                    *o_ptr.add(i) = sym;
                    let freq = (entry >> 8) & 0xFFF;
                    let bias = entry >> 20;
                    state = freq * (state >> PROB_BITS) + bias;
                    while state < RANS_L {
                        if p_idx >= payload_len {
                            return Err(QuaAudioError::CorruptedStream(
                                "rANS renormalization underrun".into(),
                            ));
                        }
                        state = (state << 8) | (*p_ptr.add(p_idx) as u32);
                        p_idx += 1;
                    }
                    ctx = (sym >> 6) as usize;
                    i += 1;
                }
                out.set_len(len);
            }
            return Ok(out);
        }

        unsafe {
            for i in 0..len {
                let sym = if let Some(cs) = singles[ctx] {
                    cs
                } else {
                    let entry = *t_ptr.add((ctx << 12) | ((state & PROB_MASK) as usize));
                    let s = entry as u8;
                    let freq = (entry >> 8) & 0xFFF;
                    let bias = entry >> 20;
                    state = freq * (state >> PROB_BITS) + bias;
                    if state < RANS_L {
                        if p_idx <= safe_limit {
                            state = (state << 8) | (*p_ptr.add(p_idx) as u32);
                            p_idx += 1;
                            if state < RANS_L {
                                state = (state << 8) | (*p_ptr.add(p_idx) as u32);
                                p_idx += 1;
                            }
                        } else {
                            while state < RANS_L {
                                if p_idx >= payload_len {
                                    return Err(QuaAudioError::CorruptedStream(
                                        "rANS renormalization underrun".into(),
                                    ));
                                }
                                state = (state << 8) | (*p_ptr.add(p_idx) as u32);
                                p_idx += 1;
                            }
                        }
                    }
                    s
                };
                *o_ptr.add(i) = sym;
                ctx = (sym >> 6) as usize;
            }
            out.set_len(len);
        }
        Ok(out)
    })
}

/// Logarithmic 8-bucket magnitude context classifier for skewed spectral/quotient streams.
#[inline(always)]
pub fn mag_ctx8(b: u8) -> usize {
    MAG_CTX8_LUT[b as usize] as usize
}

/// Fast specialized Order-1 8-bucket logarithmic magnitude context rANS encoder.
pub fn rans_encode_order1_mag8(symbols: &[u8]) -> Vec<u8> {
    if symbols.is_empty() {
        return vec![0];
    }
    let mut counts = [[0u32; 256]; 8];
    let mut prev = 0u8;
    for &s in symbols {
        counts[MAG_CTX8_LUT[prev as usize] as usize][s as usize] += 1;
        prev = s;
    }
    let models = [
        RansEncModel::from_counts(&counts[0]),
        RansEncModel::from_counts(&counts[1]),
        RansEncModel::from_counts(&counts[2]),
        RansEncModel::from_counts(&counts[3]),
        RansEncModel::from_counts(&counts[4]),
        RansEncModel::from_counts(&counts[5]),
        RansEncModel::from_counts(&counts[6]),
        RansEncModel::from_counts(&counts[7]),
    ];
    rans_encode_order1_mag8_with_models(symbols, &models)
}

pub(crate) fn rans_encode_order1_mag8_with_models(
    symbols: &[u8],
    models: &[RansEncModel; 8],
) -> Vec<u8> {
    let mut out = Vec::new();
    write_varint(&mut out, symbols.len() as u64);
    if symbols.is_empty() {
        return out;
    }
    for m in models {
        m.write_table(&mut out);
    }
    if models.iter().all(|m| m.single_sym.is_some()) {
        return out;
    }

    RANS_REV_SCRATCH.with(|cell| {
        let mut scratch = cell.borrow_mut();
        let cap_need = symbols.len() + (symbols.len() >> 1) + 16;
        if scratch.len() < cap_need {
            scratch.resize(cap_need, 0);
        }
        let mut out_ptr = scratch.len();
        let mut state: u32 = RANS_L;

        for i in (1..symbols.len()).rev() {
            let ctx = MAG_CTX8_LUT[symbols[i - 1] as usize] as usize;
            let m = &models[ctx];
            if m.single_sym.is_none() {
                m.encode_sym(symbols[i], &mut state, &mut scratch, &mut out_ptr);
            }
        }
        if models[0].single_sym.is_none() {
            models[0].encode_sym(symbols[0], &mut state, &mut scratch, &mut out_ptr);
        }

        let payload = &scratch[out_ptr..];
        out.reserve(4 + 5 + payload.len());
        out.extend_from_slice(&state.to_le_bytes());
        write_varint(&mut out, payload.len() as u64);
        out.extend_from_slice(payload);
    });
    out
}

pub fn rans_decode_order1_mag8(bytes: &[u8], pos: &mut usize) -> Result<Vec<u8>, QuaAudioError> {
    let len = read_varint(bytes, pos)? as usize;
    if len == 0 {
        return Ok(Vec::new());
    }
    if len > 256 * 1024 * 1024 {
        return Err(QuaAudioError::CorruptedStream(
            "rANS length exceeds safety limit".into(),
        ));
    }
    let freqs = [
        read_freq_table(bytes, pos)?,
        read_freq_table(bytes, pos)?,
        read_freq_table(bytes, pos)?,
        read_freq_table(bytes, pos)?,
        read_freq_table(bytes, pos)?,
        read_freq_table(bytes, pos)?,
        read_freq_table(bytes, pos)?,
        read_freq_table(bytes, pos)?,
    ];
    RANS_DEC_SLOTS.with(|cell| {
        let mut slots = cell.borrow_mut();
        let need = 8 * (PROB_SCALE as usize);
        if slots.len() < need {
            slots.resize(need, 0);
        }
        let mut singles = [None; 8];
        for c in 0..8 {
            let dst: &mut [u32; PROB_SCALE as usize] =
                (&mut slots[c * 4096..(c + 1) * 4096]).try_into().unwrap();
            singles[c] = fill_slot_table_from_freq(&freqs[c], dst);
        }

        let mut out = Vec::<u8>::with_capacity(len);
        if singles.iter().all(|s| s.is_some()) {
            let mut ctx = 0usize;
            for _ in 0..len {
                let sym = singles[ctx].unwrap();
                out.push(sym);
                ctx = MAG_CTX8_LUT[sym as usize] as usize;
            }
            return Ok(out);
        }

        if *pos + 4 > bytes.len() {
            return Err(QuaAudioError::CorruptedStream(
                "EOF reading rANS initial state".into(),
            ));
        }
        let mut state = u32::from_le_bytes(bytes[*pos..*pos + 4].try_into().unwrap());
        *pos += 4;
        let payload_len = read_varint(bytes, pos)? as usize;
        if *pos + payload_len > bytes.len() {
            return Err(QuaAudioError::CorruptedStream(
                "truncated rANS payload".into(),
            ));
        }
        let payload = &bytes[*pos..*pos + payload_len];
        *pos += payload_len;
        let mut p_idx = 0usize;
        let mut ctx = 0usize;
        let safe_limit = payload_len.saturating_sub(2);
        let t_ptr = slots.as_ptr();
        let p_ptr = payload.as_ptr();
        let o_ptr = out.as_mut_ptr();

        if singles.iter().all(|s| s.is_none()) {
            let mut i = 0;
            unsafe {
                while i < len && p_idx <= safe_limit {
                    let entry = *t_ptr.add((ctx << 12) | ((state & PROB_MASK) as usize));
                    let sym = entry as u8;
                    *o_ptr.add(i) = sym;
                    let freq = (entry >> 8) & 0xFFF;
                    let bias = entry >> 20;
                    state = freq * (state >> PROB_BITS) + bias;
                    if state < RANS_L {
                        state = (state << 8) | (*p_ptr.add(p_idx) as u32);
                        p_idx += 1;
                        if state < RANS_L {
                            state = (state << 8) | (*p_ptr.add(p_idx) as u32);
                            p_idx += 1;
                        }
                    }
                    ctx = *MAG_CTX8_LUT.get_unchecked(sym as usize) as usize;
                    i += 1;
                }
                while i < len {
                    let entry = *t_ptr.add((ctx << 12) | ((state & PROB_MASK) as usize));
                    let sym = entry as u8;
                    *o_ptr.add(i) = sym;
                    let freq = (entry >> 8) & 0xFFF;
                    let bias = entry >> 20;
                    state = freq * (state >> PROB_BITS) + bias;
                    while state < RANS_L {
                        if p_idx >= payload_len {
                            return Err(QuaAudioError::CorruptedStream(
                                "rANS renormalization underrun".into(),
                            ));
                        }
                        state = (state << 8) | (*p_ptr.add(p_idx) as u32);
                        p_idx += 1;
                    }
                    ctx = *MAG_CTX8_LUT.get_unchecked(sym as usize) as usize;
                    i += 1;
                }
                out.set_len(len);
            }
            return Ok(out);
        }

        unsafe {
            for i in 0..len {
                let sym = if let Some(cs) = singles[ctx] {
                    cs
                } else {
                    let entry = *t_ptr.add((ctx << 12) | ((state & PROB_MASK) as usize));
                    let s = entry as u8;
                    let freq = (entry >> 8) & 0xFFF;
                    let bias = entry >> 20;
                    state = freq * (state >> PROB_BITS) + bias;
                    if state < RANS_L {
                        if p_idx <= safe_limit {
                            state = (state << 8) | (*p_ptr.add(p_idx) as u32);
                            p_idx += 1;
                            if state < RANS_L {
                                state = (state << 8) | (*p_ptr.add(p_idx) as u32);
                                p_idx += 1;
                            }
                        } else {
                            while state < RANS_L {
                                if p_idx >= payload_len {
                                    return Err(QuaAudioError::CorruptedStream(
                                        "rANS renormalization underrun".into(),
                                    ));
                                }
                                state = (state << 8) | (*p_ptr.add(p_idx) as u32);
                                p_idx += 1;
                            }
                        }
                    }
                    s
                };
                *o_ptr.add(i) = sym;
                ctx = *MAG_CTX8_LUT.get_unchecked(sym as usize) as usize;
            }
            out.set_len(len);
        }
        Ok(out)
    })
}

/// Single-pass histogram + model selection across `(order0, order1_bucketed, order1_mag8)`.
/// Builds reciprocal tables ONLY for the winning model!
pub(crate) fn rans_encode_best_of_three(symbols: &[u8], allow_order0: bool) -> (u8, Vec<u8>) {
    if symbols.is_empty() {
        return (if allow_order0 { 0 } else { 1 }, vec![0]);
    }
    let mut c0 = [0u32; 256];
    let mut c1 = [[0u32; 256]; 4];
    let mut c2 = [[0u32; 256]; 8];

    let mut prev = 0u8;
    for &s in symbols {
        let si = s as usize;
        if allow_order0 {
            c0[si] += 1;
        }
        c1[(prev >> 6) as usize][si] += 1;
        c2[MAG_CTX8_LUT[prev as usize] as usize][si] += 1;
        prev = s;
    }

    let f1 = [
        normalize_counts(&c1[0]),
        normalize_counts(&c1[1]),
        normalize_counts(&c1[2]),
        normalize_counts(&c1[3]),
    ];
    let est1 = estimate_rans_bytes_from_freqs(symbols.len(), &c1, &f1);

    let f2 = [
        normalize_counts(&c2[0]),
        normalize_counts(&c2[1]),
        normalize_counts(&c2[2]),
        normalize_counts(&c2[3]),
        normalize_counts(&c2[4]),
        normalize_counts(&c2[5]),
        normalize_counts(&c2[6]),
        normalize_counts(&c2[7]),
    ];
    let est2 = estimate_rans_bytes_from_freqs(symbols.len(), &c2, &f2);

    let mut best_mode = if est2 < est1 { 2u8 } else { 1u8 };
    let mut best_est = est1.min(est2);

    let mut f0_opt = None;
    if allow_order0 {
        let f0 = normalize_counts(&c0);
        let est0 = estimate_rans_bytes_from_freqs(symbols.len(), &[c0], std::slice::from_ref(&f0));
        if est0 <= best_est {
            best_mode = 0;
            best_est = est0;
        }
        f0_opt = Some(f0);
    }
    let _ = best_est;

    // Build reciprocal EncSym tables ONLY for the winning candidate!
    let encoded = match best_mode {
        0 => {
            let m0 = RansEncModel::from_normalized_freq(f0_opt.unwrap());
            rans_encode_order0_with_model(symbols, &m0)
        }
        1 => {
            let m1 = [
                RansEncModel::from_normalized_freq(f1[0]),
                RansEncModel::from_normalized_freq(f1[1]),
                RansEncModel::from_normalized_freq(f1[2]),
                RansEncModel::from_normalized_freq(f1[3]),
            ];
            rans_encode_order1_bucketed_with_models(symbols, &m1)
        }
        _ => {
            let m2 = [
                RansEncModel::from_normalized_freq(f2[0]),
                RansEncModel::from_normalized_freq(f2[1]),
                RansEncModel::from_normalized_freq(f2[2]),
                RansEncModel::from_normalized_freq(f2[3]),
                RansEncModel::from_normalized_freq(f2[4]),
                RansEncModel::from_normalized_freq(f2[5]),
                RansEncModel::from_normalized_freq(f2[6]),
                RansEncModel::from_normalized_freq(f2[7]),
            ];
            rans_encode_order1_mag8_with_models(symbols, &m2)
        }
    };
    (best_mode, encoded)
}

/// Super-fast Order-0 rANS size estimate (zero reciprocal divisions, zero encoding).
#[inline]
pub(crate) fn estimate_order0_rans_bytes(symbols: &[u8]) -> usize {
    if symbols.is_empty() {
        return 1;
    }
    let mut c0 = [0u32; 256];
    for &s in symbols {
        c0[s as usize] += 1;
    }
    let f0 = normalize_counts(&c0);
    estimate_rans_bytes_from_freqs(symbols.len(), &[c0], std::slice::from_ref(&f0))
}

/// Super-fast entropy size estimate for `(order0?, order1_bucketed, order1_mag8)` (zero encoding).
pub(crate) fn estimate_best_rans_bytes_ex(symbols: &[u8], allow_order0: bool) -> usize {
    if symbols.is_empty() {
        return 1;
    }
    let mut c0 = [0u32; 256];
    let mut c1 = [[0u32; 256]; 4];
    let mut c2 = [[0u32; 256]; 8];
    let mut prev = 0u8;
    for &s in symbols {
        let si = s as usize;
        if allow_order0 {
            c0[si] += 1;
        }
        c1[(prev >> 6) as usize][si] += 1;
        c2[MAG_CTX8_LUT[prev as usize] as usize][si] += 1;
        prev = s;
    }
    let f1 = [
        normalize_counts(&c1[0]),
        normalize_counts(&c1[1]),
        normalize_counts(&c1[2]),
        normalize_counts(&c1[3]),
    ];
    let f2 = [
        normalize_counts(&c2[0]),
        normalize_counts(&c2[1]),
        normalize_counts(&c2[2]),
        normalize_counts(&c2[3]),
        normalize_counts(&c2[4]),
        normalize_counts(&c2[5]),
        normalize_counts(&c2[6]),
        normalize_counts(&c2[7]),
    ];
    let mut best = estimate_rans_bytes_from_freqs(symbols.len(), &c1, &f1)
        .min(estimate_rans_bytes_from_freqs(symbols.len(), &c2, &f2));
    if allow_order0 {
        let f0 = normalize_counts(&c0);
        let est0 = estimate_rans_bytes_from_freqs(symbols.len(), &[c0], std::slice::from_ref(&f0));
        best = best.min(est0);
    }
    best
}

/// Super-fast entropy size estimate for a solid block byte stream (including 1-byte mode tag).
pub(crate) fn estimate_best_rans_bytes(symbols: &[u8]) -> usize {
    if symbols.len() < 24 {
        return 1 + varint_len(symbols.len() as u64) + symbols.len();
    }
    let best_rans = 1 + estimate_best_rans_bytes_ex(symbols, false);
    let raw = 1 + varint_len(symbols.len() as u64) + symbols.len();
    best_rans.min(raw)
}

/// Choose optimal Rice parameter `k in 0..=20` for unsigned ZigZag spectral magnitudes in a band.
pub fn optimal_rice_k(values: &[u32]) -> u8 {
    if values.is_empty() {
        return 0;
    }
    let sum: u64 = values.iter().map(|&v| v as u64).sum();
    let mean = sum / (values.len() as u64).max(1);
    if mean == 0 {
        return 0;
    }
    let scaled = (mean * 181) >> 8;
    if scaled == 0 {
        0
    } else {
        (63 - scaled.leading_zeros()).min(20) as u8
    }
}

/// Split unsigned spectral integers using Rice parameter `k`.
pub fn split_rice_band(
    values: &[u32],
    k: u8,
    quot_stream: &mut Vec<u8>,
    rem_writer: &mut BitWriter,
) {
    let shift = k as u32;
    quot_stream.reserve(values.len());
    if shift == 0 {
        for &v in values {
            if v < 255 {
                quot_stream.push(v as u8);
            } else {
                quot_stream.push(255);
                write_varint(quot_stream, (v - 255) as u64);
            }
        }
        return;
    }
    for &v in values {
        let q = v >> shift;
        if q < 255 {
            quot_stream.push(q as u8);
        } else {
            quot_stream.push(255);
            write_varint(quot_stream, (q - 255) as u64);
        }
    }
    rem_writer.write_rice_remainders(values, shift);
}

/// Inverse of `split_rice_band` (64-bit register-hoisted BitReader fast path).
pub fn unsplit_rice_band(
    count: usize,
    k: u8,
    quot_stream: &[u8],
    quot_pos: &mut usize,
    rem_reader: &mut BitReader<'_>,
    out: &mut [u32],
) -> Result<(), QuaAudioError> {
    let shift = k as u32;
    let qlen = quot_stream.len();
    let mut qp = *quot_pos;
    if shift == 0 {
        for slot in out.iter_mut().take(count) {
            if qp >= qlen {
                return Err(QuaAudioError::CorruptedStream(
                    "EOF in Rice quotient stream".into(),
                ));
            }
            let b = quot_stream[qp];
            qp += 1;
            *slot = if b < 255 {
                b as u32
            } else {
                255u32.saturating_add(read_varint(quot_stream, &mut qp)? as u32)
            };
        }
        *quot_pos = qp;
        return Ok(());
    }

    // Fast path when both quotient stream & remainder bitstream have guaranteed headroom
    let need_bits = count * (shift as usize);
    let rlen = rem_reader.bytes.len();
    if qp + count <= qlen && rem_reader.pos + ((need_bits + 63) >> 3) + 8 <= rlen {
        let mask = (1u64 << shift) - 1;
        let mut acc = rem_reader.acc;
        let mut bits = rem_reader.bits;
        let mut rpos = rem_reader.pos;
        let rptr = rem_reader.bytes.as_ptr();
        let qptr = quot_stream.as_ptr();
        let optr = out.as_mut_ptr();
        for i in 0..count {
            let b = if qp < qlen {
                let v = unsafe { *qptr.add(qp) };
                qp += 1;
                v
            } else {
                rem_reader.acc = acc;
                rem_reader.bits = bits;
                rem_reader.pos = rpos;
                return Err(QuaAudioError::CorruptedStream(
                    "EOF in Rice quotient stream".into(),
                ));
            };
            let q = if b < 255 {
                b as u32
            } else {
                255u32.saturating_add(read_varint(quot_stream, &mut qp)? as u32)
            };
            if bits < shift {
                let w = unsafe { rptr.add(rpos).cast::<u64>().read_unaligned() }.to_le();
                acc |= w << bits;
                let adv = (63 - bits) >> 3;
                rpos += adv as usize;
                bits += adv << 3;
            }
            let rem = (acc & mask) as u32;
            acc >>= shift;
            bits -= shift;
            unsafe {
                *optr.add(i) = (q << shift) | rem;
            }
        }
        rem_reader.acc = acc;
        rem_reader.bits = bits;
        rem_reader.pos = rpos;
        *quot_pos = qp;
        return Ok(());
    }

    for slot in out.iter_mut().take(count) {
        if qp >= qlen {
            return Err(QuaAudioError::CorruptedStream(
                "EOF in Rice quotient stream".into(),
            ));
        }
        let b = quot_stream[qp];
        qp += 1;
        let q = if b < 255 {
            b as u32
        } else {
            255u32.saturating_add(read_varint(quot_stream, &mut qp)? as u32)
        };
        let rem = rem_reader.read_bits(shift)?;
        *slot = (q << shift) | rem;
    }
    *quot_pos = qp;
    Ok(())
}

/// Pack ZigZag integers in `0..=2` as Base-3 quintets (5 symbols -> 1 byte in `0..=242`).
pub fn pack_base3_quintets(values: &[u32], out: &mut Vec<u8>) {
    let mut chunks = values.chunks_exact(5);
    out.reserve((values.len() + 4) / 5);
    for c in &mut chunks {
        let acc = (c[0] as u8)
            + (c[1] as u8) * 3
            + (c[2] as u8) * 9
            + (c[3] as u8) * 27
            + (c[4] as u8) * 81;
        out.push(acc);
    }
    let rem = chunks.remainder();
    if !rem.is_empty() {
        let mut acc = 0u8;
        let mut mul = 1u8;
        for &v in rem {
            acc += (v as u8) * mul;
            mul *= 3;
        }
        out.push(acc);
    }
}

/// Inverse of `pack_base3_quintets` (division-free LUT).
pub fn unpack_base3_quintets(
    count: usize,
    src: &[u8],
    pos: &mut usize,
    out: &mut [u32],
) -> Result<(), QuaAudioError> {
    let n_bytes = (count + 4) / 5;
    if *pos + n_bytes > src.len() {
        return Err(QuaAudioError::CorruptedStream(
            "EOF in base-3 quintet stream".into(),
        ));
    }
    let slice = &src[*pos..*pos + n_bytes];
    *pos += n_bytes;
    let full = count / 5;
    for bi in 0..full {
        let d = BASE3_UNPACK_LUT[slice[bi] as usize];
        let base = bi * 5;
        out[base] = d[0] as u32;
        out[base + 1] = d[1] as u32;
        out[base + 2] = d[2] as u32;
        out[base + 3] = d[3] as u32;
        out[base + 4] = d[4] as u32;
    }
    let tail = count - full * 5;
    if tail > 0 {
        let d = BASE3_UNPACK_LUT[slice[full] as usize];
        let base = full * 5;
        for k in 0..tail {
            out[base + k] = d[k] as u32;
        }
    }
    Ok(())
}

/// Pack ZigZag integers in `0..=4` as Base-5 triplets (3 symbols -> 1 byte in `0..=124`).
pub fn pack_base5_triplets(values: &[u32], out: &mut Vec<u8>) {
    let mut chunks = values.chunks_exact(3);
    out.reserve((values.len() + 2) / 3);
    for c in &mut chunks {
        let acc = (c[0] as u8) + (c[1] as u8) * 5 + (c[2] as u8) * 25;
        out.push(acc);
    }
    let rem = chunks.remainder();
    if !rem.is_empty() {
        let mut acc = 0u8;
        let mut mul = 1u8;
        for &v in rem {
            acc += (v as u8) * mul;
            mul *= 5;
        }
        out.push(acc);
    }
}

/// Inverse of `pack_base5_triplets` (division-free LUT).
pub fn unpack_base5_triplets(
    count: usize,
    src: &[u8],
    pos: &mut usize,
    out: &mut [u32],
) -> Result<(), QuaAudioError> {
    let n_bytes = (count + 2) / 3;
    if *pos + n_bytes > src.len() {
        return Err(QuaAudioError::CorruptedStream(
            "EOF in base-5 triplet stream".into(),
        ));
    }
    let slice = &src[*pos..*pos + n_bytes];
    *pos += n_bytes;
    let full = count / 3;
    for bi in 0..full {
        let d = BASE5_UNPACK_LUT[slice[bi] as usize];
        let base = bi * 3;
        out[base] = d[0] as u32;
        out[base + 1] = d[1] as u32;
        out[base + 2] = d[2] as u32;
    }
    let tail = count - full * 3;
    if tail > 0 {
        let d = BASE5_UNPACK_LUT[slice[full] as usize];
        let base = full * 3;
        for k in 0..tail {
            out[base + k] = d[k] as u32;
        }
    }
    Ok(())
}

/// Emit ZigZag residual values into `(ctrl, quot, micro, rem_writer)`.
pub fn emit_residual_band_subhdr(
    values: &[u32],
    ctrl: &mut Vec<u8>,
    quot: &mut Vec<u8>,
    micro: &mut Vec<u8>,
    rem_writer: &mut BitWriter,
) {
    let max_zz = values.iter().copied().max().unwrap_or(0);
    if max_zz == 0 {
        ctrl.push(255);
    } else if max_zz <= 2 {
        ctrl.push(253);
        pack_base3_quintets(values, micro);
    } else if max_zz <= 4 {
        ctrl.push(254);
        pack_base5_triplets(values, micro);
    } else {
        let k = optimal_rice_k(values);
        ctrl.push(k);
        split_rice_band(values, k, quot, rem_writer);
    }
}

/// Lossy V2 residual sub-header emitter with truncation-free fixed-point Rice `k` estimation.
pub fn emit_lossy_band_subhdr(
    values: &[u32],
    ctrl: &mut Vec<u8>,
    quot: &mut Vec<u8>,
    micro: &mut Vec<u8>,
    rem_writer: &mut BitWriter,
) {
    let max_zz = values.iter().copied().max().unwrap_or(0);
    if max_zz == 0 {
        ctrl.push(255);
    } else if max_zz <= 2 {
        ctrl.push(253);
        pack_base3_quintets(values, micro);
    } else if max_zz <= 4 {
        ctrl.push(254);
        pack_base5_triplets(values, micro);
    } else {
        let sum: u64 = values.iter().map(|&v| v as u64).sum();
        let denom = (values.len() as u64).max(1) << 8;
        let scaled = (sum * 181) / denom;
        let k = if scaled == 0 {
            0
        } else {
            (63 - scaled.leading_zeros()).min(20) as u8
        };
        ctrl.push(k);
        split_rice_band(values, k, quot, rem_writer);
    }
}

/// Inverse of `emit_residual_band_subhdr`.
#[allow(clippy::too_many_arguments)]
pub fn read_residual_band_subhdr(
    count: usize,
    ctrl: &[u8],
    cpos: &mut usize,
    quot: &[u8],
    qpos: &mut usize,
    micro: &[u8],
    upos: &mut usize,
    rem_reader: &mut BitReader<'_>,
    out: &mut [u32],
) -> Result<(), QuaAudioError> {
    if *cpos >= ctrl.len() {
        return Err(QuaAudioError::CorruptedStream(
            "EOF reading residual band sub-header".into(),
        ));
    }
    let tag = ctrl[*cpos];
    *cpos += 1;
    match tag {
        255 => {
            out[..count].fill(0);
            Ok(())
        }
        253 => unpack_base3_quintets(count, micro, upos, out),
        254 => unpack_base5_triplets(count, micro, upos, out),
        k if k <= 24 => unsplit_rice_band(count, k, quot, qpos, rem_reader, out),
        _ => Err(QuaAudioError::CorruptedStream(format!(
            "invalid residual band sub-header {tag}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enc_sym_reciprocal_division_is_exact_for_all_freqs() {
        for freq in 1u16..=4095 {
            let e = EncSym::from_freq_cum(freq, 0);
            let f = e.meta & 0xFFF;
            let sh = 32 + (e.meta >> 24);
            let rcp = (1u64 << 32) | (e.rcp_lo as u64);
            let x_max = f << X_MAX_SHIFT;
            for &st in &[0u32, 1, f - 1, f, f + 1, x_max / 2, x_max - f, x_max - 1] {
                let q = ((st as u64 * rcp) >> sh) as u32;
                assert_eq!(q, st / f, "mismatch for freq={freq}, st={st}");
            }
        }
    }
}
