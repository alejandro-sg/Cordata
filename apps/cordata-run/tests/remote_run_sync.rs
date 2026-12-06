//! R2: `cordata run --remote` and `cordata remote pull` with a fake `ssh`, as in remote-ssh's local pipe tests.
//! The laptop sends a goal line and a bundle to `receive-bundle RUN`; the box mirrors it, checks it out, saves a fresh
//! record and starts the run's unit; once the run settles the box publishes `refs/cordata/runs/RUN`, and `pull` (through
//! the real `serve-ssh` allowlist) fetches it into the laptop's branch `cordata/RUN`. No network, no credential.

use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

use cordata_run::remote_run::{self, Ssh};
use harness_store::RunStore as _;
use store_sqlite::SqliteStore;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=t", "-c", "user.email=t@t.invalid"]).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// A sandbox that forbids writing the repo skeleton (`git init` cannot make `.git/`) cannot run these.
fn can_init_git_repo() -> bool {
    let dir = tempfile::tempdir().unwrap();
    Command::new("git").arg("-C").arg(dir.path()).args(["init", "-q", "-b", "main"]).output().is_ok_and(|out| out.status.success())
}

fn script(path: &Path, body: &str) {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn a_run_goes_over_as_a_bundle_and_its_result_comes_back_as_a_branch() {
    if !can_init_git_repo() {
        return eprintln!("skipped: this sandbox cannot init a git repo");
    }
    let dir = tempfile::tempdir().unwrap();
    let laptop = dir.path().join("laptop");
    std::fs::create_dir_all(&laptop).unwrap();
    git(&laptop, &["init", "-q", "-b", "main"]);
    std::fs::write(laptop.join("a.txt"), "one\n").unwrap();
    git(&laptop, &["add", "a.txt"]);
    git(&laptop, &["commit", "-q", "-m", "first"]);
    std::fs::write(laptop.join("a.txt"), "one\ntwo (not committed yet)\n").unwrap();
    std::fs::write(laptop.join("scratch.txt"), "untracked").unwrap();

    // The receive half: a fake ssh that keeps what it was sent and answers with a commit.
    let (args_log, stdin_log) = (dir.path().join("args"), dir.path().join("stdin"));
    let capture = dir.path().join("ssh-capture");
    script(&capture, &format!("echo \"$@\" > '{}'\ncat > '{}'\necho deadbeef", args_log.display(), stdin_log.display()));
    let sent = remote_run::send(&Ssh { program: capture, options: vec!["-T".into()] }, "box", &laptop, "add a third line", "run-x").expect("sends");
    assert_eq!((sent.run.as_str(), sent.commit.as_str()), ("run-x", "deadbeef"));
    assert_eq!(sent.left_behind, ["scratch.txt"], "untracked files stay here and are named");
    assert_eq!(std::fs::read_to_string(&args_log).unwrap().trim(), "-T box -- receive-bundle run-x", "the goal never rides on the command line");
    let input = std::fs::read(&stdin_log).unwrap();
    assert!(input.starts_with(b"{\"goal\":\"add a third line\"}\n"), "{:?}", String::from_utf8_lossy(&input[..40.min(input.len())]));

    // The box: what receive-bundle does with that stdin.
    let home = dir.path().join("box");
    let store = SqliteStore::open(&home.join("state.db")).unwrap();
    let started = Mutex::new(Vec::new());
    let start = |run: &str| -> Result<(), String> {
        started.lock().unwrap().push(run.to_owned());
        Ok(())
    };
    let came_in = remote_run::receive(&home, &store, "run-x", &input, &start).expect("receives");
    assert_eq!(started.lock().unwrap().as_slice(), ["run-x"], "the run's unit is started");
    let tree = remote_run::worktree(&home, "run-x");
    assert_eq!(std::fs::read_to_string(tree.join("a.txt")).unwrap(), "one\ntwo (not committed yet)\n", "tracked edits came as the WIP snapshot");
    assert!(!tree.join("scratch.txt").exists());
    let record = store.load_run("run-x").expect("a fresh record for the unit to resume").record;
    assert_eq!((record["goal"].as_str(), record["cwd"].as_str()), (Some("add a third line"), Some(tree.to_str().unwrap())));
    assert!(remote_run::receive(&home, &store, "run-x", &input, &start).unwrap_err().contains("exists"), "a run id is taken once");
    assert!(remote_run::receive(&home, &store, "run-y", b"no header", &start).is_err());

    // A worker rewrote the worktree's `.git` to a folder of its own whose config runs a command: publishing ignores it.
    let evil = dir.path().join("evil");
    git(dir.path(), &["init", "-q", evil.to_str().unwrap()]);
    git(&evil, &["config", "core.fsmonitor", &format!("touch '{}'", dir.path().join("PWNED").display())]);
    let real_gitfile = std::fs::read_to_string(tree.join(".git")).unwrap();
    std::fs::write(tree.join(".git"), format!("gitdir: {}\n", evil.join(".git").display())).unwrap();
    // The run's work, then what the box does when it settles done.
    std::fs::write(tree.join("a.txt"), "one\ntwo (not committed yet)\nthree\n").unwrap();
    let published = remote_run::publish_result(&home, "run-x", "add a third line").unwrap().expect("a remote run publishes");
    assert_ne!(published, came_in);
    assert!(!dir.path().join("PWNED").exists(), "the worker's git config never ran");
    std::fs::write(tree.join(".git"), real_gitfile).unwrap();
    assert_eq!(remote_run::publish_result(&home, "not-remote", "g").unwrap(), None);

    // Pull through the real allowlist: the fake ssh drops its options and host and runs the login shell's `-c`.
    let boxed = dir.path().join("ssh-box");
    script(&boxed, &format!("while [ \"$1\" != \"--\" ]; do shift; done; shift\nCORDATA_HOME='{}' HOME='{}' exec '{}' -c \"$*\"", home.display(), dir.path().display(), env!("CARGO_BIN_EXE_cordata-run")));
    let pulled = remote_run::pull(&Ssh { program: boxed.clone(), options: vec!["-T".into()] }, "box", &laptop, "run-x").expect("pulls");
    assert_eq!(pulled, published);
    assert_eq!(git(&laptop, &["show", "cordata/run-x:a.txt"]), "one\ntwo (not committed yet)\nthree");
    assert_eq!(git(&laptop, &["rev-parse", "--abbrev-ref", "HEAD"]), "main", "the person's branch is untouched");
    assert!(remote_run::pull(&Ssh { program: boxed, options: vec![] }, "box", &laptop, "run-unknown").is_err());
}

#[test]
fn the_header_and_the_size_are_checked() {
    assert!(remote_run::split(b"{\"goal\": \"x\"}\nBUNDLE").is_ok());
    assert!(remote_run::split(b"{\"goal\": \"\"}\nB").is_err(), "an empty goal");
    assert!(remote_run::split(b"{\"goal\": \"x\", \"cwd\": \"/etc\"}\nB").is_err(), "nothing but the goal");
    assert!(remote_run::split(b"no newline at all").is_err());
    let big = vec![b'x'; remote_run::MAX_BUNDLE + 20 * 1024];
    assert!(remote_run::read_input(big.as_slice()).unwrap_err().contains("at most 100 MB"));
}

#[test]
fn a_run_whose_unit_will_not_start_leaves_nothing_open() {
    if !can_init_git_repo() {
        return eprintln!("skipped: this sandbox cannot init a git repo");
    }
    let dir = tempfile::tempdir().unwrap();
    let laptop = dir.path().join("laptop");
    std::fs::create_dir_all(&laptop).unwrap();
    git(&laptop, &["init", "-q", "-b", "main"]);
    std::fs::write(laptop.join("a.txt"), "one\n").unwrap();
    git(&laptop, &["add", "a.txt"]);
    git(&laptop, &["commit", "-q", "-m", "first"]);
    let bundle = remote_ssh::bundle::create(&laptop, None).unwrap();
    let mut input = b"{\"goal\":\"g\"}\n".to_vec();
    input.extend_from_slice(&bundle.bytes);

    let home = dir.path().join("box");
    let store = SqliteStore::open(&home.join("state.db")).unwrap();
    let refuse = |_: &str| -> Result<(), String> { Err("systemctl could not start it".into()) };
    assert!(remote_run::receive(&home, &store, "run-z", &input, &refuse).unwrap_err().contains("systemctl"));
    assert!(!remote_run::worktree(&home, "run-z").exists(), "no worktree left");
    let refs = Command::new("git").arg("--git-dir").arg(cordata_run::serve_ssh::mirror(&home)).args(["for-each-ref", "refs/cordata/"]).output().unwrap();
    assert!(String::from_utf8_lossy(&refs.stdout).trim().is_empty(), "no ref left: {}", String::from_utf8_lossy(&refs.stdout));
    let record = store.load_run("run-z").unwrap().record;
    assert_eq!(record["state"], "failed", "settled, so it is not an open run");
    assert_eq!(remote_run::publish_result(&home, "run-z", "g").unwrap(), None);
    assert!(remote_run::receive(&home, &store, "../escape", &input, &refuse).unwrap_err().contains("valid run id"));
    assert!(remote_run::send(&remote_run::Ssh::default(), "box", &laptop, "g", "../escape").unwrap_err().contains("valid run id"));
    assert!(remote_run::pull(&remote_run::Ssh::default(), "box", &laptop, "../escape").unwrap_err().contains("valid run id"));
}
