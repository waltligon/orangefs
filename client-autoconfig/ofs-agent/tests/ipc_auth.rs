#![cfg(unix)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::thread;
use std::time::Duration;

#[test]
fn unix_socket_accepts_owner_and_returns_status() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("agent.sock");
    let bin = env!("CARGO_BIN_EXE_ofs-agent");
    let mut child = Command::new(bin)
        .args(["serve", "--socket", sock.to_str().unwrap()])
        .env("ORANGEFS_AGENT_STATE", dir.path())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..50 {
        if sock.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let mut stream = UnixStream::connect(&sock).expect("connect");
    writeln!(
        stream,
        "{}",
        serde_json::json!({"jsonrpc":"2.0","id":1,"method":"status.get","params":{}})
    )
    .unwrap();
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let v: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert!(v.get("result").is_some(), "{line}");
    let _ = child.kill();
}

fn start_agent(dir: &std::path::Path) -> (std::process::Child, std::path::PathBuf) {
    let sock = dir.join("agent.sock");
    let child = Command::new(env!("CARGO_BIN_EXE_ofs-agent"))
        .args(["serve", "--socket", sock.to_str().unwrap()])
        .env("ORANGEFS_AGENT_STATE", dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..50 {
        if sock.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    (child, sock)
}

fn call(sock: &std::path::Path, body: &str) -> serde_json::Value {
    let mut stream = UnixStream::connect(sock).expect("connect");
    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    writeln!(stream, "{body}").unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

#[test]
fn silent_and_malformed_callers_do_not_block_or_stop_the_agent() {
    let dir = tempfile::tempdir().unwrap();
    let (mut child, sock) = start_agent(dir.path());
    // A caller that connects and never writes.
    let _silent = UnixStream::connect(&sock).unwrap();
    let start = std::time::Instant::now();
    let v = call(&sock, r#"{"jsonrpc":"2.0","id":1,"method":"status.get","params":{}}"#);
    assert!(v.get("result").is_some(), "{v}");
    assert!(start.elapsed() < Duration::from_secs(2), "blocked by a silent caller");
    // Malformed JSON gets an error and the agent keeps serving.
    let bad = call(&sock, "{not json");
    assert_eq!(bad["error"]["code"], -32700, "{bad}");
    let v = call(&sock, r#"{"jsonrpc":"2.0","id":2,"method":"join.pending","params":{}}"#);
    assert!(v["result"]["url"].is_null(), "{v}");
    assert!(child.try_wait().unwrap().is_none(), "agent exited");
    let _ = child.kill();
}

#[test]
fn per_caller_limit_refuses_extra_concurrent_requests() {
    let dir = tempfile::tempdir().unwrap();
    let (mut child, sock) = start_agent(dir.path());
    // Two silent connections hold this uid's two slots until the read deadline.
    let _a = UnixStream::connect(&sock).unwrap();
    let _b = UnixStream::connect(&sock).unwrap();
    thread::sleep(Duration::from_millis(200));
    let v = call(&sock, r#"{"jsonrpc":"2.0","id":1,"method":"status.get","params":{}}"#);
    assert_eq!(v["error"]["code"], -32002, "{v}");
    drop(_a);
    drop(_b);
    // Slots free once the silent connections close.
    let mut ok = false;
    for _ in 0..30 {
        thread::sleep(Duration::from_millis(100));
        let v = call(&sock, r#"{"jsonrpc":"2.0","id":2,"method":"status.get","params":{}}"#);
        if v.get("result").is_some() {
            ok = true;
            break;
        }
    }
    assert!(ok, "slots were not released");
    let _ = child.kill();
}

#[test]
fn admin_methods_require_an_administrator() {
    let dir = tempfile::tempdir().unwrap();
    let (mut child, sock) = start_agent(dir.path());
    let v = call(&sock, r#"{"jsonrpc":"2.0","id":1,"method":"admin.users","params":{}}"#);
    // The test runs unprivileged unless it is root.
    let is_root = unsafe { libc::geteuid() } == 0;
    if is_root {
        assert!(v.get("result").is_some(), "{v}");
    } else {
        assert!(v["error"]["message"].as_str().unwrap().contains("administrator"), "{v}");
        let v = call(&sock, r#"{"jsonrpc":"2.0","id":2,"method":"admin.leave","params":{"user":"x"}}"#);
        assert!(v["error"]["message"].as_str().unwrap().contains("administrator"), "{v}");
    }
    let _ = child.kill();
}
