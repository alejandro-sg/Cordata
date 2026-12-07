//! The ready queue and the merged-tree check (audit H4/H5), with real copy-on-write sandboxes and the shadow-git
//! checkpoint store (whose git work runs off the run's thread, H6): a step starts as soon as what it needs is done,
//! never ahead of an earlier overlapping step; steps that ran together are built once, together; and when that build
//! fails, each is built alone and only the one that breaks it goes back.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cordata_orchestrator::checkpoints::GitCheckpoints;
use cordata_orchestrator::executor::{Config, StepCheck, StepExecutor};
use cordata_orchestrator::plan::{self, Options, Plan};
use cordata_orchestrator::synthesizer::CowIsolation;
use cordata_orchestrator::testkit::{PoolQuota, TestPool};
use cordata_orchestrator::worker::{EventSink, TaskPacket, Worker, WorkerResult};
use futures::future::BoxFuture;
use harness_checkpoints::Store;
use harness_orchestra::{Candidate, Runnable};
use serde_json::{Value, json};
use store_sqlite::SqliteStore;

struct Rig {
    _dir: tempfile::TempDir,
    project: PathBuf,
    store: SqliteStore,
    quota: PoolQuota,
    checkpoints: GitCheckpoints,
    events: Arc<Mutex<Vec<Value>>>,
}

fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let project = std::fs::canonicalize(dir.path()).unwrap().join("proj");
    std::fs::create_dir_all(project.join("calc")).unwrap();
    std::fs::write(project.join("calc/base.txt"), "base\n").unwrap();
    let store = SqliteStore::open(&dir.path().join("state.db")).unwrap();
    let quota = PoolQuota::new(vec![TestPool::new("cc", "claude_code").limit(1_000_000.0)]);
    let checkpoints = GitCheckpoints::new(Store::new(dir.path().join("cp")));
    Rig { _dir: dir, project, store, quota, checkpoints, events: Arc::default() }
}

impl Rig {
    fn kinds(&self, kind: &str) -> Vec<Value> {
        self.events.lock().unwrap().iter().filter(|e| e["kind"] == kind).cloned().collect()
    }

    fn exec(&self, plan: Plan, worker: &Arc<Paced>, check: Option<StepCheck>) -> StepExecutor<'_> {
        let sink = self.events.clone();
        let cfg = Config {
            isolation: Some(Arc::new(CowIsolation::default())),
            on_event: Some(Arc::new(move |e| sink.lock().unwrap().push(e))),
            step_check: check,
            ..Default::default()
        };
        let candidate = Candidate { worker_id: "w".into(), family: "claude_code".into(), model: Some("m".into()), effort: None, model_family: "anthropic".into() };
        let runnable = Runnable { candidate, worker: worker.clone() };
        StepExecutor::new("run-ready", &self.project, plan, vec![runnable], &self.store, &self.store, &self.store, &self.quota, &self.checkpoints, cfg)
    }
}

/// A worker that takes as long as its step is told to, writes what its step is told to (per attempt), and logs
/// when each step starts and ends.
struct Paced {
    delay: HashMap<String, u64>,
    /// step → the text each attempt writes (the last one repeats).
    text: HashMap<String, Vec<String>>,
    log: Mutex<Vec<String>>,
    calls: Mutex<Vec<TaskPacket>>,
}

impl Paced {
    fn new(delay: &[(&str, u64)], text: &[(&str, &[&str])]) -> Arc<Self> {
        Arc::new(Self {
            delay: delay.iter().map(|(s, d)| ((*s).to_owned(), *d)).collect(),
            text: text.iter().map(|(s, t)| ((*s).to_owned(), t.iter().map(|x| (*x).to_owned()).collect())).collect(),
            log: Mutex::default(),
            calls: Mutex::default(),
        })
    }

    fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }
}

