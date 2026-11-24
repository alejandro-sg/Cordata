//! `harness-routing`: which worker runs a step next, as a pure state machine (harness RFC M9a, L2; the shape is
//! Switchyard's sans-I/O router). The router returns a [`RouteStep`]; the orchestrator does the work and reports back an
//! [`Observation`].
//!
//! Defaults are closed (06-self-healing): [`RouterConfig::fail_open`] must be false, a step never leaves its category
//! (local Ollama never silently becomes a cloud CLI) unless the pair is listed in [`RouterConfig::fallbacks`], and when
//! nothing fits the router asks the person instead of guessing.

pub mod escalation;

use std::collections::BTreeMap;

pub use escalation::{Escalation, EscalationConfig};

/// A worker as the router sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub id: String,
    /// `local`, `cloud`, … : a step stays inside one unless a fallback lists the move.
    pub category: String,
    /// Higher is stronger (and costlier).
    pub strength: u8,
}

/// A stage of a step's life; each has a pinned ceiling on worker strength.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Stage {
    Plan,
    Execute,
    Harden,
    Audit,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RouterConfig {
    /// The strongest worker each stage may use, whatever escalation asks: a cost and blast-radius cap.
    pub ceilings: BTreeMap<Stage, u8>,
    /// Allowed category moves `(from, to)`; none by default.
    pub fallbacks: Vec<(String, String)>,
    /// Must be false: with no candidate the router asks the person. A config that sets it is refused.
    pub fail_open: bool,
    pub escalation: EscalationConfig,
}

impl Default for RouterConfig {
    fn default() -> Self {
        Self { ceilings: BTreeMap::new(), fallbacks: Vec::new(), fail_open: false, escalation: EscalationConfig::default() }
    }
}

/// What the orchestrator reports about a step.
#[derive(Debug, Clone, PartialEq)]
pub struct Observation {
    pub step: String,
    pub stage: Stage,
    /// The category the step runs in, and the strength of the worker that last ran it (`None` before the first run).
    pub category: String,
    pub current: Option<u8>,
    /// How badly the last attempt went, 0 (fine) to 1 (failed every check); `None` before any attempt.
    pub score: Option<f64>,
    /// Identifies the evidence behind `score` (a tape or checkpoint id); the same evidence twice confirms nothing.
    pub evidence: Option<String>,
    pub done: bool,
    pub available: Vec<Candidate>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteStep {
    /// Run the step with one of these, best first. Never empty.
    RunWorker { candidates: Vec<Candidate>, escalated: bool },
    /// Nothing fits: the person decides. The text says why.
    AskPerson(String),
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    FailOpen,
}

/// The router: config plus the escalation state of every step it has seen.
#[derive(Debug, Clone)]
pub struct Router {
    config: RouterConfig,
    escalations: BTreeMap<String, Escalation>,
}

impl Router {
    /// Refuses a `fail_open` config: availability never beats asking the person.
    pub fn new(config: RouterConfig) -> Result<Self, ConfigError> {
        if config.fail_open {
            return Err(ConfigError::FailOpen);
        }
        Ok(Self { config, escalations: BTreeMap::new() })
    }

    fn ceiling(&self, stage: Stage) -> u8 {
        self.config.ceilings.get(&stage).copied().unwrap_or(u8::MAX)
    }

    fn category_ok(&self, from: &str, to: &str) -> bool {
        from == to || self.config.fallbacks.iter().any(|(f, t)| f == from && t == to)
    }

    pub fn next(&mut self, obs: &Observation) -> RouteStep {
        if obs.done {
            self.escalations.remove(&obs.step);
            return RouteStep::Done;
        }
        let ceiling = self.ceiling(obs.stage);
        let config = self.config.escalation.clone();
        let state = self.escalations.entry(obs.step.clone()).or_insert_with(|| Escalation::new(config));
        let escalate = matches!((obs.score, obs.evidence.as_deref()), (Some(s), Some(e)) if state.observe(s, e));
        let floor = obs.current.unwrap_or(0);
        let mut fit: Vec<Candidate> = obs
            .available
            .iter()
            .filter(|c| c.strength <= ceiling && self.category_ok(&obs.category, &c.category))
            .filter(|c| if escalate { c.strength > floor } else { obs.current.is_none_or(|cur| c.strength >= cur) })
            .cloned()
            .collect();
        // Own category first, then the weakest that will do (cheapest), then by id for a stable order.
        fit.sort_by(|a, b| (a.category != obs.category).cmp(&(b.category != obs.category)).then(a.strength.cmp(&b.strength)).then(a.id.cmp(&b.id)));
        if fit.is_empty() {
            let why = if escalate {
                format!("step {} needs a stronger worker than strength {floor}, and none is allowed at stage {:?} (ceiling {ceiling}) in {}", obs.step, obs.stage, obs.category)
            } else {
                format!("no worker for step {} in {} at stage {:?} (ceiling {ceiling})", obs.step, obs.category, obs.stage)
            };
            return RouteStep::AskPerson(why);
        }
        RouteStep::RunWorker { candidates: fit, escalated: escalate }
    }
}
