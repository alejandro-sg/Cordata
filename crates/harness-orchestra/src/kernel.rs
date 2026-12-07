//! Generic L2 sans-I/O orchestrator kernel (`Kernel` + `PhasePipeline`, harness RFC M6c).
//!
//! Owns durable run state (`RunStore`), transitions, optimistic persistence, safe-point kill-switch &
//! pause/cancel controls, quota envelope checks, `one_shot` worker calls with `Observer` wiring,
//! `StepExecutor` execution, rollback/replan/fail recovery, and role crediting.
//!
//! Coding-specific phases (`research`, `plan`, `synthesize`, `harden`, `audit`, `conformance`) live
//! in `pipeline-coding` (L3) behind [`PhasePipeline`].

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::LocalBoxFuture;
use harness_protocol::{RunEvent, RunEventKind, TERMINAL};
use harness_security::{policy, redact};
use harness_store::{EventLog, RunStore};
use serde_json::{Value, json};

use crate::checkpoints::Checkpoints;
use crate::executor::{self, Config as ExecConfig, ExecResult, StepExecutor};
use crate::handoff::{self, HandoffPacket};
use crate::observer::{FanoutObserver, ObserveEvent, Observer};
use crate::plan::Plan;
use crate::quota::{Allowance, QuotaLedger, bounded_envelope, is_subscription};
use crate::record::{ConfigDrift, HandoffStore, RunConfig, RunRecord, config_drift, load_run, recent_runs, save_run, short_id};
use crate::roster::{Candidate, Outcome, Roster, Runnable};
use crate::tape::TapeObserver;
use crate::transport::{ControlRequest, Isolation, RunControls};
use crate::types::Role;
use crate::worker::{EventSink, TaskPacket, WorkerEvent, WorkerResult};

pub type EventListener = Arc<dyn Fn(Value) + Send + Sync>;

fn now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

fn json_min<T: PartialOrd + Copy>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(x), Some(y)) => Some(if y < x { y } else { x }),
        (x, None) => x,
        (None, y) => y,
    }
}

/// `<home>/orchestrator/<run_id>/` — where a run's readable artifacts live.
pub fn artifacts_dir(home: &Path, run_id: &str) -> PathBuf {
    home.join("orchestrator").join(run_id)
}

pub fn load(runs: &dyn RunStore, run_id: &str) -> Option<RunRecord> {
    load_run(runs, run_id).ok().flatten().map(|(r, _)| r)
}

pub fn load_versioned(runs: &dyn RunStore, run_id: &str) -> Option<(RunRecord, u64)> {
    load_run(runs, run_id).ok().flatten()
}

pub fn recent(runs: &dyn RunStore, limit: usize) -> Vec<RunRecord> {
    recent_runs(runs, limit)
}

struct ExecControls(Arc<dyn RunControls>);

impl executor::Controls for ExecControls {
    fn pending(&self) -> Option<String> {
        self.0.pending().map(|r| r.kind)
    }
    fn pending_request(&self) -> Option<ControlRequest> {
        self.0.pending()
    }
    fn clear(&self) {
        self.0.clear();
    }
}

/// Adapts a [`RunControls`] handle into [`executor::Controls`].
pub fn exec_controls(controls: Arc<dyn RunControls>) -> Arc<dyn executor::Controls> {
    Arc::new(ExecControls(controls))
}

/// Everything the generic [`Kernel`] needs from the host/world besides its goal.
pub struct KernelWorld<'a> {
    pub roster: &'a mut dyn Roster,
    pub runs: &'a dyn RunStore,
    pub events: &'a dyn EventLog,
    pub handoffs: &'a dyn HandoffStore,
    pub quota: &'a dyn QuotaLedger,
    pub checkpoints: &'a dyn Checkpoints,
    pub on_event: Option<EventListener>,
    pub observers: Vec<Arc<dyn Observer>>,
    pub controls: Option<Arc<dyn RunControls>>,
    pub isolation: Option<Arc<dyn Isolation>>,
    pub home: PathBuf,
}

/// Pipeline-specific phase driver invoked by [`Kernel::run_with`].
pub trait PhasePipeline {
    /// Initial state when starting a fresh run without an existing plan.
    fn initial_state(&self, record: &RunRecord, config: &RunConfig) -> String;

