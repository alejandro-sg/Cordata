//! M6d gate: if the primary project tree diverged from the sandbox's base on any touched file,
//! `harvest` refuses all-or-nothing without any partial writes or deletions.

use std::path::{Path, PathBuf};

use isolation_cow::{CowIsolation, Isolation, create, diverged, harvest, remember};

fn write(root: &Path, rel: &str, text: &str) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn read(root: &Path, rel: &str) -> Option<String> {
    std::fs::read_to_string(root.join(rel)).ok()
}

fn project() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap().join("proj");
    std::fs::create_dir_all(&root).unwrap();
    (dir, root)
}

fn scope(entries: &[&str]) -> Vec<String> {
    entries.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn diverged_project_refuses_harvest_all_or_nothing_without_partial_writes() {
    let (dir, root) = project();
    for f in ["src/a.py", "src/c.py", "src/d.py", "src/keep_deleted.py"] {
        write(&root, f, "original\n");
    }
    let sb = create(&root, Some(dir.path()), "div", &scope(&["src/"]), 1000).unwrap();

    // Sandbox writes clean changes (a.py, fresh.py) plus changes to files that will diverge in primary.
    write(&sb.root, "src/a.py", "step clean edit\n");
    write(&sb.root, "src/fresh.py", "step brand new file\n");
    write(&sb.root, "src/c.py", "step's c\n");
    write(&sb.root, "src/new.py", "step's new\n");
    std::fs::remove_file(sb.root.join("src/d.py")).unwrap();
    std::fs::remove_file(sb.root.join("src/keep_deleted.py")).unwrap();

    // Primary tree diverges on c.py (edited), new.py (created), and d.py (deleted).
    write(&root, "src/c.py", "the person's edit\n");
    write(&root, "src/new.py", "somebody else created it\n");
    std::fs::remove_file(root.join("src/d.py")).unwrap();

    let changed = scope(&["src/a.py", "src/fresh.py", "src/c.py", "src/new.py", "src/d.py", "src/keep_deleted.py"]);
    assert_eq!(diverged(&sb, &changed), ["src/c.py", "src/d.py", "src/new.py"]);

    let h = harvest(&sb, &changed, &scope(&["src/"]));
    assert_eq!(h.conflicts, ["src/c.py", "src/d.py", "src/new.py"]);
    assert!(h.written.is_empty(), "all or nothing: no file written on conflict: {:?}", h.written);
    assert!(h.deleted.is_empty(), "all or nothing: no file deleted on conflict: {:?}", h.deleted);

    // Verify zero partial writes or deletions in the primary tree.
    assert_eq!(read(&root, "src/a.py").as_deref(), Some("original\n"));
    assert_eq!(read(&root, "src/fresh.py"), None);
    assert_eq!(read(&root, "src/c.py").as_deref(), Some("the person's edit\n"));
    assert_eq!(read(&root, "src/new.py").as_deref(), Some("somebody else created it\n"));
    assert_eq!(read(&root, "src/d.py"), None);
    assert_eq!(read(&root, "src/keep_deleted.py").as_deref(), Some("original\n"));
}

#[test]
fn edit_between_clone_and_remember_still_refuses_all_or_nothing() {
    let (dir, root) = project();
    write(&root, "src/a.py", "original\n");
    write(&root, "src/b.py", "original b\n");

    let mut sb = create(&root, Some(dir.path()), "race", &[], 1000).unwrap();
    write(&root, "src/a.py", "edited after clone\n");
    remember(&mut sb, &scope(&["src/a.py", "src/b.py"]));

    write(&sb.root, "src/a.py", "step a\n");
    write(&sb.root, "src/b.py", "step b\n");

    let h = harvest(&sb, &scope(&["src/a.py", "src/b.py"]), &scope(&["src/"]));
    assert_eq!(h.conflicts, ["src/a.py"]);
    assert!(h.written.is_empty() && h.deleted.is_empty());
    assert_eq!(read(&root, "src/a.py").as_deref(), Some("edited after clone\n"));
    assert_eq!(read(&root, "src/b.py").as_deref(), Some("original b\n"));
}

#[test]
fn cow_isolation_trait_enforces_all_or_nothing_on_divergence() {
    let (dir, root) = project();
    write(&root, "src/clean.txt", "v0\n");
    write(&root, "src/shared.txt", "v0\n");

    let iso = CowIsolation::default().parent(dir.path());
    let handle = iso.create(&root, "trait-div", &scope(&["src/"])).unwrap();

    write(&handle.root, "src/clean.txt", "step clean\n");
    write(&handle.root, "src/shared.txt", "step shared\n");
    write(&root, "src/shared.txt", "concurrent edit\n");

    let h = iso.harvest(&handle, &scope(&["src/clean.txt", "src/shared.txt"]), &scope(&["src/"]));
    assert_eq!(h.conflicts, ["src/shared.txt"]);
    assert!(h.written.is_empty() && h.deleted.is_empty());
    assert_eq!(read(&root, "src/clean.txt").as_deref(), Some("v0\n"));
    assert_eq!(read(&root, "src/shared.txt").as_deref(), Some("concurrent edit\n"));
    iso.discard(&handle);
}

#[test]
fn a_dropped_isolation_leaves_no_sandbox_behind() {
    let (dir, root) = project();
    write(&root, "src/a.txt", "v0\n");
    let iso = CowIsolation::default().parent(dir.path());
    let handle = iso.create(&root, "dropped", &scope(&["src/"])).unwrap();
    assert!(handle.root.exists());
    drop(iso);
    assert!(!handle.root.exists(), "the run was dropped mid-wave: its sandbox goes with it");
    assert_eq!(read(&root, "src/a.txt").as_deref(), Some("v0\n"));
}
