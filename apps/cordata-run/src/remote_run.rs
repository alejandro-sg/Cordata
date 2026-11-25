//! `cordata run --remote` and `cordata remote pull` (harness RFC R2): bundle in, refs out, agents never push.
//!
//! Laptop: [`send`] makes a bundle of the project ([`remote_ssh::bundle::create`]: HEAD's history plus a WIP snapshot
//! of tracked edits; secrets refuse it) and pipes it, after one line of JSON with the goal, into
//! `ssh box -- receive-bundle RUN`. [`pull`] runs `ssh box -- pull RUN` and fetches the result into the branch
//! `cordata/RUN`. Nothing else crosses, and no git credential is needed on either side.
//!
//! Box (the login-shell allowlist, `serve-ssh`): [`receive`] takes the bundle into the mirror as `refs/cordata/in/RUN`,
//! checks it out in its own worktree, saves a fresh run record and starts the run's unit (`systemctl --user enable
//! --now cordata-run@RUN`, which resumes the record; after a reboot it comes back the same way). When the run settles
//! done or to review, [`publish_result`] commits the worktree and publishes `refs/cordata/runs/RUN` on top of what came
//! in. The box never pushes anywhere.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde::{Deserialize, Serialize};

/// The most a bundle may be (Claude Code's cloud sessions cap theirs at 100 MB).
pub const MAX_BUNDLE: usize = 100 * 1024 * 1024;
/// The most the goal line may be.
const MAX_GOAL: usize = 16 * 1024;

/// What the laptop sends before the bundle bytes, as one line of JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Header {
    pub goal: String,
}

/// What the box keeps about a remote run, in its folder as `remote.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteRun {
    pub came_in: String,
    pub worktree: PathBuf,
    /// The worktree's git folder in the mirror, read when it was made. Publishing uses it, never the worktree's `.git`
    /// file, which the run's workers can rewrite.
    pub git_dir: PathBuf,
}

/// Git in a remote run's worktree, held to the recorded git folder and with nothing of the worktree's own to run: no
/// hooks, no fsmonitor. A worker that rewrote `.git` to point at a folder of its own (with a `core.fsmonitor` or a hook)
/// cannot make the runner execute it.
fn tree_git(remote: &RemoteRun, args: &[&str]) -> Result<String, String> {
    let (git_dir, work_tree) = (remote.git_dir.to_string_lossy(), remote.worktree.to_string_lossy());
    let fenced = ["--git-dir", &git_dir, "--work-tree", &work_tree, "-c", "core.hooksPath=/dev/null", "-c", "core.fsmonitor=false"];
    git(&remote.worktree, &fenced.iter().copied().chain(args.iter().copied()).collect::<Vec<_>>())
}