impl Worker for Paced {
    fn worker_id(&self) -> &str {
        "w"
    }
    fn run<'a>(&'a self, task: TaskPacket, _events: EventSink) -> BoxFuture<'a, WorkerResult> {
        Box::pin(async move {
            let step = task.task_id.split(':').nth(1).unwrap().to_owned();
            let attempt = {
                let mut calls = self.calls.lock().unwrap();
                calls.push(task.clone());
                calls.iter().filter(|t| t.task_id.split(':').nth(1) == Some(step.as_str())).count()
            };
            self.log.lock().unwrap().push(format!("start {step}"));
            tokio::time::sleep(Duration::from_millis(self.delay.get(&step).copied().unwrap_or(10))).await;
            let texts = self.text.get(&step).cloned().unwrap_or_default();
            let text = texts.get(attempt - 1).or(texts.last()).cloned().unwrap_or_else(|| format!("ok {step}"));
            let mut r = WorkerResult::new("w", "completed");
            for entry in &task.file_scope {
                std::fs::write(Path::new(&task.cwd).join(entry), &text).unwrap();
                r.files_changed.push(entry.clone());
            }
            self.log.lock().unwrap().push(format!("end {step}"));
            r
        })
    }
    fn cancel<'a>(&'a self, _task_id: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async { true })
    }
}

fn plan_of(steps: &[(&str, &str, &[&str])]) -> Plan {
    let steps: Vec<Value> = steps.iter().map(|(id, file, deps)| json!({"step_id": id, "name": id, "description": "write it", "file_scope": [file], "depends_on": deps})).collect();
    let draft = json!({"goal": "write", "acceptance_criteria": [{"id": "c", "type": "file_exists", "description": "d", "target": "calc/base.txt"}], "steps": steps});
    plan::from_draft(&draft, "/x", Options { max_usd: 5.0, ..Default::default() }, None).unwrap()
}

/// A build check that fails when any `.rs` file under `calc/` of the tree it is given says `broken`; counts its runs.
fn counting_check() -> (StepCheck, Arc<Mutex<Vec<PathBuf>>>) {
    let runs = Arc::new(Mutex::new(Vec::new()));
    let seen = runs.clone();
    let check: StepCheck = Arc::new(move |root: PathBuf| {
        seen.lock().unwrap().push(root.clone());
        let broken = std::fs::read_dir(root.join("calc")).into_iter().flatten().flatten().any(|e| e.path().extension().is_some_and(|x| x == "rs") && std::fs::read_to_string(e.path()).is_ok_and(|t| t.contains("broken")));
        Box::pin(async move { broken.then(|| "error[E0425]: cannot find value `broken`".to_owned()) })
    });
    (check, runs)
}

#[tokio::test]
async fn a_step_starts_when_what_it_needs_is_done_not_when_its_wave_is() {
    let r = rig();
    // s1 is quick, s2 slow; s3 needs only s1. s4 overlaps s2's scope and comes after it: it never overtakes s2.
    let worker = Paced::new(&[("s1", 20), ("s2", 600), ("s3", 20), ("s4", 20)], &[]);
    let plan = plan_of(&[("s1", "calc/a.txt", &[]), ("s2", "calc/b.txt", &[]), ("s3", "calc/c.txt", &["s1"]), ("s4", "calc/b.txt", &[])]);
    let ex = r.exec(plan, &worker, None);
    let out = tokio::time::timeout(Duration::from_secs(30), ex.run()).await.expect("finishes");
    assert_eq!(out.status, "completed", "{}", out.reason);
    let log = worker.log();
    let at = |what: &str| log.iter().position(|l| l == what).unwrap_or_else(|| panic!("{what} in {log:?}"));
    assert!(at("start s3") < at("end s2"), "s3 started while the slow s2 still ran: {log:?}");
    assert!(at("start s4") > at("end s2"), "s4 waited for the earlier step that writes the same file: {log:?}");
    for (file, text) in [("calc/a.txt", "ok s1"), ("calc/c.txt", "ok s3"), ("calc/b.txt", "ok s4")] {
        assert_eq!(std::fs::read_to_string(r.project.join(file)).unwrap(), text);
    }
    let waves: Vec<Value> = r.kinds("wave_start").iter().map(|w| w["steps"].clone()).collect();
    assert_eq!(waves[0], json!(["s1", "s2"]));
}

