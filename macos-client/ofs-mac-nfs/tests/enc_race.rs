//! Cross-bridge write races, lock takeover, restart, policy, and dirty-buffer
//! regression tests for the encrypted write path.
//!
//! Needs a running OrangeFS server and:
//!   OFS_RACE_LIVE=1 OFS_PREFIX PVFS2TAB_FILE OFS_CLIENT_KEY OFS_ISSUER_HOST
//! Optional:
//!   OFS_RACE_FAULT_BIN   a build with OFS_ENC_FAULTS=1; the takeover test then
//!                        SIGKILLs a bridge that really holds the lock. Without
//!                        it the test plants the lock of a dead holder.
//!   OFS_RACE_NO_HANDLE_KEY=1  omit handle_key from the config (older builds)
//!
//! Run with --test-threads=1.
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nfs3_client::nfs3_types::nfs3::*;
use nfs3_client::nfs3_types::xdr_codec::Opaque;
use nfs3_client::tokio::TokioConnector;
use nfs3_client::Nfs3ConnectionBuilder;

type Cli = nfs3_client::Nfs3Client<nfs3_client::tokio::TokioIo<tokio::net::TcpStream>>;

const FS: &str = "/mnt/orangefs";

fn live() -> bool {
    std::env::var("OFS_RACE_LIVE").ok().as_deref() == Some("1")
}

fn work() -> PathBuf {
    let p = PathBuf::from(format!("/tmp/ofs-race-{}", std::process::id()));
    std::fs::create_dir_all(&p).unwrap();
    p
}

fn tool(name: &str, args: &[&str]) -> (bool, String) {
    let prefix = std::env::var("OFS_PREFIX").expect("OFS_PREFIX");
    let out = Command::new(format!("{prefix}/bin/{name}"))
        .args(args)
        .env("PVFS2KEY_FILE", std::env::var("OFS_CLIENT_KEY").unwrap_or_default())
        .output()
        .unwrap();
    (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr))
}

fn hex32() -> String {
    let mut b = [0u8; 32];
    use std::io::Read;
    std::fs::File::open("/dev/urandom").unwrap().read_exact(&mut b).unwrap();
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Rings: "full" has proj-a and proj-b, "a" has only proj-a.
fn rings() -> (PathBuf, PathBuf) {
    let w = work();
    let full = w.join("ring");
    let only_a = w.join("ring-a");
    if !full.exists() {
        let (ka, kb) = (hex32(), hex32());
        std::fs::write(&full, format!("proj-a {ka}\nproj-b {kb}\n")).unwrap();
        std::fs::write(&only_a, format!("proj-a {ka}\n")).unwrap();
        for p in [&full, &only_a] {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
    }
    (full, only_a)
}

fn conf(tag: &str, ring: &PathBuf) -> PathBuf {
    let w = work();
    let mut s = format!(
        "listen = 127.0.0.1:0\nuid = {}\ngid = {}\nclient_key = {}\nissuer_host = {}\nkek_ring = {}\nio_threads = 1\n",
        unsafe { libc::getuid() },
        unsafe { libc::getgid() },
        std::env::var("OFS_CLIENT_KEY").unwrap(),
        std::env::var("OFS_ISSUER_HOST").unwrap(),
        ring.display()
    );
    if std::env::var("OFS_RACE_NO_HANDLE_KEY").ok().as_deref() != Some("1") {
        s += &format!("handle_key = {}\n", w.join("handle.key").display());
    }
    s += &format!("[export fs1]\nbackend = orangefs\ntabfile = {}\nfs = {FS}\n", std::env::var("PVFS2TAB_FILE").unwrap());
    let p = w.join(format!("{tag}.conf"));
    std::fs::write(&p, s).unwrap();
    p
}

struct Bridge {
    child: Child,
    port: u16,
}
impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn start_bin(bin: &str, conf: &PathBuf, env: &[(&str, &str)]) -> Bridge {
    let log = std::fs::File::create(work().join(format!("{}.log", conf.file_stem().unwrap().to_string_lossy()))).unwrap();
    let mut cmd = Command::new(bin);
    cmd.args(["--config", conf.to_str().unwrap()]).stdout(Stdio::piped()).stderr(Stdio::from(log));
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let port: u16 = line.trim().rsplit(':').next().unwrap().parse().unwrap_or_else(|_| panic!("bridge did not start: {line}"));
    Bridge { child, port }
}

fn start(conf: &PathBuf) -> Bridge {
    start_bin(env!("CARGO_BIN_EXE_ofs-mac-nfs"), conf, &[])
}

async fn mount(b: &Bridge) -> (Cli, nfs_fh3) {
    let m = Nfs3ConnectionBuilder::new(TokioConnector, "127.0.0.1", "/fs1")
        .mount_port(b.port)
        .nfs3_port(b.port)
        .connect_from_privileged_port(false)
        .mount()
        .await
        .unwrap();
    let root = m.root_nfs_fh3();
    (m.nfs3_client, root)
}

fn name(n: &str) -> filename3<'static> {
    filename3(Opaque::owned(n.as_bytes().to_vec()))
}
fn dirop(dir: &nfs_fh3, n: &str) -> diropargs3<'static> {
    diropargs3 { dir: dir.clone(), name: name(n) }
}

