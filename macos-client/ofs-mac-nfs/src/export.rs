//! Multi-export NFSv3 view.
//!
//! One daemon serves several file systems. The mount protocol export list is
//! "/", and each file system is mounted by name:
//!
//!   mount_nfs ... 127.0.0.1:/fs1 ~/OrangeFS/fs1
//!
//! "/" itself is a synthetic, read-only directory whose children are the
//! export names. Mounting "/" shows that directory. Each export root answers
//! LOOKUP ".." with itself, so a client can never walk from one export into
//! another through the synthetic root.
//!
//! NFS file ids are assigned per (export, backend id) so ids from different
//! backends never collide.
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use nfsserve::nfs::*;
use nfsserve::vfs::{DirEntry as NfsDirEntry, NFSFileSystem, ReadDirResult, VFSCapabilities};

use crate::backend::*;

pub struct Export {
    pub name: String,
    pub backend: Arc<dyn FsBackend>,
}

/// NFS file id of the synthetic root.
const SYNTH_ROOT: fileid3 = 1;

#[derive(Default)]
struct IdMap {
    next: fileid3,
    fwd: HashMap<(usize, ObjId), fileid3>,
    rev: HashMap<fileid3, (usize, ObjId)>,
}

pub struct MultiExport {
    exports: Vec<Export>,
    ids: Mutex<IdMap>,
    read_only: bool,
    /// Per-install secret that authenticates file handles.
    handle_key: [u8; 32],
    /// Changes on every start, so the write verifier does too.
    boot: u64,
}

/// Handle layout: "OFS2" | export u32 | fs i32 | object u64 | parent u64 | mac[16].
const FH_BODY: usize = 28;
const FH_MAC: usize = 16;
const FH_LEN: usize = FH_BODY + FH_MAC;

fn handle_mac(key: &[u8; 32], body: &[u8]) -> [u8; FH_MAC] {
    use hmac::{Hmac, Mac};
    let mut m = <Hmac<sha2::Sha256> as Mac>::new_from_slice(key).expect("hmac key");
    m.update(body);
    let full = m.finalize().into_bytes();
    let mut out = [0u8; FH_MAC];
    out.copy_from_slice(&full[..FH_MAC]);
    out
}

