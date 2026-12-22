//! Time-domain lossless cluster coder (QAA format v2, `CLUSTER_FLAG_TD`).
//!
//! Every cluster is self-contained, so seeking and parallel decoding keep working:
//!
//! 1. **Float32 integerisation** (only for `SamplePrecision::Float32`): samples are mapped
//!    onto one integer grid derived from the largest exponent in the cluster. Mantissa bits
//!    that fall below the grid are stored raw (there are none for floats that came from
//!    integer PCM), and specials (`NaN`, `Inf`, denormals, `-0.0`, values below the grid)
//!    are escaped bit-exactly.
//! 2. **Wasted bits and stereo**: a common wasted-bit shift, then per-cluster stereo
//!    decorrelation chosen from `L/R`, `M/S`, `L/S` and `R/S`.
//! 3. **Prediction**: per channel, another wasted-bit shift and forward-adaptive LPC
//!    (order <= 32, Rice-coded quantised coefficients) on an adaptive binary block
//!    partition (1024..16384 samples). Prediction history crosses block boundaries.
//! 4. **Residual coding**: a running mean of the residual magnitude selects one of 18
//!    contexts and an adaptive raw-bit shift. The shifted magnitude becomes one of 72
//!    tokens coded with static per-cluster rANS tables (log-domain quantised), the low
//!    bits go to a separate forward bitstream. The context of sample `i` only depends on
//!    samples up to `i - 2`, and each channel owns two interleaved rANS states (even and
//!    odd samples), so the decoder works on several independent dependency chains.
//!
//! Payload layout:
//!
//! ```text
//! u8      flags: bits 0-1 stereo mode, bit 2 float layer
//! u8      common wasted-bit shift
//! [float] u8 max exponent, u8 float flags, varint length, float side bits
//! varint  side-info length, side info (channel kinds, rANS tables, LPC blocks)
//! varint  rANS length, rANS words (u16 LE)
//! ...     raw residual bits (rest of the payload)
//! ```

use std::sync::OnceLock;

use crate::format::{read_varint, write_varint, QuaAudioError, SamplePrecision};
use crate::parallel::par_collect;
use crate::CompressionLevel;

/// Cluster flag marking a time-domain (format v2) lossless cluster payload.
pub(crate) const CLUSTER_FLAG_TD: u32 = 0x04;

const PB: u32 = 12;
const PM: u32 = 1 << PB;
const RANS_L: u32 = 1 << 16;
const NCTX: usize = 18;
const NTOK: usize = 72;
const ACC_R: u32 = 5;
const ACC_F: u32 = 4;
const MAX_ORDER: usize = 32;
const QMAX: u32 = 4 * PB;
const CHUNK: usize = 2048;
const MAX_QSHIFT: u32 = 20;
const MAX_ABS_COEF: u32 = 1 << 20;
const MAX_SIZE_CODE: u32 = 6;
const MAX_INIT_CODE: u32 = 33;

const KIND_ZERO: u32 = 0;
const KIND_CONST: u32 = 1;
const KIND_LPC: u32 = 2;

const STEREO_LR: u8 = 0;
const STEREO_MS: u8 = 1;
const STEREO_LS: u8 = 2;
const STEREO_RS: u8 = 3;

const HDR_FLOAT: u8 = 0x04;
const FLOAT_SPECIAL: u8 = 0x01;
const FLOAT_FRAC: u8 = 0x02;

fn corrupt(msg: &str) -> QuaAudioError {
    QuaAudioError::CorruptedStream(format!("time-domain cluster: {msg}"))
}

#[inline(always)]
fn zz(e: i32) -> u32 {
    ((e << 1) ^ (e >> 31)) as u32
}

#[inline(always)]
fn unzz(u: u32) -> i32 {
    ((u >> 1) as i32) ^ -((u & 1) as i32)
}

// ---------------------------------------------------------------------------------------------
// Bit I/O (LSB-first)
// ---------------------------------------------------------------------------------------------

struct BitW {
    buf: Vec<u8>,
    acc: u64,
    n: u32,
}

impl BitW {
    fn with_capacity(bytes: usize) -> Self {
        Self {
            buf: Vec::with_capacity(bytes),
            acc: 0,
            n: 0,
        }
    }

    #[inline(always)]
    fn put(&mut self, v: u32, bits: u32) {
        debug_assert!(bits <= 32);
        debug_assert!(bits == 32 || (v >> bits) == 0);
        self.acc |= (v as u64) << self.n;
        self.n += bits;
        if self.n >= 32 {
            self.buf.extend_from_slice(&(self.acc as u32).to_le_bytes());
            self.acc >>= 32;
            self.n -= 32;
        }
    }

    /// `q` zero bits followed by a one bit.
    fn put_unary(&mut self, mut q: u32) {
        while q >= 31 {
            self.put(0, 31);
            q -= 31;
        }
        self.put(1 << q, q + 1);
    }

    fn put_rice(&mut self, u: u32, k: u32) {
        self.put_unary(u >> k);
        if k > 0 {
            self.put(u & ((1u32 << k) - 1), k);
        }
    }

    /// Exp-Golomb code of order `k`.
    fn put_eg(&mut self, v: u32, k: u32) {
        let x = v as u64 + (1u64 << k);
        let nb = 64 - x.leading_zeros();
        self.put_unary(nb - 1 - k);
        let low = nb - 1;
        let bits = x & ((1u64 << low) - 1);
        if low > 32 {
            self.put(bits as u32, 32);
            self.put((bits >> 32) as u32, low - 32);
        } else if low > 0 {
            self.put(bits as u32, low);
        }
    }

    fn bit_len(&self) -> usize {
        self.buf.len() * 8 + self.n as usize
    }

    fn finish(mut self) -> Vec<u8> {
        while self.n > 0 {
            self.buf.push(self.acc as u8);
            self.acc >>= 8;
            self.n = self.n.saturating_sub(8);
        }
        self.buf
    }
}

struct BitR<'a> {
    d: &'a [u8],
    pos: usize,
    acc: u64,
    n: u32,
}

impl<'a> BitR<'a> {
    fn new(d: &'a [u8]) -> Self {
        Self {
            d,
            pos: 0,
            acc: 0,
            n: 0,
        }
    }

    #[cold]
    fn tail_u64(&self) -> u64 {
        let mut w = 0u64;
        for i in 0..8 {
            if let Some(&b) = self.d.get(self.pos + i) {
                w |= (b as u64) << (8 * i);
            }
        }
        w
    }

    /// Branch-free refill to at least 56 valid bits ("variant 4" bit reader: bits above
    /// `n` are always the true upcoming stream bits, so re-loading them is harmless).
    #[inline(always)]
    fn refill(&mut self) {
        let w = match self.d.get(self.pos..self.pos + 8) {
            Some(b) => u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
            None => self.tail_u64(),
        };
        self.acc |= w << self.n;
        self.pos += ((63 - self.n) >> 3) as usize;
        self.n |= 56;
    }

    #[inline(always)]
    fn get(&mut self, bits: u32) -> u32 {
        debug_assert!(bits <= 32);
        self.refill();
        let v = (self.acc & ((1u64 << bits) - 1)) as u32;
        self.acc >>= bits;
        self.n -= bits;
        v
    }

    fn get_unary(&mut self, cap: u32) -> Result<u32, QuaAudioError> {
        let mut q = 0u32;
        while self.get(1) == 0 {
            q += 1;
            if q > cap {
                return Err(corrupt("unary code too long"));
            }
        }
        Ok(q)
    }

    fn get_rice(&mut self, k: u32) -> Result<u32, QuaAudioError> {
        let q = self.get_unary(40)? as u64;
        let lo = if k > 0 { self.get(k) as u64 } else { 0 };
        let v = (q << k) | lo;
        u32::try_from(v).map_err(|_| corrupt("rice value overflow"))
    }

    fn get_eg(&mut self, k: u32) -> Result<u32, QuaAudioError> {
        let q = self.get_unary(32)?;
        let nb = q + 1 + k;
        if nb > 33 {
            return Err(corrupt("exp-golomb value overflow"));
        }
        let low = nb - 1;
        let bits = if low > 32 {
            let a = self.get(32) as u64;
            a | ((self.get(low - 32) as u64) << 32)
        } else {
            self.get(low) as u64
        };
        let x = (1u64 << low) | bits;
        u32::try_from(x - (1u64 << k)).map_err(|_| corrupt("exp-golomb value overflow"))
    }

    fn consumed_bits(&self) -> usize {
        self.pos * 8 - self.n as usize
    }

    fn check(&self) -> Result<(), QuaAudioError> {
        if self.consumed_bits() > self.d.len() * 8 {
            Err(corrupt("truncated bitstream"))
        } else {
            Ok(())
        }
    }
}

struct WordR<'a> {
    d: &'a [u8],
    pos: usize,
}

impl WordR<'_> {
    #[inline(always)]
    fn peek(&self) -> u32 {
        match self.d.get(self.pos..self.pos + 2) {
            Some(b) => u16::from_le_bytes([b[0], b[1]]) as u32,
            None => 0,
        }
    }

    #[inline(always)]
    fn next(&mut self) -> u32 {
        let v = self.peek();
        self.pos += 2;
        v
    }
}

// ---------------------------------------------------------------------------------------------
// Context model, tokens and probability tables
// ---------------------------------------------------------------------------------------------

/// `acc_index(acc)` -> base context (low byte) and raw-bit shift (high byte).
const fn build_base_lut() -> [u16; 256] {
    let mut t = [0u16; 256];
    let mut idx = 0usize;
    while idx < 256 {
        let lgq = idx as i32 - 4 * (ACC_R + ACC_F) as i32;
        let k = (lgq >> 2) - 1;
        let (ctx, sh) = if k <= 0 {
            (if lgq < -20 { 0 } else { (lgq + 20) >> 1 }, 0)
        } else {
            (14 + (lgq & 3), if k > 31 { 31 } else { k })
        };
        t[idx] = (ctx as u16) | ((sh as u16) << 8);
        idx += 1;
    }
    t
}

static BASE_LUT: [u16; 256] = build_base_lut();

/// Context merges available to the encoder (`map id -> base context -> table`).
const CTX_MAPS: [[u8; NCTX]; 4] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17],
    [0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8],
    [0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 4, 4, 4, 4],
    [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1],
];
const CTX_MAP_SIZES: [usize; 4] = [18, 9, 5, 2];

#[inline(always)]
fn acc_index(acc: u64) -> usize {
    let a = acc.max(4);
    let n = 63 - a.leading_zeros();
    (((n << 2) | ((a >> (n - 2)) as u32 & 3)) & 255) as usize
}

#[inline(always)]
fn acc_update(acc: u64, u: u32) -> u64 {
    acc - (acc >> ACC_R) + ((u as u64) << ACC_F)
}

const fn build_tok_base() -> [u32; NTOK] {
    let mut t = [0u32; NTOK];
    let mut i = 0usize;
    while i < NTOK {
        t[i] = if i < 16 {
            i as u32
        } else {
            let j = (i - 16) as u32;
            let kb = 4 + j / 2;
            (2 + (j & 1)) << (kb - 1)
        };
        i += 1;
    }
    t
}

const fn build_tok_extra() -> [u32; NTOK] {
    let mut t = [0u32; NTOK];
    let mut i = 16usize;
    while i < NTOK {
        t[i] = 4 + (i as u32 - 16) / 2 - 1;
        i += 1;
    }
    t
}

static TOK_BASE: [u32; NTOK] = build_tok_base();
static TOK_EXTRA: [u32; NTOK] = build_tok_extra();

/// Token of a shifted magnitude and the number of extra raw bits below its leading bits.
#[inline(always)]
fn tokenize(v: u32) -> (usize, u32) {
    if v < 16 {
        (v as usize, 0)
    } else {
        let kb = 31 - v.leading_zeros();
        ((16 + 2 * (kb - 4) + ((v >> (kb - 1)) & 1)) as usize, kb - 1)
    }
}

/// `2^(24 - q/4)` for the fractional quarter steps, exact integers so every platform agrees.
const WFRAC: [u64; 4] = [16_777_216, 14_107_901, 11_863_283, 9_975_792];

type Codes = [u8; NTOK];
type Freqs = [u32; NTOK];

/// Quantise symbol counts to `1 + round(-4 log2 p)` codes (0 = symbol absent).
fn codes_from_counts(cnt: &[u32; NTOK]) -> Codes {
    let total: u64 = cnt.iter().map(|&c| c as u64).sum();
    let mut codes = [0u8; NTOK];
    if total == 0 {
        return codes;
    }
    for t in 0..NTOK {
        if cnt[t] > 0 {
            let p = cnt[t] as f64 / total as f64;
            let q = (-4.0 * p.log2()).round().clamp(0.0, QMAX as f64) as u8;
            codes[t] = q + 1;
        }
    }
    codes
}

/// Deterministic integer normalisation of codes to frequencies summing to `PM`.
fn freqs_from_codes(codes: &Codes) -> Option<Freqs> {
    let mut w = [0u64; NTOK];
    let mut total = 0u64;
    let mut best = usize::MAX;
    for t in 0..NTOK {
        let c = codes[t] as u32;
        if c > 0 {
            let q = c - 1;
            w[t] = WFRAC[(q & 3) as usize] >> (q >> 2);
            total += w[t];
            if best == usize::MAX || w[t] > w[best] {
                best = t;
            }
        }
    }
    if total == 0 {
        return None;
    }
    let mut f = [0u32; NTOK];
    let mut sum = 0i64;
    for t in 0..NTOK {
        if w[t] > 0 {
            f[t] = (((w[t] * PM as u64) / total) as u32).max(1);
            sum += f[t] as i64;
        }
    }
    let mut diff = PM as i64 - sum;
    if diff > 0 {
        f[best] += diff as u32;
    }
    while diff < 0 {
        let mut t = 0usize;
        for i in 1..NTOK {
            if f[i] > f[t] {
                t = i;
            }
        }
        let take = (-diff).min(f[t] as i64 - 1);
        if take <= 0 {
            return None;
        }
        f[t] -= take as u32;
        diff += take;
    }
    Some(f)
}

