//! Raw bindings to csrc/ofs_ffi.c plus small safe wrappers.
//!
//! Everything in this module BLOCKS.  It must only be called from the
//! bounded blocking pool in pool.rs, never from an async task directly.
use std::ffi::{c_char, c_int, c_void, CStr, CString};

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
    fn ofs_cred_new(uid: u32, gid: u32, ttl: u32, keypath: *const c_char, issuer_host: *const c_char, err: *mut c_char, errlen: usize) -> *mut c_void;
    fn ofs_cred_free(p: *mut c_void);
    fn ofs_cred_timeout(p: *const c_void) -> u64;
    fn ofs_lookup_root(cred: *const c_void, fs: i32, out: *mut u64) -> c_int;
    fn ofs_stat(cred: *const c_void, fs: i32, h: u64, want_size: c_int, out: *mut OfsStat) -> c_int;
    fn ofs_lookup1(cred: *const c_void, fs: i32, parent: u64, name: *const c_char, out_h: *mut u64, out_st: *mut OfsStat) -> c_int;
    fn ofs_create(cred: *const c_void, fs: i32, parent: u64, name: *const c_char, uid: u32, gid: u32, mode: u32, strip_size: u64, out: *mut u64) -> c_int;
    fn ofs_mkdir(cred: *const c_void, fs: i32, parent: u64, name: *const c_char, uid: u32, gid: u32, mode: u32, out: *mut u64) -> c_int;
    fn ofs_remove(cred: *const c_void, fs: i32, parent: u64, name: *const c_char) -> c_int;
    fn ofs_rename(cred: *const c_void, fs: i32, oldp: u64, oldname: *const c_char, newp: u64, newname: *const c_char) -> c_int;
    fn ofs_io(cred: *const c_void, fs: i32, h: u64, is_write: c_int, offset: u64, buf: *mut c_void, len: u64, done: *mut u64) -> c_int;
    fn ofs_readdir(cred: *const c_void, fs: i32, dir: u64, token: *mut u64, max: i32, out: *mut *mut OfsDirent, count: *mut u32) -> c_int;
    fn ofs_free(p: *mut c_void);
    fn ofs_setxattr(cred: *const c_void, fs: i32, h: u64, key: *const c_char, val: *const c_void, vlen: u32) -> c_int;
    fn ofs_getxattr(cred: *const c_void, fs: i32, h: u64, key: *const c_char, buf: *mut c_void, buflen: u32, outlen: *mut u32) -> c_int;
}

/// errno-style error from libpvfs2 (positive errno value).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Errno(pub i32);

impl std::fmt::Display for Errno {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", std::io::Error::from_raw_os_error(self.0))
    }
}
impl std::error::Error for Errno {}

pub type R<T> = Result<T, Errno>;

fn chk(rc: c_int) -> R<()> {
    if rc < 0 { Err(Errno(-rc)) } else { Ok(()) }
}

fn cstr(s: &str) -> R<CString> {
    CString::new(s).map_err(|_| Errno(libc::EINVAL))
}

/// A signed OrangeFS credential for one (uid, gid).  Freed on drop.
pub struct Cred {
    ptr: *mut c_void,
    pub uid: u32,
    pub gid: u32,
}
// The credential is immutable after creation; libpvfs2 only reads it.
unsafe impl Send for Cred {}
unsafe impl Sync for Cred {}

impl Drop for Cred {
    fn drop(&mut self) {
        unsafe { ofs_cred_free(self.ptr) }
    }
}

impl Cred {
    pub fn new(uid: u32, gid: u32, ttl: u32, keypath: Option<&str>, issuer_host: Option<&str>) -> Result<Cred, String> {
        let kp = keypath.map(|k| CString::new(k).unwrap());
        let ih = issuer_host.map(|k| CString::new(k).unwrap());
        let mut err = [0 as c_char; 256];
        let p = unsafe {
            ofs_cred_new(
                uid,
                gid,
                ttl,
                kp.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                ih.as_ref().map_or(std::ptr::null(), |c| c.as_ptr()),
                err.as_mut_ptr(),
                err.len(),
            )
        };
        if p.is_null() {
            let msg = unsafe { CStr::from_ptr(err.as_ptr()) }.to_string_lossy().into_owned();
            return Err(msg);
        }
        Ok(Cred { ptr: p, uid, gid })
    }
    /// Absolute expiry (seconds since the epoch).
    pub fn timeout(&self) -> u64 {
        unsafe { ofs_cred_timeout(self.ptr) }
    }
    fn p(&self) -> *const c_void {
        self.ptr
    }
}

pub fn init() -> R<i32> {
    let mut fs = 0i32;
    chk(unsafe { ofs_init(&mut fs) })?;
    Ok(fs)
}

pub fn finalize() {
    unsafe { ofs_finalize() }
}

pub fn lookup_root(c: &Cred, fs: i32) -> R<u64> {
    let mut h = 0u64;
    chk(unsafe { ofs_lookup_root(c.p(), fs, &mut h) })?;
    Ok(h)
}

pub fn stat(c: &Cred, fs: i32, h: u64, want_size: bool) -> R<OfsStat> {
    let mut st = OfsStat::default();
    chk(unsafe { ofs_stat(c.p(), fs, h, want_size as c_int, &mut st) })?;
    Ok(st)
}

