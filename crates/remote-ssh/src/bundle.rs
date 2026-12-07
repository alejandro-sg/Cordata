//! Code sync for a remote run: bundle in, refs out, agents never push (harness RFC R2).
//!
//! * [`create`] (laptop): a git bundle of `base..HEAD`, or all of HEAD's history, plus a "WIP snapshot" commit of the
//!   tracked uncommitted edits, built in a throwaway index so the working tree and the branch are never touched.
//!   Untracked files stay on the laptop and are listed. A tracked file that looks like a secret (`.env`, keys,
//!   `*.tfvars`, `*.pem`) refuses the bundle: its history would carry the secret to the box.
//! * [`receive`] (box): into one bare mirror per repo, as `refs/cordata/in/<run>`.
//! * [`publish`] (box, after criteria, scope and base-divergence checks): `refs/cordata/runs/<run>`, only on top of
//!   what came in.
//! * [`pull`] (box) and [`fetch`] (laptop): that ref back as a bundle, into the local branch `cordata/<run>`.
//!
//! No git credential is needed anywhere: bundles travel over the SSH channel.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The ref a bundle carries.
pub const TIP: &str = "refs/cordata/bundle/tip";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bundle {
    pub bytes: Vec<u8>,
    /// HEAD when the bundle was made.
    pub head: String,
    /// The WIP snapshot commit, when there were tracked edits.
    pub snapshot: Option<String>,
    /// Untracked files left on this machine (`Left on this machine:`).
    pub left_behind: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncError {
    Git(String),
    /// A tracked file looks like a secret; the bundle would carry it.
    SecretTracked(String),
    BadRun(String),
    /// What is published must sit on top of what came in.
    NotOnTop(String),
}

impl std::fmt::Display for SyncError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Git(e) => write!(f, "git: {e}"),
            Self::SecretTracked(p) => write!(f, "{p} is tracked and looks like a secret; a bundle would carry it to the box"),
            Self::BadRun(id) => write!(f, "not a run id: {id:?}"),
            Self::NotOnTop(c) => write!(f, "{c} is not on top of what came in for this run"),
        }
    }
}

impl std::error::Error for SyncError {}

/// Paths that never leave the laptop: the guard's secret files, plus keys and Terraform variables.
pub fn secret_shaped(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    harness_security::guard::is_secret_path(Path::new(path))
        || name.ends_with(".tfvars")
        || name.ends_with(".tfvars.json")
        || name.ends_with(".pem")
        || name.ends_with(".key")
        || name.ends_with(".p12")
        || matches!(name, "id_rsa" | "id_ed25519" | "id_ecdsa" | "id_dsa")
}

