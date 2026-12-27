//! The release .pt is an uncompressed ZIP. Consume only fixed-size f32
//! storages in the order and shapes of each SHA-256 pinned DeFormer checkpoint.
//! Never deserialize data.pkl, execute checkpoint code, or allocate by a
//! dimension supplied by a download.
use super::graph::*;
use crate::{check, Error, Result};
use std::{
    fs::File,
    io::{BufReader, Read, Seek, SeekFrom},
    path::Path,
};

const KERNELS: [i32; 3] = [3, 4, 16];

fn invalid() -> Error {
    Error::Model("Unexpected DeFormer tensor layout".into())
}

struct Reader<'a, T: Tensor> {
    file: BufReader<File>,
    device: &'a T::Device,
    active: &'a dyn Fn() -> bool,
    index: usize,
    prefix: &'static str,
}

impl<T: Tensor> Reader<'_, T> {
    fn read_raw(&mut self, shape: &[i32]) -> Result<Vec<f32>> {
        check(&self.active)?;
        let mut header = [0; 30];
        self.file.read_exact(&mut header)?;
        let name = format!("{}/data/{}", self.prefix, self.index);
        let name_len = u16::from_le_bytes([header[26], header[27]]) as usize;
        let extra_len = u16::from_le_bytes([header[28], header[29]]) as i64;
        if header[..4] != *b"PK\x03\x04"
            || header[8..10] != [0, 0]
            || name_len != name.len()
            || extra_len > 67
        {
            return Err(invalid());
        }
        let mut storage = [0; 32];
        self.file.read_exact(&mut storage[..name_len])?;
        if &storage[..name_len] != name.as_bytes() {
            return Err(invalid());
        }
        self.file.seek_relative(extra_len)?;
        let len = shape.iter().map(|&x| x as usize).product::<usize>();
        let mut data = vec![0u8; len * 4];
        self.file.read_exact(&mut data)?;
        let mut descriptor = [0; 16];
        self.file.read_exact(&mut descriptor)?;
        let bytes = (data.len() as u32).to_le_bytes();
        if descriptor[..4] != *b"PK\x07\x08"
            || descriptor[8..12] != bytes
            || descriptor[12..] != bytes
        {
            return Err(invalid());
        }
        self.index += 1;
        Ok(data
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(f32::from_le_bytes)
            .collect())
    }

    fn skip(&mut self, shape: &[i32]) -> Result<()> {
        let _ = self.read_raw(shape)?;
        Ok(())
    }

    fn read(&mut self, shape: &[i32]) -> Result<T> {
        let values = self.read_raw(shape)?;
        let array = T::upload(self.device, &values, shape)?;
        // Force conversion now so the lazy execution graph never retains a
        // second full copy of the checkpoint.
        array.eval(true)?;
        Ok(array)
    }

    fn read_heads(&mut self, shape: &[i32]) -> Result<T> {
        let values = self.read_raw(shape)?;
        let row_len: usize = shape[1..].iter().map(|&x| x as usize).product();
        let mut selected = Vec::with_capacity(HEADS.len() * row_len);
        for &head in &HEADS {
            selected.extend_from_slice(&values[head * row_len..(head + 1) * row_len]);
        }
        let mut out_shape = shape.to_vec();
        out_shape[0] = HEADS.len() as i32;
        let array = T::upload(self.device, &selected, &out_shape)?;
        array.eval(true)?;
        Ok(array)
    }

    fn norm_layer(&mut self, shape: &[i32]) -> Result<Layer<T>> {
        Ok(Layer {
            w: self.read(shape)?,
            b: self.read(&shape[..1])?,
        })
    }

    fn linear_layer(&mut self, shape: &[i32]) -> Result<Layer<T>> {
        let w = T::prepare_linear(self.read(shape)?)?;
        let b = self.read(&shape[..1])?;
        Ok(Layer { w, b })
    }

    fn conv1_layer(&mut self, shape: &[i32]) -> Result<Layer<T>> {
        let w = T::prepare_conv1(self.read(shape)?)?;
        let b = self.read(&shape[..1])?;
        Ok(Layer { w, b })
    }

    fn conv2_layer(&mut self, shape: &[i32]) -> Result<Layer<T>> {
        let w = T::prepare_conv2(self.read(shape)?, false)?;
        let b = self.read(&shape[..1])?;
        Ok(Layer { w, b })
    }

    fn encoder(&mut self, input: i32, c: i32) -> Result<Encoder<T>> {
        let mut bands = Vec::new();
        for k in KERNELS {
            bands.push(Band {
                filter: self.conv2_layer(&[c, input, k, 1])?,
                mixers: Vec::new(),
            });
        }
        let h = c / 4;
        for (band, depth) in bands.iter_mut().zip([3, 2, 1]) {
            for _ in 0..depth {
                band.mixers.push(Mixer {
                    norm: self.norm_layer(&[c])?,
                    expand: self.conv1_layer(&[h * 2, c, 3])?,
                    depthwise: self.conv1_layer(&[h, 1, 3])?,
                    hidden: self.norm_layer(&[h])?,
                    project: self.conv1_layer(&[c, h, 1])?,
                });
            }
        }
        Ok(Encoder {
            bands,
            merge: self.conv2_layer(&[c, c, 3, 3])?,
        })
    }

    fn upload_evaluated(&self, values: &[f32], shape: &[i32]) -> Result<T> {
        let array = T::upload(self.device, values, shape)?;
        array.eval(true)?;
        Ok(array)
    }

    fn attention(&mut self, c: i32) -> Result<Attention<T>> {
        Ok(Attention {
            norm: self.norm_layer(&[c])?,
            qkv: self.linear_layer(&[c * 3, c])?,
            out: self.linear_layer(&[c, c])?,
            q_scale: self.read(&[64])?,
            k_scale: self.read(&[64])?,
        })
    }

    fn final_freq_attention(&mut self, c: i32) -> Result<(Attention<T>, Layer<T>, Layer<T>)> {
        let norm = self.norm_layer(&[c])?;
        let qkv_w = self.read_raw(&[c * 3, c])?;
        let qkv_b = self.read_raw(&[c * 3])?;
        let cc = (c as usize) * (c as usize);
        let c_usz = c as usize;
        let q = Layer {
            w: T::prepare_linear(self.upload_evaluated(&qkv_w[..cc], &[c, c])?)?,
            b: self.upload_evaluated(&qkv_b[..c_usz], &[c])?,
        };
        let kv = Layer {
            w: T::prepare_linear(self.upload_evaluated(&qkv_w[cc..], &[c * 2, c])?)?,
            b: self.upload_evaluated(&qkv_b[c_usz..], &[c * 2])?,
        };
        let placeholder = Layer {
            w: self.upload_evaluated(&[0.0], &[1])?,
            b: self.upload_evaluated(&[0.0], &[1])?,
        };
        let attn = Attention {
            norm,
            qkv: placeholder,
            out: self.linear_layer(&[c, c])?,
            q_scale: self.read(&[64])?,
            k_scale: self.read(&[64])?,
        };
        Ok((attn, q, kv))
    }
    fn feed(&mut self, c: i32) -> Result<Feed<T>> {
        Ok(Feed {
            norm: self.norm_layer(&[c])?,
            up: self.linear_layer(&[c * 4, c])?,
            down: self.linear_layer(&[c, c * 4])?,
        })
    }
    fn fusion(&mut self, c: i32) -> Result<Fusion<T>> {
        Ok(Fusion {
            attention: self.attention(c)?,
            feed: self.feed(c)?,
            merge: self.linear_layer(&[c, c * 2])?,
        })
    }
    fn decoder(&mut self, c: i32, out: i32) -> Result<Vec<Layer<T>>> {
        KERNELS
            .into_iter()
            .map(|k| {
                let w = T::prepare_conv2(self.read(&[c, out, k, 1])?, true)?;
                let b = self.read(&[out])?;
                Ok(Layer { w, b })
            })
            .collect()
    }
    fn skip_decoder(&mut self, c: i32, out: i32) -> Result<()> {
        for k in KERNELS {
            self.skip(&[c, out, k, 1])?;
            self.skip(&[out])?;
        }
        Ok(())
    }
}

