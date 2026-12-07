//! Isolated parallel waves: APFS `clonefile(2)` copy-on-write sandboxes, harvest, and all-or-nothing
//! divergence detection (extracted from `cordata-orchestrator/src/synthesizer.rs`, harness RFC M6d).
//!
//! **Why isolate.** Steps of one wave have pairwise-disjoint scopes, but they still share one working tree: a worker's
//! changed-files list sees its siblings' writes, a rollback has to be narrowed to the step's scope, and a build a worker
//! runs reads its siblings' half-written files. `git worktree add HEAD` drops uncommitted edits and fails outside git,
//! so each step runs in a copy of the project as it is right now, dirty files included.
//!
//! **How it is cheap.** On APFS a file is copied with `clonefile(2)` — copy-on-write, no data blocks duplicated until
//! someone writes. Elsewhere it falls back to an ordinary copy. Dependency and build directories are not copied but
//! *symlinked*, then each link is replaced by a whole-folder clone or an own folder ([`unshare`]), so a step never
//! writes the project's; `.git` and `.cordata` are left out.
//!
//! **Harvest.** When a step completes, the files it changed *inside its scope* are copied back into the primary tree.
//! Divergence is all-or-nothing: if the primary tree changed any file the step touched since the sandbox was cloned,
//! those files are reported as conflicts and **nothing** is written.

use std::collections::HashMap;
use std::ffi::CString;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

pub use harness_checkpoints::DEPENDENCY_DIRS;
use harness_orchestra::scope;
pub use harness_orchestra::transport::{Harvest, Isolation, SandboxHandle};
use harness_sandbox::{CowBackend, CowCopy};
use sha1::{Digest, Sha1};

pub mod unshare;

/// Left out of a sandbox entirely (not linked either): a sandbox is not a repository, and the shadow store is the run's.
pub const SKIP: [&str; 2] = [".git", ".cordata"];
pub const MAX_FILES: usize = 60_000;
/// What every step sandbox's folder name starts with, so [`sweep`] touches nothing else in the temp dir.
pub const SANDBOX_PREFIX: &str = "cordata-sandbox-";

fn digest(path: &Path) -> Option<String> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let bytes = std::fs::read(path).ok()?;
    Some(Sha1::digest(&bytes).iter().flat_map(|b| [HEX[(b >> 4) as usize] as char, HEX[(b & 15) as usize] as char]).collect())
}

/// Copies one file, copy-on-write via `clonefile(2)` (macOS) or `ioctl(FICLONE)` (Linux XFS/btrfs) when enabled.
/// Returns `true` when the copy used CoW cloning, `false` when it fell back to byte copying.
pub fn copy_file(src: &Path, dst: &Path, use_cow: bool) -> std::io::Result<bool> {
    #[cfg(target_os = "macos")]
    if use_cow {
        let (s, d) = (CString::new(src.as_os_str().as_bytes())?, CString::new(dst.as_os_str().as_bytes())?);
        // SAFETY: both pointers are valid NUL-terminated strings for the call; CLONE_NOFOLLOW (1) never follows a symlink.
        if unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), 1) } == 0 {
            return Ok(true);
        }
    }
    #[cfg(target_os = "linux")]
    if use_cow {
        use std::os::fd::AsRawFd;
        // Linux `<linux/fs.h>`: `_IOW(0x94, 9, int)` = `0x40049409`.
        const FICLONE: libc::Ioctl = 0x4004_9409u32 as libc::Ioctl;
        if let (Ok(src_file), Ok(dst_file)) = (
            std::fs::File::open(src),
            std::fs::OpenOptions::new().write(true).create_new(true).open(dst),
        ) {
            // SAFETY: FICLONE takes `src_fd` by value; both descriptors are open regular files.
            if unsafe { libc::ioctl(dst_file.as_raw_fd(), FICLONE, src_file.as_raw_fd()) } == 0 {
                if let Ok(meta) = src_file.metadata() {
                    let _ = std::fs::set_permissions(dst, meta.permissions());
                }
                return Ok(true);
            }
            drop(dst_file);
            let _ = std::fs::remove_file(dst);
        }
    }
    let _ = (use_cow, CString::new(""), OsStrExt::as_bytes(src.as_os_str()));
    std::fs::copy(src, dst)?;
    Ok(false)
}

/// APFS `clonefile(2)` [`CowCopy`] backend on macOS (falling back to regular file copies on other filesystems/OSes).
#[derive(Debug, Default, Clone, Copy)]
pub struct ClonefileCopy;

