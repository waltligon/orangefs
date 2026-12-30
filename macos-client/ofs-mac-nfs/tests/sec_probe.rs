//! Short live probe: write and read one file through the bridge.
//! OFS_SEC_LIVE=1, OFS_ENC_CONF=config. OFS_SEC_EXPECT=ok|deny.
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

use nfs3_client::nfs3_types::nfs3::*;
use nfs3_client::nfs3_types::xdr_codec::Opaque;
use nfs3_client::tokio::TokioConnector;
use nfs3_client::Nfs3ConnectionBuilder;

struct Server { child: Child, port: u16 }
impl Drop for Server {
    fn drop(&mut self) { let _ = self.child.kill(); let _ = self.child.wait(); }
}

fn start() -> Server {
    let bin = env!("CARGO_BIN_EXE_ofs-mac-nfs");
    let conf = std::env::var("OFS_ENC_CONF").expect("OFS_ENC_CONF");
    let mut child = Command::new(bin).args(["--config", &conf])
        .stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let port: u16 = line.trim().rsplit(':').next().expect("listening port").parse().unwrap();
    Server { child, port }
}

fn name(n: &str) -> filename3<'static> { filename3(Opaque::owned(n.as_bytes().to_vec())) }

#[tokio::test(flavor = "multi_thread")]
async fn security_probe() {
    if std::env::var("OFS_SEC_LIVE").ok().as_deref() != Some("1") { return; }
    let expect = std::env::var("OFS_SEC_EXPECT").unwrap_or_else(|_| "ok".into());
    let label = std::env::var("OFS_SEC_LABEL").unwrap_or_else(|_| "probe".into());
    let srv = start();
    let mounted = Nfs3ConnectionBuilder::new(TokioConnector, "127.0.0.1", "/fs1")
        .mount_port(srv.port).nfs3_port(srv.port).connect_from_privileged_port(false)
        .mount().await;
    let mut ok = false;
    if let Ok(mut m) = mounted {
        let root = m.root_nfs_fh3();
        let c = &mut m.nfs3_client;
        let fname = format!("sec-probe-{}", std::process::id());
        let created = c.create(&CREATE3args {
            where_: diropargs3 { dir: root.clone(), name: name(&fname) },
            how: createhow3::UNCHECKED(sattr3::default()),
        }).await;
        if let Ok(CREATE3res::Ok(r)) = created {
            if let Nfs3Option::Some(fh) = r.obj {
                let payload = b"security-probe";
                let w = c.write(&WRITE3args {
                    file: fh.clone(), offset: 0, count: payload.len() as u32,
                    stable: stable_how::FILE_SYNC, data: Opaque::borrowed(payload),
                }).await;
                if matches!(w, Ok(WRITE3res::Ok(_))) {
                    if let Ok(READ3res::Ok(rd)) = c.read(&READ3args { file: fh, offset: 0, count: 64 }).await {
                        ok = rd.data.as_ref() == payload;
                    }
                }
            }
        }
        let _ = m.unmount().await;
    }
    if expect == "deny" {
        if ok { panic!("FAIL {label}: access succeeded but should be denied"); }
        println!("PASS {label}: denied");
    } else if ok {
        println!("PASS {label}: write/read");
    } else {
        panic!("FAIL {label}: write/read failed");
    }
}
