//! LocalDirBackend: serves a POSIX directory tree. Used for fast,
//! deterministic unit and loopback NFSv3 RPC tests, and for checking macOS
//! Finder / mount behaviour without an OrangeFS deployment.
//!
//! Object ids are stable for the lifetime of the daemon and are keyed by
//! (st_dev, st_ino), so a hard-linked file has one id. Paths are resolved
//! from the id on every call, and every resolved path is re-checked to be
//! inside the export root, so a symlink can never lead outside it.
use std::collections::HashMap;
use std::ffi::CString;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use async_trait::async_trait;

use crate::backend::*;

struct Ids {
    next: ObjId,
    by_key: HashMap<(u64, u64), ObjId>,
    by_id: HashMap<ObjId, PathBuf>,
}

pub struct LocalDirBackend {
    root: PathBuf,
    ids: Mutex<Ids>,
}

fn cpath(p: &Path) -> FsResult<CString> {
    CString::new(p.as_os_str().as_bytes()).map_err(|_| FsError::Inval)
}

fn last_errno() -> FsError {
    FsError::from_io(&std::io::Error::last_os_error())
}

fn kind_of(m: &fs::Metadata) -> Kind {
    let t = m.file_type();
    if t.is_file() {
        Kind::File
    } else if t.is_dir() {
        Kind::Dir
    } else if t.is_symlink() {
        Kind::Symlink
    } else {
        Kind::Other
    }
}

impl LocalDirBackend {
    pub fn new(root: &Path) -> FsResult<Self> {
        let root = fs::canonicalize(root).map_err(|e| FsError::from_io(&e))?;
        let m = fs::symlink_metadata(&root).map_err(|e| FsError::from_io(&e))?;
        if !m.is_dir() {
            return Err(FsError::NotDir);
        }
        let mut ids = Ids { next: 1, by_key: HashMap::new(), by_id: HashMap::new() };
        ids.by_key.insert((m.dev(), m.ino()), 1);
        ids.by_id.insert(1, root.clone());
        Ok(LocalDirBackend { root, ids: Mutex::new(ids) })
    }

    fn id_for(&self, path: &Path, m: &fs::Metadata) -> ObjId {
        let mut ids = self.ids.lock().unwrap();
        let key = (m.dev(), m.ino());
        if let Some(&id) = ids.by_key.get(&key) {
            // refresh the path (rename may have moved it)
            if ids.by_id.get(&id).map(|p| p != path).unwrap_or(true) && path.starts_with(&self.root) {
                ids.by_id.insert(id, path.to_path_buf());
            }
            return id;
        }
        let id = ids.next + 1;
        ids.next = id;
        ids.by_key.insert(key, id);
        ids.by_id.insert(id, path.to_path_buf());
        id
    }

    /// Path for an id, verified to still name the same object and to be
    /// inside the root.
    fn path_of(&self, id: ObjId) -> FsResult<(PathBuf, fs::Metadata)> {
        let p = {
            let ids = self.ids.lock().unwrap();
            ids.by_id.get(&id).cloned().ok_or(FsError::Stale)?
        };
        if let Ok(m) = fs::symlink_metadata(&p) {
            let key_id = {
                let ids = self.ids.lock().unwrap();
                ids.by_key.get(&(m.dev(), m.ino())).copied()
            };
            if key_id == Some(id) && p.starts_with(&self.root) {
                return Ok((p, m));
            }
        }
        // The stored path is gone or now names something else (renamed or
        // replaced outside the daemon). Search from the root by (dev, ino).
        let key = {
            let ids = self.ids.lock().unwrap();
            ids.by_key.iter().find(|(_, v)| **v == id).map(|(k, _)| *k)
        };
        if let Some(key) = key {
            if let Some(found) = find_key(&self.root, key) {
                let m = fs::symlink_metadata(&found).map_err(|e| FsError::from_io(&e))?;
                self.ids.lock().unwrap().by_id.insert(id, found.clone());
                return Ok((found, m));
            }
        }
        Err(FsError::Stale)
    }

