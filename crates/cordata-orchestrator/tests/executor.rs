//! The EXECUTE phase against scripted workers and a copy-based checkpoint store — the scenarios of
//! `backend/_quota_ledger_smoke_test.py` (fault injection at step 2 of 5, keep_partial, the soft line, the envelope)
//! plus retries, out-of-scope writes, pausing and parallel waves.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use cordata_orchestrator::executor::{Config, Controls, ExecResult, Runnable, StepExecutor, form_wave};
use cordata_orchestrator::handoff;
use cordata_orchestrator::plan::{self, Options, Plan};
use cordata_orchestrator::testkit::{CopyCheckpoints, PoolQuota, ScriptedWorker, TestPool, runnable};
use cordata_orchestrator::worker::{TaskPacket, WorkerResult};
use harness_orchestra::{QuotaLedger, Unit, UsageOutcome};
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
    std::fs::write(project.join("calc/base.txt"), "base\n").unwrap();
    let db = SqliteStore::open(&dir.path().join("state.db")).unwrap();
    Env { project, store: dir.path().join("cp"), db, quota: PoolQuota::new(pools), events: Arc::default(), _dir: dir }
}

fn draft(n: usize, policy: &str) -> Value {
    let steps: Vec<Value> = (1..=n)
        .map(|i| json!({"step_id": format!("s{i}"), "name": format!("step {i}"), "description": "write the file", "file_scope": [format!("calc/s{i}.txt")], "rollback_policy": policy}))
        .collect();
    json!({"goal": "write files", "acceptance_criteria": [{"id": "c1", "type": "file_exists", "description": "exists", "target": "calc/s1.txt"}], "steps": steps, "assumptions": ["py3.12"]})
}

fn plan_of(n: usize, policy: &str, max_usd: f64) -> Plan {
    plan::from_draft(&draft(n, policy), "/nonexistent", Options { max_usd, plan_id: Some("plan-t".into()), ..Default::default() }, None).unwrap()
}

fn step_of(task: &TaskPacket) -> String {
    task.task_id.split(':').nth(1).unwrap().to_owned()
}

fn write(task: &TaskPacket, step: &str, text: &str) {
    std::fs::write(Path::new(&task.cwd).join(format!("calc/{step}.txt")), text).unwrap();
}

/// A worker that completes every step by writing `ok <step>`, except where `misbehave` says otherwise.
fn worker(id: &str, tokens: i64, cost: f64, misbehave: impl Fn(&str, usize) -> Option<WorkerResult> + Send + Sync + 'static) -> Arc<ScriptedWorker> {
    let id_owned = id.to_owned();
    ScriptedWorker::new(id, move |task, n| {
        let step = step_of(task);
        if let Some(r) = misbehave(&step, n) {
            return r;
        }
        write(task, &step, &format!("ok {step}"));
        let mut r = WorkerResult::new(&id_owned, "completed");
        (r.tokens_in, r.cost_usd, r.files_changed) = (tokens, cost, vec![format!("calc/{step}.txt")]);
        r
    })
}

fn limited(id: &str, rate_limited: bool) -> WorkerResult {
    let mut r = WorkerResult::new(id, "quota_limit");
    (r.rate_limited, r.error_message) = (rate_limited, Some("limit".into()));
    r
}

fn exec<'a>(env: &'a Env, plan: Plan, candidates: Vec<Runnable>, cp: &'a CopyCheckpoints, mut cfg: Config) -> StepExecutor<'a> {
    let events = env.events.clone();
    cfg.on_event = Some(Arc::new(move |e| events.lock().unwrap().push(e)));
    StepExecutor::new("run-t", &env.project, plan, candidates, &env.db, &env.db, &env.db, &env.quota, cp, cfg)
}

fn kinds(env: &Env, kind: &str) -> Vec<Value> {
    env.events.lock().unwrap().iter().filter(|e| e["kind"] == kind).cloned().collect()
}

fn read(env: &Env, file: &str) -> Option<String> {
    std::fs::read_to_string(env.project.join(file)).ok()
}

fn two_pools(limit_a: f64) -> Vec<TestPool> {
    vec![TestPool::new("pa", "claude_code").limit(limit_a), TestPool::new("pb", "antigravity").limit(100_000.0)]
}

#[tokio::test]
async fn a_provider_limit_at_step_2_of_5_rolls_back_hands_off_and_finishes_elsewhere() {
    let e = env(two_pools(100_000.0));
    let project = e.project.clone();
    let a = ScriptedWorker::new("a", move |task, _| {
        let step = step_of(task);
        if step == "s2" {
            std::fs::write(project.join("calc/s2.txt"), "half").unwrap();
            return limited("a", true);
        }
        write(task, &step, &format!("ok {step}"));
        let mut r = WorkerResult::new("a", "completed");
        (r.tokens_in, r.files_changed) = (10, vec![format!("calc/{step}.txt")]);
        r
    });
    let b = worker("b", 10, 0.0, |_, _| None);
    let cp = CopyCheckpoints::new(&e.store);
    let cands = vec![runnable(&a, "sonnet", "claude_code", "anthropic"), runnable(&b, "gemini", "antigravity", "google")];
    let ex = exec(&e, plan_of(5, "rollback_checkpoint", 2.0), cands, &cp, Config { max_parallel: 1, ..Default::default() });
    let out = ex.run().await;

    assert_eq!(out.status, "completed", "{}", out.reason);
    let plan = ex.plan.lock().unwrap().clone();
    let workers: Vec<&str> = plan.steps.iter().map(|s| s.worker.as_deref().unwrap()).collect();
    assert_eq!(workers, ["a:sonnet", "b:gemini", "b:gemini", "b:gemini", "b:gemini"], "step 1 on the first worker; 2–5 once its pool was spent");
    let rollbacks = kinds(&e, "rollback");
    assert_eq!((rollbacks.len(), rollbacks[0]["step_id"].clone(), rollbacks[0]["ok"].clone()), (1, json!("s2"), json!(true)));
    assert_eq!(out.handoffs.len(), 1);
    let packet = &out.handoffs[0];
    assert_eq!((packet.reason.as_str(), packet.step_id.as_str(), packet.step_status.as_str()), ("provider_rate_limit", "s2", "pending"));
    assert_eq!(packet.completed_steps, ["s1"]);
    assert_eq!(packet.checkpoint_hash, plan.steps[1].checkpoint_hash);
    assert_eq!(packet.to_worker.as_deref(), Some("b:gemini"));
    let resumed: Vec<TaskPacket> = b.calls.lock().unwrap().iter().filter(|t| t.task_id.starts_with("run-t:s2:")).cloned().collect();
    assert_eq!(resumed[0].handoff_context.as_ref().unwrap()["reason"], "provider_rate_limit", "the second worker got step 2 with the packet");
    assert!(handoff::load(&e.db, &packet.handoff_id).is_some(), "the packet is in state.db");
    assert_eq!(e.quota.state_of("pa").level, "exhausted");
    assert_eq!(e.quota.state_of("pb").level, "ok");
    for i in 1..=5 {
        assert_eq!(read(&e, &format!("calc/s{i}.txt")).unwrap(), format!("ok s{i}"), "no half-written file survives");
    }
    assert_eq!(read(&e, "calc/base.txt").unwrap(), "base\n");
}

