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
//! A plan runs in **waves** (strictly in plan order only with `max_parallel` 1 and no `depends_on` at all): pending
//! steps whose dependencies are done, greedily taken in plan order while their scopes are pairwise disjoint and no
//! earlier pending step's scope overlaps theirs (two steps that could collide keep their plan order). With an
//! [`Isolation`] a step in a multi-step wave runs in a sandbox of its own; without one the wave shares the tree and a
//! step rolls back only its own scope. A wave's steps are spread over the pools: each attempt takes the least busy pool
//! among equally good candidates, and a pool with a known `concurrency` never runs more at once.
//!
//! A step that fails for good does not stop its siblings: the steps that do not depend on it go on, and the run ends
//! `failed` with their work kept. Every step's state is saved to the run's record when it starts and when it ends
//! ([`crate::ensure::ensure_sync`]), so a crash or a stop resumes past the finished steps.

mod persist;
mod step;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use harness_security::redact;
use harness_store::{EventLog, RunStore};
use serde_json::{Value, json};

use crate::checkpoints::Checkpoints;
use crate::epoch::EpochFence;
use crate::handoff::HandoffPacket;
use crate::observer::{FanoutObserver, ObserveEvent, Observer};
use crate::plan::{Plan, Step};
use crate::quota::{Headroom, QuotaLedger, Unit};
use crate::record::HandoffStore;
use crate::roster::Runnable;
use crate::scope;
use crate::transport::ControlRequest;
pub use crate::transport::{Harvest, Isolation, SandboxHandle};
use crate::worker::{TaskPacket, Worker};

pub const MAX_ATTEMPTS: usize = 3;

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
    /// Things the person should know that did not stop the run (a step state that could not be saved).
    pub warnings: Vec<String>,
}

use std::collections::BTreeMap;

/// Starts the `blocked_reason` of a step that is waiting on a question (the window tells these from a permission gate).
pub const ASKS: &str = "asks: ";

/// Where a parked step ended up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Parked {
    Answered,
    Paused,
    Cancelled,
    TimedOut,
}

/// The person's words, as they ride on a step's task.
pub fn direction_line(text: &str) -> String {
    format!("Direction from the person, their answer to what you stopped to ask (follow it where it differs from the above): {text}")
}

pub(crate) fn unix_now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64())
}

/// The person's pause/cancel (`control.Controls`): asked before each worker call and between waves.
pub trait Controls: Send + Sync {
    /// `"pause"` or `"cancel"` when one was requested.
    fn pending(&self) -> Option<String>;
    /// Full request when one was requested.
    fn pending_request(&self) -> Option<ControlRequest> {
        None
    }
    /// Clears the pending request once handled.
    fn clear(&self) {}
}

/// Decoupled L2 contract for an optional peer message bus (implemented by L3 `peer-bus` / `cordata-bus`).
pub trait PeerBus: Send + Sync {
    /// Returns `(highest_seq, serialized_messages)` for messages strictly newer than `after_seq`.
    fn poll_messages(&self, after_seq: u64) -> Option<(u64, Vec<Value>)>;
    /// Optionally attaches a bus grant to `task.extensions` and returns the grant token to revoke later.
    fn grant_task(
        &self,
        step_id: &str,
        role: &str,
        worker_key: &str,
        family: &str,
        scope: &[String],
        task: &mut TaskPacket,
    ) -> Option<String>;
    fn revoke_grant(&self, token: &str);
    fn digest(&self, max_chars: usize) -> Option<String>;
    fn take_return(&self, step_id: &str, kind: &str) -> Option<String>;
    fn post_system(&self, step_id: &str, worker_key: &str, from: &str, kind: &str, body: &str);
    /// The run's step ids, the only ones a post's `to` may name (M8c). A bus that never hears them accepts no `to`.
    fn set_steps(&self, _steps: &[String]) {}
}

pub type Rerank = Box<dyn Fn(&Step, &[Runnable]) -> Vec<Runnable> + Send + Sync>;

/// A worker as the route hook sees it: its key, provider family and tier rank (from [`Config::profile`]; 1 when the
/// profile does not list it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteCandidate {
    pub key: String,
    pub family: String,
    pub tier: i64,
}

