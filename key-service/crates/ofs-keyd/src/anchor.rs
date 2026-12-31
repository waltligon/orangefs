//! Rollback anchor backends: TPM 2.0 NV monotonic counter, separate-media file,
//! and software file fallback.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

const ANCHOR_SEAL_ID: &str = "rollback-anchor";

/// Returns the Unix device ID (st_dev) of `path`, or of its nearest existing
/// ancestor directory if `path` does not exist yet.
#[cfg(unix)]
pub fn device_id_for(path: &Path) -> Result<u64, String> {
    use std::os::unix::fs::MetadataExt;
    let mut cur = path;
    loop {
        if let Ok(m) = std::fs::metadata(cur) {
            return Ok(m.dev());
        }
        match cur.parent() {
            Some(p) if !p.as_os_str().is_empty() => cur = p,
            _ => {
                let m = std::fs::metadata(".").map_err(|e| format!("stat '.': {e}"))?;
                return Ok(m.dev());
            }
        }
    }
}

#[cfg(not(unix))]
pub fn device_id_for(_path: &Path) -> Result<u64, String> {
    Err("separate-media device check requires Unix".into())
}

/// Verify that `target` resides on a different filesystem/device than `store_path`.
pub fn check_separate_media(target: &Path, store_path: &Path) -> Result<(), String> {
    let target_dev = device_id_for(target)?;
    let store_dev = device_id_for(store_path)?;
    if target_dev == store_dev {
        return Err(format!(
            "{} is on the same filesystem/device (dev={}) as store {}; move it to separate media or use a TPM 2.0 backend",
            target.display(),
            target_dev,
            store_path.display()
        ));
    }
    Ok(())
}

pub trait RollbackAnchor: Send + Sync {
    /// Human-readable backend label for startup logs.
    fn label(&self) -> &'static str;
    /// True if backed by hardware (TPM) or verified separate media.
    fn is_hardware_or_separate(&self) -> bool;
    /// Refuse startup when stored state `epoch` is older than the anchor.
    /// Initializes the anchor if it does not exist yet.
    fn check(&self, epoch: u64) -> Result<(), String>;
    /// Advance the anchor to at least `epoch`.
    fn advance(&self, epoch: u64) -> Result<(), String>;
}

/// Disabled anchor (testing only).
pub struct NoopAnchor;

impl RollbackAnchor for NoopAnchor {
    fn label(&self) -> &'static str {
        "disabled-dev-only"
    }
    fn is_hardware_or_separate(&self) -> bool {
        false
    }
    fn check(&self, _epoch: u64) -> Result<(), String> {
        Ok(())
    }
    fn advance(&self, _epoch: u64) -> Result<(), String> {
        Ok(())
    }
}

/// File-backed rollback anchor sealed under the root key.
/// When `separate_media` is true, startup already verified st_dev != store st_dev.
pub struct FileAnchor {
    path: PathBuf,
    root: [u8; 32],
    separate_media: bool,
    cached_epoch: AtomicU64,
    io_lock: Mutex<()>,
}

impl FileAnchor {
    pub fn new(path: PathBuf, root: [u8; 32], separate_media: bool) -> Self {
        Self {
            path,
            root,
            separate_media,
            cached_epoch: AtomicU64::new(0),
            io_lock: Mutex::new(()),
        }
    }

    fn write_locked(&self, epoch: u64) -> Result<(), String> {
        use std::io::Write;
        let sealed = ofs_key_proto::seal_record(
            &self.root,
            ofs_key_proto::KIND_META,
            0,
            ANCHOR_SEAL_ID,
            1,
            &epoch.to_le_bytes(),
        )
        .map_err(|_| "seal rollback anchor".to_string())?;
        let tmp = self.path.with_extension("tmp");
        {
            let mut f = std::fs::File::create(&tmp).map_err(|e| format!("create anchor tmp: {e}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
            }
            f.write_all(&sealed).map_err(|e| format!("write anchor: {e}"))?;
            f.sync_all().map_err(|e| format!("sync anchor: {e}"))?;
        }
        std::fs::rename(&tmp, &self.path).map_err(|e| format!("rename anchor: {e}"))?;
        if let Some(dir) = self.path.parent() {
            let dpath = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
            if let Ok(d) = std::fs::File::open(dpath) {
                let _ = d.sync_all();
            }
        }
        self.cached_epoch.store(epoch, Ordering::Release);
        Ok(())
    }
}

impl RollbackAnchor for FileAnchor {
    fn label(&self) -> &'static str {
        if self.separate_media {
            "separate-media-file"
        } else {
            "file-software-fallback"
        }
    }