impl<T: Tensor> Network<T> {
    /// The caller has already verified the artifact against the selected checkpoint.
    pub(super) fn load(path: &Path, device: T::Device, active: &impl Fn() -> bool) -> Result<Self> {
        let file = File::open(path)?;
        // The only accepted files are the hash-verified model artifacts.
        // The outer ZIP offset, prefix, depth and channel count differ.
        let (offset, prefix, c, depth, tensors) = match file.metadata()?.len() {
            bytes if bytes == mixless_protocol::DEFORMER_M.max_size => {
                (66_326, "deformer_v1-1", 768, 12, 517)
            }
            bytes if bytes == mixless_protocol::DEFORMER_S.max_size => {
                (49_494, "deformer_v1-1_s", 512, 6, 385)
            }
            _ => return Err(invalid()),
        };
        let mut r = Reader::<T> {
            file: BufReader::new(file),
            device: &device,
            active,
            index: 0,
            prefix,
        };
        r.file.seek(SeekFrom::Start(offset))?;
        let encoders = [r.encoder(4, 256)?, r.encoder(256, c)?];
        let embed = r.read(&[12, 1, 1, c])?.reshape(&[1, 12, 1, c])?;
        let scale = r.read_heads(&[12, 1, 1, c])?;
        let shift = r.read_heads(&[12, 1, 1, c])?;
        let expand = r.linear_layer(&[12 * c, c])?;
        let mut blocks = Vec::with_capacity(depth);
        let mut split_final = None;
        for idx in 0..depth {
            let time = r.attention(c)?;
            let freq = if idx + 1 == depth {
                let (attn, q, kv) = r.final_freq_attention(c)?;
                split_final = Some((q, kv));
                attn
            } else {
                r.attention(c)?
            };
            let feed = r.feed(c)?;
            blocks.push(Block { time, freq, feed });
        }
        let (final_q, final_kv) = split_final.ok_or_else(invalid)?;
        let contract = r.linear_layer(&[c, c])?;
        let fusions = [r.fusion(c)?, r.fusion(256)?];
        let shared = r.decoder(c, 256)?;
        let mut decoders = Vec::with_capacity(HEADS.len());
        for head in 0..12 {
            if HEADS.contains(&head) {
                decoders.push(r.decoder(256, 4)?);
            } else {
                r.skip_decoder(256, 4)?;
            }
        }
        if r.index != tensors {
            return Err(invalid());
        }
        let final_freq = FinalFreq {
            q: final_q,
            kv: final_kv,
            rot_q: Rotary::for_streams(&device, &HEADS, 186)?,
        };
        Ok(Self {
            time: Rotary::new(&device, 12, 174)?,
            freq: Rotary::new(&device, 12, 186)?,
            pair: Rotary::new(&device, 2, 174)?,
            encoders,
            embed,
            scale,
            shift,
            expand,
            blocks,
            final_freq,
            contract,
            fusions,
            shared,
            decoders,
            device,
        })
    }
}

impl<T: Tensor> Rotary<T> {
    fn new(device: &T::Device, streams: i32, tokens: i32) -> Result<Self> {
        let all: Vec<usize> = (0..streams as usize).collect();
        Self::for_streams(device, &all, tokens)
    }

    fn for_streams(device: &T::Device, streams: &[usize], tokens: i32) -> Result<Self> {
        let count = (streams.len() as i32) * tokens;
        let mut cosine = Vec::with_capacity(count as usize * 32);
        let mut sine = Vec::with_capacity(cosine.capacity());
        for &stream in streams {
            for tok in 0..tokens {
                let index = stream as i32 * tokens + tok;
                for position in [index, tok] {
                    for i in 0..16 {
                        let phase = position as f32 * 10_000_f32.powf(i as f32 / 16.).recip();
                        let (sin, cos) = phase.sin_cos();
                        cosine.push(cos);
                        sine.push(sin);
                    }
                }
            }
        }
        let shape = [count, 32];
        let cos = T::upload(device, &cosine, &shape)?;
        let sin = T::upload(device, &sine, &shape)?;
        cos.eval(true)?;
        sin.eval(true)?;
        Ok(Self { cos, sin })
    }
}
