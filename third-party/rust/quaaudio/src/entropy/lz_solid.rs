//! Cleanroom Sliding-Window Solid Compressor (LZ77 + Repeat-Offset Stride Cache + Multi-Stream rANS).
//! Exploits cross-frame stride repetition in `.qaa` clusters and cross-track redundancy in `.qaab` banks.

use std::cell::RefCell;

use crate::entropy::rans::{
    estimate_best_rans_bytes, estimate_best_rans_bytes_ex, estimate_order0_rans_bytes,
    rans_decode_order0, rans_decode_order1_bucketed, rans_decode_order1_mag8,
    rans_encode_best_of_three, rans_encode_order0, varint_len,
};
use crate::format::{read_varint, write_varint, BitReader, BitWriter, QuaAudioError};
use crate::parallel::par_join3;
use crate::simd::match_length_fast;

const MIN_MATCH: usize = 4;
const MAX_CHAIN: usize = 48;

#[inline(always)]
fn hash4(bytes: &[u8], pos: usize, hash_shift: u32) -> usize {
    let v = unsafe { bytes.as_ptr().add(pos).cast::<u32>().read_unaligned() }.to_le();
    ((v.wrapping_mul(0x9E37_79B1)) >> hash_shift) as usize
}

struct LzScratch {
    head: Vec<u32>,
    prev: Vec<u32>,
    tokens: Vec<u8>,
    extra_lengths: Vec<u8>,
    literals: Vec<u8>,
    offset_codes: Vec<u8>,
}

impl LzScratch {
    const fn new() -> Self {
        Self {
            head: Vec::new(),
            prev: Vec::new(),
            tokens: Vec::new(),
            extra_lengths: Vec::new(),
            literals: Vec::new(),
            offset_codes: Vec::new(),
        }
    }
}

thread_local! {
    static LZ_SCRATCH: RefCell<LzScratch> = const { RefCell::new(LzScratch::new()) };
}

/// Compress a solid byte buffer choosing strictly the smallest representation among:
/// - `0`: Raw uncompressed (fallback for incompressible tiny blocks)
/// - `1`: Pure Order-1 Bucketed rANS (4 magnitude buckets)
/// - `2`: Lazy Sliding-window LZ77 (3-slot repeat LRU) + Multi-Stream rANS
/// - `3`: Pure Order-1 Logarithmic Mag8 rANS (8 magnitude contexts)
///
/// Uses entropy pre-estimation to avoid running both pure Order-1 rANS and 4-stream LZ77 rANS
/// whenever one clearly beats the other (zero compression-ratio regression in close ties).
pub fn solid_compress(input: &[u8], max_window: usize) -> Vec<u8> {
    solid_compress_depth(input, max_window, MAX_CHAIN, true)
}

/// A bounded extra search for the optional pooled LPC candidate.
pub(crate) fn compress_pooled_quotients(input: &[u8], max_window: usize) -> Vec<u8> {
    solid_compress_depth(input, max_window, 4, false)
}

