//! `!command`: run a shell command yourself, from the prompt box, in the project folder.
//!
//! It is the person's own command with the person's own rights — the same as typing it in their shell — so it is not
//! an agent action and does not pass the agent's approval gate. What it prints is shown, and handed to the agent with
//! the next prompt ("I ran this, it said that"), which is the point: no copy and paste, and no tool call to ask for it.

use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How much of the output is kept (the end of it: that is where errors are).
const KEEP_BYTES: usize = 24 * 1024;
pub const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub output: String,
    pub code: Option<i32>,
    pub timed_out: bool,
    /// The output was longer than what is kept.
    pub cut: bool,
}

/// Run `command` through `sh -c` with stderr merged into stdout, no stdin, and a deadline.
pub fn run(command: &str, cwd: &Path, timeout: Duration) -> Outcome {
    run_keeping(command, cwd, timeout, KEEP_BYTES)
}

/// `run`, keeping the end of up to `keep` bytes of output (a diff review wants far more than a `!command` echo).
pub fn run_keeping(command: &str, cwd: &Path, timeout: Duration, keep: usize) -> Outcome {
    run_inner(command, cwd, timeout, keep, None)
}

fn augmented_path() -> String {
    let home = harness_security::env::var_home_text().unwrap_or_default();
    let common = [
        format!("{home}/.local/bin"),
        format!("{home}/.cargo/bin"),
        "/opt/homebrew/bin".to_string(),
        "/opt/homebrew/sbin".to_string(),
        "/usr/local/bin".to_string(),
        "/usr/bin".to_string(),
        "/bin".to_string(),
        "/usr/sbin".to_string(),
        "/sbin".to_string(),
    ];
    let current = std::env::var("PATH").unwrap_or_default();
    let mut parts: Vec<String> = common
        .into_iter()
        .filter(|p| !p.is_empty() && Path::new(p).exists())
        .collect();
    for existing in current.split(':') {
        if !existing.is_empty() && !parts.iter().any(|p| p == existing) {
            parts.push(existing.to_string());
        }
    }
    parts.join(":")
}

/// Run `program` with `args` as its argument vector, never through a shell: text in an argument stays one argument,
/// so `$(…)`, backticks and quotes in it are not expanded (`/run`, B6). stderr is merged into stdout.
pub fn run_argv(program: &str, args: &[String], cwd: &Path, timeout: Duration) -> Outcome {
    run_argv_keeping(program, args, cwd, timeout, KEEP_BYTES)
}

/// [`run_argv`], keeping up to `keep` bytes of output (a board's JSON is larger than a command's usual tail).
pub fn run_argv_keeping(program: &str, args: &[String], cwd: &Path, timeout: Duration, keep: usize) -> Outcome {
    let mut command = Command::new(program);
    command.args(args);
    let (reader, writer) = match std::io::pipe() {
        Ok(pair) => pair,
        Err(error) => return Outcome { output: format!("could not start {program}: {error}"), code: None, timed_out: false, cut: false },
    };
    let Ok(stderr) = writer.try_clone() else {
        return Outcome { output: format!("could not start {program}"), code: None, timed_out: false, cut: false };
    };
    command.stdout(writer).stderr(stderr);
    collect(command, Some(reader), program, cwd, timeout, keep, None)
}

/// How an argv launch is shown in the transcript: each argument quoted when it needs it (display only, never run).
pub fn display_argv(program: &str, args: &[String]) -> String {
    std::iter::once(program).chain(args.iter().map(String::as_str)).map(quote_for_display).collect::<Vec<_>>().join(" ")
}

