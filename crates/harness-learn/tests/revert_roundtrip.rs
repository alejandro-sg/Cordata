//! M10 gate: adopting a learned change and reverting it gives back the parent tree byte for byte, whatever the child
//! did (changed, removed, added a file in a new folder), leaves folders that were already there, can be retried after a
//! failure half way, and is refused rather than inexact (an edit, a tampered tree, a link out of the work folder).

use std::collections::BTreeMap;
use std::path::Path;

use harness_learn::gate::{Grader, Replay, replay};
use harness_learn::log::{AdoptionLog, AdoptionPolicy, Approval, LearnError, Record};
use harness_learn::spec::SurfaceSpec;
use harness_learn::{Proposal, Surface, Tree};

/// Every file under `dir`, and every folder (as `None`), so a folder left behind or lost shows.
fn snapshot(dir: &Path) -> BTreeMap<String, Option<Vec<u8>>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in std::fs::read_dir(&d).unwrap() {
            let path = entry.unwrap().path();
            let key = path.strip_prefix(dir).unwrap().to_string_lossy().into_owned();
            if path.is_dir() {
                out.insert(key, None);
                stack.push(path);
            } else {
                out.insert(key, Some(std::fs::read(&path).unwrap()));
            }
        }
    }
    out
}

struct MoreIsBetter;
impl Grader for MoreIsBetter {
    fn grade(&self, tree: &Tree) -> Option<f64> {
        Some(tree.0.len() as f64)
    }
}

fn parent() -> Tree {
    Tree::from_files([
        ("microskills/build.md", &b"cargo build -q\n"[..]),
        ("microskills/stale.md", b"use make test\n"),
        ("microskills/binary-ish.md", b"tabs\tand\r\nCRLF, no final newline"),
    ])
}

fn child() -> Tree {
    Tree::from_files([
        ("microskills/build.md", &b"cargo build -q --workspace\n"[..]),
        ("microskills/binary-ish.md", b"tabs\tand\r\nCRLF, no final newline"),
        ("microskills/new/test.md", b"cargo test -q\n"),
        ("microskills/new/deeper/lint.md", b"cargo clippy -q\n"),
        ("microskills/kept/note.md", b"goes in a folder that was already there\n"),
    ])
}

/// A work folder with the parent written by hand, something the learner never touches, and an empty folder that was
/// there before.
fn work() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("microskills/kept")).unwrap();
    std::fs::write(dir.path().join("README.md"), "mine\n").unwrap();
    for (path, bytes) in &parent().0 {
        std::fs::write(dir.path().join(path), bytes).unwrap();
    }
    dir
}

fn adopt(log: &AdoptionLog, dest: &Path) -> String {
    let proposal = Proposal { repo: "acme/app".into(), surface: Surface::MicroSkill, parent: parent(), child: child(), evidence: "runs 3-5".into() };
    let validated = SurfaceSpec::micro_skills("acme/app").validate(proposal).unwrap();
    let Replay::Improves(passed) = replay(validated, &MoreIsBetter) else { panic!("the child has more files") };
    log.adopt(passed, Approval::Person("alex".into()), &AdoptionPolicy::default(), dest, 100).unwrap().id
}

fn tree_of(dir: &Path, tree: &Tree) -> bool {
    tree.0.iter().all(|(p, b)| std::fs::read(dir.join(p)).ok().as_ref() == Some(b))
}

#[test]
fn revert_restores_the_parent_byte_for_byte() {
    let (state, work) = (tempfile::tempdir().unwrap(), work());
    let before = snapshot(work.path());
    let log = AdoptionLog::open(state.path()).unwrap();
    let id = adopt(&log, work.path());
    assert!(tree_of(work.path(), &child()) && !work.path().join("microskills/stale.md").exists(), "adoption applied the child");

    log.revert(&id, work.path(), 200).unwrap();
    assert_eq!(snapshot(work.path()), before, "files, bytes and folders all come back, and kept/ stays");
    assert!(matches!(log.records().unwrap().last(), Some(Record::Reverted { id: r, at: 200 }) if *r == id));
    assert!(matches!(log.revert(&id, work.path(), 300), Err(LearnError::AlreadyReverted(_))));
    assert!(matches!(log.revert("0099-deadbeef", work.path(), 300), Err(LearnError::UnknownId(_))));
}

/// A revert that stopped half way (here: one file already back) runs again to the end.
#[test]
fn a_half_done_revert_can_be_run_again() {
    let (state, work) = (tempfile::tempdir().unwrap(), work());
    let before = snapshot(work.path());
    let log = AdoptionLog::open(state.path()).unwrap();
    let id = adopt(&log, work.path());
    std::fs::write(work.path().join("microskills/build.md"), "cargo build -q\n").unwrap();
    std::fs::remove_file(work.path().join("microskills/new/test.md")).unwrap();
    log.revert(&id, work.path(), 200).unwrap();
    assert_eq!(snapshot(work.path()), before);
}

#[test]
fn a_revert_that_would_not_be_exact_is_refused() {
    let (state, work) = (tempfile::tempdir().unwrap(), work());
    let log = AdoptionLog::open(state.path()).unwrap();
    let id = adopt(&log, work.path());

    // Edited since the adoption: refused, and nothing is touched.
    std::fs::write(work.path().join("microskills/build.md"), "edited by hand\n").unwrap();
    let edited = snapshot(work.path());
    assert!(matches!(log.revert(&id, work.path(), 200), Err(LearnError::Drifted(_))));
    assert_eq!(snapshot(work.path()), edited);
    std::fs::write(work.path().join("microskills/build.md"), "cargo build -q --workspace\n").unwrap();

    // A stored tree that no longer matches its fingerprint: refused.
    let parent_file = state.path().join("trees").join(format!("{}.json", parent().fingerprint()));
    let good = std::fs::read(&parent_file).unwrap();
    std::fs::write(&parent_file, serde_json::to_vec(&Tree::from_files([("microskills/build.md", "tampered")])).unwrap()).unwrap();
    assert!(matches!(log.revert(&id, work.path(), 200), Err(LearnError::Corrupt(_))));
    std::fs::write(&parent_file, good).unwrap();

    // A folder on the way replaced by a link out of the work folder: refused, nothing written through it.
    let outside = tempfile::tempdir().unwrap();
    std::fs::remove_dir_all(work.path().join("microskills/new")).unwrap();
    std::os::unix::fs::symlink(outside.path(), work.path().join("microskills/new")).unwrap();
    assert!(log.revert(&id, work.path(), 200).is_err());
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0, "nothing was written or removed through the link");
}

/// Adoption itself never writes through a link either.
#[test]
fn adoption_does_not_follow_a_link() {
    let (state, work) = (tempfile::tempdir().unwrap(), work());
    let outside = tempfile::tempdir().unwrap();
    std::os::unix::fs::symlink(outside.path(), work.path().join("microskills/new")).unwrap();
    let log = AdoptionLog::open(state.path()).unwrap();
    let proposal = Proposal { repo: "acme/app".into(), surface: Surface::MicroSkill, parent: parent(), child: child(), evidence: String::new() };
    let Replay::Improves(passed) = replay(SurfaceSpec::micro_skills("acme/app").validate(proposal).unwrap(), &MoreIsBetter) else { panic!() };
    assert!(log.adopt(passed, Approval::Person("alex".into()), &AdoptionPolicy::default(), work.path(), 1).is_err());
    assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
    assert!(log.records().unwrap().is_empty());
}
