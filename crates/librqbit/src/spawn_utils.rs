use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
use std::time::Instant;
use tokio::sync::Semaphore;

/// A tool to limit the number of blocking threads used concurrently to prevent
/// runtime starvation.
///
/// Also shortcuts for single-threaded tokio runtime to simply call the function, unlike
/// "tokio::task::block_in_place" which would panic.
#[derive(Clone, Debug)]
pub struct BlockingSpawner {
    allow_block_in_place: bool,
    concurrent_block_in_place_semaphore: Arc<Semaphore>,
    io: Arc<IoCounters>,
}

/// The disk jobs behind the semaphore, for the statistics.
#[derive(Debug, Default)]
struct IoCounters {
    /// Jobs waiting for a place or running now.
    queued: AtomicU64,
    /// Bytes of the jobs that said their size (chunk reads and writes) waiting or running.
    queued_bytes: AtomicU64,
    /// Jobs that got a place, and how long they waited for it in all.
    started: AtomicU64,
    wait_us: AtomicU64,
}

/// Disk jobs now and their average wait.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IoStats {
    pub queued_jobs: u64,
    pub queued_bytes: u64,
    pub started_jobs: u64,
    /// Waited for a place, in all, microseconds.
    pub wait_us_total: u64,
}

struct Queued<'a> {
    io: &'a IoCounters,
    bytes: u64,
}

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        self.io.queued.fetch_sub(1, Ordering::Relaxed);
        self.io.queued_bytes.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

impl IoCounters {
    fn enter(&self, bytes: u64) -> Queued<'_> {
        self.queued.fetch_add(1, Ordering::Relaxed);
        self.queued_bytes.fetch_add(bytes, Ordering::Relaxed);
        Queued { io: self, bytes }
    }

    fn started(&self, since: Instant) {
        self.started.fetch_add(1, Ordering::Relaxed);
        let us = u64::try_from(since.elapsed().as_micros()).unwrap_or(u64::MAX);
        self.wait_us.fetch_add(us, Ordering::Relaxed);
    }
}

impl BlockingSpawner {
    pub fn new(max_blocking_threads: usize) -> Self {
        let handle = tokio::runtime::Handle::current();
        let allow_block_in_place = match handle.runtime_flavor() {
            tokio::runtime::RuntimeFlavor::CurrentThread => false,
            tokio::runtime::RuntimeFlavor::MultiThread => true,
            _ => true,
        };
        Self {
            allow_block_in_place,
            concurrent_block_in_place_semaphore: Arc::new(Semaphore::new(
                max_blocking_threads.max(1),
            )),
            io: Default::default(),
        }
    }

    /// Only call this if you can't call the async function block_in_place_with_semaphore
    /// E.g. if you you have non-send objects on the stack.
    pub fn block_in_place<F: FnOnce() -> R, R>(&self, f: F) -> R {
        if self.allow_block_in_place {
            return tokio::task::block_in_place(f);
        }

        f()
    }

    /// like "block_in_place" but limit concurrency.
    pub async fn block_in_place_with_semaphore<F: FnOnce() -> R, R>(&self, f: F) -> R {
        self.block_in_place_with_semaphore_sized(0, f).await
    }

    /// Like `block_in_place_with_semaphore`, for a job that moves `bytes` (counted in the
    /// statistics' queued size).
    pub async fn block_in_place_with_semaphore_sized<F: FnOnce() -> R, R>(
        &self,
        bytes: u64,
        f: F,
    ) -> R {
        let _queued = self.io.enter(bytes);
        let since = Instant::now();
        if self.allow_block_in_place {
            let _permit = self
                .concurrent_block_in_place_semaphore
                .acquire()
                .await
                .unwrap();
            self.io.started(since);
            return tokio::task::block_in_place(f);
        }

        self.io.started(since);
        f()
    }

    pub fn semaphore(&self) -> Arc<Semaphore> {
        self.concurrent_block_in_place_semaphore.clone()
    }

    pub fn io_stats(&self) -> IoStats {
        IoStats {
            queued_jobs: self.io.queued.load(Ordering::Relaxed),
            queued_bytes: self.io.queued_bytes.load(Ordering::Relaxed),
            started_jobs: self.io.started.load(Ordering::Relaxed),
            wait_us_total: self.io.wait_us.load(Ordering::Relaxed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn io_jobs_are_counted_while_they_run() {
        let s = BlockingSpawner::new(1);
        let inner = s.clone();
        let seen = s
            .block_in_place_with_semaphore_sized(100, || inner.io_stats())
            .await;
        assert_eq!(seen.queued_jobs, 1);
        assert_eq!(seen.queued_bytes, 100);
        let after = s.io_stats();
        assert_eq!(after.queued_jobs, 0);
        assert_eq!(after.queued_bytes, 0);
        assert_eq!(after.started_jobs, 1);
    }
}
