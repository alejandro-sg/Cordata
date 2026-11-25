//! R2 gate: the SSH stdio transport, with a local program in `ssh`'s place. The far side gets a fixed argument vector
//! (no shell word from us), the `Hello` handshake runs first, events come back typed, a control command goes out, an
//! older peer is refused, and nothing but a plain host and plain words is ever passed.

use std::os::unix::fs::PermissionsExt as _;
use std::time::Duration;

use futures::{SinkExt as _, StreamExt as _};
use harness_protocol::{ControlCommand, Hello, PeerKind, Place, RunEventKind};
use remote_ssh::SshStdio;

/// A fake `ssh`: records its argv, says Hello as a runner, sends one event, then records the first line it reads.
fn fake_ssh(dir: &std::path::Path, hello: &Hello) -> std::path::PathBuf {
    let path = dir.join("fake-ssh");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{argv}'\nprintf '%s' '{hello}'\nprintf '%s\\n' '{{\"kind\":\"state\",\"run_id\":\"r-1\",\"state\":\"execute\"}}'\nIFS= read -r peer\nIFS= read -r line\nprintf '%s\\n' \"$line\" > '{got}'\n",
        argv = dir.join("argv").display(),
        hello = hello.to_ndjson_line(),
        got = dir.join("got").display(),
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn remote() -> Vec<String> {
    ["cordata-run", "attach", "r-1", "--json"].map(str::to_owned).to_vec()
}

fn laptop() -> Hello {
    Hello::new(PeerKind::Terminal, "laptop", [1; 16])
}

#[tokio::test]
async fn the_channel_says_hello_streams_events_and_carries_controls() {
    let dir = tempfile::tempdir().unwrap();
    let program = fake_ssh(dir.path(), &Hello::new(PeerKind::Runner, "box", [2; 16]));
    let transport = SshStdio::with_program(&program, vec!["-T".into()]).transport(laptop(), remote());
    let mut run = transport.connect_run(&Place::Remote { host: "box".into() }).await.expect("handshake");
    assert_eq!(transport.peer_hello().map(|h| h.peer), Some(PeerKind::Runner));
    let first = tokio::time::timeout(Duration::from_secs(5), run.events.next()).await.unwrap().unwrap();
    assert_eq!((first.kind, first.run_id.as_str()), (RunEventKind::State, "r-1"));
    run.control.send(ControlCommand::Pause { now: false, restore: false, by: "laptop".into() }).await.unwrap();
    let got = dir.path().join("got");
    for _ in 0..100 {
        if std::fs::read_to_string(&got).is_ok_and(|g| !g.trim().is_empty()) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(std::fs::read_to_string(&got).unwrap().contains("pause"), "the control command reached the far side");
    let argv = std::fs::read_to_string(dir.path().join("argv")).unwrap();
    assert_eq!(argv.lines().collect::<Vec<_>>(), ["-T", "box", "--", "cordata-run", "attach", "r-1", "--json"]);
}

#[tokio::test]
async fn an_older_peer_is_refused_at_hello() {
    let dir = tempfile::tempdir().unwrap();
    let old = Hello { schema_version: harness_protocol::SCHEMA_VERSION - 1, ..Hello::new(PeerKind::Runner, "box", [2; 16]) };
    let program = fake_ssh(dir.path(), &old);
    let transport = SshStdio::with_program(&program, vec![]).transport(laptop(), remote());
    let refused = transport.connect_run(&Place::Remote { host: "box".into() }).await;
    assert!(matches!(refused, Err(harness_orchestra::transport::TransportError::Handshake(_))));
}

#[tokio::test]
async fn only_a_plain_host_and_plain_words_are_passed() {
    let ssh = SshStdio::ssh();
    for host in ["-oProxyCommand=sh", "box;id", "", "box name"] {
        assert!(ssh.argv(&Place::Remote { host: host.into() }, &remote()).is_err(), "{host:?}");
    }
    for word in ["status;id", "$(id)", "`id`", "a b", "x|sh", "x\ny", "x'y", ""] {
        assert!(ssh.argv(&Place::Remote { host: "box".into() }, &[word.to_owned()]).is_err(), "{word:?}");
    }
    assert!(ssh.argv(&Place::Local, &remote()).is_err(), "a local run uses a pipe, not ssh");
    assert_eq!(ssh.argv(&Place::Remote { host: "box.tailnet-1.ts.net".into() }, &remote()).unwrap()[..4], ["-T", "-o", "BatchMode=yes", "box.tailnet-1.ts.net"]);
}
