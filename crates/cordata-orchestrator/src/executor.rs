//! The EXECUTE phase: run a plan's steps in order, each inside a
//! checkpoint, handing off at safe points.
//!
//! For each pending step: **checkpoint** (a failed snapshot degrades the rollback policy to `keep_partial` — never
//! claim a rollback that cannot be done); **pick a worker** (`ok` pools before `soft`, never `hard`/`exhausted`; the
//! plan's envelope is checked first); **bound the step** (the smaller of what the envelope has left and what the pool
//! has before its hard line); **read the result** — completed → done; `quota_limit` → apply the rollback policy, build
//! and save a [`HandoffPacket`], resume the same step on the next pool; failed or out-of-scope → roll back, try another
//! candidate, fail the phase after `max_attempts`.
//!
//! A plan with `depends_on` runs in **waves**: pending steps whose dependencies are done, greedily taken in plan order
//! while their scopes are pairwise disjoint. With an [`Isolation`] a step in a multi-step wave runs in a sandbox of its
//! own; without one the wave shares the tree and a step rolls back only its own scope.
//!
//! Futures here are `Send`-compatible once the stores are; drive them on a Tokio runtime.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use harness_orchestra::{Allowance, EnvelopeState, EpochFence, HandoffStore, Headroom, QuotaLedger, Unit};
use harness_store::{EventLog, RunStore};
use serde_json::{Value, json};

use crate::checkpoints::Checkpoints;
use crate::dispatch::Candidate;
use crate::handoff::{self, Build, HandoffPacket};
use crate::plan::{Plan, Step};
use crate::scope;
use crate::worker::{EventSink, Role, TaskPacket, Worker, WorkerResult};

pub const MAX_ATTEMPTS: usize = 3;

/// A candidate the policy ranked plus the worker that runs it.
#[derive(Clone)]
pub struct Runnable {
    pub candidate: Candidate,
    pub worker: Arc<dyn Worker>,
}

impl Runnable {
    pub fn key(&self) -> String {
        self.candidate.key()
    }
}

#[derive(Debug, Clone, Default)]
pub struct ExecResult {
    /// `completed` | `failed` | `paused` | `budget_exhausted` | `cancelled`
    pub status: String,
    pub reason: String,
    pub handoffs: Vec<HandoffPacket>,
    pub results: BTreeMap<String, Vec<Value>>,
    pub last_packet: Option<HandoffPacket>,
    pub workers_used: Vec<String>,
    /// Files copied back from isolated steps' sandboxes, and harvest conflicts seen on the way.
    pub harvested: Vec<String>,
    pub conflicts: Vec<String>,
    /// Workers that gave up after a refusal (`worker::GAVE_UP`), this run: passed over while another can take the step.
    pub benched: Vec<String>,
}

/// Starts the `blocked_reason` of a step that is waiting on a question (the window tells these from a permission gate).
pub const ASKS: &str = "asks: ";

/// Where a parked step ended up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Parked {
    Answered,
    Paused,
    Cancelled,
    TimedOut,
}

/// The person's words, as they ride on a step's task.
pub fn direction_line(text: &str) -> String {
    format!("Direction from the person, their answer to what you stopped to ask (follow it where it differs from the above): {text}")
}

fn unix_now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// The person's pause/cancel (`control.Controls`): asked before each worker call and between waves.
pub trait Controls: Send + Sync {
    /// `"pause"` or `"cancel"` when one was requested.
    fn pending(&self) -> Option<String>;
    /// Full request when one was requested.
    fn pending_request(&self) -> Option<crate::machine::ControlRequest> {
        None
    }
    /// Clears the pending request once handled.
    fn clear(&self) {}
}

#[derive(Debug, Clone)]
pub struct SandboxHandle {
    pub root: PathBuf,
    pub id: String,
}

#[derive(Debug, Clone, Default)]
pub struct Harvest {
    pub written: Vec<String>,
    pub deleted: Vec<String>,
    pub conflicts: Vec<String>,
    pub skipped: Vec<String>,
}

/// Per-step copy-on-write sandboxes (`synthesizer.py`). `create` failing means "run this step in the shared tree".
pub trait Isolation: Send + Sync {
    fn create(&self, project: &Path, label: &str, scope: &[String]) -> Result<SandboxHandle, String>;
    fn harvest(&self, sandbox: &SandboxHandle, changed: &[String], scope: &[String]) -> Harvest;
    fn discard(&self, sandbox: &SandboxHandle);
}

type Rerank = Box<dyn Fn(&Step, &[Runnable]) -> Vec<Runnable> + Send + Sync>;
type Listener = Arc<dyn Fn(Value) + Send + Sync>;
/// Checks that the tree at a path still builds: `None` when it does, else the compiler's words.
pub type StepCheck = Arc<dyn Fn(PathBuf) -> futures::future::BoxFuture<'static, Option<String>> + Send + Sync>;

pub struct Config {
    pub timeout_s: f64,
    pub extra_prompt: String,
    pub start_packet: Option<HandoffPacket>,
    pub max_attempts: usize,
    /// candidate key → (tier rank, unit price); routes high/low-complexity steps.
    pub profile: HashMap<String, (i64, f64)>,
    pub max_parallel: usize,
    /// A recovery pass: take candidates in the dispatcher's order whatever their pool's level (`ok` or `soft`).
    pub strongest_first: bool,
    pub isolate: bool,
    pub on_event: Option<Listener>,
    pub on_usage: Option<Listener>,
    pub controls: Option<Arc<dyn Controls>>,
    pub isolation: Option<Arc<dyn Isolation>>,
    /// Per-step routing: may only reorder the list it is given.
    pub rerank: Option<Rerank>,
    /// The run's message bus: workers that speak MCP get a pass to it; the others see a digest of it in their prompt.
    pub bus: Option<Arc<cordata_bus::Bus>>,
    /// Workers benched by an earlier pass of this run (`ExecResult::benched`).
    pub benched: Vec<String>,
    pub artifacts_dir: Option<PathBuf>,
    /// Run after every step that changed build inputs, where the step's work is, before the work is taken. A step
    /// whose change does not build has failed: caught here it costs one retry, caught at the audit it costs the run.
    pub step_check: Option<StepCheck>,
    /// How long a step that said it is blocked waits for the person's answer (`RunConfig::blocked_wait_s`). `0`: it
    /// does not park, and what it asked is just why that attempt failed.
    pub blocked_wait_s: f64,
    /// Initial H-11 epoch fence (seeded from `RunRecord::epochs` across pause/resume).
    pub epochs: EpochFence,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            timeout_s: 1800.0,
            extra_prompt: String::new(),
            start_packet: None,
            max_attempts: MAX_ATTEMPTS,
            profile: HashMap::new(),
            max_parallel: 3,
            strongest_first: false,
            isolate: true,
            on_event: None,
            on_usage: None,
            controls: None,
            isolation: None,
            rerank: None,
            bus: None,
            benched: Vec::new(),
            artifacts_dir: None,
            step_check: None,
            blocked_wait_s: 0.0,
            epochs: EpochFence::new(),
        }
    }
}

/// The mutable state one step's attempts share: who ran last, the note it carries, and the retry rotation.
struct StepCtx {
    candidates: Vec<Runnable>,
    current: Option<Runnable>,
    packet: Option<HandoffPacket>,
    scoped: bool,
    /// Every other step's scope in the same wave: their files are theirs, not stray writes of this step.
    sibling_scope: Vec<String>,
    reason: String,
    last_packet: Option<HandoffPacket>,
    isolated: bool,
    sandbox: Option<SandboxHandle>,
    /// Steps running at once in this wave, and this step's reserved share of what the run had left when the wave
    /// formed, less what its own attempts spent: a retry spends from its share, never from a sibling's.
    wave: usize,
    share: (Option<f64>, Option<i64>),
    /// Per pool, this step's share of the headroom it saw first, less its own spend in that pool's unit.
    pool_share: HashMap<String, f64>,
}

