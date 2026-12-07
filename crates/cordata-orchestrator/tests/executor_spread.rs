//! The EXECUTE phase as a delegator: independent steps in parallel without the planner having to say so (H2), spread
//! over the pools and held to their concurrency (H3), subscription work never cut off by notional dollars (H1), the
//! person's messages never cancelling a run (R1), finished steps kept and saved (R2, R5), and a routine refusal not
//! parking the run (H8).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cordata_orchestrator::executor::{Config, Controls, Runnable, StepExecutor};
use cordata_orchestrator::machine::ControlRequest;
use cordata_orchestrator::plan::{self, Options, Plan};
use cordata_orchestrator::testkit::{CopyCheckpoints, PoolQuota, ScriptedWorker, TestPool, runnable};
use cordata_orchestrator::worker::{EventSink, TaskPacket, Worker, WorkerResult};
use futures::future::BoxFuture;
use harness_orchestra::{Candidate, RunRecord, save_run};
use serde_json::{Value, json};
use store_sqlite::SqliteStore;

struct Env {
    _dir: tempfile::TempDir,
    project: PathBuf,
    store: PathBuf,
    db: SqliteStore,
    quota: PoolQuota,
    events: Arc<Mutex<Vec<Value>>>,
}

fn env(pools: Vec<TestPool>) -> Env {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().join("proj");
    std::fs::create_dir_all(project.join("calc")).unwrap();
    let db = SqliteStore::open(&dir.path().join("state.db")).unwrap();
    Env { project, store: dir.path().join("cp"), db, quota: PoolQuota::new(pools), events: Arc::default(), _dir: dir }
}

fn pools() -> Vec<TestPool> {
    vec![TestPool::new("pa", "claude_code"), TestPool::new("pb", "antigravity"), TestPool::new("pc", "ollama")]
}

/// `n` steps writing `calc/s<i>.txt`; the draft says nothing about dependencies.
fn plan_of(n: usize, max_usd: f64) -> Plan {
    let steps: Vec<Value> = (1..=n).map(|i| json!({"step_id": format!("s{i}"), "name": format!("step {i}"), "description": "write the file", "file_scope": [format!("calc/s{i}.txt")]})).collect();
    let draft = json!({"goal": "write files", "acceptance_criteria": [{"id": "c1", "type": "file_exists", "description": "exists", "target": "calc/s1.txt"}], "steps": steps});
    plan::from_draft(&draft, "/x", Options { max_usd, plan_id: Some("plan-t".into()), ..Default::default() }, None).unwrap()
}

fn step_of(task: &TaskPacket) -> String {
    task.task_id.split(':').nth(1).unwrap().to_owned()
}

fn done(id: &str, task: &TaskPacket) -> WorkerResult {
    let step = step_of(task);
    std::fs::write(Path::new(&task.cwd).join(format!("calc/{step}.txt")), format!("ok {step}")).unwrap();
    let mut r = WorkerResult::new(id, "completed");
    r.files_changed = vec![format!("calc/{step}.txt")];
    r
}

fn exec<'a>(e: &'a Env, plan: Plan, candidates: Vec<Runnable>, cp: &'a CopyCheckpoints, mut cfg: Config) -> StepExecutor<'a> {
    let events = e.events.clone();
    cfg.on_event = Some(Arc::new(move |ev| events.lock().unwrap().push(ev)));
    StepExecutor::new("run-t", &e.project, plan, candidates, &e.db, &e.db, &e.db, &e.quota, cp, cfg)
}

fn kinds(e: &Env, kind: &str) -> Vec<Value> {
    e.events.lock().unwrap().iter().filter(|x| x["kind"] == kind).cloned().collect()
}

/// A worker that counts how many of its calls run at once.
fn counting(id: &'static str, live: Arc<AtomicUsize>, peak: Arc<AtomicUsize>) -> Arc<ScriptedWorker> {
    let live2 = live.clone();
    ScriptedWorker::slow(id, Duration::from_millis(5), move |task, _| {
        let now = live2.fetch_add(1, Ordering::SeqCst) + 1;
        peak.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(1));
        live2.fetch_sub(1, Ordering::SeqCst);
        done(id, task)
    })
}

#[tokio::test]
async fn disjoint_steps_run_together_though_the_planner_named_no_dependency() {
    let e = env(pools());
    let a = ScriptedWorker::new("a", |task, _| done("a", task));
    let cp = CopyCheckpoints::new(&e.store);
    let ex = exec(&e, plan_of(3, 2.0), vec![runnable(&a, "m", "claude_code", "anthropic")], &cp, Config::default());
    let out = ex.run().await;
    assert_eq!(out.status, "completed", "{}", out.reason);
    let waves: Vec<Value> = kinds(&e, "wave_start").iter().map(|w| w["steps"].clone()).collect();
    assert_eq!(waves, [json!(["s1", "s2", "s3"])], "one wave, not three steps one after another");
}