#[tokio::test]
async fn steps_that_ran_together_are_built_once_together() {
    let r = rig();
    let worker = Paced::new(&[("s1", 30), ("s2", 30)], &[]);
    let (check, runs) = counting_check();
    let ex = r.exec(plan_of(&[("s1", "calc/a.rs", &[]), ("s2", "calc/b.rs", &[])]), &worker, Some(check));
    let out = ex.run().await;
    assert_eq!(out.status, "completed", "{}", out.reason);
    let runs = runs.lock().unwrap().clone();
    assert_eq!(runs, std::slice::from_ref(&r.project),"one build, of the merged project: none per step");
    let merged = r.kinds("wave_check");
    assert_eq!((merged.len(), merged[0]["ok"].clone()), (1, json!(true)));
    assert!(r.kinds("step_check").is_empty());
}

#[tokio::test]
async fn when_the_merged_build_fails_each_step_is_built_alone_and_only_the_culprit_goes_back() {
    let r = rig();
    // s2's first attempt does not build; its second does. s3 needs s2 and must not start on the broken tree. s1 ends
    // first and waits (nothing needs it yet), so both are checked together once s2 is done.
    let worker = Paced::new(&[("s1", 10), ("s2", 200), ("s3", 10)], &[("s2", &["broken", "fixed"])]);
    let (check, runs) = counting_check();
    let plan = plan_of(&[("s1", "calc/a.rs", &[]), ("s2", "calc/b.rs", &[]), ("s3", "calc/c.rs", &["s2"])]);
    let ex = r.exec(plan, &worker, Some(check));
    let out = ex.run().await;
    assert_eq!(out.status, "completed", "{}", out.reason);
    assert_eq!(std::fs::read_to_string(r.project.join("calc/b.rs")).unwrap(), "fixed");
    assert_eq!(std::fs::read_to_string(r.project.join("calc/a.rs")).unwrap(), "ok s1", "the step that built alone is kept");
    let calls = worker.calls.lock().unwrap().clone();
    let s2: Vec<&TaskPacket> = calls.iter().filter(|t| t.task_id.contains(":s2:")).collect();
    assert_eq!(s2.len(), 2, "s2 ran again");
    assert!(s2[1].prompt.contains("the change does not build") && s2[1].prompt.contains("E0425"), "{}", s2[1].prompt);
    assert_eq!(calls.iter().filter(|t| t.task_id.contains(":s1:")).count(), 1, "s1 was not run again");
    let log = worker.log();
    let s3 = log.iter().position(|l| l == "start s3").unwrap();
    let second_s2 = log.iter().enumerate().filter(|(_, l)| *l == "end s2").nth(1).unwrap().0;
    assert!(s3 > second_s2, "s3 waited for s2's work to build: {log:?}");
    let alone: Vec<(String, bool)> = r.kinds("step_check").iter().filter(|c| c["alone"] == true).map(|c| (c["step_id"].as_str().unwrap().to_owned(), c["ok"].as_bool().unwrap())).collect();
    let mut alone = alone;
    alone.sort();
    assert_eq!(alone, [("s1".to_owned(), true), ("s2".to_owned(), false)], "{:?} {log:?}", r.kinds("wave_check"));
    // The tree changed after the failed check (s2 taken out and redone), so every later check ran: none was skipped.
    let runs = runs.lock().unwrap().clone();
    assert!(runs.len() >= 4, "merged, s1 alone, s2 alone, then s2's redo: {runs:?}");
}
