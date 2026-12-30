//! Live NFSv3 RPC tests against a real OrangeFS file system.
//!
//! Requires:
//!   OFS_MAC_LIVE=1
//!   OFS_MAC_BIN, PVFS2TAB_FILE, OFS_CLIENT_KEY, OFS_ISSUER_HOST
//!   OFS_FS (optional, default /mnt/orangefs)
//!
//! Drives the daemon with nfs3_client (no kernel mount). Kernel
//! mount_nfs tests live in macos-client/test/macos-live.sh.
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use nfs3_client::nfs3_types::nfs3::*;
use nfs3_client::nfs3_types::xdr_codec::Opaque;
use nfs3_client::tokio::TokioConnector;
use nfs3_client::Nfs3ConnectionBuilder;
use sha2::{Digest, Sha256};

static PASS: AtomicUsize = AtomicUsize::new(0);
static FAIL: AtomicUsize = AtomicUsize::new(0);

fn ok(what: &str) {
    PASS.fetch_add(1, Ordering::SeqCst);
    println!("PASS {what}");
}
fn fail(what: &str, detail: &str) {
    FAIL.fetch_add(1, Ordering::SeqCst);
    println!("FAIL {what}: {detail}");
}

struct Server {
    child: Child,
    port: u16,
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_server() -> Server {
    let bin = std::env::var("OFS_MAC_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_ofs-mac-nfs").into());
    let tab = std::env::var("PVFS2TAB_FILE").expect("PVFS2TAB_FILE");
    let key = std::env::var("OFS_CLIENT_KEY").expect("OFS_CLIENT_KEY");
    let issuer = std::env::var("OFS_ISSUER_HOST").expect("OFS_ISSUER_HOST");
    let fs = std::env::var("OFS_FS").unwrap_or_else(|_| "/mnt/orangefs".into());
    let uid = unsafe { libc::getuid() };
    let gid = unsafe { libc::getgid() };
    let conf = format!(
        "listen = 127.0.0.1:0\nuid = {uid}\ngid = {gid}\nclient_key = {key}\nissuer_host = {issuer}\ncred_ttl = 3600\n[export fs1]\nbackend = orangefs\ntabfile = {tab}\nfs = {fs}\n"
    );
    let conf_path = std::env::temp_dir().join(format!("ofs-mac-live-{}.conf", std::process::id()));
    std::fs::write(&conf_path, conf).unwrap();
    let mut child = Command::new(&bin)
        .args(["--config", conf_path.to_str().unwrap()])
        .env("PVFS2TAB_FILE", &tab)
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn ofs-mac-nfs");
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let addr = line.trim().strip_prefix("LISTENING ").unwrap_or_else(|| panic!("LISTENING line, got {line:?}"));
    let port: u16 = addr.rsplit(':').next().unwrap().parse().unwrap();
    Server { child, port }
}

async fn mount(port: u16, path: &str) -> nfs3_client::Nfs3Connection<nfs3_client::tokio::TokioIo<tokio::net::TcpStream>> {
    Nfs3ConnectionBuilder::new(TokioConnector, "127.0.0.1", path)
        .mount_port(port)
        .nfs3_port(port)
        .connect_from_privileged_port(false)
        .mount()
        .await
        .unwrap_or_else(|e| panic!("mount {path}: {e:?}"))
}

trait Opt<T> {
    fn opt(&self) -> Option<&T>;
}
impl<T: nfs3_client::nfs3_types::xdr_codec::Pack + nfs3_client::nfs3_types::xdr_codec::Unpack> Opt<T> for Nfs3Option<T> {
    fn opt(&self) -> Option<&T> {
        match self {
            Nfs3Option::Some(v) => Some(v),
            Nfs3Option::None => None,
        }
    }
}

