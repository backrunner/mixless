//! Worker-owned DeFormer inference. Only PCM spectra cross the channel.
mod cpu;
mod graph;
#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod mlx;
mod weights;

use crate::{check, session::Backend, worker::receive, Error, Result};
use graph::Network;
use std::{
    path::Path,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread::{self, JoinHandle},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum MlxPrecision {
    Half,
    FastInt8,
    Float,
}

enum Model {
    Cpu(Box<Network<cpu::Array>>),
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    Mlx(Box<Network<mlx::Array>>),
}

impl Model {
    fn load(
        path: &Path,
        small: bool,
        backend: Backend,
        precision: MlxPrecision,
        active: &impl Fn() -> bool,
    ) -> Result<Self> {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        if matches!(backend, Backend::Auto | Backend::Mlx) {
            let device = mlx::Device::open(precision, small).map_err(|error| {
                tracing::warn!(%error,"Cannot start the Metal device");
                Error::Capacity(crate::StemModel::Four)
            })?;
            return Network::load(path, device, active)
                .map(Box::new)
                .map(Self::Mlx);
        }
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        let _ = small;
        // The CPU reference backend is explicitly opt-in for diagnostics.
        // Falling back silently can take minutes per separation window.
        if precision == MlxPrecision::Float || !matches!(backend, Backend::Cpu) {
            return Err(Error::Capacity(crate::StemModel::Four));
        }
        check(active)?;
        Network::load(path, (), active).map(Box::new).map(Self::Cpu)
    }
    fn name(&self, small: bool) -> &'static str {
        match self {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Mlx(graph) => {
                if graph.device.full_precision() {
                    if small {
                        "deformer-s-mlx-f32"
                    } else {
                        "deformer-m-mlx-f32"
                    }
                } else if graph.device.fast_int8_active() {
                    if small {
                        "deformer-s-mlx-int8"
                    } else {
                        "deformer-m-mlx-int8"
                    }
                } else if small {
                    "deformer-s-mlx"
                } else {
                    "deformer-m-mlx"
                }
            }
            Self::Cpu(_) => {
                if small {
                    "deformer-s-cpu"
                } else {
                    "deformer-m-cpu"
                }
            }
        }
    }
    fn predict(&self, input: &[f32], small: bool, active: &impl Fn() -> bool) -> Result<Vec<f32>> {
        match self {
            #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
            Self::Mlx(m) => m
                .device
                .guarded(small, active, |allowed| m.predict(input, allowed)),
            Self::Cpu(m) => m.predict(input, active),
        }
        .map_err(|error| classify(error, small))
    }
}

fn classify(error: Error, small: bool) -> Error {
    if matches!(error, Error::Accelerator(_)) {
        let next = if small {
            crate::StemModel::Four
        } else {
            crate::StemModel::DeFormerS
        };
        tracing::warn!(%error,?next,"DeFormer accelerator failed");
        Error::Capacity(next)
    } else {
        error
    }
}