fn write_codes(w: &mut BitW, codes: &Codes) {
    let lo = codes.iter().position(|&c| c != 0).unwrap_or(0);
    let hi = NTOK - 1 - codes.iter().rev().position(|&c| c != 0).unwrap_or(NTOK - 1);
    w.put(lo as u32, 7);
    w.put((hi - lo) as u32, 7);
    let mut prev = codes[lo] as i32;
    w.put(prev as u32, 6);
    for &c in &codes[lo + 1..=hi] {
        let c = c as i32;
        w.put_eg(zz(c - prev), 2);
        prev = c;
    }
}

fn read_codes(r: &mut BitR) -> Result<Codes, QuaAudioError> {
    let lo = r.get(7) as usize;
    let span = r.get(7) as usize;
    if lo + span >= NTOK {
        return Err(corrupt("token range out of bounds"));
    }
    let mut codes = [0u8; NTOK];
    let mut prev = r.get(6) as i32;
    if prev > QMAX as i32 + 1 {
        return Err(corrupt("invalid probability code"));
    }
    codes[lo] = prev as u8;
    for slot in codes[lo + 1..=lo + span].iter_mut() {
        let c = prev + unzz(r.get_eg(2)?);
        if !(0..=QMAX as i32 + 1).contains(&c) {
            return Err(corrupt("invalid probability code"));
        }
        *slot = c as u8;
        prev = c;
    }
    Ok(codes)
}

struct DecTables {
    /// `table * PM + slot -> token`
    sym: Vec<u8>,
    /// `table * NTOK + token -> freq | cum << 16`
    fc: Vec<u32>,
    /// `acc_index -> table | shift << 8`
    lut: [u16; 256],
}

impl DecTables {
    fn build(map: usize, tables: &[Option<Freqs>]) -> Self {
        let ntab = CTX_MAP_SIZES[map];
        let mut sym = vec![0u8; ntab * PM as usize];
        // Unused tables decode as an identity symbol so corrupt streams cannot index out of range.
        let mut fc = vec![PM; ntab * NTOK];
        for (j, tab) in tables.iter().enumerate() {
            if let Some(f) = tab {
                let mut cum = 0u32;
                for t in 0..NTOK {
                    let fr = f[t];
                    fc[j * NTOK + t] = fr | (cum << 16);
                    let base = j * PM as usize;
                    sym[base + cum as usize..base + (cum + fr) as usize].fill(t as u8);
                    cum += fr;
                }
            }
        }
        let mut lut = [0u16; 256];
        for (idx, e) in lut.iter_mut().enumerate() {
            let b = BASE_LUT[idx];
            let tab = CTX_MAPS[map][(b & 0xff) as usize] as u16;
            *e = tab | (b & 0xff00);
        }
        Self { sym, fc, lut }
    }
}

/// Decode one token with rANS state `x` using the context entry `e` (`table | shift << 8`).
/// Renormalisation is branch-free.
#[inline(always)]
fn dec_tok(x: &mut u32, e: u16, tabs: &DecTables, words: &mut WordR) -> usize {
    let tab = (e & 0xff) as usize;
    let slot = *x & (PM - 1);
    // SAFETY: `tab < ntab` because the LUT only references tables of the active map, and
    // `slot < PM`, so the index is inside `sym` (length `ntab * PM`). Tokens stored in `sym`
    // are `< NTOK`, keeping the `fc` lookup in range.
    let (t, fc) = unsafe {
        let t = *tabs.sym.get_unchecked((tab << PB) | slot as usize) as usize;
        (t, *tabs.fc.get_unchecked(tab * NTOK + t))
    };
    let xn = (fc & 0xffff) * (*x >> PB) + slot - (fc >> 16);
    let w = words.peek();
    let need = xn < RANS_L;
    *x = if need { (xn << 16) | w } else { xn };
    words.pos += (need as usize) << 1;
    t
}

/// Leading part of the magnitude implied by a token (`u` with its raw bits cleared) and the
/// full magnitude after reading the raw bits.
#[inline(always)]
fn finish_u(t: usize, e: u16, raw: &mut BitR) -> (u32, u32) {
    let s = (e >> 8) as u32;
    // SAFETY: `t < NTOK` (see `dec_tok`).
    let (base, extra) = unsafe { (*TOK_BASE.get_unchecked(t), *TOK_EXTRA.get_unchecked(t)) };
    let hi = base << s;
    (hi, hi | raw.get((s + extra).min(32)))
}

// ---------------------------------------------------------------------------------------------
// rANS encoder (interleaved states, 16-bit renormalisation)
// ---------------------------------------------------------------------------------------------

/// `syms[i * k + c]` = `table | token << 8` for sample `i` of coded channel `c`. Each channel
/// owns two states (even and odd samples): state `2 * c + (i & 1)`.
fn rans_encode(syms: &[u16], k: usize, freq: &[u32], cum: &[u32]) -> Vec<u8> {
    let mut x = vec![RANS_L; 2 * k];
    let mut words: Vec<u16> = Vec::with_capacity(syms.len() / 2 + 4 * k);
    let n = syms.len() / k;
    for i in (0..n).rev() {
        let par = i & 1;
        for c in (0..k).rev() {
            let s = syms[i * k + c];
            let idx = (s & 0xff) as usize * NTOK + (s >> 8) as usize;
            let f = freq[idx];
            if f < PM {
                let xs = &mut x[2 * c + par];
                if (*xs as u64) >= ((f as u64) << (32 - PB)) {
                    words.push(*xs as u16);
                    *xs >>= 16;
                }
                *xs = ((*xs / f) << PB) + (*xs % f) + cum[idx];
            }
        }
    }
    for &xs in x.iter().rev() {
        words.push(xs as u16);
        words.push((xs >> 16) as u16);
    }
    let mut out = Vec::with_capacity(words.len() * 2);
    for &w in words.iter().rev() {
        out.extend_from_slice(&w.to_le_bytes());
    }
    out
}

// ---------------------------------------------------------------------------------------------
// LPC analysis (encoder)
// ---------------------------------------------------------------------------------------------

#[derive(Clone)]
struct Blk {
    size_code: u32,
    order: u32,
    qshift: u32,
    rice_k: u32,
    /// Every prediction sum of this block fits in `i32` (set once the residual is computed),
    /// which lets the decoder accumulate in 32 bits.
    narrow: bool,
    coefs: [i32; MAX_ORDER],
}

impl Blk {
    fn fixed(size_code: u32, coefs: &[i32]) -> Self {
        let mut c = [0i32; MAX_ORDER];
        c[..coefs.len()].copy_from_slice(coefs);
        let mut b = Self {
            size_code,
            order: coefs.len() as u32,
            qshift: 0,
            rice_k: 0,
            narrow: false,
            coefs: c,
        };
        b.rice_k = best_rice_k(&b.coefs[..coefs.len()]).0;
        b
    }

    fn side_bits(&self) -> u32 {
        let mut bits = 3 + 6 + 1;
        if self.order > 0 {
            bits += 5 + 5 + 1;
            bits += rice_bits(&self.coefs[..self.order as usize], self.rice_k);
        }
        bits
    }
}

fn rice_bits(c: &[i32], k: u32) -> u32 {
    c.iter().map(|&v| (zz(v) >> k) + 1 + k).sum()
}

fn best_rice_k(c: &[i32]) -> (u32, u32) {
    let mut best = (20u32, u32::MAX);
    let max = c.iter().map(|&v| zz(v)).max().unwrap_or(0);
    for k in 0..=20 {
        if (max >> k) > 32 {
            continue;
        }
        let b = rice_bits(c, k);
        if b < best.1 {
            best = (k, b);
        }
    }
    best
}

#[derive(Clone, Copy)]
struct Cfg {
    leaf: usize,
    top: usize,
    high: bool,
    /// Candidates (by estimated cost) whose real residual is evaluated per block.
    tries: usize,
}

impl Cfg {
    fn new(sample_rate: u32, level: CompressionLevel) -> Self {
        let leaf = if sample_rate <= 32_000 { 1024 } else { 2048 };
        let top = if sample_rate > 64_000 { 16_384 } else { 8192 };
        match level {
            CompressionLevel::Standard => Self {
                leaf,
                top,
                high: false,
                tries: 1,
            },
            CompressionLevel::High => Self {
                leaf: 1024,
                top: 16_384,
                high: true,
                tries: 6,
            },
        }
    }
}

fn tukey(len: usize) -> Vec<f64> {
    let np = len / 4;
    (0..len)
        .map(|i| {
            if np > 0 && i < np {
                0.5 - 0.5 * (std::f64::consts::PI * i as f64 / np as f64).cos()
            } else if np > 0 && i >= len - np {
                0.5 - 0.5 * (std::f64::consts::PI * (len - 1 - i) as f64 / np as f64).cos()
            } else {
                1.0
            }
        })
        .collect()
}

fn window_for(len: usize) -> std::borrow::Cow<'static, [f64]> {
    static WINDOWS: [OnceLock<Vec<f64>>; 7] = [
        OnceLock::new(),
        OnceLock::new(),
        OnceLock::new(),
        OnceLock::new(),
        OnceLock::new(),
        OnceLock::new(),
        OnceLock::new(),
    ];
    if len.is_power_of_two() && (1024..=65_536).contains(&len) {
        let slot = len.trailing_zeros() as usize - 10;
        std::borrow::Cow::Borrowed(WINDOWS[slot].get_or_init(|| tukey(len)).as_slice())
    } else {
        std::borrow::Cow::Owned(tukey(len))
    }
}

/// Autocorrelation for lags `0..=maxlag` (`maxlag <= 32`), eight lags per pass.
fn autocorr(xw: &[f64], maxlag: usize, r: &mut [f64; MAX_ORDER + 1]) {
    let n = xw.len();
    r.fill(0.0);
    let mut lag0 = 0usize;
    while lag0 <= maxlag {
        let mut s = [0.0f64; 8];
        let top = (lag0 + 7).min(maxlag);
        let start = top.min(n);
        for i in start..n {
            let xi = xw[i];
            for (j, acc) in s.iter_mut().enumerate() {
                let lag = lag0 + j;
                if lag <= top {
                    *acc += xi * xw[i - lag];
                }
            }
        }
        // Head samples that are too close to the start for the highest lag of this group.
        for i in lag0..start {
            for (j, sj) in s[..=(top - lag0)].iter_mut().enumerate() {
                let lag = lag0 + j;
                if i >= lag {
                    *sj += xw[i] * xw[i - lag];
                }
            }
        }
        r[lag0..=top].copy_from_slice(&s[..=(top - lag0)]);
        lag0 += 8;
    }
}

/// Levinson-Durbin: `coefs[p][0..p]` predict `x[t] ~ sum coefs[p][j] * x[t-1-j]`, `err[p]`
/// is the remaining error energy. Returns the highest valid order.
fn levinson(
    r: &[f64; MAX_ORDER + 1],
    maxo: usize,
    coefs: &mut [[f64; MAX_ORDER]; MAX_ORDER + 1],
    err: &mut [f64; MAX_ORDER + 1],
) -> usize {
    let mut a = [0.0f64; MAX_ORDER + 1];
    let mut e = r[0] * (1.0 + 1e-10) + 1e-10;
    err[0] = e;
    for m in 1..=maxo {
        let mut acc = r[m];
        for j in 1..m {
            acc -= a[j] * r[m - j];
        }
        let k = acc / e;
        if !k.is_finite() || k.abs() >= 1.0 {
            return m - 1;
        }
        let prev = a;
        a[m] = k;
        for j in 1..m {
            a[j] = prev[j] - k * prev[m - j];
        }
        e *= 1.0 - k * k;
        err[m] = e;
        coefs[m][..m].copy_from_slice(&a[1..=m]);
    }
    maxo
}

/// FLAC-style quantisation with error feedback. Returns the coefficient shift.
fn quantize(c: &[f64], prec: u32, out: &mut [i32]) -> u32 {
    let cmax = c.iter().fold(0.0f64, |m, &v| m.max(v.abs()));
    if cmax <= 0.0 || !cmax.is_finite() {
        out.fill(0);
        return 0;
    }
    let lim = (1i64 << (prec - 1)) - 1;
    let log2c = cmax.log2().floor() as i32 + 1;
    let shift = (prec as i32 - 1 - log2c).clamp(0, MAX_QSHIFT as i32);
    let scale = (1i64 << shift) as f64;
    let mut errf = 0.0f64;
    for (o, &v) in out.iter_mut().zip(c) {
        errf += v * scale;
        let q = (errf.round() as i64).clamp(-lim - 1, lim);
        *o = q as i32;
        errf -= q as f64;
    }
    shift as u32
}

#[inline(always)]
fn warm_pred(x: &[i32], t: usize) -> i64 {
    match t {
        0 => 0,
        1 => x[0] as i64,
        _ => 2 * x[t - 1] as i64 - x[t - 2] as i64,
    }
}

/// Residual of `x[start..start+out.len()]` with the given predictor. Returns `None` when a
/// residual does not fit in `i32` (only possible for 32-bit sources), otherwise whether every
/// prediction sum fits in `i32` (the block's `narrow` flag).
fn residual(x: &[i32], start: usize, coefs: &[i32], shift: u32, out: &mut [i32]) -> Option<bool> {
    let p = coefs.len();
    let mut rev = [0i32; MAX_ORDER];
    for j in 0..p {
        rev[p - 1 - j] = coefs[j];
    }
    let rev = &rev[..p];
    let mut ok = true;
    let (mut lo, mut hi) = (0i64, 0i64);
    for (i, o) in out.iter_mut().enumerate() {
        let t = start + i;
        let pred = if p == 0 {
            0
        } else if t < p {
            warm_pred(x, t)
        } else {
            let w = &x[t - p..t];
            let mut acc = 0i64;
            for k in 0..p {
                acc += rev[k] as i64 * w[k] as i64;
            }
            lo = lo.min(acc);
            hi = hi.max(acc);
            acc >> shift
        };
        let e = x[t] as i64 - pred;
        ok &= e >= i32::MIN as i64 && e <= i32::MAX as i64;
        *o = e as i32;
    }
    ok.then_some(lo >= i32::MIN as i64 && hi <= i32::MAX as i64)
}

