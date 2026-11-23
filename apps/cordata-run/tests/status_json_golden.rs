//! `cordata-run status --json` and `show <id> --json` keep their exact bytes (harness RFC M1b: the protocol types must
//! not change what front ends read). A fixed run and handoff are written to a fresh ledger, the real binary prints them,
//! and the output is compared with `tests/golden/`. `UPDATE_GOLDEN=1` re-records after an intended change.
//!
//! Two fields are normalised before comparing, because they were never stable: `ts` (the time `status` ran) and the
//! order of the keys of a run's `workers` map (a `HashMap`, so its order changes from one process to the next).

use std::path::{Path, PathBuf};
use std::process::Command;

use harness_orchestra::HandoffStore;
use harness_store::RunStore;
use serde_json::{Value, json};
use store_sqlite::SqliteStore;

fn record() -> Value {
    json!({
        "run_id": "run-golden",
        "goal": "write the golden files",
        "cwd": "/p/golden",
        "state": "paused",
        "task_class": "code",
        "plan": {"plan_id": "p1", "goal": "write the golden files", "acceptance_criteria": [], "assumptions": [],
                 "steps": [
                     {"step_id": "s1", "name": "write a", "description": "write a", "file_scope": ["a.txt"], "status": "completed", "attempts": 1},
                     {"step_id": "s2", "name": "ask", "description": "ask first", "file_scope": ["b.txt"], "status": "blocked",
                      "blocked_reason": "asks: which format should b use?", "attempts": 1}
                 ]},
        "drift_retries": 1,
        "replans": 0,
        "reason": "a worker asked",
        "usage": [{"role": "executor", "worker": "claude_code", "calls": 2, "tokens_in": 1200, "tokens_out": 300, "cost_usd": 0.0123}],
        "handoffs": ["h-golden"],
        "history": [{"ts": 1_700_000_000.0, "state": "plan"}, {"ts": 1_700_000_100.0, "state": "paused"}],
        "created": 1_700_000_000.0,
        "updated": 1_700_000_100.0,
    })
}

fn handoff() -> Value {
    json!({
        "handoff_id": "h-golden", "session_id": "run-golden", "timestamp": 1_700_000_050.0, "reason": "usage_low",
        "plan_id": "p1", "step_index": 1, "step_id": "s2", "step_status": "pending", "checkpoint_hash": null,
        "from_worker": "claude_code", "to_worker": "antigravity",
    })
}

fn cordata_run(home: &Path, args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_cordata-run"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home.parent().unwrap())
        .env("CORDATA_HOME", home)
        .current_dir(home.parent().unwrap().join("work"))
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}

/// `ts` set to 0 and `workers` keys sorted, re-printed the way the binary prints (pretty, preserve order).
fn normalised(text: &str) -> String {
    let mut value: Value = serde_json::from_str(text).unwrap();
    if let Some(ts) = value.get_mut("ts") {
        *ts = json!(0);
    }
    if let Some(Value::Object(workers)) = value.get_mut("workers") {
        workers.sort_keys();
    }
    format!("{}\n", serde_json::to_string_pretty(&value).unwrap())
}

fn check(name: &str, text: &str) {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden").join(name);
    let got = normalised(text);
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, &got).unwrap();
        return;
    }
    let want = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e} (record with UPDATE_GOLDEN=1)", path.display()));
    assert_eq!(got, want, "{name} changed; re-record with UPDATE_GOLDEN=1 only if the change is intended");
}

#[test]
fn status_and_show_json_keep_their_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(dir.path().join("work")).unwrap();
    {
        let store = SqliteStore::open(&home.join("state.db")).unwrap();
        store.save_run("run-golden", &record(), None).unwrap();
        store.save_handoff(&handoff()).unwrap();
    }
    check("status.json", &cordata_run(&home, &["status", "--json"]));
    check("show.json", &cordata_run(&home, &["show", "run-golden", "--json"]));
}
