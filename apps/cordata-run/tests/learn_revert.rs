//! M10 wiring: `cordata learn` over the adoption log. A change goes in only through the replay gate, lands in its
//! repo's folder under the learned-state folder, is listed, and `learn revert <id>` restores the parent byte for byte.

use cordata_run::learn::{adopt, dest, list, revert};
use harness_learn::gate::{Grader, Replay, replay};
use harness_learn::log::{AdoptionPolicy, Approval};
use harness_learn::spec::SurfaceSpec;
use harness_learn::{Proposal, Surface, Tree};

/// Scores by the number of facts: the child (two) beats the base (one).
struct CountFacts;

impl Grader for CountFacts {
    fn grade(&self, tree: &Tree) -> Option<f64> {
        Some(tree.0.values().map(|b| b.iter().filter(|c| **c == b'\n').count() as f64).sum())
    }
}

#[test]
fn an_adoption_is_listed_and_reverts_byte_for_byte() {
    let dir = tempfile::tempdir().unwrap();
    let learned = dir.path().join("learned");
    let repo = "https://github.com/acme/app.git";
    let folder = dest(&learned, repo);
    assert!(folder.starts_with(learned.join("repos")) && !folder.to_string_lossy().contains("//"), "{}", folder.display());
    std::fs::create_dir_all(folder.join("microskills")).unwrap();
    std::fs::write(folder.join("microskills/build.md"), "run make verify\n").unwrap();

    assert!(list(&learned).unwrap().is_empty(), "nothing adopted yet");
    let proposal = Proposal {
        repo: repo.into(),
        surface: Surface::MicroSkill,
        parent: Tree::from_files([("microskills/build.md", "run make verify\n")]),
        child: Tree::from_files([("microskills/build.md", "run make verify\nrun make app-check-offline too\n")]),
        evidence: "two runs failed clippy after verify passed".into(),
    };
    let validated = SurfaceSpec::micro_skills("github.com/Acme/App/").validate(proposal).expect("valid");
    let Replay::Improves(passed) = replay(validated, &CountFacts) else { panic!("the child scores higher") };

    let refused = adopt(&learned, {
        let p = Proposal {
            repo: repo.into(),
            surface: Surface::MicroSkill,
            parent: Tree::from_files([("microskills/build.md", "run make verify\n")]),
            child: Tree::from_files([("microskills/build.md", "run make verify\nmore\n")]),
            evidence: "e".into(),
        };
        let Replay::Improves(p) = replay(SurfaceSpec::micro_skills("github.com/Acme/App/").validate(p).unwrap(), &CountFacts) else { panic!() };
        p
    }, Approval::Automatic, &AdoptionPolicy::default(), 1);
    assert!(refused.unwrap_err().contains("approval"), "automatic adoption is off by default");

    let adoption = adopt(&learned, passed, Approval::Person("me".into()), &AdoptionPolicy::default(), 2).expect("adopts");
    assert_eq!(std::fs::read_to_string(folder.join("microskills/build.md")).unwrap(), "run make verify\nrun make app-check-offline too\n");
    let lines = list(&learned).unwrap();
    assert_eq!(lines.len(), 1);
    assert!(lines[0].starts_with(&adoption.id) && lines[0].contains("approved by me") && !lines[0].contains("reverted"), "{}", lines[0]);

    revert(&learned, &adoption.id, 3).expect("reverts");
    assert_eq!(std::fs::read(folder.join("microskills/build.md")).unwrap(), b"run make verify\n", "the parent, byte for byte");
    assert!(list(&learned).unwrap()[0].ends_with("reverted"));
    assert!(revert(&learned, &adoption.id, 4).unwrap_err().contains("already reverted"));
    assert!(revert(&learned, "nope", 4).unwrap_err().contains("no adoption"));
    for bad in ["", ".", ".."] {
        assert_eq!(dest(&learned, bad).parent(), Some(learned.join("repos").as_path()), "dest({bad:?}) stays under repos/");
    }
}
