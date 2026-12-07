//! The worker profile as Seatbelt reads it (C1, H1, H6 of the 2026-12-07 audit): a worker writes its scope, the
//! temporary folders, the package caches and the coding CLIs' state, and nothing else; it cannot reach a daemon's
//! socket in the shared temporary folders, and cannot hand git another config. Skips where `sandbox-exec` cannot apply
//! a profile (inside another sandbox).

use std::path::Path;
use std::process::{Command, Stdio};

use sandbox_seatbelt::{chat, worker};

fn sandboxed(profile: &str, script: &str) -> bool {
    Command::new("/usr/bin/sandbox-exec")
        .args(["-p", profile, "/bin/sh", "-c", script])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

fn real(path: &Path) -> String {
    path.canonicalize().unwrap().to_string_lossy().into_owned()
}

/// The scope rules `worker-cli` emits for a step whose scope is `src/`.
fn scope(root: &str) -> Vec<String> {
    vec![format!("(deny file-write* (subpath {}))", chat::quote(root)), format!("(allow file-write* (subpath {}))", chat::quote(&format!("{root}/src")))]
}

#[test]
fn a_worker_writes_its_scope_temp_caches_and_cli_state_and_nothing_else() {
    if !chat::available() {
        return eprintln!("skipped: sandbox-exec cannot apply a profile here");
    }
    // A stand-in home outside the temporary folders (which a worker may write): inside the real one, as the chat
    // sandbox tests do.
    let home_dir = tempfile::Builder::new().prefix(".cordata-wc").tempdir_in(harness_security::env::var_home_text().unwrap()).unwrap();
    let home = real(home_dir.path());
    let root = format!("{home}/proj");
    let primary = format!("{home}/primary");
    for dir in ["proj/src", "primary", ".claude/projects", ".claude/hooks", ".cargo/registry", ".cargo/bin", ".local/bin", "Library/LaunchAgents", ".local/state/claude/locks"] {
        std::fs::create_dir_all(Path::new(&home).join(dir)).unwrap();
    }
    // A Claude worker: its dialect puts Claude Code's state rules before the scope (`worker-cli`'s `state_rules`).
    let profile = worker::profile(&home, &root, &[worker::claude_home_rules(&home), scope(&root)].concat(), None);
    let write = |path: &str| sandboxed(&profile, &format!("echo x > '{path}'"));
    // Any other worker: Claude's state is not its to write.
    let other = worker::profile(&home, &root, &scope(&root), None);
    for state in [".claude/projects/session.jsonl", ".claude.json", ".local/state/claude/locks/1.lock"] {
        assert!(!sandboxed(&other, &format!("echo x > '{home}/{state}'")), "a non-Claude worker must not write {state}");
    }
    let tmp = tempfile::tempdir().unwrap();
    for ok in [
        format!("{root}/src/lib.rs"),
        format!("{}/t", real(tmp.path())),
        format!("{home}/.cargo/registry/x"),
        format!("{home}/.cargo/.package-cache"),
        format!("{home}/.claude/projects/session.jsonl"),
        format!("{home}/.claude.json"),
        format!("{home}/.claude.json.backup"),
        format!("{home}/.local/state/claude/locks/1.lock"),
    ] {
        assert!(write(&ok), "a worker may write {ok}");
    }
    for refused in [
        format!("{root}/outside-scope.rs"),
        format!("{primary}/main.rs"),
        format!("{home}/.zshrc"),
        format!("{home}/x"),
        format!("{home}/Library/LaunchAgents/x.plist"),
        format!("{home}/.local/bin/agy"),
        format!("{home}/.cargo/bin/cargo-x"),
        format!("{home}/.claude/settings.json"),
        format!("{home}/.claude/settings.local.json"),
        format!("{home}/.claude/hooks/pre.sh"),
        format!("{home}/.claude/CLAUDE.md"),
        format!("{home}/.claude/statusline.sh"),
    ] {
        assert!(!write(&refused), "a worker must not write {refused}");
        assert!(!Path::new(&refused).exists(), "{refused} was created");
    }
}

#[test]
fn a_worker_cannot_hand_git_another_config() {
    if !chat::available() || Command::new("git").arg("--version").output().is_err() {
        return eprintln!("skipped: no sandbox-exec or git here");
    }
    let dir = tempfile::tempdir().unwrap();
    let root = real(dir.path());
    assert!(Command::new("git").args(["init", "-q"]).current_dir(&root).status().unwrap().success());
    std::fs::create_dir_all(format!("{root}/src/nested")).unwrap();
    // A scope that covers the whole tree, so only the git rules can refuse.
    let wide = vec![format!("(allow file-write* (subpath {}))", chat::quote(&root))];
    let profile = worker::profile("/nonexistent-home", &root, &wide, None);
    let run = |script: &str| sandboxed(&profile, &format!("cd '{root}' && {script}"));
    assert!(run("echo x > src/a.txt"), "the scope is writable");
    assert!(!run("echo /tmp/elsewhere > .git/commondir"), ".git/commondir points git at another config");
    assert!(!run("mv .git .git-away"), "the .git folder cannot be renamed away");
    assert!(!run("echo 'gitdir: /tmp/elsewhere' > src/nested/.git"), "nor a gitfile planted");
    assert!(!run("mkdir -p .git/worktrees/w && echo x > .git/worktrees/w/config.worktree"), "nor a worktree config");
    assert!(Path::new(&format!("{root}/.git/HEAD")).exists() && !Path::new(&format!("{root}/.git/commondir")).exists());
}

#[test]
fn a_worker_reaches_its_project_socket_but_not_a_daemon_in_the_temporary_folders() {
    if !chat::available() || !Path::new("/usr/bin/nc").exists() {
        return eprintln!("skipped: no sandbox-exec or nc here");
    }
    // Socket paths are capped at 104 bytes: short folders under /private/tmp.
    let project = tempfile::Builder::new().prefix("cwp").tempdir_in("/private/tmp").unwrap();
    let daemon = tempfile::Builder::new().prefix("cwd").tempdir_in("/private/tmp").unwrap();
    let (inside, away) = (project.path().join("s"), daemon.path().join("s"));
    let _listeners = (std::os::unix::net::UnixListener::bind(&inside).unwrap(), std::os::unix::net::UnixListener::bind(&away).unwrap());
    let root = real(project.path());
    let profile = worker::profile("/nonexistent-home", &root, &scope(&root), None);
    let reach = |path: &Path| sandboxed(&profile, &format!("echo hi | /usr/bin/nc -U -w1 '{}'", path.display()));
    assert!(reach(&inside), "a socket in the project");
    assert!(!reach(&away), "a daemon's socket elsewhere under /private/tmp (tmux's default server lives there)");
}