    fn child_path(&self, dir: ObjId, name: &str) -> FsResult<(PathBuf, PathBuf)> {
        let (dp, dm) = self.path_of(dir)?;
        if !dm.is_dir() {
            return Err(FsError::NotDir);
        }
        Ok((dp.join(name), dp))
    }

    fn attr_of(&self, path: &Path, m: &fs::Metadata) -> Attr {
        Attr {
            kind: kind_of(m),
            mode: m.mode() & 0o7777,
            nlink: m.nlink() as u32,
            uid: m.uid(),
            gid: m.gid(),
            size: m.size(),
            used: m.blocks() * 512,
            fileid: self.id_for(path, m),
            atime: (m.atime() as u32, m.atime_nsec() as u32),
            mtime: (m.mtime() as u32, m.mtime_nsec() as u32),
            ctime: (m.ctime() as u32, m.ctime_nsec() as u32),
        }
    }

    fn lookup_sync(&self, dir: ObjId, name: &str) -> FsResult<ObjId> {
        let (dp, dm) = self.path_of(dir)?;
        if !dm.is_dir() {
            return Err(FsError::NotDir);
        }
        let target = match name {
            "." => dp.clone(),
            ".." => {
                if dp == self.root {
                    dp.clone()
                } else {
                    dp.parent().map(|p| p.to_path_buf()).unwrap_or_else(|| self.root.clone())
                }
            }
            _ => {
                check_name(name)?;
                dp.join(name)
            }
        };
        if !target.starts_with(&self.root) {
            return Err(FsError::Access);
        }
        let m = fs::symlink_metadata(&target).map_err(|e| FsError::from_io(&e))?;
        Ok(self.id_for(&target, &m))
    }
}

fn find_key(dir: &Path, key: (u64, u64)) -> Option<PathBuf> {
    let rd = fs::read_dir(dir).ok()?;
    for e in rd.flatten() {
        let p = e.path();
        let m = fs::symlink_metadata(&p).ok()?;
        if (m.dev(), m.ino()) == key {
            return Some(p);
        }
        if m.is_dir() {
            if let Some(f) = find_key(&p, key) {
                return Some(f);
            }
        }
    }
    None
}

fn apply_mode(path: &Path, set: &SetAttr) -> FsResult<()> {
    if let Some(mode) = set.mode {
        fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o7777))
            .map_err(|e| FsError::from_io(&e))?;
    }
    Ok(())
}

#[async_trait]
impl FsBackend for LocalDirBackend {
    fn describe(&self) -> String {
        format!("local:{}", self.root.display())
    }

    async fn root(&self) -> FsResult<ObjId> {
        Ok(1)
    }

    async fn lookup(&self, dir: ObjId, name: &str) -> FsResult<ObjId> {
        self.lookup_sync(dir, name)
    }

    async fn getattr(&self, id: ObjId) -> FsResult<Attr> {
        let (p, m) = self.path_of(id)?;
        Ok(self.attr_of(&p, &m))
    }

