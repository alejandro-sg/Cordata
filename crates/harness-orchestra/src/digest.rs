//! A content digest of a project tree: what lets a check that already passed on exactly this tree be skipped (H4).
//!
//! Every file's path, kind, permission bits and bytes go into one SHA-1, in sorted order, so two trees with the same
//! digest hold the same source wherever they live (the project or a sandbox clone). Left out are only what a check may
//! write itself, so it cannot change the digest it was keyed on: version-control data (`.git`) and build output and
//! tool caches (`target`, `__pycache__`, `.pytest_cache` and the like; the audit sandbox lets a check write those
//! alone). Vendored dependency trees (`node_modules`, `.venv`, `venv`) are fingerprinted by each file's size and
//! modification time instead of read: any write there changes the digest, which can only cost an extra check, never
//! skip one. A tree that cannot be read in full, or holds more than [`MAX_FILES`] files, has no digest (`None`): its
//! checks always run.

use std::io::Read;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use sha1::{Digest, Sha1};

/// Directories a check may write, or that are not the project's source.
const SKIP_DIRS: [&str; 10] = [".git", "target", "__pycache__", ".pytest_cache", ".mypy_cache", ".ruff_cache", ".cache", ".next", ".tox", ".hypothesis"];
/// Vendored dependency trees: fingerprinted, not read.
const VENDORED: [&str; 3] = ["node_modules", ".venv", "venv"];
/// Past this many files the tree has no digest (every check runs).
pub const MAX_FILES: usize = 250_000;

/// Cargo's temporary name for a `target` it is creating (`target` and six characters).
fn cargo_temp(name: &str) -> bool {
    name.len() == 12 && name.starts_with("target") && name[6..].chars().all(|c| c.is_ascii_alphanumeric())
}

/// The tree's digest (hex SHA-1), or `None` when it cannot be read in full.
pub fn tree_digest(root: &Path) -> Option<String> {
    let mut hasher = Sha1::new();
    let mut files = 0usize;
    // (relative path, absolute path, inside a vendored tree)
    let mut stack = vec![(String::new(), root.to_path_buf(), false)];
    let mut buf = vec![0u8; 64 * 1024];
    while let Some((rel, dir, vendored)) = stack.pop() {
        let mut entries: Vec<(String, std::fs::DirEntry)> = std::fs::read_dir(&dir).ok()?.map(|e| e.map(|e| (e.file_name().to_string_lossy().into_owned(), e))).collect::<Result<_, _>>().ok()?;
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        // Children are pushed in reverse so they are visited, and hashed, in sorted order.
        let mut subdirs = Vec::new();
        for (name, entry) in entries {
            let path = entry.path();
            let child = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            let meta = std::fs::symlink_metadata(&path).ok()?;
            if meta.is_dir() {
                if SKIP_DIRS.contains(&name.as_str()) || cargo_temp(&name) {
                    continue;
                }
                hasher.update(format!("d {child}\0").as_bytes());
                subdirs.push((child, path, vendored || VENDORED.contains(&name.as_str())));
                continue;
            }
            files += 1;
            if files > MAX_FILES {
                return None;
            }
            if meta.file_type().is_symlink() {
                let target = std::fs::read_link(&path).ok()?;
                hasher.update(format!("l {child}\0{}\0", target.to_string_lossy()).as_bytes());
            } else if vendored {
                hasher.update(format!("v {child}\0{} {} {}\0", meta.len(), meta.mtime(), meta.mtime_nsec()).as_bytes());
            } else if meta.is_file() {
                hasher.update(format!("f {child}\0{:o} {}\0", meta.permissions().mode() & 0o777, meta.len()).as_bytes());
                let mut file = std::fs::File::open(&path).ok()?;
                loop {
                    let n = file.read(&mut buf).ok()?;
                    if n == 0 {
                        break;
                    }
                    hasher.update(&buf[..n]);
                }
            } else {
                // A socket or a fifo: its name is all there is to it.
                hasher.update(format!("o {child}\0").as_bytes());
            }
        }
        stack.extend(subdirs.into_iter().rev());
    }
    Some(hasher.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

/// [`tree_digest`] on the runtime's blocking pool (a walk of a large tree must not stop the run's other steps).
pub async fn tree_digest_off_thread(root: &Path) -> Option<String> {
    let root = root.to_path_buf();
    crate::blocking::run(move || tree_digest(&root)).await
}

#[cfg(test)]
mod tests {
    use super::tree_digest;

    #[test]
    fn the_digest_follows_content_not_location_and_ignores_what_a_check_writes() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        for dir in [a.path(), b.path()] {
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::write(dir.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
            std::fs::write(dir.join("Cargo.toml"), "[package]\n").unwrap();
        }
        let first = tree_digest(a.path()).unwrap();
        assert_eq!(Some(first.clone()), tree_digest(b.path()), "the same content in another place");

        std::fs::create_dir_all(a.path().join("target/debug")).unwrap();
        std::fs::write(a.path().join("target/debug/out"), "build output").unwrap();
        std::fs::create_dir_all(a.path().join("src/__pycache__")).unwrap();
        std::fs::write(a.path().join("src/__pycache__/x.pyc"), "cache").unwrap();
        assert_eq!(Some(first.clone()), tree_digest(a.path()), "build output and caches are not inputs");

        std::fs::write(a.path().join("src/lib.rs"), "pub fn f() { broken }\n").unwrap();
        assert_ne!(Some(first.clone()), tree_digest(a.path()), "an edit changes it");
        std::fs::write(a.path().join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        assert_eq!(Some(first.clone()), tree_digest(a.path()), "and putting it back restores it: content, not time");

        std::fs::write(a.path().join("src/new.rs"), "").unwrap();
        assert_ne!(Some(first.clone()), tree_digest(a.path()), "a new empty file changes it");
        std::fs::remove_file(a.path().join("src/new.rs")).unwrap();
        std::fs::rename(a.path().join("src/lib.rs"), a.path().join("src/moved.rs")).unwrap();
        assert_ne!(Some(first), tree_digest(a.path()), "so does a rename");
    }

    #[test]
    fn a_vendored_tree_counts_by_size_and_time_and_an_unreadable_one_has_no_digest() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("node_modules/pkg")).unwrap();
        std::fs::write(dir.path().join("node_modules/pkg/index.js"), "a").unwrap();
        let first = tree_digest(dir.path()).unwrap();
        std::fs::write(dir.path().join("node_modules/pkg/index.js"), "ab").unwrap();
        assert_ne!(Some(first), tree_digest(dir.path()));

        std::fs::create_dir_all(dir.path().join("locked")).unwrap();
        std::fs::write(dir.path().join("locked/f"), "x").unwrap();
        std::fs::set_permissions(dir.path().join("locked"), std::fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = tree_digest(dir.path());
        std::fs::set_permissions(dir.path().join("locked"), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(unreadable, None, "what cannot be read cannot be vouched for");
    }
}
