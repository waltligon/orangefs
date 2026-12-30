//! Live loopback NFSv3 RPC integration test.
//!
//! Starts the ofs-mac-nfs binary on 127.0.0.1:0 with two local exports and
//! drives it with a real NFSv3/MOUNT client (nfs3_client). Run through
//! macos-client/test/run-nfs-e2e.sh.
use std::io::{BufRead, BufReader};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nfs3_client::nfs3_types::nfs3::*;
use nfs3_client::nfs3_types::xdr_codec::Opaque;
use nfs3_client::nfs3_types::mount::mountstat3;
use nfs3_client::tokio::TokioConnector;
use nfs3_client::Nfs3ConnectionBuilder;
use sha2::{Digest, Sha256};

static PASS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn ok(what: &str) {
    PASS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    println!("PASS {what}");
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

fn start_server(fs1: &std::path::Path, fs2: &std::path::Path) -> Server {
    let bin = env!("CARGO_BIN_EXE_ofs-mac-nfs");
    let mut child = Command::new(bin)
        .args(["--listen", "127.0.0.1:0", "--export"])
        .arg(format!("fs1={}", fs1.display()))
        .arg("--export")
        .arg(format!("fs2={}", fs2.display()))
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn ofs-mac-nfs");
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let addr = line.trim().strip_prefix("LISTENING ").expect("LISTENING line").to_string();
    assert!(addr.starts_with("127.0.0.1:"), "server must listen on loopback, got {addr}");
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
            Nfs3Option::None => Option::None,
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
    hex(&Sha256::digest(b))
}
fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

async fn lookup(c: &mut nfs3_client::Nfs3Client<nfs3_client::tokio::TokioIo<tokio::net::TcpStream>>, dir: &nfs_fh3, n: &str) -> LOOKUP3res {
    c.lookup(&LOOKUP3args { what: dirop(dir, n) }).await.unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn loopback_nfsv3_multi_export() {
    let base = std::env::temp_dir().join(format!("ofs-mac-nfs-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let fs1 = base.join("fs1");
    let fs2 = base.join("fs2");
    std::fs::create_dir_all(&fs1).unwrap();
    std::fs::create_dir_all(&fs2).unwrap();
    std::fs::write(fs2.join("only-in-fs2.txt"), b"fs2").unwrap();

    let mut srv = start_server(&fs1, &fs2);
    ok(&format!("server started on 127.0.0.1:{}", srv.port));

    // ---- MOUNT ----
    let mut m1 = mount(srv.port, "/fs1").await;
    let root1 = m1.root_nfs_fh3();
    ok("MOUNT /fs1");
    let mut m2 = mount(srv.port, "/fs2").await;
    let root2 = m2.root_nfs_fh3();
    ok("MOUNT /fs2");
    {
        let bad = Nfs3ConnectionBuilder::new(TokioConnector, "127.0.0.1", "/nope")
            .mount_port(srv.port)
            .nfs3_port(srv.port)
            .connect_from_privileged_port(false)
            .mount()
            .await;
        assert!(bad.is_err(), "mount of unknown export must fail");
        let _ = mountstat3::MNT3ERR_NOENT;
        ok("MOUNT /nope rejected");
    }
    let c1 = &mut m1.nfs3_client;
    let c2 = &mut m2.nfs3_client;

    // ---- GETATTR ----
    let ga = c1.getattr(&GETATTR3args { object: root1.clone() }).await.unwrap();
    match ga {
        GETATTR3res::Ok(a) => assert_eq!(a.obj_attributes.type_, ftype3::NF3DIR),
        other => panic!("getattr root: {other:?}"),
    }
    ok("GETATTR /fs1 root is a directory");

    // ---- MKDIR ----
    let md = c1
        .mkdir(&MKDIR3args { where_: dirop(&root1, "dirA"), attributes: sattr3::default() })
        .await
        .unwrap();
    let dir_a = match md {
        MKDIR3res::Ok(r) => r.obj.opt().unwrap().clone(),
        other => panic!("mkdir: {other:?}"),
    };
    assert!(fs1.join("dirA").is_dir());
    ok("MKDIR dirA");

    // ---- LOOKUP ----
    let lk = lookup(c1, &root1, "dirA").await;
    match lk {
        LOOKUP3res::Ok(r) => assert_eq!(r.object.data, dir_a.data),
        other => panic!("lookup dirA: {other:?}"),
    }
    match lookup(c1, &root1, "missing").await {
        LOOKUP3res::Err((nfsstat3::NFS3ERR_NOENT, _)) => {}
        other => panic!("lookup missing: {other:?}"),
    }
    ok("LOOKUP dirA and missing -> NOENT");

    // ".." on export root stays in the export
    match lookup(c1, &root1, "..").await {
        LOOKUP3res::Ok(r) => assert_eq!(r.object.data, root1.data, "export root '..' must be itself"),
        other => panic!("lookup ..: {other:?}"),
    }
    ok("LOOKUP '..' on export root returns itself (no escape to other exports)");

    // ---- CREATE + WRITE + READ ----
    let cr = c1
        .create(&CREATE3args {
            where_: dirop(&dir_a, "data.bin"),
            how: createhow3::GUARDED(sattr3::default()),
        })
        .await
        .unwrap();
    let fh = match cr {
        CREATE3res::Ok(r) => r.obj.opt().unwrap().clone(),
        other => panic!("create: {other:?}"),
    };
    ok("CREATE dirA/data.bin");

    // 5 MiB + 123 bytes of pseudo-random data, written in 512 KiB chunks at offsets
    let len = 5 * 1024 * 1024 + 123;
    let mut data = vec![0u8; len];
    let mut x: u64 = 0x9e3779b97f4a7c15;
    for b in data.iter_mut() {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        *b = (x >> 24) as u8;
    }
    let chunk = 512 * 1024;
    let mut off = 0usize;
    while off < len {
        let end = (off + chunk).min(len);
        let w = c1
            .write(&WRITE3args {
                file: fh.clone(),
                offset: off as u64,
                count: (end - off) as u32,
                stable: stable_how::FILE_SYNC,
                data: Opaque::borrowed(&data[off..end]),
            })
            .await
            .unwrap();
        match w {
            WRITE3res::Ok(r) => assert_eq!(r.count as usize, end - off),
            other => panic!("write: {other:?}"),
        }
        off = end;
    }
    ok("WRITE 5 MiB + 123 bytes in chunks");

    let mut got = Vec::new();
    let mut off = 0u64;
    loop {
        let r = c1
            .read(&READ3args { file: fh.clone(), offset: off, count: 256 * 1024 })
            .await
            .unwrap();
        match r {
            READ3res::Ok(res) => {
                got.extend_from_slice(&res.data);
                off += res.data.len() as u64;
                if res.eof || res.data.is_empty() {
                    break;
                }
            }
            other => panic!("read: {other:?}"),
        }
    }
    assert_eq!(got.len(), data.len());
    assert_eq!(sha(&got), sha(&data), "read-back hash mismatch");
    let disk = std::fs::read(fs1.join("dirA/data.bin")).unwrap();
    assert_eq!(sha(&disk), sha(&data), "on-disk hash mismatch");
    ok(&format!("READ byte-for-byte hash match (sha256 {})", sha(&data)));

    // range read across chunk boundary
    let r = c1
        .read(&READ3args { file: fh.clone(), offset: 1024 * 1024 - 10, count: 20 })
        .await
        .unwrap();
    match r {
        READ3res::Ok(res) => assert_eq!(&res.data[..], &data[1024 * 1024 - 10..1024 * 1024 + 10]),
        other => panic!("range read: {other:?}"),
    }
    ok("READ range across offset");

    // ---- SETATTR (truncate + mode) ----
    let sa = sattr3 {
        size: Nfs3Option::Some(1000),
        mode: Nfs3Option::Some(0o600),
        ..Default::default()
    };
    let s = c1
        .setattr(&SETATTR3args { object: fh.clone(), new_attributes: sa, guard: sattrguard3::default() })
        .await
        .unwrap();
    assert!(matches!(s, SETATTR3res::Ok(_)), "setattr: {s:?}");
    let md = std::fs::metadata(fs1.join("dirA/data.bin")).unwrap();
    assert_eq!(md.len(), 1000);
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(md.permissions().mode() & 0o777, 0o600);
    }
    ok("SETATTR truncate to 1000 and mode 0600");

    // ---- COMMIT ----
    let cm = c1
        .commit(&COMMIT3args { file: fh.clone(), offset: 0, count: 0 })
        .await
        .unwrap();
    assert!(matches!(cm, COMMIT3res::Ok(_)), "commit: {cm:?}");
    ok("COMMIT");

    // ---- more files for directory listing ----
    for n in ["b.txt", "c.txt", "d.txt"] {
        let r = c1
            .create(&CREATE3args { where_: dirop(&dir_a, n), how: createhow3::UNCHECKED(sattr3::default()) })
            .await
            .unwrap();
        assert!(matches!(r, CREATE3res::Ok(_)));
    }

    // ---- READDIR ----
    let rd = c1
        .readdir(&READDIR3args { dir: dir_a.clone(), cookie: 0, cookieverf: cookieverf3::default(), count: 65536 })
        .await
        .unwrap();
    let mut names: Vec<String> = match rd {
        READDIR3res::Ok(r) => r.reply.entries.0.iter().map(|e| String::from_utf8_lossy(&e.name.0).into_owned()).collect(),
        other => panic!("readdir: {other:?}"),
    };
    names.sort();
    assert_eq!(names, vec!["b.txt", "c.txt", "d.txt", "data.bin"]);
    ok("READDIR dirA lists 4 entries");

    // READDIR pagination with small count and cookies
    let mut paged: Vec<String> = Vec::new();
    let mut cookie = 0u64;
    let mut verf = cookieverf3::default();
    let mut rounds = 0;
    loop {
        let r = c1
            .readdir(&READDIR3args { dir: dir_a.clone(), cookie, cookieverf: verf, count: 380 })
            .await
            .unwrap();
        rounds += 1; 
        match r {
            READDIR3res::Ok(res) => {
                verf = res.cookieverf;
                let mut eof = res.reply.eof;
                for e in res.reply.entries.0.iter() {
                    paged.push(String::from_utf8_lossy(&e.name.0).into_owned());
                    cookie = e.cookie;
                }
                if res.reply.entries.0.is_empty() {
                    eof = true;
                }
                if eof || rounds > 20 {
                    break;
                }
            }
            other => panic!("readdir paged: {other:?}"),
        }
    }
    paged.sort();
    assert_eq!(paged, vec!["b.txt", "c.txt", "d.txt", "data.bin"], "paged READDIR");
    ok(&format!("READDIR cookie pagination ({rounds} rounds, no duplicates/gaps)"));

    // ---- READDIRPLUS ----
    let rp = c1
        .readdirplus(&READDIRPLUS3args {
            dir: dir_a.clone(),
            cookie: 0,
            cookieverf: cookieverf3::default(),
            dircount: 65536,
            maxcount: 65536,
        })
        .await
        .unwrap();
    match rp {
        READDIRPLUS3res::Ok(r) => {
            let ents = &r.reply.entries.0;
            assert_eq!(ents.len(), 4);
            for e in ents.iter() {
                let a = e.name_attributes.opt().expect("readdirplus attributes");
                assert_eq!(a.type_, ftype3::NF3REG);
                assert!(e.name_handle.opt().is_some(), "readdirplus handle");
            }
            let d = ents.iter().find(|e| &*e.name.0 == b"data.bin").unwrap();
            assert_eq!(d.name_attributes.opt().unwrap().size, 1000);
        }
        other => panic!("readdirplus: {other:?}"),
    }
    ok("READDIRPLUS dirA returns attributes and handles");

    // ---- FSSTAT / FSINFO / PATHCONF ----
    let fss = c1.fsstat(&FSSTAT3args { fsroot: root1.clone() }).await.unwrap();
    assert!(matches!(fss, FSSTAT3res::Ok(_)), "fsstat: {fss:?}");
    ok("FSSTAT");
    let fsi = c1.fsinfo(&FSINFO3args { fsroot: root1.clone() }).await.unwrap();
    match fsi {
        FSINFO3res::Ok(r) => assert!(r.rtmax > 0 && r.wtmax > 0),
        other => panic!("fsinfo: {other:?}"),
    }
    ok("FSINFO");
    let pc = c1.pathconf(&PATHCONF3args { object: root1.clone() }).await.unwrap();
    match pc {
        PATHCONF3res::Ok(r) => assert!(r.name_max >= 255),
        other => panic!("pathconf: {other:?}"),
    }
    ok("PATHCONF");

    // ---- RENAME ----
    let rn = c1
        .rename(&RENAME3args { from: dirop(&dir_a, "b.txt"), to: dirop(&root1, "renamed.txt") })
        .await
        .unwrap();
    assert!(matches!(rn, RENAME3res::Ok(_)), "rename: {rn:?}");
    assert!(fs1.join("renamed.txt").is_file() && !fs1.join("dirA/b.txt").exists());
    match lookup(c1, &root1, "renamed.txt").await {
        LOOKUP3res::Ok(_) => {}
        other => panic!("lookup renamed: {other:?}"),
    }
    ok("RENAME dirA/b.txt -> renamed.txt");

    // ---- REMOVE / RMDIR semantics ----
    match c1.remove(&REMOVE3args { object: dirop(&root1, "dirA") }).await.unwrap() {
        REMOVE3res::Err((nfsstat3::NFS3ERR_ISDIR, _)) => {}
        other => panic!("REMOVE on directory should be ISDIR: {other:?}"),
    }
    ok("REMOVE on a directory -> ISDIR");
    match c1.rmdir(&RMDIR3args { object: dirop(&root1, "renamed.txt") }).await.unwrap() {
        RMDIR3res::Err((nfsstat3::NFS3ERR_NOTDIR, _)) => {}
        other => panic!("RMDIR on file should be NOTDIR: {other:?}"),
    }
    ok("RMDIR on a file -> NOTDIR");
    match c1.rmdir(&RMDIR3args { object: dirop(&root1, "dirA") }).await.unwrap() {
        RMDIR3res::Err((nfsstat3::NFS3ERR_NOTEMPTY, _)) => {}
        other => panic!("RMDIR non-empty: {other:?}"),
    }
    ok("RMDIR non-empty dirA -> NOTEMPTY");

    for n in ["data.bin", "c.txt", "d.txt"] {
        let r = c1.remove(&REMOVE3args { object: dirop(&dir_a, n) }).await.unwrap();
        assert!(matches!(r, REMOVE3res::Ok(_)), "remove {n}: {r:?}");
    }
    assert!(!fs1.join("dirA/data.bin").exists());
    ok("REMOVE files in dirA");
    let r = c1.rmdir(&RMDIR3args { object: dirop(&root1, "dirA") }).await.unwrap();
    assert!(matches!(r, RMDIR3res::Ok(_)), "rmdir: {r:?}");
    assert!(!fs1.join("dirA").exists());
    ok("RMDIR empty dirA");
    let r = c1.remove(&REMOVE3args { object: dirop(&root1, "renamed.txt") }).await.unwrap();
    assert!(matches!(r, REMOVE3res::Ok(_)), "remove renamed: {r:?}");
    ok("REMOVE renamed.txt");

    // ---- multi-export isolation ----
    let r = c1
        .create(&CREATE3args { where_: dirop(&root1, "fs1-only.txt"), how: createhow3::GUARDED(sattr3::default()) })
        .await
        .unwrap();
    assert!(matches!(r, CREATE3res::Ok(_)));
    match lookup(c2, &root2, "fs1-only.txt").await {
        LOOKUP3res::Ok(_) => panic!("fs1 file visible in fs2"),
        LOOKUP3res::Err((nfsstat3::NFS3ERR_NOENT, _)) => {}
        _ => panic!("expected NOENT"),
    }
    match lookup(c1, &root1, "only-in-fs2.txt").await {
        LOOKUP3res::Ok(_) => panic!("fs2 file visible in fs1"),
        LOOKUP3res::Err((nfsstat3::NFS3ERR_NOENT, _)) => {}
        _ => panic!("expected NOENT"),
    }
    assert!(fs1.join("fs1-only.txt").exists() && !fs2.join("fs1-only.txt").exists());
    let a1 = match c1.getattr(&GETATTR3args { object: root1.clone() }).await.unwrap() {
        GETATTR3res::Ok(a) => a.obj_attributes.fsid,
        o => panic!("{o:?}"),
    };
    let a2 = match c2.getattr(&GETATTR3args { object: root2.clone() }).await.unwrap() {
        GETATTR3res::Ok(a) => a.obj_attributes.fsid,
        o => panic!("{o:?}"),
    };
    assert_ne!(a1, a2, "exports must have distinct fsid");
    ok("multi-export isolation: /fs1 and /fs2 are separate (names and fsid)");

    // synthetic root lists both exports
    let mut m0 = mount(srv.port, "/").await;
    let r0 = m0.root_nfs_fh3();
    let rd = m0
        .nfs3_client
        .readdir(&READDIR3args { dir: r0.clone(), cookie: 0, cookieverf: cookieverf3::default(), count: 65536 })
        .await
        .unwrap();
    let mut names: Vec<String> = match rd {
        READDIR3res::Ok(r) => r.reply.entries.0.iter().map(|e| String::from_utf8_lossy(&e.name.0).into_owned()).collect(),
        other => panic!("readdir /: {other:?}"),
    };
    names.sort();
    assert_eq!(names, vec!["fs1", "fs2"]);
    let mk = m0
        .nfs3_client
        .mkdir(&MKDIR3args { where_: dirop(&r0, "evil"), attributes: sattr3::default() })
        .await
        .unwrap();
    assert!(matches!(mk, MKDIR3res::Err(_)), "synthetic root must be read-only");
    m0.unmount().await.unwrap();
    ok("MOUNT / lists exports fs1, fs2 and is read-only");

    // non-loopback bind refused
    let out = Command::new(env!("CARGO_BIN_EXE_ofs-mac-nfs"))
        .args(["--listen", "0.0.0.0:0", "--export"])
        .arg(format!("fs1={}", fs1.display()))
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("loopback"));
    ok("bind to 0.0.0.0 refused");

    m1.unmount().await.unwrap();
    m2.unmount().await.unwrap();
    ok("UMNT");

    // server still alive, then stop it
    assert!(srv.child.try_wait().unwrap().is_none());
    let pid = srv.child.id();
    let _ = srv.child.kill();
    let _ = srv.child.wait();
    let t0 = Instant::now();
    while TcpStream::connect(("127.0.0.1", srv.port)).is_ok() && t0.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(TcpStream::connect(("127.0.0.1", srv.port)).is_err(), "port still open");
    let alive = Command::new("sh").arg("-c").arg(format!("kill -0 {pid} 2>/dev/null")).status().unwrap().success();
    assert!(!alive, "server process still running");
    ok("server stopped, port closed, no leftover process");

    let _ = std::fs::remove_dir_all(&base);
    println!("TOTAL PASS {}", PASS.load(std::sync::atomic::Ordering::SeqCst));
}

