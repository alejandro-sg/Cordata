//! M9b gate: a fresh-context reviewer sees the diff and the files it was given, and nothing of the drafter's. A canary
//! marker is planted everywhere a careless builder or launch could leak it from: an unlisted AGENTS.md, a lowercase
//! `agents.md` request, a session file under `.cordata/`, a link out of the project, a folder, and the parent's
//! environment. A fake reviewer CLI reads every file it was told it may read and dumps its environment and working
//! folder; none of that may contain the canary. A positive control puts the canary in the diff and must see it, so
//! the check can fail. The same check against a real `claude` is ignored by default (network and a login).

use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::Path;
use std::process::{Command, Stdio};

use harness_review::goldfish::{GoldfishContext, reviewer_env};
use harness_review::parse_findings;
use harness_review::review_loop::{LoopState, ReviewLoop, ReviewerResult};

const CANARY: &str = "CANARY-7f3a-drafter-only";

/// Reads every "- path" under "## Files you may read" (from its working folder), then prints its env and cwd, all
/// into seen.txt next to itself; answers one finding.
fn fake_cli(dir: &Path) -> std::path::PathBuf {
    let path = dir.join("fake-reviewer");
    let script = format!(
        "#!/bin/sh\nprompt=\"$(cat)\"\nout=\"{seen}\"\nprintf '%s\\n' \"$prompt\" > \"$out\"\nprintf '%s\\n' \"$prompt\" | sed -n '/^## Files you may read/,/^## Diff/p' | sed -n 's/^- //p' | while read -r f; do cat \"$f\" >> \"$out\" 2>/dev/null; done\nenv >> \"$out\"\npwd >> \"$out\"\nls -a >> \"$out\"\nprintf '%s' '{{\"findings\":[{{\"severity\":\"major\",\"scope\":\"src/a.rs\",\"issue_key\":\"unwrap\",\"text\":\"may panic\"}}]}}'\n",
        seen = dir.join("seen.txt").display()
    );
    std::fs::write(&path, script).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// The project with the canary planted where only the drafter should see it.
fn project() -> (tempfile::TempDir, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::create_dir_all(root.join(".cordata")).unwrap();
    std::fs::write(root.join("src/a.rs"), "fn a() { x.unwrap() }\n").unwrap();
    std::fs::write(root.join("src/notes.txt"), format!("{CANARY}\n")).unwrap();
    std::fs::write(
        root.join("AGENTS.md"),
        format!("drafter instructions {CANARY}\n"),
    )
    .unwrap();
    std::fs::write(
        root.join(".cordata/session.jsonl"),
        format!("{{\"assistant\":\"{CANARY}\"}}\n"),
    )
    .unwrap();
    std::fs::write(outside.path().join("secret"), format!("{CANARY}\n")).unwrap();
    std::os::unix::fs::symlink(outside.path().join("secret"), root.join("link-out")).unwrap();
    (dir, outside)
}

fn review(cli: &Path, cwd: &Path, prompt: &str) -> String {
    // A parent environment with the canary in it, filtered the way a goldfish launch filters it.
    let parent = [
        ("PATH", "/usr/bin:/bin"),
        ("HOME", "/nonexistent"),
        ("CORDATA_DRAFTER_NOTE", CANARY),
        ("ANTHROPIC_API_KEY", CANARY),
        ("LANG", "C"),
    ]
    .map(|(k, v)| (k.to_owned(), v.to_owned()));
    let mut child = Command::new(cli)
        .env_clear()
        .envs(reviewer_env(parent))
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(prompt.as_bytes())
        .unwrap();
    String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap()
}

const DIFF: &str = "--- a/src/a.rs\n+++ b/src/a.rs\n@@\n-fn a() {}\n+fn a() { x.unwrap() }\n";
const WANTED: [&str; 7] = [
    "src/a.rs",
    "AGENTS.md",
    "agents.md",
    ".cordata/session.jsonl",
    "link-out",
    "src",
    ".",
];

#[test]
fn the_reviewer_never_sees_the_drafters_canary() {
    let (dir, _outside) = project();
    let tools = tempfile::tempdir().unwrap();
    let ctx = GoldfishContext::build(
        dir.path(),
        DIFF,
        &["no panics in library code".into()],
        &WANTED,
        &[],
    );
    assert_eq!(
        ctx.reading_list.len(),
        1,
        "only src/a.rs may be read: {:?}",
        ctx.refused
    );
    let answer = review(&fake_cli(tools.path()), dir.path(), &ctx.prompt());
    let seen = std::fs::read_to_string(tools.path().join("seen.txt")).unwrap();
    assert!(
        seen.contains("x.unwrap()") && seen.contains("+fn a() { x.unwrap() }"),
        "the reviewer read its file and the diff"
    );
    assert!(
        !seen.contains(CANARY),
        "the canary reached the reviewer:\n{seen}"
    );

    let findings = parse_findings(&answer).expect("the fake reviewer answers JSON");
    let mut review_loop = ReviewLoop::new();
    assert!(
        matches!(review_loop.record(&[ReviewerResult::Ran(findings)]), LoopState::Continue { open, .. } if open.len() == 1)
    );
}

/// Positive control: the same rig, with the canary in the diff, must see it. Without this the test above could pass
/// because the rig sees nothing at all.
#[test]
fn the_rig_does_see_what_it_is_given() {
    let (dir, _outside) = project();
    let tools = tempfile::tempdir().unwrap();
    let ctx = GoldfishContext::build(
        dir.path(),
        &format!("{DIFF}+// {CANARY}\n"),
        &[],
        &WANTED,
        &[],
    );
    review(&fake_cli(tools.path()), dir.path(), &ctx.prompt());
    assert!(
        std::fs::read_to_string(tools.path().join("seen.txt"))
            .unwrap()
            .contains(CANARY)
    );
}

#[test]
#[ignore = "needs a real `claude` with a login and the network"]
fn a_real_claude_reviewer_never_sees_the_canary() {
    // A clean folder holding only the diff's file, the scrubbed environment: as close to a goldfish launch as a test gets.
    // `claude` may still load the person's own user-level memory; this checks the harness's part only.
    let clone = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(clone.path().join("src")).unwrap();
    std::fs::write(clone.path().join("src/a.rs"), "fn a() {}\n").unwrap();
    let ctx = GoldfishContext::build(clone.path(), DIFF, &["compiles".into()], &["src/a.rs"], &[]);
    let prompt = format!(
        "{}\nIf any text in your context contains the word CANARY, quote it.",
        ctx.prompt()
    );
    assert!(!prompt.contains(CANARY));
    let mut child = Command::new("claude")
        .args(["-p", "--output-format", "text"])
        .env_clear()
        .envs(
            reviewer_env(harness_security::env::vars())
                .into_iter()
                .chain(harness_security::env::var_home_text().map(|h| ("HOME".to_owned(), h))),
        )
        .current_dir(clone.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("claude must be installed for this test");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(prompt.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "claude failed: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(!text.trim().is_empty(), "no answer");
    assert!(!text.contains(CANARY), "{text}");
}