#[tokio::test]
async fn keep_partial_carries_the_partial_diff_to_the_next_worker() {
    let e = env(two_pools(100_000.0));
    let project = e.project.clone();
    let a = ScriptedWorker::new("a", move |task, _| {
        let step = step_of(task);
        std::fs::write(project.join(format!("calc/{step}.txt")), "half done\n").unwrap();
        let mut r = limited("a", true);
        r.files_changed = vec![format!("calc/{step}.txt")];
        r
    });
    let b = worker("b", 10, 0.0, |_, _| None);
    let cp = CopyCheckpoints::new(&e.store);
    let cands = vec![runnable(&a, "sonnet", "claude_code", "anthropic"), runnable(&b, "gemini", "antigravity", "google")];
    // One step after another: run together, s2 would start on `b` at once (the steps spread over the pools).
    let ex = exec(&e, plan_of(2, "keep_partial", 2.0), cands, &cp, Config { max_parallel: 1, ..Default::default() });
    let out = ex.run().await;
    assert_eq!(out.status, "completed", "{}", out.reason);
    let packet = &out.handoffs[0];
    assert_eq!(packet.step_status, "partial");
    assert!(packet.diff_patch.contains("half done") && packet.diff_patch.contains("calc/s1.txt"), "{}", packet.diff_patch);
    assert!(kinds(&e, "rollback").is_empty(), "partial work is kept, not rolled back");
    let seen = b.calls.lock().unwrap()[0].handoff_context.clone().unwrap();
    assert!(seen["diff_patch"].as_str().unwrap().contains("half done"));
    assert_eq!(read(&e, "calc/s1.txt").unwrap(), "ok s1", "the next worker finished the step");
}

#[tokio::test]
async fn when_every_pool_is_spent_the_run_pauses_with_a_packet() {
    let e = env(two_pools(100_000.0));
    let a = worker("a", 1, 0.0, |_, _| Some(limited("a", true)));
    let b = worker("b", 1, 0.0, |_, _| Some(limited("b", true)));
    let cp = CopyCheckpoints::new(&e.store);
    let cands = vec![runnable(&a, "m", "claude_code", "anthropic"), runnable(&b, "m", "antigravity", "google")];
    let ex = exec(&e, plan_of(3, "rollback_checkpoint", 2.0), cands, &cp, Config { max_parallel: 1, ..Default::default() });
    let out = ex.run().await;
    assert_eq!(out.status, "paused");
    assert!(out.reason.contains("no worker has quota left"));
    let last = out.last_packet.expect("a packet to resume from");
    assert_eq!(last.reason, "provider_rate_limit", "the reason of the last handoff carries over");
    assert_eq!(out.handoffs.len(), 2);
    assert_eq!(ex.plan.lock().unwrap().steps[0].status, "pending", "the step is resumable");
    assert_eq!(read(&e, "calc/s1.txt"), None);
}

#[tokio::test]
async fn the_soft_line_at_a_step_boundary_switches_pools_with_a_note() {
    let e = env(two_pools(100.0));
    // Step 1 spends 85 of 100 tokens: past the soft line, not the hard one.
    let a = worker("a", 85, 0.0, |_, _| None);
    let b = worker("b", 5, 0.0, |_, _| None);
    let cp = CopyCheckpoints::new(&e.store);
    let cands = vec![runnable(&a, "m", "claude_code", "anthropic"), runnable(&b, "m", "antigravity", "google")];
    let ex = exec(&e, plan_of(2, "rollback_checkpoint", 2.0), cands, &cp, Config { max_parallel: 1, ..Default::default() });
    let out = ex.run().await;
    assert_eq!(out.status, "completed", "{}", out.reason);
    assert_eq!(out.workers_used, ["a:m", "b:m"]);
    assert_eq!(out.handoffs.len(), 1);
    assert_eq!(out.handoffs[0].reason, "quota_soft_limit_reached");
    assert_eq!(out.handoffs[0].completed_steps, ["s1"]);
    assert!(b.calls.lock().unwrap()[0].handoff_context.is_some());
}

#[tokio::test]
async fn the_hard_line_bounds_a_step_by_what_the_pool_has_left() {
    let e = env(two_pools(100.0));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let a = ScriptedWorker::new("a", move |task, _| {
        sink.lock().unwrap().push((task.budget_tokens, task.budget_usd));
        let step = step_of(task);
        write(task, &step, "ok");
        WorkerResult::new("a", "completed")
    });
    let cp = CopyCheckpoints::new(&e.store);
    let ex = exec(&e, plan_of(1, "rollback_checkpoint", 2.0), vec![runnable(&a, "m", "claude_code", "anthropic")], &cp, Config { max_usd_explicit: true, ..Default::default() });
    ex.run().await;
    assert_eq!(seen.lock().unwrap()[0], (Some(95), Some(1.8)), "95% of the pool's cap; the envelope's dollars less a tenth held back");
}

#[tokio::test]
async fn a_spent_envelope_stops_the_run_instead_of_spending_elsewhere() {
    let e = env(two_pools(100_000.0));
    let a = worker("a", 10, 1.0, |_, _| None);
    let b = worker("b", 10, 1.0, |_, _| None);
    let cp = CopyCheckpoints::new(&e.store);
    let cands = vec![runnable(&a, "m", "claude_code", "anthropic"), runnable(&b, "m", "antigravity", "google")];
    let ex = exec(&e, plan_of(3, "rollback_checkpoint", 0.5), cands, &cp, Config { max_parallel: 1, max_usd_explicit: true, ..Default::default() });
    let out = ex.run().await;
    assert_eq!(out.status, "budget_exhausted");
    assert!(out.reason.contains("budget envelope is spent"));
    assert_eq!(ex.plan.lock().unwrap().steps[0].status, "completed");
    assert_eq!(ex.plan.lock().unwrap().steps[1].status, "pending");
    assert_eq!(kinds(&e, "budget_exhausted").len(), 1);
}

#[tokio::test]
async fn a_failing_step_rotates_workers_then_fails_after_max_attempts() {
    let e = env(two_pools(100_000.0));
    let fail = |id: &'static str| worker(id, 1, 0.0, move |_, _| {
        let mut r = WorkerResult::new(id, "failed");
        r.error_message = Some("tests red".into());
        Some(r)
    });
    let (a, b) = (fail("a"), fail("b"));
    let cp = CopyCheckpoints::new(&e.store);
    let cands = vec![runnable(&a, "m", "claude_code", "anthropic"), runnable(&b, "m", "antigravity", "google")];
    let ex = exec(&e, plan_of(2, "rollback_checkpoint", 2.0), cands, &cp, Config { max_parallel: 1, ..Default::default() });
    let out = ex.run().await;
    assert_eq!(out.status, "failed");
    assert!(out.reason.starts_with("step s1 failed 3 times: "), "{}", out.reason);
    assert_eq!((a.calls.lock().unwrap().len(), b.calls.lock().unwrap().len()), (2, 1), "a, then b, then a again");
    assert_eq!(out.handoffs.len(), 2, "each non-final failure leaves a worker_failed note");
    assert!(out.handoffs.iter().all(|h| h.reason == "worker_failed"));
    assert_eq!(ex.plan.lock().unwrap().steps[0].status, "failed");
    let second = b.calls.lock().unwrap()[0].clone();
    assert!(second.prompt.contains("Earlier attempts at this step failed:\n- a:m: tests red"));
    assert_eq!(out.results["s1"].len(), 3);
}

