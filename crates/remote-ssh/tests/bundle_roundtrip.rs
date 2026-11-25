//! R2 gate: code goes to the box as a bundle with a WIP snapshot of tracked edits (untracked files stay and are
//! listed; a tracked secret refuses the bundle), comes into a bare mirror, an agent's commit on top is published as
//! `refs/cordata/runs/<id>`, and it comes back into the laptop's branch `cordata/<id>`. The person's branch, index
//! and working tree are never touched. Skips when git is absent.

use std::path::Path;
use std::process::Command;

use remote_ssh::bundle::{self, SyncError};

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git").arg("-C").arg(dir).args(["-c", "user.name=T", "-c", "user.email=t@t", "-c", "commit.gpgsign=false", "-c", "init.defaultBranch=main"]).args(args).env("GIT_CONFIG_NOSYSTEM", "1").output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn has_git() -> bool {
    Command::new("git").arg("--version").output().is_ok_and(|o| o.status.success())
}

fn laptop_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let r = dir.path();
    git(r, &["init", "-q"]);
    std::fs::write(r.join("a.txt"), "one\n").unwrap();
    std::fs::write(r.join(".env.example"), "KEY=\n").unwrap();
    git(r, &["add", "."]);
    git(r, &["commit", "-q", "-m", "first"]);
    std::fs::write(r.join("b.txt"), "two\n").unwrap();
    git(r, &["add", "b.txt"]);
    git(r, &["commit", "-q", "-m", "second"]);
    dir
}

#[test]
fn bundle_in_refs_out_round_trip() {
    if !has_git() {
        return eprintln!("skipped: no git");
    }
    let laptop = laptop_repo();
    let l = laptop.path();
    // A staged rename is the old path gone and the new one there.
    git(l, &["mv", "b.txt", "renamed.txt"]);
    // A tracked edit rides as the WIP snapshot; an untracked secret and an untracked note stay here.
    std::fs::write(l.join("a.txt"), "one, edited\n").unwrap();
    std::fs::write(l.join(".env"), "API_KEY=sk-not-real\n").unwrap();
    std::fs::write(l.join("notes.txt"), "mine\n").unwrap();
    let (branch, index, status) = (git(l, &["rev-parse", "HEAD"]), git(l, &["ls-files", "-s"]), git(l, &["status", "--porcelain"]));

    let sent = bundle::create(l, None).unwrap();
    assert_eq!(sent.head, branch);
    let snapshot = sent.snapshot.clone().expect("a tracked edit makes a snapshot");
    assert_eq!(sent.left_behind, [".env", "notes.txt"]);
    assert_eq!((git(l, &["rev-parse", "HEAD"]), git(l, &["ls-files", "-s"]), git(l, &["status", "--porcelain"])), (branch.clone(), index, status), "nothing of the person's changed");
    assert!(git(l, &["for-each-ref", "refs/cordata"]).is_empty(), "no ref left behind");

    // The box: a bare mirror, one worktree per run, an agent's commit on top.
    let boxdir = tempfile::tempdir().unwrap();
    let mirror = boxdir.path().join("mirror.git");
    let came_in = bundle::receive(&mirror, &sent.bytes, "r-1").unwrap();
    assert_eq!(came_in, snapshot);
    let work = boxdir.path().join("work-r-1");
    git(&mirror, &["worktree", "add", "-q", &work.to_string_lossy(), "refs/cordata/in/r-1"]);
    assert_eq!(std::fs::read_to_string(work.join("a.txt")).unwrap(), "one, edited\n", "the snapshot carried the edit");
    assert!(!work.join(".env").exists() && !work.join("notes.txt").exists(), "untracked files never left the laptop");
    assert!(work.join("renamed.txt").exists() && !work.join("b.txt").exists(), "a rename is not a copy");
    std::fs::write(work.join("c.txt"), "agent\n").unwrap();
    git(&work, &["add", "c.txt"]);
    git(&work, &["commit", "-q", "-m", "agent work"]);
    let result = git(&work, &["rev-parse", "HEAD"]);

    // Only a commit on top of what came in is published.
    let unrelated = {
        let other = laptop_repo();
        std::fs::write(other.path().join("z.txt"), "z").unwrap();
        git(other.path(), &["add", "z.txt"]);
        git(other.path(), &["commit", "-q", "-m", "elsewhere"]);
        let b = bundle::create(other.path(), None).unwrap();
        bundle::receive(&mirror, &b.bytes, "r-2").unwrap()
    };
    assert!(matches!(bundle::publish(&mirror, "r-1", &unrelated), Err(SyncError::NotOnTop(_))));
    bundle::publish(&mirror, "r-1", &result).unwrap();

    // Back on the laptop, into its own branch.
    let pulled = bundle::pull(&mirror, "r-1").unwrap();
    let fetched = bundle::fetch(l, &pulled, "r-1").unwrap();
    assert_eq!(fetched, result);
    assert_eq!(git(l, &["show", "cordata/r-1:c.txt"]), "agent");
    assert_eq!(git(l, &["rev-parse", "HEAD"]), branch, "the person's branch is where it was");
    assert!(bundle::receive(&mirror, &sent.bytes, "../escape").is_err());
}

