//! Process memory can rise while the MLX peak stays flat. Sample the current
//! process on the separator thread between tiles, outside the audio callback.
use super::{failed, Device};
use crate::{Error, Result};
use std::{cell::Cell, mem::MaybeUninit, time::Duration};

const MIB: u64 = 1 << 20;
const RECOVERY_MARGIN: u64 = 256 * MIB;
const RETRIES: usize = 100;
const INTERVAL: Duration = Duration::from_millis(10);

fn current() -> Option<u64> {
    let mut usage = MaybeUninit::<libc::rusage_info_v0>::uninit();
    // SAFETY: the V0 flavor writes a complete rusage_info_v0 to the supplied
    // buffer on success. Only query the current process.
    unsafe {
        let status = libc::proc_pid_rusage(
            libc::getpid(),
            libc::RUSAGE_INFO_V0,
            usage.as_mut_ptr().cast(),
        );
        (status == 0).then(|| usage.assume_init().ri_phys_footprint)
    }
}

// A window starts with resident weights, cached buffers and the song's PCM.
// Limit additional growth, leaving room for work still in flight. See
// DEFORMER.md for the cold and warm measurements. Only the benchmark uses f32.
fn growth(small: bool, full_precision: bool) -> u64 {
    let bytes = if small { 2560 * MIB } else { 3584 * MIB };
    if full_precision {
        bytes * 2
    } else {
        bytes
    }
}

impl Device {
    pub(in crate::deformer) fn guarded<T>(
        &self,
        small: bool,
        active: &dyn Fn() -> bool,
        run: impl FnOnce(&dyn Fn() -> bool) -> Result<T>,
    ) -> Result<T> {
        let Some(start) = current() else {
            // The separate OS pressure monitor still applies.
            return run(active);
        };
        let limit = start.saturating_add(growth(small, self.full_precision()));
        let failure = Cell::new(None);
        let result = run(&|| {
            if !active() {
                return false;
            }
            match check_growth(
                limit,
                active,
                current,
                || self.drain(),
                || std::thread::sleep(INTERVAL),
            ) {
                Ok(()) => true,
                Err(error) => {
                    failure.set(Some(error));
                    false
                }
            }
        });
        match (result, failure.into_inner()) {
            (Err(Error::Cancelled), Some(error)) if active() => Err(error),
            (result, _) => result,
        }
    }

    fn drain(&self) -> Result<()> {
        // SAFETY: the graph is still alive on its owning thread. Drain queued
        // commands before asking MLX to return unused buffers to the OS.
        unsafe {
            if (self.api.synchronize)(self.stream) != 0 || (self.api.clear_cache)() != 0 {
                return Err(failed());
            }
        }
        Ok(())
    }
}

fn check_growth(
    limit: u64,
    active: &dyn Fn() -> bool,
    read: impl Fn() -> Option<u64>,
    drain: impl FnOnce() -> Result<()>,
    wait: impl Fn(),
) -> Result<()> {
    if read().is_none_or(|bytes| bytes <= limit) {
        return Ok(());
    }
    tracing::debug!(limit, "Pausing DeFormer while process memory recovers");
    drain()?;
    let resume = limit.saturating_sub(RECOVERY_MARGIN);
    for attempt in 0..=RETRIES {
        if !active() {
            return Err(Error::Cancelled);
        }
        if read().is_some_and(|bytes| bytes <= resume) {
            return Ok(());
        }
        if attempt < RETRIES {
            wait();
        }
    }
    // The existing worker maps an accelerator failure to S on M and four
    // stems on S. A user cancellation takes precedence over that retry.
    Err(Error::Accelerator(
        "Memory use stayed high after draining Metal".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_growth_drains_once_and_waits_for_margin() {
        let limit = 1550 * MIB + growth(true, false);
        // Physical footprint samples from a four-second S window. The
        // independent MLX high-water counter stayed at 1.71 GB.
        for bytes in [Some(4_273_144_792), Some(limit), None] {
            check_growth(
                limit,
                &|| true,
                || bytes,
                || panic!("no drain"),
                || panic!("no wait"),
            )
            .unwrap();
        }
        let tries = Cell::new(0);
        let drained = Cell::new(false);
        check_growth(
            limit,
            &|| true,
            || {
                if !drained.get() {
                    Some(4_420_715_480)
                } else {
                    Some([limit + 1, limit - 1, limit - RECOVERY_MARGIN][tries.get()])
                }
            },
            || {
                assert!(!drained.replace(true));
                Ok(())
            },
            || tries.set(tries.get() + 1),
        )
        .unwrap();
        assert_eq!(tries.get(), 2);
    }

    #[test]
    fn persistent_growth_cannot_stall_the_queue_or_override_cancellation() {
        for small in [true, false] {
            let limit = growth(small, false);
            let attempts = Cell::new(0);
            let result = check_growth(
                limit,
                &|| true,
                || Some(limit + 1),
                || Ok(()),
                || attempts.set(attempts.get() + 1),
            );
            assert_eq!(attempts.get(), RETRIES);
            let error = crate::deformer::classify(result.unwrap_err(), small);
            let next = if small {
                crate::StemModel::Four
            } else {
                crate::StemModel::DeFormerS
            };
            assert!(matches!(error, Error::Capacity(to) if to==next));
            let cancelled = Cell::new(false);
            assert!(matches!(
                check_growth(
                    limit,
                    &|| !cancelled.get(),
                    || Some(limit + 1),
                    || Ok(()),
                    || cancelled.set(true),
                ),
                Err(Error::Cancelled)
            ));
        }
    }
}
