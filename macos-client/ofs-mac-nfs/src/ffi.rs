//! Raw bindings to csrc/ofs_nfs_ffi.c plus small safe wrappers.
//!
//! Everything in this module BLOCKS. It must only be called from the
//! bounded blocking pool in pool.rs, never from an async task directly.
#![allow(dead_code)]
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::Mutex;

/// libpvfs2 on Darwin aborts the server when sysint calls overlap, and
/// concurrent client jobs have crashed in the completion queue. Serialize
/// every libpvfs2 entry from the bridge.
static LIBPVFS_LOCK: Mutex<()> = Mutex::new(());

fn with_lib<T>(f: impl FnOnce() -> T) -> T {
    let _guard = LIBPVFS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    f()
}

/// Returned by the C shim when another bridge holds the file's lock, or a
/// read raced a publish. The call changed nothing and can be repeated.
const LOCK_BUSY: c_int = -10001;
/// How long one NFS request waits before the client is told to retry
/// later (NFS3ERR_JUKEBOX).
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// Runs a shim call that may report LOCK_BUSY. The library lock is released
/// while sleeping between attempts, so other requests keep running.
fn with_lib_retry(mut f: impl FnMut() -> c_int) -> c_int {
    let start = std::time::Instant::now();
    loop {
        let rc = with_lib(&mut f);
        if rc != LOCK_BUSY {
            return rc;
        }
        if start.elapsed() >= LOCK_WAIT {
            return -libc::EBUSY;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
}

pub const T_FILE: i32 = 1;
pub const T_DIR: i32 = 2;
pub const T_SYMLINK: i32 = 3;

#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct OfsStat {
    pub kind: i32,
    pub uid: u32,
    pub gid: u32,
    pub perms: u32,
    pub size: u64,
    pub mtime: u64,
    pub ctime: u64,
    pub atime: u64,
}

#[repr(C)]
pub struct OfsDirent {
    pub name: [c_char; 257],
    pub kind: i32,
    pub err: i32,
    pub handle: u64,
    pub size: u64,
    pub mtime: u64,
}

extern "C" {
    fn ofs_init(fs_id_out: *mut i32) -> c_int;
    fn ofs_finalize();
    fn ofs_cred_new(uid: u32, gid: u32, ttl: u32, keypath: *const c_char, certpath: *const c_char, issuer_host: *const c_char, sigalg: *const c_char, err: *mut c_char, errlen: usize) -> *mut c_void;
    fn ofs_cred_free(p: *mut c_void);
    fn ofs_cred_timeout(p: *const c_void) -> u64;
    fn ofs_cred_ids(p: *const c_void, uid: *mut u32, gid: *mut u32);
    fn ofs_lookup_root(cred: *const c_void, fs: i32, out: *mut u64) -> c_int;
    fn ofs_stat(cred: *const c_void, fs: i32, h: u64, want_size: c_int, out: *mut OfsStat) -> c_int;
    fn ofs_lookup1(cred: *const c_void, fs: i32, parent: u64, name: *const c_char, out_h: *mut u64, out_st: *mut OfsStat) -> c_int;
    fn ofs_create(cred: *const c_void, fs: i32, parent: u64, name: *const c_char, uid: u32, gid: u32, mode: u32, out: *mut u64) -> c_int;
    fn ofs_mkdir(cred: *const c_void, fs: i32, parent: u64, name: *const c_char, uid: u32, gid: u32, mode: u32, out: *mut u64) -> c_int;
    fn ofs_remove(cred: *const c_void, fs: i32, parent: u64, name: *const c_char) -> c_int;
    fn ofs_rename(cred: *const c_void, fs: i32, oldp: u64, oldname: *const c_char, newp: u64, newname: *const c_char) -> c_int;
    fn ofs_io(cred: *const c_void, fs: i32, h: u64, parent: u64, is_write: c_int, offset: u64, buf: *mut c_void, len: u64, done: *mut u64) -> c_int;
    fn ofs_readdir(cred: *const c_void, fs: i32, dir: u64, token: *mut u64, max: i32, out: *mut *mut OfsDirent, count: *mut u32) -> c_int;
    fn ofs_free(p: *mut c_void);
    fn ofs_setattr(cred: *const c_void, fs: i32, h: u64, mask: u32, mode: u32, uid: u32, gid: u32, atime: u64, mtime: u64) -> c_int;
    fn ofs_truncate(cred: *const c_void, fs: i32, h: u64, parent: u64, size: u64) -> c_int;
    fn ofs_commit(cred: *const c_void, fs: i32, h: u64) -> c_int;
    fn ofs_write_generation() -> u64;
    fn ofs_symlink(cred: *const c_void, fs: i32, parent: u64, name: *const c_char, target: *const c_char, uid: u32, gid: u32, out: *mut u64) -> c_int;
    fn ofs_readlink(cred: *const c_void, fs: i32, h: u64, buf: *mut c_char, buflen: usize) -> c_int;
    fn ofs_statfs(cred: *const c_void, fs: i32, total: *mut u64, avail: *mut u64) -> c_int;
    fn ofs_resolve(local_path: *const c_char, fs_out: *mut i32) -> c_int;
    fn ofs_attr_perm_mask() -> u32;
    fn ofs_attr_uid_mask() -> u32;
    fn ofs_attr_gid_mask() -> u32;
    fn ofs_attr_atime_mask() -> u32;
    fn ofs_attr_mtime_mask() -> u32;
    fn ofs_enc_configure(kek_ring: *const c_char, kek_file: *const c_char);
}

/// errno-style error from libpvfs2 (positive errno value).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Errno(pub i32);

pub type R<T> = Result<T, Errno>;

fn chk(rc: c_int) -> R<()> {
    if rc < 0 { Err(Errno(-rc)) } else { Ok(()) }
}

fn cstr(s: &str) -> R<CString> {
    CString::new(s).map_err(|_| Errno(libc::EINVAL))
}

/// A signed OrangeFS credential for one (uid, gid). Freed on drop.
pub struct Cred {
    ptr: *mut c_void,
}
unsafe impl Send for Cred {}
unsafe impl Sync for Cred {}

impl Drop for Cred {
    fn drop(&mut self) {
        with_lib(|| unsafe { ofs_cred_free(self.ptr) })
    }
}

impl Cred {
    /// Signs a credential in-process with the client key (no fork/exec of
    /// pvfs2-gencred). uid 0 / gid 0 are refused by the shim.
    pub fn new(
        uid: u32,
        gid: u32,
        ttl: u32,
        keypath: Option<&str>,
        certpath: Option<&str>,
        issuer_host: Option<&str>,
        sigalg: Option<&str>,
    ) -> Result<Cred, String> {
        let kp = keypath.map(|k| CString::new(k).unwrap());
        let cp = certpath.map(|k| CString::new(k).unwrap());
        let ih = issuer_host.map(|k| CString::new(k).unwrap());
        let sa = sigalg.map(|k| CString::new(k).unwrap());
        let mut err = [0 as c_char; 256];
        let p = with_lib(|| unsafe {
            ofs_cred_new(
                uid,
                gid,
                ttl,
                kp.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                cp.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                ih.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                sa.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                err.as_mut_ptr(),
                err.len(),
            )
        });
        if p.is_null() {
            let msg = unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy().into_owned();
            return Err(msg);
        }
        Ok(Cred { ptr: p })
    }
    pub fn timeout(&self) -> u64 {
        unsafe { ofs_cred_timeout(self.ptr) }
    }
    pub fn ids(&self) -> (u32, u32) {
        let mut uid = 0u32;
        let mut gid = 0u32;
        unsafe { ofs_cred_ids(self.ptr, &mut uid, &mut gid) }
        (uid, gid)
    }
    fn p(&self) -> *const c_void {
        self.ptr
    }
}

pub fn init() -> R<i32> {
    let mut fs = 0i32;
    chk(with_lib(|| unsafe { ofs_init(&mut fs) }))?;
    Ok(fs)
}

pub fn finalize() {
    with_lib(|| unsafe { ofs_finalize() })
}

pub fn enc_configure(kek_ring: Option<&str>, kek_file: Option<&str>) {
    let r = kek_ring.map(|s| CString::new(s).unwrap());
    let f = kek_file.map(|s| CString::new(s).unwrap());
    with_lib(|| unsafe {
        ofs_enc_configure(
            r.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
            f.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
        )
    })
}

pub fn resolve(local_path: &str) -> R<i32> {
    let p = cstr(local_path)?;
    let mut fs = 0i32;
    chk(with_lib(|| unsafe { ofs_resolve(p.as_ptr(), &mut fs) }))?;
    Ok(fs)
}

pub fn lookup_root(c: &Cred, fs: i32) -> R<u64> {
    let mut h = 0u64;
    chk(with_lib(|| unsafe { ofs_lookup_root(c.p(), fs, &mut h) }))?;
    Ok(h)
}

pub fn stat(c: &Cred, fs: i32, h: u64) -> R<OfsStat> {
    let mut st = OfsStat::default();
    chk(with_lib_retry(|| unsafe { ofs_stat(c.p(), fs, h, 1, &mut st) }))?;
    Ok(st)
}

/// Changes whenever buffered UNSTABLE writes were discarded.
pub fn write_generation() -> u64 {
    // A plain counter read; it does not touch libpvfs2.
    unsafe { ofs_write_generation() }
}

pub fn lookup1(c: &Cred, fs: i32, parent: u64, name: &str) -> R<(u64, OfsStat)> {
    let n = cstr(name)?;
    let mut h = 0u64;
    let mut st = OfsStat::default();
    chk(with_lib(|| unsafe { ofs_lookup1(c.p(), fs, parent, n.as_ptr(), &mut h, &mut st) }))?;
    Ok((h, st))
}

pub fn create(c: &Cred, fs: i32, parent: u64, name: &str, uid: u32, gid: u32, mode: u32) -> R<u64> {
    let n = cstr(name)?;
    let mut h = 0u64;
    chk(with_lib(|| unsafe { ofs_create(c.p(), fs, parent, n.as_ptr(), uid, gid, mode, &mut h) }))?;
    Ok(h)
}

pub fn mkdir(c: &Cred, fs: i32, parent: u64, name: &str, uid: u32, gid: u32, mode: u32) -> R<u64> {
    let n = cstr(name)?;
    let mut h = 0u64;
    chk(with_lib(|| unsafe { ofs_mkdir(c.p(), fs, parent, n.as_ptr(), uid, gid, mode, &mut h) }))?;
    Ok(h)
}

pub fn symlink(c: &Cred, fs: i32, parent: u64, name: &str, target: &str, uid: u32, gid: u32) -> R<u64> {
    let n = cstr(name)?;
    let t = cstr(target)?;
    let mut h = 0u64;
    chk(with_lib(|| unsafe { ofs_symlink(c.p(), fs, parent, n.as_ptr(), t.as_ptr(), uid, gid, &mut h) }))?;
    Ok(h)
}

pub fn readlink(c: &Cred, fs: i32, h: u64) -> R<String> {
    let mut buf = vec![0 as c_char; 4096];
    chk(with_lib(|| unsafe { ofs_readlink(c.p(), fs, h, buf.as_mut_ptr(), buf.len()) }))?;
    Ok(unsafe { CStr::from_ptr(buf.as_ptr()) }.to_string_lossy().into_owned())
}

pub fn remove(c: &Cred, fs: i32, parent: u64, name: &str) -> R<()> {
    let n = cstr(name)?;
    chk(with_lib(|| unsafe { ofs_remove(c.p(), fs, parent, n.as_ptr()) }))
}

pub fn rename(c: &Cred, fs: i32, oldp: u64, oldname: &str, newp: u64, newname: &str) -> R<()> {
    let a = cstr(oldname)?;
    let b = cstr(newname)?;
    chk(with_lib(|| unsafe { ofs_rename(c.p(), fs, oldp, a.as_ptr(), newp, b.as_ptr()) }))
}

#[allow(clippy::too_many_arguments)]
pub fn setattr(c: &Cred, fs: i32, h: u64, mask: u32, mode: u32, uid: u32, gid: u32, atime: u64, mtime: u64) -> R<()> {
    chk(with_lib(|| unsafe { ofs_setattr(c.p(), fs, h, mask, mode, uid, gid, atime, mtime) }))
}

pub fn truncate(c: &Cred, fs: i32, h: u64, parent: u64, size: u64) -> R<()> {
    chk(with_lib_retry(|| unsafe { ofs_truncate(c.p(), fs, h, parent, size) }))
}

pub fn commit(c: &Cred, fs: i32, h: u64) -> R<()> {
    chk(with_lib_retry(|| unsafe { ofs_commit(c.p(), fs, h) }))
}

pub fn statfs(c: &Cred, fs: i32) -> R<(u64, u64)> {
    let mut t = 0u64;
    let mut a = 0u64;
    chk(with_lib(|| unsafe { ofs_statfs(c.p(), fs, &mut t, &mut a) }))?;
    Ok((t, a))
}

pub struct Masks {
    pub perm: u32,
    pub uid: u32,
    pub gid: u32,
    pub atime: u32,
    pub mtime: u32,
}

pub fn masks() -> Masks {
    unsafe {
        Masks {
            perm: ofs_attr_perm_mask(),
            uid: ofs_attr_uid_mask(),
            gid: ofs_attr_gid_mask(),
            atime: ofs_attr_atime_mask(),
            mtime: ofs_attr_mtime_mask(),
        }
    }
}

/// One chunk of I/O. Returns bytes transferred.
pub fn io(c: &Cred, fs: i32, h: u64, parent: u64, is_write: bool, offset: u64, buf: &mut [u8]) -> R<u64> {
    let mut done = 0u64;
    let ptr = buf.as_mut_ptr() as *mut c_void;
    let len = buf.len() as u64;
    chk(with_lib_retry(|| unsafe { ofs_io(c.p(), fs, h, parent, is_write as c_int, offset, ptr, len, &mut done) }))?;
    Ok(done)
}

pub struct DirEnt {
    pub name: String,
    pub kind: i32,
    pub handle: u64,
}

/// Reads the whole directory.
pub fn readdir_all(c: &Cred, fs: i32, dir: u64) -> R<Vec<DirEnt>> {
    let mut out = Vec::new();
    let mut token = 0u64;
    loop {
        let mut arr: *mut OfsDirent = std::ptr::null_mut();
        let mut count = 0u32;
        chk(with_lib(|| unsafe { ofs_readdir(c.p(), fs, dir, &mut token, 256, &mut arr, &mut count) }))?;
        if !arr.is_null() {
            for i in 0..count as usize {
                let d = unsafe { &*arr.add(i) };
                let name = unsafe { CStr::from_ptr(d.name.as_ptr()) }.to_string_lossy().into_owned();
                if name.is_empty() {
                    continue;
                }
                out.push(DirEnt { name, kind: d.kind, handle: d.handle });
            }
            unsafe { ofs_free(arr as *mut c_void) };
        }
        if token == u64::MAX || count == 0 {
            break;
        }
    }
    Ok(out)
}
