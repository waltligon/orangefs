//! Sealed export and restore validation.
//!
//! Restore itself is applied through the Raft log.  This module only
//! builds and checks the backup blob.

use crate::state::Service;
use ofs_key_proto::*;
use zeroize::Zeroize;

pub fn export_sealed(svc: &Service) -> Result<Vec<u8>, String> {
    // sm.keys is the replicated source of truth.  A node that installed a
    // snapshot may not have replayed every per-version store write.
    let sm_bytes = svc.store.get(b"raft/sm").map_err(|e| e.to_string())?;
    let sm: crate::consensus::SmData = postcard::from_bytes(&sm_bytes).map_err(|e| e.to_string())?;
    let mut rows: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    for (name, sealed) in &sm.keys {
        let Some((left, ver_s)) = name.rsplit_once('/') else { continue };
        let Some((fs_s, kek)) = left.split_once('/') else { continue };
        let fs: u32 = fs_s.parse().map_err(|_| "bad fs")?;
        let ver: u32 = ver_s.parse().map_err(|_| "bad version")?;
        rows.push((record_key(KIND_KEK, fs, kek, ver), sealed.clone()));
    }
    rows.sort_by(|a, b| a.0.cmp(&b.0));
    let mut plain = Vec::new();
    plain.extend_from_slice(&(rows.len() as u32).to_le_bytes());
    for (k, v) in rows {
        plain.extend_from_slice(&(k.len() as u16).to_le_bytes());
        plain.extend_from_slice(&k);
        plain.extend_from_slice(&(v.len() as u32).to_le_bytes());
        plain.extend_from_slice(&v);
    }
    let sealed = seal_record(&svc.root, KIND_META, 0, "export", 0, &plain).map_err(|_| "export seal".to_string());
    plain.zeroize();
    sealed
}

/// Decode and unseal every record.  Does not write.
pub fn decode_restore(svc: &Service, blob: &[u8]) -> Result<Vec<(u32, String, u32, Vec<u8>)>, String> {
    let mut plain = unseal_record(&svc.root, KIND_META, 0, "export", 0, blob).map_err(|_| "restore unseal")?;
    if plain.len() < 4 {
        plain.zeroize();
        return Err("short export".into());
    }
    let n = u32::from_le_bytes(plain[0..4].try_into().unwrap()) as usize;
    let mut i = 4;
    let mut pending = Vec::new();
    for _ in 0..n {
        if i + 2 > plain.len() {
            plain.zeroize();
            return Err("trunc".into());
        }
        let klen = u16::from_le_bytes(plain[i..i + 2].try_into().unwrap()) as usize;
        i += 2;
        if i + klen + 4 > plain.len() {
            plain.zeroize();
            return Err("trunc".into());
        }
        let key = &plain[i..i + klen];
        i += klen;
        let vlen = u32::from_le_bytes(plain[i..i + 4].try_into().unwrap()) as usize;
        i += 4;
        if i + vlen > plain.len() {
            plain.zeroize();
            return Err("trunc".into());
        }
        let val = &plain[i..i + vlen];
        i += vlen;
        let (fs, kek, ver) = crate::state::parse_record_key(key)?;
        let mut pt = unseal_record(&svc.root, KIND_KEK, fs, &kek, ver, val).map_err(|_| "record unseal")?;
        let ok = pt.len() == 32;
        pt.zeroize();
        if !ok {
            plain.zeroize();
            return Err("record length".into());
        }
        pending.push((fs, kek, ver, val.to_vec()));
    }
    plain.zeroize();
    Ok(pending)
}