/// fileid derived from (export, object), so it is the same after a restart.
fn derive_fileid(export: usize, obj: ObjId) -> fileid3 {
    let mut z = obj ^ ((export as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    z
}

fn nfs_err(e: FsError) -> nfsstat3 {
    match e {
        FsError::Perm => nfsstat3::NFS3ERR_PERM,
        FsError::NoEnt => nfsstat3::NFS3ERR_NOENT,
        FsError::Io => nfsstat3::NFS3ERR_IO,
        FsError::Access => nfsstat3::NFS3ERR_ACCES,
        FsError::Exist => nfsstat3::NFS3ERR_EXIST,
        FsError::XDev => nfsstat3::NFS3ERR_XDEV,
        FsError::NotDir => nfsstat3::NFS3ERR_NOTDIR,
        FsError::IsDir => nfsstat3::NFS3ERR_ISDIR,
        FsError::Inval => nfsstat3::NFS3ERR_INVAL,
        FsError::FBig => nfsstat3::NFS3ERR_FBIG,
        FsError::NoSpc => nfsstat3::NFS3ERR_NOSPC,
        FsError::Rofs => nfsstat3::NFS3ERR_ROFS,
        FsError::NotEmpty => nfsstat3::NFS3ERR_NOTEMPTY,
        FsError::NameTooLong => nfsstat3::NFS3ERR_NAMETOOLONG,
        FsError::Stale => nfsstat3::NFS3ERR_STALE,
        FsError::NotSupp => nfsstat3::NFS3ERR_NOTSUPP,
        FsError::Jukebox => nfsstat3::NFS3ERR_JUKEBOX,
    }
}

fn to_set(s: &sattr3) -> SetAttr {
    SetAttr {
        mode: match s.mode {
            set_mode3::mode(m) => Some(m),
            _ => None,
        },
        uid: match s.uid {
            set_uid3::uid(u) => Some(u),
            _ => None,
        },
        gid: match s.gid {
            set_gid3::gid(g) => Some(g),
            _ => None,
        },
        size: match s.size {
            set_size3::size(z) => Some(z),
            _ => None,
        },
        atime: match s.atime {
            set_atime::DONT_CHANGE => None,
            set_atime::SET_TO_SERVER_TIME => Some(None),
            set_atime::SET_TO_CLIENT_TIME(t) => Some(Some((t.seconds, t.nseconds))),
        },
        mtime: match s.mtime {
            set_mtime::DONT_CHANGE => None,
            set_mtime::SET_TO_SERVER_TIME => Some(None),
            set_mtime::SET_TO_CLIENT_TIME(t) => Some(Some((t.seconds, t.nseconds))),
        },
    }
}

fn synth_attr(id: fileid3, nchildren: usize) -> fattr3 {
    fattr3 {
        ftype: ftype3::NF3DIR,
        mode: 0o555,
        nlink: 2 + nchildren as u32,
        uid: unsafe { libc::getuid() },
        gid: unsafe { libc::getgid() },
        size: 4096,
        used: 4096,
        rdev: specdata3::default(),
        fsid: 0,
        fileid: id,
        atime: nfstime3::default(),
        mtime: nfstime3::default(),
        ctime: nfstime3::default(),
    }
}

impl MultiExport {
    pub fn new(exports: Vec<Export>, read_only: bool, handle_key: [u8; 32]) -> Self {
        let boot = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        MultiExport {
            exports,
            ids: Mutex::new(IdMap { next: SYNTH_ROOT, ..Default::default() }),
            read_only,
            handle_key,
            boot,
        }
    }

    pub fn export_names(&self) -> Vec<String> {
        self.exports.iter().map(|e| e.name.clone()).collect()
    }

    fn nfs_id(&self, export: usize, obj: ObjId) -> fileid3 {
        let mut m = self.ids.lock().unwrap();
        if let Some(&id) = m.fwd.get(&(export, obj)) {
            return id;
        }
        // Probe past the synthetic root and the (unlikely) collision.
        let mut id = derive_fileid(export, obj);
        while id <= SYNTH_ROOT || m.rev.contains_key(&id) {
            id = id.wrapping_add(1);
        }
        m.next = m.next.max(id);
        m.fwd.insert((export, obj), id);
        m.rev.insert(id, (export, obj));
        id
    }

    /// Resolve an NFS file id to (export index, backend id); None for the
    /// synthetic root.
    fn resolve(&self, id: fileid3) -> Result<Option<(usize, ObjId)>, nfsstat3> {
        if id == SYNTH_ROOT {
            return Ok(None);
        }
        let m = self.ids.lock().unwrap();
        m.rev.get(&id).copied().map(Some).ok_or(nfsstat3::NFS3ERR_STALE)
    }

    fn writable(&self) -> Result<(), nfsstat3> {
        if self.read_only {
            Err(nfsstat3::NFS3ERR_ROFS)
        } else {
            Ok(())
        }
    }

    async fn attr_of(&self, export: usize, obj: ObjId) -> Result<fattr3, nfsstat3> {
        let a = self.exports[export].backend.getattr(obj).await.map_err(nfs_err)?;
        let id = self.nfs_id(export, obj);
        Ok(fattr3 {
            ftype: match a.kind {
                Kind::File => ftype3::NF3REG,
                Kind::Dir => ftype3::NF3DIR,
                Kind::Symlink => ftype3::NF3LNK,
                Kind::Other => ftype3::NF3REG,
            },
            mode: a.mode,
            nlink: a.nlink,
            uid: a.uid,
            gid: a.gid,
            size: a.size,
            used: a.used,
            rdev: specdata3::default(),
            fsid: export as u64 + 1,
            fileid: id,
            atime: nfstime3 { seconds: a.atime.0, nseconds: a.atime.1 },
            mtime: nfstime3 { seconds: a.mtime.0, nseconds: a.mtime.1 },
            ctime: nfstime3 { seconds: a.ctime.0, nseconds: a.ctime.1 },
        })
    }

    async fn export_root_id(&self, export: usize) -> Result<fileid3, nfsstat3> {
        let r = self.exports[export].backend.root().await.map_err(nfs_err)?;
        Ok(self.nfs_id(export, r))
    }

    fn name_str(n: &filename3) -> Result<String, nfsstat3> {
        String::from_utf8(n.0.clone()).map_err(|_| nfsstat3::NFS3ERR_INVAL)
    }

    async fn listing(&self, id: fileid3) -> Result<Vec<NfsDirEntry>, nfsstat3> {
        match self.resolve(id)? {
            None => {
                let mut v = Vec::new();
                for (i, e) in self.exports.iter().enumerate() {
                    let rid = self.export_root_id(i).await?;
                    let attr = self.attr_of(i, e.backend.root().await.map_err(nfs_err)?).await?;
                    v.push(NfsDirEntry { fileid: rid, name: e.name.as_bytes().into(), attr });
                }
                Ok(v)
            }
            Some((ex, obj)) => {
                let entries = self.exports[ex].backend.readdir(obj).await.map_err(nfs_err)?;
                Ok(entries
                    .into_iter()
                    .map(|d| {
                        let fid = self.nfs_id(ex, d.id);
                        let a = &d.attr;
                        NfsDirEntry {
                            fileid: fid,
                            name: d.name.as_bytes().into(),
                            attr: fattr3 {
                                ftype: match a.kind {
                                    Kind::File => ftype3::NF3REG,
                                    Kind::Dir => ftype3::NF3DIR,
                                    Kind::Symlink => ftype3::NF3LNK,
                                    Kind::Other => ftype3::NF3REG,
                                },
                                mode: a.mode,
                                nlink: a.nlink,
                                uid: a.uid,
                                gid: a.gid,
                                size: a.size,
                                used: a.used,
                                rdev: specdata3::default(),
                                fsid: ex as u64 + 1,
                                fileid: fid,
                                atime: nfstime3 { seconds: a.atime.0, nseconds: a.atime.1 },
                                mtime: nfstime3 { seconds: a.mtime.0, nseconds: a.mtime.1 },
                                ctime: nfstime3 { seconds: a.ctime.0, nseconds: a.ctime.1 },
                            },
                        }
                    })
                    .collect())
            }
        }
    }
}

#[async_trait]
impl NFSFileSystem for MultiExport {
    fn capabilities(&self) -> VFSCapabilities {
        if self.read_only {
            VFSCapabilities::ReadOnly
        } else {
            VFSCapabilities::ReadWrite
        }
    }

    fn root_dir(&self) -> fileid3 {
        SYNTH_ROOT
    }

    fn serverid(&self) -> cookieverf3 {
        let mut v = self.boot;
        for e in &self.exports {
            v = v.wrapping_add(e.backend.write_generation().wrapping_mul(0x9E37_79B9_7F4A_7C15));
        }
        v.to_le_bytes()
    }

    fn id_to_fh(&self, id: fileid3) -> nfs_fh3 {
        let mut data = Vec::with_capacity(FH_LEN);
        data.extend_from_slice(b"OFS2");
        if id == SYNTH_ROOT {
            data.extend_from_slice(&u32::MAX.to_le_bytes());
            data.extend_from_slice(&0i32.to_le_bytes());
            data.extend_from_slice(&0u64.to_le_bytes());
            data.extend_from_slice(&0u64.to_le_bytes());
        } else if let Ok(Some((ex, obj))) = self.resolve(id) {
            let parent = self.exports[ex].backend.parent_of(obj);
            data.extend_from_slice(&(ex as u32).to_le_bytes());
            data.extend_from_slice(&self.exports[ex].backend.fs_id().to_le_bytes());
            data.extend_from_slice(&obj.to_le_bytes());
            data.extend_from_slice(&parent.to_le_bytes());
        }
        if data.len() == FH_BODY {
            let mac = handle_mac(&self.handle_key, &data);
            data.extend_from_slice(&mac);
        }
        nfs_fh3 { data }
    }

    fn fh_to_id(&self, fh: &nfs_fh3) -> Result<fileid3, nfsstat3> {
        if fh.data.len() != FH_LEN || &fh.data[0..4] != b"OFS2" {
            return Err(nfsstat3::NFS3ERR_BADHANDLE);
        }
        // Constant-time compare of the handle MAC: forged or edited handles
        // never reach the id table or the backend.
        let want = handle_mac(&self.handle_key, &fh.data[..FH_BODY]);
        let diff = want.iter().zip(&fh.data[FH_BODY..]).fold(0u8, |a, (x, y)| a | (x ^ y));
        if diff != 0 {
            return Err(nfsstat3::NFS3ERR_BADHANDLE);
        }
        let ex = u32::from_le_bytes(fh.data[4..8].try_into().unwrap());
        let fs = i32::from_le_bytes(fh.data[8..12].try_into().unwrap());
        let obj = u64::from_le_bytes(fh.data[12..20].try_into().unwrap());
        let parent = u64::from_le_bytes(fh.data[20..28].try_into().unwrap());
        if ex == u32::MAX && obj == 0 {
            return Ok(SYNTH_ROOT);
        }
        let ex = ex as usize;
        if ex >= self.exports.len() || self.exports[ex].backend.fs_id() != fs || obj == 0 {
            return Err(nfsstat3::NFS3ERR_BADHANDLE);
        }
        if parent != 0 {
            self.exports[ex].backend.note_parent(obj, parent);
        }
        Ok(self.nfs_id(ex, obj))
    }

    async fn lookup(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        let name = Self::name_str(filename)?;
        match self.resolve(dirid)? {
            None => {
                if name == "." || name == ".." {
                    return Ok(SYNTH_ROOT);
                }
                let i = self
                    .exports
                    .iter()
                    .position(|e| e.name == name)
                    .ok_or(nfsstat3::NFS3ERR_NOENT)?;
                self.export_root_id(i).await
            }
            Some((ex, obj)) => {
                let b = &self.exports[ex].backend;
                if name == ".." {
                    let root = b.root().await.map_err(nfs_err)?;
                    if obj == root {
                        // export root: ".." stays inside this export
                        return Ok(dirid);
                    }
                }
                if name != "." && name != ".." {
                    check_name(&name).map_err(nfs_err)?;
                }
                let child = b.lookup(obj, &name).await.map_err(nfs_err)?;
                Ok(self.nfs_id(ex, child))
            }
        }
    }

    async fn commit(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        match self.resolve(id)? {
            None => Err(nfsstat3::NFS3ERR_ISDIR),
            Some((ex, obj)) => {
                self.exports[ex].backend.commit(obj).await.map_err(nfs_err)?;
                self.attr_of(ex, obj).await
            }
        }
    }

    async fn getattr(&self, id: fileid3) -> Result<fattr3, nfsstat3> {
        match self.resolve(id)? {
            None => Ok(synth_attr(SYNTH_ROOT, self.exports.len())),
            Some((ex, obj)) => self.attr_of(ex, obj).await,
        }
    }

    async fn setattr(&self, id: fileid3, setattr: sattr3) -> Result<fattr3, nfsstat3> {
        self.writable()?;
        match self.resolve(id)? {
            None => Err(nfsstat3::NFS3ERR_ROFS),
            Some((ex, obj)) => {
                self.exports[ex].backend.setattr(obj, &to_set(&setattr)).await.map_err(nfs_err)?;
                self.attr_of(ex, obj).await
            }
        }
    }

    async fn read(&self, id: fileid3, offset: u64, count: u32) -> Result<(Vec<u8>, bool), nfsstat3> {
        match self.resolve(id)? {
            None => Err(nfsstat3::NFS3ERR_ISDIR),
            Some((ex, obj)) => self.exports[ex].backend.read(obj, offset, count).await.map_err(nfs_err),
        }
    }

    async fn write(&self, id: fileid3, offset: u64, data: &[u8]) -> Result<fattr3, nfsstat3> {
        self.writable()?;
        match self.resolve(id)? {
            None => Err(nfsstat3::NFS3ERR_ISDIR),
            Some((ex, obj)) => {
                self.exports[ex].backend.write(obj, offset, data).await.map_err(nfs_err)?;
                self.attr_of(ex, obj).await
            }
        }
    }

    async fn create(&self, dirid: fileid3, filename: &filename3, attr: sattr3) -> Result<(fileid3, fattr3), nfsstat3> {
        self.writable()?;
        let name = Self::name_str(filename)?;
        match self.resolve(dirid)? {
            None => Err(nfsstat3::NFS3ERR_ROFS),
            Some((ex, obj)) => {
                let (id, _) = self.exports[ex]
                    .backend
                    .create(obj, &name, &to_set(&attr), false)
                    .await
                    .map_err(nfs_err)?;
                Ok((self.nfs_id(ex, id), self.attr_of(ex, id).await?))
            }
        }
    }

    async fn create_exclusive(&self, dirid: fileid3, filename: &filename3) -> Result<fileid3, nfsstat3> {
        self.writable()?;
        let name = Self::name_str(filename)?;
        match self.resolve(dirid)? {
            None => Err(nfsstat3::NFS3ERR_ROFS),
            Some((ex, obj)) => {
                let (id, _) = self.exports[ex]
                    .backend
                    .create(obj, &name, &SetAttr::default(), true)
                    .await
                    .map_err(nfs_err)?;
                Ok(self.nfs_id(ex, id))
            }
        }
    }

    async fn mkdir(&self, dirid: fileid3, dirname: &filename3) -> Result<(fileid3, fattr3), nfsstat3> {
        self.writable()?;
        let name = Self::name_str(dirname)?;
        match self.resolve(dirid)? {
            None => Err(nfsstat3::NFS3ERR_ROFS),
            Some((ex, obj)) => {
                let (id, _) = self.exports[ex]
                    .backend
                    .mkdir(obj, &name, &SetAttr::default())
                    .await
                    .map_err(nfs_err)?;
                Ok((self.nfs_id(ex, id), self.attr_of(ex, id).await?))
            }
        }
    }

    async fn remove(&self, dirid: fileid3, filename: &filename3) -> Result<(), nfsstat3> {
        self.writable()?;
        let name = Self::name_str(filename)?;
        match self.resolve(dirid)? {
            None => Err(nfsstat3::NFS3ERR_ROFS),
            Some((ex, obj)) => self.exports[ex].backend.remove(obj, &name).await.map_err(nfs_err),
        }
    }

    async fn rmdir(&self, dirid: fileid3, dirname: &filename3) -> Result<(), nfsstat3> {
        self.writable()?;
        let name = Self::name_str(dirname)?;
        match self.resolve(dirid)? {
            None => Err(nfsstat3::NFS3ERR_ROFS),
            Some((ex, obj)) => self.exports[ex].backend.rmdir(obj, &name).await.map_err(nfs_err),
        }
    }

    async fn rename(
        &self,
        from_dirid: fileid3,
        from_filename: &filename3,
        to_dirid: fileid3,
        to_filename: &filename3,
    ) -> Result<(), nfsstat3> {
        self.writable()?;
        let from = Self::name_str(from_filename)?;
        let to = Self::name_str(to_filename)?;
        match (self.resolve(from_dirid)?, self.resolve(to_dirid)?) {
            (Some((a, fo)), Some((b, to_obj))) if a == b => self.exports[a]
                .backend
                .rename(fo, &from, to_obj, &to)
                .await
                .map_err(nfs_err),
            (Some(_), Some(_)) => Err(nfsstat3::NFS3ERR_XDEV),
            _ => Err(nfsstat3::NFS3ERR_ROFS),
        }
    }

    async fn readdir(&self, dirid: fileid3, start_after: fileid3, max_entries: usize) -> Result<ReadDirResult, nfsstat3> {
        let all = self.listing(dirid).await?;
        let start = if start_after == 0 {
            0
        } else {
            match all.iter().position(|e| e.fileid == start_after) {
                Some(p) => p + 1,
                None => return Err(nfsstat3::NFS3ERR_BAD_COOKIE),
            }
        };
        let max_entries = max_entries.max(1);
        let entries: Vec<NfsDirEntry> = all
            .iter()
            .skip(start)
            .take(max_entries)
            .map(|e| NfsDirEntry { fileid: e.fileid, name: e.name.clone(), attr: e.attr })
            .collect();
        let end = start + entries.len() >= all.len();
        Ok(ReadDirResult { entries, end })
    }

    async fn symlink(
        &self,
        dirid: fileid3,
        linkname: &filename3,
        symlink: &nfspath3,
        attr: &sattr3,
    ) -> Result<(fileid3, fattr3), nfsstat3> {
        self.writable()?;
        let name = Self::name_str(linkname)?;
        let target = String::from_utf8(symlink.0.clone()).map_err(|_| nfsstat3::NFS3ERR_INVAL)?;
        match self.resolve(dirid)? {
            None => Err(nfsstat3::NFS3ERR_ROFS),
            Some((ex, obj)) => {
                let (id, _) = self.exports[ex]
                    .backend
                    .symlink(obj, &name, &target, &to_set(attr))
                    .await
                    .map_err(nfs_err)?;
                Ok((self.nfs_id(ex, id), self.attr_of(ex, id).await?))
            }
        }
    }

    async fn readlink(&self, id: fileid3) -> Result<nfspath3, nfsstat3> {
        match self.resolve(id)? {
            None => Err(nfsstat3::NFS3ERR_INVAL),
            Some((ex, obj)) => {
                let t = self.exports[ex].backend.readlink(obj).await.map_err(nfs_err)?;
                Ok(nfspath3 { 0: t.into_bytes() })
            }
        }
    }
}
