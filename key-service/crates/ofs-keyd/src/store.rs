//! Immutable sealed-record storage.  Writes are synchronous and write-if-absent.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

#[derive(Debug)]
pub enum StoreError {
    Exists,
    NotFound,
    Io(String),
    Corrupt,
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

pub trait Store: Send + Sync {
    fn get(&self, key: &[u8]) -> Result<Vec<u8>, StoreError>;
    /// Persist `value` only if `key` is absent.  Returns Ok(()) on insert.
    /// If the key exists with the same bytes, returns Ok.  If it exists with
    /// different bytes, returns Exists.
    fn put_if_absent(&self, key: &[u8], value: &[u8]) -> Result<(), StoreError>;
    fn list_prefix(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError>;
    /// Overwrite.  Used for Raft log, vote and snapshots.  KEK records stay
    /// write-if-absent.
    fn put(&self, key: &[u8], value: &[u8]) -> Result<(), StoreError>;
    fn delete(&self, key: &[u8]) -> Result<(), StoreError>;
    /// Delete several keys.  Backends may make this one durable step.
    fn delete_many(&self, keys: &[Vec<u8>]) -> Result<(), StoreError> {
        for k in keys {
            self.delete(k)?;
        }
        Ok(())
    }
}

/* ---------------------------------------------------------- standalone */

pub struct DirStore {
    root: PathBuf,
    lock: Mutex<()>,
}

impl DirStore {
    pub fn open(root: &Path) -> Result<Self, StoreError> {
        fs::create_dir_all(root).map_err(|e| StoreError::Io(e.to_string()))?;
        Ok(Self {
            root: root.to_path_buf(),
            lock: Mutex::new(()),
        })
    }

    fn path_for(&self, key: &[u8]) -> PathBuf {
        self.root.join(hex::encode(key))
    }

    fn write_atomic(&self, path: &Path, value: &[u8], exclusive: bool) -> Result<(), StoreError> {
        let mut nonce = [0u8; 8];
        rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut nonce);
        let tmp = self.root.join(format!(".{}.tmp", hex::encode(nonce)));
        {
            let mut f = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .map_err(|e| StoreError::Io(e.to_string()))?;
            f.write_all(value)
                .map_err(|e| StoreError::Io(e.to_string()))?;
            f.sync_all().map_err(|e| StoreError::Io(e.to_string()))?;
        }
        if exclusive && path.exists() {
            let _ = fs::remove_file(&tmp);
            let cur = fs::read(path).map_err(|e| StoreError::Io(e.to_string()))?;
            if cur == value {
                return Ok(());
            }
            return Err(StoreError::Exists);
        }
        fs::rename(&tmp, path).map_err(|e| StoreError::Io(e.to_string()))?;
        let dir = File::open(&self.root).map_err(|e| StoreError::Io(e.to_string()))?;
        dir.sync_all().map_err(|e| StoreError::Io(e.to_string()))?;
        Ok(())
    }
}

impl Store for DirStore {
    fn get(&self, key: &[u8]) -> Result<Vec<u8>, StoreError> {
        match fs::read(self.path_for(key)) {
            Ok(v) => Ok(v),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(StoreError::NotFound),
            Err(e) => Err(StoreError::Io(e.to_string())),
        }
    }

    fn put_if_absent(&self, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        let _g = self.lock.lock().unwrap();
        let path = self.path_for(key);
        if path.exists() {
            let cur = fs::read(&path).map_err(|e| StoreError::Io(e.to_string()))?;
            if cur == value {
                return Ok(());
            }
            return Err(StoreError::Exists);
        }
        self.write_atomic(&path, value, true)
    }

    fn put(&self, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        let _g = self.lock.lock().unwrap();
        self.write_atomic(&self.path_for(key), value, false)
    }

