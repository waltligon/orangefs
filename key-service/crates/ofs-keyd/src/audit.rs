//! Durable audit log.  Records never contain key material.
//!
//! Default mode: the writer batches records from every connection, writes
//! them to the OS and flushes before acknowledging the waiting requests.
//! A kill -9 after the response therefore leaves the record on disk.
//! fdatasync runs in the background at least once a second.
//!
//! Strict mode waits until that group fdatasync finishes before the
//! response is sent.
//!
//! A write or sync error fails closed: later requests are refused.
//! Each record carries identity, request id, certificate fingerprint,
//! filesystem, key id, object id and result.

use std::fs::OpenOptions;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::oneshot;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AuditMode {
    /// write+flush before the response; fdatasync in the background
    Default,
    /// wait for group fdatasync before the response
    Strict,
}

struct Pending {
    line: String,
    ticket: oneshot::Sender<bool>,
}

#[derive(Clone)]
pub struct Audit {
    tx: SyncSender<Pending>,
    pub dropped: Arc<AtomicU64>,
    pub written: Arc<AtomicU64>,
    failed: Arc<AtomicBool>,
}

pub struct AuditRec<'a> {
    pub identity: &'a str,
    pub op: &'a str,
    pub fs_id: u32,
    pub kek_id: &'a str,
    pub oid_hex: &'a str,
    pub result: &'a str,
    pub req_id: u32,
    pub fingerprint_hex: &'a str,
    /// Committed KEK version for control-plane records; 0 prints as '-'.
    pub ver: u32,
}

impl Audit {
    pub fn start(path: &std::path::Path, queue: usize, mode: AuditMode) -> Result<Self, String> {
        let (tx, rx) = sync_channel::<Pending>(queue.max(16));
        let dropped = Arc::new(AtomicU64::new(0));
        let written = Arc::new(AtomicU64::new(0));
        let failed = Arc::new(AtomicBool::new(false));
        let written2 = written.clone();
        let failed2 = failed.clone();
        let path = path.to_path_buf();
        thread::Builder::new()
            .name("ofs-key-audit".into())
            .spawn(move || writer(path, rx, mode, written2, failed2))
            .map_err(|e| e.to_string())?;
        Ok(Self {
            tx,
            dropped,
            written,
            failed,
        })
    }

    /// Record one operation and wait until the durability mode is satisfied.
    pub async fn emit(&self, rec: AuditRec<'_>) -> bool {
        if self.failed.load(Ordering::Acquire) {
            return false;
        }
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);
        let line = format!(
            "{ts} id={} op={} fs={} kek={} ver={} oid={} result={} req={} fp={}",
            rec.identity,
            rec.op,
            rec.fs_id,
            rec.kek_id,
            if rec.ver == 0 { "-".to_string() } else { rec.ver.to_string() },
            rec.oid_hex,
            rec.result,
            rec.req_id,
            rec.fingerprint_hex
        );
        let (tx, rx) = oneshot::channel();
        match self.tx.try_send(Pending { line, ticket: tx }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                return false;
            }
        }
        rx.await.unwrap_or(false)
    }

    /// Compatibility wrapper used by tests that still call the old shape.
    pub async fn emit_simple(
        &self,
        identity: &str,
        op: &str,
        fs_id: u32,
        kek_id: &str,
        oid_hex: &str,
        result: &str,
    ) -> bool {
        self.emit(AuditRec {
            identity,
            op,
            fs_id,
            kek_id,
            oid_hex,
            result,
            req_id: 0,
            fingerprint_hex: "-",
            ver: 0,
        })
        .await
    }
}

fn writer(
    path: std::path::PathBuf,
    rx: Receiver<Pending>,
    mode: AuditMode,
    written: Arc<AtomicU64>,
    failed: Arc<AtomicBool>,
) {
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .expect("audit log");
    let mut last_sync = Instant::now();
    loop {
        let first = match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(p) => p,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if last_sync.elapsed() >= Duration::from_secs(1) {
                    if f.sync_data().is_err() {
                        failed.store(true, Ordering::Release);
                    }
                    last_sync = Instant::now();
                }
                continue;
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                let _ = f.sync_data();
                return;
            }
        };
        let mut batch = vec![first];
        let deadline = Instant::now() + Duration::from_millis(2);
        while batch.len() < 256 && Instant::now() < deadline {
            match rx.try_recv() {
                Ok(p) => batch.push(p),
                Err(_) => break,
            }
        }
        let mut buf = String::new();
        for p in &batch {
            buf.push_str(&p.line);
            buf.push('\n');
        }
        let mut ok = f.write_all(buf.as_bytes()).is_ok() && f.flush().is_ok();
        if ok && (mode == AuditMode::Strict || last_sync.elapsed() >= Duration::from_secs(1)) {
            ok = f.sync_data().is_ok();
            last_sync = Instant::now();
        }
        if !ok {
            failed.store(true, Ordering::Release);
        } else {
            written.fetch_add(batch.len() as u64, Ordering::Relaxed);
        }
        for p in batch {
            let _ = p.ticket.send(ok);
        }
    }
}