    /// Executes one state of the run loop. Returns `false` if the state is not driven further (stopping the loop).
    fn step<'a>(&'a mut self, kernel: &'a mut Kernel<'_>, state: &'a str, feedback: &'a mut Vec<String>) -> LocalBoxFuture<'a, bool>;

    /// Called after each state transition (e.g. to write human-readable artifacts).
    fn on_transition(&self, _record: &RunRecord, _home: &Path) {}

    /// Called once when the run loop exits (done, failed, paused, cancelled, budget_exhausted).
    fn on_finish(&mut self, _kernel: &mut Kernel<'_>) {}
}

/// The durable L2 orchestrator kernel.
pub struct Kernel<'a> {
    pub record: RunRecord,
    pub plan: Option<Plan>,
    pub run_version: Option<u64>,
    pub project: String,
    pub config: RunConfig,
    pub roster: &'a mut dyn Roster,
    pub runs: &'a dyn RunStore,
    pub events: &'a dyn EventLog,
    pub handoffs: &'a dyn HandoffStore,
    pub quota: &'a dyn QuotaLedger,
    pub checkpoints: &'a dyn Checkpoints,
    pub on_event: Option<EventListener>,
    pub observers: Vec<Arc<dyn Observer>>,
    pub observer: FanoutObserver,
    pub controls: Option<Arc<dyn RunControls>>,
    pub isolation: Option<Arc<dyn Isolation>>,
    pub home: PathBuf,
    pub exec_families: HashSet<String>,
    pub resume_packet: Option<HandoffPacket>,
    pub recovery_note: String,
    pub benched: Vec<String>,
}

impl<'a> Kernel<'a> {
    pub fn new(
        goal: &str,
        project: &str,
        config: RunConfig,
        world: KernelWorld<'a>,
        run_id: Option<&str>,
        task_class: Option<&str>,
        session_id: Option<&str>,
    ) -> Self {
        let project = std::fs::canonicalize(project).map_or_else(|_| project.to_owned(), |p| p.to_string_lossy().into_owned());
        let id = run_id.map_or_else(|| format!("run-{}", short_id()), str::to_owned);
        let class = task_class.unwrap_or("general");
        let record = RunRecord::new(&id, goal, &project, class, session_id);
        Self::with_record(record, config, world)
    }

    pub fn with_record(mut record: RunRecord, config: RunConfig, world: KernelWorld<'a>) -> Self {
        let drift: ConfigDrift = config_drift(&record, &config);
        if !drift.changed.is_empty() {
            record.warnings.push(format!("resumed with changed settings: {}", drift.changed.join("; ")));
        }
        record.config = Some(config.clone());
        let plan = record.plan.as_ref().and_then(|p| Plan::from_json(p).ok());
        let project = std::fs::canonicalize(&record.cwd).map_or_else(|_| record.cwd.clone(), |p| p.to_string_lossy().into_owned());
        let run_version = world.runs.load_run(&record.run_id).ok().map(|v| v.version);

        // Wire the durable step tape as an Observer by default if not already provided.
        let mut observers = world.observers;
        let art_dir = artifacts_dir(&world.home, &record.run_id);
        observers.push(Arc::new(TapeObserver::new(&art_dir, &record.run_id)));
        let observer = FanoutObserver::new(observers.clone());

        Self {
            project,
            plan,
            run_version,
            record,
            config,
            roster: world.roster,
            runs: world.runs,
            events: world.events,
            handoffs: world.handoffs,
            quota: world.quota,
            checkpoints: world.checkpoints,
            on_event: world.on_event,
            observers,
            observer,
            controls: world.controls,
            isolation: world.isolation,
            home: world.home,
            exec_families: HashSet::new(),
            resume_packet: None,
            recovery_note: String::new(),
            benched: Vec::new(),
        }
    }

    pub fn artifacts_dir(&self) -> PathBuf {
        artifacts_dir(&self.home, &self.record.run_id)
    }

    /// Saves the record. The kernel's record is the run's state: when a step saved itself since (the executor writes
    /// its steps as they go), the newer version is read and the save retried, never silently dropped (audit R9).
    pub fn persist(&mut self) {
        self.record.updated = now();
        for _ in 0..3 {
            match save_run(self.runs, &self.record, self.run_version) {
                Ok(v) => {
                    self.run_version = Some(v);
                    return;
                }
                Err(harness_store::StoreError::Conflict(_)) => match self.runs.load_run(&self.record.run_id) {
                    Ok(stored) => self.run_version = Some(stored.version),
                    Err(_) => break,
                },
                Err(_) => break,
            }
        }
        let note = "the run's record could not be saved; `cordata status` may show an older state".to_owned();
        if !self.record.warnings.contains(&note) {
            self.record.warnings.push(note);
        }
    }

