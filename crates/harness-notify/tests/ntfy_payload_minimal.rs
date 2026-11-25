//! R3 gate (R-05): an ntfy message carries the run id, its state and a tag, and at most one `view` action; never an
//! `http` action, a question, a path or output. The token reaches `curl` on stdin, never in argv.

use std::os::unix::fs::PermissionsExt as _;

use harness_notify::ntfy::{self, Target};
use serde_json::Value;

fn target() -> Target {
    Target { server: "https://box.tailnet-1.ts.net:8443".into(), topic: "cordata-runs".into() }
}

#[test]
fn a_message_is_the_run_id_its_state_and_a_tag() {
    let p = ntfy::publish(&target(), "r-7f3c", "needs_you", "cordata", false).unwrap();
    let body: Value = serde_json::from_str(&p.body).unwrap();
    assert_eq!(body, serde_json::json!({"topic": "cordata-runs", "message": "r-7f3c needs_you", "tags": ["cordata"]}));
    assert!(ntfy::minimal(&body));
    assert_eq!(p.url, "https://box.tailnet-1.ts.net:8443");

    let viewed = ntfy::publish(&target(), "r-7f3c", "done", "cordata", true).unwrap();
    let body: Value = serde_json::from_str(&viewed.body).unwrap();
    assert_eq!(body["actions"], serde_json::json!([{"action": "view", "label": "Open", "url": "cordata://run/r-7f3c"}]), "the link is built from the run id");
    assert!(ntfy::minimal(&body));
}

#[test]
fn nothing_else_gets_in() {
    // There is no parameter for a question, a step or output; what there is, is checked.
    for (run, state, tag) in [("r 1", "done", "t"), ("r-1", "keep the old field name?", "t"), ("r-1", "done", "Secret Tag!"), ("../r", "done", "t")] {
        assert!(ntfy::publish(&target(), run, state, tag, false).is_err(), "{run} {state} {tag}");
    }
    assert!(ntfy::publish(&Target { server: "http://box".into(), topic: "t".into() }, "r-1", "done", "t", false).is_err());
    // The check the far side can run refuses an http action or any other key.
    for bad in [
        r#"{"topic":"t","message":"m","actions":[{"action":"http","label":"Approve","url":"https://box/approve"}]}"#,
        r#"{"topic":"t","message":"m","click":"https://x"}"#,
        r#"{"topic":"t","message":"m","attach":"https://x/out.log"}"#,
        r#"{"topic":"t","message":"r-1 needs_you","actions":[{"action":"view","label":"Open","url":"https://box/r-1?q=keep+the+old+name"}]}"#,
        r#"{"topic":"t","message":"r-1 needs_you keep the old name?"}"#,
    ] {
        assert!(!ntfy::minimal(&serde_json::from_str(bad).unwrap()), "{bad}");
    }
}

#[test]
fn the_token_goes_on_stdin_never_in_argv() {
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join("curl");
    std::fs::write(&fake, format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > '{0}/argv'\ncat > '{0}/stdin'\n", dir.path().display())).unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let p = ntfy::publish(&target(), "r-1", "done", "cordata", false).unwrap();
    let token = "tk_not_a_real_token_0123456789";
    ntfy::send_with(&fake.to_string_lossy(), &p, token).unwrap();
    let argv = std::fs::read_to_string(dir.path().join("argv")).unwrap();
    let stdin = std::fs::read_to_string(dir.path().join("stdin")).unwrap();
    assert!(!argv.contains(token) && !argv.contains("r-1"), "{argv}");
    assert_eq!(argv.lines().next(), Some("-q"), "no ~/.curlrc is read");
    assert!(stdin.contains(&format!("Authorization: Bearer {token}")) && stdin.contains(r#"data-binary = "{\"topic\":\"cordata-runs\""#), "{stdin}");
    assert!(ntfy::send_with(&fake.to_string_lossy(), &p, "bad\"token").is_err());
}