fn quote_for_display(word: &str) -> String {
    if !word.is_empty() && word.chars().all(|c| c.is_ascii_alphanumeric() || "-_./=:@%+,".contains(c)) {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

fn run_inner(command: &str, cwd: &Path, timeout: Duration, keep: usize, cancel: Option<&AtomicBool>) -> Outcome {
    let mut sh = Command::new("sh");
    sh.arg("-c").arg(format!("exec 2>&1\n{command}")).stdout(Stdio::piped()).stderr(Stdio::null());
    collect(sh, None, "sh", cwd, timeout, keep, cancel)
}

/// Spawns `command` in `cwd` with the shared environment and deadline, and keeps the end of its output: from `pipe`
/// when given (the caller wired stdout and stderr to it), else from the child's stdout.
fn collect(mut command: Command, pipe: Option<std::io::PipeReader>, name: &str, cwd: &Path, timeout: Duration, keep: usize, cancel: Option<&AtomicBool>) -> Outcome {
    // A CORDATA_HOME this process refused is not handed to what it starts (`harness_security::env::for_child`).
    harness_security::env::for_child(&mut command);
    let spawned = command
        .current_dir(cwd)
        .env("PATH", augmented_path())
        .env("TERM", "dumb")
        .env("PAGER", "cat")
        .env("GIT_PAGER", "cat")
        .stdin(Stdio::null())
        .spawn();
    // The parent's copies of the pipe's write end must close, or the reader never sees end of file.
    drop(command);
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => return Outcome { output: format!("could not start {name}: {error}"), code: None, timed_out: false, cut: false },
    };
    let mut pipe: Option<Box<dyn Read + Send>> = match pipe {
        Some(reader) => Some(Box::new(reader)),
        None => child.stdout.take().map(|out| Box::new(out) as Box<dyn Read + Send>),
    };
    let reader = std::thread::spawn(move || {
        let (mut kept, mut cut) = (Vec::<u8>::new(), false);
        let mut buffer = [0u8; 8192];
        while let Some(Ok(n)) = pipe.as_mut().map(|p| p.read(&mut buffer)) {
            if n == 0 {
                break;
            }
            kept.extend_from_slice(&buffer[..n]);
            if kept.len() > keep * 2 {
                kept.drain(..kept.len() - keep);
                cut = true;
            }
        }
        (kept, cut)
    });

    let started = Instant::now();
    // A thread blocks in `wait` and hands the status over, so the exit is seen at once; the slices only bound how
    // late a cancel is noticed. A kill goes to the pid (what `Child::kill` sends), and the thread then reaps it.
    let pid = child.id() as i32;
    let (wtx, wrx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = wtx.send(child.wait());
    });
    let stop = || {
        // SAFETY: SIGKILL to our own child, not yet reaped (the waiter has not sent its status).
        unsafe { libc::kill(pid, libc::SIGKILL) };
        let _ = wrx.recv();
    };
    let (code, timed_out) = loop {
        match wrx.recv_timeout(Duration::from_millis(20).min(timeout.saturating_sub(started.elapsed()))) {
            Ok(Ok(status)) => break (status.code(), false),
            Ok(Err(_)) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break (None, false),
            Err(_) if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) => {
                stop();
                break (None, false);
            }
            Err(_) if started.elapsed() >= timeout => {
                stop();
                break (None, true);
            }
            Err(_) => {}
        }
    };
    let (mut bytes, mut cut) = reader.join().unwrap_or_default();
    if bytes.len() > keep {
        bytes.drain(..bytes.len() - keep);
        cut = true;
    }
    Outcome { output: String::from_utf8_lossy(&bytes).into_owned(), code, timed_out, cut }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_and_exit_code_come_back_with_stderr_merged() {
        let dir = tempfile::tempdir().unwrap();
        let out = run("echo out; echo err 1>&2; exit 3", dir.path(), Duration::from_secs(5));
        assert_eq!(out.code, Some(3));
        assert!(out.output.contains("out") && out.output.contains("err"), "{out:?}");
        assert!(!out.timed_out && !out.cut);
    }

    #[test]
    fn it_runs_in_the_project_folder() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("marker.txt"), "x").unwrap();
        let out = run("ls", dir.path(), Duration::from_secs(5));
        assert!(out.output.contains("marker.txt"), "{out:?}");
    }

    #[test]
    fn a_runaway_command_is_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let out = run("sleep 30", dir.path(), Duration::from_millis(200));
        assert!(out.timed_out && out.code.is_none());
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_flood_keeps_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let out = run("i=0; while [ $i -lt 20000 ]; do echo line$i; i=$((i+1)); done", dir.path(), Duration::from_secs(20));
        assert!(out.cut);
        assert!(out.output.trim_end().ends_with("line19999"), "{}", &out.output[out.output.len().saturating_sub(40)..]);
        assert!(out.output.len() <= KEEP_BYTES);
    }
}

#[cfg(test)]
mod argv_tests {
    use super::*;

    #[test]
    fn an_argument_is_never_expanded() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("pwned");
        let arg = format!("$(touch {}) `touch {}`", marker.display(), marker.display());
        let out = run_argv("echo", std::slice::from_ref(&arg), dir.path(), Duration::from_secs(5));
        assert_eq!(out.code, Some(0));
        assert_eq!(out.output.trim_end(), arg);
        assert!(!marker.exists(), "no shell ran the argument");
    }

    #[test]
    fn stderr_is_merged_and_a_missing_program_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let out = run_argv("ls", &["/nonexistent-cordata-probe".into()], dir.path(), Duration::from_secs(5));
        assert!(out.code.is_some_and(|c| c != 0) && out.output.contains("nonexistent-cordata-probe"), "{out:?}");
        let missing = run_argv("/nonexistent/cordata-probe", &[], dir.path(), Duration::from_secs(5));
        assert!(missing.code.is_none() && missing.output.starts_with("could not start"), "{missing:?}");
    }

    #[test]
    fn the_display_form_quotes_what_needs_it() {
        assert_eq!(display_argv("cordata", &["run".into(), "--".into(), "it's $(x)".into()]), r"cordata run -- 'it'\''s $(x)'");
    }
}
