//! Storage backends.
//!
//! StorageBackend is the protocol-neutral boundary the S3 front end talks
//! to.  Phase 1 ships PosixBackend (S3 over the OrangeFS POSIX namespace via
//! libpvfs2); the v3 object layer gets its own implementation later without
//! touching the S3 code.
use crate::ffi::{self, Cred, Errno, T_DIR, T_FILE, T_SYMLINK};
use crate::pool::BlockingPool;
use crate::enc::{self, KeyRing, Sealer};
use crate::sts::{now, Identity};
use bytes::Bytes;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

/// A directory policy xattr: an encryption policy or the explicit opt-out.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DirPol {
    Enc(enc::DirPolicy),
    OptOut,
}

/// Per-bucket staging root for in-flight PUTs and multipart uploads
/// (one private u<uid> subdirectory per identity).
pub const STAGING: &str = ".ofs-s3-multipart";
/// Reserved name prefix: never addressable or listed through S3.
pub const RESERVED_PREFIX: &str = ".ofs-s3-";
pub const X_ETAG: &str = "user.ofs.s3.etag";
pub const X_CTYPE: &str = "user.ofs.s3.content-type";
pub const X_META: &str = "user.ofs.s3.meta";
pub const X_MPU: &str = "user.ofs.s3.mpu";
pub const X_ENC: &str = crate::enc::XATTR;
pub const X_ENC_POLICY: &str = crate::enc::XATTR_POLICY;

#[derive(Debug)]
pub enum BError {
    NoSuchBucket,
    NoSuchKey,
    NoSuchUpload,
    BucketExists,
    BucketNotEmpty,
    AccessDenied(String),
    SymlinkRejected(String),
    InvalidKey(String),
    InvalidPart(String),
    InvalidPartOrder,
    Conflict(String),
    /// The server refused an operation across an encryption boundary.
    Boundary(String),
    Io(Errno),
    Internal(String),
}
pub type BResult<T> = Result<T, BError>;

