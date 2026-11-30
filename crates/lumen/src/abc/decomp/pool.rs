//! Reusable worker threads with large stacks for batch decompilation.

use std::cell::Cell;

thread_local! {
    /// Marks threads of a `BigStackPool`: they already run on a large stack, so nested
    /// `with_big_stack` calls execute inline instead of spawning another thread per task.
    static POOL_WORKER: Cell<bool> = const { Cell::new(false) };
}

/// Whether the current thread is a `BigStackPool` worker running on a large stack.
pub(super) fn on_pool_worker() -> bool {
    POOL_WORKER.with(|w| w.get())
}

/// A persistent pool of worker threads with large stacks.
///
/// Decompiling one script spawns a fresh 1 GiB thread per `with_big_stack` call, which is
/// wasteful for batch jobs over many SWFs. Build one pool with the expected worker count and
/// stack size (a starting point is 8-12 threads and 32-64 MiB) and run every decompilation
/// through [`BigStackPool::install`]: the pool's workers run their closures inline, while
/// any other thread keeps the one-shot large-stack spawn. Worker threads survive task
/// panics, and thread-local decompiler state is restored by scope guards during unwinding.
pub struct BigStackPool {
    pool: rayon::ThreadPool,
}

impl BigStackPool {
    /// Builds a pool with `threads` workers, each with a `stack_size`-byte stack.
    pub fn new(threads: usize, stack_size: usize) -> Result<BigStackPool, rayon::ThreadPoolBuildError> {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).stack_size(stack_size).start_handler(|_| POOL_WORKER.with(|w| w.set(true))).build()?;
        Ok(BigStackPool { pool })
    }

    /// Runs `f` on one of the pool's large-stack workers, blocking until it returns.
    /// Panics of `f` propagate to the caller and leave the worker reusable.
    pub fn install<R, F>(&self, f: F) -> R
    where
        F: FnOnce() -> R + Send,
        R: Send,
    {
        self.pool.install(f)
    }

    /// Number of worker threads in the pool.
    pub(crate) fn threads(&self) -> usize {
        self.pool.current_num_threads()
    }

    /// Runs `f` on every worker of the pool, blocking until all of them have returned
    /// (crate-private: the batch scheduler gives each worker a task loop).
    pub(crate) fn broadcast<F>(&self, f: F)
    where
        F: Fn(rayon::BroadcastContext<'_>) + Sync,
    {
        self.pool.broadcast(f);
    }
}