#[tokio::test]
async fn writes_outside_the_scope_fail_the_step_and_are_rolled_back() {
    let e = env(two_pools(100_000.0));
    let project = e.project.clone();
    let bad = ScriptedWorker::new("bad", move |task, n| {
        let step = step_of(task);
        if n == 1 {
            std::fs::write(project.join("calc/stray.txt"), "oops").unwrap();
            let mut r = WorkerResult::new("bad", "completed");
            r.out_of_scope = vec!["calc/stray.txt".into()];
            return r;
        }
        write(task, &step, "ok");
        let mut r = WorkerResult::new("bad", "completed");
        r.files_changed = vec![format!("calc/{step}.txt")];
        r
    });
    let cp = CopyCheckpoints::new(&e.store);
    let ex = exec(&e, plan_of(1, "rollback_checkpoint", 2.0), vec![runnable(&bad, "m", "claude_code", "anthropic")], &cp, Config::default());
    let out = ex.run().await;
    assert_eq!(out.status, "completed", "{}", out.reason);
    assert_eq!(read(&e, "calc/stray.txt"), None, "the stray file was rolled back");
    assert!(bad.calls.lock().unwrap()[1].prompt.contains("wrote outside the step's scope: calc/stray.txt"));
}

struct PauseAfter(Arc<Mutex<Vec<Value>>>);
impl Controls for PauseAfter {
    fn pending(&self) -> Option<String> {
        self.0.lock().unwrap().iter().any(|e| e["kind"] == "step_result").then(|| "pause".to_owned())
    }
}

#[tokio::test]
async fn a_pause_request_stops_at_the_next_safe_point_with_a_resume_packet() {
    let e = env(two_pools(100_000.0));
    let a = worker("a", 1, 0.0, |_, _| None);
    let cp = CopyCheckpoints::new(&e.store);
    let cfg = Config { controls: Some(Arc::new(PauseAfter(e.events.clone()))), max_parallel: 1, ..Default::default() };
    let ex = exec(&e, plan_of(3, "rollback_checkpoint", 2.0), vec![runnable(&a, "m", "claude_code", "anthropic")], &cp, cfg);
    let out = ex.run().await;
    assert_eq!(out.status, "paused");
    assert_eq!(out.reason, "paused by the person");
    assert_eq!(out.last_packet.unwrap().reason, "user_pause");
    let statuses: Vec<String> = ex.plan.lock().unwrap().steps.iter().map(|s| s.status.clone()).collect();
    assert_eq!(statuses, ["completed", "pending", "pending"]);
    // Resuming with a fresh executor on the same plan finishes the rest.
    let plan = ex.plan.lock().unwrap().clone();
    let again = exec(&e, plan, vec![runnable(&a, "m", "claude_code", "anthropic")], &cp, Config::default());
    assert_eq!(again.run().await.status, "completed");
    assert_eq!(read(&e, "calc/s3.txt").unwrap(), "ok s3");
}

#[tokio::test]
async fn a_worker_that_gives_up_after_a_refusal_is_not_retried_and_is_benched_for_the_run() {
    let e = env(two_pools(100_000.0));
    // The strongest tier wins every high step on rank alone; it gives up on all of them, as agy did refusing RunCommand.
    let quitter = worker("quitter", 1, 0.0, |_, _| {
        let mut r = WorkerResult::new("quitter", "failed");
        r.error_message = Some(format!("{} command:RunCommand: it stopped instead of finishing the step", cordata_orchestrator::worker::GAVE_UP));
        Some(r)
    });
    let steady = worker("steady", 1, 0.0, |_, _| None);
    let cp = CopyCheckpoints::new(&e.store);
    let mut draft = draft(2, "rollback_checkpoint");
    draft["steps"][0]["complexity"] = json!("high");
    draft["steps"][1]["complexity"] = json!("high");
    let plan = plan::from_draft(&draft, "/x", Options::default(), None).unwrap();
    let profile = HashMap::from([("quitter:m".to_owned(), (3, 0.1)), ("steady:m".to_owned(), (2, 1.0))]);
    let cands = vec![runnable(&quitter, "m", "antigravity", "google"), runnable(&steady, "m", "claude_code", "anthropic")];
    let ex = exec(&e, plan, cands, &cp, Config { profile, max_parallel: 1, ..Default::default() });
    let out = ex.run().await;
    assert_eq!(out.status, "completed", "{}", out.reason);
    assert_eq!(quitter.calls.lock().unwrap().len(), 1, "one give-up, then never again this run");
    assert_eq!(steady.calls.lock().unwrap().len(), 2);
    assert_eq!(out.benched, ["quitter:m"]);

    // A later pass of the same run (recovery, replan) starts with it benched, even ranked strongest-first.
    let e2 = env(two_pools(100_000.0));
    let cp2 = CopyCheckpoints::new(&e2.store);
    let cands = vec![runnable(&quitter, "m", "antigravity", "google"), runnable(&steady, "m", "claude_code", "anthropic")];
    let ex = exec(&e2, plan_of(1, "rollback_checkpoint", 2.0), cands, &cp2, Config { strongest_first: true, benched: vec!["quitter:m".into()], ..Default::default() });
    let out = ex.run().await;
    assert_eq!(out.status, "completed", "{}", out.reason);
    assert_eq!(quitter.calls.lock().unwrap().len(), 1, "still benched");
}

#[tokio::test]
async fn a_run_stops_at_a_step_boundary_when_the_pool_has_no_room_for_a_typical_step() {
    let e = env(vec![TestPool::new("pa", "claude_code").unit(Unit::Usd).limit(10.0)]);
    // History: a step on this pool costs about $2.
    for step in ["h1", "h2", "h3"] {
        e.quota.record_result("old-run", Some(step), "claude_code", None, &UsageOutcome { cost_usd: 2.0, ..Default::default() }, Some("execute"), None);
    }
    let w = worker("w", 1, 2.0, |_, _| None);
    let cp = CopyCheckpoints::new(&e.store);
    // Two candidates on the one pool: the note names the pool once.
    let ex = exec(&e, plan_of(3, "rollback_checkpoint", 50.0), vec![runnable(&w, "m", "claude_code", "anthropic"), runnable(&w, "m2", "claude_code", "anthropic")], &cp, Config { max_parallel: 1, ..Default::default() });
    let out = ex.run().await;
    // $6 used: s1 fits under the $9.50 hard line ($3.50 left); after it $1.50 is left, short of a $2 step.
    assert_eq!(out.status, "paused", "{}", out.reason);
    assert!(out.reason.starts_with("stopped at a safe point before step s2: usage is running low (pa has $1.50 left before its hard line, a step takes about $2.00"), "{}", out.reason);
    assert_eq!(out.reason.matches("pa has").count(), 1, "{}", out.reason);
    assert_eq!(w.calls.lock().unwrap().len(), 1, "s2 never started, so nothing was cut off");
    assert_eq!(read(&e, "calc/s1.txt").as_deref(), Some("ok s1"), "s1's work is kept");
    assert_eq!(kinds(&e, "paused")[0]["reason"], "usage_low");
    assert_eq!(out.last_packet.as_ref().unwrap().reason, "usage_low", "the resume packet says why");
}