#[tokio::test]
async fn a_wave_spreads_over_the_assistants_instead_of_queueing_on_the_first() {
    let e = env(pools());
    let (a, b, c) = (ScriptedWorker::slow("a", Duration::from_millis(30), |t, _| done("a", t)), ScriptedWorker::slow("b", Duration::from_millis(30), |t, _| done("b", t)), ScriptedWorker::slow("c", Duration::from_millis(30), |t, _| done("c", t)));
    let cp = CopyCheckpoints::new(&e.store);
    let cands = vec![runnable(&a, "opus", "claude_code", "anthropic"), runnable(&b, "gemini", "antigravity", "google"), runnable(&c, "big", "ollama", "openai")];
    let ex = exec(&e, plan_of(3, 2.0), cands, &cp, Config::default());
    let out = ex.run().await;
    assert_eq!(out.status, "completed", "{}", out.reason);
    let mut workers: Vec<String> = ex.plan.lock().unwrap().steps.iter().map(|s| s.worker.clone().unwrap()).collect();
    workers.sort();
    assert_eq!(workers, ["a:opus", "b:gemini", "c:big"], "one step on each pool");
}

#[tokio::test]
async fn a_pools_concurrency_holds_a_wave_back_to_what_it_allows() {
    let e = env(vec![TestPool::new("pa", "claude_code").concurrency(1)]);
    let (live, peak) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let a = counting("a", live, peak.clone());
    let cp = CopyCheckpoints::new(&e.store);
    let ex = exec(&e, plan_of(3, 2.0), vec![runnable(&a, "m", "claude_code", "anthropic")], &cp, Config::default());
    let out = tokio::time::timeout(Duration::from_secs(10), ex.run()).await.expect("no deadlock waiting for a slot");
    assert_eq!(out.status, "completed", "{}", out.reason);
    assert_eq!(kinds(&e, "wave_start").len(), 1, "still one wave of three");
    assert_eq!(peak.load(Ordering::SeqCst), 1, "never more than the pool's one slot at once");
    assert_eq!(a.calls.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn subscription_work_is_not_cut_off_by_the_default_dollar_budget() {
    let e = env(pools());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    // Each step reports $1.50 of list price: far past the $2 default over three steps. (A worker's id is its family,
    // as the roster builds them: the run's usage rows are told apart by it.)
    let a = ScriptedWorker::new("claude_code", move |task, _| {
        sink.lock().unwrap().push(task.budget_usd);
        let mut r = done("claude_code", task);
        r.cost_usd = 1.5;
        r
    });
    let cp = CopyCheckpoints::new(&e.store);
    let ex = exec(&e, plan_of(3, 2.0), vec![runnable(&a, "opus", "claude_code", "anthropic")], &cp, Config { max_parallel: 1, ..Default::default() });
    let out = ex.run().await;
    assert_eq!(out.status, "completed", "{}", out.reason);
    assert!(seen.lock().unwrap().iter().all(Option::is_none), "no --max-budget-usd from the run's notional dollars: {seen:?}");
    assert!(kinds(&e, "budget_exhausted").is_empty());

    // Pay-as-you-go stays bounded by the same default.
    let e = env(pools());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let o = ScriptedWorker::new("ollama", move |task, _| {
        sink.lock().unwrap().push(task.budget_usd);
        let mut r = done("ollama", task);
        r.cost_usd = 1.5;
        r
    });
    let cp = CopyCheckpoints::new(&e.store);
    let ex = exec(&e, plan_of(3, 2.0), vec![runnable(&o, "big", "ollama", "openai")], &cp, Config { max_parallel: 1, ..Default::default() });
    let out = ex.run().await;
    assert_eq!(out.status, "budget_exhausted", "{}", out.reason);
    assert!(seen.lock().unwrap()[0].is_some_and(|b| b > 0.0 && b <= 2.0), "{seen:?}");
}

#[tokio::test]
async fn a_step_that_hits_the_runs_budget_is_not_a_pool_limit() {
    let e = env(pools());
    // An explicit budget the step outgrows: its own budget stop, not the pool's line.
    let a = ScriptedWorker::new("a", |_, _| {
        let mut r = WorkerResult::new("a", "quota_limit");
        (r.budget_stop, r.cost_usd, r.error_message) = (true, 0.9, Some("spent $0.9000, over the task budget of $0.9000".into()));
        r
    });
    let b = ScriptedWorker::new("b", |task, _| done("b", task));
    let cp = CopyCheckpoints::new(&e.store);
    let cands = vec![runnable(&a, "opus", "claude_code", "anthropic"), runnable(&b, "gemini", "antigravity", "google")];
    let ex = exec(&e, plan_of(1, 1.0), cands, &cp, Config { max_usd_explicit: true, ..Default::default() });
    let out = ex.run().await;
    assert_eq!(out.status, "budget_exhausted", "{}", out.reason);
    assert!(out.reason.contains("raise --max-usd"), "{}", out.reason);
    assert!(out.handoffs.is_empty(), "no handoff: the pool was not spent");
    assert!(b.calls.lock().unwrap().is_empty(), "the claude pool was not excluded and work did not drift to another family");
    assert_eq!(e.quota.state_of("pa").level, "ok");
}

/// A worker that runs until it is cancelled (then says `cancelled`, as a killed CLI does) or 300 ms pass.
struct Stoppable {
    stopped: AtomicBool,
    calls: AtomicUsize,
}

impl Worker for Stoppable {
    fn worker_id(&self) -> &str {
        "s"
    }
    fn run<'a>(&'a self, task: TaskPacket, _events: EventSink) -> BoxFuture<'a, WorkerResult> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.stopped.store(false, Ordering::SeqCst);
        Box::pin(async move {
            for _ in 0..15 {
                tokio::time::sleep(Duration::from_millis(20)).await;
                if self.stopped.load(Ordering::SeqCst) {
                    return WorkerResult::new("s", "cancelled");
                }
            }
            done("s", &task)
        })
    }
    fn cancel<'a>(&'a self, _task_id: &'a str) -> BoxFuture<'a, bool> {
        self.stopped.store(true, Ordering::SeqCst);
        Box::pin(async { true })
    }
}