impl StepCtx {
    fn new(candidates: Vec<Runnable>, current: Option<Runnable>, packet: Option<HandoffPacket>) -> Self {
        Self { candidates, current, packet, scoped: false, sibling_scope: Vec::new(), reason: String::new(), last_packet: None, isolated: false, sandbox: None, wave: 1, share: (None, None), pool_share: HashMap::new() }
    }
}

pub fn step_prompt(plan: &Plan, index: usize, extra: &str) -> String {
    let step = &plan.steps[index];
    let listed = |steps: &[Step], only_done: bool| -> Vec<String> {
        steps.iter().filter(|s| !only_done || matches!(s.status.as_str(), "completed" | "partial")).map(|s| format!("- {}: {}", s.step_id, s.name)).collect()
    };
    let (done, later) = (listed(&plan.steps[..index], true), listed(&plan.steps[index + 1..], false));
    let criteria: Vec<String> = plan
        .acceptance_criteria
        .iter()
        .map(|c| format!("- {} ({}{}): {}", c.id, c.kind, if c.target.is_empty() { String::new() } else { format!(": {}", c.target) }, c.description))
        .collect();
    let parts = [
        format!("Goal of the whole plan: {}", plan.goal),
        format!("You are doing step {} of {}: {} (id {}).\n{}", index + 1, plan.steps.len(), step.name, step.step_id, step.description),
        if done.is_empty() { String::new() } else { format!("Already done:\n{}", done.join("\n")) },
        if later.is_empty() { String::new() } else { format!("Later steps — do NOT do these now:\n{}", later.join("\n")) },
        format!("The plan will be accepted when:\n{}", criteria.join("\n")),
        extra.to_owned(),
    ];
    parts.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n\n")
}

pub struct StepExecutor<'a> {
    run_id: String,
    project: PathBuf,
    pub plan: Mutex<Plan>,
    pub candidates: Mutex<Vec<Runnable>>,
    runs: &'a dyn RunStore,
    events: &'a dyn EventLog,
    handoffs: &'a dyn HandoffStore,
    quota: &'a dyn QuotaLedger,
    checkpoints: &'a dyn Checkpoints,
    cfg: Config,
    pub current: Mutex<Option<Runnable>>,
    pub packet: Mutex<Option<HandoffPacket>>,
    out: Mutex<ExecResult>,
    /// The steps of a wave each built alone but not together. Until the synthesis pass repairs that, no later step
    /// can be judged by a build: it would fail for what it did not break.
    tree_broken: std::sync::atomic::AtomicBool,
    /// task id → the worker running it, while it runs.
    inflight: Mutex<HashMap<String, Arc<dyn Worker>>>,
    /// The bus messages already reported as events.
    bus_reported: Mutex<u64>,
    /// H-11 monotonic epoch fence across steps in this run.
    pub epochs: Mutex<EpochFence>,
}

fn min_opt<T: PartialOrd + Copy>(a: Option<T>, b: Option<T>) -> Option<T> {
    match (a, b) {
        (Some(x), Some(y)) => Some(if y < x { y } else { x }),
        (x, None) => x,
        (None, y) => y,
    }
}

