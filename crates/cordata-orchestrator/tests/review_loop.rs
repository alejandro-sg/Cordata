//! M9b wiring: `RunConfig::review` runs fresh-context review rounds after harden, end to end through the machine with
//! scripted workers. A reviewer from another model family sees the diff, never the drafter's conversation; open
//! blockers and majors go to an executor to fix; two clean rounds converge; five rounds ask the person.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use cordata_orchestrator::audit::{AuditEnv, PatternGuard};
use cordata_orchestrator::checkpoints::GitCheckpoints;
use cordata_orchestrator::machine::{Machine, RunConfig, RunRecord, StaticRoster, World};
use cordata_orchestrator::testkit::{PoolQuota, ScriptedWorker, TestPool, runnable};
use cordata_orchestrator::worker::{TaskPacket, WorkerResult};
use harness_checkpoints::Store;
use serde_json::{Value, json};
use store_sqlite::SqliteStore;

#[derive(Default)]
struct Script {
    /// Reviewer answers, one per review call (the last repeats); `Value::Null` answers prose.
    reviews: VecDeque<Value>,
    /// (label, worker, prompt) of every call.
    calls: Vec<(String, String, String)>,
}

fn label_of(task: &TaskPacket) -> String {
    task.task_id.split(':').nth(1).unwrap_or("").to_owned()
}

fn agent(script: Arc<Mutex<Script>>, id: &'static str) -> Arc<ScriptedWorker> {
    ScriptedWorker::new(id, move |task, _| {
        let label = label_of(task);
        let mut s = script.lock().unwrap();
        s.calls.push((label.clone(), id.to_owned(), task.prompt.clone()));
        let mut r = WorkerResult::new(id, "completed");
        match (task.role.as_str(), label.as_str()) {
            ("plan", "plan") => {
                r.structured = Some(json!({"goal": "write a", "assumptions": ["none"],
                    "acceptance_criteria": [{"id": "c-a", "type": "regex_match", "description": "a has its content", "target": "calc/a.txt::ok a"}],
                    "steps": [{"step_id": "s1", "name": "write a", "description": "write it", "file_scope": ["calc/a.txt"]}]}));
            }
            ("audit", "review") => {
                let answer = if s.reviews.len() > 1 { s.reviews.pop_front() } else { s.reviews.front().cloned() };
                match answer {
                    Some(Value::Null) | None => r.raw_output = "looks fine to me".into(),
                    Some(v) => r.structured = Some(v),
                }
            }
            ("audit", _) => r.structured = Some(json!({"verdict": "accept", "items": []})),
            ("harden", _) => {}
            _ => {
                for entry in &task.file_scope {
                    let stem = Path::new(entry).file_stem().unwrap().to_string_lossy().into_owned();
                    let path = Path::new(&task.cwd).join(entry);
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(&path, format!("ok {stem}")).unwrap();
                    r.files_changed.push(entry.clone());
                }
            }
        }
        r
    })
}

fn major() -> Value {
    json!({"findings": [{"severity": "major", "scope": "calc/a.txt", "issue_key": "no-newline", "text": "the file has no final newline"}]})
}

fn clean() -> Value {
    json!({"findings": []})
}

async fn run(review: bool, reviews: Vec<Value>) -> (RunRecord, Vec<(String, String, String)>) {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("proj");
    std::fs::create_dir_all(project.join("calc")).unwrap();
    std::fs::write(project.join("calc/base.txt"), "base\n").unwrap();
    let home = dir.path().join("home");
    let store = SqliteStore::open(&dir.path().join("state.db")).unwrap();
    let quota = PoolQuota::new(vec![TestPool::new("cc", "claude_code").limit(1_000_000.0), TestPool::new("agy", "antigravity").limit(1_000_000.0)]);
    let checkpoints = GitCheckpoints::new(Store::new(home.join("cp")));
    let script = Arc::new(Mutex::new(Script { reviews: reviews.into(), ..Default::default() }));
    let (anth, goog) = (agent(script.clone(), "anth"), agent(script.clone(), "goog"));
    let (a, g) = (runnable(&anth, "sonnet", "claude_code", "anthropic"), runnable(&goog, "gemini", "antigravity", "google"));
    let mut roster = StaticRoster::default();
    roster.roles.insert("plan".into(), vec![a.clone()]);
    roster.roles.insert("execute".into(), vec![a.clone()]);
    roster.roles.insert("harden".into(), vec![g.clone(), a.clone()]);
    roster.roles.insert("audit".into(), vec![g, a]);
    let world = World {
        roster: &mut roster,
        runs: &store,
        events: &store,
        handoffs: &store,
        quota: &quota,
        checkpoints: &checkpoints,
        audit_env: AuditEnv { checkpoints: &checkpoints, guard: &PatternGuard, environ: harness_security::env::vars() },
        research: None,
        synthesis: None,
        on_event: None,
        controls: None,
        isolation: None,
        home: home.clone(),
    };
    let config = RunConfig { max_usd: 5.0, review, ..Default::default() };
    let project_s: PathBuf = project.clone();
    let mut m = Machine::new("g", &project_s.to_string_lossy(), config, world, Some("run-review"), None, None);
    m.run().await;
    let record = m.record.clone();
    drop(m);
    let calls = script.lock().unwrap().calls.clone();
    (record, calls)
}

