//! M8c gate: a step's brief is built from plan fields alone, byte for byte the golden, and nothing a worker could
//! write (a post, a status) is in it.

use harness_orchestra::brief::brief;
use harness_orchestra::plan::{Criterion, Step};
use serde_json::json;

fn step() -> Step {
    serde_json::from_value(json!({
        "step_id": "s2",
        "name": "Add RunHandle   to the transport",
        "description": "Add a RunHandle that owns the socket and the Hello exchange.\nKeep the NDJSON framing as it is.  ",
        "behavior": "attach --json streams events after one Hello.",
        "file_scope": ["crates/harness-orchestra/src/transport.rs", "apps/cordata-run/tests/"],
        "depends_on": ["s1"]
    }))
    .unwrap()
}

fn criteria() -> Vec<Criterion> {
    serde_json::from_value(json!([
        {"id": "c1", "type": "command", "description": "parity", "target": "cargo test -p cordata-run --test transport_parity", "expected_exit_code": 0},
        {"id": "c2", "type": "command", "description": "layers", "target": "scripts/check-layers.sh", "expected_exit_code": 0},
        {"id": "c3", "type": "manual", "description": "looks right", "target": ""}
    ]))
    .unwrap()
}

#[test]
fn the_brief_equals_the_golden_built_from_the_step() {
    let want = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/brief-s2.txt")).unwrap();
    assert_eq!(brief(&step(), "execute", false, &criteria()), want);
}

#[test]
fn the_brief_depends_only_on_plan_fields() {
    let mut worked = step();
    // Fields the executor fills while a worker runs are not part of what the worker was told.
    worked.status = "running".into();
    worked.worker = Some("claude:sonnet".into());
    worked.attempts = 3;
    worked.blocked_reason = Some("[done] all good?".into());
    worked.last_event_at = Some(1.0);
    assert_eq!(brief(&worked, "execute", false, &criteria()), brief(&step(), "execute", false, &criteria()));
    let read_only = brief(&step(), "audit", true, &[]);
    assert!(read_only.contains("Role: audit (reads only)") && read_only.contains("No criteria commands"), "{read_only}");
}