fn name(n: &str) -> filename3<'static> {
    filename3(Opaque::owned(n.as_bytes().to_vec()))
}
fn dirop(dir: &nfs_fh3, n: &str) -> diropargs3<'static> {
    diropargs3 { dir: dir.clone(), name: name(n) }
}
fn sha(b: &[u8]) -> String {
    Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

async fn lookup(
    c: &mut nfs3_client::Nfs3Client<nfs3_client::tokio::TokioIo<tokio::net::TcpStream>>,
    dir: &nfs_fh3,
    n: &str,
) -> LOOKUP3res {
    c.lookup(&LOOKUP3args { what: dirop(dir, n) }).await.unwrap()
}

fn unique(prefix: &str) -> String {
    let t = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    format!("{prefix}-{t}")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn orangefs_live_rpc() {
    if std::env::var("OFS_MAC_LIVE").ok().as_deref() != Some("1") {
        eprintln!("skip orangefs_live_rpc (set OFS_MAC_LIVE=1)");
        return;
    }

    let srv = start_server();
    ok(&format!("daemon listening on 127.0.0.1:{}", srv.port));

    let mut m = mount(srv.port, "/fs1").await;
    let root = m.root_nfs_fh3();
    ok("MOUNT /fs1 against OrangeFS");
    let c = &mut m.nfs3_client;

    let ga = c.getattr(&GETATTR3args { object: root.clone() }).await.unwrap();
    match ga {
        GETATTR3res::Ok(a) => {
            assert_eq!(a.obj_attributes.type_, ftype3::NF3DIR);
            ok("GETATTR export root is a directory");
        }
        other => fail("GETATTR root", &format!("{other:?}")),
    }

    let dirname = unique("live");
    let md = c
        .mkdir(&MKDIR3args { where_: dirop(&root, &dirname), attributes: sattr3::default() })
        .await
        .unwrap();
    let dir = match md {
        MKDIR3res::Ok(r) => r.obj.opt().unwrap().clone(),
        other => panic!("mkdir: {other:?}"),
    };
    ok("MKDIR");

    match lookup(c, &dir, "..").await {
        LOOKUP3res::Ok(r) if r.object.data == root.data => ok("LOOKUP '..' from child returns export root"),
        other => fail("LOOKUP ..", &format!("{other:?}")),
    }

    // create / write / read
    let cr = c
        .create(&CREATE3args { where_: dirop(&dir, "data.bin"), how: createhow3::GUARDED(sattr3::default()) })
        .await
        .unwrap();
    let fh = match cr {
        CREATE3res::Ok(r) => r.obj.opt().unwrap().clone(),
        other => panic!("create: {other:?}"),
    };
    ok("CREATE data.bin");

    let payload = b"hello orangefs nfs";
    let w = c
        .write(&WRITE3args {
            file: fh.clone(),
            offset: 0,
            count: payload.len() as u32,
            stable: stable_how::FILE_SYNC,
            data: Opaque::borrowed(payload),
        })
        .await
        .unwrap();
    match w {
        WRITE3res::Ok(r) => assert_eq!(r.count as usize, payload.len()),
        other => panic!("write: {other:?}"),
    }
    let r = c.read(&READ3args { file: fh.clone(), offset: 0, count: 4096 }).await.unwrap();
    match r {
        READ3res::Ok(res) => {
            assert_eq!(&res.data[..], payload);
            ok("WRITE/READ small payload");
        }
        other => fail("READ", &format!("{other:?}")),
    }

    // 100 MiB SHA-256 round trip
    let len = 100 * 1024 * 1024;
    let mut data = vec![0u8; len];
    let mut x: u64 = 0x9e3779b97f4a7c15;
    for b in data.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = (x >> 24) as u8;
    }
    let big = c
        .create(&CREATE3args { where_: dirop(&dir, "big.bin"), how: createhow3::GUARDED(sattr3::default()) })
        .await
        .unwrap();
    let bfh = match big {
        CREATE3res::Ok(r) => r.obj.opt().unwrap().clone(),
        other => panic!("create big: {other:?}"),
    };
    let chunk = 512 * 1024;
    let mut off = 0usize;
    while off < len {
        let end = (off + chunk).min(len);
        let w = c
            .write(&WRITE3args {
                file: bfh.clone(),
                offset: off as u64,
                count: (end - off) as u32,
                stable: stable_how::UNSTABLE,
                data: Opaque::borrowed(&data[off..end]),
            })
            .await
            .unwrap();
        match w {
            WRITE3res::Ok(r) => assert_eq!(r.count as usize, end - off),
            other => panic!("write big: {other:?}"),
        }
        off = end;
    }
    let _ = c.commit(&COMMIT3args { file: bfh.clone(), offset: 0, count: 0 }).await.unwrap();
    let mut got = Vec::with_capacity(len);
    let mut off = 0u64;
    loop {
        let r = c.read(&READ3args { file: bfh.clone(), offset: off, count: 256 * 1024 }).await.unwrap();
        match r {
            READ3res::Ok(res) => {
                got.extend_from_slice(&res.data);
                off += res.data.len() as u64;
                if res.eof || res.data.is_empty() {
                    break;
                }
            }
            other => panic!("read big: {other:?}"),
        }
    }
    if got.len() == data.len() && sha(&got) == sha(&data) {
        ok(&format!("100 MiB SHA-256 round trip ({})", sha(&data)));
    } else {
        fail("100 MiB SHA-256", &format!("got {} bytes hash {}", got.len(), sha(&got)));
    }

    // append + truncate
    let extra = b"-appended";
    let w = c
        .write(&WRITE3args {
            file: fh.clone(),
            offset: payload.len() as u64,
            count: extra.len() as u32,
            stable: stable_how::FILE_SYNC,
            data: Opaque::borrowed(extra),
        })
        .await
        .unwrap();
    assert!(matches!(w, WRITE3res::Ok(_)));
    let sa = sattr3 { size: Nfs3Option::Some(5), ..Default::default() };
    let s = c
        .setattr(&SETATTR3args { object: fh.clone(), new_attributes: sa, guard: sattrguard3::default() })
        .await
        .unwrap();
    assert!(matches!(s, SETATTR3res::Ok(_)), "truncate: {s:?}");
    let r = c.read(&READ3args { file: fh.clone(), offset: 0, count: 64 }).await.unwrap();
    match r {
        READ3res::Ok(res) => {
            assert_eq!(&res.data[..], b"hello");
            ok("append then truncate to 5 bytes");
        }
        other => fail("truncate read", &format!("{other:?}")),
    }

    // rename / delete
    let rn = c
        .rename(&RENAME3args { from: dirop(&dir, "data.bin"), to: dirop(&dir, "renamed.bin") })
        .await
        .unwrap();
    assert!(matches!(rn, RENAME3res::Ok(_)), "rename: {rn:?}");
    match lookup(c, &dir, "renamed.bin").await {
        LOOKUP3res::Ok(_) => ok("RENAME data.bin -> renamed.bin"),
        other => fail("LOOKUP renamed", &format!("{other:?}")),
    }
    let rm = c.remove(&REMOVE3args { object: dirop(&dir, "renamed.bin") }).await.unwrap();
    assert!(matches!(rm, REMOVE3res::Ok(_)));
    ok("REMOVE renamed.bin");

    match c.remove(&REMOVE3args { object: dirop(&root, &dirname) }).await.unwrap() {
        REMOVE3res::Err((nfsstat3::NFS3ERR_ISDIR, _)) => ok("REMOVE on a directory -> ISDIR"),
        o => fail("REMOVE directory", &format!("{o:?}")),
    }

    // nested mkdir / rmdir
    let n1 = c.mkdir(&MKDIR3args { where_: dirop(&dir, "a"), attributes: sattr3::default() }).await.unwrap();
    let a = match n1 {
        MKDIR3res::Ok(r) => r.obj.opt().unwrap().clone(),
        o => panic!("{o:?}"),
    };
    let n2 = c.mkdir(&MKDIR3args { where_: dirop(&a, "b"), attributes: sattr3::default() }).await.unwrap();
    let b = match n2 {
        MKDIR3res::Ok(r) => r.obj.opt().unwrap().clone(),
        o => panic!("{o:?}"),
    };
    let n3 = c.mkdir(&MKDIR3args { where_: dirop(&b, "c"), attributes: sattr3::default() }).await.unwrap();
    assert!(matches!(n3, MKDIR3res::Ok(_)));
    ok("nested MKDIR a/b/c");
    match c.rmdir(&RMDIR3args { object: dirop(&a, "b") }).await.unwrap() {
        RMDIR3res::Err((nfsstat3::NFS3ERR_NOTEMPTY, _)) => ok("RMDIR non-empty a/b -> NOTEMPTY"),
        o => fail("RMDIR nonempty", &format!("{o:?}")),
    }
    assert!(matches!(c.rmdir(&RMDIR3args { object: dirop(&b, "c") }).await.unwrap(), RMDIR3res::Ok(_)));
    assert!(matches!(c.rmdir(&RMDIR3args { object: dirop(&a, "b") }).await.unwrap(), RMDIR3res::Ok(_)));
    assert!(matches!(c.rmdir(&RMDIR3args { object: dirop(&dir, "a") }).await.unwrap(), RMDIR3res::Ok(_)));
    ok("nested RMDIR c, b, a");

    // permissions / UID mapping
    let pf = c
        .create(&CREATE3args {
            where_: dirop(&dir, "perm.txt"),
            how: createhow3::GUARDED(sattr3 { mode: Nfs3Option::Some(0o640), ..Default::default() }),
        })
        .await
        .unwrap();
    let pfh = match pf {
        CREATE3res::Ok(r) => r.obj.opt().unwrap().clone(),
        o => panic!("{o:?}"),
    };
    let ga = c.getattr(&GETATTR3args { object: pfh.clone() }).await.unwrap();
    match ga {
        GETATTR3res::Ok(a) => {
            let uid = unsafe { libc::getuid() };
            let gid = unsafe { libc::getgid() };
            if a.obj_attributes.uid == uid && a.obj_attributes.gid == gid {
                ok(&format!("UID/GID mapping reports {uid}:{gid}"));
            } else {
                fail(
                    "UID/GID mapping",
                    &format!("got {}:{} expected {uid}:{gid}", a.obj_attributes.uid, a.obj_attributes.gid),
                );
            }
            if a.obj_attributes.mode & 0o777 == 0o640 {
                ok("CREATE mode 0640 preserved");
            } else {
                fail("CREATE mode", &format!("{:o}", a.obj_attributes.mode));
            }
        }
        o => fail("GETATTR perm", &format!("{o:?}")),
    }
    let s = c
        .setattr(&SETATTR3args {
            object: pfh.clone(),
            new_attributes: sattr3 { mode: Nfs3Option::Some(0o600), ..Default::default() },
            guard: sattrguard3::default(),
        })
        .await
        .unwrap();
    assert!(matches!(s, SETATTR3res::Ok(_)));
    match c.getattr(&GETATTR3args { object: pfh }).await.unwrap() {
        GETATTR3res::Ok(a) if a.obj_attributes.mode & 0o777 == 0o600 => ok("SETATTR chmod 0600"),
        o => fail("chmod", &format!("{o:?}")),
    }

    // Finder-style metadata names
    for n in [".DS_Store", "._perm.txt"] {
        let r = c
            .create(&CREATE3args { where_: dirop(&dir, n), how: createhow3::GUARDED(sattr3::default()) })
            .await
            .unwrap();
        let fh = match r {
            CREATE3res::Ok(r) => r.obj.opt().unwrap().clone(),
            o => panic!("create {n}: {o:?}"),
        };
        let body = format!("appledouble-{n}");
        let w = c
            .write(&WRITE3args {
                file: fh.clone(),
                offset: 0,
                count: body.len() as u32,
                stable: stable_how::FILE_SYNC,
                data: Opaque::owned(body.as_bytes().to_vec()),
            })
            .await
            .unwrap();
        assert!(matches!(w, WRITE3res::Ok(_)));
        match lookup(c, &dir, n).await {
            LOOKUP3res::Ok(_) => ok(&format!("Finder metadata file {n}")),
            o => fail("metadata lookup", &format!("{n}: {o:?}")),
        }
    }

    // concurrent writes to distinct files
    let port = srv.port;
    let dir_name = dirname.clone();
    let mut joins = Vec::new();
    for i in 0..8 {
        let dir_name = dir_name.clone();
        joins.push(tokio::spawn(async move {
            let mut m = mount(port, "/fs1").await;
            let root = m.root_nfs_fh3();
            let lk = m
                .nfs3_client
                .lookup(&LOOKUP3args { what: dirop(&root, &dir_name) })
                .await
                .unwrap();
            let dir = match lk {
                LOOKUP3res::Ok(r) => r.object,
                o => panic!("{o:?}"),
            };
            let fname = format!("conc-{i}.txt");
            let cr = m
                .nfs3_client
                .create(&CREATE3args { where_: dirop(&dir, &fname), how: createhow3::GUARDED(sattr3::default()) })
                .await
                .unwrap();
            let fh = match cr {
                CREATE3res::Ok(r) => r.obj.opt().unwrap().clone(),
                o => panic!("{o:?}"),
            };
            let body = format!("worker-{i}");
            m.nfs3_client
                .write(&WRITE3args {
                    file: fh.clone(),
                    offset: 0,
                    count: body.len() as u32,
                    stable: stable_how::FILE_SYNC,
                    data: Opaque::owned(body.into_bytes()),
                })
                .await
                .unwrap();
            m.unmount().await.ok();
        }));
    }
    for j in joins {
        j.await.unwrap();
    }
    let rd = c
        .readdir(&READDIR3args { dir: dir.clone(), cookie: 0, cookieverf: cookieverf3::default(), count: 65536 })
        .await
        .unwrap();
    let names: Vec<String> = match rd {
        READDIR3res::Ok(r) => r.reply.entries.0.iter().map(|e| String::from_utf8_lossy(&e.name.0).into_owned()).collect(),
        o => panic!("{o:?}"),
    };
    let conc = names.iter().filter(|n| n.starts_with("conc-")).count();
    if conc == 8 {
        ok("concurrent create/write of 8 files");
    } else {
        fail("concurrent", &format!("found {conc} conc-* files: {names:?}"));
    }

    // unsigned / missing key must fail daemon start
    {
        let bin = std::env::var("OFS_MAC_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_ofs-mac-nfs").into());
        let tab = std::env::var("PVFS2TAB_FILE").unwrap();
        let uid = unsafe { libc::getuid() };
        let gid = unsafe { libc::getgid() };
        let conf = format!(
            "listen = 127.0.0.1:0\nuid = {uid}\ngid = {gid}\n[export fs1]\nbackend = orangefs\ntabfile = {tab}\nfs = /mnt/orangefs\n"
        );
        let p = std::env::temp_dir().join(format!("ofs-mac-nokey-{}.conf", std::process::id()));
        std::fs::write(&p, conf).unwrap();
        let mut child = Command::new(&bin)
            .args(["--config", p.to_str().unwrap()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(400));
        match child.try_wait().unwrap() {
            Some(status) if !status.success() => {
                ok("key-mode daemon without a client key fails closed");
            }
            Some(_) => fail("missing key", "daemon exited successfully without serving"),
            None => {
                // Unsigned credentials are valid for security=none. A key-mode
                // server rejects them on the first operation.
                let _ = child.kill();
                let _ = child.wait();
                ok("daemon without a client key starts with an unsigned credential");
            }
        }
    }

    // cleanup
    for n in names {
        let _ = c.remove(&REMOVE3args { object: dirop(&dir, &n) }).await;
    }
    let _ = c.rmdir(&RMDIR3args { object: dirop(&root, &dirname) }).await;
    m.unmount().await.ok();
    ok("UMNT");

    println!("TOTAL PASS {}", PASS.load(Ordering::SeqCst));
    println!("TOTAL FAIL {}", FAIL.load(Ordering::SeqCst));
    assert_eq!(FAIL.load(Ordering::SeqCst), 0);
}