impl CowCopy for ClonefileCopy {
    fn backend(&self) -> CowBackend {
        if cfg!(target_os = "macos") { CowBackend::Clonefile } else { CowBackend::Copy }
    }

    fn clone_tree(&self, src: &Path, dst: &Path) -> std::io::Result<()> {
        copy_tree_with(src, dst, cfg!(target_os = "macos"), MAX_FILES).map(|_| ())
    }
}

/// Linux `ioctl(FICLONE)` [`CowCopy`] backend (XFS with `reflink=1`, btrfs), falling back per-file to plain copies.
#[derive(Debug, Default, Clone, Copy)]
pub struct FicloneCopy;

impl CowCopy for FicloneCopy {
    fn backend(&self) -> CowBackend {
        if cfg!(target_os = "linux") { CowBackend::Ficlone } else { CowBackend::Copy }
    }

    fn clone_tree(&self, src: &Path, dst: &Path) -> std::io::Result<()> {
        copy_tree_with(src, dst, cfg!(target_os = "linux"), MAX_FILES).map(|_| ())
    }
}

/// `git worktree add` [`CowCopy`] backend: shares tracked `HEAD` objects without copying them, then overlays
/// dirty/untracked files and links dependency directories. Falls back to [`copy_tree_with`] outside git repos.
#[derive(Debug, Default, Clone, Copy)]
pub struct GitWorktreeCopy;

impl CowCopy for GitWorktreeCopy {
    fn backend(&self) -> CowBackend {
        CowBackend::GitWorktree
    }

    fn clone_tree(&self, src: &Path, dst: &Path) -> std::io::Result<()> {
        if is_git_repo_with_head(src) {
            clone_via_git_worktree(src, dst)
        } else {
            copy_tree_with(src, dst, cfg!(target_os = "linux") || cfg!(target_os = "macos"), MAX_FILES).map(|_| ())
        }
    }
}

/// Probes whether `ioctl(FICLONE)` succeeds in `dir` (Linux XFS/btrfs only).
pub fn ficlone_supported(dir: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        const FICLONE: libc::Ioctl = 0x4004_9409u32 as libc::Ioctl;
        let nonce = format!(".cordata-ficlone-probe-{}", std::process::id());
        let src = dir.join(format!("{nonce}.src"));
        let dst = dir.join(format!("{nonce}.dst"));
        let ok = (|| -> Option<bool> {
            std::fs::write(&src, b"probe").ok()?;
            let src_file = std::fs::File::open(&src).ok()?;
            let dst_file = std::fs::OpenOptions::new().write(true).create_new(true).open(&dst).ok()?;
            // SAFETY: valid open file descriptors for FICLONE capability probe.
            Some(unsafe { libc::ioctl(dst_file.as_raw_fd(), FICLONE, src_file.as_raw_fd()) } == 0)
        })()
        .unwrap_or(false);
        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&dst);
        ok
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = dir;
        false
    }
}

/// Probes the project filesystem and returns the best [`CowCopy`] backend for this host.
pub fn probe_cow_copy(project: &Path) -> Arc<dyn CowCopy> {
    if cfg!(target_os = "macos") {
        Arc::new(ClonefileCopy)
    } else if cfg!(target_os = "linux") {
        if ficlone_supported(project) {
            Arc::new(FicloneCopy)
        } else if is_git_repo_with_head(project) {
            Arc::new(GitWorktreeCopy)
        } else {
            Arc::new(PlainCopy)
        }
    } else {
        Arc::new(PlainCopy)
    }
}

/// Git runs here outside any sandbox, on the person's project: no program its config names, no hook (audit H6).
const GIT_SAFE: [&str; 4] = ["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null"];

fn is_git_repo_with_head(dir: &Path) -> bool {
    let Ok(top) = std::process::Command::new(harness_security::env::git()).args(GIT_SAFE).args(["-C"]).arg(dir).args(["rev-parse", "--show-toplevel"]).output() else {
        return false;
    };
    if !top.status.success() {
        return false;
    }
    let head = std::process::Command::new(harness_security::env::git()).args(GIT_SAFE).args(["-C"]).arg(dir).args(["rev-parse", "--verify", "HEAD"]).output();
    let Ok(head) = head else { return false };
    if !head.status.success() {
        return false;
    }
    let top_path = PathBuf::from(String::from_utf8_lossy(&top.stdout).trim());
    std::fs::canonicalize(&top_path).ok() == std::fs::canonicalize(dir).ok()
}