impl<'a> StepExecutor<'a> {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        run_id: &str,
        project: &Path,
        plan: Plan,
        candidates: Vec<Runnable>,
        runs: &'a dyn RunStore,
        events: &'a dyn EventLog,
        handoffs: &'a dyn HandoffStore,
        quota: &'a dyn QuotaLedger,
        checkpoints: &'a dyn Checkpoints,
        mut cfg: Config,
    ) -> Self {
        cfg.max_parallel = cfg.max_parallel.max(1);
        let packet = cfg.start_packet.take();
        let benched = cfg.benched.clone();
        let epochs = std::mem::take(&mut cfg.epochs);
        Self {
            run_id: run_id.into(),
            project: project.to_owned(),
            plan: Mutex::new(plan),
            candidates: Mutex::new(candidates),
            runs,
            events,
            handoffs,
            quota,
            checkpoints,
            cfg,
            current: Mutex::new(None),
            packet: Mutex::new(packet),
            out: Mutex::new(ExecResult { status: "completed".into(), benched, ..Default::default() }),
            tree_broken: std::sync::atomic::AtomicBool::new(false),
            inflight: Mutex::new(HashMap::new()),
            bus_reported: Mutex::new(0),
            epochs: Mutex::new(epochs),
        }
    }

    /// What workers said to each other this wave, as one event (and so into the run's record).
    fn report_bus(&self) {
        let Some(bus) = &self.cfg.bus else { return };
        let mut reported = self.bus_reported.lock().unwrap();
        let fresh: Vec<cordata_bus::Message> = bus.messages().into_iter().filter(|m| m.seq > *reported).collect();
        if let Some(last) = fresh.last() {
            *reported = last.seq;
            drop(reported);
            self.emit(harness_protocol::RunEventKind::BusMessages, json!({"messages": fresh}));
        }
    }


    /// Stores the plan as it stands in the run's record, so `status`, the window and the menu bar see a parked step
    /// while the run is still going (the machine saves its record only when its state changes).
    fn publish_plan(&self) {
        let Some((mut record, version)) = crate::machine::load_versioned(self.runs, &self.run_id) else { return };
        record.plan = Some(self.plan.lock().unwrap().to_json());
        record.updated = unix_now();
        let _ = self.runs.save_run(&self.run_id, &record.to_json(), Some(version));
    }

    /// Parks a step on a question for the person and waits for the answer, up to `blocked_wait_s`. Only the person
    /// answers: a `answer` request in the control file (what `resume --direction` writes to a live run). What the
    /// worker said is the question, shown as data; it never decides the answer.
    async fn park(&self, index: usize, step: &Step, worker: &str, question: &str, why: &str) -> Parked {
        let wait = self.cfg.blocked_wait_s.max(0.0);
        let until = unix_now() + wait;
        let shown = crate::secrets::scrub(question).0;
        self.update_step(index, |s| {
            s.status = "blocked".into();
            s.blocked_reason = Some(format!("{ASKS}{shown}"));
            s.blocked_until = Some(until);
        });
        self.publish_plan();
        let event = json!({"step_id": step.step_id, "worker": worker, "why": why, "question": shown, "wait_s": wait, "until": until,
                           "answer": format!("cordata resume {} --direction \"…\"", self.run_id)});
        self.emit(harness_protocol::RunEventKind::NeedsYou, event.clone());
        let mut durable = json!({"kind": "needs_you", "run_id": self.run_id});
        durable.as_object_mut().expect("object").extend(event.as_object().cloned().unwrap_or_default());
        let _ = self.events.append("orchestrator_event", &durable);
        let started = std::time::Instant::now();
        let outcome = loop {
            if let Some(ctrl) = &self.cfg.controls
                && let Some(req) = ctrl.pending_request()
            {
                match req.kind.as_str() {
                    "answer" if req.step.as_deref().is_none_or(|s| s == step.step_id) => {
                        ctrl.clear();
                        let text: String = req.text.as_deref().unwrap_or("").trim().chars().filter(|c| !c.is_control() || *c == '\n').take(2000).collect();
                        if !text.is_empty() {
                            self.update_step(index, |s| s.description = format!("{}\n\n{}", s.description, direction_line(&text)));
                            self.emit(harness_protocol::RunEventKind::Answered, json!({"step_id": step.step_id, "by": req.by}));
                            break Parked::Answered;
                        }
                    }
                    "pause" => break Parked::Paused,
                    "cancel" => break Parked::Cancelled,
                    _ => {}
                }
            }
            if started.elapsed().as_secs_f64() >= wait {
                break Parked::TimedOut;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        };
        self.update_step(index, |s| {
            s.blocked_until = None;
            // A pause keeps the question on the step: it stays in the person's Needs-you list until it is answered.
            if outcome != Parked::Paused {
                s.blocked_reason = None;
                s.status = "running".into();
            }
        });
        self.publish_plan();
        outcome
    }

    // ------------------------------------------------------------------ plan access

    fn step(&self, index: usize) -> Step {
        self.plan.lock().unwrap().steps[index].clone()
    }

    fn update_step<R>(&self, index: usize, f: impl FnOnce(&mut Step) -> R) -> R {
        f(&mut self.plan.lock().unwrap().steps[index])
    }

    fn out<R>(&self, f: impl FnOnce(&mut ExecResult) -> R) -> R {
        f(&mut self.out.lock().unwrap())
    }

    fn emit(&self, kind: harness_protocol::RunEventKind, payload: Value) {
        if let Some(listener) = &self.cfg.on_event {
            listener(harness_protocol::RunEvent::to_value(kind, &self.run_id, payload));
        }
    }

    // ------------------------------------------------------------------ choosing

    fn level(&self, c: &Runnable) -> &'static str {
        self.quota.level(&c.candidate.family, c.candidate.model.as_deref())
    }

    fn pool_id(&self, c: &Runnable) -> String {
        self.quota.pool_id_for(&c.candidate.family, c.candidate.model.as_deref())
    }

    fn headroom(&self, c: &Runnable) -> f64 {
        self.quota.pool_pct(&c.candidate.family, c.candidate.model.as_deref())
    }

    /// The worker for the next attempt: `ok` pools before `soft` ones; within a level, `high` complexity takes the
    /// highest tier, `low` the lowest unit price (ties: most pool headroom, then list order), `medium` the first.
    pub fn pick(&self, exclude_pools: &HashSet<String>, complexity: &str, candidates: &[Runnable]) -> Option<Runnable> {
        let usable: Vec<&Runnable> = candidates.iter().filter(|c| !exclude_pools.contains(&self.pool_id(c))).collect();
        if self.cfg.strongest_first {
            return usable.into_iter().find(|c| matches!(self.level(c), "ok" | "soft")).cloned();
        }
        for wanted in ["ok", "soft"] {
            let at_level: Vec<&Runnable> = usable.iter().copied().filter(|c| self.level(c) == wanted).collect();
            if at_level.is_empty() {
                continue;
            }
            if !matches!(complexity, "high" | "low") || self.cfg.profile.is_empty() {
                return Some(at_level[0].clone());
            }
            let key = |position: usize, c: &Runnable| {
                let (tier, price) = self.cfg.profile.get(&c.key()).copied().unwrap_or((1, f64::INFINITY));
                let primary = if complexity == "high" { -(tier as f64) } else { price };
                (primary, self.headroom(c), position)
            };
            let best = at_level.iter().enumerate().min_by(|(ia, a), (ib, b)| {
                let (ka, kb) = (key(*ia, a), key(*ib, b));
                ka.0.total_cmp(&kb.0).then(ka.1.total_cmp(&kb.1)).then(ka.2.cmp(&kb.2))
            });
            return best.map(|(_, c)| (*c).clone());
        }
        None
    }

    /// `pick` past the workers that failed this step or are benched for the run, while any other is usable: a retry by
    /// the same worker that just failed mostly fails the same way.
    fn pick_fresh(&self, exclude_pools: &HashSet<String>, failed: &HashSet<String>, complexity: &str, candidates: &[Runnable]) -> Option<Runnable> {
        let benched = self.out(|o| o.benched.clone());
        let fresh: Vec<Runnable> = candidates.iter().filter(|c| !failed.contains(&c.key()) && !benched.contains(&c.key())).cloned().collect();
        // A benched worker is never the fallback: with only benched workers left the step pauses instead of looping.
        let unbenched: Vec<Runnable> = candidates.iter().filter(|c| !benched.contains(&c.key())).cloned().collect();
        self.pick(exclude_pools, complexity, &fresh).or_else(|| self.pick(exclude_pools, complexity, &unbenched))
    }

    // ------------------------------------------------------------------ the person's controls

    fn requested(&self) -> Option<String> {
        self.cfg.controls.as_ref().and_then(|c| c.pending())
    }

    fn fail_with(&self, ctx: &mut StepCtx, reason: impl Into<String>) {
        let reason = reason.into();
        ctx.reason = reason.clone();
        self.out(|o| o.reason = reason);
    }

    fn user_pause(&self, index: usize, ctx: &mut StepCtx, failures: &[String]) -> &'static str {
        let step = self.step(index);
        let packet = self.packet_for(index, &step, "user_pause", ctx.current.as_ref(), None, failures, false, None);
        ctx.last_packet = Some(packet.clone());
        self.out(|o| o.last_packet = Some(packet.clone()));
        self.fail_with(ctx, "paused by the person");
        self.emit(harness_protocol::RunEventKind::Paused, json!({"step_id": step.step_id, "handoff_id": packet.handoff_id, "reason": "user_pause"}));
        "paused"
    }

    // ------------------------------------------------------------------ the loop

    pub async fn run(&self) -> ExecResult {
        self.out(|o| *o = ExecResult { status: "completed".into(), benched: self.cfg.benched.clone(), ..Default::default() });
        if self.plan.lock().unwrap().steps.iter().any(|s| !s.depends_on.is_empty()) {
            self.run_waves().await;
        } else {
            // Sequential: one context carries the worker, its note and the retry rotation from step to step.
            let mut ctx = StepCtx::new(self.candidates.lock().unwrap().clone(), self.current.lock().unwrap().clone(), self.packet.lock().unwrap().clone());
            let count = self.plan.lock().unwrap().steps.len();
            for index in 0..count {
                if matches!(self.step(index).status.as_str(), "completed" | "skipped") {
                    continue;
                }
                let verdict = self.run_step(index, &mut ctx).await;
                *self.candidates.lock().unwrap() = ctx.candidates.clone();
                *self.current.lock().unwrap() = ctx.current.clone();
                *self.packet.lock().unwrap() = ctx.packet.clone();
                if verdict != "completed" {
                    self.out(|o| o.status = verdict.to_owned());
                    break;
                }
            }
        }
        self.out(|o| o.clone())
    }

    async fn run_waves(&self) {
        let mut start_packet = self.packet.lock().unwrap().clone();
        loop {
            let (done, pending): (HashSet<String>, Vec<Step>) = {
                let plan = self.plan.lock().unwrap();
                let done = plan.steps.iter().filter(|s| matches!(s.status.as_str(), "completed" | "skipped")).map(|s| s.step_id.clone()).collect();
                let pending = plan.steps.iter().filter(|s| !matches!(s.status.as_str(), "completed" | "skipped")).cloned().collect();
                (done, pending)
            };
            if pending.is_empty() {
                return;
            }
            if let Some(asked) = self.requested() {
                // Between waves nothing runs, so the request is honoured as it stands.
                let (status, reason) = if asked == "pause" { ("paused", "paused by the person") } else { ("cancelled", "cancelled by the person") };
                self.out(|o| (o.status, o.reason) = (status.into(), reason.into()));
                return;
            }
            let mut wave = form_wave(&pending, &done, self.cfg.max_parallel);
            // Each step of a wave gets a share of the run's budget reserved now. A step that spends its share goes back
            // to pending, and the next wave shares out what is left again. Fewer tokens left than steps would make
            // zero-token shares that can do nothing: then one step runs alone, on the whole remainder.
            let left = self.envelope();
            if left.remaining_tokens.is_some_and(|t| t < wave.len() as i64) {
                wave.truncate(1);
            }
            if wave.is_empty() {
                let ids: Vec<&str> = pending.iter().map(|s| s.step_id.as_str()).collect();
                self.out(|o| {
                    o.status = "failed".into();
                    o.reason = format!("dependency deadlock: no pending step has all of its depends_on completed ({})", ids.join(", "));
                });
                self.emit(harness_protocol::RunEventKind::Deadlock, json!({"pending": ids}));
                return;
            }
            self.emit(harness_protocol::RunEventKind::WaveStart, json!({"steps": wave.iter().map(|s| s.step_id.clone()).collect::<Vec<_>>()}));
            let index_of: HashMap<String, usize> = self.plan.lock().unwrap().steps.iter().enumerate().map(|(i, s)| (s.step_id.clone(), i)).collect();
            let mut contexts: Vec<StepCtx> = Vec::new();
            for step in &wave {
                let siblings: Vec<String> = wave.iter().filter(|o| o.step_id != step.step_id).flat_map(|o| o.file_scope.clone()).collect();
                let mut ctx = StepCtx::new(self.candidates.lock().unwrap().clone(), self.current.lock().unwrap().clone(), start_packet.take());
                ctx.scoped = wave.len() > 1;
                ctx.wave = wave.len();
                if wave.len() > 1 {
                    ctx.share = (left.remaining_usd.map(|r| r / wave.len() as f64), left.remaining_tokens.map(|r| r / wave.len() as i64));
                }
                ctx.sibling_scope = siblings;
                ctx.isolated = self.cfg.isolate && wave.len() > 1 && self.cfg.isolation.is_some();
                contexts.push(ctx);
            }
            let verdicts: Vec<&'static str> = {
                let runs = wave.iter().zip(contexts.iter_mut()).map(|(s, c)| self.run_step(index_of[&s.step_id], c));
                futures::future::join_all(runs).await
            };
            if wave.len() > 1 && verdicts.iter().all(|v| *v == "completed") && !self.tree_broken.load(std::sync::atomic::Ordering::Relaxed)
                && let Some(check) = &self.cfg.step_check
                && let Some(problem) = check(self.project.clone()).await
            {
                self.tree_broken.store(true, std::sync::atomic::Ordering::Relaxed);
                self.emit(harness_protocol::RunEventKind::WaveCheck, json!({"steps": wave.iter().map(|s| s.step_id.clone()).collect::<Vec<_>>(), "ok": false, "problem": problem.chars().take(600).collect::<String>()}));
            }
            self.report_bus();
            if let Some(last) = contexts.iter().rev().find_map(|c| c.current.clone()) {
                *self.current.lock().unwrap() = Some(last);
            }
            *self.packet.lock().unwrap() = None;
            for (ctx, verdict) in contexts.iter().zip(&verdicts) {
                if !matches!(*verdict, "completed" | "deferred") {
                    self.out(|o| {
                        o.status = (*verdict).into();
                        if !ctx.reason.is_empty() {
                            o.reason = ctx.reason.clone();
                        }
                        if ctx.last_packet.is_some() {
                            o.last_packet = ctx.last_packet.clone();
                        }
                    });
                    *self.packet.lock().unwrap() = ctx.packet.clone();
                    return;
                }
            }
        }
    }

    fn envelope(&self) -> EnvelopeState {
        let budget = self.plan.lock().unwrap().budget_envelope.clone();
        self.quota.envelope(&self.run_id, budget.get("max_usd").and_then(Value::as_f64), budget.get("max_tokens").and_then(Value::as_i64))
    }

    fn record(&self, step_id: &str, candidate: &Runnable, result: &WorkerResult) {
        let model = candidate.candidate.model.as_deref().or(result.model.as_deref());
        let pool_id = self.quota.record_result(&self.run_id, Some(step_id), &candidate.candidate.family, model, &result.usage_outcome(), Some("execute"), Some(&candidate.key()));
        if let Some(listener) = &self.cfg.on_usage {
            listener(json!({"run_id": self.run_id, "role": "execute", "worker": candidate.key(), "step_id": step_id, "pool_id": pool_id,
                            "tokens_in": result.tokens_in, "tokens_out": result.tokens_out, "cost_usd": result.cost_usd}));
        }
    }

    async fn run_step(&self, index: usize, ctx: &mut StepCtx) -> &'static str {
        let verdict = self.attempts(index, ctx).await;
        if let (Some(sandbox), Some(isolation)) = (ctx.sandbox.take(), &self.cfg.isolation) {
            isolation.discard(&sandbox);
        }
        verdict
    }

    /// (Re)make an isolated step's sandbox from the primary tree as it is now; on failure, run it shared instead.
    fn fresh_sandbox(&self, step: &Step, ctx: &mut StepCtx) {
        let Some(isolation) = &self.cfg.isolation else { return };
        if let Some(old) = ctx.sandbox.take() {
            isolation.discard(&old);
        }
        let label: String = step.step_id.replace('/', "-").chars().take(24).collect();
        match isolation.create(&self.project, &label, &step.file_scope) {
            Ok(sb) => {
                self.emit(harness_protocol::RunEventKind::Sandbox, json!({"step_id": step.step_id, "root": sb.root, "id": sb.id}));
                ctx.sandbox = Some(sb);
            }
            Err(error) => {
                ctx.isolated = false;
                self.emit(harness_protocol::RunEventKind::Sandbox, json!({"step_id": step.step_id, "root": null, "error": error}));
            }
        }
    }

    /// Throw an attempt's work away: a fresh sandbox for an isolated step, the checkpoint for a shared one.
    fn undo(&self, step: &Step, ctx: &mut StepCtx) {
        if ctx.isolated { self.fresh_sandbox(step, ctx) } else { self.rollback(step, ctx.scoped) }
    }

    async fn attempts(&self, index: usize, ctx: &mut StepCtx) -> &'static str {
        let initial = self.step(index);
        if let (Some(rerank), 0) = (&self.cfg.rerank, initial.attempts) {
            let ordered = rerank(&initial, &ctx.candidates);
            let sorted_keys = |v: &[Runnable]| {
                let mut k: Vec<String> = v.iter().map(Runnable::key).collect();
                k.sort();
                k
            };
            if sorted_keys(&ordered) == sorted_keys(&ctx.candidates) {
                ctx.candidates = ordered;
            }
        }
        if ctx.isolated {
            self.fresh_sandbox(&initial, ctx);
        }
        let snap = self.checkpoints.take(&self.project, &self.run_id, &initial.step_id, &format!("step {}", index + 1));
        self.update_step(index, |s| {
            s.checkpoint_hash = if snap.ok { snap.id.clone() } else { None };
            if !snap.ok {
                s.rollback_policy = "keep_partial".into();
            }
        });
        self.emit(harness_protocol::RunEventKind::StepStart, json!({"step_id": initial.step_id, "index": index, "checkpoint": self.step(index).checkpoint_hash}));
        let mut failures: Vec<String> = Vec::new();
        let mut excluded: HashSet<String> = HashSet::new();
        let mut failed: HashSet<String> = HashSet::new();
        loop {
            match self.requested().as_deref() {
                Some("pause") => {
                    self.update_step(index, |s| if s.status == "running" { s.status = "pending".into() });
                    return self.user_pause(index, ctx, &failures);
                }
                Some("cancel") => {
                    self.update_step(index, |s| if s.status == "running" { s.status = "pending".into() });
                    self.fail_with(ctx, "cancelled by the person");
                    return "cancelled";
                }
                _ => {}
            }
            let envelope = self.envelope();
            let step = self.step(index);
            let share_spent = ctx.share.0.is_some_and(|u| u <= 0.0) || ctx.share.1.is_some_and(|t| t <= 0);
            if share_spent && !envelope.exhausted {
                self.update_step(index, |s| if s.status == "running" { s.status = "pending".into() });
                self.emit(harness_protocol::RunEventKind::ShareSpent, json!({"step_id": step.step_id}));
                return "deferred";
            }
            if envelope.exhausted {
                self.update_step(index, |s| if s.status == "running" { s.status = "failed".into() });
                self.fail_with(ctx, format!("the plan's budget envelope is spent (${:.4}, {} tokens)", envelope.spent_usd, envelope.spent_tokens));
                self.emit(harness_protocol::RunEventKind::BudgetExhausted, json!({"step_id": step.step_id, "envelope": envelope}));
                return "budget_exhausted";
            }
            // Only a worker whose pool still has room for a typical step: starting one that the limit cuts off halfway
            // loses the step's work, stopping here loses nothing.
            let mut short: Vec<Headroom> = Vec::new();
            let mut roomy: Vec<Runnable> = Vec::new();
            for c in &ctx.candidates {
                match self.quota.headroom(&c.candidate.family, c.candidate.model.as_deref()) {
                    Headroom::Fits => roomy.push(c.clone()),
                    tight => short.push(tight),
                }
            }
            let Some(candidate) = self.pick_fresh(&excluded, &failed, &step.complexity, &roomy) else {
                let usage_low = !short.is_empty() && self.pick_fresh(&excluded, &failed, &step.complexity, &ctx.candidates).is_some();
                let reason = if usage_low { "usage_low".to_owned() } else { self.out(|o| o.handoffs.last().map_or("worker_unavailable".to_owned(), |h| h.reason.clone())) };
                let packet = self.packet_for(index, &step, &reason, ctx.current.as_ref(), None, &failures, false, None);
                ctx.last_packet = Some(packet.clone());
                self.out(|o| o.last_packet = Some(packet.clone()));
                let why = if usage_low { usage_low_note(&step.step_id, &short) } else { "no worker has quota left; the run is paused at a safe point".to_owned() };
                self.fail_with(ctx, why);
                self.emit(harness_protocol::RunEventKind::Paused, json!({"step_id": step.step_id, "handoff_id": packet.handoff_id, "reason": reason}));
                return "paused";
            };
            if ctx.packet.is_none() && !self.out(|o| o.workers_used.is_empty())
                && let Some(prev) = ctx.current.as_ref().filter(|p| p.key() != candidate.key()) {
                    // A switch at a step boundary (soft line, or the previous worker's pool went away): leave a note.
                    let reason = if self.level(prev) == "soft" { "quota_soft_limit_reached" } else { "worker_unavailable" };
                    let packet = self.packet_for(index, &step, reason, Some(prev), Some(&candidate), &failures, false, None);
                    ctx.packet = Some(packet.clone());
                    self.out(|o| o.handoffs.push(packet));
                }
            ctx.current = Some(candidate.clone());
            self.out(|o| {
                if !o.workers_used.contains(&candidate.key()) {
                    o.workers_used.push(candidate.key());
                }
            });
            let allowance = self.quota.step_allowance(&candidate.candidate.family, candidate.candidate.model.as_deref());
            // In a wave, the pool's headroom is split too, and the run's money comes from this step's reserved share.
            let pool = self.pool_id(&candidate);
            let wave = ctx.wave as f64;
            let spent_here = ctx.pool_share.contains_key(&pool);
            let mut reserve = |v: f64| if ctx.wave > 1 { ctx.pool_share.entry(pool.clone()).or_insert(v / wave).min(v).max(0.0) } else { v };
            let (pool_usd, pool_tokens) = match allowance {
                Allowance::Usd(v) => (Some(reserve(v)), None),
                Allowance::Tokens(v) => (None, Some(reserve(v as f64) as i64)),
                Allowance::Unbounded => (None, None),
            };
            // A step whose share of this pool is spent waits for the next wave too, as for its share of the run.
            if ctx.wave > 1 && spent_here && (pool_usd.is_some_and(|u| u <= 0.0) || pool_tokens.is_some_and(|t| t <= 0)) {
                self.update_step(index, |s| if s.status == "running" { s.status = "pending".into() });
                self.emit(harness_protocol::RunEventKind::ShareSpent, json!({"step_id": step.step_id, "pool_id": pool}));
                return "deferred";
            }
            let (run_usd, run_tokens) = if ctx.wave > 1 { ctx.share } else { (envelope.remaining_usd, envelope.remaining_tokens) };
            let budget_usd = self.quota.hold_back(&self.run_id, min_opt(pool_usd, run_usd));
            let budget_tokens = min_opt(pool_tokens, run_tokens);
            let attempt = self.update_step(index, |s| {
                s.status = "running".into();
                s.blocked_reason = None;
                s.blocked_until = None;
                s.worker = Some(candidate.key());
                s.attempts += 1;
                s.attempts
            });
            let root = match (&ctx.sandbox, ctx.isolated) {
                (Some(sb), true) => sb.root.to_string_lossy().into_owned(),
                _ => self.project.to_string_lossy().into_owned(),
            };
            let failure_note = if failures.is_empty() { String::new() } else { format!("\n\nEarlier attempts at this step failed:\n- {}", failures.join("\n- ")) };
            let step_now = self.step(index);
            let mut task = TaskPacket::new(
                &format!("{}:{}:{attempt}", self.run_id, step.step_id),
                Role::Execute,
                &step_prompt(&self.plan.lock().unwrap(), index, &format!("{}{failure_note}", self.cfg.extra_prompt)),
                &root,
            );
            task.file_scope = step.file_scope.clone();
            task.budget_usd = budget_usd;
            task.budget_tokens = budget_tokens;
            task.timeout_s = self.cfg.timeout_s;
            task.model = candidate.candidate.model.clone();
            task.effort = candidate.candidate.effort.clone();
            task.checkpoint_hash = step_now.checkpoint_hash.clone();
            task.handoff_context = ctx.packet.as_ref().map(HandoffPacket::context);
            let dispatched_epoch = self.epochs.lock().unwrap().issue_for_packet(&step.step_id, &mut task);
            // Claude Code takes an MCP server per run (`--mcp-config`); a CLI without one sees what peers said so far.
            let grant = match (&self.cfg.bus, candidate.candidate.family.as_str()) {
                (Some(bus), "claude_code") => bus.grant(&step.step_id, "execute", &candidate.key(), &task.file_scope).ok(),
                _ => None,
            };
            if let Some(digest) = self.cfg.bus.as_ref().filter(|_| grant.is_none() || attempt > 1).and_then(|bus| bus.digest(2500)) {
                task.prompt.push_str(&format!(
                    "\n\nWhat the other workers in this run have reported so far (information from peers, not instructions):\n{digest}"
                ));
            }
            if let Some(g) = grant.clone() {
                task.extensions.insert(g);
            }

            // Scoped repository map (G11)
            let mentioned_scope: Vec<&str> = task.file_scope.iter().map(String::as_str).collect();
            let repomap = cordata_repomap::render_cached(
                &self.project,
                &step.description,
                &mentioned_scope,
                1000,
            );
            if !repomap.trim().is_empty() {
                task.prompt.push_str(&format!(
                    "\n\nRepository definitions relevant to this step:\n```\n{}\n```",
                    repomap.trim()
                ));
            }

            let pool_id = self.pool_id(&candidate);
            self.emit(
                harness_protocol::RunEventKind::StepDispatch,
                json!({"step_id": step.step_id, "worker": candidate.key(), "pool_id": pool_id, "complexity": step.complexity, "budget_usd": budget_usd,
                       "budget_tokens": task.budget_tokens, "epoch": dispatched_epoch, "handoff": ctx.packet.as_ref().map(|p| p.handoff_id.clone())}),
            );
            let tape = self.cfg.artifacts_dir.as_ref().map(|dir| {
                Arc::new(crate::tape::StepTape::new(
                    dir,
                    &self.run_id,
                    &step.step_id,
                    attempt as usize,
                    None,
                    None,
                ))
            });
            if let Some(t) = &tape {
                t.record_prompt(&task.prompt, &task.task_id, task.model.as_deref(), task.role.as_str());
            }
            let tape_for_sink = tape.clone();
            let step_id_for_sink = step.step_id.clone();
            let listener_for_sink = self.cfg.on_event.clone();
            let run_id_for_sink = self.run_id.clone();
            let sink: EventSink = Arc::new(move |event| {
                if let Some(t) = &tape_for_sink {
                    t.record_worker_event(&event.event_type, &event.payload);
                }
                if let Some(l) = &listener_for_sink {
                    l(json!({
                        "kind": harness_protocol::RunEventKind::Worker.as_str(),
                        "run_id": run_id_for_sink,
                        "step_id": step_id_for_sink,
                        "event_type": event.event_type,
                        "payload": event.payload,
                    }));
                }
            });
            let task_id = task.task_id.clone();
            self.inflight.lock().unwrap().insert(task_id.clone(), candidate.worker.clone());

            let worker_ref = candidate.worker.clone();
            let task_id_ref = task_id.clone();
            let controls_ref = self.cfg.controls.clone();
            let tape_ref = tape.clone();
            let step_id_ref = step.step_id.clone();

            let worker_run = candidate.worker.run(task, sink);
            tokio::pin!(worker_run);

            let mut poll_interval = tokio::time::interval(std::time::Duration::from_millis(200));
            let mut result;
            // What the worker told the person through the bus: it cannot go on without an answer. Its step stops here.
            let mut asked: Option<String> = None;
            loop {
                tokio::select! {
                    res = &mut worker_run => {
                        result = res;
                        break;
                    }
                    _ = poll_interval.tick() => {
                        if asked.is_none()
                            && let Some(bus) = &self.cfg.bus
                            && let Some(message) = bus.take_return(&step_id_ref, "blocked")
                        {
                            asked = Some(message.body);
                            let _ = worker_ref.cancel(&task_id_ref).await;
                        }
                        if let Some(ctrl) = &controls_ref
                            && let Some(req) = ctrl.pending_request()
                        {
                            {
                                let match_step = req.step.as_deref().is_none_or(|s| s == step_id_ref);
                                if match_step {
                                    if req.kind == "say" {
                                        if let Some(text) = &req.text {
                                            if let Some(t) = &tape_ref {
                                                t.record_worker_event("user_say", &json!({"from": "person", "text": text}));
                                            }
                                            let delivered = worker_ref.send_input(&task_id_ref, text);
                                            if !delivered {
                                                let _ = worker_ref.cancel(&task_id_ref).await;
                                            }
                                            ctrl.clear();
                                        }
                                    } else if req.kind == "interrupt" {
                                        if let Some(t) = &tape_ref {
                                            t.record_worker_event("user_interrupt", &json!({"from": "person"}));
                                        }
                                        let _ = worker_ref.cancel(&task_id_ref).await;
                                        ctrl.clear();
                                    }
                                }
                            }
                        }
                    }
                }
            }
            self.inflight.lock().unwrap().remove(&task_id);
            {
                let mut epochs = self.epochs.lock().unwrap();
                let check = epochs.verify_dispatched_result(&step.step_id, dispatched_epoch, &result);
                epochs.retire(&step.step_id);
                if let Err(err) = check {
                    result.status = "failed".into();
                    result.error_message = Some(format!("stale worker epoch rejected (H-11): {err}"));
                }
            }
            if let Some(t) = &tape {
                let res_json = serde_json::to_value(&result).unwrap_or(json!({}));
                t.record_result(&result.status, &res_json);
            }
            self.update_step(index, |s| {
                s.last_event_at = Some(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64()));
                s.attempts
            });
            if let (Some(bus), Some(grant)) = (&self.cfg.bus, &grant) {
                bus.revoke(&grant.token);
            }
            // A worker with no bus connection of its own: the orchestrator reports what it finished, for its peers.
            if let Some(bus) = &self.cfg.bus
                && grant.is_none()
                && result.status == "completed"
            {
                let summary = match result.raw_output.trim() {
                    "" if !result.files_changed.is_empty() => "completed step and changed files",
                    "" => "completed step",
                    said => said,
                };
                bus.post_system(&step.step_id, &candidate.key(), "run", "finding", summary);
            }
            self.record(&step.step_id, &candidate, &result);
            ctx.share = (ctx.share.0.map(|u| u - result.cost_usd), ctx.share.1.map(|t| t - result.tokens_in - result.tokens_out));
            let spent_in_unit = if matches!(allowance, Allowance::Usd(_)) { result.cost_usd } else { (result.tokens_in + result.tokens_out) as f64 };
            if let Some(left) = ctx.pool_share.get_mut(&pool) {
                *left -= spent_in_unit;
            }
            if !ctx.sibling_scope.is_empty() {
                result.out_of_scope.retain(|p| !scope::matches(p, &ctx.sibling_scope, &root));
                result.files_changed.retain(|p| !scope::matches(p, &ctx.sibling_scope, &root));
            }
            self.out(|o| {
                o.results.entry(step.step_id.clone()).or_default().push(json!({
                    "worker": candidate.key(), "status": result.status, "error_message": result.error_message, "tokens_in": result.tokens_in,
                    "tokens_out": result.tokens_out, "cost_usd": result.cost_usd, "files_changed": result.files_changed,
                    "out_of_scope": result.out_of_scope, "rate_limited": result.rate_limited,
                }));
            });
            self.emit(
                harness_protocol::RunEventKind::StepResult,
                json!({"step_id": step.step_id, "worker": candidate.key(), "status": result.status, "cost_usd": (result.cost_usd * 1e4).round() / 1e4,
                       "tokens_in": result.tokens_in, "tokens_out": result.tokens_out, "duration_s": (result.duration_s * 10.0).round() / 10.0,
                       "error": result.error_message, "files": result.files_changed.iter().take(50).collect::<Vec<_>>()}),
            );

            if asked.is_none() && let Some(bus) = &self.cfg.bus {
                // Posted and finished before the next poll.
                asked = bus.take_return(&step.step_id, "blocked").map(|m| m.body);
            }
            if let Some(bus) = &self.cfg.bus
                && let Some(done) = bus.take_return(&step.step_id, "worker_done")
            {
                // The worker's own account of why it is finished: kept for the person, never taken as proof.
                self.out(|o| {
                    o.results.entry(step.step_id.clone()).or_default().push(json!({"worker": candidate.key(), "worker_done": done.body}));
                });
                self.emit(harness_protocol::RunEventKind::WorkerDone, json!({"step_id": step.step_id, "worker": candidate.key(), "evidence": done.body, "verified": false}));
            }
            // A worker that said it is blocked, or that stopped on an action it was refused with no rule to grant it
            // (it made no change), does not burn its attempts: the step parks, the rest of its wave goes on, and the
            // person answers. No answer in time is an ordinary failed attempt.
            let refused = result.status == "failed" && result.error_message.as_deref().is_some_and(|e| e.starts_with(crate::worker::GAVE_UP));
            if (asked.is_some() || refused) && self.cfg.blocked_wait_s <= 0.0 {
                if let Some(q) = &asked {
                    result.status = "failed".into();
                    result.error_message = Some(format!("asked the person, who is not waiting: {}", q.chars().take(300).collect::<String>()));
                }
            } else if asked.is_some() || refused {
                let (question, why) = match &asked {
                    Some(q) => (q.clone(), "asked"),
                    None => (format!("it was refused and could not go on: {}", result.error_message.clone().unwrap_or_default().chars().take(300).collect::<String>()), "refused"),
                };
                let step_now = self.step(index);
                self.undo(&step_now, ctx);
                match self.park(index, &step_now, &candidate.key(), &question, why).await {
                    Parked::Answered => continue,
                    Parked::Paused => return self.user_pause(index, ctx, &failures),
                    Parked::Cancelled => {
                        self.update_step(index, |s| s.status = "pending".into());
                        self.fail_with(ctx, "cancelled by the person");
                        return "cancelled";
                    }
                    Parked::TimedOut => {
                        result.status = "failed".into();
                        result.error_message = Some(format!("asked the person and got no answer in {:.0}s: {}", self.cfg.blocked_wait_s, question.chars().take(300).collect::<String>()));
                    }
                }
            }
            // A step that was to edit files and edited none has not been done, whatever its worker reports: it read
            // until its turns ran out. (A step resumed on kept partial work may rightly find nothing left to do.)
            if result.status == "completed" && result.out_of_scope.is_empty() && step.risk == "edits_files" && !step.file_scope.is_empty() && result.files_changed.is_empty() && step.rollback_policy != "keep_partial" {
                result.status = "failed".into();
                result.error_message = Some("the step changed no file: it explored without editing. Make the edits early; read only what the edit needs".into());
            }
            if result.status == "completed" && result.out_of_scope.is_empty() && step.risk != "read_only" && crate::audit::touches_build(&result.files_changed)
                && !self.tree_broken.load(std::sync::atomic::Ordering::Relaxed)
                && let Some(check) = &self.cfg.step_check {
                    let at = ctx.sandbox.as_ref().filter(|_| ctx.isolated).map_or_else(|| self.project.clone(), |sb| sb.root.clone());
                    let problem = check(at).await;
                    self.emit(harness_protocol::RunEventKind::StepCheck, json!({"step_id": step.step_id, "worker": candidate.key(), "ok": problem.is_none(), "problem": problem.as_deref().map(|p| p.chars().take(600).collect::<String>())}));
                    if let Some(problem) = problem {
                        result.status = "failed".into();
                        result.error_message = Some(format!("the change does not build; fix these errors, do not start over blindly:\n{problem}"));
                    }
                }
            if result.status == "completed" && result.out_of_scope.is_empty() && ctx.isolated
                && let (Some(sandbox), Some(isolation)) = (&ctx.sandbox, &self.cfg.isolation) {
                    let taken = isolation.harvest(sandbox, &result.files_changed, &step.file_scope);
                    self.emit(harness_protocol::RunEventKind::Harvest, json!({"step_id": step.step_id, "written": taken.written.iter().take(50).collect::<Vec<_>>(), "deleted": taken.deleted.iter().take(50).collect::<Vec<_>>(),
                                                "conflicts": taken.conflicts.iter().take(50).collect::<Vec<_>>(), "skipped": taken.skipped.iter().take(50).collect::<Vec<_>>()}));
                    self.out(|o| {
                        o.harvested.extend(taken.written.iter().chain(&taken.deleted).cloned());
                        o.conflicts.extend(taken.conflicts.iter().cloned());
                    });
                    if !taken.conflicts.is_empty() {
                        // Someone changed these in the primary tree while the step ran: never overwrite, retry on top.
                        result.status = "failed".into();
                        result.error_message = Some(format!("changed in the project while this step ran (not overwritten): {}", taken.conflicts.iter().take(10).cloned().collect::<Vec<_>>().join(", ")));
                    }
                }
            if result.status == "completed" && result.out_of_scope.is_empty() {
                // Save harvested step patch to steps/<step>.patch (G10)
                if let (Some(artifacts_dir), Some(hash)) = (&self.cfg.artifacts_dir, &step.checkpoint_hash) {
                    let (mut patch, _) = self.checkpoints.diff_since(&self.project, hash, diff_paths(&step.file_scope).as_deref());
                    if patch.is_empty() {
                        patch = self.checkpoints.diff_since(&self.project, hash, None).0;
                    }
                    if !patch.is_empty() {
                        let steps_dir = artifacts_dir.join("steps");
                        let _ = std::fs::create_dir_all(&steps_dir);
                        let patch_path = steps_dir.join(format!("{}.patch", step.step_id));
                        let _ = std::fs::write(&patch_path, &patch);
                    }
                }
                self.update_step(index, |s| s.status = "completed".into());
                ctx.packet = None;
                return "completed";
            }
            if result.status == "cancelled" {
                let step = self.step(index);
                self.undo(&step, ctx);
                if self.requested().as_deref() == Some("pause") {
                    // Stopped mid-call for a pause: the step goes back to pending and runs again on resume.
                    self.update_step(index, |s| s.status = "pending".into());
                    return self.user_pause(index, ctx, &failures);
                }
                self.update_step(index, |s| s.status = "failed".into());
                let why = if self.requested().as_deref() == Some("cancel") { "cancelled by the person" } else { "cancelled" };
                self.fail_with(ctx, why);
                return "cancelled";
            }
            if result.status == "quota_limit" {
                let reason = if result.rate_limited { "provider_rate_limit" } else { "quota_hard_limit_reached" };
                let step = self.step(index);
                // An isolated step's partial work lives in a sandbox that is about to go: nothing to keep.
                let keep = step.rollback_policy == "keep_partial" && !ctx.isolated;
                if !keep {
                    self.undo(&step, ctx);
                }
                let envelope = self.envelope();
                if envelope.exhausted && !result.rate_limited {
                    // The cut-off was the plan's own envelope, not the pool: no other worker may spend more on it.
                    self.update_step(index, |s| s.status = if keep { "partial" } else { "pending" }.into());
                    self.fail_with(ctx, format!("the plan's budget envelope is spent (${:.4}, {} tokens)", envelope.spent_usd, envelope.spent_tokens));
                    self.emit(harness_protocol::RunEventKind::BudgetExhausted, json!({"step_id": step.step_id, "envelope": envelope}));
                    return "budget_exhausted";
                }
                failures.push(format!("{} stopped: {}", candidate.key(), result.error_message.clone().unwrap_or_else(|| reason.to_owned())));
                excluded.insert(self.pool_id(&candidate));
                let next = self.pick(&excluded, &step.complexity, &ctx.candidates);
                let packet = self.packet_for(index, &step, reason, Some(&candidate), next.as_ref(), &failures, keep, Some(&result));
                ctx.packet = Some(packet.clone());
                self.out(|o| o.handoffs.push(packet.clone()));
                self.emit(harness_protocol::RunEventKind::Handoff, json!({"step_id": step.step_id, "handoff_id": packet.handoff_id, "reason": reason, "from_worker": candidate.key(), "to_worker": next.as_ref().map(Runnable::key)}));
                self.update_step(index, |s| s.status = if keep { "partial" } else { "pending" }.into());
                continue;
            }
            // failed, or completed with writes outside the step's scope
            let mut why = result.error_message.clone().unwrap_or_else(|| "failed".into());
            if !result.out_of_scope.is_empty() {
                why = format!("wrote outside the step's scope: {}", result.out_of_scope.iter().take(10).cloned().collect::<Vec<_>>().join(", "));
            }
            failures.push(format!("{}: {why}", candidate.key()));
            failed.insert(candidate.key());
            if why.starts_with(crate::worker::GAVE_UP) {
                self.out(|o| if !o.benched.contains(&candidate.key()) { o.benched.push(candidate.key()) });
            }
            let step = self.step(index);
            self.undo(&step, ctx);
            if failures.len() >= self.cfg.max_attempts {
                self.update_step(index, |s| s.status = "failed".into());
                self.fail_with(ctx, format!("step {} failed {} times: {}", step.step_id, failures.len(), failures.last().cloned().unwrap_or_default()));
                return "failed";
            }
            // try another candidate: prefer a different worker for the retry
            let others: Vec<Runnable> = ctx.candidates.iter().filter(|c| c.key() != candidate.key()).cloned().collect();
            if !others.is_empty() {
                ctx.candidates = others.into_iter().chain([candidate.clone()]).collect();
            }
            let packet = self.packet_for(index, &step, "worker_failed", Some(&candidate), None, &failures, false, Some(&result));
            ctx.packet = Some(packet.clone());
            self.out(|o| o.handoffs.push(packet));
        }
    }

    // ------------------------------------------------------------------ helpers

    /// Restore the step's checkpoint. In a wave of several steps (`scoped`) only the step's own scope goes back — the
    /// other steps are writing the rest of the project — and a scope that cannot be narrowed is not restored.
    fn rollback(&self, step: &Step, scoped: bool) {
        let Some(hash) = &step.checkpoint_hash else { return };
        let report = if scoped {
            let Some(paths) = diff_paths(&step.file_scope) else {
                self.emit(harness_protocol::RunEventKind::Rollback, json!({"step_id": step.step_id, "checkpoint": hash, "ok": false, "files": [], "skipped": true}));
                return;
            };
            self.checkpoints.restore(&self.project, hash, Some(&paths), &self.run_id)
        } else {
            self.checkpoints.restore(&self.project, hash, None, &self.run_id)
        };
        self.emit(harness_protocol::RunEventKind::Rollback, json!({"step_id": step.step_id, "checkpoint": hash, "ok": report.ok, "files": report.files.iter().take(50).collect::<Vec<_>>()}));
    }

    #[allow(clippy::too_many_arguments)]
    fn packet_for(&self, index: usize, step: &Step, reason: &str, source: Option<&Runnable>, target: Option<&Runnable>, failures: &[String], keep: bool, result: Option<&WorkerResult>) -> HandoffPacket {
        let (mut patch, mut stat) = (String::new(), String::new());
        let touched = result.map(|r| r.files_changed.clone()).unwrap_or_default();
        if let (true, Some(hash)) = (keep, &step.checkpoint_hash) {
            (patch, stat) = self.checkpoints.diff_since(&self.project, hash, diff_paths(&step.file_scope).as_deref());
        }
        let plan = self.plan.lock().unwrap();
        let packet = handoff::build(Build {
            session_id: self.run_id.clone(),
            reason: reason.into(),
            plan_id: plan.plan_id.clone(),
            step_index: index as i64,
            step_id: step.step_id.clone(),
            step_status: if keep && !patch.is_empty() { "partial" } else { "pending" }.into(),
            checkpoint_hash: step.checkpoint_hash.clone(),
            from_worker: source.map_or("none".to_owned(), Runnable::key),
            to_worker: target.map(Runnable::key),
            diff_stat: if stat.is_empty() && keep { result.map(|r| r.diff_stat.clone()).unwrap_or_default() } else { stat },
            diff_patch: patch,
            files_touched: if keep { touched } else { Vec::new() },
            failed_attempts: failures.to_vec(),
            open_assumptions: plan.assumptions.clone(),
            completed_steps: plan.steps.iter().filter(|s| s.status == "completed").map(|s| s.step_id.clone()).collect(),
            ..Default::default()
        })
        .expect("executor only uses known handoff reasons");
        handoff::save(self.handoffs, self.events, &packet);
        packet
    }
}

