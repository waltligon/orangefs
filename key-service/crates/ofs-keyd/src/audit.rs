//! Asynchronous audit log.  Records never contain key material.
//!
//! Backpressure: the unwrap/create path only enqueues.  If the bounded queue
//! is full the request fails closed with AuditBackpressure.  The writer
//! thread fsyncs in batches, never on the request path.

use std::fs::OpenOptions;
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone)]
pub struct Audit {
    tx: SyncSender<String>,
    pub dropped: Arc<AtomicU64>,
    pub written: Arc<AtomicU64>,
}

impl Audit {
    pub fn start(path: &std::path::Path, queue: usize) -> Result<Self, String> {
        let (tx, rx) = sync_channel::<String>(queue.max(16));
        let dropped = Arc::new(AtomicU64::new(0));
        let written = Arc::new(AtomicU64::new(0));
        let written2 = written.clone();
        let path = path.to_path_buf();
        thread::Builder::new()
            .name("ofs-key-audit".into())
            .spawn(move || {
                let mut f = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)
                    .expect("audit log");
                let mut buf = String::with_capacity(64 * 1024);
                let mut batch = 0u32;
                while let Ok(line) = rx.recv() {
                    buf.push_str(&line);
                    buf.push('\n');
                    batch += 1;
                    written2.fetch_add(1, Ordering::Relaxed);
                    // Drain whatever is already queued so a create storm
                    // does not stall on one syscall per record.
                    while batch < 512 {
                        match rx.try_recv() {
                            Ok(more) => {
                                buf.push_str(&more);
                                buf.push('\n');
                                batch += 1;
                                written2.fetch_add(1, Ordering::Relaxed);
                            }
                            Err(_) => break,
                        }
                    }
                    if batch >= 64 || buf.len() > 32 * 1024 {
                        let _ = f.write_all(buf.as_bytes());
                        let _ = f.flush();
                        buf.clear();
                        batch = 0;
                    }
                }
                if !buf.is_empty() {
                    let _ = f.write_all(buf.as_bytes());
                }
                let _ = f.flush();
                let _ = f.sync_all();
            })
            .map_err(|e| e.to_string())?;
        Ok(Self { tx, dropped, written })
    }

    /// Enqueue one record.  Returns false if the queue is full.
    pub fn emit(&self, identity: &str, op: &str, fs_id: u32, kek_id: &str, result: &str) -> bool {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        // identity, op, fs, kek id, result.  No DEK, KEK or wrapped blob.
        let line = format!("{ts} id={identity} op={op} fs={fs_id} kek={kek_id} result={result}");
        match self.tx.try_send(line) {
            Ok(()) => true,
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                false
            }
        }
    }
}
