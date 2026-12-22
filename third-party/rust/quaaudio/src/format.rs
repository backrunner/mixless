//! Cleanroom binary container specifications (`QAA1`, `QAAB`, `QAAR`), checksums, and bitstream I/O.

use std::fmt;

pub const QAA_MAGIC: [u8; 4] = *b"QAA1";
pub const QAAB_MAGIC: [u8; 4] = *b"QAAB";
pub const QAAR_MAGIC: [u8; 4] = *b"QAAR";
/// Container version written for v2 time-domain lossless and v2 perceptual water-filling lossy files/banks.
pub const FORMAT_VERSION: u8 = 2;
/// Legacy v1 container version still decoded bit-identically by all readers.
pub const LEGACY_FORMAT_VERSION: u8 = 1;

/// Whether a decoder of this crate understands the given container version.
pub fn is_supported_version(version: u8) -> bool {
    (LEGACY_FORMAT_VERSION..=FORMAT_VERSION).contains(&version)
}

/// Container version written by current encoders (`FORMAT_VERSION` = 2).
pub fn required_version(_lossless: bool, _precision: SamplePrecision) -> u8 {
    FORMAT_VERSION
}

/// Default MDCT hop length (1024 samples per frame; 2048-sample lapped window).
pub const FRAME_SAMPLES: usize = 1024;
/// Short transient MDCT hop length (128 samples; 8 short blocks = 1024 samples).
pub const SHORT_SAMPLES: usize = 128;
pub const SHORT_BLOCKS_PER_FRAME: usize = FRAME_SAMPLES / SHORT_SAMPLES;
/// Default frames per seekable solid cluster in `.qaa` (64 * 1024 = 65536 samples ≈ 1.36s @ 48kHz).
pub const DEFAULT_CLUSTER_FRAMES: usize = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodecMode {
    /// Default mode: bit-exact reversible lossless compression + blank elision.
    Lossless,
    /// Perceptual & binaural spatial VBR targeting a user-specified compression ratio.
    LossyVbr {
        /// Target (or achieved) compression ratio * 100 (e.g., 800 = 8.0x smaller than PCM).
        target_ratio_x100: u32,
    },
    /// Constant-perceptual-quality spatial VBR (`quality_x1000` in `0..=1000` for `0.0..=1.0`).
    /// Naturally compresses sparse stems/silence at 20x–50x while giving dense mixes full fidelity.
    LossyQuality { quality_x1000: u16 },
}

impl CodecMode {
    #[inline]
    pub fn is_lossy(self) -> bool {
        !matches!(self, Self::Lossless)
    }
}