const PATIENCE: Duration = Duration::from_secs(90);

async fn lookup(c: &mut Cli, dir: &nfs_fh3, path: &str) -> nfs_fh3 {
    let mut cur = dir.clone();
    for part in path.split('/') {
        cur = match c.lookup(&LOOKUP3args { what: dirop(&cur, part) }).await.unwrap() {
            LOOKUP3res::Ok(r) => r.object,
            o => panic!("lookup {path}: {o:?}"),
        };
    }
    cur
}

/// Makes a directory through the OrangeFS client, optionally with a policy.
fn mkdir_policy(rel: &str, kek: Option<&str>) {
    let p = format!("{FS}/{rel}");
    let (ok, out) = tool("pvfs2-mkdir", &[&p]);
    assert!(ok, "mkdir {p}: {out}");
    if let Some(k) = kek {
        let ring = rings().0;
        let (ok, out) = tool("pvfs2-enc", &["policy", "set", "--kek-id", k, "--kek-ring", ring.to_str().unwrap(), &p]);
        assert!(ok, "policy {p}: {out}");
    }
}

fn plant_dead_lock(rel: &str) {
    let p = format!("{FS}/{rel}");
    let (ok, out) = tool("pvfs2-xattr", &["-s", "-k", "user.ofs.enc.lk", "-v", "0123456789abcdef0123456789abcdef:7", &p]);
    assert!(ok, "plant lock on {p}: {out}");
}

fn has_lock(rel: &str) -> bool {
    let (ok, out) = tool("pvfs2-xattr", &["-t", "-k", "user.ofs.enc.lk", &format!("{FS}/{rel}")]);
    ok && out.contains(':') && !out.to_lowercase().contains("no such") && !out.to_lowercase().contains("error")
}

async fn create_sync(c: &mut Cli, dir: &nfs_fh3, n: &str, data: &[u8]) -> nfs_fh3 {
    let fh = match c.create(&CREATE3args { where_: dirop(dir, n), how: createhow3::UNCHECKED(sattr3::default()) }).await.unwrap() {
        CREATE3res::Ok(r) => match r.obj { Nfs3Option::Some(f) => f, Nfs3Option::None => panic!("create {n}: no handle") },
        o => panic!("create {n}: {o:?}"),
    };
    if !data.is_empty() {
        write(c, &fh, 0, data, stable_how::FILE_SYNC).await.unwrap();
    }
    fh
}

/// WRITE with JUKEBOX retries. Returns the write verifier.
async fn write(c: &mut Cli, fh: &nfs_fh3, off: u64, data: &[u8], how: stable_how) -> Result<[u8; 8], nfsstat3> {
    let t = Instant::now();
    loop {
        let r = c
            .write(&WRITE3args { file: fh.clone(), offset: off, count: data.len() as u32, stable: how, data: Opaque::borrowed(data) })
            .await
            .unwrap();
        match r {
            WRITE3res::Ok(ok) => return Ok(ok.verf.0),
            WRITE3res::Err((nfsstat3::NFS3ERR_JUKEBOX, _)) if t.elapsed() < PATIENCE => {
                tokio::time::sleep(Duration::from_millis(200)).await
            }
            WRITE3res::Err((e, _)) => return Err(e),
        }
    }
}