    pub fn transition(&mut self, state: &str, detail: Value) {
        self.transition_with(state, detail, &|_| {});
    }

    pub fn transition_with(&mut self, state: &str, detail: Value, on_transition: &dyn Fn(&RunRecord)) {
        self.record.state = state.to_owned();
        let mut entry = serde_json::Map::new();
        entry.insert("ts".into(), json!(now()));
        entry.insert("state".into(), json!(state));
        for (k, v) in detail.as_object().cloned().unwrap_or_default() {
            if !v.is_null() {
                entry.insert(k, v);
            }
        }
        let entry = Value::Object(entry);
        self.record.history.push(entry.clone());
        if let Some(plan) = &self.plan {
            self.record.plan = Some(plan.to_json());
        }
        if TERMINAL.contains(&state) || state == "paused" {
            self.record.usage = self.quota.run_usage(&self.record.run_id);
        }
        self.persist();
        let mut payload = json!({"run_id": self.record.run_id});
        payload.as_object_mut().expect("object").extend(entry.as_object().cloned().unwrap_or_default());
        let _ = self.events.append("orchestrator", &payload);
        self.emit(RunEventKind::State, entry);
        on_transition(&self.record);
        if matches!(state, "done" | "failed") {
            self.credit(state == "done");
        }
    }

    pub fn emit(&self, kind: RunEventKind, payload: Value) {
        let event = RunEvent::to_value(kind, &self.record.run_id, payload);
        if let Some(listener) = &self.on_event {
            listener(event.clone());
        }
        self.observer.on(&ObserveEvent::RunEvent {
            kind,
            run_id: &self.record.run_id,
            event: &event,
        });
        if kind.durable() {
            let scrubbed = redact::scrub(&event.to_string()).0;
            if let Ok(value) = serde_json::from_str::<Value>(&scrubbed) {
                let _ = self.events.append("orchestrator_event", &value);
            }
        }
    }

    pub fn emit_usage(&self) {
        let rows = self.quota.run_usage(&self.record.run_id);
        let sum_i = |k: &str| rows.iter().map(|r| r.get(k).and_then(Value::as_i64).unwrap_or(0)).sum::<i64>();
        let cost: f64 = rows.iter().map(|r| r.get("cost_usd").and_then(Value::as_f64).unwrap_or(0.0)).sum::<f64>() + 0.0;
        let envelope = bounded_envelope(self.quota, &self.record.run_id, Some(self.config.max_usd), self.config.max_tokens, self.config.max_usd_explicit);
        self.emit(
            RunEventKind::Usage,
            json!({
                "pods": rows,
                "totals": {
                    "tokens_in": sum_i("tokens_in"),
                    "tokens_out": sum_i("tokens_out"),
                    "cost_usd": (cost * 1e4).round() / 1e4,
                    "calls": sum_i("calls")
                },
                "pools": self.quota.states(),
                "envelope": envelope
            }),
        );
    }

    pub fn pool_id(&self, c: &Runnable) -> String {
        self.quota.pool_id_for(&c.candidate.family, c.candidate.model.as_deref())
    }