/// Approximate coding cost in bits (log2 of the magnitude with 3 fractional bits).
fn log_cost(res: &[i32]) -> f64 {
    let mut s = 0u64;
    for &e in res {
        let v = zz(e) as u64 + 1;
        let n = 63 - v.leading_zeros() as u64;
        let frac = (v << (63 - n)) >> 60 & 7;
        s += n * 8 + frac;
    }
    s as f64 / 8.0 + 1.3 * res.len() as f64
}

struct NodeBest {
    cost: f64,
    blk: Blk,
    res: Vec<i32>,
}

fn eval_node(x: &[i32], start: usize, len: usize, size_code: u32, cfg: &Cfg) -> NodeBest {
    let mut best = NodeBest {
        cost: f64::INFINITY,
        blk: Blk::fixed(size_code, &[]),
        res: vec![0i32; len],
    };
    let mut cur = vec![0i32; len];
    let consider = |mut blk: Blk, cur: &mut Vec<i32>, best: &mut NodeBest| {
        let order = blk.order as usize;
        let Some(narrow) = residual(x, start, &blk.coefs[..order], blk.qshift, cur) else {
            return;
        };
        blk.narrow = narrow;
        let cost = log_cost(cur) + blk.side_bits() as f64;
        if cost < best.cost {
            best.cost = cost;
            best.blk = blk;
            std::mem::swap(&mut best.res, cur);
        }
    };
    consider(Blk::fixed(size_code, &[]), &mut cur, &mut best);
    consider(Blk::fixed(size_code, &[1]), &mut cur, &mut best);
    consider(Blk::fixed(size_code, &[2, -1]), &mut cur, &mut best);
    if len < 16 {
        return best;
    }

    let maxo = MAX_ORDER.min(len / 8).max(1);
    let win = window_for(len);
    let xw: Vec<f64> = x[start..start + len]
        .iter()
        .zip(win.iter())
        .map(|(&v, &w)| v as f64 * w)
        .collect();
    let mut r = [0.0f64; MAX_ORDER + 1];
    autocorr(&xw, maxo, &mut r);
    if r[0] <= 0.0 || !r[0].is_finite() {
        return best;
    }
    let mut coefs = [[0.0f64; MAX_ORDER]; MAX_ORDER + 1];
    let mut err = [0.0f64; MAX_ORDER + 1];
    let maxo = levinson(&r, maxo, &mut coefs, &mut err);
    if maxo == 0 {
        return best;
    }

    // Score every (order, precision) by the windowed residual energy of the *quantised*
    // predictor (exact quadratic form over the autocorrelation, O(p^2)) plus its side bits,
    // then compute real residuals only for the best few.
    let precs: &[u32] = if cfg.high {
        &[12, 13, 14, 15]
    } else {
        &[12, 14, 15]
    };
    let floor = len as f64 / 12.0;
    let mut q = [0i32; MAX_ORDER];
    let mut scored: Vec<(f64, Blk)> = Vec::with_capacity(maxo * precs.len());
    for p in 1..=maxo {
        for &prec in precs {
            let shift = quantize(&coefs[p][..p], prec, &mut q[..p]);
            let e = quant_energy(&r, &q[..p], shift).max(0.0) + floor;
            let mut blk = Blk {
                size_code,
                order: p as u32,
                qshift: shift,
                rice_k: 0,
                narrow: false,
                coefs: [0; MAX_ORDER],
            };
            blk.coefs[..p].copy_from_slice(&q[..p]);
            blk.rice_k = best_rice_k(&blk.coefs[..p]).0;
            let est = 0.5 * len as f64 * e.log2() + blk.side_bits() as f64;
            scored.push((est, blk));
        }
    }
    scored.sort_by(|a, b| a.0.total_cmp(&b.0));
    let tries = if cfg.high { 6 } else { cfg.tries };
    for (_, blk) in scored.into_iter().take(tries) {
        consider(blk, &mut cur, &mut best);
    }
    best
}

/// Windowed residual energy of a quantised predictor:
/// `R0 - 2 sum c_j R(j+1) + sum_j sum_k c_j c_k R(|j-k|)`.
fn quant_energy(r: &[f64; MAX_ORDER + 1], q: &[i32], shift: u32) -> f64 {
    let p = q.len();
    let sc = 1.0 / (1u64 << shift) as f64;
    let mut c = [0.0f64; MAX_ORDER];
    for (cv, &qv) in c.iter_mut().zip(q) {
        *cv = qv as f64 * sc;
    }
    let mut e = r[0];
    for j in 0..p {
        e -= 2.0 * c[j] * r[j + 1];
    }
    for j in 0..p {
        let mut acc = c[j] * r[0];
        for k in 0..j {
            acc += 2.0 * c[k] * r[j - k];
        }
        e += c[j] * acc;
    }
    e
}

/// Adaptive binary block partition: bottom-up merge of `cfg.leaf .. cfg.top` nodes.
fn analyze_channel(x: &[i32], cfg: &Cfg) -> (Vec<Blk>, Vec<i32>) {
    let n = x.len();
    let mut sizes = Vec::new();
    let mut s = cfg.leaf;
    while s <= cfg.top {
        sizes.push(s);
        if s >= n {
            break;
        }
        s *= 2;
    }
    let mut levels: Vec<Vec<NodeBest>> = Vec::with_capacity(sizes.len());
    let mut best_cost: Vec<Vec<f64>> = Vec::with_capacity(sizes.len());
    let mut split: Vec<Vec<bool>> = Vec::with_capacity(sizes.len());
    for (l, &sz) in sizes.iter().enumerate() {
        let count = n.div_ceil(sz);
        let code = sz.trailing_zeros() - 10;
        let nodes: Vec<NodeBest> = (0..count)
            .map(|k| eval_node(x, k * sz, sz.min(n - k * sz), code, cfg))
            .collect();
        let mut bc = Vec::with_capacity(count);
        let mut sp = Vec::with_capacity(count);
        for (k, node) in nodes.iter().enumerate() {
            if l == 0 {
                bc.push(node.cost);
                sp.push(false);
                continue;
            }
            let prev = &best_cost[l - 1];
            let mut child = prev[2 * k];
            if 2 * k + 1 < prev.len() {
                child += prev[2 * k + 1];
            }
            if child < node.cost {
                bc.push(child);
                sp.push(true);
            } else {
                bc.push(node.cost);
                sp.push(false);
            }
        }
        levels.push(nodes);
        best_cost.push(bc);
        split.push(sp);
    }

    fn collect(
        l: usize,
        k: usize,
        levels: &mut [Vec<NodeBest>],
        split: &[Vec<bool>],
        blocks: &mut Vec<Blk>,
        res: &mut Vec<i32>,
    ) {
        if l > 0 && split[l][k] {
            collect(l - 1, 2 * k, levels, split, blocks, res);
            if 2 * k + 1 < levels[l - 1].len() {
                collect(l - 1, 2 * k + 1, levels, split, blocks, res);
            }
        } else {
            let node = &mut levels[l][k];
            blocks.push(node.blk.clone());
            res.extend_from_slice(&node.res);
        }
    }

    let top = levels.len() - 1;
    let mut blocks = Vec::new();
    let mut res = Vec::with_capacity(n);
    for k in 0..levels[top].len() {
        collect(top, k, &mut levels, &split, &mut blocks, &mut res);
    }
    (blocks, res)
}

/// Cheap bit estimate of a signal (order <= 16 LPC on 4096-sample blocks) for stereo choice.
fn est_signal_bits(x: &[i32]) -> f64 {
    const B: usize = 4096;
    const O: usize = 16;
    let mut total = 0.0;
    let mut r = [0.0f64; MAX_ORDER + 1];
    let mut coefs = [[0.0f64; MAX_ORDER]; MAX_ORDER + 1];
    let mut err = [0.0f64; MAX_ORDER + 1];
    let mut start = 0usize;
    while start < x.len() {
        let len = B.min(x.len() - start);
        let win = window_for(len);
        let w2: f64 = win.iter().map(|w| w * w).sum::<f64>().max(1.0);
        let xw: Vec<f64> = x[start..start + len]
            .iter()
            .zip(win.iter())
            .map(|(&v, &w)| v as f64 * w)
            .collect();
        let maxo = O.min(len / 8);
        autocorr(&xw, maxo, &mut r);
        let mut best = r[0];
        if r[0] > 0.0 && maxo > 0 {
            let mo = levinson(&r, maxo, &mut coefs, &mut err);
            for &e in err.iter().take(mo + 1).skip(1) {
                best = best.min(e);
            }
        }
        total += 0.5 * len as f64 * (best / w2 + 1.0).log2();
        start += len;
    }
    total
}

// ---------------------------------------------------------------------------------------------
// Float32 integerisation
// ---------------------------------------------------------------------------------------------

struct FloatLayer {
    max_ex: u8,
    flags: u8,
    bits: Vec<u8>,
}

/// Replace IEEE-754 bit patterns by integers on a common grid. Returns the side layer.
fn float_integerize(chans: &mut [Vec<i32>]) -> FloatLayer {
    let mut max_ex = 0u32;
    for c in chans.iter() {
        for &b in c {
            let ex = (b as u32 >> 23) & 0xff;
            if ex != 0 && ex != 0xff {
                max_ex = max_ex.max(ex);
            }
        }
    }
    let mut special = false;
    let mut frac = false;
    let mut ints: Vec<Vec<i32>> = Vec::with_capacity(chans.len());
    for c in chans.iter() {
        let mut v = Vec::with_capacity(c.len());
        for &b in c {
            let bits = b as u32;
            let ex = (bits >> 23) & 0xff;
            let shift = max_ex.wrapping_sub(ex);
            if ex == 0 || ex == 0xff || shift >= 24 {
                special |= bits != 0;
                v.push(0);
                continue;
            }
            let mant = (bits & 0x7f_ffff) | 0x80_0000;
            frac |= mant & ((1u32 << shift) - 1) != 0;
            let m = (mant >> shift) as i32;
            v.push(if bits >> 31 != 0 { -m } else { m });
        }
        ints.push(v);
    }
    let mut w = BitW::with_capacity(if frac {
        chans.len() * chans[0].len() * 2
    } else {
        16
    });
    if special || frac {
        let n = chans[0].len();
        for i in 0..n {
            for c in chans.iter() {
                let bits = c[i] as u32;
                let ex = (bits >> 23) & 0xff;
                let shift = max_ex.wrapping_sub(ex);
                if ex == 0 || ex == 0xff || shift >= 24 {
                    if special {
                        if bits != 0 {
                            w.put(1, 1);
                            w.put(bits, 32);
                        } else {
                            w.put(0, 1);
                        }
                    }
                } else if frac && shift > 0 {
                    w.put(bits & ((1u32 << shift) - 1), shift);
                }
            }
        }
    }
    for (c, v) in chans.iter_mut().zip(ints) {
        *c = v;
    }
    FloatLayer {
        max_ex: max_ex as u8,
        flags: (if special { FLOAT_SPECIAL } else { 0 }) | (if frac { FLOAT_FRAC } else { 0 }),
        bits: w.finish(),
    }
}

/// Rebuild IEEE-754 bit patterns in interleaved `pcm` from grid integers and the float layer.
fn float_restore(
    pcm: &mut [i32],
    max_ex: u32,
    flags: u8,
    bytes: &[u8],
) -> Result<(), QuaAudioError> {
    let special = flags & FLOAT_SPECIAL != 0;
    let frac = flags & FLOAT_FRAC != 0;
    let mut r = BitR::new(bytes);
    for v in pcm.iter_mut() {
        let i = *v;
        let bits = if i == 0 {
            if special && r.get(1) == 1 {
                r.get(32)
            } else {
                0
            }
        } else {
            let a = i.unsigned_abs();
            let bl = 32 - a.leading_zeros();
            if bl > 24 {
                return Err(corrupt("float grid value out of range"));
            }
            let shift = 24 - bl;
            if shift >= max_ex {
                return Err(corrupt("float exponent underflow"));
            }
            let low = if frac && shift > 0 { r.get(shift) } else { 0 };
            let mant = (a << shift) | low;
            ((i < 0) as u32) << 31 | (max_ex - shift) << 23 | (mant & 0x7f_ffff)
        };
        *v = bits as i32;
    }
    r.check()
}

// ---------------------------------------------------------------------------------------------
// Cluster encoder
// ---------------------------------------------------------------------------------------------

enum Plan {
    Zero,
    Const(i32),
    Lpc {
        shift: u32,
        init: u32,
        blocks: Vec<Blk>,
        res: Vec<i32>,
    },
}

fn init_code(res: &[i32]) -> u32 {
    let m = res.len().min(64);
    if m == 0 {
        return 0;
    }
    let mean = res[..m].iter().map(|&e| zz(e) as f64).sum::<f64>() / m as f64;
    if mean < 0.5 {
        0
    } else {
        (1.0 + mean.log2().round()).clamp(1.0, MAX_INIT_CODE as f64) as u32
    }
}

fn init_acc(code: u32) -> u64 {
    if code == 0 {
        0
    } else {
        1u64 << (code - 1 + ACC_R + ACC_F)
    }
}

fn plan_channel(x: &[i32], cfg: &Cfg) -> Plan {
    let first = x[0];
    if x.iter().all(|&v| v == first) {
        return if first == 0 {
            Plan::Zero
        } else {
            Plan::Const(first)
        };
    }
    let or = x.iter().fold(0i32, |a, &v| a | v);
    let shift = or.trailing_zeros().min(31);
    let shifted: Vec<i32>;
    let xs: &[i32] = if shift > 0 {
        shifted = x.iter().map(|&v| v >> shift).collect();
        &shifted
    } else {
        x
    };
    let (blocks, res) = analyze_channel(xs, cfg);
    Plan::Lpc {
        shift,
        init: init_code(&res),
        blocks,
        res,
    }
}

struct EntropyOut {
    map: usize,
    tables: Vec<Option<Codes>>,
    rans: Vec<u8>,
    raw: Vec<u8>,
}

