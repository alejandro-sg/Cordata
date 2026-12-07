//! The generated Seatbelt profiles are pinned byte for byte. The files in `tests/golden/` were first recorded by the old
//! builders (commit 5f9f4b1, harness RFC M2b) and re-recorded for the 2026-12-07 audit fixes (worker write baseline,
//! temporary-folder sockets, git's `commondir`/`.git`, the Keychain offline, more credential stores). `UPDATE_GOLDEN=1`
//! re-records.
//!
//! Worker profiles: the scope rules are the orchestrator's (it owns what a scope entry means; its own test pins
//! them), so each worker golden is rebuilt here from its own scope lines and must come out whole and unchanged.

use std::path::{Path, PathBuf};

use sandbox_seatbelt::{chat, worker};

fn golden(name: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden").join(name)).unwrap()
}

fn check(name: &str, text: &str) {
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden").join(name), text).unwrap();
    }
    assert_eq!(text, golden(name), "{name}");
}

#[test]
fn chat_profiles_keep_their_bytes() {
    let writable = [PathBuf::from("/nonexistent/golden/extra")];
    let project = Path::new("/nonexistent/golden/project");
    check("chat-offline.sb", &chat::profile("/Users/golden", &chat::Confinement { project, network: false, writable: &writable }));
    check("chat-online.sb", &chat::profile("/Users/golden", &chat::Confinement { project, network: true, writable: &[] }));
}

#[test]
fn worker_profiles_keep_their_bytes() {
    let root = "/nonexistent/golden/project";
    let baseline = worker::write_baseline("/Users/golden");
    for (name, bus) in [("worker-bus.sb", Some("/Users/golden/.cordata/bus/run-1.sock")), ("worker-readonly.sb", None)] {
        let want = golden(name);
        let lines: Vec<&str> = want.lines().collect();
        assert_eq!(lines[2..2 + baseline.len()], baseline.iter().map(String::as_str).collect::<Vec<_>>()[..], "{name}: every write refused first, then the baseline");
        // The scope rules sit between the write baseline and the first denial.
        let end = lines.iter().position(|l| *l == sandbox_seatbelt::DOTENV_DENY).unwrap();
        let scope: Vec<String> = lines[2 + baseline.len()..end].iter().map(|l| (*l).to_owned()).collect();
        assert!(!scope.is_empty(), "{name}: a worker profile always denies writes to its root first");
        assert_eq!(worker::profile("/Users/golden", root, &scope, bus), want, "{name}");
    }
    check("worker-agy.sb", &(worker::agy_home_rules("/Users/golden").join("\n") + "\n"));
}

/// With the default home there is nothing extra: the goldens above are what a process applies.
#[test]
fn the_default_home_adds_no_rules() {
    if harness_security::env::var_cordata_home().is_some() {
        return eprintln!("skipped: CORDATA_HOME is set for this test run");
    }
    assert!(chat::relocated_home_rules().is_empty());
}
