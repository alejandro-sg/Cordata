//! The generated Seatbelt profiles are byte-identical to what the two builders produced before they moved here
//! (harness RFC M2b). The files in `tests/golden/` were recorded by the old code (commit 5f9f4b1).
//!
//! Worker profiles: the scope rules are the orchestrator's (it owns what a scope entry means; its own test pins
//! them), so each worker golden is rebuilt here from its own scope lines and must come out whole and unchanged.

use std::path::{Path, PathBuf};

use sandbox_seatbelt::{chat, worker};

fn golden(name: &str) -> String {
    std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/golden").join(name)).unwrap()
}

#[test]
fn chat_profiles_keep_their_bytes() {
    let writable = [PathBuf::from("/nonexistent/golden/extra")];
    let project = Path::new("/nonexistent/golden/project");
    assert_eq!(chat::profile("/Users/golden", &chat::Confinement { project, network: false, writable: &writable }), golden("chat-offline.sb"));
    assert_eq!(chat::profile("/Users/golden", &chat::Confinement { project, network: true, writable: &[] }), golden("chat-online.sb"));
}

#[test]
fn worker_profiles_keep_their_bytes() {
    let root = "/nonexistent/golden/project";
    for (name, bus) in [("worker-bus.sb", Some("/Users/golden/.cordata/bus/run-1.sock")), ("worker-readonly.sb", None)] {
        let want = golden(name);
        let lines: Vec<&str> = want.lines().collect();
        // The scope rules sit between `(allow default)` and the first denial.
        let end = lines.iter().position(|l| *l == sandbox_seatbelt::DOTENV_DENY).unwrap();
        let scope: Vec<String> = lines[2..end].iter().map(|l| (*l).to_owned()).collect();
        assert!(!scope.is_empty(), "{name}: a worker profile always denies writes to its root first");
        assert_eq!(worker::profile("/Users/golden", root, &scope, bus), want, "{name}");
    }
    assert_eq!(worker::agy_home_rules("/Users/golden").join("\n") + "\n", golden("worker-agy.sb"));
}

/// With the default home there is nothing extra: the goldens above are what a process applies.
#[test]
fn the_default_home_adds_no_rules() {
    if harness_security::env::var_cordata_home().is_some() {
        return eprintln!("skipped: CORDATA_HOME is set for this test run");
    }
    assert!(chat::relocated_home_rules().is_empty());
}