    pub fn level(&self, c: &Runnable) -> &'static str {
        self.quota.level(&c.candidate.family, c.candidate.model.as_deref())
    }

    pub fn usable(&self, ranked: Vec<Runnable>) -> Vec<Runnable> {
        ranked.into_iter().filter(|c| matches!(self.level(c), "ok" | "soft")).collect()
    }

    pub fn rank(&mut self, role: &str) -> Vec<Runnable> {
        let class = self.record.task_class.clone();
        self.roster.rank(role, &class, &HashSet::new())
    }

    pub fn observe(&mut self, role: &str, candidate: &Candidate, outcome: Outcome) {
        let class = self.record.task_class.clone();
        self.roster.observe(role, &class, candidate, &outcome);
    }

    /// What the run's budget has left. Without an explicit `--max-usd` its dollars count pay-as-you-go spend only.
    pub fn envelope_left(&self) -> (Option<f64>, Option<i64>, bool) {
        let env = bounded_envelope(self.quota, &self.record.run_id, Some(self.config.max_usd), self.config.max_tokens, self.config.max_usd_explicit);
        (env.remaining_usd, env.remaining_tokens, env.exhausted)
    }

    /// Why nothing can run here, asked of every worker the roster ranks before the run spends anything (audit H11):
    /// `Err` with each worker's reason when no worker of the plan or execute role can run at all.
    pub fn preflight(&mut self) -> Result<(), String> {
        let mut reasons: Vec<String> = Vec::new();
        for role in ["plan", "execute"] {
            let ranked = self.rank(role);
            if ranked.is_empty() {
                continue;
            }
            let mut ok = false;
            for c in &ranked {
                match c.worker.preflight() {
                    None => ok = true,
                    Some(why) => {
                        let line = format!("{}: {why}", c.candidate.worker_id);
                        if !reasons.contains(&line) {
                            reasons.push(line);
                        }
                    }
                }
            }
            if !ok {
                return Err(format!("no worker can run the {role} role here: {}", reasons.join("; ")));
            }
        }
        Ok(())
    }

    /// Rewards at the end of a run.
    pub fn credit(&mut self, ok: bool) {
        let tier1_ok = self.record.audit.as_ref().and_then(|a| a.get("tier1_ok")).and_then(Value::as_bool).unwrap_or(ok);
        let reward = if ok { 1.0 } else if tier1_ok { -0.25 } else { -1.0 };
        let mut by_role: Vec<(String, Vec<String>)> = Vec::new();
        for role in ["research", "plan", "execute", "harden", "audit", "conformance"] {
            let observed = if matches!(role, "research" | "conformance") { "plan" } else { role };
            let keys = self.record.workers_of(role).to_vec();
            match by_role.iter_mut().find(|(r, _)| r == observed) {
                Some((_, existing)) => existing.extend(keys),
                None => by_role.push((observed.to_owned(), keys)),
            }
        }
        for (role, keys) in by_role {
            let mut used: Vec<String> = Vec::new();
            for k in keys {
                if !used.contains(&k) {
                    used.push(k);
                }
            }
            if used.is_empty() {
                continue;
            }
            let ranked = self.rank(&role);
            for key in used {
                if let Some(r) = ranked.iter().find(|r| r.key() == key) {
                    self.observe(&role, &r.candidate.clone(), Outcome { ok, reward: Some(reward), final_: true, ..Default::default() });
                }
            }
        }
    }

    /// One worker call. `role` is the worker's role (what its sandbox allows); `label` is the phase label.
    #[allow(clippy::too_many_arguments)]
    pub async fn one_shot(
        &mut self,
        role: Role,
        candidate: &Runnable,
        prompt: &str,
        schema: Option<Value>,
        scope: Vec<String>,
        timeout: f64,
        label: &str,
    ) -> WorkerResult {
        let (usd, tokens, _) = self.envelope_left();
        let allowance = self.quota.step_allowance(&candidate.candidate.family, candidate.candidate.model.as_deref());
        let mut task = TaskPacket::new(&format!("{}:{label}:{}", self.record.run_id, self.record.history.len()), role, prompt, &self.project);
        task.file_scope = scope;
        // A subscription's dollars are a list-price estimate: the run's budget bounds them only when set explicitly.
        let usd = usd.filter(|_| self.config.max_usd_explicit || !is_subscription(&candidate.candidate.family));
        task.budget_usd = self.quota.hold_back(&self.record.run_id, json_min(usd, if let Allowance::Usd(v) = allowance { Some(v) } else { None }));
        task.budget_tokens = json_min(tokens, if let Allowance::Tokens(v) = allowance { Some(v) } else { None });
        task.timeout_s = timeout;
        task.model = candidate.candidate.model.clone();
        task.effort = candidate.candidate.effort.clone();
        task.json_schema = schema;
        let pool = self.pool_id(candidate);
        self.emit(RunEventKind::Dispatch, json!({"role": label, "worker": candidate.key(), "pool_id": pool}));
        self.observer.on(&ObserveEvent::TaskPrompt {
            run_id: &self.record.run_id,
            step_id: label,
            attempt: 1,
            task_id: &task.task_id,
            role: task.role,
            model: task.model.as_deref(),
            prompt: &task.prompt,
        });
        let sink: EventSink = {
            let listener = self.on_event.clone();
            let observer = self.observer.clone();
            let (run_id, label_str, key, pool) = (self.record.run_id.clone(), label.to_owned(), candidate.key(), pool.clone());
            Arc::new(move |event: WorkerEvent| {
                if event.event_type == "done" {
                    return;
                }
                let payload = serde_json::from_str::<Value>(&redact::scrub(&event.payload.to_string()).0).unwrap_or(json!({}));
                observer.on(&ObserveEvent::WorkerEvent {
                    run_id: &run_id,
                    step_id: &label_str,
                    attempt: 1,
                    event_type: &event.event_type,
                    payload: &payload,
                });
                if let Some(l) = &listener {
                    l(json!({
                        "kind": RunEventKind::Worker.as_str(),
                        "run_id": run_id,
                        "step_id": label_str,
                        "role": label_str,
                        "worker": key,
                        "pool_id": pool,
                        "event_type": event.event_type,
                        "payload": payload
                    }));
                }
            })
        };
        let result = candidate.worker.run(task, sink).await;
        let res_json = serde_json::to_value(&result).unwrap_or(json!({}));
        self.observer.on(&ObserveEvent::TaskResult {
            run_id: &self.record.run_id,
            step_id: label,
            attempt: 1,
            status: &result.status,
            result: &res_json,
        });
        let model = candidate.candidate.model.clone().or_else(|| result.model.clone());
        self.quota.record_result(&self.record.run_id, Some(label), &candidate.candidate.family, model.as_deref(), &result.usage_outcome(), Some(label), Some(&candidate.key()));
        self.record.workers.entry(label.to_owned()).or_default().push(candidate.key());
        self.emit_usage();
        result
    }

    /// Executes `plan` through [`StepExecutor`] with `cfg` and records step results, handoffs, workers, and families.
    pub async fn execute_plan(&mut self, mut cfg: ExecConfig, plan: Plan, candidates: Vec<Runnable>, fix_pass: bool) -> (ExecResult, Plan) {
        if cfg.observers.is_empty() {
            cfg.observers = self.observers.clone();
        }
        cfg.max_usd_explicit = self.config.max_usd_explicit;
        let ex = StepExecutor::new(
            &self.record.run_id,
            Path::new(&self.project),
            plan,
            candidates.clone(),
            self.runs,
            self.events,
            self.handoffs,
            self.quota,
            self.checkpoints,
            cfg,
        );
        let result = ex.run().await;
        self.record.epochs = ex.epochs.lock().unwrap().clone();
        let ran_plan = ex.plan.lock().unwrap().clone();
        let used_candidates = ex.candidates.lock().unwrap().clone();
        drop(ex);
        if let Ok(v) = self.runs.load_run(&self.record.run_id) {
            self.run_version = Some(v.version);
        }
        for note in &result.warnings {
            if !self.record.warnings.contains(note) {
                self.record.warnings.push(note.clone());
            }
        }
        for key in &result.benched {
            if !self.benched.contains(key) {
                self.record.warnings.push(format!("{key} gave up after a refused command; the rest of the run prefers other workers"));
                self.benched.push(key.clone());
            }
        }
        if !fix_pass {
            self.plan = Some(ran_plan.clone());
        }
        self.record.handoffs.extend(result.handoffs.iter().map(|p| p.handoff_id.clone()));
        for (step_id, rows) in &result.results {
            self.record.step_log.entry(step_id.clone()).or_default().extend(rows.iter().cloned());
        }
        for key in &result.workers_used {
            self.record.workers.entry("execute".into()).or_default().push(key.clone());
        }
        for c in &used_candidates {
            if result.workers_used.contains(&c.key()) {
                self.exec_families.insert(c.candidate.model_family.clone());
            }
        }
        self.emit_usage();
        (result, ran_plan)
    }

    /// Saves discarded working-tree changes as a patch before restoring `start_checkpoint`.
    pub fn keep_discarded(&mut self, why: &str) {
        let Some(start) = self.record.start_checkpoint.clone() else { return };
        let (patch, stat) = self.checkpoints.diff_since(Path::new(&self.project), &start, None);
        if patch.trim().is_empty() {
            return;
        }
        let target = self.artifacts_dir();
        if std::fs::create_dir_all(&target).is_err() {
            return;
        }
        let file = target.join(format!("discarded-{:03}.patch", self.record.history.len()));
        let last = stat.trim().lines().last().unwrap_or("");
        if std::fs::write(&file, format!("# discarded by the orchestrator: {why}\n# {last}\n{patch}")).is_ok() {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600));
            self.record.warnings.push(format!("work discarded by a restore ({why}) was saved to {}", file.display()));
        }
    }

    pub fn restore_start(&self) -> Option<bool> {
        let start = self.record.start_checkpoint.as_deref()?;
        Some(self.checkpoints.restore(Path::new(&self.project), start, None, &self.record.run_id).ok)
    }

    pub fn replan_or_fail(&mut self, reasons: &[String], why: &str) {
        self.replan_or_fail_with(reasons, why, &|_| {});
    }

    pub fn replan_or_fail_with(&mut self, reasons: &[String], why: &str, on_transition: &dyn Fn(&RunRecord)) {
        self.record.rounds = 0;
        if self.record.replans < self.config.max_replans {
            self.record.replans += 1;
            self.record.drift_retries = 0;
            self.keep_discarded(why);
            self.restore_start();
            self.plan = None;
            self.record.plan = None;
            self.exec_families.clear();
            self.record.workers.insert("execute".into(), Vec::new());
            self.transition_with("plan", json!({"replan": self.record.replans, "why": why, "reasons": reasons.iter().take(20).collect::<Vec<_>>()}), on_transition);
        } else {
            self.fail_with(&format!("{why}: {}", reasons.iter().take(5).cloned().collect::<Vec<_>>().join("; ")), on_transition);
        }
    }

    pub fn fail(&mut self, reason: &str) {
        self.fail_with(reason, &|_| {});
    }

    pub fn fail_with(&mut self, reason: &str, on_transition: &dyn Fn(&RunRecord)) {
        self.record.reason = reason.to_owned();
        self.keep_discarded(&reason.chars().take(120).collect::<String>());
        let restored = self.restore_start();
        self.transition_with("failed", json!({"reason": reason, "restored": restored}), on_transition);
    }

    /// At the top of the loop, between phases: honour halt kill-switch, pause, or cancel.
    pub fn safe_point(&mut self) -> bool {
        self.safe_point_with(&|_| {})
    }

    pub fn safe_point_with(&mut self, on_transition: &dyn Fn(&RunRecord)) -> bool {
        if let Some(why) = policy::halted() {
            self.record.resume_state = Some(self.record.state.clone());
            self.record.reason = why;
            self.emit(RunEventKind::Paused, json!({"reason": "halted", "state": self.record.state}));
            let resume = self.record.resume_state.clone();
            self.transition_with("paused", json!({"reason": "halted", "resume": resume}), on_transition);
            return true;
        }
        let Some(req) = self.controls.as_ref().and_then(|c| c.pending()) else { return false };
        if req.kind == "pause" {
            self.record.resume_state = Some(self.record.state.clone());
            self.record.reason = "paused by the person".into();
            self.emit(RunEventKind::Paused, json!({"reason": "user_pause", "state": self.record.state}));
            let (resume, by) = (self.record.resume_state.clone(), req.by.clone());
            self.transition_with("paused", json!({"reason": "user_pause", "resume": resume, "by": (!by.is_empty()).then_some(by)}), on_transition);
            if let Some(c) = &self.controls {
                c.clear();
            }
            return true;
        }
        self.cancel_with(&req, on_transition);
        true
    }

    pub fn cancel(&mut self, req: &ControlRequest) {
        self.cancel_with(req, &|_| {});
    }

    pub fn cancel_with(&mut self, req: &ControlRequest, on_transition: &dyn Fn(&RunRecord)) {
        self.record.reason = "cancelled by the person".into();
        let mut restored = None;
        if req.restore && self.record.start_checkpoint.is_some() {
            self.keep_discarded("cancelled with restore");
            restored = self.restore_start();
        }
        let reason = self.record.reason.clone();
        self.transition_with("cancelled", json!({"reason": reason, "restored": restored, "by": (!req.by.is_empty()).then(|| req.by.clone())}), on_transition);
        if let Some(c) = &self.controls {
            c.clear();
        }
    }

    pub fn interrupted(&mut self) {
        self.interrupted_with(&|_| {});
    }

    pub fn interrupted_with(&mut self, on_transition: &dyn Fn(&RunRecord)) {
        if !TERMINAL.contains(&self.record.state.as_str()) {
            if self.record.reason.is_empty() {
                self.record.reason = "cancelled — the run stopped where it was (its work is kept)".into();
            }
            let reason = self.record.reason.clone();
            self.transition_with("cancelled", json!({"reason": reason}), on_transition);
        }
    }

    pub async fn run_with<P: PhasePipeline>(&mut self, pipeline: &mut P) -> &RunRecord {
        let home = self.home.clone();
        if self.record.start_checkpoint.is_none() {
            let snap = self.checkpoints.take(Path::new(&self.project), &self.record.run_id, "plan-start", &self.record.goal.chars().take(80).collect::<String>());
            self.record.start_checkpoint = if snap.ok { snap.id.clone() } else { None };
            if !snap.ok {
                self.record.warnings.push(format!("no plan-start checkpoint ({}); a failed run cannot be rolled back", snap.reason));
            }
            if let Err(why) = self.preflight() {
                // Before any worker is paid: name what is missing instead of failing every call on its own.
                self.record.reason = why.clone();
                self.transition_with("failed", json!({"reason": why, "preflight": true}), &|r| pipeline.on_transition(r, &home));
                pipeline.on_finish(self);
                return &self.record;
            }
            let first = pipeline.initial_state(&self.record, &self.config);
            self.transition_with(&first, json!({}), &|r| pipeline.on_transition(r, &home));
        }
        if self.record.state == "paused" {
            self.resume_packet = handoff::for_session(self.handoffs, &self.record.run_id).pop();
            self.record.reason.clear();
            let back_to = self.record.resume_state.take().unwrap_or_else(|| "execute".into());
            let packet = self.resume_packet.as_ref().map(|p| p.handoff_id.clone());
            self.transition_with(&back_to, json!({"resumed": true, "handoff": packet}), &|r| pipeline.on_transition(r, &home));
        }
        let mut feedback: Vec<String> = Vec::new();
        while !TERMINAL.contains(&self.record.state.as_str()) && self.record.state != "paused" {
            if self.safe_point_with(&|r| pipeline.on_transition(r, &home)) {
                break;
            }
            let state = self.record.state.clone();
            if self.envelope_left().2 {
                self.record.reason = "the plan's budget envelope is spent".into();
                self.transition_with("budget_exhausted", json!({}), &|r| pipeline.on_transition(r, &home));
                break;
            }
            if !pipeline.step(self, &state, &mut feedback).await {
                break;
            }
        }
        pipeline.on_finish(self);
        &self.record
    }
}