// Samples are coded sample-major across channels, so index loops are the clearest form.
#[allow(clippy::needless_range_loop)]
fn entropy_encode(res: &[&[i32]], inits: &[u64], n: usize) -> EntropyOut {
    let k = res.len();
    // The context of sample `i` comes from the running mean after sample `i - 2`, and the
    // mean is updated with the token's leading part only. Both keep the decoder's serial
    // dependency chain short (two samples in flight per channel, raw bits off the chain).
    let mut acc_c: Vec<u64> = inits.to_vec();
    let mut acc_p: Vec<u64> = inits.to_vec();
    let mut counts = vec![[0u32; NTOK]; NCTX];
    let mut syms: Vec<u16> = Vec::with_capacity(n * k);
    let mut raw = BitW::with_capacity(n * k);
    for i in 0..n {
        for c in 0..k {
            let u = zz(res[c][i]);
            let e = BASE_LUT[acc_index(acc_p[c])];
            let bctx = (e & 0xff) as usize;
            let s = (e >> 8) as u32;
            let (t, extra) = tokenize(u >> s);
            counts[bctx][t] += 1;
            syms.push(bctx as u16 | ((t as u16) << 8));
            let nb = s + extra;
            let low = (u as u64 & ((1u64 << nb) - 1)) as u32;
            if nb > 0 {
                raw.put(low, nb);
            }
            acc_p[c] = acc_c[c];
            acc_c[c] = acc_update(acc_c[c], u - low);
        }
    }

    // Pick the context merge with the smallest table + data cost.
    let mut best: Option<(f64, usize, Vec<Option<Codes>>)> = None;
    for (map, merge) in CTX_MAPS.iter().enumerate() {
        let ntab = CTX_MAP_SIZES[map];
        let mut merged = vec![[0u32; NTOK]; ntab];
        for (bctx, cnt) in counts.iter().enumerate() {
            let m = &mut merged[merge[bctx] as usize];
            for t in 0..NTOK {
                m[t] += cnt[t];
            }
        }
        let mut w = BitW::with_capacity(256);
        let mut bits = 0.0f64;
        let mut tables = Vec::with_capacity(ntab);
        for cnt in &merged {
            if cnt.iter().all(|&c| c == 0) {
                w.put(0, 1);
                tables.push(None);
                continue;
            }
            let codes = codes_from_counts(cnt);
            let f = freqs_from_codes(&codes).expect("non-empty table");
            w.put(1, 1);
            write_codes(&mut w, &codes);
            for t in 0..NTOK {
                if cnt[t] > 0 {
                    bits += cnt[t] as f64 * (PB as f64 - (f[t] as f64).log2());
                }
            }
            tables.push(Some(codes));
        }
        let total = bits + w.bit_len() as f64;
        if !matches!(&best, Some(b) if total >= b.0) {
            best = Some((total, map, tables));
        }
    }
    let (_, map, tables) = best.expect("at least one context map");

    // Remap symbols to the chosen tables and encode.
    let ntab = CTX_MAP_SIZES[map];
    let mut freq = vec![PM; ntab * NTOK];
    let mut cum = vec![0u32; ntab * NTOK];
    for (j, codes) in tables.iter().enumerate() {
        if let Some(codes) = codes {
            let f = freqs_from_codes(codes).expect("non-empty table");
            let mut c = 0u32;
            for t in 0..NTOK {
                freq[j * NTOK + t] = f[t];
                cum[j * NTOK + t] = c;
                c += f[t];
            }
        }
    }
    for s in syms.iter_mut() {
        let tab = CTX_MAPS[map][(*s & 0xff) as usize] as u16;
        *s = (*s & 0xff00) | tab;
    }
    let rans = rans_encode(&syms, k, &freq, &cum);
    EntropyOut {
        map,
        tables,
        rans,
        raw: raw.finish(),
    }
}

/// Encode one cluster of interleaved samples into a self-contained payload.
pub(crate) fn encode_cluster(
    interleaved: &[i32],
    ch: usize,
    n: usize,
    precision: SamplePrecision,
    sample_rate: u32,
    level: CompressionLevel,
) -> Vec<u8> {
    debug_assert_eq!(interleaved.len(), ch * n);
    let mut chans: Vec<Vec<i32>> = (0..ch)
        .map(|c| (0..n).map(|i| interleaved[i * ch + c]).collect())
        .collect();

    let float = if precision == SamplePrecision::Float32 {
        Some(float_integerize(&mut chans))
    } else {
        None
    };

    let or_all = chans.iter().flatten().fold(0i32, |a, &v| a | v);
    let pre_shift = if or_all == 0 {
        0
    } else {
        or_all.trailing_zeros().min(31)
    };
    if pre_shift > 0 {
        for c in chans.iter_mut() {
            for v in c.iter_mut() {
                *v >>= pre_shift;
            }
        }
    }

    // Side `S = L - R` and mid `M = R + (S >> 1)` (only when they cannot overflow).
    let ms: Option<(Vec<i32>, Vec<i32>)> = (ch >= 2 && n >= 32)
        .then(|| {
            let max_abs = chans[..2]
                .iter()
                .flatten()
                .map(|&v| v.unsigned_abs())
                .max()
                .unwrap_or(0);
            (max_abs < (1 << 30)).then(|| {
                let side: Vec<i32> = chans[0]
                    .iter()
                    .zip(&chans[1])
                    .map(|(&l, &r)| l - r)
                    .collect();
                let mid: Vec<i32> = chans[1]
                    .iter()
                    .zip(&side)
                    .map(|(&r, &s)| r + (s >> 1))
                    .collect();
                (mid, side)
            })
        })
        .flatten();
    let head = PayloadHead {
        float: float.as_ref(),
        pre_shift,
        n,
    };

    if level == CompressionLevel::High {
        return encode_high(&chans, ms.as_ref(), &head, sample_rate);
    }

    let cfg = Cfg::new(sample_rate, level);
    let stereo = rank_stereo(&chans, ms.as_ref())[0];
    let signals = stereo_signals(&chans, ms.as_ref(), stereo);
    let plans: Vec<Plan> = par_collect(ch, |c| plan_channel(signals[c], &cfg));
    let refs: Vec<&Plan> = plans.iter().collect();
    write_payload(&head, stereo, &refs)
}

/// Stereo modes ordered by estimated cost (best first); only `STEREO_LR` without `ms`.
fn rank_stereo(chans: &[Vec<i32>], ms: Option<&(Vec<i32>, Vec<i32>)>) -> Vec<u8> {
    let Some((mid, side)) = ms else {
        return vec![STEREO_LR];
    };
    let est: Vec<f64> = par_collect(4, |i| match i {
        0 => est_signal_bits(&chans[0]),
        1 => est_signal_bits(&chans[1]),
        2 => est_signal_bits(mid),
        _ => est_signal_bits(side),
    });
    let (el, er, em, es) = (est[0], est[1], est[2], est[3]);
    let mut cands = [
        (el + er, STEREO_LR),
        (em + es, STEREO_MS),
        (el + es, STEREO_LS),
        (er + es, STEREO_RS),
    ];
    // Stable sort keeps the listed order on ties.
    cands.sort_by(|a, b| a.0.total_cmp(&b.0));
    cands.iter().map(|c| c.1).collect()
}

/// Channel signals as coded for a stereo mode (`ms` holds mid and side).
fn stereo_signals<'a>(
    chans: &'a [Vec<i32>],
    ms: Option<&'a (Vec<i32>, Vec<i32>)>,
    stereo: u8,
) -> Vec<&'a [i32]> {
    let mut v: Vec<&[i32]> = chans.iter().map(|c| c.as_slice()).collect();
    if let Some((mid, side)) = ms {
        match stereo {
            STEREO_MS => {
                v[0] = mid;
                v[1] = side;
            }
            STEREO_LS => v[1] = side,
            STEREO_RS => {
                v[0] = &chans[1];
                v[1] = side;
            }
            _ => {}
        }
    }
    v
}

/// `High`: pick the stereo mode by actual coded size under the `Standard` block
/// configuration, then re-plan that mode with the `High` configuration and keep the smaller
/// payload. The `Standard` result is among the candidates, so `High` never loses to it.
fn encode_high(
    chans: &[Vec<i32>],
    ms: Option<&(Vec<i32>, Vec<i32>)>,
    head: &PayloadHead<'_>,
    sample_rate: u32,
) -> Vec<u8> {
    let std_cfg = Cfg::new(sample_rate, CompressionLevel::Standard);
    let high_cfg = Cfg::new(sample_rate, CompressionLevel::High);
    let ch = chans.len();
    // Estimated order first, so ties keep the `Standard` choice.
    let modes = rank_stereo(chans, ms);
    let mut sigs: Vec<&[i32]> = chans.iter().map(|c| c.as_slice()).collect();
    if let Some((mid, side)) = ms {
        sigs.push(mid);
        sigs.push(side);
    }
    let signal_of = |mode: u8, c: usize| -> usize {
        match (mode, c) {
            (STEREO_MS, 0) => ch,
            (STEREO_MS | STEREO_LS | STEREO_RS, 1) => ch + 1,
            (STEREO_RS, 0) => 1,
            _ => c,
        }
    };
    let plans: Vec<Plan> = par_collect(sigs.len(), |i| plan_channel(sigs[i], &std_cfg));
    let outs: Vec<Vec<u8>> = par_collect(modes.len(), |m| {
        let refs: Vec<&Plan> = (0..ch).map(|c| &plans[signal_of(modes[m], c)]).collect();
        write_payload(head, modes[m], &refs)
    });
    let (best_m, best) = outs
        .into_iter()
        .enumerate()
        .min_by_key(|(_, o)| o.len())
        .expect("at least one stereo mode");
    let mode = modes[best_m];
    let high_plans: Vec<Plan> =
        par_collect(ch, |c| plan_channel(sigs[signal_of(mode, c)], &high_cfg));
    let refs: Vec<&Plan> = high_plans.iter().collect();
    let high = write_payload(head, mode, &refs);
    if high.len() < best.len() {
        high
    } else {
        best
    }
}

/// Cluster-level fields shared by every candidate payload.
struct PayloadHead<'a> {
    float: Option<&'a FloatLayer>,
    pre_shift: u32,
    n: usize,
}

/// Serialise side info, rANS stream and raw bits for planned channels.
fn write_payload(head: &PayloadHead<'_>, stereo: u8, plans: &[&Plan]) -> Vec<u8> {
    let n = head.n;
    let mut side = BitW::with_capacity(1024);
    let mut lpc_res: Vec<&[i32]> = Vec::new();
    let mut inits: Vec<u64> = Vec::new();
    for p in plans {
        match p {
            Plan::Zero => side.put(KIND_ZERO, 2),
            Plan::Const(v) => {
                side.put(KIND_CONST, 2);
                let u = zz(*v);
                let nb = 32 - u.leading_zeros();
                side.put(nb, 6);
                if nb > 0 {
                    side.put(u, nb);
                }
            }
            Plan::Lpc {
                shift, init, res, ..
            } => {
                side.put(KIND_LPC, 2);
                side.put(*shift, 5);
                side.put(*init, 6);
                lpc_res.push(res);
                inits.push(init_acc(*init));
            }
        }
    }
    let ent = if lpc_res.is_empty() {
        None
    } else {
        Some(entropy_encode(&lpc_res, &inits, n))
    };
    if let Some(e) = &ent {
        side.put(e.map as u32, 2);
        for t in &e.tables {
            match t {
                Some(codes) => {
                    side.put(1, 1);
                    write_codes(&mut side, codes);
                }
                None => side.put(0, 1),
            }
        }
    }
    for p in plans {
        if let Plan::Lpc { blocks, .. } = p {
            for b in blocks {
                side.put(b.size_code, 3);
                side.put(b.order, 6);
                if b.order > 0 {
                    side.put(b.qshift, 5);
                    side.put(b.rice_k, 5);
                    for &c in &b.coefs[..b.order as usize] {
                        side.put_rice(zz(c), b.rice_k);
                    }
                    side.put(u32::from(b.narrow), 1);
                }
                side.put(0, 1); // reserved: long-term prediction
            }
        }
    }
    let side = side.finish();

    let mut out = Vec::with_capacity(side.len() + n * plans.len() * 2);
    out.push(stereo | if head.float.is_some() { HDR_FLOAT } else { 0 });
    out.push(head.pre_shift as u8);
    if let Some(f) = head.float {
        out.push(f.max_ex);
        out.push(f.flags);
        write_varint(&mut out, f.bits.len() as u64);
        out.extend_from_slice(&f.bits);
    }
    write_varint(&mut out, side.len() as u64);
    out.extend_from_slice(&side);
    match ent {
        Some(e) => {
            write_varint(&mut out, e.rans.len() as u64);
            out.extend_from_slice(&e.rans);
            out.extend_from_slice(&e.raw);
        }
        None => write_varint(&mut out, 0),
    }
    out
}

// ---------------------------------------------------------------------------------------------
// Cluster decoder
// ---------------------------------------------------------------------------------------------

struct DBlk {
    end: usize,
    order: usize,
    qshift: u32,
    /// All prediction sums fit in `i32` (encoder guarantee), so 32-bit accumulation is exact.
    narrow: bool,
    coefs: [i32; MAX_ORDER],
}

enum DChan {
    Zero,
    Const(i32),
    Lpc {
        shift: u32,
        init: u64,
        blocks: Vec<DBlk>,
    },
}

/// Coefficient rows for the four-sample kernels: `cm[j][i]` multiplies `h[i] = out[t - P + i]`
/// when predicting `out[t + j]` (the in-block terms are added separately).
#[inline(always)]
fn kernel_rows<const P: usize>(blk: &DBlk, pad: usize) -> ([[i32; P]; 4], [i32; 3]) {
    let order = blk.order;
    let coef = |k: usize| -> i32 {
        if k >= 1 && k <= order {
            blk.coefs[k - 1]
        } else {
            0
        }
    };
    let mut cm = [[0i32; P]; 4];
    for (j, row) in cm.iter_mut().enumerate() {
        for (i, v) in row.iter_mut().enumerate().take(pad).skip(j) {
            *v = coef(pad + j - i);
        }
    }
    (cm, [coef(1), coef(2), coef(3)])
}

