//! M8c gate: `cordata-run board RUN --upto N --json` on the synthetic fixture run (`fixtures/board/`) keeps its exact
//! bytes, and a post's text ("[done] all good?") changes no state. `UPDATE_GOLDEN=1` re-records after an intended
//! change. `--upto` replays, so neither the clock nor a runner report enters the golden.

use std::path::{Path, PathBuf};
use std::process::Command;

use harness_store::RunStore;
use serde_json::{Value, json};
use store_sqlite::SqliteStore;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/board");

fn record() -> Value {
    let plan: Value = serde_json::from_str(&std::fs::read_to_string(format!("{FIXTURES}/plan.json")).unwrap()).unwrap();
    json!({
        "run_id": "r-board", "goal": plan["goal"], "cwd": "/p/board", "state": "execute", "task_class": "code",
        "plan": plan, "drift_retries": 0, "replans": 0, "usage": [], "handoffs": [], "history": [],
        "created": 1_700_000_000.0, "updated": 1_700_000_300.0,
    })
}

fn cordata_run(home: &Path, args: &[&str]) -> (bool, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_cordata-run"))
        .env_clear()
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .env("HOME", home.parent().unwrap())
        .env("CORDATA_HOME", home)
        .current_dir(home.parent().unwrap())
        .args(args)
        .output()
        .unwrap();
    (out.status.success(), String::from_utf8(out.stdout).unwrap(), String::from_utf8_lossy(&out.stderr).into_owned())
}

fn home_with(events: &str) -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    SqliteStore::open(&home.join("state.db")).unwrap().save_run("r-board", &record(), None).unwrap();
    let path = cordata_run::display::events_path(&home, "r-board");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, events).unwrap();
    (dir, home)
}

#[test]
fn board_json_keeps_its_bytes_and_post_text_changes_nothing() {
    let events = std::fs::read_to_string(format!("{FIXTURES}/events.ndjson")).unwrap();
    let (_dir, home) = home_with(&events);
    let (ok, out, err) = cordata_run(&home, &["board", "r-board", "--upto", "12", "--json"]);
    assert!(ok, "{err}");
    let golden = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/golden/board.json");
    if std::env::var_os("UPDATE_GOLDEN").is_some() {
        std::fs::write(&golden, &out).unwrap();
    }
    let want = std::fs::read_to_string(&golden).unwrap_or_else(|e| panic!("{}: {e} (record with UPDATE_GOLDEN=1)", golden.display()));
    assert_eq!(out, want, "board.json changed; re-record with UPDATE_GOLDEN=1 only if the change is intended");

    let board: Value = serde_json::from_str(&out).unwrap();
    let step = |id: &str| board["steps"].as_array().unwrap().iter().find(|s| s["step_id"] == id).unwrap().clone();
    assert_eq!(step("s2")["status"], "running", "the \"[done] all good?\" note did not finish s2");
    assert_eq!(step("s4")["status"], "failed", "a worker_done post did not finish s4");
    assert!(board["posts"].as_array().unwrap().iter().any(|p| p["line"] == "[done] all good?" && p["kind"] == "note"));

    let (ok, text, _) = cordata_run(&home, &["board", "r-board", "--upto", "12"]);
    assert!(ok && text.contains("LANES") && text.contains("s3 asks: keep the old field name?"), "{text}");
}

#[test]
fn a_bad_event_line_or_post_kind_is_an_error() {
    for bad in ["{\"kind\":\"doorbell\",\"run_id\":\"r-board\"}\n", "not json\n", "{\"kind\":\"bus_messages\",\"run_id\":\"r-board\",\"messages\":[{\"seq\":1,\"from_step\":\"s1\",\"kind\":\"mention\",\"body\":\"@s2 wake\"}]}\n"] {
        let (_dir, home) = home_with(bad);
        let (ok, _, err) = cordata_run(&home, &["board", "r-board", "--json"]);
        assert!(!ok, "{bad}: {err}");
    }
}
