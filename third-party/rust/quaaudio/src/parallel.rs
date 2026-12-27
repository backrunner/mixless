//! Zero-dependency scoped multi-core parallel executor for QuaAudio.
//!
//! Uses a lightweight persistent worker pool on native targets (`#[cfg(not(target_arch = "wasm32"))]`)
//! to avoid OS thread-spawn overhead on short decode/encode bursts, while remaining 100% deadlock-free
//! under nested parallelism and concurrent external callers. On `wasm32`, every combinator compiles
//! cleanly to a zero-overhead sequential loop.

#[cfg(not(target_arch = "wasm32"))]
mod imp {
    use std::any::Any;
    use std::cell::Cell;
    use std::collections::VecDeque;
    use std::panic::{self, AssertUnwindSafe};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex, OnceLock};
    use std::thread;

    thread_local! {
        static IN_WORKER: Cell<bool> = const { Cell::new(false) };
        /// `0` means unlimited (use all pool workers); `k >= 1` caps total threads
        /// (including the caller) participating in a parallel call to `k`.
        static THREAD_LIMIT: Cell<usize> = const { Cell::new(0) };
    }

    static BACKGROUND_PRIORITY: AtomicBool = AtomicBool::new(false);

    /// Request background/utility thread QoS for QuaAudio worker threads spawned
    /// after this call (macOS `QOS_CLASS_UTILITY`; no-op on other platforms).
    pub fn set_background_priority(enabled: bool) {
        BACKGROUND_PRIORITY.store(enabled, Ordering::Relaxed);
    }

    /// Cap the maximum number of threads (including the caller) used by QuaAudio
    /// parallel operations within `f`. Passing `1` runs strictly inline on the
    /// caller thread without spawning or waking pool workers. Passing `0` restores
    /// the default full-pool concurrency.
    pub fn with_max_threads<T>(max_threads: usize, f: impl FnOnce() -> T) -> T {
        struct Reset(usize);
        impl Drop for Reset {
            fn drop(&mut self) {
                THREAD_LIMIT.set(self.0);
            }
        }
        let prev = THREAD_LIMIT.replace(max_threads);
        let _reset = Reset(prev);
        f()
    }

    #[cfg(target_os = "macos")]
    fn apply_worker_priority() {
        if !BACKGROUND_PRIORITY.load(Ordering::Relaxed) {
            return;
        }
        extern "C" {
            fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
        }
        // SAFETY: `0x11` is Darwin `QOS_CLASS_UTILITY` with relative priority 0.
        unsafe {
            let _ = pthread_set_qos_class_self_np(0x11, 0);
        }
    }

    #[cfg(not(target_os = "macos"))]
    fn apply_worker_priority() {}

    struct WorkerGuard;
    impl Drop for WorkerGuard {
        fn drop(&mut self) {
            IN_WORKER.set(false);
        }
    }

    struct Job {
        next: AtomicUsize,
        count: usize,
        max_extra: usize,
        attached: AtomicUsize,
        active: Mutex<usize>,
        done_cv: Condvar,
        func: *const (),
        invoke: unsafe fn(*const (), usize),
        panic: Mutex<Option<Box<dyn Any + Send>>>,
    }

    unsafe impl Send for Job {}
    unsafe impl Sync for Job {}

    #[derive(Clone, Copy)]
    struct JobPtr(*const Job);
    unsafe impl Send for JobPtr {}

    struct PoolState {
        queue: VecDeque<JobPtr>,
        spawned: usize,
    }

    struct SharedPool {
        max_workers: usize,
        state: Mutex<PoolState>,
        cv: Condvar,
    }

    fn shared_pool() -> &'static std::sync::Arc<SharedPool> {
        static POOL: OnceLock<std::sync::Arc<SharedPool>> = OnceLock::new();
        POOL.get_or_init(|| {
            let hw = thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1);
            let max_workers = hw.saturating_sub(1).min(15);
            std::sync::Arc::new(SharedPool {
                max_workers,
                state: Mutex::new(PoolState {
                    queue: VecDeque::new(),
                    spawned: 0,
                }),
                cv: Condvar::new(),
            })
        })
    }

    fn ensure_workers(pool: &std::sync::Arc<SharedPool>, st: &mut PoolState, desired: usize) {
        let target = desired.min(pool.max_workers);
        while st.spawned < target {
            let w = st.spawned;
            let p = std::sync::Arc::clone(pool);
            if thread::Builder::new()
                .name(format!("quaaudio-w{w}"))
                .spawn(move || worker_loop(p))
                .is_ok()
            {
                st.spawned += 1;
            } else {
                break;
            }
        }
    }

    fn worker_loop(pool: std::sync::Arc<SharedPool>) {
        apply_worker_priority();
        loop {
            let (job_ptr, first_idx) = {
                let mut st = pool.state.lock().unwrap();
                loop {
                    let mut found = None;
                    let mut i = 0;
                    while i < st.queue.len() {
                        let jp = st.queue[i];
                        let job = unsafe { &*jp.0 };
                        if job.next.load(Ordering::Relaxed) >= job.count {
                            st.queue.remove(i);
                            continue;
                        }
                        if job.attached.load(Ordering::Relaxed) >= job.max_extra {
                            i += 1;
                            continue;
                        }
                        let idx = job.next.fetch_add(1, Ordering::Relaxed);
                        if idx < job.count {
                            job.attached.fetch_add(1, Ordering::Relaxed);
                            // Register as active BEFORE releasing queue lock so caller cannot drop Job.
                            let mut act = job.active.lock().unwrap();
                            *act += 1;
                            drop(act);
                            found = Some((jp, idx));
                            break;
                        } else {
                            st.queue.remove(i);
                        }
                    }
                    if let Some(work) = found {
                        break work;
                    }
                    st = pool.cv.wait(st).unwrap();
                }
            };

            let job = unsafe { &*job_ptr.0 };
            IN_WORKER.set(true);
            let _guard = WorkerGuard;

            let mut idx = first_idx;
            loop {
                let res = panic::catch_unwind(AssertUnwindSafe(|| unsafe {
                    (job.invoke)(job.func, idx);
                }));
                if let Err(err) = res {
                    let mut p = job.panic.lock().unwrap();
                    if p.is_none() {
                        *p = Some(err);
                    }
                }
                idx = job.next.fetch_add(1, Ordering::Relaxed);
                if idx >= job.count {
                    break;
                }
            }

            drop(_guard);

            // Last touch of `job`: decrement active under `job.active` lock and notify while held.
            let mut act = job.active.lock().unwrap();
            *act -= 1;
            if *act == 0 {
                job.done_cv.notify_one();
            }
            drop(act);
        }
    }

    #[allow(dead_code)]
    pub fn max_threads() -> usize {
        let limit = THREAD_LIMIT.get();
        let hw = shared_pool().max_workers + 1;
        if limit == 0 {
            hw
        } else {
            limit.min(hw)
        }
    }

    #[inline]
    pub fn par_for<F: Fn(usize) + Sync>(count: usize, f: F) {
        let limit = THREAD_LIMIT.get();
        if count <= 1 || IN_WORKER.get() || limit == 1 {
            for i in 0..count {
                f(i);
            }
            return;
        }
        let pool = shared_pool();
        let max_extra = if limit == 0 {
            pool.max_workers
        } else {
            (limit - 1).min(pool.max_workers)
        };
        if max_extra == 0 {
            for i in 0..count {
                f(i);
            }
            return;
        }

        unsafe fn invoke_fn<F: Fn(usize) + Sync>(ptr: *const (), idx: usize) {
            let f = &*(ptr as *const F);
            f(idx);
        }

        let job = Job {
            next: AtomicUsize::new(0),
            count,
            max_extra,
            attached: AtomicUsize::new(0),
            active: Mutex::new(0),
            done_cv: Condvar::new(),
            func: (&f as *const F) as *const (),
            invoke: invoke_fn::<F>,
            panic: Mutex::new(None),
        };
        let jp = JobPtr(&job as *const Job);
        let wake = (count - 1).min(max_extra);

        {
            let mut st = pool.state.lock().unwrap();
            ensure_workers(pool, &mut st, wake);
            st.queue.push_back(jp);
        }
        if wake >= pool.max_workers {
            pool.cv.notify_all();
        } else {
            for _ in 0..wake {
                pool.cv.notify_one();
            }
        }

        // Caller participates directly so work starts with zero latency.
        let mut caller_panic: Option<Box<dyn Any + Send>> = None;
        loop {
            let idx = job.next.fetch_add(1, Ordering::Relaxed);
            if idx >= count {
                break;
            }
            if let Err(err) = panic::catch_unwind(AssertUnwindSafe(|| f(idx))) {
                if caller_panic.is_none() {
                    caller_panic = Some(err);
                }
            }
        }

        // Remove job from global queue if still present so no new worker can attach.
        {
            let mut st = pool.state.lock().unwrap();
            if let Some(pos) = st.queue.iter().position(|x| x.0 == jp.0) {
                st.queue.remove(pos);
            }
        }

        // Wait until every active worker has finished and released `job.active`.
        {
            let mut act = job.active.lock().unwrap();
            while *act > 0 {
                act = job.done_cv.wait(act).unwrap();
            }
        }

        if let Some(err) = caller_panic {
            panic::resume_unwind(err);
        }
        if let Some(err) = job.panic.into_inner().unwrap() {
            panic::resume_unwind(err);
        }
    }
}