fn clone_via_git_worktree(src: &Path, dst: &Path) -> std::io::Result<()> {
    // `create_with_copy` creates `dst` before calling `clone_tree`; remove it if empty so `git worktree add` succeeds.
    if dst.exists() {
        let _ = std::fs::remove_dir(dst);
    }
    let status = std::process::Command::new(harness_security::env::git()).args(GIT_SAFE)
        .arg("-C")
        .arg(src)
        .args(["worktree", "add", "--detach"])
        .arg(dst)
        .arg("HEAD")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .output()?;
    if !status.status.success() {
        return Err(std::io::Error::other(format!(
            "git worktree add failed: {}",
            String::from_utf8_lossy(&status.stderr).trim()
        )));
    }

    // Overlay working-tree changes (dirty tracked files, deleted tracked files, untracked files).
    let diff = std::process::Command::new(harness_security::env::git()).args(GIT_SAFE)
        .arg("-C")
        .arg(src)
        .args(["status", "--porcelain=v1", "-z", "--untracked-files=all"])
        .output()?;
    if !diff.status.success() {
        return Err(std::io::Error::other("git status failed during worktree sync"));
    }
    let mut entries = diff.stdout.split(|b| *b == 0).filter(|e| !e.is_empty());
    while let Some(entry) = entries.next() {
        if entry.len() < 4 {
            continue;
        }
        let code = &entry[..2];
        let rel = String::from_utf8_lossy(&entry[3..]).into_owned();
        if code[0] == b'R' || code[0] == b'C' {
            // Rename/copy emits the source path as the next NUL-separated record.
            if let Some(old_raw) = entries.next()
                && code[0] == b'R'
            {
                let old_rel = String::from_utf8_lossy(old_raw).into_owned();
                let _ = std::fs::remove_file(dst.join(old_rel));
            }
        }
        if SKIP.iter().any(|s| rel == *s || rel.starts_with(&format!("{s}/"))) {
            continue;
        }
        let src_path = src.join(&rel);
        let dst_path = dst.join(&rel);
        if code == b" D" || code == b"D " || code == b"DD" {
            let _ = std::fs::remove_file(&dst_path);
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&src_path) else {
            let _ = std::fs::remove_file(&dst_path);
            continue;
        };
        if let Some(parent) = dst_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if meta.file_type().is_symlink() {
            let _ = std::fs::remove_file(&dst_path);
            if let Ok(target) = std::fs::read_link(&src_path) {
                let _ = std::os::unix::fs::symlink(target, &dst_path);
            }
        } else if meta.is_file() {
            let _ = std::fs::remove_file(&dst_path);
            let _ = copy_file(&src_path, &dst_path, cfg!(target_os = "linux") || cfg!(target_os = "macos"));
        }
    }

    // Symlink top-level dependency directories if absent in the worktree (matches `copy_tree_with`).
    for dep in DEPENDENCY_DIRS {
        let src_dep = src.join(dep);
        let dst_dep = dst.join(dep);
        if src_dep.exists() && !dst_dep.exists() {
            let _ = std::os::unix::fs::symlink(src_dep, dst_dep);
        }
    }
    Ok(())
}

/// Plain byte-copy [`CowCopy`] backend.
#[derive(Debug, Default, Clone, Copy)]
pub struct PlainCopy;

impl CowCopy for PlainCopy {
    fn backend(&self) -> CowBackend {
        CowBackend::Copy
    }

    fn clone_tree(&self, src: &Path, dst: &Path) -> std::io::Result<()> {
        copy_tree_with(src, dst, false, MAX_FILES).map(|_| ())
    }
}

struct CopyStats {
    cloned: usize,
    copied: usize,
    linked: Vec<String>,
}

fn copy_tree_with(source: &Path, root: &Path, use_clonefile: bool, max_files: usize) -> std::io::Result<CopyStats> {
    copy_tree(source, root, use_clonefile, max_files, cfg!(target_os = "macos") && use_clonefile)
}

