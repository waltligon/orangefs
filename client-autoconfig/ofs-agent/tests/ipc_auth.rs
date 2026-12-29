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