async fn commit(c: &mut Cli, fh: &nfs_fh3) -> Result<[u8; 8], nfsstat3> {
    let t = Instant::now();
    loop {
        match c.commit(&COMMIT3args { file: fh.clone(), offset: 0, count: 0 }).await.unwrap() {
            COMMIT3res::Ok(ok) => return Ok(ok.verf.0),
            COMMIT3res::Err((nfsstat3::NFS3ERR_JUKEBOX, _)) if t.elapsed() < PATIENCE => {
                tokio::time::sleep(Duration::from_millis(200)).await
            }
            COMMIT3res::Err((e, _)) => return Err(e),
        }
    }
}

async fn read_at(c: &mut Cli, fh: &nfs_fh3, off: u64, n: u32) -> Result<Vec<u8>, nfsstat3> {
    let t = Instant::now();
    let mut got = Vec::new();
    let mut o = off;
    while got.len() < n as usize {
        match c.read(&READ3args { file: fh.clone(), offset: o, count: (n as usize - got.len()).min(65536) as u32 }).await.unwrap() {
            READ3res::Ok(r) => {
                got.extend_from_slice(&r.data);
                o += r.data.len() as u64;
                if r.eof || r.data.is_empty() {
                    break;
                }
            }
            READ3res::Err((nfsstat3::NFS3ERR_JUKEBOX, _)) if t.elapsed() < PATIENCE => {
                tokio::time::sleep(Duration::from_millis(200)).await
            }
            READ3res::Err((e, _)) => return Err(e),
        }
    }
    Ok(got)
}

async fn read_all(c: &mut Cli, fh: &nfs_fh3) -> Result<Vec<u8>, nfsstat3> {
    read_at(c, fh, 0, 64 << 20).await
}

fn fill(buf: &mut [u8], off: usize, len: usize, b: u8) {
    for x in &mut buf[off..off + len] {
        *x = b;
    }
}

fn tag(t: &str) -> String {
    format!("race-{}-{t}", std::process::id())
}

#[tokio::test(flavor = "multi_thread")]
async fn overlapping_writes_two_bridges_racing_commits() {
    if !live() {
        return;
    }
    let d = tag("ovl");
    mkdir_policy(&d, Some("proj-a"));
    let ring = rings().0;
    let (ba, bb) = (start(&conf("ovl-a", &ring)), start(&conf("ovl-b", &ring)));
    let (mut a, ra) = mount(&ba).await;
    let (mut b, rb) = mount(&bb).await;
    let da = lookup(&mut a, &ra, &d).await;
    let fa = create_sync(&mut a, &da, "f", &[b'.'; 9000]).await;
    let fb = lookup(&mut b, &rb, &format!("{d}/f")).await;
    let mut bad = Vec::new();
    for i in 0..20u8 {
        let (x, y) = (b'a' + i, b'A' + i);
        write(&mut a, &fa, 0, &[x; 6000], stable_how::UNSTABLE).await.unwrap();
        write(&mut b, &fb, 3000, &[y; 6000], stable_how::UNSTABLE).await.unwrap();
        let (r1, r2) = tokio::join!(commit(&mut a, &fa), commit(&mut b, &fb));
        if r1.is_err() || r2.is_err() {
            bad.push(format!("iter {i}: commit {r1:?} {r2:?}"));
            continue;
        }
        let got = read_all(&mut a, &fa).await.unwrap();
        let ok = got.len() == 9000
            && got[..3000].iter().all(|&c| c == x)
            && got[6000..].iter().all(|&c| c == y)
            && (got[3000..6000].iter().all(|&c| c == x) || got[3000..6000].iter().all(|&c| c == y));
        if !ok {
            bad.push(format!(
                "iter {i}: len {} head {:?} tail {:?}",
                got.len(),
                got.first().map(|c| *c as char),
                got.last().map(|c| *c as char)
            ));
        }
    }
    assert!(bad.is_empty(), "lost updates: {bad:?}");
    println!("PASS overlapping writes from two bridges with racing commits (20 rounds)");
}

