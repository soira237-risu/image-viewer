//! libjxl's parallel runner callback (`jxl/parallel_runner.h`) on the current rayon thread pool.
//!
//! No pool of its own: every libjxl job in the process shares rayon's existing pool, so concurrent
//! jobs do not oversubscribe the CPU. Thread ids are the current pool's worker indices, so they
//! stay unique and below the `num_threads` passed to libjxl's init callback.

use std::ffi::{c_int, c_void};

use rayon::prelude::*;

/// `JxlParallelRetCode` (`jxl/parallel_runner.h`).
pub(crate) type JxlParallelRetCode = c_int;
/// `JxlParallelRunInit` (`jxl/parallel_runner.h`).
pub(crate) type JxlParallelRunInit = unsafe extern "C" fn(*mut c_void, usize) -> JxlParallelRetCode;
/// `JxlParallelRunFunction` (`jxl/parallel_runner.h`).
pub(crate) type JxlParallelRunFunction = unsafe extern "C" fn(*mut c_void, u32, usize);
/// `JxlParallelRunner` (`jxl/parallel_runner.h`).
pub(crate) type JxlParallelRunner = unsafe extern "C" fn(
    *mut c_void,
    *mut c_void,
    JxlParallelRunInit,
    JxlParallelRunFunction,
    u32,
    u32,
) -> JxlParallelRetCode;

/// `JXL_PARALLEL_RET_SUCCESS` (`jxl/parallel_runner.h`).
pub(crate) const JXL_PARALLEL_RET_SUCCESS: JxlParallelRetCode = 0;
/// `JXL_PARALLEL_RET_RUNNER_ERROR` (`jxl/parallel_runner.h`).
pub(crate) const JXL_PARALLEL_RET_RUNNER_ERROR: JxlParallelRetCode = -1;

/// libjxl's opaque pointer, carried across rayon worker threads. libjxl allows concurrent calls
/// of its callback with the same opaque pointer; all tasks are joined before the runner returns.
#[derive(Clone, Copy)]
struct ParallelOpaque(*mut c_void);

// SAFETY: the pointer is only passed back to libjxl's parallel callback, which is designed to be
// called concurrently with the same opaque pointer; `run_parallel` joins all rayon tasks before
// returning, so every use is finished before the pointer can dangle.
unsafe impl Send for ParallelOpaque {}
// SAFETY: as above.
unsafe impl Sync for ParallelOpaque {}

impl ParallelOpaque {
    /// Calls libjxl's callback for one value.
    ///
    /// # Safety
    /// `func` must be a valid parallel run callback and `self.0` its matching opaque pointer.
    unsafe fn call(&self, func: JxlParallelRunFunction, value: u32, thread_id: usize) {
        // SAFETY: the caller guarantees libjxl's callback and opaque are valid; concurrent calls
        // for distinct values are what `JxlParallelRunner` permits.
        unsafe { func(self.0, value, thread_id) };
    }
}

/// Runs libjxl's parallel tasks on the current rayon thread pool.
///
/// The pool is shared with the rest of the process (no threads of our own), so concurrent libjxl
/// jobs do not oversubscribe the CPU. Each task runs on a rayon worker, whose index in the current
/// pool is below `num_threads` and is never used by two workers at once.
pub(crate) unsafe extern "C" fn rayon_parallel_runner(
    _runner_opaque: *mut c_void,
    jpegxl_opaque: *mut c_void,
    init: JxlParallelRunInit,
    func: JxlParallelRunFunction,
    start_range: u32,
    end_range: u32,
) -> JxlParallelRetCode {
    // SAFETY: `init` and `func` are the callbacks libjxl passes to `JxlParallelRunner`; they are
    // called exactly as its contract requires. The body is wrapped in `catch_unwind` so a panic
    // in Rust code (rayon's task plumbing, a failed assertion) cannot unwind into libjxl's C++.
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_parallel(jpegxl_opaque, init, func, start_range, end_range)
    })) {
        Ok(code) => code,
        Err(_) => JXL_PARALLEL_RET_RUNNER_ERROR,
    }
}