fn git(dir: &Path, args: &[&str]) -> Result<String, String> {
    let out = Command::new("git").arg("-C").arg(dir).args(args).stdin(Stdio::null()).output().map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(format!("git {}: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// Where the box checks a remote run out.
pub fn worktree(home: &Path, run: &str) -> PathBuf {
    home.join("remote").join("work").join(run)
}

fn remote_file(home: &Path, run: &str) -> PathBuf {
    cordata_orchestrator::machine::artifacts_dir(home, run).join("remote.json")
}

/// Split what `receive-bundle` read: the header line, then the bundle bytes.
pub fn split(input: &[u8]) -> Result<(Header, &[u8]), String> {
    let end = input.iter().take(MAX_GOAL + 1).position(|b| *b == b'\n').ok_or("the input starts with one line of JSON: {\"goal\": …}")?;
    let header: Header = serde_json::from_slice(&input[..end]).map_err(|e| format!("the header: {e}"))?;
    if header.goal.trim().is_empty() || header.goal.chars().any(|c| c.is_control() && c != '\n') {
        return Err("the goal is empty or holds control characters".into());
    }
    Ok((header, &input[end + 1..]))
}

/// Box side of `receive-bundle RUN`: mirror, worktree, record, then `start` the run (its unit). Returns the commit.
pub fn receive(home: &Path, store: &dyn harness_store::RunStore, run: &str, input: &[u8], start: &dyn Fn(&str) -> Result<(), String>) -> Result<String, String> {
    if !crate::serve_ssh::valid_run_id(run) {
        return Err(format!("not a valid run id: {run:?}"));
    }
    let (header, bundle) = split(input)?;
    if store.load_run(run).is_ok() || worktree(home, run).exists() {
        return Err(format!("{run} exists on this box already"));
    }
    let mirror = crate::serve_ssh::mirror(home);
    let commit = remote_ssh::bundle::receive(&mirror, bundle, run).map_err(|e| e.to_string())?;
    let tree = worktree(home, run);
    let mut saved = None;
    let taken = (|| {
        std::fs::create_dir_all(tree.parent().expect("has a parent")).map_err(|e| e.to_string())?;
        git(&mirror, &["worktree", "add", "-q", "--detach", &tree.to_string_lossy(), &commit])?;
        let git_dir = PathBuf::from(git(&tree, &["rev-parse", "--absolute-git-dir"])?);
        let record = cordata_orchestrator::machine::RunRecord::new(run, &header.goal, &tree.to_string_lossy(), "code", None);
        saved = Some((harness_orchestra::record::save_run(store, &record, None).map_err(|e| format!("cannot save the run: {e}"))?, record));
        let file = remote_file(home, run);
        std::fs::create_dir_all(file.parent().expect("has a parent")).map_err(|e| e.to_string())?;
        std::fs::write(&file, serde_json::to_vec(&RemoteRun { came_in: commit.clone(), worktree: tree.clone(), git_dir }).expect("serializes")).map_err(|e| e.to_string())?;
        start(run)
    })();
    if let Err(why) = taken {
        undo_receive(home, store, run, saved, &why);
        return Err(why);
    }
    Ok(commit)
}

/// A receive that failed part way leaves nothing open: no worktree, no `refs/cordata/in/RUN`, no `remote.json`, and a
/// saved record settles `failed` (the store keeps records; a failed one is not an open run, so `remote destroy` is not
/// held up by it).
fn undo_receive(home: &Path, store: &dyn harness_store::RunStore, run: &str, saved: Option<(u64, cordata_orchestrator::machine::RunRecord)>, why: &str) {
    let mirror = crate::serve_ssh::mirror(home);
    let tree = worktree(home, run);
    let _ = git(&mirror, &["worktree", "remove", "--force", &tree.to_string_lossy()]);
    let _ = std::fs::remove_dir_all(&tree);
    let _ = git(&mirror, &["worktree", "prune"]);
    let _ = git(&mirror, &["update-ref", "-d", &format!("refs/cordata/in/{run}")]);
    let _ = std::fs::remove_file(remote_file(home, run));
    if let Some((version, mut record)) = saved {
        record.state = "failed".into();
        record.reason = format!("the box could not start it: {why}");
        let _ = harness_orchestra::record::save_run(store, &record, Some(version));
    }
}

/// The box's way to start a run: its systemd user unit, enabled so a reboot brings it back.
pub fn start_unit(run: &str) -> Result<(), String> {
    let status = Command::new("systemctl").args(["--user", "enable", "--now", &format!("cordata-run@{run}.service")]).stdin(Stdio::null()).status().map_err(|e| format!("systemctl: {e}"))?;
    if status.success() { Ok(()) } else { Err(format!("systemctl could not start cordata-run@{run}")) }
}

/// Box side, when a remote run settles done or to review: commit its worktree and publish `refs/cordata/runs/RUN`.
/// `Ok(None)` for a run that did not come in as a bundle.
pub fn publish_result(home: &Path, run: &str, goal: &str) -> Result<Option<String>, String> {
    let Ok(text) = std::fs::read(remote_file(home, run)) else { return Ok(None) };
    let remote: RemoteRun = serde_json::from_slice(&text).map_err(|e| format!("remote.json: {e}"))?;
    tree_git(&remote, &["add", "-A"])?;
    if tree_git(&remote, &["status", "--porcelain"])?.is_empty() {
        // Nothing changed: the result is what came in.
    } else {
        let subject: String = goal.lines().next().unwrap_or("").chars().take(72).collect();
        let message = format!("cordata run {run}: {subject}");
        tree_git(&remote, &["-c", "user.name=Cordata", "-c", "user.email=cordata@box.invalid", "commit", "-q", "--no-verify", "-m", &message])?;
    }
    let head = tree_git(&remote, &["rev-parse", "HEAD"])?;
    remote_ssh::bundle::publish(&crate::serve_ssh::mirror(home), run, &head).map_err(|e| e.to_string())?;
    Ok(Some(head))
}

/// Read stdin up to [`MAX_BUNDLE`] plus the header; more is refused.
pub fn read_input(mut input: impl Read) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    let limit = (MAX_BUNDLE + MAX_GOAL + 1) as u64;
    input.by_ref().take(limit + 1).read_to_end(&mut buf).map_err(|e| e.to_string())?;
    if buf.len() as u64 > limit {
        return Err(format!("a bundle is at most {} MB", MAX_BUNDLE / (1024 * 1024)));
    }
    Ok(buf)
}

/// Default non-interactive SSH options shared by `cordata remote` and `cordata run --remote`.
pub const DEFAULT_SSH_OPTS: [&str; 5] = ["-T", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10"];

/// How the laptop reaches the box: `ssh` and its options, or a stand-in (the tests' local pipe).
#[derive(Debug, Clone)]
pub struct Ssh {
    pub program: PathBuf,
    pub options: Vec<String>,
}

impl Default for Ssh {
    fn default() -> Self {
        Self { program: "ssh".into(), options: DEFAULT_SSH_OPTS.map(str::to_owned).to_vec() }
    }
}

impl Ssh {
    fn call(&self, host: &str, words: &[&str], stdin: Option<Vec<u8>>) -> Result<Vec<u8>, String> {
        if !remote_ssh::valid_host(host) {
            return Err(format!("not a host name: {host:?}"));
        }
        let mut child = Command::new(&self.program)
            .args(&self.options)
            .arg(host)
            .arg("--")
            .args(words)
            .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("{}: {e}", self.program.display()))?;
        let writer = if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
            // Written from its own thread, so a far side that answers before reading everything cannot stall us.
            Some(std::thread::spawn(move || {
                let _ = pipe.write_all(&bytes);
            }))
        } else {
            None
        };
        let out = child.wait_with_output().map_err(|e| e.to_string())?;
        if let Some(handle) = writer {
            let _ = handle.join();
        }
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr);
            return Err(err.lines().last().unwrap_or("the box refused").trim().to_owned());
        }
        Ok(out.stdout)
    }
}