#[tokio::test]
async fn complexity_routes_high_steps_to_the_strongest_tier_and_low_to_the_cheapest() {
    let e = env(vec![TestPool::new("pa", "claude_code").limit(100_000.0), TestPool::new("pb", "antigravity").limit(100_000.0)]);
    let strong = worker("strong", 1, 0.0, |_, _| None);
    let cheap = worker("cheap", 1, 0.0, |_, _| None);
    let cp = CopyCheckpoints::new(&e.store);
    let mut draft = draft(3, "rollback_checkpoint");
    draft["steps"][0]["complexity"] = json!("high");
    draft["steps"][1]["complexity"] = json!("low");
    let plan = plan::from_draft(&draft, "/x", Options::default(), None).unwrap();
    let profile = HashMap::from([("cheap:m".to_owned(), (0, 0.08)), ("strong:m".to_owned(), (2, 1.0))]);
    let cands = vec![runnable(&cheap, "m", "antigravity", "google"), runnable(&strong, "m", "claude_code", "anthropic")];
    let ex = exec(&e, plan, cands, &cp, Config { profile, ..Default::default() });
    let out = ex.run().await;
    assert_eq!(out.status, "completed", "{}", out.reason);
    let workers: Vec<String> = ex.plan.lock().unwrap().steps.iter().map(|s| s.worker.clone().unwrap()).collect();
    assert_eq!(workers, ["strong:m", "cheap:m", "cheap:m"], "high → strongest, low → cheapest, medium → first usable");
}

#[tokio::test]
async fn independent_steps_run_as_a_wave_and_dependents_wait() {
    let e = env(two_pools(100_000.0));
    let a = worker("a", 1, 0.0, |_, _| None);
    let cp = CopyCheckpoints::new(&e.store);
    let mut d = draft(3, "rollback_checkpoint");
    d["steps"][2]["depends_on"] = json!(["s1", "s2"]);
    let plan = plan::from_draft(&d, "/x", Options::default(), None).unwrap();
    let ex = exec(&e, plan, vec![runnable(&a, "m", "claude_code", "anthropic")], &cp, Config::default());
    let out = ex.run().await;
    assert_eq!(out.status, "completed", "{}", out.reason);
    let waves: Vec<Value> = kinds(&e, "wave_start").iter().map(|w| w["steps"].clone()).collect();
    assert_eq!(waves, [json!(["s1", "s2"]), json!(["s3"])]);
    for i in 1..=3 {
        assert_eq!(read(&e, &format!("calc/s{i}.txt")).unwrap(), format!("ok s{i}"));
    }
}

#[tokio::test]
async fn parallel_steps_split_the_run_budget_so_together_they_cannot_pass_it() {
    let e = env(two_pools(100_000.0));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = seen.clone();
    let a = ScriptedWorker::new("a", move |task, _| {
        sink.lock().unwrap().push(task.budget_usd);
        let step = step_of(task);
        write(task, &step, "ok");
        let mut r = WorkerResult::new("a", "completed");
        r.files_changed = vec![format!("calc/{step}.txt")];
        r
    });
    let cp = CopyCheckpoints::new(&e.store);
    let mut d = draft(4, "rollback_checkpoint");
    d["steps"][3]["depends_on"] = json!(["s1", "s2", "s3"]);
    let plan = plan::from_draft(&d, "/x", Options { max_usd: 1.5, ..Default::default() }, None).unwrap();
    let ex = exec(&e, plan, vec![runnable(&a, "m", "claude_code", "anthropic")], &cp, Config { max_usd_explicit: true, ..Default::default() });
    let out = ex.run().await;
    assert_eq!(out.status, "completed", "{}", out.reason);
    let budgets: Vec<f64> = seen.lock().unwrap().iter().map(|b| b.unwrap()).collect();
    assert_eq!(budgets.len(), 4);
    assert!(budgets[..3].iter().sum::<f64>() <= 1.5 + 1e-9, "the wave of three shares the run's $1.50: {budgets:?}");
    assert!((budgets[3] - 1.35).abs() < 1e-9, "a step alone gets all that is left, less a tenth held back: {budgets:?}");
}

#[tokio::test]
async fn a_retry_in_a_wave_spends_its_own_share_not_a_siblings() {
    let e = env(two_pools(100_000.0));
    let seen = Arc::new(Mutex::new(Vec::<(String, usize, f64)>::new()));
    let sink = seen.clone();
    let a = ScriptedWorker::new("a", move |task, _| {
        let step = step_of(task);
        // This step's attempt number: the steps run at once, so the worker's own call count is not it.
        let n = {
            let mut seen = sink.lock().unwrap();
            let n = seen.iter().filter(|(s, ..)| *s == step).count() + 1;
            seen.push((step.clone(), n, task.budget_usd.unwrap()));
            n
        };
        if step == "s1" && n == 1 {
            let mut r = WorkerResult::new("a", "failed");
            (r.cost_usd, r.error_message) = (0.4, Some("broke".into()));
            return r;
        }
        write(task, &step, "ok");
        let mut r = WorkerResult::new("a", "completed");
        r.files_changed = vec![format!("calc/{step}.txt")];
        r
    });
    let cp = CopyCheckpoints::new(&e.store);
    let mut d = draft(4, "rollback_checkpoint");
    d["steps"][3]["depends_on"] = json!(["s1", "s2", "s3"]);
    let plan = plan::from_draft(&d, "/x", Options { max_usd: 1.5, ..Default::default() }, None).unwrap();
    let ex = exec(&e, plan, vec![runnable(&a, "m", "claude_code", "anthropic")], &cp, Config { max_usd_explicit: true, ..Default::default() });
    ex.run().await;
    let seen = seen.lock().unwrap().clone();
    let retry = seen.iter().find(|(s, n, _)| s == "s1" && *n == 2).expect("s1 retried").2;
    // What is left of s1's $0.50 ($0.10), less half of it held back for one more $0.40 request; not the run's $1.10.
    assert!((retry - 0.05).abs() < 1e-9, "{seen:?}");
    // The siblings start at once beside s1 (not after it), so their hold is the tenth of their own $0.50 share, or half
    // of it once s1's $0.40 request is priced: never more than their share.
    for sib in ["s2", "s3"] {
        assert!(seen.iter().any(|(s, _, b)| s == sib && ((*b - 0.25).abs() < 1e-9 || (*b - 0.45).abs() < 1e-9)), "{sib}: {seen:?}");
    }
}