#[derive(Default)]
struct Slot(Mutex<Option<ControlRequest>>);
impl Controls for Slot {
    fn pending(&self) -> Option<String> {
        self.0.lock().unwrap().as_ref().map(|r| r.kind.clone())
    }
    fn pending_request(&self) -> Option<ControlRequest> {
        self.0.lock().unwrap().clone()
    }
    fn clear(&self) {
        *self.0.lock().unwrap() = None;
    }
}

fn stoppable() -> (Arc<Stoppable>, Runnable) {
    let w = Arc::new(Stoppable { stopped: AtomicBool::new(false), calls: AtomicUsize::new(0) });
    let r = Runnable { candidate: Candidate { worker_id: "s".into(), family: "claude_code".into(), model: Some("m".into()), effort: None, model_family: "anthropic".into() }, worker: w.clone() };
    (w, r)
}

#[tokio::test]
async fn a_message_to_a_worker_that_takes_no_input_never_cancels_the_run() {
    let e = env(pools());
    let (w, r) = stoppable();
    let slot = Arc::new(Slot::default());
    let cp = CopyCheckpoints::new(&e.store);
    let ex = exec(&e, plan_of(1, 2.0), vec![r], &cp, Config { controls: Some(slot.clone()), ..Default::default() });
    let say = async {
        tokio::time::sleep(Duration::from_millis(60)).await;
        *slot.0.lock().unwrap() = Some(ControlRequest { kind: "say".into(), by: "person".into(), text: Some("use sqlite".into()), ..Default::default() });
    };
    let (out, ()) = tokio::join!(ex.run(), say);
    assert_eq!(out.status, "completed", "{}", out.reason);
    assert_eq!(w.calls.load(Ordering::SeqCst), 1, "the worker was not stopped");
    assert!(slot.0.lock().unwrap().is_none(), "the message was taken");
}

#[tokio::test]
async fn an_interrupt_is_one_failed_attempt_and_the_message_rides_on_the_retry() {
    let e = env(pools());
    let (w, r) = stoppable();
    let slot = Arc::new(Slot::default());
    let cp = CopyCheckpoints::new(&e.store);
    let ex = exec(&e, plan_of(1, 2.0), vec![r], &cp, Config { controls: Some(slot.clone()), ..Default::default() });
    let steer = async {
        tokio::time::sleep(Duration::from_millis(60)).await;
        *slot.0.lock().unwrap() = Some(ControlRequest { kind: "say".into(), by: "person".into(), text: Some("use sqlite".into()), ..Default::default() });
        tokio::time::sleep(Duration::from_millis(60)).await;
        *slot.0.lock().unwrap() = Some(ControlRequest { kind: "interrupt".into(), by: "person".into(), ..Default::default() });
    };
    let (out, ()) = tokio::join!(ex.run(), steer);
    assert_eq!(out.status, "completed", "{}", out.reason);
    assert_eq!(w.calls.load(Ordering::SeqCst), 2, "interrupted once, then run again");
    assert_eq!(out.results["s1"][0]["error_message"], "interrupted by the person");
}