#[tokio::test(flavor = "multi_thread")]
async fn publish_between_two_writes() {
    if !live() {
        return;
    }
    let d = tag("pub");
    mkdir_policy(&d, Some("proj-a"));
    let ring = rings().0;
    let (ba, bb) = (start(&conf("pub-a", &ring)), start(&conf("pub-b", &ring)));
    let (mut a, ra) = mount(&ba).await;
    let (mut b, rb) = mount(&bb).await;
    let da = lookup(&mut a, &ra, &d).await;
    let fa = create_sync(&mut a, &da, "g", &[b'.'; 9000]).await;
    let fb = lookup(&mut b, &rb, &format!("{d}/g")).await;
    write(&mut a, &fa, 0, &[b'x'; 100], stable_how::UNSTABLE).await.unwrap();
    write(&mut b, &fb, 4000, &[b'y'; 100], stable_how::UNSTABLE).await.unwrap();
    commit(&mut b, &fb).await.unwrap();
    write(&mut a, &fa, 8000, &[b'z'; 100], stable_how::UNSTABLE).await.unwrap();
    commit(&mut a, &fa).await.unwrap();
    let got = read_all(&mut b, &fb).await.unwrap();
    let mut want = vec![b'.'; 9000];
    fill(&mut want, 0, 100, b'x');
    fill(&mut want, 4000, 100, b'y');
    fill(&mut want, 8000, 100, b'z');
    assert!(got == want, "other bridge's publish lost: y range = {:?}", got.get(4000..4004));
    println!("PASS publish from another bridge between two writes keeps all three ranges");
}

