//! Admit whole recordings before allocating PCM or loading model sessions.
#[cfg(stems_ort)]
pub(super) mod pressure;
use crate::StemModel;
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Duration;

const GIB: u64 = 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Pressure {
    Normal,
    Warning,
    Critical,
    Unknown,
}

#[derive(Clone, Copy, Debug)]
struct Snapshot {
    total: Option<u64>,
    available: Option<u64>,
    pressure: Pressure,
}

fn supported(cpus: usize, total: Option<u64>, metal: bool) -> bool {
    metal && cpus >= 6 && total.is_some_and(|n| n >= 8 * GIB)
}

fn platform() -> (usize, bool) {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let metal = crate::runtime::has_metal_runtime();
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    let metal = false;
    (
        std::thread::available_parallelism().map_or(1, usize::from),
        metal,
    )
}

/// A stable hardware and runtime check for Preferences. Available memory
/// is sampled separately at selection and before admitting each song.
pub fn six_stems_supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let (cpus, metal) = platform();
        supported(
            cpus,
            mixless_protocol::BackgroundWorkers::memory_bytes(),
            metal,
        )
    })
}

impl Snapshot {
    fn headroom(self) -> u64 {
        (self.total.unwrap_or(8 * GIB) / 8).clamp(GIB / 2, 8 * GIB)
    }
    fn bytes(self, seconds: f32) -> u64 {
        // Model/activation reserve plus source PCM (up to 192 kHz), resampled
        // mixture, four lanes and encoding/verification scratch. Reserve future
        // allocations as well as the memory already visible in VM statistics.
        let fixed = (self.total.unwrap_or(8 * GIB) / 2).clamp(GIB, 4 * GIB);
        fixed.saturating_add(
            (f64::from(seconds.max(0.)) * (192000. * 8. + 44100. * 8. * 7.)).ceil() as u64,
        )
    }
}

impl Snapshot {
    fn deformer_bytes(self, model: StemModel, seconds: f32) -> u64 {
        // Peak process footprints reached 6.30 GB on M and 4.74 GB on S
        // in short runs. Cover these peaks before counting full-track PCM
        // and the system reserve. See DEFORMER.md for the measurements.
        let fixed = match model {
            StemModel::DeFormerM => 6 * GIB,
            StemModel::DeFormerS => 9 * GIB / 2,
            StemModel::Four => return self.bytes(seconds),
        };
        let pcm = (f64::from(seconds.max(0.)) * (192_000. * 8. + 44_100. * 8. * 10.)).ceil() as u64;
        fixed.saturating_add(pcm)
    }

    fn choose(self, cpus: usize, metal: bool, seconds: f32) -> StemModel {
        let total = self.total.unwrap_or_default();
        if !supported(cpus, self.total, metal)
            || self.pressure == Pressure::Critical
            || !seconds.is_finite()
        {
            return StemModel::Four;
        }
        let fits = |model| {
            self.available.is_some_and(|available| {
                let budget = available.min(total).saturating_sub(self.headroom());
                self.deformer_bytes(model, seconds) <= budget
            })
        };
        if cpus >= 10
            && total >= 16 * GIB
            && self.pressure == Pressure::Normal
            && fits(StemModel::DeFormerM)
        {
            StemModel::DeFormerM
        } else if fits(StemModel::DeFormerS) {
            StemModel::DeFormerS
        } else {
            StemModel::Four
        }
    }
}

/// Evaluate actual system pressure as well as the machine's capability.
/// This does not open a checkpoint or configure inference providers.
pub fn recommendation(seconds: f32) -> StemModel {
    let (cpus, metal) = platform();
    snapshot().choose(cpus, metal, seconds)
}

pub(super) fn check_model(model: StemModel, seconds: f32) -> crate::Result<()> {
    if model.six() {
        let allowed = recommendation(seconds);
        if allowed == StemModel::Four
            || (model == StemModel::DeFormerM && allowed == StemModel::DeFormerS)
        {
            return Err(crate::Error::Capacity(allowed));
        }
    }
    Ok(())
}

#[derive(Default)]
struct State {
    jobs: usize,
    bytes: u64,
}

