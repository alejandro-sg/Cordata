//! The runs of a project, read from `cordata-run status --json` (the ledger's own record; no model call). Pure: it
//! picks from what the CLI printed and never starts a run.

use std::path::Path;

use serde_json::Value;

/// States a run never leaves: the one list, in `harness-protocol` (B12).
use harness_protocol::TERMINAL;
/// Runs shown for a project: this many, newest first.
pub const MAX_RUNS: usize = 2;

/// Ids of the runs for this project to look at: its newest, with ones still going first.
pub fn pick(status: &Value, project: &Path) -> Vec<String> {
    let mut runs: Vec<(&str, bool)> = status
        .get("runs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|r| r.get("cwd").and_then(Value::as_str).is_some_and(|c| Path::new(c) == project))
        .filter_map(|r| Some((r.get("run_id")?.as_str()?, !TERMINAL.contains(&r.get("state")?.as_str()?))))
        .collect();
    runs.sort_by_key(|(_, live)| !live); // stable: newest first within each group
    runs.into_iter().take(MAX_RUNS).map(|(id, _)| id.to_owned()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn status() -> Value {
        json!({
            "runs": [
                {"run_id": "run-new", "state": "done", "cwd": "/p/app"},
                {"run_id": "run-live", "state": "execute", "cwd": "/p/app"},
                {"run_id": "run-other", "state": "execute", "cwd": "/p/other"},
                {"run_id": "run-old", "state": "failed", "cwd": "/p/app"},
            ],
        })
    }

    #[test]
    fn this_projects_runs_come_live_first_then_newest_and_only_two() {
        assert_eq!(pick(&status(), Path::new("/p/app")), ["run-live", "run-new"]);
        assert!(pick(&status(), Path::new("/nowhere")).is_empty());
        assert!(pick(&json!({}), Path::new("/p/app")).is_empty());
    }
}
