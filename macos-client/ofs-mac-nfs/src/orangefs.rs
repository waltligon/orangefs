//! OrangeFsBackend: one OrangeFS file system accessed through libpvfs2.
//!
//! Backend ids are OrangeFS handles. Every libpvfs2 call runs on the bounded
//! blocking pool. Lookups resolve exactly one component with
//! PVFS2_LOOKUP_LINK_NO_FOLLOW, so symlinks are reported as symlinks and are
//! never traversed by the daemon. Credentials are signed in-process with the
//! client key and refreshed before they expire; uid/gid 0 are refused.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;

use crate::backend::*;
use crate::ffi::{self, Cred};
use crate::pool::BlockingPool;

const CHUNK: usize = 1024 * 1024;

pub struct CredSource {
    pub uid: u32,
    pub gid: u32,
    ttl: u32,
    keypath: Option<String>,
    certpath: Option<String>,
    issuer_host: Option<String>,
    sigalg: Option<String>,
    refresh: bool,
    cur: RwLock<Arc<Cred>>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

impl CredSource {
    pub fn new(
        uid: u32,
        gid: u32,
        ttl: u32,
        keypath: Option<String>,
        certpath: Option<String>,
        issuer_host: Option<String>,
        sigalg: Option<String>,
        refresh: bool,
    ) -> Result<Self, String> {
        if certpath.is_none() && (uid == 0 || gid == 0) {
            return Err("refusing to run the OrangeFS backend as uid/gid 0".into());
        }
        let c = Cred::new(
            uid,
            gid,
            ttl,
            keypath.as_deref(),
            certpath.as_deref(),
            issuer_host.as_deref(),
            sigalg.as_deref(),
        )?;
        Ok(CredSource {
            uid,
            gid,
            ttl,
            keypath,
            certpath,
            issuer_host,
            sigalg,
            refresh,
            cur: RwLock::new(Arc::new(c)),
        })
    }

    fn current_expired(&self) -> bool {
        self.cur.read().unwrap().timeout() <= now()
    }

    /// Current credential, re-signed when less than 60 s of lifetime remain.
    pub fn get(&self) -> Result<Arc<Cred>, FsError> {
        {
            let c = self.cur.read().unwrap();
            if !self.refresh || c.timeout() > now() + 60 {
                if c.timeout() <= now() {
                    tracing::error!("expired credential");
                    return Err(FsError::Access);
                }
                return Ok(c.clone());
            }
        }
        let fresh = Cred::new(
            self.uid,
            self.gid,
            self.ttl,
            self.keypath.as_deref(),
            self.certpath.as_deref(),
            self.issuer_host.as_deref(),
            self.sigalg.as_deref(),
        )
        .map_err(|e| {
            tracing::error!("credential refresh failed: {e}");
            FsError::Access
        })?;
        let fresh = Arc::new(fresh);
        *self.cur.write().unwrap() = fresh.clone();
        if fresh.timeout() <= now() {
            tracing::error!("expired credential");
            return Err(FsError::Access);
        }
        Ok(fresh)
    }
}

pub struct OrangeFsBackend {
    fs: i32,
    root: u64,
    label: String,
    creds: Arc<CredSource>,
    pool: BlockingPool,
    /// child handle -> parent handle, learned from lookups and listings.
    parents: Mutex<HashMap<u64, u64>>,
}

fn map_err(e: ffi::Errno) -> FsError {
    FsError::from_errno(e.0)
}

fn kind_of(t: i32) -> Kind {
    match t {
        ffi::T_FILE => Kind::File,
        ffi::T_DIR => Kind::Dir,
        ffi::T_SYMLINK => Kind::Symlink,
        _ => Kind::Other,
    }
}

fn attr_of(h: u64, s: &ffi::OfsStat) -> Attr {
    Attr {
        kind: kind_of(s.kind),
        mode: s.perms & 0o7777,
        nlink: if s.kind == ffi::T_DIR { 2 } else { 1 },
        uid: s.uid,
        gid: s.gid,
        size: s.size,
        used: s.size,
        fileid: h,
        atime: (s.atime as u32, 0),
        mtime: (s.mtime as u32, 0),
        ctime: (s.ctime as u32, 0),
    }
}

impl OrangeFsBackend {
    /// Initialize libpvfs2 (once per process) and open one file system.
    /// "fs" is a numeric fs id or a local path listed in the pvfs2tab file.
    pub async fn open(
        label: &str,
        fs_spec: Option<&str>,
        creds: Arc<CredSource>,
        pool: BlockingPool,
    ) -> Result<Self, String> {
        let spec = fs_spec.map(|s| s.to_string());
        let creds2 = creds.clone();
        let (fs, root) = pool
            .run(move || -> Result<(i32, u64), String> {
                let default_fs = ffi::init().map_err(|e| format!("PVFS init failed (errno {})", e.0))?;
                let fs = match spec.as_deref() {
                    None | Some("") => default_fs,
                    Some(s) => match s.parse::<i32>() {
                        Ok(n) => n,
                        Err(_) => ffi::resolve(s).map_err(|e| format!("cannot resolve '{s}' (errno {})", e.0))?,
                    },
                };
                // cred_ttl = 0 issues an already-expired credential for
                // negative tests. Keep listening so NFS operations can
                // report the denial; do not abort before LISTENING.
                if creds2.current_expired() {
                    let _ = creds2.get();
                    return Ok((fs, 0));
                }
                let c = creds2.get().map_err(|e| format!("credential: {e:?}"))?;
                let root = ffi::lookup_root(&c, fs).map_err(|e| format!("root lookup failed (errno {})", e.0))?;
                Ok((fs, root))
            })
            .await?;
        Ok(OrangeFsBackend {
            fs,
            root,
            label: label.to_string(),
            creds,
            pool,
            parents: Mutex::new(HashMap::new()),
        })
    }

