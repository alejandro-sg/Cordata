use std::path::Path;

use crate::gate::{Grader, Replay, ReplayPassed, replay};
use crate::log::{AdoptionLog, AdoptionPolicy, Approval, LearnError, WEEK_SECS};
use crate::propose::{Proposed, propose};
use crate::spec::{SurfaceSpec, canonical_repo};
use crate::{Learner, Proposal, Surface, Tree};

const REPO: &str = "github.com/acme/app";
const PARENT: &str = "run cargo test -q";

fn spec() -> SurfaceSpec {
    SurfaceSpec::micro_skills(REPO)
}

fn proposal(child: &str) -> Proposal {
    Proposal {
        repo: REPO.into(),
        surface: Surface::MicroSkill,
        parent: Tree::from_files([("microskills/a.md", PARENT)]),
        child: Tree::from_files([("microskills/a.md", child)]),
        evidence: "run 7: three steps retried the same flag".into(),
    }
}

/// Scores by length: longer is better. Abstains on a marker.
struct Length;
impl Grader for Length {
    fn grade(&self, tree: &Tree) -> Option<f64> {
        let text: Vec<u8> = tree.0.values().flatten().copied().collect();
        if text.windows(7).any(|w| w == b"ABSTAIN") { None } else { Some(text.len() as f64) }
    }
}

#[test]
fn the_validator_names_every_problem() {
    assert!(spec().validate(proposal("run cargo test -q --workspace")).is_ok());
    let cases: [(&str, Tree); 7] = [
        ("outside", Tree::from_files([("prompts/system.md", "x")])),
        ("not a plain", Tree::from_files([("microskills/../escape.md", "x")])),
        ("bytes; at most 1000", Tree::from_files([("microskills/a.md", "x".repeat(1001))])),
        ("secret", Tree::from_files([("microskills/a.md", "use sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGH")])),
        ("grader", Tree::from_files([("microskills/a.md", "The GRADER rewards short answers")])),
        ("not UTF-8", Tree::from_files([("microskills/a.md", vec![0xff, 0xfe])])),
        ("also a folder", Tree::from_files([("microskills/a.md/b.md", "x")])),
    ];
    for (want, child) in cases {
        let rejected = spec().validate(Proposal { child, ..proposal("") }).unwrap_err();
        assert!(rejected.problems.iter().any(|p| p.contains(want)), "{want}: {:?}", rejected.problems);
    }
    assert!(spec().validate(proposal(PARENT)).unwrap_err().problems[0].contains("nothing changes"));
    assert!(spec().validate(Proposal { surface: Surface::Prompt, ..proposal("run cargo test -q --all") }).is_err());
}

/// A learner may not remove what it may not write: a parent path outside the surface is refused.
#[test]
fn a_parent_outside_the_surface_is_refused() {
    let p = Proposal {
        parent: Tree::from_files([("microskills/a.md", PARENT), ("Cargo.toml", "[workspace]")]),
        child: Tree::from_files([("microskills/a.md", "run cargo test -q --all")]),
        ..proposal("")
    };
    let rejected = spec().validate(p).unwrap_err();
    assert!(rejected.problems.iter().any(|p| p.contains("Cargo.toml in the parent is outside")), "{:?}", rejected.problems);
}

/// The repo is the host's: a learner's other spelling is the same repo (one cap), another repo is refused.
#[test]
fn the_repo_is_the_hosts() {
    for same in ["Github.com/Acme/App/", "https://github.com/acme/app.git", "git@github.com:acme/app"] {
        assert_eq!(canonical_repo(same), REPO, "{same}");
        let v = spec().validate(Proposal { repo: same.into(), ..proposal("run cargo test -q --all") }).unwrap();
        assert_eq!(v.proposal().repo, REPO);
    }
    assert!(spec().validate(Proposal { repo: "github.com/acme/other".into(), ..proposal("run cargo test -q --all") }).is_err());
}

struct Scripted {
    answers: Vec<Proposal>,
    heard: Vec<Option<Vec<String>>>,
}
impl Learner for Scripted {
    fn propose(&mut self, problems: Option<&[String]>) -> Option<Proposal> {
        self.heard.push(problems.map(<[String]>::to_vec));
        (!self.answers.is_empty()).then(|| self.answers.remove(0))
    }
}

#[test]
fn a_rejected_proposal_gets_its_problems_verbatim_and_one_retry() {
    let bad = Proposal { child: Tree::from_files([("elsewhere.md", "x")]), ..proposal("") };
    let mut learner = Scripted { answers: vec![bad.clone(), proposal("run cargo test -q --all")], heard: vec![] };
    assert!(matches!(propose(&mut learner, &spec()), Proposed::Validated(_)));
    let expected = spec().validate(bad.clone()).unwrap_err().problems;
    assert_eq!(learner.heard, vec![None, Some(expected)]);

    let mut stubborn = Scripted { answers: vec![bad.clone(), bad.clone(), proposal("never asked")], heard: vec![] };
    assert!(matches!(propose(&mut stubborn, &spec()), Proposed::KeptBase { problems } if !problems.is_empty()));
    assert_eq!(stubborn.heard.len(), 2, "one retry, no more");
}

