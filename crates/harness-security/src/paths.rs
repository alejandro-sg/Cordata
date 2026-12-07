//! Where a path really lands. File tools and file rules judge the resolved path, never the name the model gave: a
//! symlink in the project (`a -> b`, `b -> ~/.config/fish/conf.d`) can point anywhere, and a dangling one names a file
//! that writing it would create outside the project.

use std::path::{Component, Path, PathBuf};

/// Symlinks followed before giving up (the kernel's own limit is 32).
const MAX_HOPS: usize = 40;

/// `path` with every symlink resolved, `.` and `..` applied, for a path that may not exist yet: existing components
/// are followed (a dangling symlink to its target), the missing tail is appended as written. A relative `path` is
/// taken as is (join it to a folder first). `None` for a symlink loop.
pub fn landing(path: &Path) -> Option<PathBuf> {
    let mut pending: Vec<std::ffi::OsString> = Vec::new();
    let mut out = PathBuf::new();
    push_components(path, &mut out, &mut pending);
    let mut hops = 0;
    // `pending` is a stack: the next component is at the end.
    while let Some(part) = pending.pop() {
        if part == ".." {
            out.pop();
            continue;
        }
        if part == "." || part.is_empty() {
            continue;
        }
        out.push(&part);
        let Ok(meta) = std::fs::symlink_metadata(&out) else {
            // Nothing here: the rest is created as written, so it cannot pass through a link.
            continue;
        };
        if meta.file_type().is_symlink() {
            hops += 1;
            if hops > MAX_HOPS {
                return None;
            }
            let target = std::fs::read_link(&out).ok()?;
            out.pop();
            push_components(&target, &mut out, &mut pending);
        }
    }
    Some(out)
}

/// Queues `path`'s components on `pending` (last first); an absolute `path` restarts `out` at its root.
fn push_components(path: &Path, out: &mut PathBuf, pending: &mut Vec<std::ffi::OsString>) {
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(p) => {
                *out = PathBuf::from(p.as_os_str());
                parts.clear();
            }
            Component::RootDir => {
                *out = PathBuf::from("/");
                parts.clear();
            }
            Component::CurDir => {}
            Component::ParentDir => parts.push("..".into()),
            Component::Normal(name) => parts.push(name.to_os_string()),
        }
    }
    pending.extend(parts.into_iter().rev());
}

/// `path` relative to `root`, both resolved; `None` when `path` lands outside `root` (or in a symlink loop).
pub fn relative_to(path: &Path, root: &Path) -> Option<PathBuf> {
    let root = landing(root)?;
    landing(path)?.strip_prefix(&root).ok().map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_are_followed_even_where_the_file_does_not_exist_yet() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let (project, outside) = (base.join("p"), base.join("o"));
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, project.join("b")).unwrap();
        std::os::unix::fs::symlink("b", project.join("a")).unwrap();
        std::os::unix::fs::symlink(outside.join("new.fish"), project.join("dangling.fish")).unwrap();
        std::os::unix::fs::symlink("../src", project.join("src/up")).unwrap();
        assert_eq!(landing(&project.join("a/evil.fish")).unwrap(), outside.join("evil.fish"), "two hops, new file");
        assert_eq!(landing(&project.join("dangling.fish")).unwrap(), outside.join("new.fish"), "a dangling link to its target");
        assert_eq!(landing(&project.join("src/up/x/../y.rs")).unwrap(), project.join("src/y.rs"));
        assert_eq!(landing(&project.join("new/dir/f.rs")).unwrap(), project.join("new/dir/f.rs"));
        assert_eq!(relative_to(&project.join("a/evil.fish"), &project), None);
        assert_eq!(relative_to(&project.join("src/up/z.rs"), &project), Some(PathBuf::from("src/z.rs")));
        std::os::unix::fs::symlink("loop", project.join("loop")).unwrap();
        assert_eq!(landing(&project.join("loop/x")), None);
    }
}