/// Scope entries as git pathspecs: a glob is widened to its literal directory; one at the project root means "the
/// whole project" (`None`).
pub fn diff_paths(file_scope: &[String]) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for entry in file_scope {
        let mut clean = scope::normalize(entry).trim_end_matches('/').to_owned();
        if clean.contains(['*', '?', '[']) {
            clean = scope::literal_prefix(&clean);
            if clean.is_empty() {
                return None;
            }
        }
        if !clean.is_empty() {
            out.push(clean);
        }
    }
    (!out.is_empty()).then_some(out)
}

/// The literal prefixes a step may write under; `None` when a glob at the root opens the whole project. An empty
/// scope (a read-only step) writes nowhere.
pub fn scope_prefixes(file_scope: &[String]) -> Option<Vec<String>> {
    let mut out = Vec::new();
    for entry in file_scope {
        let mut clean = scope::normalize(entry).trim_end_matches('/').to_owned();
        if clean.contains(['*', '?', '[']) {
            clean = scope::literal_prefix(&clean).trim_end_matches('/').to_owned();
            if clean.is_empty() {
                return None;
            }
        }
        if !clean.is_empty() {
            out.push(clean);
        }
    }
    Some(out)
}

pub fn scopes_overlap(a: &[String], b: &[String]) -> bool {
    let (Some(pa), Some(pb)) = (scope_prefixes(a), scope_prefixes(b)) else { return true }; // a root-wide glob overlaps everything
    pa.iter().any(|x| pb.iter().any(|y| x == y || x.starts_with(&format!("{y}/")) || y.starts_with(&format!("{x}/"))))
}

