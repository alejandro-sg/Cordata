//! A worker run's whole profile under real Seatbelt (audit 2026-12-07, second round): its own `TMPDIR`, no write to a
//! sibling clone, another run's temporary folder or the project it was cloned from (R3), Claude's state for Claude's
//! workers only, and the vault as the one route out (H5). Skips where `sandbox-exec` cannot apply a profile.

use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};

use harness_orchestra::Role;
use harness_orchestra::worker::{ClonedFrom, TaskPacket};
use serde_json::json;
use worker_cli::cli::{Dialect, seatbelt_works};
use worker_cli::confine::{self, RunTmp};
use worker_cli::vault::{Egress, JsonPrefs, VaultEgress};
use worker_cli::{agy::AgyDialect, claude::ClaudeDialect};

fn direct() -> VaultEgress {
    VaultEgress::new(JsonPrefs(json!({"vault": {"allowDirect": true}})), HashMap::new())
}

fn real(path: &Path) -> String {
    path.canonicalize().unwrap().to_string_lossy().into_owned()
}

fn sandboxed(profile: &str, tmp: Option<&str>, script: &str) -> bool {
    let mut command = Command::new("/usr/bin/sandbox-exec");
    command.args(["-p", profile, "/bin/sh", "-c", script]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    if let Some(tmp) = tmp {
        command.env("TMPDIR", tmp);
    }
    command.status().unwrap().success()
}

fn task(root: &str, tmp: &Path) -> TaskPacket {
    let mut task = TaskPacket::new("t", Role::Execute, "p", root);
    task.file_scope = vec!["src/".into()];
    task.extensions.insert(RunTmp(tmp.to_path_buf()));
    task
}

fn profile(task: &TaskPacket, home: &str, dialect: &dyn Dialect, egress: &dyn Egress) -> String {
    confine::profile(task, &task.cwd, &task.writable_scope(), home, dialect, egress)
}

#[test]
fn a_clone_writes_its_scope_and_its_own_tmpdir_and_nothing_of_its_siblings_or_its_project() {
    if !seatbelt_works() {
        return eprintln!("skipped: sandbox-exec cannot apply a profile here");
    }
    let parent = tempfile::Builder::new().prefix("cwc").tempdir_in("/private/tmp").unwrap();
    let parent_path = real(parent.path());
    let (project, a, b) = (format!("{parent_path}/project"), format!("{parent_path}/cordata-sandbox-a"), format!("{parent_path}/cordata-sandbox-b"));
    for dir in [&project, &a, &b] {
        std::fs::create_dir_all(format!("{dir}/src")).unwrap();
    }
    std::fs::create_dir_all(format!("{project}/node_modules")).unwrap();
    // A link the clone kept into the project (an installed folder that could not be cloned).
    std::os::unix::fs::symlink(format!("{project}/node_modules"), format!("{a}/node_modules")).unwrap();
    let (tmp_a, tmp_b) = (sandbox_seatbelt::chat::PrivateTmp::new().unwrap(), sandbox_seatbelt::chat::PrivateTmp::new().unwrap());
    let mut worker_a = task(&a, tmp_a.path());
    worker_a.extensions.insert(ClonedFrom(project.clone().into()));
    let text = profile(&worker_a, "/nonexistent-home", &ClaudeDialect, &direct());
    let own_tmp = real(tmp_a.path());
    let write = |path: &str| sandboxed(&text, Some(&own_tmp), &format!("echo x > '{path}'"));
    for ok in [format!("{a}/src/lib.rs"), format!("{own_tmp}/t"), format!("{parent_path}/elsewhere.txt")] {
        assert!(write(&ok), "a worker may write {ok}");
    }
    for refused in [format!("{b}/src/lib.rs"), format!("{}/t", real(tmp_b.path())), format!("{project}/src/lib.rs"), format!("{a}/node_modules/planted.js"), format!("{a}/outside.rs")] {
        assert!(!write(&refused), "a worker must not write {refused}");
        assert!(!Path::new(&refused).exists(), "{refused} was created");
    }
    // Its own TMPDIR's sockets are reachable (a test's own server); another run's are not.
    if Path::new("/usr/bin/nc").exists() {
        let serve = |dir: &str| format!("/usr/bin/nc -lU '{dir}/s' >/dev/null & sleep 0.4; echo hi | /usr/bin/nc -U -w1 '{dir}/s'; s=$?; kill %1; exit $s");
        assert!(sandboxed(&text, Some(&own_tmp), &serve("$TMPDIR").replace('\'', "\"")), "a socket in the run's own TMPDIR");
        let other = std::os::unix::net::UnixListener::bind(tmp_b.path().join("s")).unwrap();
        assert!(!sandboxed(&text, Some(&own_tmp), &format!("echo hi | /usr/bin/nc -U -w1 '{}/s'", real(tmp_b.path()))), "another run's socket");
        drop(other);
    }
    assert_eq!(confine::tmp_env(&worker_a), [("TMPDIR".to_owned(), tmp_a.path().display().to_string()), ("CLAUDE_CODE_TMPDIR".to_owned(), tmp_a.path().display().to_string())]);
}

#[test]
fn only_claudes_workers_write_claudes_state() {
    if !seatbelt_works() {
        return eprintln!("skipped: sandbox-exec cannot apply a profile here");
    }
    // A stand-in home outside the temporary folders (which a worker may write).
    let home_dir = tempfile::Builder::new().prefix(".cordata-wcl").tempdir_in(harness_security::env::var_home_text().unwrap()).unwrap();
    let home = real(home_dir.path());
    for dir in ["proj/src", ".claude/projects", ".gemini/antigravity-cli"] {
        std::fs::create_dir_all(Path::new(&home).join(dir)).unwrap();
    }
    let tmp = sandbox_seatbelt::chat::PrivateTmp::new().unwrap();
    let worker = task(&format!("{home}/proj"), tmp.path());
    let claude = profile(&worker, &home, &ClaudeDialect, &direct());
    let agy = profile(&worker, &home, &AgyDialect, &direct());
    let write = |profile: &str, rel: &str| sandboxed(profile, None, &format!("echo x > '{home}/{rel}'"));
    for state in [".claude/projects/s.jsonl", ".claude.json"] {
        assert!(write(&claude, state), "claude keeps {state}");
        assert!(!write(&agy, state), "agy must not write claude's {state}");
    }
    assert!(!write(&claude, ".claude/.credentials.json"), "the credential file stays shut");
    assert!(!write(&claude, ".claude/settings.json"), "settings stay read-only");
    assert!(write(&agy, ".gemini/antigravity-cli/state"), "agy keeps its own folder");
    assert!(!write(&claude, ".gemini/antigravity-cli/state"), "claude must not write agy's");
    assert!(claude.contains("/Library/Keychains") && !agy.contains("/Library/Keychains"), "the Keychain files are claude's alone");
}

#[test]
fn through_the_vault_only_its_port_is_reachable() {
    if !seatbelt_works() || !Path::new("/usr/bin/nc").exists() {
        return eprintln!("skipped: no sandbox-exec or nc here");
    }
    let (vault, other) = (std::net::TcpListener::bind("127.0.0.1:0").unwrap(), std::net::TcpListener::bind("127.0.0.1:0").unwrap());
    let (vault_port, other_port) = (vault.local_addr().unwrap().port(), other.local_addr().unwrap().port());
    let egress = VaultEgress::new(JsonPrefs(json!({"vault": {"enabled": true, "addr": format!("http://127.0.0.1:{vault_port}")}})), HashMap::new());
    let dir = tempfile::tempdir().unwrap();
    let tmp = sandbox_seatbelt::chat::PrivateTmp::new().unwrap();
    let worker = task(&real(dir.path()), tmp.path());
    let text = profile(&worker, "/nonexistent-home", &ClaudeDialect, &egress);
    let reach = |port: u16| sandboxed(&text, None, &format!("/usr/bin/nc -z -w2 127.0.0.1 {port}"));
    assert!(reach(vault_port), "the vault's proxy");
    assert!(!reach(other_port), "any other route out, loopback included");
}
