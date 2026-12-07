//! Full builds and test runs, each run once per tree (audit H4/H5).
//!
//! A run checks the project many times: the build before the first step, the merged tree after parallel steps, the
//! synthesis pass, the plan's commands before the work (the baseline) and in the audit, the keep-for-review test. Many
//! of those read a tree that has not changed since the same command last passed on it. [`CheckCache`] remembers, per
//! command, the content digests of the trees it passed on ([`harness_orchestra::digest`]) and skips a check whose
//! command already passed on a tree with the same digest. Only passes are remembered: a failing check always runs
//! again. The digest is taken before and after the command and a pass is kept only when the two agree (a tree that
//! changed under the check proves nothing). A tree without a digest is always checked.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use harness_orchestra::digest::tree_digest_off_thread;

use crate::audit::{self, CommandGuard};

#[derive(Default)]
pub struct CheckCache {
    passed: Mutex<HashSet<(String, String)>>,
    /// Full check executions actually run (not skipped).
    ran: AtomicUsize,
    skipped: AtomicUsize,
}

impl CheckCache {
    /// How many checks ran, and how many were skipped because they had passed on the same tree.
    pub fn counts(&self) -> (usize, usize) {
        (self.ran.load(Ordering::Relaxed), self.skipped.load(Ordering::Relaxed))
    }

    fn known(&self, command: &str, digest: Option<&String>) -> bool {
        digest.is_some_and(|d| self.passed.lock().unwrap().contains(&(command.to_owned(), d.clone())))
    }

    /// Records that `command` passed on the tree at `root` with `digest` (as read before it ran).
    async fn remember(&self, command: &str, root: &str, before: Option<String>) {
        let Some(before) = before else { return };
        if tree_digest_off_thread(Path::new(root)).await.as_ref() == Some(&before) {
            self.passed.lock().unwrap().insert((command.to_owned(), before));
        }
    }

    /// Marks `command` as passed on the tree at `root` as it is now (a stronger command passed there).
    pub async fn vouch(&self, command: &str, root: &str) {
        if let Some(digest) = tree_digest_off_thread(Path::new(root)).await {
            self.passed.lock().unwrap().insert((command.to_owned(), digest));
        }
    }

    /// [`audit::build_check`] unless `command` already passed on this very tree.
    pub async fn build_check(&self, root: &str, command: &str, timeout_s: f64, environ: &HashMap<String, String>) -> Option<String> {
        let before = tree_digest_off_thread(Path::new(root)).await;
        if self.known(command, before.as_ref()) {
            self.skipped.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        self.ran.fetch_add(1, Ordering::Relaxed);
        let problem = audit::build_check(root, command, timeout_s, environ).await;
        if problem.is_none() {
            self.remember(command, root, before).await;
        }
        problem
    }

    /// [`audit::run_command`] unless `command` already passed (exit code `expected`) on this very tree.
    pub async fn run_command(&self, root: &str, command: &str, guard: &dyn CommandGuard, timeout_s: f64, expected: i64, environ: &HashMap<String, String>) -> (bool, String) {
        let key = format!("{expected}\0{command}");
        let before = tree_digest_off_thread(Path::new(root)).await;
        if self.known(&key, before.as_ref()) && guard.score(command, root).0 < audit::GUARD_REFUSE {
            self.skipped.fetch_add(1, Ordering::Relaxed);
            return (true, format!("exit {expected} (expected {expected}): passed on this same tree earlier in the run; not run again"));
        }
        self.ran.fetch_add(1, Ordering::Relaxed);
        let (ok, detail) = audit::run_command(root, command, guard, timeout_s, expected, environ).await;
        if ok {
            self.remember(&key, root, before).await;
        }
        (ok, detail)
    }

    /// Marks the command check `command` (exit code `expected`) as passed on the tree at `root` as it is now.
    pub async fn vouch_command(&self, command: &str, expected: i64, root: &str) {
        self.vouch(&format!("{expected}\0{command}"), root).await;
    }
}

/// Runs `command` through `cache` when there is one, else as is.
pub async fn run_command(cache: Option<&CheckCache>, root: &str, command: &str, guard: &dyn CommandGuard, timeout_s: f64, expected: i64, environ: &HashMap<String, String>) -> (bool, String) {
    match cache {
        Some(cache) => cache.run_command(root, command, guard, timeout_s, expected, environ).await,
        None => audit::run_command(root, command, guard, timeout_s, expected, environ).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Under real Seatbelt: a passed check is not run again on the same tree, runs again the moment the tree changes
    /// (and fails there), and a failure is never remembered.
    #[tokio::test]
    async fn a_check_runs_again_whenever_the_tree_changed_and_never_skips_a_failure() {
        if !sandbox_seatbelt::chat::available() {
            eprintln!("skipped: no Seatbelt here");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap().to_string_lossy().into_owned();
        std::fs::write(dir.path().join("state"), "good").unwrap();
        let environ: HashMap<String, String> = harness_security::env::vars().into_iter().filter(|(k, _)| k == "PATH" || k == "HOME").collect();
        let cache = CheckCache::default();
        let cmd = "grep -q good state";
        assert_eq!(cache.build_check(&root, cmd, 30.0, &environ).await, None);
        assert_eq!(cache.build_check(&root, cmd, 30.0, &environ).await, None);
        assert_eq!(cache.counts(), (1, 1), "the second check of the same tree was skipped");

        std::fs::write(dir.path().join("state"), "bad").unwrap();
        assert!(cache.build_check(&root, cmd, 30.0, &environ).await.is_some(), "the changed tree is checked, and fails");
        assert!(cache.build_check(&root, cmd, 30.0, &environ).await.is_some(), "a failure is checked again, never skipped");
        assert_eq!(cache.counts(), (3, 1));

        std::fs::write(dir.path().join("state"), "good").unwrap();
        assert_eq!(cache.build_check(&root, cmd, 30.0, &environ).await, None, "back to the content that passed");
        assert_eq!(cache.counts(), (3, 2), "the same content as before passes without a run: content, not time");

        let (ok, _) = cache.run_command(&root, cmd, &audit::PatternGuard, 30.0, 0, &environ).await;
        assert!(ok);
        std::fs::write(dir.path().join("other"), "x").unwrap();
        let (ok, _) = cache.run_command(&root, "test ! -e other", &audit::PatternGuard, 30.0, 0, &environ).await;
        assert!(!ok, "a new file is a new tree");
        assert_eq!(cache.counts(), (5, 2), "a command check is keyed apart from a build check of the same text");
    }
}