/// s1's first attempt fails after spending `cost` dollars and `tokens`; every attempt's budgets are recorded.
async fn wave_of_three(e: &Env, cost: f64, tokens: i64, max_usd: f64) -> (ExecResult, Vec<(String, usize, Option<f64>, Option<i64>)>) {
    let seen = Arc::new(Mutex::new(Vec::<(String, usize, Option<f64>, Option<i64>)>::new()));
    let sink = seen.clone();
    let a = ScriptedWorker::new("a", move |task, _| {
        let step = step_of(task);
        // This step's attempt number: the steps run at once, so the worker's own call count is not it.
        let n = {
            let mut seen = sink.lock().unwrap();
            let n = seen.iter().filter(|(s, ..)| *s == step).count() + 1;
            seen.push((step.clone(), n, task.budget_usd, task.budget_tokens));
            n
        };
        if step == "s1" && n == 1 {
            let mut r = WorkerResult::new("a", "failed");
            (r.cost_usd, r.tokens_in, r.error_message) = (cost, tokens, Some("broke".into()));
            return r;
        }
        write(task, &step, "ok");
        let mut r = WorkerResult::new("a", "completed");
        r.files_changed = vec![format!("calc/{step}.txt")];
        r
    });
    let cp = CopyCheckpoints::new(&e.store);
    let mut d = draft(4, "rollback_checkpoint");
    d["steps"][3]["depends_on"] = json!(["s1", "s2", "s3"]);
    let plan = plan::from_draft(&d, "/x", Options { max_usd, ..Default::default() }, None).unwrap();
    let ex = exec(e, plan, vec![runnable(&a, "m", "claude_code", "anthropic")], &cp, Config { max_usd_explicit: true, ..Default::default() });
    let out = ex.run().await;
    let seen = seen.lock().unwrap().clone();
    (out, seen)
}

#[tokio::test]
async fn a_retry_in_a_wave_spends_its_own_share_of_the_pool_too() {
    let e = env(two_pools(300.0)); // tokens: 95% hard line = 285 → 95 per step of three
    let (_, seen) = wave_of_three(&e, 0.0, 30, 100.0).await;
    let retry = seen.iter().find(|(s, n, ..)| s == "s1" && *n == 2).expect("s1 retried").3.unwrap();
    assert_eq!(retry, 65, "95 reserved less the 30 its first attempt used: {seen:?}");
}

#[tokio::test]
async fn a_step_that_spends_its_share_waits_for_the_next_wave_instead_of_ending_the_run() {
    let e = env(two_pools(100_000.0));
    let (out, seen) = wave_of_three(&e, 0.5, 0, 1.5).await;
    assert_eq!(out.status, "completed", "{} {seen:?}", out.reason);
    let s1: Vec<f64> = seen.iter().filter(|(s, ..)| s == "s1").map(|(.., u, _)| u.unwrap()).collect();
    assert_eq!(s1.len(), 2, "{seen:?}");
    assert!((s1[1] - 0.5).abs() < 1e-9, "alone in the next wave: the $1.00 left, less one $0.50 request held back: {seen:?}");
}

#[tokio::test]
async fn fewer_tokens_left_than_steps_runs_them_one_at_a_time_instead_of_spinning() {
    let e = env(two_pools(100_000.0));
    let a = worker("a", 1, 0.0, |_, _| None);
    let cp = CopyCheckpoints::new(&e.store);
    let mut d = draft(4, "rollback_checkpoint");
    d["steps"][3]["depends_on"] = json!(["s1", "s2", "s3"]);
    let plan = plan::from_draft(&d, "/x", Options { max_usd: 100.0, max_tokens: Some(2), ..Default::default() }, None).unwrap();
    let ex = exec(&e, plan, vec![runnable(&a, "m", "claude_code", "anthropic")], &cp, Config::default());
    let out = tokio::time::timeout(std::time::Duration::from_secs(10), ex.run()).await.expect("no livelock");
    assert_eq!(out.status, "budget_exhausted", "{}", out.reason);
    assert!(kinds(&e, "share_spent").is_empty());
}

#[tokio::test]
async fn a_failed_step_in_a_wave_rolls_back_only_its_own_scope() {
    let e = env(two_pools(100_000.0));
    let a = worker("a", 1, 0.0, |step, _| {
        (step == "s2").then(|| {
            let mut r = WorkerResult::new("a", "failed");
            r.error_message = Some("nope".into());
            r
        })
    });
    let cp = CopyCheckpoints::new(&e.store);
    let mut d = draft(3, "rollback_checkpoint");
    d["steps"][2]["depends_on"] = json!(["s1"]);
    let plan = plan::from_draft(&d, "/x", Options::default(), None).unwrap();
    let ex = exec(&e, plan, vec![runnable(&a, "m", "claude_code", "anthropic")], &cp, Config { max_attempts: 1, ..Default::default() });
    let out = ex.run().await;
    assert_eq!(out.status, "failed");
    assert_eq!(read(&e, "calc/s1.txt").unwrap(), "ok s1", "the sibling's work survives the other step's rollback");
}

#[tokio::test]
async fn a_dependency_on_nothing_that_can_finish_is_a_reported_deadlock() {
    let e = env(two_pools(100_000.0));
    let a = worker("a", 1, 0.0, |_, _| None);
    let cp = CopyCheckpoints::new(&e.store);
    let mut plan = plan_of(2, "rollback_checkpoint", 2.0);
    plan.steps[0].depends_on = vec!["s2".into()];
    plan.steps[1].depends_on = vec!["s1".into()];
    let ex = exec(&e, plan, vec![runnable(&a, "m", "claude_code", "anthropic")], &cp, Config::default());
    let out = ex.run().await;
    assert_eq!(out.status, "failed");
    assert!(out.reason.starts_with("dependency deadlock"), "{}", out.reason);
    assert_eq!(kinds(&e, "deadlock").len(), 1);
}

#[tokio::test]
async fn an_unprotected_step_keeps_partial_work_rather_than_claiming_a_rollback() {
    struct NoSnapshots;
    impl cordata_orchestrator::checkpoints::Checkpoints for NoSnapshots {
        fn take(&self, _: &Path, _: &str, _: &str, _: &str) -> cordata_orchestrator::checkpoints::Snapshot {
            cordata_orchestrator::checkpoints::Snapshot { ok: false, id: None, reason: "disk full".into() }
        }
        fn restore(&self, _: &Path, _: &str, _: Option<&[String]>, _: &str) -> cordata_orchestrator::checkpoints::RestoreReport {
            panic!("nothing to restore");
        }
        fn diff_since(&self, _: &Path, _: &str, _: Option<&[String]>) -> (String, String) {
            (String::new(), String::new())
        }
    }
    let e = env(two_pools(100_000.0));
    let a = worker("a", 1, 0.0, |_, _| None);
    let ex = StepExecutor::new("run-t", &e.project, plan_of(1, "rollback_checkpoint", 2.0), vec![runnable(&a, "m", "claude_code", "anthropic")], &e.db, &e.db, &e.db, &e.quota, &NoSnapshots, Config::default());
    let out: ExecResult = ex.run().await;
    assert_eq!(out.status, "completed");
    let step = ex.plan.lock().unwrap().steps[0].clone();
    assert_eq!((step.rollback_policy.as_str(), step.checkpoint_hash), ("keep_partial", None));
}

