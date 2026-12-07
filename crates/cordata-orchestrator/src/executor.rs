//! Compatibility layer over [`harness_orchestra::executor`] (L2) wiring `cordata-bus`,
//! `harness-repomap`, `TapeObserver`, and `audit::touches_build` (harness RFC M6c).

use std::collections::HashMap;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use harness_orchestra::EpochFence;
use harness_orchestra::observer::Observer;
use harness_orchestra::tape::TapeObserver;
use harness_store::{EventLog, RunStore};
use serde_json::Value;

pub use harness_orchestra::executor::{
    ASKS, Controls, ExecResult, Harvest, Isolation, Listener, MAX_ATTEMPTS, PeerBus, PromptContextFn, Rerank,
    SandboxHandle, StepCheck, StepCheckFilter, diff_paths, direction_line, downstream, form_wave, scope_prefixes,
    scopes_overlap, step_prompt, unix_seconds,
};
pub use harness_orchestra::handoff::HandoffPacket;
pub use harness_orchestra::plan::Plan;
pub use harness_orchestra::quota::QuotaLedger;
pub use harness_orchestra::record::HandoffStore;
pub use harness_orchestra::roster::Runnable;
pub use harness_orchestra::worker::TaskPacket;

use crate::checkpoints::Checkpoints;

/// Adapts [`peer_bus::Bus`] to the L2 [`PeerBus`] trait.
pub struct CordataBusAdapter(pub Arc<peer_bus::Bus>);

impl PeerBus for CordataBusAdapter {
    fn poll_messages(&self, after_seq: u64) -> Option<(u64, Vec<Value>)> {
        self.0.poll_messages(after_seq)
    }

    fn grant_task(
        &self,
        step_id: &str,
        role: &str,
        worker_key: &str,
        family: &str,
        scope: &[String],
        task: &mut TaskPacket,
    ) -> Option<String> {
        self.0.grant_task(step_id, role, worker_key, family, scope, task)
    }

    fn revoke_grant(&self, token: &str) {
        self.0.revoke_grant(token);
    }

    fn digest(&self, max_chars: usize) -> Option<String> {
        self.0.digest(max_chars)
    }

    fn take_return(&self, step_id: &str, kind: &str) -> Option<String> {
        PeerBus::take_return(&*self.0, step_id, kind)
    }

    fn post_system(&self, step_id: &str, worker_key: &str, from: &str, kind: &str, body: &str) {
        self.0.post_system(step_id, worker_key, from, kind, body);
    }
}

pub struct Config {
    pub timeout_s: f64,
    pub extra_prompt: String,
    pub start_packet: Option<HandoffPacket>,
    pub max_attempts: usize,
    pub profile: HashMap<String, (i64, f64)>,
    pub max_parallel: usize,
    pub strongest_first: bool,
    pub isolate: bool,
    pub on_event: Option<Listener>,
    pub on_usage: Option<Listener>,
    pub controls: Option<Arc<dyn Controls>>,
    pub isolation: Option<Arc<dyn Isolation>>,
    pub rerank: Option<Rerank>,
    pub route: Option<harness_orchestra::executor::Route>,
    pub bus: Option<Arc<peer_bus::Bus>>,
    pub benched: Vec<String>,
    pub artifacts_dir: Option<PathBuf>,
    pub step_check: Option<StepCheck>,
    pub blocked_wait_s: f64,
    pub epochs: EpochFence,
    /// The run's `--max-usd` bounds the subscription families too (`RunConfig::max_usd_explicit`).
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
            controls: None,
            isolation: None,
            rerank: None,
            route: None,
            bus: None,
            benched: Vec::new(),
            artifacts_dir: None,
            step_check: None,
            blocked_wait_s: 0.0,
            epochs: EpochFence::new(),
            max_usd_explicit: false,
        }
    }
}

pub struct StepExecutor<'a>(harness_orchestra::executor::StepExecutor<'a>);

impl<'a> Deref for StepExecutor<'a> {
    type Target = harness_orchestra::executor::StepExecutor<'a>;
    fn deref(&self) -> &Self::Target {
        &self.0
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
        cfg: Config,
    ) -> Self {
        let mut observers: Vec<Arc<dyn Observer>> = Vec::new();
        if let Some(dir) = &cfg.artifacts_dir {
            observers.push(Arc::new(TapeObserver::new(dir, run_id)));
        }
        let prompt_context: PromptContextFn = Arc::new(|project: &Path, desc: &str, file_scope: &[String]| {
            let mentioned: Vec<&str> = file_scope.iter().map(String::as_str).collect();
            let repomap = harness_repomap::render_cached(project, desc, &mentioned, 1000);
            if repomap.trim().is_empty() {
                None
            } else {
                Some(format!("\n\nRepository definitions relevant to this step:\n```\n{}\n```", repomap.trim()))
            }
        });
        let step_check_filter: StepCheckFilter = Arc::new(|files: &[String]| pipeline_coding::audit::touches_build(files));
        let inner_cfg = harness_orchestra::executor::Config {
            timeout_s: cfg.timeout_s,
            extra_prompt: cfg.extra_prompt,
            start_packet: cfg.start_packet,
            max_attempts: cfg.max_attempts,
            profile: cfg.profile,
            max_parallel: cfg.max_parallel,
            strongest_first: cfg.strongest_first,
            isolate: cfg.isolate,
            on_event: cfg.on_event,
            on_usage: cfg.on_usage,
            observers,
            controls: cfg.controls,
            isolation: cfg.isolation,
            rerank: cfg.rerank,
            route: cfg.route,
            bus: cfg.bus.map(|b| Arc::new(CordataBusAdapter(b)) as Arc<dyn PeerBus>),
            benched: cfg.benched,
            artifacts_dir: cfg.artifacts_dir,
            step_check: cfg.step_check,
            step_check_filter: Some(step_check_filter),
            prompt_context: Some(prompt_context),
            blocked_wait_s: cfg.blocked_wait_s,
            epochs: cfg.epochs,
            max_usd_explicit: cfg.max_usd_explicit,
        };
        Self(harness_orchestra::executor::StepExecutor::new(
            run_id, project, plan, candidates, runs, events, handoffs, quota, checkpoints, inner_cfg,
        ))
    }

    pub async fn run(&self) -> ExecResult {
        self.0.run().await
    }
}
