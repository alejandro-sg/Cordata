//! The synthetic fixture run under `fixtures/board/` (no real run, no secrets).
// Each test file uses some of these.
#![allow(dead_code)]

use harness_protocol::RunEvent;
use harness_ui_model::board::PlanStep;

pub const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/board");

pub fn plan() -> Vec<PlanStep> {
    let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(format!("{ROOT}/plan.json")).unwrap()).unwrap();
    serde_json::from_value(v["steps"].clone()).unwrap()
}

pub fn events() -> Vec<RunEvent> {
    std::fs::read_to_string(format!("{ROOT}/events.ndjson")).unwrap().lines().map(|l| RunEvent::from_value(serde_json::from_str(l).unwrap()).unwrap()).collect()
}

pub fn event(json: serde_json::Value) -> RunEvent {
    RunEvent::from_value(json).unwrap()
}
