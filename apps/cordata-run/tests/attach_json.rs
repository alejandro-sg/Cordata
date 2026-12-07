//! `cordata-run attach RUN --json` on the real binary (M7 review): nothing streams before the peer's Hello, a
//! mismatched or missing Hello is refused, and the command returns even while the peer keeps stdin open.

use std::io::Write as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use harness_protocol::{Hello, PeerKind};

fn attach(home: &std::path::Path, hello: Option<String>, keep_stdin_open: bool) -> (Option<i32>, String, Duration) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cordata-run"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home.parent().unwrap())
        .env("CORDATA_HOME", home)
        .current_dir(home.parent().unwrap())
        .args(["attach", "run-none", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    if let Some(line) = hello {
        stdin.write_all(line.as_bytes()).unwrap();
        stdin.flush().unwrap();
    }
    let held = keep_stdin_open.then_some(stdin);
    let started = Instant::now();
    let out = child.wait_with_output().unwrap();
    drop(held);
    (out.status.code(), String::from_utf8_lossy(&out.stdout).into_owned(), started.elapsed())
}

#[test]
fn hello_is_required_and_attach_never_hangs_on_open_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let ours = Hello::new(PeerKind::Terminal, "test", [1; 16]).to_ndjson_line();

    // No Hello (stdin closed at once): refused, and only our own Hello was written.
    let (code, out, _) = attach(&home, None, false);
    assert_eq!(code, Some(1));
    assert_eq!(out.lines().count(), 1, "nothing but the runner's Hello: {out}");

    // Another schema version: refused.
    let mut old = Hello::new(PeerKind::Terminal, "test", [1; 16]);
    old.schema_version = 0;
    assert_eq!(attach(&home, Some(old.to_ndjson_line()), false).0, Some(1));

    // A good Hello for a run that does not exist: exit 2, promptly, although the peer keeps stdin open.
    let (code, _, took) = attach(&home, Some(ours), true);
    assert_eq!(code, Some(2));
    assert!(took < Duration::from_secs(8), "returned in {took:?}");
}