    fn is_hardware_or_separate(&self) -> bool {
        self.separate_media
    }

    fn check(&self, epoch: u64) -> Result<(), String> {
        let _g = self.io_lock.lock().unwrap();
        match std::fs::read(&self.path) {
            Ok(b) => {
                let pt = ofs_key_proto::unseal_record(
                    &self.root,
                    ofs_key_proto::KIND_META,
                    0,
                    ANCHOR_SEAL_ID,
                    1,
                    &b,
                )
                .map_err(|_| {
                    format!(
                        "rollback anchor {} does not open under this root key",
                        self.path.display()
                    )
                })?;
                if pt.len() != 8 {
                    return Err("rollback anchor length".into());
                }
                let anchored = u64::from_le_bytes(pt[..8].try_into().unwrap());
                if anchored > epoch {
                    return Err(format!(
                        "rollback detected: stored state is at epoch {epoch} but the anchor {} records epoch {anchored}; restore the newer state or remove the anchor deliberately",
                        self.path.display()
                    ));
                }
                self.cached_epoch.store(anchored, Ordering::Release);
                if epoch > anchored {
                    self.write_locked(epoch)?;
                }
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => self.write_locked(epoch),
            Err(e) => Err(format!("rollback anchor: {e}")),
        }
    }

    fn advance(&self, epoch: u64) -> Result<(), String> {
        if epoch <= self.cached_epoch.load(Ordering::Acquire) {
            return Ok(());
        }
        let _g = self.io_lock.lock().unwrap();
        if epoch <= self.cached_epoch.load(Ordering::Acquire) {
            return Ok(());
        }
        self.write_locked(epoch)
    }
}

/// TPM 2.0 NV monotonic-counter rollback anchor.
///
/// Uses a hardware-enforced monotonic counter NV index (`nt=counter`) that can
/// only ever be incremented via `tpm2_nvincrement`.  Because a newly defined
/// TPM counter starts at 1 on its first increment, counter value `c` encodes
/// `epoch = c - 1`.
pub struct Tpm2Anchor {
    nv_index: String,
    tcti: Option<String>,
    cached_epoch: AtomicU64,
    io_lock: Mutex<()>,
}

impl Tpm2Anchor {
    pub fn new(nv_index: String, tcti: Option<String>) -> Self {
        Self {
            nv_index,
            tcti,
            cached_epoch: AtomicU64::new(0),
            io_lock: Mutex::new(()),
        }
    }