impl Default for CodecMode {
    fn default() -> Self {
        Self::Lossless
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum SamplePrecision {
    Int8 = 0,
    Int16 = 1,
    Int24 = 2,
    /// IEEE-754 single precision. Lossless (format v2) stores the exact bit patterns in the
    /// `i32` sample buffers (`f32::to_bits`).
    Float32 = 3,
    /// Full 32-bit integer PCM (format v2).
    Int32 = 4,
}

impl SamplePrecision {
    pub fn from_u8(v: u8) -> Result<Self, QuaAudioError> {
        match v {
            0 => Ok(Self::Int8),
            1 => Ok(Self::Int16),
            2 => Ok(Self::Int24),
            3 => Ok(Self::Float32),
            4 => Ok(Self::Int32),
            _ => Err(QuaAudioError::InvalidFormat(format!(
                "unsupported sample precision code: {v}"
            ))),
        }
    }

    pub fn bits_per_sample(self) -> u16 {
        match self {
            Self::Int8 => 8,
            Self::Int16 => 16,
            Self::Int24 => 24,
            Self::Float32 | Self::Int32 => 32,
        }
    }

    pub fn bytes_per_sample(self) -> usize {
        match self {
            Self::Int8 => 1,
            Self::Int16 => 2,
            Self::Int24 => 3,
            Self::Float32 | Self::Int32 => 4,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QuaAudioError {
    InvalidFormat(String),
    CorruptedStream(String),
    Unsupported(String),
    Io(String),
}

impl fmt::Display for QuaAudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidFormat(msg) => write!(f, "invalid QuaAudio format: {msg}"),
            Self::CorruptedStream(msg) => write!(f, "corrupted QuaAudio stream: {msg}"),
            Self::Unsupported(msg) => write!(f, "unsupported QuaAudio parameter: {msg}"),
            Self::Io(msg) => write!(f, "QuaAudio I/O error: {msg}"),
        }
    }
}

impl std::error::Error for QuaAudioError {}

impl From<std::io::Error> for QuaAudioError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QaaHeader {
    pub version: u8,
    pub mode: CodecMode,
    pub solid_clusters: bool,
    pub precision: SamplePrecision,
    pub channels: u8,
    pub sample_rate: u32,
    pub total_samples: u64,
    pub leading_silent_samples: u64,
    pub trailing_silent_samples: u64,
    pub cluster_frames: u16,
    pub audio_crc32: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClusterEntry {
    pub sample_offset: u64,
    pub sample_count: u32,
    pub compressed_size: u32,
    pub flags: u32,
}

impl QaaHeader {
    pub const FIXED_LEN: usize = 48;

    pub fn active_samples(&self) -> u64 {
        self.total_samples
            .saturating_sub(self.leading_silent_samples)
            .saturating_sub(self.trailing_silent_samples)
    }

    pub fn duration_seconds(&self) -> f64 {
        if self.sample_rate == 0 {
            return 0.0;
        }
        self.total_samples as f64 / self.sample_rate as f64
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&QAA_MAGIC);
        out.push(self.version);
        let mut flags = 0u8;
        let mode_param: u32 = match self.mode {
            CodecMode::Lossless => 0,
            CodecMode::LossyVbr { target_ratio_x100 } => {
                flags |= 0x01;
                target_ratio_x100
            }
            CodecMode::LossyQuality { quality_x1000 } => {
                flags |= 0x01;
                (quality_x1000 as u32).max(100)
            }
        };
        if self.solid_clusters {
            flags |= 0x02;
        }
        flags |= (self.precision as u8 & 0x07) << 2;
        out.push(flags);
        out.push(self.channels);
        out.push(0); // reserved
        out.extend_from_slice(&self.sample_rate.to_le_bytes());
        out.extend_from_slice(&self.total_samples.to_le_bytes());
        out.extend_from_slice(&self.leading_silent_samples.to_le_bytes());
        out.extend_from_slice(&self.trailing_silent_samples.to_le_bytes());
        out.extend_from_slice(&mode_param.to_le_bytes());
        out.extend_from_slice(&self.cluster_frames.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // reserved
        out.extend_from_slice(&self.audio_crc32.to_le_bytes());
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, QuaAudioError> {
        if bytes.len() < Self::FIXED_LEN {
            return Err(QuaAudioError::InvalidFormat(
                "file smaller than QAA1 header".into(),
            ));
        }
        if bytes[0..4] != QAA_MAGIC {
            return Err(QuaAudioError::InvalidFormat("bad QAA1 magic".into()));
        }
        let version = bytes[4];
        if !is_supported_version(version) {
            return Err(QuaAudioError::Unsupported(format!(
                "unsupported QAA version {version}"
            )));
        }
        let flags = bytes[5];
        let channels = bytes[6];
        if channels == 0 || channels > 8 {
            return Err(QuaAudioError::Unsupported(format!(
                "invalid channel count {channels}"
            )));
        }
        let precision = SamplePrecision::from_u8((flags >> 2) & 0x07)?;
        let solid_clusters = (flags & 0x02) != 0;
        let sample_rate = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        if sample_rate == 0 || sample_rate > 768_000 {
            return Err(QuaAudioError::InvalidFormat(format!(
                "invalid sample rate {sample_rate}"
            )));
        }
        let total_samples = u64::from_le_bytes(bytes[12..20].try_into().unwrap());
        let leading_silent_samples = u64::from_le_bytes(bytes[20..28].try_into().unwrap());
        let trailing_silent_samples = u64::from_le_bytes(bytes[28..36].try_into().unwrap());
        if leading_silent_samples.saturating_add(trailing_silent_samples) > total_samples {
            return Err(QuaAudioError::InvalidFormat(
                "silent sample counts exceed total_samples".into(),
            ));
        }
        let mode_param = u32::from_le_bytes(bytes[36..40].try_into().unwrap());
        let mode = if (flags & 0x01) == 0 {
            CodecMode::Lossless
        } else {
            CodecMode::LossyVbr {
                target_ratio_x100: mode_param.max(100),
            }
        };
        let cluster_frames = u16::from_le_bytes(bytes[40..42].try_into().unwrap()).max(1);
        let audio_crc32 = u32::from_le_bytes(bytes[44..48].try_into().unwrap());
        Ok(Self {
            version,
            mode,
            solid_clusters,
            precision,
            channels,
            sample_rate,
            total_samples,
            leading_silent_samples,
            trailing_silent_samples,
            cluster_frames,
            audio_crc32,
        })
    }
}

/// Compact pointer record (`QAAR`) stored at an asset's logical QPK path when audio is packed
/// into a multi-track solid `.qaab` bank.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QaarPointer {
    pub bank_path: String,
    pub track_key: String,
    pub sample_rate: u32,
    pub channels: u8,
    pub precision: SamplePrecision,
    pub total_samples: u64,
}

impl QaarPointer {
    pub fn encode(&self) -> Vec<u8> {
        let bank_bytes = self.bank_path.as_bytes();
        let key_bytes = self.track_key.as_bytes();
        let mut out = Vec::with_capacity(24 + bank_bytes.len() + key_bytes.len());
        out.extend_from_slice(&QAAR_MAGIC);
        out.push(if self.precision == SamplePrecision::Int32 {
            FORMAT_VERSION
        } else {
            LEGACY_FORMAT_VERSION
        });
        out.push(self.channels);
        out.push(self.precision as u8);
        out.push(0);
        out.extend_from_slice(&self.sample_rate.to_le_bytes());
        out.extend_from_slice(&self.total_samples.to_le_bytes());
        out.extend_from_slice(&(bank_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(&(key_bytes.len() as u16).to_le_bytes());
        out.extend_from_slice(bank_bytes);
        out.extend_from_slice(key_bytes);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, QuaAudioError> {
        if bytes.len() < 24 || bytes[0..4] != QAAR_MAGIC {
            return Err(QuaAudioError::InvalidFormat("bad QAAR magic".into()));
        }
        if !is_supported_version(bytes[4]) {
            return Err(QuaAudioError::Unsupported(format!(
                "unsupported QAAR version {}",
                bytes[4]
            )));
        }
        let channels = bytes[5];
        let precision = SamplePrecision::from_u8(bytes[6])?;
        let sample_rate = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
        let total_samples = u64::from_le_bytes(bytes[12..20].try_into().unwrap());
        let bank_len = u16::from_le_bytes(bytes[20..22].try_into().unwrap()) as usize;
        let key_len = u16::from_le_bytes(bytes[22..24].try_into().unwrap()) as usize;
        if bytes.len() < 24 + bank_len + key_len {
            return Err(QuaAudioError::InvalidFormat(
                "truncated QAAR pointer".into(),
            ));
        }
        let bank_path = std::str::from_utf8(&bytes[24..24 + bank_len])
            .map_err(|_| QuaAudioError::InvalidFormat("QAAR bank_path not UTF-8".into()))?
            .to_string();
        let track_key = std::str::from_utf8(&bytes[24 + bank_len..24 + bank_len + key_len])
            .map_err(|_| QuaAudioError::InvalidFormat("QAAR track_key not UTF-8".into()))?
            .to_string();
        Ok(Self {
            bank_path,
            track_key,
            sample_rate,
            channels,
            precision,
            total_samples,
        })
    }
}

pub fn is_qaa(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && bytes[0..4] == QAA_MAGIC
}

pub fn is_qaab(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && bytes[0..4] == QAAB_MAGIC
}

pub fn is_qaar(bytes: &[u8]) -> bool {
    bytes.len() >= 4 && bytes[0..4] == QAAR_MAGIC
}

/// Cleanroom IEEE 802.3 CRC-32 checksum for fast lossless PCM verification.
#[inline]
pub fn crc32(bytes: &[u8]) -> u32 {
    crate::simd::crc32_fast(bytes)
}

/// Deterministic CRC-32 over i32 PCM samples (little-endian 4 bytes per sample).
#[inline]
pub fn crc32_i32_samples(samples: &[i32]) -> u32 {
    crate::simd::crc32_i32_fast(samples)
}

/// ZigZag signed-to-unsigned bijection: `0 -> 0, -1 -> 1, 1 -> 2, -2 -> 3, 2 -> 4, ...`
#[inline]
pub fn zigzag_encode(v: i32) -> u32 {
    ((v << 1) ^ (v >> 31)) as u32
}

#[inline]
pub fn zigzag_decode(u: u32) -> i32 {
    ((u >> 1) as i32) ^ -((u & 1) as i32)
}

#[inline]
pub fn write_varint(out: &mut Vec<u8>, mut val: u64) {
    while val >= 0x80 {
        out.push((val as u8) | 0x80);
        val >>= 7;
    }
    out.push(val as u8);
}

#[inline]
pub fn read_varint(bytes: &[u8], pos: &mut usize) -> Result<u64, QuaAudioError> {
    let mut val = 0u64;
    let mut shift = 0u32;
    loop {
        if *pos >= bytes.len() {
            return Err(QuaAudioError::CorruptedStream(
                "unexpected EOF in varint".into(),
            ));
        }
        let b = bytes[*pos];
        *pos += 1;
        val |= ((b & 0x7F) as u64) << shift;
        if (b & 0x80) == 0 {
            return Ok(val);
        }
        shift += 7;
        if shift >= 64 {
            return Err(QuaAudioError::CorruptedStream("varint overflow".into()));
        }
    }
}

/// Compact little-endian bit writer for Rice remainders, flags, and sub-byte fields.
#[derive(Clone, Debug, Default)]
pub struct BitWriter {
    bytes: Vec<u8>,
    acc: u64,
    bits: u32,
}

impl BitWriter {
    pub fn with_capacity(byte_cap: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(byte_cap),
            acc: 0,
            bits: 0,
        }
    }

    #[inline]
    pub fn write_bits(&mut self, value: u32, count: u32) {
        if count == 0 {
            return;
        }
        debug_assert!(count <= 32);
        let mask = if count == 32 {
            u64::MAX
        } else {
            (1u64 << count) - 1
        };
        self.acc |= ((value as u64) & mask) << self.bits;
        self.bits += count;
        if self.bits >= 32 {
            self.bytes
                .extend_from_slice(&(self.acc as u32).to_le_bytes());
            self.acc >>= 32;
            self.bits -= 32;
        }
    }

    /// Fast bulk writer for Rice remainders: hoists bit accumulator into local registers and
    /// flushes 32-bit words directly into reserved buffer space.
    #[inline]
    pub(crate) fn write_rice_remainders(&mut self, values: &[u32], shift: u32) {
        debug_assert!(shift > 0 && shift <= 24);
        let mask = (1u64 << shift) - 1;
        let max_bytes = ((values.len() * (shift as usize) + 63) >> 3) + 8;
        self.bytes.reserve(max_bytes);
        let mut acc = self.acc;
        let mut bits = self.bits;
        let mut out_len = self.bytes.len();
        let ptr = self.bytes.as_mut_ptr();
        unsafe {
            for &v in values {
                acc |= ((v as u64) & mask) << bits;
                bits += shift;
                if bits >= 32 {
                    ptr.add(out_len)
                        .cast::<u32>()
                        .write_unaligned((acc as u32).to_le());
                    out_len += 4;
                    acc >>= 32;
                    bits -= 32;
                }
            }
            self.bytes.set_len(out_len);
        }
        self.acc = acc;
        self.bits = bits;
    }

    #[inline]
    pub fn write_bit(&mut self, bit: bool) {
        self.write_bits(u32::from(bit), 1);
    }

    pub fn finish(mut self) -> Vec<u8> {
        while self.bits >= 8 {
            self.bytes.push(self.acc as u8);
            self.acc >>= 8;
            self.bits -= 8;
        }
        if self.bits > 0 {
            self.bytes.push(self.acc as u8);
            self.acc = 0;
            self.bits = 0;
        }
        self.bytes
    }
}

/// Matching little-endian bit reader.
pub struct BitReader<'a> {
    pub(crate) bytes: &'a [u8],
    pub(crate) pos: usize,
    pub(crate) acc: u64,
    pub(crate) bits: u32,
}

impl<'a> BitReader<'a> {
    pub fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            pos: 0,
            acc: 0,
            bits: 0,
        }
    }

    #[inline]
    pub fn read_bits(&mut self, count: u32) -> Result<u32, QuaAudioError> {
        if count == 0 {
            return Ok(0);
        }
        debug_assert!(count <= 32);
        if self.bits < count {
            if self.pos + 8 <= self.bytes.len() {
                let w = unsafe {
                    self.bytes
                        .as_ptr()
                        .add(self.pos)
                        .cast::<u64>()
                        .read_unaligned()
                }
                .to_le();
                self.acc |= w << self.bits;
                let adv = (63 - self.bits) >> 3;
                self.pos += adv as usize;
                self.bits += adv << 3;
            } else if self.pos + 4 <= self.bytes.len() {
                let w = unsafe {
                    self.bytes
                        .as_ptr()
                        .add(self.pos)
                        .cast::<u32>()
                        .read_unaligned()
                }
                .to_le();
                self.acc |= (w as u64) << self.bits;
                self.pos += 4;
                self.bits += 32;
            } else {
                while self.bits < count {
                    if self.pos >= self.bytes.len() {
                        return Err(QuaAudioError::CorruptedStream(
                            "unexpected EOF in bitstream".into(),
                        ));
                    }
                    self.acc |= (self.bytes[self.pos] as u64) << self.bits;
                    self.pos += 1;
                    self.bits += 8;
                }
            }
        }
        let mask = if count == 32 {
            u64::MAX
        } else {
            (1u64 << count) - 1
        };
        let out = (self.acc & mask) as u32;
        self.acc >>= count;
        self.bits -= count;
        Ok(out)
    }

    #[inline]
    pub fn read_bit(&mut self) -> Result<bool, QuaAudioError> {
        Ok(self.read_bits(1)? != 0)
    }
}