/// One attempt's question to the route hook (harness RFC M9a): which of these workers may run it.
#[derive(Debug, Clone, PartialEq)]
pub struct RouteQuery {
    pub step_id: String,
    /// The workers the attempt could use (quota permitting), in the dispatcher's order.
    pub candidates: Vec<RouteCandidate>,
    /// The worker of the last attempt, if any.
    pub current: Option<RouteCandidate>,
    /// Attempts of this step that failed so far; each is fresh evidence.
    pub failed_attempts: usize,
    /// True once the step has finished, so the router can release its per-step escalation state.
    pub done: bool,
}

/// Per-attempt routing: the keys of the workers this attempt may use, or why none may (the step then parks for the
/// person). It may only narrow the list it is given.
pub type Route = Arc<dyn Fn(&RouteQuery) -> Result<Vec<String>, String> + Send + Sync>;
pub type Listener = Arc<dyn Fn(Value) + Send + Sync>;
/// Checks that the tree at a path still builds: `None` when it does, else the compiler's words.
pub type StepCheck = Arc<dyn Fn(PathBuf) -> futures::future::BoxFuture<'static, Option<String>> + Send + Sync>;
/// Optional domain-specific prompt context injected before dispatching a step (e.g. repository map).
pub type PromptContextFn = Arc<dyn Fn(&Path, &str, &[String]) -> Option<String> + Send + Sync>;
/// Optional filter deciding whether `step_check` needs to run for `files_changed`.
pub type StepCheckFilter = Arc<dyn Fn(&[String]) -> bool + Send + Sync>;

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
    pub observers: Vec<Arc<dyn Observer>>,
    pub controls: Option<Arc<dyn Controls>>,
    pub isolation: Option<Arc<dyn Isolation>>,
    /// Per-step routing: may only reorder the list it is given.
    pub rerank: Option<Rerank>,
    /// Per-attempt routing (stage ceilings, confirmed escalation): may only narrow the list. `None`: every worker.
    pub route: Option<Route>,
    /// Optional peer message bus.
    pub bus: Option<Arc<dyn PeerBus>>,
    /// Workers benched by an earlier pass of this run (`ExecResult::benched`).
    pub benched: Vec<String>,
    pub artifacts_dir: Option<PathBuf>,
    /// Run after every step that changed build inputs, where the step's work is, before the work is taken.
    pub step_check: Option<StepCheck>,
    pub step_check_filter: Option<StepCheckFilter>,
    pub prompt_context: Option<PromptContextFn>,
    /// How long a step that said it is blocked waits for the person's answer (`RunConfig::blocked_wait_s`). `0`: it
    /// does not park, and what it asked is just why that attempt failed.
    pub blocked_wait_s: f64,
    /// Initial H-11 epoch fence (seeded from `RunRecord::epochs` across pause/resume).
    pub epochs: EpochFence,
    /// `RunConfig::max_usd_explicit`: the run's dollars bound the subscription families' list-price estimates too.
    /// Off, a subscription step is bounded by its pool alone ([`crate::quota::bounded_envelope`]).
    pub max_usd_explicit: bool,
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
            observers: Vec::new(),
            controls: None,
            isolation: None,
            rerank: None,
            route: None,
            bus: None,
            benched: Vec::new(),
            artifacts_dir: None,
            step_check: None,
            step_check_filter: None,
            prompt_context: None,
            blocked_wait_s: 0.0,
            epochs: EpochFence::new(),
            max_usd_explicit: false,
        }
    }
}

/// The mutable state one step's attempts share: who ran last, the note it carries, and the retry rotation.
pub(crate) struct StepCtx {
    pub(crate) candidates: Vec<Runnable>,
    pub(crate) current: Option<Runnable>,
    pub(crate) packet: Option<HandoffPacket>,
    pub(crate) scoped: bool,
    /// Every other step's scope in the same wave: their files are theirs, not stray writes of this step.
    pub(crate) sibling_scope: Vec<String>,
    pub(crate) reason: String,
    pub(crate) last_packet: Option<HandoffPacket>,
    pub(crate) isolated: bool,
    pub(crate) sandbox: Option<SandboxHandle>,
    pub(crate) wave: usize,
    pub(crate) share: (Option<f64>, Option<i64>),
    pub(crate) pool_share: HashMap<String, f64>,
}