    fn run_tpm(&self, bin: &str, args: &[&str]) -> Result<Vec<u8>, String> {
        let mut cmd = Command::new(bin);
        cmd.args(args);
        if let Some(tcti) = &self.tcti {
            cmd.env("TPM2TOOLS_TCTI", tcti);
        }
        let out = cmd.output().map_err(|e| format!("{bin}: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(format!("{bin} failed ({}): {}", out.status, err.trim()));
        }
        Ok(out.stdout)
    }

    /// Probe whether the TPM is reachable.
    pub fn probe(&self) -> Result<(), String> {
        self.run_tpm("tpm2_getcap", &["properties-fixed"])?;
        Ok(())
    }

    fn read_counter(&self) -> Result<Option<u64>, String> {
        match self.run_tpm("tpm2_nvread", &["-C", "o", &self.nv_index]) {
            Ok(bytes) => {
                if bytes.len() < 8 {
                    return Err(format!("tpm2_nvread returned {} bytes, expected 8", bytes.len()));
                }
                Ok(Some(u64::from_be_bytes(bytes[..8].try_into().unwrap())))
            }
            Err(e) => {
                // Handle undefined or unwritten NV index.
                let el = e.to_ascii_lowercase();
                if el.contains("18b")
                    || el.contains("28b")
                    || el.contains("146") || el.contains("14a") || el.contains("before being initialized")
                    || el.contains("handle is not correct")
                    || el.contains("handle does not exist")
                    || el.contains("unwritten")
                {
                    Ok(None)
                } else {
                    Err(e)
                }
            }
        }
    }

    fn ensure_defined(&self) -> Result<(), String> {
        match self.run_tpm(
            "tpm2_nvdefine",
            &[
                &self.nv_index,
                "-C",
                "o",
                "-s",
                "8",
                "-a",
                "nt=counter|ownerread|ownerwrite|authread|authwrite",
                "-Q",
            ],
        ) {
            Ok(_) => Ok(()),
            Err(e) if e.contains("0x14c") || e.contains("already defined") => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn increment_to(&self, target_counter: u64) -> Result<(), String> {
        let mut cur = self.read_counter()?.unwrap_or(0);
        while cur < target_counter {
            self.run_tpm("tpm2_nvincrement", &["-C", "o", &self.nv_index, "-Q"])?;
            cur += 1;
        }
        Ok(())
    }
}

impl RollbackAnchor for Tpm2Anchor {
    fn label(&self) -> &'static str {
        "tpm2-nv-counter"
    }

    fn is_hardware_or_separate(&self) -> bool {
        true
    }

    fn check(&self, epoch: u64) -> Result<(), String> {
        let _g = self.io_lock.lock().unwrap();
        self.probe()?;
        match self.read_counter()? {
            Some(counter) => {
                let anchored = counter.saturating_sub(1);
                if anchored > epoch {
                    return Err(format!(
                        "rollback detected (TPM2 NV {}): stored state is at epoch {epoch} but TPM NV counter records epoch {anchored}",
                        self.nv_index
                    ));
                }
                let target = epoch.saturating_add(1);
                if counter < target {
                    self.increment_to(target)?;
                }
                self.cached_epoch.store(epoch, Ordering::Release);
                Ok(())
            }
            None => {
                self.ensure_defined()?;
                let target = epoch.saturating_add(1);
                self.increment_to(target)?;
                self.cached_epoch.store(epoch, Ordering::Release);
                Ok(())
            }
        }
    }

    fn advance(&self, epoch: u64) -> Result<(), String> {
        if epoch <= self.cached_epoch.load(Ordering::Acquire) {
            return Ok(());
        }
        let _g = self.io_lock.lock().unwrap();
        if epoch <= self.cached_epoch.load(Ordering::Acquire) {
            return Ok(());
        }
        let target = epoch.saturating_add(1);
        self.increment_to(target)?;
        self.cached_epoch.store(epoch, Ordering::Release);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_anchor_detects_rollback() {
        let dir = std::env::temp_dir().join(format!("ofs-anchor-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.anchor");
        let root = [0x42u8; 32];
        let a = FileAnchor::new(path.clone(), root, false);
        a.check(0).unwrap();
        a.advance(3).unwrap();
        // New instance at epoch 2 must fail closed.
        let a2 = FileAnchor::new(path.clone(), root, false);
        let err = a2.check(2).unwrap_err();
        assert!(err.contains("rollback detected"), "unexpected: {err}");
        // Epoch 3 succeeds.
        a2.check(3).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn separate_media_check_rejects_same_device() {
        let dir = std::env::temp_dir().join(format!("ofs-sepdev-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = dir.join("store");
        std::fs::create_dir_all(&store).unwrap();
        let anchor = dir.join("same.anchor");
        let err = check_separate_media(&anchor, &store).unwrap_err();
        assert!(err.contains("same filesystem/device"), "unexpected: {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