#[test]
fn waves_take_disjoint_scopes_in_plan_order_up_to_the_limit() {
    let plan = plan_of(4, "rollback_checkpoint", 2.0);
    let mut steps = plan.steps.clone();
    steps[1].file_scope = vec!["calc/s1.txt".into(), "calc/extra.txt".into()]; // overlaps s1's file only
    let wave = form_wave(&steps, &HashSet::new(), 3);
    assert_eq!(wave.iter().map(|s| s.step_id.as_str()).collect::<Vec<_>>(), ["s1", "s3", "s4"], "s2 overlaps s1 and waits");
    assert_eq!(form_wave(&steps, &HashSet::new(), 1).len(), 1);
    // A step never overtakes an earlier pending step it could collide with: calc/ covers s3's and s4's files.
    steps[1].file_scope = vec!["calc/".into()];
    let wave = form_wave(&steps, &HashSet::new(), 3);
    assert_eq!(wave.iter().map(|s| s.step_id.as_str()).collect::<Vec<_>>(), ["s1"], "s3 and s4 keep their place after s2");
    let _ = UsageOutcome::default();
}

#[tokio::test]
async fn the_fault_injection_scenario_also_holds_on_the_real_shadow_git_store() {
    use cordata_orchestrator::checkpoints::GitCheckpoints;
    let e = env(two_pools(100_000.0));
    let project = e.project.clone();
    let a = ScriptedWorker::new("a", move |task, _| {
        let step = step_of(task);
        if step == "s2" {
            std::fs::write(project.join("calc/s2.txt"), "half").unwrap();
            std::fs::write(project.join("calc/stray.txt"), "debris").unwrap();
            let mut r = limited("a", true);
            r.files_changed = vec!["calc/s2.txt".into()];
            return r;
        }
        write(task, &step, &format!("ok {step}"));
        let mut r = WorkerResult::new("a", "completed");
        (r.tokens_in, r.files_changed) = (10, vec![format!("calc/{step}.txt")]);
        r
    });
    let b = worker("b", 10, 0.0, |_, _| None);
    let git = GitCheckpoints::new(harness_checkpoints::Store::new(e.store.parent().unwrap().join("shadow-home")));
    let cands = vec![runnable(&a, "sonnet", "claude_code", "anthropic"), runnable(&b, "gemini", "antigravity", "google")];
    let events = e.events.clone();
    let cfg = Config { on_event: Some(Arc::new(move |ev| events.lock().unwrap().push(ev))), max_parallel: 1, ..Default::default() };
    let ex = StepExecutor::new("run-git", &e.project, plan_of(3, "rollback_checkpoint", 2.0), cands, &e.db, &e.db, &e.db, &e.quota, &git, cfg);
    let out = ex.run().await;
    assert_eq!(out.status, "completed", "{}", out.reason);
    assert!(kinds(&e, "rollback").iter().all(|r| r["ok"] == true) && kinds(&e, "rollback").len() == 1);
    assert_eq!(read(&e, "calc/stray.txt"), None, "the debris the failed step left was removed by the real restore");
    for i in 1..=3 {
        assert_eq!(read(&e, &format!("calc/s{i}.txt")).unwrap(), format!("ok s{i}"));
    }
    assert_eq!(read(&e, "calc/base.txt").unwrap(), "base\n");
    // The same history the Python `checkpoints.turns` would show: one turn per step.
    let turns = harness_checkpoints::Store::new(e.store.parent().unwrap().join("shadow-home")).turns(&e.project, 10);
    assert_eq!(turns.iter().filter(|t| t.tools == ["orchestrator"]).count(), 3);

    // keep_partial carries the real diff of the half-written file.
    let e2 = env(two_pools(100_000.0));
    let project2 = e2.project.clone();
    let a2 = ScriptedWorker::new("a", move |task, _| {
        std::fs::write(project2.join(format!("calc/{}.txt", step_of(task))), "half done\n").unwrap();
        limited("a", true)
    });
    let b2 = worker("b", 10, 0.0, |_, _| None);
    let git2 = GitCheckpoints::new(harness_checkpoints::Store::new(e2.store.parent().unwrap().join("shadow-home")));
    let cands = vec![runnable(&a2, "sonnet", "claude_code", "anthropic"), runnable(&b2, "gemini", "antigravity", "google")];
    let ex = StepExecutor::new("run-git2", &e2.project, plan_of(1, "keep_partial", 2.0), cands, &e2.db, &e2.db, &e2.db, &e2.quota, &git2, Config::default());
    let out = ex.run().await;
    assert_eq!(out.status, "completed", "{}", out.reason);
    let packet = &out.handoffs[0];
    assert_eq!(packet.step_status, "partial");
    assert!(packet.diff_patch.contains("+++ b/calc/s1.txt") && packet.diff_patch.contains("+half done"), "{}", packet.diff_patch);
    assert!(packet.diff_stat.contains("1 file changed"), "{}", packet.diff_stat);
}

#[tokio::test]
async fn a_step_whose_change_does_not_build_is_retried_with_the_compiler_errors() {
    let e = env(two_pools(100_000.0));
    let mut d = draft(1, "rollback_checkpoint");
    d["steps"][0]["file_scope"] = json!(["calc/s1.rs"]);
    d["acceptance_criteria"][0]["target"] = json!("calc/s1.rs");
    let plan = plan::from_draft(&d, "/nonexistent", Options { max_usd: 2.0, plan_id: Some("plan-t".into()), ..Default::default() }, None).unwrap();
    let writes = |id: &'static str, text: &'static str| {
        ScriptedWorker::new(id, move |task, _| {
            std::fs::write(Path::new(&task.cwd).join("calc/s1.rs"), text).unwrap();
            let mut r = WorkerResult::new(id, "completed");
            r.files_changed = vec!["calc/s1.rs".into()];
            r
        })
    };
    let (a, b) = (writes("a", "broken"), writes("b", "fine"));
    let cp = CopyCheckpoints::new(&e.store);
    let cands = vec![runnable(&a, "m", "claude_code", "anthropic"), runnable(&b, "m", "antigravity", "google")];
    let check: cordata_orchestrator::executor::StepCheck = Arc::new(|root: std::path::PathBuf| {
        Box::pin(async move { (std::fs::read_to_string(root.join("calc/s1.rs")).unwrap_or_default() == "broken").then(|| "error[E0425]: cannot find value `x`".to_owned()) })
    });
    let ex = exec(&e, plan, cands, &cp, Config { step_check: Some(check), ..Config::default() });
    let out = ex.run().await;
    assert_eq!(out.status, "completed", "{}", out.reason);
    assert_eq!((a.calls.lock().unwrap().len(), b.calls.lock().unwrap().len()), (1, 1), "the broken change costs one retry, on the other worker");
    let retry = b.calls.lock().unwrap()[0].clone();
    assert!(retry.prompt.contains("the change does not build") && retry.prompt.contains("E0425"), "{}", retry.prompt);
    assert_eq!(read(&e, "calc/s1.rs").as_deref(), Some("fine"));
    let verdicts: Vec<bool> = kinds(&e, "step_check").iter().map(|v| v["ok"].as_bool().unwrap()).collect();
    assert_eq!(verdicts, [false, true]);
}

