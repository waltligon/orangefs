//! Windows named-pipe behavior of the agent: squatting refusal, silent and
//! malformed callers, the per-caller limit, read deadlines and admin-only
//! methods. The pipe name is global, so this is one sequential test.
//! Run on Windows with `--test-threads=1`; set OFS_AGENT_EXE when the test
//! binary was built on another machine, and OFS_EXPECT_ADMIN=1 when elevated.
#![cfg(windows)]

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const PIPE: &str = r"\\.\pipe\orangefs-agent";
const ERROR_PIPE_BUSY: i32 = 231;

fn agent_exe() -> String {
    std::env::var("OFS_AGENT_EXE").unwrap_or_else(|_| env!("CARGO_BIN_EXE_ofs-agent").to_string())
}

fn start_agent(state: &Path, log: &str) -> Child {
    let err = File::create(state.parent().unwrap().join(log)).unwrap();
    Command::new(agent_exe())
        .arg("serve")
        .env("ORANGEFS_AGENT_STATE", state)
        .stdout(Stdio::null())
        .stderr(err)
        .spawn()
        .unwrap()
}

fn open_pipe(wait: Duration) -> Option<File> {
    let end = Instant::now() + wait;
    loop {
        match OpenOptions::new().read(true).write(true).open(PIPE) {
            Ok(f) => return Some(f),
            Err(e) if Instant::now() < end => {
                let _ = e.raw_os_error() == Some(ERROR_PIPE_BUSY);
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return None,
        }
    }
}

fn call(body: &str) -> serde_json::Value {
    let mut f = open_pipe(Duration::from_secs(5)).expect("pipe did not open");
    writeln!(f, "{body}").unwrap();
    let mut line = String::new();
    BufReader::new(f).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap_or_else(|e| panic!("bad reply {line:?}: {e}"))
}

const STATUS: &str = r#"{"jsonrpc":"2.0","id":1,"method":"status.get","params":{}}"#;

#[test]
fn named_pipe_behavior() {
    assert!(
        OpenOptions::new().read(true).write(true).open(PIPE).is_err(),
        "another agent already serves {PIPE}; stop it before this test"
    );
    let base = tempfile::tempdir().unwrap();
    let state = base.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    let mut agent = start_agent(&state, "agent-a.log");
    // Wait for the pipe, then a normal call.
    assert!(open_pipe(Duration::from_secs(10)).is_some(), "agent pipe never appeared");
    thread::sleep(Duration::from_millis(300));
    let v = call(STATUS);
    assert!(v.get("result").is_some(), "status: {v}");
    eprintln!("ok: status over the pipe");

    // Squatting: a second server for the same name must refuse to start.
    let mut second = start_agent(&state, "agent-b.log");
    let end = Instant::now() + Duration::from_secs(10);
    let code = loop {
        if let Some(s) = second.try_wait().unwrap() {
            break s.code();
        }
        if Instant::now() > end {
            let _ = second.kill();
            panic!("second agent kept running; FIRST_PIPE_INSTANCE not enforced");
        }
        thread::sleep(Duration::from_millis(100));
    };
    assert_ne!(code, Some(0), "second agent exited cleanly");
    let blog = std::fs::read_to_string(base.path().join("agent-b.log")).unwrap_or_default();
    assert!(blog.contains("another process may own"), "second agent log: {blog}");
    assert!(agent.try_wait().unwrap().is_none(), "first agent exited");
    eprintln!("ok: second server refused ({code:?})");

    // A silent caller does not block others.
    let silent = open_pipe(Duration::from_secs(5)).unwrap();
    let t = Instant::now();
    let v = call(STATUS);
    assert!(v.get("result").is_some(), "{v}");
    assert!(t.elapsed() < Duration::from_secs(2), "blocked by a silent caller: {:?}", t.elapsed());
    drop(silent);
    eprintln!("ok: silent caller did not block ({:?})", t.elapsed());

    // Malformed JSON gets -32700 and the agent keeps serving.
    let bad = call("{not json");
    assert_eq!(bad["error"]["code"], -32700, "{bad}");
    let v = call(r#"{"jsonrpc":"2.0","id":2,"method":"join.pending","params":{}}"#);
    assert!(v["result"]["url"].is_null(), "{v}");
    eprintln!("ok: malformed request answered -32700");

    // Per-caller limit: two silent connections hold this account's slots.
    let a = open_pipe(Duration::from_secs(5)).unwrap();
    let b = open_pipe(Duration::from_secs(5)).unwrap();
    thread::sleep(Duration::from_millis(300));
    let v = call(STATUS);
    assert_eq!(v["error"]["code"], -32002, "{v}");
    drop(a);
    drop(b);
    let mut ok = false;
    for _ in 0..40 {
        thread::sleep(Duration::from_millis(100));
        if call(STATUS).get("result").is_some() {
            ok = true;
            break;
        }
    }
    assert!(ok, "slots were not released after the callers closed");
    eprintln!("ok: per-caller limit and release");

    // Read deadline: connections that never send are closed by the server
    // after READ_TIMEOUT_MS (10 s) even though the clients keep them open.
    let held: Vec<File> = (0..2).map(|_| open_pipe(Duration::from_secs(5)).unwrap()).collect();
    let t = Instant::now();
    for mut f in held {
        let mut buf = [0u8; 64];
        let n = std::io::Read::read(&mut f, &mut buf).unwrap_or(0);
        assert_eq!(n, 0, "server sent data to a silent caller");
    }
    let waited = t.elapsed();
    assert!(waited >= Duration::from_secs(8) && waited < Duration::from_secs(20), "closed after {waited:?}");
    let v = call(STATUS);
    assert!(v.get("result").is_some(), "after read deadline: {v}");
    eprintln!("ok: silent connections closed by the server after {waited:?}");

    // Admin-only methods.
    let expect_admin = std::env::var("OFS_EXPECT_ADMIN").as_deref() == Ok("1");
    let v = call(r#"{"jsonrpc":"2.0","id":3,"method":"admin.users","params":{}}"#);
    if expect_admin {
        assert!(v.get("result").is_some(), "elevated admin.users: {v}");
    } else {
        assert!(v["error"]["message"].as_str().unwrap_or("").contains("administrator"), "{v}");
        let v = call(r#"{"jsonrpc":"2.0","id":4,"method":"admin.leave","params":{"user":"x"}}"#);
        assert!(v["error"]["message"].as_str().unwrap_or("").contains("administrator"), "{v}");
    }
    eprintln!("ok: admin methods (elevated={expect_admin})");

    assert!(agent.try_wait().unwrap().is_none(), "agent exited during the test");
    let _ = agent.kill();
    let _ = agent.wait();
}