#[cfg(target_arch = "wasm32")]
mod imp {
    #[allow(dead_code)]
    #[inline]
    pub fn max_threads() -> usize {
        1
    }

    #[inline]
    pub fn set_background_priority(_enabled: bool) {}

    #[inline]
    pub fn with_max_threads<T>(_max_threads: usize, f: impl FnOnce() -> T) -> T {
        f()
    }

    #[inline]
    pub fn par_for<F: Fn(usize) + Sync>(count: usize, f: F) {
        for i in 0..count {
            f(i);
        }
    }
}

pub use imp::{par_for, set_background_priority, with_max_threads};

/// Execute `f(i, &mut slice[i])` in parallel across all elements of `slice`.
pub fn par_for_each_mut<T: Send, F: Fn(usize, &mut T) + Sync>(slice: &mut [T], f: F) {
    let n = slice.len();
    if n <= 1 {
        for (i, item) in slice.iter_mut().enumerate() {
            f(i, item);
        }
        return;
    }
    struct SyncMutPtr<T>(*mut T);
    unsafe impl<T: Send> Sync for SyncMutPtr<T> {}
    let base = SyncMutPtr(slice.as_mut_ptr());
    par_for(n, |i| unsafe {
        let _ = &base;
        f(i, &mut *base.0.add(i));
    });
}