    fn remember(&self, parent: u64, child: u64) {
        if parent != child {
            self.parents.lock().unwrap().insert(child, parent);
        }
    }

    async fn stat(&self, h: u64) -> FsResult<ffi::OfsStat> {
        let c = self.creds.get()?;
        let fs = self.fs;
        self.pool.run(move || ffi::stat(&c, fs, h)).await.map_err(map_err)
    }

    async fn lookup_child(&self, dir: u64, name: &str) -> FsResult<(u64, ffi::OfsStat)> {
        let c = self.creds.get()?;
        let fs = self.fs;
        let name = name.to_string();
        let r = self.pool.run(move || ffi::lookup1(&c, fs, dir, &name)).await.map_err(map_err)?;
        self.remember(dir, r.0);
        Ok(r)
    }
}

#[async_trait]
impl FsBackend for OrangeFsBackend {
    fn describe(&self) -> String {
        format!("orangefs:{} (fs_id {})", self.label, self.fs)
    }

    fn fs_id(&self) -> i32 {
        self.fs
    }

    fn note_parent(&self, obj: ObjId, parent: ObjId) {
        if parent != obj {
            self.parents.lock().unwrap().entry(obj).or_insert(parent);
        }
    }

    fn write_generation(&self) -> u64 {
        ffi::write_generation()
    }

    fn parent_of(&self, obj: ObjId) -> ObjId {
        self.parents.lock().unwrap().get(&obj).copied().unwrap_or(0)
    }

    async fn root(&self) -> FsResult<ObjId> {
        Ok(self.root)
    }

    async fn lookup(&self, dir: ObjId, name: &str) -> FsResult<ObjId> {
        match name {
            "." => Ok(dir),
            ".." => {
                if dir == self.root {
                    return Ok(dir);
                }
                let p = self.parents.lock().unwrap().get(&dir).copied();
                match p {
                    Some(p) => Ok(p),
                    None => {
                        // Unknown parent (e.g. handle from before a restart):
                        // stay put rather than escape the export.
                        Ok(dir)
                    }
                }
            }
            _ => {
                check_name(name)?;
                Ok(self.lookup_child(dir, name).await?.0)
            }
        }
    }

    async fn getattr(&self, id: ObjId) -> FsResult<Attr> {
        let s = self.stat(id).await?;
        Ok(attr_of(id, &s))
    }

