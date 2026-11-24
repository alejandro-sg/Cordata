//! M9a gate: a stage's pinned ceiling holds whatever escalation asks; a stage with no ceiling routes nothing; fallbacks
//! are closed unless listed; fail-open is refused; with nothing that fits, the person is asked.

use std::collections::BTreeMap;

use harness_routing::{Candidate, ConfigError, EscalationConfig, Observation, RouteStep, Router, RouterConfig, Stage};

fn c(id: &str, category: &str, strength: u8) -> Candidate {
    Candidate { id: id.into(), category: category.into(), strength }
}

fn workers() -> Vec<Candidate> {
    vec![c("ollama-8b", "local", 1), c("ollama-70b", "local", 2), c("claude", "cloud", 3), c("claude-opus", "cloud", 4)]
}

fn all_stages(ceiling: u8) -> BTreeMap<Stage, u8> {
    [Stage::Plan, Stage::Execute, Stage::Harden, Stage::Audit].into_iter().map(|s| (s, ceiling)).collect()
}

fn config(ceilings: BTreeMap<Stage, u8>) -> RouterConfig {
    RouterConfig { ceilings, ..RouterConfig::default() }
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
    let mut ceilings = all_stages(4);
    ceilings.insert(Stage::Execute, 3);
    ceilings.insert(Stage::Audit, 3);
    let mut router = Router::new(config(ceilings)).unwrap();

    // Execute in the cloud at strength 3 (the ceiling): two fresh failures confirm an escalation, but nothing above the
    // ceiling may run, so the person is asked instead of reaching claude-opus.
    assert_eq!(names(&router.next(&obs(Stage::Execute, "cloud", None, None, None))), ["claude"]);
    assert_eq!(names(&router.next(&obs(Stage::Execute, "cloud", Some(3), Some(0.9), Some("t1")))), ["claude"]);
    let capped = router.next(&obs(Stage::Execute, "cloud", Some(3), Some(0.9), Some("t2")));
    assert!(matches!(&capped, RouteStep::AskPerson(why) if why.contains("ceiling 3")), "{capped:?}");

    // Audit is pinned at 3 too, and claude-opus (4) is right there in its category: still never offered.
    let audit = router.next(&obs(Stage::Audit, "cloud", Some(3), None, None));
    assert_eq!(names(&audit), ["claude"]);

    // A stage with no ceiling routes nothing.
    let mut none = Router::new(RouterConfig::default()).unwrap();
    assert!(matches!(none.next(&obs(Stage::Plan, "local", None, None, None)), RouteStep::AskPerson(why) if why.contains("no ceiling")));
}

#[test]
fn escalation_moves_up_one_strength_within_the_category_once() {
    let mut router = Router::new(config(all_stages(4))).unwrap();
    assert_eq!(names(&router.next(&obs(Stage::Execute, "local", Some(1), Some(0.8), Some("a")))), ["ollama-8b"], "rotation never offers a stronger one");
    let up = router.next(&obs(Stage::Execute, "local", Some(1), Some(0.8), Some("b")));
    assert!(matches!(&up, RouteStep::RunWorker { escalated: true, .. }));
    assert_eq!(names(&up), ["ollama-70b"], "stronger, and still local: never the cloud");
    // Escalated once: failing on, the cap is spent and the person decides.
    assert_eq!(names(&router.next(&obs(Stage::Execute, "local", Some(2), Some(0.9), Some("c")))), ["ollama-70b"]);
    assert!(matches!(router.next(&obs(Stage::Execute, "local", Some(2), Some(0.9), Some("d"))), RouteStep::AskPerson(_)));
    // A new stage starts afresh; `forget` clears a step for reuse.
    assert_eq!(names(&router.next(&obs(Stage::Harden, "local", Some(2), Some(0.9), Some("e")))), ["ollama-70b"]);
    router.forget("s1");
    assert_eq!(router.next(&Observation { done: true, ..obs(Stage::Execute, "local", Some(2), None, None) }), RouteStep::Done);
}

#[test]
fn escalation_needs_a_current_worker_and_listed_fallbacks_do_not_escalate() {
    let listed = RouterConfig { fallbacks: vec![("local".into(), "cloud".into())], ..config(all_stages(4)) };
    let mut router = Router::new(listed).unwrap();
    // No current worker: scores are ignored, the weakest worker runs.
    assert_eq!(names(&router.next(&obs(Stage::Execute, "local", None, Some(0.9), Some("a")))), ["ollama-8b"]);
    assert_eq!(names(&router.next(&obs(Stage::Execute, "local", None, Some(0.9), Some("b")))), ["ollama-8b"]);
    // At the top of local, an escalation does not take the listed fallback to the cloud: the person decides.
    router.next(&obs(Stage::Harden, "local", Some(2), Some(0.9), Some("c")));
    assert!(matches!(router.next(&obs(Stage::Harden, "local", Some(2), Some(0.9), Some("d"))), RouteStep::AskPerson(_)));
}

#[test]
fn cross_category_fallback_is_off_unless_listed() {
    let cloud_only = Observation { available: vec![c("claude", "cloud", 3)], ..obs(Stage::Execute, "local", None, None, None) };
    let mut closed = Router::new(config(all_stages(4))).unwrap();
    assert!(matches!(closed.next(&cloud_only), RouteStep::AskPerson(_)), "no silent move from local to a cloud CLI");
    let mut listed = Router::new(RouterConfig { fallbacks: vec![("local".into(), "cloud".into())], ..config(all_stages(4)) }).unwrap();
    assert_eq!(names(&listed.next(&cloud_only)), ["claude"]);
}

#[test]
fn fail_open_and_noisy_escalation_are_refused() {
    assert_eq!(Router::new(RouterConfig { fail_open: true, ..RouterConfig::default() }).unwrap_err(), ConfigError::FailOpen);
    let noisy = RouterConfig { escalation: EscalationConfig { streak: 0, ..EscalationConfig::default() }, ..RouterConfig::default() };
    assert!(matches!(Router::new(noisy), Err(ConfigError::Escalation(_))));
}