/// Finish four samples from their history sums `o` (64-bit accumulation).
#[inline(always)]
fn solve4_wide(o: [i64; 4], r: &[i32], c: [i32; 3], sh: u32) -> [i32; 4] {
    let (c1, c2, c3) = (c[0] as i64, c[1] as i64, c[2] as i64);
    let s0 = r[0].wrapping_add((o[0] >> sh) as i32);
    let s1 = r[1].wrapping_add(((o[1] + c1 * s0 as i64) >> sh) as i32);
    let s2 = r[2].wrapping_add(((o[2] + c1 * s1 as i64 + c2 * s0 as i64) >> sh) as i32);
    let s3 =
        r[3].wrapping_add(((o[3] + c1 * s2 as i64 + c2 * s1 as i64 + c3 * s0 as i64) >> sh) as i32);
    [s0, s1, s2, s3]
}

/// Finish four samples from their history sums `o` (exact 32-bit accumulation).
#[inline(always)]
fn solve4_narrow(o: [i32; 4], r: &[i32], c: [i32; 3], sh: u32) -> [i32; 4] {
    let [c1, c2, c3] = c;
    let s0 = r[0].wrapping_add(o[0] >> sh);
    let s1 = r[1].wrapping_add(o[1].wrapping_add(c1.wrapping_mul(s0)) >> sh);
    let s2 = r[2].wrapping_add(
        o[2].wrapping_add(c1.wrapping_mul(s1))
            .wrapping_add(c2.wrapping_mul(s0))
            >> sh,
    );
    let s3 = r[3].wrapping_add(
        o[3].wrapping_add(c1.wrapping_mul(s2))
            .wrapping_add(c2.wrapping_mul(s1))
            .wrapping_add(c3.wrapping_mul(s0))
            >> sh,
    );
    [s0, s1, s2, s3]
}

/// Scalar 64-bit prediction for the samples a four-sample kernel leaves over.
#[inline(always)]
fn synth_tail(out: &mut [i32], mut t: usize, s: usize, e: usize, res: &[i32], blk: &DBlk) {
    while t < e {
        let mut a = 0i64;
        for j in 0..blk.order {
            a += blk.coefs[j] as i64 * out[t - 1 - j] as i64;
        }
        out[t] = res[t - s].wrapping_add((a >> blk.qshift) as i32);
        t += 1;
    }
}

/// Reconstruct `out[s..e]` for a block whose padded order is `P` (`P >= order`, multiple of 4,
/// `s >= P`). Four samples per step: the contribution of the known history is a vectorisable
/// dot product, and only the small triangular in-block part stays serial. `narrow` blocks
/// guarantee that every prediction sum fits in `i32`, so wrapping 32-bit arithmetic is exact
/// there and vectorises twice as wide.
#[cfg(not(any(
    target_arch = "aarch64",
    all(target_arch = "wasm32", target_feature = "simd128")
)))]
#[inline(always)]
fn synth_kernel<const P: usize, const NARROW: bool>(
    out: &mut [i32],
    s: usize,
    e: usize,
    res: &[i32],
    blk: &DBlk,
) {
    let (cm, c) = kernel_rows::<P>(blk, P);
    let mut t = s;
    while t + 4 <= e {
        let h: &[i32; P] = out[t - P..t].try_into().unwrap();
        let r = &res[t - s..t - s + 4];
        let v = if NARROW {
            let mut o = [0i32; 4];
            for (oj, row) in o.iter_mut().zip(cm.iter()) {
                let mut a = 0i32;
                for i in 0..P {
                    a = a.wrapping_add(row[i].wrapping_mul(h[i]));
                }
                *oj = a;
            }
            solve4_narrow(o, r, c, blk.qshift)
        } else {
            let mut o = [0i64; 4];
            for (oj, row) in o.iter_mut().zip(cm.iter()) {
                let mut a = 0i64;
                for i in 0..P {
                    a += row[i] as i64 * h[i] as i64;
                }
                *oj = a;
            }
            solve4_wide(o, r, c, blk.qshift)
        };
        out[t..t + 4].copy_from_slice(&v);
        t += 4;
    }
    synth_tail(out, t, s, e, res, blk);
}

/// ARM64 NEON (`aarch64` — Qualcomm Snapdragon Oryon/Kryo & Apple Silicon) LPC synthesis kernel:
/// Uses pairwise `vpaddq_s32` / `vpaddq_s64` 4-row transpose-reduction instead of four cross-lane
/// `addv` horizontal reductions, avoiding 4–6 cycle SIMD->GPR stalls on Qualcomm Kryo/Oryon cores.
#[cfg(target_arch = "aarch64")]
fn synth_kernel_neon(out: &mut [i32], s: usize, e: usize, res: &[i32], blk: &DBlk, pad: usize) {
    use std::arch::aarch64::*;
    let (cm, c) = kernel_rows::<MAX_ORDER>(blk, pad);
    let nv = pad / 4;
    let mut t = s;
    if blk.narrow {
        while t + 4 <= e {
            let r = &res[t - s..t - s + 4];
            let mut o = [0i32; 4];
            unsafe {
                let hp = out.as_ptr().add(t - pad);
                let mut a0 = vdupq_n_s32(0);
                let mut a1 = vdupq_n_s32(0);
                let mut a2 = vdupq_n_s32(0);
                let mut a3 = vdupq_n_s32(0);
                for k in 0..nv {
                    let off = 4 * k;
                    let hv = vld1q_s32(hp.add(off));
                    a0 = vmlaq_s32(a0, hv, vld1q_s32(cm[0].as_ptr().add(off)));
                    a1 = vmlaq_s32(a1, hv, vld1q_s32(cm[1].as_ptr().add(off)));
                    a2 = vmlaq_s32(a2, hv, vld1q_s32(cm[2].as_ptr().add(off)));
                    a3 = vmlaq_s32(a3, hv, vld1q_s32(cm[3].as_ptr().add(off)));
                }
                let sum = vpaddq_s32(vpaddq_s32(a0, a1), vpaddq_s32(a2, a3));
                vst1q_s32(o.as_mut_ptr(), sum);
            }
            let v = solve4_narrow(o, r, c, blk.qshift);
            out[t..t + 4].copy_from_slice(&v);
            t += 4;
        }
    } else {
        while t + 4 <= e {
            let r = &res[t - s..t - s + 4];
            let mut o = [0i64; 4];
            unsafe {
                let hp = out.as_ptr().add(t - pad);
                let mut a0 = vdupq_n_s64(0);
                let mut a1 = vdupq_n_s64(0);
                let mut a2 = vdupq_n_s64(0);
                let mut a3 = vdupq_n_s64(0);
                for k in 0..nv {
                    let off = 4 * k;
                    let hv = vld1q_s32(hp.add(off));
                    let hv_lo = vget_low_s32(hv);
                    let c0 = vld1q_s32(cm[0].as_ptr().add(off));
                    let c1 = vld1q_s32(cm[1].as_ptr().add(off));
                    let c2 = vld1q_s32(cm[2].as_ptr().add(off));
                    let c3 = vld1q_s32(cm[3].as_ptr().add(off));
                    a0 = vmlal_high_s32(vmlal_s32(a0, hv_lo, vget_low_s32(c0)), hv, c0);
                    a1 = vmlal_high_s32(vmlal_s32(a1, hv_lo, vget_low_s32(c1)), hv, c1);
                    a2 = vmlal_high_s32(vmlal_s32(a2, hv_lo, vget_low_s32(c2)), hv, c2);
                    a3 = vmlal_high_s32(vmlal_s32(a3, hv_lo, vget_low_s32(c3)), hv, c3);
                }
                vst1q_s64(o.as_mut_ptr(), vpaddq_s64(a0, a1));
                vst1q_s64(o.as_mut_ptr().add(2), vpaddq_s64(a2, a3));
            }
            let v = solve4_wide(o, r, c, blk.qshift);
            out[t..t + 4].copy_from_slice(&v);
            t += 4;
        }
    }
    synth_tail(out, t, s, e, res, blk);
}

/// x86_64 AVX2 (`vpmulld` / `vpmuldq` + 1-cycle `vpunpck*` transpose-add) LPC synthesis kernel
/// for Intel Core, AMD Ryzen, and Steam Deck Zen 2.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn synth_kernel_avx2(
    out: &mut [i32],
    s: usize,
    e: usize,
    res: &[i32],
    blk: &DBlk,
    pad: usize,
) {
    use std::arch::x86_64::*;
    let (cm, c) = kernel_rows::<MAX_ORDER>(blk, pad);
    let mut t = s;
    if blk.narrow {
        while t + 4 <= e {
            let hp = out.as_ptr().add(t - pad);
            let r = &res[t - s..t - s + 4];
            let mut a0 = _mm256_setzero_si256();
            let mut a1 = _mm256_setzero_si256();
            let mut a2 = _mm256_setzero_si256();
            let mut a3 = _mm256_setzero_si256();
            let mut off = 0usize;
            while off + 8 <= pad {
                let hv = _mm256_loadu_si256(hp.add(off) as *const __m256i);
                a0 = _mm256_add_epi32(
                    a0,
                    _mm256_mullo_epi32(
                        hv,
                        _mm256_loadu_si256(cm[0].as_ptr().add(off) as *const __m256i),
                    ),
                );
                a1 = _mm256_add_epi32(
                    a1,
                    _mm256_mullo_epi32(
                        hv,
                        _mm256_loadu_si256(cm[1].as_ptr().add(off) as *const __m256i),
                    ),
                );
                a2 = _mm256_add_epi32(
                    a2,
                    _mm256_mullo_epi32(
                        hv,
                        _mm256_loadu_si256(cm[2].as_ptr().add(off) as *const __m256i),
                    ),
                );
                a3 = _mm256_add_epi32(
                    a3,
                    _mm256_mullo_epi32(
                        hv,
                        _mm256_loadu_si256(cm[3].as_ptr().add(off) as *const __m256i),
                    ),
                );
                off += 8;
            }
            let mut s0 = _mm_add_epi32(_mm256_castsi256_si128(a0), _mm256_extracti128_si256(a0, 1));
            let mut s1 = _mm_add_epi32(_mm256_castsi256_si128(a1), _mm256_extracti128_si256(a1, 1));
            let mut s2 = _mm_add_epi32(_mm256_castsi256_si128(a2), _mm256_extracti128_si256(a2, 1));
            let mut s3 = _mm_add_epi32(_mm256_castsi256_si128(a3), _mm256_extracti128_si256(a3, 1));
            if off < pad {
                let hv = _mm_loadu_si128(hp.add(off) as *const __m128i);
                s0 = _mm_add_epi32(
                    s0,
                    _mm_mullo_epi32(
                        hv,
                        _mm_loadu_si128(cm[0].as_ptr().add(off) as *const __m128i),
                    ),
                );
                s1 = _mm_add_epi32(
                    s1,
                    _mm_mullo_epi32(
                        hv,
                        _mm_loadu_si128(cm[1].as_ptr().add(off) as *const __m128i),
                    ),
                );
                s2 = _mm_add_epi32(
                    s2,
                    _mm_mullo_epi32(
                        hv,
                        _mm_loadu_si128(cm[2].as_ptr().add(off) as *const __m128i),
                    ),
                );
                s3 = _mm_add_epi32(
                    s3,
                    _mm_mullo_epi32(
                        hv,
                        _mm_loadu_si128(cm[3].as_ptr().add(off) as *const __m128i),
                    ),
                );
            }
            let t01 = _mm_add_epi32(_mm_unpacklo_epi32(s0, s1), _mm_unpackhi_epi32(s0, s1));
            let t23 = _mm_add_epi32(_mm_unpacklo_epi32(s2, s3), _mm_unpackhi_epi32(s2, s3));
            let sum = _mm_add_epi32(_mm_unpacklo_epi64(t01, t23), _mm_unpackhi_epi64(t01, t23));
            let mut o = [0i32; 4];
            _mm_storeu_si128(o.as_mut_ptr() as *mut __m128i, sum);
            let v = solve4_narrow(o, r, c, blk.qshift);
            out[t..t + 4].copy_from_slice(&v);
            t += 4;
        }
    } else {
        while t + 4 <= e {
            let hp = out.as_ptr().add(t - pad);
            let r = &res[t - s..t - s + 4];
            let mut a0 = _mm256_setzero_si256();
            let mut a1 = _mm256_setzero_si256();
            let mut a2 = _mm256_setzero_si256();
            let mut a3 = _mm256_setzero_si256();
            let mut off = 0usize;
            while off + 8 <= pad {
                let hv = _mm256_loadu_si256(hp.add(off) as *const __m256i);
                let hv_odd = _mm256_srli_epi64(hv, 32);
                let c0 = _mm256_loadu_si256(cm[0].as_ptr().add(off) as *const __m256i);
                let c1 = _mm256_loadu_si256(cm[1].as_ptr().add(off) as *const __m256i);
                let c2 = _mm256_loadu_si256(cm[2].as_ptr().add(off) as *const __m256i);
                let c3 = _mm256_loadu_si256(cm[3].as_ptr().add(off) as *const __m256i);
                a0 = _mm256_add_epi64(
                    a0,
                    _mm256_add_epi64(
                        _mm256_mul_epi32(hv, c0),
                        _mm256_mul_epi32(hv_odd, _mm256_srli_epi64(c0, 32)),
                    ),
                );
                a1 = _mm256_add_epi64(
                    a1,
                    _mm256_add_epi64(
                        _mm256_mul_epi32(hv, c1),
                        _mm256_mul_epi32(hv_odd, _mm256_srli_epi64(c1, 32)),
                    ),
                );
                a2 = _mm256_add_epi64(
                    a2,
                    _mm256_add_epi64(
                        _mm256_mul_epi32(hv, c2),
                        _mm256_mul_epi32(hv_odd, _mm256_srli_epi64(c2, 32)),
                    ),
                );
                a3 = _mm256_add_epi64(
                    a3,
                    _mm256_add_epi64(
                        _mm256_mul_epi32(hv, c3),
                        _mm256_mul_epi32(hv_odd, _mm256_srli_epi64(c3, 32)),
                    ),
                );
                off += 8;
            }
            let mut s0 = _mm_add_epi64(_mm256_castsi256_si128(a0), _mm256_extracti128_si256(a0, 1));
            let mut s1 = _mm_add_epi64(_mm256_castsi256_si128(a1), _mm256_extracti128_si256(a1, 1));
            let mut s2 = _mm_add_epi64(_mm256_castsi256_si128(a2), _mm256_extracti128_si256(a2, 1));
            let mut s3 = _mm_add_epi64(_mm256_castsi256_si128(a3), _mm256_extracti128_si256(a3, 1));
            if off < pad {
                let hv = _mm_loadu_si128(hp.add(off) as *const __m128i);
                let hv_odd = _mm_srli_epi64(hv, 32);
                let c0 = _mm_loadu_si128(cm[0].as_ptr().add(off) as *const __m128i);
                let c1 = _mm_loadu_si128(cm[1].as_ptr().add(off) as *const __m128i);
                let c2 = _mm_loadu_si128(cm[2].as_ptr().add(off) as *const __m128i);
                let c3 = _mm_loadu_si128(cm[3].as_ptr().add(off) as *const __m128i);
                s0 = _mm_add_epi64(
                    s0,
                    _mm_add_epi64(
                        _mm_mul_epi32(hv, c0),
                        _mm_mul_epi32(hv_odd, _mm_srli_epi64(c0, 32)),
                    ),
                );
                s1 = _mm_add_epi64(
                    s1,
                    _mm_add_epi64(
                        _mm_mul_epi32(hv, c1),
                        _mm_mul_epi32(hv_odd, _mm_srli_epi64(c1, 32)),
                    ),
                );
                s2 = _mm_add_epi64(
                    s2,
                    _mm_add_epi64(
                        _mm_mul_epi32(hv, c2),
                        _mm_mul_epi32(hv_odd, _mm_srli_epi64(c2, 32)),
                    ),
                );
                s3 = _mm_add_epi64(
                    s3,
                    _mm_add_epi64(
                        _mm_mul_epi32(hv, c3),
                        _mm_mul_epi32(hv_odd, _mm_srli_epi64(c3, 32)),
                    ),
                );
            }
            let r01 = _mm_add_epi64(_mm_unpacklo_epi64(s0, s1), _mm_unpackhi_epi64(s0, s1));
            let r23 = _mm_add_epi64(_mm_unpacklo_epi64(s2, s3), _mm_unpackhi_epi64(s2, s3));
            let mut o = [0i64; 4];
            _mm_storeu_si128(o.as_mut_ptr() as *mut __m128i, r01);
            _mm_storeu_si128(o.as_mut_ptr().add(2) as *mut __m128i, r23);
            let v = solve4_wide(o, r, c, blk.qshift);
            out[t..t + 4].copy_from_slice(&v);
            t += 4;
        }
    }
    synth_tail(out, t, s, e, res, blk);
}

