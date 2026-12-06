//! Child processes this crate runs for a quick answer (`agy usage`, `grok usage`, `git`, a chained status line), with
//! a hard deadline that holds whatever the child does.
//!
//! * The child gets its own process group; on timeout the whole group is killed, so a grandchild cannot outlive it.
//! * Stdin is written from its own thread, so a child that never reads cannot block us before the clock starts.
//! * Stdout is read on a thread and handed over a channel with the time left: a grandchild that inherited the pipe
//!   and keeps it open cannot hold us after the child exits. At most `max_bytes` are kept.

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

/// Run `command` with `stdin`, stdout kept up to `max_bytes`, stderr dropped. `Ok(stdout)` on exit 0 within
/// `timeout`; otherwise an error saying why.
pub fn run(command: &mut Command, stdin: Option<Vec<u8>>, timeout: Duration, max_bytes: u64) -> Result<String, String> {
    let mut child = command
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .map_err(|e| format!("could not start: {e}"))?;
    let pid = child.id();
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        std::thread::spawn(move || {
            let _ = pipe.write_all(&bytes);
        });
    }
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.take(max_bytes).read_to_end(&mut bytes);
        let _ = tx.send(String::from_utf8_lossy(&bytes).into_owned());
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() >= timeout => {
                kill_group(pid);
                let _ = child.wait();
                return Err(format!("timed out after {:.0?}", timeout));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(15)),
            Err(e) => return Err(e.to_string()),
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
    if status.success() { Ok(text) } else { Err(format!("exit {}", status.code().unwrap_or(-1))) }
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
        assert_eq!(run(&mut sh("cat | wc -c | tr -d ' '"), Some(b"abcd".to_vec()), T, 1024).unwrap().trim(), "4");
        assert_eq!(run(&mut sh("printf 0123456789"), None, T, 4).unwrap(), "0123");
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