/// Directories under `source/rel` that [`copy_tree`] may clone whole with one `clonefile(2)`, each with its file count:
/// every entry, all the way down, is a regular file, a symlink to a non-directory (both copied as they are by the walk
/// too) or such a directory that its owner can enter and write (as the walk's `create_dir` would make it), and no name
/// is in [`SKIP`] or [`DEPENDENCY_DIRS`]. Returns `rel`'s own counts (files and links, and regular files alone)
/// when it qualifies. A subtree with more than `budget`
/// files does not qualify, so the walk reaches it and reports the project as too large, as it always did.
fn whole_dirs(source: &Path, rel: &Path, budget: usize, out: &mut HashMap<PathBuf, (usize, usize)>) -> Option<(usize, usize)> {
    use std::os::unix::fs::PermissionsExt;
    let (mut count, mut regular) = (0usize, 0usize);
    let mut whole = true;
    for entry in std::fs::read_dir(source.join(rel)).into_iter().flatten() {
        let Ok(entry) = entry else {
            whole = false;
            continue;
        };
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Ok(kind) = entry.file_type() else {
            whole = false;
            continue;
        };
        if SKIP.contains(&name_str.as_ref()) || DEPENDENCY_DIRS.contains(&name_str.as_ref()) {
            whole = false;
            continue;
        }
        if kind.is_dir() {
            let open = entry.metadata().is_ok_and(|m| m.permissions().mode() & 0o700 == 0o700);
            match whole_dirs(source, &rel.join(&name), budget, out) {
                Some((n, r)) if open => {
                    count += n;
                    regular += r;
                }
                _ => whole = false,
            }
        } else if kind.is_file() {
            count += 1;
            regular += 1;
        } else if kind.is_symlink() && !std::fs::metadata(entry.path()).is_ok_and(|m| m.is_dir()) {
            count += 1;
        } else {
            whole = false;
        }
    }
    if !whole || count > budget {
        return None;
    }
    out.insert(rel.to_path_buf(), (count, regular));
    Some((count, regular))
}

/// Clones directory `src` to `dst` (which must not exist) with one `clonefile(2)`.
fn clone_dir(src: &Path, dst: &Path) -> bool {
    #[cfg(target_os = "macos")]
    {
        let (Ok(s), Ok(d)) = (CString::new(src.as_os_str().as_bytes()), CString::new(dst.as_os_str().as_bytes())) else { return false };
        // SAFETY: both pointers are valid NUL-terminated strings for the call; CLONE_NOFOLLOW (1) never follows a symlink.
        if unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), 1) } == 0 {
            return true;
        }
        if std::fs::symlink_metadata(dst).is_ok() {
            let _ = std::fs::remove_dir_all(dst);
        }
    }
    let _ = (src, dst);
    false
}

/// The walk behind [`copy_tree_with`]. With `whole`, a directory [`whole_dirs`] approves is cloned in one call instead
/// of file by file (7× faster on a 5.6 k-file project); one that fails to clone (another file system) is walked.
fn copy_tree(source: &Path, root: &Path, use_clonefile: bool, max_files: usize, whole: bool) -> std::io::Result<CopyStats> {
    std::fs::create_dir_all(root)?;
    let mut wholes = HashMap::new();
    if whole {
        whole_dirs(source, Path::new(""), max_files, &mut wholes);
        wholes.remove(Path::new(""));
    }
    let mut stats = CopyStats { cloned: 0, copied: 0, linked: Vec::new() };
    let mut count = 0usize;
    let mut stack = vec![PathBuf::new()];
    while let Some(rel_dir) = stack.pop() {
        let (src_dir, dst_dir) = (source.join(&rel_dir), root.join(&rel_dir));
        for entry in std::fs::read_dir(&src_dir).into_iter().flatten().flatten() {
            let name = entry.file_name();
            let Ok(kind) = entry.file_type() else { continue };
            let (src, dst) = (entry.path(), dst_dir.join(&name));
            if kind.is_dir() || kind.is_symlink() && std::fs::metadata(&src).is_ok_and(|m| m.is_dir()) {
                let name_str = name.to_string_lossy();
                if SKIP.contains(&name_str.as_ref()) {
                    continue;
                }
                if kind.is_symlink() || DEPENDENCY_DIRS.contains(&name_str.as_ref()) {
                    let target = if kind.is_symlink() { std::fs::read_link(&src).unwrap_or_else(|_| src.clone()) } else { src.clone() };
                    if std::os::unix::fs::symlink(target, &dst).is_ok() {
                        stats.linked.push(rel_dir.join(&name).to_string_lossy().into_owned());
                    }
                    continue;
                }
                if let Some(&(files, regular)) = wholes.get(&rel_dir.join(&name))
                    && count + files <= max_files
                    && clone_dir(&src, &dst)
                {
                    count += files;
                    stats.cloned += regular;
                    continue;
                }
                if std::fs::create_dir(&dst).is_ok() {
                    stack.push(rel_dir.join(&name));
                }
                continue;
            }
            count += 1;
            if count > max_files {
                return Err(std::io::Error::other(format!("the project has more than {} files", group(max_files))));
            }
            if kind.is_symlink() {
                if let Ok(target) = std::fs::read_link(&src) {
                    let _ = std::os::unix::fs::symlink(target, &dst);
                }
                continue;
            }
            match copy_file(&src, &dst, use_clonefile) {
                Ok(true) => stats.cloned += 1,
                Ok(false) => stats.copied += 1,
                Err(_) => continue,
            }
        }
    }
    Ok(stats)
}