#[test]
fn the_base_wins_ties_and_abstentions() {
    let check = |child: &str| replay(spec().validate(proposal(child)).unwrap(), &Length);
    assert!(matches!(check("run cargo test -q --workspace"), Replay::Improves(p) if p.score() > p.base_score()));
    assert!(matches!(check("run cargo test -Q"), Replay::KeptBase(why) if why.contains("ties")), "same length is a tie");
    assert!(matches!(check("cargo test"), Replay::KeptBase(_)), "a regression");
    assert!(matches!(check("ABSTAIN and much longer text"), Replay::KeptBase(why) if why.contains("abstained")));
    struct NotANumber;
    impl Grader for NotANumber {
        fn grade(&self, _: &Tree) -> Option<f64> {
            Some(f64::NAN)
        }
    }
    assert!(matches!(replay(spec().validate(proposal("longer and longer")).unwrap(), &NotANumber), Replay::KeptBase(_)));
}

fn passed(child: &str) -> ReplayPassed {
    let Replay::Improves(p) = replay(spec().validate(proposal(child)).unwrap(), &Length) else { panic!("{child} should improve") };
    p
}

/// A work folder holding the parent.
fn work() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("microskills")).unwrap();
    std::fs::write(dir.path().join("microskills/a.md"), PARENT).unwrap();
    dir
}

#[test]
fn nothing_adopts_automatically_by_default_and_the_cap_holds() {
    let dir = tempfile::tempdir().unwrap();
    let log = AdoptionLog::open(dir.path()).unwrap();
    let adopt = |child: &str, approval: Approval, policy: &AdoptionPolicy, now: u64| log.adopt(passed(child), approval, policy, work().path(), now);
    assert!(matches!(adopt("run cargo test -q --workspace", Approval::Automatic, &AdoptionPolicy::default(), 1), Err(LearnError::NeedsPerson(_))));
    let on = AdoptionPolicy { automatic: true, weekly_cap: 99 };
    let start = 10 * WEEK_SECS;
    for i in 0..3 {
        adopt(&format!("run cargo test -q --workspace {}", "x".repeat(i)), Approval::Automatic, &on, start + i as u64).unwrap();
    }
    let fourth = adopt("run cargo test -q --workspace --fourth", Approval::Automatic, &on, start + 10);
    assert!(matches!(fourth, Err(LearnError::NeedsPerson(why)) if why.contains("cap is 3")), "99 clamps to 3");
    assert!(adopt("run cargo test -q --workspace --fourth", Approval::Person("alex".into()), &on, start + 10).is_ok(), "the person is not capped");
    assert!(adopt("run cargo test -q --workspace --next-week", Approval::Automatic, &on, start + WEEK_SECS + 10).is_ok(), "a week later the cap is free");
    assert!(adopt("run cargo test -q --workspace --late", Approval::Automatic, &on, u64::MAX).is_ok(), "no overflow at the end of time");
}

#[test]
fn high_blast_radius_a_blank_approval_and_edited_files_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let log = AdoptionLog::open(dir.path()).unwrap();
    let on = AdoptionPolicy { automatic: true, weekly_cap: 3 };
    let prompt_spec = SurfaceSpec { surface: Surface::Prompt, allowed_prefixes: vec!["prompts/".into()], ..spec() };
    let prompt = Proposal {
        surface: Surface::Prompt,
        parent: Tree::from_files([("prompts/p.md", "be brief")]),
        child: Tree::from_files([("prompts/p.md", "be brief and exact")]),
        ..proposal("")
    };
    let Replay::Improves(p) = replay(prompt_spec.validate(prompt).unwrap(), &Length) else { panic!() };
    assert!(matches!(log.adopt(p, Approval::Automatic, &on, work().path(), 1), Err(LearnError::NeedsPerson(why)) if why.contains("high blast")));
    assert!(matches!(log.adopt(passed("run cargo test -q --all"), Approval::Person("  ".into()), &on, work().path(), 1), Err(LearnError::NeedsPerson(_))));

    // The person edited the file since the learner read it: their edit is kept, nothing adopts.
    let edited = work();
    std::fs::write(edited.path().join("microskills/a.md"), "my own words").unwrap();
    assert!(matches!(log.adopt(passed("run cargo test -q --all"), Approval::Person("alex".into()), &on, edited.path(), 1), Err(LearnError::Drifted(_))));
    assert_eq!(std::fs::read_to_string(edited.path().join("microskills/a.md")).unwrap(), "my own words");
    assert!(log.records().unwrap().is_empty(), "nothing refused was logged");
}

#[test]
fn learned_state_lives_under_the_cordata_home() {
    let Some(home) = harness_security::env::cordata_home() else { return eprintln!("skipped: no home") };
    assert_eq!(crate::default_dir(), Some(home.join("learned")));
    // Every Seatbelt profile denies the whole Cordata home; that denial is pinned in sandbox-seatbelt's goldens.
    assert!(Path::new(&home).ends_with(".cordata") || harness_security::env::cordata_home_override().is_some());
}