/// Starts a run driver in the background on a single-threaded async runtime and returns a [`RunHandle`]
/// streaming typed [`RunEvent`]s and accepting [`ControlCommand`]s (harness RFC M7).
pub fn start<F, Fut>(drive: F) -> crate::transport::RunHandle
where
    F: FnOnce(EventListener, Arc<dyn RunControls>) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + 'static,
{
    use futures::channel::mpsc;
    use harness_protocol::ControlCommand;

    let (event_tx, event_rx) = mpsc::unbounded::<RunEvent>();
    let (ctrl_tx, ctrl_rx) = mpsc::channel::<ControlCommand>(64);
    let controls: Arc<dyn RunControls> = Arc::new(crate::transport::ChannelControls::new(ctrl_rx));
    let on_event: EventListener = Arc::new(move |value: Value| {
        if let Ok(event) = RunEvent::from_value(value) {
            let _ = event_tx.unbounded_send(event);
        }
    });
    let _ = std::thread::Builder::new()
        .name("harness-orchestra-run".into())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else {
                return;
            };
            rt.block_on(drive(on_event, controls));
        });
    crate::transport::RunHandle {
        events: Box::pin(event_rx),
        control: ctrl_tx,
    }
}

/// Convenience wrapper around [`start`] that constructs a `'static` [`Kernel`] and [`PhasePipeline`] inside the run thread.
pub fn start_kernel<P, B>(build: B) -> crate::transport::RunHandle
where
    B: FnOnce() -> (Kernel<'static>, P) + Send + 'static,
    P: PhasePipeline + 'static,
{
    start(move |on_event, controls| async move {
        let (mut kernel, mut pipeline) = build();
        let prev_listener = kernel.on_event.take();
        kernel.on_event = Some(Arc::new(move |v| {
            on_event(v.clone());
            if let Some(prev) = &prev_listener {
                prev(v);
            }
        }));
        kernel.controls = Some(match kernel.controls.take() {
            Some(prev) => Arc::new(crate::transport::CombinedControls::new(controls, prev)),
            None => controls,
        });
        kernel.run_with(&mut pipeline).await;
    })
}

#[cfg(test)]
mod start_tests {
    use super::*;
    use crate::checkpoints::{Checkpoints, RestoreReport, Snapshot};
    use crate::quota::NoopQuota;
    use crate::roster::StaticRoster;
    use futures::StreamExt;
    use harness_protocol::{ControlCommand, RunEventKind};
    use harness_store::JsonStore;

    struct NoopCp;
    impl Checkpoints for NoopCp {
        fn take(&self, _: &Path, _: &str, _: &str, _: &str) -> Snapshot {
            Snapshot { ok: true, id: Some("snap-1".into()), reason: String::new() }
        }
        fn restore(&self, _: &Path, _: &str, _: Option<&[String]>, _: &str) -> RestoreReport {
            RestoreReport { ok: true, files: Vec::new(), reason: String::new() }
        }
        fn diff_since(&self, _: &Path, _: &str, _: Option<&[String]>) -> (String, String) {
            (String::new(), String::new())
        }
        fn changes_since(&self, _: &Path, _: &str) -> Option<Vec<String>> {
            Some(Vec::new())
        }
    }

    struct NoopHandoffs;
    impl HandoffStore for NoopHandoffs {
        fn save_handoff(&self, _: &Value) -> harness_store::Result<()> {
            Ok(())
        }
        fn load_handoff(&self, _: &str) -> Option<Value> {
            None
        }
        fn handoffs_for_session(&self, _: &str) -> Vec<Value> {
            Vec::new()
        }
        fn recent_handoffs(&self, _: usize) -> Vec<Value> {
            Vec::new()
        }
    }

    struct TwoPhasePipeline {
        steps: usize,
    }

    impl PhasePipeline for TwoPhasePipeline {
        fn initial_state(&self, _: &RunRecord, _: &RunConfig) -> String {
            "plan".into()
        }

        fn step<'a>(
            &'a mut self,
            kernel: &'a mut Kernel<'_>,
            state: &'a str,
            _: &'a mut Vec<String>,
        ) -> LocalBoxFuture<'a, bool> {
            Box::pin(async move {
                self.steps += 1;
                if state == "plan" {
                    // Yield long enough for a control command to arrive before the next safe_point.
                    tokio::time::sleep(std::time::Duration::from_millis(40)).await;
                    kernel.transition("execute", json!({}));
                    true
                } else {
                    kernel.transition("done", json!({}));
                    false
                }
            })
        }
    }

    #[tokio::test]
    async fn start_returns_run_handle_streaming_events_and_handling_pause() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().to_path_buf();
        let project = dir.path().join("proj");
        std::fs::create_dir_all(&project).unwrap();

        let mut handle = start(move |on_event, controls| async move {
            let store = JsonStore::new(home.join("store"));
            let mut roster = StaticRoster::default();
            let quota = NoopQuota;
            let cp = NoopCp;
            let handoffs = NoopHandoffs;
            let world = KernelWorld {
                roster: &mut roster,
                runs: &store,
                events: &store,
                handoffs: &handoffs,
                quota: &quota,
                checkpoints: &cp,
                on_event: Some(on_event),
                observers: Vec::new(),
                controls: Some(controls),
                isolation: None,
                home,
            };
            let mut kernel = Kernel::new("g", &project.to_string_lossy(), RunConfig::default(), world, Some("run-h"), None, None);
            let mut pipeline = TwoPhasePipeline { steps: 0 };
            kernel.run_with(&mut pipeline).await;
        });

        let first = handle.events.next().await.unwrap();
        assert_eq!(first.kind, RunEventKind::State);
        assert_eq!(first.fields.get("state").and_then(Value::as_str), Some("plan"));

        handle
            .control
            .try_send(ControlCommand::Pause { now: false, restore: false, by: "tester".into() })
            .unwrap();

        let mut events = vec![first];
        while let Some(ev) = handle.events.next().await {
            events.push(ev);
        }
        assert!(events.iter().any(|e| e.kind == RunEventKind::Paused));
        let last_state = events
            .iter()
            .rev()
            .find(|e| e.kind == RunEventKind::State)
            .and_then(|e| e.fields.get("state"))
            .and_then(Value::as_str);
        assert_eq!(last_state, Some("paused"));
    }
}