struct Budget {
    capacity: usize,
    state: Mutex<State>,
    changed: Condvar,
}

pub(super) struct Permit<'a> {
    budget: &'a Budget,
    bytes: u64,
}

impl Budget {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
        }
    }

    fn admits(&self, state: &State, sample: Snapshot, bytes: u64) -> bool {
        let capacity = match sample.pressure {
            Pressure::Critical => 0,
            Pressure::Normal if sample.total.is_some() && sample.available.is_some() => {
                self.capacity
            }
            _ => 1,
        };
        state.jobs < capacity
            && sample.available.map_or(state.jobs == 0, |available| {
                state.bytes.saturating_add(bytes) <= available.saturating_sub(sample.headroom())
            })
    }

    #[cfg(test)]
    fn acquire(
        &self,
        seconds: f32,
        sample: impl Fn() -> Snapshot,
        active: &impl Fn() -> bool,
        waiting: impl FnMut(),
    ) -> crate::Result<Permit<'_>> {
        self.acquire_model(StemModel::Four, seconds, sample, active, waiting)
    }

    fn acquire_model(
        &self,
        model: StemModel,
        seconds: f32,
        sample: impl Fn() -> Snapshot,
        active: &impl Fn() -> bool,
        mut waiting: impl FnMut(),
    ) -> crate::Result<Permit<'_>> {
        loop {
            if !active() {
                return Err(crate::Error::Cancelled);
            }
            let snapshot = sample();
            let bytes = snapshot.deformer_bytes(model, seconds);
            if model.six() {
                let allowed = snapshot.choose(usize::MAX, true, seconds);
                if allowed == StemModel::Four
                    || (model == StemModel::DeFormerM && allowed == StemModel::DeFormerS)
                {
                    return Err(crate::Error::Capacity(allowed));
                }
            }
            if snapshot
                .total
                .is_some_and(|total| bytes > total.saturating_sub(snapshot.headroom()))
            {
                return Err(crate::Error::Model(
                    "This track needs more memory for stem separation than this system can reserve"
                        .into(),
                ));
            }
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if self.admits(&state, snapshot, bytes) {
                state.jobs += 1;
                state.bytes += bytes;
                tracing::debug!(jobs = state.jobs, capacity = self.capacity, reserved_bytes = state.bytes, available_bytes = ?snapshot.available, "Stem resource admission");
                return Ok(Permit {
                    budget: self,
                    bytes,
                });
            }
            drop(state);
            // Session destruction must not run under the admission mutex.
            waiting();
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            drop(
                self.changed
                    .wait_timeout(state, Duration::from_millis(250))
                    .unwrap_or_else(|p| p.into_inner()),
            );
        }
    }
}

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut state = self.budget.state.lock().unwrap_or_else(|p| p.into_inner());
        state.jobs -= 1;
        state.bytes -= self.bytes;
        self.budget.changed.notify_all();
    }
}

pub(super) fn acquire(
    model: StemModel,
    seconds: f32,
    active: &impl Fn() -> bool,
    waiting: impl FnMut(),
) -> crate::Result<Permit<'static>> {
    static BUDGET: OnceLock<Budget> = OnceLock::new();
    BUDGET
        .get_or_init(|| Budget::new(mixless_protocol::BackgroundWorkers::detected().stems))
        .acquire_model(model, seconds, snapshot, active, waiting)
}