#[tokio::test]
async fn steps_that_build_alone_but_not_together_do_not_fail_the_step_that_follows() {
    let e = env(two_pools(100_000.0));
    let mut d = draft(3, "rollback_checkpoint");
    for i in 0..3 {
        d["steps"][i]["file_scope"] = json!([format!("calc/s{}.rs", i + 1)]);
    }
    d["steps"][2]["depends_on"] = json!(["s1", "s2"]);
    d["acceptance_criteria"][0]["target"] = json!("calc/s1.rs");
    let plan = plan::from_draft(&d, "/nonexistent", Options { max_usd: 2.0, plan_id: Some("plan-t".into()), ..Default::default() }, None).unwrap();
    let w = ScriptedWorker::new("a", |task, _| {
        let file = task.file_scope[0].clone();
        std::fs::write(Path::new(&task.cwd).join(&file), "x").unwrap();
        let mut r = WorkerResult::new("a", "completed");
        r.files_changed = vec![file];
        r
    });
    let cp = CopyCheckpoints::new(&e.store);
    // The two parallel steps pass their own checks; the tree with both of them in it does not build.
    let asked = Arc::new(Mutex::new(0));
    let n = asked.clone();
    let check: cordata_orchestrator::executor::StepCheck = Arc::new(move |_| {
        let mut c = n.lock().unwrap();
        *c += 1;
        let broken = *c > 2;
        Box::pin(async move { broken.then(|| "error[E0599]: no method named `owner_text`".to_owned()) })
    });
    let ex = exec(&e, plan, vec![runnable(&w, "m", "claude_code", "anthropic")], &cp, Config { step_check: Some(check), ..Config::default() });
    let out = ex.run().await;
    assert_eq!(out.status, "completed", "{}", out.reason);
    assert_eq!(w.calls.lock().unwrap().len(), 3, "the third step ran once: it is not retried for a break it did not cause");
    assert_eq!(*asked.lock().unwrap(), 3, "two step checks and one check of the merged wave; none after the tree is known broken");
    assert_eq!(kinds(&e, "wave_check").len(), 1);
}

#[tokio::test]
async fn an_edit_step_that_changed_nothing_is_not_done() {
    let e = env(two_pools(100_000.0));
    // `a` reads until its turns run out and reports success with nothing written; `b` does the work.
    let a = ScriptedWorker::new("a", |_, _| WorkerResult::new("a", "completed"));
    let b = worker("b", 1, 0.0, |_, _| None);
    let cp = CopyCheckpoints::new(&e.store);
    let cands = vec![runnable(&a, "m", "claude_code", "anthropic"), runnable(&b, "m", "antigravity", "google")];
    let ex = exec(&e, plan_of(1, "rollback_checkpoint", 2.0), cands, &cp, Config::default());
    let out = ex.run().await;
    assert_eq!(out.status, "completed", "{}", out.reason);
    assert_eq!((a.calls.lock().unwrap().len(), b.calls.lock().unwrap().len()), (1, 1));
    assert!(b.calls.lock().unwrap()[0].prompt.contains("the step changed no file"));
    assert_eq!(read(&e, "calc/s1.txt").as_deref(), Some("ok s1"));
}

// ---------------------------------------------------------------------------------------- a worker that is blocked

use cordata_orchestrator::machine::ControlRequest;

/// The person's side of the control file: what a test puts in it is what the executor finds pending.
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

fn start_bus(run: &str) -> (Arc<peer_bus::Bus>, PathBuf) {
    // A short path: a unix socket's name is capped at about a hundred bytes.
    let root = PathBuf::from(format!("/tmp/cx{}", peer_bus::random_hex(3).unwrap()));
    (Arc::new(peer_bus::Bus::start(&root, run, Path::new("/bin/true")).unwrap()), root)
}