fn map_errno(e: Errno) -> BError {
    match e.0 {
        libc::EXDEV => BError::Boundary("operation crosses an encryption policy boundary".into()),
        libc::EACCES | libc::EPERM => BError::AccessDenied(e.to_string()),
        libc::ENOENT | libc::ENOTDIR => BError::NoSuchKey,
        _ => BError::Io(e),
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ObjectMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_type: Option<String>,
    #[serde(default)]
    pub user: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct ObjectInfo {
    pub handle: u64,
    pub size: u64,
    pub mtime: u64,
    pub etag: Option<String>,
    pub meta: ObjectMeta,
    /// OFS-ENC-v1 header (user.ofs.enc.hdr) when the object is encrypted
    pub enc: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct BucketInfo {
    pub name: String,
    pub ctime: u64,
}

/// An open staging file being written.
#[derive(Debug)]
pub struct WriteHandle {
    pub(crate) dir: u64,
    pub(crate) name: String,
    pub(crate) handle: u64,
    /// KEK id + chunk size when this is a part of an encrypted multipart upload
    pub(crate) enc: Option<enc::EncChoice>,
}

impl WriteHandle {
    pub fn handle(&self) -> u64 {
        self.handle
    }
    pub fn encrypted_upload(&self) -> Option<&enc::EncChoice> {
        self.enc.as_ref()
    }
}

#[derive(Debug, Clone, Default)]
pub struct ListQuery {
    pub prefix: String,
    pub delimiter: Option<String>,
    pub start_after: Option<String>,
    pub max_keys: usize,
    /// report plaintext sizes of encrypted objects (one xattr read per file)
    pub enc_sizes: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListItem {
    Object { key: String, size: u64, mtime: u64 },
    Prefix(String),
}

impl ListItem {
    pub fn key(&self) -> &str {
        match self {
            ListItem::Object { key, .. } => key,
            ListItem::Prefix(p) => p,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ListPage {
    pub items: Vec<ListItem>,
    pub truncated: bool,
}

#[async_trait::async_trait]
pub trait StorageBackend: Send + Sync + 'static {
    async fn list_buckets(&self, id: &Identity) -> BResult<Vec<BucketInfo>>;
    async fn create_bucket(&self, id: &Identity, bucket: &str) -> BResult<()>;
    async fn delete_bucket(&self, id: &Identity, bucket: &str) -> BResult<()>;
    async fn head_bucket(&self, id: &Identity, bucket: &str) -> BResult<()>;
    async fn stat_object(&self, id: &Identity, bucket: &str, key: &str) -> BResult<ObjectInfo>;
    async fn read(&self, id: &Identity, obj: &ObjectInfo, off: u64, len: usize) -> BResult<Bytes>;
    async fn begin_write(&self, id: &Identity, bucket: &str, key: &str) -> BResult<WriteHandle>;
    /// Writes buf at off; hands the buffer back for reuse.
    async fn write(&self, id: &Identity, h: &WriteHandle, off: u64, buf: Vec<u8>) -> BResult<Vec<u8>>;
    /// Sets metadata on the staged file, then atomically renames it into place.
    #[allow(clippy::too_many_arguments)]
    async fn commit_object(&self, id: &Identity, h: WriteHandle, bucket: &str, key: &str, etag: &str, meta: &ObjectMeta, enc_hdr: Option<Vec<u8>>) -> BResult<()>;
    async fn abort_write(&self, id: &Identity, h: WriteHandle);
    async fn make_dir_marker(&self, id: &Identity, bucket: &str, key: &str) -> BResult<()>;
    async fn delete_object(&self, id: &Identity, bucket: &str, key: &str) -> BResult<()>;
    async fn list(&self, id: &Identity, bucket: &str, q: &ListQuery) -> BResult<ListPage>;
    async fn create_upload(&self, id: &Identity, bucket: &str, key: &str, meta: &ObjectMeta, encrypt: Option<enc::EncChoice>) -> BResult<String>;
    /// Nearest user.ofs.enc.policy and strip_size on bucket/key's parent
    /// directories.  Invalid policies fail closed.
    async fn enc_target(&self, id: &Identity, bucket: &str, key: &str) -> BResult<enc::EncTarget>;
    async fn begin_part(&self, id: &Identity, bucket: &str, key: &str, upload_id: &str, part: i32) -> BResult<WriteHandle>;
    async fn commit_part(&self, id: &Identity, h: WriteHandle, etag: &str, enc_hdr: Option<Vec<u8>>) -> BResult<()>;
    async fn complete_upload(&self, id: &Identity, bucket: &str, key: &str, upload_id: &str, parts: &[(i32, String)], ring: Option<Arc<KeyRing>>) -> BResult<String>;
    /// File system id (for OFS-ENC-v1 object ids).
    fn fs_id(&self) -> u32;
    async fn abort_upload(&self, id: &Identity, bucket: &str, key: &str, upload_id: &str) -> BResult<()>;
}

// ---------------------------------------------------------------------
// validation helpers (pure, unit tested)
// ---------------------------------------------------------------------

/// Splits an object key into path segments.  Rejects empty, "." and ".."
/// segments, over-long segments and the reserved ".ofs-s3-" names.
/// Returns (segments, trailing_slash).
pub fn key_segments(key: &str) -> BResult<(Vec<&str>, bool)> {
    if key.is_empty() || key.len() > 4096 {
        return Err(BError::InvalidKey("empty or too long key".into()));
    }
    if key.contains('\0') {
        return Err(BError::InvalidKey("NUL in key".into()));
    }
    let trailing = key.ends_with('/');
    let body = if trailing { &key[..key.len() - 1] } else { key };
    let segs: Vec<&str> = body.split('/').collect();
    for s in &segs {
        if s.is_empty() || *s == "." || *s == ".." {
            return Err(BError::InvalidKey(format!("invalid path segment {s:?} in key")));
        }
        if s.len() > 255 {
            return Err(BError::InvalidKey("path segment longer than 255 bytes".into()));
        }
        if s.starts_with(RESERVED_PREFIX) {
            return Err(BError::InvalidKey("reserved name in key".into()));
        }
    }
    Ok((segs, trailing))
}

pub fn valid_upload_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn rand_hex(n: usize) -> String {
    let mut b = vec![0u8; n];
    rand::rngs::OsRng.fill_bytes(&mut b);
    hex::encode(b)
}

/// Sort key for a directory entry: directories sort as "name/" so a
/// depth-first walk in this order yields keys in global UTF-8 byte order.
pub fn sort_key(name: &str, is_dir: bool) -> String {
    if is_dir {
        format!("{name}/")
    } else {
        name.to_owned()
    }
}

// ---------------------------------------------------------------------
// PosixBackend
// ---------------------------------------------------------------------

pub struct PosixBackend {
    inner: Arc<Inner>,
    pool: BlockingPool,
    chunk: usize,
}

struct Inner {
    fs: i32,
    root: u64,
    keypath: Option<String>,
    issuer: Option<String>,
    ttl: u32,
    creds: Mutex<HashMap<(u32, u32), Arc<Cred>>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct UploadRecord {
    key: String,
    meta: ObjectMeta,
    /// KEK id of an encrypted upload
    #[serde(default, skip_serializing_if = "Option::is_none")]
    enc: Option<String>,
    /// plaintext chunk size of an encrypted upload (absent = legacy 65536)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    cs: Option<usize>,
}

impl Inner {
    /// Signed OrangeFS credential for this identity (cached until close to expiry).
    fn cred(&self, id: &Identity) -> BResult<Arc<Cred>> {
        if id.uid == 0 || id.gid == 0 {
            return Err(BError::AccessDenied("root identities are never used".into()));
        }
        let k = (id.uid, id.gid);
        if let Some(c) = self.creds.lock().unwrap().get(&k) {
            if c.timeout() > now() + 300 {
                return Ok(c.clone());
            }
        }
        let c = Arc::new(
            Cred::new(id.uid, id.gid, self.ttl, self.keypath.as_deref(), self.issuer.as_deref())
                .map_err(BError::Internal)?,
        );
        self.creds.lock().unwrap().insert(k, c.clone());
        Ok(c)
    }

    fn child(&self, c: &Cred, parent: u64, name: &str) -> BResult<Option<(u64, ffi::OfsStat)>> {
        match ffi::lookup1(c, self.fs, parent, name) {
            Ok(v) => Ok(Some(v)),
            Err(Errno(libc::ENOENT)) => Ok(None),
            Err(e) => Err(map_errno(e)),
        }
    }

    fn bucket(&self, c: &Cred, bucket: &str) -> BResult<u64> {
        if bucket.starts_with('.') || bucket.contains('/') {
            return Err(BError::NoSuchBucket);
        }
        match self.child(c, self.root, bucket)? {
            None => Err(BError::NoSuchBucket),
            Some((_, st)) if st.kind == T_SYMLINK => Err(BError::SymlinkRejected(format!("bucket {bucket} is a symbolic link"))),
            Some((h, st)) if st.kind == T_DIR => Ok(h),
            Some(_) => Err(BError::NoSuchBucket),
        }
    }

    /// Looks up (and with create=true, makes) a directory chain below start.
    /// Never follows a symlink: any symlink in the chain is an error.
    fn walk_dirs(&self, c: &Cred, start: u64, segs: &[&str], create: bool) -> BResult<Option<u64>> {
        let mut cur = start;
        for s in segs {
            match self.child(c, cur, s)? {
                Some((_, st)) if st.kind == T_SYMLINK => {
                    return Err(BError::SymlinkRejected(format!("path segment {s:?} is a symbolic link")))
                }
                Some((h, st)) if st.kind == T_DIR => cur = h,
                Some(_) => {
                    if create {
                        return Err(BError::Conflict(format!("{s:?} exists and is not a directory")));
                    }
                    return Ok(None);
                }
                None if create => {
                    let h = self.ensure_dir(c, cur, s, 0o755)?;
                    self.inherit_policy(c, cur, h)?;
                    cur = h;
                }
                None => return Ok(None),
            }
        }
        Ok(Some(cur))
    }

    /// Encryption policy of one directory (fail closed if invalid).
    /// Ok(None): no policy xattr.  Ok(Some(DirPol::OptOut)): explicit
    /// OFSENCPOL1;v=1;alg=NONE, which stops inheritance from ancestors.
    fn dir_policy(&self, c: &Cred, h: u64) -> BResult<Option<DirPol>> {
        match ffi::getxattr(c, self.fs, h, X_ENC_POLICY).map_err(map_errno)? {
            None => Ok(None),
            Some(v) if enc::is_opt_out(&v) => Ok(Some(DirPol::OptOut)),
            Some(v) => enc::parse_dir_policy(&v)
                .map(|p| Some(DirPol::Enc(p)))
                .map_err(|e| BError::AccessDenied(format!("invalid {X_ENC_POLICY} on a directory: {e}"))),
        }
    }

    /// strip_size of a directory's distribution (a layout hint: unreadable
    /// or malformed values are ignored, never fatal).
    fn dir_stripe(&self, c: &Cred, h: u64) -> Option<u64> {
        ffi::getxattr(c, self.fs, h, enc::XATTR_DIST_PARAMS).ok().flatten().and_then(|v| enc::parse_strip_size(&v))
    }

    /// Copies the parent's policy (and stripe hint, when OrangeFS did not
    /// already) onto a directory the gateway just created, so POSIX clients
    /// see the same policy boundary and new files keep the same layout.
    fn inherit_policy(&self, c: &Cred, parent: u64, child: u64) -> BResult<()> {
        if let Some(v) = ffi::getxattr(c, self.fs, parent, X_ENC_POLICY).map_err(map_errno)? {
            if ffi::getxattr(c, self.fs, child, X_ENC_POLICY).map_err(map_errno)?.is_none() {
                ffi::setxattr(c, self.fs, child, X_ENC_POLICY, &v).map_err(map_errno)?;
            }
        }
        if let Ok(Some(v)) = ffi::getxattr(c, self.fs, parent, enc::XATTR_DIST_PARAMS) {
            if matches!(ffi::getxattr(c, self.fs, child, enc::XATTR_DIST_PARAMS), Ok(None)) {
                if let Err(e) = ffi::setxattr(c, self.fs, child, enc::XATTR_DIST_PARAMS, &v) {
                    tracing::debug!(errno = ?e, "could not copy dist_params to new directory");
                }
            }
        }
        Ok(())
    }

    /// Nearest-ancestor strip_size hint for an object key: staged files are
    /// created with it so the renamed object has its directory's layout.
    fn stripe_for(&self, c: &Cred, b: u64, key: &str) -> BResult<Option<u64>> {
        let (segs, _) = key_segments(key)?;
        let mut found = self.dir_stripe(c, b);
        let mut cur = b;
        for s in &segs[..segs.len().saturating_sub(1)] {
            match self.child(c, cur, s)? {
                Some((h, st)) if st.kind == T_DIR => {
                    cur = h;
                    if let Some(v) = self.dir_stripe(c, h) {
                        found = Some(v);
                    }
                }
                _ => break,
            }
        }
        Ok(found)
    }

    /// Effective policy and nearest stripe for an object key (bucket dir included).
    ///
    /// The policy is the nearest ancestor policy, except that an explicit
    /// opt-out (alg=NONE) makes the directory and everything below it
    /// plaintext.  When the immediate parent directory carries any policy
    /// xattr, that value alone decides: an enforcing server stamps every new
    /// directory with its parent's policy, including the opt-out marker, so
    /// a stamped parent is authoritative.  An unstamped parent (created
    /// while enforcement was off) keeps the older nearest-ancestor walk.
    fn policy_for(&self, c: &Cred, bucket: &str, key: &str) -> BResult<enc::EncTarget> {
        let b = self.bucket(c, bucket)?;
        let (segs, _) = key_segments(key)?;
        let mut chain: Vec<Option<DirPol>> = vec![self.dir_policy(c, b)?];
        let mut t = enc::EncTarget { policy: None, stripe: self.dir_stripe(c, b) };
        let mut cur = b;
        for s in &segs[..segs.len().saturating_sub(1)] {
            match self.child(c, cur, s)? {
                Some((h, st)) if st.kind == T_DIR => {
                    cur = h;
                    chain.push(self.dir_policy(c, h)?);
                    if let Some(s) = self.dir_stripe(c, h) {
                        t.stripe = Some(s);
                    }
                }
                _ => break,
            }
        }
        let decide = |p: &Option<DirPol>| -> Option<enc::DirPolicy> {
            match p {
                Some(DirPol::Enc(p)) => Some(p.clone()),
                _ => None,
            }
        };
        let immediate = chain.last().cloned().flatten();
        if immediate.is_some() {
            t.policy = decide(&immediate);
        } else {
            for p in &chain {
                if p.is_some() {
                    t.policy = decide(p);
                }
            }
        }
        Ok(t)
    }

    fn ensure_dir(&self, c: &Cred, parent: u64, name: &str, mode: u32) -> BResult<u64> {
        match self.child(c, parent, name)? {
            Some((h, st)) if st.kind == T_DIR => return Ok(h),
            Some((_, st)) if st.kind == T_SYMLINK => {
                return Err(BError::SymlinkRejected(format!("{name:?} is a symbolic link")))
            }
            Some(_) => return Err(BError::Conflict(format!("{name:?} exists and is not a directory"))),
            None => {}
        }
        match ffi::mkdir(c, self.fs, parent, name, mode) {
            Ok(h) => Ok(h),
            Err(Errno(libc::EEXIST)) => match self.child(c, parent, name)? {
                Some((h, st)) if st.kind == T_DIR => Ok(h),
                _ => Err(BError::Conflict(format!("{name:?} raced with a non-directory"))),
            },
            Err(e) => Err(map_errno(e)),
        }
    }

    /// Resolves bucket/key to (parent dir, leaf name, handle, stat).
    fn resolve(&self, c: &Cred, bucket: &str, key: &str) -> BResult<(u64, String, u64, ffi::OfsStat)> {
        let b = self.bucket(c, bucket)?;
        let (segs, _) = key_segments(key)?;
        let (leaf, dirs) = segs.split_last().unwrap();
        let parent = self.walk_dirs(c, b, dirs, false)?.ok_or(BError::NoSuchKey)?;
        match self.child(c, parent, leaf)? {
            None => Err(BError::NoSuchKey),
            Some((_, st)) if st.kind == T_SYMLINK => {
                Err(BError::SymlinkRejected(format!("object {key:?} is a symbolic link")))
            }
            Some((h, st)) => Ok((parent, (*leaf).to_owned(), h, st)),
        }
    }

    fn get_meta(&self, c: &Cred, h: u64) -> BResult<(Option<String>, ObjectMeta)> {
        let etag = ffi::getxattr(c, self.fs, h, X_ETAG).map_err(map_errno)?.map(|v| String::from_utf8_lossy(&v).into_owned());
        let mut meta: ObjectMeta = match ffi::getxattr(c, self.fs, h, X_META).map_err(map_errno)? {
            Some(v) => serde_json::from_slice(&v).unwrap_or_default(),
            None => ObjectMeta::default(),
        };
        if meta.content_type.is_none() {
            meta.content_type = ffi::getxattr(c, self.fs, h, X_CTYPE)
                .map_err(map_errno)?
                .map(|v| String::from_utf8_lossy(&v).into_owned());
        }
        Ok((etag, meta))
    }

    fn set_meta(&self, c: &Cred, h: u64, etag: &str, meta: &ObjectMeta) -> BResult<()> {
        ffi::setxattr(c, self.fs, h, X_ETAG, etag.as_bytes()).map_err(map_errno)?;
        if let Some(ct) = &meta.content_type {
            ffi::setxattr(c, self.fs, h, X_CTYPE, ct.as_bytes()).map_err(map_errno)?;
        }
        if !meta.user.is_empty() {
            let j = serde_json::to_vec(meta).map_err(|e| BError::Internal(e.to_string()))?;
            if j.len() > 7000 {
                return Err(BError::InvalidKey("user metadata too large".into()));
            }
            ffi::setxattr(c, self.fs, h, X_META, &j).map_err(map_errno)?;
        }
        Ok(())
    }

    /// Renames a fully written staging file into bucket/key.  Metadata has
    /// already been set on it, so readers never see a partial object or an
    /// object without its ETag/metadata.
    fn install(&self, c: &Cred, staged_dir: u64, staged_name: &str, bucket: &str, key: &str) -> BResult<()> {
        let b = self.bucket(c, bucket)?;
        let (segs, _) = key_segments(key)?;
        let (leaf, dirs) = segs.split_last().unwrap();
        let parent = self.walk_dirs(c, b, dirs, true)?.ok_or(BError::NoSuchKey)?;
        match self.child(c, parent, leaf)? {
            Some((_, st)) if st.kind == T_SYMLINK => {
                return Err(BError::SymlinkRejected(format!("object {key:?} is a symbolic link")))
            }
            Some((_, st)) if st.kind == T_DIR => {
                return Err(BError::Conflict(format!("{key:?} is a directory (prefix) in the POSIX namespace")))
            }
            _ => {}
        }
        match ffi::rename(c, self.fs, staged_dir, staged_name, parent, leaf) {
            Ok(()) => Ok(()),
            Err(Errno(libc::EEXIST)) | Err(Errno(libc::ENOTEMPTY)) => {
                // Fallback if the server refuses rename-over-existing.
                ffi::remove(c, self.fs, parent, leaf).map_err(map_errno)?;
                ffi::rename(c, self.fs, staged_dir, staged_name, parent, leaf).map_err(map_errno)
            }
            Err(e) => Err(map_errno(e)),
        }
    }


    /// Boundary key of a directory: its own policy xattr.  An enforcing
    /// server stamps every new directory with its parent's policy, so a
    /// directory's own xattr is what the server compares on rename.  A
    /// missing xattr and the opt-out marker are both plaintext.
    fn boundary_key(&self, c: &Cred, h: u64) -> BResult<String> {
        Ok(match self.dir_policy(c, h)? {
            Some(DirPol::Enc(p)) => p.kek,
            _ => "none".to_string(),
        })
    }

    /// Destination parent of bucket/key and the boundary key that parent
    /// will have.  Missing prefix directories are not created; a directory
    /// created later inherits the nearest existing ancestor's policy.
    fn dest_boundary(&self, c: &Cred, b: u64, key: &str) -> BResult<(Option<u64>, String)> {
        let (segs, _) = key_segments(key)?;
        let dirs = &segs[..segs.len().saturating_sub(1)];
        let mut cur = b;
        let mut key_now = self.boundary_key(c, b)?;
        for s in dirs {
            match self.child(c, cur, s)? {
                Some((h, st)) if st.kind == T_DIR => {
                    cur = h;
                    key_now = self.boundary_key(c, h)?;
                }
                Some((_, st)) if st.kind == T_SYMLINK => {
                    return Err(BError::SymlinkRejected(format!("path segment {s:?} is a symbolic link")))
                }
                _ => return Ok((None, key_now)),
            }
        }
        Ok((Some(cur), key_now))
    }

    /// Private hidden directory inside the destination parent, used to
    /// stage an object whose bucket staging directory is in a different
    /// encryption boundary.  The object is created here, so its bind is
    /// the destination policy and the final rename stays inside that
    /// boundary.  Mode 0700 keeps the in-progress bytes private, as the
    /// bucket staging directory does.
    fn dest_stage_dir(&self, c: &Cred, parent: u64) -> BResult<u64> {
        let name = format!("{RESERVED_PREFIX}stage-u{}", c.uid);
        match self.child(c, parent, &name)? {
            Some((h, st)) if st.kind == T_DIR => return Ok(h),
            Some(_) => return Err(BError::Conflict(format!("{name:?} exists and is not a directory"))),
            None => {}
        }
        let h = match ffi::mkdir(c, self.fs, parent, &name, 0o700) {
            Ok(h) => h,
            Err(Errno(libc::EEXIST)) => match self.child(c, parent, &name)? {
                Some((h, st)) if st.kind == T_DIR => return Ok(h),
                _ => return Err(BError::Conflict(format!("{name:?} raced with a non-directory"))),
            },
            Err(e) => return Err(map_errno(e)),
        };
        self.inherit_policy(c, parent, h)?;
        Ok(h)
    }

    /// Where a new staged object for bucket/key should be created.
    /// Normally the bucket staging directory.  When that directory's
    /// boundary differs from the destination directory's boundary, the
    /// object is created in a hidden subdirectory of the destination
    /// instead, because the encryption header and chunk tags are bound to
    /// the object's handle and cannot be copied onto a new object.
    fn stage_location(&self, c: &Cred, b: u64, key: &str, staging: u64) -> BResult<u64> {
        let stage_key = self.boundary_key(c, staging)?;
        let (parent, dest_key) = self.dest_boundary(c, b, key)?;
        if stage_key == dest_key {
            return Ok(staging);
        }
        let parent = match parent {
            Some(p) => p,
            None => self.walk_dirs(c, b, &key_segments(key)?.0[..key_segments(key)?.0.len().saturating_sub(1)], true)?
                .ok_or(BError::NoSuchKey)?,
        };
        self.dest_stage_dir(c, parent)
    }

    /// Per-user staging directory: <bucket>/.ofs-s3-multipart/u<uid>/ (0700).
    /// OrangeFS has no sticky bit, so each identity gets its own private
    /// subdirectory instead of sharing one world-writable directory.
    fn staging(&self, c: &Cred, b: u64) -> BResult<u64> {
        let top = self.ensure_dir(c, b, STAGING, 0o777)?;
        self.ensure_dir(c, top, &format!("u{}", c.uid), 0o700)
    }

    fn existing_staging(&self, c: &Cred, b: u64) -> BResult<Option<u64>> {
        let Some((top, s)) = self.child(c, b, STAGING)? else { return Ok(None) };
        if s.kind != T_DIR {
            return Ok(None);
        }
        Ok(match self.child(c, top, &format!("u{}", c.uid))? {
            Some((h, s)) if s.kind == T_DIR => Some(h),
            _ => None,
        })
    }

    fn upload_dir(&self, c: &Cred, bucket: &str, key: &str, upload_id: &str) -> BResult<u64> {
        self.upload_dir_rec(c, bucket, key, upload_id).map(|(up, _)| up)
    }

    fn upload_dir_rec(&self, c: &Cred, bucket: &str, key: &str, upload_id: &str) -> BResult<(u64, UploadRecord)> {
        if !valid_upload_id(upload_id) {
            return Err(BError::NoSuchUpload);
        }
        let b = self.bucket(c, bucket)?;
        let st = self.existing_staging(c, b)?.ok_or(BError::NoSuchUpload)?;
        let up = match self.child(c, st, upload_id)? {
            Some((h, s)) if s.kind == T_DIR => h,
            _ => return Err(BError::NoSuchUpload),
        };
        let rec: UploadRecord = match ffi::getxattr(c, self.fs, up, X_MPU).map_err(map_errno)? {
            Some(v) => serde_json::from_slice(&v).map_err(|_| BError::NoSuchUpload)?,
            None => return Err(BError::NoSuchUpload),
        };
        if rec.key != key {
            return Err(BError::NoSuchUpload);
        }
        Ok((up, rec))
    }

    fn prune_empty_parents(&self, c: &Cred, b: u64, dirs: &[&str]) {
        // Best effort: remove now-empty prefix directories, deepest first.
        for n in (1..=dirs.len()).rev() {
            let Ok(Some(parent)) = self.walk_dirs(c, b, &dirs[..n - 1], false) else { return };
            match ffi::readdir_all(c, self.fs, match self.child(c, parent, dirs[n - 1]) {
                Ok(Some((h, st))) if st.kind == T_DIR => h,
                _ => return,
            }) {
                Ok(v) if v.is_empty() => {
                    if ffi::remove(c, self.fs, parent, dirs[n - 1]).is_err() {
                        return;
                    }
                }
                _ => return,
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn walk_list(
        &self,
        c: &Cred,
        dir: u64,
        dir_key: &str,
        at_bucket_root: bool,
        q: &ListQuery,
        out: &mut Vec<ListItem>,
        last_cp: &mut Option<String>,
        done: &mut bool,
    ) -> BResult<()> {
        let mut ents: Vec<(String, ffi::Dirent)> = ffi::readdir_all(c, self.fs, dir)
            .map_err(map_errno)?
            .into_iter()
            .filter(|e| !(e.name.starts_with(RESERVED_PREFIX) || (at_bucket_root && e.name == STAGING)))
            .filter(|e| e.kind == T_DIR || e.kind == T_FILE) // symlinks are never exposed
            .map(|e| (sort_key(&e.name, e.kind == T_DIR), e))
            .collect();
        ents.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
        let sa = q.start_after.as_deref();
        let delim = q.delimiter.as_deref().filter(|d| !d.is_empty());
        let cp_resume = |k: &str| -> bool {
            matches!((sa, delim), (Some(s), Some(d)) if s.ends_with(d) && k.starts_with(s))
        };
        for (sk, e) in ents {
            if *done {
                return Ok(());
            }
            let full = format!("{dir_key}{sk}");
            let is_dir = e.kind == T_DIR;
            let under = full.starts_with(&q.prefix);
            if !under && !(is_dir && q.prefix.starts_with(&full)) {
                continue;
            }
            if let Some(s) = sa {
                if is_dir {
                    if full.as_str() < s && !s.starts_with(&full) {
                        continue; // whole subtree sorts before the resume point
                    }
                } else if full.as_str() <= s {
                    continue;
                }
            }
            if is_dir {
                if delim == Some("/") && under {
                    emit_prefix(full, q, out, last_cp, done, sa);
                    continue;
                }
                self.walk_list(c, e.handle, &full, false, q, out, last_cp, done)?;
                continue;
            }
            if cp_resume(&full) {
                continue;
            }
            if let Some(d) = delim {
                let rest = &full[q.prefix.len()..];
                if let Some(i) = rest.find(d) {
                    let cp = format!("{}{}", q.prefix, &rest[..i + d.len()]);
                    emit_prefix(cp, q, out, last_cp, done, sa);
                    continue;
                }
            }
            let size = if q.enc_sizes {
                match ffi::getxattr(c, self.fs, e.handle, X_ENC).map_err(map_errno)? {
                    Some(h) => enc::parse_header(&h).map(|h| h.ps).unwrap_or(e.size),
                    None => e.size,
                }
            } else {
                e.size
            };
            emit(ListItem::Object { key: full, size, mtime: e.mtime }, q, out, done);
        }
        Ok(())
    }
}

fn emit(item: ListItem, q: &ListQuery, out: &mut Vec<ListItem>, done: &mut bool) {
    if out.len() >= q.max_keys {
        *done = true;
        return;
    }
    out.push(item);
}

fn emit_prefix(cp: String, q: &ListQuery, out: &mut Vec<ListItem>, last: &mut Option<String>, done: &mut bool, sa: Option<&str>) {
    if last.as_deref() == Some(cp.as_str()) {
        return;
    }
    if let Some(s) = sa {
        if cp.as_str() <= s {
            return;
        }
    }
    *last = Some(cp.clone());
    emit(ListItem::Prefix(cp), q, out, done);
}

impl PosixBackend {
    pub async fn new(cfg: &crate::config::OrangeFsConfig) -> anyhow::Result<PosixBackend> {
        let pool = BlockingPool::new(cfg.blocking_threads);
        let cfg2 = cfg.clone();
        let inner = pool
            .run(move || -> anyhow::Result<Inner> {
                let fs = ffi::init().map_err(|e| anyhow::anyhow!("PVFS init failed: {e} (check PVFS2TAB_FILE)"))?;
                let mut inner = Inner {
                    fs,
                    root: 0,
                    keypath: cfg2.client_key.as_ref().map(|p| p.display().to_string()),
                    issuer: cfg2.issuer_host.clone(),
                    ttl: cfg2.credential_ttl_secs,
                    creds: Mutex::new(HashMap::new()),
                };
                // Resolve the namespace root as an unprivileged service identity.
                let me = unsafe { libc::getuid() };
                let svc = Identity { uid: if me == 0 { 65534 } else { me }, gid: if me == 0 { 65534 } else { unsafe { libc::getgid() } }, expires: u64::MAX, subject_hash: [0; 8], restricted: false };
                let c = inner.cred(&svc).map_err(|e| anyhow::anyhow!("credential: {e:?}"))?;
                let fsroot = ffi::lookup_root(&c, fs).map_err(|e| anyhow::anyhow!("root lookup: {e}"))?;
                let segs: Vec<&str> = cfg2.root.split('/').filter(|s| !s.is_empty()).collect();
                inner.root = inner
                    .walk_dirs(&c, fsroot, &segs, false)
                    .map_err(|e| anyhow::anyhow!("namespace root {}: {e:?}", cfg2.root))?
                    .ok_or_else(|| anyhow::anyhow!("namespace root {} does not exist", cfg2.root))?;
                Ok(inner)
            })
            .await?;
        Ok(PosixBackend { inner: Arc::new(inner), pool, chunk: cfg.io_chunk_bytes })
    }

    pub fn chunk_size(&self) -> usize {
        self.chunk
    }

    async fn run<T, F>(&self, id: &Identity, f: F) -> BResult<T>
    where
        F: FnOnce(&Inner, &Cred) -> BResult<T> + Send + 'static,
        T: Send + 'static,
    {
        let inner = self.inner.clone();
        let id = id.clone();
        self.pool
            .run(move || {
                let c = inner.cred(&id)?;
                f(&inner, &c)
            })
            .await
    }
}

#[async_trait::async_trait]
impl StorageBackend for PosixBackend {
    async fn list_buckets(&self, id: &Identity) -> BResult<Vec<BucketInfo>> {
        self.run(id, |i, c| {
            let mut v: Vec<BucketInfo> = ffi::readdir_all(c, i.fs, i.root)
                .map_err(map_errno)?
                .into_iter()
                .filter(|e| e.kind == T_DIR && !e.name.starts_with('.') && s3s::path::check_bucket_name(&e.name))
                .map(|e| BucketInfo { name: e.name, ctime: e.mtime })
                .collect();
            v.sort_by(|a, b| a.name.cmp(&b.name));
            Ok(v)
        })
        .await
    }

    async fn create_bucket(&self, id: &Identity, bucket: &str) -> BResult<()> {
        let bucket = bucket.to_owned();
        self.run(id, move |i, c| {
            if bucket.starts_with('.') {
                return Err(BError::InvalidKey("invalid bucket name".into()));
            }
            match ffi::mkdir(c, i.fs, i.root, &bucket, 0o755) {
                Ok(_) => Ok(()),
                Err(Errno(libc::EEXIST)) => Err(BError::BucketExists),
                Err(e) => Err(map_errno(e)),
            }
        })
        .await
    }

    async fn delete_bucket(&self, id: &Identity, bucket: &str) -> BResult<()> {
        let bucket = bucket.to_owned();
        self.run(id, move |i, c| {
            let b = i.bucket(c, &bucket)?;
            let ents = ffi::readdir_all(c, i.fs, b).map_err(map_errno)?;
            if ents.iter().any(|e| e.name != STAGING) {
                return Err(BError::BucketNotEmpty);
            }
            if let Some(st) = ents.iter().find(|e| e.name == STAGING) {
                // per-user staging dirs: all must be empty (and removable)
                for u in ffi::readdir_all(c, i.fs, st.handle).map_err(|_| BError::BucketNotEmpty)? {
                    if !ffi::readdir_all(c, i.fs, u.handle).map_err(|_| BError::BucketNotEmpty)?.is_empty() {
                        return Err(BError::BucketNotEmpty);
                    }
                    ffi::remove(c, i.fs, st.handle, &u.name).map_err(|_| BError::BucketNotEmpty)?;
                }
                ffi::remove(c, i.fs, b, STAGING).map_err(map_errno)?;
            }
            ffi::remove(c, i.fs, i.root, &bucket).map_err(map_errno)
        })
        .await
    }

    async fn head_bucket(&self, id: &Identity, bucket: &str) -> BResult<()> {
        let bucket = bucket.to_owned();
        self.run(id, move |i, c| i.bucket(c, &bucket).map(|_| ())).await
    }

    async fn stat_object(&self, id: &Identity, bucket: &str, key: &str) -> BResult<ObjectInfo> {
        let (bucket, key) = (bucket.to_owned(), key.to_owned());
        self.run(id, move |i, c| {
            let (_, _, h, st) = i.resolve(c, &bucket, &key)?;
            if st.kind != T_FILE {
                return Err(BError::NoSuchKey);
            }
            let st = ffi::stat(c, i.fs, h, true).map_err(map_errno)?;
            let (etag, meta) = i.get_meta(c, h)?;
            let enc = ffi::getxattr(c, i.fs, h, X_ENC).map_err(map_errno)?;
            Ok(ObjectInfo { handle: h, size: st.size, mtime: st.mtime, etag, meta, enc })
        })
        .await
    }

    async fn read(&self, id: &Identity, obj: &ObjectInfo, off: u64, len: usize) -> BResult<Bytes> {
        let h = obj.handle;
        self.run(id, move |i, c| {
            let mut buf = vec![0u8; len];
            let n = ffi::read_at(c, i.fs, h, off, &mut buf).map_err(map_errno)?;
            buf.truncate(n);
            Ok(Bytes::from(buf))
        })
        .await
    }

    async fn begin_write(&self, id: &Identity, bucket: &str, key: &str) -> BResult<WriteHandle> {
        key_segments(key)?;
        let (bucket, key) = (bucket.to_owned(), key.to_owned());
        self.run(id, move |i, c| {
            let b = i.bucket(c, &bucket)?;
            let stripe = i.stripe_for(c, b, &key)?;
            let st = i.staging(c, b)?;
            let st = i.stage_location(c, b, &key, st)?;
            let name = format!("put-{}", rand_hex(12));
            let h = ffi::create_striped(c, i.fs, st, &name, 0o644, stripe).map_err(map_errno)?;
            Ok(WriteHandle { dir: st, name, handle: h, enc: None })
        })
        .await
    }

    async fn write(&self, id: &Identity, h: &WriteHandle, off: u64, buf: Vec<u8>) -> BResult<Vec<u8>> {
        let fh = h.handle;
        self.run(id, move |i, c| {
            ffi::write_at(c, i.fs, fh, off, &buf).map_err(map_errno)?;
            Ok(buf)
        })
        .await
    }

    async fn commit_object(&self, id: &Identity, h: WriteHandle, bucket: &str, key: &str, etag: &str, meta: &ObjectMeta, enc_hdr: Option<Vec<u8>>) -> BResult<()> {
        let (bucket, key, etag, meta) = (bucket.to_owned(), key.to_owned(), etag.to_owned(), meta.clone());
        let r = self
            .run(id, move |i, c| {
                // H3: metadata (and the wrapped-DEK header) BEFORE the atomic rename
                if let Some(hdr) = &enc_hdr {
                    ffi::setxattr(c, i.fs, h.handle, X_ENC, hdr).map_err(map_errno)?;
                }
                i.set_meta(c, h.handle, &etag, &meta)?;
                i.install(c, h.dir, &h.name, &bucket, &key)
                    .inspect_err(|_| {
                        let _ = ffi::remove(c, i.fs, h.dir, &h.name);
                    })
            })
            .await;
        r
    }

    async fn abort_write(&self, id: &Identity, h: WriteHandle) {
        let _ = self
            .run(id, move |i, c| ffi::remove(c, i.fs, h.dir, &h.name).map_err(map_errno))
            .await;
    }

    async fn make_dir_marker(&self, id: &Identity, bucket: &str, key: &str) -> BResult<()> {
        let (bucket, key) = (bucket.to_owned(), key.to_owned());
        self.run(id, move |i, c| {
            let b = i.bucket(c, &bucket)?;
            let (segs, _) = key_segments(&key)?;
            i.walk_dirs(c, b, &segs, true).map(|_| ())
        })
        .await
    }

    async fn delete_object(&self, id: &Identity, bucket: &str, key: &str) -> BResult<()> {
        let (bucket, key) = (bucket.to_owned(), key.to_owned());
        self.run(id, move |i, c| {
            let b = i.bucket(c, &bucket)?;
            let (segs, trailing) = key_segments(&key)?;
            let (parent, leaf, h, st) = match i.resolve(c, &bucket, &key) {
                Ok(v) => v,
                Err(BError::NoSuchKey) => return Ok(()), // S3: deleting a missing key succeeds
                Err(e) => return Err(e),
            };
            if st.kind == T_DIR
                && (!trailing || !ffi::readdir_all(c, i.fs, h).map_err(map_errno)?.is_empty()) {
                    return Ok(());
                }
            ffi::remove(c, i.fs, parent, &leaf).map_err(map_errno)?;
            let dirs: Vec<&str> = segs[..segs.len() - 1].to_vec();
            i.prune_empty_parents(c, b, &dirs);
            Ok(())
        })
        .await
    }

    async fn list(&self, id: &Identity, bucket: &str, q: &ListQuery) -> BResult<ListPage> {
        let (bucket, q) = (bucket.to_owned(), q.clone());
        self.run(id, move |i, c| {
            let b = i.bucket(c, &bucket)?;
            if q.max_keys == 0 {
                return Ok(ListPage::default());
            }
            // Start the walk at the deepest directory the prefix names.
            let (base_key, base) = match q.prefix.rfind('/') {
                None => (String::new(), b),
                Some(p) => {
                    let dir_part = &q.prefix[..p];
                    let segs: Vec<&str> = dir_part.split('/').collect();
                    if segs.iter().any(|s| s.is_empty() || *s == "." || *s == ".." || s.starts_with(RESERVED_PREFIX)) {
                        return Ok(ListPage::default());
                    }
                    match i.walk_dirs(c, b, &segs, false) {
                        Ok(Some(h)) => (q.prefix[..=p].to_owned(), h),
                        Ok(None) | Err(BError::SymlinkRejected(_)) | Err(BError::NoSuchKey) => return Ok(ListPage::default()),
                        Err(e) => return Err(e),
                    }
                }
            };
            let mut out = Vec::new();
            let mut last_cp = None;
            let mut done = false;
            i.walk_list(c, base, &base_key, base == b, &q, &mut out, &mut last_cp, &mut done)?;
            Ok(ListPage { items: out, truncated: done })
        })
        .await
    }

    async fn enc_target(&self, id: &Identity, bucket: &str, key: &str) -> BResult<enc::EncTarget> {
        let (bucket, key) = (bucket.to_owned(), key.to_owned());
        self.run(id, move |i, c| i.policy_for(c, &bucket, &key)).await
    }

    async fn create_upload(&self, id: &Identity, bucket: &str, key: &str, meta: &ObjectMeta, encrypt: Option<enc::EncChoice>) -> BResult<String> {
        let (_, trailing) = key_segments(key)?;
        if trailing {
            return Err(BError::InvalidKey("multipart key cannot end with '/'".into()));
        }
        let (bucket, rec) = (bucket.to_owned(), UploadRecord {
            key: key.to_owned(),
            meta: meta.clone(),
            enc: encrypt.as_ref().map(|e| e.kek.clone()),
            cs: encrypt.as_ref().map(|e| e.cs),
        });
        self.run(id, move |i, c| {
            let b = i.bucket(c, &bucket)?;
            let st = i.staging(c, b)?;
            let up_id = rand_hex(16);
            let up = ffi::mkdir(c, i.fs, st, &up_id, 0o700).map_err(map_errno)?;
            let j = serde_json::to_vec(&rec).map_err(|e| BError::Internal(e.to_string()))?;
            ffi::setxattr(c, i.fs, up, X_MPU, &j).map_err(map_errno)?;
            Ok(up_id)
        })
        .await
    }

    async fn begin_part(&self, id: &Identity, bucket: &str, key: &str, upload_id: &str, part: i32) -> BResult<WriteHandle> {
        if !(1..=10000).contains(&part) {
            return Err(BError::InvalidPart("part number must be 1..=10000".into()));
        }
        let (bucket, key, upload_id) = (bucket.to_owned(), key.to_owned(), upload_id.to_owned());
        self.run(id, move |i, c| {
            let (up, rec) = i.upload_dir_rec(c, &bucket, &key, &upload_id)?;
            let name = format!("part-{part:05}");
            if i.child(c, up, &name)?.is_some() {
                ffi::remove(c, i.fs, up, &name).map_err(map_errno)?;
            }
            let h = ffi::create(c, i.fs, up, &name, 0o600).map_err(map_errno)?;
            Ok(WriteHandle { dir: up, name, handle: h, enc: rec.enc.map(|kek| enc::EncChoice { kek, cs: rec.cs.unwrap_or(enc::LEGACY_CHUNK) }) })
        })
        .await
    }

    async fn commit_part(&self, id: &Identity, h: WriteHandle, etag: &str, enc_hdr: Option<Vec<u8>>) -> BResult<()> {
        let etag = etag.to_owned();
        self.run(id, move |i, c| {
            if let Some(hdr) = &enc_hdr {
                ffi::setxattr(c, i.fs, h.handle, X_ENC, hdr).map_err(map_errno)?;
            }
            ffi::setxattr(c, i.fs, h.handle, X_ETAG, etag.as_bytes()).map_err(map_errno)
        })
        .await
    }

    fn fs_id(&self) -> u32 {
        self.inner.fs as u32
    }

    async fn complete_upload(&self, id: &Identity, bucket: &str, key: &str, upload_id: &str, parts: &[(i32, String)], ring: Option<Arc<KeyRing>>) -> BResult<String> {
        if parts.is_empty() {
            return Err(BError::InvalidPart("no parts".into()));
        }
        if parts.windows(2).any(|w| w[0].0 >= w[1].0) {
            return Err(BError::InvalidPartOrder);
        }
        let (b2, k2, u2, p2) = (bucket.to_owned(), key.to_owned(), upload_id.to_owned(), parts.to_vec());
        // 1) validate parts, create the assembly file
        let (up, srcs, dst, rec, asm_dir, asm_name) = self
            .run(id, move |i, c| {
                let up = i.upload_dir(c, &b2, &k2, &u2)?;
                let mut srcs = Vec::new();
                for (n, want) in &p2 {
                    let name = format!("part-{n:05}");
                    let (h, _) = i.child(c, up, &name)?.ok_or_else(|| BError::InvalidPart(format!("part {n} not uploaded")))?;
                    let got = ffi::getxattr(c, i.fs, h, X_ETAG).map_err(map_errno)?.map(|v| String::from_utf8_lossy(&v).into_owned());
                    if got.as_deref() != Some(want.trim_matches('"')) {
                        return Err(BError::InvalidPart(format!("ETag mismatch for part {n}")));
                    }
                    let size = ffi::stat(c, i.fs, h, true).map_err(map_errno)?.size;
                    let hdr = ffi::getxattr(c, i.fs, h, X_ENC).map_err(map_errno)?;
                    srcs.push((h, size, got.unwrap(), hdr));
                }
                if i.child(c, up, "assembled")?.is_some() {
                    ffi::remove(c, i.fs, up, "assembled").map_err(map_errno)?;
                }
                let bkt = i.bucket(c, &b2)?;
                let stripe = i.stripe_for(c, bkt, &k2)?;
                let staging = i.staging(c, bkt)?;
                let chosen = i.stage_location(c, bkt, &k2, staging)?;
                let (asm_dir, asm_name) = if chosen == staging {
                    (up, "assembled".to_string())
                } else {
                    (chosen, format!("{RESERVED_PREFIX}asm-{}", rand_hex(12)))
                };
                if asm_dir == up {
                    if i.child(c, up, "assembled")?.is_some() {
                        ffi::remove(c, i.fs, up, "assembled").map_err(map_errno)?;
                    }
                }
                let dst = ffi::create_striped(c, i.fs, asm_dir, &asm_name, 0o644, stripe).map_err(map_errno)?;
                let rec: UploadRecord = serde_json::from_slice(&ffi::getxattr(c, i.fs, up, X_MPU).map_err(map_errno)?.unwrap_or_default())
                    .map_err(|_| BError::NoSuchUpload)?;
                Ok((up, srcs, dst, rec, asm_dir, asm_name))
            })
            .await?;
        // 2) Phase 1 assembly: chunked server-side copy through the gateway
        //    (2x write amplification; v3 replaces this with a manifest link).
        //    Encrypted uploads: each part was sealed under its own DEK; parts
        //    are opened and the assembled object is re-sealed under a fresh
        //    DEK bound to the final object's id.
        if rec.enc.is_some() && ring.is_none() {
            return Err(BError::Internal("encrypted upload but no KEK configured".into()));
        }
        let fsid = self.fs_id();
        let cs = rec.cs.unwrap_or(enc::LEGACY_CHUNK);
        if rec.enc.is_some() && !enc::valid_cs(cs) {
            return Err(BError::Internal(format!("upload record has invalid chunk size {cs}")));
        }
        // the assembled object's plaintext size is bound into every chunk,
        // so it is summed from the parts' headers before sealing starts
        let mut total = 0u64;
        for (_, size, _, hdr) in &srcs {
            total += match hdr {
                Some(hb) => enc::parse_header(hb).map_err(|e| BError::Internal(format!("part header: {e}")))?.ps,
                None => *size,
            };
        }
        let mut sealer = if rec.enc.is_some() { Some(Sealer::new(enc::ObjectKey::generate(enc::oid(fsid, dst), total, cs))) } else { None };
        let mut md5s = Vec::with_capacity(srcs.len() * 16);
        let mut out_off = 0u64;
        let mut pending: Vec<u8> = Vec::with_capacity(self.chunk + cs + enc::TAG);
        let chunk = self.chunk as u64;
        for (h, size, etag, hdr) in &srcs {
            md5s.extend_from_slice(&hex::decode(etag).map_err(|_| BError::InvalidPart("bad stored etag".into()))?);
            let part_key = match hdr {
                None => None,
                Some(hb) => {
                    let r = ring.as_ref().ok_or_else(|| BError::Internal("encrypted part but no KEK configured".into()))?;
                    Some(r.unwrap(hb, &enc::oid(fsid, *h), *size).map_err(|e| BError::Internal(format!("part decrypt: {e}")))?.1)
                }
            };
            if part_key.is_some() != rec.enc.is_some() {
                return Err(BError::InvalidPart("part encryption does not match the upload".into()));
            }
            // whole on-disk chunks of the part's own (self-describing) size
            let step = match &part_key {
                Some(k) => (chunk / k.ct_chunk() as u64).max(1) * k.ct_chunk() as u64,
                None => chunk,
            };
            let mut done = 0u64;
            while done < *size {
                let n = step.min(size - done);
                let (src, d0) = (*h, done);
                let buf = self
                    .run(id, move |i, c| {
                        let mut buf = vec![0u8; n as usize];
                        let got = ffi::read_at(c, i.fs, src, d0, &mut buf).map_err(map_errno)?;
                        if got as u64 != n {
                            return Err(BError::Internal("short read while assembling".into()));
                        }
                        Ok(buf)
                    })
                    .await?;
                let plain = match &part_key {
                    None => buf,
                    Some(k) => {
                        let first = d0 / k.ct_chunk() as u64;
                        let mut p = Vec::with_capacity(buf.len());
                        for (j, ct) in buf.chunks(k.ct_chunk()).enumerate() {
                            p.extend(k.open_chunk(first + j as u64, ct).map_err(|e| BError::Internal(format!("part decrypt: {e}")))?);
                        }
                        p
                    }
                };
                match sealer.as_mut() {
                    Some(s) => s.push(&plain, &mut pending).map_err(|e| BError::Internal(format!("assemble: {e}")))?,
                    None => pending.extend_from_slice(&plain),
                }
                if pending.len() as u64 >= chunk {
                    let w = std::mem::take(&mut pending);
                    let (o0, len) = (out_off, w.len() as u64);
                    self.run(id, move |i, c| ffi::write_at(c, i.fs, dst, o0, &w).map_err(map_errno)).await?;
                    out_off += len;
                }
                done += n;
            }
        }
        let mut enc_hdr = None;
        if let Some(s) = sealer.as_mut() {
            s.finish().map_err(|e| BError::Internal(format!("assemble: {e}")))?;
            let kek = rec.enc.as_deref().unwrap_or_default();
            enc_hdr = Some(ring.as_ref().unwrap().wrap_with(kek, &s.key).map_err(|e| BError::Internal(e.to_string()))?);
        }
        if !pending.is_empty() {
            let (o0, w) = (out_off, std::mem::take(&mut pending));
            self.run(id, move |i, c| ffi::write_at(c, i.fs, dst, o0, &w).map_err(map_errno)).await?;
        }
        let etag = format!("{}-{}", hex::encode(md5util::compute_digest(&md5s)), srcs.len());
        // 3) metadata BEFORE rename, then atomic install and cleanup
        let (b3, k3, e3, u3) = (bucket.to_owned(), key.to_owned(), etag.clone(), upload_id.to_owned());
        self.run(id, move |i, c| {
            if let Some(hdr) = &enc_hdr {
                ffi::setxattr(c, i.fs, dst, X_ENC, hdr).map_err(map_errno)?;
            }
            i.set_meta(c, dst, &e3, &rec.meta)?;
            i.install(c, asm_dir, &asm_name, &b3, &k3)?;
            for e in ffi::readdir_all(c, i.fs, up).map_err(map_errno)? {
                let _ = ffi::remove(c, i.fs, up, &e.name);
            }
            let b = i.bucket(c, &b3)?;
            if let Some(st) = i.existing_staging(c, b)? {
                let _ = ffi::remove(c, i.fs, st, &u3);
            }
            Ok(())
        })
        .await?;
        Ok(etag)
    }

    async fn abort_upload(&self, id: &Identity, bucket: &str, key: &str, upload_id: &str) -> BResult<()> {
        let (bucket, key, upload_id) = (bucket.to_owned(), key.to_owned(), upload_id.to_owned());
        self.run(id, move |i, c| {
            let up = i.upload_dir(c, &bucket, &key, &upload_id)?;
            for e in ffi::readdir_all(c, i.fs, up).map_err(map_errno)? {
                ffi::remove(c, i.fs, up, &e.name).map_err(map_errno)?;
            }
            let b = i.bucket(c, &bucket)?;
            let st = i.existing_staging(c, b)?.ok_or(BError::NoSuchUpload)?;
            ffi::remove(c, i.fs, st, &upload_id).map_err(map_errno)
        })
        .await
    }
}

mod md5util {
    use md5::{Digest, Md5};
    pub fn compute_digest(data: &[u8]) -> Vec<u8> {
        Md5::digest(data).to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_validation() {
        assert_eq!(key_segments("a/b/c.txt").unwrap(), (vec!["a", "b", "c.txt"], false));
        assert_eq!(key_segments("dir/").unwrap(), (vec!["dir"], true));
        for bad in ["", "/abs", "a//b", "a/../b", "..", "./x", "a/.ofs-s3-multipart/x", ".ofs-s3-multipart", "x\0y"] {
            assert!(key_segments(bad).is_err(), "{bad:?} should be rejected");
        }
        assert!(key_segments(&"x".repeat(256)).is_err());
        assert!(key_segments("ünïcödé/ключ/鍵").is_ok());
    }

    #[test]
    fn upload_id_validation() {
        assert!(valid_upload_id("0123456789abcdef0123456789abcdef"));
        assert!(!valid_upload_id("../../etc/passwd000000000000000000"));
        assert!(!valid_upload_id("0123456789ABCDEF0123456789abcdef"));
        assert!(!valid_upload_id("short"));
    }

    #[test]
    fn dfs_order_with_dir_sort_keys_is_global_byte_order() {
        // tree: a-b (file), a/ (dir: x), a.c (file), b (file), é (file), a0 (file)
        // A naive per-directory name sort would put "a" (dir) before "a-b";
        // sorting dirs as "a/" gives the S3 byte order.
        let mut level: Vec<(String, bool)> = vec![("a-b", false), ("a", true), ("a.c", false), ("b", false), ("é", false), ("a0", false)]
            .into_iter()
            .map(|(n, d)| (sort_key(n, d), d))
            .collect();
        level.sort_by(|x, y| x.0.as_bytes().cmp(y.0.as_bytes()));
        let mut keys = Vec::new();
        for (k, is_dir) in level {
            if is_dir {
                keys.push(format!("{k}x"));
            } else {
                keys.push(k);
            }
        }
        let mut sorted = keys.clone();
        sorted.sort_by(|x, y| x.as_bytes().cmp(y.as_bytes()));
        assert_eq!(keys, sorted);
        assert_eq!(keys, vec!["a-b", "a.c", "a/x", "a0", "b", "é"]);
    }
}
