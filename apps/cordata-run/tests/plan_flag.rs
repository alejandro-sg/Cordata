//! `cordata run --plan FILE`: the caller's plan is checked before a run starts and replaces the planner.

use cordata_run::cli::{RunArgs, load_plan, run_args_to_config};
use harness_orchestra::record::RunConfig;
use serde_json::json;

fn plan() -> serde_json::Value {
    json!({
        "goal": "add a greeting",
        "steps": [{"step_id": "s1", "name": "greet", "description": "write hello.txt", "file_scope": ["hello.txt"], "depends_on": []}],
        "acceptance_criteria": [{"id": "c1", "type": "regex_match", "description": "says hello", "target": "hello.txt::hello"}]
    })
}

#[test]
fn a_valid_plan_loads_and_turns_off_research_and_replanning() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("plan.json");
    std::fs::write(&file, plan().to_string()).unwrap();
    let draft = load_plan(&file, dir.path()).unwrap();
    let args = RunArgs { goal: "add a greeting".into(), plan_draft: Some(draft.clone()), ..Default::default() };
    let config = run_args_to_config(&args, RunConfig { research: true, ..Default::default() });
    assert_eq!(config.plan_draft, Some(draft));
    assert!(!config.research);
    assert_eq!(config.max_replans, 0);
}

#[test]
fn a_bad_plan_is_refused_with_every_reason() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("plan.json");
    let mut bad = plan();
    bad["steps"][0]["file_scope"] = json!([]);
    bad["acceptance_criteria"][0]["target"] = json!("hello.txt");
    std::fs::write(&file, bad.to_string()).unwrap();
    let why = load_plan(&file, dir.path()).unwrap_err();
    assert!(why.contains("declares no file_scope"), "{why}");
    assert!(why.contains("path::pattern"), "{why}");
    std::fs::write(&file, "not json").unwrap();
    assert!(load_plan(&file, dir.path()).unwrap_err().contains("is not JSON"));
    assert!(load_plan(&dir.path().join("missing.json"), dir.path()).unwrap_err().contains("cannot read"));
}

#[test]
fn the_cli_refuses_a_bad_plan_before_any_run_starts() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("plan.json");
    std::fs::write(&file, "{}").unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_cordata-run"))
        .args(["run", "--plan"])
        .arg(&file)
        .arg("--cwd")
        .arg(dir.path())
        .env("CORDATA_HOME", dir.path().join("home"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(String::from_utf8_lossy(&out.stderr).contains("cordata run --plan: the plan is refused"));
    assert!(!dir.path().join("home").join("runs").exists(), "no run was recorded");
}