fn solid_compress_depth(input: &[u8], max_window: usize, depth: usize, lazy: bool) -> Vec<u8> {
    if input.len() < 24 {
        let mut out = Vec::with_capacity(1 + 5 + input.len());
        out.push(0);
        write_varint(&mut out, input.len() as u64);
        out.extend_from_slice(input);
        return out;
    }

    let rans_est = estimate_best_rans_bytes(input);
    let win = max_window.clamp(4096, 1 << 20);

    // Run LZ77 tokenization into thread-local scratch; estimate 4-stream rANS cost BEFORE encoding!
    let lz_res = compress_lz77_rans_pruned(input, win, depth, lazy, rans_est);

    match lz_res {
        LzPrunedResult::LzClearlyWins(lz_bytes) => {
            if lz_bytes.len() >= input.len() + 2 {
                let mut out = Vec::with_capacity(1 + 5 + input.len());
                out.push(0);
                write_varint(&mut out, input.len() as u64);
                out.extend_from_slice(input);
                out
            } else {
                lz_bytes
            }
        }
        LzPrunedResult::RansClearlyWins => {
            let (rans_kind, rans_payload) = rans_encode_best_of_three(input, false);
            let rans_mode_byte = if rans_kind == 2 { 3u8 } else { 1u8 };
            let rans_total_len = 1 + rans_payload.len();
            if rans_total_len >= input.len() + 2 {
                let mut out = Vec::with_capacity(1 + 5 + input.len());
                out.push(0);
                write_varint(&mut out, input.len() as u64);
                out.extend_from_slice(input);
                out
            } else {
                let mut v = Vec::with_capacity(rans_total_len);
                v.push(rans_mode_byte);
                v.extend_from_slice(&rans_payload);
                v
            }
        }
        LzPrunedResult::CloseRace(lz_rans) => {
            let (rans_kind, rans_payload) = rans_encode_best_of_three(input, false);
            let rans_mode_byte = if rans_kind == 2 { 3u8 } else { 1u8 };
            let rans_total_len = 1 + rans_payload.len();
            let best_len = lz_rans.len().min(rans_total_len);
            if best_len >= input.len() + 2 {
                let mut out = Vec::with_capacity(1 + 5 + input.len());
                out.push(0);
                write_varint(&mut out, input.len() as u64);
                out.extend_from_slice(input);
                return out;
            }
            if lz_rans.len() < rans_total_len {
                lz_rans
            } else {
                let mut v = Vec::with_capacity(rans_total_len);
                v.push(rans_mode_byte);
                v.extend_from_slice(&rans_payload);
                v
            }
        }
    }
}

/// Try the existing mode-2 syntax with no matches. A single order-0
/// literal table often costs less than four or eight tables for packed tuples.
/// Call only after rate control, so it cannot change the quantizer.
pub(crate) fn smaller_literal_block(input: &[u8], original_size: usize) -> Option<Vec<u8>> {
    if input.len() < 32 {
        return None;
    }
    let literals = rans_encode_order0(input);
    let size = 6 + varint_len(input.len() as u64) + literals.len();
    if size >= original_size {
        return None;
    }
    let mut out = Vec::with_capacity(size);
    out.push(2);
    write_varint(&mut out, input.len() as u64);
    out.extend_from_slice(&[0, 0]); // empty tokens, order-0 literals
    out.extend_from_slice(&literals);
    out.extend_from_slice(&[0, 0, 0]); // empty offsets, lengths and extra bits
    Some(out)
}

/// Exact serialized size, including the stream count and both length prefixes.
pub(crate) fn cluster_payload_len(streams: [&[u8]; 3], rem: &[u8]) -> usize {
    let len = 1 + streams.iter().map(|s| s.len()).sum::<usize>();
    varint_len(len as u64) + len + varint_len(rem.len() as u64) + rem.len()
}

pub(crate) fn cluster_payload(streams: [&[u8]; 3], rem: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(cluster_payload_len(streams, rem));
    let len = 1 + streams.iter().map(|s| s.len()).sum::<usize>();
    write_varint(&mut out, len as u64);
    out.push(3);
    for stream in streams {
        out.extend_from_slice(stream);
    }
    write_varint(&mut out, rem.len() as u64);
    out.extend_from_slice(rem);
    out
}

/// Fast size estimator for `solid_compress_multistream` (no LZ77, pure 1-pass entropy estimate).
#[inline]
pub(crate) fn estimate_multistream_entropy_bytes(streams: &[&[u8]]) -> usize {
    let mut sum = 1usize; // multistream count varint
    for &s in streams {
        sum += estimate_best_rans_bytes(s);
    }
    sum
}

/// Fast candidate cost evaluation for mode selection (shallow greedy LZ77 + zero-encode entropy
/// estimation on all 4 LZ77 sub-streams, eliminating 100% of rANS encoding during competition).
pub(crate) fn solid_compress_multistream_cost_fast(streams: &[&[u8]], max_window: usize) -> usize {
    let mut total = 1usize;
    let win = max_window.clamp(4096, 1 << 20);
    for &input in streams {
        if input.len() < 24 {
            total += 1 + 1 + input.len();
            continue;
        }
        let ent = estimate_best_rans_bytes(input);
        let lz_est = estimate_lz77_rans_cost(input, win, 12);
        total += lz_est.min(ent).min(input.len() + 2);
    }
    total
}