/// x86_64 SSE4.1 (`pmulld` / `pmuldq`) LPC synthesis fallback for older pre-AVX2 Intel/AMD CPUs.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "sse4.1")]
unsafe fn synth_kernel_sse41(
    out: &mut [i32],
    s: usize,
    e: usize,
    res: &[i32],
    blk: &DBlk,
    pad: usize,
) {
    use std::arch::x86_64::*;
    let (cm, c) = kernel_rows::<MAX_ORDER>(blk, pad);
    let nv = pad / 4;
    let mut t = s;
    if blk.narrow {
        while t + 4 <= e {
            let hp = out.as_ptr().add(t - pad);
            let r = &res[t - s..t - s + 4];
            let mut s0 = _mm_setzero_si128();
            let mut s1 = _mm_setzero_si128();
            let mut s2 = _mm_setzero_si128();
            let mut s3 = _mm_setzero_si128();
            for k in 0..nv {
                let off = 4 * k;
                let hv = _mm_loadu_si128(hp.add(off) as *const __m128i);
                s0 = _mm_add_epi32(
                    s0,
                    _mm_mullo_epi32(
                        hv,
                        _mm_loadu_si128(cm[0].as_ptr().add(off) as *const __m128i),
                    ),
                );
                s1 = _mm_add_epi32(
                    s1,
                    _mm_mullo_epi32(
                        hv,
                        _mm_loadu_si128(cm[1].as_ptr().add(off) as *const __m128i),
                    ),
                );
                s2 = _mm_add_epi32(
                    s2,
                    _mm_mullo_epi32(
                        hv,
                        _mm_loadu_si128(cm[2].as_ptr().add(off) as *const __m128i),
                    ),
                );
                s3 = _mm_add_epi32(
                    s3,
                    _mm_mullo_epi32(
                        hv,
                        _mm_loadu_si128(cm[3].as_ptr().add(off) as *const __m128i),
                    ),
                );
            }
            let t01 = _mm_add_epi32(_mm_unpacklo_epi32(s0, s1), _mm_unpackhi_epi32(s0, s1));
            let t23 = _mm_add_epi32(_mm_unpacklo_epi32(s2, s3), _mm_unpackhi_epi32(s2, s3));
            let sum = _mm_add_epi32(_mm_unpacklo_epi64(t01, t23), _mm_unpackhi_epi64(t01, t23));
            let mut o = [0i32; 4];
            _mm_storeu_si128(o.as_mut_ptr() as *mut __m128i, sum);
            let v = solve4_narrow(o, r, c, blk.qshift);
            out[t..t + 4].copy_from_slice(&v);
            t += 4;
        }
    } else {
        while t + 4 <= e {
            let hp = out.as_ptr().add(t - pad);
            let r = &res[t - s..t - s + 4];
            let mut s0 = _mm_setzero_si128();
            let mut s1 = _mm_setzero_si128();
            let mut s2 = _mm_setzero_si128();
            let mut s3 = _mm_setzero_si128();
            for k in 0..nv {
                let off = 4 * k;
                let hv = _mm_loadu_si128(hp.add(off) as *const __m128i);
                let hv_odd = _mm_srli_epi64(hv, 32);
                let c0 = _mm_loadu_si128(cm[0].as_ptr().add(off) as *const __m128i);
                let c1 = _mm_loadu_si128(cm[1].as_ptr().add(off) as *const __m128i);
                let c2 = _mm_loadu_si128(cm[2].as_ptr().add(off) as *const __m128i);
                let c3 = _mm_loadu_si128(cm[3].as_ptr().add(off) as *const __m128i);
                s0 = _mm_add_epi64(
                    s0,
                    _mm_add_epi64(
                        _mm_mul_epi32(hv, c0),
                        _mm_mul_epi32(hv_odd, _mm_srli_epi64(c0, 32)),
                    ),
                );
                s1 = _mm_add_epi64(
                    s1,
                    _mm_add_epi64(
                        _mm_mul_epi32(hv, c1),
                        _mm_mul_epi32(hv_odd, _mm_srli_epi64(c1, 32)),
                    ),
                );
                s2 = _mm_add_epi64(
                    s2,
                    _mm_add_epi64(
                        _mm_mul_epi32(hv, c2),
                        _mm_mul_epi32(hv_odd, _mm_srli_epi64(c2, 32)),
                    ),
                );
                s3 = _mm_add_epi64(
                    s3,
                    _mm_add_epi64(
                        _mm_mul_epi32(hv, c3),
                        _mm_mul_epi32(hv_odd, _mm_srli_epi64(c3, 32)),
                    ),
                );
            }
            let r01 = _mm_add_epi64(_mm_unpacklo_epi64(s0, s1), _mm_unpackhi_epi64(s0, s1));
            let r23 = _mm_add_epi64(_mm_unpacklo_epi64(s2, s3), _mm_unpackhi_epi64(s2, s3));
            let mut o = [0i64; 4];
            _mm_storeu_si128(o.as_mut_ptr() as *mut __m128i, r01);
            _mm_storeu_si128(o.as_mut_ptr().add(2) as *mut __m128i, r23);
            let v = solve4_wide(o, r, c, blk.qshift);
            out[t..t + 4].copy_from_slice(&v);
            t += 4;
        }
    }
    synth_tail(out, t, s, e, res, blk);
}

/// WebAssembly version of `synth_kernel`: LLVM leaves these reductions scalar on wasm32, so
/// the vector form is spelled out, and one runtime-order loop keeps the module small.
#[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
fn synth_kernel_simd128(out: &mut [i32], s: usize, e: usize, res: &[i32], blk: &DBlk, pad: usize) {
    use core::arch::wasm32::*;
    let (cm, c) = kernel_rows::<MAX_ORDER>(blk, pad);
    let nv = pad / 4;
    let mut t = s;
    while t + 4 <= e {
        let h = &out[t - pad..t];
        let r = &res[t - s..t - s + 4];
        let mut a = [i32x4_splat(0); 4];
        let v = if blk.narrow {
            for k in 0..nv {
                // SAFETY: `4 * k + 4 <= pad`, `h.len() == pad` and `pad <= MAX_ORDER`, so every
                // load stays in bounds; `v128_load` has no alignment requirement.
                let hv = unsafe { v128_load(h.as_ptr().add(4 * k) as *const v128) };
                for (aj, row) in a.iter_mut().zip(cm.iter()) {
                    let cv = unsafe { v128_load(row.as_ptr().add(4 * k) as *const v128) };
                    *aj = i32x4_add(*aj, i32x4_mul(hv, cv));
                }
            }
            // Transpose-add: lane j of `sum` is the horizontal sum of `a[j]`.
            let s01 = i32x4_add(
                i32x4_shuffle::<0, 4, 1, 5>(a[0], a[1]),
                i32x4_shuffle::<2, 6, 3, 7>(a[0], a[1]),
            );
            let s23 = i32x4_add(
                i32x4_shuffle::<0, 4, 1, 5>(a[2], a[3]),
                i32x4_shuffle::<2, 6, 3, 7>(a[2], a[3]),
            );
            let sum = i32x4_add(
                i32x4_shuffle::<0, 1, 4, 5>(s01, s23),
                i32x4_shuffle::<2, 3, 6, 7>(s01, s23),
            );
            let o = [
                i32x4_extract_lane::<0>(sum),
                i32x4_extract_lane::<1>(sum),
                i32x4_extract_lane::<2>(sum),
                i32x4_extract_lane::<3>(sum),
            ];
            solve4_narrow(o, r, c, blk.qshift)
        } else {
            for k in 0..nv {
                // SAFETY: as above.
                let hv = unsafe { v128_load(h.as_ptr().add(4 * k) as *const v128) };
                for (aj, row) in a.iter_mut().zip(cm.iter()) {
                    let cv = unsafe { v128_load(row.as_ptr().add(4 * k) as *const v128) };
                    *aj = i64x2_add(
                        *aj,
                        i64x2_add(
                            i64x2_extmul_low_i32x4(hv, cv),
                            i64x2_extmul_high_i32x4(hv, cv),
                        ),
                    );
                }
            }
            let r01 = i64x2_add(
                i64x2_shuffle::<0, 2>(a[0], a[1]),
                i64x2_shuffle::<1, 3>(a[0], a[1]),
            );
            let r23 = i64x2_add(
                i64x2_shuffle::<0, 2>(a[2], a[3]),
                i64x2_shuffle::<1, 3>(a[2], a[3]),
            );
            let o = [
                i64x2_extract_lane::<0>(r01),
                i64x2_extract_lane::<1>(r01),
                i64x2_extract_lane::<0>(r23),
                i64x2_extract_lane::<1>(r23),
            ];
            solve4_wide(o, r, c, blk.qshift)
        };
        out[t..t + 4].copy_from_slice(&v);
        t += 4;
    }
    synth_tail(out, t, s, e, res, blk);
}

/// Reconstruct `out[s..e]` (inside one block) from `res` (`res[0]` belongs to `s`).
fn synth_segment(out: &mut [i32], blk: &DBlk, s: usize, e: usize, res: &[i32]) {
    let p = blk.order;
    if p == 0 {
        out[s..e].copy_from_slice(&res[..e - s]);
        return;
    }
    let pad = (p + 3) & !3;
    let mut t = s;
    while t < e && t < pad {
        let pred = if t < p {
            warm_pred(out, t)
        } else {
            let mut acc = 0i64;
            for j in 0..p {
                acc += blk.coefs[j] as i64 * out[t - 1 - j] as i64;
            }
            acc >> blk.qshift
        };
        out[t] = res[t - s].wrapping_add(pred as i32);
        t += 1;
    }
    if t >= e {
        return;
    }
    let r = &res[t - s..e - s];
    #[cfg(target_arch = "aarch64")]
    {
        synth_kernel_neon(out, t, e, r, blk, pad);
        return;
    }
    #[cfg(target_arch = "x86_64")]
    {
        if std::is_x86_feature_detected!("avx2") {
            unsafe {
                synth_kernel_avx2(out, t, e, r, blk, pad);
            }
            return;
        }
        if std::is_x86_feature_detected!("sse4.1") {
            unsafe {
                synth_kernel_sse41(out, t, e, r, blk, pad);
            }
            return;
        }
    }
    #[cfg(all(target_arch = "wasm32", target_feature = "simd128"))]
    synth_kernel_simd128(out, t, e, r, blk, pad);
    #[cfg(not(any(
        target_arch = "aarch64",
        all(target_arch = "wasm32", target_feature = "simd128")
    )))]
    {
        macro_rules! by_order {
            ($narrow:literal) => {
                match pad {
                    4 => synth_kernel::<4, $narrow>(out, t, e, r, blk),
                    8 => synth_kernel::<8, $narrow>(out, t, e, r, blk),
                    12 => synth_kernel::<12, $narrow>(out, t, e, r, blk),
                    16 => synth_kernel::<16, $narrow>(out, t, e, r, blk),
                    20 => synth_kernel::<20, $narrow>(out, t, e, r, blk),
                    24 => synth_kernel::<24, $narrow>(out, t, e, r, blk),
                    28 => synth_kernel::<28, $narrow>(out, t, e, r, blk),
                    _ => synth_kernel::<32, $narrow>(out, t, e, r, blk),
                }
            };
        }
        if blk.narrow {
            by_order!(true)
        } else {
            by_order!(false)
        }
    }
}