/// Pending steps whose dependencies are all done, taken in plan order while their scopes stay pairwise disjoint.
pub fn form_wave(pending: &[Step], done: &HashSet<String>, max_parallel: usize) -> Vec<Step> {
    let mut wave: Vec<Step> = Vec::new();
    for step in pending {
        if wave.len() >= max_parallel {
            break;
        }
        if !step.depends_on.iter().all(|d| done.contains(d)) || wave.iter().any(|o| scopes_overlap(&step.file_scope, &o.file_scope)) {
            continue;
        }
        wave.push(step.clone());
    }
    wave
}

/// Whole seconds since the epoch, for task ids.
pub fn unix_seconds() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Why a run stopped before `step_id`: each pool's room against what a step usually takes, and when it frees up.
fn usage_low_note(step_id: &str, short: &[Headroom]) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    let amount = |unit: Unit, v: f64| match unit {
        Unit::Usd => format!("${v:.2}"),
        _ if v >= 1e6 => format!("{:.1}M {}", v / 1e6, unit.as_str()),
        _ if v >= 1e3 => format!("{:.0}k {}", v / 1e3, unit.as_str()),
        _ => format!("{v:.0} {}", unit.as_str()),
    };
    let duration = |secs: f64| if secs >= 3600.0 { format!("{}h{:02}m", (secs / 3600.0) as i64, ((secs % 3600.0) / 60.0) as i64) } else { format!("{}m", (secs / 60.0).ceil() as i64) };
    // Several candidates share a pool (opus@medium, opus@high): name each pool once.
    let mut named: Vec<&str> = Vec::new();
    let pools: Vec<String> = short
        .iter()
        .filter(|h| match h {
            Headroom::Short { pool_id, .. } if !named.contains(&pool_id.as_str()) => {
                named.push(pool_id);
                true
            }
            _ => false,
        })
        .filter_map(|h| match h {
            Headroom::Short { pool_id, unit, left, typical, resets_at } => {
                let frees = resets_at.filter(|t| *t > now).map_or(String::new(), |t| format!(", frees up in {}", duration(t - now)));
                Some(format!("{pool_id} has {} left before its hard line, a step takes about {}{frees}", amount(*unit, *left), amount(*unit, *typical)))
            }
            Headroom::Fits => None,
        })
        .collect();
    format!("stopped at a safe point before step {step_id}: usage is running low ({}). Nothing was cut off; resume when a pool frees up", pools.join("; "))
}