pub fn solid_decompress(bytes: &[u8], pos: &mut usize) -> Result<Vec<u8>, QuaAudioError> {
    if *pos >= bytes.len() {
        return Err(QuaAudioError::CorruptedStream(
            "EOF reading solid block mode".into(),
        ));
    }
    let mode = bytes[*pos];
    *pos += 1;
    match mode {
        0 => {
            let len = read_varint(bytes, pos)? as usize;
            if *pos + len > bytes.len() {
                return Err(QuaAudioError::CorruptedStream(
                    "truncated raw solid block".into(),
                ));
            }
            let out = bytes[*pos..*pos + len].to_vec();
            *pos += len;
            Ok(out)
        }
        1 => rans_decode_order1_bucketed(bytes, pos),
        2 => decompress_lz77_rans(bytes, pos),
        3 => rans_decode_order1_mag8(bytes, pos),
        _ => Err(QuaAudioError::CorruptedStream(format!(
            "unknown solid block mode {mode}"
        ))),
    }
}

/// Compress multiple homogeneous sub-streams independently using `solid_compress`.
pub fn solid_compress_multistream(streams: &[&[u8]], max_window: usize) -> Vec<u8> {
    if streams.len() == 3 {
        let total_in = streams[0].len() + streams[1].len() + streams[2].len();
        if total_in >= 8192 {
            let (c0, c1, c2) = par_join3(
                || solid_compress(streams[0], max_window),
                || solid_compress(streams[1], max_window),
                || solid_compress(streams[2], max_window),
            );
            let mut out = Vec::with_capacity(2 + c0.len() + c1.len() + c2.len());
            write_varint(&mut out, 3);
            out.extend_from_slice(&c0);
            out.extend_from_slice(&c1);
            out.extend_from_slice(&c2);
            return out;
        }
    }
    let mut out = Vec::new();
    write_varint(&mut out, streams.len() as u64);
    for &s in streams {
        let comp = solid_compress(s, max_window);
        out.extend_from_slice(&comp);
    }
    out
}