#[tokio::test]
async fn a_step_that_fails_for_good_leaves_the_rest_of_the_plan_running_and_kept() {
    let e = env(pools());
    let a = ScriptedWorker::new("a", |task, _| {
        if step_of(task) == "s1" {
            let mut r = WorkerResult::new("a", "failed");
            r.error_message = Some("tests red".into());
            return r;
        }
        done("a", task)
    });
    let cp = CopyCheckpoints::new(&e.store);
    let mut plan = plan_of(3, 2.0);
    plan.steps[2].depends_on = vec!["s1".into()];
    let ex = exec(&e, plan, vec![runnable(&a, "m", "claude_code", "anthropic")], &cp, Config { max_attempts: 1, ..Default::default() });
    let out = ex.run().await;
    assert_eq!(out.status, "failed");
    assert!(out.reason.contains("step s1 failed") && out.reason.contains("they depend on step s1: s3"), "{}", out.reason);
    let statuses: Vec<String> = ex.plan.lock().unwrap().steps.iter().map(|s| s.status.clone()).collect();
    assert_eq!(statuses, ["failed", "completed", "pending"]);
    assert_eq!(std::fs::read_to_string(e.project.join("calc/s2.txt")).unwrap(), "ok s2", "the sibling's work is kept");
}

#[tokio::test]
async fn each_finished_step_is_saved_to_the_runs_record_as_it_ends() {
    let e = env(pools());
    let plan = plan_of(2, 2.0);
    let mut record = RunRecord::new("run-t", "write files", &e.project.to_string_lossy(), "general", None);
    record.plan = Some(plan.to_json());
    save_run(&e.db, &record, None).unwrap();
    let saw = Arc::new(Mutex::new(Vec::new()));
    let (db_path, sink) = (e._dir.path().join("state.db"), saw.clone());
    // When s2 starts, s1 must already be saved (a crash then resumes past it).
    let a = ScriptedWorker::new("a", move |task, _| {
        if step_of(task) == "s2" {
            let db = SqliteStore::open(&db_path).unwrap();
            let (stored, _) = harness_orchestra::load_run(&db, "run-t").unwrap().unwrap();
            sink.lock().unwrap().push(stored.plan.unwrap()["steps"][0]["status"].clone());
        }
        done("a", task)
    });
    let cp = CopyCheckpoints::new(&e.store);
    let ex = exec(&e, plan, vec![runnable(&a, "m", "claude_code", "anthropic")], &cp, Config { max_parallel: 1, ..Default::default() });
    let out = ex.run().await;
    assert_eq!(out.status, "completed", "{}", out.reason);
    assert_eq!(saw.lock().unwrap().as_slice(), [json!("completed")]);
    let (stored, _) = harness_orchestra::load_run(&e.db, "run-t").unwrap().unwrap();
    let statuses: Vec<Value> = stored.plan.unwrap()["steps"].as_array().unwrap().iter().map(|s| s["status"].clone()).collect();
    assert_eq!(statuses, [json!("completed"), json!("completed")]);
    assert!(out.warnings.is_empty(), "{:?}", out.warnings);
}

#[tokio::test]
async fn a_routine_refusal_goes_to_the_next_worker_instead_of_parking_for_the_person() {
    let e = env(pools());
    let quitter = ScriptedWorker::new("quitter", |_, _| {
        let mut r = WorkerResult::new("quitter", "failed");
        r.error_message = Some(format!("{} command:RunCommand: it stopped instead of finishing the step", cordata_orchestrator::worker::GAVE_UP));
        r
    });
    let steady = ScriptedWorker::new("steady", |task, _| done("steady", task));
    let cp = CopyCheckpoints::new(&e.store);
    let cands = vec![runnable(&quitter, "m", "antigravity", "google"), runnable(&steady, "m", "claude_code", "anthropic")];
    let ex = exec(&e, plan_of(1, 2.0), cands, &cp, Config { controls: Some(Arc::new(Slot::default())), blocked_wait_s: 600.0, ..Default::default() });
    let out = tokio::time::timeout(Duration::from_secs(10), ex.run()).await.expect("not parked for ten minutes");
    assert_eq!(out.status, "completed", "{}", out.reason);
    assert!(kinds(&e, "needs_you").is_empty(), "nobody was asked");
    assert_eq!(steady.calls.lock().unwrap().len(), 1);
}
