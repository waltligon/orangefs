//! Bounded blocking pool for libpvfs2 calls.
//!
//! libpvfs2 sysint calls block the calling thread until the operation
//! completes on the servers. Running them on tokio worker threads would
//! starve every other connection, so each call is (1) gated by a semaphore
//! with a fixed number of permits and (2) run with spawn_blocking. The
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
        BlockingPool { sem: Arc::new(Semaphore::new(permits.max(1))) }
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
}