fn valid_run(id: &str) -> Result<(), SyncError> {
    let ok = (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok { Ok(()) } else { Err(SyncError::BadRun(id.to_owned())) }
}

/// `git` in `dir`, with no system config and no prompt; the output, trimmed.
fn git(dir: &Path, args: &[&str], envs: &[(&str, &str)]) -> Result<String, SyncError> {
    let out = Command::new(harness_security::env::git())
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=Cordata", "-c", "user.email=cordata@localhost", "-c", "commit.gpgsign=false"])
        .args(args)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .envs(envs.iter().copied())
        .output()
        .map_err(|e| SyncError::Git(format!("cannot run git: {e}")))?;
    if !out.status.success() {
        return Err(SyncError::Git(format!("git {}: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&out.stderr).trim())));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// NUL-separated paths (`-z`): never quoted, whatever the name holds.
fn paths(text: &str) -> Vec<String> {
    text.split('\0').map(str::to_owned).filter(|p| !p.is_empty()).collect()
}

/// `git` like [`git`], but the raw output (no trim), for `-z` listings.
fn git_raw(dir: &Path, args: &[&str]) -> Result<String, SyncError> {
    let out = Command::new(harness_security::env::git()).arg("-C").arg(dir).args(args).env("GIT_CONFIG_NOSYSTEM", "1").env("GIT_TERMINAL_PROMPT", "0").output().map_err(|e| SyncError::Git(format!("cannot run git: {e}")))?;
    if !out.status.success() {
        return Err(SyncError::Git(format!("git {}: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&out.stderr).trim())));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn temp_file(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!(".cordata-{name}-{}", std::process::id()))
}

/// The bundle for a remote run, from the laptop's repository at `repo`. `base`: a commit the box already has.
pub fn create(repo: &Path, base: Option<&str>) -> Result<Bundle, SyncError> {
    let head = git(repo, &["rev-parse", "HEAD"], &[])?;
    if let Some(secret) = paths(&git_raw(repo, &["ls-files", "-z"])?).into_iter().find(|p| secret_shaped(p)) {
        return Err(SyncError::SecretTracked(secret));
    }
    let git_dir = PathBuf::from(git(repo, &["rev-parse", "--absolute-git-dir"], &[])?);
    // No rename detection: a rename is its old path removed and its new path added, both in the snapshot.
    let changed = paths(&git_raw(repo, &["diff", "--name-only", "--no-renames", "-z", "HEAD"])?);
    let snapshot = if changed.is_empty() {
        None
    } else {
        // A throwaway index: the person's own index and working tree are only read.
        let index = temp_file(&git_dir, "index");
        let index_text = index.to_string_lossy().into_owned();
        let env = [("GIT_INDEX_FILE", index_text.as_str())];
        let built = (|| {
            git(repo, &["read-tree", "HEAD"], &env)?;
            let mut args = vec!["add", "--all", "--"];
            args.extend(changed.iter().map(String::as_str));
            git(repo, &args, &env)?;
            let tree = git(repo, &["write-tree"], &env)?;
            git(repo, &["commit-tree", &tree, "-p", &head, "-m", "WIP snapshot (cordata remote run)"], &[])
        })();
        let _ = std::fs::remove_file(&index);
        Some(built?)
    };
    let tip = snapshot.clone().unwrap_or_else(|| head.clone());
    git(repo, &["update-ref", TIP, &tip], &[])?;
    let file = temp_file(&git_dir, "bundle");
    let range = base.map(|b| format!("{b}..{TIP}")).unwrap_or_else(|| TIP.to_owned());
    // Everything the bundle carries, not only what is tracked now: a secret once committed is in its history.
    let carried = git_raw(repo, &["log", "--name-only", "--no-renames", "-z", "--format=", &range]);
    if let Some(secret) = carried.as_deref().map(paths).unwrap_or_default().into_iter().find(|p| secret_shaped(p)) {
        let _ = git(repo, &["update-ref", "-d", TIP], &[]);
        return Err(SyncError::SecretTracked(secret));
    }
    let made = carried.and_then(|_| git(repo, &["bundle", "create", "-q", &file.to_string_lossy(), &range], &[]));
    let _ = git(repo, &["update-ref", "-d", TIP], &[]);
    made?;
    let bytes = std::fs::read(&file).map_err(|e| SyncError::Git(e.to_string()));
    let _ = std::fs::remove_file(&file);
    let left_behind = paths(&git_raw(repo, &["ls-files", "--others", "--exclude-standard", "-z"])?);
    Ok(Bundle { bytes: bytes?, head, snapshot, left_behind })
}

/// Take a bundle into the box's bare mirror (made if missing) as `refs/cordata/in/<run>`; the commit it points at.
pub fn receive(mirror: &Path, bundle: &[u8], run: &str) -> Result<String, SyncError> {
    valid_run(run)?;
    if !mirror.join("HEAD").exists() {
        std::fs::create_dir_all(mirror).map_err(|e| SyncError::Git(e.to_string()))?;
        git(mirror, &["init", "-q", "--bare"], &[])?;
    }
    let file = temp_file(mirror, "in");
    std::fs::write(&file, bundle).map_err(|e| SyncError::Git(e.to_string()))?;
    let path = file.to_string_lossy().into_owned();
    let into = format!("{TIP}:refs/cordata/in/{run}");
    let fetched = git(mirror, &["bundle", "verify", "-q", &path], &[]).and_then(|_| git(mirror, &["fetch", "-q", &path, &into], &[]));
    let _ = std::fs::remove_file(&file);
    fetched?;
    git(mirror, &["rev-parse", &format!("refs/cordata/in/{run}")], &[])
}

/// Publish a run's result as `refs/cordata/runs/<run>`: only a commit on top of what came in.
pub fn publish(mirror: &Path, run: &str, commit: &str) -> Result<(), SyncError> {
    valid_run(run)?;
    let came_in = format!("refs/cordata/in/{run}");
    if git(mirror, &["merge-base", "--is-ancestor", &came_in, commit], &[]).is_err() {
        return Err(SyncError::NotOnTop(commit.to_owned()));
    }
    git(mirror, &["update-ref", &format!("refs/cordata/runs/{run}"), commit], &[]).map(drop)
}

/// The published result as a bundle (box side of `cordata remote pull`).
pub fn pull(mirror: &Path, run: &str) -> Result<Vec<u8>, SyncError> {
    valid_run(run)?;
    let file = temp_file(mirror, "out");
    let made = git(mirror, &["bundle", "create", "-q", &file.to_string_lossy(), &format!("refs/cordata/runs/{run}")], &[]);
    let bytes = made.and_then(|_| std::fs::read(&file).map_err(|e| SyncError::Git(e.to_string())));
    let _ = std::fs::remove_file(&file);
    bytes
}

/// Fetch a pulled bundle into the laptop's local branch `cordata/<run>`; the commit it points at.
pub fn fetch(repo: &Path, bundle: &[u8], run: &str) -> Result<String, SyncError> {
    valid_run(run)?;
    let git_dir = PathBuf::from(git(repo, &["rev-parse", "--absolute-git-dir"], &[])?);
    let file = temp_file(&git_dir, "pull");
    std::fs::write(&file, bundle).map_err(|e| SyncError::Git(e.to_string()))?;
    let fetched = git(repo, &["fetch", "-q", &file.to_string_lossy(), &format!("refs/cordata/runs/{run}:refs/heads/cordata/{run}")], &[]);
    let _ = std::fs::remove_file(&file);
    fetched?;
    git(repo, &["rev-parse", &format!("refs/heads/cordata/{run}")], &[])
}