/// One step's private copy of the project.
#[derive(Debug)]
pub struct Sandbox {
    pub root: PathBuf,
    pub source: PathBuf,
    pub cloned: usize,
    pub copied: usize,
    pub linked: Vec<String>,
    /// relative path -> digest of the primary tree's file when the step started (`None`: it did not exist) — what harvest
    /// compares against to tell the step's change from someone else's.
    pub base: HashMap<String, Option<String>>,
}

impl Sandbox {
    pub fn discard(&self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// Removes sandboxes a crashed run left behind (`cordata-sandbox-*` under the temp dir, untouched for `older_than`).
pub fn sweep(older_than: Duration, parent: Option<&Path>) -> usize {
    let base = parent.map_or_else(std::env::temp_dir, Path::to_path_buf);
    let mut removed = 0;
    for entry in std::fs::read_dir(base).into_iter().flatten().flatten() {
        let is_dir = entry.file_type().is_ok_and(|t| t.is_dir());
        if is_dir && entry.file_name().to_string_lossy().starts_with(SANDBOX_PREFIX) {
            let old = entry.metadata().and_then(|m| m.modified()).ok().and_then(|m| SystemTime::now().duration_since(m).ok()).is_some_and(|age| age > older_than);
            if old && std::fs::remove_dir_all(entry.path()).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

fn temp_dir(parent: &Path, prefix: &str) -> std::io::Result<PathBuf> {
    use std::hash::{BuildHasher, Hasher};
    for _ in 0..16 {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write_u128(SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
        let path = parent.join(format!("{prefix}{:08x}", hasher.finish() & 0xffff_ffff));
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("could not create a sandbox directory"))
}

/// A sandbox of `project` as it is now (uncommitted and untracked files included). With `scope`, the primary tree's
/// in-scope files are remembered as the harvest base. `Err` is "too large" or an I/O failure — run the step shared.
pub fn create(project: &Path, parent: Option<&Path>, label: &str, scope: &[String], max_files: usize) -> Result<Sandbox, String> {
    create_with_copy(project, parent, label, scope, max_files, None)
}

/// Like [`create`], using a custom [`CowCopy`] implementation when provided.
pub fn create_with_copy(
    project: &Path,
    parent: Option<&Path>,
    label: &str,
    scope: &[String],
    max_files: usize,
    custom_copy: Option<&dyn CowCopy>,
) -> Result<Sandbox, String> {
    let source = std::fs::canonicalize(project).map_err(|e| e.to_string())?;
    let parent = parent.map_or_else(std::env::temp_dir, Path::to_path_buf);
    let root = temp_dir(&parent, &format!("{SANDBOX_PREFIX}{label}-")).map_err(|e| e.to_string())?;
    let mut sandbox = match custom_copy {
        Some(copy) => {
            if let Err(err) = copy.clone_tree(&source, &root) {
                let _ = std::fs::remove_dir_all(&root);
                return Err(err.to_string());
            }
            Sandbox { root: root.clone(), source: source.clone(), cloned: 0, copied: 0, linked: Vec::new(), base: HashMap::new() }
        }
        None => {
            let stats = match copy_tree_with(&source, &root, cfg!(target_os = "macos"), max_files) {
                Ok(stats) => stats,
                Err(err) => {
                    let _ = std::fs::remove_dir_all(&root);
                    return Err(err.to_string());
                }
            };
            Sandbox { root: root.clone(), source: source.clone(), cloned: stats.cloned, copied: stats.copied, linked: stats.linked, base: HashMap::new() }
        }
    };
    // R3: no folder of the clone stays a writable link into the project (see `unshare`).
    let _ = unshare::unshare(&source, &root, &sandbox.linked);
    if !scope.is_empty() {
        let files = scoped_files(&sandbox, scope);
        remember(&mut sandbox, &files);
    }
    Ok(sandbox)
}

fn group(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Records `paths` as the sandbox's base, before the step runs. The base is what was *cloned* (the sandbox's own copy),
/// not a later read of the project: a file the project changed between the clone and this call is then a divergence
/// instead of being taken for the starting point. A path the sandbox lacks has base `None` ("did not exist").
pub fn remember(sandbox: &mut Sandbox, paths: &[String]) {
    for rel in paths {
        sandbox.base.insert(rel.clone(), digest(&sandbox.root.join(rel)));
    }
}

/// Which of `paths` the project changed since the sandbox was cloned (edited, created or deleted there): the files a
/// harvest would overwrite someone else's work in. Only paths with a recorded base can be judged.
pub fn diverged(sandbox: &Sandbox, paths: &[String]) -> Vec<String> {
    let mut out: Vec<String> = paths.iter().map(|p| normpath(p)).filter(|rel| digest(&sandbox.source.join(rel)) != sandbox.base.get(rel).cloned().flatten()).collect();
    out.sort();
    out.dedup();
    out
}

/// Files in the sandbox (and in the source) that a scope covers — the base a step's harvest is checked against.
pub fn scoped_files(sandbox: &Sandbox, scope: &[String]) -> Vec<String> {
    let mut out = std::collections::BTreeSet::new();
    for tree in [&sandbox.root, &sandbox.source] {
        let mut stack = vec![tree.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let Ok(kind) = entry.file_type() else { continue };
                let name = entry.file_name().to_string_lossy().into_owned();
                if kind.is_dir() {
                    if !SKIP.contains(&name.as_str()) && !DEPENDENCY_DIRS.contains(&name.as_str()) {
                        stack.push(entry.path());
                    }
                } else if let Ok(rel) = entry.path().strip_prefix(tree) {
                    let rel = rel.to_string_lossy().into_owned();
                    if scope::matches(&rel, scope, &sandbox.source.to_string_lossy()) {
                        out.insert(rel);
                    }
                }
            }
        }
    }
    out.into_iter().collect()
}

/// `os.path.normpath` on a relative path.
fn normpath(rel: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in rel.split('/') {
        match part {
            "" | "." => {}
            ".." if parts.last().is_some_and(|p| *p != "..") => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() { ".".into() } else { parts.join("/") }
}

/// Copies a completed step's in-scope changes from its sandbox into the primary tree. All or nothing on divergence: when
/// the project changed any file the step touched since the sandbox was cloned, those files are reported as conflicts
/// and **nothing** is written, so a retry starts from a project that is not half-updated.
pub fn harvest(sandbox: &Sandbox, changed: &[String], scope: &[String]) -> Harvest {
    let mut out = Harvest::default();
    let mut paths: Vec<&String> = changed.iter().collect();
    paths.sort();
    paths.dedup();
    let source = sandbox.source.to_string_lossy().into_owned();
    let real_root = std::fs::canonicalize(&sandbox.root).unwrap_or_else(|_| sandbox.root.clone());
    let touched: Vec<String> = paths.iter().map(|p| normpath(p)).filter(|rel| !rel.starts_with("..") && !rel.starts_with('/') && scope::matches(rel, scope, &source)).collect();
    let conflicts = diverged(sandbox, &touched);
    for raw in paths {
        let rel = normpath(raw);
        if rel.starts_with("..") || rel.starts_with('/') || !scope::matches(&rel, scope, &source) {
            out.skipped.push(rel);
            continue;
        }
        let (src, dst) = (sandbox.root.join(&rel), sandbox.source.join(&rel));
        // A worker that wrote through a symlink (a linked dependency dir, a planted link) wrote outside its sandbox:
        // never follow it back into the primary tree.
        let exists = std::fs::symlink_metadata(&src).is_ok();
        if exists && (std::fs::symlink_metadata(&src).is_ok_and(|m| m.file_type().is_symlink()) || !std::fs::canonicalize(&src).is_ok_and(|r| r.starts_with(&real_root))) {
            out.skipped.push(rel);
            continue;
        }
        if !conflicts.is_empty() {
            // The primary tree's file is not what the sandbox started from (edited, created or deleted meanwhile).
            if conflicts.contains(&rel) {
                out.conflicts.push(rel);
            }
            continue;
        }
        if exists {
            if let Some(dir) = dst.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let tmp = PathBuf::from(format!("{}.cordata-harvest", dst.display()));
            if std::fs::copy(&src, &tmp).and_then(|_| std::fs::rename(&tmp, &dst)).is_ok() {
                out.written.push(rel);
            }
        } else if dst.exists() && std::fs::remove_file(&dst).is_ok() {
            out.deleted.push(rel);
        }
    }
    out
}

/// The executor's [`Isolation`]: one copy-on-write sandbox per step.
pub struct CowIsolation {
    parent: Option<PathBuf>,
    max_files: usize,
    copy: Option<Arc<dyn CowCopy>>,
    boxes: Mutex<HashMap<String, Sandbox>>,
}

impl Default for CowIsolation {
    fn default() -> Self {
        Self { parent: None, max_files: MAX_FILES, copy: None, boxes: Mutex::new(HashMap::new()) }
    }
}

impl CowIsolation {
    pub fn parent(mut self, dir: impl Into<PathBuf>) -> Self {
        self.parent = Some(dir.into());
        self
    }

    pub fn max_files(mut self, n: usize) -> Self {
        self.max_files = n;
        self
    }

    pub fn with_copy(mut self, copy: Arc<dyn CowCopy>) -> Self {
        self.copy = Some(copy);
        self
    }
}

impl Isolation for CowIsolation {
    fn create(&self, project: &Path, label: &str, scope: &[String]) -> Result<SandboxHandle, String> {
        let sandbox = create_with_copy(project, self.parent.as_deref(), label, scope, self.max_files, self.copy.as_deref())?;
        let handle = SandboxHandle { root: sandbox.root.clone(), id: sandbox.root.to_string_lossy().into_owned() };
        self.boxes.lock().unwrap().insert(handle.id.clone(), sandbox);
        Ok(handle)
    }

    fn harvest(&self, handle: &SandboxHandle, changed: &[String], scope: &[String]) -> Harvest {
        self.boxes.lock().unwrap().get(&handle.id).map(|b| harvest(b, changed, scope)).unwrap_or_default()
    }

    fn discard(&self, handle: &SandboxHandle) {
        if let Some(sandbox) = self.boxes.lock().unwrap().remove(&handle.id) {
            sandbox.discard();
        }
    }
}

/// A run dropped mid-wave (Ctrl+C, SIGTERM) leaves no sandbox behind for the 24-hour sweep (R4).
impl Drop for CowIsolation {
    fn drop(&mut self) {
        let boxes = std::mem::take(self.boxes.get_mut().unwrap_or_else(|e| e.into_inner()));
        for sandbox in boxes.into_values() {
            sandbox.discard();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cow_copy_backends_copy_and_clone() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let dst = dir.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), "hello").unwrap();

        let copier = ClonefileCopy;
        #[cfg(target_os = "macos")]
        assert_eq!(copier.backend(), CowBackend::Clonefile);
        copier.clone_tree(&src, &dst).unwrap();
        assert_eq!(std::fs::read_to_string(dst.join("a.txt")).unwrap(), "hello");

        let plain_dst = dir.path().join("plain");
        assert_eq!(PlainCopy.backend(), CowBackend::Copy);
        PlainCopy.clone_tree(&src, &plain_dst).unwrap();
        assert_eq!(std::fs::read_to_string(plain_dst.join("a.txt")).unwrap(), "hello");

        let ficlone_dst = dir.path().join("ficlone");
        let ficlone = FicloneCopy;
        #[cfg(target_os = "linux")]
        assert_eq!(ficlone.backend(), CowBackend::Ficlone);
        #[cfg(not(target_os = "linux"))]
        assert_eq!(ficlone.backend(), CowBackend::Copy);
        ficlone.clone_tree(&src, &ficlone_dst).unwrap();
        assert_eq!(std::fs::read_to_string(ficlone_dst.join("a.txt")).unwrap(), "hello");
    }

    /// Every path under `root` with what it is: a directory, a symlink and its target, or a file's mode and bytes.
    fn listing(root: &Path) -> Vec<(String, String)> {
        use std::os::unix::fs::PermissionsExt;
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                let rel = path.strip_prefix(root).unwrap().to_string_lossy().into_owned();
                let meta = std::fs::symlink_metadata(&path).unwrap();
                let what = if meta.file_type().is_symlink() {
                    format!("link {}", std::fs::read_link(&path).unwrap().display())
                } else if meta.is_dir() {
                    stack.push(path);
                    "dir".to_owned()
                } else {
                    format!("file {:o} {:?}", meta.permissions().mode() & 0o777, std::fs::read(&path).unwrap())
                };
                out.push((rel, what));
            }
        }
        out.sort();
        out
    }

    #[test]
    fn whole_directory_clones_give_the_tree_the_walk_gives() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let w = |rel: &str, body: &str| {
            let p = src.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        };
        w("top.txt", "top");
        w("plain/a.rs", "a");
        w("plain/deep/b.rs", "b");
        w("plain/deep/deeper/c.rs", "c");
        w("mixed/ok/d.rs", "d");
        w("mixed/node_modules/pkg/index.js", "dep");
        w("mixed/.git/HEAD", "ref");
        w("nested/.cordata/state", "s");
        w("nested/sub/e.rs", "e");
        w("links/f.rs", "f");
        w("exec/run.sh", "#!/bin/sh\n");
        std::fs::set_permissions(src.join("exec/run.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        symlink("f.rs", src.join("links/to-file")).unwrap();
        symlink("missing", src.join("plain/deep/broken")).unwrap();
        symlink("../plain", src.join("links/to-dir")).unwrap();
        w("files-only/.git", "gitdir: elsewhere");
        std::fs::create_dir_all(src.join("empty/inner")).unwrap();

        let walked = dir.path().join("walked");
        let cloned = dir.path().join("cloned");
        let by_file = copy_tree(&src, &walked, cfg!(target_os = "macos"), MAX_FILES, false).unwrap();
        let by_dir = copy_tree(&src, &cloned, cfg!(target_os = "macos"), MAX_FILES, true).unwrap();
        assert_eq!(listing(&walked), listing(&cloned));
        assert_eq!(by_file.linked, by_dir.linked);
        assert_eq!(by_file.cloned + by_file.copied, by_dir.cloned + by_dir.copied);
        assert!(listing(&cloned).iter().all(|(rel, _)| !rel.contains(".git/") && !rel.contains(".cordata") && !rel.contains("node_modules/")));

        let mut wholes = HashMap::new();
        whole_dirs(&src, Path::new(""), MAX_FILES, &mut wholes);
        assert_eq!(wholes.get(Path::new("plain")), Some(&(4, 3)), "a clean subtree is cloned whole");
        for walked_dir in ["", "mixed", "nested", "links", "files-only"] {
            assert!(!wholes.contains_key(Path::new(walked_dir)), "{walked_dir} holds an excluded name or a directory link");
        }
        assert!(wholes.contains_key(Path::new("mixed/ok")) && wholes.contains_key(Path::new("nested/sub")));
        // A subtree over the file limit is walked, so the limit still fails the copy.
        let small = dir.path().join("small");
        assert!(copy_tree(&src, &small, cfg!(target_os = "macos"), 3, true).is_err());
    }

    #[test]
    fn git_worktree_copy_clones_tracked_dirty_untracked_and_deletions() {
        if std::process::Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("repo");
        std::fs::create_dir_all(&src).unwrap();
        let run_git = |args: &[&str]| {
            let out = std::process::Command::new("git").arg("-C").arg(&src).args(args).output().unwrap();
            assert!(out.status.success(), "git {:?} failed: {}", args, String::from_utf8_lossy(&out.stderr));
        };
        run_git(&["init", "-q"]);
        run_git(&["config", "user.name", "Test"]);
        run_git(&["config", "user.email", "test@example.com"]);
        std::fs::write(src.join("keep.txt"), "v1\n").unwrap();
        std::fs::write(src.join("edit.txt"), "v1\n").unwrap();
        std::fs::write(src.join("gone.txt"), "v1\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-qm", "init"]);

        // Make dirty edit, deletion, and untracked file.
        std::fs::write(src.join("edit.txt"), "v2-dirty\n").unwrap();
        std::fs::remove_file(src.join("gone.txt")).unwrap();
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("sub/new.txt"), "untracked\n").unwrap();

        let dst = dir.path().join("wt");
        std::fs::create_dir_all(&dst).unwrap();
        assert_eq!(GitWorktreeCopy.backend(), CowBackend::GitWorktree);
        GitWorktreeCopy.clone_tree(&src, &dst).unwrap();

        assert_eq!(std::fs::read_to_string(dst.join("keep.txt")).unwrap(), "v1\n");
        assert_eq!(std::fs::read_to_string(dst.join("edit.txt")).unwrap(), "v2-dirty\n");
        assert!(!dst.join("gone.txt").exists());
        assert_eq!(std::fs::read_to_string(dst.join("sub/new.txt")).unwrap(), "untracked\n");

        // Non-git folder falls back cleanly.
        let plain_src = dir.path().join("plain_src");
        let plain_dst = dir.path().join("plain_dst");
        std::fs::create_dir_all(&plain_src).unwrap();
        std::fs::write(plain_src.join("f.txt"), "ok").unwrap();
        GitWorktreeCopy.clone_tree(&plain_src, &plain_dst).unwrap();
        assert_eq!(std::fs::read_to_string(plain_dst.join("f.txt")).unwrap(), "ok");
    }
}
