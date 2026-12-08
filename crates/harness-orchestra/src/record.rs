//! Run record, configuration drift detection, and `RunStore` / `HandoffStore` persistence helpers.

use std::collections::{BTreeMap, HashMap};

use harness_store::{Result as StoreResult, RunStore, StoreError, Versioned};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::epoch::EpochFence;
use crate::recovery::StepRecovery;
use crate::types::RunState;

/// Safety guards: a resume that turns one of these from on to off is refused unless the person says so.
const GUARDS: [&str; 5] = ["harden", "tier2", "screen", "conformance", "isolate_waves"];

/// How the settings of a resume differ from the ones the run was started with.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConfigDrift {
    /// Guards that were on and are now off.
    pub weakened: Vec<String>,
    /// Every setting that differs, as `name: was → now` (a superset of `weakened`).
    pub changed: Vec<String>,
}

/// Compare `now` with the settings recorded in `record`. A record with none (older run) has no drift to report.
pub fn config_drift(record: &RunRecord, now: &RunConfig) -> ConfigDrift {
    let Some(then) = &record.config else { return ConfigDrift::default() };
    let (Ok(Value::Object(then)), Ok(Value::Object(now))) = (serde_json::to_value(then), serde_json::to_value(now)) else {
        return ConfigDrift::default();
    };
    let mut drift = ConfigDrift::default();
    for (key, was) in &then {
        let is = now.get(key).unwrap_or(&Value::Null);
        if was != is {
            drift.changed.push(format!("{key}: {was} → {is}"));
            if GUARDS.contains(&key.as_str()) && *was == Value::Bool(true) && *is == Value::Bool(false) {
                drift.weakened.push(key.clone());
            }
        }
    }
    drift
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunConfig {
    pub max_usd: f64,
    pub max_tokens: Option<i64>,
    pub max_drift_retries: i64,
    pub max_replans: i64,
    pub max_step_recoveries: i64,
    pub harden: bool,
    pub tier2: bool,
    #[serde(default = "d_true")]
    pub screen: bool,
    pub step_timeout_s: f64,
    pub plan_timeout_s: f64,
    pub research: bool,
    pub conformance: bool,
    pub max_rounds: i64,
    pub max_parallel: usize,
    pub isolate_waves: bool,
    pub max_synth_fixes: i64,
    #[serde(default = "d_land")]
    pub land: String,
    #[serde(default = "d_true")]
    pub step_check: bool,
    #[serde(default = "d_true")]
    pub keep_for_review: bool,
    #[serde(default)]
    pub review_plan: bool,
    /// M9b: fresh-context review rounds after harden (`orchestrator.review`). Off by default.
    #[serde(default)]
    pub review: bool,
    #[serde(default = "d_blocked_wait")]
    pub blocked_wait_s: f64,
    /// M8c: a running step with no sign of life (step event, usage, bus post or status, progress tick) this long is
    /// shown as stalled (`Silent`) on the board. Never tune it inside a gate.
    #[serde(default = "d_quiet_after")]
    pub quiet_after_s: f64,
    /// The person set `max_usd` themselves (`--max-usd`, `orchestrator.maxUsd`): it then bounds every dollar a run
    /// reports, the subscription families' list-price estimates included. Otherwise it bounds pay-as-you-go spend only
    /// ([`crate::quota::bounded_envelope`]).
    #[serde(default)]
    pub max_usd_explicit: bool,
    /// The lead that reviews the combined work against the plan (`orchestrator.lead`): a candidate key or its prefix
    /// (`claude_code:opus`, `claude_code`). `None`: the strongest usable candidate that can run commands.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead: Option<String>,
    /// A plan written by the caller (`cordata run --plan FILE`): the run builds it instead of asking a planner, skips
    /// research, and never replans (a plan that does not work out stops the run, for the caller to replan).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_draft: Option<Value>,
}

impl Default for RunConfig {
    fn default() -> Self {
        Self {
            max_usd: 2.0,
            max_tokens: None,
            max_drift_retries: 2,
            max_replans: 1,
            max_step_recoveries: 2,
            harden: true,
            tier2: true,
            screen: true,
            step_timeout_s: 1800.0,
            plan_timeout_s: 600.0,
            research: false,
            conformance: true,
            max_rounds: 3,
            max_parallel: 3,
            isolate_waves: true,
            max_synth_fixes: 1,
            land: "all".into(),
            step_check: true,
            keep_for_review: true,
            review_plan: false,
            review: false,
            blocked_wait_s: 600.0,
            quiet_after_s: 600.0,
            max_usd_explicit: false,
            lead: None,
            plan_draft: None,
        }
    }
}

fn d_blocked_wait() -> f64 {
    600.0
}

fn d_quiet_after() -> f64 {
    600.0
}
fn d_land() -> String {
    "all".into()
}
fn d_true() -> bool {
    true
}
fn d_state() -> String {
    "plan".into()
}
fn d_class() -> String {
    "general".into()
}
fn d_workers() -> HashMap<String, Vec<String>> {
    ["research", "plan", "execute", "harden", "audit", "conformance"]
        .iter()
        .map(|r| ((*r).to_owned(), Vec::new()))
        .collect()
}
fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| d.as_secs_f64())
}

