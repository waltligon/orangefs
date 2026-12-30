//! Backend abstraction shared by the local-directory and OrangeFS backends.
//!
//! A backend exposes ONE file system as a tree of opaque 64-bit object ids
//! (backend ids). The multi-export layer (crate::export::MultiExport) maps
//! those onto NFS file ids and serves every configured export from one
//! loopback listener.
use async_trait::async_trait;

/// Backend object id. Each backend chooses its own numbering; 0 is reserved.
pub type ObjId = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    Symlink,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attr {
    pub kind: Kind,
    /// Permission bits (07777).
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub used: u64,
    pub fileid: u64,
    pub atime: (u32, u32),
    pub mtime: (u32, u32),
    pub ctime: (u32, u32),
}

#[derive(Debug, Clone, Default)]
pub struct SetAttr {
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub size: Option<u64>,
    /// None: unchanged; Some(None): server time; Some(Some(t)): client time.
    pub atime: Option<Option<(u32, u32)>>,
    pub mtime: Option<Option<(u32, u32)>>,
}

#[derive(Debug, Clone)]
pub struct DirEntry {
    pub name: String,
    pub id: ObjId,
    pub attr: Attr,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FsStats {
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub avail_bytes: u64,
    pub total_files: u64,
    pub free_files: u64,
    pub avail_files: u64,
}

/// Errors are NFS3 status codes (RFC 1813) so backends can be precise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsError {
    Perm,
    NoEnt,
    Io,
    Access,
    Exist,
    XDev,
    NotDir,
    IsDir,
    Inval,
    FBig,
    NoSpc,
    Rofs,
    NotEmpty,
    NameTooLong,
    Stale,
    NotSupp,
    /// Try again later (NFS3ERR_JUKEBOX): another bridge holds the file.
    Jukebox,
}

pub type FsResult<T> = Result<T, FsError>;

impl FsError {
    pub fn from_errno(e: i32) -> FsError {
        match e {
            libc::EPERM => FsError::Perm,
            libc::ENOENT => FsError::NoEnt,
            libc::EACCES => FsError::Access,
            libc::EEXIST => FsError::Exist,
            libc::EXDEV => FsError::XDev,
            libc::ENOTDIR => FsError::NotDir,
            libc::EISDIR => FsError::IsDir,
            libc::EINVAL => FsError::Inval,
            libc::EFBIG => FsError::FBig,
            libc::ENOSPC => FsError::NoSpc,
            libc::EROFS => FsError::Rofs,
            libc::ENOTEMPTY => FsError::NotEmpty,
            libc::ENAMETOOLONG => FsError::NameTooLong,
            libc::ESTALE => FsError::Stale,
            libc::ENOTSUP => FsError::NotSupp,
            libc::ELOOP => FsError::Access,
            libc::EBUSY | libc::EAGAIN => FsError::Jukebox,
            _ => FsError::Io,
        }
    }

    pub fn from_io(e: &std::io::Error) -> FsError {
        e.raw_os_error().map(FsError::from_errno).unwrap_or(FsError::Io)
    }
}

/// Validate a single path component from an NFS client.
pub fn check_name(name: &str) -> FsResult<()> {
    if name.is_empty() || name == "." || name == ".." {
        return Err(FsError::Inval);
    }
    if name.contains('/') || name.contains('\0') {
        return Err(FsError::Inval);
    }
    if name.len() > 255 {
        return Err(FsError::NameTooLong);
    }
    Ok(())
}

/// One exported file system.
#[async_trait]
pub trait FsBackend: Send + Sync {
    /// Human-readable description for logs.
    fn describe(&self) -> String;

    /// OrangeFS file-system id, or 0 for a local export.
    fn fs_id(&self) -> i32 {
        0
    }

    /// Record the parent carried by an NFS file handle. Used only when no
    /// parent is known from LOOKUP, READDIR, CREATE or RENAME: clients keep
    /// old handles after a rename, so the handle's parent can be stale.
    fn note_parent(&self, _obj: ObjId, _parent: ObjId) {}

    /// Changes when buffered UNSTABLE writes were discarded; mixed into the
    /// NFS write verifier so clients resend.
    fn write_generation(&self) -> u64 {
        0
    }

    fn parent_of(&self, _obj: ObjId) -> ObjId {
        0
    }

    /// Backend id of the root directory.
    async fn root(&self) -> FsResult<ObjId>;

    /// Look up one component. "name" may be "." or "..". For the root
    /// directory, ".." returns the root itself.
    async fn lookup(&self, dir: ObjId, name: &str) -> FsResult<ObjId>;

    async fn getattr(&self, id: ObjId) -> FsResult<Attr>;

    async fn setattr(&self, id: ObjId, set: &SetAttr) -> FsResult<Attr>;

    /// Returns (data, eof).
    async fn read(&self, id: ObjId, offset: u64, count: u32) -> FsResult<(Vec<u8>, bool)>;

    async fn write(&self, id: ObjId, offset: u64, data: &[u8]) -> FsResult<Attr>;

    /// Flush buffered writes for this object. Default is a no-op.
    async fn commit(&self, _id: ObjId) -> FsResult<()> {
        Ok(())
    }

    /// Create a regular file. "exclusive": fail with Exist if present.
    async fn create(
        &self,
        dir: ObjId,
        name: &str,
        set: &SetAttr,
        exclusive: bool,
    ) -> FsResult<(ObjId, Attr)>;

    async fn mkdir(&self, dir: ObjId, name: &str, set: &SetAttr) -> FsResult<(ObjId, Attr)>;

    async fn symlink(
        &self,
        dir: ObjId,
        name: &str,
        target: &str,
        set: &SetAttr,
    ) -> FsResult<(ObjId, Attr)>;

    async fn readlink(&self, id: ObjId) -> FsResult<String>;

    /// Remove a non-directory. Must fail with IsDir for directories.
    async fn remove(&self, dir: ObjId, name: &str) -> FsResult<()>;

    /// Remove an empty directory. Must fail with NotDir for non-directories.
    async fn rmdir(&self, dir: ObjId, name: &str) -> FsResult<()>;

    async fn rename(&self, from_dir: ObjId, from: &str, to_dir: ObjId, to: &str) -> FsResult<()>;

    /// All entries of a directory (without "." and ".."), in a deterministic
    /// order. Pagination is handled by the export layer.
    async fn readdir(&self, dir: ObjId) -> FsResult<Vec<DirEntry>>;

    async fn fsstat(&self) -> FsResult<FsStats>;
}