    fn delete(&self, key: &[u8]) -> Result<(), StoreError> {
        let _g = self.lock.lock().unwrap();
        match fs::remove_file(self.path_for(key)) {
            Ok(()) => {
                let dir = File::open(&self.root).map_err(|e| StoreError::Io(e.to_string()))?;
                dir.sync_all().map_err(|e| StoreError::Io(e.to_string()))?;
                Ok(())
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(StoreError::Io(e.to_string())),
        }
    }

    fn delete_many(&self, keys: &[Vec<u8>]) -> Result<(), StoreError> {
        if keys.is_empty() {
            return Ok(());
        }
        let _g = self.lock.lock().unwrap();
        for k in keys {
            match fs::remove_file(self.path_for(k)) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(StoreError::Io(e.to_string())),
            }
        }
        let dir = File::open(&self.root).map_err(|e| StoreError::Io(e.to_string()))?;
        dir.sync_all().map_err(|e| StoreError::Io(e.to_string()))?;
        Ok(())
    }

    /// Reads the matching files on up to 8 threads: startup reads every
    /// KEK record.
    fn list_prefix(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError> {
        let want = hex::encode(prefix);
        let mut names = Vec::new();
        let rd = fs::read_dir(&self.root).map_err(|e| StoreError::Io(e.to_string()))?;
        for ent in rd {
            let ent = ent.map_err(|e| StoreError::Io(e.to_string()))?;
            let name = ent.file_name();
            let name = name.to_string_lossy();
            if name.ends_with(".tmp") || !name.starts_with(&want) {
                continue;
            }
            let key = hex::decode(name.as_bytes()).map_err(|_| StoreError::Corrupt)?;
            names.push((key, ent.path()));
        }
        let threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1).clamp(1, 8);
        let per = names.len().div_ceil(threads).max(1);
        let parts: Vec<Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError>> = std::thread::scope(|s| {
            let hs: Vec<_> = names
                .chunks(per)
                .map(|part| {
                    s.spawn(move || {
                        let mut out = Vec::with_capacity(part.len());
                        for (key, path) in part {
                            match fs::read(path) {
                                Ok(v) => out.push((key.clone(), v)),
                                // Deleted between listing and reading.
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                                Err(e) => return Err(StoreError::Io(e.to_string())),
                            }
                        }
                        Ok(out)
                    })
                })
                .collect();
            hs.into_iter()
                .map(|h| h.join().unwrap_or_else(|_| Err(StoreError::Io("reader thread".into()))))
                .collect()
        });
        let mut out = Vec::with_capacity(names.len());
        for p in parts {
            out.extend(p?);
        }
        Ok(out)
    }
}

/* -------------------------------------------------------------- trove */

/// Client for the pvfs2-keydb Unix socket.
///
/// Request:  u8 op | u16 klen | key | u32 vlen | value
/// Response: u8 status | u32 vlen | value
///   op 1 GET, 2 PUTONCE, 3 LIST
///   status 0 ok, 1 notfound, 2 exists, 3 error
pub struct TroveStore {
    socket: PathBuf,
}

impl TroveStore {
    pub fn new(socket: PathBuf) -> Self {
        Self { socket }
    }

    fn rpc(&self, op: u8, key: &[u8], value: &[u8]) -> Result<(u8, Vec<u8>), StoreError> {
        let mut s = UnixStream::connect(&self.socket).map_err(|e| StoreError::Io(e.to_string()))?;
        s.set_read_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| StoreError::Io(e.to_string()))?;
        s.set_write_timeout(Some(Duration::from_secs(5)))
            .map_err(|e| StoreError::Io(e.to_string()))?;
        let mut req = Vec::with_capacity(1 + 2 + key.len() + 4 + value.len());
        req.push(op);
        req.extend_from_slice(&(key.len() as u16).to_le_bytes());
        req.extend_from_slice(key);
        req.extend_from_slice(&(value.len() as u32).to_le_bytes());
        req.extend_from_slice(value);
        s.write_all(&req)
            .map_err(|e| StoreError::Io(e.to_string()))?;
        let mut hdr = [0u8; 5];
        s.read_exact(&mut hdr)
            .map_err(|e| StoreError::Io(e.to_string()))?;
        let status = hdr[0];
        let n = u32::from_le_bytes(hdr[1..5].try_into().unwrap()) as usize;
        if n > 256 * 1024 {
            return Err(StoreError::Corrupt);
        }
        let mut val = vec![0u8; n];
        if n > 0 {
            s.read_exact(&mut val)
                .map_err(|e| StoreError::Io(e.to_string()))?;
        }
        Ok((status, val))
    }
}

