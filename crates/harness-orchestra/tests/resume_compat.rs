//! M6a guardrail: a `RunRecord` JSON written by an older build (no `config`, partial `workers` map, unknown
//! legacy fields, string states/step statuses) must still deserialize, pass `config_drift`, round-trip through
//! `RunStore` with version preconditions, and resume cleanly.

use harness_orchestra::{
    RunConfig, RunRecord, RunState, StepStatus, TERMINAL, config_drift, load_run, save_run,
};
use harness_store::{JsonStore, RunStore, StoreError};
use serde_json::{Value, json};

/// A pre-M6a `RunRecord` fixture (matches the historical `orch_runs.record_json` schema).
fn legacy_run_record_json() -> Value {
    json!({
        "run_id": "run-legacy-01",
        "goal": "migrate the storage layer",
        "cwd": "/tmp/legacy-project",
        "state": "paused",
        "task_class": "code",
        "plan": {
            "plan_id": "plan-old-1",
            "goal": "migrate the storage layer",
            "acceptance_criteria": [
                {"id": "c1", "type": "test", "description": "tests pass", "target": "cargo test"}
            ],
            "steps": [
                {
                    "step_id": "s1",
                    "name": "prepare schema",
                    "description": "prepare schema",
                    "file_scope": ["src/db.rs"],
                    "status": "completed",
                    "attempts": 1
                },
                {
                    "step_id": "s2",
                    "name": "wire store",
                    "description": "wire store",
                    "file_scope": ["src/main.rs"],
                    "status": "blocked",
                    "blocked_reason": "asks: sqlite or json?",
                    "attempts": 1
                },
                {
                    "step_id": "s3",
                    "name": "cleanup",
                    "description": "cleanup",
                    "file_scope": ["src/old.rs"],
                    "status": "pending",
                    "attempts": 0
                }
            ],
            "assumptions": ["rust 1.99"]
        },
        "start_checkpoint": "abc123",
        "drift_retries": 0,
        "replans": 0,
        "reason": "a worker asked",
        "workers": {
            "plan": ["claude_code:sonnet"],
            "execute": ["claude_code:sonnet"]
        },
        "usage": [
            {"role": "execute", "worker": "claude_code:sonnet", "calls": 2, "tokens_in": 1000, "tokens_out": 200, "cost_usd": 0.01}
        ],
        "handoffs": ["h-old-1"],
        "history": [
            {"ts": 1_700_000_000.0, "state": "plan"},
            {"ts": 1_700_000_100.0, "state": "paused"}
        ],
        "created": 1_700_000_000.0,
        "updated": 1_700_000_100.0,
        "legacy_extra_field": "ignored_by_serde"
    })
}

#[test]
fn old_run_record_json_deserializes_and_resumes_through_run_store() {
    let legacy = legacy_run_record_json();
    let parsed = RunRecord::from_json(&legacy).expect("legacy RunRecord JSON must deserialize");

    assert_eq!(parsed.run_id, "run-legacy-01");
    assert_eq!(parsed.run_state(), Some(RunState::Paused));
    assert!(!TERMINAL.contains(&parsed.state.as_str()));
    // Roles added in later builds are backfilled on load.
    assert!(parsed.workers.contains_key("conformance"));
    assert!(parsed.workers.contains_key("harden"));
    assert_eq!(parsed.workers_of("execute"), ["claude_code:sonnet"]);

    // Step statuses in the embedded plan parse cleanly into StepStatus.
    let steps = parsed.plan.as_ref().unwrap()["steps"].as_array().unwrap();
    let statuses: Vec<StepStatus> = steps
        .iter()
        .map(|s| serde_json::from_value::<StepStatus>(s["status"].clone()).unwrap())
        .collect();
    assert_eq!(statuses, [StepStatus::Completed, StepStatus::Blocked, StepStatus::Pending]);
    assert!(statuses[0].is_done());
    assert!(!statuses[1].is_done());

    // A legacy record without `config` reports no config drift on resume.
    let now_cfg = RunConfig::default();
    let drift = config_drift(&parsed, &now_cfg);
    assert!(drift.weakened.is_empty());
    assert!(drift.changed.is_empty());

    // Persist the raw legacy JSON as an existing run in RunStore, then load and resume with version checks.
    let dir = tempfile::tempdir().unwrap();
    let store = JsonStore::new(dir.path().join("store"));
    let v1 = store.save_run("run-legacy-01", &legacy, None).unwrap();
    assert_eq!(v1, 1);

    let (mut resumed, ver) = load_run(&store, "run-legacy-01")
        .unwrap()
        .expect("run must exist");
    assert_eq!(ver, 1);
    assert_eq!(resumed.run_state(), Some(RunState::Paused));

    // Resume transitions to Execute, attaches current config, and clears the blocked step.
    resumed.state = RunState::Execute.as_str().to_owned();
    resumed.reason.clear();
    resumed.config = Some(now_cfg.clone());
    if let Some(steps) = resumed.plan.as_mut().and_then(|p| p.get_mut("steps")).and_then(Value::as_array_mut) {
        steps[1]["status"] = serde_json::to_value(StepStatus::Pending).unwrap();
        steps[1]["blocked_reason"] = Value::Null;
    }

    let v2 = save_run(&store, &resumed, Some(ver)).unwrap();
    assert_eq!(v2, 2);

    // A stale writer holding version 1 is rejected with Conflict.
    assert!(matches!(save_run(&store, &resumed, Some(ver)), Err(StoreError::Conflict(_))));

    let (reloaded, ver2) = load_run(&store, "run-legacy-01").unwrap().unwrap();
    assert_eq!(ver2, 2);
    assert_eq!(reloaded.run_state(), Some(RunState::Execute));
    assert_eq!(
        serde_json::from_value::<StepStatus>(reloaded.plan.as_ref().unwrap()["steps"][1]["status"].clone()).unwrap(),
        StepStatus::Pending
    );

    // Weakening a safety guard after config was recorded is caught by config_drift.
    let weaker = RunConfig { harden: false, ..now_cfg };
    assert_eq!(config_drift(&reloaded, &weaker).weakened, ["harden"]);
}
