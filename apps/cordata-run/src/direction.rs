//! Human direction and step-reopening helpers for `cordata resume --direction / --redo-step`.

use cordata_orchestrator::machine;
use serde_json::Value;

/// The most a direction may carry; longer text is cut. (Annotation batches are sized to fit: `cordata-view`'s `annotate`.)
pub const DIRECTION_MAX_CHARS: usize = 2000;

/// Marks a step to run again with its worker and acceptance checks: it goes back to `pending`, and a run that had already
/// ended is put back in `execute`, so the steps after it, hardening and the audit run again on the new result.
/// `false` for an unknown step or a cancelled run.
pub fn reopen_step(record: &mut machine::RunRecord, step_id: &str) -> bool {
    if record.state == "cancelled" {
        return false;
    }
    let Some(steps) = record.plan.as_mut().and_then(|p| p.get_mut("steps")).and_then(Value::as_array_mut) else { return false };
    let Some(step) = steps.iter_mut().find(|s| s.get("step_id").and_then(Value::as_str) == Some(step_id)) else { return false };
    step["status"] = Value::String("pending".into());
    step["attempts"] = Value::from(0);
    if machine::TERMINAL.contains(&record.state.as_str()) {
        record.state = "execute".into();
    }
    record.warnings.push(format!("step {step_id} run again at the person's request"));
    true
}

/// The step of a live run that is parked on a question and still inside its wait: where an answer can go to the run.
pub fn live_parked_step(record: &machine::RunRecord) -> Option<String> {
    if machine::TERMINAL.contains(&record.state.as_str()) || record.state == "paused" {
        return None;
    }
    let now = harness_checkpoints::now();
    record.plan.as_ref()?.get("steps")?.as_array()?.iter().find_map(|s| {
        let waiting = s.get("status").and_then(Value::as_str) == Some("blocked") && s.get("blocked_until").and_then(Value::as_f64).is_some_and(|until| until > now);
        waiting.then(|| s.get("step_id").and_then(Value::as_str).map(str::to_owned)).flatten()
    })
}

/// Puts the person's words on the step that runs next, in the plan the worker is given, and notes it on the run.
/// The text is theirs, typed in the window, so it rides the plan (trusted) and not the fenced worker data.
pub fn apply_direction(record: &mut machine::RunRecord, text: &str) -> bool {
    apply_direction_to(record, None, text)
}

/// [`apply_direction`] on a named step (`step_id`) instead of the first one not yet completed.
pub fn apply_direction_to(record: &mut machine::RunRecord, step_id: Option<&str>, text: &str) -> bool {
    let text: String = text.trim().chars().take(DIRECTION_MAX_CHARS).collect();
    if text.is_empty() {
        return false;
    }
    let Some(steps) = record.plan.as_mut().and_then(|p| p.get_mut("steps")).and_then(Value::as_array_mut) else { return false };
    // A step parked on a question is the one the person is answering; else the first not yet completed.
    let parked = steps.iter().position(|s| s.get("status").and_then(Value::as_str) == Some("blocked") && s.get("blocked_reason").is_some_and(|r| !r.is_null()));
    let at = match step_id {
        Some(id) => steps.iter().position(|s| s.get("step_id").and_then(Value::as_str) == Some(id)),
        None => parked.or_else(|| steps.iter().position(|s| s.get("status").and_then(Value::as_str) != Some("completed"))),
    };
    let Some(at) = at else { return false };
    let was_parked = steps[at].get("status").and_then(Value::as_str) == Some("blocked") && steps[at].get("blocked_reason").is_some_and(|r| !r.is_null());
    let step = &mut steps[at];
    if was_parked {
        step["status"] = Value::String("pending".into());
        step["blocked_reason"] = Value::Null;
        step["blocked_until"] = Value::Null;
    }
    let id = step.get("step_id").and_then(Value::as_str).unwrap_or("").to_owned();
    let before = step.get("description").and_then(Value::as_str).unwrap_or("").to_owned();
    step["description"] = Value::String(format!("{before}\n\nDirection from the person (follow it where it differs from the above): {text}"));
    record.warnings.push(format!("direction added by the person for step {id}"));
    true
}

#[cfg(test)]
mod direction_tests {
    use super::*;
    use crate::controls::{self, FileControls};
    use serde_json::json;

    fn record_with(steps: Value) -> machine::RunRecord {
        let mut r = machine::RunRecord::from_json(&json!({"run_id": "run-t", "goal": "g", "cwd": "/p"})).expect("a record");
        r.plan = Some(json!({"plan_id": "p", "goal": "g", "steps": steps}));
        r
    }