impl StepCtx {
    fn new(candidates: Vec<Runnable>, current: Option<Runnable>, packet: Option<HandoffPacket>) -> Self {
        Self {
            candidates,
            current,
            packet,
            scoped: false,
            sibling_scope: Vec::new(),
            reason: String::new(),
            last_packet: None,
            isolated: false,
            sandbox: None,
            wave: 1,
            share: (None, None),
            pool_share: HashMap::new(),
        }
    }
}

pub fn step_prompt(plan: &Plan, index: usize, extra: &str) -> String {
    let step = &plan.steps[index];
    let listed = |steps: &[Step], only_done: bool| -> Vec<String> {
        steps
            .iter()
            .filter(|s| !only_done || matches!(s.status.as_str(), "completed" | "partial"))
            .map(|s| format!("- {}: {}", s.step_id, s.name))
            .collect()
    };
    let (done, later) = (listed(&plan.steps[..index], true), listed(&plan.steps[index + 1..], false));
    let criteria: Vec<String> = plan
        .acceptance_criteria
        .iter()
        .map(|c| {
            format!(
                "- {} ({}{}): {}",
                c.id,
                c.kind,
                if c.target.is_empty() { String::new() } else { format!(": {}", c.target) },
                c.description
            )
        })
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
    pub(crate) run_id: String,
    pub(crate) project: PathBuf,
    pub plan: Mutex<Plan>,
    pub candidates: Mutex<Vec<Runnable>>,
    pub(crate) runs: &'a dyn RunStore,
    pub(crate) events: &'a dyn EventLog,
    pub(crate) handoffs: &'a dyn HandoffStore,
    pub(crate) quota: &'a dyn QuotaLedger,
    pub(crate) checkpoints: &'a dyn Checkpoints,
    pub(crate) cfg: Config,
    pub(crate) observer: FanoutObserver,
    pub current: Mutex<Option<Runnable>>,
    pub packet: Mutex<Option<HandoffPacket>>,
    pub(crate) out: Mutex<ExecResult>,
    /// The steps of a wave each built alone but not together. Until the synthesis pass repairs that, no later step
    /// can be judged by a build: it would fail for what it did not break.
    pub(crate) tree_broken: std::sync::atomic::AtomicBool,
    /// task id → the worker running it, while it runs.
    pub(crate) inflight: Mutex<HashMap<String, Arc<dyn Worker>>>,
    /// The bus messages already reported as events.
    pub(crate) bus_reported: Mutex<u64>,
    /// H-11 monotonic epoch fence across steps in this run.
    pub epochs: Mutex<EpochFence>,
    /// pool id → tasks running on it now: what spreads a wave over the pools and holds a full one back.
    pub(crate) pool_load: Mutex<HashMap<String, usize>>,
}