impl Store for TroveStore {
    fn get(&self, key: &[u8]) -> Result<Vec<u8>, StoreError> {
        let (st, val) = self.rpc(1, key, &[])?;
        match st {
            0 => Ok(val),
            1 => Err(StoreError::NotFound),
            _ => Err(StoreError::Io(format!("keydb status {st}"))),
        }
    }

    fn put_if_absent(&self, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        let (st, _) = self.rpc(2, key, value)?;
        match st {
            0 => Ok(()),
            2 => {
                // identical retry is success
                match self.get(key) {
                    Ok(cur) if cur == value => Ok(()),
                    Ok(_) => Err(StoreError::Exists),
                    Err(e) => Err(e),
                }
            }
            _ => Err(StoreError::Io(format!("keydb status {st}"))),
        }
    }

    fn put(&self, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        let (st, _) = self.rpc(4, key, value)?;
        if st == 0 { Ok(()) } else { Err(StoreError::Io(format!("keydb put {st}"))) }
    }
    fn delete(&self, key: &[u8]) -> Result<(), StoreError> {
        let (st, _) = self.rpc(5, key, &[])?;
        if st == 0 { Ok(()) } else { Err(StoreError::Io(format!("keydb del {st}"))) }
    }
    fn list_prefix(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError> {
        let mut all = Vec::new();
        let mut cursor = Vec::new();
        loop {
            let (st, val) = self.rpc(3, prefix, &cursor)?;
            if st != 0 {
                return Err(StoreError::Io(format!("keydb list status {st}")));
            }
            let (page, next) = decode_list_page(&val)?;
            let done = next.is_empty() || page.is_empty();
            all.extend(page);
            if done {
                return Ok(all);
            }
            cursor = next;
        }
    }
}

fn decode_list_page(val: &[u8]) -> Result<(Vec<(Vec<u8>, Vec<u8>)>, Vec<u8>), StoreError> {
    let mut out = Vec::new();
    let mut i = 0;
    let mut last = Vec::new();
    while i + 2 <= val.len() {
        let klen = u16::from_le_bytes(val[i..i + 2].try_into().unwrap()) as usize;
        i += 2;
        if i + klen + 4 > val.len() {
            return Err(StoreError::Corrupt);
        }
        let key = val[i..i + klen].to_vec();
        i += klen;
        let vlen = u32::from_le_bytes(val[i..i + 4].try_into().unwrap()) as usize;
        i += 4;
        if i + vlen > val.len() {
            return Err(StoreError::Corrupt);
        }
        let value = val[i..i + vlen].to_vec();
        i += vlen;
        last = key.clone();
        out.push((key, value));
    }
    // A short page means the helper has no more records.
    if out.len() < 64 {
        last.clear();
    }
    Ok((out, last))
}

/// In-memory store for unit tests.
pub struct MemStore {
    map: Mutex<HashMap<Vec<u8>, Vec<u8>>>,
}

impl MemStore {
    pub fn new() -> Self {
        Self {
            map: Mutex::new(HashMap::new()),
        }
    }
}

impl Store for MemStore {
    fn get(&self, key: &[u8]) -> Result<Vec<u8>, StoreError> {
        self.map
            .lock()
            .unwrap()
            .get(key)
            .cloned()
            .ok_or(StoreError::NotFound)
    }
    fn put_if_absent(&self, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        let mut m = self.map.lock().unwrap();
        if let Some(cur) = m.get(key) {
            if cur == value {
                return Ok(());
            }
            return Err(StoreError::Exists);
        }
        m.insert(key.to_vec(), value.to_vec());
        Ok(())
    }
    fn list_prefix(&self, prefix: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, StoreError> {
        Ok(self
            .map
            .lock()
            .unwrap()
            .iter()
            .filter(|(k, _)| k.starts_with(prefix))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect())
    }
    fn put(&self, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        self.map.lock().unwrap().insert(key.to_vec(), value.to_vec());
        Ok(())
    }
    fn delete(&self, key: &[u8]) -> Result<(), StoreError> {
        self.map.lock().unwrap().remove(key);
        Ok(())
    }
}