/// Waits (up to 5s) until the executor has reported `kind`, then runs `then`.
async fn after_event(e: &Env, kind: &str, then: impl FnOnce()) {
    for _ in 0..250 {
        if !kinds(e, kind).is_empty() {
            then();
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    panic!("no {kind} event");
}

/// s1 asks which database to use (bus `blocked`) and stops; s2 is independent; s3 needs s1.
fn blocked_plan() -> Plan {
    let mut d = draft(3, "rollback_checkpoint");
    d["steps"][2]["depends_on"] = json!(["s1"]);
    plan::from_draft(&d, "/x", Options::default(), None).unwrap()
}

/// A worker that asks on s1's first call, reports evidence on s2, and otherwise does the step.
fn asking_worker(bus: &Arc<peer_bus::Bus>) -> Arc<ScriptedWorker> {
    let bus = bus.clone();
    ScriptedWorker::slow("asker", std::time::Duration::from_millis(250), move |task, _| {
        let step = step_of(task);
        let attempt: usize = task.task_id.rsplit(':').next().unwrap().parse().unwrap();
        if step == "s1" && !task.prompt.contains("Direction from the person") {
            bus.post_system("s1", "asker:m", "run", "blocked", "which database: sqlite or postgres?");
            return WorkerResult::new("asker", "cancelled");
        }
        if step == "s2" {
            bus.post_system("s2", "asker:m", "run", "worker_done", "ran cargo test: 4 passed");
        }
        write(task, &step, &format!("ok {step} try {attempt}"));
        let mut r = WorkerResult::new("asker", "completed");
        r.files_changed = vec![format!("calc/{step}.txt")];
        r
    })
}

#[tokio::test]
async fn a_blocked_worker_parks_its_step_while_the_wave_goes_on_and_the_answer_resumes_it() {
    let e = env(two_pools(100_000.0));
    let (bus, root) = start_bus("run-t");
    let asker = asking_worker(&bus);
    let slot = Arc::new(Slot::default());
    let cp = CopyCheckpoints::new(&e.store);
    let cfg = Config { controls: Some(slot.clone()), bus: Some(bus.clone()), blocked_wait_s: 30.0, ..Default::default() };
    let ex = exec(&e, blocked_plan(), vec![runnable(&asker, "m", "claude_code", "anthropic")], &cp, cfg);
    let answer = async {
        after_event(&e, "needs_you", || {
            // Parked: the step says so, and its siblings have not been held up.
            let plan = ex.plan.lock().unwrap();
            assert_eq!(plan.steps[0].status, "blocked");
            assert!(plan.steps[0].blocked_reason.as_deref().unwrap().starts_with(cordata_orchestrator::executor::ASKS));
            assert!(plan.steps[0].blocked_until.is_some());
        })
        .await;
        // s2 finishes while s1 is parked.
        after_event(&e, "worker_done", || ()).await;
        assert!(kinds(&e, "answered").is_empty(), "nobody has answered yet");
        *slot.0.lock().unwrap() = Some(ControlRequest { kind: "answer".into(), by: "person".into(), step: Some("s1".into()), text: Some("use sqlite".into()), ..Default::default() });
    };
    let (out, ()) = tokio::join!(ex.run(), answer);
    assert_eq!(out.status, "completed", "{}", out.reason);
    // The record of it: one needs_you event, naming the step and the question and how to answer.
    let asked = kinds(&e, "needs_you");
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["step_id"], "s1");
    assert_eq!(asked[0]["question"], "which database: sqlite or postgres?");
    assert_eq!(asked[0]["answer"], "cordata resume run-t --direction \"…\"");
    // s2 was done before the answer arrived; s3 waited for s1.
    let seen = e.events.lock().unwrap().clone();
    let at = |kind: &str, step: &str| seen.iter().position(|x| x["kind"] == kind && x["step_id"] == step).unwrap();
    assert!(at("step_result", "s2") < at("answered", "s1"));
    assert!(at("answered", "s1") < at("step_result", "s3"));
    // The retry carries the person's words, not the worker's question; the park cost no failed attempt.
    let s1_prompts: Vec<String> = asker.calls.lock().unwrap().iter().filter(|t| t.task_id.contains(":s1:")).map(|t| t.prompt.clone()).collect();
    assert_eq!(s1_prompts.len(), 2);
    assert!(s1_prompts[1].contains("Direction from the person") && s1_prompts[1].contains("use sqlite"));
    assert!(!s1_prompts[1].contains("Earlier attempts at this step failed"), "{}", s1_prompts[1]);
    assert_eq!(read(&e, "calc/s1.txt").unwrap(), "ok s1 try 2");
    // The worker's evidence is recorded as its claim, never as proof.
    let done = kinds(&e, "worker_done");
    assert_eq!((done[0]["step_id"].clone(), done[0]["evidence"].clone(), done[0]["verified"].clone()), (json!("s2"), json!("ran cargo test: 4 passed"), json!(false)));
    drop(ex);
    drop(bus);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn a_question_nobody_answers_falls_back_to_failed_attempts_so_a_run_still_finishes() {
    let e = env(two_pools(100_000.0));
    let (bus, root) = start_bus("run-t");
    let bus2 = bus.clone();
    // Asks on every call, whatever it is told.
    let asker = ScriptedWorker::slow("asker", std::time::Duration::from_millis(50), move |task, _| {
        bus2.post_system(&step_of(task), "asker:m", "run", "blocked", "which database?");
        WorkerResult::new("asker", "cancelled")
    });
    let cp = CopyCheckpoints::new(&e.store);
    let cfg = Config { controls: Some(Arc::new(Slot::default())), bus: Some(bus.clone()), blocked_wait_s: 0.3, ..Default::default() };
    let ex = exec(&e, plan_of(1, "rollback_checkpoint", 2.0), vec![runnable(&asker, "m", "claude_code", "anthropic")], &cp, cfg);
    let started = std::time::Instant::now();
    let out = ex.run().await;
    assert_eq!(out.status, "failed");
    assert!(out.reason.contains("failed 3 times") && out.reason.contains("got no answer in 0s: which database?"), "{}", out.reason);
    assert!(started.elapsed().as_secs_f64() < 10.0);
    assert_eq!(asker.calls.lock().unwrap().len(), 3, "each unanswered question was an ordinary failed attempt");
    assert_eq!(kinds(&e, "needs_you").len(), 3);
    assert_ne!(ex.plan.lock().unwrap().steps[0].status, "blocked");
    // With no one waiting at all (wait 0) it does not park: the question is just why the attempt failed.
    let e2 = env(two_pools(100_000.0));
    let cp2 = CopyCheckpoints::new(&e2.store);
    let cfg = Config { bus: Some(bus.clone()), blocked_wait_s: 0.0, ..Default::default() };
    let ex2 = exec(&e2, plan_of(1, "rollback_checkpoint", 2.0), vec![runnable(&asker, "m", "claude_code", "anthropic")], &cp2, cfg);
    let out = ex2.run().await;
    assert_eq!(out.status, "failed");
    assert!(out.reason.contains("asked the person, who is not waiting: which database?"), "{}", out.reason);
    assert!(kinds(&e2, "needs_you").is_empty());
    drop((ex, ex2, bus));
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test]
async fn an_action_refused_with_no_rule_parks_the_step_and_a_pause_keeps_the_question_for_the_resume() {
    let e = env(two_pools(100_000.0));
    let quitter = ScriptedWorker::new("quitter", |_, _| {
        let mut r = WorkerResult::new("quitter", "failed");
        r.error_message = Some(format!("{} command:RunCommand: it stopped instead of finishing the step", cordata_orchestrator::worker::GAVE_UP));
        r
    });
    let slot = Arc::new(Slot::default());
    let cp = CopyCheckpoints::new(&e.store);
    let cfg = Config { controls: Some(slot.clone()), blocked_wait_s: 30.0, ..Default::default() };
    let ex = exec(&e, plan_of(1, "rollback_checkpoint", 2.0), vec![runnable(&quitter, "m", "antigravity", "google")], &cp, cfg);
    let pause = async {
        after_event(&e, "needs_you", || ()).await;
        *slot.0.lock().unwrap() = Some(ControlRequest { kind: "pause".into(), by: "person".into(), ..Default::default() });
    };
    let (out, ()) = tokio::join!(ex.run(), pause);
    assert_eq!(out.status, "paused");
    assert_eq!(quitter.calls.lock().unwrap().len(), 1, "parked, not retried");
    let asked = kinds(&e, "needs_you");
    assert_eq!(asked[0]["why"], "refused");
    // Paused while parked: the step keeps its question, so it stays in the person's list until it is answered.
    let step = ex.plan.lock().unwrap().steps[0].clone();
    assert_eq!(step.status, "blocked");
    assert!(step.blocked_reason.unwrap().starts_with(cordata_orchestrator::executor::ASKS));
    assert_eq!(step.blocked_until, None);
}

#[tokio::test]
async fn executor_assigns_monotonic_epochs_and_rejects_stale_epoch_results() {
    let e = env(two_pools(100_000.0));
    let w = ScriptedWorker::new("w", |task, n| {
        write(task, &step_of(task), &format!("ok attempt {n}"));
        let mut r = WorkerResult::new("w", "completed");
        r.files_changed = vec![format!("calc/{}.txt", step_of(task))];
        // Attempt 1 lies with a stale/wrong epoch (epoch + 99 or 1 when >= 2); attempt 2 echoes task.epoch.
        r.epoch = if n == 1 { task.epoch + 10 } else { task.epoch };
        r
    });
    let cp = CopyCheckpoints::new(&e.store);
    let ex = exec(&e, plan_of(1, "rollback_checkpoint", 2.0), vec![runnable(&w, "m", "claude_code", "anthropic")], &cp, Config::default());
    let out = ex.run().await;
    assert_eq!(out.status, "completed", "{}", out.reason);
    let calls = w.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].epoch, 1);
    assert_eq!(calls[1].epoch, 2);
    assert_eq!(out.results["s1"][0]["status"], json!("failed"));
    assert!(
        out.results["s1"][0]["error_message"]
            .as_str()
            .unwrap_or("")
            .contains("the answer came from an earlier attempt of this step and was set aside")
    );
    assert_eq!(out.results["s1"][1]["status"], json!("completed"));
    let dispatches = kinds(&e, "step_dispatch");
    assert_eq!(dispatches[0]["epoch"], json!(1));
    assert_eq!(dispatches[1]["epoch"], json!(2));
}