fn of<'a>(calls: &'a [(String, String, String)], label: &str) -> Vec<&'a (String, String, String)> {
    calls.iter().filter(|c| c.0 == label).collect()
}

#[tokio::test]
async fn a_major_finding_is_fixed_then_two_clean_rounds_converge() {
    let (record, calls) = run(true, vec![major(), clean(), clean()]).await;
    assert_eq!(record.state, "done", "{}", record.reason);
    let reviews = of(&calls, "review");
    assert_eq!(reviews.len(), 3, "one round with a finding, then two clean ones");
    assert!(reviews.iter().all(|c| c.1 == "goog"), "the reviewer is from another model family than the executor");
    let prompt = &reviews[0].2;
    assert!(prompt.contains("fresh-context reviewer") && prompt.contains("ok a"), "the reviewer sees the diff: {prompt}");
    assert!(!prompt.contains("write it"), "and not the drafter's task");
    let fixes = of(&calls, "review-fix");
    assert_eq!(fixes.len(), 1);
    assert_eq!(fixes[0].1, "anth", "an executor fixes");
    assert!(fixes[0].2.contains("no final newline"));
    assert!(!record.warnings.iter().any(|w| w.contains("review")), "{:?}", record.warnings);
}

#[tokio::test]
async fn a_new_finding_where_a_fix_was_just_applied_asks_the_person() {
    let churn = json!({"findings": [{"severity": "major", "scope": "calc/a.txt", "issue_key": "wrong-text", "text": "the text changed"}]});
    let (record, calls) = run(true, vec![major(), churn]).await;
    assert_eq!((of(&calls, "review").len(), of(&calls, "review-fix").len()), (2, 1));
    assert!(record.warnings.iter().any(|w| w.starts_with("review asks you: a new finding (wrong-text) appeared in calc/a.txt")), "{:?}", record.warnings);
}

#[tokio::test]
async fn a_fixed_finding_reported_again_no_worse_stays_settled() {
    let (record, calls) = run(true, vec![major()]).await;
    assert_eq!((of(&calls, "review").len(), of(&calls, "review-fix").len()), (3, 1), "fixed once, then two rounds clean");
    assert!(!record.warnings.iter().any(|w| w.contains("review")), "{:?}", record.warnings);
}

#[tokio::test]
async fn prose_is_not_a_clean_review() {
    let (record, calls) = run(true, vec![Value::Null]).await;
    assert_eq!(of(&calls, "review").len(), 10, "five rounds, each tried twice, none counted clean");
    assert!(of(&calls, "review-fix").is_empty());
    assert!(record.warnings.iter().any(|w| w.starts_with("review asks you")), "{:?}", record.warnings);
}

#[tokio::test]
async fn review_is_off_by_default() {
    let (record, calls) = run(false, vec![major()]).await;
    assert_eq!(record.state, "done");
    assert!(of(&calls, "review").is_empty() && of(&calls, "review-fix").is_empty());
}

#[tokio::test]
async fn an_already_clean_first_review_converges_without_double_spend() {
    let (record, calls) = run(true, vec![clean()]).await;
    assert_eq!(record.state, "done", "{}", record.reason);
    assert_eq!(of(&calls, "review").len(), 1, "already clean on round 1: do not re-send unchanged diff");
    assert!(of(&calls, "review-fix").is_empty());
}
