//! The DeFormer-M waveform boundary is stereo, orthonormal, rectangular,
//! with a centered FFT. The overlap-add between network windows lives in
//! separation.rs. Evidence uses a distinct, shorter Hann transform.
use crate::{check, Error, Result};
#[cfg(not(target_os = "macos"))]
use rustfft::{num_complex::Complex32, Fft, FftPlanner};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};

pub(super) const FRAMES: usize = 4 * 44100;
const FFT: usize = 4096;
const HALF: usize = FFT / 2;
const HOP: usize = 1024;
const BINS: usize = HALF + 1;
const STEPS: usize = 174;
const PADDED: usize = (STEPS - 1) * HOP;
const SCALE: f32 = 1. / 64.;
pub(super) const SPECTRUM: usize = BINS * STEPS * 4;

#[inline]
pub(crate) fn all_finite(data: &[f32]) -> bool {
    crate::spectral::all_finite(data)
}

#[cfg(target_os = "macos")]
pub(super) mod vdsp {
    use std::ffi::c_void;
    use std::sync::OnceLock;

    #[repr(C)]
    pub(crate) struct DspSplitComplex {
        pub(crate) realp: *mut f32,
        pub(crate) imagp: *mut f32,
    }

    const FFT_RADIX2: i32 = 0;
    pub(crate) const FFT_FORWARD: i32 = 1;
    pub(crate) const FFT_INVERSE: i32 = -1;

    extern "C" {
        fn vDSP_create_fftsetup(log2n: usize, radix: i32) -> *mut c_void;
        pub(crate) fn vDSP_fft_zip(
            setup: *mut c_void,
            io: *mut DspSplitComplex,
            stride: isize,
            log2n: usize,
            direction: i32,
        );
    }

    struct Setup(*mut c_void);
    // SAFETY: Apple Accelerate documents `FFTSetup` as immutable and thread-safe
    // for concurrent `vDSP_fft_zip` calls.
    unsafe impl Send for Setup {}
    unsafe impl Sync for Setup {}

    pub(crate) fn setup_4096() -> *mut c_void {
        static SETUP: OnceLock<Setup> = OnceLock::new();
        SETUP
            .get_or_init(|| {
                // SAFETY: log2(4096) = 12, radix = kFFTRadix2 (0).
                let ptr = unsafe { vDSP_create_fftsetup(12, FFT_RADIX2) };
                assert!(!ptr.is_null(), "vDSP_create_fftsetup(12) failed");
                Setup(ptr)
            })
            .0
    }

    pub(crate) fn setup_2048() -> *mut c_void {
        static SETUP: OnceLock<Setup> = OnceLock::new();
        SETUP
            .get_or_init(|| {
                // SAFETY: log2(2048) = 11, radix = kFFTRadix2 (0).
                let ptr = unsafe { vDSP_create_fftsetup(11, FFT_RADIX2) };
                assert!(!ptr.is_null(), "vDSP_create_fftsetup(11) failed");
                Setup(ptr)
            })
            .0
    }
}

struct WorkBuf {
    #[cfg(target_os = "macos")]
    re: Vec<f32>,
    #[cfg(target_os = "macos")]
    im: Vec<f32>,
    #[cfg(not(target_os = "macos"))]
    work: Vec<Complex32>,
    #[cfg(not(target_os = "macos"))]
    scratch: Vec<Complex32>,
}

impl WorkBuf {
    fn new(#[cfg(not(target_os = "macos"))] scratch_len: usize) -> Self {
        Self {
            #[cfg(target_os = "macos")]
            re: vec![0.0; FFT],
            #[cfg(target_os = "macos")]
            im: vec![0.0; FFT],
            #[cfg(not(target_os = "macos"))]
            work: vec![Complex32::default(); FFT],
            #[cfg(not(target_os = "macos"))]
            scratch: vec![Complex32::default(); scratch_len],
        }
    }
}