/// Map `0..count` in parallel into an ordered `Vec<R>`.
pub fn par_collect<R: Send, F: Fn(usize) -> R + Sync>(count: usize, f: F) -> Vec<R> {
    if count <= 1 {
        return (0..count).map(f).collect();
    }
    let mut slots: Vec<Option<R>> = (0..count).map(|_| None).collect();
    par_for_each_mut(&mut slots, |i, slot| {
        *slot = Some(f(i));
    });
    slots.into_iter().map(|s| s.unwrap()).collect()
}

/// Execute `f` over disjoint mutable chunks of `slice` in parallel.
#[allow(dead_code)]
pub fn par_for_chunks_mut<T: Send, F: Fn(usize, &mut [T]) + Sync>(
    slice: &mut [T],
    chunk_len: usize,
    f: F,
) {
    let total = slice.len();
    if total == 0 || chunk_len == 0 {
        return;
    }
    let num_chunks = (total + chunk_len - 1) / chunk_len;
    if num_chunks <= 1 {
        f(0, slice);
        return;
    }
    struct SyncMutPtr<T>(*mut T);
    unsafe impl<T: Send> Sync for SyncMutPtr<T> {}
    let base = SyncMutPtr(slice.as_mut_ptr());
    par_for(num_chunks, |c| unsafe {
        let start = c * chunk_len;
        let len = (total - start).min(chunk_len);
        let _ = &base;
        let chunk = std::slice::from_raw_parts_mut(base.0.add(start), len);
        f(c, chunk);
    });
}

