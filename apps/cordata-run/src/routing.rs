//! `harness-routing` wired into `cordata run` (harness RFC M9a): the execute phase asks a [`Router`] which workers each
//! attempt may use.
//!
//! Off unless `orchestrator.routeCeiling` names a tier (`fast`, `standard` or `strong`): that is the execute stage's
//! pinned ceiling. With it on, closed by default:
//! * a step starts on the weakest allowed tier, and moves to a stronger one only after two failed attempts in a row
//!   (confirmed escalation, once per step), never past the ceiling;
//! * a step stays in its category (`local`: Ollama through Cordata's engine; `cloud`: the coding CLIs) unless
//!   `orchestrator.routeFallbacks` lists the move (`"local>cloud"`);
//! * when nothing fits, the step parks and the person decides (`fail_open` is always false).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use harness_orchestra::executor::{Route, RouteCandidate, RouteQuery};
use harness_routing::{Candidate, EscalationConfig, Observation, RouteStep, Router, RouterConfig, Stage};

/// A tier rank (0 fast, 1 standard, 2 strong) as a router strength (1-3).
fn strength(tier: i64) -> u8 {
    (tier.clamp(0, 254) + 1) as u8
}

/// `local` for a family Cordata runs in its own engine (`ollama`, Ollama Cloud, and `ollama_local`), `cloud` for a
/// coding CLI. This is the split `orchestrator.routeFallbacks` names (docs/settings.md): calling Ollama Cloud `cloud`
/// would let a step move from Cordata's engine to a CLI with no `local>cloud` rule.
pub fn category(family: &str) -> &'static str {
    if matches!(family, "ollama" | "ollama_local") { "local" } else { "cloud" }
}

/// The route hook for a ceiling tier name and fallback rules, or `None` when routing is off (no ceiling, or `off`).
pub fn route(ceiling: Option<&str>, fallbacks: &[String]) -> Result<Option<Route>, String> {
    let tier = match ceiling {
        None | Some("" | "off") => return Ok(None),
        Some("fast") => 0,
        Some("standard") => 1,
        Some("strong") => 2,
        Some(other) => return Err(format!("orchestrator.routeCeiling: {other:?} is not fast, standard, strong or off")),
    };
    let fallbacks = fallbacks
        .iter()
        .map(|rule| match rule.split_once('>') {
            Some((from, to)) => {
                let (from, to) = (from.trim(), to.trim());
                if ["local", "cloud"].contains(&from) && ["local", "cloud"].contains(&to) && from != to {
                    Ok((from.to_owned(), to.to_owned()))
                } else {
                    Err(format!("orchestrator.routeFallbacks: {rule:?} is not \"local>cloud\" or \"cloud>local\""))
                }
            }
            None => Err(format!("orchestrator.routeFallbacks: {rule:?} is not \"local>cloud\" or \"cloud>local\"")),
        })
        .collect::<Result<Vec<_>, _>>()?;
    let config = RouterConfig { ceilings: BTreeMap::from([(Stage::Execute, strength(tier))]), fallbacks, fail_open: false, escalation: EscalationConfig::default() };
    let router = Mutex::new(Router::new(config).map_err(|e| format!("orchestrator router: {e:?}"))?);
    Ok(Some(Arc::new(move |query: &RouteQuery| decide(&mut router.lock().unwrap_or_else(|e| e.into_inner()), query))))
}

fn decide(router: &mut Router, query: &RouteQuery) -> Result<Vec<String>, String> {
    let as_candidate = |c: &RouteCandidate| Candidate { id: c.key.clone(), category: category(&c.family).to_owned(), strength: strength(c.tier) };
    // The step's category: its last worker's, else its first candidate's (the dispatcher's choice).
    let home = query.current.as_ref().or(query.candidates.first()).map_or("cloud", |c| category(&c.family));
    // Every failed attempt is fresh evidence that the step is hard for the worker it had.
    let observation = Observation {
        step: query.step_id.clone(),
        stage: Stage::Execute,
        category: home.to_owned(),
        current: query.current.as_ref().map(|c| strength(c.tier)),
        score: (!query.done && query.failed_attempts > 0).then_some(1.0),
        evidence: (!query.done && query.failed_attempts > 0).then(|| format!("{}:attempt-{}", query.step_id, query.failed_attempts)),
        done: query.done,
        available: query.candidates.iter().map(as_candidate).collect(),
    };
    match router.next(&observation) {
        RouteStep::RunWorker { candidates, .. } => Ok(candidates.into_iter().map(|c| c.id).collect()),
        RouteStep::AskPerson(why) => Err(why),
        RouteStep::Done => Ok(Vec::new()),
    }
}

#[cfg(test)]
mod tests {
    use super::category;

    #[test]
    fn engine_families_are_local_and_clis_are_cloud() {
        assert_eq!(category("ollama"), "local");
        assert_eq!(category("ollama_local"), "local");
        assert_eq!(category("claude_code"), "cloud");
        assert_eq!(category("antigravity"), "cloud");
    }
}