/// Per-channel entropy state: two rANS states (even/odd samples) and the running means
/// after the previous two samples.
#[derive(Clone, Copy)]
struct ChanState {
    x0: u32,
    x1: u32,
    ap: u64,
    ac: u64,
}

/// Decode `len` residuals for every coded channel. Chunks start at even sample indices.
#[allow(clippy::needless_range_loop)]
fn entropy_decode_chunk(
    len: usize,
    st: &mut [ChanState],
    res: &mut [Vec<i32>],
    tabs: &DecTables,
    words: &mut WordR,
    raw: &mut BitR,
) {
    let lut = &tabs.lut;
    match st.len() {
        1 => {
            let mut a = st[0];
            let r = &mut res[0][..len];
            let mut pairs = r.chunks_exact_mut(2);
            for pr in &mut pairs {
                let e0 = lut[acc_index(a.ap)];
                let e1 = lut[acc_index(a.ac)];
                let t0 = dec_tok(&mut a.x0, e0, tabs, words);
                let t1 = dec_tok(&mut a.x1, e1, tabs, words);
                let (h0, u0) = finish_u(t0, e0, raw);
                let (h1, u1) = finish_u(t1, e1, raw);
                a.ap = acc_update(a.ac, h0);
                a.ac = acc_update(a.ap, h1);
                pr[0] = unzz(u0);
                pr[1] = unzz(u1);
            }
            if let [v] = pairs.into_remainder() {
                let e0 = lut[acc_index(a.ap)];
                let t0 = dec_tok(&mut a.x0, e0, tabs, words);
                let (h0, u0) = finish_u(t0, e0, raw);
                a.ap = a.ac;
                a.ac = acc_update(a.ac, h0);
                *v = unzz(u0);
            }
            st[0] = a;
        }
        2 => {
            let (mut a, mut b) = (st[0], st[1]);
            let (ra, rb) = res.split_at_mut(1);
            let ra = &mut ra[0][..len];
            let rb = &mut rb[0][..len];
            let mut i = 0usize;
            while i + 2 <= len {
                let ea0 = lut[acc_index(a.ap)];
                let eb0 = lut[acc_index(b.ap)];
                let ea1 = lut[acc_index(a.ac)];
                let eb1 = lut[acc_index(b.ac)];
                let ta0 = dec_tok(&mut a.x0, ea0, tabs, words);
                let tb0 = dec_tok(&mut b.x0, eb0, tabs, words);
                let ta1 = dec_tok(&mut a.x1, ea1, tabs, words);
                let tb1 = dec_tok(&mut b.x1, eb1, tabs, words);
                let (ha0, ua0) = finish_u(ta0, ea0, raw);
                let (hb0, ub0) = finish_u(tb0, eb0, raw);
                let (ha1, ua1) = finish_u(ta1, ea1, raw);
                let (hb1, ub1) = finish_u(tb1, eb1, raw);
                a.ap = acc_update(a.ac, ha0);
                a.ac = acc_update(a.ap, ha1);
                b.ap = acc_update(b.ac, hb0);
                b.ac = acc_update(b.ap, hb1);
                ra[i] = unzz(ua0);
                rb[i] = unzz(ub0);
                ra[i + 1] = unzz(ua1);
                rb[i + 1] = unzz(ub1);
                i += 2;
            }
            if i < len {
                let ea0 = lut[acc_index(a.ap)];
                let eb0 = lut[acc_index(b.ap)];
                let ta0 = dec_tok(&mut a.x0, ea0, tabs, words);
                let tb0 = dec_tok(&mut b.x0, eb0, tabs, words);
                let (ha0, ua0) = finish_u(ta0, ea0, raw);
                let (hb0, ub0) = finish_u(tb0, eb0, raw);
                a.ap = a.ac;
                a.ac = acc_update(a.ac, ha0);
                b.ap = b.ac;
                b.ac = acc_update(b.ac, hb0);
                ra[i] = unzz(ua0);
                rb[i] = unzz(ub0);
            }
            st[0] = a;
            st[1] = b;
        }
        k => {
            for i in 0..len {
                for c in 0..k {
                    let a = &mut st[c];
                    let e = lut[acc_index(a.ap)];
                    let x = if i & 1 == 0 { &mut a.x0 } else { &mut a.x1 };
                    let t = dec_tok(x, e, tabs, words);
                    let (h, u) = finish_u(t, e, raw);
                    a.ap = a.ac;
                    a.ac = acc_update(a.ac, h);
                    res[c][i] = unzz(u);
                }
            }
        }
    }
}

struct Parsed<'a> {
    stereo: u8,
    pre_shift: u32,
    float: Option<(u32, u8, &'a [u8])>,
    chans: Vec<DChan>,
    tabs: Option<DecTables>,
    rans: &'a [u8],
    raw: &'a [u8],
}

fn parse_cluster(payload: &[u8], ch: usize, n: usize) -> Result<Parsed<'_>, QuaAudioError> {
    if payload.len() < 2 {
        return Err(corrupt("truncated header"));
    }
    let hdr = payload[0];
    if hdr & !(0x03 | HDR_FLOAT) != 0 {
        return Err(corrupt("unknown header flags"));
    }
    let stereo = hdr & 0x03;
    let pre_shift = payload[1] as u32;
    if pre_shift > 31 || (stereo != STEREO_LR && ch < 2) {
        return Err(corrupt("invalid header"));
    }
    let mut pos = 2usize;
    let mut float: Option<(u32, u8, &[u8])> = None;
    if hdr & HDR_FLOAT != 0 {
        if pos + 2 > payload.len() {
            return Err(corrupt("truncated float header"));
        }
        let max_ex = payload[pos] as u32;
        let flags = payload[pos + 1];
        pos += 2;
        let len = read_varint(payload, &mut pos)? as usize;
        let bytes = payload
            .get(pos..pos.saturating_add(len))
            .ok_or_else(|| corrupt("truncated float layer"))?;
        pos += len;
        if flags & !(FLOAT_SPECIAL | FLOAT_FRAC) != 0 || max_ex > 254 {
            return Err(corrupt("invalid float header"));
        }
        float = Some((max_ex, flags, bytes));
    }
    let side_len = read_varint(payload, &mut pos)? as usize;
    let side = payload
        .get(pos..pos.saturating_add(side_len))
        .ok_or_else(|| corrupt("truncated side info"))?;
    pos += side_len;
    let rans_len = read_varint(payload, &mut pos)? as usize;
    let rans = payload
        .get(pos..pos.saturating_add(rans_len))
        .ok_or_else(|| corrupt("truncated rANS stream"))?;
    pos += rans_len;
    let raw_bytes = &payload[pos..];

    let mut r = BitR::new(side);
    let mut kinds = Vec::with_capacity(ch);
    for _ in 0..ch {
        let kind = r.get(2);
        kinds.push(match kind {
            KIND_ZERO => (KIND_ZERO, 0u32, 0u32, 0i32),
            KIND_CONST => {
                let nb = r.get(6);
                if nb > 32 {
                    return Err(corrupt("invalid constant width"));
                }
                (KIND_CONST, 0, 0, unzz(r.get(nb)))
            }
            KIND_LPC => {
                let shift = r.get(5);
                let init = r.get(6);
                if init > MAX_INIT_CODE {
                    return Err(corrupt("invalid initial context"));
                }
                (KIND_LPC, shift, init, 0)
            }
            _ => return Err(corrupt("invalid channel kind")),
        });
    }
    let n_lpc = kinds.iter().filter(|k| k.0 == KIND_LPC).count();
    let mut tabs = None;
    if n_lpc > 0 {
        let map = r.get(2) as usize;
        let mut tables = Vec::with_capacity(CTX_MAP_SIZES[map]);
        for _ in 0..CTX_MAP_SIZES[map] {
            if r.get(1) == 1 {
                let codes = read_codes(&mut r)?;
                tables.push(Some(
                    freqs_from_codes(&codes).ok_or_else(|| corrupt("empty probability table"))?,
                ));
            } else {
                tables.push(None);
            }
        }
        tabs = Some(DecTables::build(map, &tables));
    }
    let mut chans_meta = Vec::with_capacity(ch);
    for &(kind, shift, init, cval) in &kinds {
        chans_meta.push(match kind {
            KIND_ZERO => DChan::Zero,
            KIND_CONST => DChan::Const(cval),
            _ => {
                let mut blocks = Vec::new();
                let mut start = 0usize;
                while start < n {
                    let code = r.get(3);
                    if code > MAX_SIZE_CODE {
                        return Err(corrupt("invalid block size"));
                    }
                    let end = (start + (1024usize << code)).min(n);
                    let order = r.get(6) as usize;
                    if order > MAX_ORDER {
                        return Err(corrupt("invalid predictor order"));
                    }
                    let mut blk = DBlk {
                        end,
                        order,
                        qshift: 0,
                        narrow: false,
                        coefs: [0; MAX_ORDER],
                    };
                    if order > 0 {
                        blk.qshift = r.get(5);
                        let k = r.get(5);
                        if k > 24 {
                            return Err(corrupt("invalid coefficient parameter"));
                        }
                        for c in blk.coefs[..order].iter_mut() {
                            let u = r.get_rice(k)?;
                            if u > 2 * MAX_ABS_COEF {
                                return Err(corrupt("coefficient out of range"));
                            }
                            *c = unzz(u);
                        }
                        blk.narrow = r.get(1) != 0;
                    }
                    if r.get(1) != 0 {
                        return Err(corrupt("unsupported long-term predictor"));
                    }
                    blocks.push(blk);
                    start = end;
                }
                DChan::Lpc {
                    shift,
                    init: init_acc(init),
                    blocks,
                }
            }
        });
    }
    r.check()?;
    Ok(Parsed {
        stereo,
        pre_shift,
        float,
        chans: chans_meta,
        tabs,
        rans,
        raw: raw_bytes,
    })
}

/// Decode a time-domain cluster payload into interleaved `dst` (`ch * n` samples).
pub(crate) fn decode_cluster(
    payload: &[u8],
    ch: usize,
    n: usize,
    dst: &mut [i32],
) -> Result<(), QuaAudioError> {
    if dst.len() != ch * n {
        return Err(corrupt("output size mismatch"));
    }
    let parsed = parse_cluster(payload, ch, n)?;
    decode_parsed(&parsed, ch, n, dst)
}

