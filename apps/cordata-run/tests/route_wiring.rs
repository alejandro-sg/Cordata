//! M9a wiring: `orchestrator.routeCeiling`'s route hook drives the real step executor. A step starts on the weakest
//! allowed tier, escalates one tier only after two failed attempts, never past the ceiling, and parks for the person
//! when nothing fits. Scripted workers, no model.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use cordata_orchestrator::executor::{Config, StepExecutor};
use cordata_orchestrator::plan::{self, Options};
use cordata_orchestrator::testkit::{CopyCheckpoints, PoolQuota, ScriptedWorker, TestPool, runnable};
use cordata_orchestrator::worker::{TaskPacket, WorkerResult};
use serde_json::json;
use store_sqlite::SqliteStore;

fn step_of(task: &TaskPacket) -> String {
    task.task_id.split(':').nth(1).unwrap().to_owned()
}

fn ok(id: &'static str) -> Arc<ScriptedWorker> {
    ScriptedWorker::new(id, move |task, _| {
        let step = step_of(task);
        std::fs::write(Path::new(&task.cwd).join(format!("calc/{step}.txt")), "ok").unwrap();
        let mut r = WorkerResult::new(id, "completed");
        r.files_changed = vec![format!("calc/{step}.txt")];
        r
    })
}

fn failing(id: &'static str) -> Arc<ScriptedWorker> {
    ScriptedWorker::new(id, move |_, _| {
        let mut r = WorkerResult::new(id, "failed");
        r.error_message = Some("tests red".into());
        r
    })
}

struct Run {
    status: String,
    reason: String,
    worker: Option<String>,
    calls: [usize; 3],
}

/// One step, three workers of the tiers fast, standard and strong, routed under `ceiling`.
async fn run(ceiling: &str, fast: Arc<ScriptedWorker>, standard: Arc<ScriptedWorker>, strong: Arc<ScriptedWorker>) -> Run {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("proj");
    std::fs::create_dir_all(project.join("calc")).unwrap();
    let db = SqliteStore::open(&dir.path().join("state.db")).unwrap();
    let quota = PoolQuota::new(vec![TestPool::new("pa", "claude_code").limit(1_000_000.0)]);
    let cp = CopyCheckpoints::new(&dir.path().join("cp"));
    let draft = json!({"goal": "g", "acceptance_criteria": [{"id": "c1", "type": "file_exists", "description": "exists", "target": "calc/s1.txt"}], "assumptions": ["none"], "steps": [
        {"step_id": "s1", "name": "write", "description": "write the file", "file_scope": ["calc/s1.txt"]}
    ]});
    let plan = plan::from_draft(&draft, "/nonexistent", Options { max_usd: 5.0, plan_id: Some("p".into()), ..Default::default() }, None).unwrap();
    // The dispatcher's order puts the strongest first: routing, not list order, decides.
    let candidates = vec![runnable(&strong, "x", "claude_code", "anthropic"), runnable(&standard, "s", "claude_code", "anthropic"), runnable(&fast, "f", "claude_code", "anthropic")];
    let profile: HashMap<String, (i64, f64)> = HashMap::from([("strong:x".into(), (2, 3.0)), ("standard:s".into(), (1, 2.0)), ("fast:f".into(), (0, 1.0))]);
    let route = cordata_run::routing::route(Some(ceiling), &[]).unwrap();
    assert!(route.is_some());
    let cfg = Config { profile, route, isolate: false, ..Config::default() };
    let ex = StepExecutor::new("run-r", &project, plan, candidates, &db, &db, &db, &quota, &cp, cfg);
    let out = ex.run().await;
    let worker = ex.plan.lock().unwrap().steps[0].worker.clone();
    let calls = [fast.calls.lock().unwrap().len(), standard.calls.lock().unwrap().len(), strong.calls.lock().unwrap().len()];
    Run { status: out.status, reason: out.reason, worker, calls }
}

#[tokio::test]
async fn a_step_starts_weak_and_escalates_once_after_two_failures() {
    let r = run("standard", failing("fast"), ok("standard"), ok("strong")).await;
    assert_eq!(r.status, "completed", "{}", r.reason);
    assert_eq!(r.worker.as_deref(), Some("standard:s"));
    assert_eq!(r.calls, [2, 1, 0], "fast twice, then one tier up; strong is past the ceiling");
}

#[tokio::test]
async fn a_step_that_works_on_the_weakest_tier_stays_there() {
    let r = run("strong", ok("fast"), ok("standard"), ok("strong")).await;
    assert_eq!(r.status, "completed", "{}", r.reason);
    assert_eq!(r.calls, [1, 0, 0]);
}

#[tokio::test]
async fn nothing_past_the_ceiling_parks_the_step_for_the_person() {
    let r = run("fast", failing("fast"), ok("standard"), ok("strong")).await;
    assert_eq!(r.status, "paused", "{}", r.reason);
    assert!(r.reason.contains("stronger worker"), "{}", r.reason);
    assert_eq!(r.calls, [2, 0, 0], "no stronger worker ran");
}

#[test]
fn routing_is_off_unless_a_ceiling_is_set_and_bad_rules_are_refused() {
    assert!(cordata_run::routing::route(None, &[]).unwrap().is_none());
    assert!(cordata_run::routing::route(Some("off"), &[]).unwrap().is_none());
    assert!(cordata_run::routing::route(Some("huge"), &[]).is_err());
    assert!(cordata_run::routing::route(Some("fast"), &["local>anywhere".into()]).is_err());
    assert!(cordata_run::routing::route(Some("fast"), &["local>local".into()]).is_err());
    assert!(cordata_run::routing::route(Some("fast"), &["cloud>cloud".into()]).is_err());
    assert!(cordata_run::routing::route(Some("fast"), &["local>cloud".into()]).unwrap().is_some());
}