/// Inverse of `solid_compress_multistream`.
pub fn solid_decompress_multistream(
    bytes: &[u8],
    pos: &mut usize,
    expected: usize,
) -> Result<Vec<Vec<u8>>, QuaAudioError> {
    let count = read_varint(bytes, pos)? as usize;
    if count != expected {
        return Err(QuaAudioError::CorruptedStream(format!(
            "multistream count mismatch: expected {expected}, got {count}"
        )));
    }
    let mut out = Vec::with_capacity(expected);
    for _ in 0..expected {
        out.push(solid_decompress(bytes, pos)?);
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
#[inline]
fn find_best_match(
    input: &[u8],
    pos: usize,
    h: usize,
    max_window: usize,
    max_chain: usize,
    head: &[u32],
    prev: &[u32],
    rep0: usize,
    rep1: usize,
    rep2: usize,
) -> (usize, usize, u8) {
    let n = input.len();
    let max_len = (n - pos).min(65_535);
    let mut best_len = 0usize;
    let mut best_off = 0usize;
    let mut best_rep: u8 = 0; // 0 = new offset, 1 = rep0, 2 = rep1, 3 = rep2

    let ptr = input.as_ptr();
    let target4 = unsafe { ptr.add(pos).cast::<u32>().read_unaligned() };

    // Check 3 repeat offsets first (costs 0 offset bits!)
    for (rep_id, rep_dist) in [(1u8, rep0), (2u8, rep1), (3u8, rep2)] {
        if rep_dist > 0 && rep_dist <= pos && rep_dist <= max_window {
            let cand = pos - rep_dist;
            let cand4 = unsafe { ptr.add(cand).cast::<u32>().read_unaligned() };
            if cand4 == target4 {
                let l = match_length_fast(input, cand, pos, max_len);
                if l > best_len {
                    best_len = l;
                    best_off = rep_dist;
                    best_rep = rep_id;
                    if best_len >= 128 {
                        return (best_len, best_off, best_rep);
                    }
                }
            }
        }
    }

    // Hash-chain search. Every candidate precedes pos, so its suffix also fits.
    let mut cur = unsafe { *head.get_unchecked(h) };
    let mut steps = 0usize;
    let min_cand = pos.saturating_sub(max_window);
    let chain_limit = if best_len >= 32 {
        (max_chain / 4).max(12)
    } else {
        max_chain
    };
    // A strictly better match has to include the first byte past the
    // current best. Test the four-byte suffix ending at that byte.
    if best_len == max_len {
        return (best_len, best_off, best_rep);
    }
    let suffix = |at: usize| u32::from_ne_bytes(input[at..at + 4].try_into().unwrap());
    let mut check_off = best_len.saturating_sub(3);
    let mut check_word = suffix(pos + check_off);
    let prev_ptr = prev.as_ptr();

    while cur != u32::MAX && (cur as usize) >= min_cand && steps < chain_limit {
        let cand = cur as usize;
        if suffix(cand + check_off) == check_word {
            let cand4 = unsafe { ptr.add(cand).cast::<u32>().read_unaligned() };
            if cand4 == target4 {
                let l = match_length_fast(input, cand, pos, max_len);
                let dist = pos - cand;
                let gain_ok = if best_rep != 0 {
                    l > best_len + 1
                } else {
                    l > best_len
                };
                if gain_ok && !(l == 4 && dist > 16_384) {
                    best_len = l;
                    best_off = dist;
                    best_rep = 0;
                    if best_len >= 128 || best_len == max_len {
                        break;
                    }
                    check_off = best_len - 3;
                    check_word = suffix(pos + check_off);
                }
            }
        }
        cur = unsafe { *prev_ptr.add(cand) };
        steps += 1;
    }

    (best_len, best_off, best_rep)
}

enum LzPrunedResult {
    LzClearlyWins(Vec<u8>),
    RansClearlyWins,
    CloseRace(Vec<u8>),
}

/// Core LZ77 tokenizer into `sc`, returning raw offset bits vector.
fn run_lz77_tokenize(
    input: &[u8],
    max_window: usize,
    max_chain: usize,
    use_lazy: bool,
    sc: &mut LzScratch,
) -> Vec<u8> {
    let n = input.len();
    let hash_bits: u32 = if n <= 2048 {
        12
    } else if n <= 16_384 {
        14
    } else {
        16
    };
    let hash_size = 1usize << hash_bits;
    let hash_shift = 32 - hash_bits;

    if sc.head.len() < hash_size {
        sc.head.resize(hash_size, u32::MAX);
    }
    sc.head[..hash_size].fill(u32::MAX);
    if sc.prev.len() < n {
        sc.prev.resize(n, u32::MAX);
    }

    sc.tokens.clear();
    sc.extra_lengths.clear();
    sc.literals.clear();
    sc.offset_codes.clear();
    let mut offset_bits = BitWriter::with_capacity(n / 8);

    let LzScratch {
        head,
        prev,
        tokens,
        extra_lengths,
        literals,
        offset_codes,
    } = sc;
    let head = &mut head[..hash_size];

    let mut rep0: usize = 1;
    let mut rep1: usize = 32; // Default 32-band stride
    let mut rep2: usize = 64;
    let mut lit_start = 0usize;
    let mut pos = 0usize;

    // Carry over lazy-evaluated match so we NEVER run find_best_match twice for the same pos!
    let mut pending: Option<(usize, usize, u8, usize)> = None;

    while pos + MIN_MATCH <= n {
        let miss_run = pos - lit_start;
        // Adaptive chain depth: shrink chain walks during long incompressible runs
        let eff_chain = if miss_run >= 256 {
            (max_chain >> 3).max(4)
        } else if miss_run >= 64 {
            (max_chain >> 2).max(10)
        } else {
            max_chain
        };

        let (best_len, best_off, best_rep, h) = if let Some(p) = pending.take() {
            p
        } else {
            let h = hash4(input, pos, hash_shift);
            let (bl, bo, br) = find_best_match(
                input, pos, h, max_window, eff_chain, head, prev, rep0, rep1, rep2,
            );
            (bl, bo, br, h)
        };

        prev[pos] = head[h];
        head[h] = pos as u32;

        // 1-step lazy match evaluation (caches result for pos+1 if lazy wins!)
        if use_lazy && best_len >= MIN_MATCH && best_len < 32 && pos + 1 + MIN_MATCH <= n {
            let next_h = hash4(input, pos + 1, hash_shift);
            let (next_len, next_off, next_rep) = find_best_match(
                input,
                pos + 1,
                next_h,
                max_window,
                eff_chain,
                head,
                prev,
                rep0,
                rep1,
                rep2,
            );
            if (next_rep != 0 && best_rep == 0 && next_len >= best_len) || next_len >= best_len + 2
            {
                pending = Some((next_len, next_off, next_rep, next_h));
                pos += 1;
                continue;
            }
        }

        if best_len >= MIN_MATCH {
            let lit_len = pos - lit_start;
            literals.extend_from_slice(&input[lit_start..pos]);

            let lit_code = lit_len.min(7) as u8;
            let m_sub = best_len - MIN_MATCH;
            let m_code = m_sub.min(7) as u8;
            let tok = lit_code | (m_code << 3) | (best_rep << 6);
            tokens.push(tok);

            if lit_len >= 7 {
                write_varint(extra_lengths, (lit_len - 7) as u64);
            }
            if m_sub >= 7 {
                write_varint(extra_lengths, (m_sub - 7) as u64);
            }

            match best_rep {
                1 => {}
                2 => {
                    std::mem::swap(&mut rep0, &mut rep1);
                }
                3 => {
                    let d = rep2;
                    rep2 = rep1;
                    rep1 = rep0;
                    rep0 = d;
                }
                _ => {
                    rep2 = rep1;
                    rep1 = rep0;
                    rep0 = best_off;
                    let d = (best_off - 1) as u32;
                    if d < 4 {
                        offset_codes.push(d as u8);
                    } else {
                        let lg = 31 - d.leading_zeros();
                        let extra = lg - 1;
                        let top_bit = (d >> extra) & 1;
                        let code = ((lg << 1) | top_bit) as u8;
                        offset_codes.push(code);
                        offset_bits.write_bits(d & ((1 << extra) - 1), extra);
                    }
                }
            }

            // Insert skipped interior match bytes into hash chain (strictly before pos + best_len!)
            let insert_end = (pos + best_len - 1).min(n.saturating_sub(MIN_MATCH));
            let step_ins = if best_len > 32 { 2 } else { 1 };
            let mut p = pos + 1;
            while p <= insert_end {
                let hh = hash4(input, p, hash_shift);
                prev[p] = head[hh];
                head[hh] = p as u32;
                p += step_ins;
            }

            pos += best_len;
            lit_start = pos;
        } else {
            // Incompressible-stream skip acceleration: widen probe stride (up to 4) during miss runs
            let step = if miss_run > 64 {
                1 + ((miss_run - 64) >> 6).min(3)
            } else {
                1
            };
            pos += step;
        }
    }

    // Trailing literals
    if lit_start < n {
        literals.extend_from_slice(&input[lit_start..n]);
    }

    offset_bits.finish()
}

fn estimate_lz77_streams_bytes(n: usize, sc: &LzScratch, raw_off_bits_len: usize) -> usize {
    let tok_est = estimate_order0_rans_bytes(&sc.tokens);
    let lit_est = estimate_best_rans_bytes_ex(&sc.literals, true);
    let off_est = estimate_order0_rans_bytes(&sc.offset_codes);
    let ext_est = estimate_order0_rans_bytes(&sc.extra_lengths);
    let hdr =
        2 + if n < 128 {
            1
        } else if n < 16384 {
            2
        } else {
            3
        } + if raw_off_bits_len < 128 {
            1
        } else if raw_off_bits_len < 16384 {
            2
        } else {
            3
        };
    hdr + tok_est + lit_est + off_est + ext_est + raw_off_bits_len
}

fn estimate_lz77_rans_cost(input: &[u8], max_window: usize, max_chain: usize) -> usize {
    LZ_SCRATCH.with(|cell| {
        let mut sc = cell.borrow_mut();
        let raw_off_bits = run_lz77_tokenize(input, max_window, max_chain, false, &mut sc);
        if sc.tokens.is_empty() {
            return usize::MAX;
        }
        estimate_lz77_streams_bytes(input.len(), &sc, raw_off_bits.len())
    })
}

fn compress_lz77_rans_pruned(
    input: &[u8],
    max_window: usize,
    max_chain: usize,
    use_lazy: bool,
    rans_est: usize,
) -> LzPrunedResult {
    let n = input.len();
    LZ_SCRATCH.with(|cell| {
        let mut sc = cell.borrow_mut();
        let raw_off_bits = run_lz77_tokenize(input, max_window, max_chain, use_lazy, &mut sc);

        // If LZ77 found almost no matches, pure Order-1 rANS is guaranteed smaller!
        if sc.tokens.is_empty() || (sc.literals.len() > (n * 97) / 100 && n > 64) {
            return LzPrunedResult::RansClearlyWins;
        }

        let lz_est = estimate_lz77_streams_bytes(n, &sc, raw_off_bits.len());
        let margin = (rans_est >> 6).max(16);
        if rans_est + margin < lz_est {
            return LzPrunedResult::RansClearlyWins;
        }

        let tok_enc = rans_encode_order0(&sc.tokens);
        let (lit_mode, lit_payload) = rans_encode_best_of_three(&sc.literals, true);
        let off_enc = rans_encode_order0(&sc.offset_codes);
        let ext_enc = rans_encode_order0(&sc.extra_lengths);

        let mut out = Vec::with_capacity(
            17 + tok_enc.len()
                + lit_payload.len()
                + off_enc.len()
                + ext_enc.len()
                + raw_off_bits.len(),
        );
        out.push(2); // mode 2 = LZ77 + Multi-Stream rANS
        write_varint(&mut out, n as u64);
        out.extend_from_slice(&tok_enc);
        out.push(lit_mode);
        out.extend_from_slice(&lit_payload);
        out.extend_from_slice(&off_enc);
        out.extend_from_slice(&ext_enc);
        write_varint(&mut out, raw_off_bits.len() as u64);
        out.extend_from_slice(&raw_off_bits);

        if out.len() + margin < rans_est {
            LzPrunedResult::LzClearlyWins(out)
        } else {
            LzPrunedResult::CloseRace(out)
        }
    })
}

fn decompress_lz77_rans(bytes: &[u8], pos: &mut usize) -> Result<Vec<u8>, QuaAudioError> {
    let out_len = read_varint(bytes, pos)? as usize;
    if out_len > 512 * 1024 * 1024 {
        return Err(QuaAudioError::CorruptedStream(
            "solid LZ output exceeds safety limit".into(),
        ));
    }
    let tokens = rans_decode_order0(bytes, pos)?;
    if *pos >= bytes.len() {
        return Err(QuaAudioError::CorruptedStream(
            "EOF reading LZ literal mode".into(),
        ));
    }
    let lit_mode = bytes[*pos];
    *pos += 1;
    let literals = match lit_mode {
        0 => rans_decode_order0(bytes, pos)?,
        1 => rans_decode_order1_bucketed(bytes, pos)?,
        2 => rans_decode_order1_mag8(bytes, pos)?,
        _ => {
            return Err(QuaAudioError::CorruptedStream(format!(
                "unknown LZ literal mode {lit_mode}"
            )));
        }
    };
    let offset_codes = rans_decode_order0(bytes, pos)?;
    let extra_lengths = rans_decode_order0(bytes, pos)?;
    let bits_len = read_varint(bytes, pos)? as usize;
    if *pos + bits_len > bytes.len() {
        return Err(QuaAudioError::CorruptedStream(
            "truncated solid LZ offset bits".into(),
        ));
    }
    let mut off_reader = BitReader::new(&bytes[*pos..*pos + bits_len]);
    *pos += bits_len;

    let mut out = Vec::with_capacity(out_len);
    let mut lit_idx = 0usize;
    let mut off_idx = 0usize;
    let mut ext_pos = 0usize;
    let mut rep0 = 1usize;
    let mut rep1 = 32usize;
    let mut rep2 = 64usize;

    for &tok in &tokens {
        let mut lit_len = (tok & 0x07) as usize;
        let mut m_sub = ((tok >> 3) & 0x07) as usize;
        let off_kind = (tok >> 6) & 0x03;

        if lit_len == 7 {
            lit_len += read_varint(&extra_lengths, &mut ext_pos)? as usize;
        }
        if m_sub == 7 {
            m_sub += read_varint(&extra_lengths, &mut ext_pos)? as usize;
        }
        let match_len = m_sub + MIN_MATCH;

        if lit_idx + lit_len > literals.len() || out.len() + lit_len > out_len {
            return Err(QuaAudioError::CorruptedStream("LZ literal overrun".into()));
        }
        if lit_len > 0 {
            out.extend_from_slice(&literals[lit_idx..lit_idx + lit_len]);
            lit_idx += lit_len;
        }

        let dist = match off_kind {
            1 => rep0,
            2 => {
                std::mem::swap(&mut rep0, &mut rep1);
                rep0
            }
            3 => {
                let d = rep2;
                rep2 = rep1;
                rep1 = rep0;
                rep0 = d;
                d
            }
            _ => {
                if off_idx >= offset_codes.len() {
                    return Err(QuaAudioError::CorruptedStream(
                        "LZ offset code underrun".into(),
                    ));
                }
                let code = offset_codes[off_idx];
                off_idx += 1;
                let d = if code < 4 {
                    code as u32
                } else {
                    let lg = (code >> 1) as u32;
                    let top_bit = (code & 1) as u32;
                    let extra = lg - 1;
                    let low = off_reader.read_bits(extra)?;
                    (1u32 << lg) | (top_bit << extra) | low
                };
                let new_dist = (d as usize) + 1;
                rep2 = rep1;
                rep1 = rep0;
                rep0 = new_dist;
                new_dist
            }
        };

        if dist == 0 || dist > out.len() || out.len() + match_len > out_len {
            return Err(QuaAudioError::CorruptedStream(
                "LZ match distance out of bounds".into(),
            ));
        }

        let start = out.len() - dist;
        if dist >= match_len {
            // Fast non-overlapping memcpy!
            out.extend_from_within(start..start + match_len);
        } else if dist == 1 {
            // Fast RLE memset!
            let fill = out[start];
            out.resize(out.len() + match_len, fill);
        } else {
            // Overlapping match copy via doubling chunks!
            let mut copied = 0usize;
            while copied < match_len {
                let chunk = (out.len() - start).min(match_len - copied);
                out.extend_from_within(start..start + chunk);
                copied += chunk;
            }
        }
    }

    let rem = literals.len().saturating_sub(lit_idx);
    if out.len() + rem != out_len {
        return Err(QuaAudioError::CorruptedStream(
            "LZ decoded size mismatch".into(),
        ));
    }
    if rem > 0 {
        out.extend_from_slice(&literals[lit_idx..]);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_trial_uses_existing_framing_and_requires_a_strict_win() {
        for n in [32, 127, 128, 16383, 16384] {
            let input: Vec<_> = (0..n).map(|i| (i % 17) as u8).collect();
            let packed = smaller_literal_block(&input, usize::MAX).unwrap();
            let mut pos = 0;
            assert_eq!(solid_decompress(&packed, &mut pos).unwrap(), input);
            assert_eq!(pos, packed.len());
            assert!(smaller_literal_block(&input, packed.len()).is_none());
            assert_eq!(
                smaller_literal_block(&input, packed.len() + 1).unwrap(),
                packed
            );
        }
    }
}