fn decode_parsed(p: &Parsed, ch: usize, n: usize, dst: &mut [i32]) -> Result<(), QuaAudioError> {
    thread_local! {
        static PLANES: std::cell::RefCell<Vec<Vec<i32>>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    PLANES.with(|cell| match cell.try_borrow_mut() {
        Ok(mut planes) => decode_into(p, ch, n, dst, &mut planes),
        Err(_) => decode_into(p, ch, n, dst, &mut Vec::new()),
    })
}

#[inline(always)]
fn post_stereo<const MODE: u8>(a: &[i32], b: &[i32], sa: u32, sb: u32, pre: u32, dst: &mut [i32]) {
    let n = a.len();
    debug_assert_eq!(b.len(), n);
    debug_assert_eq!(dst.len(), 2 * n);
    let mut i = 0usize;

    #[cfg(target_arch = "aarch64")]
    unsafe {
        use std::arch::aarch64::*;
        let vsa = vdupq_n_s32(sa as i32);
        let vsb = vdupq_n_s32(sb as i32);
        let vpre = vdupq_n_s32(pre as i32);
        while i + 4 <= n {
            let vx = vshlq_s32(vld1q_s32(a.as_ptr().add(i)), vsa);
            let vy = vshlq_s32(vld1q_s32(b.as_ptr().add(i)), vsb);
            let (vl, vr) = match MODE {
                STEREO_MS => {
                    let vr = vsubq_s32(vx, vshrq_n_s32::<1>(vy));
                    (vaddq_s32(vr, vy), vr)
                }
                STEREO_LS => (vx, vsubq_s32(vx, vy)),
                STEREO_RS => (vaddq_s32(vx, vy), vx),
                _ => (vx, vy),
            };
            let pair = int32x4x2_t(vshlq_s32(vl, vpre), vshlq_s32(vr, vpre));
            vst2q_s32(dst.as_mut_ptr().add(2 * i), pair);
            i += 4;
        }
    }

    #[cfg(target_arch = "x86_64")]
    unsafe {
        use std::arch::x86_64::*;
        let vsa = _mm_cvtsi32_si128(sa as i32);
        let vsb = _mm_cvtsi32_si128(sb as i32);
        let vpre = _mm_cvtsi32_si128(pre as i32);
        while i + 4 <= n {
            let vx = _mm_sll_epi32(_mm_loadu_si128(a.as_ptr().add(i) as *const __m128i), vsa);
            let vy = _mm_sll_epi32(_mm_loadu_si128(b.as_ptr().add(i) as *const __m128i), vsb);
            let (vl, vr) = match MODE {
                STEREO_MS => {
                    let vr = _mm_sub_epi32(vx, _mm_srai_epi32(vy, 1));
                    (_mm_add_epi32(vr, vy), vr)
                }
                STEREO_LS => (vx, _mm_sub_epi32(vx, vy)),
                STEREO_RS => (_mm_add_epi32(vx, vy), vx),
                _ => (vx, vy),
            };
            let vl = _mm_sll_epi32(vl, vpre);
            let vr = _mm_sll_epi32(vr, vpre);
            _mm_storeu_si128(
                dst.as_mut_ptr().add(2 * i) as *mut __m128i,
                _mm_unpacklo_epi32(vl, vr),
            );
            _mm_storeu_si128(
                dst.as_mut_ptr().add(2 * i + 4) as *mut __m128i,
                _mm_unpackhi_epi32(vl, vr),
            );
            i += 4;
        }
    }

    while i < n {
        let x = a[i].wrapping_shl(sa);
        let y = b[i].wrapping_shl(sb);
        let (l, r) = match MODE {
            STEREO_MS => {
                let r = x.wrapping_sub(y >> 1);
                (r.wrapping_add(y), r)
            }
            STEREO_LS => (x, x.wrapping_sub(y)),
            STEREO_RS => (x.wrapping_add(y), x),
            _ => (x, y),
        };
        dst[2 * i] = l.wrapping_shl(pre);
        dst[2 * i + 1] = r.wrapping_shl(pre);
        i += 1;
    }
}

#[inline(always)]
fn stereo_inverse(mode: u8, x: i32, y: i32) -> (i32, i32) {
    match mode {
        STEREO_MS => {
            let r = x.wrapping_sub(y >> 1);
            (r.wrapping_add(y), r)
        }
        STEREO_LS => (x, x.wrapping_sub(y)),
        STEREO_RS => (x.wrapping_add(y), x),
        _ => (x, y),
    }
}

fn decode_into(
    p: &Parsed,
    ch: usize,
    n: usize,
    dst: &mut [i32],
    planes: &mut Vec<Vec<i32>>,
) -> Result<(), QuaAudioError> {
    if planes.len() < ch {
        planes.resize_with(ch, Vec::new);
    }
    for pl in planes[..ch].iter_mut() {
        if pl.len() < n {
            pl.resize(n, 0);
        }
    }
    let lpc_idx: Vec<usize> = (0..ch)
        .filter(|&c| matches!(p.chans[c], DChan::Lpc { .. }))
        .collect();
    if let Some(tabs) = &p.tabs {
        let k = lpc_idx.len();
        let mut words = WordR { d: p.rans, pos: 0 };
        let mut st: Vec<ChanState> = lpc_idx
            .iter()
            .map(|&c| {
                let init = match &p.chans[c] {
                    DChan::Lpc { init, .. } => *init,
                    _ => 0,
                };
                ChanState {
                    x0: 0,
                    x1: 0,
                    ap: init,
                    ac: init,
                }
            })
            .collect();
        for cs in st.iter_mut() {
            let hi = words.next();
            cs.x0 = (hi << 16) | words.next();
            let hi = words.next();
            cs.x1 = (hi << 16) | words.next();
        }
        let mut raw = BitR::new(p.raw);
        let mut res = vec![vec![0i32; CHUNK.min(n)]; k];
        let mut bidx = vec![0usize; k];
        let mut i0 = 0usize;
        while i0 < n {
            let len = CHUNK.min(n - i0);
            entropy_decode_chunk(len, &mut st, &mut res, tabs, &mut words, &mut raw);
            for (j, &c) in lpc_idx.iter().enumerate() {
                let DChan::Lpc { blocks, .. } = &p.chans[c] else {
                    unreachable!()
                };
                let o = &mut planes[c][..n];
                let mut t = i0;
                let end = i0 + len;
                while t < end {
                    let blk = &blocks[bidx[j]];
                    let e = blk.end.min(end);
                    synth_segment(o, blk, t, e, &res[j][t - i0..e - i0]);
                    t = e;
                    if t == blk.end {
                        bidx[j] += 1;
                    }
                }
            }
            i0 += len;
        }
        if words.pos > p.rans.len() || raw.consumed_bits() > p.raw.len() * 8 {
            return Err(corrupt("truncated residual stream"));
        }
    }
    let mut shifts = vec![0u32; ch];
    for (c, meta) in p.chans.iter().enumerate() {
        match meta {
            DChan::Zero => planes[c][..n].fill(0),
            DChan::Const(v) => planes[c][..n].fill(*v),
            DChan::Lpc { shift, .. } => shifts[c] = *shift,
        }
    }
    let pre = p.pre_shift;
    match ch {
        1 => {
            for (d, &v) in dst.iter_mut().zip(&planes[0][..n]) {
                *d = v.wrapping_shl(shifts[0]).wrapping_shl(pre);
            }
        }
        2 => {
            let (a, b) = (&planes[0][..n], &planes[1][..n]);
            let (sa, sb) = (shifts[0], shifts[1]);
            match p.stereo {
                STEREO_MS => post_stereo::<STEREO_MS>(a, b, sa, sb, pre, dst),
                STEREO_LS => post_stereo::<STEREO_LS>(a, b, sa, sb, pre, dst),
                STEREO_RS => post_stereo::<STEREO_RS>(a, b, sa, sb, pre, dst),
                _ => post_stereo::<STEREO_LR>(a, b, sa, sb, pre, dst),
            }
        }
        _ => {
            for (i, d) in dst.chunks_exact_mut(ch).enumerate() {
                for (c, v) in d.iter_mut().enumerate() {
                    *v = planes[c][i].wrapping_shl(shifts[c]);
                }
                let (l, r) = stereo_inverse(p.stereo, d[0], d[1]);
                d[0] = l;
                d[1] = r;
                for v in d.iter_mut() {
                    *v = v.wrapping_shl(pre);
                }
            }
        }
    }
    if let Some((max_ex, flags, bytes)) = p.float {
        float_restore(dst, max_ex, flags, bytes)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lcg(seed: &mut u64) -> u32 {
        *seed = seed
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (*seed >> 33) as u32
    }

    fn roundtrip(
        pcm: &[i32],
        ch: usize,
        precision: SamplePrecision,
        level: CompressionLevel,
    ) -> usize {
        let n = pcm.len() / ch;
        let payload = encode_cluster(pcm, ch, n, precision, 48_000, level);
        let mut out = vec![0i32; pcm.len()];
        decode_cluster(&payload, ch, n, &mut out).expect("decode");
        assert_eq!(out, pcm, "roundtrip mismatch ch={ch} n={n}");
        payload.len()
    }

    #[test]
    fn roundtrip_tones_and_noise() {
        let mut seed = 7u64;
        for &n in &[1usize, 2, 3, 17, 100, 1023, 1024, 1025, 5000, 65_536] {
            for ch in 1..=3usize {
                let mut pcm = vec![0i32; n * ch];
                for i in 0..n {
                    for c in 0..ch {
                        let t = i as f64 / 48_000.0;
                        let tone =
                            (2.0 * std::f64::consts::PI * (220.0 + 110.0 * c as f64) * t).sin();
                        let noise = (lcg(&mut seed) % 64) as f64 - 32.0;
                        pcm[i * ch + c] = (tone * 12_000.0 + noise) as i32;
                    }
                }
                roundtrip(&pcm, ch, SamplePrecision::Int16, CompressionLevel::Standard);
            }
        }
    }

    #[test]
    fn roundtrip_extremes_and_levels() {
        let mut seed = 99u64;
        let n = 9000;
        let mut pcm = vec![0i32; n * 2];
        for (i, v) in pcm.iter_mut().enumerate() {
            *v = match (i / 1500) % 4 {
                0 => {
                    if i % 2 == 0 {
                        i32::MAX
                    } else {
                        i32::MIN
                    }
                }
                1 => lcg(&mut seed) as i32,
                2 => 0,
                _ => ((lcg(&mut seed) as i32) >> 8) << 8,
            };
        }
        roundtrip(&pcm, 2, SamplePrecision::Int32, CompressionLevel::Standard);
        roundtrip(&pcm, 2, SamplePrecision::Int32, CompressionLevel::High);
        // Identical channels, constant channel, silent channel.
        let mut pcm = vec![0i32; n * 3];
        for i in 0..n {
            let v = ((i as f64 * 0.01).sin() * 30_000.0) as i32;
            pcm[i * 3] = v;
            pcm[i * 3 + 1] = v;
            pcm[i * 3 + 2] = -5;
        }
        roundtrip(&pcm, 3, SamplePrecision::Int16, CompressionLevel::High);
        // 8-bit style data.
        let pcm: Vec<i32> = (0..n)
            .map(|i| ((i as f64 * 0.05).sin() * 100.0) as i32)
            .collect();
        roundtrip(&pcm, 1, SamplePrecision::Int8, CompressionLevel::Standard);
    }

    #[test]
    fn roundtrip_float_bits() {
        let mut seed = 5u64;
        let n = 7000;
        let mut pcm = vec![0i32; n * 2];
        for (i, v) in pcm.iter_mut().enumerate() {
            let f: f32 = match i % 97 {
                0 => f32::NAN,
                1 => f32::INFINITY,
                2 => -0.0,
                3 => 1.0e-40, // denormal
                4 => 1.0e-30,
                5 => -3.5,
                _ => ((i as f32) * 0.001).sin() * 0.8 + (lcg(&mut seed) % 1000) as f32 * 1e-6,
            };
            *v = f.to_bits() as i32;
        }
        roundtrip(
            &pcm,
            2,
            SamplePrecision::Float32,
            CompressionLevel::Standard,
        );
        // Integer-derived floats compress like integers.
        let ints: Vec<i32> = (0..n * 2)
            .map(|i| ((i as f64 * 0.003).sin() * 8_000_000.0) as i32)
            .collect();
        let floats: Vec<i32> = ints
            .iter()
            .map(|&v| (v as f32 / 8_388_608.0).to_bits() as i32)
            .collect();
        let a = roundtrip(&ints, 2, SamplePrecision::Int24, CompressionLevel::Standard);
        let b = roundtrip(
            &floats,
            2,
            SamplePrecision::Float32,
            CompressionLevel::Standard,
        );
        assert!(b <= a + 64, "float payload {b} vs int payload {a}");
    }

    /// `QA_WAV=/path/file.wav cargo test --release --lib profile_decode -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn profile_decode() {
        use std::time::Instant;
        let path = std::env::var("QA_WAV").expect("QA_WAV");
        let bytes = std::fs::read(path).unwrap();
        let wav = crate::wav::parse_wav(&bytes).unwrap();
        let ch = wav.channels as usize;
        let n = (wav.pcm_i32.len() / ch).min(65_536);
        let slice = &wav.pcm_i32[..n * ch];
        let level = if std::env::var("QA_HIGH").is_ok() {
            CompressionLevel::High
        } else {
            CompressionLevel::Standard
        };
        let mut enc = f64::MAX;
        let mut payload = Vec::new();
        for _ in 0..3 {
            let t = Instant::now();
            payload = encode_cluster(slice, ch, n, wav.precision, wav.sample_rate, level);
            enc = enc.min(t.elapsed().as_secs_f64());
        }
        let reps = 60;
        let mut dst = vec![0i32; n * ch];
        let mut full = f64::MAX;
        for _ in 0..reps {
            let t = Instant::now();
            decode_cluster(&payload, ch, n, &mut dst).unwrap();
            full = full.min(t.elapsed().as_secs_f64());
        }
        assert_eq!(dst, slice);
        let mut parse = f64::MAX;
        for _ in 0..reps {
            let t = Instant::now();
            std::hint::black_box(parse_cluster(&payload, ch, n).unwrap());
            parse = parse.min(t.elapsed().as_secs_f64());
        }
        let parsed = parse_cluster(&payload, ch, n).unwrap();
        let tabs = parsed.tabs.as_ref().unwrap();
        let k = parsed
            .chans
            .iter()
            .filter(|c| matches!(c, DChan::Lpc { .. }))
            .count();
        let mut ent = f64::MAX;
        for _ in 0..reps {
            let t = Instant::now();
            let mut words = WordR {
                d: parsed.rans,
                pos: 0,
            };
            let mut st: Vec<ChanState> = parsed
                .chans
                .iter()
                .filter_map(|c| match c {
                    DChan::Lpc { init, .. } => Some(ChanState {
                        x0: 0,
                        x1: 0,
                        ap: *init,
                        ac: *init,
                    }),
                    _ => None,
                })
                .collect();
            for cs in st.iter_mut() {
                let hi = words.next();
                cs.x0 = (hi << 16) | words.next();
                let hi = words.next();
                cs.x1 = (hi << 16) | words.next();
            }
            let mut raw = BitR::new(parsed.raw);
            let mut res = vec![vec![0i32; CHUNK.min(n)]; k];
            let mut i0 = 0;
            while i0 < n {
                let len = CHUNK.min(n - i0);
                entropy_decode_chunk(len, &mut st, &mut res, tabs, &mut words, &mut raw);
                std::hint::black_box(&res);
                i0 += len;
            }
            ent = ent.min(t.elapsed().as_secs_f64());
        }
        let ns = |sec: f64| sec * 1e9 / (n * ch) as f64;
        let mut orders = [0usize; 33];
        for c in &parsed.chans {
            if let DChan::Lpc { blocks, .. } = c {
                for b in blocks {
                    orders[b.order] += 1;
                }
            }
        }
        eprintln!(
            "bytes {} ({:.3} bits/sample) | enc {:.1} ns/s | decode {:.2} ns/s: parse {:.2}, entropy {:.2}, rest {:.2}",
            payload.len(),
            payload.len() as f64 * 8.0 / (n * ch) as f64,
            ns(enc),
            ns(full),
            ns(parse),
            ns(ent),
            ns(full - parse - ent)
        );
        eprintln!(
            "orders used: {:?}",
            orders
                .iter()
                .enumerate()
                .filter(|(_, &c)| c > 0)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn corrupt_payloads_do_not_panic() {
        let n = 4096;
        let pcm: Vec<i32> = (0..n * 2)
            .map(|i| ((i as f64 * 0.02).sin() * 20_000.0) as i32)
            .collect();
        let payload = encode_cluster(
            &pcm,
            2,
            n,
            SamplePrecision::Int16,
            44_100,
            CompressionLevel::Standard,
        );
        let mut out = vec![0i32; n * 2];
        let mut seed = 1u64;
        for _ in 0..300 {
            let mut p = payload.clone();
            let flips = 1 + lcg(&mut seed) as usize % 4;
            for _ in 0..flips {
                let at = lcg(&mut seed) as usize % p.len();
                p[at] ^= 1 << (lcg(&mut seed) % 8);
            }
            if lcg(&mut seed) % 4 == 0 {
                let cut = lcg(&mut seed) as usize % p.len();
                p.truncate(cut);
            }
            let _ = decode_cluster(&p, 2, n, &mut out);
        }
    }
}