struct SynthWorker {
    tx: Option<mpsc::SyncSender<usize>>,
    rx: mpsc::Receiver<Result<Vec<f32>>>,
    handle: Option<JoinHandle<()>>,
}

impl Drop for SynthWorker {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

pub(super) struct Framer {
    #[cfg(not(target_os = "macos"))]
    forward: Arc<dyn Fft<f32>>,
    #[cfg(not(target_os = "macos"))]
    inverse: Arc<dyn Fft<f32>>,
    buf: WorkBuf,
    normalization: Arc<Vec<f32>>,
    workers: Vec<SynthWorker>,
}

impl Framer {
    pub(super) fn new() -> Self {
        #[cfg(not(target_os = "macos"))]
        let (forward, inverse, scratch_len) = {
            let mut planner = FftPlanner::new();
            let fwd = planner.plan_fft_forward(FFT);
            let inv = planner.plan_fft_inverse(FFT);
            let sl = fwd
                .get_inplace_scratch_len()
                .max(inv.get_inplace_scratch_len());
            (fwd, inv, sl)
        };
        let mut norm = vec![0.; FRAMES];
        for j in 0..STEPS {
            for weight in &mut norm[(j * HOP).saturating_sub(HALF)..(j * HOP + HALF).min(FRAMES)] {
                *weight += 1.;
            }
        }
        for w in &mut norm {
            *w = SCALE / *w;
        }
        let normalization = Arc::new(norm);

        let mut workers = Vec::with_capacity(5);
        for idx in 1..6 {
            let (job_tx, job_rx) = mpsc::sync_channel::<usize>(1);
            let (res_tx, res_rx) = mpsc::sync_channel::<Result<Vec<f32>>>(1);
            let norm_ref = Arc::clone(&normalization);
            #[cfg(not(target_os = "macos"))]
            let inv_ref = Arc::clone(&inverse);
            let mut wbuf = WorkBuf::new(
                #[cfg(not(target_os = "macos"))]
                scratch_len,
            );
            let handle = thread::Builder::new()
                .name(format!("deformer-istft-{idx}"))
                .spawn(move || {
                    crate::priority::background();
                    while let Ok(spec_addr) = job_rx.recv() {
                        // SAFETY: `synthesize_six` blocks until every worker replies on `res_rx`
                        // before returning, so the `spec` slice outlives this borrow.
                        let spec = unsafe {
                            std::slice::from_raw_parts(spec_addr as *const f32, SPECTRUM)
                        };
                        let out = Self::synthesize_checked(
                            #[cfg(not(target_os = "macos"))]
                            inv_ref.as_ref(),
                            &norm_ref,
                            spec,
                            false,
                            &mut wbuf,
                            &|| true,
                        );
                        if res_tx.send(out).is_err() {
                            break;
                        }
                    }
                })
                .expect("spawn deformer iSTFT worker");
            workers.push(SynthWorker {
                tx: Some(job_tx),
                rx: res_rx,
                handle: Some(handle),
            });
        }

        Self {
            #[cfg(not(target_os = "macos"))]
            forward,
            #[cfg(not(target_os = "macos"))]
            inverse,
            buf: WorkBuf::new(
                #[cfg(not(target_os = "macos"))]
                scratch_len,
            ),
            normalization,
            workers,
        }
    }

