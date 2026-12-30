//! Bounded blocking pool for libpvfs2 calls.
//!
//! libpvfs2 sysint calls block the calling thread until the operation
//! completes on the servers.  Running them on tokio worker threads would
//! starve every other connection, so each call is (1) gated by a semaphore
//! with blocking_threads permits and (2) run with spawn_blocking.  The
//! semaphore bounds how many OS threads can sit inside libpvfs2 at once,
//! independent of tokio's own (much larger) blocking-thread limit.
use std::sync::Arc;
use tokio::sync::Semaphore;

#[derive(Clone)]
pub struct BlockingPool {
    sem: Arc<Semaphore>,
}

impl BlockingPool {
    pub fn new(permits: usize) -> Self {
        BlockingPool { sem: Arc::new(Semaphore::new(permits)) }
    }

    pub async fn run<F, T>(&self, f: F) -> T
    where
        F: FnOnce() -> T + Send + 'static,
        T: Send + 'static,
    {
        let permit = self.sem.clone().acquire_owned().await.expect("pool semaphore closed");
        let h = tokio::task::spawn_blocking(move || {
            let out = f();
            drop(permit);
            out
        });
        match h.await {
            Ok(v) => v,
            Err(e) => std::panic::resume_unwind(e.into_panic()),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn available(&self) -> usize {
        self.sem.available_permits()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pool_bounds_concurrency_and_keeps_workers_free() {
        let pool = BlockingPool::new(2);
        let live = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut hs = Vec::new();
        for _ in 0..8 {
            let (pool, live, peak) = (pool.clone(), live.clone(), peak.clone());
            hs.push(tokio::spawn(async move {
                pool.run(move || {
                    let n = live.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(n, Ordering::SeqCst);
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    live.fetch_sub(1, Ordering::SeqCst);
                })
                .await
            }));
        }
        // async workers stay responsive while the pool is saturated
        let t0 = std::time::Instant::now();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        assert!(t0.elapsed() < std::time::Duration::from_millis(40));
        for h in hs {
            h.await.unwrap();
        }
        assert_eq!(peak.load(Ordering::SeqCst), 2);
        assert_eq!(pool.available(), 2);
    }
}
