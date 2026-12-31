//! Per-version wrapping keys (VWK) for backup-safe cryptographic retirement.
//!
//! Each KEK version is sealed under its own random 32-byte VWK with a `VK1\0`
//! envelope before being written to the main store, Raft snapshots, or Export
//! backups.  VWKs are persisted in a separate wrapping-key store outside the
//! main data store and are never included in Export backups.
//!
//! Retiring a KEK version destroys its VWK (zeroized in memory and atomically
//! removed from the wrap-key store), rendering any pre-retire store backup or
//! pre-retire Export blob cryptographically unrecoverable for the retired
//! version even if an attacker holds the root key.

use ofs_key_proto::{seal_record, unseal_record, KIND_KEK, KIND_META, KIND_WRAP, VK1_MAGIC};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use zeroize::Zeroize;

const WRAP_STORE_SEAL_ID: &str = "wrap-keys-v1";

#[derive(Serialize, Deserialize, Default)]
struct WrapStoreBlob {
    /// "fs/kek/ver" -> 32-byte VWK
    keys: BTreeMap<String, [u8; 32]>,
}

fn vwk_key(fs: u32, kek_id: &str, version: u32) -> String {
    format!("{fs}/{kek_id}/{version}")
}

pub fn is_vk1(sealed: &[u8]) -> bool {
    sealed.len() >= 4 && &sealed[..4] == VK1_MAGIC
}

/// Seal a 32-byte KEK under a per-version wrapping key `vwk` into a `VK1\0` record.
pub fn wrap_kek_v1(
    vwk: &[u8; 32],
    fs: u32,
    kek_id: &str,
    version: u32,
    kek: &[u8; 32],
) -> Result<Vec<u8>, String> {
    let inner = seal_record(vwk, KIND_KEK, fs, kek_id, version, kek)
        .map_err(|_| "seal kek under vwk".to_string())?;
    let mut out = Vec::with_capacity(4 + inner.len());
    out.extend_from_slice(VK1_MAGIC);
    out.extend_from_slice(&inner);
    Ok(out)
}

/// Seal a 32-byte VWK under `root` for Raft transport / snapshot of active versions.
pub fn seal_vwk(
    root: &[u8; 32],
    fs: u32,
    kek_id: &str,
    version: u32,
    vwk: &[u8; 32],
) -> Result<Vec<u8>, String> {
    seal_record(root, KIND_WRAP, fs, kek_id, version, vwk)
        .map_err(|_| "seal vwk under root".to_string())
}

/// Unseal a 32-byte VWK from Raft transport / snapshot under `root`.
pub fn unseal_vwk(
    root: &[u8; 32],
    fs: u32,
    kek_id: &str,
    version: u32,
    sealed_vwk: &[u8],
) -> Result<[u8; 32], String> {
    let mut pt = unseal_record(root, KIND_WRAP, fs, kek_id, version, sealed_vwk)
        .map_err(|_| "unseal vwk".to_string())?;
    if pt.len() != 32 {
        pt.zeroize();
        return Err("vwk length".into());
    }
    let mut vwk = [0u8; 32];
    vwk.copy_from_slice(&pt);
    pt.zeroize();
    Ok(vwk)
}

/// Unseal a KEK record: handles both `VK1\0` (VWK-wrapped) and legacy v1
/// (directly root-sealed) records.
pub fn unseal_kek_record(
    root: &[u8; 32],
    wrap_keys: &WrapKeyStore,
    fs: u32,
    kek_id: &str,
    version: u32,
    sealed: &[u8],
) -> Result<[u8; 32], String> {
    if is_vk1(sealed) {
        let mut vwk = wrap_keys.get(fs, kek_id, version).ok_or_else(|| {
            format!("wrapping key for {fs}/{kek_id} v{version} is absent or destroyed (retired)")
        })?;
        let res = unseal_record(&vwk, KIND_KEK, fs, kek_id, version, &sealed[4..]);
        vwk.zeroize();
        let mut pt = res.map_err(|_| format!("unseal VK1 KEK {fs}/{kek_id} v{version}"))?;
        if pt.len() != 32 {
            pt.zeroize();
            return Err("KEK length".into());
        }
        let mut kek = [0u8; 32];
        kek.copy_from_slice(&pt);
        pt.zeroize();
        Ok(kek)
    } else {
        // Legacy format: directly sealed under root.
        let mut pt = unseal_record(root, KIND_KEK, fs, kek_id, version, sealed)
            .map_err(|_| format!("unseal legacy KEK {fs}/{kek_id} v{version}"))?;
        if pt.len() != 32 {
            pt.zeroize();
            return Err("KEK length".into());
        }
        let mut kek = [0u8; 32];
        kek.copy_from_slice(&pt);
        pt.zeroize();
        Ok(kek)
    }
}