fn run_parallel(
    jpegxl_opaque: *mut c_void,
    init: JxlParallelRunInit,
    func: JxlParallelRunFunction,
    start_range: u32,
    end_range: u32,
) -> JxlParallelRetCode {
    let tasks = end_range.saturating_sub(start_range);
    // Nothing to parallelize: do not wake the rayon pool just to run zero or one task (which
    // would add the pool's start-up cost to a tiny job that has a single task).
    if tasks <= 1 {
        // SAFETY: libjxl passes a valid `jpegxl_opaque` and `init` callback; the contract requires
        // calling init once on the same thread that entered the runner, before any `func` call.
        let init_ret = unsafe { init(jpegxl_opaque, 1) };
        if init_ret != JXL_PARALLEL_RET_SUCCESS || tasks == 0 {
            return init_ret;
        }
        // SAFETY: libjxl passes a valid `func` and opaque; init(1) succeeded, so the one value
        // runs on the calling thread with thread id 0.
        unsafe { func(jpegxl_opaque, start_range, 0) };
        return JXL_PARALLEL_RET_SUCCESS;
    }
    let num_threads = rayon::current_num_threads().max(1);
    // SAFETY: libjxl passes a valid `jpegxl_opaque` and `init` callback; the contract requires
    // calling init once on the same thread that entered the runner, before any `func` call.
    let init_ret = unsafe { init(jpegxl_opaque, num_threads) };
    if init_ret != JXL_PARALLEL_RET_SUCCESS {
        return init_ret;
    }
    if num_threads == 1 {
        for value in start_range..end_range {
            // SAFETY: libjxl passes a valid `func` and opaque; after init(1) succeeded the runner
            // contract allows calling func for each value on the calling thread with id 0.
            unsafe { func(jpegxl_opaque, value, 0) };
        }
        return JXL_PARALLEL_RET_SUCCESS;
    }
    let opaque = ParallelOpaque(jpegxl_opaque);
    (start_range..end_range).into_par_iter().for_each(move |value| {
        // A single-item range runs on the calling thread without entering the pool (rayon does not
        // split it), and the calling thread may not be a rayon worker. Then there is no other call
        // in this runner invocation, so id 0 is free. Every worker's id is unique in the pool and
        // below `num_threads`.
        let thread_id = rayon::current_thread_index().unwrap_or(0);
        // SAFETY: libjxl passes a valid `func` and opaque; distinct values may be processed
        // concurrently. `thread_id` identifies a unique active caller and is below `num_threads`.
        unsafe { opaque.call(func, value, thread_id) };
    });
    JXL_PARALLEL_RET_SUCCESS
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread::ThreadId;

    use rayon::ThreadPoolBuilder;

    use super::*;

    const SEQ: Ordering = Ordering::SeqCst;

    /// State shared with the C callbacks of one runner call; the probe outlives the call.
    struct Probe {
        counts: Vec<AtomicUsize>,
        active: Vec<AtomicBool>,
        seen: Vec<AtomicBool>,
        num_threads: AtomicUsize,
        init_calls: AtomicUsize,
        func_calls: AtomicUsize,
        initialized: AtomicBool,
        called_without_init: AtomicBool,
        out_of_range: AtomicBool,
        bad_thread_id: AtomicBool,
        overlap: AtomicBool,
        init_result: JxlParallelRetCode,
        init_thread: Mutex<Option<ThreadId>>,
    }

    impl Probe {
        fn new(values: usize, slots: usize) -> Self {
            Self {
                counts: (0..values).map(|_| AtomicUsize::new(0)).collect(),
                active: (0..slots).map(|_| AtomicBool::new(false)).collect(),
                seen: (0..slots).map(|_| AtomicBool::new(false)).collect(),
                num_threads: AtomicUsize::new(0),
                init_calls: AtomicUsize::new(0),
                func_calls: AtomicUsize::new(0),
                initialized: AtomicBool::new(false),
                called_without_init: AtomicBool::new(false),
                out_of_range: AtomicBool::new(false),
                bad_thread_id: AtomicBool::new(false),
                overlap: AtomicBool::new(false),
                init_result: JXL_PARALLEL_RET_SUCCESS,
                init_thread: Mutex::new(None),
            }
        }

        fn assert_clean(&self, values: u32, start: u32) {
            assert_eq!(self.init_calls.load(SEQ), 1, "init called once");
            assert_eq!(self.func_calls.load(SEQ), values as usize, "func called once per value");
            assert!(!self.called_without_init.load(SEQ), "func before init");
            assert!(!self.out_of_range.load(SEQ), "value outside [start, end)");
            assert!(!self.bad_thread_id.load(SEQ), "thread id outside 0..num_threads");
            assert!(!self.overlap.load(SEQ), "thread id used by two concurrent calls");
            for (i, count) in self.counts.iter().enumerate() {
                assert_eq!(count.load(SEQ), 1, "value {} called {} times", start + i as u32, count.load(SEQ));
            }
        }
    }

    /// # Safety
    /// `opaque` must point to a live `Probe`.
    unsafe extern "C" fn probe_init(opaque: *mut c_void, num_threads: usize) -> JxlParallelRetCode {
        // SAFETY: the runner passes the live probe pointer we gave it.
        let probe = unsafe { &*(opaque as *const Probe) };
        probe.init_calls.fetch_add(1, SEQ);
        *probe.init_thread.lock().unwrap() = Some(std::thread::current().id());
        probe.num_threads.store(num_threads, SEQ);
        if probe.init_result != JXL_PARALLEL_RET_SUCCESS {
            return probe.init_result;
        }
        probe.initialized.store(true, SEQ);
        JXL_PARALLEL_RET_SUCCESS
    }

    /// # Safety
    /// `opaque` must point to a live `Probe`.
    unsafe extern "C" fn probe_func(opaque: *mut c_void, value: u32, thread_id: usize) {
        // SAFETY: the runner passes the live probe pointer we gave it.
        let probe = unsafe { &*(opaque as *const Probe) };
        if !probe.initialized.load(SEQ) {
            probe.called_without_init.store(true, SEQ);
        }
        if thread_id >= probe.num_threads.load(SEQ) || thread_id >= probe.active.len() {
            probe.bad_thread_id.store(true, SEQ);
            return;
        }
        if probe.active[thread_id].swap(true, SEQ) {
            probe.overlap.store(true, SEQ);
        }
        probe.seen[thread_id].store(true, SEQ);
        let Some(count) = probe.counts.get(value as usize) else {
            probe.out_of_range.store(true, SEQ);
            probe.active[thread_id].store(false, SEQ);
            return;
        };
        count.fetch_add(1, SEQ);
        probe.func_calls.fetch_add(1, SEQ);
        // longer than the gaps between task starts, so wrong ids would collide
        for _ in 0..20 {
            std::thread::yield_now();
        }
        probe.active[thread_id].store(false, SEQ);
    }

    fn invoke(probe: &Probe, start: u32, end: u32) -> JxlParallelRetCode {
        // SAFETY: callbacks match the C types and `probe` lives on this stack frame until the
        // synchronous runner call returns.
        unsafe {
            rayon_parallel_runner(
                std::ptr::null_mut(),
                (&raw const *probe).cast_mut().cast::<c_void>(),
                probe_init,
                probe_func,
                start,
                end,
            )
        }
    }

    #[test]
    fn runner_on_an_ordinary_thread_runs_each_value_once() {
        let probe = Probe::new(64, 256);
        let caller = std::thread::current().id();
        let ret = invoke(&probe, 0, 64);
        assert_eq!(ret, JXL_PARALLEL_RET_SUCCESS);
        assert_eq!(*probe.init_thread.lock().unwrap(), Some(caller), "init runs on the caller");
        assert_eq!(probe.num_threads.load(SEQ), rayon::current_num_threads());
        probe.assert_clean(64, 0);
    }

    #[test]
    fn runner_handles_a_single_value_on_an_ordinary_thread() {
        let probe = Probe::new(1, 4);
        let ret = invoke(&probe, 0, 1);
        assert_eq!(ret, JXL_PARALLEL_RET_SUCCESS);
        probe.assert_clean(1, 0);
    }

    #[test]
    fn runner_inside_a_rayon_pool_uses_its_workers_and_unique_ids() {
        let pool = ThreadPoolBuilder::new().num_threads(4).build().unwrap();
        pool.install(|| {
            let probe = Probe::new(64, 256);
            let caller = std::thread::current().id();
            let ret = invoke(&probe, 0, 64);
            assert_eq!(ret, JXL_PARALLEL_RET_SUCCESS);
            assert_eq!(*probe.init_thread.lock().unwrap(), Some(caller), "init runs on the caller");
            assert_eq!(probe.num_threads.load(SEQ), 4);
            probe.assert_clean(64, 0);
            assert!(probe.seen.iter().any(|s| s.load(SEQ)), "used at least one worker id");
        });
    }

    #[test]
    fn runner_with_one_thread_runs_sequentially_with_id_zero() {
        let pool = ThreadPoolBuilder::new().num_threads(1).build().unwrap();
        pool.install(|| {
            let probe = Probe::new(16, 4);
            let ret = invoke(&probe, 0, 16);
            assert_eq!(ret, JXL_PARALLEL_RET_SUCCESS);
            assert_eq!(probe.num_threads.load(SEQ), 1);
            probe.assert_clean(16, 0);
            assert!(probe.seen[0].load(SEQ), "thread id 0 was used");
            assert!(!probe.seen[1].load(SEQ), "no other thread id was used");
        });
    }

    #[test]
    fn runner_returns_a_failing_init_result_without_calling_func() {
        let pool = ThreadPoolBuilder::new().num_threads(4).build().unwrap();
        pool.install(|| {
            let mut probe = Probe::new(16, 16);
            probe.init_result = 42;
            assert_eq!(invoke(&probe, 0, 16), 42);
            assert_eq!(probe.init_calls.load(SEQ), 1);
            assert_eq!(probe.func_calls.load(SEQ), 0);
        });
    }

    #[test]
    fn runner_calls_init_and_no_func_for_an_empty_range() {
        let pool = ThreadPoolBuilder::new().num_threads(4).build().unwrap();
        pool.install(|| {
            let probe = Probe::new(0, 16);
            assert_eq!(invoke(&probe, 10, 10), JXL_PARALLEL_RET_SUCCESS);
            assert_eq!(probe.init_calls.load(SEQ), 1);
            assert_eq!(probe.func_calls.load(SEQ), 0);

            let mut failing = Probe::new(0, 16);
            failing.init_result = JXL_PARALLEL_RET_RUNNER_ERROR;
            assert_eq!(invoke(&failing, 10, 10), JXL_PARALLEL_RET_RUNNER_ERROR);
            assert_eq!(failing.init_calls.load(SEQ), 1);
            assert_eq!(failing.func_calls.load(SEQ), 0);
        });
    }
}
