//! `harness-routing`: which worker runs a step next, as a pure state machine (harness RFC M9a, L2; the shape is
//! Switchyard's sans-I/O router). The router returns a [`RouteStep`]; the orchestrator does the work and reports back an
//! [`Observation`].
//!
//! Defaults are closed (06-self-healing): [`RouterConfig::fail_open`] must be false, a step never leaves its category
//! (local Ollama never silently becomes a cloud CLI) unless the pair is listed in [`RouterConfig::fallbacks`], and when
//! nothing fits the router asks the person instead of guessing.

pub mod escalation;

use std::collections::BTreeMap;

pub use escalation::{Escalation, EscalationConfig, Verdict};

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
    /// The strongest worker each stage may use, whatever escalation asks: a cost and blast-radius cap. A stage with
    /// no ceiling routes nothing: the person is asked (closed by default).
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
    /// Run the step with one of these: all of one strength (the current one, or the next stronger after a confirmed
    /// escalation), own category first. Rotating among them never escalates. Never empty.
    RunWorker { candidates: Vec<Candidate>, escalated: bool },
    /// Nothing fits: the person decides. The text says why.
    AskPerson(String),
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    FailOpen,
    Escalation(&'static str),
}

/// The router: config plus the escalation state of every step and stage it has seen.
#[derive(Debug, Clone)]
pub struct Router {
    config: RouterConfig,
    escalations: BTreeMap<(String, Stage), Escalation>,
}

impl Router {
    /// Refuses a `fail_open` config (availability never beats asking the person) and an escalation config that would
    /// escalate on noise.
    pub fn new(config: RouterConfig) -> Result<Self, ConfigError> {
        if config.fail_open {
            return Err(ConfigError::FailOpen);
        }
        config.escalation.validate().map_err(ConfigError::Escalation)?;
        Ok(Self { config, escalations: BTreeMap::new() })
    }

    fn category_ok(&self, from: &str, to: &str) -> bool {
        from == to || self.config.fallbacks.iter().any(|(f, t)| f == from && t == to)
    }

    /// Forgets a step's escalation state, at every stage: call it when the step ends any way but done (cancelled,
    /// replanned, out of budget) or before a step id is reused.
    pub fn forget(&mut self, step: &str) {
        self.escalations.retain(|(s, _), _| s != step);
    }

    pub fn next(&mut self, obs: &Observation) -> RouteStep {
        if obs.done {
            self.forget(&obs.step);
            return RouteStep::Done;
        }
        let Some(&ceiling) = self.config.ceilings.get(&obs.stage) else {
            return RouteStep::AskPerson(format!("stage {:?} has no ceiling configured, so no worker is routed for step {}", obs.stage, obs.step));
        };
        let config = self.config.escalation.clone();
        let state = self.escalations.entry((obs.step.clone(), obs.stage)).or_insert_with(|| Escalation::new(config));
        // Escalation needs a worker to escalate from.
        let verdict = match (obs.current, obs.score, obs.evidence.as_deref()) {
            (Some(_), Some(s), Some(e)) => state.observe(s, e),
            _ => Verdict::Hold,
        };
        if verdict == Verdict::Capped {
            return RouteStep::AskPerson(format!("step {} keeps failing after its escalation; the person decides", obs.step));
        }
        let escalate = verdict == Verdict::Escalate;
        let allowed: Vec<&Candidate> = obs
            .available
            .iter()
            .filter(|c| c.strength <= ceiling)
            // An escalation stays in the step's own category; a listed fallback is only for finding a worker at all.
            .filter(|c| if escalate { c.category == obs.category } else { self.category_ok(&obs.category, &c.category) })
            .collect();
        let target = match (escalate, obs.current) {
            (true, Some(cur)) => allowed.iter().map(|c| c.strength).filter(|s| *s > cur).min(),
            // Without a confirmed escalation: the same strength, or the next weaker one, never a stronger one.
            (false, Some(cur)) => allowed.iter().any(|c| c.strength == cur).then_some(cur).or_else(|| allowed.iter().map(|c| c.strength).filter(|s| *s < cur).max()),
            (_, None) => allowed.iter().map(|c| c.strength).min(),
        };
        let Some(strength) = target else {
            let why = if escalate {
                format!("step {} needs a stronger worker than {}, and none is allowed at stage {:?} (ceiling {ceiling}) in {}", obs.step, obs.current.unwrap_or(0), obs.stage, obs.category)
            } else {
                format!("no worker for step {} in {} at stage {:?} (ceiling {ceiling})", obs.step, obs.category, obs.stage)
            };
            return RouteStep::AskPerson(why);
        };
        let mut fit: Vec<Candidate> = allowed.into_iter().filter(|c| c.strength == strength).cloned().collect();
        fit.sort_by(|a, b| (a.category != obs.category).cmp(&(b.category != obs.category)).then(a.id.cmp(&b.id)));
        RouteStep::RunWorker { candidates: fit, escalated: escalate }
    }
}