/// Persisted run record (`orch_runs.record_json` or JSON store). Every field except identity has a default and
/// unknown fields are ignored, so records written by older builds load cleanly.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub run_id: String,
    pub goal: String,
    pub cwd: String,
    #[serde(default = "d_state")]
    pub state: String,
    #[serde(default = "d_class")]
    pub task_class: String,
    #[serde(default)]
    pub plan: Option<Value>,
    #[serde(default)]
    pub start_checkpoint: Option<String>,
    #[serde(default)]
    pub drift_retries: i64,
    #[serde(default)]
    pub replans: i64,
    #[serde(default)]
    pub recoveries: i64,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub audit: Option<Value>,
    #[serde(default = "d_workers")]
    pub workers: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub research: Option<Value>,
    #[serde(default)]
    pub planner: Option<String>,
    #[serde(default)]
    pub rounds: i64,
    #[serde(default)]
    pub usage: Vec<Value>,
    #[serde(default)]
    pub handoffs: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub history: Vec<Value>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub resume_state: Option<String>,
    #[serde(default)]
    pub synthesis: Option<Value>,
    #[serde(default)]
    pub synth_fixes: i64,
    #[serde(default)]
    pub step_log: HashMap<String, Vec<Value>>,
    #[serde(default = "now")]
    pub created: f64,
    #[serde(default = "now")]
    pub updated: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<RunConfig>,
    /// H-11 monotonic epoch fence for this run and its steps.
    #[serde(default, skip_serializing_if = "EpochFence::is_empty")]
    pub epochs: EpochFence,
    /// Per-step recovery state machine records (M6b).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub step_recovery: BTreeMap<String, StepRecovery>,
    /// Where the run executes (`Local` when omitted; `Remote { host }` on a Cordata box).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<harness_protocol::Place>,
}

impl RunRecord {
    pub fn new(run_id: &str, goal: &str, cwd: &str, task_class: &str, session_id: Option<&str>) -> Self {
        Self {
            run_id: run_id.into(),
            goal: goal.into(),
            cwd: cwd.into(),
            state: d_state(),
            task_class: task_class.into(),
            plan: None,
            start_checkpoint: None,
            drift_retries: 0,
            replans: 0,
            recoveries: 0,
            reason: String::new(),
            audit: None,
            workers: d_workers(),
            research: None,
            planner: None,
            rounds: 0,
            usage: Vec::new(),
            handoffs: Vec::new(),
            warnings: Vec::new(),
            history: Vec::new(),
            session_id: session_id.map(Into::into),
            resume_state: None,
            synthesis: None,
            synth_fixes: 0,
            step_log: HashMap::new(),
            created: now(),
            updated: now(),
            config: None,
            epochs: EpochFence::new(),
            step_recovery: BTreeMap::new(),
            place: None,
        }
    }

    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).expect("a record serializes")
    }

    pub fn from_json(data: &Value) -> Option<Self> {
        let mut record: Self = serde_json::from_value(data.clone()).ok()?;
        for (role, list) in d_workers() {
            record.workers.entry(role).or_insert(list);
        }
        Some(record)
    }

    pub fn workers_of(&self, role: &str) -> &[String] {
        self.workers.get(role).map_or(&[], Vec::as_slice)
    }

    /// Parses [`Self::state`] into the typed [`RunState`] enum when known.
    pub fn run_state(&self) -> Option<RunState> {
        serde_json::from_value(Value::String(self.state.clone())).ok()
    }
}

pub fn short_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u128(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos()),
    );
    format!("{:010x}", hasher.finish() & 0xff_ffff_ffff)
}

pub fn load_run(store: &dyn RunStore, run_id: &str) -> StoreResult<Option<(RunRecord, u64)>> {
    match store.load_run(run_id) {
        Ok(Versioned { version, record }) => {
            let parsed = RunRecord::from_json(&record)
                .ok_or_else(|| StoreError::Invalid(format!("malformed run record {run_id}")))?;
            Ok(Some((parsed, version)))
        }
        Err(StoreError::NotFound(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

pub fn save_run(store: &dyn RunStore, record: &RunRecord, expected: Option<u64>) -> StoreResult<u64> {
    store.save_run(&record.run_id, &record.to_json(), expected)
}

pub fn recent_runs(store: &dyn RunStore, limit: usize) -> Vec<RunRecord> {
    let Ok(ids) = store.list_runs() else { return Vec::new() };
    ids.into_iter()
        .take(limit)
        .filter_map(|id| store.load_run(&id).ok().and_then(|v| RunRecord::from_json(&v.record)))
        .collect()
}

/// Persistence seam for step handoff packets.
pub trait HandoffStore: Send + Sync {
    fn save_handoff(&self, packet: &Value) -> StoreResult<()>;
    fn load_handoff(&self, handoff_id: &str) -> Option<Value>;
    fn handoffs_for_session(&self, session_id: &str) -> Vec<Value>;
    fn recent_handoffs(&self, limit: usize) -> Vec<Value>;
}