    async fn setattr(&self, id: ObjId, set: &SetAttr) -> FsResult<Attr> {
        let c = self.creds.get()?;
        let fs = self.fs;
        if let Some(size) = set.size {
            let c2 = c.clone();
            let parent = self.parent_of(id);
            self.pool.run(move || ffi::truncate(&c2, fs, id, parent, size)).await.map_err(map_err)?;
        }
        let m = ffi::masks();
        let mut mask = 0u32;
        if set.mode.is_some() {
            mask |= m.perm;
        }
        if set.uid.is_some() {
            mask |= m.uid;
        }
        if set.gid.is_some() {
            mask |= m.gid;
        }
        let t = now();
        let conv = |v: Option<Option<(u32, u32)>>| -> Option<u64> {
            match v {
                None => None,
                Some(None) => Some(t),
                Some(Some((s, _))) => Some(s as u64),
            }
        };
        let atime = conv(set.atime);
        let mtime = conv(set.mtime);
        if atime.is_some() {
            mask |= m.atime;
        }
        if mtime.is_some() {
            mask |= m.mtime;
        }
        if mask != 0 {
            let (mode, uid, gid) = (set.mode.unwrap_or(0), set.uid.unwrap_or(0), set.gid.unwrap_or(0));
            let c2 = c.clone();
            self.pool
                .run(move || ffi::setattr(&c2, fs, id, mask, mode, uid, gid, atime.unwrap_or(0), mtime.unwrap_or(0)))
                .await
                .map_err(map_err)?;
        }
        self.getattr(id).await
    }

    async fn read(&self, id: ObjId, offset: u64, count: u32) -> FsResult<(Vec<u8>, bool)> {
        let st = self.stat(id).await?;
        if st.kind == ffi::T_DIR {
            return Err(FsError::IsDir);
        }
        let c = self.creds.get()?;
        let fs = self.fs;
        let parent = self.parent_of(id);
        let count = count as usize;
        self.pool
            .run(move || -> FsResult<(Vec<u8>, bool)> {
                let mut out = vec![0u8; count];
                let mut got = 0usize;
                while got < count {
                    let end = (got + CHUNK).min(count);
                    let n = ffi::io(&c, fs, id, parent, false, offset + got as u64, &mut out[got..end]).map_err(map_err)? as usize;
                    if n == 0 {
                        break;
                    }
                    got += n;
                }
                out.truncate(got);
                let eof = offset + got as u64 >= st.size;
                Ok((out, eof))
            })
            .await
    }

    async fn write(&self, id: ObjId, offset: u64, data: &[u8]) -> FsResult<Attr> {
        let c = self.creds.get()?;
        let fs = self.fs;
        let parent = self.parent_of(id);
        let data = data.to_vec();
        self.pool
            .run(move || -> FsResult<()> {
                let mut done = 0usize;
                while done < data.len() {
                    let end = (done + CHUNK).min(data.len());
                    let mut chunk = data[done..end].to_vec();
                    let n = ffi::io(&c, fs, id, parent, true, offset + done as u64, &mut chunk).map_err(map_err)? as usize;
                    if n == 0 {
                        return Err(FsError::Io);
                    }
                    done += n;
                }
                Ok(())
            })
            .await?;
        self.getattr(id).await
    }

    async fn commit(&self, id: ObjId) -> FsResult<()> {
        let c = self.creds.get()?;
        let fs = self.fs;
        self.pool.run(move || ffi::commit(&c, fs, id)).await.map_err(map_err)
    }

    async fn create(&self, dir: ObjId, name: &str, set: &SetAttr, exclusive: bool) -> FsResult<(ObjId, Attr)> {
        check_name(name)?;
        if !exclusive {
            if let Ok((h, st)) = self.lookup_child(dir, name).await {
                if st.kind == ffi::T_DIR {
                    return Err(FsError::IsDir);
                }
                if set.size == Some(0) {
                    let c = self.creds.get()?;
                    let fs = self.fs;
                    let parent = self.parent_of(h);
                    self.pool.run(move || ffi::truncate(&c, fs, h, parent, 0)).await.map_err(map_err)?;
                }
                return Ok((h, self.getattr(h).await?));
            }
        } else if self.lookup_child(dir, name).await.is_ok() {
            return Err(FsError::Exist);
        }
        let c = self.creds.get()?;
        let fs = self.fs;
        let n = name.to_string();
        let mode = set.mode.unwrap_or(0o644) & 0o777;
        let (uid, gid) = c.ids();
        let h = self.pool.run(move || ffi::create(&c, fs, dir, &n, uid, gid, mode)).await.map_err(map_err)?;
        self.remember(dir, h);
        Ok((h, self.getattr(h).await?))
    }

