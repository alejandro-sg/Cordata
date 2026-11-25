//! Generic candidate, runnable worker, outcome, and roster contracts for the L2 orchestrator.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::Value;

use crate::worker::Worker;

/// A runnable worker/model pair, as the policy sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub worker_id: String,
    /// Provider family (`claude_code`, `antigravity`, `ollama`) — what the quota pools match on.
    pub family: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// The vendor behind the model; the harden role compares these.
    pub model_family: String,
}

impl Candidate {
    pub fn key(&self) -> String {
        // Effort is part of the arm: `opus@high` earns its own record apart from `opus@medium`.
        let effort = self.effort.as_deref().filter(|e| !e.is_empty()).map_or(String::new(), |e| format!("@{e}"));
        format!("{}:{}{effort}", self.worker_id, self.model.as_deref().unwrap_or("default"))
    }
}

/// A candidate paired with the [`Worker`] instance that runs it.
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

/// One run's verdict on a candidate. `reward` is the continuous per-step reward in `[-1, 1]`.
#[derive(Debug, Clone, Default)]
pub struct Outcome {
    pub ok: bool,
    pub norm_cost: Option<f64>,
    pub reward: Option<f64>,
    pub final_: bool,
    pub step_id: Option<String>,
    pub reward_version: Option<Value>,
}

/// Ranks candidates per role (the learned dispatcher, or a fixed order) and learns from outcomes.
pub trait Roster {
    fn rank(&mut self, role: &str, task_class: &str, exclude_model_families: &HashSet<String>) -> Vec<Runnable>;
    fn observe(&mut self, role: &str, task_class: &str, candidate: &Candidate, outcome: &Outcome);
    /// Candidate key → (tier rank, unit price): routes a step by its complexity. Empty keeps list order.
    fn profile(&self) -> HashMap<String, (i64, f64)> {
        HashMap::new()
    }
    /// The per-attempt route hook for the execute phase (harness RFC M9a). `None` (the default): no routing.
    fn route(&self) -> Option<crate::executor::Route> {
        None
    }
}

/// A fixed order per role (tests, and the baseline).
#[derive(Default)]
pub struct StaticRoster {
    pub roles: HashMap<String, Vec<Runnable>>,
    pub observed: Vec<(String, String, String, Outcome)>,
    pub profile: HashMap<String, (i64, f64)>,
}

impl Roster for StaticRoster {
    fn rank(&mut self, role: &str, _task_class: &str, exclude: &HashSet<String>) -> Vec<Runnable> {
        self.roles
            .get(role)
            .into_iter()
            .flatten()
            .filter(|c| !exclude.contains(&c.candidate.model_family))
            .cloned()
            .collect()
    }

    fn observe(&mut self, role: &str, task_class: &str, candidate: &Candidate, outcome: &Outcome) {
        self.observed.push((role.into(), task_class.into(), candidate.key(), outcome.clone()));
    }

    fn profile(&self) -> HashMap<String, (i64, f64)> {
        self.profile.clone()
    }
}
