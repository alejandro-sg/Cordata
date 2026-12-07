//! The worker contract: one bounded task in, one typed result out. Errors are returned as [`WorkerResult`], never
//! raised, so the state machine decides how to recover.

use std::sync::Arc;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::quota::UsageOutcome;
use crate::types::{Extensions, Role, Scope, TaskId};

pub const READ_ONLY_ROLES: [&str; 2] = ["plan", "audit"];
pub const STATUSES: [&str; 4] = ["completed", "failed", "cancelled", "quota_limit"];
/// How a failed result starts when the worker changed nothing after being refused something: it will do the same again.
pub const GAVE_UP: &str = "the worker made no change and was refused";

#[derive(Debug, Clone)]
pub struct TaskPacket {
    pub task_id: TaskId,
    pub role: Role,
    pub prompt: String,
    pub cwd: String,
    pub file_scope: Scope,
    pub budget_usd: Option<f64>,
    pub budget_tokens: Option<i64>,
    pub timeout_s: f64,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub checkpoint_hash: Option<String>,
    pub handoff_context: Option<Value>,
    pub json_schema: Option<Value>,
    pub epoch: u32,
    /// L3 extensions (e.g., bus grants) carried without coupling L2 to L3 crates.
    pub extensions: Extensions,
}

/// In a task's [`Extensions`]: the project an isolated step's clone was made from (the packet's `cwd` is the clone).
/// A confined worker may not write it, directly or through a link the clone kept (audit R3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClonedFrom(pub std::path::PathBuf);

impl TaskPacket {
    pub fn new(task_id: &str, role: Role, prompt: &str, cwd: &str) -> Self {
        Self {
            task_id: task_id.into(),
            role,
            prompt: prompt.into(),
            cwd: cwd.into(),
            file_scope: Vec::new(),
            budget_usd: None,
            budget_tokens: None,
            timeout_s: 1800.0,
            model: None,
            effort: None,
            checkpoint_hash: None,
            handoff_context: None,
            json_schema: None,
            epoch: 0,
            extensions: Extensions::new(),
        }
    }

    /// The paths this task may change: nothing for a read-only role, the declared scope otherwise.
    pub fn writable_scope(&self) -> Scope {
        if self.role.is_read_only() { Vec::new() } else { self.file_scope.clone() }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkerResult {
    pub worker_id: String,
    /// One of [`STATUSES`].
    pub status: String,
    pub exit_code: i32,
    pub duration_s: f64,
    pub cost_usd: f64,
    pub tokens_in: i64,
    pub tokens_out: i64,
    pub files_changed: Vec<String>,
    pub diff_stat: String,
    pub raw_output: String,
    #[serde(default)]
    pub error_message: Option<String>,
    #[serde(default)]
    pub session_handle: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub structured: Option<Value>,
    /// The stop was the provider's limit (a 429, "usage limit reached"), not the task's own budget.
    #[serde(default)]
    pub rate_limited: bool,
    /// The stop was the task's own budget (`budget_usd` / `budget_tokens`), not the pool's or the provider's limit:
    /// the step needs a bigger budget, the pool may still have room.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub budget_stop: bool,
    /// Files changed outside the task's writable scope. Must be empty; the audit fails the step otherwise.
    #[serde(default)]
    pub out_of_scope: Vec<String>,
    #[serde(default)]
    pub denied: Vec<String>,
    #[serde(default = "one")]
    pub requests: i64,
    /// The provider's own reading of its quota windows.
    #[serde(default)]
    pub provider_quota: Value,
    /// H-11 epoch fencing token echoed from [`TaskPacket::epoch`]. `0` means unfenced/unset.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub epoch: u32,
}

fn one() -> i64 {
    1
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

impl WorkerResult {
    pub fn new(worker_id: &str, status: &str) -> Self {
        Self {
            worker_id: worker_id.into(),
            status: status.into(),
            exit_code: i32::from(status != "completed"),
            duration_s: 0.0,
            cost_usd: 0.0,
            tokens_in: 0,
            tokens_out: 0,
            files_changed: Vec::new(),
            diff_stat: String::new(),
            raw_output: String::new(),
            error_message: None,
            session_handle: None,
            model: None,
            structured: None,
            rate_limited: false,
            budget_stop: false,
            out_of_scope: Vec::new(),
            denied: Vec::new(),
            requests: 1,
            provider_quota: Value::Null,
            epoch: 0,
        }
    }

    pub fn ok(&self) -> bool {
        self.status == "completed"
    }

    pub fn usage_outcome(&self) -> UsageOutcome {
        UsageOutcome {
            model: self.model.clone(),
            tokens_in: self.tokens_in,
            tokens_out: self.tokens_out,
            cost_usd: self.cost_usd,
            requests: Some(self.requests),
            rate_limited: self.rate_limited,
            provider_quota: self.provider_quota.clone(),
        }
    }
}

/// A progress event while a worker runs (`init`, `progress`, `tool_use`, `text`, `error`, `quota`, …).
#[derive(Debug, Clone, PartialEq)]
pub struct WorkerEvent {
    pub event_type: String,
    pub payload: Value,
}

pub type EventSink = Arc<dyn Fn(WorkerEvent) + Send + Sync>;

pub trait Worker: Send + Sync {
    /// A stable id for metering and routing: `<family>` or `<family>:<variant>`.
    fn worker_id(&self) -> &str;

    /// Runs `task` to completion, reporting progress to `events`. Never fails: errors are results.
    fn run<'a>(&'a self, task: TaskPacket, events: EventSink) -> BoxFuture<'a, WorkerResult>;

    /// Stops a running task (its process group is killed; `run` then returns a `cancelled` result).
    fn cancel<'a>(&'a self, task_id: &'a str) -> BoxFuture<'a, bool>;

    /// Sends mid-run input (steering, answers) into a running task's stdin if supported.
    fn send_input(&self, _task_id: &str, _text: &str) -> bool {
        false
    }

    /// False when the worker cannot run shell commands (agy headless): a lead or reviewer that must run the checks
    /// prefers one that can.
    fn can_run_commands(&self) -> bool {
        true
    }

    /// Why this worker cannot run here at all (no CLI, no sandbox), checked once before a run spends anything.
    /// `None`: nothing known to stop it.
    fn preflight(&self) -> Option<String> {
        None
    }
}