pub(crate) fn min_opt<T: PartialOrd + Copy>(a: Option<T>, b: Option<T>) -> Option<T> {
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
        let observer = FanoutObserver::new(cfg.observers.clone());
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
            observer,
            current: Mutex::new(None),
            packet: Mutex::new(packet),
            out: Mutex::new(ExecResult { status: "completed".into(), benched, ..Default::default() }),
            tree_broken: std::sync::atomic::AtomicBool::new(false),
            inflight: Mutex::new(HashMap::new()),
            bus_reported: Mutex::new(0),
            epochs: Mutex::new(epochs),
            pool_load: Mutex::new(HashMap::new()),
        }
    }

    pub(crate) fn notify(&self, event: &ObserveEvent<'_>) {
        self.observer.on(event);
    }

    /// What workers said to each other this wave, as one event (and so into the run's record).
    fn report_bus(&self) {
        let Some(bus) = &self.cfg.bus else { return };
        let mut reported = self.bus_reported.lock().unwrap();
        if let Some((last_seq, fresh)) = bus.poll_messages(*reported) {
            *reported = last_seq;
            drop(reported);
            self.emit(harness_protocol::RunEventKind::BusMessages, json!({"messages": fresh}));
        }
    }

    /// Parks a step on a question for the person and waits for the answer, up to `blocked_wait_s`.
    pub(crate) async fn park(&self, index: usize, step: &Step, worker: &str, question: &str, why: &str) -> Parked {
        let wait = self.cfg.blocked_wait_s.max(0.0);
        let until = unix_now() + wait;
        let shown = redact::scrub(question).0;
        self.update_step(index, |s| {
            s.status = "blocked".into();
            s.blocked_reason = Some(format!("{ASKS}{shown}"));
            s.blocked_until = Some(until);
            // When it began waiting: the box's idle rule counts a parked run from here (R4).
            s.last_event_at = Some(until - wait);
        });
        self.persist_step(index);
        let event = json!({
            "step_id": step.step_id,
            "worker": worker,
            "why": why,
            "question": shown,
            "wait_s": wait,
            "until": until,
            // R3: the one id an answer from the phone must quote, once (R-08).
            "ask_id": ask_id(&self.run_id, &step.step_id, until),
            "answer": format!("cordata resume {} --direction \"…\"", self.run_id)
        });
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
                        let text: String = req
                            .text
                            .as_deref()
                            .unwrap_or("")
                            .trim()
                            .chars()
                            .filter(|c| !c.is_control() || *c == '\n')
                            .take(2000)
                            .collect();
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
            if outcome != Parked::Paused {
                s.blocked_reason = None;
                s.status = "running".into();
            }
        });
        self.persist_step(index);
        outcome
    }

    // ------------------------------------------------------------------ plan access

    pub(crate) fn step(&self, index: usize) -> Step {
        self.plan.lock().unwrap().steps[index].clone()
    }

    pub(crate) fn update_step<R>(&self, index: usize, f: impl FnOnce(&mut Step) -> R) -> R {
        f(&mut self.plan.lock().unwrap().steps[index])
    }

    pub(crate) fn out<R>(&self, f: impl FnOnce(&mut ExecResult) -> R) -> R {
        f(&mut self.out.lock().unwrap())
    }

    pub(crate) fn emit(&self, kind: harness_protocol::RunEventKind, payload: Value) {
        let ev = harness_protocol::RunEvent::to_value(kind, &self.run_id, payload);
        if let Some(listener) = &self.cfg.on_event {
            listener(ev.clone());
        }
        self.notify(&ObserveEvent::RunEvent {
            kind,
            run_id: &self.run_id,
            event: &ev,
        });
    }

    // ------------------------------------------------------------------ choosing

    pub(crate) fn level(&self, c: &Runnable) -> &'static str {
        self.quota.level(&c.candidate.family, c.candidate.model.as_deref())
    }

    pub(crate) fn pool_id(&self, c: &Runnable) -> String {
        self.quota.pool_id_for(&c.candidate.family, c.candidate.model.as_deref())
    }

    fn headroom(&self, c: &Runnable) -> f64 {
        self.quota.pool_pct(&c.candidate.family, c.candidate.model.as_deref())
    }

    /// Tasks running on `pool` right now.
    pub(crate) fn load(&self, pool: &str) -> usize {
        self.pool_load.lock().unwrap().get(pool).copied().unwrap_or(0)
    }

    /// The pools among `candidates` that run as many tasks as their `concurrency` allows.
    pub(crate) fn full_pools(&self, candidates: &[Runnable]) -> HashSet<String> {
        candidates
            .iter()
            .filter_map(|c| {
                let cap = self.quota.concurrency(&c.candidate.family, c.candidate.model.as_deref())?;
                let pool = self.pool_id(c);
                (self.load(&pool) >= cap.max(1) as usize).then_some(pool)
            })
            .collect()
    }

    /// The worker for the next attempt: `ok` pools before `soft` ones; within a level, `strongest_first` or `high`
    /// complexity takes the highest tier, `low` the lowest unit price (ties: the least busy pool, most pool headroom,
    /// then list order), `medium` the least busy pool (ties: list order), so the steps of a wave spread over the
    /// subscriptions instead of queueing on the first.
    pub fn pick(&self, exclude_pools: &HashSet<String>, complexity: &str, candidates: &[Runnable]) -> Option<Runnable> {
        let usable: Vec<&Runnable> = candidates.iter().filter(|c| !exclude_pools.contains(&self.pool_id(c))).collect();
        if self.cfg.strongest_first && self.cfg.profile.is_empty() {
            return usable.into_iter().find(|c| matches!(self.level(c), "ok" | "soft")).cloned();
        }
        let effective_complexity = if self.cfg.strongest_first { "high" } else { complexity };
        for wanted in ["ok", "soft"] {
            let at_level: Vec<&Runnable> = usable.iter().copied().filter(|c| self.level(c) == wanted).collect();
            if at_level.is_empty() {
                continue;
            }
            if !matches!(effective_complexity, "high" | "low") || self.cfg.profile.is_empty() {
                return at_level.iter().enumerate().min_by_key(|(i, c)| (self.load(&self.pool_id(c)), *i)).map(|(_, c)| (*c).clone());
            }
            let key = |position: usize, c: &Runnable| {
                let (tier, price) = self.cfg.profile.get(&c.key()).copied().unwrap_or((1, f64::INFINITY));
                let primary = if effective_complexity == "high" { -(tier as f64) } else { price };
                (primary, self.load(&self.pool_id(c)), self.headroom(c), position)
            };
            let best = at_level.iter().enumerate().min_by(|(ia, a), (ib, b)| {
                let (ka, kb) = (key(*ia, a), key(*ib, b));
                ka.0.total_cmp(&kb.0).then(ka.1.cmp(&kb.1)).then(ka.2.total_cmp(&kb.2)).then(ka.3.cmp(&kb.3))
            });
            return best.map(|(_, c)| (*c).clone());
        }
        None
    }

    pub(crate) fn pick_fresh(&self, exclude_pools: &HashSet<String>, failed: &HashSet<String>, complexity: &str, candidates: &[Runnable]) -> Option<Runnable> {
        let benched = self.out(|o| o.benched.clone());
        let fresh: Vec<Runnable> = candidates.iter().filter(|c| !failed.contains(&c.key()) && !benched.contains(&c.key())).cloned().collect();
        let unbenched: Vec<Runnable> = candidates.iter().filter(|c| !benched.contains(&c.key())).cloned().collect();
        self.pick(exclude_pools, complexity, &fresh).or_else(|| self.pick(exclude_pools, complexity, &unbenched))
    }

    // ------------------------------------------------------------------ the person's controls

    pub(crate) fn requested(&self) -> Option<String> {
        self.cfg.controls.as_ref().and_then(|c| c.pending())
    }

    pub(crate) fn fail_with(&self, ctx: &mut StepCtx, reason: impl Into<String>) {
        let reason = reason.into();
        ctx.reason = reason.clone();
        self.out(|o| o.reason = reason);
    }

    pub(crate) fn user_pause(&self, index: usize, ctx: &mut StepCtx, failures: &[String]) -> &'static str {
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
        if let Some(bus) = &self.cfg.bus {
            bus.set_steps(&self.plan.lock().unwrap().steps.iter().map(|s| s.step_id.clone()).collect::<Vec<_>>());
        }
        let ordered = self.cfg.max_parallel <= 1 && self.plan.lock().unwrap().steps.iter().all(|s| s.depends_on.is_empty());
        if !ordered {
            self.run_waves().await;
        } else {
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
        // Steps that failed for good this pass, and why: what depends on them cannot run, the rest goes on.
        let mut given_up: Vec<(String, String)> = Vec::new();
        loop {
            let (done, pending, stuck): (HashSet<String>, Vec<Step>, Vec<String>) = {
                let plan = self.plan.lock().unwrap();
                let done = plan.steps.iter().filter(|s| matches!(s.status.as_str(), "completed" | "skipped")).map(|s| s.step_id.clone()).collect();
                let lost = downstream(&plan.steps, given_up.iter().map(|(id, _)| id.as_str()));
                let open = plan.steps.iter().filter(|s| !matches!(s.status.as_str(), "completed" | "skipped"));
                let (pending, stuck): (Vec<&Step>, Vec<&Step>) = open.partition(|s| !lost.contains(&s.step_id));
                (done, pending.into_iter().cloned().collect(), stuck.into_iter().map(|s| s.step_id.clone()).collect())
            };
            if pending.is_empty() {
                if let Some((id, why)) = given_up.first() {
                    let blocked: Vec<String> = stuck.iter().filter(|s| !given_up.iter().any(|(g, _)| g == *s)).cloned().collect();
                    self.out(|o| {
                        o.status = "failed".into();
                        o.reason = if blocked.is_empty() {
                            why.clone()
                        } else {
                            format!("{why} (not run, they depend on step {id}: {}; every other step is done and kept)", blocked.join(", "))
                        };
                    });
                }
                return;
            }
            if let Some(asked) = self.requested() {
                let (status, reason) = if asked == "pause" { ("paused", "paused by the person") } else { ("cancelled", "cancelled by the person") };
                self.out(|o| (o.status, o.reason) = (status.into(), reason.into()));
                return;
            }
            let mut wave = form_wave(&pending, &done, self.cfg.max_parallel);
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
            if wave.len() > 1
                && verdicts.iter().all(|v| *v == "completed")
                && !self.tree_broken.load(std::sync::atomic::Ordering::Relaxed)
                && let Some(check) = &self.cfg.step_check
                && let Some(problem) = check(self.project.clone()).await
            {
                self.tree_broken.store(true, std::sync::atomic::Ordering::Relaxed);
                self.emit(
                    harness_protocol::RunEventKind::WaveCheck,
                    json!({"steps": wave.iter().map(|s| s.step_id.clone()).collect::<Vec<_>>(), "ok": false, "problem": problem.chars().take(600).collect::<String>()}),
                );
            }
            self.report_bus();
            if let Some(last) = contexts.iter().rev().find_map(|c| c.current.clone()) {
                *self.current.lock().unwrap() = Some(last);
            }
            *self.packet.lock().unwrap() = None;
            for ((ctx, verdict), step) in contexts.iter().zip(&verdicts).zip(&wave) {
                if *verdict == "failed" {
                    // The rest of the plan that does not need this step goes on; the run still ends failed.
                    given_up.push((step.step_id.clone(), ctx.reason.clone()));
                    if ctx.last_packet.is_some() {
                        self.out(|o| o.last_packet = ctx.last_packet.clone());
                    }
                    continue;
                }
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
    let (Some(pa), Some(pb)) = (scope_prefixes(a), scope_prefixes(b)) else { return true };
    pa.iter().any(|x| pb.iter().any(|y| x == y || x.starts_with(&format!("{y}/")) || y.starts_with(&format!("{x}/"))))
}

/// Pending steps whose dependencies are all done, taken in plan order while their scopes stay pairwise disjoint. A
/// step never overtakes an earlier pending step whose scope overlaps its own (or is unknown): steps that could collide
/// run in plan order, whatever `depends_on` says.
pub fn form_wave(pending: &[Step], done: &HashSet<String>, max_parallel: usize) -> Vec<Step> {
    let mut wave: Vec<Step> = Vec::new();
    for (i, step) in pending.iter().enumerate() {
        if wave.len() >= max_parallel {
            break;
        }
        if !step.depends_on.iter().all(|d| done.contains(d)) || pending[..i].iter().any(|o| scopes_overlap(&step.file_scope, &o.file_scope)) {
            continue;
        }
        wave.push(step.clone());
    }
    wave
}

/// The ids of `failed` and of every step that depends on one of them, directly or not.
pub fn downstream<'s>(steps: &[Step], failed: impl IntoIterator<Item = &'s str>) -> HashSet<String> {
    let mut lost: HashSet<String> = failed.into_iter().map(str::to_owned).collect();
    loop {
        let more: Vec<String> = steps.iter().filter(|s| !lost.contains(&s.step_id) && s.depends_on.iter().any(|d| lost.contains(d))).map(|s| s.step_id.clone()).collect();
        if more.is_empty() {
            return lost;
        }
        lost.extend(more);
    }
}

/// Whole seconds since the epoch, for task ids.
pub fn unix_seconds() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Why a run stopped before `step_id`: each pool's room against what a step usually takes, and when it frees up.
pub(crate) fn usage_low_note(step_id: &str, short: &[Headroom]) -> String {
    let now = unix_now();
    let amount = |unit: Unit, v: f64| match unit {
        Unit::Usd => format!("${v:.2}"),
        _ if v >= 1e6 => format!("{:.1}M {}", v / 1e6, unit.as_str()),
        _ if v >= 1e3 => format!("{:.0}k {}", v / 1e3, unit.as_str()),
        _ => format!("{v:.0} {}", unit.as_str()),
    };
    let duration = |secs: f64| if secs >= 3600.0 { format!("{}h{:02}m", (secs / 3600.0) as i64, ((secs % 3600.0) / 60.0) as i64) } else { format!("{}m", (secs / 60.0).ceil() as i64) };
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

/// The single-use id of one question (R3, R-08): the run, the step and when the wait ends, hashed. An answer over SSH
/// must quote it, and it is spent once used.
pub fn ask_id(run_id: &str, step_id: &str, until: f64) -> String {
    use std::hash::{Hash, Hasher};
    // `DefaultHasher::new` has fixed keys: the same question always gets the same id, in any process.
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (run_id, step_id, until.to_bits()).hash(&mut h);
    format!("ask-{:016x}", h.finish())
}