/// One path segment, never following a symlink.
pub fn lookup1(c: &Cred, fs: i32, parent: u64, name: &str) -> R<(u64, OfsStat)> {
    let n = cstr(name)?;
    let mut h = 0u64;
    let mut st = OfsStat::default();
    chk(unsafe { ofs_lookup1(c.p(), fs, parent, n.as_ptr(), &mut h, &mut st) })?;
    Ok((h, st))
}

pub fn create(c: &Cred, fs: i32, parent: u64, name: &str, mode: u32) -> R<u64> {
    create_striped(c, fs, parent, name, mode, None)
}

/// Creates a file with an explicit simple_stripe strip size (None = the
/// parent directory's distribution).
pub fn create_striped(c: &Cred, fs: i32, parent: u64, name: &str, mode: u32, strip_size: Option<u64>) -> R<u64> {
    let n = cstr(name)?;
    let mut h = 0u64;
    chk(unsafe { ofs_create(c.p(), fs, parent, n.as_ptr(), c.uid, c.gid, mode, strip_size.unwrap_or(0), &mut h) })?;
    Ok(h)
}

pub fn mkdir(c: &Cred, fs: i32, parent: u64, name: &str, mode: u32) -> R<u64> {
    let n = cstr(name)?;
    let mut h = 0u64;
    chk(unsafe { ofs_mkdir(c.p(), fs, parent, n.as_ptr(), c.uid, c.gid, mode, &mut h) })?;
    Ok(h)
}

pub fn remove(c: &Cred, fs: i32, parent: u64, name: &str) -> R<()> {
    let n = cstr(name)?;
    chk(unsafe { ofs_remove(c.p(), fs, parent, n.as_ptr()) })
}

pub fn rename(c: &Cred, fs: i32, oldp: u64, oldname: &str, newp: u64, newname: &str) -> R<()> {
    let o = cstr(oldname)?;
    let n = cstr(newname)?;
    chk(unsafe { ofs_rename(c.p(), fs, oldp, o.as_ptr(), newp, n.as_ptr()) })
}

pub fn write_at(c: &Cred, fs: i32, h: u64, off: u64, buf: &[u8]) -> R<()> {
    let mut done_total = 0usize;
    while done_total < buf.len() {
        let mut done = 0u64;
        let rest = &buf[done_total..];
        chk(unsafe { ofs_io(c.p(), fs, h, 1, off + done_total as u64, rest.as_ptr() as *mut c_void, rest.len() as u64, &mut done) })?;
        if done == 0 {
            return Err(Errno(libc::EIO));
        }
        done_total += done as usize;
    }
    Ok(())
}

/// Reads into buf; returns bytes read (short only at end of file).
pub fn read_at(c: &Cred, fs: i32, h: u64, off: u64, buf: &mut [u8]) -> R<usize> {
    let mut got = 0usize;
    while got < buf.len() {
        let mut done = 0u64;
        let rest = &mut buf[got..];
        chk(unsafe { ofs_io(c.p(), fs, h, 0, off + got as u64, rest.as_mut_ptr() as *mut c_void, rest.len() as u64, &mut done) })?;
        if done == 0 {
            break;
        }
        got += done as usize;
    }
    Ok(got)
}

#[derive(Debug, Clone)]
pub struct Dirent {
    pub name: String,
    pub handle: u64,
    pub kind: i32,
    pub size: u64,
    pub mtime: u64,
}

/// Reads a whole directory (in batches of 512 entries).
pub fn readdir_all(c: &Cred, fs: i32, dir: u64) -> R<Vec<Dirent>> {
    let mut out = Vec::new();
    let mut token = 0u64;
    loop {
        let mut p: *mut OfsDirent = std::ptr::null_mut();
        let mut n = 0u32;
        chk(unsafe { ofs_readdir(c.p(), fs, dir, &mut token, 512, &mut p, &mut n) })?;
        if !p.is_null() {
            let s = unsafe { std::slice::from_raw_parts(p, n as usize) };
            for d in s {
                if d.err != 0 {
                    continue; // vanished while listing
                }
                let name = unsafe { CStr::from_ptr(d.name.as_ptr()) }.to_string_lossy().into_owned();
                out.push(Dirent { name, handle: d.handle, kind: d.kind, size: d.size, mtime: d.mtime });
            }
            unsafe { ofs_free(p as *mut c_void) };
        }
        if token == u64::MAX || n == 0 {
            break;
        }
    }
    Ok(out)
}

pub fn setxattr(c: &Cred, fs: i32, h: u64, key: &str, val: &[u8]) -> R<()> {
    let k = cstr(key)?;
    chk(unsafe { ofs_setxattr(c.p(), fs, h, k.as_ptr(), val.as_ptr() as *const c_void, val.len() as u32) })
}

pub fn getxattr(c: &Cred, fs: i32, h: u64, key: &str) -> R<Option<Vec<u8>>> {
    let k = cstr(key)?;
    let mut buf = vec![0u8; 8192];
    let mut n = 0u32;
    let rc = unsafe { ofs_getxattr(c.p(), fs, h, k.as_ptr(), buf.as_mut_ptr() as *mut c_void, buf.len() as u32, &mut n) };
    if rc < 0 {
        let e = -rc;
        if e == libc::ENODATA || e == libc::ENOENT || e == libc::ENOATTR_COMPAT {
            return Ok(None);
        }
        return Err(Errno(e));
    }
    buf.truncate(n as usize);
    Ok(Some(buf))
}

// libc has no ENOATTR on Linux (it is ENODATA); keep a named alias.
#[allow(non_snake_case)]
mod libc {
    pub use ::libc::*;
    pub const ENOATTR_COMPAT: i32 = ::libc::ENODATA;
}