#[test]
fn a_tracked_secret_refuses_the_bundle() {
    if !has_git() {
        return eprintln!("skipped: no git");
    }
    // Once committed, then untracked: still in the history the bundle would carry.
    let gone = laptop_repo();
    std::fs::write(gone.path().join(".env"), "API_KEY=x").unwrap();
    git(gone.path(), &["add", "-f", ".env"]);
    git(gone.path(), &["commit", "-q", "-m", "oops"]);
    git(gone.path(), &["rm", "-q", "--cached", ".env"]);
    git(gone.path(), &["commit", "-q", "-m", "untrack"]);
    assert!(matches!(bundle::create(gone.path(), None), Err(SyncError::SecretTracked(p)) if p == ".env"));
    assert!(git(gone.path(), &["for-each-ref", "refs/cordata"]).is_empty());
    // A name git would quote.
    let quoted = laptop_repo();
    std::fs::create_dir_all(quoted.path().join("café")).unwrap();
    std::fs::write(quoted.path().join("café/x.pem"), "k").unwrap();
    git(quoted.path(), &["add", "."]);
    git(quoted.path(), &["commit", "-q", "-m", "key"]);
    assert!(matches!(bundle::create(quoted.path(), None), Err(SyncError::SecretTracked(p)) if p == "café/x.pem"));
    let laptop = laptop_repo();
    std::fs::write(laptop.path().join("deploy.pem"), "-----BEGIN-----").unwrap();
    git(laptop.path(), &["add", "deploy.pem"]);
    git(laptop.path(), &["commit", "-q", "-m", "oops"]);
    assert!(matches!(bundle::create(laptop.path(), None), Err(SyncError::SecretTracked(p)) if p == "deploy.pem"));
    assert!(!bundle::secret_shaped(".env.example") && bundle::secret_shaped("prod.tfvars") && bundle::secret_shaped("keys/id_ed25519"));
}

#[test]
fn units_restart_as_resume_and_notify() {
    let unit = remote_ssh::units::run_unit("/opt/cordata/bin/cordata-run");
    for line in ["Type=notify", "ExecStart=/opt/cordata/bin/cordata-run resume %i --foreground", "Restart=on-failure", "WatchdogSec=60", "WantedBy=cordata-remote.target"] {
        assert!(unit.lines().any(|l| l == line), "{line}");
    }
    assert!(remote_ssh::units::target().contains("WantedBy=default.target"));
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("notify.sock");
    let listener = std::os::unix::net::UnixDatagram::bind(&sock).unwrap();
    remote_ssh::notify::ready(&sock.to_string_lossy()).unwrap();
    remote_ssh::notify::alive(&sock.to_string_lossy()).unwrap();
    let mut buf = [0u8; 64];
    let n = listener.recv(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"READY=1");
    let n = listener.recv(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"WATCHDOG=1");

    use remote_ssh::lifecycle::{AfterRestart, after_restart};
    assert_eq!(after_restart("execute", &["model"], &[]), AfterRestart::AwaitSecrets(vec!["model".into()]));
    assert_eq!(after_restart("execute", &["model"], &["model"]), AfterRestart::Resume);
    assert_eq!(after_restart("done", &["model"], &[]), AfterRestart::Ended);
}