/// What [`send`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    pub run: String,
    pub commit: String,
    pub left_behind: Vec<String>,
}

/// Laptop side of `cordata run --remote`.
pub fn send(ssh: &Ssh, host: &str, repo: &Path, goal: &str, run: &str) -> Result<Sent, String> {
    if !crate::serve_ssh::valid_run_id(run) {
        return Err(format!("not a valid run id: {run:?}"));
    }
    let bundle = remote_ssh::bundle::create(repo, None).map_err(|e| e.to_string())?;
    if bundle.bytes.len() > MAX_BUNDLE {
        return Err(format!("the bundle is {} MB; at most {} MB goes to a box", bundle.bytes.len() / (1024 * 1024), MAX_BUNDLE / (1024 * 1024)));
    }
    let header = serde_json::to_vec(&Header { goal: goal.to_owned() }).expect("serializes");
    let mut input = Vec::with_capacity(header.len() + 1 + bundle.bytes.len());
    input.extend_from_slice(&header);
    input.push(b'\n');
    input.extend_from_slice(&bundle.bytes);
    drop(bundle.bytes);
    let out = ssh.call(host, &["receive-bundle", run], Some(input))?;
    let commit = String::from_utf8_lossy(&out).trim().to_owned();
    Ok(Sent { run: run.to_owned(), commit, left_behind: bundle.left_behind })
}

/// Laptop side of `cordata remote pull RUN`: the box's published result into the branch `cordata/RUN`.
pub fn pull(ssh: &Ssh, host: &str, repo: &Path, run: &str) -> Result<String, String> {
    if !crate::serve_ssh::valid_run_id(run) {
        return Err(format!("not a valid run id: {run:?}"));
    }
    let bytes = ssh.call(host, &["pull", run], None)?;
    remote_ssh::bundle::fetch(repo, &bytes, run).map_err(|e| e.to_string())
}
