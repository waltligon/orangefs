//! Mixed encrypted and unencrypted trees through the Mac bridge.
//!
//! OFS_ENC_LIVE=1 and OFS_ENC_CONF pointing at a daemon config that
//! exports the OrangeFS root and names a KEK ring.
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use nfs3_client::nfs3_types::nfs3::*;
use nfs3_client::nfs3_types::xdr_codec::Opaque;
use nfs3_client::tokio::TokioConnector;
use nfs3_client::Nfs3ConnectionBuilder;

static PASS: AtomicUsize = AtomicUsize::new(0);
static FAIL: AtomicUsize = AtomicUsize::new(0);

fn ok(what: &str) {
    PASS.fetch_add(1, Ordering::SeqCst);
    println!("PASS {what}");
}
fn bad(what: &str, detail: &str) {
    FAIL.fetch_add(1, Ordering::SeqCst);
    println!("FAIL {what}: {detail}");
}

struct Server { child: Child, port: u16 }
impl Drop for Server {
    fn drop(&mut self) { let _ = self.child.kill(); let _ = self.child.wait(); }
}

fn start() -> Server {
    let bin = env!("CARGO_BIN_EXE_ofs-mac-nfs");
    let conf = std::env::var("OFS_ENC_CONF").expect("OFS_ENC_CONF");
    let mut child = Command::new(bin).args(["--config", &conf])
        .stdout(Stdio::piped()).stderr(Stdio::inherit()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let port: u16 = line.trim().rsplit(':').next().unwrap().parse().unwrap();
    Server { child, port }
}

fn name(n: &str) -> filename3<'static> { filename3(Opaque::owned(n.as_bytes().to_vec())) }
fn dirop(dir: &nfs_fh3, n: &str) -> diropargs3<'static> { diropargs3 { dir: dir.clone(), name: name(n) } }

trait Opt<T> { fn opt(&self) -> Option<&T>; }
impl<T: nfs3_client::nfs3_types::xdr_codec::Pack + nfs3_client::nfs3_types::xdr_codec::Unpack> Opt<T> for Nfs3Option<T> {
    fn opt(&self) -> Option<&T> { match self { Nfs3Option::Some(v) => Some(v), Nfs3Option::None => None } }
}

type Cli = nfs3_client::Nfs3Client<nfs3_client::tokio::TokioIo<tokio::net::TcpStream>>;

async fn lookup(c: &mut Cli, dir: &nfs_fh3, n: &str) -> nfs_fh3 {
    match c.lookup(&LOOKUP3args { what: dirop(dir, n) }).await.unwrap() {
        LOOKUP3res::Ok(r) => r.object,
        o => panic!("lookup {n}: {o:?}"),
    }
}

async fn mkdir(c: &mut Cli, dir: &nfs_fh3, n: &str) -> nfs_fh3 {
    match c.mkdir(&MKDIR3args { where_: dirop(dir, n), attributes: sattr3::default() }).await.unwrap() {
        MKDIR3res::Ok(r) => r.obj.opt().unwrap().clone(),
        o => panic!("mkdir {n}: {o:?}"),
    }
}

async fn create_write(c: &mut Cli, dir: &nfs_fh3, n: &str, data: &[u8]) -> nfs_fh3 {
    let fh = match c.create(&CREATE3args { where_: dirop(dir, n), how: createhow3::UNCHECKED(sattr3::default()) }).await.unwrap() {
        CREATE3res::Ok(r) => r.obj.opt().unwrap().clone(),
        o => panic!("create {n}: {o:?}"),
    };
    let w = c.write(&WRITE3args {
        file: fh.clone(), offset: 0, count: data.len() as u32,
        stable: stable_how::FILE_SYNC, data: Opaque::borrowed(data),
    }).await.unwrap();
    assert!(matches!(w, WRITE3res::Ok(_)), "write {n}: {w:?}");
    fh
}

async fn read_named(c: &mut Cli, dir: &nfs_fh3, n: &str) -> Vec<u8> {
    let fh = lookup(c, dir, n).await;
    read_all(c, &fh).await
}

async fn read_all(c: &mut Cli, fh: &nfs_fh3) -> Vec<u8> {
    let mut got = Vec::new();
    let mut off = 0u64;
    loop {
        match c.read(&READ3args { file: fh.clone(), offset: off, count: 65536 }).await.unwrap() {
            READ3res::Ok(r) => {
                got.extend_from_slice(&r.data);
                off += r.data.len() as u64;
                if r.eof || r.data.is_empty() { break; }
            }
            o => panic!("read: {o:?}"),
        }
    }
    got
}

async fn size_of(c: &mut Cli, fh: &nfs_fh3) -> u64 {
    match c.getattr(&GETATTR3args { object: fh.clone() }).await.unwrap() {
        GETATTR3res::Ok(a) => a.obj_attributes.size,
        o => panic!("getattr: {o:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mixed_encryption_tree() {
    if std::env::var("OFS_ENC_LIVE").ok().as_deref() != Some("1") { return; }
    let srv = start();
    let mut m = Nfs3ConnectionBuilder::new(TokioConnector, "127.0.0.1", "/fs1")
        .mount_port(srv.port).nfs3_port(srv.port).connect_from_privileged_port(false)
        .mount().await.unwrap();
    let root = m.root_nfs_fh3();
    let c = &mut m.nfs3_client;

    let tree = std::env::var("OFS_ENC_TREE").unwrap_or_else(|_| "mix".into());
    let parent = lookup(c, &root, &tree).await;
    let enc = lookup(c, &parent, "enc-a").await;
    let sib = lookup(c, &parent, "enc-b").await;
    let plain = lookup(c, &parent, "plain").await;

    let marker = b"PLAINTEXT-MARKER-ofs-enc-bridge";
    create_write(c, &parent, "parent.txt", marker).await;
    create_write(c, &enc, "secret.txt", marker).await;
    create_write(c, &sib, "other.txt", marker).await;
    create_write(c, &plain, "note.txt", marker).await;

    let check = |label: &str, got: &[u8]| {
        if got == marker { ok(label); } else { bad(label, &format!("got {} bytes", got.len())); }
    };
    check("unencrypted parent create/write/read", &read_named(c, &parent, "parent.txt").await);
    check("encrypted subtree create/write/read", &read_named(c, &enc, "secret.txt").await);
    check("sibling encrypted folder create/write/read", &read_named(c, &sib, "other.txt").await);
    check("sibling plaintext folder create/write/read", &read_named(c, &plain, "note.txt").await);

    let secret = lookup(c, &enc, "secret.txt").await;
    if size_of(c, &secret).await == marker.len() as u64 {
        ok("encrypted listing size is plaintext size");
    } else {
        bad("encrypted size", "size is not the plaintext length");
    }

    // append and truncate inside the encrypted folder
    let extra = b"-appended";
    let w = c.write(&WRITE3args {
        file: secret.clone(), offset: marker.len() as u64, count: extra.len() as u32,
        stable: stable_how::FILE_SYNC, data: Opaque::borrowed(extra),
    }).await.unwrap();
    assert!(matches!(w, WRITE3res::Ok(_)));
    let mut expect = marker.to_vec();
    expect.extend_from_slice(extra);
    if read_all(c, &secret).await == expect { ok("append in encrypted folder"); }
    else { bad("append", "content mismatch"); }
    let sa = sattr3 { size: Nfs3Option::Some(5), ..Default::default() };
    let s = c.setattr(&SETATTR3args { object: secret.clone(), new_attributes: sa, guard: sattrguard3::default() }).await.unwrap();
    assert!(matches!(s, SETATTR3res::Ok(_)));
    if read_all(c, &secret).await == b"PLAIN" && size_of(c, &secret).await == 5 {
        ok("truncate in encrypted folder");
    } else {
        bad("truncate", "content or size mismatch");
    }
    // restore a known payload for the cross-check
    let w = c.write(&WRITE3args {
        file: secret.clone(), offset: 0, count: marker.len() as u32,
        stable: stable_how::FILE_SYNC, data: Opaque::borrowed(marker),
    }).await.unwrap();
    assert!(matches!(w, WRITE3res::Ok(_)));
    let sa = sattr3 { size: Nfs3Option::Some(marker.len() as u64), ..Default::default() };
    let _ = c.setattr(&SETATTR3args { object: secret, new_attributes: sa, guard: sattrguard3::default() }).await;

    // Finder metadata inside the encrypted folder
    create_write(c, &enc, ".DS_Store", b"Bud1finder").await;
    create_write(c, &enc, "._secret.txt", b"appledouble").await;
    let ds = read_named(c, &enc, ".DS_Store").await;
    let ad = read_named(c, &enc, "._secret.txt").await;
    if ds == b"Bud1finder" && ad == b"appledouble"
    {
        ok("Finder metadata files inside encrypted folder");
    } else {
        bad("finder metadata", "read mismatch");
    }

    // inherited subdirectory
    let nested = mkdir(c, &enc, "run-42").await;
    create_write(c, &nested, "child.txt", marker).await;
    check("policy inheritance for a new subdirectory", &read_named(c, &nested, "child.txt").await);

    // Cross-policy rename is refused with EXDEV. Clients that need the
    // object on the other side copy, then delete; the copy follows the
    // destination directory policy.
    match c.rename(&RENAME3args { from: dirop(&plain, "note.txt"), to: dirop(&enc, "moved-in.txt") }).await.unwrap() {
        RENAME3res::Err((nfsstat3::NFS3ERR_XDEV, _)) => ok("plaintext to encrypted rename returns EXDEV"),
        other => bad("plaintext to encrypted rename", &format!("{other:?}")),
    }
    match c.lookup(&LOOKUP3args { what: dirop(&plain, "note.txt") }).await.unwrap() {
        LOOKUP3res::Ok(_) => ok("refused rename left the plaintext source"),
        other => bad("plaintext source after EXDEV", &format!("{other:?}")),
    }
    let data = read_named(c, &plain, "note.txt").await;
    create_write(c, &enc, "moved-in.txt", &data).await;
    let _ = c.remove(&REMOVE3args { object: dirop(&plain, "note.txt") }).await;
    check("copy into encrypted folder follows destination policy", &read_named(c, &enc, "moved-in.txt").await);

    match c.rename(&RENAME3args { from: dirop(&enc, "moved-in.txt"), to: dirop(&plain, "moved-out.txt") }).await.unwrap() {
        RENAME3res::Err((nfsstat3::NFS3ERR_XDEV, _)) => ok("encrypted to plaintext rename returns EXDEV"),
        other => bad("encrypted to plaintext rename", &format!("{other:?}")),
    }
    let data = read_named(c, &enc, "moved-in.txt").await;
    create_write(c, &plain, "moved-out.txt", &data).await;
    let _ = c.remove(&REMOVE3args { object: dirop(&enc, "moved-in.txt") }).await;
    check("copy out to plaintext folder follows destination policy", &read_named(c, &plain, "moved-out.txt").await);

    match c.rename(&RENAME3args { from: dirop(&enc, "secret.txt"), to: dirop(&sib, "from-a.txt") }).await.unwrap() {
        RENAME3res::Err((nfsstat3::NFS3ERR_XDEV, _)) => ok("rename between different KEK ids returns EXDEV"),
        other => bad("different KEK rename", &format!("{other:?}")),
    }
    match c.rename(&RENAME3args { from: dirop(&enc, "run-42"), to: dirop(&plain, "run-42") }).await.unwrap() {
        RENAME3res::Err((nfsstat3::NFS3ERR_XDEV, _)) => ok("directory rename across policies returns EXDEV"),
        other => bad("directory cross-policy rename", &format!("{other:?}")),
    }
    // Same policy: rename inside the encrypted folder stays a rename.
    let rn = c.rename(&RENAME3args { from: dirop(&enc, "secret.txt"), to: dirop(&enc, "secret-renamed.txt") }).await.unwrap();
    if matches!(rn, RENAME3res::Ok(_)) {
        ok("same-policy rename succeeds");
        let rn = c.rename(&RENAME3args { from: dirop(&enc, "secret-renamed.txt"), to: dirop(&enc, "secret.txt") }).await.unwrap();
        assert!(matches!(rn, RENAME3res::Ok(_)), "rename back: {rn:?}");
    } else {
        bad("same-policy rename", &format!("{rn:?}"));
    }

    // copy the mixed tree through the bridge (cp -R / rsync data path)
    let copy_name = format!("{tree}-copy");
    let copy = lookup(c, &root, &copy_name).await;
    for (src_dir, dst_name, file) in [
        (&parent, "parent", "parent.txt"),
        (&enc, "enc-a", "secret.txt"),
        (&sib, "enc-b", "other.txt"),
        (&plain, "plain", "moved-out.txt"),
    ] {
        let d = lookup(c, &copy, dst_name).await;
        let data = read_named(c, src_dir, file).await;
        create_write(c, &d, file, &data).await;
        if read_named(c, &d, file).await == data {
            ok(&format!("copy of {dst_name}/{file}"));
        } else {
            bad(&format!("copy {dst_name}"), "mismatch");
        }
    }

    println!("SUMMARY pass={} fail={}", PASS.load(Ordering::SeqCst), FAIL.load(Ordering::SeqCst));
    m.unmount().await.ok();
    assert_eq!(FAIL.load(Ordering::SeqCst), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn linux_put_and_cleared_policy() {
    if std::env::var("OFS_ENC_FOLLOWUP").ok().as_deref() != Some("1") { return; }
    let srv = start();
    let mut m = Nfs3ConnectionBuilder::new(TokioConnector, "127.0.0.1", "/fs1")
        .mount_port(srv.port).nfs3_port(srv.port).connect_from_privileged_port(false)
        .mount().await.unwrap();
    let root = m.root_nfs_fh3();
    let c = &mut m.nfs3_client;
    let tree = std::env::var("OFS_ENC_TREE").unwrap_or_else(|_| "mix".into());
    let parent = lookup(c, &root, &tree).await;
    let enc = lookup(c, &parent, "enc-a").await;
    let marker = b"PLAINTEXT-MARKER-ofs-enc-bridge";
    let got = read_named(c, &enc, "from-linux.txt").await;
    if got == marker { ok("bridge reads file written by Linux pvfs2-enc"); }
    else { bad("bridge read of pvfs2-enc put", &format!("{} bytes", got.len())); }
    let open = lookup(c, &enc, "open").await;
    create_write(c, &open, "clear.txt", marker).await;
    if read_named(c, &open, "clear.txt").await == marker {
        ok("nested folder with policy cleared stores and returns plaintext");
    } else {
        bad("nested unencrypted folder", "read mismatch");
    }
    println!("SUMMARY pass={} fail={}", PASS.load(Ordering::SeqCst), FAIL.load(Ordering::SeqCst));
    m.unmount().await.ok();
    assert_eq!(FAIL.load(Ordering::SeqCst), 0);
}