    async fn setattr(&self, id: ObjId, set: &SetAttr) -> FsResult<Attr> {
        let (p, m) = self.path_of(id)?;
        if m.is_symlink() && (set.mode.is_some() || set.size.is_some()) {
            // chmod/truncate on a symlink is not meaningful here
            if set.size.is_some() {
                return Err(FsError::Inval);
            }
        }
        if set.uid.is_some() || set.gid.is_some() {
            let uid = set.uid.map(|u| u as libc::uid_t).unwrap_or(u32::MAX);
            let gid = set.gid.map(|g| g as libc::gid_t).unwrap_or(u32::MAX);
            let rc = unsafe { libc::lchown(cpath(&p)?.as_ptr(), uid, gid) };
            if rc != 0 {
                let e = last_errno();
                // an unprivileged daemon cannot chown; ignore no-op chowns
                let same = set.uid.map(|u| u == m.uid()).unwrap_or(true)
                    && set.gid.map(|g| g == m.gid()).unwrap_or(true);
                if !same {
                    return Err(e);
                }
            }
        }
        if let Some(size) = set.size {
            if !m.is_file() {
                return Err(FsError::IsDir);
            }
            let f = fs::OpenOptions::new().write(true).open(&p).map_err(|e| FsError::from_io(&e))?;
            f.set_len(size).map_err(|e| FsError::from_io(&e))?;
        }
        apply_mode(&p, set)?;
        if set.atime.is_some() || set.mtime.is_some() {
            let conv = |t: Option<Option<(u32, u32)>>| -> libc::timespec {
                match t {
                    None => libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_OMIT },
                    Some(None) => libc::timespec { tv_sec: 0, tv_nsec: libc::UTIME_NOW },
                    Some(Some((s, n))) => libc::timespec { tv_sec: s as libc::time_t, tv_nsec: n as libc::c_long },
                }
            };
            let times = [
                conv(set.atime),
                conv(set.mtime),
            ];
            let rc = unsafe {
                libc::utimensat(libc::AT_FDCWD, cpath(&p)?.as_ptr(), times.as_ptr(), libc::AT_SYMLINK_NOFOLLOW)
            };
            if rc != 0 {
                return Err(last_errno());
            }
        }
        let m = fs::symlink_metadata(&p).map_err(|e| FsError::from_io(&e))?;
        Ok(self.attr_of(&p, &m))
    }

    async fn read(&self, id: ObjId, offset: u64, count: u32) -> FsResult<(Vec<u8>, bool)> {
        let (p, m) = self.path_of(id)?;
        if m.is_dir() {
            return Err(FsError::IsDir);
        }
        if !m.is_file() {
            return Err(FsError::Inval);
        }
        let mut f = fs::File::open(&p).map_err(|e| FsError::from_io(&e))?;
        f.seek(SeekFrom::Start(offset)).map_err(|e| FsError::from_io(&e))?;
        let mut buf = vec![0u8; count as usize];
        let mut got = 0usize;
        while got < buf.len() {
            let n = f.read(&mut buf[got..]).map_err(|e| FsError::from_io(&e))?;
            if n == 0 {
                break;
            }
            got += n;
        }
        buf.truncate(got);
        let eof = offset + got as u64 >= m.size();
        Ok((buf, eof))
    }

    async fn write(&self, id: ObjId, offset: u64, data: &[u8]) -> FsResult<Attr> {
        let (p, m) = self.path_of(id)?;
        if m.is_dir() {
            return Err(FsError::IsDir);
        }
        let mut f = fs::OpenOptions::new().write(true).open(&p).map_err(|e| FsError::from_io(&e))?;
        f.seek(SeekFrom::Start(offset)).map_err(|e| FsError::from_io(&e))?;
        f.write_all(data).map_err(|e| FsError::from_io(&e))?;
        f.sync_data().map_err(|e| FsError::from_io(&e))?;
        let m = fs::symlink_metadata(&p).map_err(|e| FsError::from_io(&e))?;
        Ok(self.attr_of(&p, &m))
    }

    async fn create(&self, dir: ObjId, name: &str, set: &SetAttr, exclusive: bool) -> FsResult<(ObjId, Attr)> {
        check_name(name)?;
        let (p, _) = self.child_path(dir, name)?;
        let mut oo = fs::OpenOptions::new();
        oo.write(true);
        if exclusive {
            oo.create_new(true);
        } else {
            oo.create(true);
        }
        let mode = set.mode.unwrap_or(0o644);
        {
            use std::os::unix::fs::OpenOptionsExt;
            oo.mode(mode & 0o7777);
        }
        match oo.open(&p) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && exclusive => return Err(FsError::Exist),
            Err(e) => return Err(FsError::from_io(&e)),
        }
        if let Some(0) = set.size {
            let _ = fs::OpenOptions::new().write(true).open(&p).and_then(|f| f.set_len(0));
        }
        if set.mode.is_some() {
            apply_mode(&p, set)?;
        }
        let m = fs::symlink_metadata(&p).map_err(|e| FsError::from_io(&e))?;
        let id = self.id_for(&p, &m);
        Ok((id, self.attr_of(&p, &m)))
    }

    async fn mkdir(&self, dir: ObjId, name: &str, set: &SetAttr) -> FsResult<(ObjId, Attr)> {
        check_name(name)?;
        let (p, _) = self.child_path(dir, name)?;
        fs::create_dir(&p).map_err(|e| FsError::from_io(&e))?;
        let mut s = set.clone();
        if s.mode.is_none() {
            s.mode = Some(0o755);
        }
        apply_mode(&p, &s)?;
        let m = fs::symlink_metadata(&p).map_err(|e| FsError::from_io(&e))?;
        let id = self.id_for(&p, &m);
        Ok((id, self.attr_of(&p, &m)))
    }

    async fn symlink(&self, dir: ObjId, name: &str, target: &str, _set: &SetAttr) -> FsResult<(ObjId, Attr)> {
        check_name(name)?;
        let (p, _) = self.child_path(dir, name)?;
        std::os::unix::fs::symlink(target, &p).map_err(|e| FsError::from_io(&e))?;
        let m = fs::symlink_metadata(&p).map_err(|e| FsError::from_io(&e))?;
        let id = self.id_for(&p, &m);
        Ok((id, self.attr_of(&p, &m)))
    }

    async fn readlink(&self, id: ObjId) -> FsResult<String> {
        let (p, m) = self.path_of(id)?;
        if !m.is_symlink() {
            return Err(FsError::Inval);
        }
        let t = fs::read_link(&p).map_err(|e| FsError::from_io(&e))?;
        Ok(t.to_string_lossy().into_owned())
    }

    async fn remove(&self, dir: ObjId, name: &str) -> FsResult<()> {
        check_name(name)?;
        let (p, _) = self.child_path(dir, name)?;
        let m = fs::symlink_metadata(&p).map_err(|e| FsError::from_io(&e))?;
        if m.is_dir() {
            return Err(FsError::IsDir);
        }
        fs::remove_file(&p).map_err(|e| FsError::from_io(&e))
    }

    async fn rmdir(&self, dir: ObjId, name: &str) -> FsResult<()> {
        check_name(name)?;
        let (p, _) = self.child_path(dir, name)?;
        let m = fs::symlink_metadata(&p).map_err(|e| FsError::from_io(&e))?;
        if !m.is_dir() {
            return Err(FsError::NotDir);
        }
        fs::remove_dir(&p).map_err(|e| FsError::from_io(&e))
    }

    async fn rename(&self, from_dir: ObjId, from: &str, to_dir: ObjId, to: &str) -> FsResult<()> {
        check_name(from)?;
        check_name(to)?;
        let (fp, _) = self.child_path(from_dir, from)?;
        let (tp, _) = self.child_path(to_dir, to)?;
        fs::symlink_metadata(&fp).map_err(|e| FsError::from_io(&e))?;
        fs::rename(&fp, &tp).map_err(|e| FsError::from_io(&e))?;
        Ok(())
    }

    async fn readdir(&self, dir: ObjId) -> FsResult<Vec<DirEntry>> {
        let (dp, dm) = self.path_of(dir)?;
        if !dm.is_dir() {
            return Err(FsError::NotDir);
        }
        let mut names: Vec<String> = Vec::new();
        for e in fs::read_dir(&dp).map_err(|e| FsError::from_io(&e))? {
            let e = e.map_err(|e| FsError::from_io(&e))?;
            names.push(e.file_name().to_string_lossy().into_owned());
        }
        names.sort();
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            let p = dp.join(&name);
            if let Ok(m) = fs::symlink_metadata(&p) {
                let attr = self.attr_of(&p, &m);
                out.push(DirEntry { name, id: attr.fileid, attr });
            }
        }
        Ok(out)
    }

    async fn fsstat(&self) -> FsResult<FsStats> {
        let c = cpath(&self.root)?;
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
            return Err(last_errno());
        }
        let fr = s.f_frsize as u64;
        Ok(FsStats {
            total_bytes: s.f_blocks as u64 * fr,
            free_bytes: s.f_bfree as u64 * fr,
            avail_bytes: s.f_bavail as u64 * fr,
            total_files: s.f_files as u64,
            free_files: s.f_ffree as u64,
            avail_files: s.f_favail as u64,
        })
    }
}