fn snapshot() -> Snapshot {
    let total = mixless_protocol::BackgroundWorkers::memory_bytes();
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    {
        static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
        unsafe extern "C" {
            fn mach_host_self() -> libc::mach_port_t;
        }
        // Retain one process-wide host port rather than leaking a send right
        // on each sample. A zeroed statistics structure contains only integers.
        let host = *HOST.get_or_init(|| unsafe { mach_host_self() });
        let mut stats: libc::vm_statistics64_data_t = unsafe { std::mem::zeroed() };
        let mut count = libc::HOST_VM_INFO64_COUNT;
        let status = unsafe {
            libc::host_statistics64(
                host,
                libc::HOST_VM_INFO64,
                (&mut stats as *mut libc::vm_statistics64_data_t).cast(),
                &mut count,
            )
        };
        // Speculative pages are included in free_count, and purgeable pages
        // overlap inactive memory: neither is added again.
        let available = (status == libc::KERN_SUCCESS && count >= 3).then(|| {
            (u64::from(stats.free_count) + u64::from(stats.inactive_count))
                .saturating_mul(unsafe { libc::vm_page_size } as u64)
        });
        let mut pressure = 0u32;
        let mut size = std::mem::size_of_val(&pressure);
        let status = unsafe {
            libc::sysctlbyname(
                c"kern.memorystatus_vm_pressure_level".as_ptr(),
                (&mut pressure as *mut u32).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        let pressure = match (status, pressure) {
            (0, 1) => Pressure::Normal,
            (0, 2) => Pressure::Warning,
            (0, 4) => Pressure::Critical,
            _ => Pressure::Unknown,
        };
        return Snapshot {
            total,
            available,
            pressure,
        };
    }
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    Snapshot {
        total,
        available: None,
        pressure: Pressure::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn roomy() -> Snapshot {
        Snapshot {
            total: Some(64 * GIB),
            available: Some(48 * GIB),
            pressure: Pressure::Normal,
        }
    }

    #[test]
    fn hardware_support_is_independent_of_temporary_pressure() {
        assert!(!supported(18, Some(64 * GIB), false));
        assert!(!supported(4, Some(16 * GIB), true));
        assert!(!supported(8, Some(4 * GIB), true));
        assert!(!supported(8, None, true));
        assert!(supported(6, Some(8 * GIB), true));
        let mut s = roomy();
        s.pressure = Pressure::Critical;
        assert!(supported(8, s.total, true));
        assert_eq!(s.choose(8, true, 120.), StemModel::Four);
    }

    #[test]
    fn choice_accounts_for_compute_memory_pressure_and_song_length() {
        use StemModel::*;
        let mut vm = roomy();
        assert_eq!(vm.choose(12, true, 240.), DeFormerM);
        assert_eq!(vm.choose(8, true, 240.), DeFormerS);
        assert_eq!(vm.choose(4, true, 240.), Four);
        assert_eq!(vm.choose(18, false, 240.), Four);
        vm.total = Some(16 * GIB);
        vm.available = Some(8 * GIB);
        assert_eq!(vm.choose(12, true, 60.), DeFormerS);
        vm.available = Some(9 * GIB);
        assert_eq!(vm.choose(12, true, 60.), DeFormerM);
        assert_eq!(vm.choose(12, true, 240.), DeFormerS);
        assert_eq!(vm.choose(12, true, 1200.), Four);
        vm.pressure = Pressure::Warning;
        assert_eq!(vm.choose(12, true, 60.), DeFormerS);
        vm.pressure = Pressure::Critical;
        assert_eq!(vm.choose(12, true, 60.), Four);
        vm.pressure = Pressure::Normal;
        vm.available = Some(6 * GIB);
        vm.total = Some(8 * GIB);
        assert_eq!(vm.choose(10, true, 180.), Four);
        vm.available = Some(7 * GIB);
        assert_eq!(vm.choose(10, true, 180.), DeFormerS);
        vm.available = None;
        assert_eq!(vm.choose(10, true, 180.), Four);
    }

    #[test]
    fn selection_and_admission_agree_at_each_six_stem_limit() {
        use StemModel::*;
        let budget = Budget::new(1);
        for (model, fallback, cpus, total, reserve, pressure) in [
            (DeFormerM, DeFormerS, 10, 16, 6 * GIB, Pressure::Normal),
            (DeFormerS, Four, 6, 8, 9 * GIB / 2, Pressure::Normal),
            (DeFormerS, Four, 10, 16, 9 * GIB / 2, Pressure::Warning),
        ] {
            for seconds in [39, 240] {
                let bytes = reserve + seconds * 5_064_000;
                let seconds = seconds as f32;
                let minimum = total * GIB / 8 + bytes;
                let mut vm = Snapshot {
                    total: Some(total * GIB),
                    available: Some(minimum),
                    pressure,
                };
                assert_eq!(vm.choose(cpus, true, seconds), model);
                let permit = budget
                    .acquire_model(model, seconds, || vm, &|| true, || panic!("fits"))
                    .unwrap();
                assert_eq!(permit.bytes, bytes);
                drop(permit);

                vm.available = Some(minimum - 1);
                assert_eq!(vm.choose(cpus, true, seconds), fallback);
                let result = budget.acquire_model(
                    model,
                    seconds,
                    || vm,
                    &|| true,
                    || panic!("switch before loading the model"),
                );
                assert!(matches!(result, Err(crate::Error::Capacity(m)) if m == fallback));
                assert_eq!(budget.state.lock().unwrap().bytes, 0);
            }
        }
    }

    #[test]
    fn memory_pressure_and_reserved_allocations_bound_parallel_jobs() {
        let budget = Budget::new(4);
        let sample = roomy();
        let permits: Vec<_> = (0..4)
            .map(|_| {
                budget
                    .acquire(240., roomy, &|| true, || panic!("enough resources"))
                    .unwrap()
            })
            .collect();
        let state = budget.state.lock().unwrap();
        assert!(!budget.admits(&state, sample, sample.bytes(240.)));
        assert!(!budget.admits(
            &state,
            Snapshot {
                pressure: Pressure::Warning,
                ..sample
            },
            1
        ));
        drop(state);
        drop(permits);
        let state = budget.state.lock().unwrap();
        assert_eq!((state.jobs, state.bytes), (0, 0));
        assert!(!budget.admits(
            &state,
            Snapshot {
                pressure: Pressure::Critical,
                ..sample
            },
            1
        ));
        assert!(!budget.admits(
            &state,
            Snapshot {
                available: Some(sample.headroom()),
                ..sample
            },
            1
        ));
        assert!(budget.admits(
            &state,
            Snapshot {
                pressure: Pressure::Warning,
                ..sample
            },
            sample.bytes(240.)
        ));
    }

    #[test]
    fn pressure_recovery_and_cancellation_do_not_leak_reservations() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let budget = Budget::new(4);
        let recovered = AtomicBool::new(false);
        let permit = budget
            .acquire(
                240.,
                || Snapshot {
                    pressure: if recovered.load(Ordering::Relaxed) {
                        Pressure::Normal
                    } else {
                        Pressure::Critical
                    },
                    ..roomy()
                },
                &|| true,
                || {
                    recovered.store(true, Ordering::Relaxed);
                },
            )
            .unwrap();
        drop(permit);
        let active = AtomicBool::new(true);
        assert!(budget
            .acquire(
                240.,
                || Snapshot {
                    pressure: Pressure::Critical,
                    ..roomy()
                },
                &|| active.load(Ordering::Relaxed),
                || active.store(false, Ordering::Relaxed)
            )
            .is_err());
        assert_eq!(budget.state.lock().unwrap().jobs, 0);
        let sample = Snapshot {
            available: None,
            pressure: Pressure::Unknown,
            total: None,
        };
        let first = budget
            .acquire(240., || sample, &|| true, || panic!("single fallback"))
            .unwrap();
        assert!(!budget.admits(&budget.state.lock().unwrap(), sample, sample.bytes(240.)));
        assert!(!budget.admits(
            &budget.state.lock().unwrap(),
            Snapshot {
                total: None,
                ..roomy()
            },
            1
        ));
        drop(first);
    }

    #[test]
    fn an_impossible_recording_fails_instead_of_waiting_forever() {
        let budget = Budget::new(1);
        let sample = Snapshot {
            total: Some(8 * GIB),
            available: Some(8 * GIB),
            pressure: Pressure::Normal,
        };
        assert!(matches!(
            budget.acquire(
                1200.,
                || sample,
                &|| true,
                || panic!("cannot recover enough RAM")
            ),
            Err(crate::Error::Model(_))
        ));
        assert!(matches!(
            budget.acquire(1200., || sample, &|| false, || {}),
            Err(crate::Error::Cancelled)
        ));
        assert_eq!(budget.state.lock().unwrap().jobs, 0);
    }
}
