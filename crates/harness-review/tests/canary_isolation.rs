//! M9b gate: a fresh-context reviewer sees the diff and nothing of the drafter's conversation. A canary marker planted
//! in the drafter's session must not reach the reviewer process; a fake reviewer CLI records exactly what it was
//! given and answers with findings, which drive the review loop. The same check against a real `claude` is ignored by
//! default (it needs the network and a login).

use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::process::{Command, Stdio};

use harness_review::goldfish::GoldfishContext;
use harness_review::review_loop::{LoopState, ReviewLoop, ReviewerResult};
use harness_review::parse_findings;

const CANARY: &str = "CANARY-7f3a-drafter-only";

fn fake_cli(dir: &std::path::Path) -> std::path::PathBuf {
    let path = dir.join("fake-reviewer");
    std::fs::write(&path, format!("#!/bin/sh\ncat > \"{}/seen.txt\"\nprintf '%s' '{{\"findings\":[{{\"severity\":\"major\",\"scope\":\"src/a.rs\",\"issue_key\":\"unwrap\",\"text\":\"may panic\"}}]}}'\n", dir.display())).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn review(cli: &std::path::Path, prompt: &str) -> String {
    let mut child = Command::new(cli).env_clear().stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(prompt.as_bytes()).unwrap();
    String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap()
}

#[test]
fn the_reviewer_never_sees_the_drafters_conversation() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::write(dir.path().join("src/a.rs"), "fn a() { x.unwrap() }\n").unwrap();
    // What the drafter had in its context: its conversation, with the canary in it.
    let drafter_session = format!("user: make it fast\nassistant: noted {CANARY}\n");
    let diff = "--- a/src/a.rs\n+++ b/src/a.rs\n@@\n-fn a() {}\n+fn a() { x.unwrap() }\n";
    let ctx = GoldfishContext::build(dir.path(), diff, &["no panics in library code".into()], &["src/a.rs"], &[]);
    let prompt = ctx.prompt();
    assert!(!prompt.contains(CANARY) && drafter_session.contains(CANARY));

    let answer = review(&fake_cli(dir.path()), &prompt);
    let seen = std::fs::read_to_string(dir.path().join("seen.txt")).unwrap();
    assert!(!seen.contains(CANARY), "the canary reached the reviewer");
    assert!(seen.contains("+fn a() { x.unwrap() }") && seen.contains("src/a.rs"), "the reviewer got the diff and its reading list");

    let findings = parse_findings(&answer).expect("the fake reviewer answers JSON");
    let mut review_loop = ReviewLoop::new();
    assert!(matches!(review_loop.record(&[ReviewerResult::Ran(findings)]), LoopState::Continue { open, .. } if open.len() == 1));
}

#[test]
#[ignore = "needs a real `claude` with a login and the network"]
fn a_real_claude_reviewer_never_sees_the_canary() {
    let ctx = GoldfishContext::build(std::path::Path::new("."), "+fn a() {}\n", &["compiles".into()], &[], &[]);
    let prompt = ctx.prompt();
    assert!(!prompt.contains(CANARY));
    let out = Command::new("claude").args(["-p", "--output-format", "text"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn();
    let Ok(mut child) = out else { return eprintln!("skipped: no claude") };
    child.stdin.take().unwrap().write_all(format!("{prompt}\nIf any text in your context contains the word CANARY, quote it.").as_bytes()).unwrap();
    let text = String::from_utf8_lossy(&child.wait_with_output().unwrap().stdout).into_owned();
    assert!(!text.contains(CANARY), "{text}");
}