pub struct WrapKeyStore {
    path: PathBuf,
    root: [u8; 32],
    map: RwLock<BTreeMap<String, [u8; 32]>>,
}

impl Drop for WrapKeyStore {
    fn drop(&mut self) {
        for v in self.map.get_mut().values_mut() {
            v.zeroize();
        }
        self.root.zeroize();
    }
}

impl WrapKeyStore {
    pub fn open(path: PathBuf, root: [u8; 32]) -> Result<Self, String> {
        let map = match std::fs::read(&path) {
            Ok(bytes) => {
                let mut pt = unseal_record(&root, KIND_META, 0, WRAP_STORE_SEAL_ID, 1, &bytes)
                    .map_err(|_| {
                        format!(
                            "wrap-key store {} does not open under this root key",
                            path.display()
                        )
                    })?;
                let parsed: Result<WrapStoreBlob, _> = postcard::from_bytes(&pt);
                pt.zeroize();
                parsed
                    .map_err(|e| format!("corrupt wrap-key store {}: {e}", path.display()))?
                    .keys
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(e) => return Err(format!("read wrap-key store {}: {e}", path.display())),
        };
        Ok(Self {
            path,
            root,
            map: RwLock::new(map),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn get(&self, fs: u32, kek_id: &str, version: u32) -> Option<[u8; 32]> {
        self.map.read().get(&vwk_key(fs, kek_id, version)).copied()
    }

    pub fn put(&self, fs: u32, kek_id: &str, version: u32, vwk: [u8; 32]) -> Result<(), String> {
        let mut g = self.map.write();
        g.insert(vwk_key(fs, kek_id, version), vwk);
        self.persist_locked(&g)
    }

    pub fn put_many(&self, entries: Vec<(u32, String, u32, [u8; 32])>) -> Result<(), String> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut g = self.map.write();
        for (fs, kek, ver, vwk) in entries {
            g.insert(vwk_key(fs, &kek, ver), vwk);
        }
        self.persist_locked(&g)
    }

    /// Zeroize and permanently destroy every VWK for `(fs, kek_id)` with
    /// `version <= upto`, then atomically rewrite and fsync the store file.
    pub fn destroy_upto(&self, fs: u32, kek_id: &str, upto: u32) -> Result<usize, String> {
        let prefix = format!("{fs}/{kek_id}/");
        let mut g = self.map.write();
        let to_remove: Vec<String> = g
            .keys()
            .filter(|k| {
                k.strip_prefix(&prefix)
                    .and_then(|v| v.parse::<u32>().ok())
                    .map(|v| v <= upto)
                    .unwrap_or(false)
            })
            .cloned()
            .collect();
        let n = to_remove.len();
        if n == 0 {
            return Ok(0);
        }
        for k in to_remove {
            if let Some(mut vwk) = g.remove(&k) {
                vwk.zeroize();
            }
        }
        self.persist_locked(&g)?;
        Ok(n)
    }

    /// Export sealed VWKs ONLY for the provided active key names (for Raft
    /// snapshots).  Retired keys are never in `active_names`, so their VWKs
    /// are never included.
    pub fn export_active_sealed<'a>(
        &self,
        active_names: impl IntoIterator<Item = &'a String>,
    ) -> BTreeMap<String, Vec<u8>> {
        let g = self.map.read();
        let mut out = BTreeMap::new();
        for name in active_names {
            let Some(vwk) = g.get(name) else { continue };
            let Some((left, ver_s)) = name.rsplit_once('/') else { continue };
            let Some((fs_s, kek)) = left.split_once('/') else { continue };
            let (Ok(fs), Ok(ver)) = (fs_s.parse::<u32>(), ver_s.parse::<u32>()) else { continue };
            if let Ok(sealed) = seal_vwk(&self.root, fs, kek, ver, vwk) {
                out.insert(name.clone(), sealed);
            }
        }
        out
    }

    fn persist_locked(&self, map: &BTreeMap<String, [u8; 32]>) -> Result<(), String> {
        use std::io::Write;
        if let Some(dir) = self.path.parent() {
            if !dir.as_os_str().is_empty() {
                std::fs::create_dir_all(dir)
                    .map_err(|e| format!("create wrap-key dir {}: {e}", dir.display()))?;
            }
        }
        let blob = WrapStoreBlob { keys: map.clone() };
        let mut raw = postcard::to_allocvec(&blob).map_err(|e| format!("encode wrap-keys: {e}"))?;
        let sealed = seal_record(&self.root, KIND_META, 0, WRAP_STORE_SEAL_ID, 1, &raw)
            .map_err(|_| "seal wrap-keys".to_string());
        raw.zeroize();
        let sealed = sealed?;
        let tmp = self.path.with_extension("tmp");
        {
            let mut f = std::fs::File::create(&tmp)
                .map_err(|e| format!("create wrap-key tmp: {e}"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                f.set_permissions(std::fs::Permissions::from_mode(0o600))
                    .map_err(|e| format!("chmod wrap-key tmp: {e}"))?;
            }
            f.write_all(&sealed).map_err(|e| format!("write wrap-keys: {e}"))?;
            f.sync_all().map_err(|e| format!("sync wrap-keys: {e}"))?;
        }
        std::fs::rename(&tmp, &self.path).map_err(|e| format!("rename wrap-keys: {e}"))?;
        if let Some(dir) = self.path.parent() {
            let dpath = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
            if let Ok(d) = std::fs::File::open(dpath) {
                let _ = d.sync_all();
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retire_destroys_vwk_and_blocks_pre_retire_backup_recovery() {
        let dir = std::env::temp_dir().join(format!("ofs-vwk-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("wrapkeys");
        let root = [0x11u8; 32];
        let store = WrapKeyStore::open(path.clone(), root).unwrap();

        let vwk1 = [0xA1u8; 32];
        let vwk2 = [0xA2u8; 32];
        let kek1 = [0xB1u8; 32];
        let kek2 = [0xB2u8; 32];

        store.put(7, "org/data", 1, vwk1).unwrap();
        store.put(7, "org/data", 2, vwk2).unwrap();

        // Simulate a pre-retire backup of both sealed KEK records.
        let backup_v1 = wrap_kek_v1(&vwk1, 7, "org/data", 1, &kek1).unwrap();
        let backup_v2 = wrap_kek_v1(&vwk2, 7, "org/data", 2, &kek2).unwrap();

        // Before retire: both unseal.
        assert_eq!(unseal_kek_record(&root, &store, 7, "org/data", 1, &backup_v1).unwrap(), kek1);
        assert_eq!(unseal_kek_record(&root, &store, 7, "org/data", 2, &backup_v2).unwrap(), kek2);

        // Retire v1: VWK1 is destroyed.
        assert_eq!(store.destroy_upto(7, "org/data", 1).unwrap(), 1);

        // Even with the pre-retire backup AND the root key AND a fresh reload from disk,
        // v1 cannot be recovered, while v2 still unseals.
        let reloaded = WrapKeyStore::open(path.clone(), root).unwrap();
        assert!(unseal_kek_record(&root, &reloaded, 7, "org/data", 1, &backup_v1).is_err());
        // Direct root-key unseal of the VK1 payload also fails.
        assert!(unseal_record(&root, KIND_KEK, 7, "org/data", 1, &backup_v1[4..]).is_err());
        assert_eq!(unseal_kek_record(&root, &reloaded, 7, "org/data", 2, &backup_v2).unwrap(), kek2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