#[tokio::test(flavor = "multi_thread")]
async fn sigkill_lock_holder_then_takeover() {
    if !live() {
        return;
    }
    let d = tag("kill");
    mkdir_policy(&d, Some("proj-a"));
    let ring = rings().0;
    let bb = start(&conf("kill-b", &ring));
    let (mut b, rb) = mount(&bb).await;
    let db = lookup(&mut b, &rb, &d).await;
    let fb = create_sync(&mut b, &db, "h", &[b'.'; 5000]).await;
    let rel = format!("{d}/h");
    let mode;
    if let Ok(fault) = std::env::var("OFS_RACE_FAULT_BIN") {
        let mut k = start_bin(&fault, &conf("kill-k", &ring), &[("OFS_ENC_FAULT", "hold-lock")]);
        let port = k.port;
        let rel2 = rel.clone();
        let task = tokio::spawn(async move {
            let kb = Bridge { child: Command::new("true").spawn().unwrap(), port };
            let (mut kc, kr) = mount(&kb).await;
            let fk = lookup(&mut kc, &kr, &rel2).await;
            let _ = kc
                .write(&WRITE3args { file: fk.clone(), offset: 0, count: 6, stable: stable_how::UNSTABLE, data: Opaque::borrowed(b"KILLED") })
                .await;
            let _ = kc.commit(&COMMIT3args { file: fk, offset: 0, count: 0 }).await;
        });
        let t = Instant::now();
        while !has_lock(&rel) && t.elapsed() < Duration::from_secs(20) {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(has_lock(&rel), "fault bridge never took the lock");
        unsafe { libc::kill(k.child.id() as i32, libc::SIGKILL) };
        let _ = k.child.wait();
        task.abort();
        assert!(has_lock(&rel), "lock vanished with the killed holder; nothing to take over");
        mode = "SIGKILL of a bridge holding the lock";
    } else {
        plant_dead_lock(&rel);
        mode = "lock left by a dead holder";
    }
    let t = Instant::now();
    write(&mut b, &fb, 100, b"TAKEOVER", stable_how::UNSTABLE).await.unwrap();
    let r = commit(&mut b, &fb).await;
    assert!(r.is_ok(), "commit after {mode}: {r:?} after {:?}", t.elapsed());
    let got = read_all(&mut b, &fb).await.unwrap();
    assert_eq!(&got[100..108], b"TAKEOVER");
    assert!(!has_lock(&rel), "lock left behind");
    println!("PASS takeover after {mode} in {:.1}s", t.elapsed().as_secs_f64());
}

#[tokio::test(flavor = "multi_thread")]
async fn restart_with_buffered_writes() {
    if !live() {
        return;
    }
    let d = tag("rst");
    mkdir_policy(&d, Some("proj-a"));
    let ring = rings().0;
    let cf = conf("rst", &ring);
    let mut ba = start(&cf);
    let (mut a, ra) = mount(&ba).await;
    let da = lookup(&mut a, &ra, &d).await;
    let fa = create_sync(&mut a, &da, "r", &[b'.'; 5000]).await;
    let v1 = write(&mut a, &fa, 0, &[b'r'; 5000], stable_how::UNSTABLE).await.unwrap();
    unsafe { libc::kill(ba.child.id() as i32, libc::SIGKILL) };
    let _ = ba.child.wait();
    drop(a);
    ba = start(&cf);
    let (mut a, _) = mount(&ba).await;
    // The client keeps its old handle and asks for COMMIT.
    let v2 = commit(&mut a, &fa).await.expect("old handle after restart");
    assert_ne!(v1, v2, "write verifier unchanged across a restart that lost buffered data");
    // A client resends after a verifier change.
    write(&mut a, &fa, 0, &[b'r'; 5000], stable_how::UNSTABLE).await.unwrap();
    commit(&mut a, &fa).await.unwrap();
    let got = read_all(&mut a, &fa).await.unwrap();
    assert!(got == vec![b'r'; 5000]);
    println!("PASS restart with buffered writes: verifier changed, resend committed");
}

#[tokio::test(flavor = "multi_thread")]
async fn two_directories_with_different_keks() {
    if !live() {
        return;
    }
    let (da_rel, db_rel) = (tag("ka"), tag("kb"));
    mkdir_policy(&da_rel, Some("proj-a"));
    mkdir_policy(&db_rel, Some("proj-b"));
    let (full, only_a) = rings();
    let ba = start(&conf("kek-full", &full));
    let (mut a, ra) = mount(&ba).await;
    let da = lookup(&mut a, &ra, &da_rel).await;
    let db = lookup(&mut a, &ra, &db_rel).await;
    let x = create_sync(&mut a, &da, "x", b"").await;
    let y = create_sync(&mut a, &db, "y", b"in-b").await;
    write(&mut a, &x, 0, b"belongs-to-proj-a", stable_how::UNSTABLE).await.unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    // Touching the other directory triggers the idle flush of x.
    let _ = c_getattr(&mut a, &y).await;
    let _ = c_readdirplus(&mut a, &db).await;
    commit(&mut a, &x).await.unwrap();
    let bc = start(&conf("kek-a-only", &only_a));
    let (mut c, rc) = mount(&bc).await;
    let xc = lookup(&mut c, &rc, &format!("{da_rel}/x")).await;
    let got = read_at(&mut c, &xc, 0, 100).await;
    assert_eq!(got.as_deref().ok(), Some(&b"belongs-to-proj-a"[..]), "proj-a holder cannot read x: {got:?}");
    println!("PASS deferred flush keeps the file's own KEK when another policy directory is listed");
}

async fn c_getattr(c: &mut Cli, fh: &nfs_fh3) -> bool {
    matches!(c.getattr(&GETATTR3args { object: fh.clone() }).await.unwrap(), GETATTR3res::Ok(_))
}

async fn c_readdirplus(c: &mut Cli, dir: &nfs_fh3) -> bool {
    matches!(
        c.readdirplus(&READDIRPLUS3args { dir: dir.clone(), cookie: 0, cookieverf: cookieverf3::default(), dircount: 4096, maxcount: 32768 })
            .await
            .unwrap(),
        READDIRPLUS3res::Ok(_)
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn old_handle_after_rename() {
    if !live() {
        return;
    }
    let (p1, p2) = (tag("p1"), tag("p2"));
    mkdir_policy(&p1, Some("proj-a"));
    mkdir_policy(&p2, Some("proj-a"));
    let ring = rings().0;
    let ba = start(&conf("ren", &ring));
    let (mut a, ra) = mount(&ba).await;
    let d1 = lookup(&mut a, &ra, &p1).await;
    let d2 = lookup(&mut a, &ra, &p2).await;
    let old = create_sync(&mut a, &d1, "f", &[b'o'; 3000]).await;
    let rn = a.rename(&RENAME3args { from: dirop(&d1, "f"), to: dirop(&d2, "f") }).await.unwrap();
    assert!(matches!(rn, RENAME3res::Ok(_)), "rename: {rn:?}");
    let rm = a.rmdir(&RMDIR3args { object: dirop(&ra, &p1) }).await.unwrap();
    assert!(matches!(rm, RMDIR3res::Ok(_)), "rmdir: {rm:?}");
    write(&mut a, &old, 10, b"via-old-handle", stable_how::UNSTABLE).await.unwrap();
    let r = commit(&mut a, &old).await;
    assert!(r.is_ok(), "commit through the pre-rename handle: {r:?}");
    let fresh = lookup(&mut a, &ra, &format!("{p2}/f")).await;
    let got = read_all(&mut a, &fresh).await.unwrap();
    assert_eq!(&got[10..24], b"via-old-handle");
    println!("PASS write and commit through the handle from before a rename and rmdir");
}

#[tokio::test(flavor = "multi_thread")]
async fn slot_reuse_keeps_ranges_with_their_file() {
    if !live() {
        return;
    }
    let d = tag("slot");
    mkdir_policy(&d, Some("proj-a"));
    let ring = rings().0;
    let (ba, bb) = (start(&conf("slot-a", &ring)), start(&conf("slot-b", &ring)));
    let (mut a, ra) = mount(&ba).await;
    let (mut b, rb) = mount(&bb).await;
    let da = lookup(&mut a, &ra, &d).await;
    let s1 = create_sync(&mut a, &da, "s1", &[b'.'; 4000]).await;
    let s2 = create_sync(&mut a, &da, "s2", &[b'.'; 4000]).await;
    let s3 = create_sync(&mut a, &da, "s3", &[b'.'; 4000]).await;
    write(&mut a, &s1, 0, &[b'1'; 10], stable_how::UNSTABLE).await.unwrap();
    write(&mut a, &s2, 0, &[b'2'; 10], stable_how::UNSTABLE).await.unwrap();
    commit(&mut a, &s1).await.unwrap();
    write(&mut a, &s2, 100, &[b'2'; 10], stable_how::UNSTABLE).await.unwrap();
    write(&mut a, &s3, 200, &[b'3'; 10], stable_how::UNSTABLE).await.unwrap();
    let s3b = lookup(&mut b, &rb, &format!("{d}/s3")).await;
    write(&mut b, &s3b, 3000, &[b'B'; 10], stable_how::FILE_SYNC).await.unwrap();
    commit(&mut a, &s3).await.unwrap();
    commit(&mut a, &s2).await.unwrap();
    let mut w3 = vec![b'.'; 4000];
    fill(&mut w3, 200, 10, b'3');
    fill(&mut w3, 3000, 10, b'B');
    let mut w2 = vec![b'.'; 4000];
    fill(&mut w2, 0, 10, b'2');
    fill(&mut w2, 100, 10, b'2');
    let g3 = read_all(&mut a, &s3).await.unwrap();
    let g2 = read_all(&mut a, &s2).await.unwrap();
    assert!(g3 == w3, "s3 got foreign or lost bytes: head {:?}", String::from_utf8_lossy(&g3[..12]));
    assert!(g2 == w2, "s2 lost a range: {:?} {:?}", String::from_utf8_lossy(&g2[..12]), String::from_utf8_lossy(&g2[100..112]));
    println!("PASS slot reuse: each file keeps only its own ranges");
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_flush_of_another_file_then_commit() {
    if !live() {
        return;
    }
    let d = tag("ff");
    mkdir_policy(&d, Some("proj-a"));
    let ring = rings().0;
    let ba = start(&conf("ff", &ring));
    let (mut a, ra) = mount(&ba).await;
    let da = lookup(&mut a, &ra, &d).await;
    let f = create_sync(&mut a, &da, "f", &[b'.'; 1000]).await;
    let g = create_sync(&mut a, &da, "g", b"").await;
    let h = create_sync(&mut a, &da, "h", b"").await;
    const BIG: u64 = 200 << 20;
    write(&mut a, &f, 0, b"first-acked", stable_how::UNSTABLE).await.unwrap();
    write(&mut a, &g, BIG, b"G", stable_how::UNSTABLE).await.unwrap();
    write(&mut a, &h, BIG, b"H", stable_how::UNSTABLE).await.unwrap();
    // g's flush will fail: another (dead) holder has its lock.
    plant_dead_lock(&format!("{d}/g"));
    // Pushes the dirty total over the budget, so other files are flushed.
    let second = write(&mut a, &f, 130 << 20, b"second", stable_how::UNSTABLE).await;
    let r = commit(&mut a, &f).await;
    assert!(r.is_ok(), "commit f: {r:?}");
    let head = read_at(&mut a, &f, 0, 11).await.unwrap();
    assert_eq!(&head[..], b"first-acked", "acknowledged UNSTABLE write lost (second write returned {second:?})");
    assert!(second.is_ok(), "write of f failed because g could not be flushed: {second:?}");
    let tail = read_at(&mut a, &f, 130 << 20, 6).await.unwrap();
    assert_eq!(&tail[..], b"second");
    let _ = tool("pvfs2-xattr", &["-s", "-k", "user.ofs.enc.lk", "-v", "x", &format!("{FS}/{d}/g")]);
    println!("PASS another file's failed flush neither fails this write nor loses acknowledged data");
}