struct Window {
    input: Vec<f32>,
    cancel: Arc<AtomicBool>,
    reply: mpsc::SyncSender<(Result<Vec<f32>>, &'static str)>,
}

pub(super) struct PendingWindow {
    output: mpsc::Receiver<(Result<Vec<f32>>, &'static str)>,
    cancel: Arc<AtomicBool>,
    done: bool,
}

impl Drop for PendingWindow {
    fn drop(&mut self) {
        if !self.done {
            self.cancel.store(true, Ordering::Release);
        }
    }
}

pub(super) struct Separator {
    jobs: Option<mpsc::SyncSender<Window>>,
    thread: Option<JoinHandle<()>>,
    backend: &'static str,
}

impl Separator {
    pub(super) fn load(
        path: &Path,
        backend: Backend,
        precision: MlxPrecision,
        active: &impl Fn() -> bool,
    ) -> Result<Self> {
        check(active)?;
        let small = path
            .file_name()
            .is_some_and(|n| n == mixless_protocol::DEFORMER_S.name);
        let path = path.to_owned();
        // Capacity 2 allows pipelining the next window's spectrum while the
        // worker runs the current window on the GPU without blocking the caller.
        let (jobs, requests) = mpsc::sync_channel::<Window>(2);
        let (ready, output) = mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        let init_cancel = cancel.clone();
        let thread = thread::Builder::new()
            .name(if small { "deformer-s" } else { "deformer-m" }.into())
            .spawn(move || {
                crate::priority::background();
                let model = match Model::load(&path, small, backend, precision, &|| {
                    !init_cancel.load(Ordering::Acquire)
                }) {
                    Ok(m) => m,
                    Err(e) => {
                        let _ = ready.send(Err(classify(e, small)));
                        return;
                    }
                };
                if ready.send(Ok(model.name(small))).is_err() {
                    return;
                }
                for window in requests {
                    let active = || !window.cancel.load(Ordering::Acquire);
                    let result = model.predict(&window.input, small, &active);
                    let _ = window.reply.send((result, model.name(small)));
                }
            })?;
        let mut s = Self {
            jobs: Some(jobs),
            thread: Some(thread),
            backend: "",
        };
        s.backend = receive(&output, &cancel, active)??;
        check(active)?;
        Ok(s)
    }
    pub(super) fn backend(&self) -> &'static str {
        self.backend
    }
    pub(super) fn submit(
        &mut self,
        input: Vec<f32>,
        active: &impl Fn() -> bool,
    ) -> Result<PendingWindow> {
        check(active)?;
        let (reply, output) = mpsc::sync_channel(1);
        let cancel = Arc::new(AtomicBool::new(false));
        self.jobs
            .as_ref()
            .expect("worker lifetime")
            .send(Window {
                input,
                cancel: cancel.clone(),
                reply,
            })
            .map_err(|_| Error::Model("DeFormer worker stopped".into()))?;
        Ok(PendingWindow {
            output,
            cancel,
            done: false,
        })
    }

    pub(super) fn finish(
        &mut self,
        mut pending: PendingWindow,
        active: &impl Fn() -> bool,
    ) -> Result<Vec<f32>> {
        let (y, backend) = receive(&pending.output, &pending.cancel, active)?;
        pending.done = true;
        self.backend = backend;
        if pending.cancel.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        check(active)?;
        y
    }

    #[cfg(test)]
    pub(super) fn run(&mut self, input: Vec<f32>, active: &impl Fn() -> bool) -> Result<Vec<f32>> {
        let pending = self.submit(input, active)?;
        self.finish(pending, active)
    }
}

impl Drop for Separator {
    fn drop(&mut self) {
        self.jobs.take();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "Requires verified DeFormer-M and Basic Pitch in MIXLESS_MODEL_DIR/six"]
    fn native_deformer_m_recovers_after_cancellation() {
        checkpoint(crate::StemModel::DeFormerM);
    }

    #[test]
    #[ignore = "Requires verified DeFormer-S and Basic Pitch in MIXLESS_MODEL_DIR/six"]
    fn native_deformer_s_recovers_after_cancellation() {
        checkpoint(crate::StemModel::DeFormerS);
    }

    fn checkpoint(model: crate::StemModel) {
        let dir = std::env::var_os("MIXLESS_MODEL_DIR").unwrap();
        let paths = crate::models::ensure_deformer(
            model,
            &Path::new(&dir).join("six"),
            None,
            false,
            &mut |_| {},
            &|| true,
        )
        .unwrap();
        let start = std::time::Instant::now();
        let mut runner = Separator::load(
            &paths.separators[0],
            Backend::environment().unwrap(),
            MlxPrecision::Half,
            &|| true,
        )
        .unwrap();
        eprintln!("loaded {} in {:?}", runner.backend(), start.elapsed());
        let x: Vec<_> = (0..2049 * 174 * 4)
            .map(|i| (i as f32 * 0.73).sin() * 0.01)
            .collect();
        // Let the worker accept a window, then cancel it during evaluation.
        // The following job must be able to reuse the same device and weights.
        let stop = std::time::Instant::now() + std::time::Duration::from_millis(50);
        let result = runner.run(x.clone(), &|| std::time::Instant::now() < stop);
        assert!(matches!(result, Err(Error::Cancelled)));
        let y = runner.run(x, &|| true).unwrap();
        eprintln!("ran in {:?}", start.elapsed());
        assert_eq!(y.len(), 2049 * 174 * 4 * 6);
        assert!(y.iter().all(|s| s.is_finite()));
        assert!(y.iter().any(|s| s.abs() > 1e-7));
    }
}