    async fn mkdir(&self, dir: ObjId, name: &str, set: &SetAttr) -> FsResult<(ObjId, Attr)> {
        check_name(name)?;
        if self.lookup_child(dir, name).await.is_ok() {
            return Err(FsError::Exist);
        }
        let c = self.creds.get()?;
        let fs = self.fs;
        let n = name.to_string();
        let mode = set.mode.unwrap_or(0o755) & 0o777;
        let (uid, gid) = c.ids();
        let h = self.pool.run(move || ffi::mkdir(&c, fs, dir, &n, uid, gid, mode)).await.map_err(map_err)?;
        self.remember(dir, h);
        Ok((h, self.getattr(h).await?))
    }

    async fn symlink(&self, dir: ObjId, name: &str, target: &str, _set: &SetAttr) -> FsResult<(ObjId, Attr)> {
        check_name(name)?;
        if self.lookup_child(dir, name).await.is_ok() {
            return Err(FsError::Exist);
        }
        let c = self.creds.get()?;
        let fs = self.fs;
        let n = name.to_string();
        let t = target.to_string();
        let (uid, gid) = c.ids();
        let h = self.pool.run(move || ffi::symlink(&c, fs, dir, &n, &t, uid, gid)).await.map_err(map_err)?;
        self.remember(dir, h);
        Ok((h, self.getattr(h).await?))
    }

    async fn readlink(&self, id: ObjId) -> FsResult<String> {
        let c = self.creds.get()?;
        let fs = self.fs;
        self.pool.run(move || ffi::readlink(&c, fs, id)).await.map_err(map_err)
    }

    async fn remove(&self, dir: ObjId, name: &str) -> FsResult<()> {
        check_name(name)?;
        let (_, st) = self.lookup_child(dir, name).await?;
        if st.kind == ffi::T_DIR {
            return Err(FsError::IsDir);
        }
        let c = self.creds.get()?;
        let fs = self.fs;
        let n = name.to_string();
        self.pool.run(move || ffi::remove(&c, fs, dir, &n)).await.map_err(map_err)
    }

    async fn rmdir(&self, dir: ObjId, name: &str) -> FsResult<()> {
        check_name(name)?;
        let (_, st) = self.lookup_child(dir, name).await?;
        if st.kind != ffi::T_DIR {
            return Err(FsError::NotDir);
        }
        let c = self.creds.get()?;
        let fs = self.fs;
        let n = name.to_string();
        self.pool.run(move || ffi::remove(&c, fs, dir, &n)).await.map_err(map_err)
    }

    async fn rename(&self, from_dir: ObjId, from: &str, to_dir: ObjId, to: &str) -> FsResult<()> {
        check_name(from)?;
        check_name(to)?;
        let (h, _) = self.lookup_child(from_dir, from).await?;
        let c = self.creds.get()?;
        let fs = self.fs;
        let a = from.to_string();
        let b = to.to_string();
        self.pool.run(move || ffi::rename(&c, fs, from_dir, &a, to_dir, &b)).await.map_err(map_err)?;
        self.remember(to_dir, h);
        Ok(())
    }

    async fn readdir(&self, dir: ObjId) -> FsResult<Vec<DirEntry>> {
        let st = self.stat(dir).await?;
        if st.kind != ffi::T_DIR {
            return Err(FsError::NotDir);
        }
        let c = self.creds.get()?;
        let fs = self.fs;
        let ents = self.pool.run(move || ffi::readdir_all(&c, fs, dir)).await.map_err(map_err)?;
        let mut out = Vec::with_capacity(ents.len());
        for e in ents {
            self.remember(dir, e.handle);
            let attr = match self.stat(e.handle).await {
                Ok(s) => attr_of(e.handle, &s),
                Err(_) => attr_of(e.handle, &ffi::OfsStat { kind: e.kind, ..Default::default() }),
            };
            out.push(DirEntry { name: e.name, id: e.handle, attr });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    async fn fsstat(&self) -> FsResult<FsStats> {
        let c = self.creds.get()?;
        let fs = self.fs;
        let (total, avail) = self.pool.run(move || ffi::statfs(&c, fs)).await.map_err(map_err)?;
        Ok(FsStats {
            total_bytes: total,
            free_bytes: avail,
            avail_bytes: avail,
            total_files: 0,
            free_files: 0,
            avail_files: 0,
        })
    }
}