    pub(super) fn analyze(
        &mut self,
        audio: &[f32],
        active: &impl Fn() -> bool,
    ) -> Result<Vec<f32>> {
        if audio.len() > FRAMES * 2 || !audio.len().is_multiple_of(2) {
            return Err(Error::Model("Invalid stereo window".into()));
        }
        let mut spec = vec![0.; SPECTRUM];
        let half_scale = 0.5 * SCALE;
        let frames = audio.len() / 2;
        #[cfg(target_os = "macos")]
        let setup = vdsp::setup_4096();

        for j in 0..STEPS {
            check(active)?;
            #[cfg(target_os = "macos")]
            {
                let re = &mut self.buf.re;
                let im = &mut self.buf.im;
                for i in 0..FFT {
                    let mut frame = (j * HOP + i).abs_diff(HALF);
                    if frame >= PADDED {
                        frame = 2 * PADDED - 2 - frame;
                    }
                    if frame < frames {
                        re[i] = audio[frame * 2];
                        im[i] = audio[frame * 2 + 1];
                    } else {
                        re[i] = 0.0;
                        im[i] = 0.0;
                    }
                }
                let mut split = vdsp::DspSplitComplex {
                    realp: re.as_mut_ptr(),
                    imagp: im.as_mut_ptr(),
                };
                // SAFETY: `setup` is valid for log2(4096)=12 and `re`/`im` have 4096 f32s.
                unsafe {
                    vdsp::vDSP_fft_zip(setup, &mut split, 1, 12, vdsp::FFT_FORWARD);
                }

                let pos0 = j * 4;
                spec[pos0] = re[0] * SCALE;
                spec[pos0 + 1] = 0.0;
                spec[pos0 + 2] = im[0] * SCALE;
                spec[pos0 + 3] = 0.0;

                let posh = (HALF * STEPS + j) * 4;
                spec[posh] = re[HALF] * SCALE;
                spec[posh + 1] = 0.0;
                spec[posh + 2] = im[HALF] * SCALE;
                spec[posh + 3] = 0.0;

                for k in 1..HALF {
                    let ar = re[k];
                    let ai = im[k];
                    let br = re[FFT - k];
                    let bi = im[FFT - k];
                    let pos = (k * STEPS + j) * 4;
                    spec[pos] = (ar + br) * half_scale;
                    spec[pos + 1] = (ai - bi) * half_scale;
                    spec[pos + 2] = (ai + bi) * half_scale;
                    spec[pos + 3] = (br - ar) * half_scale;
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                for (i, z) in self.buf.work.iter_mut().enumerate() {
                    let mut frame = (j * HOP + i).abs_diff(HALF);
                    if frame >= PADDED {
                        frame = 2 * PADDED - 2 - frame;
                    }
                    if frame < frames {
                        *z = Complex32::new(audio[frame * 2], audio[frame * 2 + 1]);
                    } else {
                        *z = Complex32::default();
                    }
                }
                self.forward
                    .process_with_scratch(&mut self.buf.work, &mut self.buf.scratch);

                let z0 = self.buf.work[0];
                let pos0 = j * 4;
                spec[pos0] = z0.re * SCALE;
                spec[pos0 + 1] = 0.0;
                spec[pos0 + 2] = z0.im * SCALE;
                spec[pos0 + 3] = 0.0;

                let zh = self.buf.work[HALF];
                let posh = (HALF * STEPS + j) * 4;
                spec[posh] = zh.re * SCALE;
                spec[posh + 1] = 0.0;
                spec[posh + 2] = zh.im * SCALE;
                spec[posh + 3] = 0.0;

                for k in 1..HALF {
                    let a = self.buf.work[k];
                    let b = self.buf.work[FFT - k];
                    let pos = (k * STEPS + j) * 4;
                    spec[pos] = (a.re + b.re) * half_scale;
                    spec[pos + 1] = (a.im - b.im) * half_scale;
                    spec[pos + 2] = (a.im + b.im) * half_scale;
                    spec[pos + 3] = (b.re - a.re) * half_scale;
                }
            }
        }
        Ok(spec)
    }

    fn synthesize_checked(
        #[cfg(not(target_os = "macos"))] inverse: &dyn Fft<f32>,
        normalization: &[f32],
        spec: &[f32],
        check_finite: bool,
        buf: &mut WorkBuf,
        active: &impl Fn() -> bool,
    ) -> Result<Vec<f32>> {
        if spec.len() != SPECTRUM || (check_finite && !all_finite(spec)) {
            return Err(Error::Model("Invalid DeFormer-M spectrum".into()));
        }
        let mut audio = vec![0.; FRAMES * 2];
        #[cfg(target_os = "macos")]
        let setup = vdsp::setup_4096();

        for j in 0..STEPS {
            check(active)?;
            let begin = (j * HOP).saturating_sub(HALF);
            let end = (j * HOP + HALF).min(FRAMES);

            #[cfg(target_os = "macos")]
            {
                let re = &mut buf.re;
                let im = &mut buf.im;
                let pos0 = j * 4;
                re[0] = spec[pos0];
                im[0] = spec[pos0 + 2];
                let posh = (HALF * STEPS + j) * 4;
                re[HALF] = spec[posh];
                im[HALF] = spec[posh + 2];
                for k in 1..HALF {
                    let pos = (k * STEPS + j) * 4;
                    let lr = spec[pos];
                    let li = spec[pos + 1];
                    let rr = spec[pos + 2];
                    let ri = spec[pos + 3];
                    re[k] = lr - ri;
                    im[k] = li + rr;
                    re[FFT - k] = lr + ri;
                    im[FFT - k] = rr - li;
                }
                let mut split = vdsp::DspSplitComplex {
                    realp: re.as_mut_ptr(),
                    imagp: im.as_mut_ptr(),
                };
                // SAFETY: `setup` is valid for log2(4096)=12 and `re`/`im` have 4096 f32s.
                unsafe {
                    vdsp::vDSP_fft_zip(setup, &mut split, 1, 12, vdsp::FFT_INVERSE);
                }
                let offset = (HALF as isize - (j * HOP) as isize + begin as isize) as usize;
                let len = end - begin;
                let dst = &mut audio[begin * 2..end * 2];
                let rp = &re[offset..offset + len];
                let ip = &im[offset..offset + len];
                #[cfg(target_arch = "aarch64")]
                // SAFETY: `rp`/`ip` have `len` elements and `dst` has `len * 2` elements.
                unsafe {
                    use std::arch::aarch64::*;
                    let quads = len / 4;
                    let dp = dst.as_mut_ptr();
                    let r_ptr = rp.as_ptr();
                    let i_ptr = ip.as_ptr();
                    for q in 0..quads {
                        let rv = vld1q_f32(r_ptr.add(q * 4));
                        let iv = vld1q_f32(i_ptr.add(q * 4));
                        let lo = vzip1q_f32(rv, iv);
                        let hi = vzip2q_f32(rv, iv);
                        let p0 = dp.add(q * 8);
                        let p1 = p0.add(4);
                        vst1q_f32(p0, vaddq_f32(vld1q_f32(p0), lo));
                        vst1q_f32(p1, vaddq_f32(vld1q_f32(p1), hi));
                    }
                    for k in quads * 4..len {
                        dst[k * 2] += rp[k];
                        dst[k * 2 + 1] += ip[k];
                    }
                }
                #[cfg(not(target_arch = "aarch64"))]
                for k in 0..len {
                    dst[k * 2] += rp[k];
                    dst[k * 2 + 1] += ip[k];
                }
            }
            #[cfg(not(target_os = "macos"))]
            {
                let work = &mut buf.work;
                let pos0 = j * 4;
                work[0] = Complex32::new(spec[pos0], spec[pos0 + 2]);
                let posh = (HALF * STEPS + j) * 4;
                work[HALF] = Complex32::new(spec[posh], spec[posh + 2]);
                for k in 1..HALF {
                    let pos = (k * STEPS + j) * 4;
                    let lr = spec[pos];
                    let li = spec[pos + 1];
                    let rr = spec[pos + 2];
                    let ri = spec[pos + 3];
                    work[k] = Complex32::new(lr - ri, li + rr);
                    work[FFT - k] = Complex32::new(lr + ri, rr - li);
                }
                inverse.process_with_scratch(work, &mut buf.scratch);
                let offset = HALF as isize - (j * HOP) as isize;
                for i in begin..end {
                    let z = work[(i as isize + offset) as usize];
                    audio[i * 2] += z.re;
                    audio[i * 2 + 1] += z.im;
                }
            }
        }
        for (sample, &scale) in audio.as_chunks_mut::<2>().0.iter_mut().zip(normalization) {
            sample[0] *= scale;
            sample[1] *= scale;
        }
        Ok(audio)
    }

    #[cfg(test)]
    pub(super) fn synthesize(
        &mut self,
        spec: &[f32],
        active: &impl Fn() -> bool,
    ) -> Result<Vec<f32>> {
        Self::synthesize_checked(
            #[cfg(not(target_os = "macos"))]
            self.inverse.as_ref(),
            &self.normalization,
            spec,
            true,
            &mut self.buf,
            active,
        )
    }

    /// Synthesize all six stems of a window in parallel on persistent workers.
    /// `Network::predict` has already validated finiteness across the joined output.
    pub(super) fn synthesize_six(&mut self, spectra: &[[f32; SPECTRUM]]) -> Result<Vec<Vec<f32>>> {
        if spectra.len() != 6 {
            return Err(Error::Model("Expected six DeFormer stem spectra".into()));
        }
        for (worker, spec) in self.workers.iter().zip(&spectra[1..]) {
            worker
                .tx
                .as_ref()
                .ok_or_else(|| Error::Model("Spectral synthesis worker stopped".into()))?
                .send(spec.as_ptr() as usize)
                .map_err(|_| Error::Model("Spectral synthesis worker stopped".into()))?;
        }
        let first = Self::synthesize_checked(
            #[cfg(not(target_os = "macos"))]
            self.inverse.as_ref(),
            &self.normalization,
            &spectra[0],
            false,
            &mut self.buf,
            &|| true,
        );
        let mut waves = Vec::with_capacity(6);
        let mut err = match first {
            Ok(w) => {
                waves.push(w);
                None
            }
            Err(e) => Some(e),
        };
        // Always drain all 5 worker replies before returning so `spectra` stays valid.
        for worker in &self.workers {
            match worker
                .rx
                .recv()
                .map_err(|_| Error::Model("Spectral synthesis worker panicked".into()))
                .and_then(|r| r)
            {
                Ok(w) => waves.push(w),
                Err(e) if err.is_none() => err = Some(e),
                Err(_) => {}
            }
        }
        if let Some(e) = err {
            return Err(e);
        }
        Ok(waves)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn orthonormal_rectangular_centered_stft_has_exact_layout_and_reflection() {
        let mut f = Framer::new();
        let mut input = vec![0.; FRAMES * 2];
        input[0] = 0.5;
        input[2] = 0.25;
        input[3] = 0.75;
        input[FRAMES * 2 - 1] = -0.8;
        let bins = f.analyze(&input, &|| true).unwrap();
        // At frame zero, sample one appears twice due to reflect padding.
        assert_eq!(bins[0], SCALE);
        assert_eq!(bins[2], SCALE * 1.5);
        assert_eq!(bins[(BINS - 1) * STEPS * 4], 0.);
        assert_eq!(bins[(BINS - 1) * STEPS * 4 + 2], -1.5 * SCALE);
        let y = f.synthesize(&bins, &|| true).unwrap();
        assert!(y.iter().zip(input).all(|(a, b)| (a - b).abs() < 1e-6));
    }
    #[test]
    fn stereo_roundtrip_preserves_gain_phase_and_both_ends() {
        let mut f = Framer::new();
        let speech: Vec<_> = (0..FRAMES * 2)
            .map(|i| (i as f32 * 0.123).sin() * 0.65)
            .collect();
        let x = f.analyze(&speech, &|| true).unwrap();
        let y = f.synthesize(&x, &|| true).unwrap();
        let peak = y
            .iter()
            .zip(speech)
            .map(|(x, y)| (x - y).abs())
            .fold(0., f32::max);
        assert!(peak < 1e-6, "{peak}");
        assert!(matches!(f.analyze(&[], &|| false), Err(Error::Cancelled)));
        for n in [0, 3, 109, FRAMES * 2 - 1] {
            let mut data = y.clone();
            data[n] = f32::NAN;
            assert!(!all_finite(&data));
        }
    }
}
