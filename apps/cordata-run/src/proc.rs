//! Child processes this crate runs for a quick answer (`agy usage`, `grok usage`, `git`, a chained status line), with
//! a hard deadline that holds whatever the child does.
//!
//! * The child gets its own process group; on timeout the whole group is killed, so a grandchild cannot outlive it.
//! * Stdin is written from its own thread, so a child that never reads cannot block us before the clock starts.
//! * Stdout is read on a thread and handed over a channel with the time left: a grandchild that inherited the pipe
//!   and keeps it open cannot hold us after the child exits. At most `max_bytes` are kept. Stderr goes the same way
//!   (at most 4 KiB) so a non-zero exit can say what the child complained about.

use std::io::{Read as _, Write as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// A program by name on `PATH`: absolute folders only (an empty or relative entry would search the folder this runs
/// in, usually a repository), and only an executable file.
pub fn on_path(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path).filter(|d| d.is_absolute()).map(|d| d.join(name)).find(|p| is_executable(p))
}

pub fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

fn kill_group(pid: u32) {
    // SAFETY: signalling a process group we created; a stale id at worst fails with ESRCH.
    unsafe {
        libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
    }
}

/// Run `command` with `stdin`, stdout kept up to `max_bytes` and stderr up to 4 KiB. `Ok(stdout)` on exit 0 within
/// `timeout`; on a non-zero exit the error is `exit N: <stderr>` (just `exit N` when the child said nothing), and any
/// other failure is an error saying why.
pub fn run(command: &mut Command, stdin: Option<Vec<u8>>, timeout: Duration, max_bytes: u64) -> Result<String, String> {
    let mut child = command
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("could not start: {e}"))?;
    let pid = child.id();
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        std::thread::spawn(move || {
            let _ = pipe.write_all(&bytes);
        });
    }
    // Both pipes drain on their own thread, each into its own channel, so the child cannot stall against a full
    // stderr buffer and a grandchild holding either pipe cannot hold us once the child is gone.
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.take(max_bytes).read_to_end(&mut bytes);
        let _ = tx.send(String::from_utf8_lossy(&bytes).into_owned());
    });
    let stderr = child.stderr.take().ok_or("no stderr")?;
    let (etx, erx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stderr.take(4 << 10).read_to_end(&mut bytes);
        let _ = etx.send(String::from_utf8_lossy(&bytes).into_owned());
    });
    let started = Instant::now();
    // A thread blocks in `wait` and hands the status over, so the exit is seen at once instead of on the next poll.
    let (wtx, wrx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = wtx.send(child.wait());
    });
    let status = match wrx.recv_timeout(timeout) {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => return Err(e.to_string()),
        Err(_) => {
            kill_group(pid);
            let _ = wrx.recv();
            return Err(format!("timed out after {:.0?}", timeout));
        }
    };
    // The child is gone; a grandchild may still hold the pipe. Wait only for the time left.
    let left = timeout.saturating_sub(started.elapsed()).max(Duration::from_millis(50));
    let text = match rx.recv_timeout(left) {
        Ok(text) => text,
        Err(_) => {
            kill_group(pid);
            return Err("its output stayed open past the deadline".into());
        }
    };
    if status.success() {
        return Ok(text);
    }
    // The child failed; its stderr is what it died of. Wait only for the time left, as for stdout.
    let left = timeout.saturating_sub(started.elapsed()).max(Duration::from_millis(50));
    let detail = match erx.recv_timeout(left) {
        Ok(detail) => detail.trim().to_owned(),
        Err(_) => String::new(),
    };
    let code = status.code().unwrap_or(-1);
    Err(if detail.is_empty() { format!("exit {code}") } else { format!("exit {code}: {detail}") })
}

/// Git runs here outside any sandbox, in a repository a worker or a prompt-injected command may have written: no
/// program its config names runs (`core.fsmonitor`) and no hook (audit H6).
pub const GIT_SAFE: [&str; 4] = ["-c", "core.fsmonitor=false", "-c", "core.hooksPath=/dev/null"];

/// `git -C cwd args…` with stdin null, stdout kept up to 4 MiB, through [`run`].
pub fn git(cwd: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
    run(Command::new(harness_security::env::git()).args(GIT_SAFE).arg("-C").arg(cwd).args(args), None, timeout, 4 << 20)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut c = Command::new("/bin/sh");
        c.args(["-c", script]);
        c
    }

    const T: Duration = Duration::from_secs(2);

    #[test]
    fn output_and_exit_status() {
        assert_eq!(run(&mut sh("printf hi"), None, T, 1024).unwrap(), "hi");
        assert_eq!(run(&mut sh("exit 3"), None, T, 1024).unwrap_err(), "exit 3");
        assert_eq!(run(&mut sh("printf no-such-path >&2; exit 1"), None, T, 1024).unwrap_err(), "exit 1: no-such-path");
        assert_eq!(run(&mut sh("cat | wc -c | tr -d ' '"), Some(b"abcd".to_vec()), T, 1024).unwrap().trim(), "4");
        assert_eq!(run(&mut sh("printf 0123456789"), None, T, 4).unwrap(), "0123");
    }

    #[test]
    fn stderr_is_capped_but_a_failing_child_still_reports() {
        let err = run(&mut sh("yes x >&2; exit 2"), None, T, 1024).unwrap_err();
        assert!(err.starts_with("exit 2: x"));
        assert!(err.len() < (4 << 10) + 20, "{err}");
        // Lots of stderr is no deadlock either: the pipe drains on its thread.
        assert_eq!(run(&mut sh("yes y >&2 | head -c 1048576 >&2"), None, T, 1024).unwrap(), "");
    }

    #[test]
    fn git_answers_and_reports_stderr() {
        let dir = tempfile::tempdir().unwrap();
        // A sandbox that forbids writing the hook skeleton cannot init; the git plumbing is still checked below.
        if git(dir.path(), &["init", "-q"], T).is_ok() {
            assert_eq!(git(dir.path(), &["status", "--porcelain"], T).unwrap(), "");
        }
        let err = git(dir.path(), &["nope"], T).unwrap_err();
        assert!(err.starts_with("exit 1: git: 'nope'"), "{err}");
        assert!(git(Path::new("/definitely/not/a/repo"), &["status"], Duration::from_secs(1)).is_err());
    }

    #[test]
    fn a_child_that_never_reads_a_large_stdin_still_times_out() {
        let started = Instant::now();
        let err = run(&mut sh("sleep 30"), Some(vec![b'x'; 1 << 20]), Duration::from_millis(300), 1024).unwrap_err();
        assert!(err.starts_with("timed out"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_grandchild_holding_stdout_cannot_hold_us() {
        let started = Instant::now();
        let err = run(&mut sh("sleep 30 & printf done"), None, Duration::from_millis(400), 1024).unwrap_err();
        assert!(err.contains("stayed open"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn only_absolute_path_entries_count() {
        assert!(on_path("sh").is_some());
        assert!(is_executable(Path::new("/bin/sh")));
        assert!(!is_executable(Path::new("/etc/hosts")));
    }
}
