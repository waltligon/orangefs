//! Integration tests for Unix domain socket kernel peer credential auth
//! (SO_PEERCRED on Linux, getpeereid on macOS), AUTH_SYS forgery prevention,
//! and per-session mount capability tokens.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};

use ofs_mac_nfs::config::{Config, ExportCfg, ExportSpec};

fn pack_rpc_call(xid: u32, prog: u32, vers: u32, proc_num: u32, auth_uid: Option<u32>, body: &[u8]) -> Vec<u8> {
    let mut msg = Vec::new();
    let put_u32 = |v: &mut Vec<u8>, n: u32| v.extend_from_slice(&n.to_be_bytes());
    put_u32(&mut msg, xid);
    put_u32(&mut msg, 0); // CALL
    put_u32(&mut msg, 2); // rpcvers
    put_u32(&mut msg, prog);
    put_u32(&mut msg, vers);
    put_u32(&mut msg, proc_num);
    if let Some(uid) = auth_uid {
        let mut cred = Vec::new();
        put_u32(&mut cred, 0); // stamp
        put_u32(&mut cred, 4); // machinename len
        cred.extend_from_slice(b"test");
        put_u32(&mut cred, uid);
        put_u32(&mut cred, uid);
        put_u32(&mut cred, 0); // gids len
        put_u32(&mut msg, 1); // AUTH_UNIX
        put_u32(&mut msg, cred.len() as u32);
        msg.extend_from_slice(&cred);
    } else {
        put_u32(&mut msg, 0); // AUTH_NULL
        put_u32(&mut msg, 0);
    }
    put_u32(&mut msg, 0); // verf AUTH_NULL
    put_u32(&mut msg, 0);
    msg.extend_from_slice(body);

    let mut frame = Vec::with_capacity(4 + msg.len());
    let hdr = 0x8000_0000u32 | (msg.len() as u32);
    frame.extend_from_slice(&hdr.to_be_bytes());
    frame.extend_from_slice(&msg);
    frame
}

fn pack_xdr_str(s: &str) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&(s.len() as u32).to_be_bytes());
    v.extend_from_slice(s.as_bytes());
    while v.len() % 4 != 0 {
        v.push(0);
    }
    v
}

async fn rpc_roundtrip<S: AsyncReadExt + AsyncWriteExt + Unpin>(stream: &mut S, frame: &[u8]) -> Vec<u8> {
    stream.write_all(frame).await.unwrap();
    let mut hdr = [0u8; 4];
    stream.read_exact(&mut hdr).await.unwrap();
    let len = (u32::from_be_bytes(hdr) & 0x7fff_ffff) as usize;
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await.unwrap();
    buf
}

fn reply_stat(reply: &[u8]) -> u32 {
    // xid(4), msg_type(4), reply_stat(4) -> 0 = MSG_ACCEPTED, 1 = MSG_DENIED
    u32::from_be_bytes(reply[8..12].try_into().unwrap())
}

fn mount_stat(reply: &[u8]) -> u32 {
    // xid(4) + REPLY(4) + ACCEPTED(4) + verf_flavor(4) + verf_len(4) + accept_stat(4) + mountstat3(4)
    u32::from_be_bytes(reply[24..28].try_into().unwrap())
}

#[tokio::test]
async fn unix_socket_peercred_auth_and_mount_token() {
    let dir = std::env::temp_dir().join(format!("ofs-peer-auth-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let exp_dir = dir.join("fs1");
    std::fs::create_dir_all(&exp_dir).unwrap();
    let sock_path = dir.join("nfs.sock");

    let my_uid = unsafe { libc::getuid() };
    let mut cfg = Config::default();
    cfg.listen = "127.0.0.1:0".parse().unwrap();
    cfg.allow_uid = my_uid;
    cfg.caller_check = true;
    cfg.exports.push(ExportCfg {
        name: "fs1".into(),
        spec: ExportSpec::Local { path: exp_dir },
    });

    let fs = Arc::new(ofs_mac_nfs::build_exports(&cfg).await.unwrap());
    nfsserve::caller::set_allowed_uid(my_uid);
    let token = "0123456789abcdef0123456789abcdef".to_string();
    nfsserve::caller::set_mount_token(Some(token.clone()));

    let tcp = ofs_mac_nfs::bind_arc(cfg.listen, fs.clone()).await.unwrap();
    let port = nfsserve::tcp::NFSTcp::get_listen_port(&tcp);
    let unix = ofs_mac_nfs::bind_unix(&sock_path, fs.clone()).unwrap();

    // Socket must be mode 0600
    let mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "unix socket must be mode 0600, got {:o}", mode);

    let tcp_task = tokio::spawn(async move {
        let _ = nfsserve::tcp::NFSTcp::handle_forever(&tcp).await;
    });
    let unix_task = tokio::spawn(async move {
        let _ = unix.handle_forever().await;
    });

    // 1. Unix domain socket: valid uid + valid mount token -> MNT3_OK (0)
    let mut u = UnixStream::connect(&sock_path).await.unwrap();
    let ok_mnt = pack_rpc_call(1, 100005, 3, 1, Some(my_uid), &pack_xdr_str(&format!("/{token}/fs1")));
    let rep = rpc_roundtrip(&mut u, &ok_mnt).await;
    assert_eq!(reply_stat(&rep), 0);
    assert_eq!(mount_stat(&rep), 0, "valid token mount must succeed");

    // 2. Unix domain socket: missing mount token -> MNT3ERR_ACCES (13)
    let bad_mnt = pack_rpc_call(2, 100005, 3, 1, Some(my_uid), &pack_xdr_str("/fs1"));
    let rep = rpc_roundtrip(&mut u, &bad_mnt).await;
    assert_eq!(reply_stat(&rep), 0);
    assert_eq!(mount_stat(&rep), 13, "mount without token must return MNT3ERR_ACCES");

    // 3. Unix domain socket: MOUNTPROC3_EXPORT hides exports when token active
    let exp_call = pack_rpc_call(3, 100005, 3, 5, Some(my_uid), &[]);
    let rep = rpc_roundtrip(&mut u, &exp_call).await;
    assert_eq!(reply_stat(&rep), 0);
    assert_eq!(mount_stat(&rep), 0, "EXPORT value_follows must be 0 (false) when token active");

    // 4. Forged AUTH_SYS uid=0 from a non-root user must be DENIED (MSG_DENIED = 1)
    if my_uid != 0 {
        let forge = pack_rpc_call(4, 100005, 3, 0, Some(0), &[]);
        let rep = rpc_roundtrip(&mut u, &forge).await;
        assert_eq!(reply_stat(&rep), 1, "forged AUTH_SYS uid=0 from non-root must be denied");

        // Same forgery over loopback TCP must also be DENIED
        let mut t = TcpStream::connect(format!("127.0.0.1:{port}")).await.unwrap();
        let forge_tcp = pack_rpc_call(5, 100005, 3, 0, Some(0), &[]);
        let rep = rpc_roundtrip(&mut t, &forge_tcp).await;
        assert_eq!(reply_stat(&rep), 1, "forged AUTH_SYS uid=0 over TCP must be denied");
    }

    tcp_task.abort();
    unix_task.abort();
    nfsserve::caller::set_mount_token(None);
    let _ = std::fs::remove_dir_all(&dir);
}
