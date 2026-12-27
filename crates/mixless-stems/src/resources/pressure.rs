//! While separating a long recording the OS can reclaim our admission
//! headroom. React to pressure, not a second allocation of the same graph.
use super::{snapshot, Pressure};
use crate::{Error, Result, StemModel};
use std::{
    cell::Cell,
    time::{Duration, Instant},
};

const INTERVAL: Duration = Duration::from_millis(250);
const WARNING: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Monitor {
    sampled: Cell<Option<Instant>>,
    warning: Cell<Option<Instant>>,
    fallback: Cell<Option<StemModel>>,
}

impl Monitor {
    fn can_continue(
        &self,
        model: StemModel,
        now: Instant,
        read: impl FnOnce() -> Pressure,
    ) -> bool {
        if self.fallback.get().is_some() {
            return false;
        }
        if self
            .sampled
            .get()
            .is_some_and(|last| now.duration_since(last) < INTERVAL)
        {
            return true;
        }
        self.sampled.set(Some(now));
        match read() {
            Pressure::Critical => self.fallback.set(Some(StemModel::Four)),
            Pressure::Warning if model == StemModel::DeFormerM => {
                let since = self.warning.get().unwrap_or(now);
                self.warning.set(Some(since));
                if now.duration_since(since) >= WARNING {
                    self.fallback.set(Some(StemModel::DeFormerS));
                }
            }
            _ => self.warning.set(None),
        }
        self.fallback.get().is_none()
    }

    fn finish<T>(&self, result: Result<T>, active: &impl Fn() -> bool) -> Result<T> {
        // User cancellation and genuine I/O/model failures keep their meanings.
        match (result, self.fallback.get()) {
            (Err(Error::Cancelled), Some(next)) if active() => Err(Error::Capacity(next)),
            (outcome, _) => outcome,
        }
    }
}

pub(crate) fn separate<T>(
    model: StemModel,
    active: &impl Fn() -> bool,
    run: impl FnOnce(&dyn Fn() -> bool) -> Result<T>,
) -> Result<T> {
    let monitor = Monitor::default();
    let result =
        run(&|| active() && monitor.can_continue(model, Instant::now(), || snapshot().pressure));
    monitor.finish(result, active)
}

#[cfg(test)]
mod tests {
    use super::*;
    use StemModel::*;

    #[test]
    fn only_sustained_pressure_interrupts_m_and_critical_pressure_stops_both() {
        let clock = Instant::now();
        let m = Monitor::default();
        let can =
            |sec, level| m.can_continue(DeFormerM, clock + Duration::from_secs(sec), || level);
        assert!(can(0, Pressure::Warning));
        assert!(can(1, Pressure::Normal));
        assert!(can(2, Pressure::Warning));
        assert!(can(3, Pressure::Warning));
        assert!(!can(4, Pressure::Warning));
        assert!(!can(5, Pressure::Normal));
        assert!(matches!(
            m.finish::<()>(Err(Error::Cancelled), &|| true),
            Err(Error::Capacity(DeFormerS))
        ));
        assert!(matches!(
            m.finish::<()>(Err(Error::Cancelled), &|| false),
            Err(Error::Cancelled)
        ));
        assert!(matches!(
            m.finish::<()>(Err(Error::Model("malformed".into())), &|| true),
            Err(Error::Model(_))
        ));
        for model in [DeFormerM, DeFormerS] {
            let s = Monitor::default();
            assert!(s.can_continue(model, clock, || Pressure::Warning));
            assert!(s.can_continue(model, clock, || panic!("redundant VM query")));
            assert!(!s.can_continue(model, clock + INTERVAL, || Pressure::Critical));
            assert_eq!(s.fallback.get(), Some(Four));
        }
        let s = Monitor::default();
        assert!(s.can_continue(DeFormerS, clock, || Pressure::Warning));
        assert!(s.can_continue(DeFormerS, clock + WARNING, || Pressure::Warning));
    }
}
