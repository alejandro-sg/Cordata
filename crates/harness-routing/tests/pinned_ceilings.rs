//! M9a gate: a stage's pinned ceiling holds whatever escalation asks; fallbacks are closed unless listed; fail-open is
//! refused; with nothing that fits, the person is asked.

use std::collections::BTreeMap;

use harness_routing::{Candidate, ConfigError, Observation, RouteStep, Router, RouterConfig, Stage};

fn c(id: &str, category: &str, strength: u8) -> Candidate {
    Candidate { id: id.into(), category: category.into(), strength }
}

fn workers() -> Vec<Candidate> {
    vec![c("ollama-8b", "local", 1), c("ollama-70b", "local", 2), c("claude", "cloud", 3), c("claude-opus", "cloud", 4)]
}

fn obs(stage: Stage, category: &str, current: Option<u8>, score: Option<f64>, evidence: Option<&str>) -> Observation {
    Observation { step: "s1".into(), stage, category: category.into(), current, score, evidence: evidence.map(Into::into), done: false, available: workers() }
}

fn names(step: &RouteStep) -> Vec<String> {
    match step {
        RouteStep::RunWorker { candidates, .. } => candidates.iter().map(|c| c.id.clone()).collect(),
        other => panic!("expected workers, got {other:?}"),
    }
}

#[test]
fn pinned_ceilings() {
    let config = RouterConfig { ceilings: BTreeMap::from([(Stage::Execute, 3), (Stage::Audit, 2)]), ..RouterConfig::default() };
    let mut router = Router::new(config).unwrap();

    // Execute in the cloud, at strength 3 (the ceiling): two fresh failures confirm an escalation, but nothing above
    // the ceiling may run, so the person is asked instead of reaching claude-opus.
    assert_eq!(names(&router.next(&obs(Stage::Execute, "cloud", None, None, None))), ["claude"]);
    assert_eq!(names(&router.next(&obs(Stage::Execute, "cloud", Some(3), Some(0.9), Some("t1")))), ["claude"]);
    let capped = router.next(&obs(Stage::Execute, "cloud", Some(3), Some(0.9), Some("t2")));
    assert!(matches!(&capped, RouteStep::AskPerson(why) if why.contains("ceiling 3")), "{capped:?}");

    // The audit stage is pinned at 2: even the first choice stays at or under it.
    let mut audit = Router::new(RouterConfig { ceilings: BTreeMap::from([(Stage::Audit, 2)]), ..RouterConfig::default() }).unwrap();
    assert_eq!(names(&audit.next(&obs(Stage::Audit, "local", None, None, None))), ["ollama-8b", "ollama-70b"]);
}

#[test]
fn escalation_moves_up_within_the_category_once() {
    let mut router = Router::new(RouterConfig::default()).unwrap();
    assert_eq!(names(&router.next(&obs(Stage::Execute, "local", Some(1), Some(0.8), Some("a")))), ["ollama-8b", "ollama-70b"]);
    let up = router.next(&obs(Stage::Execute, "local", Some(1), Some(0.8), Some("b")));
    assert!(matches!(&up, RouteStep::RunWorker { escalated: true, .. }));
    assert_eq!(names(&up), ["ollama-70b"], "stronger, and still local: never the cloud");
    // Escalated once; at the top of its category with no listed fallback, failing again asks nobody new.
    let again = router.next(&obs(Stage::Execute, "local", Some(2), Some(0.9), Some("c")));
    assert_eq!(names(&again), ["ollama-70b"]);
    assert_eq!(router.next(&Observation { done: true, ..obs(Stage::Execute, "local", Some(2), None, None) }), RouteStep::Done);
}

#[test]
fn cross_category_fallback_is_off_unless_listed() {
    let local_only = Observation { available: vec![c("claude", "cloud", 3)], ..obs(Stage::Execute, "local", None, None, None) };
    let mut closed = Router::new(RouterConfig::default()).unwrap();
    assert!(matches!(closed.next(&local_only), RouteStep::AskPerson(_)), "no silent move from local to a cloud CLI");
    let mut listed = Router::new(RouterConfig { fallbacks: vec![("local".into(), "cloud".into())], ..RouterConfig::default() }).unwrap();
    assert_eq!(names(&listed.next(&local_only)), ["claude"]);
}

#[test]
fn fail_open_is_refused() {
    assert_eq!(Router::new(RouterConfig { fail_open: true, ..RouterConfig::default() }).unwrap_err(), ConfigError::FailOpen);
}