/// Run two independent closures in parallel and return both results.
#[allow(dead_code)]
pub fn par_join<A: Send, B: Send, FA: FnOnce() -> A + Send, FB: FnOnce() -> B + Send>(
    fa: FA,
    fb: FB,
) -> (A, B) {
    struct Slot<T>(std::cell::UnsafeCell<T>);
    unsafe impl<T: Send> Sync for Slot<T> {}
    impl<T> Slot<T> {
        #[inline]
        fn get(&self) -> *mut T {
            self.0.get()
        }
    }
    let wa = Slot(std::cell::UnsafeCell::new((Some(fa), Option::<A>::None)));
    let wb = Slot(std::cell::UnsafeCell::new((Some(fb), Option::<B>::None)));
    par_for(2, |idx| unsafe {
        if idx == 0 {
            let (f, r) = &mut *wa.get();
            *r = Some((f.take().unwrap())());
        } else {
            let (f, r) = &mut *wb.get();
            *r = Some((f.take().unwrap())());
        }
    });
    (wa.0.into_inner().1.unwrap(), wb.0.into_inner().1.unwrap())
}

/// Run three independent closures in parallel and return all three results.
pub fn par_join3<
    A: Send,
    B: Send,
    C: Send,
    FA: FnOnce() -> A + Send,
    FB: FnOnce() -> B + Send,
    FC: FnOnce() -> C + Send,
>(
    fa: FA,
    fb: FB,
    fc: FC,
) -> (A, B, C) {
    struct Slot<T>(std::cell::UnsafeCell<T>);
    unsafe impl<T: Send> Sync for Slot<T> {}
    impl<T> Slot<T> {
        #[inline]
        fn get(&self) -> *mut T {
            self.0.get()
        }
    }
    let wa = Slot(std::cell::UnsafeCell::new((Some(fa), Option::<A>::None)));
    let wb = Slot(std::cell::UnsafeCell::new((Some(fb), Option::<B>::None)));
    let wc = Slot(std::cell::UnsafeCell::new((Some(fc), Option::<C>::None)));
    par_for(3, |idx| unsafe {
        match idx {
            0 => {
                let (f, r) = &mut *wa.get();
                *r = Some((f.take().unwrap())());
            }
            1 => {
                let (f, r) = &mut *wb.get();
                *r = Some((f.take().unwrap())());
            }
            _ => {
                let (f, r) = &mut *wc.get();
                *r = Some((f.take().unwrap())());
            }
        }
    });
    (
        wa.0.into_inner().1.unwrap(),
        wb.0.into_inner().1.unwrap(),
        wc.0.into_inner().1.unwrap(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parallel_combinators_handle_nested_calls_and_exact_ordering() {
        let out = par_collect(32, |i| {
            // Nested par_collect must run inline without deadlocking
            let inner = par_collect(4, |j| i * 10 + j);
            inner.into_iter().sum::<usize>()
        });
        for (i, &v) in out.iter().enumerate() {
            assert_eq!(v, 40 * i + 6);
        }
        let (a, b, c) = par_join3(|| 11, || 22, || 33);
        assert_eq!((a, b, c), (11, 22, 33));
    }
}