    #[test]
    fn a_direction_goes_on_the_first_step_not_yet_completed() {
        let mut r = record_with(json!([
            {"step_id": "s1", "name": "a", "description": "do a", "status": "completed"},
            {"step_id": "s2", "name": "b", "description": "do b", "status": "pending"},
        ]));
        assert!(apply_direction(&mut r, "  keep it small  "));
        let steps = r.plan.as_ref().unwrap()["steps"].as_array().unwrap().clone();
        assert_eq!(steps[0]["description"], "do a", "a finished step is left alone");
        let d = steps[1]["description"].as_str().unwrap();
        assert!(d.starts_with("do b\n\nDirection from the person") && d.ends_with("keep it small"));
        assert_eq!(r.warnings, vec!["direction added by the person for step s2".to_owned()]);
    }

    #[test]
    fn a_completed_step_can_be_reopened_and_given_a_direction() {
        let mut r = record_with(json!([
            {"step_id": "s1", "name": "a", "description": "do a", "status": "completed", "attempts": 2},
            {"step_id": "s2", "name": "b", "description": "do b", "status": "completed"},
        ]));
        r.state = "done".into();
        assert!(reopen_step(&mut r, "s1"));
        assert!(apply_direction_to(&mut r, Some("s1"), "src/a.rs:3: rename"));
        let steps = r.plan.as_ref().unwrap()["steps"].as_array().unwrap().clone();
        assert_eq!((steps[0]["status"].as_str(), steps[0]["attempts"].as_i64()), (Some("pending"), Some(0)));
        assert!(steps[0]["description"].as_str().unwrap().ends_with("src/a.rs:3: rename"));
        assert_eq!(steps[1]["description"], "do b");
        assert_eq!(r.state, "execute", "an ended run is put back to work");
        assert!(!reopen_step(&mut r, "nope"));
        r.state = "cancelled".into();
        assert!(!reopen_step(&mut r, "s1"));
    }

    #[test]
    fn a_direction_answers_the_step_parked_on_a_question_before_any_other() {
        let mut r = record_with(json!([
            {"step_id": "s1", "name": "a", "description": "do a", "status": "pending"},
            {"step_id": "s2", "name": "b", "description": "do b", "status": "blocked", "blocked_reason": "asks: sqlite or postgres?", "blocked_until": 5.0},
        ]));
        assert!(apply_direction(&mut r, "use sqlite"));
        let steps = r.plan.as_ref().unwrap()["steps"].as_array().unwrap().clone();
        assert_eq!(steps[0]["description"], "do a", "the first unfinished step is not the one that asked");
        assert!(steps[1]["description"].as_str().unwrap().ends_with("use sqlite"));
        assert_eq!((steps[1]["status"].clone(), steps[1]["blocked_reason"].clone()), (json!("pending"), Value::Null));
        assert_eq!(r.warnings, vec!["direction added by the person for step s2".to_owned()]);
    }

    #[test]
    fn a_live_run_waiting_on_a_question_takes_the_answer_through_its_control_file() {
        let in_future = harness_checkpoints::now() + 300.0;
        let mut r = record_with(json!([{"step_id": "s1", "name": "a", "description": "x", "status": "blocked", "blocked_reason": "asks: q?", "blocked_until": in_future}]));
        r.state = "execute".into();
        assert_eq!(live_parked_step(&r).as_deref(), Some("s1"));
        r.state = "paused".into();
        assert_eq!(live_parked_step(&r), None, "a paused run has no process to answer: resume it with the direction");
        r.state = "execute".into();
        r.plan.as_mut().unwrap()["steps"][0]["blocked_until"] = json!(1.0);
        assert_eq!(live_parked_step(&r), None, "its wait is over: the run moved on");
        let dir = tempfile::tempdir().unwrap();
        controls::answer(dir.path(), "s1", "use sqlite", "person").unwrap();
        let file = FileControls::new(Some(dir.path().join("control.ndjson")));
        let req = machine::RunControls::pending(&file).unwrap();
        assert_eq!((req.kind.as_str(), req.step.as_deref(), req.text.as_deref()), ("answer", Some("s1"), Some("use sqlite")));
    }

    #[test]
    fn an_empty_direction_or_a_finished_plan_changes_nothing() {
        let mut r = record_with(json!([{"step_id": "s1", "name": "a", "description": "x", "status": "completed"}]));
        assert!(!apply_direction(&mut r, "go on"), "no step left");
        let mut r = record_with(json!([{"step_id": "s1", "name": "a", "description": "x", "status": "pending"}]));
        assert!(!apply_direction(&mut r, "   "));
        assert!(r.warnings.is_empty());
    }
}
